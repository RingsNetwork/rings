//! Namespace-scoped capabilities (`Scope` and `EffectScope`) handed to extension interpreters.

use bytes::Bytes;
use rings_core::dht::Did;
use rings_core::swarm::LaneCreditView;

use super::Core;
use crate::error::Error;
use crate::error::Result;
use crate::tasks::NodeTasks;

/// A **namespace-scoped** capability handed to an [`Interpret`](super::Interpret) shell — the
/// effectful counterpart of the pure side's read-only [`Ctx`](super::Ctx). Every action is
/// confined to the interpreter's own namespace: it may `send` to peers and self-`inject` only
/// there, and it can neither reach another namespace nor forge a remote `from`. This is what keeps
/// the capability honest: an extension shell cannot use the router as a generic
/// inject-any-namespace bus (e.g. manufacture another extension's lifecycle events). Cloneable and
/// `'static`, so a long-running engine task can keep a copy.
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

    /// Current wall/simulation clock timestamp in milliseconds.
    pub(crate) fn now_ms(&self) -> u128 {
        self.core.clock().now_ms()
    }

    /// This node's active session key followed by any retained unexpired previous keys at
    /// `now_ms` (#1153, #1223).
    pub(crate) fn decryption_keys_at(
        &self,
        now_ms: u128,
    ) -> Vec<rings_core::delegation::DelegateeKey> {
        self.core.decryption_keys_at(now_ms)
    }

    /// This node's active onion hybrid KEM decapsulation key followed by any retained unexpired
    /// previous KEM keys at `now_ms` (#1404).
    pub(crate) fn onion_kem_keys_at(
        &self,
        now_ms: u128,
    ) -> Vec<std::sync::Arc<rings_core::crypto::hybrid::kem::Secp256k1MlKem768SecretKey>> {
        self.core.onion_kem_keys_at(now_ms)
    }

    /// Refresh an active [`crate::onion::OnionRoute`]'s hop KEM and signing keys from live DHT
    /// descriptors (#1404, #1410).
    pub(crate) async fn refresh_onion_route(
        &self,
        route: &crate::onion::OnionRoute,
    ) -> Option<crate::onion::OnionRoute> {
        self.core.refresh_onion_route(route).await
    }

    /// This node's active session delegatee key.
    pub(crate) fn active_delegatee_key(&self) -> Result<rings_core::delegation::DelegateeKey> {
        self.core.active_delegatee_key()
    }

    /// This node's active session delegatee public key.
    #[allow(dead_code)]
    pub(crate) fn delegatee_public_key(&self) -> Result<rings_core::ecc::PublicKey<33>> {
        self.core.delegatee_public_key()
    }

    /// Put a message on the overlay to `to` under this scope's namespace, signed by `delegatee`.
    #[allow(dead_code)]
    pub(crate) async fn send_with_delegatee(
        &self,
        to: Did,
        payload: Bytes,
        delegatee: &rings_core::delegation::DelegateeKey,
    ) -> Result<()> {
        self.core
            .send_with_delegatee(to, self.namespace.as_str(), payload, delegatee)
            .await
    }

    /// Synchronously admit an overlay send to `to` under this scope's namespace, signed by `delegatee`.
    pub(crate) fn try_send_with_delegatee(
        &self,
        to: Did,
        payload: Bytes,
        delegatee: &rings_core::delegation::DelegateeKey,
    ) -> Result<()> {
        self.core
            .try_send_with_delegatee(to, self.namespace.as_str(), payload, delegatee)
    }

    /// Self-inject `payload` into this interpreter's **own** namespace (`from = this node`).
    ///
    /// `pub(crate)`: this is the **long-lived lifecycle sink** for an extension's own engine
    /// (e.g. the relay's spawned socket tasks reporting `Accepted`/`Untrack` later), and it
    /// starts a **fresh** [`dispatch`](Core::dispatch) fixpoint with its own
    /// `MAX_FIXPOINT_STEPS` budget — it is *not* part of the bounded feedback fixpoint that
    /// drives a single inbound. The synchronous per-effect feedback path is the `Vec<Bytes>`
    /// returned from [`Interpret::run`](super::Interpret::run), which the runner reduces within
    /// its current ordered turn and budget.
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

    /// Current wall/simulation clock timestamp in milliseconds.
    pub(crate) fn now_ms(&self) -> u128 {
        self.scope.now_ms()
    }

    /// This node's active session key followed by any retained unexpired previous keys at
    /// `now_ms` (#1153, #1223).
    pub(crate) fn decryption_keys_at(
        &self,
        now_ms: u128,
    ) -> Vec<rings_core::delegation::DelegateeKey> {
        self.scope.decryption_keys_at(now_ms)
    }

    /// This node's active session delegatee key.
    pub(crate) fn active_delegatee_key(&self) -> Result<rings_core::delegation::DelegateeKey> {
        self.scope.active_delegatee_key()
    }

    /// This node's active session delegatee public key.
    #[allow(dead_code)]
    pub(crate) fn delegatee_public_key(&self) -> Result<rings_core::ecc::PublicKey<33>> {
        self.scope.delegatee_public_key()
    }

    /// Put a message on the overlay under this effect's namespace, signed by `delegatee`.
    #[allow(dead_code)]
    pub(crate) async fn send_with_delegatee(
        &self,
        to: Did,
        payload: Bytes,
        delegatee: &rings_core::delegation::DelegateeKey,
    ) -> Result<()> {
        self.scope.send_with_delegatee(to, payload, delegatee).await
    }

    /// Best-effort synchronous overlay send signed by `delegatee` for off-gate protocol replies
    /// (`"e2e"` `ReplyHandshake`, R2-05): never `.await`s inside `transition_gate`, and skips
    /// unreachable, unready, or backpressured peers at `debug` without aborting the turn.
    pub(crate) fn try_send_with_delegatee_best_effort(
        &self,
        to: Did,
        payload: Bytes,
        delegatee: &rings_core::delegation::DelegateeKey,
    ) -> Result<()> {
        match self.scope.try_send_with_delegatee(to, payload, delegatee) {
            Ok(()) => Ok(()),
            Err(Error::SendMessage(
                rings_core::error::Error::RelayDestinationUnreachable { .. }
                | rings_core::error::Error::SwarmMissDidInTable(_)
                | rings_core::error::Error::SwarmMissTransport(_)
                | rings_core::error::Error::TransportNotReady { .. }
                | rings_core::error::Error::ConnectionAttemptSuperseded { .. }
                | rings_core::error::Error::Transport(_)
                | rings_core::error::Error::OutboundSchedulerRuntimeUnavailable,
            )) => {
                tracing::debug!(
                    namespace = %self.scope.namespace(),
                    peer = %to,
                    "best-effort delegatee-pinned send skipped: peer unreachable or lane full"
                );
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Hand the lifecycle capability to an explicitly long-lived engine task.
    ///
    /// The interpreter itself must return same-turn feedback from [`Interpret::run`](super::Interpret::run),
    /// rather than await [`Scope::inject`] while the ordered effect turn is active; a same-task
    /// re-entrant [`Scope::inject`] fails fast instead of deadlocking on `transition_gate`
    /// (`Law (Lock order): transition_gate ≺ state`, non-reentrant `transition_gate`).
    pub(crate) fn lifecycle(&self) -> Scope {
        self.scope.clone()
    }
}
