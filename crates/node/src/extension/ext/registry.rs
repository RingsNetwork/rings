//! Router + capability core.
//!
//! [`Extensions`] registers `(Protocol, Interpret)` pairs by namespace. Each interpreter is
//! handed a namespace-scoped [`Scope`] (overlay `send` / `did` / self-`inject`, confined to its
//! own namespace) — *not* the router-internal `Core`. Protocols that authenticate and select an
//! exact physical next hop may additionally use crate-private `send_direct`; it preserves the
//! namespace `ProtocolId` while bypassing Chord route selection. `Core` is the crate-private
//! capability that resolves a namespace's [`Route`], through which an inbound [`AppMessage`]
//! reaches its protocol, and drives the bounded re-injection fixpoint; the registry stays uniform
//! (everything erased to the internal `Handler`) while each extension's shell is its own.
//! Extension authors see only `Protocol` / `Interpret` / `Scope` / `Transition` / `Extensions`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;

use bytes::Bytes;
use futures::lock::Mutex as AsyncMutex;
use rings_core::dht::Did;
use rings_core::swarm::LaneCreditView;
use rings_runtime::MaybeSendSync;

use super::delegation;
use super::delegation::Delegation;
use super::Ctx;
use super::Interpret;
use super::LinkFact;
use super::Protocol;
use super::Reject;
use super::Transition;
use super::Wire;
use crate::error::Error;
use crate::error::Result;
use crate::processor::Processor;
use crate::sync_lock::lock;
use crate::tasks::NodeTasks;

/// Upper bound on synchronous feedback iterations within one protocol turn.
const MAX_FIXPOINT_STEPS: u32 = 1024;

/// Monotonic allocator for unique per-runner identifiers used in re-entrancy checks.
static NEXT_RUNNER_ID: AtomicU64 = AtomicU64::new(1);

/// Allocates a fresh unique identifier for a [`Runner`] instance.
pub(crate) fn next_runner_id() -> u64 {
    NEXT_RUNNER_ID.fetch_add(1, Ordering::Relaxed)
}

thread_local! {
    /// Stack of `Runner::runner_id`s whose `transition_gate` is owned by the future currently
    /// being polled on this thread. Populated per-`poll` so a suspended turn never marks an
    /// unrelated or spawned task on the same executor thread as re-entrant.
    static ACTIVE_RUNNERS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

/// RAII guard that pops a runner ID from [`ACTIVE_RUNNERS`] when the current poll exits.
struct ActiveRunnerGuard(u64);

impl Drop for ActiveRunnerGuard {
    fn drop(&mut self) {
        ACTIVE_RUNNERS.with(|active| {
            let mut active = active.borrow_mut();
            if let Some(pos) = active.iter().rposition(|&id| id == self.0) {
                active.remove(pos);
            }
        });
    }
}

/// Marks `runner_id` as actively polled on the current thread until the guard drops.
fn enter_active_runner(runner_id: u64) -> ActiveRunnerGuard {
    ACTIVE_RUNNERS.with(|active| active.borrow_mut().push(runner_id));
    ActiveRunnerGuard(runner_id)
}

/// Returns `true` if `runner_id` is currently executing a transition on this thread.
fn is_runner_active(runner_id: u64) -> bool {
    ACTIVE_RUNNERS.with(|active| active.borrow().contains(&runner_id))
}

/// Polls `fut` while marking `runner_id` active on the current thread during each poll.
async fn with_active_runner<F: Future>(runner_id: u64, fut: F) -> F::Output {
    let mut fut = pin!(fut);
    poll_fn(|cx| {
        let _guard = enter_active_runner(runner_id);
        fut.as_mut().poll(cx)
    })
    .await
}

/// Type-erased handler stored in the registry: native is `Send + Sync`, browser not.
pub(crate) type DynHandler = rings_runtime::maybe_send_sync!(dyn Handler);

/// Synchronized registry mapping namespace names to their type-erased handlers.
type HandlerMap = RwLock<HashMap<String, Arc<DynHandler>>>;

/// Erased, runtime-facing handler — the router-internal ABI. Implemented once, generically, by
/// `Runner`; protocol authors never name it (they write `Protocol` + `Interpret`).
#[cfg_attr(rings_browser, async_trait::async_trait(?Send))]
#[cfg_attr(rings_native, async_trait::async_trait)]
pub(crate) trait Handler {
    /// Decode → step (pure, committed) → run the protocol's effects and synchronous
    /// feedback. `handle : (from, origin_delegatee, payload) → IO ()`.
    async fn handle(
        &self,
        core: &Core,
        from: Did,
        origin_delegatee: Did,
        payload: Bytes,
    ) -> Result<()>;

    /// Step the protocol's [`Protocol::link_fact`] event for `fact`, if it makes one, as a turn
    /// of its own. `observe_link : LinkFact → IO ()`.
    async fn observe_link(&self, core: &Core, fact: LinkFact) -> Result<()>;
}

/// The router-internal capability. Cloneable and `'static` so a long-running engine task can
/// keep a copy and feed events back via [`inject`](Core::inject). Not handed to extension
/// shells — they get a namespace-scoped [`Scope`] instead.
///
/// Holds [`Processor`] weakly so background tasks spawned onto [`NodeTasks`] never form an `Arc`
/// cycle that keeps the swarm, its application outlet, or browser IndexedDB locks alive after the
/// last [`Provider`](crate::provider::Provider) is dropped.
#[derive(Clone)]
pub(crate) struct Core {
    /// Weak reference to the owning node [`Processor`] to avoid `Arc` cycles.
    processor: std::sync::Weak<Processor>,
    /// Retained only when constructed standalone via [`Extensions::new`] without an enclosing
    /// [`Provider`](crate::provider::Provider) owning the [`Processor`]. [`Provider`] builds its
    /// registry via [`Extensions::new_weak`] so spawned protocol tasks never form a strong
    /// `Arc<Processor>` cycle.
    _standalone_owner: Option<Arc<Processor>>,
    /// Local node DID.
    did: Did,
    /// Network identifier of the node's swarm.
    network_id: u32,
    /// Task supervisor onto which extension and engine tasks are spawned.
    tasks: NodeTasks,
    /// Shared connection-slot roster exposed by the DHT.
    slot_roster: Arc<rings_core::message::SlotRoster>,
    /// Configured onion routing role for this node.
    onion_role: crate::onion::OnionRole<crate::onion::OnionExitOffer>,
    /// Minimum idle cover-traffic floor for onion links.
    onion_idle_floor: crate::onion::circuit::OnionIdleFloor,
    /// UDP bind and peer-IP admission settings for native onion exits.
    onion_udp_bind_config: crate::onion::OnionUdpBindConfig,
    /// Process epoch cell for onion circuit keying.
    onion_process_epoch: crate::onion::OnionProcessEpochCell,
    /// Shared clock injected into the node.
    clock: rings_core::utils::SharedClock,
    /// Shared RNG injected into the node.
    rng: rings_core::utils::SharedRng,
    /// Shared map of registered namespace handlers.
    handlers: Arc<HandlerMap>,
}

impl Core {
    /// Upgrades the weak [`Processor`] handle, returning an error if the node is closed.
    fn upgrade_processor(&self) -> Result<Arc<Processor>> {
        self.processor
            .upgrade()
            .ok_or_else(|| Error::ExtensionError("node processor is closed".to_string()))
    }

    /// This node's DID.
    pub fn did(&self) -> Did {
        self.did
    }

    /// The node's tasks, onto which every engine and shell task is spawned (`crate::tasks`).
    pub(crate) fn tasks(&self) -> &NodeTasks {
        &self.tasks
    }

    /// Whether `peer`'s link generation is admitted now; `false` when the lifecycle cannot be
    /// read or the processor has been dropped.
    pub(crate) fn peer_admitted(&self, peer: Did) -> bool {
        self.processor
            .upgrade()
            .and_then(|processor| processor.swarm.is_peer_admitted(peer).ok())
            .unwrap_or(false)
    }

    /// The peers whose link generation is admitted now, each read under the lifecycle lock.
    pub(crate) fn admitted_peers(&self) -> Vec<Did> {
        let Some(processor) = self.processor.upgrade() else {
            return Vec::new();
        };
        processor
            .swarm
            .peer_dids()
            .into_iter()
            .filter(|peer| processor.swarm.is_peer_admitted(*peer).unwrap_or(false))
            .collect()
    }

    /// The read-only view of the Application lane's send credit of `peer`'s sendable
    /// connection generation, or `None` without one (`Swarm::application_credit`, #913).
    pub(crate) fn application_credit(&self, peer: Did) -> Option<LaneCreditView> {
        self.processor.upgrade()?.swarm.application_credit(peer)
    }

    /// `𝓡`, the capacity of the swarm's connection registry (#723).
    pub(crate) fn connection_registry_capacity(&self) -> Result<usize> {
        self.upgrade_processor()?
            .swarm
            .connection_registry_capacity()
            .map_err(Error::InternalError)
    }

    /// The node's shared connection-slot roster (`PeerRing::edges`, #1183).
    pub(crate) fn slot_roster(&self) -> Arc<rings_core::message::SlotRoster> {
        Arc::clone(&self.slot_roster)
    }

    /// This node's active session key followed by any retained unexpired previous keys at
    /// `now_ms` (#1153, #1223).
    pub(crate) fn decryption_keys_at(
        &self,
        now_ms: u128,
    ) -> Vec<rings_core::delegation::DelegateeKey> {
        self.processor
            .upgrade()
            .map(|processor| processor.decryption_keys_at(now_ms))
            .unwrap_or_default()
    }

    /// This process's onion role (#834 D2).
    pub(crate) fn onion_role(&self) -> &crate::onion::OnionRole<crate::onion::OnionExitOffer> {
        &self.onion_role
    }

    /// The cover floor of this node's idle onion links (#880).
    pub(crate) fn onion_idle_floor(&self) -> crate::onion::circuit::OnionIdleFloor {
        self.onion_idle_floor
    }

    /// Socket binding and peer-IP admission settings for native `onion::udp` exits.
    pub(crate) fn onion_udp_bind_config(&self) -> crate::onion::OnionUdpBindConfig {
        self.onion_udp_bind_config
    }

    /// The onion process epoch cell of this node (#834 D2).
    pub(crate) fn onion_process_epoch(&self) -> crate::onion::OnionProcessEpochCell {
        self.onion_process_epoch.clone()
    }

    /// The entry-guard manager shared across this node's onion route builders.
    pub(crate) fn onion_entry_guards(&self) -> Result<Arc<crate::onion::OnionEntryGuards>> {
        Ok(self.upgrade_processor()?.onion_entry_guards_arc())
    }

    /// Network identifier of this node's swarm.
    pub(crate) fn network_id(&self) -> u32 {
        self.network_id
    }

    /// The injected [`SharedClock`](rings_core::utils::SharedClock) of this node.
    pub(crate) fn clock(&self) -> &rings_core::utils::SharedClock {
        &self.clock
    }

    /// The injected [`SharedRng`](rings_core::utils::SharedRng) of this node.
    pub(crate) fn rng(&self) -> &rings_core::utils::SharedRng {
        &self.rng
    }

    /// This node's active session delegatee public key.
    pub(crate) fn delegatee_public_key(&self) -> Result<rings_core::ecc::PublicKey<33>> {
        Ok(self
            .upgrade_processor()?
            .delegatee_key()
            .delegatee_public_key())
    }

    /// This node's active session delegatee DID, or `self.did()` if the processor is closed.
    pub(crate) fn delegatee_did(&self) -> Did {
        self.processor
            .upgrade()
            .map(|processor| processor.delegatee_key().delegation().delegatee_did())
            .unwrap_or(self.did)
    }

    /// Put a message on the overlay to `to` under `namespace`.
    pub async fn send(&self, to: Did, namespace: &str, payload: Bytes) -> Result<()> {
        let processor = self.upgrade_processor()?;
        processor.send_app_namespace(to, namespace, payload).await?;
        Ok(())
    }

    /// Put a message on an already-connected transport edge without Chord route selection.
    async fn send_direct(&self, to: Did, namespace: &str, payload: Bytes) -> Result<()> {
        let processor = self.upgrade_processor()?;
        processor
            .send_direct_app_namespace(to, namespace, payload)
            .await?;
        Ok(())
    }

    /// Synchronously admit an overlay send to `to` under `namespace` without `.await`ing I/O.
    pub(crate) fn try_send(&self, to: Did, namespace: &str, payload: Bytes) -> Result<()> {
        let processor = self.upgrade_processor()?;
        processor.try_send_app_namespace(to, namespace, payload)
    }

    /// Re-enter the router with a *self*-addressed message (`from = this node`): a locally
    /// injected command, or an engine task feeding a lifecycle event back to its protocol (the
    /// native relay engine, and the onion data plane's reconcile at install).
    pub async fn inject(&self, namespace: &str, payload: Bytes) -> Result<()> {
        self.dispatch(self.did(), self.delegatee_did(), namespace, payload)
            .await
    }

    /// Route one namespaced payload to its protocol. An unknown namespace is logged and dropped
    /// (non-fatal). Same-turn feedback is reduced inside the selected handler; later lifecycle
    /// injection starts a new dispatch.
    ///
    /// The caller chooses `from` and `origin_delegatee`, so a protocol's `decode` attributes the
    /// resulting event to those DIDs. It is therefore crate-private: production reaches it only
    /// through [`inject`](Core::inject), with `from = self.did()`; inbound messages from peers take
    /// a [`Route`] instead, resolved by the node's namespace router.
    pub(crate) async fn dispatch(
        &self,
        from: Did,
        origin_delegatee: Did,
        namespace: &str,
        payload: Bytes,
    ) -> Result<()> {
        match self.route(namespace) {
            Some(route) => route.dispatch(from, origin_delegatee, payload).await,
            None => {
                tracing::warn!(namespace = %namespace, "no protocol registered, dropping");
                Ok(())
            }
        }
    }

    /// The route to every registered namespace's protocol, with its namespace.
    pub(crate) fn routes(&self) -> Vec<(String, Route)> {
        let Ok(handlers) = self.handlers.read() else {
            return Vec::new();
        };
        handlers
            .iter()
            .map(|(namespace, handler)| {
                (namespace.clone(), Route {
                    core: self.clone(),
                    handler: Arc::clone(handler),
                })
            })
            .collect()
    }

    /// The route to `namespace`'s protocol, or `None` when no protocol is registered under it.
    pub(crate) fn route(&self, namespace: &str) -> Option<Route> {
        let handler = self.handlers.read().ok()?.get(namespace).map(Arc::clone)?;
        Some(Route {
            core: self.clone(),
            handler,
        })
    }
}

/// A registered namespace's protocol, resolved from the registry. Holding one witnesses that the
/// namespace was registered when it was resolved, so its [`dispatch`](Route::dispatch) never
/// re-checks the registration:
///
/// ```text
///   route(ns) = Some(r)  ⇒  r.dispatch(from, p) runs ns's handler on (from, p)
/// ```
///
/// A later [`replace`](Extensions::replace) does not reach a route resolved before it.
#[derive(Clone)]
pub(crate) struct Route {
    /// Router capability passed to the handler during dispatch.
    core: Core,
    /// Resolved type-erased protocol handler for the namespace.
    handler: Arc<DynHandler>,
}

impl Route {
    /// Run the resolved protocol on `payload` from `from` (signed by `origin_delegatee`): decode,
    /// step, then its effects and synchronous feedback. This is the **authenticated ingress**:
    /// `from` and `origin_delegatee` must be the message's verified origin and session signer,
    /// which only the inbound namespace router has.
    pub(crate) async fn dispatch(
        &self,
        from: Did,
        origin_delegatee: Did,
        payload: Bytes,
    ) -> Result<()> {
        self.handler
            .handle(&self.core, from, origin_delegatee, payload)
            .await
    }

    /// Run the resolved protocol on `fact`, which only the router establishes: a retirement it
    /// reads off the core's inbox, or a drop by the namespace's own queue.
    pub(crate) async fn observe_link(&self, fact: LinkFact) -> Result<()> {
        self.handler.observe_link(&self.core, fact).await
    }
}

/// A **namespace-scoped** capability handed to an [`Interpret`] shell — the effectful
/// counterpart of the pure side's read-only [`Ctx`]. Every action is confined to the
/// interpreter's own namespace: it may `send` to peers and self-`inject` only there, and it
/// can neither reach another namespace nor forge a remote `from`. This is what keeps the
/// capability honest: an extension shell cannot use the router as a generic
/// inject-any-namespace bus (e.g. manufacture another extension's lifecycle events). Cloneable
/// and `'static`, so a long-running engine task can keep a copy.
#[derive(Clone)]
pub struct Scope {
    /// Underlying router capability confined to [`Self::namespace`].
    core: Core,
    /// Namespace this scope is allowed to send and inject under.
    namespace: String,
}

impl Scope {
    /// Confine `core` to `namespace`.
    pub(crate) fn new(core: Core, namespace: String) -> Self {
        Self { core, namespace }
    }

    /// This node's DID.
    pub fn did(&self) -> Did {
        self.core.did()
    }

    /// The node's tasks, onto which this scope's shell spawns its own (`crate::tasks`).
    pub(crate) fn tasks(&self) -> &NodeTasks {
        self.core.tasks()
    }

    /// The namespace this scope is confined to.
    pub fn namespace(&self) -> &str {
        self.namespace.as_str()
    }

    /// Put a message on the overlay to `to`, under this interpreter's own namespace.
    pub async fn send(&self, to: Did, payload: Bytes) -> Result<()> {
        self.core.send(to, self.namespace.as_str(), payload).await
    }

    /// Send to an exact, already-connected peer under this scope's namespace.
    ///
    /// This is intentionally crate-private: only protocols that already authenticate their own
    /// hop selection, such as onion circuits, may bypass the overlay routing decision.
    pub(crate) async fn send_direct(&self, to: Did, payload: Bytes) -> Result<()> {
        self.core
            .send_direct(to, self.namespace.as_str(), payload)
            .await
    }

    /// Synchronously admit an overlay message to `to` under this scope's namespace without
    /// `.await`ing network I/O (`#1231`, `#1375`).
    pub fn try_send(&self, to: Did, payload: Bytes) -> Result<()> {
        self.core.try_send(to, self.namespace.as_str(), payload)
    }

    /// Whether `peer`'s link generation is admitted now.
    pub(crate) fn peer_admitted(&self, peer: Did) -> bool {
        self.core.peer_admitted(peer)
    }

    /// The peers whose link generation is admitted now.
    pub(crate) fn admitted_peers(&self) -> Vec<Did> {
        self.core.admitted_peers()
    }

    /// The read-only view of the Application lane's send credit of `peer`'s connection, for a
    /// sender that paces its own emission on it (#913): never a transport handle, and it
    /// reserves nothing.
    pub(crate) fn application_credit(&self, peer: Did) -> Option<LaneCreditView> {
        self.core.application_credit(peer)
    }

    /// This node's active session key followed by any retained unexpired previous keys at
    /// `now_ms` (#1153, #1223).
    pub(crate) fn decryption_keys_at(
        &self,
        now_ms: u128,
    ) -> Vec<rings_core::delegation::DelegateeKey> {
        self.core.decryption_keys_at(now_ms)
    }

    /// This node's active session delegatee public key.
    pub(crate) fn delegatee_public_key(&self) -> Result<rings_core::ecc::PublicKey<33>> {
        self.core.delegatee_public_key()
    }

    /// Self-inject `payload` into this interpreter's **own** namespace (`from = this node`).
    ///
    /// `pub(crate)`: this is the **long-lived lifecycle sink** for an extension's own engine
    /// (e.g. the relay's spawned socket tasks reporting `Accepted`/`Untrack` later), and it
    /// starts a **fresh** [`dispatch`](Core::dispatch) fixpoint with its own
    /// `MAX_FIXPOINT_STEPS` budget — it is *not* part of the bounded feedback fixpoint that
    /// drives a single inbound. The synchronous per-effect feedback path is the `Vec<Bytes>`
    /// returned from [`Interpret::run`], which the runner reduces within its current ordered
    /// turn and budget.
    /// A third-party shell therefore gets only that bounded return path, never this re-entrant
    /// sink, so it cannot recurse `inject` to escape the budget.
    pub(crate) async fn inject(&self, payload: Bytes) -> Result<()> {
        self.core.inject(self.namespace.as_str(), payload).await
    }
}

/// Capability available while an interpreter applies one committed effect.
///
/// It can send overlay messages and return synchronous feedback, but cannot re-enter its own
/// reducer. Long-lived engines receive a [`Scope`] explicitly through the crate-private
/// `EffectScope::lifecycle` handoff, making ownership visible at the effect boundary.
pub struct EffectScope {
    /// Namespace-scoped capability backing effect sends and lifecycle handoffs.
    scope: Scope,
}

impl EffectScope {
    /// Wraps a namespace [`Scope`] as an [`EffectScope`] for a single effect turn.
    pub(crate) fn new(scope: Scope) -> Self {
        Self { scope }
    }

    /// This node's DID.
    pub fn did(&self) -> Did {
        self.scope.did()
    }

    /// The namespace this effect is confined to.
    pub fn namespace(&self) -> &str {
        self.scope.namespace()
    }

    /// Put a message on the overlay under this effect's namespace.
    pub async fn send(&self, to: Did, payload: Bytes) -> Result<()> {
        self.scope.send(to, payload).await
    }

    /// Synchronously admit an overlay message under this effect's namespace without `.await`ing
    /// network I/O (`#1231`, `#1375`).
    pub fn try_send(&self, to: Did, payload: Bytes) -> Result<()> {
        self.scope.try_send(to, payload)
    }

    /// Best-effort synchronous overlay send for off-gate protocol effects (`JsShell`, terminal
    /// relay `Close` frames): skips unreachable/disconnected peers at `debug` while propagating
    /// local outbound backpressure, missing runtime, and protocol errors.
    pub(crate) fn try_send_best_effort(&self, to: Did, payload: Bytes) -> Result<()> {
        match self.scope.try_send(to, payload) {
            Ok(()) => Ok(()),
            Err(Error::SendMessage(
                rings_core::error::Error::RelayDestinationUnreachable { .. }
                | rings_core::error::Error::SwarmMissDidInTable(_)
                | rings_core::error::Error::SwarmMissTransport(_)
                | rings_core::error::Error::TransportNotReady { .. }
                | rings_core::error::Error::ConnectionAttemptSuperseded { .. }
                | rings_core::error::Error::Transport(_),
            )) => {
                tracing::debug!(
                    namespace = %self.scope.namespace(),
                    peer = %to,
                    "best-effort effect send skipped: peer unreachable or connection not ready"
                );
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// This node's active session delegatee public key.
    pub(crate) fn delegatee_public_key(&self) -> Result<rings_core::ecc::PublicKey<33>> {
        self.scope.delegatee_public_key()
    }

    /// Hand the lifecycle capability to an explicitly long-lived engine task.
    ///
    /// The interpreter itself must return same-turn feedback from [`Interpret::run`], rather
    /// than await [`Scope::inject`] while the ordered effect turn is active; a same-task
    /// re-entrant [`Scope::inject`] fails fast instead of deadlocking on `transition_gate`
    /// (`Law (Lock order): transition_gate ≺ state`, non-reentrant `transition_gate`).
    pub(crate) fn lifecycle(&self) -> Scope {
        self.scope.clone()
    }
}

/// Adapter binding a pure [`Protocol`] to its [`Interpret`] shell and owned state; erased to
/// [`Handler`]. Protocol authors never write this.
///
/// Law (Lock order): `transition_gate ≺ state`. `transition_gate` is non-reentrant and spans the
/// turn's effect application and synchronous feedback fixpoint; `state` is a synchronous leaf
/// mutex taken only briefly to move `P::State` out before [`Protocol::step`] and restore it
/// immediately after, so neither `.await` nor foreign callbacks (such as Wasm `JsProtocol::step`)
/// ever execute with `state` locked.
struct Runner<P: Protocol, I> {
    /// Unique identifier used to detect same-task re-entrant transitions.
    runner_id: u64,
    /// Pure protocol state machine implementation.
    protocol: P,
    /// Effect interpreter shell for this protocol.
    interpret: I,
    /// Synchronous protocol state slot (`Law (Lock order): transition_gate ≺ state`, leaf).
    state: Mutex<Option<P::State>>,
    /// Non-reentrant per-runner turn linearization gate (`Law (Lock order): transition_gate ≺ state`).
    transition_gate: AsyncMutex<()>,
    #[cfg(all(test, rings_native))]
    after_decode_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(all(test, rings_native))]
    after_commit_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(all(test, rings_native))]
    before_gate_wait_for_test: Option<Arc<dyn Fn(bool) + Send + Sync>>,
}

/// Panic-safe checkout guard ensuring `Runner::state` is restored even if `Protocol::step` unwinds.
struct CheckedOutState<'a, S> {
    /// Target state mutex on the runner.
    slot: &'a Mutex<Option<S>>,
    /// Checked-out protocol state held outside the mutex during `step`.
    current: Option<S>,
}

impl<S> Drop for CheckedOutState<'_, S> {
    fn drop(&mut self) {
        if let Some(previous) = self.current.take() {
            if let Ok(mut guard) = self.slot.lock() {
                *guard = Some(previous);
            }
        }
    }
}

#[cfg_attr(rings_browser, async_trait::async_trait(?Send))]
#[cfg_attr(rings_native, async_trait::async_trait)]
impl<P, I> Handler for Runner<P, I>
where
    P: Protocol + MaybeSendSync + 'static,
    P::State: MaybeSendSync + 'static,
    P::Effect: MaybeSendSync,
    I: Interpret<Effect = P::Effect> + MaybeSendSync + 'static,
{
    async fn handle(
        &self,
        core: &Core,
        from: Did,
        origin_delegatee: Did,
        payload: Bytes,
    ) -> Result<()> {
        self.ensure_not_reentrant()?;
        // Boundary: decode raw bytes to a typed event. An undecodable/foreign message is an
        // explicit drop here, not a silent `Transition::pure` deep in `step`.
        let event = match self.protocol.decode(Wire {
            from,
            origin_delegatee,
            me: core.did(),
            payload: payload.as_ref(),
        }) {
            Ok(event) => event,
            Err(Reject(why)) => {
                tracing::debug!("drop on {}: {why}", self.protocol.namespace());
                return Ok(());
            }
        };

        #[cfg(all(test, rings_native))]
        if let Some(observe) = self.after_decode_for_test.as_ref() {
            observe();
        }
        self.run_turn(core, event).await
    }

    async fn observe_link(&self, core: &Core, fact: LinkFact) -> Result<()> {
        match self.protocol.link_fact(fact) {
            Some(event) => self.run_turn(core, event).await,
            None => Ok(()),
        }
    }
}

impl<P, I> Runner<P, I>
where
    P: Protocol + MaybeSendSync + 'static,
    P::State: MaybeSendSync + 'static,
    P::Effect: MaybeSendSync,
    I: Interpret<Effect = P::Effect> + MaybeSendSync + 'static,
{
    /// Returns an error if the current task already holds this runner's transition gate.
    fn ensure_not_reentrant(&self) -> Result<()> {
        if is_runner_active(self.runner_id) {
            return Err(Error::ExtensionError(format!(
                "re-entrant transition on {:?} while its transition_gate is held by the current task; return synchronous feedback from Interpret::run or spawn a task",
                self.protocol.namespace()
            )));
        }
        Ok(())
    }

    /// One turn of `event`: under the transition gate, step it, then run its effects and the
    /// synchronous feedback fixpoint they produce.
    ///
    /// Law (Lock order): `transition_gate ≺ state`; `transition_gate` is non-reentrant and
    /// same-task re-entry fails fast before awaiting the gate.
    async fn run_turn(&self, core: &Core, event: P::Event) -> Result<()> {
        self.ensure_not_reentrant()?;
        // The transition gate establishes the protocol's linearization order for state commit
        // and its resulting effect trace. Decode remains outside that order: it has no state or
        // effects by contract. Holding the gate through interpretation preserves:
        // commit(A) < commit(B) => applying A's effects ends before applying B's effects begins.
        // The state mutex itself remains synchronous and never crosses an await.
        #[cfg(all(test, rings_native))]
        if let Some(observe) = self.before_gate_wait_for_test.as_ref() {
            // Witness the real synchronization boundary: false means this task could acquire
            // the gate immediately; true means another transition owns it at this exact point.
            observe(self.transition_gate.try_lock().is_none());
        }
        let _transition_turn = rings_core::utils::SlowLockGuard::acquire(
            "Runner::transition_gate",
            self.transition_gate.lock(),
        )
        .await;

        with_active_runner(self.runner_id, async {
            // Impure region: the state lock is released, while the transition gate keeps this
            // protocol's effect trace and synchronous feedback fixpoint in commit order. Returned
            // payloads are reduced before this turn releases the gate, so a later inbound cannot
            // observe state that predates an effect's own feedback.
            let namespace = self.protocol.namespace().to_string();
            let scope = EffectScope::new(Scope::new(core.clone(), namespace.clone()));
            let mut feedback = VecDeque::new();
            feedback.push_back(event);
            let mut feedback_budget = MAX_FIXPOINT_STEPS;
            while let Some(event) = feedback.pop_front() {
                if feedback_budget == 0 {
                    return Err(Error::ExtensionError(format!(
                        "feedback fixpoint budget ({MAX_FIXPOINT_STEPS}) exhausted on {namespace:?}"
                    )));
                }
                feedback_budget -= 1;

                // Pure region: a brief synchronous state fold. `self.state` is unlocked before
                // `Protocol::step` runs (so foreign callbacks such as Wasm `JsProtocol::step`
                // never execute under the mutex) and restored immediately after.
                let effects = {
                    let checked_out = {
                        let mut guard = lock(&self.state)?;
                        guard.take().ok_or(Error::Lock)?
                    };
                    let mut restore = CheckedOutState {
                        slot: &self.state,
                        current: Some(checked_out),
                    };
                    let Transition { state, effects } = self.protocol.step(
                        Ctx {
                            did: core.did(),
                            state: restore.current.as_ref().ok_or(Error::Lock)?,
                        },
                        event,
                    );
                    restore.current = None;
                    let mut guard = lock(&self.state)?;
                    *guard = Some(state);
                    effects
                };

                #[cfg(all(test, rings_native))]
                if let Some(observe) = self.after_commit_for_test.as_ref() {
                    observe();
                }

                for effect in effects {
                    for payload in self.interpret.run(&scope, effect).await? {
                        match self.protocol.decode(Wire {
                            from: core.did(),
                            origin_delegatee: core.delegatee_did(),
                            me: core.did(),
                            payload: payload.as_ref(),
                        }) {
                            Ok(event) => feedback.push_back(event),
                            Err(Reject(why)) => {
                                tracing::debug!(
                                    "drop feedback on {}: {why}",
                                    self.protocol.namespace()
                                )
                            }
                        }
                    }
                }
            }
            Ok(())
        })
        .await
    }
}

/// Registry of `(Protocol, Interpret)` pairs by namespace, plus the router-internal `Core`.
/// Cheaply cloneable and shared (interior mutability) so the
/// [`Provider`](crate::provider::Provider) and its inbound namespace router see the same table.
#[derive(Clone)]
pub struct Extensions {
    /// Shared router core holding the handler table and node capabilities.
    core: Core,
}

impl Extensions {
    /// Empty registry over a processor (the source of overlay `send` / `did`), retaining
    /// `processor` for standalone callers that do not wrap it in a [`Provider`](crate::provider::Provider).
    pub fn new(processor: Arc<Processor>) -> Self {
        Self::from_processor_parts(&processor, Some(Arc::clone(&processor)))
    }

    /// Empty registry holding `processor` weakly so an enclosing [`Provider`](crate::provider::Provider)
    /// remains the sole strong owner and background protocol tasks never keep `Processor` or its
    /// stores alive after `Provider` drops.
    pub(crate) fn new_weak(processor: &Arc<Processor>) -> Self {
        Self::from_processor_parts(processor, None)
    }

    /// Builds an [`Extensions`] registry from `processor` with an optional strong owner handle.
    fn from_processor_parts(
        processor: &Arc<Processor>,
        standalone_owner: Option<Arc<Processor>>,
    ) -> Self {
        let did = processor.did();
        let network_id = processor.swarm.network_id();
        let tasks = processor.tasks().clone();
        let slot_roster = Arc::clone(processor.swarm.dht().edges());
        let onion_role = processor.onion_role().clone();
        let onion_idle_floor = processor.onion_idle_floor();
        let onion_udp_bind_config = processor.onion_udp_bind_config();
        let onion_process_epoch = processor.onion_process_epoch();
        let clock = processor.clock().clone();
        let rng = processor.rng().clone();
        Self {
            core: Core {
                processor: Arc::downgrade(processor),
                _standalone_owner: standalone_owner,
                did,
                network_id,
                tasks,
                slot_roster,
                onion_role,
                onion_idle_floor,
                onion_udp_bind_config,
                onion_process_epoch,
                clock,
                rng,
                handlers: Arc::new(RwLock::new(HashMap::new())),
            },
        }
    }

    /// The capability handle (overlay `send` / `did` / self-addressed `inject`). `pub(crate)`:
    /// public holders of an `Extensions` get **registration only** (`register` / `replace` /
    /// `contains` / `register_many`), never a raw [`Core`]. An extension's local injection is
    /// exposed through its own typed handle (e.g. `RelayHandle`), so application code cannot use
    /// a generic inject-any-namespace bus to forge engine-lifecycle commands like the relay's
    /// `Accepted` / `Untrack`.
    pub(crate) fn core(&self) -> Core {
        self.core.clone()
    }

    /// Register a protocol together with its interpreter under the protocol's namespace.
    /// Errors if the namespace is already taken — use [`replace`](Extensions::replace) for
    /// intentional replacement (no more silent overwrite).
    pub fn register<P, I>(&self, protocol: P, interpret: I) -> Result<()>
    where
        P: Protocol + MaybeSendSync + 'static,
        P::State: MaybeSendSync + 'static,
        P::Effect: MaybeSendSync,
        I: Interpret<Effect = P::Effect> + MaybeSendSync + 'static,
    {
        self.insert(protocol, interpret, false)
    }

    /// Like [`register`](Extensions::register) but replaces an existing protocol on the same
    /// namespace instead of erroring. For deliberate hot-swaps.
    pub fn replace<P, I>(&self, protocol: P, interpret: I) -> Result<()>
    where
        P: Protocol + MaybeSendSync + 'static,
        P::State: MaybeSendSync + 'static,
        P::Effect: MaybeSendSync,
        I: Interpret<Effect = P::Effect> + MaybeSendSync + 'static,
    {
        self.insert(protocol, interpret, true)
    }

    /// Prepare one `(namespace, delegation, runner)` tuple before acquiring the registry write
    /// lock so `protocol.init()` runs outside the lock and both single and batch registration
    /// construct `Runner` identically (#1217).
    fn prepare_runner<P, I>(protocol: P, interpret: I) -> (String, Delegation, Arc<DynHandler>)
    where
        P: Protocol + MaybeSendSync + 'static,
        P::State: MaybeSendSync + 'static,
        P::Effect: MaybeSendSync,
        I: Interpret<Effect = P::Effect> + MaybeSendSync + 'static,
    {
        let namespace = protocol.namespace().to_string();
        let delegates = Delegation::of(&protocol);
        let state = Mutex::new(Some(protocol.init()));
        let runner: Arc<DynHandler> = Arc::new(Runner {
            runner_id: next_runner_id(),
            protocol,
            interpret,
            state,
            transition_gate: AsyncMutex::new(()),
            #[cfg(all(test, rings_native))]
            after_decode_for_test: None,
            #[cfg(all(test, rings_native))]
            after_commit_for_test: None,
            #[cfg(all(test, rings_native))]
            before_gate_wait_for_test: None,
        });
        (namespace, delegates, runner)
    }

    /// Register several protocols **atomically**: build every runner, then under a single write
    /// lock verify that none of their namespaces is taken (by an existing registration or by a
    /// duplicate within the batch) and insert them all — or change nothing and return `Err`. The
    /// pairs share the type `P`/`I` (e.g. the relay's TCP + UDP `Relay<T>` instances), so a
    /// partial install can never leave one namespace claimed while the caller gets no handle.
    pub fn register_many<P, I>(&self, items: Vec<(P, I)>) -> Result<()>
    where
        P: Protocol + MaybeSendSync + 'static,
        P::State: MaybeSendSync + 'static,
        P::Effect: MaybeSendSync,
        I: Interpret<Effect = P::Effect> + MaybeSendSync + 'static,
    {
        // Build (namespace, runner) outside the lock.
        let prepared: Vec<(String, Delegation, Arc<DynHandler>)> = items
            .into_iter()
            .map(|(protocol, interpret)| Self::prepare_runner(protocol, interpret))
            .collect();

        let mut handlers = self.core.handlers.write().map_err(|_| Error::Lock)?;
        // Check-all (existing table + intra-batch duplicates) before mutating anything.
        for (index, (namespace, _, _)) in prepared.iter().enumerate() {
            let duplicate_in_batch = prepared
                .iter()
                .take(index)
                .any(|(seen, _, _)| seen == namespace);
            if duplicate_in_batch || handlers.contains_key(namespace) {
                return Err(Error::ExtensionError(format!(
                    "namespace {namespace:?} is already registered"
                )));
            }
        }
        // All free: publish the declarations and insert the batch under the same write lock.
        let processor = self.core.upgrade_processor()?;
        delegation::publish(
            &processor.swarm,
            prepared
                .iter()
                .map(|(namespace, delegates, _)| (namespace.as_str(), *delegates)),
        )?;
        for (namespace, _, runner) in prepared {
            handlers.insert(namespace, runner);
        }
        Ok(())
    }

    /// Inserts a protocol runner into the registry, optionally replacing an existing namespace.
    fn insert<P, I>(&self, protocol: P, interpret: I, replace: bool) -> Result<()>
    where
        P: Protocol + MaybeSendSync + 'static,
        P::State: MaybeSendSync + 'static,
        P::Effect: MaybeSendSync,
        I: Interpret<Effect = P::Effect> + MaybeSendSync + 'static,
    {
        let (namespace, delegates, runner) = Self::prepare_runner(protocol, interpret);
        let mut handlers = self.core.handlers.write().map_err(|_| Error::Lock)?;
        if !replace && handlers.contains_key(&namespace) {
            return Err(Error::ExtensionError(format!(
                "namespace {namespace:?} is already registered"
            )));
        }
        let processor = self.core.upgrade_processor()?;
        delegation::publish(&processor.swarm, [(namespace.as_str(), delegates)])?;
        handlers.insert(namespace, runner);
        Ok(())
    }

    /// Whether a namespace is registered.
    pub fn contains(&self, namespace: &str) -> bool {
        self.core
            .handlers
            .read()
            .map(|h| h.contains_key(namespace))
            .unwrap_or(false)
    }

    /// Whether a [`ProtocolId`](rings_core::message::ProtocolId) delegates its admission, as core
    /// reads it; see [`Protocol::delegates_admission`].
    #[cfg(all(test, rings_native))]
    pub(crate) fn delegates_admission(&self, proto: &rings_core::message::ProtocolId) -> bool {
        self.core
            .processor
            .upgrade()
            .is_some_and(|processor| processor.swarm.delegates_admission(proto))
    }

    /// Whether a [`ProtocolId`](rings_core::message::ProtocolId) delegates its replay, as core
    /// reads it; see [`Protocol::delegates_replay`].
    #[cfg(all(test, rings_native))]
    pub(crate) fn delegates_replay(&self, proto: &rings_core::message::ProtocolId) -> bool {
        self.core
            .processor
            .upgrade()
            .is_some_and(|processor| processor.swarm.delegates_replay(proto))
    }
}

#[cfg(all(test, rings_native))]
mod tests;
