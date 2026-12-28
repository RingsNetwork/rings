//! Outbound transfer ownership and completion model.
//!
//! One transfer owns its payload source, stop authorities, exact connection
//! generation, and completion sender. Detached completion publishes after the
//! first accepted frame; tracked completion publishes only at terminal delivery.
//! Shutdown batches retain all sources until their capacity permits are dropped,
//! then publish collected results.

use futures::channel::oneshot;

use super::AdmittedConnection;
use super::ChunkSendPermit;
use super::DetachedAdmission;
use super::FrameRemainder;
use super::OutboundCompletion;
use super::SendCompletionOutcome;
use super::TransferClass;
use super::TransferStop;
use crate::chunk::Chunk;
use crate::dht::Did;
use crate::error::Result;
use crate::lifecycle::StopToken;
use crate::message::LinkControl;
use crate::message::MessagePayload;

/// Oneshot sender delivering the terminal outcome of an outbound transfer.
type TransferResultSender = oneshot::Sender<Result<SendCompletionOutcome>>;

/// Boxed iterator yielding chunks for a chunked outbound transfer.
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
pub(in crate::swarm::transport) type ChunkFrames = Box<dyn Iterator<Item = Chunk> + Send>;
/// Boxed iterator yielding chunks for a chunked outbound transfer on wasm.
#[cfg(all(feature = "wasm", target_family = "wasm"))]
pub(in crate::swarm::transport) type ChunkFrames = Box<dyn Iterator<Item = Chunk>>;

/// One frame unit produced by an [`OutboundTransfer`] before wire encoding.
pub(super) enum OutboundFrame {
    /// A whole signed message payload encoded against the link's delegation lessee table.
    Payload(Box<MessagePayload>),
    /// An unsigned sub-signature link fragment of an already-signed payload.
    Fragment(Chunk),
    /// An unsigned link-control liveness frame (`Ping` / `Pong`, #1370).
    Control(LinkControl),
}

/// Payload producer backing an [`OutboundTransfer`].
enum FrameSource {
    /// A single-frame payload consumed on the first emission.
    Whole(Option<Box<MessagePayload>>),
    /// A multi-chunk payload streamed one link fragment at a time.
    Chunked(ChunkedFrameSource),
    /// A single unsigned link-control frame (`Ping` / `Pong`).
    Control(Option<LinkControl>),
}

/// Chunked payload source holding the fragment iterator and completion flag.
pub(in crate::swarm::transport) struct ChunkedFrameSource {
    /// Remaining fragments to emit on the link.
    chunks: ChunkFrames,
    /// Whether the chunk marked last of its transfer (`position + 1 = total`) was emitted.
    emitted_last: bool,
}

impl ChunkedFrameSource {
    /// Create a chunked frame source from its fragment iterator.
    pub(in crate::swarm::transport) fn new(chunks: ChunkFrames) -> Self {
        Self {
            chunks,
            emitted_last: false,
        }
    }
}

impl FrameSource {
    /// Whether frames remain after those already emitted. A chunked source answers from the
    /// chunk header, so the answer holds before the iterator is polled past its end.
    fn remainder(&self) -> FrameRemainder {
        let more = match self {
            Self::Whole(frame) => frame.is_some(),
            Self::Chunked(source) => !source.emitted_last,
            Self::Control(frame) => frame.is_some(),
        };
        if more {
            FrameRemainder::More
        } else {
            FrameRemainder::Final
        }
    }

    /// The next frame of this source; whole payloads are encoded for the link just before sending,
    /// while chunked transfers emit sub-signature [`Chunk`] fragments directly.
    fn next_frame(&mut self) -> Option<(OutboundFrame, &'static str)> {
        match self {
            Self::Whole(frame) => frame
                .take()
                .map(|payload| (OutboundFrame::Payload(payload), "whole_message")),
            Self::Chunked(ChunkedFrameSource {
                chunks,
                emitted_last,
            }) => {
                let chunk = chunks.next()?;
                let [position, total] = chunk.chunk;
                *emitted_last = position.saturating_add(1) >= total;
                let context = if position == 0 {
                    "chunked_first"
                } else {
                    "chunked_tail"
                };
                Some((OutboundFrame::Fragment(chunk), context))
            }
            Self::Control(frame) => frame
                .take()
                .map(|control| (OutboundFrame::Control(control), "liveness_control")),
        }
    }
}

/// Owned state of a scheduled outbound transfer to a single peer connection.
pub(in crate::swarm::transport) struct OutboundTransfer {
    /// Scheduling class lane for this transfer.
    class: TransferClass,
    /// Destination peer DID.
    pub(super) did: Did,
    /// Specific admitted connection generation pinned to this transfer.
    pub(super) admitted: AdmittedConnection,
    /// Capacity permit held for the lifetime of this transfer.
    pub(super) permit: ChunkSendPermit,
    /// Source of outbound message frames for this transfer.
    source: FrameSource,
    /// Useful logical payload size in bytes for measurement attribution.
    useful_bytes: u64,
    /// Completion policy and result channel for the caller.
    completion: TransferCompletion,
    /// Whether the first frame of this transfer has been admitted by the backend.
    first_frame_admitted: bool,
    /// Combined caller and scheduler stop authority for this transfer.
    pub(super) stop: TransferStop,
    /// Optional detached first-frame admission coordinator.
    pub(super) detached_admission: Option<DetachedAdmission>,
    /// Optional terminal cooldown lifecycle guard settled only after all chunks succeed or fail.
    terminal_cooldown: Option<crate::dht::DetachedSendWatchGuard>,
}

/// Completion policy and optional result sender for an [`OutboundTransfer`].
struct TransferCompletion {
    /// Whether completion publishes after the first frame or after full delivery.
    policy: OutboundCompletion,
    /// Oneshot sender awaiting the transfer's outcome, taken once published.
    sender: Option<TransferResultSender>,
}

/// Deferred transfer result published only after its capacity permit is dropped.
pub(super) struct FinalTransferResult {
    /// Oneshot sender for the waiting caller.
    sender: TransferResultSender,
    /// Outcome to deliver to the caller.
    result: Result<SendCompletionOutcome>,
}

/// Owns every scheduler source until all capacity permits have been released.
pub(super) struct ShutdownBatch<T> {
    /// Transfers currently active in flight during shutdown.
    active: Vec<T>,
    /// Transfers ready to run in scheduler lanes during shutdown.
    ready: Vec<T>,
    /// Transfers still buffered in the worker mailbox during shutdown.
    buffered: Vec<T>,
}

impl<T> ShutdownBatch<T> {
    /// Bundle active, ready, and buffered transfers collected during shutdown.
    pub(super) fn new(active: Vec<T>, ready: Vec<T>, buffered: Vec<T>) -> Self {
        Self {
            active,
            ready,
            buffered,
        }
    }

    /// Finalize all transfers in the batch, dropping their permits and collecting results.
    pub(super) fn finalize<R>(self, finalize: impl FnMut(T) -> Option<R>) -> Vec<R> {
        self.active
            .into_iter()
            .chain(self.ready)
            .chain(self.buffered)
            .filter_map(finalize)
            .collect()
    }
}

impl FinalTransferResult {
    /// Publish only after the scheduled transfer has dropped its capacity permit.
    pub(super) fn publish(self) {
        let _ = self.sender.send(self.result);
    }
}

impl TransferCompletion {
    /// Take the completion result on first-frame admission if the policy is detached.
    fn take_first_admission(&mut self) -> Option<FinalTransferResult> {
        if self.policy == OutboundCompletion::Detached {
            return self.take_final(Ok(SendCompletionOutcome::Succeeded));
        }
        None
    }

    /// Take the completion sender, if still present, and pair it with `result`.
    fn take_final(&mut self, result: Result<SendCompletionOutcome>) -> Option<FinalTransferResult> {
        self.sender
            .take()
            .map(|sender| FinalTransferResult { sender, result })
    }
}

/// Routing and capacity context required to construct an [`OutboundTransfer`].
pub(in crate::swarm::transport) struct OutboundTransferRoute {
    /// Scheduling class lane for the transfer.
    class: TransferClass,
    /// Destination peer DID.
    did: Did,
    /// Admitted connection pinned to the transfer.
    admitted: AdmittedConnection,
    /// Capacity permit reserved for the transfer.
    permit: ChunkSendPermit,
}

impl OutboundTransferRoute {
    /// Create a route binding class, peer, admitted connection, and capacity permit.
    pub(in crate::swarm::transport) fn new(
        class: TransferClass,
        did: Did,
        admitted: AdmittedConnection,
        permit: ChunkSendPermit,
    ) -> Self {
        Self {
            class,
            did,
            admitted,
            permit,
        }
    }

    /// Borrow the [`AdmittedConnection`] bound to this route.
    pub(in crate::swarm::transport) const fn admitted(&self) -> &AdmittedConnection {
        &self.admitted
    }
}

impl OutboundTransfer {
    /// A transfer of one payload that fits one frame.
    pub(in crate::swarm::transport) fn whole(
        route: OutboundTransferRoute,
        payload: MessagePayload,
        useful_bytes: u64,
        completion: OutboundCompletion,
        stop: StopToken,
        detached_admission: Option<DetachedAdmission>,
    ) -> (Self, oneshot::Receiver<Result<SendCompletionOutcome>>) {
        Self::new(
            route,
            FrameSource::Whole(Some(Box::new(payload))),
            useful_bytes,
            completion,
            stop,
            detached_admission,
        )
    }

    /// A chunked transfer re-signs every chunk envelope, so it keeps its own copy of the
    /// signing authority for the whole transfer.
    pub(in crate::swarm::transport) fn chunked(
        route: OutboundTransferRoute,
        source: ChunkedFrameSource,
        useful_bytes: u64,
        completion: OutboundCompletion,
        stop: StopToken,
        detached_admission: Option<DetachedAdmission>,
    ) -> (Self, oneshot::Receiver<Result<SendCompletionOutcome>>) {
        Self::new(
            route,
            FrameSource::Chunked(source),
            useful_bytes,
            completion,
            stop,
            detached_admission,
        )
    }

    /// An unsigned link-control liveness transfer (`Ping` / `Pong`, #1370).
    pub(in crate::swarm::transport) fn control(
        route: OutboundTransferRoute,
        control: LinkControl,
        completion: OutboundCompletion,
        stop: StopToken,
        detached_admission: Option<DetachedAdmission>,
    ) -> (Self, oneshot::Receiver<Result<SendCompletionOutcome>>) {
        Self::new(
            route,
            FrameSource::Control(Some(control)),
            0,
            completion,
            stop,
            detached_admission,
        )
    }

    /// Construct an outbound transfer and its completion receiver from a route and frame source.
    fn new(
        route: OutboundTransferRoute,
        source: FrameSource,
        useful_bytes: u64,
        completion: OutboundCompletion,
        stop: StopToken,
        detached_admission: Option<DetachedAdmission>,
    ) -> (Self, oneshot::Receiver<Result<SendCompletionOutcome>>) {
        let (sender, receiver) = oneshot::channel();
        let completion = TransferCompletion {
            policy: completion,
            sender: Some(sender),
        };
        (
            Self {
                class: route.class,
                did: route.did,
                admitted: route.admitted,
                permit: route.permit,
                source,
                useful_bytes,
                completion,
                first_frame_admitted: false,
                stop: TransferStop::new(stop),
                detached_admission,
                terminal_cooldown: None,
            },
            receiver,
        )
    }

    /// Return the scheduling class of this transfer.
    pub(super) fn class(&self) -> TransferClass {
        self.class
    }

    /// Useful bytes in the original logical payload, independent of framing.
    pub(super) const fn useful_bytes(&self) -> u64 {
        self.useful_bytes
    }

    /// Whether completion of this transfer records a logical payload send measurement.
    pub(super) const fn records_sent_measurement(&self) -> bool {
        !matches!(self.source, FrameSource::Control(_))
    }

    /// Build the [`FrameTarget`] for admitting the next frame of this transfer.
    pub(super) const fn frame_target(
        &self,
        class: TransferClass,
        enforce_epoch_fence: bool,
        context: &'static str,
    ) -> super::super::delivery::FrameTarget {
        super::super::delivery::FrameTarget::new(
            self.did,
            class.channel_lane(),
            enforce_epoch_fence,
            context,
        )
    }

    /// Produce the next outbound frame and its logging context label, refreshing any provisional
    /// push cooldown stamp when the final frame is admitted so slow multi-frame pushes (>30 s)
    /// stay suppressed while the final frame is in flight to the receiver.
    pub(super) fn next_frame(&mut self) -> Option<(OutboundFrame, &'static str)> {
        let frame = self.source.next_frame()?;
        if self.source.remainder() == FrameRemainder::Final {
            if let Some(guard) = self.terminal_cooldown.as_ref() {
                guard.refresh_final_frame_admitted();
            }
        }
        Some(frame)
    }

    /// Whether frames remain after those this transfer already emitted.
    pub(super) fn remainder(&self) -> FrameRemainder {
        self.source.remainder()
    }

    /// Return whether no frame of this transfer has been admitted yet.
    pub(super) fn is_before_first_frame(&self) -> bool {
        !self.first_frame_admitted
    }

    /// Return whether either caller or scheduler stop has been requested.
    pub(super) fn is_stopped(&self) -> bool {
        self.stop.should_stop()
    }

    /// Attach the peer worker's scheduler stop token to this transfer.
    pub(super) fn bind_scheduler_stop(&mut self, stop: StopToken) {
        self.stop.bind_scheduler(stop);
    }

    /// Record first-frame admission and return a detached completion result if applicable.
    pub(super) fn take_frame_admission_result(&mut self) -> Option<FinalTransferResult> {
        if !self.first_frame_admitted {
            if let Some(admission) = &self.detached_admission {
                if !admission.try_succeed() {
                    admission.enforce_cancelled_stop();
                    return None;
                }
            }
            self.first_frame_admitted = true;
            return self.completion.take_first_admission();
        }
        None
    }

    /// Attach a terminal cooldown guard settled when the entire transfer (all chunks) finishes.
    pub(in crate::swarm::transport) fn set_terminal_cooldown(
        &mut self,
        guard: Option<crate::dht::DetachedSendWatchGuard>,
    ) {
        self.terminal_cooldown = guard;
    }

    /// Settle the terminal cooldown guard as admitted as soon as the final frame is delivered,
    /// without waiting for another credit-gated scheduling turn to reach [`Self::take_final`].
    pub(super) fn on_frame_delivered(&mut self) {
        if self.source.remainder() == FrameRemainder::Final {
            if let Some(mut guard) = self.terminal_cooldown.take() {
                guard.finish_admitted();
            }
        }
    }

    /// Take the final completion result for this transfer, if not already published.
    pub(super) fn take_final(
        &mut self,
        result: Result<SendCompletionOutcome>,
    ) -> Option<FinalTransferResult> {
        if let Some(mut guard) = self.terminal_cooldown.take() {
            match &result {
                Ok(SendCompletionOutcome::Succeeded) => guard.finish_admitted(),
                Ok(SendCompletionOutcome::Cancelled) | Err(_) => guard.finish_cancelled(),
            }
        }
        self.completion.take_final(result)
    }
}
