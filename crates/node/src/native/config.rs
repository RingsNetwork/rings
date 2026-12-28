use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;

#[cfg(feature = "tun")]
use rings_tun::GatewayConfig;
#[cfg(feature = "tun")]
use rings_tun::GatewayPlan;
use serde::Deserialize;
use serde::Serialize;

#[cfg(feature = "dns")]
use crate::dns_relay::DnsRelayConfig;
#[cfg(feature = "dns")]
use crate::dns_relay::ServicesConfig;
use crate::error::Error;
use crate::error::Result;
use crate::onion::OnionExitPolicy;
use crate::onion::OnionServiceName;
use crate::online::OnlineNodeType;
use crate::prelude::rings_core::dht::default_storage_virtual_positions_per_owner;
use crate::prelude::rings_core::dht::DEFAULT_STORAGE_VIRTUAL_POSITIONS_PER_OWNER;
#[cfg(test)]
use crate::prelude::rings_core::ecc::SecretKey;
use crate::prelude::rings_core::message::OriginQuotaConfig;
#[cfg(test)]
use crate::prelude::DelegateeKey;
use crate::processor::ProcessorConfig;
use crate::processor::ProcessorConfigSerialized;
use crate::seed::SeedPeer;
use crate::util::ensure_parent_dir;
use crate::util::expand_home;

lazy_static::lazy_static! {
  static ref DEFAULT_DATA_STORAGE_CONFIG: StorageConfig = StorageConfig {
    path: get_storage_location(".rings", "data"),
    capacity: DEFAULT_STORAGE_CAPACITY,
  };
  static ref DEFAULT_MEASURE_STORAGE_CONFIG: StorageConfig = StorageConfig {
    path: get_storage_location(".rings", "measure"),
    capacity: DEFAULT_STORAGE_CAPACITY,
  };
}

/// Default Rings network identifier for native nodes.
pub const DEFAULT_NETWORK_ID: u32 = 1;
/// Default internal JSON-RPC API port.
pub const DEFAULT_INTERNAL_API_PORT: u16 = 50000;
/// Default external JSON-RPC listener address.
pub const DEFAULT_EXTERNAL_API_ADDR: &str = "127.0.0.1:50001";
/// Default internal endpoint URL used by CLI clients.
pub const DEFAULT_ENDPOINT_URL: &str = "http://127.0.0.1:50000";
/// Default WebRTC ICE server list.
pub const DEFAULT_ICE_SERVERS: &str = "stun://stun.l.google.com:19302";
/// Default Chord stabilization interval in seconds.
pub const DEFAULT_STABILIZE_INTERVAL: u64 = 15;
pub use crate::consts::DEFAULT_STORAGE_CAPACITY;
/// Default interval for refreshing gateway status.
pub const DEFAULT_GATEWAY_STATUS_REFRESH_SECS: u64 = 2;

/// Native foreground-gateway configuration: the `gateway:` section of the node config file.
///
/// `rings init` writes this section in full through [`NativeGatewayConfig::disabled_default`],
/// so the generated file is the one place an operator edits and `rings run --gateway` works on
/// it unchanged. Presence of the section is not consent to start a TUN device:
///
/// ```text
/// gateway starts ⟺ section present ∧ (enabled = true ∨ --gateway)
/// ```
///
/// A section that omits `enabled` is inert, and a config without the section loads
/// with `gateway = None`.
#[cfg(feature = "tun")]
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NativeGatewayConfig {
    /// Whether plain `rings run` starts the gateway. Absent means `false`; only an explicit
    /// `enabled: true` or `rings run --gateway` starts a TUN device.
    #[serde(default)]
    pub enabled: bool,
    /// Platform-neutral routing, TCP, and flow limits.
    #[serde(flatten)]
    pub runtime: GatewayConfig,
    /// Requested Wintun interface name; on Unix the helper's `--interface` is authoritative.
    #[serde(default)]
    pub interface_name: Option<String>,
    /// Durable journal used directly on Windows; on Unix the helper's `--ledger` is authoritative.
    #[serde(default = "default_gateway_route_ledger_path")]
    pub route_ledger_path: String,
    /// Foreground `rings-tun-helper` control socket on Linux and macOS.
    #[serde(default = "default_gateway_unix_helper_socket")]
    pub unix_helper_socket: String,
    /// Optional explicit Wintun DLL path on Windows; overrides `RINGS_GATEWAY_WINTUN_DLL`.
    #[serde(default)]
    pub wintun_dll_path: Option<String>,
    /// Interval for refreshing Onion exit availability in gateway status.
    #[serde(default = "default_gateway_status_refresh_secs")]
    pub status_refresh_secs: u64,
}

#[cfg(feature = "tun")]
impl NativeGatewayConfig {
    /// The section `rings init` writes: the gateway crate's interface-only plan under its default
    /// limits, the node's default paths, and `enabled: false`, with every field stated so the
    /// generated file documents the whole surface. Optional fields are written as `null`.
    pub fn disabled_default() -> Self {
        Self {
            enabled: false,
            runtime: GatewayConfig::with_default_limits(GatewayPlan::interface_only()),
            interface_name: None,
            route_ledger_path: default_gateway_route_ledger_path(),
            unix_helper_socket: default_gateway_unix_helper_socket(),
            wintun_dll_path: None,
            status_refresh_secs: default_gateway_status_refresh_secs(),
        }
    }

    /// Render this section as the top-level `gateway:` mapping of a config file, so a message
    /// telling an operator what to add quotes the shape `rings init` writes rather than a copy.
    pub fn to_yaml_section(&self) -> Result<String> {
        serde_saphyr::to_string(&GatewaySection { gateway: self }).map_err(|_| Error::EncodeError)
    }
}

/// A config document consisting of the `gateway:` section alone.
#[cfg(feature = "tun")]
#[derive(Serialize)]
struct GatewaySection<'a> {
    /// Borrowed gateway configuration serialized under the `gateway:` YAML key.
    gateway: &'a NativeGatewayConfig,
}

/// Keys of the `gateway:` section: those of [`NativeGatewayConfig`] and of the flattened
/// [`GatewayConfig`], in the order `rings init` writes them.
#[cfg(feature = "tun")]
const GATEWAY_KEYS: [&str; 10] = [
    "enabled",
    "plan",
    "max_flows",
    "flow_idle_timeout",
    "tcp_buffer_bytes",
    "interface_name",
    "route_ledger_path",
    "unix_helper_socket",
    "wintun_dll_path",
    "status_refresh_secs",
];

/// Deserialize the `gateway:` section, rejecting every key outside [`GATEWAY_KEYS`].
///
/// The section flattens [`GatewayConfig`], so serde cannot deny unknown keys there; without this
/// a misspelt key (say `onion_services`) would silently fall back to its default. The section is
/// first read as a format-neutral JSON object, so its keys are checked before its fields are.
#[cfg(feature = "tun")]
fn deserialize_gateway_section<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<NativeGatewayConfig>, D::Error>
where D: serde::Deserializer<'de> {
    let Some(section) =
        Option::<serde_json::Map<String, serde_json::Value>>::deserialize(deserializer)?
    else {
        return Ok(None);
    };
    if let Some(key) = section
        .keys()
        .map(String::as_str)
        .find(|key| !GATEWAY_KEYS.contains(key))
    {
        return Err(serde::de::Error::custom(format!(
            "unknown gateway key {key:?}; expected one of {}",
            GATEWAY_KEYS.join(", ")
        )));
    }
    serde_json::from_value(serde_json::Value::Object(section))
        .map(Some)
        .map_err(serde::de::Error::custom)
}

/// Default interval in seconds between gateway exit-availability refreshes.
#[cfg(feature = "tun")]
const fn default_gateway_status_refresh_secs() -> u64 {
    DEFAULT_GATEWAY_STATUS_REFRESH_SECS
}

/// Default path for the gateway route ledger file under `~/.rings`.
#[cfg(feature = "tun")]
fn default_gateway_route_ledger_path() -> String {
    get_storage_location(".rings", "gateway-routes.json")
}

/// Default path for the privileged Unix gateway helper socket under `~/.rings`.
#[cfg(feature = "tun")]
fn default_gateway_unix_helper_socket() -> String {
    get_storage_location(".rings", "gateway-helper.sock")
}

/// Deserialize the `gateway:` section when compiled without the `tun` feature.
///
/// Accepts an absent or disabled (`enabled: false` / omitted) section written by `rings init`,
/// while failing closed if `enabled: true`.
#[cfg(not(feature = "tun"))]
fn deserialize_disabled_gateway_section<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<std::convert::Infallible>, D::Error>
where D: serde::Deserializer<'de> {
    let Some(section) =
        Option::<serde_json::Map<String, serde_json::Value>>::deserialize(deserializer)?
    else {
        return Ok(None);
    };
    if section
        .get("enabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return Err(serde::de::Error::custom(
            "gateway.enabled = true requires building with the `tun` Cargo feature",
        ));
    }
    Ok(None)
}

#[cfg(all(test, not(feature = "tun")))]
#[allow(clippy::missing_docs_in_private_items)]
mod disabled_tun_config_tests {
    use super::Config;

    #[test]
    fn disabled_gateway_section_is_accepted_and_enabled_fails_closed() {
        let base = Config::new("delegatee_key");
        let yaml = serde_saphyr::to_string(&base);
        assert!(yaml.is_ok());
        if let Ok(yaml) = yaml {
            let with_disabled = format!("{yaml}\ngateway:\n  enabled: false\n");
            let parsed: std::result::Result<Config, _> = serde_saphyr::from_str(&with_disabled);
            assert!(parsed.is_ok());

            let with_enabled = format!("{yaml}\ngateway:\n  enabled: true\n");
            let rejected: std::result::Result<Config, _> = serde_saphyr::from_str(&with_enabled);
            assert!(rejected.is_err());
        }
    }
}

/// Builds the default storage path under the user home directory.
pub fn get_storage_location<P>(prefix: P, path: P) -> String
where P: AsRef<std::path::Path> {
    let home_dir = env::var_os("HOME").map(PathBuf::from);
    let storage_path = match home_dir {
        Some(dir) => dir.join(prefix).join(path),
        None => std::path::Path::new("data").join(prefix).join(path),
    };
    storage_path.to_string_lossy().to_string()
}

/// The `bootstrap` section: targets `rings run` keeps reachable for the life of the process.
/// `rings init` writes it empty; see [`crate::native::bootstrap`].
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct BootstrapConfig {
    /// Managed targets, in the same shape as the entries of a seed document.
    #[serde(default)]
    pub peers: Vec<SeedPeer>,
}

/// Serializable native-node configuration.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Rings network identifier this node joins.
    pub network_id: u32,
    /// Delegation secret key file path.
    pub delegatee_key: String,
    /// Optional delegator secret key file path for in-process delegation renewal before the
    /// signing horizon (#1153); relative paths are resolved next to this config file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegator_key: Option<String>,
    /// Internal JSON-RPC API port.
    pub internal_api_port: u16,
    /// External JSON-RPC listener address.
    pub external_api_addr: String,
    /// Internal endpoint URL used by local clients.
    pub endpoint_url: String,
    /// Optional HTTP(S) proxy URL used for remote JSON-RPC endpoints (seed and HTTP handshakes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_rpc_proxy_url: Option<String>,
    /// Optional API token file path; relative paths are resolved next to this config file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_token_path: Option<String>,
    /// Exact browser origins permitted to call the authenticated API.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub api_allowed_origins: Vec<String>,
    /// Explicitly allow the external API listener to bind a non-loopback address.
    #[serde(default)]
    pub allow_remote_external_api: bool,
    /// WebRTC ICE server list, independent from optional gateway ingress.
    /// Defaults to empty when `network: { kind, params }` selects the transport explicitly.
    #[serde(default)]
    pub ice_servers: String,
    /// Chord stabilization interval in seconds.
    pub stabilize_interval: u64,
    /// Presence descriptor heartbeat interval in seconds.
    #[serde(default = "crate::registration::default_online_node_heartbeat_interval_secs")]
    pub online_node_heartbeat_interval_secs: u64,
    /// Presence descriptor time-to-live in seconds.
    #[serde(default = "crate::registration::default_online_node_ttl_secs")]
    pub online_node_ttl_secs: u64,
    /// Node type advertised in online-node descriptors.
    #[serde(default = "crate::registration::default_online_node_type")]
    pub online_node_type: OnlineNodeType,
    /// Whether this node publishes online-node descriptors.
    #[serde(default = "crate::registration::default_advertise_presence")]
    pub advertise_presence: bool,
    /// Whether this node advertises onion relay capability.
    #[serde(default = "crate::onion::default_advertise_onion_relay")]
    pub advertise_onion_relay: bool,
    /// Whether this node advertises onion exit capability.
    #[serde(default = "crate::onion::default_advertise_onion_exit")]
    pub advertise_onion_exit: bool,
    /// Onion-exit descriptor heartbeat interval in seconds.
    #[serde(default = "crate::onion::default_onion_exit_heartbeat_interval_secs")]
    pub onion_exit_heartbeat_interval_secs: u64,
    /// Onion-exit descriptor time-to-live in seconds.
    #[serde(default = "crate::onion::default_onion_exit_ttl_secs")]
    pub onion_exit_ttl_secs: u64,
    /// Onion-exit services this node can publish.
    #[serde(default = "crate::onion::default_onion_exit_services")]
    pub onion_exit_services: Vec<OnionServiceName>,
    /// Onion-exit target and resource policy.
    #[serde(default = "crate::onion::default_onion_exit_policy")]
    pub onion_exit_policy: OnionExitPolicy,
    /// Optional local HTTP CONNECT proxy listener address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onion_http_proxy_addr: Option<String>,
    /// Timeout for reading HTTP CONNECT headers in seconds.
    #[serde(default = "crate::onion::proxy::default_connect_header_timeout_secs")]
    pub onion_http_proxy_header_timeout_secs: u64,
    /// Maximum simultaneous HTTP CONNECT proxy connections.
    #[serde(default = "crate::onion::proxy::default_max_connect_connections")]
    pub onion_http_proxy_max_connections: usize,
    /// Native TUN gateway section; `rings init` writes it disabled, and it starts a gateway in
    /// the same foreground lifecycle only under `enabled: true` or `--gateway`. Older configs
    /// without the section load as `None`.
    #[cfg(feature = "tun")]
    #[serde(
        default,
        deserialize_with = "deserialize_gateway_section",
        skip_serializing_if = "Option::is_none"
    )]
    pub gateway: Option<NativeGatewayConfig>,
    /// Disabled-only placeholder for the `gateway:` section when built without `tun`.
    #[cfg(not(feature = "tun"))]
    #[serde(
        default,
        deserialize_with = "deserialize_disabled_gateway_section",
        skip_serializing
    )]
    pub gateway: Option<std::convert::Infallible>,
    /// Managed bootstrap targets `rings run` keeps reachable for the life of the process.
    #[serde(default)]
    pub bootstrap: BootstrapConfig,
    /// The services this node serves at `<did>.<zone>` through DNS relays (#1049); absent, it
    /// announces nothing.
    #[cfg(feature = "dns")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub services: Option<ServicesConfig>,
    /// The DNS relay this node runs for its zones (#1049), if any.
    #[cfg(feature = "dns")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_relay: Option<DnsRelayConfig>,
    /// Virtual DHT positions per storage owner.
    #[serde(default = "default_storage_virtual_positions_per_owner")]
    pub dht_virtual_nodes: u16,
    /// Runtime-local final-destination quotas keyed by verified origin and logical lane.
    #[serde(default)]
    pub origin_quota: OriginQuotaConfig,
    /// Optional externally reachable IP address hint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_ip: Option<String>,
    /// Optional lower bound for local UDP port allocation.
    #[serde(
        default,
        alias = "webrtc_udp_port_min",
        skip_serializing_if = "Option::is_none"
    )]
    pub udp_port_min: Option<u16>,
    /// Optional upper bound for local UDP port allocation.
    #[serde(
        default,
        alias = "webrtc_udp_port_max",
        skip_serializing_if = "Option::is_none"
    )]
    pub udp_port_max: Option<u16>,
    /// Optional serde-extensible tagged transport configuration (`{ kind, params }`).
    /// When present, overrides the default `"webrtc"` transport constructed from `ice_servers`,
    /// `external_ip`, and `udp_port_min` / `udp_port_max`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<crate::processor::NetworkConfigDescriptor>,
    /// Optional sovereign DRanking 2.0 anchor and local blocklist configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dranking: Option<crate::dranking::DrankingNodeConfig>,
    /// Persistent DHT data storage configuration.
    pub data_storage: StorageConfig,
    /// Peer measurement storage configuration.
    pub measure_storage: StorageConfig,
}

impl TryFrom<Config> for ProcessorConfigSerialized {
    type Error = Error;
    fn try_from(config: Config) -> Result<Self> {
        let delegatee_key_path = expand_home(&config.delegatee_key)?;
        let delegatee_key = fs::read_to_string(&delegatee_key_path).map_err(|error| {
            Error::OpenFileError(format!("{}: {error}", delegatee_key_path.display()))
        })?;

        let udp_range =
            crate::processor::parse_udp_port_range(config.udp_port_min, config.udp_port_max)?;
        if config.network.is_some()
            && (!config.ice_servers.trim().is_empty()
                || config.external_ip.is_some()
                || udp_range.is_some())
        {
            return Err(Error::InvalidConfig(
                "cannot specify both `network` and legacy flat WebRTC fields (`ice_servers`, `external_ip`, `udp_port_min`, `udp_port_max`)"
                    .to_string(),
            ));
        }

        Ok(Self {
            network_id: config.network_id,
            ice_servers: config.ice_servers,
            external_address: config.external_ip,
            udp_port_min: udp_range.map(|range| range.min()),
            udp_port_max: udp_range.map(|range| range.max()),
            network: config.network,
            delegatee_key,
            stabilize_interval: config.stabilize_interval,
            online_node_heartbeat_interval_secs: config.online_node_heartbeat_interval_secs,
            online_node_ttl_secs: config.online_node_ttl_secs,
            online_node_type: config.online_node_type,
            advertise_presence: config.advertise_presence,
            dht_virtual_nodes: config.dht_virtual_nodes,
            origin_quota: config.origin_quota,
            advertise_onion_relay: config.advertise_onion_relay,
            advertise_onion_exit: config.advertise_onion_exit,
            onion_exit_heartbeat_interval_secs: config.onion_exit_heartbeat_interval_secs,
            onion_exit_ttl_secs: config.onion_exit_ttl_secs,
            onion_exit_services: config.onion_exit_services,
            onion_exit_policy: config.onion_exit_policy,
            onion_invoke_offer: None,
            remote_rpc_proxy_url: config.remote_rpc_proxy_url,
        })
    }
}

impl TryFrom<Config> for ProcessorConfig {
    type Error = Error;
    fn try_from(config: Config) -> Result<Self> {
        ProcessorConfigSerialized::try_from(config).and_then(Self::try_from)
    }
}

impl Config {
    /// Creates a default native-node configuration using the supplied delegatee key path.
    pub fn new<P>(delegatee_key: P) -> Self
    where P: AsRef<std::path::Path> {
        let delegatee_key = delegatee_key.as_ref().to_string_lossy().to_string();
        Self {
            network_id: DEFAULT_NETWORK_ID,
            delegatee_key,
            delegator_key: None,
            internal_api_port: DEFAULT_INTERNAL_API_PORT,
            external_api_addr: DEFAULT_EXTERNAL_API_ADDR.to_string(),
            endpoint_url: DEFAULT_ENDPOINT_URL.to_string(),
            remote_rpc_proxy_url: None,
            api_token_path: None,
            api_allowed_origins: Vec::new(),
            allow_remote_external_api: false,
            ice_servers: DEFAULT_ICE_SERVERS.to_string(),
            stabilize_interval: DEFAULT_STABILIZE_INTERVAL,
            online_node_heartbeat_interval_secs:
                crate::registration::default_online_node_heartbeat_interval_secs(),
            online_node_ttl_secs: crate::registration::default_online_node_ttl_secs(),
            online_node_type: crate::registration::default_online_node_type(),
            advertise_presence: crate::registration::default_advertise_presence(),
            advertise_onion_relay: crate::onion::default_advertise_onion_relay(),
            advertise_onion_exit: crate::onion::default_advertise_onion_exit(),
            onion_exit_heartbeat_interval_secs:
                crate::onion::default_onion_exit_heartbeat_interval_secs(),
            onion_exit_ttl_secs: crate::onion::default_onion_exit_ttl_secs(),
            onion_exit_services: crate::onion::default_onion_exit_services(),
            onion_exit_policy: crate::onion::default_onion_exit_policy(),
            onion_http_proxy_addr: None,
            onion_http_proxy_header_timeout_secs:
                crate::onion::proxy::default_connect_header_timeout_secs(),
            onion_http_proxy_max_connections: crate::onion::proxy::default_max_connect_connections(
            ),
            #[cfg(feature = "tun")]
            gateway: Some(NativeGatewayConfig::disabled_default()),
            #[cfg(not(feature = "tun"))]
            gateway: None,
            bootstrap: BootstrapConfig::default(),
            #[cfg(feature = "dns")]
            services: None,
            #[cfg(feature = "dns")]
            dns_relay: None,
            dht_virtual_nodes: DEFAULT_STORAGE_VIRTUAL_POSITIONS_PER_OWNER,
            origin_quota: OriginQuotaConfig::default(),
            external_ip: None,
            udp_port_min: None,
            udp_port_max: None,
            network: None,
            dranking: None,
            data_storage: DEFAULT_DATA_STORAGE_CONFIG.clone(),
            measure_storage: DEFAULT_MEASURE_STORAGE_CONFIG.clone(),
        }
    }

    /// The gateway section `rings run` starts a runner from, if any.
    ///
    /// Law: `enabled_gateway() = Some(g) ⟺ gateway = Some(g) ∧ g.enabled`. `--gateway` sets
    /// `enabled` before this is consulted, so the flag and the field select the same runner.
    #[cfg(feature = "tun")]
    pub fn enabled_gateway(&self) -> Option<&NativeGatewayConfig> {
        self.gateway.as_ref().filter(|gateway| gateway.enabled)
    }

    /// Writes this configuration to a YAML file and returns the written path.
    pub fn write_fs<P>(&self, path: P) -> Result<String>
    where P: AsRef<std::path::Path> {
        let path = expand_home(path)?;
        ensure_parent_dir(&path)?;
        let f =
            fs::File::create(path.as_path()).map_err(|e| Error::CreateFileError(e.to_string()))?;
        let mut f_writer = io::BufWriter::new(f);
        serde_saphyr::to_io_writer(&mut f_writer, self).map_err(|source| {
            Error::ConfigSerialize {
                path: path.clone(),
                source,
            }
        })?;
        io::Write::flush(&mut f_writer).map_err(|e| Error::CreateFileError(e.to_string()))?;
        let f = f_writer
            .into_inner()
            .map_err(|e| Error::CreateFileError(e.into_error().to_string()))?;
        f.sync_all()
            .map_err(|e| Error::CreateFileError(e.to_string()))?;
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| Error::PathUtf8Error(path.display().to_string()))
    }

    /// Express a CLI-supplied `key_path` (`--delegatee-key`) for persistence inside a config file
    /// at `config_path`: preserves `~`-prefixed and absolute paths verbatim, canonicalizes existing
    /// parent directories before stripping `config_path`'s parent (preserving symlink + `..` OS
    /// resolution), and falls back to `cwd.join(expanded_key)` without lexical `..` collapsing.
    pub fn key_path_for_config<K, C>(key_path: K, config_path: C) -> Result<String>
    where
        K: AsRef<std::path::Path>,
        C: AsRef<std::path::Path>,
    {
        let raw_key = key_path.as_ref();
        if let Some(raw_str) = raw_key.to_str() {
            if raw_str == "~" || raw_str.starts_with("~/") || raw_str.starts_with("~\\") {
                return Ok(raw_str.to_owned());
            }
        }
        let expanded_key = expand_home(raw_key)?;
        if expanded_key.is_absolute() {
            return Ok(expanded_key.to_string_lossy().into_owned());
        }
        let cwd = std::env::current_dir().map_err(|e| Error::OpenFileError(e.to_string()))?;
        let raw_abs_key = cwd.join(&expanded_key);
        let canonicalize_parent_preserving_leaf =
            |target: &std::path::Path| -> Option<std::path::PathBuf> {
                match target.components().next_back()? {
                    std::path::Component::Normal(name) => {
                        let parent = target.parent()?;
                        let dir = if parent.as_os_str().is_empty() {
                            std::path::Path::new(".")
                        } else {
                            parent
                        };
                        Some(fs::canonicalize(dir).ok()?.join(name))
                    }
                    _ => fs::canonicalize(target).ok(),
                }
            };
        let expanded_cfg = expand_home(config_path.as_ref())?;
        let raw_abs_cfg = if expanded_cfg.is_absolute() {
            expanded_cfg
        } else {
            cwd.join(&expanded_cfg)
        };
        let canon_cfg_dir = match raw_abs_cfg.components().next_back() {
            Some(std::path::Component::Normal(_)) => {
                raw_abs_cfg.parent().and_then(|p| fs::canonicalize(p).ok())
            }
            _ => None,
        };
        if let Some(real_key) = canonicalize_parent_preserving_leaf(&raw_abs_key) {
            if let Some(ref cfg_dir) = canon_cfg_dir {
                if let Ok(rel) = real_key.strip_prefix(cfg_dir) {
                    if !rel.as_os_str().is_empty() {
                        return Ok(rel.to_string_lossy().into_owned());
                    }
                }
            }
            return Ok(real_key.to_string_lossy().into_owned());
        }
        Ok(raw_abs_key.to_string_lossy().into_owned())
    }

    /// Normalize relative file paths in this configuration (`delegatee_key` and `delegator_key`)
    /// against the parent directory of `config_path`.
    pub fn resolve_paths_relative_to<P>(&mut self, config_path: P) -> Result<()>
    where P: AsRef<std::path::Path> {
        let path = expand_home(config_path)?;
        let resolve_against_config = |raw: &str| -> Result<String> {
            let expanded = expand_home(raw)?;
            let resolved = if expanded.is_relative() {
                match path.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => parent.join(expanded),
                    _ => expanded,
                }
            } else {
                expanded
            };
            Ok(resolved.to_string_lossy().into_owned())
        };
        if !self.delegatee_key.is_empty() {
            self.delegatee_key = resolve_against_config(&self.delegatee_key)?;
        }
        if let Some(delegator_key) = self.delegator_key.as_deref() {
            self.delegator_key = Some(resolve_against_config(delegator_key)?);
        }
        Ok(())
    }

    /// Reads a native-node configuration from a YAML file.
    pub fn read_fs<P>(path: P) -> Result<Config>
    where P: AsRef<std::path::Path> {
        let path = expand_home(path)?;
        tracing::debug!("Read config from: {:?}", path);
        let f = fs::File::open(path.as_path()).map_err(|e| Error::OpenFileError(e.to_string()))?;
        let f_rdr = io::BufReader::new(f);
        let mut config: Config =
            serde_saphyr::from_reader(f_rdr).map_err(|source| Error::ConfigParse {
                path: path.clone(),
                source: Box::new(source),
            })?;
        config.resolve_paths_relative_to(&path)?;
        Ok(config)
    }
}

/// Configuration for a node storage backend.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StorageConfig {
    /// Storage directory path.
    pub path: String,
    /// Storage capacity in bytes.
    pub capacity: u32,
}

impl StorageConfig {
    /// Creates a storage configuration from a path and capacity.
    pub fn new(path: &str, capacity: u32) -> Self {
        Self {
            path: path.to_string(),
            capacity,
        }
    }
}

#[cfg(test)]
mod tests;
