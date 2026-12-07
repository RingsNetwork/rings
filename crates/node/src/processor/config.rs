mod network_params;

use std::any::Any;

pub use network_params::register_network_transport_factory;
pub use network_params::resolve_network_config_descriptor;
pub use network_params::NetworkConfigDescriptor;
pub use network_params::NetworkParametersFactory;
pub use network_params::NodeNetworkParameters;
pub use network_params::SessionRotationCommit;
pub use network_params::TurnCredentialMode;
pub use network_params::WebrtcNetworkParameters;
use rings_core::dht::default_storage_virtual_positions_per_owner;
use rings_core::dht::VirtualNodeConfig;
use rings_core::dht::DEFAULT_STORAGE_VIRTUAL_POSITIONS_PER_OWNER;
use rings_core::dht::MAX_STORAGE_VIRTUAL_POSITIONS_PER_OWNER;
use rings_core::utils::SharedClock;
use rings_core::utils::SystemClock;
pub use rings_transport::network_config::TransportNetworkConfig;
pub use rings_transport::network_config::UdpPortRange;
pub use rings_transport::network_config::UdpPortRangeError;

use super::*;
use crate::remote_endpoint::RemoteRpcProxy;

/// [`NodeConfig`] (aliased as [`ProcessorConfig`]) is usually serialized as JSON or YAML.
/// [`NodeBuilder::from_config`](super::NodeBuilder::from_config) initializes a builder from a
/// validated [`NodeConfig`].
#[derive(Clone, Debug)]
#[cfg_attr(
    target_family = "wasm",
    wasm_bindgen::prelude::wasm_bindgen(js_name = ProcessorConfig)
)]
pub struct NodeConfig {
    /// The network_id is used to distinguish different networks.
    /// Use 1 for main network.
    pub(in crate::processor) network_id: u32,
    /// Abstract network parameters customizing the transport layer (#1291).
    pub(in crate::processor) network_parameters: Arc<dyn NodeNetworkParameters>,
    /// [DelegateeKey].
    pub(in crate::processor) delegatee_key: DelegateeKey,
    /// Stabilization interval.
    pub(in crate::processor) stabilize_interval: Duration,
    /// Online-node registry heartbeat interval.
    pub(in crate::processor) online_node_heartbeat_interval: Duration,
    /// Online-node registry descriptor TTL.
    pub(in crate::processor) online_node_ttl: Duration,
    /// Runtime family advertised in the online-node registry.
    pub(in crate::processor) online_node_type: OnlineNodeType,
    /// Whether listen() advertises this node's presence.
    pub(in crate::processor) advertise_presence: bool,
    /// Storage-only virtual positions derived per physical peer.
    pub(in crate::processor) dht_virtual_nodes: u16,
    /// Runtime-local final-destination quotas keyed by verified origin and logical lane.
    pub(in crate::processor) origin_quota: OriginQuotaConfig,
    /// Onion symbols this process registers (#834 D2).
    pub(in crate::processor) onion_role: OnionRole<OnionExitOffer>,
    /// Onion-exit registry heartbeat interval.
    pub(in crate::processor) onion_exit_heartbeat_interval: Duration,
    /// Onion-exit registry descriptor TTL.
    pub(in crate::processor) onion_exit_ttl: Duration,
    /// Optional HTTP(S) proxy for remote JSON-RPC endpoints on native targets.
    pub(crate) remote_rpc_proxy: Option<RemoteRpcProxy>,
    /// Epoch clock capability injected into this node's runtime subsystems.
    pub(in crate::processor) clock: SharedClock,
}

/// Compatibility alias for [`NodeConfig`].
pub type ProcessorConfig = NodeConfig;

#[cfg_attr(
    target_family = "wasm",
    wasm_bindgen::prelude::wasm_bindgen(js_class = ProcessorConfig)
)]
impl NodeConfig {
    /// Creates a new `NodeConfig` instance without an external endpoint hint.
    pub fn new(
        network_id: u32,
        traversal_servers: String,
        delegatee_key: DelegateeKey,
        stabilize_interval: u64,
    ) -> Self {
        Self {
            network_id,
            network_parameters: Arc::new(TransportNetworkConfig::new(
                traversal_servers,
                None,
                None,
            )),
            delegatee_key,
            stabilize_interval: Duration::from_secs(stabilize_interval),
            online_node_heartbeat_interval: Duration::from_secs(
                default_online_node_heartbeat_interval_secs(),
            ),
            online_node_ttl: Duration::from_secs(default_online_node_ttl_secs()),
            online_node_type: default_online_node_type(),
            advertise_presence: default_advertise_presence(),
            dht_virtual_nodes: DEFAULT_STORAGE_VIRTUAL_POSITIONS_PER_OWNER,
            origin_quota: OriginQuotaConfig::default(),
            onion_role: OnionRole::Client,
            onion_exit_heartbeat_interval: Duration::from_secs(
                default_onion_exit_heartbeat_interval_secs(),
            ),
            onion_exit_ttl: Duration::from_secs(default_onion_exit_ttl_secs()),
            remote_rpc_proxy: None,
            clock: Arc::new(SystemClock),
        }
    }

    /// Return associated [DelegateeKey].
    pub fn delegatee_key(&self) -> DelegateeKey {
        self.delegatee_key.clone()
    }

    /// Return the overlay this node joins.
    pub fn network_id(&self) -> u32 {
        self.network_id
    }

    /// Sets storage-only virtual positions derived per physical peer.
    ///
    /// Serialized configs reject values above
    /// [`MAX_STORAGE_VIRTUAL_POSITIONS_PER_OWNER`]. This setter is infallible
    /// for direct programmatic use; the core swarm builder normalizes the value
    /// once before storage ownership and protocol advertisement are created.
    pub fn dht_virtual_nodes(mut self, positions_per_peer: u16) -> Self {
        self.dht_virtual_nodes = positions_per_peer;
        self
    }

    /// Enable or disable onion relay advertisement on this node.
    ///
    /// When enabling relay while currently `Client`, upgrades the role to `Relay`; when disabling
    /// relay, resets the role to `Client`.
    pub fn advertise_onion_relay(mut self, enabled: bool) -> Self {
        self.onion_role = match (enabled, self.onion_role) {
            (true, OnionRole::Client) => OnionRole::Relay,
            (true, role) => role,
            (false, _) => OnionRole::Client,
        };
        self
    }
}

impl NodeConfig {
    /// Override the runtime family advertised in the online-node registry.
    pub fn online_node_type(mut self, node_type: OnlineNodeType) -> Self {
        self.online_node_type = node_type;
        self
    }

    /// Return the configured [`NodeNetworkParameters`].
    pub fn network_parameters(&self) -> &Arc<dyn NodeNetworkParameters> {
        &self.network_parameters
    }

    /// Inject custom [`NodeNetworkParameters`] to customize the transport layer (#1291).
    pub fn with_network_parameters<P>(mut self, params: P) -> Self
    where P: NodeNetworkParameters + 'static {
        self.network_parameters = Arc::new(params);
        self
    }

    /// Returns the validated local UDP port range when configured on a built-in UDP-capable
    /// transport (`TransportNetworkConfig` or `WebrtcNetworkParameters`), or `None` when no port
    /// range is set or when custom [`NodeNetworkParameters`] are injected (custom media manage
    /// their own local socket or radio channel allocation internally).
    pub fn udp_port_range(&self) -> Option<UdpPortRange> {
        let any = self.network_parameters.as_ref() as &dyn Any;
        if let Some(cfg) = any.downcast_ref::<TransportNetworkConfig>() {
            return cfg.udp_port_range();
        }
        if let Some(webrtc) = any.downcast_ref::<WebrtcNetworkParameters>() {
            return webrtc.transport_config().udp_port_range();
        }
        None
    }

    /// The longer heartbeat of the two registries this node publishes, online nodes and onion
    /// exits: the pause after which each of its registrations is published again.
    pub fn registry_heartbeat_interval(&self) -> Duration {
        self.online_node_heartbeat_interval
            .max(self.onion_exit_heartbeat_interval)
    }

    /// Sets the onion symbols this process registers (#834 D2).
    pub fn onion_role(mut self, role: OnionRole<OnionExitOffer>) -> Self {
        self.onion_role = role;
        self
    }

    /// Validate this config's onion role ([`validate_onion_role_config`]) before any runtime
    /// effect, as the builder does at build time.
    #[cfg(all(feature = "browser", target_family = "wasm"))]
    pub(crate) fn validate_onion_role(&self) -> Result<()> {
        validate_onion_role_config(self.advertise_presence, &self.onion_role)
    }

    /// Sets runtime-local final-destination quotas keyed by verified origin and logical lane.
    pub fn origin_quota(mut self, config: OriginQuotaConfig) -> Self {
        self.origin_quota = config;
        self
    }

    /// Route native remote JSON-RPC requests (`nodeDid`, `answerOffer`, `acceptAnswer`) through
    /// `proxy` instead of connecting directly.
    pub fn remote_rpc_proxy(mut self, proxy: RemoteRpcProxy) -> Self {
        self.remote_rpc_proxy = Some(proxy);
        self
    }

    /// Return the [`SharedClock`] capability configured for this node.
    pub fn clock(&self) -> &SharedClock {
        &self.clock
    }

    /// Inject a custom [`SharedClock`] capability for deterministic node time.
    pub fn with_clock(mut self, clock: SharedClock) -> Self {
        self.clock = clock;
        self
    }
}

impl FromStr for NodeConfig {
    type Err = Error;
    /// Reveal config from serialized string (with YAML error source snippets disabled so secret
    /// `delegatee_key` lines are never echoed in formatted error messages).
    fn from_str(ser: &str) -> Result<Self> {
        let mut options = serde_saphyr::Options::default();
        options.with_snippet = false;
        Ok(serde_saphyr::from_str_with_options::<NodeConfig>(
            ser, options,
        )?)
    }
}

/// [`NodeConfigSerialized`] (aliased as [`ProcessorConfigSerialized`]) is the serialized form of
/// [`NodeConfig`], storing the dumped string representation of the [`DelegateeKey`].
#[derive(Serialize, Deserialize, Clone)]
#[cfg_attr(
    target_family = "wasm",
    wasm_bindgen::prelude::wasm_bindgen(js_name = ProcessorConfigSerialized)
)]
pub struct NodeConfigSerialized {
    /// The network_id is used to distinguish different networks.
    /// Use 1 for main network.
    pub(crate) network_id: u32,
    /// Traversal/relay server specification string (serialized under the `ice_servers` key for
    /// config file compatibility; defaults to empty when `network` selects a non-ICE transport).
    #[serde(default)]
    pub(crate) ice_servers: String,
    /// Optional external endpoint locator advertised by this node.
    #[serde(default)]
    pub(crate) external_address: Option<String>,
    /// Inclusive lower local UDP port bound.
    #[serde(default, alias = "webrtc_udp_port_min")]
    pub(crate) udp_port_min: Option<u16>,
    /// Inclusive upper local UDP port bound.
    #[serde(default, alias = "webrtc_udp_port_max")]
    pub(crate) udp_port_max: Option<u16>,
    /// Optional serde-extensible tagged transport descriptor (`{ kind, params }`).
    /// When present, overrides the legacy `ice_servers` / `external_address` / `udp_port_*`
    /// WebRTC fields and resolves through [`resolve_network_config_descriptor`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) network: Option<NetworkConfigDescriptor>,
    /// A string representing the dumped `DelegateeKey`.
    pub(crate) delegatee_key: String,
    /// An unsigned integer representing the stabilization interval in seconds.
    pub(crate) stabilize_interval: u64,
    /// Online-node registry heartbeat interval in seconds.
    #[serde(default = "default_online_node_heartbeat_interval_secs")]
    pub(crate) online_node_heartbeat_interval_secs: u64,
    /// Online-node registry descriptor TTL in seconds.
    #[serde(default = "default_online_node_ttl_secs")]
    pub(crate) online_node_ttl_secs: u64,
    /// Runtime family advertised in the online-node registry.
    #[serde(default = "default_online_node_type")]
    pub(crate) online_node_type: OnlineNodeType,
    /// Whether listen() advertises this node's presence.
    #[serde(default = "default_advertise_presence")]
    pub(crate) advertise_presence: bool,
    /// Storage-only virtual positions derived per physical peer.
    #[serde(default = "default_storage_virtual_positions_per_owner")]
    pub(crate) dht_virtual_nodes: u16,
    /// Runtime-local final-destination quotas keyed by verified origin and logical lane.
    #[serde(default)]
    pub(crate) origin_quota: OriginQuotaConfig,
    /// Whether listen() advertises onion relay capability.
    #[serde(default = "default_advertise_onion_relay")]
    pub(crate) advertise_onion_relay: bool,
    /// Whether listen() publishes an onion-exit descriptor.
    #[serde(default = "default_advertise_onion_exit")]
    pub(crate) advertise_onion_exit: bool,
    /// Onion-exit registry heartbeat interval in seconds.
    #[serde(default = "default_onion_exit_heartbeat_interval_secs")]
    pub(crate) onion_exit_heartbeat_interval_secs: u64,
    /// Onion-exit registry descriptor TTL in seconds.
    #[serde(default = "default_onion_exit_ttl_secs")]
    pub(crate) onion_exit_ttl_secs: u64,
    /// Exit services advertised by this node.
    #[serde(default = "default_onion_exit_services")]
    pub(crate) onion_exit_services: Vec<OnionServiceName>,
    /// Exit policy advertised by this node.
    #[serde(default = "default_onion_exit_policy")]
    pub(crate) onion_exit_policy: OnionExitPolicy,
    /// Optional intermediate `invoke` offer advertised by this node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) onion_invoke_offer: Option<crate::onion::OnionInvokeOffer>,
    /// Optional HTTP(S) proxy URL for remote JSON-RPC endpoints on native targets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote_rpc_proxy_url: Option<String>,
}

/// Compatibility alias for [`NodeConfigSerialized`].
pub type ProcessorConfigSerialized = NodeConfigSerialized;

/// Parses an optional `(min, max)` UDP port pair, rejecting half-specified or inverted ranges.
pub(crate) fn parse_udp_port_range(
    min: Option<u16>,
    max: Option<u16>,
) -> Result<Option<UdpPortRange>> {
    match (min, max) {
        (None, None) => Ok(None),
        (Some(min), Some(max)) => UdpPortRange::new(min, max).map(Some).map_err(Error::from),
        (min, max) => Err(Error::IncompleteUdpPortRange { min, max }),
    }
}

/// Validates that `positions_per_peer` does not exceed the DHT virtual-node limit per owner.
pub(in crate::processor) fn validate_dht_virtual_nodes(positions_per_peer: u16) -> Result<()> {
    if VirtualNodeConfig::positions_per_owner_within_limit(positions_per_peer) {
        return Ok(());
    }

    Err(Error::InvalidConfig(format!(
        "dht_virtual_nodes {positions_per_peer} exceeds maximum {MAX_STORAGE_VIRTUAL_POSITIONS_PER_OWNER}"
    )))
}

/// Validate that the onion role can be published and served.
///
/// - `relay ∈ Σ_n ⇒ advertise_presence`, because the relay registration lives in the online-node
///   descriptor.
/// - Every offered exit service is one this node's runtime interprets
///   ([`OnionExitOffer::uninterpretable_service`]), so no descriptor names a service the node
///   cannot evaluate.
///
/// `Σ_n ≠ ∅ ⇒ relay ∈ Σ_n` needs no check: [`OnionRole`] has no rung that registers a symbol
/// without `relay`.
pub(in crate::processor) fn validate_onion_role_config(
    advertise_presence: bool,
    onion_role: &OnionRole<OnionExitOffer>,
) -> Result<()> {
    if let Some(service) = onion_role
        .exit()
        .and_then(OnionExitOffer::uninterpretable_service)
    {
        return Err(Error::UninterpretableOnionService {
            service: service.clone(),
        });
    }
    #[cfg(rings_browser)]
    if let Some(offer) = onion_role.exit() {
        offer.policy().validate_browser_targets()?;
    }
    if onion_role.registers_relay() && !advertise_presence {
        return Err(Error::InvalidConfig(
            "advertise_onion_relay requires advertise_presence because relay capability is published in online-node descriptors"
                .to_string(),
        ));
    }
    Ok(())
}

impl TryFrom<NodeConfig> for NodeConfigSerialized {
    type Error = Error;
    fn try_from(ins: NodeConfig) -> Result<Self> {
        let (ice_servers, external_address, udp_port_min, udp_port_max, network) = if let Some(
            transport_config,
        ) =
            (ins.network_parameters.as_ref() as &dyn Any).downcast_ref::<TransportNetworkConfig>()
        {
            let udp_port_range = transport_config.udp_port_range();
            (
                transport_config.traversal_servers().to_owned(),
                ins.network_parameters.endpoint_hint().map(str::to_owned),
                udp_port_range.map(UdpPortRange::min),
                udp_port_range.map(UdpPortRange::max),
                None,
            )
        } else if let Some(descriptor) = ins.network_parameters.to_network_descriptor() {
            (String::new(), None, None, None, Some(descriptor))
        } else {
            return Err(Error::InvalidConfig(
                "cannot losslessly serialize custom NodeNetworkParameters into ProcessorConfigSerialized \
                 (implement `to_network_descriptor` and register via `register_network_transport_factory`)"
                    .to_string(),
            ));
        };
        Ok(Self {
            network_id: ins.network_id,
            ice_servers,
            external_address,
            udp_port_min,
            udp_port_max,
            network,
            delegatee_key: ins.delegatee_key.dump()?.to_string(),
            stabilize_interval: ins.stabilize_interval.as_secs(),
            online_node_heartbeat_interval_secs: ins.online_node_heartbeat_interval.as_secs(),
            online_node_ttl_secs: ins.online_node_ttl.as_secs(),
            online_node_type: ins.online_node_type,
            advertise_presence: ins.advertise_presence,
            dht_virtual_nodes: ins.dht_virtual_nodes,
            origin_quota: ins.origin_quota,
            advertise_onion_relay: ins.onion_role.registers_relay(),
            advertise_onion_exit: ins.onion_role.exit().is_some(),
            onion_exit_heartbeat_interval_secs: ins.onion_exit_heartbeat_interval.as_secs(),
            onion_exit_ttl_secs: ins.onion_exit_ttl.as_secs(),
            onion_exit_services: ins
                .onion_role
                .exit()
                .map_or_else(default_onion_exit_services, |offer| {
                    offer.services().iter().cloned().collect()
                }),
            onion_exit_policy: ins
                .onion_role
                .exit()
                .map_or_else(default_onion_exit_policy, |offer| offer.policy().clone()),
            onion_invoke_offer: ins.onion_role.invoke().cloned(),
            remote_rpc_proxy_url: ins
                .remote_rpc_proxy
                .as_ref()
                .map(|proxy| proxy.as_str().to_owned()),
        })
    }
}

impl TryFrom<NodeConfigSerialized> for NodeConfig {
    type Error = Error;
    fn try_from(ins: NodeConfigSerialized) -> Result<Self> {
        let network_parameters: Arc<dyn NodeNetworkParameters> = match ins.network.as_ref() {
            Some(descriptor) => {
                if !ins.ice_servers.trim().is_empty()
                    || ins.external_address.is_some()
                    || ins.udp_port_min.is_some()
                    || ins.udp_port_max.is_some()
                {
                    return Err(Error::InvalidConfig(
                        "cannot specify both `network` and legacy flat WebRTC fields (`ice_servers`, `external_address`, `udp_port_min`, `udp_port_max`)"
                            .to_string(),
                    ));
                }
                resolve_network_config_descriptor(descriptor)?
            }
            None => {
                let udp_port_range = parse_udp_port_range(ins.udp_port_min, ins.udp_port_max)?;
                Arc::new(TransportNetworkConfig::new(
                    ins.ice_servers,
                    ins.external_address,
                    udp_port_range,
                ))
            }
        };
        let remote_rpc_proxy = ins
            .remote_rpc_proxy_url
            .as_deref()
            .map(RemoteRpcProxy::parse)
            .transpose()?;
        let online_node_heartbeat_interval =
            Duration::from_secs(ins.online_node_heartbeat_interval_secs);
        let online_node_ttl = Duration::from_secs(ins.online_node_ttl_secs);
        let onion_exit_heartbeat_interval =
            Duration::from_secs(ins.onion_exit_heartbeat_interval_secs);
        let onion_exit_ttl = Duration::from_secs(ins.onion_exit_ttl_secs);
        Ok(Self {
            network_id: ins.network_id,
            network_parameters,
            delegatee_key: DelegateeKey::from_str(&ins.delegatee_key)?,
            stabilize_interval: Duration::from_secs(ins.stabilize_interval),
            online_node_heartbeat_interval,
            online_node_ttl,
            online_node_type: ins.online_node_type,
            advertise_presence: ins.advertise_presence,
            dht_virtual_nodes: ins.dht_virtual_nodes,
            origin_quota: ins.origin_quota,
            onion_role: {
                let role = OnionRole::from_flags(
                    ins.advertise_onion_relay,
                    ins.advertise_onion_exit,
                    ins.onion_exit_services,
                    ins.onion_exit_policy,
                )?;
                match ins.onion_invoke_offer {
                    Some(invoke) => {
                        if !ins.advertise_onion_relay {
                            return Err(Error::InvalidConfig(
                                "onion_invoke_offer requires advertise_onion_relay".to_string(),
                            ));
                        }
                        role.with_invoke(invoke)
                    }
                    None => role,
                }
            },
            onion_exit_heartbeat_interval,
            onion_exit_ttl,
            remote_rpc_proxy,
            clock: Arc::new(SystemClock),
        })
    }
}

impl Serialize for NodeConfig {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> core::result::Result<S::Ok, S::Error> {
        let ins: NodeConfigSerialized = self
            .clone()
            .try_into()
            .map_err(|e: Error| serde::ser::Error::custom(e.to_string()))?;
        NodeConfigSerialized::serialize(&ins, serializer)
    }
}

impl<'de> serde::de::Deserialize<'de> for NodeConfig {
    fn deserialize<D>(deserializer: D) -> core::result::Result<Self, D::Error>
    where D: serde::Deserializer<'de> {
        match NodeConfigSerialized::deserialize(deserializer) {
            Ok(ins) => {
                let cfg: NodeConfig = ins
                    .try_into()
                    .map_err(|e: Error| serde::de::Error::custom(e.to_string()))?;
                Ok(cfg)
            }
            Err(e) => Err(e),
        }
    }
}
