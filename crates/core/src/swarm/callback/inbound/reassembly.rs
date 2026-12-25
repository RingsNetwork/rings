use rings_transport::core::pool::ChannelLane;

use super::HeldCharge;
use super::InboundLane;
use super::InboundProcessor;
use crate::chunk::ReassemblyOutcome;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::measure::Authentication;
use crate::swarm::callback::logical::Arrival;

/// Verified and admitted logical message produced when a fragment completes reassembly.
pub(super) struct ReassembledFrame {
    /// Decoded and verified outer message payload.
    pub(super) payload: crate::message::MessagePayload,
    /// Decoded inner logical message.
    pub(super) message: crate::message::Message,
    /// Target logical lane for dispatching the reassembled message.
    pub(super) lane: InboundLane,
    /// Whether the final transaction was admitted by the replay window.
    pub(super) admitted_final: bool,
}

impl InboundProcessor {
    /// Apply `chunk`, which brought `charge`, to this connection's reassembler: a first chunk's
    /// charge is held with its message, any other chunk's is dropped (#932).
    pub(super) async fn handle_chunk(
        &self,
        (peer, authentication): (Option<Did>, Authentication),
        chunk: crate::chunk::Chunk,
        charge: Option<HeldCharge>,
        carrier: Option<ChannelLane>,
    ) -> (ReassemblyOutcome<Option<HeldCharge>>, usize) {
        let now_ms = self.reassembly_clock.now_ms();
        let credit = self.carrier_credit();
        let (outcome, expired, max_message_bytes) = {
            let mut reassembler = self.reassembler.lock().await;
            let max_message_bytes = reassembler.max_message_bytes();
            let (outcome, expired) = reassembler.handle_charged_at(
                chunk,
                charge,
                (now_ms, credit),
                matches!(authentication, Authentication::Authenticated),
                carrier,
            );
            #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
            crate::simulation::observe_reassembly_pending(
                reassembler.pending_count(),
                reassembler.max_pending_messages(),
            );
            (outcome, expired, max_message_bytes)
        };
        self.record_expired_reassembly_failures(peer, expired).await;
        (outcome, max_message_bytes)
    }

    /// Decode, verify, classify, and admit a completed reassembled payload buffer.
    pub(super) async fn complete_reassembled_payload(
        &self,
        (peer, authentication): (Option<Did>, Authentication),
        bytes: &[u8],
        carrier: Option<ChannelLane>,
        max_message_bytes: usize,
    ) -> Result<ReassembledFrame> {
        let (payload, uncompressed_wire_bytes) = self
            .decode_verified_payload(peer, authentication, bytes, max_message_bytes)
            .await?;
        if uncompressed_wire_bytes > max_message_bytes {
            self.record_receive_failure(peer, authentication).await;
            return Err(Error::InvalidChunkMessage);
        }
        let message = match payload.transaction.data::<crate::message::Message>() {
            Ok(message) => message,
            Err(error) => {
                self.record_receive_failure(peer, authentication).await;
                return Err(error);
            }
        };
        let kind = crate::message::MessageKind::from_message(&message);
        if let Err(error) = payload
            .relay
            .validate_signaling_path(kind.carries_signaling_path())
        {
            self.record_receive_failure(peer, authentication).await;
            return Err(error);
        }
        let lane = InboundLane::from_kind(kind);
        // Every fragment took credit on the lane it arrived on, which must match the lane of the
        // message it carries (one lane per class).
        if !lane.admits_carrier(carrier) {
            self.record_receive_failure(peer, authentication).await;
            return Err(Error::InboundLaneMismatch);
        }
        // Fragment frames are sub-signature transport framing (#1368). The verified original
        // transaction is admitted here once, before entering its logical lane.
        let payload = self
            .accept_verified_logical_message(peer, authentication, payload)
            .await?;
        let arrival = Arrival {
            peer,
            authentication,
        };
        let admitted_final = self
            .admit_final_transaction(&payload, &message, lane, arrival)
            .await?;
        Ok(ReassembledFrame {
            payload,
            message,
            lane,
            admitted_final,
        })
    }

    /// The credit this connection's peer holds unused on each carrier, for the rate floor of
    /// its open messages (load-bounds paper, Def. 7): read before the reassembler is locked, so
    /// no transport lock is taken under it; none before a connection attempt is bound.
    fn carrier_credit(&self) -> impl Fn(Option<ChannelLane>) -> u64 {
        let credit = self
            .pending_attempt()
            .map(|attempt| self.logical.transport.peer_unused_credit(attempt))
            .unwrap_or_default();
        move |carrier| {
            carrier
                .and_then(|lane| credit.get(usize::from(lane.index())).copied())
                .unwrap_or(0)
        }
    }

    /// Sweep expired incomplete reassemblies at `now_ms` and charge receive failures to the peer.
    pub(super) async fn remove_expired_reassembly_at(&self, now_ms: u128) {
        let credit = self.carrier_credit();
        let expired = self.reassembler.lock().await.sweep_at(now_ms, credit);
        self.record_expired_reassembly_failures(None, expired).await;
    }

    /// Record `count` authenticated receive failures for expired incomplete reassemblies.
    async fn record_expired_reassembly_failures(&self, fallback_peer: Option<Did>, count: usize) {
        if count == 0 {
            return;
        }
        let peer = self
            .pending_attempt()
            .map(|attempt| attempt.peer())
            .or(fallback_peer);
        let Some(peer) = peer else {
            tracing::warn!(
                expired_messages = count,
                "expired incomplete reassemblies had no authenticated peer"
            );
            return;
        };
        // Pre: `count` includes only pending entries marked peer-attributable at
        // authenticated ingress, and one reassembler serves one connection peer.
        for _ in 0..count {
            self.record_receive_failure(Some(peer), Authentication::Authenticated)
                .await;
        }
    }
}

/// The reassembler's own state, which the inbound actor tends whether or not it holds the
/// transport bound.
impl<L> InboundProcessor<L> {
    /// Return whether the reassembler currently holds any incomplete messages.
    pub(super) async fn has_pending_reassembly(&self) -> bool {
        self.reassembler.lock().await.has_pending()
    }

    /// Prepare pending reassembly state for connection close, returning whether any remains.
    pub(super) async fn prepare_reassembly_for_close(&self) -> bool {
        self.reassembler.lock().await.prepare_for_close()
    }

    /// Discard pending reassembly state after the close cleanup timer fails to arm.
    pub(super) async fn discard_reassembly_after_close_timer_failure(&self) {
        self.reassembler
            .lock()
            .await
            .discard_after_close_timer_failure();
    }
}
