//! Responder step execution, multi-round continuation claiming, and initiator answer acceptance
//! (`#945`, `#1291`, `#1402`).

use bytes::Bytes;
use rings_transport::core::transport::HandshakeStep;
use rings_transport::core::transport::MAX_HANDSHAKE_STEPS;

use super::super::pending::AnswerSlot;
use super::super::pending::Handshake;
use super::super::pending::OfferOwner;
use super::super::pending::OfferPhase;
use super::super::pending::PendingConnectionAttempt;
use super::super::SwarmConnection;
use super::super::SwarmTransport;
use super::ClaimedContinuation;
use super::CreatedAnswer;
use super::InitiatorReplyOutcome;
use super::OfferOutcome;
use super::OfferReply;
use super::ResponderStepOutcome;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::message::ConnectLinkKem;
use crate::message::ConnectNode;
use crate::message::ConnectStep;
use crate::swarm::callback::SwarmTransportCallback;

/// Payload fields for building an even initiator continuation [`ConnectNode`].
struct InitiatorContinuationStep {
    /// Next even step index to emit.
    next_even_step: u8,
    /// Whether this continuation terminates the handshake.
    final_step: bool,
    /// Handshake session identifier.
    sid: [u8; 16],
    /// Serialized handshake step bytes.
    bytes: Bytes,
}

impl SwarmTransport {
    /// Drive a responder step (`handshake_step(Some(inbound))`) for `attempt` on `conn`.
    pub(super) async fn advance_responder_step(
        &self,
        attempt: PendingConnectionAttempt,
        conn: &SwarmConnection,
        inbound_step: ConnectStep,
        inbound: Bytes,
        outbound_link_kem: ConnectLinkKem,
    ) -> Result<ResponderStepOutcome> {
        let step = self
            .run_handshake_step(attempt, conn, Some(inbound), "answer")
            .await?;
        if inbound_step.is_final() {
            return self
                .finish_responder_on_final_inbound(attempt, conn, step)
                .await;
        }
        let outbound_step = inbound_step.step_index().saturating_add(1);
        match step {
            HandshakeStep::SendFinal(bytes) => {
                self.build_responder_final_reply(
                    attempt,
                    conn,
                    inbound_step,
                    bytes,
                    outbound_link_kem,
                )
                .await
            }
            HandshakeStep::Send(bytes) => {
                self.build_responder_continuation_reply(
                    attempt,
                    inbound_step,
                    outbound_step,
                    bytes,
                    outbound_link_kem,
                )
                .await
            }
            HandshakeStep::Done => {
                let err =
                    Error::Transport(rings_transport::error::Error::RemoteHandshakeApplyError(
                        "unexpected HandshakeStep::Done on non-final inbound step".to_string(),
                    ));
                Err(self
                    .classify_step_failure(
                        attempt,
                        err,
                        "completing responder step on non-final inbound step",
                    )
                    .await?)
            }
        }
    }

    /// Verify `HandshakeStep::Done` and `MIN_MAX_MESSAGE_SIZE` when the inbound responder step was
    /// marked `final_step`.
    async fn finish_responder_on_final_inbound(
        &self,
        attempt: PendingConnectionAttempt,
        conn: &SwarmConnection,
        step: HandshakeStep,
    ) -> Result<ResponderStepOutcome> {
        match step {
            HandshakeStep::Done => {
                self.ensure_negotiated_max_message_size_or_abandon(
                    attempt,
                    conn,
                    "completing responder final step",
                )
                .await?;
                Ok(ResponderStepOutcome::Completed)
            }
            other => {
                let err = Error::Transport(
                    rings_transport::error::Error::RemoteHandshakeApplyError(format!(
                        "expected HandshakeStep::Done on final inbound step, got {other:?}"
                    )),
                );
                Err(self
                    .classify_step_failure(attempt, err, "completing responder final step")
                    .await?)
            }
        }
    }

    /// Construct a responder `SendFinal` [`ConnectNode`] reply and verify `MIN_MAX_MESSAGE_SIZE`.
    async fn build_responder_final_reply(
        &self,
        attempt: PendingConnectionAttempt,
        conn: &SwarmConnection,
        inbound_step: ConnectStep,
        bytes: Bytes,
        outbound_link_kem: ConnectLinkKem,
    ) -> Result<ResponderStepOutcome> {
        self.ensure_outbound_step_size(attempt, bytes.len(), "checking responder final size")
            .await?;
        let reply_step = match ConnectStep::responder_final(
            inbound_step.step_index(),
            inbound_step.session_id(),
        ) {
            Ok(reply_step) => reply_step,
            Err(err) => {
                return Err(self
                    .classify_step_failure(attempt, err, "building responder final step")
                    .await?);
            }
        };
        self.ensure_negotiated_max_message_size_or_abandon(
            attempt,
            conn,
            "completing responder answer",
        )
        .await?;
        let report = self
            .build_connect_node_or_abandon(
                attempt,
                reply_step,
                bytes,
                outbound_link_kem,
                "validating responder final ConnectNode",
            )
            .await?;
        Ok(ResponderStepOutcome::Reply(CreatedAnswer {
            attempt,
            report,
        }))
    }

    /// Construct a responder non-final continuation [`ConnectNode`] reply and advance the
    /// `Answering` lifecycle slot.
    async fn build_responder_continuation_reply(
        &self,
        attempt: PendingConnectionAttempt,
        inbound_step: ConnectStep,
        outbound_step: u8,
        bytes: Bytes,
        outbound_link_kem: ConnectLinkKem,
    ) -> Result<ResponderStepOutcome> {
        let next_even_step = outbound_step.saturating_add(1);
        let sid = inbound_step
            .session_id()
            .unwrap_or_else(|| *self.rng.next_uuid().as_bytes());
        let reply_step = match ConnectStep::continuation(outbound_step, false, sid) {
            Ok(reply_step) => reply_step,
            Err(_) => {
                let err = Error::Transport(
                    rings_transport::error::Error::LocalHandshakeGenerationError(format!(
                        "handshake exceeded MAX_HANDSHAKE_STEPS ({MAX_HANDSHAKE_STEPS})"
                    )),
                );
                return Err(self
                    .classify_step_failure(attempt, err, "advancing multi-step responder")
                    .await?);
            }
        };
        self.ensure_outbound_step_size(
            attempt,
            bytes.len(),
            "checking responder continuation size",
        )
        .await?;
        let recorded = self.with_connection_lifecycle(|| {
            Ok(self
                .peer_lifecycles()?
                .set_answering_awaiting_step(attempt, next_even_step, sid))
        })?;
        if !recorded {
            return Err(self.lost_slot(attempt)?);
        }
        let report = self
            .build_connect_node_or_abandon(
                attempt,
                reply_step,
                bytes,
                outbound_link_kem,
                "validating responder continuation ConnectNode",
            )
            .await?;
        Ok(ResponderStepOutcome::Reply(CreatedAnswer {
            attempt,
            report,
        }))
    }

    /// Validate and claim an incoming even-step handshake continuation (`step_index >= 2`) for
    /// `peer`, returning `Ok(None)` if no matching `Answering` generation owns the slot.
    pub(super) fn claim_continuation_step(
        &self,
        peer: Did,
        offer: &ConnectNode,
    ) -> Result<Option<ClaimedContinuation>> {
        if !self.accepts_connection_node(offer) {
            return Err(Error::InvalidMessage(
                "connection continuation DHT protocol mismatch".to_string(),
            ));
        }
        offer.validate_link_kem()?;
        let step_index = offer.step.step_index();
        if !offer.step.is_initiator_step() || step_index == 0 {
            return Err(Error::InvalidMessage(format!(
                "ConnectNode continuation step_index must be positive even, got {step_index}"
            )));
        }
        let Some(session_id) = offer.step.session_id() else {
            return Err(Error::InvalidMessage(
                "ConnectNode continuation missing session_id".to_string(),
            ));
        };
        self.with_connection_lifecycle(|| {
            let Some(attempt) = self
                .peer_lifecycles()?
                .claim_answering_continuation(peer, step_index, session_id)
            else {
                return Ok(None);
            };
            Ok(Some(ClaimedContinuation {
                attempt,
                connection: self.get_raw_connection(peer),
            }))
        })
    }

    /// Reply to an out-of-band connection offer (or even continuation step) from `peer`.
    pub(in crate::swarm) async fn answer_remote_connection(
        &self,
        peer: Did,
        callback: SwarmTransportCallback,
        offer_msg: &ConnectNode,
    ) -> Result<OfferOutcome> {
        if !offer_msg.step.is_initial_offer() {
            return self.answer_remote_continuation(peer, offer_msg).await;
        }
        match self
            .open_answer(peer, OfferOwner::External, callback, offer_msg)
            .await?
        {
            OfferReply::Answer((pending, offer_bytes, reply_kem)) => {
                match self
                    .advance_responder_step(
                        pending.attempt(),
                        pending.connection(),
                        offer_msg.step,
                        offer_bytes,
                        reply_kem,
                    )
                    .await?
                {
                    ResponderStepOutcome::Completed => Ok(OfferReply::Answer(None)),
                    ResponderStepOutcome::Reply(created) => Ok(OfferReply::Answer(Some(created))),
                }
            }
            OfferReply::CounterOffer(counter_offer) => Ok(OfferReply::CounterOffer(counter_offer)),
        }
    }

    /// Handle an out-of-band responder continuation step (`step_index >= 2`).
    async fn answer_remote_continuation(
        &self,
        peer: Did,
        offer_msg: &ConnectNode,
    ) -> Result<OfferOutcome> {
        let Some(ClaimedContinuation {
            attempt,
            connection: maybe_conn,
        }) = self.claim_continuation_step(peer, offer_msg)?
        else {
            return Err(Error::SwarmMissTransport(peer));
        };
        let Some(conn) = maybe_conn else {
            self.abandon_pending_connection(attempt, "missing raw connection for continuation")
                .await;
            return Err(Error::SwarmMissTransport(peer));
        };
        if let Err(err) =
            self.validate_inbound_handshake_step(offer_msg.step.step_index(), &offer_msg.handshake)
        {
            return Err(self
                .classify_step_failure(attempt, err, "validating continuation offer")
                .await?);
        }
        if let Err(err) = self
            .dht
            .observe_relay_custody(peer, offer_msg.relay_custody)
        {
            return Err(self
                .classify_step_failure(attempt, err, "recording continuation relay custody")
                .await?);
        }
        match self
            .advance_responder_step(
                attempt,
                &conn,
                offer_msg.step,
                offer_msg.handshake.clone(),
                ConnectLinkKem::None,
            )
            .await?
        {
            ResponderStepOutcome::Completed => Ok(OfferReply::Answer(None)),
            ResponderStepOutcome::Reply(created) => Ok(OfferReply::Answer(Some(created))),
        }
    }

    /// Advance an initiator connection on an inbound responder `ConnectNode` (`step_index == 1` or
    /// odd continuation reply).
    pub(crate) async fn accept_remote_connection(
        &self,
        peer: Did,
        answer_msg: &ConnectNode,
        expected: Option<PendingConnectionAttempt>,
        tx_id: Option<uuid::Uuid>,
    ) -> Result<InitiatorReplyOutcome> {
        let (attempt, conn) = self
            .claim_initiator_answer_slot(peer, answer_msg, expected, tx_id)
            .await?;
        if let ConnectStep::Continuation(cont) = answer_msg.step {
            if !cont.is_final() {
                return self
                    .advance_claimed_initiator_continuation(
                        attempt,
                        &conn,
                        answer_msg,
                        cont.session_id(),
                    )
                    .await;
            }
        }
        self.finish_initiator_final_answer(attempt, &conn, peer, answer_msg)
            .await
    }

    /// Validate `answer_msg`, atomically claim the pending `Offering` slot under the lifecycle
    /// lock, and pre-validate the inbound handshake payload.
    async fn claim_initiator_answer_slot(
        &self,
        peer: Did,
        answer_msg: &ConnectNode,
        expected: Option<PendingConnectionAttempt>,
        tx_id: Option<uuid::Uuid>,
    ) -> Result<(PendingConnectionAttempt, SwarmConnection)> {
        answer_msg.validate_link_kem()?;
        if !self.accepts_connection_node(answer_msg) {
            return Err(Error::InvalidMessage(
                "connection answer DHT protocol mismatch".to_string(),
            ));
        }
        let step_index = answer_msg.step.step_index();
        let final_step = answer_msg.step.is_final();
        let session_id = answer_msg.step.session_id();
        if !answer_msg.step.is_responder_step() {
            return Err(Error::InvalidMessage(format!(
                "ConnectNode responder step_index must be odd, got {step_index}"
            )));
        }
        let (attempt, conn) = match (expected, self.answer_slot(peer)?) {
            (Some(expected), AnswerSlot::Pending(owner, _) | AnswerSlot::Owned(owner))
                if owner != expected =>
            {
                return Err(Error::ConnectionAttemptSuperseded {
                    peer,
                    generation: expected.generation,
                });
            }
            (_, AnswerSlot::Pending(attempt, conn)) => (attempt, conn),
            (_, AnswerSlot::Vacant | AnswerSlot::Owned(_)) => {
                return Err(Error::SwarmMissTransport(peer));
            }
        };
        self.with_connection_lifecycle(|| {
            let mut lifecycles = self.peer_lifecycles()?;
            if lifecycles.claim_offer_reply(attempt, tx_id, step_index, final_step, session_id) {
                return Ok(());
            }
            match lifecycles.handshake(attempt) {
                Some(Handshake::Offering {
                    phase:
                        OfferPhase::Sent {
                            step_index: sent_step,
                            final_step: false,
                            tx_id: sent_tx,
                            session_id: sent_sid,
                            ..
                        },
                    ..
                }) if tx_id.is_none_or(|t| t == *sent_tx) => Err(Error::InvalidMessage(format!(
                    "ConnectNode answer (step {step_index}, session {session_id:?}) does not match pending offer (step {sent_step}, session {sent_sid:?})"
                ))),
                _ => Err(Error::ConnectionAttemptSuperseded {
                    peer,
                    generation: attempt.generation,
                }),
            }
        })?;
        if let Err(err) = self.validate_inbound_handshake_step(step_index, &answer_msg.handshake) {
            return Err(self
                .classify_step_failure(attempt, err, "validating connection answer")
                .await?);
        }
        Ok((attempt, conn))
    }

    /// Decapsulate any step-`1` link KEM, apply the final responder handshake step on `conn`, and
    /// verify `MIN_MAX_MESSAGE_SIZE`.
    async fn finish_initiator_final_answer(
        &self,
        attempt: PendingConnectionAttempt,
        conn: &SwarmConnection,
        peer: Did,
        answer_msg: &ConnectNode,
    ) -> Result<InitiatorReplyOutcome> {
        if let Err(err) = self.decapsulate_initiator_link_kem(attempt, peer, answer_msg) {
            return Err(self
                .classify_step_failure(attempt, err, "decapsulating connection answer")
                .await?);
        }
        match self
            .run_handshake_step(
                attempt,
                conn,
                Some(answer_msg.handshake.clone()),
                "accepting connection answer",
            )
            .await?
        {
            HandshakeStep::Done => {}
            other => {
                let err =
                    Error::Transport(rings_transport::error::Error::RemoteHandshakeApplyError(
                        format!("expected HandshakeStep::Done on final answer, got {other:?}"),
                    ));
                return Err(self
                    .classify_step_failure(attempt, err, "accepting connection answer")
                    .await?);
            }
        }
        self.ensure_negotiated_max_message_size_or_abandon(
            attempt,
            conn,
            "verifying negotiated max_message_size on answer",
        )
        .await?;
        self.dht
            .observe_relay_custody(peer, answer_msg.relay_custody)?;
        if !self.is_current_connection_attempt(attempt)? {
            return Err(self.lost_slot(attempt)?);
        }
        Ok(InitiatorReplyOutcome::Completed)
    }

    /// Execute the backend step for an initiator generation whose non-final responder `ConnectNode`
    /// has already been atomically claimed into `OfferPhase::ClaimedReply`.
    pub(super) async fn advance_claimed_initiator_continuation(
        &self,
        attempt: PendingConnectionAttempt,
        conn: &SwarmConnection,
        answer_msg: &ConnectNode,
        sid: [u8; 16],
    ) -> Result<InitiatorReplyOutcome> {
        let peer = attempt.peer;
        if let Err(err) = self.decapsulate_initiator_link_kem(attempt, peer, answer_msg) {
            return Err(self
                .classify_step_failure(attempt, err, "decapsulating continuation answer")
                .await?);
        }
        let next_even_step = answer_msg.step.step_index().saturating_add(1);
        let step = self
            .run_handshake_step(
                attempt,
                conn,
                Some(answer_msg.handshake.clone()),
                "continuation",
            )
            .await?;
        match step {
            HandshakeStep::SendFinal(bytes) => {
                self.build_initiator_continuation(
                    attempt,
                    conn,
                    peer,
                    answer_msg,
                    InitiatorContinuationStep {
                        next_even_step,
                        final_step: true,
                        sid,
                        bytes,
                    },
                )
                .await
            }
            HandshakeStep::Send(bytes) => {
                self.build_initiator_continuation(
                    attempt,
                    conn,
                    peer,
                    answer_msg,
                    InitiatorContinuationStep {
                        next_even_step,
                        final_step: false,
                        sid,
                        bytes,
                    },
                )
                .await
            }
            HandshakeStep::Done => {
                let err = Error::Transport(
                    rings_transport::error::Error::LocalHandshakeGenerationError(
                        "expected Send or SendFinal in response to non-final report, got Done"
                            .to_string(),
                    ),
                );
                Err(self
                    .classify_step_failure(attempt, err, "advancing initiator continuation")
                    .await?)
            }
        }
    }

    /// Build a final or non-final even initiator continuation [`ConnectNode`].
    async fn build_initiator_continuation(
        &self,
        attempt: PendingConnectionAttempt,
        conn: &SwarmConnection,
        peer: Did,
        answer_msg: &ConnectNode,
        step: InitiatorContinuationStep,
    ) -> Result<InitiatorReplyOutcome> {
        let InitiatorContinuationStep {
            next_even_step,
            final_step,
            sid,
            bytes,
        } = step;
        let next_step = match ConnectStep::continuation(next_even_step, final_step, sid) {
            Ok(next_step) => next_step,
            Err(err) => {
                let failure = if final_step {
                    err
                } else {
                    Error::Transport(
                        rings_transport::error::Error::LocalHandshakeGenerationError(format!(
                            "handshake exceeded MAX_HANDSHAKE_STEPS ({MAX_HANDSHAKE_STEPS})"
                        )),
                    )
                };
                return Err(self
                    .classify_step_failure(attempt, failure, "building initiator continuation")
                    .await?);
            }
        };
        self.ensure_outbound_step_size(
            attempt,
            bytes.len(),
            "checking initiator continuation size",
        )
        .await?;
        if final_step {
            self.ensure_negotiated_max_message_size_or_abandon(
                attempt,
                conn,
                "completing initiator final continuation",
            )
            .await?;
        }
        self.dht
            .observe_relay_custody(peer, answer_msg.relay_custody)?;
        let offer = self
            .build_connect_node_or_abandon(
                attempt,
                next_step,
                bytes,
                ConnectLinkKem::None,
                "validating initiator continuation ConnectNode",
            )
            .await?;
        Ok(InitiatorReplyOutcome::Continue { attempt, offer })
    }
}
