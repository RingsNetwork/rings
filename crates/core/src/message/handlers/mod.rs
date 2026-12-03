#![deny(missing_docs)]
//! This module implemented message handler of rings network.

use std::sync::Arc;

use async_trait::async_trait;

use super::effects::core_actor_steps;
use super::effects::lower_dht_action_with_id;
use super::effects::yield_core_actor_step;
use super::effects::CoreEffect;
use super::effects::CoreEffectInterpreter;
use super::MessagePayload;
use super::Principal;
use crate::dht::topology::TopologyRemoval;
use crate::dht::Did;
use crate::dht::PeerRing;
use crate::dht::PeerRingAction;
use crate::error::Error;
use crate::error::Result;
use crate::swarm::callback::SwarmTransportCallback;
use crate::swarm::transport::PendingConnectionAttempt;
use crate::swarm::transport::SwarmTransport;
use crate::utils::Clock;
use crate::utils::SYSTEM_CLOCK;

/// Operator and Handler for Connection
pub mod connection;
/// Operator and Handler for AppMessage
pub mod custom;
/// Relay inbox: holding messages for offline peers and draining one's own inbox.
pub(crate) mod inbox;
/// Handlers of relay custody: holder announcements and inbox fetches.
mod relay_holder;
/// Chain repair of relay carriers: one digest-set offer per chain neighbour and pass.
pub(crate) mod relay_repair;
/// Chain replication of relay holds: each member forwarding a hold to its next member.
pub(crate) mod relay_replica;
/// Operator and handler for DHT stabilization
pub mod stabilization;
/// Operator and Handler for Storage
pub mod storage;
/// Shared message-handler handle.
///
/// Clone law: cloning duplicates `Arc` handles to the same transport and DHT state. It never
/// forks protocol state or transfers ownership.
#[derive(Clone)]
pub struct MessageHandler {
    /// Shared swarm transport for sending messages and managing connections.
    transport: Arc<SwarmTransport>,
    /// Shared local Chord peer ring.
    dht: Arc<PeerRing>,
}

/// One payload as the logical stage hands it to a handler: the payload, the principal that
/// delivered it to this node (load-bounds paper, Law 1), which every table a handler grows is
/// charged to, and the injected [`Clock`] capability used by time-sensitive protocol decisions.
#[derive(Clone, Copy, Debug)]
pub struct HandlerContext<'a> {
    /// The payload.
    payload: &'a MessagePayload,
    /// The edge that delivered it, or this node for a payload out of its own stores.
    introducer: Principal,
    /// Injected clock capability read by handler decisions.
    clock: &'a dyn Clock,
}

/// Alias for [`HandlerContext`].
pub type HandlerCtx<'a> = HandlerContext<'a>;

impl<'a> HandlerContext<'a> {
    /// `payload`, delivered by `introducer`, using the default [`SystemClock`](crate::utils::SystemClock).
    pub const fn new(payload: &'a MessagePayload, introducer: Principal) -> Self {
        Self {
            payload,
            introducer,
            clock: &SYSTEM_CLOCK,
        }
    }

    /// `payload`, delivered by `introducer`, reading protocol time from `clock`.
    pub fn new_with_clock(
        payload: &'a MessagePayload,
        introducer: Principal,
        clock: &'a dyn Clock,
    ) -> Self {
        Self {
            payload,
            introducer,
            clock,
        }
    }

    /// Return a copy of this context bound to `clock`.
    pub fn with_clock(mut self, clock: &'a dyn Clock) -> Self {
        self.clock = clock;
        self
    }

    /// The principal that delivered the payload: a node-local accounting index, meaningless
    /// outside this node.
    pub(crate) const fn introducer(&self) -> Principal {
        self.introducer
    }

    /// The payload.
    pub const fn payload(&self) -> &'a MessagePayload {
        self.payload
    }

    /// The injected [`Clock`] capability for this handler invocation.
    pub fn clock(&self) -> &'a dyn Clock {
        self.clock
    }

    /// Read the current Unix epoch timestamp in milliseconds from this context's [`Clock`].
    pub fn now_ms(&self) -> u128 {
        self.clock.now_ms()
    }

    /// Read the current Unix epoch timestamp in milliseconds as `i64` from this context's
    /// [`Clock`].
    pub fn now_ms_i64(&self) -> i64 {
        self.clock.now_ms_i64()
    }

    /// Test builds: `payload` as delivered on no slot.
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(crate) fn unbound_for_test(payload: &'a MessagePayload) -> Self {
        Self::new(payload, Principal::Unbound)
    }

    /// Test builds: `payload` as delivered on no slot with an explicit `clock`.
    #[cfg(all(test, not(target_family = "wasm")))]
    #[allow(dead_code)]
    pub(crate) fn unbound_with_clock_for_test(
        payload: &'a MessagePayload,
        clock: &'a dyn Clock,
    ) -> Self {
        Self::new_with_clock(payload, Principal::Unbound, clock)
    }
}

/// Generic trait for handle message ,inspired by Actor-Model.
#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
pub trait HandleMsg<T> {
    /// Message handler.
    async fn handle(&self, context: &HandlerContext<'_>, msg: &T) -> Result<()>;
}

impl MessageHandler {
    /// Create a new MessageHandler instance.
    pub fn new(transport: Arc<SwarmTransport>) -> Self {
        let dht = transport.dht.clone();
        Self { transport, dht }
    }

    /// Build the callback handle passed into a newly created transport connection.
    fn inner_callback(&self) -> SwarmTransportCallback {
        SwarmTransportCallback::new(self.transport.clone())
    }

    /// Interpret already-lowered core effects against this handler's transport.
    pub(crate) async fn run_effects<'payload>(
        &self,
        effects: impl IntoIterator<Item = CoreEffect<'payload>>,
    ) -> Result<()> {
        CoreEffectInterpreter::new(&self.transport)
            .run_all(effects)
            .await
    }

    /// Forward `ctx` one hop toward its relay destination when this node is not its terminal hop,
    /// returning `true` when forwarded and `false` when `ctx` terminates at this node.
    pub(super) async fn forward_if_not_terminal(&self, ctx: &MessagePayload) -> Result<bool> {
        if ctx.should_forward_from(self.dht.did) {
            self.run_effects([CoreEffect::forward_payload(ctx, None)])
                .await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Idempotently establish a DHT-driven transport connection.
    ///
    /// Self and already-connected peers are no-ops. `AlreadyConnected` is treated
    /// as success so concurrent DHT actions racing through `MultiActions` do not
    /// fail the whole handler.
    pub(crate) async fn connect_dht_peer(&self, peer: Did) -> Result<()> {
        self.run_effects([CoreEffect::connect_dht_peer(peer)]).await
    }

    /// Join a routable `peer` into the local DHT and dispatch any resulting topology events.
    pub(crate) async fn join_dht(&self, peer: Did) -> Result<()> {
        // Default HMCC/Zave join path: maps to the JoinThenSync operation in
        // the CorrectChord spec (see tests/default/test_dht_convergence.rs).
        let Some(dht_ev) = self.transport.join_routable_peer(peer)? else {
            return Err(Error::SwarmMissDidInTable(peer));
        };
        // The local join has completed. Follow-up convergence messages are
        // best-effort: a peer can churn before these sends complete, and that
        // must not suppress the application-level Connected event.
        if let Err(e) = self.handle_dht_events(&dht_ev).await {
            tracing::warn!("Failed to handle dht events while joining {peer}: {e:?}");
        }
        Ok(())
    }

    /// Commit a pending connection `attempt` into the DHT and dispatch any resulting topology events.
    pub(crate) async fn admit_dht_attempt(
        &self,
        attempt: PendingConnectionAttempt,
    ) -> Result<bool> {
        let Some(dht_ev) = self.transport.commit_connection_admission(attempt)? else {
            return Ok(false);
        };
        // Local topology and lifecycle state are committed together. Remote
        // convergence remains best-effort because the peer may churn immediately.
        if let Err(error) = self.handle_dht_events(&dht_ev).await {
            tracing::warn!(
                peer = %attempt.peer(),
                generation = attempt.generation(),
                error = ?error,
                "failed to handle DHT events after connection admission"
            );
        }
        Ok(true)
    }

    /// Disconnect or retire `attempt` from the DHT and trigger storage repair if a slot was vacated.
    pub(crate) async fn leave_dht_attempt(&self, attempt: PendingConnectionAttempt) -> Result<()> {
        let removal = match self.transport.disconnect_attempt(attempt).await? {
            Some(removal) => Some(removal),
            None => self.transport.remove_retired_attempt_topology(attempt)?,
        };
        // An admitted peer may outlive every slot that referenced it; only a
        // removal that vacates a slot changes the placement view.
        if removal.is_some_and(TopologyRemoval::storage_repair_due) {
            self.transport.request_storage_repair();
        }
        Ok(())
    }

    #[cfg(all(test, not(all(feature = "wasm", target_family = "wasm"))))]
    pub(crate) async fn leave_dht(&self, peer: Did) -> Result<()> {
        if self.dht.remove(peer)?.storage_repair_due() {
            self.transport.request_storage_repair();
        }
        Ok(())
    }

    /// Flatten a nested DHT action into its transport effects without executing them.
    fn collect_dht_effects(
        &self,
        act: &PeerRingAction,
        effects: &mut Vec<CoreEffect<'static>>,
    ) -> Result<()> {
        match act {
            PeerRingAction::MultiActions(acts) => {
                for act in acts {
                    self.collect_dht_effects(act, effects)?;
                }
                Ok(())
            }
            act => {
                if let Some(effect) = lower_dht_action_with_id(
                    act,
                    |did| self.transport.get_connection(did).is_some(),
                    || self.transport.rng().next_uuid(),
                )? {
                    effects.push(effect);
                }
                Ok(())
            }
        }
    }

    /// Run connection effects first in local quality order, then all other effects.
    ///
    /// Multi-action DHT updates can contain several peers competing for pending
    /// connection capacity. Splitting the phases makes that contention use the
    /// same quality policy as direct connection plans while preserving the
    /// original order of non-connection effects.
    async fn run_prioritized_dht_effects(&self, effects: Vec<CoreEffect<'static>>) -> Result<()> {
        // Peers in this list may allocate scarce pending-connection slots.
        let mut connection_peers = Vec::new();
        // Everything else stays in original effect order and runs after the
        // connection phase has yielded between attempts.
        let mut other_effects = Vec::new();
        for effect in effects {
            match effect {
                CoreEffect::ConnectDhtPeer { peer } => {
                    connection_peers.push(peer);
                }
                effect => other_effects.push(effect),
            }
        }

        // Ordering is evaluated once for the batch so the later awaits do not
        // reshuffle peers as measurements change.
        let ordered_peers = self
            .transport
            .order_dht_candidates_by_quality(connection_peers)
            .await;
        for (peer, has_next) in core_actor_steps(ordered_peers) {
            if let Err(e) = self.connect_dht_peer(peer).await {
                if e.is_transient_routing_refusal() {
                    tracing::debug!("Failed on handle multi connection action: {e:?}");
                } else {
                    tracing::error!("Failed on handle multi connection action: {e:?}");
                }
            }
            if has_next || !other_effects.is_empty() {
                yield_core_actor_step().await;
            }
        }

        for (effect, has_next) in core_actor_steps(other_effects) {
            if let Err(e) = self.run_effects([effect]).await {
                if e.is_transient_routing_refusal() {
                    tracing::debug!("Failed on handle multi action: {e:?}");
                } else {
                    tracing::error!("Failed on handle multi action: {e:?}");
                }
            }
            if has_next {
                yield_core_actor_step().await;
            }
        }

        Ok(())
    }

    /// Lower and execute follow-up effects emitted by a DHT state transition.
    pub(crate) async fn handle_dht_events(&self, act: &PeerRingAction) -> Result<()> {
        if matches!(act, PeerRingAction::MultiActions(_)) {
            let mut effects = Vec::new();
            self.collect_dht_effects(act, &mut effects)?;
            self.run_prioritized_dht_effects(effects).await
        } else {
            let effects = lower_dht_action_with_id(
                act,
                |did| self.transport.get_connection(did).is_some(),
                || self.transport.rng().next_uuid(),
            )?;
            self.run_effects(effects).await
        }
    }
}

#[cfg(all(test, not(all(feature = "wasm", target_family = "wasm"))))]
mod test_capabilities;
