//! A transfer handed to its peer's outbound worker, and what its completion is awaited and
//! reported against, apart from the sender that queued it.

use std::time::Duration;

use futures::future::FusedFuture;
use futures::future::FutureExt;
use futures::pin_mut;
use futures::select;

use super::await_bounded_cleanup;
use super::resolve_scheduler_loss;
use super::DetachedAdmissionOnDrop;
use super::OutboundSendLog;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::swarm::observer::LookupCorrelation;
use crate::swarm::observer::LookupKind;
use crate::swarm::observer::LookupOutcome;
use crate::swarm::observer::MessageActivity;
use crate::swarm::observer::MessageObservation;
use crate::swarm::observer::ObservationOutcome;
use crate::swarm::observer::SharedSwarmObserver;
use crate::swarm::transport::delivery::terminate_accepted_connection;
use crate::swarm::transport::delivery::SendCompletionOutcome;
use crate::swarm::transport::outbound::DetachedAdmissionCancel;
use crate::swarm::transport::outbound::OutboundCompletion;
use crate::swarm::transport::timeouts::OUTBOUND_PAYLOAD_CLEANUP_GRACE;
use crate::swarm::transport::AdmittedConnection;

/// Optional detached-admission, peer-epoch fence, and terminal cooldown context passed into
/// `SwarmTransport::prepare_outbound_transfer`.
pub(super) struct TransferAdmission {
    /// Optional detached first-frame admission coordinator.
    pub(super) detached: Option<crate::swarm::transport::outbound::DetachedAdmission>,
    /// Optional peer-epoch fence enforced through async send preparation and frame admission.
    pub(super) expected_peer_epoch: Option<crate::dht::PeerEpochFence>,
    /// Optional terminal cooldown guard settled once all chunks succeed or fail.
    pub(super) terminal_cooldown: Option<crate::dht::DetachedSendWatchGuard>,
}

impl TransferAdmission {
    /// Construct a tracked-send admission context with an optional peer-epoch fence and
    /// terminal cooldown guard settled on final-frame delivery.
    pub(super) fn tracked(
        expected_peer_epoch: Option<crate::dht::PeerEpochFence>,
        terminal_cooldown: Option<crate::dht::DetachedSendWatchGuard>,
    ) -> Self {
        Self {
            detached: None,
            expected_peer_epoch,
            terminal_cooldown,
        }
    }

    /// Construct a detached-send admission context with optional epoch fence and cooldown guard.
    pub(super) fn detached(
        detached: crate::swarm::transport::outbound::DetachedAdmission,
        expected_peer_epoch: Option<crate::dht::PeerEpochFence>,
        terminal_cooldown: Option<crate::dht::DetachedSendWatchGuard>,
    ) -> Self {
        Self {
            detached: Some(detached),
            expected_peer_epoch,
            terminal_cooldown,
        }
    }

    /// Return the optional per-send admission token tracked by `terminal_cooldown`.
    pub(super) fn admission_token(&self) -> Option<std::sync::Arc<crate::dht::SendAdmissionToken>> {
        self.terminal_cooldown
            .as_ref()
            .and_then(crate::dht::DetachedSendWatchGuard::admission_token)
    }

    /// Return whether the tracked admission token has been cancelled or expired before admission.
    pub(super) fn is_cancelled(&self) -> bool {
        self.admission_token().is_some_and(|t| t.is_cancelled())
    }

    /// Build the [`crate::swarm::transport::delivery::ChunkSendPermit`] for this transfer.
    pub(super) fn build_send_permit(
        &self,
        dht: &std::sync::Arc<crate::dht::PeerRing>,
        did: Did,
        payload: &crate::message::MessagePayload,
        requires_storage_route: bool,
    ) -> Result<crate::swarm::transport::delivery::ChunkSendPermit> {
        let (epoch, token) = (self.expected_peer_epoch, self.admission_token());
        if requires_storage_route
            && !token
                .as_ref()
                .is_some_and(|t| t.is_direct_peer_epoch_only())
        {
            let msg = payload.transaction.data::<crate::message::Message>()?;
            crate::swarm::transport::delivery::ChunkSendPermit::for_message(
                dht.clone(),
                did,
                &msg,
                epoch,
                token,
            )
        } else {
            crate::swarm::transport::delivery::ChunkSendPermit::for_peer_epoch(
                dht.clone(),
                epoch,
                token,
            )
        }
    }

    /// Construct a detached-only admission context with no epoch fence or cooldown guard.
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(super) fn detached_only(
        detached: crate::swarm::transport::outbound::DetachedAdmission,
    ) -> Self {
        Self::detached(detached, None, None)
    }
}

/// What a submitted transfer's completion is: published later by the worker, or settled at
/// submission because the worker was gone.
pub(super) enum TransferReceipt {
    /// The worker publishes the completion.
    Pending(futures::channel::oneshot::Receiver<Result<SendCompletionOutcome>>),
    /// The submission itself settled the transfer.
    Settled(Result<SendCompletionOutcome>),
}

/// A transfer in its peer's outbound queue, with what its completion is observed and logged
/// against. It owns everything it reports to, so its completion can be awaited apart from the
/// sender that queued it.
pub(super) struct SubmittedTransfer {
    /// This node, for the completion log.
    pub(super) local: Did,
    /// The sink the completion is recorded with.
    pub(super) observer: SharedSwarmObserver,
    /// The connection generation the transfer was queued on.
    pub(super) admitted: AdmittedConnection,
    /// The receipt that resolves with the transfer's completion.
    pub(super) receipt: TransferReceipt,
    /// The successor lookup the transfer carries, whose outcome the observer correlates.
    pub(super) successor_lookup: Option<LookupCorrelation>,
    /// What the acceptance log reports.
    pub(super) log: OutboundSendLog,
}

impl SubmittedTransfer {
    /// Await the transfer's completion, record it with the observer, and log its acceptance.
    pub(super) async fn complete(self) -> Result<SendCompletionOutcome> {
        let Self {
            local,
            observer,
            admitted,
            receipt,
            successor_lookup,
            log,
        } = self;
        let result = match receipt {
            TransferReceipt::Settled(result) => result,
            TransferReceipt::Pending(receiver) => match receiver.await {
                Ok(result) => result,
                Err(_) => resolve_scheduler_loss(
                    &admitted,
                    Error::ChannelRecvMessageFailed("outbound scheduler stopped".into()),
                ),
            },
        };
        let observation_outcome = match &result {
            Ok(SendCompletionOutcome::Succeeded) => ObservationOutcome::Succeeded,
            Ok(SendCompletionOutcome::Cancelled) | Err(_) => ObservationOutcome::Failed,
        };
        if log.observes_message {
            let activity = if log.origin == local {
                MessageActivity::Sent
            } else {
                MessageActivity::Forwarded
            };
            observer.observe_message(MessageObservation {
                activity,
                category: log.category,
                message_class: log.message_kind,
                outcome: observation_outcome,
            });
        }
        if let Some(correlation) = successor_lookup {
            if matches!(observation_outcome, ObservationOutcome::Failed) {
                observer.lookup_finished(LookupKind::Successor, correlation, LookupOutcome::Failed);
            }
        }

        let outcome = result?;

        tracing::debug!(
            local = %local,
            next_hop = %log.next_hop,
            destination = %log.destination,
            relay_destination = %log.relay_destination,
            tx_id = %log.tx_id,
            message_kind = log.message_kind,
            tracked = matches!(log.completion, OutboundCompletion::Tracked),
            succeeded = matches!(outcome, SendCompletionOutcome::Succeeded),
            "send payload accepted"
        );
        Ok(outcome)
    }
}

/// A detached payload in its peer's outbound queue whose first frame is not yet admitted, with
/// the guard that cancels it if it is abandoned before admission.
pub(super) struct EnqueuedDetached {
    /// The peer the payload is queued toward.
    pub(super) peer: Did,
    /// How long its first frame may wait for admission.
    pub(super) timeout_budget: Duration,
    /// The queued transfer.
    pub(super) submitted: SubmittedTransfer,
    /// Cancels the transfer if this value is dropped before its first frame is admitted.
    pub(super) cancel_on_drop: DetachedAdmissionOnDrop,
}

impl EnqueuedDetached {
    /// The timeout of this payload's first-frame admission.
    fn timeout_error(&self) -> Error {
        Error::OutboundFirstFrameAdmissionTimeout {
            peer: self.peer,
            timeout_ms: self.timeout_budget.as_millis(),
        }
    }

    /// Await the first frame's admission until `deadline`; past it the transfer is cancelled,
    /// and a transfer that does not settle within the cleanup grace retires its connection.
    pub(super) async fn await_admission(
        self,
        deadline: impl FusedFuture<Output = ()> + Unpin,
    ) -> Result<SendCompletionOutcome> {
        let timeout_error = self.timeout_error();
        let Self {
            peer,
            submitted,
            mut cancel_on_drop,
            ..
        } = self;
        let cleanup_connection = submitted.admitted.clone();
        let send = submitted.complete().fuse();
        pin_mut!(send, deadline);
        let result = select! {
            result = send => result,
            _ = deadline => {
                let cancellation = cancel_on_drop.cancel();
                match await_bounded_cleanup(send, OUTBOUND_PAYLOAD_CLEANUP_GRACE).await {
                    Some(result) if cancellation == DetachedAdmissionCancel::MustAwait => result,
                    Some(result) => {
                        match result? {
                            SendCompletionOutcome::Succeeded => {
                                Err(Error::CancelledDetachedAdmissionPublishedSuccess)
                            }
                            SendCompletionOutcome::Cancelled => Err(timeout_error),
                        }
                    }
                    None => {
                        terminate_accepted_connection(
                            &cleanup_connection,
                            "detached_payload_cleanup_timeout",
                        )
                        .await;
                        Err(Error::DetachedPayloadCleanupTimeout {
                            peer,
                            timeout_ms: OUTBOUND_PAYLOAD_CLEANUP_GRACE.as_millis(),
                        })
                    }
                }
            },
        };
        // Every detached result reaches the caller here: a `Cancelled` from any path (worker
        // drop or panic, scheduler loss, a stopped submit) stands only while the admission can
        // still be cancelled, never after a claim won.
        let settled = match result {
            Ok(SendCompletionOutcome::Cancelled) => cancel_on_drop.settle_cancelled(peer),
            result => result,
        };
        cancel_on_drop.disarm();
        settled
    }
}

impl super::SwarmTransport {
    /// Send a maintenance payload and return only after all of its frames stop.
    ///
    /// This is a network-only cancellation boundary. Dropping the send future
    /// requests transfer stop without cancelling storage work, and the deadline
    /// bounds a delivery future that never observes buffered-amount recovery.
    pub(crate) async fn send_payload_tracked(
        &self,
        payload: crate::message::MessagePayload,
    ) -> Result<SendCompletionOutcome> {
        self.send_payload_tracked_fenced(payload, None, None).await
    }

    /// Send a maintenance payload fenced to `expected_peer_epoch`, settling `terminal_cooldown`
    /// as soon as the final frame is delivered (or revoked on cancellation/failure).
    pub(crate) async fn send_payload_tracked_fenced(
        &self,
        payload: crate::message::MessagePayload,
        expected_peer_epoch: Option<crate::dht::PeerEpochFence>,
        terminal_cooldown: Option<crate::dht::DetachedSendWatchGuard>,
    ) -> Result<SendCompletionOutcome> {
        self.send_payload_tracked_with_timeouts(
            payload,
            super::TRACKED_PAYLOAD_TIMEOUT,
            OUTBOUND_PAYLOAD_CLEANUP_GRACE,
            super::TRACKED_PAYLOAD_COMPLETION_BOUND,
            TransferAdmission::tracked(expected_peer_epoch, terminal_cooldown),
        )
        .await
    }
}
