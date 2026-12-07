//! Extensible transport parameter contracts and TURN credential provisioning modes (#1291, #1403).

use std::any::Any;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::RwLock;

use rings_core::delegation::DelegateeKey;
use rings_core::ecc::keys::SigningSecretKey;
use rings_runtime::MaybeSendSync;
use rings_transport::core::transport::SharedTransport;
use rings_transport::network_config::TransportNetworkConfig;
use rings_transport::network_config::UdpPortRange;
use rings_turn::TurnTicketMinter;
use serde::Deserialize;
use serde::Serialize;

use super::parse_udp_port_range;
use crate::error::Error;
use crate::error::Result;

/// Infallible phase-2 commit closure returned by
/// [`NodeNetworkParameters::prepare_session_key_rotation`].
///
/// Executed synchronously after all phase-1 validations and durable key persistence succeed, so
/// committing the prepared session credentials in memory cannot fail or require rollback.
pub type SessionRotationCommit = Box<dyn FnOnce()>;

/// Factory closure converting a deserialized `params` JSON value from a [`NetworkConfigDescriptor`]
/// into a validated [`NodeNetworkParameters`] instance.
pub type NetworkParametersFactory =
    Arc<dyn Fn(&serde_json::Value) -> Result<Arc<dyn NodeNetworkParameters>> + Send + Sync>;

/// Returns an empty JSON object used as the default `params` for a [`NetworkConfigDescriptor`].
fn default_empty_network_params() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

/// Serde-extensible tagged network configuration descriptor (#1291).
///
/// Allows native `config.yaml`, [`super::ProcessorConfigSerialized`], FFI, and browser WASM
/// serialized configurations to instantiate any registered [`NodeNetworkParameters`] backend
/// (`"webrtc"`, `"dummy"`, or embedder-registered custom media such as `"quic"`, `"ble"`, or
/// `"packet-radio"`) without modifying `rings-node`'s configuration structs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfigDescriptor {
    /// Registered transport backend kind identifier (for example `"webrtc"` or `"quic"`).
    pub kind: String,
    /// Backend-specific configuration object decoded by the registered factory.
    #[serde(default = "default_empty_network_params")]
    pub params: serde_json::Value,
}

/// Explicit TURN credential provisioning mode for WebRTC network parameters (#1291, #1403).
#[derive(Clone, Debug, Default)]
pub enum TurnCredentialMode {
    /// Default pre-issued mode: uses standard `stun://...` and pre-issued
    /// `turn://tkt-...:<credential>@host:port` URLs directly, failing closed if an unexchanged
    /// `?kem=` template or removed classical `?pubkey=` query parameter is supplied without a
    /// control-plane [`TurnTicketMinter`].
    #[default]
    PreIssued,
    /// Session-scoped control-plane ticket mode: exchanges `?kem=` TURN URLs via `minter` using
    /// the active [`DelegateeKey`] and rotates TURN tickets in lockstep whenever
    /// `renew_delegatee_key` commits.
    Delegatee(Arc<dyn TurnTicketMinter>),
    /// Static account-scoped control-plane ticket mode: exchanges `?kem=` TURN URLs once at
    /// startup via `minter` using a non-expiring [`SigningSecretKey`] (`Did` / `Account`) and
    /// leaves credentials unchanged across session-key rotations.
    ///
    /// Note: `Delegatee`- and `Account`-mode [`WebrtcNetworkParameters`] intentionally return
    /// `None` from [`NodeNetworkParameters::to_network_descriptor`] because programmatic ticket
    /// minters and long-lived account secret keys are not serialized into
    /// [`super::ProcessorConfigSerialized`] documents.
    Account {
        /// Control-plane ticket minter exchanging `Secp256k1MlKem768` capsules for AEAD tickets.
        minter: Arc<dyn TurnTicketMinter>,
        /// Long-lived account signing key.
        account_key: Arc<SigningSecretKey>,
    },
}

/// Validate a pre-issued ICE/STUN/TURN specification when no control-plane [`TurnTicketMinter`] is
/// attached, failing closed on malformed or unexchanged `?kem=` templates and removed `?pubkey=`
/// query parameters.
fn validate_preissued_ice_servers(spec: &str) -> Result<String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    for entry in trimmed.split(';') {
        let entry = entry.trim();
        if rings_turn::has_legacy_turn_pubkey_query_param(entry) {
            return Err(Error::InvalidConfig(format!(
                "legacy classical ?pubkey= TURN parameter is unsupported in '{entry}'; acquire a StatelessTurnTicket via turn.ticket or ?kem="
            )));
        }
        if rings_turn::has_turn_kem_query_param(entry)
            || rings_turn::extract_turn_server_kem_pubkey(entry).is_some()
        {
            return Err(Error::InvalidConfig(format!(
                "unexchanged TURN ?kem= template '{entry}' requires control-plane ticket issuance (turn.ticket or TurnCredentialMode::Delegatee / Account)"
            )));
        }
    }
    Ok(trimmed.to_string())
}

/// Exchange session-scoped `?kem=` TURN templates via `minter` using `delegatee_key`.
fn derive_session_ice_servers(
    spec: &str,
    minter: &dyn TurnTicketMinter,
    delegatee_key: &DelegateeKey,
) -> Result<String> {
    minter
        .issue_ice_servers(delegatee_key, spec)
        .map_err(Error::CoreError)
}

/// Exchange static account-scoped `?kem=` TURN templates via `minter` using `account_key`.
fn derive_account_ice_servers(
    spec: &str,
    minter: &dyn TurnTicketMinter,
    account_key: &SigningSecretKey,
) -> Result<String> {
    minter
        .issue_ice_servers(account_key, spec)
        .map_err(Error::CoreError)
}

/// Instantiates the platform's built-in transport (or dummy transport when enabled) using `signed_credentials`.
fn instantiate_builtin_transport(
    config: &TransportNetworkConfig,
    signed_credentials: &str,
) -> Result<SharedTransport> {
    #[cfg(all(feature = "dummy", not(target_family = "wasm")))]
    {
        config
            .try_build_dummy_transport(Some(signed_credentials))
            .map_err(|err| Error::InvalidConfig(err.to_string()))
    }
    #[cfg(not(all(feature = "dummy", not(target_family = "wasm"))))]
    {
        config
            .try_build_shared_transport(Some(signed_credentials))
            .map_err(|err| Error::InvalidConfig(err.to_string()))
    }
}

/// Trait defining the network parameters that customize and instantiate a node's transport (#1291).
///
/// From first principles, every interaction between a node (`Processor`, `ProcessorBuilder`,
/// `ProcessorConfig`) and its network parameters reduces to three orthogonal operations plus
/// optional config-descriptor projection:
/// 1. **Transport instantiation** ([`build_transport`](Self::build_transport)): validates the
///    medium's parameters (failing closed on malformed configuration) and constructs a
///    [`SharedTransport`] bound to the node's initial [`DelegateeKey`].
/// 2. **Advertised locator hint** ([`endpoint_hint`](Self::endpoint_hint)): returns an optional
///    external locator published in the node's online presence descriptor (`None` by default for
///    proximity ad-hoc media such as packet radio, Bluetooth ad-hoc, ultrasonic ad-hoc, or
///    unaddressed client nodes).
/// 3. **Two-phase session-key rotation**
///    ([`prepare_session_key_rotation`](Self::prepare_session_key_rotation)): phase 1 validates and
///    prepares any session-bound transport credentials **without mutating** `transport`, returning
///    an infallible [`SessionRotationCommit`] closure that phase 2 executes only after all pure
///    validations and durable disk persistence succeed.
pub trait NodeNetworkParameters: Any + fmt::Debug + MaybeSendSync {
    /// Validate these network parameters and instantiate a [`SharedTransport`] bound to
    /// `delegatee_key`.
    fn build_transport(&self, delegatee_key: &DelegateeKey) -> Result<SharedTransport>;

    /// Return the external endpoint or locator hint advertised in the node's online presence
    /// descriptor, if any.
    ///
    /// Defaults to `None` (appropriate for proximity ad-hoc media or nodes without a public locator).
    fn endpoint_hint(&self) -> Option<&str> {
        None
    }

    /// Phase 1 of two-phase session-key rotation: derive and validate transport state for
    /// `next_key` **without mutating** `transport`, returning an infallible phase-2 commit closure.
    ///
    /// # Concurrency & Lock-Ordering Contract
    ///
    /// Both `prepare_session_key_rotation` and the returned [`SessionRotationCommit`] closure run
    /// synchronously while `Processor`'s internal `SessionKeyRing` write lock is held:
    /// - Implementations **must** remain synchronous and non-blocking (never awaiting network I/O).
    /// - Implementations **must not** re-enter `Processor` methods that read or write the session
    ///   key ring (such as `Processor::signing_horizon` or `Processor::renew_delegatee_key`).
    /// - Phase 1 (`prepare_session_key_rotation`) **must not** mutate `transport` before returning,
    ///   and Phase 2 (`SessionRotationCommit`) **must** be infallible.
    ///
    /// Defaults to an empty no-op commit closure for media whose link layer does not carry
    /// session-signed credentials.
    fn prepare_session_key_rotation(
        &self,
        _transport: &SharedTransport,
        _next_key: &DelegateeKey,
    ) -> Result<SessionRotationCommit> {
        Ok(Box::new(|| {}))
    }

    /// Project these network parameters into a tagged [`NetworkConfigDescriptor`] for lossless
    /// serialization into [`super::ProcessorConfigSerialized`], returning `None` if this parameter
    /// type is purely programmatic.
    fn to_network_descriptor(&self) -> Option<NetworkConfigDescriptor> {
        None
    }
}

/// Implementation of [`NodeNetworkParameters`] for the built-in [`TransportNetworkConfig`].
impl NodeNetworkParameters for TransportNetworkConfig {
    /// Validate pre-issued ICE/STUN/TURN URLs and construct the platform's [`SharedTransport`],
    /// failing closed if any URL is malformed or carries an unexchanged `?kem=` template.
    fn build_transport(&self, _delegatee_key: &DelegateeKey) -> Result<SharedTransport> {
        let validated = validate_preissued_ice_servers(self.traversal_servers())?;
        instantiate_builtin_transport(self, &validated)
    }

    /// Return the configured external endpoint hint, if any.
    fn endpoint_hint(&self) -> Option<&str> {
        TransportNetworkConfig::endpoint_hint(self)
    }

    /// Re-validate pre-issued traversal servers on rotation and return an infallible phase-2 commit
    /// closure.
    fn prepare_session_key_rotation(
        &self,
        transport: &SharedTransport,
        _next_key: &DelegateeKey,
    ) -> Result<SessionRotationCommit> {
        let validated = validate_preissued_ice_servers(self.traversal_servers())?;
        TransportNetworkConfig::prepare_ice_server_rotation(transport, validated)
            .map_err(|err| Error::InvalidConfig(err.to_string()))
    }
}

/// Built-in WebRTC network parameters pairing [`TransportNetworkConfig`] with an explicit
/// [`TurnCredentialMode`] (`PreIssued` by default, `Delegatee(minter)` for rotating session
/// tickets, or `Account { minter, account_key }` for static account tickets).
#[derive(Clone, Debug)]
pub struct WebrtcNetworkParameters {
    /// Underlying ICE/TURN and UDP port-range transport configuration.
    config: TransportNetworkConfig,
    /// Provisioning mode used for TURN credentials.
    credential_mode: TurnCredentialMode,
}

impl WebrtcNetworkParameters {
    /// Create [`WebrtcNetworkParameters`] using default [`TurnCredentialMode::PreIssued`].
    pub const fn new(config: TransportNetworkConfig) -> Self {
        Self {
            config,
            credential_mode: TurnCredentialMode::PreIssued,
        }
    }

    /// Override the [`TurnCredentialMode`] used to resolve `?kem=` TURN server URLs.
    pub fn with_credential_mode(mut self, credential_mode: TurnCredentialMode) -> Self {
        self.credential_mode = credential_mode;
        self
    }

    /// Borrow the underlying [`TransportNetworkConfig`].
    pub const fn transport_config(&self) -> &TransportNetworkConfig {
        &self.config
    }

    /// Return the configured [`TurnCredentialMode`].
    pub const fn credential_mode(&self) -> &TurnCredentialMode {
        &self.credential_mode
    }
}

impl NodeNetworkParameters for WebrtcNetworkParameters {
    fn build_transport(&self, delegatee_key: &DelegateeKey) -> Result<SharedTransport> {
        let signed = match &self.credential_mode {
            TurnCredentialMode::PreIssued => {
                validate_preissued_ice_servers(self.config.traversal_servers())?
            }
            TurnCredentialMode::Delegatee(minter) => derive_session_ice_servers(
                self.config.traversal_servers(),
                minter.as_ref(),
                delegatee_key,
            )?,
            TurnCredentialMode::Account {
                minter,
                account_key,
            } => derive_account_ice_servers(
                self.config.traversal_servers(),
                minter.as_ref(),
                account_key,
            )?,
        };
        instantiate_builtin_transport(&self.config, &signed)
    }

    fn endpoint_hint(&self) -> Option<&str> {
        self.config.endpoint_hint()
    }

    fn prepare_session_key_rotation(
        &self,
        transport: &SharedTransport,
        next_key: &DelegateeKey,
    ) -> Result<SessionRotationCommit> {
        match &self.credential_mode {
            TurnCredentialMode::PreIssued => self
                .config
                .prepare_session_key_rotation(transport, next_key),
            TurnCredentialMode::Delegatee(minter) => {
                let signed = derive_session_ice_servers(
                    self.config.traversal_servers(),
                    minter.as_ref(),
                    next_key,
                )?;
                TransportNetworkConfig::prepare_ice_server_rotation(transport, signed)
                    .map_err(|err| Error::InvalidConfig(err.to_string()))
            }
            TurnCredentialMode::Account { .. } => Ok(Box::new(|| {})),
        }
    }

    fn to_network_descriptor(&self) -> Option<NetworkConfigDescriptor> {
        match &self.credential_mode {
            TurnCredentialMode::PreIssued => Some(webrtc_descriptor_from_config(&self.config)),
            TurnCredentialMode::Delegatee(_) | TurnCredentialMode::Account { .. } => None,
        }
    }
}

/// Serialized parameter payload for the built-in `"webrtc"` (and `"dummy"`) network descriptor.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WebrtcDescriptorParams {
    /// Semicolon-separated ICE/STUN/TURN server URLs.
    #[serde(default)]
    ice_servers: String,
    /// Optional external IP or hostname advertised to peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    external_address: Option<String>,
    /// Optional inclusive lower bound of the WebRTC UDP port range.
    #[serde(
        default,
        alias = "webrtc_udp_port_min",
        skip_serializing_if = "Option::is_none"
    )]
    udp_port_min: Option<u16>,
    /// Optional inclusive upper bound of the WebRTC UDP port range.
    #[serde(
        default,
        alias = "webrtc_udp_port_max",
        skip_serializing_if = "Option::is_none"
    )]
    udp_port_max: Option<u16>,
}

/// Converts a [`TransportNetworkConfig`] into a `"webrtc"` [`NetworkConfigDescriptor`].
fn webrtc_descriptor_from_config(config: &TransportNetworkConfig) -> NetworkConfigDescriptor {
    let range = config.udp_port_range();
    let params = serde_json::to_value(WebrtcDescriptorParams {
        ice_servers: config.traversal_servers().to_owned(),
        external_address: config.endpoint_hint().map(str::to_owned),
        udp_port_min: range.map(UdpPortRange::min),
        udp_port_max: range.map(UdpPortRange::max),
    })
    .unwrap_or_else(|_| default_empty_network_params());
    NetworkConfigDescriptor {
        kind: "webrtc".to_string(),
        params,
    }
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
/// In-memory dummy transport parameters used in controlled processor tests.
#[derive(Clone, Debug)]
struct DummyNetworkParameters {
    /// Underlying transport network configuration.
    config: TransportNetworkConfig,
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
impl NodeNetworkParameters for DummyNetworkParameters {
    fn build_transport(&self, _delegatee_key: &DelegateeKey) -> Result<SharedTransport> {
        let validated = validate_preissued_ice_servers(self.config.traversal_servers())?;
        self.config
            .try_build_dummy_transport(Some(&validated))
            .map_err(|err| Error::InvalidConfig(err.to_string()))
    }

    fn endpoint_hint(&self) -> Option<&str> {
        self.config.endpoint_hint()
    }

    fn prepare_session_key_rotation(
        &self,
        transport: &SharedTransport,
        _next_key: &DelegateeKey,
    ) -> Result<SessionRotationCommit> {
        let validated = validate_preissued_ice_servers(self.config.traversal_servers())?;
        TransportNetworkConfig::prepare_ice_server_rotation(transport, validated)
            .map_err(|err| Error::InvalidConfig(err.to_string()))
    }

    fn to_network_descriptor(&self) -> Option<NetworkConfigDescriptor> {
        let mut desc = webrtc_descriptor_from_config(&self.config);
        desc.kind = "dummy".to_string();
        Some(desc)
    }
}

/// Returns the process-global registry mapping transport kind names to parameter factories.
fn network_transport_registry() -> &'static RwLock<BTreeMap<String, NetworkParametersFactory>> {
    static REGISTRY: OnceLock<RwLock<BTreeMap<String, NetworkParametersFactory>>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut map: BTreeMap<String, NetworkParametersFactory> = BTreeMap::new();
        map.insert(
            "webrtc".to_string(),
            Arc::new(|params| {
                let decoded: WebrtcDescriptorParams = serde_json::from_value(params.clone())
                    .map_err(|err| {
                        Error::InvalidConfig(format!("invalid 'webrtc' network params: {err}"))
                    })?;
                let range = parse_udp_port_range(decoded.udp_port_min, decoded.udp_port_max)?;
                Ok(Arc::new(WebrtcNetworkParameters::new(
                    TransportNetworkConfig::new(
                        decoded.ice_servers,
                        decoded.external_address,
                        range,
                    ),
                )))
            }),
        );
        #[cfg(all(feature = "dummy", not(target_family = "wasm")))]
        map.insert(
            "dummy".to_string(),
            Arc::new(|params| {
                let decoded: WebrtcDescriptorParams = serde_json::from_value(params.clone())
                    .map_err(|err| {
                        Error::InvalidConfig(format!("invalid 'dummy' network params: {err}"))
                    })?;
                let range = parse_udp_port_range(decoded.udp_port_min, decoded.udp_port_max)?;
                Ok(Arc::new(DummyNetworkParameters {
                    config: TransportNetworkConfig::new(
                        decoded.ice_servers,
                        decoded.external_address,
                        range,
                    ),
                }))
            }),
        );
        RwLock::new(map)
    })
}

/// Register a custom [`NodeNetworkParameters`] factory under `kind` so native `config.yaml`,
/// [`super::ProcessorConfigSerialized`], FFI, and browser WASM serialized configurations can
/// instantiate `network: { kind: "<kind>", params: { ... } }` (#1291).
///
/// Built-in transport kinds (`"webrtc"` and `"dummy"`) are reserved and cannot be overwritten,
/// and duplicate registrations for an already-registered custom `kind` fail with
/// [`Error::InvalidConfig`] rather than silently hijacking an existing factory.
pub fn register_network_transport_factory<F>(kind: impl Into<String>, factory: F) -> Result<()>
where F: Fn(&serde_json::Value) -> Result<Arc<dyn NodeNetworkParameters>> + Send + Sync + 'static {
    let kind = kind.into();
    let normalized = kind.trim();
    if normalized.is_empty() {
        return Err(Error::InvalidConfig(
            "network transport kind must not be empty".to_string(),
        ));
    }
    if matches!(normalized, "webrtc" | "dummy") {
        return Err(Error::InvalidConfig(format!(
            "cannot overwrite reserved built-in network transport kind '{normalized}'"
        )));
    }
    let mut guard = network_transport_registry()
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    match guard.entry(normalized.to_owned()) {
        std::collections::btree_map::Entry::Occupied(_) => Err(Error::InvalidConfig(format!(
            "network transport kind '{normalized}' is already registered"
        ))),
        std::collections::btree_map::Entry::Vacant(vacant) => {
            vacant.insert(Arc::new(factory));
            Ok(())
        }
    }
}

/// Resolve a deserialized [`NetworkConfigDescriptor`] into a concrete [`NodeNetworkParameters`]
/// instance via the process-wide transport registry.
pub fn resolve_network_config_descriptor(
    descriptor: &NetworkConfigDescriptor,
) -> Result<Arc<dyn NodeNetworkParameters>> {
    let kind = descriptor.kind.trim();
    let factory = network_transport_registry()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(kind)
        .cloned()
        .ok_or_else(|| Error::InvalidConfig(format!("unknown network transport kind '{kind}'")))?;
    factory(&descriptor.params)
}
