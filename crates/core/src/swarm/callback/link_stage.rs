//! The link stage of one inbound connection: the first thing a frame from the transport meets.
//!
//! A frame is a payload, whose delegation slots may be references that this connection's
//! [`DelegationLessor`](crate::swarm::session_link::DelegationLessor) resolves, or a
//! link-control frame, which grants or withdraws such a reference. This module is the
//! imperative shell around that pure state: it reads the inbound clock, interprets the steps'
//! verdicts (deliver, drop, confirm, disclaim), and hands every resolved frame to
//! [`BoundCallback::verify_frame`] and then [`BoundCallback::gate_prepared_frame`],
//! where verification and admission are what they were before references existed.
//!
//! Link law: a reference resolves only on a link, and this callback's link is the handshake it
//! is bound to, with that handshake's peer, on that handshake's connection generation. Every
//! lease and disclaimer is judged on that generation and leaves on its connection alone (see
//! [`SwarmTransport::send_link_control`](crate::swarm::transport::SwarmTransport::send_link_control)),
//! and only frames on the link teach the link's table. A frame from any other peer, or on a
//! callback bound to no handshake, has no link: it is judged self-contained, as it would be
//! outside any connection, a reference in it is refused as
//! [`Error::DelegationReferenceUnresolved`](crate::error::Error::DelegationReferenceUnresolved)
//! and charged, and nothing it carries reaches the table.
//!
//! Learning law: only a verified frame teaches the link, and what it taught (the leases its
//! inline sessions earned and its references renewed) is confirmed to the peer before the
//! frame itself is gated.
//!
//! Charging law: a reference the link does not hold is a miss, and on an honest link a miss
//! means transits beyond `Δ + G` under a full table, or a fault at this end (the laws of
//! `swarm::session_link`): the frame is dropped uncharged and the peer told `Unknown`, so it
//! sends the session inline again. Nothing is ever held, so the frames of one lane reach the
//! logical stage in arrival order.

use std::str::FromStr;
use std::sync::Arc;

use bytes::Bytes;
use rings_transport::core::callback::InboundCreditLease;
use rings_transport::core::pool::ChannelLane;

use super::BoundCallback;
use super::InboundFrameLease;
use super::InboundGate;
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
use super::OnMessageRecursionDepthGuard;
use super::TransportCallbackError;
use crate::dht::Did;
use crate::message::LinkControl;
use crate::message::LinkFrame;
use crate::message::SlotEncoding;
use crate::message::WirePayload;
use crate::swarm::link_crypto::LinkSessionKeys;
use crate::swarm::session_link::Resolution;
use crate::swarm::session_link::ResolvedFrame;
use crate::swarm::transport::PendingConnectionAttempt;

/// Result of opening and decoding an outer link datagram at the transport boundary.
enum OpenedLinkFrame {
    /// Decoded inner [`LinkFrame`] with its uncompressed byte count.
    Decoded(LinkFrame, usize),
    /// Frame arrived on a superseded or refused generation after its link keys were scrubbed.
    SupersededOrRefused,
}

impl BoundCallback {
    /// Take one frame from the transport through the link stage.
    ///
    /// ```text
    ///   bytes ─decode─┬─ LinkControl ─▶ handle_link_control
    ///                 └─ Payload ─┬─ no link ─▶ self-contained ─▶ verify ─▶ gate
    ///                             └─ link ─resolve─┬─ resolved ─▶ verify ─▶ lease and renew;
    ///                                              │              confirm them ─▶ gate
    ///                                              └─ missed ───▶ dropped uncharged; Unknown(d)
    /// ```
    pub(super) async fn submit_inbound_message(
        &self,
        cid: &str,
        msg: Bytes,
        transport_credit: Option<InboundCreditLease>,
        carrier: Option<ChannelLane>,
    ) -> std::result::Result<(), TransportCallbackError> {
        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
        let _depth_guard = OnMessageRecursionDepthGuard::enter();
        #[cfg(test)]
        let in_flight = self.processor.logical.transport.frames_for_test().arrive();

        let peer = Did::from_str(cid).ok();
        let bound_link = self.bound_attempt(peer);
        let link_keys = bound_link
            .and_then(|attempt| self.processor.logical.transport.link_keys.session(attempt));
        let (decoded, uncompressed_bytes) = match self
            .open_and_decode_link_frame(peer, bound_link, link_keys.as_deref(), &msg, carrier)
            .await?
        {
            OpenedLinkFrame::Decoded(decoded, len) => (decoded, len),
            OpenedLinkFrame::SupersededOrRefused => return Ok(()),
        };
        let lease = InboundFrameLease {
            bytes: msg,
            uncompressed_bytes,
            transport_credit,
            carrier,
            #[cfg(test)]
            in_flight,
        };
        let frame = match decoded {
            LinkFrame::Control(control) => {
                return self.dispatch_link_control(peer, control, lease).await;
            }
            LinkFrame::Fragment(chunk) => return self.gate_fragment(peer, chunk, lease).await,
            LinkFrame::Payload(frame) => frame,
        };
        let Some(link) = bound_link else {
            return self.submit_off_link(peer, frame, lease).await;
        };
        self.resolve_and_admit_on_link(link, link_keys, frame, lease)
            .await
    }

    /// Decrypt (when `link_keys` is present) and decode `msg`, dropping superseded or refused
    /// bound generations silently if `link_keys` has already been scrubbed on teardown.
    async fn open_and_decode_link_frame(
        &self,
        peer: Option<Did>,
        bound_link: Option<PendingConnectionAttempt>,
        link_keys: Option<&LinkSessionKeys>,
        msg: &Bytes,
        carrier: Option<ChannelLane>,
    ) -> std::result::Result<OpenedLinkFrame, TransportCallbackError> {
        let opened_msg = match link_keys {
            Some(keys) => match keys.open_frame(msg.as_ref(), carrier) {
                Ok(plain) => plain,
                Err(error) => {
                    self.processor.record_receive_failure_now(peer).await;
                    return Err(error.into());
                }
            },
            None => {
                if let Some(attempt) = bound_link {
                    if matches!(
                        self.processor.pending_connection_gate(peer).await?,
                        InboundGate::Superseded | InboundGate::Refused
                    ) {
                        return Ok(OpenedLinkFrame::SupersededOrRefused);
                    }
                    if self.processor.logical.transport.link_keys.is_keyed(attempt) {
                        self.processor.record_receive_failure_now(peer).await;
                        return Err(crate::error::Error::InvalidMessage(
                            "missing link session keys on keyed connection".to_owned(),
                        )
                        .into());
                    }
                }
                msg.clone()
            }
        };
        match LinkFrame::from_wire_with_uncompressed_len(opened_msg.as_ref()) {
            Ok((decoded, len)) => Ok(OpenedLinkFrame::Decoded(decoded, len)),
            Err(error) => {
                self.processor.record_receive_failure_now(peer).await;
                Err(error.into())
            }
        }
    }

    /// Dispatch a decoded [`LinkControl`] frame to session-lease state or liveness gating.
    async fn dispatch_link_control(
        &self,
        peer: Option<Did>,
        control: LinkControl,
        lease: InboundFrameLease,
    ) -> std::result::Result<(), TransportCallbackError> {
        match control {
            LinkControl::Known { .. } | LinkControl::Unknown(_) => {
                drop(lease);
                self.handle_link_control(peer, control);
                Ok(())
            }
            LinkControl::Ping(nonce) => {
                self.gate_liveness_control(peer, super::LivenessControl::Ping(nonce), lease)
                    .await
            }
            LinkControl::Pong(nonce) => {
                self.gate_liveness_control(peer, super::LivenessControl::Pong(nonce), lease)
                    .await
            }
        }
    }

    /// Resolve delegation references on `link` and admit or disclaim the frame.
    async fn resolve_and_admit_on_link(
        &self,
        link: PendingConnectionAttempt,
        link_keys: Option<Arc<LinkSessionKeys>>,
        frame: Box<WirePayload<'static>>,
        lease: InboundFrameLease,
    ) -> std::result::Result<(), TransportCallbackError> {
        let resolution = self
            .processor
            .session_link()
            .resolve_on_link(frame, link.peer());
        match resolution {
            Resolution::Resolved(resolved) => {
                self.admit_on_link(link, link_keys.as_deref(), *resolved, lease)
                    .await
            }
            Resolution::Missed(missing) => {
                tracing::debug!(
                    peer = %link.peer(),
                    missing = ?missing,
                    "dropping message; it references sessions this link does not hold"
                );
                drop(lease);
                self.emit_link_controls(link, missing.into_iter().map(LinkControl::Unknown))
                    .await;
                Ok(())
            }
        }
    }

    /// Verify one frame resolved on `link`, lease the sessions it carried inline and renew the
    /// leases its references found short, confirm them, then gate the frame.
    ///
    /// Link hop-authority law: on a bound connection with `link.peer()`, the outer hop proof
    /// (`forwarder` when relayed, or `transaction.verification` when `forwarder == None`) must be
    /// signed by `link.peer()` so a relay cannot strip `forwarder` or inject another hop's frame.
    async fn admit_on_link(
        &self,
        link: PendingConnectionAttempt,
        link_keys: Option<&LinkSessionKeys>,
        resolved: ResolvedFrame,
        lease: InboundFrameLease,
    ) -> std::result::Result<(), TransportCallbackError> {
        let link_peer = link.peer();
        let peer = Some(link_peer);
        let ResolvedFrame {
            mut payload,
            encoding,
        } = resolved;
        if payload.last_hop_signer() != link_peer {
            self.processor.record_receive_failure_now(peer).await;
            return Err(crate::error::Error::InvalidMessage(format!(
                "inbound link hop signer {} does not match bound peer {link_peer}",
                payload.last_hop_signer()
            ))
            .into());
        }
        let precomputed_signed_hash = link_keys.and_then(|keys| {
            payload.authenticate_link_mac(self.processor.logical.transport.network_id, keys)
        });
        // A slot that resolved from this link's lessor table carries an established delegator
        // authorization (`SlotEncoding::delegator_authorization`).
        let authorization = encoding.map(SlotEncoding::delegator_authorization);
        let Some(prepared) = self
            .verify_frame(
                peer,
                payload,
                lease.uncompressed_bytes,
                authorization,
                precomputed_signed_hash,
            )
            .await?
        else {
            return Ok(());
        };
        let confirm = self.processor.session_link().admit_verified(
            &prepared.payload,
            encoding,
            self.processor.now_ms(),
        )?;
        self.emit_link_controls(link, confirm.into_iter().map(LinkControl::from))
            .await;
        self.gate_prepared_frame(peer, prepared, lease).await
    }

    /// Admit a payload frame that arrived on no link: it must be self-contained, and nothing
    /// is learned or confirmed from it, since there is no link to learn for.
    async fn submit_off_link(
        &self,
        peer: Option<Did>,
        frame: Box<WirePayload<'static>>,
        lease: InboundFrameLease,
    ) -> std::result::Result<(), TransportCallbackError> {
        let payload = match frame.into_self_contained() {
            Ok(payload) => payload,
            Err(error) => {
                self.processor.record_receive_failure_now(peer).await;
                return Err(error.into());
            }
        };
        let authorization = payload.full_verification_slots();
        let Some(prepared) = self
            .verify_frame(peer, payload, lease.uncompressed_bytes, authorization, None)
            .await?
        else {
            return Ok(());
        };
        self.gate_prepared_frame(peer, prepared, lease).await
    }

    /// Send `controls` on `link`, one frame each. A refusal is logged and nothing more: the
    /// next frame that misses or teaches the same session repeats the disclaimer or the
    /// confirmation.
    async fn emit_link_controls(
        &self,
        link: PendingConnectionAttempt,
        controls: impl IntoIterator<Item = LinkControl>,
    ) {
        let transport = &self.processor.logical.transport;
        for control in controls {
            if let Err(error) = transport.send_link_control(link, &control).await {
                tracing::debug!(
                    peer = %link.peer(),
                    error = ?error,
                    control = ?control,
                    "link control not sent"
                );
            }
        }
    }

    /// Act on one link-control frame from `peer`: the lessee table of this generation learns
    /// it (see `DelegationLessee::observe`). A frame from a peer this callback is not bound to
    /// is on no link and changes nothing.
    fn handle_link_control(&self, peer: Option<Did>, control: LinkControl) {
        let Some(link) = self.bound_attempt(peer) else {
            tracing::debug!(peer = ?peer, "ignoring link control outside a bound connection");
            return;
        };
        self.processor
            .logical
            .transport
            .observe_link_control(link, &control);
    }

    /// The link of a frame from `peer`: the handshake this callback is bound to, if it is
    /// `peer`'s. A production callback is bound to the handshake of the connection it serves,
    /// so the filter holds by construction there; it is the stated law, not a defence.
    fn bound_attempt(&self, peer: Option<Did>) -> Option<PendingConnectionAttempt> {
        let peer = peer?;
        self.pending_attempt()
            .filter(|attempt| attempt.is_with(peer))
    }
}
