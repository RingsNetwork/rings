//! Standalone native daemon and operator CLI hosting `rings-turn` + `rings-node` overlay
//! discovery, `turn.ticket` Sphinx `invoke` issuance, client discovery (`lookup`), anonymous
//! ticket acquisition (`ticket`), and offline TURN credential signing (`sign`) without embedding
//! WebRTC/TURN service primitives inside `rings-node`.

use std::fs;
use std::io::Read as _;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use clap::ArgAction;
use clap::Args;
use clap::Parser;
use clap::Subcommand;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
use rings_core::ecc::PublicKey;
use rings_core::ecc::VerificationPublicKey;
use rings_node::native::api_auth::load_api_token;
use rings_node::native::api_auth::load_api_token_file;
use rings_node::native::api_auth::load_or_create_api_token;
use rings_node::native::config::Config as NodeConfig;
use rings_node::native::daemon::NativeNodeRunOptions;
use rings_node::onion::OnionProcessEpoch;
use rings_node::processor::DelegationHorizon;
use rings_node::seed::Seed;
use rings_node::util::expand_home;
use rings_node::util::loader::ResourceLoadError;
use rings_node::util::loader::ResourceLoader;
use rings_rpc::jsonrpc::Client as RpcClient;
use rings_rpc::jsonrpc::RpcError;
use rings_turn::TurnTicketKeyring;
use rings_turn::TurnTicketSubject;
use serde::Serialize;
use tracing_subscriber::EnvFilter;

use crate::daemon::TurnServiceDaemonError;
use crate::lookup_turn_services_via_rpc;
use crate::mint_ice_servers_with_ticket_keyring;
use crate::request_turn_ticket_via_rpc;
use crate::run_turn_service_daemon;
use crate::AcquiredTurnTicket;
use crate::TurnServiceConfig;
use crate::TurnServiceDaemonConfig;
use crate::TurnServiceDescriptor;
use crate::WebrtcIceServerJson;

/// Rings TURN overlay daemon and client CLI (`rings-turn` + `rings-node`).
#[derive(Debug, Parser)]
#[command(name = "rings-turn-service", version, about)]
pub struct Cli {
    /// Subcommand to execute.
    #[command(subcommand)]
    pub command: Commands,
}

/// Top-level `rings-turn-service` subcommands.
#[derive(Debug, Subcommand)]
#[command(rename_all = "kebab-case")]
pub enum Commands {
    /// Generate a sample `rings-turn-service.yaml` configuration file.
    Init {
        /// Output YAML file path.
        #[arg(short, long, default_value = "rings-turn-service.yaml")]
        output: PathBuf,
        /// Path to the node's `delegatee_key` file referenced by `node.delegatee_key`.
        #[arg(long, default_value = "~/.rings/delegatee_key")]
        delegatee_key: PathBuf,
        /// Public IPv4/IPv6 address advertised for TURN relay allocations.
        #[arg(long, default_value = "203.0.113.10")]
        public_ip: IpAddr,
    },
    /// Start the TURN server and full Rings foreground node (persistent `NodeStores`, bootstrap
    /// supervisor, JSON-RPC endpoints, delegation horizon, `TurnServiceDescriptor` DHT publisher,
    /// and `turn.ticket` onion `invoke` handler).
    Run(RunArgs),
    /// Discover live signed TURN services advertised on the `turn_services` DHT registry via a
    /// running `rings` or `rings-turn-service` node.
    Lookup(LookupArgs),
    /// Anonymously acquire a single-use `turn://tkt-…:<pass>@host:port` TURN ticket over a
    /// guard-closed Sphinx `invoke` loop (`turn.ticket`) via a running node.
    Ticket(TicketArgs),
    /// Operator helper minting `turn://tkt-…:<pass>@host:port` stateless AEAD TURN lease tickets
    /// from `ticket_key` into RFC 5766 `username:credential` URLs and W3C `RTCIceServer` objects.
    Sign(SignArgs),
}

/// CLI arguments for `rings-turn-service run`.
#[derive(Args, Debug)]
pub struct RunArgs {
    /// Path to the `TurnServiceDaemonConfig` YAML file.
    #[arg(short, long)]
    config: PathBuf,
    /// Optional root directory overriding `node.data_storage` and `node.measure_storage`.
    #[arg(long)]
    storage_path: Option<String>,
    /// Optional storage capacity override applied when `--storage-path` is set.
    #[arg(long)]
    storage_capacity: Option<u32>,
    /// Optional seed file or URL whose peers are appended to `node.bootstrap.peers`.
    #[arg(long)]
    bootstrap_seed: Option<String>,
    /// Optional API authentication token file path override.
    #[arg(long)]
    api_token_path: Option<String>,
    /// Optional allowed CORS origin(s) for the HTTP JSON-RPC endpoints.
    #[arg(long = "api-allowed-origin")]
    api_allowed_origins: Vec<String>,
    /// Allow binding the external HTTP JSON-RPC API on non-loopback addresses.
    #[arg(long)]
    allow_remote_external_api: bool,
}

/// Shared connection arguments targeting a running `rings` or `rings-turn-service` node's internal
/// JSON-RPC API.
#[derive(Args, Clone, Debug)]
pub struct NodeClientArgs {
    /// Path to either a standard `rings` `config.yaml` or a `rings-turn-service.yaml` file.
    #[arg(
        short = 'c',
        long,
        env = "CONFIG",
        default_value = "~/.rings/config.yaml"
    )]
    config: String,
    /// Override the running node's internal JSON-RPC endpoint URL (e.g. `http://127.0.0.1:50000`).
    #[arg(short = 'u', long, env = "ENDPOINT_URL")]
    endpoint_url: Option<String>,
    /// Override the API Bearer token file path guarding the running node's internal API.
    #[arg(long, env = "API_TOKEN_PATH")]
    api_token_path: Option<String>,
}

/// CLI arguments for `rings-turn-service lookup`.
#[derive(Args, Debug)]
pub struct LookupArgs {
    /// Running node endpoint and authentication configuration.
    #[command(flatten)]
    client: NodeClientArgs,
    /// Include expired TURN service descriptors still retained in local DHT storage.
    #[arg(long, action = ArgAction::SetTrue)]
    include_expired: bool,
    /// Output a single `;`-delimited `turn://…?kem=<base58>` string suitable for `--ice-servers`.
    #[arg(long, action = ArgAction::SetTrue, conflicts_with = "json")]
    ice_servers: bool,
    /// Output discovered TURN service descriptors as pretty-printed JSON.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

/// CLI arguments for `rings-turn-service ticket`.
#[derive(Args, Debug)]
pub struct TicketArgs {
    /// Running node endpoint and authentication configuration.
    #[command(flatten)]
    client: NodeClientArgs,
    /// Requested reservation TTL in seconds (`1..=60` under the default server policy).
    #[arg(long, default_value_t = 60)]
    ttl_secs: u64,
    /// Optional target TURN service operator DID. When omitted, selects a live advertised service.
    #[arg(long = "did")]
    target_did: Option<Did>,
    /// Output the full ticket metadata and W3C WebRTC `ice_server` object as pretty-printed JSON.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

/// CLI arguments for `rings-turn-service sign`.
#[derive(Args, Debug)]
pub struct SignArgs {
    /// Semicolon-delimited ICE server specification (e.g. `turn://host:3478?kem=…`), or `-` to
    /// read from stdin.
    ice_servers: String,
    /// Hex-encoded 32-byte symmetric `ChaCha20-Poly1305` `ticket_key` (`key_id = 0`). When omitted,
    /// reads `turn_service.ticket_key` from `--config`.
    #[arg(long, env = "RINGS_TURN_TICKET_KEY")]
    ticket_key: Option<String>,
    /// Explicit principal DID for the minted `PrincipalLease(did)` ticket. When omitted, derives
    /// the principal DID and horizon cap from `--delegatee-key` or `node.delegatee_key`.
    #[arg(long)]
    did: Option<Did>,
    /// Lease lifetime in seconds (`> 0`).
    #[arg(long, default_value_t = 3_600)]
    ttl_secs: u64,
    /// Explicit `delegatee_key` file path. When omitted, reads `delegatee_key` from `--config`.
    #[arg(short = 's', long)]
    delegatee_key: Option<PathBuf>,
    /// Node or `rings-turn-service` YAML configuration file used when `--ticket-key` or
    /// `--delegatee-key` is omitted.
    #[arg(
        short = 'c',
        long,
        env = "CONFIG",
        default_value = "~/.rings/config.yaml"
    )]
    config: String,
    /// Output both the signed `;`-delimited string and W3C `webrtc_ice_servers` JSON array.
    #[arg(long, action = ArgAction::SetTrue)]
    json: bool,
}

/// JSON projection of a discovered [`TurnServiceDescriptor`] emitted by `lookup --json`.
#[derive(Debug, Serialize)]
struct LookupDescriptorJson {
    /// Operator account DID.
    did: Did,
    /// Operator account verification public key.
    public_key: VerificationPublicKey,
    /// Delegatee session public key.
    delegatee_public_key: PublicKey<33>,
    /// Publishing process epoch.
    process_epoch: OnionProcessEpoch,
    /// Overlay network identifier.
    network_id: u32,
    /// Hybrid post-quantum `Secp256k1MlKem768PublicKey` (`1,217` bytes) advertised by the TURN server.
    server_kem_pubkey: Secp256k1MlKem768PublicKey,
    /// Canonical TURN base URL (`turn://host:port` or `turns://host:port`).
    turn_url: String,
    /// Ready-to-use `turn://…?kem=<base58>` ICE server template for `config.yaml` / `Provider`.
    ice_server_template: String,
    /// CRDT dot logical timestamp in Unix milliseconds.
    heartbeat_at_ms: u128,
    /// Freshness window in milliseconds.
    fresh_for_ms: u64,
    /// Lease expiration timestamp in Unix milliseconds.
    expires_at_ms: u64,
}

/// JSON projection of an [`AcquiredTurnTicket`] emitted by `ticket --json`.
#[derive(Debug, Serialize)]
struct TicketJsonOutput {
    /// Complete standard ICE server URL (`turn://tkt-…:<pass>@host:port`).
    ice_url: String,
    /// Decomposed W3C WebRTC `RTCIceServer` object (`{ urls, username, credential }`).
    ice_server: WebrtcIceServerJson,
    /// Ticket expiration timestamp in Unix epoch milliseconds.
    expires_at_ms: u128,
    /// Issuing TURN service operator DID.
    turn_did: Did,
    /// Issuing TURN service process epoch.
    turn_process_epoch: OnionProcessEpoch,
    /// Issuing TURN server `Secp256k1MlKem768PublicKey` (`1,217` bytes).
    server_kem_pubkey: Secp256k1MlKem768PublicKey,
}

/// Build a sample `TurnServiceDaemonConfig` for `rings-turn-service init`.
fn build_init_daemon_config(delegatee_key: PathBuf, public_ip: IpAddr) -> TurnServiceDaemonConfig {
    let mut node = NodeConfig::new(delegatee_key);
    node.advertise_onion_relay = true;
    let listen_ip = match public_ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    TurnServiceDaemonConfig {
        node,
        turn_service: TurnServiceConfig {
            listen_addr: SocketAddr::new(listen_ip, rings_turn::DEFAULT_TURN_PORT),
            public_ip: Some(public_ip),
            advertised_ip: Some(public_ip),
            relay_bind_ip: Some(listen_ip),
            ..TurnServiceConfig::default()
        },
    }
}

/// Typed failures returned by the `rings-turn-service` CLI helpers and subcommands.
#[derive(Debug, thiserror::Error)]
pub enum TurnServiceCliError {
    /// Invalid CLI flag or missing required configuration key.
    #[error("{0}")]
    InvalidArgument(String),
    /// Filesystem or stdin I/O failure with context.
    #[error("{context}: {source}")]
    Io {
        /// Operation that failed.
        context: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// YAML deserialization failure with context.
    #[error("{context}: {source}")]
    Yaml {
        /// Operation that failed.
        context: String,
        /// Underlying YAML deserialization error.
        #[source]
        source: Box<serde_saphyr::Error>,
    },
    /// YAML serialization failure with context.
    #[error("{context}: {source}")]
    YamlSerialize {
        /// Operation that failed.
        context: &'static str,
        /// Underlying YAML serialization error.
        #[source]
        source: serde_saphyr::ser_error::Error,
    },
    /// JSON formatting failure.
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    /// Core delegation or crypto parsing/verification failure.
    #[error("{context}: {source}")]
    Core {
        /// Operation that failed.
        context: String,
        /// Underlying core error.
        #[source]
        source: Box<rings_core::error::Error>,
    },
    /// Node configuration, path expansion, or API token failure.
    #[error("{context}: {source}")]
    Node {
        /// Operation that failed.
        context: String,
        /// Underlying node error.
        #[source]
        source: Box<rings_node::error::Error>,
    },
    /// Loading a bootstrap seed document failed.
    #[error("loading bootstrap seed {source_url}: {source}")]
    BootstrapSeed {
        /// Seed URL or file path.
        source_url: String,
        /// Underlying resource load error.
        #[source]
        source: ResourceLoadError,
    },
    /// API token loading or initialization failed.
    #[error("{0}")]
    ApiSecurity(#[from] rings_node::native::api_auth::ApiSecurityError),
    /// Constructing or calling the JSON-RPC client failed.
    #[error("{0}")]
    Rpc(#[from] RpcError),
    /// Parsing or using a `TurnTicketKeyring` failed.
    #[error("{context}: {source}")]
    Turn {
        /// Operation that failed.
        context: &'static str,
        /// Underlying TURN credential error.
        #[source]
        source: Box<rings_core::error::Error>,
    },
    /// Foreground TURN service daemon failed.
    #[error("{0}")]
    Daemon(#[from] TurnServiceDaemonError),
}

impl From<rings_node::error::Error> for TurnServiceCliError {
    fn from(source: rings_node::error::Error) -> Self {
        Self::Node {
            context: "rings-node operation failed".to_string(),
            source: Box::new(source),
        }
    }
}

/// Load a [`NodeConfig`] from either a standalone `rings` `config.yaml` or the `node:` section of
/// a `TurnServiceDaemonConfig` YAML file, resolving config-relative paths against its parent.
fn load_node_config_any(
    config_path: &str,
) -> std::result::Result<(PathBuf, NodeConfig), TurnServiceCliError> {
    let expanded =
        expand_home(Path::new(config_path)).map_err(|source| TurnServiceCliError::Node {
            context: format!("expanding config path {config_path}"),
            source: Box::new(source),
        })?;
    let raw = fs::read_to_string(&expanded).map_err(|source| TurnServiceCliError::Io {
        context: format!("reading config from {}", expanded.display()),
        source,
    })?;
    let mut node_cfg = match serde_saphyr::from_str::<NodeConfig>(&raw) {
        Ok(cfg) => cfg,
        Err(node_err) => match serde_saphyr::from_str::<TurnServiceDaemonConfig>(&raw) {
            Ok(daemon_cfg) => daemon_cfg.node,
            Err(_) => {
                return Err(TurnServiceCliError::Yaml {
                    context: format!(
                        "parsing {} as either rings config.yaml or TurnServiceDaemonConfig",
                        expanded.display()
                    ),
                    source: Box::new(node_err),
                });
            }
        },
    };
    node_cfg
        .resolve_paths_relative_to(&expanded)
        .map_err(|source| TurnServiceCliError::Node {
            context: format!("resolving config-relative paths in {}", expanded.display()),
            source: Box::new(source),
        })?;
    Ok((expanded, node_cfg))
}

/// Construct a Bearer-authenticated [`RpcClient`] from [`NodeClientArgs`].
///
/// When both `--endpoint-url` and an explicit `--api-token-path` that resolves without a config
/// file are supplied, no YAML config file is required on disk.
fn build_rpc_client(args: &NodeClientArgs) -> std::result::Result<RpcClient, TurnServiceCliError> {
    if let (Some(endpoint_url), Some(token_path)) =
        (args.endpoint_url.as_deref(), args.api_token_path.as_deref())
    {
        let expanded_token =
            expand_home(Path::new(token_path)).map_err(|source| TurnServiceCliError::Node {
                context: format!("expanding API token path {token_path}"),
                source: Box::new(source),
            })?;
        if expanded_token.is_absolute() || expanded_token.exists() {
            let token = load_api_token_file(expanded_token.to_str().ok_or_else(|| {
                TurnServiceCliError::InvalidArgument(
                    "API token path is not valid UTF-8".to_string(),
                )
            })?)?;
            return Ok(RpcClient::new(endpoint_url)
                .and_then(|client| client.with_bearer_token(token.into_secret()))?);
        }
    }

    let (expanded_cfg, node_cfg) = load_node_config_any(&args.config)?;
    let cfg_str = expanded_cfg.to_string_lossy();
    let endpoint_url = args
        .endpoint_url
        .as_deref()
        .unwrap_or(node_cfg.endpoint_url.as_str());
    let configured_token_path = args
        .api_token_path
        .as_deref()
        .or(node_cfg.api_token_path.as_deref());
    let token = load_api_token(cfg_str.as_ref(), configured_token_path)?;
    Ok(RpcClient::new(endpoint_url)
        .and_then(|client| client.with_bearer_token(token.into_secret()))?)
}

/// Read an argument string directly or from `stdin` when `-` is given.
fn arg_or_stdin(raw: &str) -> std::result::Result<String, TurnServiceCliError> {
    if raw != "-" {
        return Ok(raw.to_string());
    }
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .map_err(|source| TurnServiceCliError::Io {
            context: "reading ICE server specification from stdin".to_string(),
            source,
        })?;
    Ok(buf.trim().to_string())
}

/// Load a [`DelegateeKey`] from an explicit path or from `--config`'s `delegatee_key` entry.
fn load_delegatee_key_from_args(
    args: &SignArgs,
) -> std::result::Result<DelegateeKey, TurnServiceCliError> {
    let key_path = match &args.delegatee_key {
        Some(path) => expand_home(path).map_err(|source| TurnServiceCliError::Node {
            context: format!("expanding delegatee_key path {}", path.display()),
            source: Box::new(source),
        })?,
        None => {
            let (_cfg_path, node_cfg) = load_node_config_any(&args.config)?;
            expand_home(Path::new(&node_cfg.delegatee_key)).map_err(|source| {
                TurnServiceCliError::Node {
                    context: format!("expanding delegatee_key path {}", node_cfg.delegatee_key),
                    source: Box::new(source),
                }
            })?
        }
    };
    let raw = fs::read_to_string(&key_path).map_err(|source| TurnServiceCliError::Io {
        context: format!("reading delegatee_key from {}", key_path.display()),
        source,
    })?;
    DelegateeKey::from_str(raw.trim()).map_err(|source| TurnServiceCliError::Core {
        context: format!("parsing delegatee_key from {}", key_path.display()),
        source: Box::new(source.into()),
    })
}

/// Load a [`TurnTicketKeyring`] from `--ticket-key` or `turn_service.ticket_key` in `--config`.
fn load_ticket_keyring_from_args(
    args: &SignArgs,
) -> std::result::Result<TurnTicketKeyring, TurnServiceCliError> {
    if let Some(ref hex_key) = args.ticket_key {
        return TurnTicketKeyring::from_hex_key(0, hex_key).map_err(|source| {
            TurnServiceCliError::Turn {
                context: "parsing --ticket-key as 32-byte hex TurnTicketKeyring key",
                source: Box::new(source.into()),
            }
        });
    }
    let expanded =
        expand_home(Path::new(&args.config)).map_err(|source| TurnServiceCliError::Node {
            context: format!("expanding config path {}", args.config),
            source: Box::new(source),
        })?;
    let raw = fs::read_to_string(&expanded).map_err(|source| TurnServiceCliError::Io {
        context: format!("reading config from {}", expanded.display()),
        source,
    })?;
    let daemon_cfg: TurnServiceDaemonConfig =
        serde_saphyr::from_str(&raw).map_err(|source| TurnServiceCliError::Yaml {
            context: format!(
                "parsing {} as TurnServiceDaemonConfig to read turn_service.ticket_key (or pass --ticket-key)",
                expanded.display()
            ),
            source: Box::new(source),
        })?;
    let hex_key = daemon_cfg.turn_service.ticket_key.ok_or_else(|| {
        TurnServiceCliError::InvalidArgument(format!(
            "turn_service.ticket_key is not set in {}; pass --ticket-key <64-hex-chars>",
            expanded.display()
        ))
    })?;
    TurnTicketKeyring::from_hex_key(0, &hex_key).map_err(|source| TurnServiceCliError::Turn {
        context: "parsing turn_service.ticket_key as 32-byte hex TurnTicketKeyring key",
        source: Box::new(source.into()),
    })
}

/// Format discovered [`TurnServiceDescriptor`]s according to CLI flags (`--json`, `--ice-servers`,
/// or human-readable table).
fn format_lookup_output(
    services: &[TurnServiceDescriptor],
    ice_servers_only: bool,
    as_json: bool,
) -> std::result::Result<String, TurnServiceCliError> {
    if as_json {
        let mut items = Vec::with_capacity(services.len());
        for desc in services {
            let ice_server_template = desc.ice_server_base_url()?;
            items.push(LookupDescriptorJson {
                did: desc.body.did,
                public_key: desc.body.public_key.clone(),
                delegatee_public_key: desc.body.delegatee_public_key,
                process_epoch: desc.body.process_epoch,
                network_id: desc.body.network_id,
                server_kem_pubkey: desc.body.server_kem_pubkey.clone(),
                turn_url: desc.body.turn_url.clone(),
                ice_server_template,
                heartbeat_at_ms: desc.heartbeat_at_ms,
                fresh_for_ms: desc.body.fresh_for_ms,
                expires_at_ms: desc.body.expires_at_ms,
            });
        }
        return Ok(serde_json::to_string_pretty(&items)?);
    }
    if ice_servers_only {
        let mut templates = Vec::with_capacity(services.len());
        for desc in services {
            templates.push(desc.ice_server_base_url()?);
        }
        return Ok(templates.join(";"));
    }
    let mut lines = Vec::with_capacity(services.len().saturating_add(1));
    lines.push("Did, IceServerTemplate, ExpiresAtMs".to_string());
    for desc in services {
        let template = desc.ice_server_base_url()?;
        lines.push(format!(
            "{}, {}, {}",
            desc.body.did, template, desc.body.expires_at_ms
        ));
    }
    Ok(lines.join("\n"))
}

/// Format an [`AcquiredTurnTicket`] for stdout (`--json` or raw `ice_url`) plus optional `stderr`
/// notice.
fn format_ticket_output(
    acquired: &AcquiredTurnTicket,
    as_json: bool,
) -> std::result::Result<(String, Option<String>), TurnServiceCliError> {
    if as_json {
        let out = TicketJsonOutput {
            ice_url: acquired.ice_url.clone(),
            ice_server: acquired.to_webrtc_ice_server()?,
            expires_at_ms: acquired.expires_at_ms,
            turn_did: acquired.turn_did,
            turn_process_epoch: acquired.turn_process_epoch,
            server_kem_pubkey: acquired.server_kem_pubkey.clone(),
        };
        Ok((serde_json::to_string_pretty(&out)?, None))
    } else {
        let notice = format!(
            "Acquired anonymous TURN ticket from {} (expires_at_ms={}).",
            acquired.turn_did, acquired.expires_at_ms
        );
        Ok((acquired.ice_url.clone(), Some(notice)))
    }
}

/// Execute `rings-turn-service init`.
fn run_init_command(
    output: PathBuf,
    delegatee_key: PathBuf,
    public_ip: IpAddr,
) -> std::result::Result<(), TurnServiceCliError> {
    let expanded_output = expand_home(&output).map_err(|source| TurnServiceCliError::Node {
        context: format!("expanding output path {}", output.display()),
        source: Box::new(source),
    })?;
    if let Some(parent) = expanded_output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|source| TurnServiceCliError::Io {
            context: format!("creating config parent directory {}", parent.display()),
            source,
        })?;
    }
    let stored_key =
        NodeConfig::key_path_for_config(&delegatee_key, &expanded_output).map_err(|source| {
            TurnServiceCliError::Node {
                context: format!(
                    "normalizing delegatee_key {} against {}",
                    delegatee_key.display(),
                    expanded_output.display()
                ),
                source: Box::new(source),
            }
        })?;
    let daemon_cfg = build_init_daemon_config(PathBuf::from(stored_key), public_ip);
    let yaml = serde_saphyr::to_string(&daemon_cfg).map_err(|source| {
        TurnServiceCliError::YamlSerialize {
            context: "serializing TurnServiceDaemonConfig to YAML",
            source,
        }
    })?;
    fs::write(&expanded_output, yaml).map_err(|source| TurnServiceCliError::Io {
        context: format!("writing config to {}", expanded_output.display()),
        source,
    })?;
    load_or_create_api_token(&expanded_output, daemon_cfg.node.api_token_path.as_deref())?;
    tracing::info!(
        path = %expanded_output.display(),
        "wrote sample rings-turn-service configuration and initialized API token file"
    );
    Ok(())
}

/// Execute `rings-turn-service run`.
async fn run_daemon_command(args: RunArgs) -> std::result::Result<(), TurnServiceCliError> {
    let expanded_config =
        expand_home(&args.config).map_err(|source| TurnServiceCliError::Node {
            context: format!("expanding config path {}", args.config.display()),
            source: Box::new(source),
        })?;
    let config_path_str = expanded_config.to_string_lossy().to_string();
    let raw = fs::read_to_string(&expanded_config).map_err(|source| TurnServiceCliError::Io {
        context: format!("reading config from {}", expanded_config.display()),
        source,
    })?;
    let mut daemon_cfg: TurnServiceDaemonConfig =
        serde_saphyr::from_str(&raw).map_err(|source| TurnServiceCliError::Yaml {
            context: format!("parsing YAML config {}", expanded_config.display()),
            source: Box::new(source),
        })?;
    daemon_cfg
        .node
        .resolve_paths_relative_to(&expanded_config)
        .map_err(|source| TurnServiceCliError::Node {
            context: format!(
                "resolving config-relative paths in {}",
                expanded_config.display()
            ),
            source: Box::new(source),
        })?;
    if let Some(source_url) = args.bootstrap_seed {
        let seed = Seed::load(source_url.as_str())
            .await
            .map_err(|source| TurnServiceCliError::BootstrapSeed { source_url, source })?;
        daemon_cfg.node.bootstrap.peers.extend(seed.peers);
    }
    let mut options = NativeNodeRunOptions::new(config_path_str, daemon_cfg.node);
    options.storage_path = args.storage_path;
    options.storage_capacity = args.storage_capacity;
    options.api_token_path_override = args.api_token_path;
    options.api_allowed_origins_override = args.api_allowed_origins;
    options.allow_remote_external_api_override = args.allow_remote_external_api;
    run_turn_service_daemon(options, daemon_cfg.turn_service)
        .await
        .map_err(Into::into)
}

/// Execute `rings-turn-service sign`.
fn run_sign_command(args: SignArgs) -> std::result::Result<(), TurnServiceCliError> {
    if args.ttl_secs == 0 {
        return Err(TurnServiceCliError::InvalidArgument(
            "--ttl-secs must be greater than 0".to_string(),
        ));
    }
    let raw_spec = arg_or_stdin(&args.ice_servers)?;
    let keyring = load_ticket_keyring_from_args(&args)?;
    let now_ms = rings_core::utils::get_epoch_ms();
    let requested_expires_ms =
        now_ms.saturating_add(u128::from(args.ttl_secs).saturating_mul(1_000));
    let (principal_did, effective_expires_ms) = match args.did {
        Some(did) => (did, requested_expires_ms),
        None => {
            let delegatee_key = load_delegatee_key_from_args(&args)?;
            let delegation = delegatee_key.delegation();
            delegation
                .verify_delegator_authorization_at(now_ms)
                .map_err(|source| TurnServiceCliError::Core {
                    context: "validating delegatee_key authorization".to_string(),
                    source: Box::new(source.into()),
                })?;
            DelegationHorizon::of(&delegation)
                .admitted_at(now_ms)
                .map_err(|source| TurnServiceCliError::Node {
                    context: "delegatee_key expires too soon to mint TURN credentials safely"
                        .to_string(),
                    source: Box::new(source),
                })?;
            let deleg_exp_ms = delegation.expires_at_ms();
            (
                delegatee_key.delegator_did(),
                requested_expires_ms.min(deleg_exp_ms),
            )
        }
    };
    let expires_at_u64 = u64::try_from(effective_expires_ms).unwrap_or(u64::MAX);
    let signed = mint_ice_servers_with_ticket_keyring(
        &raw_spec,
        &keyring,
        TurnTicketSubject::PrincipalLease(principal_did),
        expires_at_u64,
    )
    .map_err(|source| TurnServiceCliError::Node {
        context: "minting stateless TURN lease credentials".to_string(),
        source: Box::new(source),
    })?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&signed)?);
    } else {
        println!("{}", signed.ice_servers);
    }
    Ok(())
}

/// Execute a parsed `rings-turn-service` CLI invocation.
pub async fn run_cli(cli: Cli) -> std::result::Result<(), TurnServiceCliError> {
    run_command(cli.command).await
}

/// Execute a `rings-turn-service` subcommand.
pub async fn run_command(command: Commands) -> std::result::Result<(), TurnServiceCliError> {
    let default_filter = match &command {
        Commands::Init { .. } | Commands::Run(_) => "info",
        Commands::Lookup(_) | Commands::Ticket(_) | Commands::Sign(_) => "error",
    };
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter)),
        )
        .try_init();

    match command {
        Commands::Init {
            output,
            delegatee_key,
            public_ip,
        } => run_init_command(output, delegatee_key, public_ip),
        Commands::Run(args) => run_daemon_command(args).await,
        Commands::Lookup(args) => {
            let client = build_rpc_client(&args.client)?;
            let services = lookup_turn_services_via_rpc(&client, args.include_expired)
                .await
                .map_err(|source| TurnServiceCliError::Node {
                    context: "looking up TURN services via running node".to_string(),
                    source: Box::new(source),
                })?;
            let out = format_lookup_output(&services, args.ice_servers, args.json)?;
            println!("{out}");
            Ok(())
        }
        Commands::Ticket(args) => {
            if args.ttl_secs == 0 {
                return Err(TurnServiceCliError::InvalidArgument(
                    "--ttl-secs must be greater than 0".to_string(),
                ));
            }
            let client = build_rpc_client(&args.client)?;
            let acquired = request_turn_ticket_via_rpc(
                &client,
                Duration::from_secs(args.ttl_secs),
                args.target_did,
            )
            .await
            .map_err(|source| TurnServiceCliError::Node {
                context: "acquiring anonymous TURN ticket over onion invoke".to_string(),
                source: Box::new(source),
            })?;
            let (stdout_text, stderr_notice) = format_ticket_output(&acquired, args.json)?;
            if let Some(notice) = stderr_notice {
                eprintln!("{notice}");
            }
            println!("{stdout_text}");
            Ok(())
        }
        Commands::Sign(args) => run_sign_command(args),
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::unwrap_used
)]
mod tests {
    use std::sync::Arc;

    use rings_core::ecc::SecretKey;
    use rings_core::message::MessageSigner;

    use super::*;
    use crate::TurnServiceDescriptorBody;

    #[test]
    fn init_generates_valid_matching_ipv4_and_ipv6_turn_configs() {
        let clock: rings_core::utils::SharedClock = Arc::new(rings_core::utils::SystemClock);

        for public_ip in [
            IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)),
            IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111)),
        ] {
            let cfg = build_init_daemon_config(PathBuf::from("~/.rings/delegatee_key"), public_ip);
            let yaml = serde_saphyr::to_string(&cfg).expect("serialize init config");
            let parsed: TurnServiceDaemonConfig =
                serde_saphyr::from_str(&yaml).expect("parse init config");
            assert_eq!(parsed.turn_service.public_ip, Some(public_ip));
            assert_eq!(parsed.turn_service.advertised_ip, Some(public_ip));
            assert_eq!(
                parsed.turn_service.listen_addr.ip().is_ipv4(),
                public_ip.is_ipv4()
            );
            let server_cfg = parsed
                .turn_service
                .to_turn_server_config(Arc::clone(&clock))
                .expect("generated config must pass TurnServerConfig validation");
            assert_eq!(server_cfg.advertised_ip, Some(public_ip));
        }
    }

    #[test]
    fn run_config_resolves_relative_delegator_key_against_config_parent() {
        let mut cfg = build_init_daemon_config(
            PathBuf::from("~/.rings/delegatee_key"),
            IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)),
        );
        cfg.node.delegator_key = Some("secrets/delegator.key".to_string());
        cfg.node
            .resolve_paths_relative_to("/etc/rings/rings-turn-service.yaml")
            .expect("resolve relative delegator_key");
        assert_eq!(
            cfg.node.delegator_key.as_deref(),
            Some("/etc/rings/secrets/delegator.key")
        );
    }

    #[test]
    fn load_node_config_any_accepts_both_rings_config_and_turn_daemon_config() {
        let dir = tempfile::tempdir().expect("tempdir");
        let node_cfg_path = dir.path().join("config.yaml");
        let node_cfg = NodeConfig::new("delegatee_key");
        node_cfg
            .write_fs(node_cfg_path.to_str().expect("utf8 path"))
            .expect("write node config");

        let (_, loaded_plain) =
            load_node_config_any(node_cfg_path.to_str().expect("utf8 path")).expect("load plain");
        assert_eq!(
            Path::new(&loaded_plain.delegatee_key),
            dir.path().join("delegatee_key")
        );

        let daemon_cfg_path = dir.path().join("rings-turn-service.yaml");
        let daemon_cfg = build_init_daemon_config(
            PathBuf::from("delegatee_key"),
            IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)),
        );
        fs::write(
            &daemon_cfg_path,
            serde_saphyr::to_string(&daemon_cfg).expect("yaml"),
        )
        .expect("write daemon config");
        let (_, loaded_daemon) = load_node_config_any(daemon_cfg_path.to_str().expect("utf8 path"))
            .expect("load daemon");
        assert_eq!(
            Path::new(&loaded_daemon.delegatee_key),
            dir.path().join("delegatee_key")
        );
    }

    #[test]
    fn format_lookup_and_sign_outputs_preserve_templates_and_webrtc_credentials() {
        let account_key = SecretKey::random();
        let now_ms = 1_700_000_000_000_u128;
        let delegatee_key =
            DelegateeKey::new_with_seckey_at(&account_key, 3_600_000, now_ms).expect("delegatee");
        let server_kem_key = rings_core::crypto::hybrid::kem::Secp256k1MlKem768SecretKey::random()
            .expect("generate server kem key");
        let server_kem_pubkey = server_kem_key.public_key().expect("server kem pubkey");
        let body = TurnServiceDescriptorBody {
            did: account_key.address().into(),
            public_key: VerificationPublicKey::Secp256k1(account_key.pubkey()),
            delegatee_public_key: delegatee_key.delegatee_public_key(),
            process_epoch: OnionProcessEpoch::new([7_u8; 16]),
            network_id: 1,
            server_kem_pubkey,
            turn_url: "turn://turn.rings.example:3478?transport=tcp".to_string(),
            fresh_for_ms: 90_000,
            expires_at_ms: u64::try_from(now_ms + 600_000).expect("expires_at_ms fits u64"),
        };
        let desc = TurnServiceDescriptor::new_signed(body, MessageSigner::new(&delegatee_key, 1))
            .expect("sign descriptor");

        let ice_template = format_lookup_output(std::slice::from_ref(&desc), true, false)
            .expect("format --ice-servers");
        assert!(ice_template.starts_with("turn://turn.rings.example:3478?transport=tcp&kem="));

        let json_list =
            format_lookup_output(std::slice::from_ref(&desc), false, true).expect("format --json");
        let parsed_json: serde_json::Value = serde_json::from_str(&json_list).expect("valid json");
        assert_eq!(
            parsed_json
                .pointer("/0/ice_server_template")
                .and_then(serde_json::Value::as_str),
            Some(ice_template.as_str())
        );

        let spec = format!("stun://stun.l.google.com:19302;{ice_template}");
        let keyring = TurnTicketKeyring::from_active_key(0, [0x77; 32]);
        let signed = mint_ice_servers_with_ticket_keyring(
            &spec,
            &keyring,
            TurnTicketSubject::PrincipalLease(delegatee_key.delegator_did()),
            u64::try_from(now_ms + 3_600_000).expect("u64"),
        )
        .expect("mint ice servers");
        assert_eq!(signed.webrtc_ice_servers.len(), 2);
        let stun_entry = signed.webrtc_ice_servers.first().expect("stun entry");
        let turn_entry = signed.webrtc_ice_servers.get(1).expect("turn entry");
        assert!(stun_entry.username.is_none());
        assert!(turn_entry
            .username
            .as_deref()
            .is_some_and(|u| u.starts_with("tkt-")));
        assert!(turn_entry.credential.is_some());
        assert_eq!(turn_entry.urls, vec![
            "turn:turn.rings.example:3478?transport=tcp".to_string()
        ]);
    }
}
