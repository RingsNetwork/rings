//! Synchronous, non-blocking application send admission (`Swarm::try_send_*`) backed directly by
//! [`OutboundSchedulers`](super::super::outbound::OutboundSchedulers) capacity.
//!
//! Callers holding synchronous protocol transition gates (`#1231`) cannot `.await` network I/O or
//! durable sequence commits inline, yet originating a signed [`MessagePayload`] requires reserving
//! a durable sender sequence (`TransactionReplay::reserve`, `#916`) before signing so a restart
//! never re-signs a sequence (`Fork`).
//!
//! [`SwarmTransport::try_send_application`] bridges both invariants without introducing a second
//! quota or outbox layer:
//! 1. Verifies an active async runtime (`Spawner::current`) before claiming any resource.
//! 2. Synchronously resolves the route (`origination` or direct hop) and checks connection
//!    readiness on `hop.peer`.
//! 3. Synchronously reserves `(1 transfer, bytes)` in `OutboundSchedulers` for `hop.peer` via
//!    `reserve_now`, failing immediately on per-peer or global outbound backpressure.
//! 4. Enqueues the reserved transfer onto a per-`destination` FIFO origination lane that assigns
//!    monotone durable sequences in call order, signs and frames the payload, submits it to
//!    `hop.peer`'s outbound worker, and hands first-frame admission watching to
//!    [`AdmissionWatcher`](super::AdmissionWatcher).

use std::collections::HashMap;
use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use futures::FutureExt;

use super::first_frame::first_frame_deadline;
use super::transfer_demand;
use super::ChunkSendPermit;
use super::DetachedAdmission;
use super::DetachedAdmissionOnDrop;
use super::EnqueuedDetached;
use super::OutboundCompletion;
use super::OutboundMessageKind;
use super::OutboundSendLog;
use super::OutboundTransferProperties;
use super::OutboundTransferRoute;
use super::OversizedPayloadLog;
use super::PreparedOutboundTransfer;
use super::SendCompletionOutcome;
use super::SwarmTransport;
use super::TransferCapacityPermit;
use crate::chunk::WireReserves;
use crate::consts::MAX_PAYLOAD_ENVELOPE_OVERHEAD;
use crate::consts::TRANSPORT_MAX_SIZE;
use crate::delegation::DelegateeKey;
use crate::dht::delivery::NextHop;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::message::Message;
use crate::message::MessageCategory;
use crate::message::MessagePayload;
use crate::message::MessageSigner;
use crate::swarm::application::ApplicationData;
use crate::swarm::transport::AdmittedConnection;
use crate::utils::sleep;

/// Exact upper bound on `Message::App` inner framing bytes around `(proto.extra_weight(), payload)`:
/// `1` (`Message` variant) + `3` (`ProtocolId` tag + varint) + `4` (`payload` varint up to 60 MB).
const MAX_APP_MESSAGE_INNER_FRAMING_BYTES: usize = 8;

/// One synchronously admitted application send awaiting FIFO durable sequence assignment.
struct PendingAppOriginate {
    /// Application message to sign and transmit.
    msg: Message,
    /// Final logical destination DID.
    destination: Did,
    /// Synchronously selected first hop and route stage.
    hop: NextHop,
    /// Optional reply-via hint snapshot from origination.
    reply_via: Option<Did>,
    /// Optional caller-pinned session [`DelegateeKey`] binding `origin_delegatee` to payload content.
    pinned_delegatee: Option<DelegateeKey>,
    /// Admitted connection generation on `hop.peer` verified at admission time.
    admitted: AdmittedConnection,
    /// Pre-reserved per-peer and global outbound capacity permit for `hop.peer`.
    capacity_permit: TransferCapacityPermit,
}

/// Per-destination FIFO origination queues for [`SwarmTransport::try_send_application`].
#[derive(Default)]
pub(crate) struct AppOriginator {
    /// Active per-destination FIFO queues; entries are removed as soon as their queue drains.
    lanes: Mutex<HashMap<Did, VecDeque<PendingAppOriginate>>>,
}

impl AppOriginator {
    /// Locks the per-destination lane map, recovering safely on poison.
    fn lock_lanes(&self) -> MutexGuard<'_, HashMap<Did, VecDeque<PendingAppOriginate>>> {
        self.lanes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Clears all pending originations (dropping their [`TransferCapacityPermit`]s immediately).
    pub(crate) fn clear(&self) {
        self.lock_lanes().clear();
    }
}

/// RAII guard removing `destination`'s origination lane (and dropping any remaining permits) if
/// its runtime task is cancelled mid-await.
struct DestinationLaneGuard {
    /// Owning swarm transport.
    transport: Arc<SwarmTransport>,
    /// Destination key of the guarded lane.
    destination: Did,
    /// Disarmed once the lane exits cleanly on empty.
    armed: bool,
}

impl Drop for DestinationLaneGuard {
    fn drop(&mut self) {
        if self.armed {
            self.transport
                .app_originator
                .lock_lanes()
                .remove(&self.destination);
        }
    }
}

impl SwarmTransport {
    /// Synchronously admit an application send toward `destination` (routed via Chord when
    /// `direct_hop` is `None`, or pinned to `direct_hop` when `Some`) without `.await`ing I/O.
    pub(crate) fn try_send_application(
        self: &Arc<Self>,
        data: ApplicationData,
        destination: Did,
        direct_hop: Option<Did>,
    ) -> Result<()> {
        self.try_send_application_with_delegatee(data, destination, direct_hop, None)
    }

    /// [`Self::try_send_application`] signing with an optional caller-pinned `DelegateeKey` so
    /// off-gate protocol replies (`"e2e"` `ReplyHandshake`) bind `origin_delegatee` without
    /// `.await`ing inside `transition_gate` (R2-05).
    pub(crate) fn try_send_application_with_delegatee(
        self: &Arc<Self>,
        data: ApplicationData,
        destination: Did,
        direct_hop: Option<Did>,
        pinned_delegatee: Option<DelegateeKey>,
    ) -> Result<()> {
        let spawner = rings_runtime::Spawner::current()
            .map_err(|_| Error::OutboundSchedulerRuntimeUnavailable)?;

        let app = data.as_app();
        let body_bytes = MAX_APP_MESSAGE_INNER_FRAMING_BYTES
            .saturating_add(app.proto.extra_weight())
            .saturating_add(app.payload.len());
        let estimated_wire_bytes = body_bytes
            .saturating_add(MAX_PAYLOAD_ENVELOPE_OVERHEAD)
            .saturating_add(1);
        if estimated_wire_bytes > TRANSPORT_MAX_SIZE {
            return Err(Error::MessageTooLarge(estimated_wire_bytes));
        }

        let (hop, reply_via) = match direct_hop {
            Some(peer) => (
                NextHop::toward(peer),
                self.dht
                    .reply_via(|candidate| self.get_connection(candidate).is_some())?,
            ),
            None => {
                let origination = self.dht.origination(destination, |candidate| {
                    self.get_connection(candidate).is_some()
                })?;
                let hop = origination
                    .hop
                    .ok_or(Error::RelayDestinationUnreachable { destination })?;
                (hop, origination.reply_via)
            }
        };

        let next_hop = hop.peer;
        let admitted = self
            .admitted_send_connection(next_hop)?
            .ok_or(Error::SwarmMissDidInTable(next_hop))?;
        admitted
            .connection()
            .readiness()
            .ensure_can_make_progress()?;

        let demand = transfer_demand(OutboundMessageKind::App, estimated_wire_bytes);
        let capacity_permit = self.outbound_schedulers.reserve_now(next_hop, demand)?;

        let item = PendingAppOriginate {
            msg: Message::from(data),
            destination,
            hop,
            reply_via,
            pinned_delegatee,
            admitted,
            capacity_permit,
        };

        let spawn_lane = {
            let mut lanes = self.app_originator.lock_lanes();
            if let Some(queue) = lanes.get_mut(&destination) {
                queue.push_back(item);
                false
            } else {
                let mut queue = VecDeque::new();
                queue.push_back(item);
                lanes.insert(destination, queue);
                true
            }
        };

        if spawn_lane {
            let transport = Arc::clone(self);
            spawner.spawn(async move {
                drain_destination_lane(transport, destination).await;
            });
        }

        Ok(())
    }

    /// Originates, frames, submits, and watches one pre-admitted [`PendingAppOriginate`].
    async fn originate_and_submit_pending(&self, item: PendingAppOriginate) -> Result<()> {
        let PendingAppOriginate {
            msg,
            destination,
            hop,
            reply_via,
            pinned_delegatee,
            admitted,
            capacity_permit,
        } = item;
        let next_hop = hop.peer;
        admitted.ensure_current()?;

        let sequence = *self
            .reserve_transaction_sequences(
                destination,
                MessageCategory::Application,
                NonZeroU64::MIN,
            )
            .await?
            .start();
        let payload = match pinned_delegatee.as_ref() {
            Some(delegatee) => {
                let signer = MessageSigner::new(delegatee, self.network_id);
                MessagePayload::new_send_with_sequence(
                    msg,
                    signer,
                    hop,
                    destination,
                    sequence,
                    reply_via,
                )?
            }
            None => {
                let signer = self.message_signer();
                MessagePayload::new_send_with_sequence(
                    msg,
                    signer.by_ref(),
                    hop,
                    destination,
                    sequence,
                    reply_via,
                )?
            }
        };

        let wire_bytes = payload.wire_size()?;
        if wire_bytes > TRANSPORT_MAX_SIZE {
            super::log_oversized_payload(OversizedPayloadLog {
                local: self.dht.did,
                next_hop,
                destination: payload.transaction.destination,
                relay_destination: payload.relay.destination,
                tx_id: payload.transaction.tx_id,
                message_kind: OutboundMessageKind::App.as_str(),
                bytes: wire_bytes,
                max_bytes: TRANSPORT_MAX_SIZE,
            });
            return Err(Error::MessageTooLarge(wire_bytes));
        }

        let useful_bytes = u64::try_from(payload.transaction.data.len())
            .map_err(|_| Error::MessageSizeOverflow)?;
        let tx_id = payload.transaction.tx_id;
        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
        crate::simulation::record_outbound_submission(tx_id);

        let Some(handle) =
            admitted.with_current_connection(|_| self.outbound_schedulers.handle(next_hop))?
        else {
            return Ok(());
        };
        let handle = handle?;
        let max_message_size = admitted.connection().max_message_size();
        let Some(plan) = WireReserves::PRODUCTION.plan(wire_bytes, max_message_size) else {
            return Err(Error::PeerMaxMessageSizeTooSmall(max_message_size));
        };
        admitted.ensure_current()?;

        let admission = DetachedAdmission::new();
        let framed = self.frame_outbound_transfer(
            OutboundTransferRoute::new(
                MessageCategory::Application,
                next_hop,
                admitted.clone(),
                ChunkSendPermit::Always,
            ),
            payload,
            plan,
            OutboundTransferProperties {
                useful_bytes,
                completion: OutboundCompletion::Detached,
                stop: admission.stop_token(),
                detached_admission: Some(admission.clone()),
            },
        )?;

        let prepared = PreparedOutboundTransfer {
            admitted,
            handle: handle.clone(),
            transfer: framed.transfer,
            capacity_permit,
            receiver: framed.receiver,
            log: OutboundSendLog {
                origin: self.dht.did,
                next_hop,
                destination,
                relay_destination: destination,
                tx_id,
                message_kind: OutboundMessageKind::App.as_str(),
                category: MessageCategory::Application,
                starts_successor_lookup: false,
                observes_message: true,
                completion: OutboundCompletion::Detached,
            },
        };

        let timeout_budget = first_frame_deadline();
        let deadline = Box::pin(sleep(timeout_budget).fuse());
        let enqueued = EnqueuedDetached {
            peer: next_hop,
            timeout_budget,
            submitted: self.submit_prepared(prepared),
            cancel_on_drop: DetachedAdmissionOnDrop::new(admission, handle),
        };

        let local = self.dht.did;
        self.admission_watcher
            .watch(Box::pin(async move {
                match enqueued.await_admission(deadline).await {
                    Ok(SendCompletionOutcome::Succeeded | SendCompletionOutcome::Cancelled) => {}
                    Err(error) => {
                        tracing::warn!(
                            local = %local,
                            peer = %next_hop,
                            error = ?error,
                            "transport backpressure: a queued application payload was dropped before \
                             its first frame was admitted"
                        );
                    }
                }
            }))
            .await;

        Ok(())
    }
}

/// Drains `destination`'s FIFO origination queue until empty.
async fn drain_destination_lane(transport: Arc<SwarmTransport>, destination: Did) {
    let mut guard = DestinationLaneGuard {
        transport: Arc::clone(&transport),
        destination,
        armed: true,
    };

    loop {
        let next = {
            let mut lanes = transport.app_originator.lock_lanes();
            match lanes.get_mut(&destination).and_then(VecDeque::pop_front) {
                Some(item) => item,
                None => {
                    lanes.remove(&destination);
                    guard.armed = false;
                    return;
                }
            }
        };

        if let Err(error) = transport.originate_and_submit_pending(next).await {
            tracing::debug!(
                local = %transport.dht.did,
                %destination,
                ?error,
                "try_send_application origination ended before submission"
            );
        }
    }
}

#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
mod tests {
    use bytes::Bytes;

    use crate::ecc::SecretKey;
    use crate::error::Error;
    use crate::message::AppMessage;
    use crate::message::ProtocolId;
    use crate::swarm::application::ApplicationData;
    use crate::swarm::application::ApplicationDelivery;
    use crate::swarm::transport::outbound::OUTBOUND_DATA_TRANSFER_CAPACITY;
    use crate::tests::default::prepare_node;
    use crate::tests::manually_establish_connection;

    async fn await_admitted(a: &crate::swarm::Swarm, b: &crate::swarm::Swarm) {
        while !a.is_peer_admitted(b.did()).unwrap_or(false)
            || !b.is_peer_admitted(a.did()).unwrap_or(false)
        {
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn test_try_send_app_without_runtime_claims_no_capacity() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (node1, node2) = rt.block_on(async {
            let n1 = prepare_node(SecretKey::random()).await;
            let n2 = prepare_node(SecretKey::random()).await;
            manually_establish_connection(&n1.swarm, &n2.swarm).await;
            await_admitted(&n1.swarm, &n2.swarm).await;
            while n1
                .swarm
                .transport
                .outbound_admitted_transfer_total_for_test()
                != 0
            {
                tokio::task::yield_now().await;
            }
            (n1, n2)
        });
        let peer = node2.did();

        let err = std::thread::scope(|s| {
            s.spawn(|| {
                node1
                    .swarm
                    .try_send_app(AppMessage::raw(Bytes::from_static(b"no-rt")), peer)
            })
            .join()
            .expect("thread")
        });
        assert!(matches!(
            err,
            Err(Error::OutboundSchedulerRuntimeUnavailable)
        ));
        assert!(node1.swarm.transport.app_originator.lock_lanes().is_empty());
        assert_eq!(
            node1
                .swarm
                .transport
                .outbound_admitted_transfer_total_for_test(),
            0
        );
    }

    #[tokio::test]
    async fn test_try_send_app_bounds_stalled_peer_without_blocking_healthy_peer_and_keeps_fifo() {
        struct ResumeOnDrop<'a>(&'a crate::swarm::transport::SwarmTransport, crate::dht::Did);
        impl Drop for ResumeOnDrop<'_> {
            fn drop(&mut self) {
                self.0.resume_outbound_worker_for_test(self.1);
            }
        }

        let _deadline_hold = super::super::first_frame::hold_first_frame_deadlines_for_test();
        let sender = prepare_node(SecretKey::random()).await;
        let stalled = prepare_node(SecretKey::random()).await;
        let healthy = prepare_node(SecretKey::random()).await;
        let stalled_inbox = stalled.swarm.application_inbox().expect("stalled inbox");
        let healthy_inbox = healthy.swarm.application_inbox().expect("healthy inbox");

        manually_establish_connection(&sender.swarm, &stalled.swarm).await;
        manually_establish_connection(&sender.swarm, &healthy.swarm).await;
        await_admitted(&sender.swarm, &stalled.swarm).await;
        await_admitted(&sender.swarm, &healthy.swarm).await;

        sender
            .swarm
            .transport
            .pause_outbound_worker_for_test(stalled.did());
        let paused = ResumeOnDrop(&sender.swarm.transport, stalled.did());

        for idx in 0..OUTBOUND_DATA_TRANSFER_CAPACITY {
            let body = Bytes::from(format!("msg-{idx}"));
            sender
                .swarm
                .try_send_app(
                    AppMessage::new(ProtocolId::from_namespace("fifo").expect("ns"), body),
                    stalled.did(),
                )
                .expect("within per-peer outbound transfer capacity");
        }

        let overflow = sender
            .swarm
            .try_send_message(ApplicationData::custom(b"overflow"), stalled.did());
        assert!(
            matches!(
                overflow,
                Err(Error::OutboundTransferCapacityExceeded { .. })
            ),
            "expected OutboundTransferCapacityExceeded, got {overflow:?}"
        );

        // Healthy peer remains completely unaffected while stalled peer is saturated!
        sender
            .swarm
            .try_send_app(
                AppMessage::new(
                    ProtocolId::from_namespace("fifo").expect("ns"),
                    Bytes::from_static(b"healthy-fast"),
                ),
                healthy.did(),
            )
            .expect("healthy peer must succeed immediately");

        let delivered_healthy = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Some(ApplicationDelivery::Message(msg)) = healthy_inbox.next().await {
                    break msg.data.into_app().payload;
                }
            }
        })
        .await
        .expect("healthy peer delivery");
        assert_eq!(delivered_healthy, Bytes::from_static(b"healthy-fast"));

        // Resume stalled peer and verify strict FIFO delivery order across the first messages!
        drop(paused);
        let mut received = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while received.len() < 8 {
                if let Some(ApplicationDelivery::Message(msg)) = stalled_inbox.next().await {
                    received.push(msg.data.into_app().payload);
                }
            }
        })
        .await
        .expect("stalled peer FIFO drain");

        let expected: Vec<Bytes> = (0..8).map(|i| Bytes::from(format!("msg-{i}"))).collect();
        assert_eq!(received, expected);
    }

    /// Synchronous envelope-headroom witness (`F-10`): a payload whose raw body fits under
    /// `TRANSPORT_MAX_SIZE` (`59_999_500 <= 60_000_000`) but whose worst-case framed envelope
    /// exceeds `TRANSPORT_MAX_SIZE` is rejected synchronously by `try_send_application` with
    /// `Error::MessageTooLarge`, before enqueueing onto `AppOriginator` or consuming a durable
    /// transaction sequence, so a subsequent valid send still starts cleanly at sequence `0`.
    #[tokio::test]
    async fn try_send_application_rejects_near_ceiling_payload_before_sequence_reservation() {
        let _deadline_hold = super::super::first_frame::hold_first_frame_deadlines_for_test();
        let sender = prepare_node(SecretKey::random()).await;
        let receiver = prepare_node(SecretKey::random()).await;
        let inbox = receiver.swarm.application_inbox().expect("receiver inbox");
        manually_establish_connection(&sender.swarm, &receiver.swarm).await;
        await_admitted(&sender.swarm, &receiver.swarm).await;

        let near_ceiling = Bytes::from(vec![0x5Au8; super::TRANSPORT_MAX_SIZE - 500]);
        let rejected = sender.swarm.try_send_app(
            AppMessage::new(ProtocolId::E2E, near_ceiling),
            receiver.did(),
        );
        assert!(
            matches!(rejected, Err(Error::MessageTooLarge(_))),
            "expected synchronous MessageTooLarge, got {rejected:?}"
        );

        sender
            .swarm
            .try_send_app(
                AppMessage::new(ProtocolId::E2E, Bytes::from_static(b"after-reject")),
                receiver.did(),
            )
            .expect("valid follow-up send succeeds");
        let delivered = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Some(ApplicationDelivery::Message(msg)) = inbox.next().await {
                    break msg.data.into_app().payload;
                }
            }
        })
        .await
        .expect("follow-up payload delivered");
        assert_eq!(delivered, Bytes::from_static(b"after-reject"));
    }
}
