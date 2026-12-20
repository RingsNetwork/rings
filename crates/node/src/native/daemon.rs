//! Foreground native node lifecycle shared by `rings run` and external daemon binaries.
//!
//! Opens authoritative persistent [`NodeStores`], builds a [`Node`], installs optional
//! [`NativeDaemonHooks`] (DHT registrations, protocol/Kleisli backends, cooperative shutdown),
//! starts the application service, delegation signing-horizon task, internal/external JSON-RPC
//! HTTP endpoints, [`BootstrapSupervisor`], optional DNS relay, optional TUN gateway, and
//! optional onion HTTP proxy, and performs cooperative shutdown on `SIGINT`/`SIGTERM`.

use std::future::Future;
#[cfg(feature = "proxy")]
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use rings_core::chunk::ReassemblyLimits;
use rings_core::utils::get_epoch_ms;
use tokio::task::JoinError;
use tokio::task::JoinSet;

#[cfg(feature = "dns")]
use crate::dns_relay;
#[cfg(feature = "dns")]
use crate::dns_relay::ServiceOffer;
#[cfg(feature = "dns")]
use crate::dns_relay::ServicesConfig;
#[cfg(feature = "dns")]
use crate::extension::protocols::relay::RelayHandle;
use crate::measure::PeriodicMeasure;
use crate::native::api_auth::load_or_create_api_token;
use crate::native::api_auth::ApiSecurity;
use crate::native::bootstrap::BootstrapSupervisor;
use crate::native::bootstrap::BootstrapTargets;
use crate::native::config;
use crate::native::endpoint::run_external_api;
use crate::native::endpoint::run_internal_api_with_gateway;
use crate::native::endpoint::NativeEndpointError;
use crate::native::endpoint::OptionalGatewayStatus;
#[cfg(feature = "tun")]
use crate::native::gateway::NativeGatewayError;
#[cfg(feature = "tun")]
use crate::native::gateway::NativeGatewayRunner;
use crate::native::horizon::run_signing_horizon;
use crate::native::horizon::DelegationRenewalPaths;
use crate::native::stores::NodeStores;
use crate::node::Node;
use crate::node::NodeBuilder;
use crate::node::NodeConfig;
#[cfg(feature = "proxy")]
use crate::onion::proxy::http::run_onion_http_proxy;
#[cfg(feature = "proxy")]
use crate::onion::proxy::http::OnionHttpProxyOptions;
use crate::prelude::StopSource;
use crate::prelude::StopToken;

/// Maximum wall-clock bound allotted to each foreground shutdown step (`gateway`, `node`
/// listener drain, and [`Node::close_owned`]).
pub const FOREGROUND_CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Desired soft file-descriptor limit (`RLIMIT_NOFILE`) for a native Rings daemon (#1317).
pub const TARGET_NOFILE_SOFT_LIMIT: u64 = 65_536;

/// macOS / BSD fallback soft file-descriptor limit (`OPEN_MAX` / `kern.maxfilesperproc`, #1317).
pub const FALLBACK_NOFILE_SOFT_LIMIT: u64 = 10_240;

/// Minimum recommended soft file-descriptor limit before logging a startup warning (#1317).
pub const MIN_RECOMMENDED_NOFILE_SOFT_LIMIT: u64 = 4_096;

/// Raise the process soft `RLIMIT_NOFILE` limit toward [`TARGET_NOFILE_SOFT_LIMIT`] (capped by
/// `rlim_max` and falling back to [`FALLBACK_NOFILE_SOFT_LIMIT`] on macOS where `setrlimit` rejects
/// values above `OPEN_MAX = 10240`) so native daemons spawned under `launchd` (`256`) or low shell
/// ulimits do not fail with `EMFILE (Too many open files)` (#1317).
///
/// Returns the effective `(soft, hard)` file-descriptor limits after attempting any raise.
pub fn raise_nofile_soft_limit() -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `lim` is a valid mutable `libc::rlimit` struct on the stack.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
            return None;
        }
        let target: libc::rlim_t = TARGET_NOFILE_SOFT_LIMIT as libc::rlim_t;
        let fallback: libc::rlim_t = FALLBACK_NOFILE_SOFT_LIMIT as libc::rlim_t;
        let cap = |wanted: libc::rlim_t, max: libc::rlim_t| -> libc::rlim_t {
            if max == libc::RLIM_INFINITY {
                wanted
            } else {
                wanted.min(max)
            }
        };
        for candidate in [cap(target, lim.rlim_max), cap(fallback, lim.rlim_max)] {
            if candidate > lim.rlim_cur {
                let desired = libc::rlimit {
                    rlim_cur: candidate,
                    rlim_max: lim.rlim_max,
                };
                // SAFETY: `desired` is a valid `libc::rlimit` with `rlim_cur <= rlim_max`.
                if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &desired) } == 0 {
                    lim.rlim_cur = candidate;
                    break;
                }
            }
        }
        /// Convert platform `libc::rlim_t` (`u32` or `u64`) to `u64` without casts or redundant conversions.
        fn rlim_to_u64(value: impl Into<u64>) -> u64 {
            value.into()
        }
        let soft = rlim_to_u64(lim.rlim_cur);
        let hard = rlim_to_u64(lim.rlim_max);
        if soft < MIN_RECOMMENDED_NOFILE_SOFT_LIMIT {
            tracing::warn!(
                soft_limit = soft,
                hard_limit = hard,
                recommended_min = MIN_RECOMMENDED_NOFILE_SOFT_LIMIT,
                "process file-descriptor soft limit (RLIMIT_NOFILE) is low; raise ulimit -n or service LimitNOFILE/NumberOfFiles to prevent EMFILE"
            );
        } else {
            tracing::debug!(
                soft_limit = soft,
                hard_limit = hard,
                "configured process file-descriptor soft limit (RLIMIT_NOFILE)"
            );
        }
        Some((soft, hard))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Runtime options for [`run_foreground_node`].
#[derive(Clone, Debug)]
pub struct NativeNodeRunOptions {
    /// Filesystem path of the node configuration file (used to resolve relative API token paths).
    pub config_path: String,
    /// Parsed native node configuration (after any CLI overrides have been applied).
    pub config: config::Config,
    /// Optional root directory overriding both `data_storage` and `measure_storage`.
    pub storage_path: Option<String>,
    /// Optional capacity override applied when `storage_path` is set.
    pub storage_capacity: Option<u32>,
    /// Inbound chunk reassembly bounds for the underlying [`Node`].
    pub reassembly_limits: ReassemblyLimits,
    /// Optional override for `config.api_token_path`.
    pub api_token_path_override: Option<String>,
    /// Optional override for `config.api_allowed_origins` when non-empty.
    pub api_allowed_origins_override: Vec<String>,
    /// When `true`, forces `config.allow_remote_external_api = true`.
    pub allow_remote_external_api_override: bool,
}

impl NativeNodeRunOptions {
    /// Construct foreground run options over `config_path` and `config` with default overrides.
    pub fn new(config_path: impl Into<String>, config: config::Config) -> Self {
        Self {
            config_path: config_path.into(),
            config,
            storage_path: None,
            storage_capacity: None,
            reassembly_limits: ReassemblyLimits::default(),
            api_token_path_override: None,
            api_allowed_origins_override: Vec::new(),
            allow_remote_external_api_override: false,
        }
    }
}

/// Typed failures returned by the native foreground daemon lifecycle and [`NativeDaemonHooks`].
#[derive(Debug, thiserror::Error)]
pub enum NativeDaemonError {
    /// Core node, config, store, or extension failure.
    #[error("{0}")]
    Node(#[source] Box<crate::error::Error>),
    /// API authentication token or origin-policy configuration failure.
    #[error("{0}")]
    ApiSecurity(#[from] crate::native::api_auth::ApiSecurityError),
    /// Periodic measurement storage initialization failure.
    #[error("{0}")]
    Measure(#[from] crate::measure::MeasureRuntimeError),
    /// DNS relay open/setup failure.
    #[cfg(feature = "dns")]
    #[error("{0}")]
    DnsRelayOpen(#[source] Box<crate::dns_relay::OpenError>),
    /// Running DNS relay server stopped with an error.
    #[cfg(feature = "dns")]
    #[error("DNS relay stopped: {0}")]
    DnsRelay(#[from] rings_dns_relay::DnsRelayError),
    /// Native HTTP JSON-RPC endpoint failure.
    #[error("{context}: {source}")]
    Endpoint {
        /// Which HTTP API surface failed.
        context: &'static str,
        /// Underlying endpoint error.
        #[source]
        source: NativeEndpointError,
    },
    /// Foreground TUN gateway setup, loop, or teardown failure.
    #[cfg(feature = "tun")]
    #[error("{0}")]
    Gateway(#[from] NativeGatewayError),
    /// Configured `onion_http_proxy_addr` could not be parsed as a socket address.
    #[cfg(feature = "proxy")]
    #[error("invalid onion_http_proxy_addr: {0}")]
    InvalidProxyAddress(#[from] std::net::AddrParseError),
    /// Optional Cargo feature required by the active configuration is not compiled in.
    #[error("{0}")]
    FeatureDisabled(&'static str),
    /// OS signal or process I/O failure.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// Foreground task panicked or was cancelled unexpectedly.
    #[error("{task} task failed: {source}")]
    TaskJoin {
        /// Human-readable task name.
        task: &'static str,
        /// Underlying Tokio join error.
        #[source]
        source: JoinError,
    },
    /// A long-lived foreground subsystem exited unexpectedly before shutdown was requested.
    #[error("{0}")]
    UnexpectedTaskExit(&'static str),
    /// A shutdown step exceeded [`FOREGROUND_CLEANUP_TIMEOUT`].
    #[error("{operation} did not finish within {timeout:?}")]
    CleanupTimeout {
        /// Name of the cleanup step that timed out.
        operation: &'static str,
        /// Configured shutdown budget.
        timeout: Duration,
    },
    /// A foreground service task failed with an explicit context label.
    #[error("{context}: {source}")]
    Service {
        /// Human-readable service name.
        context: &'static str,
        /// Underlying node error.
        #[source]
        source: Box<crate::error::Error>,
    },
    /// An external [`NativeDaemonHooks`] implementation returned a service-specific failure.
    #[error("{0}")]
    Hook(String),
    /// Multiple foreground or shutdown errors occurred concurrently.
    #[error("{0}")]
    Combined(String),
}

impl From<crate::error::Error> for NativeDaemonError {
    fn from(source: crate::error::Error) -> Self {
        Self::Node(Box::new(source))
    }
}

#[cfg(feature = "dns")]
impl From<crate::dns_relay::OpenError> for NativeDaemonError {
    fn from(source: crate::dns_relay::OpenError) -> Self {
        Self::DnsRelayOpen(Box::new(source))
    }
}

impl From<NativeEndpointError> for NativeDaemonError {
    fn from(source: NativeEndpointError) -> Self {
        Self::Endpoint {
            context: "HTTP API",
            source,
        }
    }
}

/// Extension hooks allowing external service binaries to attach custom DHT registrations,
/// [`Node`] protocols or onion Kleisli backends, and cooperative shutdown steps onto the standard
/// native node daemon lifecycle.
#[async_trait]
pub trait NativeDaemonHooks: Send + 'static {
    /// Customize [`NodeBuilder`] (e.g. via [`NodeBuilder::register_task`]) before the [`Node`] is
    /// constructed.
    fn configure_builder(
        &mut self,
        builder: NodeBuilder,
    ) -> std::result::Result<NodeBuilder, NativeDaemonError> {
        Ok(builder)
    }

    /// Install protocols, custom local RPC methods, or onion Kleisli backends on `node` before its
    /// application outlet is claimed and the listener starts.
    async fn configure_node(
        &mut self,
        _node: &Arc<Node>,
    ) -> std::result::Result<(), NativeDaemonError> {
        Ok(())
    }

    /// Run service-specific cleanup after the foreground node listener and [`Node::close_owned`]
    /// have completed.
    async fn shutdown(&mut self) -> std::result::Result<(), NativeDaemonError> {
        Ok(())
    }
}

impl NativeDaemonHooks for () {}

/// Run a full foreground native Rings node until `SIGINT`/`SIGTERM` or a fatal task exit.
pub async fn run_foreground_node<H: NativeDaemonHooks>(
    options: NativeNodeRunOptions,
    mut hooks: H,
) -> std::result::Result<(), NativeDaemonError> {
    let _ = raise_nofile_soft_limit();
    let mut c = options.config;
    let pc = NodeConfig::try_from(c.clone())?;
    let api_security = configure_api_security(
        &options.config_path,
        &mut c,
        options.api_token_path_override,
        options.api_allowed_origins_override,
        options.allow_remote_external_api_override,
    )?;
    #[cfg(feature = "proxy")]
    let onion_http_proxy = onion_http_proxy_options(&c)?;
    #[cfg(not(feature = "proxy"))]
    if c.onion_http_proxy_addr.is_some() {
        return Err(NativeDaemonError::FeatureDisabled(
            "onion_http_proxy_addr requires building with the `proxy` Cargo feature",
        ));
    }
    let (data_storage, measure_storage) =
        run_storage_configs(options.storage_path, options.storage_capacity, &c);
    #[cfg(feature = "dns")]
    let service_offer = c.services.as_ref().map(ServicesConfig::offer).transpose()?;
    #[cfg(not(feature = "dns"))]
    let service_offer = None;
    let node = build_node(
        &pc,
        data_storage,
        measure_storage,
        options.reassembly_limits,
        service_offer,
        &mut hooks,
    )
    .await?;
    println!("Did: {}", node.swarm.did());
    hooks.configure_node(&node).await?;
    // The relay is an opt-in extension owning its own engine: it serves TCP/UDP tunnels, the
    // ports this node serves through DNS relays, and the ingress of a DNS relay it runs.
    #[cfg(feature = "dns")]
    let (relay, dns_relay) = {
        let relay = RelayHandle::install(&node.extensions())?;
        let (services, relaying) = (c.services.as_ref(), c.dns_relay.as_ref());
        let dns_relay = dns_relay::open(services, relaying, &node, &relay).await?;
        (relay, dns_relay)
    };
    #[cfg(feature = "tun")]
    let gateway_enabled = c.enabled_gateway().is_some();
    #[cfg(not(feature = "tun"))]
    let gateway_enabled = false;
    #[cfg(feature = "proxy")]
    let proxy_enabled = onion_http_proxy.is_some();
    #[cfg(not(feature = "proxy"))]
    let proxy_enabled = false;
    let needs_onion_runtime =
        node.onion_role().registers_relay() || gateway_enabled || proxy_enabled;
    let onion = needs_onion_runtime
        .then(|| node.onion_circuit())
        .transpose()?;
    #[cfg(feature = "tun")]
    let gateway_runner = match (c.enabled_gateway().cloned(), onion.as_ref()) {
        (Some(config), Some(onion)) => Some(NativeGatewayRunner::new(
            node.clone(),
            onion.clone(),
            config,
        )?),
        _ => None,
    };
    #[cfg(not(feature = "tun"))]
    let gateway_runner: OptionalGatewayRunner = None;
    #[cfg(feature = "tun")]
    let gateway_status: OptionalGatewayStatus = gateway_runner
        .as_ref()
        .map(NativeGatewayRunner::status_handle);
    #[cfg(not(feature = "tun"))]
    let gateway_status: OptionalGatewayStatus = None;
    // Managed bootstrap targets fail fast on invalid configuration; their supervisor is spawned
    // with the other run-owned tasks below and its evidence is the backend's observer.
    let renewal = DelegationRenewalPaths::from_config(&c)?;
    let bootstrap_targets = BootstrapTargets::from_config(c.bootstrap, node.did())?;
    let bootstrap = BootstrapSupervisor::over_node(bootstrap_targets, node.clone());
    let stop = StopSource::new();
    // Claim the application router onto `Swarm` before the listener starts, so no inbound
    // application data is discarded unclaimed.
    let application = node.application_service(
        bootstrap.as_ref().map(BootstrapSupervisor::observer),
        stop.token(),
    )?;
    let gateway_configured = gateway_runner.is_some();
    let gateway_task = start_gateway(gateway_runner, stop.token()).await?;

    let mut tasks = JoinSet::new();
    tasks.spawn(serve_application(application, stop.token()));
    // Renew the delegation in process before its signing horizon when `delegator_key` is
    // configured (#1153), and end at the horizon otherwise (#1063).
    let horizon_node = node.clone();
    tasks.spawn(async move {
        Err(run_signing_horizon(horizon_node, renewal, get_epoch_ms)
            .await
            .into())
    });
    let processor_task = spawn_processor(node.clone(), stop.token());
    spawn_apis(
        &mut tasks,
        c.internal_api_port,
        c.external_api_addr,
        node.clone(),
        gateway_status,
        api_security,
    );
    if let Some(supervisor) = bootstrap {
        let bootstrap_stop = stop.token();
        tasks.spawn(async move {
            // Returns only on stop, which the select below requests before aborting the set.
            supervisor.run(bootstrap_stop).await;
            Ok(())
        });
    }
    #[cfg(feature = "dns")]
    if let Some(dns_relay) = dns_relay {
        let dns_relay_stop = stop.token();
        tasks.spawn(async move {
            dns_relay
                .run(dns_relay_stop.stopped())
                .await
                .map_err(NativeDaemonError::from)
        });
    }
    #[cfg(feature = "proxy")]
    match (onion_http_proxy, onion) {
        (Some(proxy_options), Some(onion)) => {
            let proxy_node = node.clone();
            tasks.spawn(async move {
                run_onion_http_proxy(proxy_options, proxy_node, onion)
                    .await
                    .map_err(|source| NativeDaemonError::Service {
                        context: "Onion HTTP proxy stopped",
                        source: Box::new(source),
                    })
            });
        }
        (_, onion) => drop(onion),
    }
    #[cfg(not(feature = "proxy"))]
    drop(onion);
    #[cfg(feature = "dns")]
    drop(relay);
    await_foreground_exit(
        stop,
        tasks,
        gateway_task,
        processor_task,
        node,
        gateway_configured,
        &mut hooks,
    )
    .await
}

/// Run `service`, the application inbox's server stopping on `stop`, to completion; the swarm
/// going away first, which no running node reaches, is an error.
async fn serve_application(
    service: impl Future<Output = ()>,
    stop: StopToken,
) -> std::result::Result<(), NativeDaemonError> {
    service.await;
    if stop.should_stop() {
        Ok(())
    } else {
        Err(NativeDaemonError::UnexpectedTaskExit(
            "application inbox closed unexpectedly",
        ))
    }
}

/// The data and measure storage of the run: under `storage_path` when given, else as configured.
fn run_storage_configs(
    storage_path: Option<String>,
    storage_capacity: Option<u32>,
    c: &config::Config,
) -> (config::StorageConfig, config::StorageConfig) {
    let Some(storage_path) = storage_path else {
        return (c.data_storage.clone(), c.measure_storage.clone());
    };
    let storage_path = Path::new(&storage_path);
    let data_path = storage_path.join("data").to_string_lossy().to_string();
    let measure_path = storage_path.join("measure").to_string_lossy().to_string();
    let capacity = storage_capacity.unwrap_or(config::DEFAULT_STORAGE_CAPACITY);
    (
        config::StorageConfig::new(&data_path, capacity),
        config::StorageConfig::new(&measure_path, capacity),
    )
}

/// Optional DNS service offer announced by [`build_node`].
#[cfg(feature = "dns")]
type OptionalServiceOffer = Option<ServiceOffer>;
/// Placeholder service offer slot when built without the `dns` feature.
#[cfg(not(feature = "dns"))]
type OptionalServiceOffer = Option<std::convert::Infallible>;

/// Open the run's stores and build its [`Node`] over them, announcing `service_offer` through
/// DNS relays when there is one and applying `hooks`.
async fn build_node<H: NativeDaemonHooks>(
    pc: &NodeConfig,
    data_storage: config::StorageConfig,
    measure_storage: config::StorageConfig,
    reassembly_limits: ReassemblyLimits,
    service_offer: OptionalServiceOffer,
    hooks: &mut H,
) -> std::result::Result<Arc<Node>, NativeDaemonError> {
    let stores = NodeStores::open(&data_storage, &measure_storage).await?;
    let measure =
        PeriodicMeasure::new_with_shared_clock(stores.measure, pc.clock().clone()).await?;

    let builder = NodeBuilder::from_config(pc)?
        .storage(stores.data)
        .relay_storage(stores.relay)
        .removal_storage(stores.removals)
        .onion_entry_guard_storage(stores.guards)
        .replay_storage(stores.replay)
        .measure(measure)
        .stores_released(stores.released)
        .reassembly_limits(reassembly_limits);
    #[cfg(feature = "dns")]
    let builder = match service_offer {
        Some(offer) => builder.announce_services(offer),
        None => builder,
    };
    #[cfg(not(feature = "dns"))]
    let _ = service_offer;
    let builder = hooks.configure_builder(builder)?;
    Ok(Arc::new(builder.build()?))
}

/// The onion HTTP proxy the configuration asks for, if any.
#[cfg(feature = "proxy")]
fn onion_http_proxy_options(
    c: &config::Config,
) -> std::result::Result<Option<OnionHttpProxyOptions>, NativeDaemonError> {
    let Some(addr) = c.onion_http_proxy_addr.as_deref() else {
        return Ok(None);
    };
    Ok(Some(OnionHttpProxyOptions {
        listen_addr: addr.parse::<SocketAddr>()?,
        max_connections: c.onion_http_proxy_max_connections,
        header_timeout: Duration::from_secs(c.onion_http_proxy_header_timeout_secs),
    }))
}

/// One task the run owns, awaited or aborted by its owner: a [`JoinSet`] of that one task, so
/// the run spawns nothing detached (the node crate forbids detached spawns, `clippy.toml`).
#[doc(hidden)]
pub struct OwnedTask<T>(JoinSet<T>);

impl<T: Send + 'static> OwnedTask<T> {
    /// Run `task` on the current runtime, owned by the returned handle; dropping the handle
    /// aborts it.
    pub fn spawn(task: impl Future<Output = T> + Send + 'static) -> Self {
        let mut set = JoinSet::new();
        set.spawn(task);
        Self(set)
    }

    /// Abort the task; awaiting it then yields a cancelled [`JoinError`], unless it had ended.
    pub fn abort(&mut self) {
        self.0.abort_all();
    }
}

impl<T: 'static> Future for OwnedTask<T> {
    type Output = Result<T, JoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        match self.0.poll_join_next(cx) {
            Poll::Ready(Some(result)) => Poll::Ready(result),
            Poll::Ready(None) | Poll::Pending => Poll::Pending,
        }
    }
}

/// Optional gateway runner type accepted by [`start_gateway`].
#[cfg(feature = "tun")]
pub type OptionalGatewayRunner = Option<NativeGatewayRunner>;
/// Placeholder gateway runner slot when built without the `tun` feature.
#[cfg(not(feature = "tun"))]
pub type OptionalGatewayRunner = Option<std::convert::Infallible>;

/// Start the gateway task, if one is configured, and wait for its startup barrier.
#[doc(hidden)]
pub async fn start_gateway(
    runner: OptionalGatewayRunner,
    stop: StopToken,
) -> std::result::Result<OwnedTask<std::result::Result<(), NativeDaemonError>>, NativeDaemonError> {
    let configured = runner.is_some();
    let (started, startup) = tokio::sync::oneshot::channel();
    let mut task = OwnedTask::spawn(async move {
        #[cfg(feature = "tun")]
        match runner {
            Some(runner) => runner
                .run_with_startup_barrier(stop, started)
                .await
                .map_err(NativeDaemonError::from),
            None => std::future::pending::<std::result::Result<(), NativeDaemonError>>().await,
        }
        #[cfg(not(feature = "tun"))]
        {
            let _ = (runner, stop, started);
            std::future::pending::<std::result::Result<(), NativeDaemonError>>().await
        }
    });
    await_gateway_startup(configured, startup, &mut task).await?;
    Ok(task)
}

/// Serve the internal API on port `internal` and the external API at `external`.
fn spawn_apis(
    tasks: &mut JoinSet<std::result::Result<(), NativeDaemonError>>,
    internal: u16,
    external: String,
    node: Arc<Node>,
    gateway_status: OptionalGatewayStatus,
    api_security: Arc<ApiSecurity>,
) {
    let internal_node = node.clone();
    let internal_security = api_security.clone();
    tasks.spawn(async move {
        run_internal_api_with_gateway(internal, internal_node, gateway_status, internal_security)
            .await
            .map_err(|source| NativeDaemonError::Endpoint {
                context: "internal API stopped",
                source,
            })
    });
    tasks.spawn(async move {
        run_external_api(external, node, api_security)
            .await
            .map_err(|source| NativeDaemonError::Endpoint {
                context: "external API stopped",
                source,
            })
    });
}

/// Run the node's listener until `stop`; stopping before it is an error.
#[doc(hidden)]
pub fn spawn_processor(
    node: Arc<Node>,
    stop: StopToken,
) -> OwnedTask<std::result::Result<(), NativeDaemonError>> {
    OwnedTask::spawn(async move {
        node.listen_with(stop.clone()).await;
        if stop.should_stop() {
            Ok(())
        } else {
            Err(NativeDaemonError::UnexpectedTaskExit(
                "node processor listener stopped unexpectedly",
            ))
        }
    })
}

/// Wait for a signal or the first service to exit, then stop everything: the services at once,
/// the gateway, the node listener, `Node::close_owned` (`leave`, `swarm.close`, measurement flush,
/// and store release), and finally [`NativeDaemonHooks::shutdown`].
async fn await_foreground_exit<H: NativeDaemonHooks>(
    stop: StopSource,
    tasks: JoinSet<std::result::Result<(), NativeDaemonError>>,
    gateway_task: OwnedTask<std::result::Result<(), NativeDaemonError>>,
    processor_task: OwnedTask<std::result::Result<(), NativeDaemonError>>,
    node: Arc<Node>,
    gateway_configured: bool,
    hooks: &mut H,
) -> std::result::Result<(), NativeDaemonError> {
    await_foreground_exit_with_signal(
        shutdown_signal(),
        stop,
        ForegroundExitTasks {
            tasks,
            gateway_task,
            processor_task,
            node,
            gateway_configured,
        },
        hooks,
    )
    .await
}

/// Owned tasks and daemon state awaited by [`await_foreground_exit_with_signal`].
#[doc(hidden)]
pub struct ForegroundExitTasks {
    /// Background service tasks aborted immediately on shutdown.
    pub tasks: JoinSet<std::result::Result<(), NativeDaemonError>>,
    /// Gateway task.
    pub gateway_task: OwnedTask<std::result::Result<(), NativeDaemonError>>,
    /// Node processor task drained cooperatively on shutdown.
    pub processor_task: OwnedTask<std::result::Result<(), NativeDaemonError>>,
    /// Node handle used for graceful shutdown.
    pub node: Arc<Node>,
    /// Whether the gateway was configured for this daemon.
    pub gateway_configured: bool,
}

/// Testable signal-injected variant of `await_foreground_exit`.
#[doc(hidden)]
pub async fn await_foreground_exit_with_signal<H: NativeDaemonHooks>(
    shutdown: impl Future<Output = std::result::Result<(), NativeDaemonError>>,
    stop: StopSource,
    foreground: ForegroundExitTasks,
    hooks: &mut H,
) -> std::result::Result<(), NativeDaemonError> {
    let ForegroundExitTasks {
        mut tasks,
        mut gateway_task,
        mut processor_task,
        node,
        gateway_configured,
    } = foreground;
    enum ForegroundExit {
        Signal(std::result::Result<(), NativeDaemonError>),
        Service(Option<Result<std::result::Result<(), NativeDaemonError>, JoinError>>),
        Gateway(Result<std::result::Result<(), NativeDaemonError>, JoinError>),
        Processor(Result<std::result::Result<(), NativeDaemonError>, JoinError>),
    }
    let exit = tokio::select! {
        signal = shutdown => ForegroundExit::Signal(signal),
        service = tasks.join_next() => ForegroundExit::Service(service),
        gateway = &mut gateway_task => ForegroundExit::Gateway(gateway),
        processor = &mut processor_task => ForegroundExit::Processor(processor),
    };
    stop.request_stop();
    // Stop request-serving tasks immediately, but keep the processor task separate so it can
    // flush measurements through its cooperative `listen_with` shutdown path.
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}

    let (primary, gateway_finished, processor_finished) = match exit {
        ForegroundExit::Signal(result) => (result, false, false),
        ForegroundExit::Service(result) => (joined_service_result(result), false, false),
        ForegroundExit::Gateway(result) => (joined_task_result(result, "gateway"), true, false),
        ForegroundExit::Processor(result) => {
            (joined_task_result(result, "node processor"), false, true)
        }
    };
    let gateway_cleanup = if gateway_configured && !gateway_finished {
        await_task_cleanup(&mut gateway_task, "gateway route cleanup").await
    } else {
        if !gateway_finished {
            gateway_task.abort();
        }
        Ok(())
    };
    let processor_cleanup = if processor_finished {
        Ok(())
    } else {
        await_task_cleanup(&mut processor_task, "node processor shutdown").await
    };
    drop((gateway_task, processor_task));
    let hooks_cleanup = hooks.shutdown().await;
    let processor_close = node
        .close_owned_with_drain_timeout(FOREGROUND_CLEANUP_TIMEOUT)
        .await
        .map_err(|source| NativeDaemonError::Service {
            context: "node close failed",
            source: Box::new(source),
        });
    combine_foreground_results(
        primary,
        gateway_cleanup,
        processor_cleanup,
        processor_close,
        hooks_cleanup,
    )
}

/// Applies CLI security overrides, initializes the API token file, and builds [`ApiSecurity`].
fn configure_api_security(
    config_path: &str,
    config: &mut config::Config,
    token_path_override: Option<String>,
    allowed_origin_overrides: Vec<String>,
    allow_remote_override: bool,
) -> std::result::Result<Arc<ApiSecurity>, NativeDaemonError> {
    if let Some(token_path) = token_path_override {
        config.api_token_path = Some(token_path);
    }
    if !allowed_origin_overrides.is_empty() {
        config.api_allowed_origins = allowed_origin_overrides;
    }
    if allow_remote_override {
        config.allow_remote_external_api = true;
    }
    let token = load_or_create_api_token(config_path, config.api_token_path.as_deref())?;
    println!("API authentication token file initialized.");
    ApiSecurity::new(
        token.into_secret(),
        &config.api_allowed_origins,
        config.allow_remote_external_api,
    )
    .map(Arc::new)
    .map_err(Into::into)
}

/// Normalizes the exit outcome of a foreground service task from `JoinSet::join_next`.
fn joined_service_result(
    result: Option<Result<std::result::Result<(), NativeDaemonError>, JoinError>>,
) -> std::result::Result<(), NativeDaemonError> {
    match result {
        Some(Ok(result)) => result,
        Some(Err(source)) => Err(NativeDaemonError::TaskJoin {
            task: "foreground service",
            source,
        }),
        None => Err(NativeDaemonError::UnexpectedTaskExit(
            "all foreground service tasks stopped",
        )),
    }
}

/// Normalizes a single joined task result, annotating join errors with `task`.
fn joined_task_result(
    result: Result<std::result::Result<(), NativeDaemonError>, JoinError>,
    task: &'static str,
) -> std::result::Result<(), NativeDaemonError> {
    match result {
        Ok(result) => result,
        Err(source) => Err(NativeDaemonError::TaskJoin { task, source }),
    }
}

/// Wait for `gateway_task` to pass its startup barrier when `configured`.
#[doc(hidden)]
pub async fn await_gateway_startup(
    configured: bool,
    startup: tokio::sync::oneshot::Receiver<()>,
    gateway_task: &mut OwnedTask<std::result::Result<(), NativeDaemonError>>,
) -> std::result::Result<(), NativeDaemonError> {
    if !configured {
        return Ok(());
    }
    match startup.await {
        Ok(()) => Ok(()),
        Err(_) => joined_task_result(gateway_task.await, "gateway startup"),
    }
}

/// Await `task` up to [`FOREGROUND_CLEANUP_TIMEOUT`], aborting on timeout.
#[doc(hidden)]
pub async fn await_task_cleanup(
    task: &mut OwnedTask<std::result::Result<(), NativeDaemonError>>,
    operation: &'static str,
) -> std::result::Result<(), NativeDaemonError> {
    match tokio::time::timeout(FOREGROUND_CLEANUP_TIMEOUT, &mut *task).await {
        Ok(result) => joined_task_result(result, operation),
        Err(_) => {
            task.abort();
            Err(NativeDaemonError::CleanupTimeout {
                operation,
                timeout: FOREGROUND_CLEANUP_TIMEOUT,
            })
        }
    }
}

/// Aggregates foreground run and shutdown cleanup errors without discarding typed identity
/// when only a single failure occurred.
fn combine_foreground_results(
    primary: std::result::Result<(), NativeDaemonError>,
    gateway_cleanup: std::result::Result<(), NativeDaemonError>,
    processor_cleanup: std::result::Result<(), NativeDaemonError>,
    processor_close: std::result::Result<(), NativeDaemonError>,
    hooks_cleanup: std::result::Result<(), NativeDaemonError>,
) -> std::result::Result<(), NativeDaemonError> {
    let mut errors = [
        ("foreground", primary),
        ("gateway cleanup", gateway_cleanup),
        ("processor cleanup", processor_cleanup),
        ("processor close", processor_close),
        ("daemon hook shutdown", hooks_cleanup),
    ]
    .into_iter()
    .filter_map(|(label, res)| res.err().map(|err| (label, err)))
    .collect::<Vec<_>>();
    match errors.len() {
        0 => Ok(()),
        1 => Err(errors.remove(0).1),
        _ => {
            let summary = errors
                .into_iter()
                .map(|(label, error)| format!("{label}: {error}"))
                .collect::<Vec<_>>()
                .join("; ");
            Err(NativeDaemonError::Combined(summary))
        }
    }
}

/// Waits for an OS termination signal (`SIGINT` or, on Unix, `SIGTERM`).
async fn shutdown_signal() -> std::result::Result<(), NativeDaemonError> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}
