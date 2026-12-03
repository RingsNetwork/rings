//! Bounded inbound admission and direct per-lane execution.
//!
//! Transport first bounds undecoded frames by per-lane credit and transfers an opaque
//! credit lease. Core then verifies the frame, reserves per-peer plus class-aware
//! [`InboundCapacity`], releases the transport lease at the handoff, and executes the frame
//! directly in FIFO order on its [`InboundLane`] without an intermediate `mpsc` actor or
//! `oneshot` reply hop (#1376).
//!
//! Capacity pressure parks the arrival instead of refusing it: the arrival keeps its lease, so
//! the pressure reaches the sender as transport backpressure. Parked arrivals are admitted in
//! resource order (`capacity::InboundResource`). Because a waiting arrival holds no lane turn,
//! active turns on every lane run to completion and release capacity without deadlock.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Poll;
use std::task::Waker;
use std::time::Duration;

use futures::FutureExt;
use rings_transport::core::pool::ChannelLane;

use super::logical::Arrival;
use super::FrameProvenance;
use super::InboundFrameLease;
use super::InboundProcessor;
use super::LogicalInbound;
use super::PreparedInboundFrame;
use super::WeakLogical;
use crate::chunk::ReassemblyOutcome;
use crate::chunk::ReassemblyRejection;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::lifecycle::StopSource;
use crate::lifecycle::StopToken;
use crate::measure::Authentication;
use crate::message::MessagePayload;
use crate::message::Principal;
use crate::swarm::application::Delivered;
use crate::swarm::detached::spawn_detached;
use crate::utils::try_sleep;
use crate::utils::GenerationWitness;
use crate::utils::Instant;

mod capacity;
/// Inbound lane classification and carrier-lane mapping.
mod lane;
/// Inbound chunk reassembly execution and expiration sweeping.
mod reassembly;
mod reassembly_clock;

use self::capacity::memory_reservation;
pub(super) use self::capacity::HeldCharge;
pub(crate) use self::capacity::InboundCapacity;
pub(crate) use self::capacity::InboundCapacityPermit;
use self::capacity::InboundCharge;
#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) use self::capacity::InboundRequest;
#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) use self::capacity::InboundResource;
pub(crate) use self::lane::InboundLane;
#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) const INBOUND_MODEL_LANES: usize = INBOUND_LANE_COUNT;
#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) const INBOUND_MODEL_MAILBOX_BYTES: usize = INBOUND_MAILBOX_BYTE_CAPACITY;
#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) const INBOUND_MODEL_RESERVED_BYTES_PER_LANE: usize = INBOUND_RESERVED_BYTES_PER_LANE;
#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) const INBOUND_MODEL_PEER_BYTES: usize = INBOUND_PEER_BYTE_CAPACITY;
#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) const INBOUND_MODEL_PEER_EVENTS: usize = INBOUND_PEER_CAPACITY;
use self::lane::INBOUND_LANE_COUNT;
pub(super) use self::reassembly_clock::ReassemblyClock;

/// Total logical events retained across queued and executing lane work.
const INBOUND_MAILBOX_CAPACITY: usize = 256;
/// Weighted decoded representations retained simultaneously across all lanes.
const INBOUND_MAILBOX_BYTE_CAPACITY: usize = 256 * 1024 * 1024;
/// Per-lane slots preserved when other lanes borrow shared capacity.
const INBOUND_RESERVED_TRANSFERS_PER_LANE: usize = 16;
/// One maximum transport frame fits each lane's byte reservation after decoding.
const INBOUND_RESERVED_BYTES_PER_LANE: usize = 1024 * 1024;
/// Per-lane reserved event counts indexed by [`InboundLane::index`].
const INBOUND_RESERVED_TRANSFERS: [usize; INBOUND_LANE_COUNT] =
    [INBOUND_RESERVED_TRANSFERS_PER_LANE; INBOUND_LANE_COUNT];
/// Per-lane reserved byte budgets indexed by [`InboundLane::index`].
const INBOUND_RESERVED_BYTES: [usize; INBOUND_LANE_COUNT] =
    [INBOUND_RESERVED_BYTES_PER_LANE; INBOUND_LANE_COUNT];
/// Per-peer share prevents one connection from occupying the node-wide budget.
const INBOUND_PEER_CAPACITY: usize = 32;
const _: () =
    assert!((rings_transport::core::pool::CHANNEL_POOL_SIZE as usize) < INBOUND_PEER_CAPACITY);
/// Maximum decoded byte weight retained simultaneously for a single peer.
const INBOUND_PEER_BYTE_CAPACITY: usize = 128 * 1024 * 1024;
/// Interval between periodic reassembly expiration sweeps in dummy test builds.
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
const REASSEMBLY_CLEANUP_INTERVAL: Duration = Duration::from_millis(50);
/// Interval between periodic reassembly expiration sweeps.
#[cfg(not(all(test, feature = "dummy", not(target_family = "wasm"))))]
const REASSEMBLY_CLEANUP_INTERVAL: Duration = Duration::from_secs(1);

/// Verified protocol message payload scheduled on an [`InboundLane`].
struct InboundPayloadEvent {
    /// Verified outer message payload.
    payload: MessagePayload,
    /// Pre-decoded inner protocol message.
    message: crate::message::Message,
    /// Whether final transaction admission was already committed before entering the lane.
    admitted_final: bool,
}

/// Payload or liveness-control body executed on an [`InboundLane`].
enum InboundEventBody {
    /// Verified protocol message payload.
    Payload(Box<InboundPayloadEvent>),
    /// Unsigned link-local `Ping` / `Pong` liveness control frame (#1370).
    Liveness {
        /// Bound connection generation that received the control frame.
        attempt: crate::swarm::transport::PendingConnectionAttempt,
        /// Liveness challenge or response nonce.
        control: super::LivenessControl,
    },
}

/// Verified inbound frame and transport lease ready to be admitted into [`InboundMailbox`].
pub(super) struct InboundSubmission {
    /// Parsed remote peer DID, if available.
    peer: Option<Did>,
    /// Authentication status of `peer` at ingress.
    authentication: Authentication,
    /// Pre-verified and classified frame payload.
    prepared: PreparedInboundFrame,
    /// Raw transport frame bytes and credit lease.
    lease: InboundFrameLease,
}

impl InboundSubmission {
    /// Construct a new [`InboundSubmission`] from its peer metadata, lease, and prepared frame.
    pub(super) const fn new(
        peer: Option<Did>,
        authentication: Authentication,
        lease: InboundFrameLease,
        prepared: PreparedInboundFrame,
    ) -> Self {
        Self {
            peer,
            authentication,
            prepared,
            lease,
        }
    }
}

/// Internal FIFO sequence state for one [`InboundLane`].
struct LaneTurnState {
    /// Next monotonic sequence ticket to assign on this lane.
    next_sequence: u64,
    /// Active sequence tickets in FIFO order, with each waiter's latest waker.
    in_line: VecDeque<(u64, Option<Waker>)>,
}

/// Zero-channel per-lane FIFO turn sequencer.
struct LaneTurnGate {
    /// Synchronized sequence queue for this lane.
    state: Mutex<LaneTurnState>,
}

impl LaneTurnGate {
    /// Create an empty [`LaneTurnGate`].
    fn new() -> Self {
        Self {
            state: Mutex::new(LaneTurnState {
                next_sequence: 0,
                in_line: VecDeque::new(),
            }),
        }
    }

    /// Reserve the next FIFO turn on this lane synchronously.
    fn reserve(self: &Arc<Self>) -> Result<LaneTurn> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sequence = state.next_sequence;
        state.next_sequence = sequence
            .checked_add(1)
            .ok_or(Error::InboundActorInvariantViolation)?;
        state.in_line.push_back((sequence, None));
        Ok(LaneTurn {
            gate: Arc::clone(self),
            sequence,
        })
    }
}

/// RAII FIFO turn on one [`InboundLane`]: waits until every earlier turn on that lane drops, and
/// wakes the next waiter on drop even if cancelled out of order.
struct LaneTurn {
    /// Owning lane gate.
    gate: Arc<LaneTurnGate>,
    /// Assigned monotonic sequence ticket.
    sequence: u64,
}

impl LaneTurn {
    /// Wait until this turn reaches the front of its lane's FIFO queue.
    async fn wait(&self) {
        poll_fn(|cx| {
            let mut state = self
                .gate
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.in_line.front().map(|(seq, _)| *seq) == Some(self.sequence) {
                return Poll::Ready(());
            }
            if let Some((_, slot)) = state
                .in_line
                .iter_mut()
                .find(|(seq, _)| *seq == self.sequence)
            {
                *slot = Some(cx.waker().clone());
                return Poll::Pending;
            }
            Poll::Ready(())
        })
        .await;
    }
}

impl Drop for LaneTurn {
    fn drop(&mut self) {
        let waker = {
            let mut state = self
                .gate
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let was_front = state.in_line.front().map(|(seq, _)| *seq) == Some(self.sequence);
            if let Some(pos) = state
                .in_line
                .iter()
                .position(|(seq, _)| *seq == self.sequence)
            {
                state.in_line.remove(pos);
            }
            if was_front {
                state
                    .in_line
                    .front_mut()
                    .and_then(|(_, waker)| waker.take())
            } else {
                None
            }
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// Shared lifetime guard that signals mailbox shutdown once all [`InboundMailbox`] handles drop.
struct MailboxOwner {
    /// Cooperative stop source shared with in-flight lane work and the reassembly sweeper.
    stop: StopSource,
}

impl Drop for MailboxOwner {
    fn drop(&mut self) {
        self.stop.request_stop();
    }
}

/// Direct per-lane inbound dispatcher for one connection (#1376).
#[derive(Clone)]
pub(crate) struct InboundMailbox {
    /// Lifetime owner whose drop requests shutdown of in-flight work and close-time reassembly sweep.
    owner: Arc<MailboxOwner>,
    /// Weak handle to the connection's inbound processor for detached pre-admission releases.
    weak_processor: InboundProcessor<WeakLogical>,
    /// Per-lane FIFO turn gates (`Control`, `Storage`, `Application`).
    lanes: [Arc<LaneTurnGate>; INBOUND_LANE_COUNT],
    /// Shared node-wide and per-peer inbound capacity ledger.
    capacity: Arc<InboundCapacity>,
    /// Whether an async runtime was available when this connection's callback was constructed.
    runtime_available: bool,
    /// Bumped after each raw transport lease is released at the core handoff.
    handoffs: Arc<GenerationWitness>,
    /// Bumped after each completed reassembly cleanup pass, periodic or close-time.
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    cleanup_passes: Arc<GenerationWitness>,
}

impl InboundMailbox {
    /// Construct the [`InboundMailbox`] for `processor` and start its background reassembly
    /// expiration sweeper.
    pub(super) fn spawn(
        processor: InboundProcessor<WeakLogical>,
        capacity: Arc<InboundCapacity>,
        reassembly_clock: ReassemblyClock,
    ) -> Self {
        let stop = StopSource::new();
        let stop_token = stop.token();
        let cleanup_passes = Arc::new(GenerationWitness::default());
        let sweeper = run_reassembly_sweeper(
            processor.clone(),
            stop_token,
            reassembly_clock,
            Arc::clone(&cleanup_passes),
        );
        let runtime_available = spawn_detached(Box::pin(sweeper)).is_ok();
        Self {
            owner: Arc::new(MailboxOwner { stop }),
            weak_processor: processor,
            lanes: std::array::from_fn(|_| Arc::new(LaneTurnGate::new())),
            capacity,
            runtime_available,
            handoffs: Arc::new(GenerationWitness::default()),
            #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
            cleanup_passes,
        }
    }

    /// Return the [`LaneTurnGate`] for `lane`.
    const fn lane_gate(&self, lane: InboundLane) -> &Arc<LaneTurnGate> {
        let [control, storage, application] = &self.lanes;
        match lane {
            InboundLane::DhtControl => control,
            InboundLane::Storage => storage,
            InboundLane::Application => application,
        }
    }

    /// Verify that a runtime was present at spawn time and this mailbox has not been closed.
    fn ensure_open(&self) -> Result<()> {
        if !self.runtime_available {
            return Err(Error::InboundMailboxRuntimeUnavailable);
        }
        if self.owner.stop.is_stop_requested() {
            return Err(Error::InboundMailboxClosed);
        }
        Ok(())
    }

    /// Acquire an [`InboundCapacityPermit`] while observing mailbox closure.
    async fn acquire_capacity(
        &self,
        key: (Option<Did>, InboundLane, Option<ChannelLane>),
        charge: InboundCharge,
    ) -> Result<InboundCapacityPermit> {
        let stop = self.owner.stop.token();
        let acquire = self.capacity.acquire(key, charge).fuse();
        let stopped = stop.stopped().fuse();
        futures::pin_mut!(acquire, stopped);
        futures::select! {
            result = acquire => result,
            () = stopped => Err(Error::InboundMailboxClosed),
        }
    }

    /// Admit `submission` into its lane and execute its logical processing inline.
    pub(super) async fn submit_prepared(
        &self,
        processor: &InboundProcessor,
        submission: InboundSubmission,
    ) -> Result<()> {
        self.ensure_open()?;
        let Some((peer, authentication, lane, body, permit, turn)) =
            self.prepare_submission(processor, submission).await?
        else {
            return Ok(());
        };
        self.run_arrived_on_lane(processor, (peer, authentication), lane, body, permit, turn)
            .await
    }

    /// Admit a pre-admission held `submission` into its lane in arrival order without awaiting
    /// logical handler completion.
    pub(super) async fn submit_prepared_detached(
        &self,
        processor: &InboundProcessor,
        peer: Did,
        submission: InboundSubmission,
    ) -> Result<()> {
        self.ensure_open()?;
        let Some((event_peer, authentication, lane, body, permit, turn)) =
            self.prepare_submission(processor, submission).await?
        else {
            return Ok(());
        };
        self.spawn_released_on_lane(peer, (event_peer, authentication), lane, body, permit, turn)
    }

    /// Reserve inbound capacity, hand off the raw transport lease, commit pre-lane admission, and
    /// claim the next FIFO turn on the frame's [`InboundLane`].
    async fn prepare_submission(
        &self,
        processor: &InboundProcessor,
        submission: InboundSubmission,
    ) -> Result<
        Option<(
            Option<Did>,
            Authentication,
            InboundLane,
            InboundEventBody,
            InboundCapacityPermit,
            LaneTurn,
        )>,
    > {
        let InboundSubmission {
            peer,
            authentication,
            prepared,
            lease:
                InboundFrameLease {
                    bytes,
                    uncompressed_bytes,
                    transport_credit,
                    carrier,
                    #[cfg(test)]
                    in_flight,
                },
        } = submission;
        let lane = prepared.lane;
        if !processor.pending_connection_admits(peer).await? {
            return Ok(None);
        }
        let charge = InboundCharge::Bytes(memory_reservation(uncompressed_bytes));
        let permit = self.acquire_capacity((peer, lane, carrier), charge).await?;
        let PreparedInboundFrame {
            payload, message, ..
        } = prepared;
        drop((bytes, transport_credit));
        #[cfg(test)]
        drop(in_flight);
        self.handoffs.bump();
        if !processor.pending_connection_admits(peer).await? {
            return Ok(None);
        }
        let payload = processor
            .accept_verified_logical_message(peer, authentication, payload)
            .await?;
        let arrival = Arrival {
            peer,
            authentication,
        };
        let admitted_final = processor
            .admit_final_transaction(&payload, &message, lane, arrival)
            .await?;
        self.ensure_open()?;
        let turn = self.lane_gate(lane).reserve()?;
        let body = InboundEventBody::Payload(Box::new(InboundPayloadEvent {
            payload,
            message,
            admitted_final,
        }));
        Ok(Some((peer, authentication, lane, body, permit, turn)))
    }

    /// Admit an unsigned `LinkControl::Ping` / `Pong` liveness frame onto
    /// [`InboundLane::DhtControl`] (#1370).
    pub(super) async fn submit_liveness_control(
        &self,
        processor: &InboundProcessor,
        attempt: crate::swarm::transport::PendingConnectionAttempt,
        control: super::LivenessControl,
        lease: InboundFrameLease,
        provenance: FrameProvenance,
    ) -> Result<()> {
        self.ensure_open()?;
        let peer_did = attempt.peer();
        let peer = Some(peer_did);
        let authentication = processor.authentication_of(peer);
        let InboundFrameLease {
            bytes,
            uncompressed_bytes,
            transport_credit,
            carrier,
            #[cfg(test)]
            in_flight,
        } = lease;
        if !processor.pending_connection_admits(peer).await? {
            return Ok(());
        }
        let lane = InboundLane::DhtControl;
        let charge = InboundCharge::Bytes(memory_reservation(uncompressed_bytes));
        let permit = self.acquire_capacity((peer, lane, carrier), charge).await?;
        drop((bytes, transport_credit));
        #[cfg(test)]
        drop(in_flight);
        self.handoffs.bump();
        if !processor.pending_connection_admits(peer).await? {
            return Ok(());
        }
        self.ensure_open()?;
        let turn = self.lane_gate(lane).reserve()?;
        let body = InboundEventBody::Liveness { attempt, control };
        match provenance {
            FrameProvenance::Arrived => {
                self.run_arrived_on_lane(
                    processor,
                    (peer, authentication),
                    lane,
                    body,
                    permit,
                    turn,
                )
                .await
            }
            FrameProvenance::Released => self.spawn_released_on_lane(
                peer_did,
                (peer, authentication),
                lane,
                body,
                permit,
                turn,
            ),
        }
    }

    /// Admit one sub-signature [`crate::chunk::Chunk`] fragment, reassembling it inline before
    /// verification and executing the completed payload on its category lane (#1368).
    pub(super) async fn submit_fragment(
        &self,
        processor: &InboundProcessor,
        (peer, authentication): (Option<Did>, Authentication),
        chunk: crate::chunk::Chunk,
        lease: InboundFrameLease,
        provenance: FrameProvenance,
    ) -> Result<()> {
        self.ensure_open()?;
        if !processor.pending_connection_admits(peer).await? {
            return Ok(());
        }
        let InboundFrameLease {
            bytes,
            uncompressed_bytes,
            transport_credit,
            carrier,
            #[cfg(test)]
            in_flight,
        } = lease;
        let introducer = Arrival {
            peer,
            authentication,
        }
        .introducer(processor.logical.transport.dht.edges());
        let lane = InboundLane::of_carrier(carrier);
        let charge = fragment_arrival_charge(
            &chunk,
            uncompressed_bytes,
            processor.logical.transport.reassembly_limits(),
            (carrier, introducer),
        );
        let mut permit = self.acquire_capacity((peer, lane, carrier), charge).await?;
        drop((bytes, transport_credit));
        #[cfg(test)]
        drop(in_flight);
        self.handoffs.bump();
        if !processor.pending_connection_admits(peer).await? {
            return Ok(());
        }
        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
        crate::simulation::wait_reassembly_service(uncompressed_bytes).await;
        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
        let chunk_id = chunk.meta.id;
        let held_charge = permit.take();
        let (outcome, max_message_bytes) = processor
            .handle_chunk((peer, authentication), chunk, held_charge, carrier)
            .await;
        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
        if matches!(
            &outcome,
            ReassemblyOutcome::Incomplete | ReassemblyOutcome::Complete(_)
        ) {
            crate::simulation::record_reassembly_advance(chunk_id);
        }
        let retained = match outcome {
            ReassemblyOutcome::Complete(retained) => retained,
            ReassemblyOutcome::Incomplete
            | ReassemblyOutcome::Rejected(ReassemblyRejection::Replay) => {
                return Ok(());
            }
            ReassemblyOutcome::Rejected(ReassemblyRejection::Invalid) => {
                processor.record_receive_failure(peer, authentication).await;
                return Err(Error::InvalidChunkMessage);
            }
        };
        let retained_carrier = retained.carrier();
        let (reassembled_bytes, charge) = retained.into_parts();
        permit.restore(charge);
        let reassembled = processor
            .complete_reassembled_payload(
                (peer, authentication),
                reassembled_bytes.as_ref(),
                retained_carrier,
                max_message_bytes,
            )
            .await?;
        self.ensure_open()?;
        let target_lane = reassembled.lane;
        let turn = self.lane_gate(target_lane).reserve()?;
        let body = InboundEventBody::Payload(Box::new(InboundPayloadEvent {
            payload: reassembled.payload,
            message: reassembled.message,
            admitted_final: reassembled.admitted_final,
        }));
        match provenance {
            FrameProvenance::Arrived => {
                self.run_arrived_on_lane(
                    processor,
                    (peer, authentication),
                    target_lane,
                    body,
                    permit,
                    turn,
                )
                .await
            }
            FrameProvenance::Released => {
                let log_peer = peer.ok_or(Error::InboundActorInvariantViolation)?;
                self.spawn_released_on_lane(
                    log_peer,
                    (peer, authentication),
                    target_lane,
                    body,
                    permit,
                    turn,
                )
            }
        }
    }

    /// Execute an arrived event directly inline in the caller's transport lane drainer, racing
    /// against cooperative mailbox shutdown.
    async fn run_arrived_on_lane(
        &self,
        processor: &InboundProcessor,
        (peer, authentication): (Option<Did>, Authentication),
        lane: InboundLane,
        body: InboundEventBody,
        permit: InboundCapacityPermit,
        turn: LaneTurn,
    ) -> Result<()> {
        let stop = self.owner.stop.token();
        let run = async move {
            turn.wait().await;
            let _turn = turn;
            let _permit = permit;
            execute_inbound_event(processor, (peer, authentication), lane, body).await
        }
        .fuse();
        let stopped = stop.stopped().fuse();
        futures::pin_mut!(run, stopped);
        let result = futures::select! {
            result = run => result,
            () = stopped => return Err(Error::InboundMailboxClosed),
        };
        normalize_event_outcome(result)
    }

    /// Spawn execution for a pre-admission released frame whose lane turn has already been
    /// reserved synchronously in arrival order.
    fn spawn_released_on_lane(
        &self,
        log_peer: Did,
        (peer, authentication): (Option<Did>, Authentication),
        lane: InboundLane,
        body: InboundEventBody,
        permit: InboundCapacityPermit,
        turn: LaneTurn,
    ) -> Result<()> {
        let weak_processor = self.weak_processor.clone();
        let stop = self.owner.stop.token();
        let task = async move {
            let run = async move {
                turn.wait().await;
                let _turn = turn;
                let _permit = permit;
                let Some(processor) = weak_processor.upgrade() else {
                    return Ok(());
                };
                execute_inbound_event(&processor, (peer, authentication), lane, body).await
            }
            .fuse();
            let stopped = stop.stopped().fuse();
            futures::pin_mut!(run, stopped);
            let result = futures::select! {
                result = run => result,
                () = stopped => return,
            };
            if let Err(error) = normalize_event_outcome(result) {
                tracing::warn!(
                    peer = %log_peer,
                    error = ?error,
                    "failed to deliver a message released from the pre-admission hold"
                );
            }
        };
        spawn_detached(Box::pin(task)).map_err(|_| Error::InboundMailboxRuntimeUnavailable)
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn admitted_count_for_test(&self) -> usize {
        self.capacity.admitted_count_for_test()
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) async fn await_admitted_count_for_test(&self, predicate: impl Fn(usize) -> bool) {
        self.capacity.await_admitted_count_for_test(predicate).await;
    }

    /// Wait until the number of arrivals waiting for the mailbox satisfies `predicate`.
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) async fn await_waiting_for_test(&self, predicate: impl Fn(usize) -> bool) {
        self.capacity.await_waiting_for_test(predicate).await;
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) async fn await_handoffs_for_test(&self, predicate: impl Fn(u64) -> bool) {
        self.handoffs.await_until(predicate).await;
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn cleanup_passes_for_test(&self) -> u64 {
        self.cleanup_passes.get()
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) async fn await_cleanup_passes_for_test(&self, predicate: impl Fn(u64) -> bool) {
        self.cleanup_passes.await_until(predicate).await;
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn hold_application_admission_for_test(&self) -> Result<impl Drop> {
        self.ensure_open()?;
        self.lane_gate(InboundLane::Application).reserve()
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn hold_application_capacity_for_test(
        &self,
        peer: crate::dht::Did,
    ) -> Result<InboundCapacityPermit> {
        self.capacity
            .try_acquire(Some(peer), InboundLane::Application, 1)
            .map_err(|refusal| refusal.into_error(Some(peer), 1))
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn close_for_test(&self) {
        self.owner.stop.request_stop();
    }
}

#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(super) const fn application_capacity_for_test() -> usize {
    INBOUND_MAILBOX_CAPACITY - INBOUND_RESERVED_TRANSFERS_PER_LANE * (INBOUND_LANE_COUNT - 1)
}

/// The frames one peer may have in flight: the bound an admitted peer and a peer awaiting
/// admission share.
pub(super) const fn peer_capacity() -> usize {
    INBOUND_PEER_CAPACITY
}

/// Background task sweeping expired partial reassemblies while the connection callback lives, and
/// retaining bounded close-time reassembly state until protocol TTL after close.
async fn run_reassembly_sweeper(
    processor: InboundProcessor<WeakLogical>,
    stop: StopToken,
    reassembly_clock: ReassemblyClock,
    cleanup_passes: Arc<GenerationWitness>,
) {
    let mut next_cleanup = Instant::now() + REASSEMBLY_CLEANUP_INTERVAL;
    loop {
        if stop.should_stop() {
            finish_reassembly_after_close(&processor, &reassembly_clock, &cleanup_passes).await;
            return;
        }
        let delay = next_cleanup.saturating_duration_since(Instant::now());
        if delay.is_zero() {
            if !cleanup_expired_reassembly(
                &processor,
                &reassembly_clock,
                &cleanup_passes,
                &mut next_cleanup,
            )
            .await
            {
                return;
            }
            continue;
        }
        let sleep_fut = try_sleep(delay).fuse();
        let stopped = stop.stopped().fuse();
        futures::pin_mut!(sleep_fut, stopped);
        futures::select! {
            completed = sleep_fut => {
                if !completed {
                    tracing::error!("stopping reassembly sweeper after timer scheduling failed");
                    processor.discard_reassembly_after_close_timer_failure().await;
                    return;
                }
                if !cleanup_expired_reassembly(
                    &processor,
                    &reassembly_clock,
                    &cleanup_passes,
                    &mut next_cleanup,
                )
                .await
                {
                    return;
                }
            }
            () = stopped => {
                finish_reassembly_after_close(&processor, &reassembly_clock, &cleanup_passes).await;
                return;
            }
        }
    }
}

/// Sweep expired reassemblies once and advance `next_cleanup`, returning `false` once the
/// transport has been dropped.
async fn cleanup_expired_reassembly(
    processor: &InboundProcessor<WeakLogical>,
    reassembly_clock: &ReassemblyClock,
    cleanup_passes: &GenerationWitness,
    next_cleanup: &mut Instant,
) -> bool {
    let Some(bound) = processor.upgrade() else {
        return false;
    };
    bound
        .remove_expired_reassembly_at(reassembly_clock.now_ms())
        .await;
    *next_cleanup = Instant::now() + REASSEMBLY_CLEANUP_INTERVAL;
    cleanup_passes.bump();
    true
}

/// Sweep remaining incomplete reassemblies until TTL expiry after mailbox close so an
/// authenticated peer cannot erase an incomplete-message penalty by closing early.
async fn finish_reassembly_after_close(
    processor: &InboundProcessor<WeakLogical>,
    reassembly_clock: &ReassemblyClock,
    cleanup_passes: &GenerationWitness,
) {
    if !processor.prepare_reassembly_for_close().await {
        return;
    }
    let mut next_cleanup = Instant::now();
    loop {
        if !cleanup_expired_reassembly(
            processor,
            reassembly_clock,
            cleanup_passes,
            &mut next_cleanup,
        )
        .await
            || !processor.has_pending_reassembly().await
        {
            return;
        }
        let delay = next_cleanup.saturating_duration_since(Instant::now());
        if !try_sleep(delay).await {
            tracing::error!("disabled close-time reassembly cleanup after timer scheduling failed");
            processor
                .discard_reassembly_after_close_timer_failure()
                .await;
            return;
        }
    }
}

/// What a fragment of `wire_bytes` carrying `chunk`, on `carrier` from the slot `introducer`,
/// reserves on the mailbox ledger (load-bounds paper, Law 4, #932, #1368): a chunked message is
/// charged once, at its first fragment `[0, n]` of `d₀` bytes, for the retained `n·d₀` its buffer
/// and its completed copy take (never less than its own frame), on the lane of its carrier's class
/// and in the open-message table; any later fragment is covered by that charge.
fn fragment_arrival_charge(
    chunk: &crate::chunk::Chunk,
    wire_bytes: usize,
    limits: crate::chunk::ReassemblyLimits,
    (carrier, introducer): (Option<ChannelLane>, Principal),
) -> InboundCharge {
    let frame = memory_reservation(wire_bytes);
    match chunk.chunk {
        [0, total] if limits.admits_first_chunk_shape(chunk) => {
            let claimed = usize::try_from(total)
                .unwrap_or(usize::MAX)
                .saturating_mul(chunk.data.len());
            let upper_bound = if crate::message::may_start_compressed_payload(chunk.data.as_ref()) {
                claimed.max(
                    crate::message::MAX_COMPRESSED_FRAME_WIRE_BYTES.min(limits.max_message_bytes),
                )
            } else {
                claimed
            };
            InboundCharge::Message {
                bytes: memory_reservation(upper_bound).max(frame),
                lane: InboundLane::of_carrier(carrier),
                introducer,
            }
        }
        [0, _] => InboundCharge::Bytes(frame),
        _ => InboundCharge::Covered,
    }
}

/// Execute one [`InboundEventBody`] once its FIFO [`LaneTurn`] has reached the front of `lane`.
async fn execute_inbound_event(
    processor: &InboundProcessor,
    (peer, authentication): (Option<Did>, Authentication),
    lane: InboundLane,
    body: InboundEventBody,
) -> Result<()> {
    if !processor.pending_connection_admits(peer).await? {
        return Ok(());
    }
    match body {
        InboundEventBody::Payload(payload_event) => {
            let InboundPayloadEvent {
                payload,
                message,
                admitted_final,
            } = *payload_event;
            processor.logical.tap_inbound(&payload);
            processor.logical.pass_tapped_lane(lane).await;
            let arrival = Arrival {
                peer,
                authentication,
            };
            if !admitted_final {
                processor
                    .admit_final_transaction(&payload, &message, lane, arrival)
                    .await?;
            }
            let introducer = arrival.introducer(processor.logical.transport.dht.edges());
            process_logical_message(&processor.logical, &payload, introducer, Some(message)).await
        }
        InboundEventBody::Liveness { attempt, control } => {
            processor.logical.pass_tapped_lane(lane).await;
            let transport = &processor.logical.transport;
            match control {
                super::LivenessControl::Ping(nonce) => {
                    match transport.send_probe_pong(attempt, nonce).await {
                        Ok(()) => Ok(()),
                        Err(error) if error.is_transient_routing_refusal() => Ok(()),
                        Err(error) => Err(error),
                    }
                }
                super::LivenessControl::Pong(nonce) => transport
                    .answer_liveness_probe_attempt_at(attempt, nonce, transport.now_ms_i64())
                    .map(drop),
            }
        }
    }
}

/// Dispatch `payload`, delivered by `introducer`, then hand its application data, if any, to the
/// application inbox:
/// queued or, when full, dropped, counted and logged by the inbox, and told as
/// [`SwarmEvent::MessageDropped`](crate::swarm::application::SwarmEvent::MessageDropped) when it
/// came from an admitted peer (#969). Never waits on the application.
async fn process_logical_message(
    pipeline: &LogicalInbound,
    payload: &MessagePayload,
    introducer: Principal,
    prepared_message: Option<crate::message::Message>,
) -> Result<()> {
    let message = pipeline
        .handle_payload(payload, introducer, prepared_message)
        .await?;
    if let Some(application) = pipeline.application_message(payload, message) {
        let from = application.from;
        if pipeline.transport.application().outlet.deliver(application) == Delivered::Dropped {
            if let Err(error) = pipeline.transport.announce_message_dropped(from) {
                tracing::warn!(peer = %from, ?error, "failed to announce a dropped message");
            }
        }
    }
    Ok(())
}

/// Normalize an event's logical `result`: a view refusal is the protocol's answer, not a failure
/// (#1151), so it is logged here once at debug and treated as `Ok(())`.
fn normalize_event_outcome(result: Result<()>) -> Result<()> {
    result.or_else(|error| {
        if error.is_view_refusal() {
            tracing::debug!(error = ?error, "refused a message this node's view does not assign it");
            Ok(())
        } else {
            Err(error)
        }
    })
}

#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
mod test_admission_saturation;
#[cfg(test)]
mod test_inbound;
#[cfg(test)]
mod test_open_messages;
