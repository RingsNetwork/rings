//! Canonical [`Node`] runtime kernel (aliased as [`Processor`]).
//!
//! Unifies overlay swarm ownership, session-key rotation, background stabilization and
//! registration daemons, per-namespace [`Extensions`](crate::extension::ext::Extensions) routing,
//! built-in E2E and onion circuit runtimes, local RPC dispatch, and cooperative 5-phase store
//! release into one canonical handle (`#1378`).

use std::collections::BTreeMap;
use std::future::Future;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use futures::future::join_all;
use rings_core::chunk::ReassemblyLimits;
use rings_core::dht::Did;
use rings_core::dht::EntryStorage;
use rings_core::dht::DEFAULT_FINGER_TABLE_SIZE;
use rings_core::lifecycle::StopSource;
use rings_core::lifecycle::StopToken;
use rings_core::measure::MeasureImpl;
use rings_core::message::OriginQuotaConfig;
use rings_core::message::ReplayStorage;
use rings_core::storage::MemStorage;
use rings_core::swarm::Swarm;
use rings_core::swarm::SwarmBuilder;
#[cfg(all(test, feature = "node"))]
use rings_core::utils::get_epoch_ms;
use rings_core::utils::SharedClock;
use rings_core::utils::SharedRng;
use rings_runtime::sleep;
use serde::Deserialize;
use serde::Serialize;

use crate::error::Error;
use crate::error::Result;
use crate::extension::ext::Extensions;
use crate::extension::protocols::e2e::E2eInbox;
use crate::extension::protocols::e2e::TakeE2eEventsResponse;
use crate::extension::BackendObserver;
use crate::extension::DispatchDropCounters;
use crate::extension::DispatchDrops;
use crate::extension::NamespaceRouter;
use crate::measure::PeriodicMeasure;
use crate::observability::Observability;
use crate::onion::circuit::OnionIdleFloor;
use crate::onion::default_advertise_onion_exit;
use crate::onion::default_advertise_onion_relay;
use crate::onion::default_onion_exit_heartbeat_interval_secs;
use crate::onion::default_onion_exit_policy;
use crate::onion::default_onion_exit_services;
use crate::onion::default_onion_exit_ttl_secs;
#[cfg(feature = "node")]
use crate::onion::native::NativeOnionCircuitHandle;
use crate::onion::runtime::OnionRuntime;
use crate::onion::OnionEntryGuardStorage;
use crate::onion::OnionEntryGuards;
use crate::onion::OnionExitOffer;
use crate::onion::OnionExitPolicy;
use crate::onion::OnionExitRegistration;
use crate::onion::OnionProcessEpoch;
use crate::onion::OnionProcessEpochCell;
use crate::onion::OnionRole;
use crate::onion::OnionServiceName;
use crate::online::OnlineNodeType;
use crate::prelude::DelegateeKey;
use crate::registration::default_advertise_presence;
use crate::registration::default_online_node_heartbeat_interval_secs;
use crate::registration::default_online_node_ttl_secs;
use crate::registration::default_online_node_type;
use crate::registration::early_publish_armed;
use crate::registration::republish_due;
use crate::registration::validate_registration_timing;
use crate::registration::OnlineNodeRegistration;
use crate::registration::RegistrationContext;
use crate::registration::RegistrationReadiness;
use crate::registration::RegistrationTask;
use crate::release::StoresReleased;
use crate::tasks::NodeTasks;

/// Default deadline for flushing measurement snapshots during graceful shutdown.
const MEASUREMENT_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
/// Default timeout bounding each drain phase during [`Node::close_owned`].
pub(crate) const CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Builder for constructing a configured [`Node`].
mod builder;
/// Node, transport, and serialized network configuration types.
mod config;
/// Handshakes: by DID over the overlay, and over a peer's HTTP endpoint.
pub(crate) mod handshake;
use crate::horizon;
/// Built-in and custom local JSON-RPC primitives directly on [`Node`].
mod local_rpc;
mod messaging;
mod registration_daemon;
/// Directory lookups, descriptor publication, and onion route construction.
mod registry_lookup;
/// Node inspection, peer measurement views, and bounded operator snapshots.
mod status;
/// Replicated DHT entry reads, writes, and tombstones.
mod storage;

pub use builder::NodeBuilder;
pub use builder::ProcessorBuilder;
#[cfg(feature = "node")]
pub(crate) use config::parse_udp_port_range;
pub use config::register_network_transport_factory;
pub use config::resolve_network_config_descriptor;
pub use config::NetworkConfigDescriptor;
pub use config::NetworkParametersFactory;
pub use config::NodeConfig;
pub use config::NodeConfigSerialized;
pub use config::NodeNetworkParameters;
pub use config::ProcessorConfig;
pub use config::ProcessorConfigSerialized;
pub use config::SessionRotationCommit;
pub use config::TransportNetworkConfig;
pub use config::TurnCredentialMode;
pub use config::UdpPortRange;
pub use config::UdpPortRangeError;
pub use config::WebrtcNetworkParameters;
pub(crate) use handshake::HandshakeFailure;
pub(crate) use handshake::HandshakePeer;
pub use handshake::OfferReplyKind;
pub use horizon::DelegationHorizon;
pub(crate) use horizon::SessionKeyRing;
pub use horizon::SigningState;
pub use horizon::SIGNING_HORIZON_LEAD_MS;

impl crate::extension::ext::Extensions {
    /// Standalone empty registry over `node` (retaining `node` for unit-test callers that drop
    /// their local `Arc<Node>` while exercising [`Extensions`](crate::extension::ext::Extensions)
    /// directly).
    pub fn new(node: std::sync::Arc<Node>) -> Self {
        let swarm = node.swarm.clone();
        let session_keys = node.session_keys_arc().clone();
        let tasks = node.tasks().clone();
        Self::with_standalone_owner(&swarm, &session_keys, tasks, node)
    }
}
#[cfg(all(feature = "browser", target_family = "wasm"))]
pub(crate) use local_rpc::BrowserDirectoryEndpoint;
pub use local_rpc::LocalRpcMethod;
pub use local_rpc::LookupRegistryResponse;
pub use local_rpc::OnionEligibleStage;
pub use local_rpc::OnionInvokeRpcRequest;
pub use local_rpc::OnionInvokeRpcResponse;
pub use local_rpc::RegistryElementSnapshot;
pub use local_rpc::SigningHorizonSnapshot;
pub(crate) use registration_daemon::sleep_unless_stopped;
pub(crate) use storage::stoppable_storage_error;

/// Shared drop guard firing [`NodeTasks::stop`] only when the final [`Node`] clone drops.
pub(in crate::processor) struct TasksDropGuard(pub(in crate::processor) NodeTasks);

impl Drop for TasksDropGuard {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Awaits one shutdown drain phase bounded by `timeout`, logging a warning if the deadline elapses.
pub(crate) async fn await_close_phase<F>(
    phase_fut: F,
    timeout: Duration,
    phase: &'static str,
) -> bool
where
    F: Future<Output = ()>,
{
    let deadline = rings_runtime::sleep(timeout);
    futures::pin_mut!(phase_fut, deadline);
    match futures::future::select(phase_fut, deadline).await {
        futures::future::Either::Left(((), _)) => true,
        futures::future::Either::Right((timer, _)) => {
            match timer {
                Ok(()) => tracing::warn!(
                    phase,
                    timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                    "node close timed out waiting for shutdown phase"
                ),
                Err(error) => tracing::warn!(
                    phase,
                    ?error,
                    "node close timer unavailable while waiting for shutdown phase"
                ),
            }
            false
        }
    }
}

/// Canonical Rings [`Node`] runtime kernel (aliased as [`Processor`]).
///
/// Cloning shares the same node handle; publishes and listener generations from any clone are
/// serialized against each other.
#[derive(Clone)]
pub struct Node {
    /// Underlying overlay swarm instance.
    pub swarm: Arc<Swarm>,
    /// Live delegatee key and retained unexpired previous keys, shared across clones (#1153).
    session_keys: Arc<SessionKeyRing>,
    /// Abstract network parameters customizing this node's transport (#1291).
    network_parameters: Arc<dyn NodeNetworkParameters>,
    /// The process epoch `e_n` carried by every onion symbol this process registers (#834 D2).
    onion_process_epoch: OnionProcessEpochCell,
    /// Persistent onion entry-guard selection state shared across circuits.
    onion_entry_guards: Arc<OnionEntryGuards>,
    /// Interval between Chord ring stabilization ticks.
    stabilize_interval: Duration,
    /// Online-node presence registration definition for this node.
    online_node_registration: OnlineNodeRegistration,
    /// Optional periodic peer measurement tracker.
    measure: Option<Arc<PeriodicMeasure>>,
    /// Release witnesses of the persistent stores this node is built over (#1085).
    stores_released: StoresReleased,
    /// Stop source and task set shared by every clone (`crate::tasks`).
    tasks: NodeTasks,
    /// Shared drop witness stopping `tasks` only when the last `Node` clone drops.
    _tasks_drop_guard: Arc<TasksDropGuard>,
    /// Serializes listener generations across every clone and projection of this node.
    listener_lifecycle_lock: Arc<futures::lock::Mutex<()>>,
    /// Onion symbols this process registers (#834 D2).
    onion_role: OnionRole<OnionExitOffer>,
    /// Cover floor of this node's idle onion links (#880).
    onion_idle_floor: OnionIdleFloor,
    /// Socket binding and peer-IP admission settings for native `onion::udp` exits.
    onion_udp_bind_config: crate::onion::OnionUdpBindConfig,
    /// Periodic DHT registration tasks driven by the listener generation.
    registration_tasks: Vec<Arc<dyn RegistrationTask>>,
    /// Whether each registration task is stored at its owners (#866), in task order.
    registration_readiness: Arc<RegistrationReadiness>,
    /// Process-local bounded recorder backing the authenticated operator surface.
    observability: Arc<Observability>,
    /// Optional HTTP(S) proxy for remote JSON-RPC endpoints on native targets.
    remote_rpc_proxy: Option<crate::remote_endpoint::RemoteRpcProxy>,
    /// Shared per-namespace extension protocol registry (`"e2e"` pre-registered at build).
    extensions: Extensions,
    /// Counters recording application frames dropped by the namespace router.
    dispatch_drops: Arc<DispatchDrops>,
    /// Bounded inbox retaining inbound E2E handshake and stream-frame events.
    e2e_inbox: Arc<E2eInbox>,
    /// External local RPC methods installed on this node.
    custom_rpc: Arc<Mutex<BTreeMap<String, Arc<dyn LocalRpcMethod>>>>,
    /// Installed onion runtime slot, lazily initialized at most once across clones.
    pub(crate) onion_runtime: Arc<Mutex<Option<OnionRuntime>>>,
    /// Optional remote JSON-RPC directory endpoint captured for browser onion lookups.
    #[cfg(all(feature = "browser", target_family = "wasm"))]
    pub(in crate::processor) onion_directory_endpoint: Arc<Mutex<Option<BrowserDirectoryEndpoint>>>,
}

/// Compatibility alias for [`Node`].
pub type Processor = Node;

impl Node {
    /// Get this node's account [`Did`].
    pub fn did(&self) -> Did {
        self.swarm.did()
    }

    /// Return the [`SharedClock`] capability bound to this node.
    pub fn clock(&self) -> &SharedClock {
        self.swarm.clock()
    }

    /// Return the [`SharedRng`] capability bound to this node.
    pub fn rng(&self) -> &SharedRng {
        self.swarm.rng()
    }

    /// Borrows this node's shared [`SessionKeyRing`] handle.
    pub(crate) const fn session_keys_arc(&self) -> &Arc<SessionKeyRing> {
        &self.session_keys
    }

    /// Returns the currently active delegated session key for this node.
    pub(crate) fn delegatee_key(&self) -> DelegateeKey {
        self.session_keys.current()
    }

    /// Returns the currently active ephemeral hybrid KEM public key advertised in this node's
    /// descriptors (#1404).
    pub fn onion_kem_public_key(
        &self,
    ) -> rings_core::crypto::hybrid::kem::Secp256k1MlKem768PublicKey {
        self.session_keys.onion_kem_public_key()
    }

    /// Return the active session key followed by any retained previous keys that have not yet
    /// expired at `now_ms` (#1153).
    pub(crate) fn decryption_keys_at(&self, now_ms: u128) -> Vec<DelegateeKey> {
        self.session_keys.decryption_keys_at(now_ms)
    }

    /// Mint, validate, persist, and install a replacement session key at `now_ms` through
    /// [`SessionKeyRing::renew_with_kem`], updating the swarm transport and session-bound transport
    /// credentials via a strict two-phase commit (#1153, #1291, #1404).
    ///
    /// Pre-generates the replacement onion KEM keypair under a short RNG lock scope so neither
    /// `mint` nor `persist` (which may perform disk I/O or acquire the swarm RNG) executes while
    /// holding the RNG mutex.
    pub(crate) fn renew_delegatee_key_with<M, P>(
        &self,
        now_ms: u128,
        mint: M,
        persist: P,
    ) -> Result<DelegationHorizon>
    where
        M: FnOnce(&DelegateeKey) -> Result<DelegateeKey>,
        P: FnOnce(&DelegateeKey) -> Result<()>,
    {
        let next_onion_kem = {
            let mut rng = self.rng().lock_rng();
            horizon::SessionKeyRing::generate_onion_kem_key(&mut rng)
        };
        let (_next, horizon) =
            self.session_keys
                .renew_with_kem(now_ms, next_onion_kem, mint, |_current, next| {
                    let commit_swarm = self
                        .swarm
                        .prepare_delegatee_key_rotation(next)
                        .map_err(Error::CoreError)?;
                    let commit_transport = self
                        .network_parameters
                        .prepare_session_key_rotation(self.swarm.transport(), next)?;
                    persist(next)?;
                    commit_swarm.commit();
                    commit_transport();
                    Ok(())
                })?;
        self.registration_readiness.notify_renewal();
        if self.listener_lifecycle_lock.try_lock().is_some() && self.swarm.admitted_edges() > 0 {
            let node = self.clone();
            let _ = self.tasks.spawn(async move {
                node.republish_registrations().await;
            });
        }
        Ok(horizon)
    }

    /// Return the currently installed session-bound transport credential string on a built-in
    /// ICE-backed transport, or `None` for custom transports that do not carry ICE credentials.
    pub fn session_transport_credentials(&self) -> Option<String> {
        TransportNetworkConfig::session_credentials_of(self.swarm.transport())
    }

    /// Return the [`NodeNetworkParameters`] customizing this node's transport.
    pub fn network_parameters(&self) -> &Arc<dyn NodeNetworkParameters> {
        &self.network_parameters
    }

    /// Replace this node's active session key in process at `now_ms`, retaining the previous key
    /// until its delegation expires and updating the swarm transport (#1153).
    pub fn renew_delegatee_key(
        &self,
        next: DelegateeKey,
        now_ms: u128,
    ) -> Result<DelegationHorizon> {
        self.renew_delegatee_key_with(now_ms, |_| Ok(next), |_| Ok(()))
    }

    /// Replace this node's active session key at `self.clock().now_ms()`.
    pub fn renew_delegatee_key_now(&self, next: DelegateeKey) -> Result<DelegationHorizon> {
        self.renew_delegatee_key(next, self.clock().now_ms())
    }

    /// The signing horizon of this node's own delegation (#1063, #1153).
    pub fn signing_horizon(&self) -> DelegationHorizon {
        self.session_keys.horizon()
    }

    /// The stop and the task set of this node (`crate::tasks`).
    pub(crate) fn tasks(&self) -> &NodeTasks {
        &self.tasks
    }

    /// Release witnesses of the persistent stores this node is built over (#1085).
    pub(crate) fn stores_released(&self) -> StoresReleased {
        self.stores_released.clone()
    }

    /// Borrows this node's onion entry-guard state.
    #[cfg(all(feature = "browser", target_family = "wasm"))]
    pub(crate) fn onion_entry_guards(&self) -> &OnionEntryGuards {
        self.onion_entry_guards.as_ref()
    }

    /// Return the onion symbols this process registers (#834 D2).
    pub const fn onion_role(&self) -> &OnionRole<OnionExitOffer> {
        &self.onion_role
    }

    /// Return the socket binding and peer-IP admission settings for native `onion::udp` exits.
    pub const fn onion_udp_bind_config(&self) -> crate::onion::OnionUdpBindConfig {
        self.onion_udp_bind_config
    }

    /// Return the cell of this process's onion epoch `e_n` (#834 D2).
    pub(crate) fn onion_process_epoch(&self) -> OnionProcessEpochCell {
        self.onion_process_epoch.clone()
    }

    /// The shared protocol registry. Inbound namespace routing and protocol registration share
    /// this table directly on [`Node`].
    pub fn extensions(&self) -> Extensions {
        self.extensions.clone()
    }

    /// Capability handle for overlay `send` / `did` / self-addressed `inject`.
    pub(crate) fn core(&self) -> crate::extension::ext::Core {
        self.extensions.core()
    }

    /// Register a pure [`Protocol`](crate::extension::ext::Protocol) together with its
    /// [`Interpret`](crate::extension::ext::Interpret) shell under the protocol's namespace.
    /// Errors if the namespace is already taken.
    pub fn register_protocol<P, I>(&self, protocol: P, interpret: I) -> Result<()>
    where
        P: crate::extension::ext::Protocol + rings_runtime::MaybeSendSync + 'static,
        P::State: rings_runtime::MaybeSendSync + 'static,
        P::Effect: rings_runtime::MaybeSendSync,
        I: crate::extension::ext::Interpret<Effect = P::Effect>
            + rings_runtime::MaybeSendSync
            + 'static,
    {
        self.extensions.register(protocol, interpret)
    }

    /// Send a namespaced payload to a peer over the overlay.
    pub async fn send(&self, to: Did, namespace: &str, payload: bytes::Bytes) -> Result<()> {
        self.core().send(to, namespace, payload).await
    }

    /// Assemble the node-owned onion configuration passed to [`OnionRuntime::install`].
    pub(crate) fn onion_runtime_config(&self) -> crate::onion::runtime::OnionRuntimeConfig {
        crate::onion::runtime::OnionRuntimeConfig {
            slot_roster: Arc::clone(self.swarm.dht().edges()),
            entry_guards: Arc::clone(&self.onion_entry_guards),
            role: self.onion_role.clone(),
            idle_floor: self.onion_idle_floor,
            udp_bind_config: self.onion_udp_bind_config,
            process_epoch: self.onion_process_epoch.clone(),
        }
    }

    /// This node's onion runtime, installed in [`Self::extensions`] on first use and shared by
    /// all clones of this node.
    pub(crate) fn onion_runtime(&self) -> Result<OnionRuntime> {
        let mut slot = self.onion_runtime.lock().map_err(|_| Error::Lock)?;
        if let Some(runtime) = slot.as_ref() {
            return Ok(runtime.clone());
        }
        let runtime = OnionRuntime::install(&self.extensions, self.onion_runtime_config())?;
        *slot = Some(runtime.clone());
        Ok(runtime)
    }

    /// Install the onion runtime when this node's role registers `relay`, so a node never
    /// advertises a relay it does not run; an already-installed runtime is kept.
    pub fn install_relay_onion_runtime(&self) -> Result<()> {
        if self.onion_role.registers_relay() {
            self.onion_runtime().map(drop)
        } else {
            Ok(())
        }
    }

    /// Cross-platform handle for registering intermediate `invoke` backends and evaluating
    /// multi-stage Kleisli pipelines on this node's onion runtime (#834 Phase 2b).
    pub fn onion_pipeline(&self) -> Result<crate::onion::OnionPipelineHandle> {
        self.onion_runtime()
            .map(crate::onion::OnionPipelineHandle::new)
    }

    /// Native handle of this node's onion runtime, installed on first use and shared across clones.
    #[cfg(feature = "node")]
    pub fn onion_circuit(&self) -> Result<NativeOnionCircuitHandle> {
        self.onion_runtime().map(NativeOnionCircuitHandle::new)
    }

    /// Shared drop counters recorded by the inbound namespace router.
    pub(crate) fn dispatch_drops(&self) -> Arc<DispatchDrops> {
        Arc::clone(&self.dispatch_drops)
    }

    /// Application frames dropped by the inbound namespace router, by reason.
    pub fn dispatch_drop_counters(&self) -> DispatchDropCounters {
        self.dispatch_drops.counters()
    }

    /// Drains all retained inbound E2E events from this node's internal inbox.
    pub(crate) fn take_e2e_events_internal(&self) -> Result<TakeE2eEventsResponse> {
        self.e2e_inbox.take()
    }

    /// Drain all retained inbound E2E handshake and stream-frame events.
    pub fn take_e2e_events(&self) -> Result<TakeE2eEventsResponse> {
        self.take_e2e_events_internal()
    }

    /// Attach the direct per-namespace extension router onto the swarm's application outlet.
    ///
    /// Claimed at most once (`ApplicationInboxClaimed` on a second call); routing runs until the
    /// node closes or `tasks` stop.
    pub fn set_backend(&self) -> Result<()> {
        self.serve_application(None)
    }

    /// Attach the direct per-namespace extension router with an explicit [`BackendObserver`].
    pub fn set_backend_with_observer(&self, observer: Arc<dyn BackendObserver>) -> Result<()> {
        self.serve_application(Some(observer))
    }

    /// [`Self::set_backend`] with `observer` handed peer facts and inbound application frames.
    pub(crate) fn serve_application(
        &self,
        observer: Option<Arc<dyn BackendObserver>>,
    ) -> Result<()> {
        let spawner = self.tasks.spawner().map_err(|_| {
            Error::ExtensionError("no runtime to serve the application inbox".to_owned())
        })?;
        let service = self.application_service(observer, self.tasks.stop_token())?;
        spawner.spawn(service);
        Ok(())
    }

    /// Eagerly attach the direct per-namespace router over [`Self::extensions`] onto the swarm's
    /// application outlet and return the lifecycle future that releases it once the swarm closes
    /// or `stop` is requested.
    pub fn application_service(
        &self,
        observer: Option<Arc<dyn BackendObserver>>,
        stop: StopToken,
    ) -> Result<impl Future<Output = ()> + 'static> {
        let router = rings_runtime::shared(NamespaceRouter::new(
            self.extensions.core(),
            self.dispatch_drops(),
            observer,
            stop.clone(),
        ));
        let guard = self
            .swarm
            .attach_application_router(router)
            .map_err(Error::InternalError)?;
        Ok(async move {
            use futures::FutureExt;
            futures::select_biased! {
                () = stop.stopped().fuse() => {},
                () = guard.outlet_closed().fuse() => {},
            }
            drop(guard);
        })
    }

    /// Run stabilization and node registration tasks until this future is dropped or aborted.
    pub async fn listen(&self) {
        self.listen_with(StopToken::never()).await;
    }

    /// Run stabilization and node registration tasks until `stop` asks them to exit.
    pub async fn listen_with(&self, stop: StopToken) {
        self.listen_with_started(stop, || {}).await;
    }

    /// Run one serialized listener generation, notifying `on_started` only after acquiring the
    /// listener lifecycle lock.
    pub(crate) async fn listen_with_started<F>(&self, stop: StopToken, on_started: F)
    where F: FnOnce() {
        let _listener_lifecycle_guard = self.listener_lifecycle_lock.lock().await;
        on_started();
        self.run_listener_generation_until(stop).await;
    }

    /// Run one listener generation until `stop` or the node's stop asks it to exit.
    async fn run_listener_generation_until(&self, stop: StopToken) {
        let generation = StopSource::new();
        let node = self.tasks.stop_token();
        let forward = async {
            let caller = stop.stopped();
            let node = node.stopped();
            futures::pin_mut!(caller, node);
            let _ = futures::future::select(caller, node).await;
            generation.request_stop();
        };
        let run = self.run_listener_generation(generation.token());
        futures::pin_mut!(forward, run);
        if let futures::future::Either::Left(((), run)) =
            futures::future::select(forward, run).await
        {
            run.await;
        }
    }

    /// Wait until no listener generation runs, including its cleanup and measurement flush.
    pub(crate) async fn await_listener_generations(&self) {
        drop(self.listener_lifecycle_lock.lock().await);
    }

    /// Run maintenance and registration loops for the generation holding the lifecycle lock.
    async fn run_listener_generation(&self, stop: StopToken) {
        let stabilizer = rings_runtime::shared(self.swarm.stabilizer());
        if self.registration_tasks.is_empty() {
            stabilizer.wait_with(self.stabilize_interval, stop).await;
        } else {
            let registration_stop_source = StopSource::new();
            let registration_stop = registration_stop_source.token();
            let stabilizer_stop = stop.clone();
            let stabilization = async {
                stabilizer
                    .wait_with(self.stabilize_interval, stabilizer_stop)
                    .await;
                registration_stop_source.request_stop();
            };
            let _ = futures::future::join(
                stabilization,
                self.registration_daemons_with(stop, registration_stop),
            )
            .await;
        }
        if let Err(error) = self.flush_measurements().await {
            tracing::error!(%error, "failed to flush measurements during graceful shutdown");
        }
    }

    /// Return the listener lifecycle lock for lifecycle tests.
    #[cfg(test)]
    pub(crate) fn listener_lifecycle_lock_for_test(&self) -> Arc<futures::lock::Mutex<()>> {
        self.listener_lifecycle_lock.clone()
    }

    /// Flush all applied measurement updates with the graceful-shutdown deadline.
    pub async fn flush_measurements(&self) -> Result<()> {
        self.flush_measurements_with_timeout(MEASUREMENT_FLUSH_TIMEOUT)
            .await
    }

    /// Flushes all applied measurement updates bounded by `timeout`.
    pub(crate) async fn flush_measurements_with_timeout(&self, timeout: Duration) -> Result<()> {
        if let Some(measure) = &self.measure {
            measure.flush_with_timeout(timeout).await?;
        }
        Ok(())
    }

    #[cfg(all(test, rings_native))]
    pub(crate) async fn record_authenticated_measurement_for_test(
        &self,
        peer: Did,
    ) -> std::result::Result<(), rings_core::measure::MeasureError> {
        if let Some(measure) = &self.measure {
            rings_core::measure::Measure::record(
                measure.as_ref(),
                peer,
                rings_core::measure::Authentication::Authenticated,
                rings_core::measure::MeasurementEvent::Connected,
            )
            .await?;
        }
        Ok(())
    }

    /// Disconnect a peer by DID.
    pub async fn disconnect(&self, did: Did) -> Result<()> {
        self.swarm
            .disconnect(did)
            .await
            .map_err(Error::CloseConnectionError)
    }

    /// Best-effort voluntary departure (#1057): hand off live relay carriers to remaining
    /// members and send `Leave { successor_list }` to predecessor and successor head.
    pub async fn leave(&self) -> Result<()> {
        self.swarm
            .leave()
            .await
            .map_err(Error::CloseConnectionError)
    }

    /// Close this node's network and flush measurements (`leave` + `swarm.close` + flush).
    ///
    /// For full 5-phase shutdown that also drains tasks and awaits persistent store release, call
    /// [`Node::close_owned`] (or [`Provider::close`](crate::provider::Provider::close)).
    pub async fn close(&self) -> Result<()> {
        self.close_with_timeout(MEASUREMENT_FLUSH_TIMEOUT).await
    }

    /// Closes the node's swarm and flushes measurements, bounding departure and flush by `timeout`.
    pub(crate) async fn close_with_timeout(&self, timeout: Duration) -> Result<()> {
        {
            let leave = self.leave();
            let deadline = rings_runtime::sleep(timeout);
            futures::pin_mut!(leave, deadline);
            if let futures::future::Either::Right((timer, _)) =
                futures::future::select(leave, deadline).await
            {
                match timer {
                    Ok(()) => tracing::warn!(
                        timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                        "best-effort departure timed out during node close"
                    ),
                    Err(error) => {
                        tracing::warn!(?error, "departure timer unavailable during node close")
                    }
                }
            }
        }
        let closed = {
            let close = self.swarm.close();
            let deadline = rings_runtime::sleep(timeout);
            futures::pin_mut!(close, deadline);
            match futures::future::select(close, deadline).await {
                futures::future::Either::Left((result, _)) => {
                    result.map_err(Error::CloseConnectionError)
                }
                futures::future::Either::Right((_, _)) => Err(Error::InternalError(
                    rings_core::error::Error::InvalidMessage(format!(
                        "swarm close timed out after {}ms",
                        u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
                    )),
                )),
            }
        };
        let flushed = self.flush_measurements_with_timeout(timeout).await;
        closed.and(flushed)
    }

    /// Execute phases (a)–(d) of full node shutdown: stop tasks, drain listener generations and
    /// tasks, close the network and flush measurements, drain any tasks spawned during network
    /// close, and clear installed runtime/RPC slots.
    pub(crate) async fn stop_and_drain_network(&self, drain_timeout: Duration) -> Result<()> {
        let tasks = self.tasks.clone();
        tasks.stop();
        await_close_phase(
            self.await_listener_generations(),
            drain_timeout,
            "listener_generations",
        )
        .await;
        await_close_phase(tasks.drained(), drain_timeout, "tasks_before_network_close").await;
        let closed = self.close_with_timeout(drain_timeout).await;
        await_close_phase(tasks.drained(), drain_timeout, "tasks_after_network_close").await;
        if let Ok(mut slot) = self.onion_runtime.lock() {
            *slot = None;
        }
        if let Ok(mut table) = self.custom_rpc.lock() {
            table.clear();
        }
        #[cfg(all(feature = "browser", target_family = "wasm"))]
        if let Ok(mut endpoint) = self.onion_directory_endpoint.lock() {
            *endpoint = None;
        }
        closed
    }

    /// Execute phase (e) of full node shutdown: consume `Arc<Node>` when unshared, drop all owned
    /// stores, and await their release witnesses (#1085, #1231).
    pub(crate) async fn finish_close_release(
        self: Arc<Self>,
        closed: Result<()>,
        drain_timeout: Duration,
    ) -> Result<()> {
        let released = self.stores_released();
        match Arc::into_inner(self) {
            Some(node) => {
                drop(node);
                if !await_close_phase(
                    std::future::IntoFuture::into_future(released.clone()),
                    drain_timeout,
                    "stores_released",
                )
                .await
                {
                    if let Err(error) = closed {
                        tracing::warn!(%error, "a closing node whose stores are still held failed to close its network");
                    }
                    return Err(Error::ProviderStillShared { released });
                }
                closed
            }
            None => {
                if let Err(error) = closed {
                    tracing::warn!(%error, "a shared node failed to close its network");
                }
                Err(Error::ProviderStillShared { released })
            }
        }
    }

    /// Full 5-phase cooperative close on an `Arc<Node>` (#1085): stop tasks, drain listener
    /// generations and tasks, close network and flush measurements, release all persistent stores
    /// when unshared, or report [`Error::ProviderStillShared`] when another clone still lives.
    pub async fn close_owned(self: Arc<Self>) -> Result<()> {
        self.close_owned_with_drain_timeout(CLOSE_DRAIN_TIMEOUT)
            .await
    }

    /// Runs [`Self::close_owned`] with an explicit per-phase `drain_timeout`.
    pub(crate) async fn close_owned_with_drain_timeout(
        self: Arc<Self>,
        drain_timeout: Duration,
    ) -> Result<()> {
        let closed = self.stop_and_drain_network(drain_timeout).await;
        self.finish_close_release(closed, drain_timeout).await
    }
}

#[cfg(all(test, feature = "node"))]
mod tests;
