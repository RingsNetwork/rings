use std::future::Future;
use std::time::Duration;

use futures::future::FusedFuture;
use futures::future::FutureExt;
use futures::pin_mut;
use futures::select;
use rings_transport::core::drop_guard::ArmedDropGuard;

use super::delivery::terminate_accepted_connection;
use super::delivery::ChunkSendPermit;
use super::delivery::SendCompletionOutcome;
use super::egress::QueueAdmission;
use super::outbound::ChunkFrames;
use super::outbound::ChunkedFrameSource;
use super::outbound::DetachedAdmission;
use super::outbound::DetachedAdmissionCancel;
use super::outbound::OutboundCompletion;
use super::outbound::OutboundMessageKind;
use super::outbound::OutboundPeerHandle;
use super::outbound::OutboundTransfer;
use super::outbound::OutboundTransferRoute;
use super::outbound::SenderBound;
use super::outbound::TransferCapacityPermit;
use super::outbound::TransferDemand;
use super::timeouts::OUTBOUND_PAYLOAD_CLEANUP_GRACE;
use super::timeouts::TRACKED_PAYLOAD_COMPLETION_BOUND;
use super::AdmittedConnection;
use super::SwarmTransport;
use super::CHANNEL_SEND_ACCEPT_BUDGET;
use super::TRANSPORT_TIMEOUT_PROFILE;
use crate::chunk::Chunk;
use crate::chunk::Framing;
use crate::chunk::WireReserves;
use crate::consts::TRANSPORT_MAX_SIZE;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::lifecycle::StopSource;
use crate::lifecycle::StopToken;
use crate::message::Message;
use crate::message::MessageCategory;
use crate::message::MessagePayload;
use crate::swarm::observer::LookupCorrelation;
use crate::swarm::observer::LookupKind;
use crate::utils::sleep;

mod app_originate;
mod first_frame;
mod submission;
mod watcher;

pub(crate) use app_originate::AppOriginator;
use first_frame::first_frame_deadline;
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(crate) use first_frame::hold_first_frame_deadlines_for_test;
use submission::EnqueuedDetached;
use submission::SubmittedTransfer;
use submission::TransferReceipt;
pub(crate) use watcher::AdmissionWatcher;

/// Default timeout budget for a tracked outbound payload send.
const TRACKED_PAYLOAD_TIMEOUT: Duration = TRANSPORT_TIMEOUT_PROFILE.tracked_payload;

/// Diagnostic fields recorded when rejecting an outbound payload exceeding the transport size limit.
struct OversizedPayloadLog {
    /// Local node DID attempting the send.
    local: Did,
    /// Immediate next-hop peer DID.
    next_hop: Did,
    /// Logical transaction destination DID.
    destination: Did,
    /// Relay target destination DID.
    relay_destination: Did,
    /// Transaction identifier of the oversized payload.
    tx_id: uuid::Uuid,
    /// Human-readable kind of the outbound message.
    message_kind: &'static str,
    /// Serialized wire size in bytes of the rejected payload.
    bytes: usize,
    /// Maximum wire size in bytes permitted by the transport.
    max_bytes: usize,
}

/// Structured metadata logged and observed for an outbound payload send.
struct OutboundSendLog {
    /// Account DID that originated the logical message.
    origin: Did,
    /// Immediate next-hop peer DID.
    next_hop: Did,
    /// Logical transaction destination DID.
    destination: Did,
    /// Relay target destination DID.
    relay_destination: Did,
    /// Transaction identifier of the outbound payload.
    tx_id: uuid::Uuid,
    /// Human-readable kind of the outbound message.
    message_kind: &'static str,
    /// Finite scheduling class used for bounded aggregation.
    category: MessageCategory,
    /// Whether this locally originated send begins a successor lookup round.
    starts_successor_lookup: bool,
    /// Whether this transfer represents a logical protocol message observed by `SwarmObserver`.
    observes_message: bool,
    /// Completion policy (detached or tracked) governing this send.
    completion: OutboundCompletion,
}

/// Validated metadata extracted from an outbound payload before capacity reservation and framing.
struct OutboundPreparation {
    /// Classified outbound message kind.
    message_kind: OutboundMessageKind,
    /// Total serialized wire length in bytes.
    wire_bytes: usize,
    /// Payload body length in bytes credited to useful throughput measurements.
    useful_bytes: u64,
    /// Whether a missing connection should be recorded as a peer measurement failure.
    records_missing_connection_failure: bool,
    /// Transaction identifier of the outbound payload.
    tx_id: uuid::Uuid,
    /// Account DID that originated the logical message.
    origin: Did,
    /// Logical transaction destination DID.
    destination: Did,
    /// Relay target destination DID.
    relay_destination: Did,
    /// Immediate next-hop peer DID.
    next_hop: Did,
}

impl OutboundPreparation {
    /// What the send of this preparation is logged and observed against, at the node `local`.
    fn send_log(&self, local: Did, completion: OutboundCompletion) -> OutboundSendLog {
        OutboundSendLog {
            origin: self.origin,
            next_hop: self.next_hop,
            destination: self.destination,
            relay_destination: self.relay_destination,
            tx_id: self.tx_id,
            message_kind: self.message_kind.as_str(),
            category: self.message_kind.class(),
            starts_successor_lookup: matches!(
                self.message_kind,
                OutboundMessageKind::FindSuccessorSend
            ) && self.origin == local,
            observes_message: true,
            completion,
        }
    }
}

/// Fully prepared outbound transfer ready to submit to a peer's outbound worker.
struct PreparedOutboundTransfer {
    /// Admitted connection generation that will carry the transfer.
    admitted: AdmittedConnection,
    /// Handle to the target peer's outbound scheduler worker.
    handle: OutboundPeerHandle,
    /// Framed transfer unit to enqueue on the worker.
    transfer: OutboundTransfer,
    /// Reserved outbound capacity permit held for the lifetime of the transfer.
    capacity_permit: TransferCapacityPermit,
    /// Oneshot channel delivering the transfer's completion outcome.
    receiver: futures::channel::oneshot::Receiver<Result<SendCompletionOutcome>>,
    /// Structured logging and observer metadata for this send.
    log: OutboundSendLog,
}

/// Result of framing a payload into an [`OutboundTransfer`] and its completion receiver.
struct FramedOutboundTransfer {
    /// Framed whole or chunked outbound transfer.
    transfer: OutboundTransfer,
    /// Oneshot channel delivering the transfer's completion outcome.
    receiver: futures::channel::oneshot::Receiver<Result<SendCompletionOutcome>>,
}

/// Per-transfer parameters passed when framing a payload into an [`OutboundTransfer`].
struct OutboundTransferProperties {
    /// Useful payload bytes credited on completion.
    useful_bytes: u64,
    /// Completion policy (detached or tracked) governing this transfer.
    completion: OutboundCompletion,
    /// Caller stop token observed by every frame phase.
    stop: StopToken,
    /// Optional detached-admission coordination handle for detached sends.
    detached_admission: Option<DetachedAdmission>,
}

/// Drop guard that triggers a transfer stop if the caller is cancelled before completion.
struct StopOnDrop {
    /// Armed drop guard executing [`stop_outbound_transfer`] unless disarmed.
    cleanup: ArmedDropGuard<StopCleanup, fn(StopCleanup)>,
}

/// Resources held by [`StopOnDrop`] to signal cancellation to the outbound worker.
struct StopCleanup {
    /// Stop source whose token is observed by the in-flight transfer.
    source: StopSource,
    /// Peer outbound worker handle notified to evict stopped queued transfers.
    handle: Option<OutboundPeerHandle>,
}

impl StopCleanup {
    /// Signal the stop source and wake the peer worker to cancel stopped entries.
    fn request_stop(&self) {
        self.source.request_stop();
        if let Some(handle) = &self.handle {
            handle.cancel_stopped();
        }
    }
}

/// Drop callback invoked by [`StopOnDrop`] to stop an abandoned outbound transfer.
fn stop_outbound_transfer(cleanup: StopCleanup) {
    cleanup.request_stop();
}

/// Await `future` up to `cleanup_grace`, returning `None` if the grace period expires first.
async fn await_bounded_cleanup<F, T>(future: F, cleanup_grace: Duration) -> Option<T>
where F: Future<Output = T> {
    let future = future.fuse();
    let timeout = sleep(cleanup_grace).fuse();
    pin_mut!(future, timeout);
    select! {
        result = future => Some(result),
        _ = timeout => None,
    }
}

impl StopOnDrop {
    /// Create an armed [`StopOnDrop`] guard paired with its [`StopToken`].
    fn new() -> (Self, StopToken) {
        let source = StopSource::new();
        let token = source.token();
        (
            Self {
                cleanup: ArmedDropGuard::new(
                    StopCleanup {
                        source,
                        handle: None,
                    },
                    stop_outbound_transfer,
                ),
            },
            token,
        )
    }

    /// Attach the peer's [`OutboundPeerHandle`] so stop requests wake the worker.
    fn bind_handle(&mut self, handle: OutboundPeerHandle) {
        if let Some(cleanup) = self.cleanup.value_mut() {
            cleanup.handle = Some(handle);
        }
    }

    /// Explicitly request stop on the guarded transfer without waiting for drop.
    fn request_stop(&self) {
        if let Some(cleanup) = self.cleanup.value() {
            cleanup.request_stop();
        }
    }

    /// Disarm the guard so dropping it will not trigger a stop.
    fn disarm(&mut self) {
        self.cleanup.disarm();
    }
}

/// Drop guard that cancels a detached send's admission if dropped before first-frame settlement.
struct DetachedAdmissionOnDrop {
    /// Armed drop guard executing [`cancel_detached_admission`] unless disarmed.
    cleanup: ArmedDropGuard<DetachedAdmissionCleanup, fn(DetachedAdmissionCleanup)>,
}

/// Resources held by [`DetachedAdmissionOnDrop`] to cancel a detached admission.
struct DetachedAdmissionCleanup {
    /// Detached admission state machine shared with the outbound worker.
    admission: DetachedAdmission,
    /// Peer outbound worker handle notified when cancellation succeeds.
    handle: OutboundPeerHandle,
}

impl DetachedAdmissionCleanup {
    /// Attempt to cancel the detached admission and wake the worker if cancelled.
    fn cancel(&self) -> DetachedAdmissionCancel {
        let decision = self.admission.cancel();
        if decision == DetachedAdmissionCancel::Cancelled {
            self.handle.cancel_stopped();
        }
        decision
    }
}

/// Drop callback invoked by [`DetachedAdmissionOnDrop`] to cancel an abandoned detached send.
fn cancel_detached_admission(cleanup: DetachedAdmissionCleanup) {
    cleanup.cancel();
}

impl DetachedAdmissionOnDrop {
    /// Create an armed drop guard for a detached send's `admission` and worker `handle`.
    fn new(admission: DetachedAdmission, handle: OutboundPeerHandle) -> Self {
        Self {
            cleanup: ArmedDropGuard::new(
                DetachedAdmissionCleanup { admission, handle },
                cancel_detached_admission,
            ),
        }
    }

    /// Attempt to cancel the detached admission, returning whether the caller must still await it.
    fn cancel(&self) -> DetachedAdmissionCancel {
        self.cleanup.value().map_or(
            DetachedAdmissionCancel::MustAwait,
            DetachedAdmissionCleanup::cancel,
        )
    }

    /// Settle a detached `Cancelled` toward `peer` through the admission's cancellation gate
    /// (lemma (P), #859): it stands only while the admission can still be cancelled, never after
    /// a claim won, whose outcome is the ambiguous `DetachedSendAbandonedAfterClaim`.
    fn settle_cancelled(&self, peer: Did) -> Result<SendCompletionOutcome> {
        self.cleanup
            .value()
            .map_or(Ok(SendCompletionOutcome::Cancelled), |cleanup| {
                cleanup.admission.settle_cancelled(peer)
            })
    }

    /// Disarm the guard so dropping it will not cancel the detached admission.
    fn disarm(&mut self) {
        self.cleanup.disarm();
    }
}

/// Emit an error log entry for a payload rejected due to exceeding `TRANSPORT_MAX_SIZE`.
fn log_oversized_payload(metadata: OversizedPayloadLog) {
    tracing::error!(
        local = %metadata.local,
        next_hop = %metadata.next_hop,
        destination = %metadata.destination,
        relay_destination = %metadata.relay_destination,
        tx_id = %metadata.tx_id,
        message_kind = metadata.message_kind,
        bytes = metadata.bytes,
        max_bytes = metadata.max_bytes,
        "message payload is too large"
    );
}

/// Compute the retained memory reservation in bytes for a payload of `wire_bytes`.
fn outbound_memory_reservation(wire_bytes: usize) -> usize {
    // Preparation owns the payload bytes plus the serialized transport frame.
    // The custom frame shares the payload's Bytes allocation, so weighting by
    // two covers the whole-message peak without another wire-sized body copy.
    crate::fair_admission::retained_wire_bytes(wire_bytes).max(1)
}

/// The capacity demand of a transfer of `kind` whose wire form is `wire_bytes` long.
fn transfer_demand(kind: OutboundMessageKind, wire_bytes: usize) -> TransferDemand {
    TransferDemand::new(kind.class(), outbound_memory_reservation(wire_bytes))
}

/// Translate an outbound scheduler submission error into cancellation if `admitted` was superseded.
fn resolve_scheduler_loss(
    admitted: &AdmittedConnection,
    local_error: Error,
) -> Result<SendCompletionOutcome> {
    match admitted.ensure_current() {
        Ok(()) => Err(local_error),
        Err(Error::ConnectionAttemptSuperseded { .. }) => Ok(SendCompletionOutcome::Cancelled),
        Err(error) => Err(error),
    }
}

impl SwarmTransport {
    /// The capacity demand of `payload`, as `prepare_outbound_transfer` reserves it: what a
    /// rerouted placement refused for capacity waits room for (#859).
    pub(super) fn payload_demand(payload: &MessagePayload) -> Result<TransferDemand> {
        Ok(transfer_demand(
            OutboundMessageKind::from_wire(&payload.transaction.data)?,
            payload.wire_size()?,
        ))
    }

    /// Reserve outbound capacity to `peer` for a transfer demanding `demand`.
    ///
    /// A send under [`QueueAdmission::Immediate`] takes it without waiting and is refused as
    /// local backpressure when it is full (the inbound-locality law of the `egress` module);
    /// one under [`QueueAdmission::Bounded`] takes none while its bound admits it (a probe or a
    /// probe's answer), and takes the shared capacity as an immediate send otherwise. One under
    /// [`QueueAdmission::Waiting`] waits up to [`CHANNEL_SEND_ACCEPT_BUDGET`]; a tracked
    /// one waits as long as its own deadline.
    async fn reserve_outbound_capacity(
        &self,
        peer: Did,
        demand: TransferDemand,
        admission: QueueAdmission,
    ) -> Result<TransferCapacityPermit> {
        if let QueueAdmission::Bounded(bound) = admission {
            if let Some(permit) = self
                .outbound_schedulers
                .reserve_bounded_by_sender(bound, peer)
            {
                return Ok(permit);
            }
        }
        let reserve = match admission {
            QueueAdmission::Immediate | QueueAdmission::Bounded(_) => {
                return self.outbound_schedulers.reserve_now(peer, demand);
            }
            QueueAdmission::Tracked => {
                return self.outbound_schedulers.reserve(peer, demand).await;
            }
            QueueAdmission::Waiting => self.outbound_schedulers.reserve(peer, demand).fuse(),
        };
        let timeout = sleep(CHANNEL_SEND_ACCEPT_BUDGET).fuse();
        pin_mut!(reserve, timeout);
        select! {
            result = reserve => result,
            _ = timeout => Err(Error::OutboundTransferAdmissionTimeout {
                peer,
                timeout_ms: CHANNEL_SEND_ACCEPT_BUDGET.as_millis(),
            }),
        }
    }

    /// Send a maintenance payload and return only after all of its frames stop.
    ///
    /// This is a network-only cancellation boundary. Dropping the send future
    /// requests transfer stop without cancelling storage work, and the deadline
    /// bounds a delivery future that never observes buffered-amount recovery.
    pub(crate) async fn send_payload_tracked(
        &self,
        payload: MessagePayload,
    ) -> Result<SendCompletionOutcome> {
        self.send_payload_tracked_with_timeouts(
            payload,
            TRACKED_PAYLOAD_TIMEOUT,
            OUTBOUND_PAYLOAD_CLEANUP_GRACE,
            TRACKED_PAYLOAD_COMPLETION_BOUND,
        )
        .await
    }

    /// Send `payload` under tracked completion semantics with explicit timeout and cleanup budgets.
    async fn send_payload_tracked_with_timeouts(
        &self,
        payload: MessagePayload,
        tracked_timeout: Duration,
        cleanup_grace: Duration,
        completion_bound: Duration,
    ) -> Result<SendCompletionOutcome> {
        let did = payload.relay.next_hop;
        let (mut stop, stop_token) = StopOnDrop::new();
        let timeout = sleep(tracked_timeout).fuse();
        pin_mut!(timeout);
        let prepared = {
            let prepare = self
                .prepare_outbound_transfer(
                    payload.relay.next_hop,
                    payload,
                    QueueAdmission::Tracked,
                    stop_token,
                    None,
                    None,
                )
                .fuse();
            pin_mut!(prepare);
            select! {
                result = prepare => result?,
                _ = timeout => {
                    self.log_tracked_payload_timeout(did, tracked_timeout, cleanup_grace, completion_bound);
                    return Ok(SendCompletionOutcome::Cancelled);
                }
            }
        };
        let Some(prepared) = prepared else {
            return Ok(SendCompletionOutcome::Cancelled);
        };
        let cleanup_connection = prepared.admitted.clone();
        stop.bind_handle(prepared.handle.clone());
        let send = self.submit_prepared_outbound_transfer(prepared).fuse();
        pin_mut!(send);

        let result = select! {
            result = send => result,
            _ = timeout => {
                stop.request_stop();
                self.log_tracked_payload_timeout(
                    did,
                    tracked_timeout,
                    cleanup_grace,
                    completion_bound,
                );
                match await_bounded_cleanup(send, cleanup_grace).await {
                    Some(result) => result.map(|_| SendCompletionOutcome::Cancelled),
                    None => {
                        terminate_accepted_connection(
                            &cleanup_connection,
                            "tracked_payload_cleanup_timeout",
                        )
                        .await;
                        Err(Error::TrackedPayloadCleanupTimeout {
                            peer: did,
                            timeout_ms: cleanup_grace.as_millis(),
                        })
                    }
                }
            }
        };
        stop.disarm();
        result
    }

    /// Log a warning when a tracked payload send exceeds its deadline and enters bounded cleanup.
    fn log_tracked_payload_timeout(
        &self,
        did: Did,
        tracked_timeout: Duration,
        cleanup_grace: Duration,
        completion_bound: Duration,
    ) {
        tracing::warn!(
            target: "rings_core::transport::tracked_send",
            local = %self.dht.did,
            peer = %did,
            timeout_ms = tracked_timeout.as_millis(),
            cleanup_grace_ms = cleanup_grace.as_millis(),
            completion_bound_ms = completion_bound.as_millis(),
            "tracked payload admission deadline elapsed; transfer stop and bounded cleanup were requested"
        );
    }

    /// Test builds: a tracked send whose deadline is the delivery bound, the least deadline the
    /// production profile allows (`tracked_payload ≥ delivery`), followed by the cleanup grace.
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) async fn send_payload_tracked_with_delivery_bound_deadline_for_test(
        &self,
        payload: MessagePayload,
    ) -> Result<SendCompletionOutcome> {
        let tracked_timeout = TRANSPORT_TIMEOUT_PROFILE.delivery;
        let completion_bound = tracked_timeout.saturating_add(OUTBOUND_PAYLOAD_CLEANUP_GRACE);
        self.send_payload_tracked_with_timeouts(
            payload,
            tracked_timeout,
            OUTBOUND_PAYLOAD_CLEANUP_GRACE,
            completion_bound,
        )
        .await
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) async fn send_payload_tracked_with_shutdown_deadline_for_test(
        &self,
        payload: MessagePayload,
    ) -> Result<SendCompletionOutcome> {
        let tracked_timeout = Duration::from_secs(5);
        self.send_payload_tracked_with_timeouts(
            payload,
            tracked_timeout,
            OUTBOUND_PAYLOAD_CLEANUP_GRACE,
            tracked_timeout.saturating_add(OUTBOUND_PAYLOAD_CLEANUP_GRACE),
        )
        .await
    }

    /// The admitted connection a send to `did` is framed for.
    ///
    /// A send under [`QueueAdmission::Waiting`] waits, bounded, for its data channels to open;
    /// every other takes the connection only if it can make progress now.
    async fn connection_for_send(
        &self,
        did: Did,
        admission: QueueAdmission,
        records_missing_connection_failure: bool,
    ) -> Result<AdmittedConnection> {
        let connection = match admission {
            QueueAdmission::Waiting => self.get_and_check_send_connection(did).await,
            QueueAdmission::Immediate | QueueAdmission::Bounded(_) | QueueAdmission::Tracked => {
                self.admitted_send_connection(did)?
            }
        };
        let Some(connection) = connection else {
            return Err(self
                .missing_connection(did, records_missing_connection_failure)
                .await);
        };
        if admission != QueueAdmission::Waiting {
            connection
                .connection()
                .readiness()
                .ensure_can_make_progress()?;
        }
        // A probe judges one generation: it never rides a successor's connection, whose clock
        // would not know its answer.
        if let QueueAdmission::Bounded(SenderBound::Probe { generation }) = admission {
            if connection.attempt().generation != generation {
                return Err(Error::ConnectionAttemptSuperseded {
                    peer: did,
                    generation,
                });
            }
        }
        Ok(connection)
    }

    /// The refusal of a send to `did`, which has no admitted connection, recorded against `did`
    /// as a failed send when `records` says the message kind counts one.
    async fn missing_connection(&self, did: Did, records: bool) -> Error {
        if records {
            self.record_peer_message_send_failed(
                did,
                crate::measure::Authentication::LocallyAddressed,
            )
            .await;
        }
        Error::SwarmMissDidInTable(did)
    }

    /// Queue `payload` to its next hop under the waiting discipline and await its first frame's
    /// admission until `deadline` (of `timeout_budget`).
    async fn do_send_payload_detached_until(
        &self,
        payload: MessagePayload,
        timeout_budget: Duration,
        deadline: impl Future<Output = ()>,
    ) -> Result<SendCompletionOutcome> {
        let did = payload.relay.next_hop;
        let deadline = deadline.fuse();
        pin_mut!(deadline);
        match self
            .enqueue_detached(
                did,
                payload,
                QueueAdmission::Waiting,
                timeout_budget,
                &mut deadline,
                None,
            )
            .await?
        {
            Some(enqueued) => enqueued.await_admission(deadline).await,
            None => Ok(SendCompletionOutcome::Cancelled),
        }
    }

    /// Queue `payload` to `did` as a detached transfer under `admission`, preparing it before
    /// `deadline`.
    ///
    /// Post: `Ok(Some(_))` once the transfer is in the peer's outbound queue, its capacity held;
    /// `Ok(None)` when its generation was superseded.
    async fn enqueue_detached(
        &self,
        did: Did,
        payload: MessagePayload,
        queue_admission: QueueAdmission,
        timeout_budget: Duration,
        mut deadline: &mut (impl FusedFuture<Output = ()> + Unpin),
        expected_peer_epoch: Option<(Did, u64)>,
    ) -> Result<Option<EnqueuedDetached>> {
        let admission = DetachedAdmission::new();
        let prepared = {
            let prepare = self
                .prepare_outbound_transfer(
                    did,
                    payload,
                    queue_admission,
                    admission.stop_token(),
                    Some(admission.clone()),
                    expected_peer_epoch,
                )
                .fuse();
            pin_mut!(prepare);
            select! {
                result = prepare => result?,
                _ = deadline => {
                    admission.cancel();
                    return Err(Error::OutboundFirstFrameAdmissionTimeout {
                        peer: did,
                        timeout_ms: timeout_budget.as_millis(),
                    });
                },
            }
        };
        let Some(prepared) = prepared else {
            return Ok(None);
        };
        let cancel_on_drop = DetachedAdmissionOnDrop::new(admission, prepared.handle.clone());
        Ok(Some(EnqueuedDetached {
            peer: did,
            timeout_budget,
            submitted: self.submit_prepared(prepared),
            cancel_on_drop,
        }))
    }

    /// The protocol discipline (the protocol and probe-answer egresses, and probes): queue
    /// `payload` to `did` under `admission` ([`QueueAdmission::Immediate`], or
    /// [`QueueAdmission::Bounded`] for a probe or its answer) and return; its first frame's
    /// admission is awaited apart from the sender, bounded by `deadline`, or else by the
    /// first-frame deadline (`first_frame::first_frame_deadline`).
    ///
    /// Law: nothing before the queue waits on `did` (its readiness and this end's capacity are
    /// taken now), and nothing after it holds the sender, so a handler never holds the inbound
    /// event and lane that carried it while the next peer withholds credit (the
    /// inbound-locality law of the `egress` module). The caller sees only failures before the
    /// queue (no route, no ready connection, no capacity); a transfer the deadline cancels is
    /// dropped as local backpressure, and the origin's own retry or tracked send covers it.
    pub(super) async fn send_payload_enqueued(
        &self,
        did: Did,
        payload: MessagePayload,
        admission: QueueAdmission,
        deadline: Option<Duration>,
        cooldown_token: Option<std::sync::Arc<crate::dht::SendAdmissionToken>>,
    ) -> Result<()> {
        let tx_id = payload.transaction.tx_id;
        let timeout_budget = deadline.unwrap_or_else(first_frame_deadline);
        let mut deadline = Box::pin(sleep(timeout_budget).fuse());
        let expected = cooldown_token
            .as_ref()
            .and_then(|t| t.expected_peer_epoch());
        let Some(enqueued) = self
            .enqueue_detached(
                did,
                payload,
                admission,
                timeout_budget,
                &mut deadline,
                expected,
            )
            .await?
        else {
            let tok = cooldown_token.as_deref();
            drop(self.dht.on_detached_send_cancelled(did, tx_id, tok));
            return Ok(());
        };
        let (local, dht) = (self.dht.did, self.dht.clone());
        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
        rings_transport::hot_path::record(rings_transport::hot_path::HotPath::ProtocolSend, 0);
        // The node's watcher watches the admission; an abandoned watch would leave the transfer
        // waiting for credit with no deadline, so it runs inline when no runtime can take it.
        self.admission_watcher
            .watch(Box::pin(async move {
                let token = cooldown_token.as_deref();
                match enqueued.await_admission(deadline).await {
                    Ok(SendCompletionOutcome::Succeeded) => drop(dht.on_detached_send_admitted(token)),
                    Ok(SendCompletionOutcome::Cancelled) => drop(dht.on_detached_send_cancelled(did, tx_id, token)),
                    Err(error) => {
                        drop(dht.on_detached_send_cancelled(did, tx_id, token));
                        tracing::warn!(
                            local = %local, peer = %did, error = ?error,
                            "transport backpressure: a queued protocol payload was dropped before its first frame was admitted"
                        );
                    }
                }
            }))
            .await;
        Ok(())
    }

    /// Answer an inbound `LinkControl::Ping(nonce)` on `attempt` with `LinkControl::Pong(nonce)`
    /// under [`SenderBound::Answer`] (#1370).
    pub(crate) async fn send_probe_pong(
        &self,
        attempt: super::PendingConnectionAttempt,
        nonce: u64,
    ) -> Result<()> {
        self.send_liveness_control_enqueued(
            attempt,
            crate::message::LinkControl::Pong(nonce),
            SenderBound::Answer,
            None,
        )
        .await
    }

    /// Queue an unsigned liveness [`crate::message::LinkControl`] (`Ping` / `Pong`) on `attempt`'s
    /// priority control lane under `bound` (`SenderBound::Probe` or `SenderBound::Answer`, #1370)
    /// and watch its first-frame admission apart from the caller.
    pub(crate) async fn send_liveness_control_enqueued(
        &self,
        attempt: super::PendingConnectionAttempt,
        control: crate::message::LinkControl,
        bound: SenderBound,
        deadline: Option<Duration>,
    ) -> Result<()> {
        let did = attempt.peer();
        let queue_admission = QueueAdmission::Bounded(bound);
        let wire_bytes = control.to_wire()?.len();
        let tx_id = control
            .liveness_correlation_id()
            .unwrap_or_else(uuid::Uuid::nil);
        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
        if control.liveness_correlation_id().is_some() {
            crate::simulation::record_outbound_submission(tx_id);
        }
        let timeout_budget = deadline.unwrap_or_else(first_frame_deadline);
        let mut deadline_fut = Box::pin(sleep(timeout_budget).fuse());
        let admission = DetachedAdmission::new();
        let capacity_permit = self
            .reserve_outbound_capacity(
                did,
                TransferDemand::new(MessageCategory::DhtControl, wire_bytes),
                queue_admission,
            )
            .await?;
        let admitted = self
            .connection_for_send(did, queue_admission, false)
            .await?;
        if admitted.attempt() != attempt {
            return Err(Error::ConnectionAttemptSuperseded {
                peer: did,
                generation: attempt.generation(),
            });
        }
        let Some(handle) =
            admitted.with_current_connection(|_| self.outbound_schedulers.handle(did))?
        else {
            return Ok(());
        };
        let handle = handle?;
        admitted.ensure_current()?;
        let kind_label = match control {
            crate::message::LinkControl::Ping(_) => "LinkControl::Ping",
            crate::message::LinkControl::Pong(_) => "LinkControl::Pong",
            crate::message::LinkControl::Known { .. } => "LinkControl::Known",
            crate::message::LinkControl::Unknown(_) => "LinkControl::Unknown",
        };
        let (transfer, receiver) = OutboundTransfer::control(
            OutboundTransferRoute::new(
                MessageCategory::DhtControl,
                did,
                admitted.clone(),
                ChunkSendPermit::Always,
            ),
            control,
            OutboundCompletion::Detached,
            admission.stop_token(),
            Some(admission.clone()),
        );
        let prepared = PreparedOutboundTransfer {
            admitted,
            handle: handle.clone(),
            transfer,
            capacity_permit,
            receiver,
            log: OutboundSendLog {
                origin: self.dht.did,
                next_hop: did,
                destination: did,
                relay_destination: did,
                tx_id,
                message_kind: kind_label,
                category: MessageCategory::DhtControl,
                starts_successor_lookup: false,
                observes_message: false,
                completion: OutboundCompletion::Detached,
            },
        };
        let enqueued = EnqueuedDetached {
            peer: did,
            timeout_budget,
            submitted: self.submit_prepared(prepared),
            cancel_on_drop: DetachedAdmissionOnDrop::new(admission, handle),
        };
        let local = self.dht.did;
        self.admission_watcher
            .watch(Box::pin(async move {
                if let Err(error) = enqueued.await_admission(&mut deadline_fut).await {
                    tracing::debug!(
                        local = %local,
                        peer = %did,
                        error = ?error,
                        "liveness control frame dropped before admission"
                    );
                }
            }))
            .await;
        Ok(())
    }

    /// Validate, reserve capacity, acquire the peer connection, and frame an outbound transfer.
    async fn prepare_outbound_transfer(
        &self,
        did: Did,
        payload: MessagePayload,
        queue_admission: QueueAdmission,
        stop: StopToken,
        detached_admission: Option<DetachedAdmission>,
        expected_peer_epoch: Option<(Did, u64)>,
    ) -> Result<Option<PreparedOutboundTransfer>> {
        let completion = queue_admission.completion();
        let preparation = self
            .inspect_outbound_preparation(did, &payload, completion)
            .await?;
        let (message_kind, wire_bytes, useful_bytes) = (
            preparation.message_kind,
            preparation.wire_bytes,
            preparation.useful_bytes,
        );
        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
        crate::simulation::record_outbound_submission(preparation.tx_id);
        let demand = transfer_demand(message_kind, wire_bytes);
        let capacity_permit = self
            .reserve_outbound_capacity(did, demand, queue_admission)
            .await?;
        let permit = if message_kind.requires_storage_route() {
            let message = payload.transaction.data::<Message>()?;
            ChunkSendPermit::for_message(self.dht.clone(), did, &message, expected_peer_epoch)?
        } else {
            ChunkSendPermit::for_peer_epoch(self.dht.clone(), expected_peer_epoch)?
        };
        let admitted = self
            .connection_for_send(
                did,
                queue_admission,
                preparation.records_missing_connection_failure,
            )
            .await?;
        if !self.dht.peer_epoch_matches(expected_peer_epoch)? {
            return Ok(None);
        }
        let Some(handle) = admitted
            .with_current_connection(|_| self.outbound_schedulers.handle(did))?
            .transpose()?
        else {
            return Ok(None);
        };
        let max_message_size = admitted.connection().max_message_size();
        let (link_wire_bytes, reserves) = if admitted.link_keys().is_some() {
            (payload.wire_size_on_keyed_link()?, WireReserves::PRODUCTION)
        } else {
            (wire_bytes, WireReserves::UNKEYED)
        };
        let Some(plan) = reserves.plan(link_wire_bytes, max_message_size) else {
            self.record_peer_message_send_failed(
                did,
                crate::measure::Authentication::Authenticated,
            )
            .await;
            return Err(Error::PeerMaxMessageSizeTooSmall(max_message_size));
        };
        admitted.ensure_current()?;
        tracing::debug!(
            local = %self.dht.did, next_hop = %preparation.next_hop, destination = %preparation.destination,
            relay_destination = %preparation.relay_destination, tx_id = %preparation.tx_id,
            message_kind = message_kind.as_str(), bytes = wire_bytes, max_message_size, framing = ?plan,
            "send payload start"
        );
        let route = OutboundTransferRoute::new(message_kind.class(), did, admitted.clone(), permit);
        let props = OutboundTransferProperties {
            useful_bytes,
            completion,
            stop,
            detached_admission,
        };
        let framed = self.frame_outbound_transfer(route, payload, plan, props)?;
        Ok(Some(PreparedOutboundTransfer {
            admitted,
            handle,
            transfer: framed.transfer,
            capacity_permit,
            receiver: framed.receiver,
            log: preparation.send_log(self.dht.did, completion),
        }))
    }

    /// Inspect `payload` size, kind, and connection availability before reserving outbound capacity.
    async fn inspect_outbound_preparation(
        &self,
        did: Did,
        payload: &MessagePayload,
        completion: OutboundCompletion,
    ) -> Result<OutboundPreparation> {
        let message_kind = OutboundMessageKind::from_wire(&payload.transaction.data)?;
        let wire_bytes = payload.wire_size()?;
        let preparation = OutboundPreparation {
            message_kind,
            wire_bytes,
            useful_bytes: u64::try_from(payload.transaction.data.len())
                .map_err(|_| Error::MessageSizeOverflow)?,
            records_missing_connection_failure: completion == OutboundCompletion::Detached
                && message_kind.records_missing_connection_failure(),
            tx_id: payload.transaction.tx_id,
            origin: payload.transaction.origin(),
            destination: payload.transaction.destination,
            relay_destination: payload.relay.destination,
            next_hop: payload.relay.next_hop,
        };
        if wire_bytes > TRANSPORT_MAX_SIZE {
            log_oversized_payload(OversizedPayloadLog {
                local: self.dht.did,
                next_hop: preparation.next_hop,
                destination: preparation.destination,
                relay_destination: preparation.relay_destination,
                tx_id: preparation.tx_id,
                message_kind: message_kind.as_str(),
                bytes: wire_bytes,
                max_bytes: TRANSPORT_MAX_SIZE,
            });
            return Err(Error::MessageTooLarge(wire_bytes));
        }
        if self.admitted_send_connection(did)?.is_none() {
            return Err(self
                .missing_connection(did, preparation.records_missing_connection_failure)
                .await);
        }
        Ok(preparation)
    }

    /// Build the transfer that carries `payload` under `framing`.
    ///
    /// A whole payload travels as one link frame, its delegation slots encoded by the worker. A
    /// chunked payload is cut from its self-contained encoding, because the receiver decodes it
    /// after reassembly, outside the order of the link; the chunk frames that carry it are link
    /// frames like any other.
    fn frame_outbound_transfer(
        &self,
        route: OutboundTransferRoute,
        payload: MessagePayload,
        framing: Framing,
        properties: OutboundTransferProperties,
    ) -> Result<FramedOutboundTransfer> {
        let OutboundTransferProperties {
            useful_bytes,
            completion,
            stop,
            detached_admission,
        } = properties;
        let (transfer, receiver) = match framing {
            Framing::Whole => OutboundTransfer::whole(
                route,
                payload,
                useful_bytes,
                completion,
                stop,
                detached_admission,
            ),
            Framing::Chunked { chunk_size } => {
                let tx_id = payload.transaction.tx_id;
                let inner_wire = match route.admitted().link_keys() {
                    Some(keys) => payload.to_wire_on_keyed_link(self.network_id, keys.as_ref())?,
                    None => payload.to_wire()?,
                };
                let chunks: ChunkFrames = Box::new(Chunk::stream_with_id_at(
                    inner_wire,
                    chunk_size,
                    tx_id,
                    self.now_ms(),
                ));
                OutboundTransfer::chunked(
                    route,
                    ChunkedFrameSource::new(chunks),
                    useful_bytes,
                    completion,
                    stop,
                    detached_admission,
                )
            }
        };
        Ok(FramedOutboundTransfer { transfer, receiver })
    }

    /// Hand `prepared` to its peer's outbound worker: the point at which the transfer is queued,
    /// its capacity already held. Its completion is then [`SubmittedTransfer::complete`].
    fn submit_prepared(&self, prepared: PreparedOutboundTransfer) -> SubmittedTransfer {
        let PreparedOutboundTransfer {
            admitted,
            handle,
            transfer,
            capacity_permit,
            receiver,
            log,
        } = prepared;
        let successor_lookup = log
            .starts_successor_lookup
            .then_some(LookupCorrelation::Transaction(log.tx_id));
        if let Some(correlation) = successor_lookup {
            self.observer()
                .lookup_started(LookupKind::Successor, correlation);
        }
        let receipt = match handle.submit(transfer, capacity_permit) {
            Ok(()) => TransferReceipt::Pending(receiver),
            Err(error) => TransferReceipt::Settled(resolve_scheduler_loss(&admitted, error)),
        };
        SubmittedTransfer {
            local: self.dht.did,
            observer: self.observer.clone(),
            admitted,
            receipt,
            successor_lookup,
            log,
        }
    }

    /// Submit `prepared` to the peer's outbound worker and await its completion outcome.
    async fn submit_prepared_outbound_transfer(
        &self,
        prepared: PreparedOutboundTransfer,
    ) -> Result<SendCompletionOutcome> {
        self.submit_prepared(prepared).complete().await
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) async fn send_payload_detached_until_for_test(
        &self,
        payload: MessagePayload,
        timeout_budget: Duration,
        deadline: impl Future<Output = ()>,
    ) -> Result<SendCompletionOutcome> {
        self.do_send_payload_detached_until(payload, timeout_budget, deadline)
            .await
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) async fn send_payload_detached_observing_scheduler_submit_for_test(
        &self,
        payload: MessagePayload,
        observe_before_scheduler_submit: impl FnOnce(),
    ) -> Result<SendCompletionOutcome> {
        let admission = DetachedAdmission::new();
        let prepared = self
            .prepare_outbound_transfer(
                payload.relay.next_hop,
                payload,
                QueueAdmission::Waiting,
                admission.stop_token(),
                Some(admission),
                None,
            )
            .await?;
        let Some(prepared) = prepared else {
            return Ok(SendCompletionOutcome::Cancelled);
        };
        observe_before_scheduler_submit();
        self.submit_prepared_outbound_transfer(prepared).await
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) async fn send_payload_detached_cancel_before_submit_for_test(
        &self,
        payload: MessagePayload,
    ) -> Result<SendCompletionOutcome> {
        let admission = DetachedAdmission::new();
        let prepared = self
            .prepare_outbound_transfer(
                payload.relay.next_hop,
                payload,
                QueueAdmission::Waiting,
                admission.stop_token(),
                Some(admission.clone()),
                None,
            )
            .await?;
        let Some(prepared) = prepared else {
            return Ok(SendCompletionOutcome::Cancelled);
        };
        let handle = prepared.handle.clone();
        admission.cancel();
        handle.cancel_stopped();
        self.submit_prepared_outbound_transfer(prepared).await
    }

    /// The application discipline (the application egress, `SwarmTransport::application_egress`):
    /// queue `payload` to its next hop under [`QueueAdmission::Waiting`] and return once its
    /// first frame is admitted, bounded by the first-frame deadline
    /// (`first_frame::first_frame_deadline`), so the caller learns whether the payload left.
    pub(super) async fn send_payload_admitted(
        &self,
        payload: MessagePayload,
    ) -> Result<SendCompletionOutcome> {
        self.do_send_payload_detached_until(
            payload,
            first_frame_deadline(),
            sleep(first_frame_deadline()),
        )
        .await
    }
}
