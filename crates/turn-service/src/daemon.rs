//! Native `rings-turn-service` daemon configuration and foreground lifecycle hooks (#1292, #1403).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use rings_core::dht::Did;
use rings_node::error::Error;
use rings_node::error::Result;
use rings_node::node::Node;
use rings_node::node::NodeBuilder;
use rings_node::onion::OnionInvokeOffer;
use rings_node::onion::OnionInvokePolicy;
use rings_node::processor::ProcessorBuilder;
use serde::Deserialize;
use serde::Serialize;

use crate::announce_turn_service;
use crate::default_turn_ticket_invoke_policy;
use crate::install_turn_client_rpc_on_node;
use crate::onion_udp_relay::OnionUdpRelayFactory;
use crate::register_turn_ticket_invoke_backend;
use crate::turn_ticket_invoke_offer;
use crate::TurnServiceOffer;

/// Native YAML configuration (`turn_service:`) for hosting a [`rings_turn::TurnServer`],
/// announcing its [`crate::TurnServiceDescriptor`] in the DHT, and serving `turn.ticket` over onion
/// `invoke` (#1292).
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TurnServiceConfig {
    /// Local UDP/TCP socket address the TURN server listens on.
    #[serde(default = "default_turn_listen_addr")]
    pub listen_addr: SocketAddr,
    /// Public IPv4/IPv6 address advertised in `XOR-RELAYED-ADDRESS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_ip: Option<std::net::IpAddr>,
    /// Optional public IPv4/IPv6 address advertised for the TURN listener.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertised_ip: Option<std::net::IpAddr>,
    /// Optional explicit public `turn://host:port` or `turns://host:port` URL published in
    /// [`crate::TurnServiceDescriptor`]. Defaults to `turn://<advertised_addr>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_url: Option<String>,
    /// Optional local IP bound when allocating relay UDP sockets (defaults to `listen_addr.ip()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_bind_ip: Option<std::net::IpAddr>,
    /// Optional inclusive lower bound for allocated relay UDP ports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_port: Option<u16>,
    /// Optional inclusive upper bound for allocated relay UDP ports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_port: Option<u16>,
    /// TURN authentication realm advertised in 401/438 challenges.
    #[serde(default = "default_turn_realm")]
    pub realm: String,
    /// Optional hex-encoded 96-byte `Secp256k1MlKem768SecretKey` seed for TURN control-plane
    /// ticket encapsulation (#1403). When omitted, a fresh hybrid KEM keypair is generated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_kem_key: Option<String>,
    /// Optional hex-encoded 32-byte `ChaCha20-Poly1305` symmetric key for sealing
    /// [`rings_turn::StatelessTurnTicket`]s (#1403). When omitted, a fresh random key is generated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket_key: Option<String>,
    /// Allow relaying to loopback, link-local, or private peer addresses (`false` by default).
    #[serde(default)]
    pub allow_private_peers: bool,
    /// Maximum concurrent TURN nonce challenges tracked in memory.
    #[serde(default = "default_turn_max_nonces")]
    pub max_nonces: usize,
    /// Maximum concurrent TURN relay allocations.
    #[serde(default = "default_turn_max_allocations")]
    pub max_allocations: usize,
    /// Maximum concurrent unclaimed `StatelessTurnTicket` reservations.
    #[serde(default = "default_turn_max_reservations")]
    pub max_reservations: usize,
    /// Maximum lifetime in seconds of an unclaimed `StatelessTurnTicket` reservation (`60s` default).
    #[serde(default = "default_turn_max_reservation_ttl_secs")]
    pub max_reservation_ttl_secs: u64,
    /// Maximum lifetime in seconds of a multi-allocation `PrincipalLease` ticket (`86400s` / 24h default).
    #[serde(
        default = "default_turn_max_lease_ttl_secs",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_lease_ttl_secs: Option<u64>,
    /// Maximum total session lifetime in seconds for a claimed single-use reservation allocation
    /// (`86400s` / 24h default).
    #[serde(default = "default_turn_max_allocation_session_lifetime_secs")]
    pub max_allocation_session_lifetime_secs: u64,
    /// Optional interval in seconds at which the symmetric ticket key rotates automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket_key_rotation_secs: Option<u64>,
    /// Maximum active peer IP permissions per TURN allocation.
    #[serde(default = "default_turn_max_permissions_per_allocation")]
    pub max_permissions_per_allocation: usize,
    /// ChannelBind timeout in seconds (`0` uses the RFC 5766 default of `600s`).
    #[serde(default)]
    pub channel_bind_timeout_secs: u64,
    /// Optional allowlist of delegator DIDs for non-ticket TURN authentication: `None` allows any
    /// valid live delegation or account signature, whereas `Some(vec![])` enters ticket-only mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_dids: Option<Vec<Did>>,
    /// Descriptor heartbeat interval in seconds.
    #[serde(default = "default_turn_heartbeat_interval_secs")]
    pub heartbeat_interval_secs: u64,
    /// Descriptor freshness window (TTL) in seconds.
    #[serde(default = "default_turn_ttl_secs")]
    pub ttl_secs: u64,
    /// Whether to register and advertise the `turn.ticket` onion `invoke` backend.
    ///
    /// When omitted (`None`), defaults to `false` if a non-empty `allow_dids` allowlist is set
    /// (preventing anonymous tickets from bypassing private DID allowlisting), and `true`
    /// otherwise (including open mode `allow_dids: None` and ticket-only mode `allow_dids: Some([])`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_tickets: Option<bool>,
    /// Quota policy for the `turn.ticket` onion `invoke` backend.
    #[serde(default = "default_turn_ticket_invoke_policy")]
    pub ticket_invoke_policy: OnionInvokePolicy,
    /// Opt-in Phase B multi-hop mode: route each TURN allocation's UDP datagrams through a
    /// dedicated guard-closed `onion::udp` session (`false` by default).
    #[serde(default)]
    pub multi_hop_onion_udp: bool,
}

#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
impl std::fmt::Debug for TurnServiceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnServiceConfig")
            .field("listen_addr", &self.listen_addr)
            .field("public_ip", &self.public_ip)
            .field("advertised_ip", &self.advertised_ip)
            .field("turn_url", &self.turn_url)
            .field("relay_bind_ip", &self.relay_bind_ip)
            .field("min_port", &self.min_port)
            .field("max_port", &self.max_port)
            .field("realm", &self.realm)
            .field(
                "server_kem_key",
                &self.server_kem_key.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "ticket_key",
                &self.ticket_key.as_ref().map(|_| "<redacted>"),
            )
            .field("allow_private_peers", &self.allow_private_peers)
            .field("max_nonces", &self.max_nonces)
            .field("max_allocations", &self.max_allocations)
            .field("max_reservations", &self.max_reservations)
            .field("max_reservation_ttl_secs", &self.max_reservation_ttl_secs)
            .field("max_lease_ttl_secs", &self.max_lease_ttl_secs)
            .field(
                "max_allocation_session_lifetime_secs",
                &self.max_allocation_session_lifetime_secs,
            )
            .field("ticket_key_rotation_secs", &self.ticket_key_rotation_secs)
            .field(
                "max_permissions_per_allocation",
                &self.max_permissions_per_allocation,
            )
            .field("channel_bind_timeout_secs", &self.channel_bind_timeout_secs)
            .field("allow_dids", &self.allow_dids)
            .field("heartbeat_interval_secs", &self.heartbeat_interval_secs)
            .field("ttl_secs", &self.ttl_secs)
            .field("issue_tickets", &self.issue_tickets)
            .field("ticket_invoke_policy", &self.ticket_invoke_policy)
            .field("multi_hop_onion_udp", &self.multi_hop_onion_udp)
            .finish()
    }
}

/// Default TURN listener socket address (`0.0.0.0:3478`).
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_listen_addr() -> SocketAddr {
    SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
        rings_turn::DEFAULT_TURN_PORT,
    )
}

/// Default TURN authentication realm.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
fn default_turn_realm() -> String {
    rings_turn::DEFAULT_TURN_REALM.to_string()
}

/// Default maximum number of active STUN/TURN authentication nonces.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_max_nonces() -> usize {
    rings_turn::DEFAULT_MAX_NONCES
}

/// Default maximum number of concurrent TURN allocations.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_max_allocations() -> usize {
    rings_turn::DEFAULT_MAX_ALLOCATIONS
}

/// Default maximum number of pending TURN ticket reservations.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_max_reservations() -> usize {
    rings_turn::DEFAULT_MAX_RESERVATIONS
}

/// Default maximum reservation TTL in seconds for issued TURN tickets.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_max_reservation_ttl_secs() -> u64 {
    rings_turn::DEFAULT_MAX_RESERVATION_TTL.as_secs()
}

/// Default maximum number of peer permissions per TURN allocation.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_max_permissions_per_allocation() -> usize {
    rings_turn::DEFAULT_MAX_PERMISSIONS_PER_ALLOCATION
}

/// Default DHT registration heartbeat interval in seconds.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_heartbeat_interval_secs() -> u64 {
    30
}

/// Default DHT descriptor TTL in seconds.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_ttl_secs() -> u64 {
    90
}

/// Default maximum lifetime in seconds for `PrincipalLease` TURN tickets (`86400s` / 24h).
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_max_lease_ttl_secs() -> Option<u64> {
    Some(rings_turn::DEFAULT_MAX_LEASE_TTL.as_secs())
}

/// Default maximum total session lifetime in seconds for a claimed reservation allocation (`86400s` / 24h).
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_max_allocation_session_lifetime_secs() -> u64 {
    rings_turn::DEFAULT_MAX_ALLOCATION_SESSION_LIFETIME.as_secs()
}

#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
impl Default for TurnServiceConfig {
    fn default() -> Self {
        Self {
            listen_addr: default_turn_listen_addr(),
            public_ip: None,
            advertised_ip: None,
            turn_url: None,
            relay_bind_ip: None,
            min_port: None,
            max_port: None,
            realm: default_turn_realm(),
            server_kem_key: None,
            ticket_key: None,
            allow_private_peers: false,
            max_nonces: default_turn_max_nonces(),
            max_allocations: default_turn_max_allocations(),
            max_reservations: default_turn_max_reservations(),
            max_reservation_ttl_secs: default_turn_max_reservation_ttl_secs(),
            max_lease_ttl_secs: default_turn_max_lease_ttl_secs(),
            max_allocation_session_lifetime_secs: default_turn_max_allocation_session_lifetime_secs(
            ),
            ticket_key_rotation_secs: None,
            max_permissions_per_allocation: default_turn_max_permissions_per_allocation(),
            channel_bind_timeout_secs: 0,
            allow_dids: None,
            heartbeat_interval_secs: default_turn_heartbeat_interval_secs(),
            ttl_secs: default_turn_ttl_secs(),
            issue_tickets: None,
            ticket_invoke_policy: default_turn_ticket_invoke_policy(),
            multi_hop_onion_udp: false,
        }
    }
}

#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
impl TurnServiceConfig {
    /// Return whether anonymous `turn.ticket` issuance is effectively enabled.
    ///
    /// When `self.issue_tickets` is `None`, defaults to `false` if a non-empty `allow_dids`
    /// allowlist is configured, and `true` otherwise (including open mode `allow_dids: None`
    /// and explicit ticket-only mode `allow_dids: Some(vec![])`).
    pub fn effective_issue_tickets(&self) -> bool {
        match self.issue_tickets {
            Some(explicit) => explicit,
            None => !self
                .allow_dids
                .as_ref()
                .is_some_and(|dids| !dids.is_empty()),
        }
    }

    /// Return the [`OnionInvokeOffer`] advertised when [`Self::effective_issue_tickets`] is
    /// enabled, validating that `advertise_onion_relay` is enabled on the node.
    pub fn onion_invoke_offer(
        &self,
        advertise_onion_relay: bool,
    ) -> Result<Option<OnionInvokeOffer>> {
        if !self.effective_issue_tickets() {
            return Ok(None);
        }
        if self
            .allow_dids
            .as_ref()
            .is_some_and(|dids| !dids.is_empty())
        {
            tracing::warn!(
                "turn_service.issue_tickets is explicitly enabled alongside a non-empty allow_dids allowlist; anonymous turn.ticket reservations bypass DID allowlisting"
            );
        }
        if !advertise_onion_relay {
            return Err(Error::InvalidConfig(
                "turn_service.issue_tickets requires advertise_onion_relay: true".to_string(),
            ));
        }
        if self.max_reservations == 0 {
            return Err(Error::InvalidConfig(
                "turn_service.max_reservations must be > 0 when issue_tickets is enabled"
                    .to_string(),
            ));
        }
        if self.max_reservation_ttl_secs == 0 {
            return Err(Error::InvalidConfig(
                "turn_service.max_reservation_ttl_secs must be > 0 when issue_tickets is enabled"
                    .to_string(),
            ));
        }
        turn_ticket_invoke_offer(self.ticket_invoke_policy).map(Some)
    }

    /// Parse configured or random server KEM and symmetric ticket keys.
    fn parse_keys(&self) -> Result<(Secp256k1MlKem768SecretKey, rings_turn::TurnTicketKeyring)> {
        let server_kem_key = match self.server_kem_key.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
                let seed_bytes = zeroize::Zeroizing::new(hex::decode(trimmed).map_err(|e| {
                    Error::InvalidConfig(format!("invalid turn_service.server_kem_key hex: {e}"))
                })?);
                Secp256k1MlKem768SecretKey::from_seed_slice(&seed_bytes).map_err(|e| {
                    Error::InvalidConfig(format!("invalid turn_service.server_kem_key seed: {e}"))
                })?
            }
            None => Secp256k1MlKem768SecretKey::random().map_err(|e| {
                Error::InvalidConfig(format!("failed to generate server_kem_key: {e}"))
            })?,
        };
        let ticket_keyring = match self.ticket_key.as_deref() {
            Some(raw) => rings_turn::TurnTicketKeyring::from_hex_key(0, raw).map_err(|e| {
                Error::InvalidConfig(format!("invalid turn_service.ticket_key: {e}"))
            })?,
            None => rings_turn::TurnTicketKeyring::random(),
        };
        Ok((server_kem_key, ticket_keyring))
    }

    /// Build a [`rings_turn::TurnServerConfig`] driven by `clock`.
    pub fn to_turn_server_config(
        &self,
        clock: rings_core::utils::SharedClock,
    ) -> Result<rings_turn::TurnServerConfig> {
        use std::net::IpAddr;
        use std::net::Ipv4Addr;
        use std::net::Ipv6Addr;

        if self.max_lease_ttl_secs == Some(0) {
            return Err(Error::InvalidConfig(
                "turn_service.max_lease_ttl_secs must be > 0 when specified".to_string(),
            ));
        }
        if self.max_allocation_session_lifetime_secs == 0 {
            return Err(Error::InvalidConfig(
                "turn_service.max_allocation_session_lifetime_secs must be > 0".to_string(),
            ));
        }
        let (server_kem_key, ticket_keyring) = self.parse_keys()?;

        let bind_ip = self.relay_bind_ip.unwrap_or_else(|| self.listen_addr.ip());
        let relay_ip = self.public_ip.unwrap_or(match bind_ip {
            ip if !ip.is_unspecified() => ip,
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
        if let Some(advertised_ip) = self.advertised_ip {
            if advertised_ip.is_ipv4() != self.listen_addr.ip().is_ipv4() {
                return Err(Error::InvalidConfig(format!(
                    "turn_service.advertised_ip ({advertised_ip}) must match address family of listen_addr ({})",
                    self.listen_addr.ip()
                )));
            }
        }
        let advertised_ip = self.advertised_ip.or_else(|| {
            self.public_ip
                .filter(|ip| ip.is_ipv4() == self.listen_addr.ip().is_ipv4())
        });

        let relay = match (self.min_port, self.max_port) {
            (None, None) => rings_turn::RelayAddressConfig::Static { relay_ip, bind_ip },
            (Some(min_port), Some(max_port)) => rings_turn::RelayAddressConfig::Range {
                relay_ip,
                bind_ip,
                min_port,
                max_port,
                max_retries: rings_turn::DEFAULT_PORT_RANGE_MAX_RETRIES,
            },
            (Some(_), None) | (None, Some(_)) => {
                return Err(Error::InvalidConfig(
                    "turn_service.min_port and turn_service.max_port must be set together"
                        .to_string(),
                ));
            }
        };
        relay
            .validate()
            .map_err(|e| Error::InvalidConfig(format!("turn_service: {e}")))?;

        let peer_policy = if self.allow_private_peers {
            rings_turn::RelayPeerPolicy::AllowLocalAndPrivate
        } else {
            rings_turn::RelayPeerPolicy::PublicOnly
        };
        let admission = match &self.allow_dids {
            None => rings_turn::TurnAdmissionPolicy::AllowAnyDelegation,
            Some(dids) => rings_turn::TurnAdmissionPolicy::allowlist(dids.iter().copied()),
        };

        Ok(rings_turn::TurnServerConfig {
            listen_addr: self.listen_addr,
            advertised_ip,
            realm: self.realm.clone(),
            server_kem_key,
            ticket_keyring,
            relay,
            peer_policy,
            max_nonces: self.max_nonces.max(1),
            max_allocations: self.max_allocations.max(1),
            max_reservations: self.max_reservations,
            max_reservation_ttl: Duration::from_secs(self.max_reservation_ttl_secs),
            max_lease_ttl: self.max_lease_ttl_secs.map(Duration::from_secs),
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
            clock,
            custom_relay_factory: None,
        })
    }

    /// Build the validated [`TurnServiceOffer`] for a started [`rings_turn::TurnServer`].
    pub fn service_offer(&self, server: &rings_turn::TurnServer) -> Result<TurnServiceOffer> {
        let url = self
            .turn_url
            .clone()
            .unwrap_or_else(|| format!("turn://{}", server.advertised_addr()));
        TurnServiceOffer::with_schedule(
            url,
            server.server_kem_pubkey().clone(),
            Duration::from_secs(self.heartbeat_interval_secs),
            Duration::from_secs(self.ttl_secs),
        )
    }
}

/// Top-level YAML configuration combining a `rings-node` native [`rings_node::native::config::Config`]
/// with a [`TurnServiceConfig`] for the standalone `rings-turn-service` daemon.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TurnServiceDaemonConfig {
    /// Underlying `rings-node` native configuration (`network_id`, key, seeds, onion relay, etc.).
    pub node: rings_node::native::config::Config,
    /// TURN relay server and overlay announcement configuration.
    pub turn_service: TurnServiceConfig,
}

#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
impl TurnServiceDaemonConfig {
    /// Validate and derive a [`ProcessorBuilder`] (plus its [`rings_core::utils::SharedClock`])
    /// with the `turn.ticket` [`OnionInvokeOffer`] merged into `onion_role` when
    /// `turn_service.issue_tickets` is enabled.
    pub fn to_processor_builder(
        &self,
    ) -> Result<(ProcessorBuilder, rings_core::utils::SharedClock)> {
        let invoke_offer = self
            .turn_service
            .onion_invoke_offer(self.node.advertise_onion_relay)?;
        let pc: rings_node::processor::ProcessorConfig = self.node.clone().try_into()?;
        let clock = pc.clock().clone();
        let mut builder = ProcessorBuilder::from_config(&pc)?;
        if let Some(turn_invoke) = invoke_offer {
            builder = apply_turn_invoke_offer_to_builder(builder, turn_invoke)?;
        }
        Ok((builder, clock))
    }
}

/// Merge `turn_invoke` into the builder's configured onion role, requiring relay advertisement.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
fn apply_turn_invoke_offer_to_builder(
    builder: ProcessorBuilder,
    turn_invoke: OnionInvokeOffer,
) -> Result<ProcessorBuilder> {
    let role = match builder.configured_onion_role().clone() {
        rings_node::onion::OnionRole::Client => {
            return Err(Error::InvalidConfig(
                "turn_service.issue_tickets requires advertise_onion_relay: true".to_string(),
            ));
        }
        rings_node::onion::OnionRole::Relay => rings_node::onion::OnionRole::Invoke(turn_invoke),
        rings_node::onion::OnionRole::Exit(exit_offer) => rings_node::onion::OnionRole::Both {
            exit: exit_offer,
            invoke: turn_invoke,
        },
        rings_node::onion::OnionRole::Invoke(existing) => {
            rings_node::onion::OnionRole::Invoke(merge_invoke_offers(&existing, &turn_invoke)?)
        }
        rings_node::onion::OnionRole::Both { exit, invoke } => rings_node::onion::OnionRole::Both {
            exit,
            invoke: merge_invoke_offers(&invoke, &turn_invoke)?,
        },
    };
    Ok(builder.onion_role(role))
}

/// Combine two [`OnionInvokeOffer`] tables into a single validated offer.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
fn merge_invoke_offers(
    first: &OnionInvokeOffer,
    second: &OnionInvokeOffer,
) -> Result<OnionInvokeOffer> {
    let mut entries = Vec::new();
    for ((shape, backend), &policy) in first.entries().chain(second.entries()) {
        entries.push((*shape, backend.clone(), policy));
    }
    OnionInvokeOffer::new(entries)
}

/// Native daemon lifecycle hooks wiring TURN server registration, ticket issuance, and onion UDP relaying.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
struct TurnDaemonHooks {
    /// Running TURN relay server managed alongside the daemon.
    turn_server: Arc<rings_turn::TurnServer>,
    /// Validated TURN service offer published to the DHT.
    offer: TurnServiceOffer,
    /// Optional `turn.ticket` invoke offer merged into the node's onion role.
    turn_invoke: Option<OnionInvokeOffer>,
    /// Policy governing ticket issuance invocations.
    ticket_invoke_policy: OnionInvokePolicy,
    /// Optional multi-hop onion UDP relay factory bound once the processor starts.
    onion_udp_factory: Option<Arc<OnionUdpRelayFactory>>,
}

/// Typed failures returned by [`run_turn_service_daemon`].
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
#[derive(Debug, thiserror::Error)]
pub enum TurnServiceDaemonError {
    /// Validating the `turn_service` or `node` configuration failed.
    #[error("{context}: {source}")]
    Config {
        /// Validation phase that failed.
        context: &'static str,
        /// Underlying node or descriptor error.
        #[source]
        source: Box<Error>,
    },
    /// Starting the local `rings-turn` server failed.
    #[error("{context}: {source}")]
    TurnServerStart {
        /// Startup mode (`starting TurnServer` or `starting paused TurnServer`).
        context: &'static str,
        /// Underlying TURN server error.
        #[source]
        source: rings_turn::TurnError,
    },
    /// Closing the local `rings-turn` server on shutdown failed.
    #[error("closing TurnServer failed: {0}")]
    TurnServerClose(#[source] rings_turn::TurnError),
    /// Running the foreground Rings node daemon failed.
    #[error("{0}")]
    NodeDaemon(#[from] rings_node::native::daemon::NativeDaemonError),
}

#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
#[async_trait]
impl rings_node::native::daemon::NativeDaemonHooks for TurnDaemonHooks {
    fn configure_builder(
        &mut self,
        mut builder: NodeBuilder,
    ) -> std::result::Result<NodeBuilder, rings_node::native::daemon::NativeDaemonError> {
        if let Some(ref turn_invoke) = self.turn_invoke {
            builder = apply_turn_invoke_offer_to_builder(builder, turn_invoke.clone())?;
        }
        Ok(announce_turn_service(builder, self.offer.clone()))
    }

    async fn configure_node(
        &mut self,
        node: &Arc<Node>,
    ) -> std::result::Result<(), rings_node::native::daemon::NativeDaemonError> {
        if let Some(ref factory) = self.onion_udp_factory {
            factory.attach_node(node)?;
        }
        if self.turn_invoke.is_some() {
            let pipeline = node.onion_pipeline()?;
            register_turn_ticket_invoke_backend(
                &pipeline,
                self.ticket_invoke_policy,
                Arc::clone(&self.turn_server),
            )?;
        }
        install_turn_client_rpc_on_node(node)?;
        self.turn_server.resume();
        tracing::info!(
            did = %node.did(),
            turn_listen = %self.turn_server.local_addr(),
            turn_advertised = %self.turn_server.advertised_addr(),
            issue_tickets = self.turn_invoke.is_some(),
            multi_hop_onion_udp = self.onion_udp_factory.is_some(),
            "rings-turn-service attached to native foreground daemon"
        );
        Ok(())
    }

    async fn shutdown(
        &mut self,
    ) -> std::result::Result<(), rings_node::native::daemon::NativeDaemonError> {
        let result = self.turn_server.close().await.map_err(|e| {
            rings_node::native::daemon::NativeDaemonError::Hook(format!(
                "closing TurnServer failed: {e}"
            ))
        });
        if let Some(factory) = self.onion_udp_factory.take() {
            factory.detach_provider();
        }
        result
    }
}

/// Start [`rings_turn::TurnServer`] and run a full foreground Rings node daemon (persistent
/// [`rings_node::native::stores::NodeStores`] including authoritative replay storage,
/// [`rings_node::native::bootstrap::BootstrapSupervisor`], internal/external HTTP JSON-RPC
/// signaling endpoints, delegation renewal/horizon supervision, [`crate::TurnServiceDescriptor`]
/// announcement, and `turn.ticket` onion `invoke` serving) until `SIGINT`/`SIGTERM`.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub async fn run_turn_service_daemon(
    options: rings_node::native::daemon::NativeNodeRunOptions,
    turn_service: TurnServiceConfig,
) -> std::result::Result<(), TurnServiceDaemonError> {
    let turn_invoke = turn_service
        .onion_invoke_offer(options.config.advertise_onion_relay)
        .map_err(|source| TurnServiceDaemonError::Config {
            context: "validating turn_service onion invoke configuration",
            source: Box::new(source),
        })?;
    let pc = rings_node::processor::ProcessorConfig::try_from(options.config.clone()).map_err(
        |source| TurnServiceDaemonError::Config {
            context: "validating node configuration",
            source: Box::new(source),
        },
    )?;
    let mut server_cfg = turn_service
        .to_turn_server_config(pc.clock().clone())
        .map_err(|source| TurnServiceDaemonError::Config {
            context: "building TurnServerConfig",
            source: Box::new(source),
        })?;
    let onion_udp_factory = if turn_service.multi_hop_onion_udp {
        let factory = OnionUdpRelayFactory::deferred(
            rings_node::onion::OnionLoopClass::DEFAULT,
            server_cfg.peer_policy,
        );
        server_cfg.custom_relay_factory =
            Some(Arc::clone(&factory) as Arc<dyn rings_turn::TurnDatagramRelayFactory>);
        Some(factory)
    } else {
        None
    };
    let turn_server = Arc::new(if onion_udp_factory.is_some() {
        rings_turn::TurnServer::start_paused(server_cfg)
            .await
            .map_err(|source| TurnServiceDaemonError::TurnServerStart {
                context: "starting paused TurnServer",
                source,
            })?
    } else {
        rings_turn::TurnServer::start(server_cfg)
            .await
            .map_err(|source| TurnServiceDaemonError::TurnServerStart {
                context: "starting TurnServer",
                source,
            })?
    });
    let offer = match turn_service.service_offer(&turn_server) {
        Ok(offer) => offer,
        Err(source) => {
            let _ = turn_server.close().await;
            return Err(TurnServiceDaemonError::Config {
                context: "building TurnServiceOffer",
                source: Box::new(source),
            });
        }
    };

    let server_cleanup = Arc::clone(&turn_server);
    let hooks = TurnDaemonHooks {
        turn_server,
        offer,
        turn_invoke,
        ticket_invoke_policy: turn_service.ticket_invoke_policy,
        onion_udp_factory,
    };
    let run_res = rings_node::native::daemon::run_foreground_node(options, hooks).await;
    let close_res = server_cleanup.close().await;
    match (run_res, close_res) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(err), _) => Err(TurnServiceDaemonError::NodeDaemon(err)),
        (Ok(()), Err(err)) => Err(TurnServiceDaemonError::TurnServerClose(err)),
    }
}
