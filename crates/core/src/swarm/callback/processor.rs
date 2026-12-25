use std::sync::Arc;
use std::sync::Mutex;

use futures::lock::Mutex as FuturesMutex;

use super::inbound;
use super::logical::Arrival;
use super::pre_admission::PreAdmissionHold;
use super::HeldInboundFrame;
use super::InboundGate;
use super::InboundLane;
use super::InboundProcessor;
use super::PreparedInboundFrame;
use super::WeakLogical;
use crate::chunk::MessageReassembler;
use crate::delegation::DelegatorAuthorization;
use crate::dht::Did;
use crate::measure::Authentication;
use crate::message::LinkWindows;
use crate::message::Message;
use crate::message::MessageKind;
use crate::message::MessagePayload;
use crate::message::PacketSlots;
use crate::message::ReplayWindow;
use crate::swarm::session_link::DelegationLessor;
use crate::swarm::transport::PendingConnectionAttempt;
use crate::swarm::transport::SwarmTransport;
use crate::utils::SharedClock;

/// Log diagnostic details when an inbound message fails cryptographic verification or has expired.
fn log_inbound_verification_failure(
    peer: Option<Did>,
    payload: &MessagePayload,
    wire_bytes: usize,
) {
    let message_kind = MessageKind::from_wire(&payload.transaction.data)
        .ok()
        .map(MessageKind::as_str);
    tracing::error!(
        target: "rings_core::swarm::callback",
        peer = ?peer,
        tx_id = %payload.transaction.tx_id,
        destination = %payload.transaction.destination,
        message_kind,
        data_bytes = payload.transaction.data.len(),
        wire_bytes,
        "inbound message verification failed or expired"
    );
}

impl InboundProcessor<WeakLogical> {
    /// The connection stage of one connection over `transport`, as the connection keeps it
    /// (the release law of [`WeakLogical`]), judging reassembly timeouts by `reassembly_clock`,
    /// with no connection attempt bound yet and empty holds.
    pub(super) fn new(transport: &Arc<SwarmTransport>, reassembly_clock: SharedClock) -> Self {
        let reassembler = MessageReassembler::with_limits(transport.reassembly_limits());
        Self {
            logical: WeakLogical::new(transport),
            reassembler: Arc::new(FuturesMutex::new(reassembler)),
            reassembly_clock,
            pending_attempt: Arc::new(Mutex::new(None)),
            pre_admission: Arc::new(Mutex::new(PreAdmissionHold::new(inbound::peer_capacity()))),
            session_link: Arc::new(Mutex::new(DelegationLessor::new())),
            link_windows: Arc::new(FuturesMutex::new(LinkWindows::new())),
        }
    }

    /// This stage bound to its transport for one event: `None` once the transport is gone.
    ///
    /// ```text
    ///   upgrade : Stage WeakLogical → Option (Stage LogicalInbound)
    ///   upgrade = traverse WeakLogical::upgrade      the per-connection state is shared, not copied
    /// ```
    pub(super) fn upgrade(&self) -> Option<InboundProcessor> {
        Some(InboundProcessor {
            logical: self.logical.upgrade()?,
            reassembler: Arc::clone(&self.reassembler),
            reassembly_clock: self.reassembly_clock.clone(),
            pending_attempt: Arc::clone(&self.pending_attempt),
            pre_admission: Arc::clone(&self.pre_admission),
            session_link: Arc::clone(&self.session_link),
            link_windows: Arc::clone(&self.link_windows),
        })
    }
}

impl InboundProcessor {
    /// Commit the replay and origin-quota admission of a transaction addressed to this node in
    /// the window its classification selects (#1081; durable-records, Law Window by
    /// classification): this connection's volatile window for a link-local transaction
    /// (Application traffic of a namespace that delegated its replay, from the authenticated
    /// neighbour that originated it), the durable window for every other transaction, whose new
    /// streams are charged to the connection slot `arrival` names (#907). A link window is
    /// volatile and spans one link generation, so it holds nothing to account.
    pub(super) async fn admit_final_transaction(
        &self,
        payload: &MessagePayload,
        message: &Message,
        lane: InboundLane,
        arrival: Arrival,
    ) -> crate::error::Result<bool> {
        let class = lane.class();
        let edge = arrival.edge_relation(payload);
        match ReplayWindow::select(class, edge, || self.logical.delegates_replay(message)) {
            ReplayWindow::Durable => {
                self.logical
                    .admit_final_transaction(payload, message, lane, arrival)
                    .await
            }
            ReplayWindow::Link => {
                self.logical
                    .admit_link_transaction(&self.link_windows, payload, message, lane, arrival)
                    .await
            }
        }
    }

    /// The authentication of `peer` as of now: authenticated iff it is the peer of the
    /// handshake this callback is bound to and that handshake's generation is still active.
    /// An unparsable peer is unauthenticated.
    pub(super) fn authentication_of(&self, peer: Option<Did>) -> Authentication {
        let (Some(peer), Some(attempt)) = (peer, self.pending_attempt()) else {
            return Authentication::Unauthenticated;
        };
        if attempt.is_with(peer) && self.logical.transport.is_active_connection_attempt(attempt) {
            Authentication::Authenticated
        } else {
            Authentication::Unauthenticated
        }
    }

    /// Charge `peer` one receive failure under its authentication as of now.
    pub(super) async fn record_receive_failure_now(&self, peer: Option<Did>) {
        let authentication = self.authentication_of(peer);
        self.record_receive_failure(peer, authentication).await;
    }

    /// Charge `peer`, if it parsed, one receive failure under `authentication`.
    pub(super) async fn record_receive_failure(
        &self,
        peer: Option<Did>,
        authentication: Authentication,
    ) {
        if let Some(peer) = peer {
            self.logical
                .transport
                .record_peer_message_receive_failed(peer, authentication)
                .await;
        }
    }
}

/// A connection's own state, which either form of its stage reads alike.
impl<L> InboundProcessor<L> {
    /// The instant every link step is judged at: the inbound clock, so a test can drive lease
    /// and delegation expiry deterministically.
    pub(super) fn now_ms(&self) -> u128 {
        self.reassembly_clock.now_ms()
    }

    /// The receiving end of this connection's delegation references.
    ///
    /// Lock law: held for one pure step and never across a suspension point; a poisoned lock
    /// still guards a well-formed state, since no step panics between two writes.
    pub(super) fn session_link(&self) -> std::sync::MutexGuard<'_, DelegationLessor> {
        self.session_link
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Acquire the mutex guarding this connection's pre-admission frame hold.
    pub(super) fn pre_admission(
        &self,
    ) -> std::sync::MutexGuard<'_, PreAdmissionHold<HeldInboundFrame>> {
        self.pre_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Forget every frame held for a handshake that will never be admitted.
    pub(super) fn discard_pre_admission_hold(&self) {
        let discarded = self.pre_admission().discard();
        if discarded > 0 {
            tracing::debug!("discarded {discarded} frames held for a cancelled pending connection");
        }
    }

    /// Return the pending connection attempt bound to this processor, if any.
    pub(super) fn pending_attempt(&self) -> Option<PendingConnectionAttempt> {
        *self
            .pending_attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Bind the pending connection attempt associated with this processor.
    pub(super) fn set_pending_attempt(&self, attempt: PendingConnectionAttempt) {
        *self
            .pending_attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(attempt);
    }
}

impl InboundProcessor {
    /// Evaluate whether inbound frames from `peer` are admitted, held, superseded, or refused.
    pub(super) async fn pending_connection_gate(
        &self,
        peer: Option<Did>,
    ) -> crate::error::Result<InboundGate> {
        let Some(attempt) = self.pending_attempt() else {
            return Ok(InboundGate::Admitted);
        };
        let Some(peer) = peer else {
            tracing::warn!(
                "ignoring message from unparsable peer; pending attempt belongs to {}",
                attempt.peer()
            );
            return Ok(InboundGate::Refused);
        };
        if !attempt.is_with(peer) {
            tracing::warn!(
                "ignoring message from {peer}; pending attempt belongs to {}",
                attempt.peer()
            );
            self.logical
                .transport
                .cancel_unadmitted_connection(attempt)
                .await?;
            self.discard_pre_admission_hold();
            return Ok(InboundGate::Refused);
        }
        if self.logical.transport.is_active_connection_attempt(attempt) {
            Ok(InboundGate::Admitted)
        } else if self
            .logical
            .transport
            .is_current_connection_attempt(attempt)?
        {
            Ok(InboundGate::Unadmitted)
        } else {
            Ok(InboundGate::Superseded)
        }
    }

    /// Whether a frame from `peer` may be dispatched now: the gate judged as of this instant,
    /// with an unadmitted or refused frame both answering no.
    pub(super) async fn pending_connection_admits(
        &self,
        peer: Option<Did>,
    ) -> crate::error::Result<bool> {
        Ok(self.pending_connection_gate(peer).await? == InboundGate::Admitted)
    }

    /// Whether the handshake bound to this callback, if any, has been admitted by now.
    pub(super) fn pending_attempt_admitted(&self) -> bool {
        self.pending_attempt()
            .is_none_or(|attempt| self.logical.transport.is_active_connection_attempt(attempt))
    }

    /// Decode `msg` within `max_uncompressed_wire_bytes` and verify its transaction and payload signatures.
    pub(super) async fn decode_verified_payload(
        &self,
        peer: Option<Did>,
        authentication: Authentication,
        msg: &[u8],
        max_uncompressed_wire_bytes: usize,
    ) -> crate::error::Result<(MessagePayload, usize)> {
        let bound_attempt = peer.and_then(|did| self.pending_attempt().filter(|a| a.is_with(did)));
        let (mut payload, uncompressed_bytes) =
            match MessagePayload::from_wire_on_link_with_max_uncompressed_len(
                msg,
                max_uncompressed_wire_bytes,
                bound_attempt.map(PendingConnectionAttempt::peer),
            ) {
                Ok(decoded) => decoded,
                Err(e) => {
                    self.record_receive_failure(peer, authentication).await;
                    return Err(e);
                }
            };
        let mut precomputed_signed_hash = None;
        if let Some(attempt) = bound_attempt {
            let bound_peer = attempt.peer();
            if payload.last_hop_signer() != bound_peer {
                self.record_receive_failure(peer, authentication).await;
                return Err(crate::error::Error::InvalidMessage(format!(
                    "inbound link hop signer {} does not match bound peer {bound_peer}",
                    payload.last_hop_signer()
                )));
            }
            if let Some(keys) = self.logical.transport.link_keys.session(attempt) {
                precomputed_signed_hash =
                    payload.authenticate_link_mac(self.logical.transport.network_id, &keys);
            }
        }
        let network_id = self.logical.transport.network_id;
        let now_ms = self.now_ms();
        let full_slots = payload.full_verification_slots();
        if !payload.verify_transaction_and_payload_with_hash_under_at(
            network_id,
            now_ms,
            full_slots,
            precomputed_signed_hash,
        ) {
            log_inbound_verification_failure(peer, &payload, uncompressed_bytes);
            if !super::inner::origin_expired_in_flight(network_id, &payload, now_ms) {
                self.record_receive_failure(peer, authentication).await;
            }
            return Err(crate::error::Error::InvalidMessage(
                "message verification failed or message expired".to_string(),
            ));
        }
        Ok((payload, uncompressed_bytes))
    }

    /// Re-check liveness of a previously verified payload against the current clock.
    pub(super) async fn validate_preverified_payload(
        &self,
        peer: Option<Did>,
        authentication: Authentication,
        payload: &MessagePayload,
    ) -> crate::error::Result<()> {
        let now_ms = self.now_ms();
        if !payload.transaction.verification.is_live_at(now_ms)
            || payload
                .forwarder
                .as_ref()
                .is_some_and(|forwarder| !forwarder.is_live_at(now_ms))
        {
            self.record_receive_failure(peer, authentication).await;
            return Err(crate::error::Error::InvalidMessage(
                "message expired after transport admission".to_string(),
            ));
        }
        Ok(())
    }

    /// Re-validate liveness of `payload` and record its useful byte count as received from `peer`.
    pub(super) async fn accept_verified_logical_message(
        &self,
        peer: Option<Did>,
        authentication: Authentication,
        payload: MessagePayload,
    ) -> crate::error::Result<MessagePayload> {
        self.validate_preverified_payload(peer, authentication, &payload)
            .await?;
        let useful_bytes = u64::try_from(payload.transaction.data.len())
            .map_err(|_| crate::error::Error::MessageSizeOverflow)?;
        if let (Some(peer), Some(attempt)) = (peer, self.pending_attempt()) {
            if attempt.is_with(peer) {
                self.logical
                    .transport
                    .record_peer_message_received(attempt, authentication, useful_bytes)
                    .await;
            }
        }
        Ok(payload)
    }
}

/// Verify one resolved frame of `wire_bytes` bytes and decode the message it carries, refusing
/// a carrier whose recorded path does not match the message.
///
/// The payload is self-contained by now: whether a delegation slot travelled inline or by
/// reference, this is the verification it always was.
pub(super) fn prepare_resolved_frame(
    network_id: u32,
    now_ms: u128,
    peer: Option<Did>,
    payload: MessagePayload,
    wire_bytes: usize,
    authorization: PacketSlots<DelegatorAuthorization>,
    precomputed_signed_hash: Option<[u8; 32]>,
) -> crate::error::Result<PreparedInboundFrame> {
    let Some(witnesses) = payload.verify_transaction_and_payload_with_hash_under_at_witnesses(
        network_id,
        now_ms,
        authorization,
        precomputed_signed_hash,
    ) else {
        log_inbound_verification_failure(peer, &payload, wire_bytes);
        return Err(crate::error::Error::InvalidMessage(
            "message verification failed or message expired".to_string(),
        ));
    };
    let message = payload.transaction.data::<Message>()?;
    let kind = MessageKind::from_message(&message);
    // A path is carried exactly by connect signaling, and a carried path names no node twice
    // (#947); anything else is refused before any handler sees it.
    payload
        .relay
        .validate_signaling_path(kind.carries_signaling_path())?;
    let lane = InboundLane::from_kind(kind);
    Ok(PreparedInboundFrame {
        payload,
        message,
        lane,
        witnesses,
    })
}

#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(crate) fn prepare_transport_frame_lane_for_test(
    network_id: u32,
    bytes: &[u8],
) -> crate::error::Result<InboundLane> {
    let (payload, uncompressed_bytes) = MessagePayload::from_wire_with_uncompressed_len(bytes)?;
    let authorization = payload.full_verification_slots();
    prepare_resolved_frame(
        network_id,
        crate::utils::get_epoch_ms(),
        None,
        payload,
        uncompressed_bytes,
        authorization,
        None,
    )
    .map(|prepared| prepared.lane)
}
