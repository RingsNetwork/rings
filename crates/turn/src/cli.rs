//! Standalone CLI entrypoint for the Rings stateless AEAD ticket-authenticated TURN server (#1403).

use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use clap::Args;
use clap::Parser;
use clap::Subcommand;
use rings_crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use rings_identity::did::Did;
use rings_identity::utils::get_epoch_ms;
use rings_identity::utils::SystemClock;
use tracing_subscriber::EnvFilter;
use zeroize::Zeroizing;

use crate::has_legacy_turn_pubkey_query_param;
use crate::RelayAddressConfig;
use crate::RelayPeerPolicy;
use crate::TurnAdmissionPolicy;
use crate::TurnServer;
use crate::TurnServerConfig;
use crate::TurnTicketKeyring;
use crate::TurnTicketSubject;
use crate::DEFAULT_MAX_ALLOCATIONS;
use crate::DEFAULT_MAX_ALLOCATION_SESSION_LIFETIME;
use crate::DEFAULT_MAX_LEASE_TTL;
use crate::DEFAULT_MAX_NONCES;
use crate::DEFAULT_MAX_PERMISSIONS_PER_ALLOCATION;
use crate::DEFAULT_MAX_RESERVATIONS;
use crate::DEFAULT_MAX_RESERVATION_TTL;
use crate::DEFAULT_PORT_RANGE_MAX_RETRIES;
use crate::DEFAULT_TURN_REALM;

/// Standalone RFC 5766 TURN server and operator ticket utility.
#[derive(Debug, Parser)]
#[command(
    name = "rings-turn",
    version,
    about = "Post-quantum KEM and stateless AEAD ticket-authenticated RFC 5766 TURN server for Rings Network",
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    /// Optional utility subcommand (defaults to starting the TURN server when omitted).
    #[command(subcommand)]
    pub command: Option<TurnCommand>,

    /// Server configuration flags used when starting `rings-turn` directly.
    #[command(flatten)]
    pub server: ServerArgs,
}

/// Subcommands supported by `rings-turn`.
#[derive(Debug, Subcommand)]
#[command(rename_all = "kebab-case")]
pub enum TurnCommand {
    /// Mint a `turn://tkt-...:<credential>@host:port` stateless AEAD lease URL from `--ticket-key`.
    Mint(MintArgs),
}

/// CLI flags for `rings-turn mint`.
#[derive(Args, Debug)]
pub struct MintArgs {
    /// Semicolon-delimited TURN/STUN endpoint specification (e.g. `turn://203.0.113.10:3478`).
    #[arg(long)]
    url: String,

    /// Hex-encoded 32-byte `ChaCha20-Poly1305` symmetric ticket key (`key_id = 0`).
    #[arg(long, env = "RINGS_TURN_TICKET_KEY")]
    ticket_key: String,

    /// Principal DID encoded inside `PrincipalLease(did)`.
    #[arg(long)]
    did: Did,

    /// Lease lifetime in seconds (`> 0`).
    #[arg(long, default_value_t = 3_600)]
    ttl_secs: u64,
}

/// CLI flags for running the standalone `rings-turn` server.
#[derive(Args, Debug)]
pub struct ServerArgs {
    /// UDP/TCP socket address to listen on for STUN/TURN requests.
    #[arg(long, env = "RINGS_TURN_LISTEN", default_value = "0.0.0.0:3478")]
    listen: SocketAddr,

    /// TURN authentication realm advertised in 401/438 challenges.
    #[arg(long, env = "RINGS_TURN_REALM", default_value = DEFAULT_TURN_REALM)]
    realm: String,

    /// Optional hex-encoded 96-byte `Secp256k1MlKem768SecretKey` seed (`k256_scalar || mlkem768_seed`).
    #[arg(long, env = "RINGS_TURN_SERVER_KEM_KEY")]
    server_kem_key: Option<String>,

    /// Optional hex-encoded 32-byte `ChaCha20-Poly1305` symmetric ticket key (`key_id = 0`).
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

    /// Maximum `PrincipalLease` ticket lifetime in seconds (`86400s` / 24h default).
    #[arg(
        long,
        env = "RINGS_TURN_MAX_LEASE_TTL_SECS",
        default_value_t = DEFAULT_MAX_LEASE_TTL.as_secs()
    )]
    max_lease_ttl_secs: u64,

    /// Maximum total session lifetime in seconds for a claimed reservation allocation (`86400s` / 24h default).
    #[arg(
        long,
        env = "RINGS_TURN_MAX_ALLOCATION_SESSION_LIFETIME_SECS",
        default_value_t = DEFAULT_MAX_ALLOCATION_SESSION_LIFETIME.as_secs()
    )]
    max_allocation_session_lifetime_secs: u64,

    /// Optional interval in seconds at which the symmetric ticket key rotates automatically.
    #[arg(long, env = "RINGS_TURN_TICKET_KEY_ROTATION_SECS")]
    ticket_key_rotation_secs: Option<u64>,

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

impl ServerArgs {
    /// Validate CLI flags and convert into a [`TurnServerConfig`].
    fn into_config(self) -> Result<(TurnServerConfig, bool), String> {
        let server_kem_key = parse_optional_kem_key(self.server_kem_key.as_deref())?;
        let has_static_ticket_key = self.ticket_key.is_some();
        let ticket_keyring = match self.ticket_key {
            Some(ref raw) => TurnTicketKeyring::from_hex_key(0, raw)
                .map_err(|e| format!("invalid --ticket-key 32-byte hex key: {e}"))?,
            None => TurnTicketKeyring::random(),
        };
        if self.max_lease_ttl_secs == 0 {
            return Err("--max-lease-ttl-secs must be greater than 0".to_string());
        }
        if self.max_allocation_session_lifetime_secs == 0 {
            return Err(
                "--max-allocation-session-lifetime-secs must be greater than 0".to_string(),
            );
        }
        let (relay, advertised_ip) = resolve_relay_and_advertised(
            self.listen,
            self.relay_bind_ip,
            self.public_ip,
            self.advertised_ip,
            self.min_port,
            self.max_port,
        )?;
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

        Ok((
            TurnServerConfig {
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
                max_lease_ttl: Some(Duration::from_secs(self.max_lease_ttl_secs)),
                max_allocation_session_lifetime: Duration::from_secs(
                    self.max_allocation_session_lifetime_secs,
                ),
                ticket_key_rotation: self
                    .ticket_key_rotation_secs
                    .filter(|&s| s > 0)
                    .map(Duration::from_secs),
                max_permissions_per_allocation: self.max_permissions_per_allocation.max(1),
                channel_bind_timeout: Duration::from_secs(self.channel_bind_timeout_secs),
                admission,
                clock: Arc::new(SystemClock),
                custom_relay_factory: None,
            },
            has_static_ticket_key,
        ))
    }
}

/// Parse an optional hex-encoded 96-byte `Secp256k1MlKem768SecretKey` seed.
fn parse_optional_kem_key(raw_opt: Option<&str>) -> Result<Secp256k1MlKem768SecretKey, String> {
    match raw_opt {
        Some(raw) => {
            let trimmed = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
            let seed_bytes = Zeroizing::new(
                hex::decode(trimmed)
                    .map_err(|e| format!("invalid --server-kem-key hex seed: {e}"))?,
            );
            Secp256k1MlKem768SecretKey::from_seed_slice(&seed_bytes)
                .map_err(|e| format!("invalid --server-kem-key 96-byte seed: {e}"))
        }
        None => Secp256k1MlKem768SecretKey::random()
            .map_err(|e| format!("failed to generate server KEM key: {e}")),
    }
}

/// Validate relay bind/public/advertised address families and port bounds.
fn resolve_relay_and_advertised(
    listen: SocketAddr,
    relay_bind_ip: Option<IpAddr>,
    public_ip: Option<IpAddr>,
    advertised_ip_opt: Option<IpAddr>,
    min_port: Option<u16>,
    max_port: Option<u16>,
) -> Result<(RelayAddressConfig, Option<IpAddr>), String> {
    let bind_ip = relay_bind_ip.unwrap_or_else(|| listen.ip());
    let relay_ip = public_ip.unwrap_or(match bind_ip {
        ip if !ip.is_unspecified() => ip,
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
    });
    if let Some(advertised_ip) = advertised_ip_opt {
        if advertised_ip.is_ipv4() != listen.ip().is_ipv4() {
            return Err(format!(
                "--advertised-ip ({advertised_ip}) must match the address family of --listen ({})",
                listen.ip()
            ));
        }
    }
    let advertised_ip =
        advertised_ip_opt.or_else(|| public_ip.filter(|ip| ip.is_ipv4() == listen.ip().is_ipv4()));

    let relay = match (min_port, max_port) {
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
    Ok((relay, advertised_ip))
}

/// Execute `rings-turn mint`, returning the signed `;`-delimited ICE server specification.
fn execute_mint(args: &MintArgs) -> Result<String, String> {
    if args.ttl_secs == 0 {
        return Err("--ttl-secs must be greater than 0".to_string());
    }
    let spec = args.url.trim();
    if spec.is_empty() {
        return Err("--url must not be empty".to_string());
    }
    for entry in spec.split(';') {
        let entry = entry.trim();
        if has_legacy_turn_pubkey_query_param(entry) {
            return Err(format!(
                "legacy classical ?pubkey= query parameter is unsupported in '{entry}'"
            ));
        }
    }
    let keyring = TurnTicketKeyring::from_hex_key(0, &args.ticket_key)
        .map_err(|e| format!("invalid --ticket-key 32-byte hex key: {e}"))?;
    let now_ms = get_epoch_ms();
    let expires_ms = now_ms.saturating_add(u128::from(args.ttl_secs).saturating_mul(1_000));
    let expires_u64 = u64::try_from(expires_ms).unwrap_or(u64::MAX);
    let (_ticket, creds) = keyring
        .mint_credentials(TurnTicketSubject::PrincipalLease(args.did), expires_u64)
        .map_err(|e| format!("failed to mint TURN lease credentials: {e}"))?;
    if spec.contains(';') {
        Ok(creds.apply_to_ice_servers(spec))
    } else {
        Ok(creds.apply_to_ice_server_url(spec))
    }
}

/// Algebraic error type returned by `rings-turn` CLI entrypoints.
#[derive(Debug, thiserror::Error)]
pub enum TurnCliError {
    /// Invalid command-line or server configuration.
    #[error("invalid rings-turn configuration: {0}")]
    InvalidConfig(String),
    /// Failure while minting stateless TURN lease credentials.
    #[error("failed to mint TURN credentials: {0}")]
    Mint(String),
    /// Failure while starting the TURN server listener.
    #[error("failed to start rings-turn server: {0}")]
    Start(#[source] crate::TurnError),
    /// Failure while closing the TURN server on shutdown.
    #[error("error while closing rings-turn server: {0}")]
    Close(#[source] crate::TurnError),
    /// Failure writing CLI output to stdout.
    #[error("failed to write minted TURN URL to stdout: {0}")]
    Output(#[source] std::io::Error),
}

/// Execute the parsed standalone `rings-turn` CLI invocation.
pub async fn run_cli(cli: Cli) -> std::result::Result<(), TurnCliError> {
    let default_level = if cli.command.is_some() {
        "error"
    } else {
        "info"
    };
    init_tracing(default_level);

    if let Some(TurnCommand::Mint(mint_args)) = cli.command {
        return run_mint(&mint_args);
    }

    run_server(cli.server).await
}

/// Execute `rings-turn mint` and write the minted TURN URL(s) to stdout.
pub fn run_mint(mint_args: &MintArgs) -> std::result::Result<(), TurnCliError> {
    use std::io::Write as _;

    init_tracing("error");
    let signed = execute_mint(mint_args).map_err(TurnCliError::Mint)?;
    let mut out = std::io::stdout().lock();
    out.write_all(signed.as_bytes())
        .and_then(|()| out.write_all(b"\n"))
        .map_err(TurnCliError::Output)
}

/// Run the standalone `rings-turn` server until Ctrl-C.
pub async fn run_server(server_args: ServerArgs) -> std::result::Result<(), TurnCliError> {
    init_tracing("info");
    let (config, has_static_ticket_key) = server_args
        .into_config()
        .map_err(TurnCliError::InvalidConfig)?;

    let server = TurnServer::start(config)
        .await
        .map_err(TurnCliError::Start)?;

    let turn_endpoint = format!("turn://{}", server.advertised_addr());
    if !has_static_ticket_key {
        tracing::warn!(
            "started standalone rings-turn without --ticket-key; pass --ticket-key <64-hex> and use `rings-turn mint` (or run `rings-turn-service` for overlay `turn.ticket` discovery)"
        );
    }
    tracing::info!(
        listen_addr = %server.local_addr(),
        advertised_addr = %server.advertised_addr(),
        realm = %server.realm(),
        %turn_endpoint,
        has_static_ticket_key,
        "rings-turn server started; waiting for Ctrl-C"
    );

    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::warn!(%error, "failed to listen for ctrl-c signal");
    }

    tracing::info!("shutting down rings-turn server");
    server.close().await.map_err(TurnCliError::Close)
}

/// Initialize stderr tracing subscriber once with `default_level` fallback.
fn init_tracing(default_level: &str) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .try_init();
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use rings_crypto::ecc::SecretKey;

    use super::*;
    use crate::StatelessTurnTicket;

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
            "--max-lease-ttl-secs",
            "86400",
        ]);
        let (v6_config, has_static_key) = v6_cli
            .server
            .into_config()
            .expect("IPv6 wildcard listener config should be valid");
        assert!(has_static_key);
        assert_eq!(v6_config.max_lease_ttl, Some(Duration::from_secs(86_400)));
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
        assert!(mismatched_cli.server.into_config().is_err());

        let did = Did::from(SecretKey::random().address());
        let mint_cli = Cli::parse_from([
            "rings-turn",
            "mint",
            "--ticket-key",
            &tkt_hex,
            "--url",
            "turn://203.0.113.10:3478?transport=tcp",
            "--did",
            &did.to_string(),
            "--ttl-secs",
            "600",
        ]);
        let TurnCommand::Mint(mint_args) = mint_cli.command.expect("expected mint subcommand");
        let minted = execute_mint(&mint_args).expect("mint credentials");
        assert!(minted.starts_with("turn://tkt-"));
        assert!(minted.ends_with("@203.0.113.10:3478?transport=tcp"));
        let user_part = minted
            .strip_prefix("turn://")
            .and_then(|s| s.split_once(':'))
            .map(|(u, _)| u)
            .expect("extract username");
        let keyring = TurnTicketKeyring::from_hex_key(0, &tkt_hex).expect("keyring");
        let opened = keyring
            .open(&StatelessTurnTicket::from_stun_username(user_part).expect("parse ticket"))
            .expect("open minted ticket");
        assert_eq!(opened.subject, TurnTicketSubject::PrincipalLease(did));
    }
}
