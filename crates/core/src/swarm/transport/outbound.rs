//! Per-peer outbound transfer scheduling.
//!
//! Each class owns one FIFO lane with a window of `OUTBOUND_LANE_WINDOW` transfers in flight
//! (#899): a transfer whose last frame awaits delivery no longer blocks its successors, so
//! consecutive messages pipeline, while a chunked transfer's frames stay contiguous. Runnable
//! lanes use bounded DHT-control priority and round-robin service for storage, E2E, and
//! application traffic.
//! Cross-class order is not preserved; ordered sequences must stay in one class.
//! Each iteration handles the available command backlog and completed deliveries,
//! then admits at most one frame before choosing again.
//! This boundary can consume one send-accept budget and, after an irrevocable
//! timeout, one bounded close interval before another lane runs.
//!
//! A peer admits at most `OUTBOUND_TRANSFER_QUEUE_CAPACITY` transfers across
//! the command channel, lane queues, and delivery waits. Shutdown closes the
//! command channel synchronously; the worker then cancels every admitted
//! transfer and drops outstanding delivery futures.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::Weak;

use class_credit::ClassCredit;
use class_credit::CreditWaitFuture;
use futures::future::FutureExt;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use queue::CLASSES;
use rings_transport::delivery::DeliveryFuture;

use super::delivery::await_delivery_or_cancel;
use super::delivery::send_data_with_timeout;
use super::delivery::ChunkSendCancelReason;
use super::delivery::ChunkSendPermit;
use super::delivery::ChunkSendProgress;
use super::delivery::DeliveryProgress;
use super::delivery::FrameTarget;
use super::delivery::SendCompletionOutcome;
use super::delivery::TransferStop;
use super::AdmittedConnection;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::lifecycle::StopSource;
use crate::measure::MeasureImpl;
use crate::utils::SharedClock;
#[cfg(all(test, not(target_family = "wasm")))]
use crate::utils::SystemClock;

mod admission;
/// Per-peer and node-wide outbound capacity reservation and fair queuing.
mod capacity;
mod class_credit;
mod link_state;
mod mailbox;
mod measurement;
/// Core outbound scheduling classes, completion policies, and per-class indexing.
mod model;
/// Per-class FIFO transfer lanes and bounded control-priority scheduler queues.
mod queue;
mod sender_bounded;
mod session_encoding;
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
mod simulation_pressure;
/// Runtime-specific spawning for outbound peer and measurement workers.
mod spawn;
#[cfg(test)]
pub(super) mod test_trace;
mod worker_input;
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(crate) use link_state::LINK_CONTROL_IN_FLIGHT_CAPACITY;
mod transfer;

pub(super) use admission::DetachedAdmission;
pub(super) use admission::DetachedAdmissionCancel;
pub(super) use admission::DetachedAdmissionClaim;
#[cfg(test)]
pub(super) use capacity::admits_now;
#[cfg(test)]
pub(super) use capacity::CapacityScope;
pub(super) use capacity::CapacityView;
use capacity::GlobalTransferCapacity;
pub(super) use capacity::PeerProgress;
pub(super) use capacity::PeerStamp;
use capacity::TransferCapacity;
use capacity::TransferCapacityAnchor;
pub(super) use capacity::TransferCapacityPermit;
pub(super) use capacity::TransferDemand;
#[cfg(test)]
pub(crate) use capacity::OUTBOUND_CONTROL_RESERVED_TRANSFERS;
#[cfg(test)]
pub(crate) use capacity::OUTBOUND_DATA_TRANSFER_CAPACITY;
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(crate) use capacity::OUTBOUND_GLOBAL_BYTE_CAPACITY;
#[cfg(test)]
pub(crate) use capacity::OUTBOUND_TRANSFER_QUEUE_CAPACITY;
pub(super) use link_state::LinkControlPermit;
use link_state::PeerLinkState;
use mailbox::MailboxReceiver;
use mailbox::MailboxSender;
use measurement::MeasurementReceiver;
use measurement::MeasurementRecorder;
use measurement::OutboundMeasurement;
pub(super) use model::OutboundCompletion;
pub(super) use model::OutboundMessageKind;
use model::PerClass;
pub(super) use model::TransferClass;
use queue::FrameRemainder;
use queue::RunnableTransfer;
use queue::TransferQueues;
#[cfg(test)]
pub(crate) use queue::OUTBOUND_CONTROL_BURST;
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(crate) use queue::OUTBOUND_LANE_WINDOW;
pub(super) use sender_bounded::SenderBound;
pub(super) use sender_bounded::SenderBounded;
use session_encoding::SharedDelegationLessee;
use spawn::spawn_worker;
pub(super) use transfer::ChunkFrames;
pub(super) use transfer::ChunkedFrameSource;
use transfer::FinalTransferResult;
use transfer::OutboundFrame;
pub(super) use transfer::OutboundTransfer;
pub(super) use transfer::OutboundTransferRoute;
use transfer::ShutdownBatch;

/// Transfer paired with its capacity permit so the permit drops before completion senders.
struct ScheduledTransfer<T = OutboundTransfer, P = TransferCapacityPermit> {
    /// Owned outbound transfer payload and completion channel.
    transfer: T,
    /// Capacity permit held for the transfer and released first on drop.
    capacity_permit: Option<P>,
}

impl<T, P> ScheduledTransfer<T, P> {
    /// Pair `transfer` with its reserved `capacity_permit`.
    fn new(transfer: T, capacity_permit: P) -> Self {
        Self {
            transfer,
            capacity_permit: Some(capacity_permit),
        }
    }
}

impl<T, P> Drop for ScheduledTransfer<T, P> {
    fn drop(&mut self) {
        // Completion senders may live inside `transfer`. Release admission
        // before Rust drops that field and wakes a receiver.
        self.capacity_permit.take();
    }
}

/// One mailbox command. The worker handles a batch of submissions in FIFO order,
/// through [`OutboundWorker::handle_commands`]. Only shutdown bypasses that
/// dispatcher, after closing ingress and cancelling all admitted transfers.
enum OutboundCommand {
    /// A transfer admitted by the submitter; rejected on arrival if its stop
    /// token is already set.
    Submit(Box<ScheduledTransfer>),
    /// Some transfer's stop token was set after it was submitted: cancel
    /// every queued transfer whose token is set.
    CancelStopped,
}

/// Scheduled transfer tagged with its worker-local delivery correlation ID.
struct QueuedTransfer {
    /// Monotonic worker-local identifier correlating frame delivery futures.
    id: u64,
    /// Underlying transfer and capacity permit.
    scheduled: ScheduledTransfer,
}

/// Completion event produced by an in-flight frame delivery future.
struct DeliveryEvent {
    /// Worker-local identifier of the transfer that sent the frame.
    id: u64,
    /// Scheduling class lane owning the transfer.
    class: TransferClass,
    /// Outcome or cancellation of the awaited frame delivery.
    result: ChunkSendProgress<Result<()>>,
}

/// Whether terminating a transfer should advance the scheduler's fairness cursor.
#[derive(Clone, Copy)]
enum TerminationFairness {
    /// Fairness was already charged when the frame was admitted.
    AlreadyAdvanced,
    /// Charge one scheduling turn for a transfer that failed before frame admission.
    AdvanceFailedAttempt,
}

/// Next action determined for the worker's currently active transfer.
enum ActiveFrameStep {
    /// Transfer stop was requested before encoding the next frame.
    Stopped,
    /// Frame source is exhausted and the transfer has succeeded.
    Complete,
    /// Producing or encoding the next frame failed with an error.
    Failed(Error),
    /// Encoded frame bytes ready to be admitted to the backend transport.
    Send {
        /// Scheduling class lane for the frame.
        class: TransferClass,
        /// Whether this frame is the first frame of the transfer.
        before_first_frame: bool,
        /// Serialized wire bytes to transmit.
        bytes: bytes::Bytes,
        /// Static context label describing the frame kind for diagnostics.
        context: &'static str,
    },
}

/// Resolve a cancelled transfer into a caller outcome, preserving initial cancel errors.
fn resolve_cancelled_transfer(
    before_first_frame: bool,
    reason: ChunkSendCancelReason,
) -> Result<SendCompletionOutcome> {
    if before_first_frame {
        reason
            .resolve_initial()
            .map(|()| SendCompletionOutcome::Cancelled)
    } else {
        Ok(SendCompletionOutcome::Cancelled)
    }
}

/// Cloneable handle for submitting transfers to and cancelling work on one peer's worker.
#[derive(Clone)]
pub(super) struct OutboundPeerHandle {
    /// Shared peer scheduler state and mailbox sender.
    state: Arc<OutboundPeerState>,
}

/// Shared state backing an [`OutboundPeerHandle`].
struct OutboundPeerState {
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    peer: Did,
    /// Mailbox sender delivering commands to the peer's outbound worker.
    sender: MailboxSender<OutboundCommand>,
    /// The link's tables, kept across worker replacements under one generation.
    link: PeerLinkState,
    /// Strong lifetime anchor; the peer registry intentionally stores only a `Weak` reference.
    _capacity_anchor: TransferCapacityAnchor,
    /// Stop authority shared with the peer's worker and its submitted transfers.
    stop: StopSource,
}

impl OutboundPeerHandle {
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn reserve(
        &self,
        peer: Did,
        class: TransferClass,
        bytes: usize,
    ) -> Result<TransferCapacityPermit> {
        if self.state.stop.is_stop_requested() {
            return Err(Error::ChannelSendMessageFailed);
        }
        self.state._capacity_anchor.admit_now(peer, class, bytes)
    }

    /// Submit `transfer` with its `capacity_permit` to the peer's outbound worker.
    pub(super) fn submit(
        &self,
        transfer: OutboundTransfer,
        capacity_permit: TransferCapacityPermit,
    ) -> Result<()> {
        if self.state.stop.is_stop_requested() {
            return Err(Error::ChannelSendMessageFailed);
        }
        let mut transfer = transfer;
        transfer.bind_scheduler_stop(self.state.stop.token());
        let scheduled = ScheduledTransfer::new(transfer, capacity_permit);
        if self.state.stop.is_stop_requested() {
            return Err(Error::ChannelSendMessageFailed);
        }
        let command = OutboundCommand::Submit(Box::new(scheduled));
        let (result, submitted) = match self.state.sender.send_if(command, |command| {
            matches!(command, OutboundCommand::Submit(scheduled) if !scheduled.transfer.is_stopped())
        }) {
            Ok(()) => (Ok(()), true),
            Err(OutboundCommand::Submit(scheduled)) if scheduled.transfer.is_stopped() => {
                if let Some(final_result) = OutboundWorker::cancel_scheduled_transfer(*scheduled) {
                    final_result.publish();
                }
                (Ok(()), false)
            }
            Err(_) => (Err(Error::ChannelSendMessageFailed), false),
        };
        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
        if submitted {
            test_trace::record_outbound_submit();
            test_trace::record_submission(self.state.peer);
        }
        #[cfg(not(all(test, feature = "dummy", not(target_family = "wasm"))))]
        let _ = submitted;
        result
    }

    /// Notify the peer's worker to scan for and cancel any stopped queued transfers.
    pub(super) fn cancel_stopped(&self) {
        let _ = self
            .state
            .sender
            .send_coalesced(OutboundCommand::CancelStopped);
    }

    /// Stop the peer's worker and close its command mailbox.
    fn shutdown(&self) {
        self.state.shutdown();
    }
}

impl OutboundPeerState {
    /// Request worker stop and close the command mailbox.
    fn shutdown(&self) {
        self.stop.request_stop();
        self.sender.close();
    }
}

impl Drop for OutboundPeerState {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Registry managing per-peer outbound workers, capacity trackers, and sender-bounded slots.
pub(super) struct OutboundSchedulers {
    /// Synchronized table of active peer workers and weak capacity handles.
    registry: Mutex<OutboundRegistry>,
    /// Node-wide outbound byte capacity shared across all peers.
    global_capacity: Arc<GlobalTransferCapacity>,
    /// Optional measurement sink attached to newly spawned peer workers.
    measure: Option<MeasureImpl>,
    /// Shared clock passed to peer link states for session encoding and leases.
    clock: SharedClock,
    /// Transfers their sender bounds, which hold no shared capacity.
    sender_bounded: SenderBounded,
}

/// Active peer worker handles and weak per-peer capacity entries.
#[derive(Default)]
struct OutboundRegistry {
    /// Live outbound worker handles keyed by peer DID.
    peers: BTreeMap<Did, OutboundPeerHandle>,
    /// Weak references to per-peer capacity trackers keyed by peer DID.
    capacities: BTreeMap<Did, Weak<TransferCapacity>>,
}

impl OutboundRegistry {
    /// Remove capacity entries whose strong references have all been dropped.
    fn prune_capacities(&mut self) {
        self.capacities
            .retain(|_, capacity| capacity.strong_count() > 0);
    }

    /// Return the existing live capacity tracker for `peer`, or allocate a new one.
    fn capacity(
        &mut self,
        peer: Did,
        global: &Arc<GlobalTransferCapacity>,
    ) -> Arc<TransferCapacity> {
        self.prune_capacities();
        if let Some(capacity) = self.capacities.get(&peer).and_then(Weak::upgrade) {
            return capacity;
        }
        let capacity = Arc::new(TransferCapacity::new(global.clone()));
        self.capacities.insert(peer, Arc::downgrade(&capacity));
        capacity
    }
}

impl OutboundSchedulers {
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn new(measure: Option<MeasureImpl>) -> Self {
        Self::new_with_clock(measure, Arc::new(SystemClock))
    }

    /// Create an outbound scheduler registry backed by `measure` and `clock`.
    pub(super) fn new_with_clock(measure: Option<MeasureImpl>, clock: SharedClock) -> Self {
        Self {
            registry: Mutex::new(OutboundRegistry::default()),
            global_capacity: Arc::new(GlobalTransferCapacity::new()),
            measure,
            clock,
            sender_bounded: SenderBounded::default(),
        }
    }

    /// Return the active worker handle for `peer`, spawning a new worker if absent or stopped.
    pub(super) fn handle(&self, peer: Did) -> Result<OutboundPeerHandle> {
        let mut registry = self.lock_registry();
        if let Some(handle) = registry
            .peers
            .get(&peer)
            .filter(|handle| !handle.state.stop.is_stop_requested())
        {
            return Ok(handle.clone());
        }
        // A worker replaced under an unchanged connection generation keeps the link's tables:
        // the leases the peer granted stay held, and the sends still in flight stay counted. A
        // newer generation empties the lessee table by itself on its first frame.
        let link = match registry.peers.remove(&peer) {
            Some(stopped) => {
                let link = stopped.state.link.clone();
                stopped.shutdown();
                link
            }
            None => PeerLinkState::new_with_clock(self.clock.clone()),
        };
        let capacity = registry.capacity(peer, &self.global_capacity);
        let (sender, receiver) = mailbox::channel();
        let stop = StopSource::new();
        let state = rings_runtime::shared(OutboundPeerState {
            #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
            peer,
            sender,
            link: link.clone(),
            _capacity_anchor: TransferCapacityAnchor::new(capacity),
            stop: stop.clone(),
        });
        let handle = OutboundPeerHandle { state };
        let (measurements, measurement_receiver) =
            MeasurementRecorder::channel(self.measure.clone(), peer);
        spawn_worker(
            OutboundWorker::new(receiver, stop, measurements, peer, link),
            measurement_receiver,
        )?;
        registry.peers.insert(peer, handle.clone());
        Ok(handle)
    }

    /// Acquire per-peer and global capacity for `demand`, waiting in the fair queue if needed.
    pub(super) async fn reserve(
        &self,
        peer: Did,
        demand: TransferDemand,
    ) -> Result<TransferCapacityPermit> {
        let capacity = self.lock_registry().capacity(peer, &self.global_capacity);
        capacity.acquire(peer, demand.class(), demand.bytes()).await
    }

    /// [`Self::reserve`] without waiting; see [`TransferCapacity::admit_now`].
    pub(super) fn reserve_now(
        &self,
        peer: Did,
        demand: TransferDemand,
    ) -> Result<TransferCapacityPermit> {
        let capacity = self.lock_registry().capacity(peer, &self.global_capacity);
        capacity.admit_now(peer, demand.class(), demand.bytes())
    }

    /// A permit holding no shared capacity for a transfer `bound` admits, if it admits one now;
    /// see `outbound::sender_bounded`.
    pub(super) fn reserve_bounded_by_sender(
        &self,
        bound: SenderBound,
        peer: Did,
    ) -> Option<TransferCapacityPermit> {
        self.sender_bounded
            .admit(bound, peer)
            .map(TransferCapacityPermit::bounded_by_sender)
    }

    /// Remove and shut down the outbound worker for `peer`, pruning dead capacity entries.
    pub(super) fn shutdown(&self, peer: Did) {
        let handle = self.lock_registry().peers.remove(&peer);
        if let Some(handle) = handle {
            handle.shutdown();
        }
        self.lock_registry().prune_capacities();
    }

    #[cfg(all(test, not(all(feature = "wasm", target_family = "wasm"))))]
    pub(super) fn peer_count_for_test(&self) -> usize {
        self.lock_registry().peers.len()
    }

    #[cfg(all(test, not(all(feature = "wasm", target_family = "wasm"))))]
    pub(super) fn capacity_key_count_for_test(&self) -> usize {
        self.lock_registry().capacities.len()
    }

    /// The live capacity of `peer`, if any permit or scheduler still holds it.
    #[cfg(all(test, not(target_family = "wasm")))]
    fn capacity_for_test(&self, peer: Did) -> Option<Arc<TransferCapacity>> {
        self.lock_registry()
            .capacities
            .get(&peer)
            .and_then(Weak::upgrade)
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    fn admitted_transfer_count_for_test(&self, peer: Did) -> Option<usize> {
        self.capacity_for_test(peer)
            .map(|capacity| capacity.admitted())
    }

    /// Subscribe to the deallocation of `peer`'s live capacity; `None` when none is live.
    #[cfg(all(test, not(feature = "dummy"), not(target_family = "wasm")))]
    fn subscribe_capacity_retirement_for_test(
        &self,
        peer: Did,
    ) -> Option<tokio::sync::watch::Receiver<()>> {
        self.capacity_for_test(peer)
            .map(|capacity| capacity.subscribe_retirement())
    }

    #[cfg(test)]
    fn admitted_transfer_total_for_test(&self) -> usize {
        let mut registry = self.lock_registry();
        registry.prune_capacities();
        registry
            .capacities
            .values()
            .filter_map(Weak::upgrade)
            .map(|capacity| capacity.admitted())
            .sum::<usize>()
            + self.sender_bounded.in_flight_for_test()
    }

    /// Lock the peer registry, recovering the inner guard if poisoned.
    fn lock_registry(&self) -> MutexGuard<'_, OutboundRegistry> {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for OutboundSchedulers {
    fn drop(&mut self) {
        let registry = match self.registry.get_mut() {
            Ok(registry) => registry,
            Err(poisoned) => poisoned.into_inner(),
        };
        for handle in registry.peers.values() {
            handle.shutdown();
        }
    }
}

/// Boxed future awaiting a single in-flight frame delivery and yielding its [`DeliveryEvent`].
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
type DeliveryWaitFuture = Pin<Box<dyn Future<Output = DeliveryEvent> + Send>>;
/// Boxed future awaiting a single in-flight frame delivery and yielding its [`DeliveryEvent`] on wasm.
#[cfg(all(feature = "wasm", target_family = "wasm"))]
type DeliveryWaitFuture = Pin<Box<dyn Future<Output = DeliveryEvent>>>;

/// Per-peer background worker driving outbound transfer scheduling and frame delivery.
struct OutboundWorker {
    #[cfg(test)]
    peer: Did,
    /// Mailbox receiver delivering submission and cancellation commands.
    receiver: MailboxReceiver<OutboundCommand>,
    /// Per-class FIFO lanes and fairness scheduler holding runnable and waiting transfers.
    ready: TransferQueues<QueuedTransfer>,
    /// Transfer currently popped for frame encoding and backend admission.
    active: Option<RunnableTransfer<QueuedTransfer>>,
    /// Shared session delegation lessee state for encoding outbound frames.
    lessee: SharedDelegationLessee,
    /// Shared clock used when encoding frames with session leases.
    clock: SharedClock,
    /// Unordered set of active frame delivery futures.
    deliveries: FuturesUnordered<DeliveryWaitFuture>,
    /// The transport credit of each class's lane.
    credits: PerClass<ClassCredit>,
    /// Pending credit reservations; one whose slot no longer awaits its generation resolves
    /// into nothing.
    credit_waits: FuturesUnordered<CreditWaitFuture>,
    /// When a delivery to this peer last settled: the stall deadline's reference.
    delivery_progress: DeliveryProgress,
    /// Coalesced measurement recorder for sent and failed logical transfers.
    measurements: MeasurementRecorder,
    /// Stop source signaling shutdown of this worker.
    stop: StopSource,
    /// Next monotonic transfer correlation ID to assign on enqueue.
    next_id: u64,
    /// Whether the command mailbox has been closed by its sender.
    input_closed: bool,
    /// Whether shutdown cleanup has already run for this worker.
    shutdown_complete: bool,
}

impl OutboundWorker {
    /// Create a new outbound worker for `peer` using the given mailbox, stop source, and link state.
    fn new(
        receiver: MailboxReceiver<OutboundCommand>,
        stop: StopSource,
        measurements: MeasurementRecorder,
        peer: Did,
        link: PeerLinkState,
    ) -> Self {
        #[cfg(not(test))]
        let _ = peer;
        #[cfg(test)]
        let next_id = test_trace::worker_transfer_id_base();
        #[cfg(not(test))]
        let next_id = 0;
        Self {
            #[cfg(test)]
            peer,
            receiver,
            ready: TransferQueues::default(),
            active: None,
            lessee: link.lessee,
            clock: link.clock,
            deliveries: FuturesUnordered::new(),
            credits: PerClass::from_fn(|_| ClassCredit::Idle),
            credit_waits: FuturesUnordered::new(),
            delivery_progress: DeliveryProgress::default(),
            measurements,
            stop,
            next_id,
            input_closed: false,
            shutdown_complete: false,
        }
    }

    /// Drive the worker event loop until stopped or the command mailbox closes.
    async fn run(mut self) {
        loop {
            if self.stop.is_stop_requested() {
                self.shutdown();
                return;
            }
            #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
            while test_trace::worker_is_paused(self.peer) && !self.stop.is_stop_requested() {
                tokio::task::yield_now().await;
            }
            if self.stop.is_stop_requested() {
                self.shutdown();
                return;
            }
            self.drain_available();
            if self.stop.is_stop_requested() {
                self.shutdown();
                return;
            }
            if self.input_closed {
                self.shutdown();
                return;
            }
            self.acquire_credits();
            let credited = PerClass::from_fn(|class| self.grants_a_frame(class));
            let transfer = self.ready.pop(|class| credited[class]);
            if let Some(transfer) = transfer {
                self.active = Some(transfer);
                self.admit_active_frame().await;
                continue;
            }
            self.wait_for_input().await;
        }
    }

    /// Collect at most 256 submissions and one coalesced cancellation scan.
    /// All control submissions in that batch are visible before selection;
    /// submissions racing the empty read may enter the next iteration. At most
    /// `4 · OUTBOUND_LANE_WINDOW` in-flight transfers can have completed deliveries, with no
    /// new waits added here.
    fn drain_available(&mut self) {
        let commands = self.receiver.drain_available();
        self.handle_commands(commands);
        self.input_closed = self.receiver.is_closed();

        while let Some(Some(event)) = self.deliveries.next().now_or_never() {
            self.handle_delivery(event);
        }
    }

    /// Assign a worker-local ID to `scheduled` and push it into its class lane.
    fn enqueue_transfer(&mut self, scheduled: ScheduledTransfer) {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let class = scheduled.transfer.class();
        self.ready.push(class, QueuedTransfer { id, scheduled });
    }

    /// Apply a finite batch (or one idle input), releasing cancelled ownership
    /// before publishing results. Scans never consume ingress; a stopped submit
    /// is rejected here even when its cancellation notification arrived first.
    fn handle_commands(&mut self, commands: impl IntoIterator<Item = OutboundCommand>) {
        // Defer publication until every collected command relinquishes ownership.
        let mut results = Vec::new();
        for command in commands {
            match command {
                OutboundCommand::Submit(transfer) if transfer.transfer.is_stopped() => {
                    results.extend(Self::cancel_scheduled_transfer(*transfer));
                }
                OutboundCommand::Submit(transfer) => self.enqueue_transfer(*transfer),
                OutboundCommand::CancelStopped => {
                    // Waiting heads stay owned by delivery; queued successors can stop.
                    results.extend(
                        self.ready
                            .remove_ready_where(|queued| queued.scheduled.transfer.is_stopped())
                            .into_iter()
                            .filter_map(|queued| Self::cancel_scheduled_transfer(queued.scheduled)),
                    );
                }
            }
        }
        if self.stop.is_stop_requested() {
            self.shutdown_with_results(results);
        } else {
            Self::publish_released_results(results);
        }
    }

    /// Finish `transfer` in its lane, release its capacity permit, and publish `result`.
    fn terminate_transfer(
        &mut self,
        transfer: RunnableTransfer<QueuedTransfer>,
        result: Result<SendCompletionOutcome>,
        fairness: TerminationFairness,
    ) {
        let queued = match fairness {
            TerminationFairness::AlreadyAdvanced => self.ready.finish_transfer(transfer),
            TerminationFairness::AdvanceFailedAttempt => self.ready.fail_attempt(transfer),
        };
        let final_result = Self::finalize_scheduled_transfer(queued.scheduled, result);
        if let Some(final_result) = final_result {
            final_result.publish();
        }
    }

    /// The terminal transition of a scheduled transfer: take its final result, then release
    /// its capacity before the result is published. A transfer that admitted a frame to the
    /// link releases as progress of the peer's link (`release_after_progress`).
    fn finalize_scheduled_transfer(
        mut scheduled: ScheduledTransfer,
        result: Result<SendCompletionOutcome>,
    ) -> Option<FinalTransferResult> {
        let reached_link = !scheduled.transfer.is_before_first_frame();
        let final_result = scheduled.transfer.take_final(result);
        if let (Some(permit), true) = (scheduled.capacity_permit.take(), reached_link) {
            permit.release_after_progress();
        }
        drop(scheduled);
        final_result
    }

    /// Finalize `scheduled` with a cancelled outcome, releasing its permit first.
    fn cancel_scheduled_transfer(scheduled: ScheduledTransfer) -> Option<FinalTransferResult> {
        Self::finalize_scheduled_transfer(scheduled, Ok(SendCompletionOutcome::Cancelled))
    }

    /// Cancel every transfer in `batch`, releasing all permits before returning results.
    fn cancel_batch(batch: ShutdownBatch<ScheduledTransfer>) -> Vec<FinalTransferResult> {
        batch.finalize(Self::cancel_scheduled_transfer)
    }

    /// Publish a batch only after every source transfer has released its capacity permit.
    fn publish_released_results(final_results: Vec<FinalTransferResult>) {
        for final_result in final_results {
            final_result.publish();
        }
    }

    /// Terminate `transfer` with `error` and record a peer send failure measurement if applicable.
    fn fail_transfer(
        &mut self,
        transfer: RunnableTransfer<QueuedTransfer>,
        error: Error,
        fairness: TerminationFairness,
    ) {
        let record_failure = error.records_peer_send_failure();
        self.terminate_transfer(transfer, Err(error), fairness);
        if record_failure {
            self.measurements.record(OutboundMeasurement::FailedToSend);
        }
    }

    /// Process a completed frame delivery event, resuming or terminating its waiting transfer.
    fn handle_delivery(&mut self, event: DeliveryEvent) {
        let Some(mut transfer) = self.ready.take_waiting(event.class, event.id) else {
            debug_assert!(false, "delivery must identify a waiting in-flight transfer");
            return;
        };
        match event.result {
            ChunkSendProgress::Ready(Ok(())) => {
                transfer.item_mut().scheduled.transfer.on_frame_delivered();
                self.ready.make_runnable(transfer);
            }
            ChunkSendProgress::Ready(Err(error)) => {
                self.fail_transfer(transfer, error, TerminationFairness::AlreadyAdvanced);
            }
            ChunkSendProgress::Cancelled(reason) => {
                let record_failure = reason.records_peer_failure();
                self.terminate_transfer(
                    transfer,
                    Ok(SendCompletionOutcome::Cancelled),
                    TerminationFairness::AlreadyAdvanced,
                );
                if record_failure {
                    self.measurements.record(OutboundMeasurement::FailedToSend);
                }
            }
        }
    }

    /// Drain all queued and waiting transfers from the scheduler lanes.
    fn drain_ready_transfers(&mut self) -> Vec<ScheduledTransfer> {
        self.ready
            .drain_transfers()
            .into_iter()
            .map(|queued| queued.scheduled)
            .collect()
    }

    /// Take the currently active transfer, if any, for shutdown cleanup.
    fn drain_active_transfers(&mut self) -> Vec<ScheduledTransfer> {
        self.active
            .take()
            .into_iter()
            .map(|transfer| transfer.into_parts().1.scheduled)
            .collect()
    }

    /// Shut down the worker and cancel all owned transfers with no pre-collected results.
    fn shutdown(&mut self) {
        self.shutdown_with_results(Vec::new());
    }

    /// Idempotently close ingress, cancel all active/ready/buffered transfers, and publish results.
    fn shutdown_with_results(&mut self, mut final_results: Vec<FinalTransferResult>) {
        if self.shutdown_complete {
            return;
        }
        self.shutdown_complete = true;
        self.stop.request_stop();
        self.receiver.close();
        let batch = ShutdownBatch::new(
            self.drain_active_transfers(),
            self.drain_ready_transfers(),
            self.drain_buffered_transfers(),
        );
        final_results.extend(Self::cancel_batch(batch));
        Self::publish_released_results(final_results);
    }

    /// Drain any remaining submission commands still buffered in the closed mailbox.
    fn drain_buffered_transfers(&mut self) -> Vec<ScheduledTransfer> {
        let buffered = self
            .receiver
            .drain_available()
            .into_iter()
            .filter_map(|command| match command {
                OutboundCommand::Submit(transfer) => Some(*transfer),
                OutboundCommand::CancelStopped => None,
            })
            .collect();
        self.input_closed = self.receiver.is_closed();
        buffered
    }

    /// Produce and encode the next frame for the active transfer, or determine its terminal step.
    fn prepare_active_frame(&mut self) -> Option<ActiveFrameStep> {
        let runnable = self.active.as_mut()?;
        let class = runnable.class();
        let transfer = &mut runnable.item_mut().scheduled.transfer;
        if transfer.is_stopped() {
            return Some(ActiveFrameStep::Stopped);
        }
        let before_first_frame = transfer.is_before_first_frame();
        let next = transfer.next_frame();
        let generation = transfer.admitted.attempt().generation();
        let link_keys = transfer
            .admitted
            .link_keys()
            .map(|keys| (transfer.admitted.network_id(), keys.as_ref()));
        let lessee = &self.lessee;
        let now_ms = self.clock.now_ms();
        let encoded = match next {
            Some((OutboundFrame::Payload(payload), context)) => lessee
                .encode_on_link(generation, payload.as_ref(), now_ms, link_keys)
                .map(|bytes| Some((bytes, context))),
            Some((OutboundFrame::Fragment(chunk), context)) => {
                #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
                test_trace::record_emitted_fragment(self.peer, &chunk);
                chunk
                    .to_wire()
                    .map(|bytes| Some((bytes, context)))
                    .map_err(Error::from)
            }
            Some((OutboundFrame::Control(control), context)) => {
                control.to_wire().map(|bytes| Some((bytes, context)))
            }
            None => Ok(None),
        };
        Some(match encoded {
            Ok(Some((bytes, context))) => ActiveFrameStep::Send {
                class,
                before_first_frame,
                bytes,
                context,
            },
            Ok(None) => ActiveFrameStep::Complete,
            Err(error) => ActiveFrameStep::Failed(error),
        })
    }

    /// Drive one frame admission step for the currently active transfer.
    async fn admit_active_frame(&mut self) {
        let Some(step) = self.prepare_active_frame() else {
            tracing::error!("outbound worker has no active transfer to admit");
            return;
        };
        match step {
            ActiveFrameStep::Stopped => {
                if let Some(runnable) = self.active.take() {
                    self.terminate_transfer(
                        runnable,
                        Ok(SendCompletionOutcome::Cancelled),
                        TerminationFairness::AdvanceFailedAttempt,
                    );
                }
            }
            ActiveFrameStep::Complete => {
                if let Some(runnable) = self.active.take() {
                    let transfer = &runnable.item().scheduled.transfer;
                    let useful_bytes = transfer.useful_bytes();
                    let records_sent = transfer.records_sent_measurement();
                    self.terminate_transfer(
                        runnable,
                        Ok(SendCompletionOutcome::Succeeded),
                        TerminationFairness::AlreadyAdvanced,
                    );
                    if records_sent {
                        self.measurements
                            .record(OutboundMeasurement::Sent { useful_bytes });
                    }
                }
            }
            ActiveFrameStep::Failed(error) => {
                if let Some(runnable) = self.active.take() {
                    self.fail_transfer(runnable, error, TerminationFairness::AdvanceFailedAttempt);
                }
            }
            ActiveFrameStep::Send {
                class,
                before_first_frame,
                bytes,
                context,
            } => {
                let credit = self.take_credit(class);
                let Some(runnable) = self.active.as_ref() else {
                    tracing::error!("outbound worker lost its active transfer before send");
                    return;
                };
                let transfer = &runnable.item().scheduled.transfer;
                #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
                let _active_trace = test_trace::ActiveTransferGuard::enter(self.peer);
                let admission = send_data_with_timeout(
                    &transfer.admitted,
                    bytes,
                    credit,
                    &transfer.permit,
                    &transfer.stop,
                    transfer.detached_admission.as_ref(),
                    FrameTarget {
                        did: transfer.did,
                        lane: class.channel_lane(),
                        context,
                    },
                )
                .await;
                if self.stop.is_stop_requested() {
                    let final_results =
                        self.finalize_stopped_active_admission(before_first_frame, admission);
                    self.shutdown_with_results(final_results);
                    return;
                }
                self.finish_active_admission(class, before_first_frame, admission);
            }
        }
    }

    /// Handle the backend admission result for the active transfer during normal operation.
    fn finish_active_admission(
        &mut self,
        class: TransferClass,
        before_first_frame: bool,
        admission: ChunkSendProgress<Result<DeliveryFuture>>,
    ) {
        let Some(mut runnable) = self.active.take() else {
            tracing::error!("outbound worker lost its active transfer after send");
            return;
        };

        match admission {
            ChunkSendProgress::Ready(Ok(delivery)) => {
                if let Some(final_result) = runnable
                    .item_mut()
                    .scheduled
                    .transfer
                    .take_frame_admission_result()
                {
                    final_result.publish();
                }
                self.ready.record_frame_admitted(class);
                #[cfg(test)]
                test_trace::record(self.peer, class, runnable.item().id);
                let id = runnable.item().id;
                let transfer = &runnable.item().scheduled.transfer;
                let remainder = transfer.remainder();
                let delivery_wait =
                    Self::delivery_wait(id, class, delivery, transfer, &self.delivery_progress);
                self.ready.wait_for_delivery(id, remainder, runnable);
                self.deliveries.push(delivery_wait);
            }
            ChunkSendProgress::Ready(Err(error)) => {
                self.fail_transfer(runnable, error, TerminationFairness::AdvanceFailedAttempt);
            }
            ChunkSendProgress::Cancelled(reason) => {
                let record_failure = reason.records_peer_failure();
                let result = resolve_cancelled_transfer(before_first_frame, reason);
                self.terminate_transfer(
                    runnable,
                    result,
                    TerminationFairness::AdvanceFailedAttempt,
                );
                if record_failure {
                    self.measurements.record(OutboundMeasurement::FailedToSend);
                }
            }
        }
    }

    /// Finalize an active transfer whose admission completed after worker stop was requested.
    fn finalize_stopped_active_admission(
        &mut self,
        before_first_frame: bool,
        admission: ChunkSendProgress<Result<DeliveryFuture>>,
    ) -> Vec<FinalTransferResult> {
        let Some(runnable) = self.active.take() else {
            tracing::error!("outbound worker lost its stopped active transfer");
            return Vec::new();
        };
        let mut scheduled = runnable.into_parts().1.scheduled;
        let mut final_results = Vec::new();
        let result = match admission {
            ChunkSendProgress::Ready(Ok(delivery)) => {
                drop(delivery);
                final_results.extend(scheduled.transfer.take_frame_admission_result());
                Ok(SendCompletionOutcome::Cancelled)
            }
            ChunkSendProgress::Ready(Err(error)) => {
                if error.records_peer_send_failure() {
                    self.measurements.record(OutboundMeasurement::FailedToSend);
                }
                Err(error)
            }
            ChunkSendProgress::Cancelled(reason) => {
                if reason.records_peer_failure() {
                    self.measurements.record(OutboundMeasurement::FailedToSend);
                }
                resolve_cancelled_transfer(before_first_frame, reason)
            }
        };
        final_results.extend(Self::finalize_scheduled_transfer(scheduled, result));
        final_results
    }

    /// Construct a boxed future awaiting `delivery` and tagging its outcome with `id` and `class`.
    fn delivery_wait(
        id: u64,
        class: TransferClass,
        delivery: DeliveryFuture,
        transfer: &OutboundTransfer,
        progress: &DeliveryProgress,
    ) -> DeliveryWaitFuture {
        let admitted = transfer.admitted.clone();
        let permit = transfer.permit.clone();
        let stop = transfer.stop.clone();
        let did = transfer.did;
        let progress = progress.clone();
        Box::pin(async move {
            let result = await_delivery_or_cancel(
                delivery,
                &admitted,
                &permit,
                &stop,
                did,
                "frame_delivery",
                &progress,
            )
            .await;
            DeliveryEvent { id, class, result }
        })
    }
}

impl Drop for OutboundWorker {
    fn drop(&mut self) {
        // Task panic and runtime cancellation both pass through this state:
        // close ingress, drain permit-bearing commands, and publish completion
        // only after their capacity guards have been released.
        self.shutdown();
    }
}

#[cfg(all(test, any(feature = "dummy", target_family = "wasm")))]
mod test_cancellation;
#[cfg(test)]
mod test_outbound;
