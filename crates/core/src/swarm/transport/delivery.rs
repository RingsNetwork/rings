use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::future::FutureExt;
use futures::pin_mut;
use futures::select;
use rings_transport::core::pool::ChannelLane;
use rings_transport::core::transport::LaneCreditReservation;
use rings_transport::core::transport::SendPermit;
use rings_transport::delivery::DeliveryFuture;

use super::connection::await_bounded_connection_close;
use super::connection::CHANNEL_CLOSE_TIMEOUT;
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
use super::deadline_hold;
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
use super::deadline_hold::DeadlineHold;
use super::outbound::DetachedAdmission;
use super::outbound::DetachedAdmissionClaim;
use super::AdmittedConnection;
use super::PendingConnectionAttempt;
use super::TransportReadiness;
use super::TRANSPORT_TIMEOUT_PROFILE;
#[cfg(test)]
use crate::chunk::Chunk;
use crate::dht::Did;
use crate::dht::PeerRing;
use crate::dht::StorageSyncDestination;
use crate::error::Error;
use crate::error::Result;
use crate::lifecycle::StopToken;
use crate::measure::Authentication;
use crate::measure::MeasureImpl;
use crate::measure::MeasurementEvent;
use crate::message::Message;
use crate::utils::sleep;
use crate::utils::Instant;

/// Timeout budget for the transport layer to accept an outbound frame.
pub(super) const CHANNEL_SEND_ACCEPT_TIMEOUT: Duration = TRANSPORT_TIMEOUT_PROFILE.send_accept;

/// Polling interval used to recheck send permits and stall deadlines during tests.
#[cfg(test)]
const CHUNK_SEND_PERMIT_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Polling interval used to recheck send permits and stall deadlines in production.
#[cfg(not(test))]
const CHUNK_SEND_PERMIT_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Stall timeout budget for an accepted frame to complete delivery.
const CHANNEL_DELIVERY_TIMEOUT: Duration = TRANSPORT_TIMEOUT_PROFILE.delivery;

/// `deadline`, one of a frame's two deadlines (its send acceptance and its delivery stall),
/// unless a test holds the frame deadlines on this thread.
fn frame_deadline(deadline: Duration) -> Duration {
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    if let Some(held) = deadline_hold::held_deadline(&FRAME_DEADLINES_HELD) {
        return held;
    }
    deadline
}

#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
thread_local! {
    /// Live holds of this thread's frame deadlines; while any lives, frames wait out held
    /// send-accept and delivery-stall deadlines.
    static FRAME_DEADLINES_HELD: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Test builds: hold the send-accept and delivery-stall deadlines of every frame this thread
/// sends, until the returned guard is dropped.
///
/// A test that parks a frame at a dummy gate or holds its delivery open then observes the
/// parked state for as long as it runs, instead of racing the dummy profile's deadlines.
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(crate) fn hold_frame_deadlines_for_test() -> DeadlineHold {
    deadline_hold::hold(&FRAME_DEADLINES_HELD)
}

/// Stall law of a frame's delivery wait: expired once
/// `now − max(admitted, last_settled) ≥ deadline`, i.e. no delivery to the peer settled for a
/// whole `deadline` while the frame was outstanding.
///
/// With several transfers in flight per lane (#899), a frame admitted behind others waits for
/// all the bytes ahead of it. A deadline counted from its own admission would then expire on a
/// slow but healthy link as soon as the bytes in flight took longer than `deadline` to drain.
/// Counting from the last progress on the peer expires only a link that stopped delivering, so
/// the slowest rate a link may sustain is one frame per `deadline` whatever the window.
pub(super) fn delivery_stalled(
    admitted: Instant,
    last_settled: Option<Instant>,
    now: Instant,
    deadline: Duration,
) -> bool {
    let reference = last_settled.map_or(admitted, |settled| settled.max(admitted));
    now.saturating_duration_since(reference) >= deadline
}

/// The stall deadline of a frame's delivery wait in this build.
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(crate) const fn delivery_stall_deadline_for_test() -> Duration {
    CHANNEL_DELIVERY_TIMEOUT
}

/// When a delivery to one peer last settled: the reference of that peer's stall deadline.
/// Cloning shares the record; the outbound worker hands one to each delivery wait.
#[derive(Clone, Debug, Default)]
pub(super) struct DeliveryProgress(Arc<std::sync::Mutex<Option<Instant>>>);

impl DeliveryProgress {
    /// Record that a delivery settled now.
    fn record(&self) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
    }

    /// When a delivery last settled, if one has.
    fn last_settled(&self) -> Option<Instant> {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Reason why a chunk or frame send was cancelled before completion.
#[derive(Debug)]
pub(super) enum ChunkSendCancelReason {
    /// Transfer stop token was triggered by the caller or scheduler.
    TransferStopped,
    /// Admitted connection generation was superseded or retired.
    AdmissionRevoked(PendingConnectionAttempt),
    /// Checking connection admission failed with an internal error.
    AdmissionCheckFailed(Error),
    /// Underlying transport connection is no longer ready to make progress.
    TransportNotReady(TransportReadiness),
    /// Storage-sync route is no longer permitted by the current DHT topology.
    RouteNoLongerPermitted,
    /// Checking the storage-sync route permit failed with an internal error.
    RouteCheckFailed(Error),
}

impl ChunkSendCancelReason {
    /// Return a snake-case diagnostic label for this cancellation reason.
    const fn as_str(&self) -> &'static str {
        match self {
            Self::TransferStopped => "transfer_stopped",
            Self::AdmissionRevoked(_) => "admission_revoked",
            Self::AdmissionCheckFailed(_) => "admission_check_failed",
            Self::TransportNotReady(_) => "transport_not_ready",
            Self::RouteNoLongerPermitted => "route_no_longer_permitted",
            Self::RouteCheckFailed(_) => "route_check_failed",
        }
    }

    /// Return the transport readiness snapshot if cancellation was caused by unreadiness.
    const fn transport_readiness(&self) -> Option<TransportReadiness> {
        match self {
            Self::TransportNotReady(readiness) => Some(*readiness),
            Self::TransferStopped
            | Self::AdmissionRevoked(_)
            | Self::AdmissionCheckFailed(_)
            | Self::RouteNoLongerPermitted
            | Self::RouteCheckFailed(_) => None,
        }
    }

    /// Return the underlying check error if an admission or route check failed.
    const fn check_error(&self) -> Option<&Error> {
        match self {
            Self::AdmissionCheckFailed(error) | Self::RouteCheckFailed(error) => Some(error),
            Self::TransferStopped
            | Self::AdmissionRevoked(_)
            | Self::TransportNotReady(_)
            | Self::RouteNoLongerPermitted => None,
        }
    }

    /// Return whether this cancellation reason should be recorded as a peer failure.
    pub(super) const fn records_peer_failure(&self) -> bool {
        match self {
            Self::TransportNotReady(readiness) => readiness.is_terminal(),
            Self::TransferStopped
            | Self::AdmissionRevoked(_)
            | Self::AdmissionCheckFailed(_)
            | Self::RouteNoLongerPermitted
            | Self::RouteCheckFailed(_) => false,
        }
    }

    /// Return the revoked connection attempt if cancellation was caused by revocation.
    const fn attempt(&self) -> Option<PendingConnectionAttempt> {
        match self {
            Self::AdmissionRevoked(attempt) => Some(*attempt),
            Self::TransferStopped
            | Self::AdmissionCheckFailed(_)
            | Self::TransportNotReady(_)
            | Self::RouteNoLongerPermitted
            | Self::RouteCheckFailed(_) => None,
        }
    }

    /// Resolve cancellation before the first frame has been accepted.
    ///
    /// A vanished storage route is a normal cancellation before any bytes are
    /// accepted. A revoked generation, failed proof, or readiness failure
    /// remains an explicit error from the connection or route proof that
    /// admitted the send.
    pub(super) fn resolve_initial(self) -> Result<()> {
        match self {
            Self::TransferStopped => Ok(()),
            Self::AdmissionRevoked(attempt) => Err(Error::ConnectionAttemptSuperseded {
                peer: attempt.peer(),
                generation: attempt.generation(),
            }),
            Self::RouteNoLongerPermitted => Ok(()),
            Self::AdmissionCheckFailed(error) | Self::RouteCheckFailed(error) => Err(error),
            Self::TransportNotReady(readiness) => Err(Error::TransportNotReady {
                state: readiness.state(),
                channel_open: readiness.channel_open(),
            }),
        }
    }
}

/// Result of a cancellable frame-send or delivery step.
pub(super) enum ChunkSendProgress<T> {
    /// Step completed with value `T`.
    Ready(T),
    /// Step was cancelled before completion for the given reason.
    Cancelled(ChunkSendCancelReason),
}

/// Combined caller and scheduler cancellation observed by every frame phase.
#[derive(Clone)]
pub(super) struct TransferStop {
    /// Stop token controlled by the originating caller.
    caller: StopToken,
    /// Stop token controlled by the outbound peer scheduler.
    scheduler: StopToken,
}

impl TransferStop {
    /// Create a transfer stop handle observing only the `caller` stop token.
    pub(super) fn new(caller: StopToken) -> Self {
        Self {
            caller,
            scheduler: StopToken::never(),
        }
    }

    /// Attach a `scheduler` stop token alongside the caller stop token.
    pub(super) fn bind_scheduler(&mut self, scheduler: StopToken) {
        self.scheduler = scheduler;
    }

    /// Return whether either the caller or scheduler has requested stop.
    pub(super) fn should_stop(&self) -> bool {
        self.caller.should_stop() || self.scheduler.should_stop()
    }
}

/// Final completion status of an outbound payload send.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SendCompletionOutcome {
    /// The boundary selected by the completion policy was reached: transport
    /// acceptance for detached sends, full delivery for tracked sends.
    Succeeded,
    /// A caller deadline, generation, readiness, route, or tracked-delivery condition was revoked.
    Cancelled,
}

/// Route-level authorization predicate checked before each frame of a transfer is sent.
///
/// Clone law: every clone contains the same immutable route proof and shared
/// DHT handle, so it evaluates the same route proposition at a given DHT state.
#[derive(Clone)]
pub(super) enum ChunkSendPermit {
    /// Unconditionally permitted for ordinary non-storage-sync messages.
    Always,
    /// Permitted only while every peer in `fence` remains at its captured epoch and any bound
    /// send admission token has not been cancelled/expired before first-frame admission.
    PeerEpoch {
        /// Shared DHT handle queried to verify each fenced peer's active topology epoch.
        dht: Arc<PeerRing>,
        /// Captured non-zero peer topology epoch fence required for admission.
        fence: crate::dht::PeerEpochFence,
        /// Optional per-send admission token checked against expiration/cancellation pre-admission.
        token: Option<Arc<crate::dht::SendAdmissionToken>>,
        /// Keeps fenced peers' epochs pinned against FIFO eviction until this transfer finishes.
        _pins: (
            crate::dht::PeerTransitionGuard,
            Option<crate::dht::PeerTransitionGuard>,
        ),
    },
    /// Permitted only while the DHT still authorizes forwarding a storage sync to `next_hop`
    /// and any bound [`crate::dht::PeerEpochFence`] has not been invalidated by a peer transition.
    StorageSyncRoute {
        /// Shared DHT handle queried to verify the storage-sync route.
        dht: Arc<PeerRing>,
        /// Destination mode of the storage-sync message.
        destination: StorageSyncDestination,
        /// Next-hop peer DID authorized at send preparation time.
        next_hop: Did,
        /// Optional peer-epoch fence (e.g., owner + bridge hop) enforced through admission.
        expected_peer_epoch: Option<crate::dht::PeerEpochFence>,
        /// Keeps fenced peers' epochs pinned against FIFO eviction until this transfer finishes.
        _pins: Option<(
            crate::dht::PeerTransitionGuard,
            Option<crate::dht::PeerTransitionGuard>,
        )>,
    },
}

impl ChunkSendPermit {
    /// Return the optional per-send admission token bound to this permit (if any).
    fn admission_token(&self) -> Option<&Arc<crate::dht::SendAdmissionToken>> {
        match self {
            Self::PeerEpoch { token, .. } => token.as_ref(),
            Self::Always | Self::StorageSyncRoute { .. } => None,
        }
    }

    /// Pin all peers in `fence` against unrelated FIFO epoch eviction.
    fn pin_fence(
        dht: &Arc<PeerRing>,
        fence: crate::dht::PeerEpochFence,
    ) -> Result<(
        crate::dht::PeerTransitionGuard,
        Option<crate::dht::PeerTransitionGuard>,
    )> {
        let primary = dht.watch_peer_transitions(fence.primary.0)?;
        let secondary = fence
            .secondary
            .map(|(peer, _)| dht.watch_peer_transitions(peer))
            .transpose()?;
        Ok((primary, secondary))
    }

    /// Construct an epoch-only permit when `expected_peer_epoch` is set, or [`Self::Always`].
    pub(super) fn for_peer_epoch(
        dht: Arc<PeerRing>,
        expected_peer_epoch: Option<crate::dht::PeerEpochFence>,
        token: Option<Arc<crate::dht::SendAdmissionToken>>,
    ) -> Result<Self> {
        match expected_peer_epoch {
            Some(fence) => {
                let pins = Self::pin_fence(&dht, fence)?;
                Ok(Self::PeerEpoch {
                    dht,
                    fence,
                    token,
                    _pins: pins,
                })
            }
            None => Ok(Self::Always),
        }
    }

    /// Construct the route permit appropriate for sending `message` via `next_hop`.
    pub(super) fn for_message(
        dht: Arc<PeerRing>,
        next_hop: Did,
        message: &Message,
        expected_peer_epoch: Option<crate::dht::PeerEpochFence>,
        token: Option<Arc<crate::dht::SendAdmissionToken>>,
    ) -> Result<Self> {
        match message.storage_sync_destination() {
            Some(destination) => {
                let pins = expected_peer_epoch
                    .map(|fence| Self::pin_fence(&dht, fence))
                    .transpose()?;
                Ok(Self::StorageSyncRoute {
                    dht,
                    destination,
                    next_hop,
                    expected_peer_epoch,
                    _pins: pins,
                })
            }
            None => Self::for_peer_epoch(dht, expected_peer_epoch, token),
        }
    }

    /// Verify that this permit still allows admitting a frame (enforcing both epoch fences and
    /// storage-sync route authorization).
    fn check_before_admission(&self) -> std::result::Result<(), ChunkSendCancelReason> {
        match self {
            Self::Always => Ok(()),
            Self::PeerEpoch {
                dht, fence, token, ..
            } => {
                if token.as_ref().is_some_and(|t| t.is_cancelled()) {
                    return Err(ChunkSendCancelReason::RouteNoLongerPermitted);
                }
                match dht.peer_epoch_matches(Some(*fence)) {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(ChunkSendCancelReason::RouteNoLongerPermitted),
                    Err(error) => Err(ChunkSendCancelReason::RouteCheckFailed(error)),
                }
            }
            Self::StorageSyncRoute {
                dht,
                destination,
                next_hop,
                expected_peer_epoch,
                ..
            } => {
                match dht.peer_epoch_matches(*expected_peer_epoch) {
                    Ok(true) => {}
                    Ok(false) => return Err(ChunkSendCancelReason::RouteNoLongerPermitted),
                    Err(error) => return Err(ChunkSendCancelReason::RouteCheckFailed(error)),
                }
                match dht.storage_sync_route_still_permits(*destination, *next_hop) {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(ChunkSendCancelReason::RouteNoLongerPermitted),
                    Err(error) => Err(ChunkSendCancelReason::RouteCheckFailed(error)),
                }
            }
        }
    }

    /// Verify that an already-accepted frame delivery may continue without closing the connection.
    ///
    /// Epoch-only changes (such as promoting a connected peer from unreferenced to referenced)
    /// must NEVER tear down an already-accepted delivery or close a healthy connection; only a
    /// revoked storage-sync route cancels an accepted delivery.
    fn check_accepted_delivery(&self) -> std::result::Result<(), ChunkSendCancelReason> {
        match self {
            Self::Always | Self::PeerEpoch { .. } => Ok(()),
            Self::StorageSyncRoute {
                dht,
                destination,
                next_hop,
                ..
            } => match dht.storage_sync_route_still_permits(*destination, *next_hop) {
                Ok(true) => Ok(()),
                Ok(false) => Err(ChunkSendCancelReason::RouteNoLongerPermitted),
                Err(error) => Err(ChunkSendCancelReason::RouteCheckFailed(error)),
            },
        }
    }

    /// Evaluate `final_condition` while holding any required route authorization invariant.
    ///
    /// Enforces peer-epoch fences only when `enforce_epoch_fence` is `true` (initial frame
    /// admission); continuation chunks of an already-started transfer retain connection-generation
    /// and storage-sync route checks without aborting mid-message on epoch-only promotions.
    fn admits(&self, enforce_epoch_fence: bool, final_condition: impl FnOnce() -> bool) -> bool {
        match self {
            Self::Always => final_condition(),
            Self::PeerEpoch {
                dht, fence, token, ..
            } => {
                if !enforce_epoch_fence {
                    return final_condition();
                }
                if token.as_ref().is_some_and(|t| t.is_cancelled()) {
                    return false;
                }
                matches!(
                    dht.with_topology_state(|_| {
                        !token.as_ref().is_some_and(|t| t.is_cancelled())
                            && matches!(dht.peer_epoch_matches(Some(*fence)), Ok(true))
                            && final_condition()
                    }),
                    Ok(true)
                )
            }
            Self::StorageSyncRoute {
                dht,
                destination,
                next_hop,
                expected_peer_epoch,
                ..
            } => matches!(
                dht.with_permitted_storage_sync_route(*destination, *next_hop, || {
                    (!enforce_epoch_fence
                        || matches!(dht.peer_epoch_matches(*expected_peer_epoch), Ok(true)))
                        && final_condition()
                }),
                Ok(Some(true))
            ),
        }
    }
}

/// Where one frame goes and how it is reported: the peer, the connection lane it is pinned to,
/// whether peer-epoch fences apply (initial frame only), and the context its log and error lines name.
#[derive(Clone, Copy, Debug)]
pub(super) struct FrameTarget {
    /// The peer the frame is sent to.
    pub(super) did: Did,
    /// The lane of the connection the frame travels on.
    pub(super) lane: ChannelLane,
    /// True on the transfer's first frame; false for continuation chunks of an already-started transfer.
    pub(super) enforce_epoch_fence: bool,
    /// The context named in logs and errors.
    pub(super) context: &'static str,
}

impl FrameTarget {
    /// Construct a [`FrameTarget`] for one frame admission attempt.
    pub(super) const fn new(
        did: Did,
        lane: ChannelLane,
        enforce_epoch_fence: bool,
        context: &'static str,
    ) -> Self {
        Self {
            did,
            lane,
            enforce_epoch_fence,
            context,
        }
    }
}

/// Send one frame under `credit`, its lane's transport credit, timing only the transport's
/// acceptance.
///
/// Pre: `credit` was reserved by the scheduler ahead of the send, so the receiver's
/// backpressure is never charged to the accept timeout. Without one (its connection could not
/// grant credit) the transport reserves itself and fails as the connection does.
pub(super) async fn send_data_with_timeout(
    admitted: &AdmittedConnection,
    data: Bytes,
    credit: Option<LaneCreditReservation>,
    permit: &ChunkSendPermit,
    stop: &TransferStop,
    detached_admission: Option<&DetachedAdmission>,
    target: FrameTarget,
) -> ChunkSendProgress<Result<DeliveryFuture>> {
    let FrameTarget {
        did,
        lane,
        enforce_epoch_fence,
        context,
    } = target;
    let data = match admitted.link_keys() {
        Some(keys) => match keys.seal_frame(data.as_ref(), Some(lane)) {
            Ok(sealed) => sealed,
            Err(error) => return ChunkSendProgress::Ready(Err(error)),
        },
        None if admitted.is_keyed() => {
            return ChunkSendProgress::Ready(Err(Error::InvalidMessage(
                "missing link session keys on keyed connection".to_owned(),
            )));
        }
        None => data,
    };
    let bytes = data.len();
    let send_permit = build_transport_send_permit(
        admitted,
        permit,
        stop,
        detached_admission,
        enforce_epoch_fence,
    );
    let send_permit = match credit {
        Some(credit) => send_permit.with_credit(credit),
        None => send_permit,
    };
    let acceptance = send_permit.acceptance();
    let send = admitted
        .connection()
        .send_data(data, lane, send_permit)
        .fuse();
    let accept_deadline = frame_deadline(CHANNEL_SEND_ACCEPT_TIMEOUT);
    let timeout = sleep(accept_deadline).fuse();
    pin_mut!(send, timeout);

    loop {
        if acceptance.is_irrevocable() {
            return await_irrevocable_send(send, timeout, admitted, did, bytes, context).await;
        }
        if let Some(reason) = chunk_send_cancel_reason(admitted, permit, stop, enforce_epoch_fence)
        {
            if acceptance.try_cancel() {
                log_chunk_send_cancel(did, context, &reason);
                return ChunkSendProgress::Cancelled(reason);
            }
            return await_irrevocable_send(send, timeout, admitted, did, bytes, context).await;
        }
        let poll = sleep(CHUNK_SEND_PERMIT_POLL_INTERVAL).fuse();
        pin_mut!(poll);
        select! {
            result = send => {
                if result.is_err() && !acceptance.is_irrevocable() {
                    if let Some(reason) = chunk_send_cancel_reason(
                        admitted,
                        permit,
                        stop,
                        enforce_epoch_fence,
                    ) {
                        log_chunk_send_cancel(did, context, &reason);
                        return ChunkSendProgress::Cancelled(reason);
                    }
                }
                return if acceptance.is_irrevocable() {
                    complete_irrevocable_send(result, admitted).await
                } else {
                    ChunkSendProgress::Ready(result)
                };
            },
            _ = timeout => {
                if !acceptance.try_cancel() {
                    return expire_irrevocable_send(admitted, did, bytes, context).await;
                }
                return ChunkSendProgress::Ready(Err(Error::ChannelSendQueueTimeout {
                    peer: did,
                    timeout_ms: accept_deadline.as_millis(),
                    bytes,
                    context,
                }));
            },
            _ = poll => {}
        }
    }
}

/// Construct a transport [`SendPermit`] guarding both pre-check and irrevocable send claim.
fn build_transport_send_permit(
    admitted: &AdmittedConnection,
    permit: &ChunkSendPermit,
    stop: &TransferStop,
    detached_admission: Option<&DetachedAdmission>,
    enforce_epoch_fence: bool,
) -> SendPermit {
    struct FrameSendContext {
        admission: AdmittedConnection,
        route: ChunkSendPermit,
        stop: TransferStop,
        enforce_epoch_fence: bool,
    }
    impl FrameSendContext {
        fn admits_with(&self, f: impl FnOnce() -> bool) -> bool {
            self.admission
                .with_current_connection(|connection| {
                    self.route.admits(self.enforce_epoch_fence, || {
                        if self.stop.should_stop() || !connection.readiness().can_make_progress() {
                            return false;
                        }
                        f()
                    })
                })
                .ok()
                .flatten()
                .unwrap_or(false)
        }
    }

    let ctx = rings_runtime::shared(FrameSendContext {
        admission: admitted.clone(),
        route: permit.clone(),
        stop: stop.clone(),
        enforce_epoch_fence,
    });
    let guard_ctx = Arc::clone(&ctx);
    let final_detached_admission = detached_admission.cloned();
    SendPermit::new(move || ctx.admits_with(|| true)).with_irrevocable_guard(move |claim| {
        let mut claimed = false;
        let mut newly_claimed_token = false;
        let mut newly_detached = false;
        let _permitted = guard_ctx.admits_with(|| {
            if guard_ctx.enforce_epoch_fence {
                if let Some(token) = guard_ctx.route.admission_token() {
                    let Some(newly) = token.try_claim_first_frame() else {
                        return false;
                    };
                    newly_claimed_token = newly;
                }
            }
            if let Some(admission) = &final_detached_admission {
                let Some(detached_claim) = admission.try_mark_irrevocable() else {
                    return false;
                };
                newly_detached = detached_claim == DetachedAdmissionClaim::New;
            }
            claimed = claim.try_claim();
            claimed
        });
        if !claimed {
            if newly_claimed_token {
                if let Some(token) = guard_ctx.route.admission_token() {
                    token.rollback_first_frame_claim();
                }
            }
            if newly_detached {
                if let Some(admission) = &final_detached_admission {
                    admission.rollback_irrevocable_send();
                }
            }
        }
    })
}

/// Await an already-irrevocable frame send against `timeout`, terminating the connection on failure or expiry.
async fn await_irrevocable_send(
    send: impl Future<Output = Result<DeliveryFuture>>,
    timeout: impl Future<Output = ()>,
    admitted: &AdmittedConnection,
    did: Did,
    bytes: usize,
    context: &'static str,
) -> ChunkSendProgress<Result<DeliveryFuture>> {
    let send = send.fuse();
    let timeout = timeout.fuse();
    pin_mut!(send, timeout);
    select! {
        result = send => complete_irrevocable_send(result, admitted).await,
        _ = timeout => expire_irrevocable_send(admitted, did, bytes, context).await,
    }
}

/// Terminate `admitted` and report a send-completion timeout error after an irrevocable send expires.
async fn expire_irrevocable_send(
    admitted: &AdmittedConnection,
    did: Did,
    bytes: usize,
    context: &'static str,
) -> ChunkSendProgress<Result<DeliveryFuture>> {
    terminate_accepted_connection(admitted, "send_completion_timeout").await;
    ChunkSendProgress::Ready(Err(Error::ChannelSendCompletionTimeout {
        peer: did,
        timeout_ms: CHANNEL_SEND_ACCEPT_TIMEOUT.as_millis(),
        bytes,
        context,
    }))
}

/// Finalize an irrevocable send result, terminating `admitted` if the transport returned an error.
async fn complete_irrevocable_send(
    result: Result<DeliveryFuture>,
    admitted: &AdmittedConnection,
) -> ChunkSendProgress<Result<DeliveryFuture>> {
    if result.is_err() {
        terminate_accepted_connection(admitted, "irrevocable_send_error").await;
    }
    ChunkSendProgress::Ready(result)
}

/// Record a peer measurement event if a measurement backend is configured, logging any error.
pub(super) async fn record_measurement(
    measure: Option<MeasureImpl>,
    did: Did,
    authentication: Authentication,
    event: MeasurementEvent,
) {
    if let Some(measure) = measure {
        if let Err(error) = measure.record(did, authentication, event).await {
            tracing::error!(peer = %did, ?authentication, ?event, %error, "failed to apply peer measurement");
        }
    }
}

/// Check stop token, admission liveness, transport readiness, and route permit for cancellation.
///
/// `enforce_epoch_fence` is `true` before irrevocable frame admission and `false` while awaiting
/// an already-accepted delivery so epoch-only transitions never close healthy connections.
fn chunk_send_cancel_reason(
    admitted: &AdmittedConnection,
    permit: &ChunkSendPermit,
    stop: &TransferStop,
    enforce_epoch_fence: bool,
) -> Option<ChunkSendCancelReason> {
    if stop.should_stop() {
        return Some(ChunkSendCancelReason::TransferStopped);
    }
    if let Err(error) = admitted.ensure_current() {
        return match error {
            Error::ConnectionAttemptSuperseded { .. } => {
                Some(ChunkSendCancelReason::AdmissionRevoked(admitted.attempt()))
            }
            error => Some(ChunkSendCancelReason::AdmissionCheckFailed(error)),
        };
    }

    let readiness = admitted.connection().readiness();
    if !readiness.can_make_progress() {
        return Some(ChunkSendCancelReason::TransportNotReady(readiness));
    }

    if enforce_epoch_fence {
        permit.check_before_admission().err()
    } else {
        permit.check_accepted_delivery().err()
    }
}

/// Emit a structured debug or warning log describing a cancelled chunk send.
fn log_chunk_send_cancel(did: Did, phase: &'static str, reason: &ChunkSendCancelReason) {
    let records_peer_failure = reason.records_peer_failure();
    if records_peer_failure {
        tracing::warn!(
            target: "rings_core::transport::chunked_send",
            peer = %did,
            phase,
            reason = reason.as_str(),
            attempt = ?reason.attempt(),
            transport_readiness = ?reason.transport_readiness(),
            transport_readiness_kind = ?reason
                .transport_readiness()
                .map(TransportReadiness::as_str),
            check_error = ?reason.check_error(),
            records_peer_failure,
            "chunked send cancelled"
        );
    } else {
        tracing::debug!(
            target: "rings_core::transport::chunked_send",
            peer = %did,
            phase,
            reason = reason.as_str(),
            attempt = ?reason.attempt(),
            transport_readiness = ?reason.transport_readiness(),
            transport_readiness_kind = ?reason
                .transport_readiness()
                .map(TransportReadiness::as_str),
            check_error = ?reason.check_error(),
            records_peer_failure,
            "chunked send cancelled"
        );
    }
}

/// Await one admitted frame's delivery, cancelling it with its transfer and expiring it by the
/// peer's stall law ([`delivery_stalled`]). A settled delivery refreshes `progress`, which the
/// peer's other outstanding frames count from.
pub(super) async fn await_delivery_or_cancel(
    delivery: DeliveryFuture,
    admitted: &AdmittedConnection,
    permit: &ChunkSendPermit,
    stop: &TransferStop,
    did: Did,
    phase: &'static str,
    progress: &DeliveryProgress,
) -> ChunkSendProgress<Result<()>> {
    let delivery = delivery.fuse();
    pin_mut!(delivery);
    let admitted_at = Instant::now();
    let stall_deadline = frame_deadline(CHANNEL_DELIVERY_TIMEOUT);

    loop {
        if let Some(reason) = chunk_send_cancel_reason(admitted, permit, stop, false) {
            return cancel_accepted_delivery(admitted, did, phase, reason).await;
        }
        if delivery_stalled(
            admitted_at,
            progress.last_settled(),
            Instant::now(),
            stall_deadline,
        ) {
            terminate_accepted_connection(admitted, "delivery_timeout").await;
            return ChunkSendProgress::Ready(Err(Error::ChannelDeliveryTimeout {
                peer: did,
                timeout_ms: stall_deadline.as_millis(),
                context: phase,
            }));
        }

        // The stall law is checked on every permit poll, so it expires within one poll
        // interval of its deadline.
        let poll = sleep(CHUNK_SEND_PERMIT_POLL_INTERVAL).fuse();
        pin_mut!(poll);
        select! {
            result = delivery => {
                if result.is_err() {
                    if let Some(reason) = chunk_send_cancel_reason(admitted, permit, stop, false) {
                        return cancel_accepted_delivery(admitted, did, phase, reason).await;
                    }
                } else {
                    progress.record();
                }
                return ChunkSendProgress::Ready(result.map_err(Error::Transport));
            },
            _ = poll => {}
        }
    }
}

/// Log cancellation, terminate `admitted`, and return `ChunkSendProgress::Cancelled(reason)`.
async fn cancel_accepted_delivery(
    admitted: &AdmittedConnection,
    did: Did,
    phase: &'static str,
    reason: ChunkSendCancelReason,
) -> ChunkSendProgress<Result<()>> {
    log_chunk_send_cancel(did, phase, &reason);
    terminate_accepted_connection(admitted, "accepted_delivery_cancelled").await;
    ChunkSendProgress::Cancelled(reason)
}

/// Mark `admitted` send-terminal and close its underlying transport within the bounded close timeout.
pub(super) async fn terminate_accepted_connection(
    admitted: &AdmittedConnection,
    cause: &'static str,
) {
    let TerminalizationOutcome { terminal, close } = attempt_terminalization_and_close(
        || admitted.mark_send_terminal(),
        admitted.connection().close(),
    )
    .await;
    if let Err(error) = terminal {
        log_terminal_cleanup_failure(admitted, cause, "mark_terminal", &error);
    }
    match close {
        Ok(true) => {}
        Ok(false) => tracing::warn!(
            peer = %admitted.attempt().peer(),
            generation = admitted.attempt().generation(),
            cause,
            timeout_ms = CHANNEL_CLOSE_TIMEOUT.as_millis(),
            "timed out cleaning up terminal data-channel generation"
        ),
        Err(error) => log_terminal_cleanup_failure(admitted, cause, "close", &error),
    }
}

/// Combined outcome of marking a generation send-terminal and closing its transport.
struct TerminalizationOutcome {
    /// Result of marking the generation send-terminal in the lifecycle registry.
    terminal: Result<bool>,
    /// Result of closing the raw transport within the bounded close timeout.
    close: Result<bool>,
}

/// Run `mark_terminal` and then await `close` within the bounded connection-close timeout.
async fn attempt_terminalization_and_close<F>(
    mark_terminal: impl FnOnce() -> Result<bool>,
    close: F,
) -> TerminalizationOutcome
where
    F: Future<Output = Result<()>>,
{
    let terminal = mark_terminal();
    let close = await_bounded_connection_close(close).await;
    TerminalizationOutcome { terminal, close }
}

/// Log a warning when terminalizing or closing a data-channel generation fails.
fn log_terminal_cleanup_failure(
    admitted: &AdmittedConnection,
    cause: &'static str,
    phase: &'static str,
    error: &Error,
) {
    tracing::warn!(
        peer = %admitted.attempt().peer(),
        generation = admitted.attempt().generation(),
        cause,
        phase,
        %error,
        "failed to clean up terminal data-channel generation"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(
        all(feature = "wasm", target_family = "wasm"),
        wasm_bindgen_test::wasm_bindgen_test
    )]
    #[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), tokio::test)]
    async fn test_terminalization_failure_still_attempts_physical_close() {
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let close_observer = Arc::clone(&closed);

        let TerminalizationOutcome { terminal, close } = attempt_terminalization_and_close(
            || Err(Error::SwarmConnectionLifecycleLock),
            async move {
                close_observer.store(true, std::sync::atomic::Ordering::Release);
                Ok(())
            },
        )
        .await;

        assert!(matches!(terminal, Err(Error::SwarmConnectionLifecycleLock)));
        assert!(matches!(close, Ok(true)));
        assert!(closed.load(std::sync::atomic::Ordering::Acquire));
    }

    /// Witness of the chunk reserves of `consts`, with equality: the widest [`Chunk`] fragment
    /// frame [`Chunk::to_wire`] can emit (timestamps and lifetimes at `u64::MAX`, the chunk
    /// header at the most chunks one message is cut into, `MAX_CHANNEL_MESSAGE_SIZE` data bytes)
    /// encodes to exactly its chunk data plus [`MAX_CHUNK_ENVELOPE_OVERHEAD`], and passes through
    /// `custom_frame_wire` with zero outer wrapper bytes.
    ///
    /// [`MAX_CHUNK_ENVELOPE_OVERHEAD`]: crate::consts::MAX_CHUNK_ENVELOPE_OVERHEAD
    #[test]
    fn test_chunk_envelope_reserves_are_the_widest_framed_chunk() -> Result<()> {
        use rings_transport::core::transport::custom_frame_wire;
        use rings_transport::core::transport::MAX_CHANNEL_MESSAGE_SIZE;

        use crate::chunk::ChunkMeta;
        use crate::consts::MAX_CHUNK_ENVELOPE_OVERHEAD;
        use crate::consts::MIN_CHUNK_DATA;
        use crate::consts::TRANSPORT_MAX_SIZE;

        let most_chunks =
            u32::try_from(TRANSPORT_MAX_SIZE.div_ceil(MIN_CHUNK_DATA)).unwrap_or(u32::MAX);
        let chunk = Chunk {
            chunk: [most_chunks, most_chunks],
            data: bytes::Bytes::from(vec![u8::MAX; MAX_CHANNEL_MESSAGE_SIZE]),
            meta: ChunkMeta {
                id: uuid::Uuid::from_u128(u128::MAX),
                ts_ms: u64::MAX,
                ttl_ms: u64::MAX,
            },
        };
        let frame = chunk.to_wire()?;
        let wire = custom_frame_wire(frame.clone())
            .map_err(|err| Error::InvalidMessage(err.to_string()))?;
        assert_eq!(
            frame.len(),
            MAX_CHANNEL_MESSAGE_SIZE + MAX_CHUNK_ENVELOPE_OVERHEAD
        );
        assert_eq!(wire.len(), frame.len());
        Ok(())
    }

    #[test]
    fn test_initial_cancel_reports_generation_revocation_explicitly() {
        let attempt = PendingConnectionAttempt {
            peer: Did::from(1_u32),
            generation: 7,
        };

        assert!(matches!(
            ChunkSendCancelReason::AdmissionRevoked(attempt).resolve_initial(),
            Err(Error::ConnectionAttemptSuperseded { peer, generation })
                if peer == attempt.peer() && generation == attempt.generation()
        ));
    }

    #[test]
    fn test_initial_cancel_treats_route_revocation_as_cancelled() {
        assert!(ChunkSendCancelReason::RouteNoLongerPermitted
            .resolve_initial()
            .is_ok());
    }

    #[test]
    fn test_initial_cancel_keeps_route_check_error_explicit() {
        let error = Error::InvalidMessage("route check failed".to_string());

        assert!(matches!(
            ChunkSendCancelReason::RouteCheckFailed(error).resolve_initial(),
            Err(Error::InvalidMessage(_))
        ));
    }

    #[cfg(not(target_family = "wasm"))]
    #[tracing_test::traced_test]
    #[test]
    fn test_log_chunk_send_cancel_uses_debug_for_non_fault_reasons_and_warn_for_failures() {
        use rings_transport::core::transport::TransportConnectionState;

        let did = Did::from(1_u32);
        let attempt = PendingConnectionAttempt {
            peer: did,
            generation: 9,
        };
        let non_fault_reasons = [
            ChunkSendCancelReason::RouteNoLongerPermitted,
            ChunkSendCancelReason::TransferStopped,
            ChunkSendCancelReason::AdmissionRevoked(attempt),
            ChunkSendCancelReason::TransportNotReady(TransportReadiness::for_test(
                TransportConnectionState::Disconnected,
                true,
            )),
        ];
        for reason in &non_fault_reasons {
            log_chunk_send_cancel(did, "chunked_first", reason);
        }

        let terminal_reason = ChunkSendCancelReason::TransportNotReady(
            TransportReadiness::for_test(TransportConnectionState::Failed, false),
        );
        log_chunk_send_cancel(did, "chunked_next", &terminal_reason);

        logs_assert(|lines: &[&str]| {
            let events = lines
                .iter()
                .filter(|line| line.contains("rings_core::transport::chunked_send"))
                .copied()
                .collect::<Vec<_>>();
            let Some((terminal_event, non_fault_events)) = events.split_last() else {
                return Err("expected at least one chunked_send event".to_string());
            };
            if non_fault_events.len() != non_fault_reasons.len() {
                return Err(format!(
                    "expected {} chunked_send events, found {}: {events:?}",
                    non_fault_reasons.len() + 1,
                    events.len()
                ));
            }
            for event in non_fault_events {
                if !event.contains("DEBUG") || event.contains("WARN") || event.contains("ERROR") {
                    return Err(format!(
                        "expected DEBUG event for non-fault cancel: {event}"
                    ));
                }
            }
            if !terminal_event.contains("WARN") || terminal_event.contains("ERROR") {
                return Err(format!(
                    "expected WARN event for terminal failure cancel: {terminal_event}"
                ));
            }
            Ok(())
        });
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod test_delivery_stall {
    use std::time::Duration;

    use super::delivery_stalled;
    use crate::utils::Instant;

    /// The stall law over a grid of admission, last-progress and observation times: expired
    /// exactly when no delivery settled for a whole deadline since the later of the frame's
    /// admission and the last progress.
    #[test]
    fn test_a_frame_expires_only_after_a_deadline_without_progress() {
        let base = Instant::now();
        let deadline = Duration::from_millis(10);
        let at = |millis: u64| base + Duration::from_millis(millis);
        for admitted in 0..30 {
            for settled in [None, Some(0), Some(5), Some(12), Some(25)] {
                for now in admitted..45 {
                    let reference = settled.map_or(admitted, |settled: u64| settled.max(admitted));
                    let expected = now.saturating_sub(reference) >= 10;
                    assert_eq!(
                        delivery_stalled(at(admitted), settled.map(at), at(now), deadline),
                        expected,
                        "admitted {admitted}, settled {settled:?}, now {now}"
                    );
                }
            }
        }
    }

    /// A frame admitted behind a long queue on a slow link never expires while deliveries
    /// keep settling within the deadline, however long the queue takes to drain.
    #[test]
    fn test_a_slow_link_that_keeps_delivering_never_expires() {
        let base = Instant::now();
        let deadline = Duration::from_millis(10);
        let at = |millis: u64| base + Duration::from_millis(millis);
        for step in 1..=100_u64 {
            let last_settled = at((step - 1) * 9);
            assert!(!delivery_stalled(
                at(0),
                Some(last_settled),
                at(step * 9),
                deadline
            ));
        }
    }
}
