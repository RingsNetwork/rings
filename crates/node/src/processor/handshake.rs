//! Handshakes of the processor: a connect by DID over the overlay, and a handshake over a peer's
//! public HTTP API.

use std::str::FromStr;

use rings_core::dht::Did;
use rings_core::error::Error as CoreError;
use rings_core::message::Decoder;
use rings_core::message::Encoded;
use rings_core::message::Encoder;
use rings_core::message::Message;
use rings_core::message::MessagePayload;
use rings_core::message::PeerWireVersion;
use rings_core::swarm::ConnectionAttempt;
use rings_rpc::protos::rings_node::AcceptAnswerRequest;
use rings_rpc::protos::rings_node::AnswerOfferRequest;
use rings_rpc::protos::rings_node::NodeDidRequest;
use rings_rpc::protos::rings_node::NodeDidResponse;

use super::Processor;
use crate::error::Error;
use crate::error::Result;
use crate::remote_endpoint::remote_rpc_client;
use crate::remote_endpoint::RemoteRpcEndpoint;
/// Which node a handshake over HTTP must end up connected to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HandshakePeer {
    /// Whatever DID the endpoint answers as.
    Any,
    /// Only this DID; any other answer is refused before an offer is created.
    Pinned(Did),
}

/// The remote half of a handshake over HTTP: the peer's public `nodeDid` and `answerOffer`, and
/// its `acceptAnswer` for a counter-offer this node answered, which only a peer of 0.34.2 or
/// earlier sends.
#[cfg_attr(rings_browser, async_trait::async_trait(?Send))]
#[cfg_attr(rings_native, async_trait::async_trait)]
pub(crate) trait RemoteHandshake {
    /// The peer's public identity and wire version.
    async fn node_did(&self) -> Result<NodeDidResponse>;

    /// The peer's reply to `offer`: an answer, or its own prevailing offer (#947).
    async fn answer_offer(&self, offer: &MessagePayload) -> Result<MessagePayload>;

    /// Deliver `answer` to the peer's own offer, returning the peer's next continuation offer when
    /// a multi-step SDP exchange continues.
    async fn accept_answer(&self, answer: &MessagePayload) -> Result<Option<MessagePayload>>;
}

#[cfg_attr(rings_browser, async_trait::async_trait(?Send))]
#[cfg_attr(rings_native, async_trait::async_trait)]
impl RemoteHandshake for rings_rpc::jsonrpc::Client {
    async fn node_did(&self) -> Result<NodeDidResponse> {
        rings_rpc::jsonrpc::Client::node_did(self, &NodeDidRequest {})
            .await
            .map_err(Error::from)
    }

    async fn answer_offer(&self, offer: &MessagePayload) -> Result<MessagePayload> {
        let offer = offer.encode().map_err(|_| Error::EncodeError)?;
        let reply = rings_rpc::jsonrpc::Client::answer_offer(self, &AnswerOfferRequest {
            offer: offer.to_string(),
        })
        .await
        .map_err(Error::from)?
        .answer;
        decode_handshake_payload(&Encoded::from(reply))
    }

    async fn accept_answer(&self, answer: &MessagePayload) -> Result<Option<MessagePayload>> {
        let answer = answer.encode().map_err(|_| Error::EncodeError)?;
        let resp = rings_rpc::jsonrpc::Client::accept_answer(self, &AcceptAnswerRequest {
            answer: answer.to_string(),
        })
        .await
        .map_err(Error::from)?;
        resp.next_offer
            .map(|encoded| decode_handshake_payload(&Encoded::from(encoded)))
            .transpose()
    }
}

/// Whether the payload returned by `answerOffer` is a responder answer or an initiator
/// counter-offer (`Message::Connect`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OfferReplyKind {
    /// A responder `ConnectNode` answer (`step.is_responder_step()`) for the offerer's `acceptAnswer`.
    Answer,
    /// An initiator `ConnectNode` counter-offer (`step.is_initiator_step()`): the peer's own offer
    /// prevailed on the DID tie-break (#947).
    CounterOffer,
}

impl OfferReplyKind {
    /// Classify a decoded handshake reply [`MessagePayload`].
    pub(crate) fn from_payload(payload: &MessagePayload) -> Result<Self> {
        match payload
            .transaction
            .data::<Message>()
            .map_err(|_| Error::DecodeError)?
        {
            Message::Connect(msg) if msg.step().is_responder_step() => Ok(Self::Answer),
            Message::Connect(_) => Ok(Self::CounterOffer),
            _ => Err(Error::DecodeError),
        }
    }

    /// Decode and classify an encoded `answerOffer` reply string.
    pub fn from_encoded_reply(reply: &str) -> Result<Self> {
        decode_handshake_payload(&Encoded::from(reply.to_owned()))
            .and_then(|payload| Self::from_payload(&payload))
    }
}

/// Decode an offer or an answer from its HTTP handshake string. A frame of another wire version
/// is refused as [`Error::IncompatibleWireVersion`] (#1104); any other failure is
/// [`Error::DecodeError`].
pub(crate) fn decode_handshake_payload(encoded: &Encoded) -> Result<MessagePayload> {
    MessagePayload::from_encoded(encoded)
        .map_err(|error| Error::from_core_or(error, |_| Error::DecodeError))
}

/// Admit the wire version an endpoint's `nodeDid` reported before any offer is created
/// (#1104): `Ok` iff it is this node's, and otherwise [`Error::IncompatibleWireVersion`]. An
/// endpoint that reports none is a node before wire versioning.
pub(crate) fn admit_endpoint_wire_version(reported: Option<u16>) -> Result<()> {
    PeerWireVersion::reported(reported)
        .admit()
        .map_err(Error::IncompatibleWireVersion)
}

/// How an HTTP handshake exchange ended without failing.
enum HttpExchange {
    /// The peer answered and the answer was accepted for this node's generation.
    Accepted,
    /// The peer's own offer prevailed and was answered: the edge is the peer's handshake.
    PeerHandshake,
}

/// Why a handshake over HTTP did not reach an accepted answer.
#[derive(Debug)]
pub(crate) enum HandshakeFailure {
    /// The peer's slot is owned by another attempt (a handshake in flight, whichever side
    /// started it): refused before any request when the local core already holds an unadmitted
    /// handshake, or by the local core during the exchange. Nothing is wrong; a later attempt may
    /// succeed.
    InFlight {
        /// The peer whose slot is owned.
        peer: Did,
    },
    /// The handshake failed.
    Failed(Error),
}

impl HandshakeFailure {
    /// Whether `error` is a core refusal because another attempt owns the peer's slot: an offer
    /// refused because the peer already holds a record, or an attempt superseded by the peer's
    /// own offer (#947). `is_concurrent(e) ⟺ from_stage(p, s, e) = InFlight { p }`.
    pub(crate) const fn is_concurrent(error: &CoreError) -> bool {
        matches!(
            error,
            CoreError::AlreadyConnected | CoreError::ConnectionAttemptSuperseded { .. }
        )
    }

    /// Sort a core refusal of one handshake stage: a concurrent refusal
    /// ([`Self::is_concurrent`]) is `InFlight`; any other error is `Failed` under the stage's
    /// wrapper.
    fn from_stage(peer: Did, stage: fn(CoreError) -> Error, error: CoreError) -> Self {
        if Self::is_concurrent(&error) {
            Self::InFlight { peer }
        } else {
            Self::Failed(stage(error))
        }
    }
}

impl From<Error> for HandshakeFailure {
    /// Every error that is not a core refusal of a handshake stage is a failure.
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

impl From<HandshakeFailure> for Error {
    /// A refusal is reported as `HandshakeInFlight`; a failure as itself.
    fn from(failure: HandshakeFailure) -> Self {
        match failure {
            HandshakeFailure::InFlight { peer } => Error::HandshakeInFlight { peer },
            HandshakeFailure::Failed(error) => error,
        }
    }
}

impl Processor {
    /// Connect peer with web3 did.
    /// There are 3 peers: PeerA, PeerB, PeerC.
    /// 1. PeerA has a connection with PeerB.
    /// 2. PeerC has a connection with PeerB.
    /// 3. PeerC can connect PeerA with PeerA's web3 address.
    ///
    /// This operation is idempotent: if topology convergence already produced
    /// the direct connection, the requested connection is satisfied.
    pub async fn connect_with_did(&self, did: Did) -> Result<()> {
        match self.swarm.connect(did).await {
            Ok(()) | Err(rings_core::error::Error::AlreadyConnected) => Ok(()),
            Err(error) => Err(Error::ConnectError(error)),
        }
    }

    /// Handshake with the node behind `endpoint` over its public HTTP API: learn its DID, and
    /// when `peer` is pinned refuse before any request if the local core already holds an
    /// unadmitted handshake to it, and before any offer if the endpoint answers as another
    /// node; then create, exchange and accept the offer. Returns the generation the offer
    /// reserved once the answer is accepted; admission of the resulting transport completes
    /// asynchronously and is announced on the swarm's application outlet. The answer is pinned to
    /// that
    /// generation, so it is never applied to a handshake the peer started meanwhile; a failure
    /// after the offer was created cancels the generation iff it is still pending.
    ///
    /// This node's offer, carried out of band, prevails over the peer's own sent overlay offer
    /// to this node (`Law (Tie-break)`), so the peer answers it. A peer of 0.34.2 or earlier
    /// replies instead with its overlay offer when that offer prevails on the DID tie-break
    /// (#947). This node then answers it, which releases its own losing generation, and
    /// delivers the answer with the peer's `acceptAnswer`; the edge is the peer's handshake,
    /// still in flight, so the outcome is `InFlight`, and nothing is abandoned.
    pub(crate) async fn connect_peer_via_http(
        &self,
        endpoint: &RemoteRpcEndpoint,
        api_token: Option<&str>,
        peer: HandshakePeer,
    ) -> std::result::Result<ConnectionAttempt, HandshakeFailure> {
        self.refuse_if_unadmitted(peer)?;
        let client = remote_rpc_client(endpoint, api_token, self.remote_rpc_proxy.as_ref()).await?;
        let attempt = self.connect_peer_over(&client, peer).await;
        if let Err(HandshakeFailure::Failed(Error::HandshakePeerMismatch { expected, actual })) =
            attempt.as_ref()
        {
            tracing::error!(
                %endpoint,
                %expected,
                %actual,
                "endpoint answered as another node; handshake refused"
            );
        }
        attempt
    }

    /// Handshake with `remote`: refuse before any request when `peer` is pinned and the local
    /// core already holds an unadmitted handshake to it, verify `nodeDid`'s wire version and
    /// pinned DID before creating an offer, and complete [`Self::exchange_offer`].
    pub(crate) async fn connect_peer_over(
        &self,
        remote: &impl RemoteHandshake,
        peer: HandshakePeer,
    ) -> std::result::Result<ConnectionAttempt, HandshakeFailure> {
        self.refuse_if_unadmitted(peer)?;
        let node = remote.node_did().await?;
        admit_endpoint_wire_version(node.wire_version)?;
        let answered = node.did;
        let actual = Did::from_str(answered.as_str()).map_err(|_| Error::InvalidDid(answered))?;
        if let HandshakePeer::Pinned(expected) = peer {
            if actual != expected {
                return Err(HandshakeFailure::Failed(Error::HandshakePeerMismatch {
                    expected,
                    actual,
                }));
            }
        }
        self.exchange_offer(remote, actual).await
    }

    /// Refuse with [`HandshakeFailure::InFlight`] when `peer` is pinned and the local core
    /// already holds an unadmitted handshake to it.
    fn refuse_if_unadmitted(
        &self,
        peer: HandshakePeer,
    ) -> std::result::Result<(), HandshakeFailure> {
        if let HandshakePeer::Pinned(pinned) = peer {
            if self
                .swarm
                .has_unadmitted_connection(pinned)
                .map_err(Error::ConnectError)?
            {
                return Err(HandshakeFailure::InFlight { peer: pinned });
            }
        }
        Ok(())
    }

    /// Create an offer for `peer`, exchange it with `remote`, and complete the handshake; see
    /// [`Self::connect_peer_via_http`].
    pub(crate) async fn exchange_offer(
        &self,
        remote: &impl RemoteHandshake,
        peer: Did,
    ) -> std::result::Result<ConnectionAttempt, HandshakeFailure> {
        let (attempt, maybe_offer) = self
            .swarm
            .offer_connection_step(peer)
            .await
            .map_err(|error| HandshakeFailure::from_stage(peer, Error::CreateOffer, error))?;
        let Some(offer) = maybe_offer else {
            // 0-step transport completed locally with no outbound signaling message.
            return Ok(attempt);
        };
        if offer
            .transaction
            .data::<Message>()
            .ok()
            .is_some_and(|m| matches!(m, Message::Connect(ref s) if s.step().is_final()))
        {
            self.swarm.abandon_connection_attempt(attempt).await;
            return Err(HandshakeFailure::from_stage(
                peer,
                Error::CreateOffer,
                CoreError::Transport(rings_transport::error::Error::UnsupportedOperation(
                    "HTTP answerOffer/acceptAnswer requires a 2-step offer/answer handshake"
                        .to_string(),
                )),
            ));
        }
        let exchange = async {
            let mut outbound = offer;
            for _ in 0..usize::from(rings_transport::core::transport::MAX_HANDSHAKE_STEPS) {
                let reply = remote.answer_offer(&outbound).await?;
                if OfferReplyKind::from_payload(&reply)? == OfferReplyKind::CounterOffer {
                    self.answer_counter_offer(remote, peer, reply).await?;
                    return Ok(HttpExchange::PeerHandshake);
                }
                match self
                    .swarm
                    .accept_answer_step_for(attempt, reply)
                    .await
                    .map_err(|error| {
                        HandshakeFailure::from_stage(peer, Error::AcceptAnswer, error)
                    })? {
                    None => return Ok(HttpExchange::Accepted),
                    Some(next_offer) => outbound = next_offer,
                }
            }
            Err(HandshakeFailure::Failed(Error::AcceptAnswer(
                CoreError::InvalidMessage(
                    "HTTP handshake exceeded MAX_HANDSHAKE_STEPS".to_string(),
                ),
            )))
        };
        match exchange.await {
            Ok(HttpExchange::Accepted) => Ok(attempt),
            Ok(HttpExchange::PeerHandshake) => Err(HandshakeFailure::InFlight { peer }),
            Err(failure) => {
                self.abandon_handshake(attempt).await;
                Err(failure)
            }
        }
    }

    /// Answer the peer's prevailing `counter_offer` (#947) and deliver the answer (plus any
    /// multi-step SDP continuations) with the peer's `acceptAnswer`. Answering releases this
    /// node's own losing generation.
    async fn answer_counter_offer(
        &self,
        remote: &impl RemoteHandshake,
        peer: Did,
        counter_offer: MessagePayload,
    ) -> std::result::Result<(), HandshakeFailure> {
        let mut inbound = counter_offer;
        for _ in 0..usize::from(rings_transport::core::transport::MAX_HANDSHAKE_STEPS) {
            let answer = match self
                .swarm
                .answer_offer_step(inbound)
                .await
                .map_err(|error| HandshakeFailure::from_stage(peer, Error::AnswerOffer, error))?
            {
                rings_core::swarm::OfferReply::Answer(Some(payload)) => payload,
                rings_core::swarm::OfferReply::Answer(None) => return Ok(()),
                rings_core::swarm::OfferReply::CounterOffer(_) => {
                    return Err(HandshakeFailure::InFlight { peer });
                }
            };
            match remote.accept_answer(&answer).await? {
                None => return Ok(()),
                Some(next_offer) => inbound = next_offer,
            }
        }
        Err(HandshakeFailure::Failed(Error::AcceptAnswer(
            CoreError::InvalidMessage(
                "HTTP counter-offer handshake exceeded MAX_HANDSHAKE_STEPS".to_string(),
            ),
        )))
    }

    /// Cancel the generation `attempt` reserved iff it is still pending, that is, no data
    /// channel has opened on it; one admitting, admitted or superseded meanwhile is left alone,
    /// and a failure to cancel is logged since the core expires an unadmitted attempt on its
    /// own.
    pub(crate) async fn abandon_handshake(&self, attempt: ConnectionAttempt) {
        if let Err(error) = self.swarm.cancel_pending_connection_attempt(attempt).await {
            tracing::warn!(?attempt, %error, "failed to cancel the abandoned handshake");
        }
    }

    /// Whether a seed document owes `peer` a dial: it is not this node and its admission was
    /// not announced. A peer with a handshake in flight is dialed and refused by the core,
    /// which `connect seed` reads as the peer being taken care of.
    pub(crate) fn owes_seed_dial(&self, peer: Did) -> Result<bool> {
        Ok(peer != self.swarm.did() && !self.swarm.is_peer_admitted(peer)?)
    }
}
