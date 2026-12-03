//! Standalone CLI entrypoint for the Rings stateless AEAD ticket-authenticated TURN server (#1403).

use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use rings_core::dht::Did;
use rings_core::ecc::kem::Secp256k1MlKem768SecretKey;
use rings_core::utils::SystemClock;
use rings_turn::RelayAddressConfig;
use rings_turn::RelayPeerPolicy;
use rings_turn::TurnAdmissionPolicy;
use rings_turn::TurnServer;
use rings_turn::TurnServerConfig;
use rings_turn::TurnTicketKeyring;
use rings_turn::DEFAULT_MAX_ALLOCATIONS;
use rings_turn::DEFAULT_MAX_NONCES;
use rings_turn::DEFAULT_MAX_PERMISSIONS_PER_ALLOCATION;
use rings_turn::DEFAULT_MAX_RESERVATIONS;
use rings_turn::DEFAULT_MAX_RESERVATION_TTL;
use rings_turn::DEFAULT_PORT_RANGE_MAX_RETRIES;
use rings_turn::DEFAULT_TURN_REALM;
use tracing_subscriber::EnvFilter;
use zeroize::Zeroizing;

#[derive(Debug, Parser)]
#[command(
    name = "rings-turn",
    version,
    about = "Post-quantum KEM and stateless AEAD ticket-authenticated RFC 5766 TURN server for Rings Network"
)]
struct Cli {
    /// UDP/TCP socket address to listen on for STUN/TURN requests.
    #[arg(long, env = "RINGS_TURN_LISTEN", default_value = "0.0.0.0:3478")]
    listen: SocketAddr,

    /// TURN authentication realm advertised in 401/438 challenges.
    #[arg(long, env = "RINGS_TURN_REALM", default_value = DEFAULT_TURN_REALM)]
    realm: String,

    /// Optional hex-encoded 96-byte `Secp256k1MlKem768SecretKey` seed (`k256_scalar || mlkem768_seed`).
    /// When omitted, a fresh hybrid KEM keypair is generated on startup.
    #[arg(long, env = "RINGS_TURN_SERVER_KEM_KEY")]
    server_kem_key: Option<String>,

    /// Optional hex-encoded 32-byte `ChaCha20-Poly1305` symmetric ticket key (`key_id = 0`).
    /// When omitted, a fresh random symmetric ticket key is generated on startup.
    #[arg(long, env = "RINGS_TURN_TICKET_KEY")]
    ticket_key: Option<String>,

    /// Public IPv4/IPv6 address advertised in XOR-RELAYED-ADDRESS.
    #[arg(long, env = "RINGS_TURN_PUBLIC_IP")]
    public_ip: Option<IpAddr>,

    /// Optional public IPv4/IPv6 address advertised for the TURN listener URL.
    #[arg(long, env = "RINGS_TURN_ADVERTISED_IP")]
    advertised_ip: Option<IpAddr>,

    /// Local IPv4/IPv6 address bound when allocating relay UDP sockets.
    #[arg(long, env = "RINGS_TURN_RELAY_BIND_IP")]
    relay_bind_ip: Option<IpAddr>,

    /// Inclusive lower bound for allocated relay UDP ports.
    #[arg(long, env = "RINGS_TURN_MIN_PORT")]
    min_port: Option<u16>,

    /// Inclusive upper bound for allocated relay UDP ports.
    #[arg(long, env = "RINGS_TURN_MAX_PORT")]
    max_port: Option<u16>,

    /// Allow relaying traffic to loopback, link-local, and RFC 1918 private network addresses
    /// (disabled by default for SSRF protection).
    #[arg(long, env = "RINGS_TURN_ALLOW_PRIVATE_PEERS", default_value_t = false)]
    allow_private_peers: bool,

    /// Maximum number of active TURN nonce challenges stored concurrently.
    #[arg(
        long,
        env = "RINGS_TURN_MAX_NONCES",
        default_value_t = DEFAULT_MAX_NONCES
    )]
    max_nonces: usize,

    /// Maximum number of active TURN relay allocations stored concurrently.
    #[arg(
        long,
        env = "RINGS_TURN_MAX_ALLOCATIONS",
        default_value_t = DEFAULT_MAX_ALLOCATIONS
    )]
    max_allocations: usize,

    /// Maximum number of unclaimed session-ticket reservations stored concurrently (0 disables).
    #[arg(
        long,
        env = "RINGS_TURN_MAX_RESERVATIONS",
        default_value_t = DEFAULT_MAX_RESERVATIONS
    )]
    max_reservations: usize,

    /// Maximum unclaimed session-ticket reservation lifetime in seconds.
    #[arg(
        long,
        env = "RINGS_TURN_MAX_RESERVATION_TTL_SECS",
        default_value_t = DEFAULT_MAX_RESERVATION_TTL.as_secs()
    )]
    max_reservation_ttl_secs: u64,

    /// Maximum number of active peer IP permissions per TURN allocation.
    #[arg(
        long,
        env = "RINGS_TURN_MAX_PERMISSIONS_PER_ALLOCATION",
        default_value_t = DEFAULT_MAX_PERMISSIONS_PER_ALLOCATION
    )]
    max_permissions_per_allocation: usize,

    /// ChannelBind timeout in seconds (0 uses the RFC 5766 default of 600s).
    #[arg(
        long,
        env = "RINGS_TURN_CHANNEL_BIND_TIMEOUT_SECS",
        default_value_t = 0
    )]
    channel_bind_timeout_secs: u64,

    /// Optional allowlist of principal DIDs allowed to allocate TURN relays.
    #[arg(
        long = "allow-did",
        env = "RINGS_TURN_ALLOW_DIDS",
        value_delimiter = ','
    )]
    allow_dids: Vec<Did>,
}

impl Cli {
    fn into_config(self) -> Result<TurnServerConfig, String> {
        let server_kem_key = match self.server_kem_key {
            Some(ref raw) => {
                let trimmed = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
                let seed_bytes = Zeroizing::new(
                    hex::decode(trimmed)
                        .map_err(|e| format!("invalid --server-kem-key hex seed: {e}"))?,
                );
                Secp256k1MlKem768SecretKey::from_seed_slice(&seed_bytes)
                    .map_err(|e| format!("invalid --server-kem-key 96-byte seed: {e}"))?
            }
            None => Secp256k1MlKem768SecretKey::random()
                .map_err(|e| format!("failed to generate random server KEM key: {e}"))?,
        };

        let ticket_keyring = match self.ticket_key {
            Some(ref raw) => TurnTicketKeyring::from_hex_key(0, raw)
                .map_err(|e| format!("invalid --ticket-key 32-byte hex key: {e}"))?,
            None => TurnTicketKeyring::random(),
        };

        let bind_ip = self.relay_bind_ip.unwrap_or_else(|| self.listen.ip());
        let relay_ip = self.public_ip.unwrap_or(match bind_ip {
            ip if !ip.is_unspecified() => ip,
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
        if let Some(advertised_ip) = self.advertised_ip {
            if advertised_ip.is_ipv4() != self.listen.ip().is_ipv4() {
                return Err(format!(
                    "--advertised-ip ({advertised_ip}) must match the address family of --listen ({})",
                    self.listen.ip()
                ));
            }
        }
        let advertised_ip = self.advertised_ip.or_else(|| {
            self.public_ip
                .filter(|ip| ip.is_ipv4() == self.listen.ip().is_ipv4())
        });

        let relay = match (self.min_port, self.max_port) {
            (None, None) => RelayAddressConfig::Static { relay_ip, bind_ip },
            (Some(min_port), Some(max_port)) => RelayAddressConfig::Range {
                relay_ip,
                bind_ip,
                min_port,
                max_port,
                max_retries: DEFAULT_PORT_RANGE_MAX_RETRIES,
            },
            (Some(_), None) | (None, Some(_)) => {
                return Err(
                    "--min-port and --max-port must be specified together when constraining relay ports"
                        .to_string(),
                );
            }
        };
        relay.validate().map_err(|e| e.to_string())?;

        let peer_policy = if self.allow_private_peers {
            RelayPeerPolicy::AllowLocalAndPrivate
        } else {
            RelayPeerPolicy::PublicOnly
        };

        let admission = if self.allow_dids.is_empty() {
            TurnAdmissionPolicy::AllowAnyDelegation
        } else {
            TurnAdmissionPolicy::allowlist(self.allow_dids)
        };

        Ok(TurnServerConfig {
            listen_addr: self.listen,
            advertised_ip,
            realm: self.realm,
            server_kem_key,
            ticket_keyring,
            relay,
            peer_policy,
            max_nonces: self.max_nonces.max(1),
            max_allocations: self.max_allocations.max(1),
            max_reservations: self.max_reservations,
            max_reservation_ttl: Duration::from_secs(self.max_reservation_ttl_secs),
            max_permissions_per_allocation: self.max_permissions_per_allocation.max(1),
            channel_bind_timeout: Duration::from_secs(self.channel_bind_timeout_secs),
            admission,
            clock: Arc::new(SystemClock),
            custom_relay_factory: None,
        })
    }
}

#[tokio::main]
async fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let cli = Cli::parse();
    let config = match cli.into_config() {
        Ok(config) => config,
        Err(error) => {
            tracing::error!(%error, "invalid rings-turn configuration");
            std::process::exit(2);
        }
    };

    let server = match TurnServer::start(config).await {
        Ok(server) => server,
        Err(error) => {
            tracing::error!(%error, "failed to start rings-turn server");
            std::process::exit(1);
        }
    };

    let ice_url = server
        .ice_server_base_url()
        .unwrap_or_else(|_| format!("turn://{}", server.advertised_addr()));
    let server_kem_pubkey =
        rings_turn::encode_turn_kem_pubkey(server.server_kem_pubkey()).unwrap_or_default();
    tracing::info!(
        listen_addr = %server.local_addr(),
        advertised_addr = %server.advertised_addr(),
        realm = %server.realm(),
        %server_kem_pubkey,
        %ice_url,
        "rings-turn server started; waiting for Ctrl-C"
    );

    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::warn!(%error, "failed to listen for ctrl-c signal");
    }

    tracing::info!("shutting down rings-turn server");
    if let Err(error) = server.close().await {
        tracing::error!(%error, "error while closing rings-turn server");
        std::process::exit(1);
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn cli_into_config_preserves_wildcard_listener_address_family_and_parses_pq_keys() {
        let kem_hex = "11".repeat(96);
        let tkt_hex = "22".repeat(32);
        let v6_cli = Cli::parse_from([
            "rings-turn",
            "--listen",
            "[::]:3478",
            "--server-kem-key",
            &kem_hex,
            "--ticket-key",
            &tkt_hex,
        ]);
        let v6_config = v6_cli
            .into_config()
            .expect("IPv6 wildcard listener config should be valid");
        assert_eq!(v6_config.relay, RelayAddressConfig::Static {
            relay_ip: IpAddr::V6(Ipv6Addr::LOCALHOST),
            bind_ip: IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        });

        let mismatched_cli = Cli::parse_from([
            "rings-turn",
            "--listen",
            "[::]:3478",
            "--public-ip",
            "127.0.0.1",
        ]);
        assert!(mismatched_cli.into_config().is_err());
    }
}
