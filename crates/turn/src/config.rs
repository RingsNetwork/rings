//! TURN server configuration, relay address allocation, and peer policies.

use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rings_crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use rings_identity::utils::SharedClock;
use rings_identity::utils::SystemClock;
use rings_network_policy::is_public_ip;
use rings_network_policy::is_valid_local_or_public_ip;

use crate::auth::TurnAdmissionPolicy;
use crate::credentials::TurnTicketKeyring;
use crate::error::Result;
use crate::error::TurnError;
use crate::relay_backend::TurnDatagramRelayFactory;

/// Default TURN UDP listening port (RFC 5766).
pub const DEFAULT_TURN_PORT: u16 = 3478;

/// Default TURN authentication realm.
pub const DEFAULT_TURN_REALM: &str = "rings";

/// Default maximum retries when allocating a random relay port in a configured range.
pub const DEFAULT_PORT_RANGE_MAX_RETRIES: u16 = 32;

/// Default maximum number of active TURN nonce challenges stored concurrently.
pub const DEFAULT_MAX_NONCES: usize = 4096;

/// Default maximum number of active TURN relay allocations stored concurrently.
pub const DEFAULT_MAX_ALLOCATIONS: usize = 1024;

/// Default maximum number of unclaimed [`crate::StatelessTurnTicket`] reservations stored
/// concurrently per server (#1292, #1403).
pub const DEFAULT_MAX_RESERVATIONS: usize = 256;

/// Default maximum lifetime of an unclaimed [`crate::StatelessTurnTicket`] reservation (`60s`).
///
/// Bounding unclaimed ticket lifetime independently of `MAXIMUM_ALLOCATION_LIFETIME` (`3600s`)
/// ensures anonymous `turn.ticket` requests cannot hold reservation slots past a brief handshake
/// window.
pub const DEFAULT_MAX_RESERVATION_TTL: Duration = Duration::from_secs(60);

/// Default upper bound applied to multi-allocation `PrincipalLease` ticket TTLs (`24h`).
///
/// Prevents root `Account`-proof leases from receiving unbounded expiry timestamps that would
/// permanently pin symmetric ticket keys.
pub const DEFAULT_MAX_LEASE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Default maximum total session duration for a claimed single-use reservation allocation (`24h`).
///
/// Clamps cumulative RFC 5766 `Refresh` extensions so an established allocation cannot stay alive
/// indefinitely and block symmetric ticket key rotation.
pub const DEFAULT_MAX_ALLOCATION_SESSION_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

/// Default maximum number of active peer IP permissions per TURN allocation.
pub const DEFAULT_MAX_PERMISSIONS_PER_ALLOCATION: usize = 64;

/// Destination IP policy enforced on TURN relay permissions, channel bindings, and datagrams.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RelayPeerPolicy {
    /// Only allow relaying to globally routable public unicast IP addresses (default).
    #[default]
    PublicOnly,
    /// Allow relaying to loopback, link-local, and private network addresses in addition to public
    /// unicast addresses (for local development and LAN testing).
    AllowLocalAndPrivate,
}

impl RelayPeerPolicy {
    /// Return whether `addr` is permitted as a TURN peer destination under this policy.
    pub const fn is_allowed_addr(self, addr: SocketAddr) -> bool {
        if addr.port() == 0 {
            return false;
        }
        self.is_allowed_ip(addr.ip())
    }

    /// Return whether `ip` is permitted as a TURN peer IP address under this policy.
    pub const fn is_allowed_ip(self, ip: IpAddr) -> bool {
        match self {
            Self::PublicOnly => is_public_ip(ip),
            Self::AllowLocalAndPrivate => is_valid_local_or_public_ip(ip),
        }
    }
}

/// Relay address allocation strategy for TURN allocations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayAddressConfig {
    /// Bind ephemeral relay sockets on `bind_ip` and advertise the bound local address directly.
    None {
        /// Local IP address passed to `bind` when creating relay sockets.
        bind_ip: IpAddr,
    },
    /// Bind ephemeral relay sockets on `bind_ip` and advertise `relay_ip` in `XOR-RELAYED-ADDRESS`.
    Static {
        /// Public/external IP returned to TURN clients when an allocation is created.
        relay_ip: IpAddr,
        /// Local IP address passed to `bind` when creating relay sockets.
        bind_ip: IpAddr,
    },
    /// Bind relay sockets on `bind_ip` within `[min_port, max_port]` and advertise `relay_ip`.
    Range {
        /// Public/external IP returned to TURN clients when an allocation is created.
        relay_ip: IpAddr,
        /// Local IP address passed to `bind` when creating relay sockets.
        bind_ip: IpAddr,
        /// Inclusive lower relay UDP port bound.
        min_port: u16,
        /// Inclusive upper relay UDP port bound.
        max_port: u16,
        /// Maximum attempts to pick a free random port in `[min_port, max_port]`.
        max_retries: u16,
    },
}

impl Default for RelayAddressConfig {
    fn default() -> Self {
        Self::Static {
            relay_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            bind_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        }
    }
}

impl RelayAddressConfig {
    /// Return the external/advertised IP address configured for relay allocations.
    pub const fn advertised_ip(&self) -> IpAddr {
        match *self {
            Self::None { bind_ip } => bind_ip,
            Self::Static { relay_ip, .. } | Self::Range { relay_ip, .. } => relay_ip,
        }
    }

    /// Validate address-family and port-range invariants before starting the TURN server.
    pub fn validate(&self) -> Result<()> {
        match *self {
            Self::None { .. } => Ok(()),
            Self::Static { relay_ip, bind_ip } => {
                if relay_ip.is_ipv4() != bind_ip.is_ipv4() {
                    return Err(TurnError::RelayAddressFamilyMismatch { relay_ip, bind_ip });
                }
                Ok(())
            }
            Self::Range {
                relay_ip,
                bind_ip,
                min_port,
                max_port,
                ..
            } => {
                if relay_ip.is_ipv4() != bind_ip.is_ipv4() {
                    return Err(TurnError::RelayAddressFamilyMismatch { relay_ip, bind_ip });
                }
                if min_port == 0 || max_port == 0 || min_port >= max_port {
                    return Err(TurnError::InvalidPortRange { min_port, max_port });
                }
                Ok(())
            }
        }
    }
}

/// Configuration for [`crate::TurnServer`].
#[derive(Clone)]
pub struct TurnServerConfig {
    /// UDP/TCP socket address the TURN server listens on.
    pub listen_addr: SocketAddr,
    /// Optional external/public IP advertised for the TURN listener.
    pub advertised_ip: Option<IpAddr>,
    /// Realm advertised in TURN 401/438 challenges.
    pub realm: String,
    /// Post-quantum hybrid `Secp256k1MlKem768` server keypair used for control-plane ticket encapsulation.
    pub server_kem_key: Secp256k1MlKem768SecretKey,
    /// Symmetric `ChaCha20-Poly1305` keyring used to seal and open [`crate::StatelessTurnTicket`]s.
    pub ticket_keyring: TurnTicketKeyring,
    /// Relay socket allocation strategy.
    pub relay: RelayAddressConfig,
    /// Destination IP policy enforced on relay sockets (`PublicOnly` by default).
    pub peer_policy: RelayPeerPolicy,
    /// Maximum number of active TURN nonce challenges retained concurrently.
    pub max_nonces: usize,
    /// Maximum number of active TURN relay allocations retained concurrently.
    pub max_allocations: usize,
    /// Maximum number of unclaimed [`crate::StatelessTurnTicket`] reservations retained concurrently.
    pub max_reservations: usize,
    /// Upper bound applied to unclaimed [`crate::StatelessTurnTicket`] reservation TTLs.
    pub max_reservation_ttl: Duration,
    /// Optional upper bound applied to multi-allocation `PrincipalLease` ticket TTLs
    /// (defaults to `Some(DEFAULT_MAX_LEASE_TTL)` = `24h`).
    pub max_lease_ttl: Option<Duration>,
    /// Hard maximum total session lifetime for a claimed single-use reservation allocation
    /// (defaults to [`DEFAULT_MAX_ALLOCATION_SESSION_LIFETIME`] = `24h`).
    pub max_allocation_session_lifetime: Duration,
    /// Optional interval at which `TurnServer` automatically rotates its active symmetric AEAD ticket key.
    /// Retains keys through ticket expiry and live allocations; defers rotation when all 256 IDs
    /// are retained. Explicit operator keys remain pinned for independently issued tickets.
    pub ticket_key_rotation: Option<Duration>,
    /// Maximum number of active peer IP permissions retained concurrently per allocation.
    pub max_permissions_per_allocation: usize,
    /// ChannelBind lifetime (`Duration::ZERO` uses the RFC 5766 default of 10 minutes).
    pub channel_bind_timeout: Duration,
    /// Admission policy for verified principal DIDs.
    pub admission: TurnAdmissionPolicy,
    /// Injectable clock used to validate delegation windows and ticket expiration.
    pub clock: SharedClock,
    /// Optional pluggable datagram relay factory (e.g. a multi-hop `onion::udp` session bridge).
    pub custom_relay_factory: Option<Arc<dyn TurnDatagramRelayFactory>>,
}

impl std::fmt::Debug for TurnServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnServerConfig")
            .field("listen_addr", &self.listen_addr)
            .field("advertised_ip", &self.advertised_ip)
            .field("realm", &self.realm)
            .field("server_kem_key", &"<redacted>")
            .field("ticket_keyring", &self.ticket_keyring)
            .field("relay", &self.relay)
            .field("peer_policy", &self.peer_policy)
            .field("max_nonces", &self.max_nonces)
            .field("max_allocations", &self.max_allocations)
            .field("max_reservations", &self.max_reservations)
            .field("max_reservation_ttl", &self.max_reservation_ttl)
            .field("max_lease_ttl", &self.max_lease_ttl)
            .field(
                "max_allocation_session_lifetime",
                &self.max_allocation_session_lifetime,
            )
            .field("ticket_key_rotation", &self.ticket_key_rotation)
            .field(
                "max_permissions_per_allocation",
                &self.max_permissions_per_allocation,
            )
            .field("channel_bind_timeout", &self.channel_bind_timeout)
            .field("admission", &self.admission)
            .field(
                "has_custom_relay_factory",
                &self.custom_relay_factory.is_some(),
            )
            .finish()
    }
}

impl Default for TurnServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), DEFAULT_TURN_PORT),
            advertised_ip: None,
            realm: DEFAULT_TURN_REALM.to_string(),
            server_kem_key: crate::credentials::generate_kem_secret_key_infallible(
                &mut rings_identity::utils::SystemEntropy,
            ),
            ticket_keyring: TurnTicketKeyring::random(),
            relay: RelayAddressConfig::default(),
            peer_policy: RelayPeerPolicy::PublicOnly,
            max_nonces: DEFAULT_MAX_NONCES,
            max_allocations: DEFAULT_MAX_ALLOCATIONS,
            max_reservations: DEFAULT_MAX_RESERVATIONS,
            max_reservation_ttl: DEFAULT_MAX_RESERVATION_TTL,
            max_lease_ttl: Some(DEFAULT_MAX_LEASE_TTL),
            max_allocation_session_lifetime: DEFAULT_MAX_ALLOCATION_SESSION_LIFETIME,
            ticket_key_rotation: None,
            max_permissions_per_allocation: DEFAULT_MAX_PERMISSIONS_PER_ALLOCATION,
            channel_bind_timeout: Duration::ZERO,
            admission: TurnAdmissionPolicy::default(),
            clock: Arc::new(SystemClock),
            custom_relay_factory: None,
        }
    }
}

impl TurnServerConfig {
    /// Create a loopback TURN server configuration bound to an ephemeral port (`127.0.0.1:0`),
    /// suitable for local testing and in-process integration tests.
    pub fn loopback_ephemeral() -> Self {
        let localhost = IpAddr::V4(Ipv4Addr::LOCALHOST);
        Self {
            listen_addr: SocketAddr::new(localhost, 0),
            advertised_ip: None,
            realm: DEFAULT_TURN_REALM.to_string(),
            server_kem_key: crate::credentials::generate_kem_secret_key_infallible(
                &mut rings_identity::utils::SystemEntropy,
            ),
            ticket_keyring: TurnTicketKeyring::random(),
            relay: RelayAddressConfig::Static {
                relay_ip: localhost,
                bind_ip: localhost,
            },
            peer_policy: RelayPeerPolicy::AllowLocalAndPrivate,
            max_nonces: DEFAULT_MAX_NONCES,
            max_allocations: DEFAULT_MAX_ALLOCATIONS,
            max_reservations: DEFAULT_MAX_RESERVATIONS,
            max_reservation_ttl: DEFAULT_MAX_RESERVATION_TTL,
            max_lease_ttl: Some(DEFAULT_MAX_LEASE_TTL),
            max_allocation_session_lifetime: DEFAULT_MAX_ALLOCATION_SESSION_LIFETIME,
            ticket_key_rotation: None,
            max_permissions_per_allocation: DEFAULT_MAX_PERMISSIONS_PER_ALLOCATION,
            channel_bind_timeout: Duration::ZERO,
            admission: TurnAdmissionPolicy::AllowAnyDelegation,
            clock: Arc::new(SystemClock),
            custom_relay_factory: None,
        }
    }
}
