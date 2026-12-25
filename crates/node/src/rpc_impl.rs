//! Canonical [`HandleRpc`] projection over [`Node`] for native JSON-RPC and browser WASM.

use std::num::NonZeroUsize;
use std::str::FromStr;

use async_trait::async_trait;
use futures::future::join_all;
use jsonrpc_core::types::error::Error;
use jsonrpc_core::types::error::ErrorCode;
use jsonrpc_core::Result;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use rings_core::dht::Did;
use rings_core::message::Encoded;
use rings_core::message::Encoder;
use rings_core::message::MessageVerificationExt;
use rings_core::message::WIRE_VERSION;
use rings_rpc::protos::rings_node::*;
use rings_rpc::protos::rings_node_handler::HandleRpc;

use crate::error::Error as ServerError;
use crate::extension::protocols::e2e;
use crate::node::HandshakeFailure;
use crate::node::HandshakePeer;
use crate::node::Node;
use crate::processor::handshake::decode_handshake_payload;
use crate::remote_endpoint::RemoteRpcEndpoint;
use crate::seed::validate_seed_peers;
use crate::seed::Seed;

/// Default page size when `listPeerMeasurements` omits `limit`.
const DEFAULT_PEER_MEASUREMENT_PAGE_SIZE: u32 = 100;
/// Maximum page size accepted by `listPeerMeasurements`.
const MAX_PEER_MEASUREMENT_PAGE_SIZE: u32 = 1_000;

/// Implements [`HandleRpc`] on [`Node`] with target-appropriate `Send` bounds.
macro_rules! impl_node_rpc {
    ($(($req:ty => $resp:ty) ($self:ident, $arg:pat_param) $body:block)+) => {
        $(
            #[cfg_attr(all(feature = "browser", target_family = "wasm"), async_trait(?Send))]
            #[cfg_attr(not(all(feature = "browser", target_family = "wasm")), async_trait)]
            impl HandleRpc<$req, $resp> for Node {
                async fn handle_rpc(&$self, $arg: $req) -> Result<$resp> $body
            }
        )+
    };
}

impl_node_rpc! {
    (ConnectPeerViaHttpRequest => ConnectPeerViaHttpResponse) (self, req) {
        let ConnectPeerViaHttpRequest { url, api_token } = req;
        let endpoint = RemoteRpcEndpoint::parse(url.as_str())?;
        let attempt = self
            .connect_peer_via_http(&endpoint, api_token.as_deref(), HandshakePeer::Any)
            .await
            .map_err(ServerError::from)?;
        Ok(ConnectPeerViaHttpResponse {
            did: attempt.peer().to_string(),
        })
    }

    (ConnectWithDidRequest => ConnectWithDidResponse) (self, req) {
        let did = s2d(&req.did)?;
        self.connect_with_did(did).await?;
        Ok(ConnectWithDidResponse {})
    }

    (ConnectWithSeedRequest => ConnectWithSeedResponse) (self, req) {
        let seed = Seed::from(req);

        // The document is validated as a set before any entry is dialed: an invalid or
        // ambiguous document dials nothing, and a peer listed twice is dialed once.
        let peers = validate_seed_peers(seed.peers).map_err(ServerError::from)?;

        let mut tasks = Vec::with_capacity(peers.len());
        for peer in peers {
            if !self.owes_seed_dial(peer.did())? {
                continue;
            }
            tasks.push(async move {
                match self
                    .connect_peer_via_http(
                        peer.endpoint(),
                        peer.api_token(),
                        HandshakePeer::Pinned(peer.did()),
                    )
                    .await
                {
                    // A peer whose slot is owned by another attempt is being taken care of.
                    Ok(_) | Err(HandshakeFailure::InFlight { .. }) => Ok(()),
                    Err(HandshakeFailure::Failed(error)) => Err(Error::from(error)),
                }
            });
        }

        join_all(tasks).await.into_iter().collect::<Result<()>>()?;
        Ok(ConnectWithSeedResponse {})
    }

    (ListPeersRequest => ListPeersResponse) (self, _req) {
        let peers = self
            .swarm
            .peers()
            .into_iter()
            .map(crate::rpc_dto::peer_info)
            .collect();
        Ok(ListPeersResponse { peers })
    }

    (CreateOfferRequest => CreateOfferResponse) (self, req) {
        let did = s2d(&req.did)?;
        let offer_payload = self
            .swarm
            .create_offer(did)
            .await
            .map_err(ServerError::CreateOffer)?;
        let encoded = offer_payload
            .encode()
            .map_err(|_| ServerError::EncodeError)?;
        Ok(CreateOfferResponse {
            offer: encoded.to_string(),
        })
    }

    (AnswerOfferRequest => AnswerOfferResponse) (self, req) {
        if req.offer.is_empty() {
            return Err(Error::invalid_params("Offer is empty"));
        }
        let encoded = Encoded::from(req.offer);
        let offer_payload = decode_handshake_payload(&encoded)?;

        // The reply is the answer: the caller's offer, carried out of band, prevails over this
        // node's own sent overlay offer to the caller (`Law (Tie-break)`), so a caller without
        // the API token, which cannot reach `acceptAnswer`, is never handed a counter-offer.
        let answer_payload = match self
            .swarm
            .answer_offer_step(offer_payload)
            .await
            .map_err(ServerError::AnswerOffer)?
        {
            rings_core::swarm::OfferReply::Answer(Some(payload)) => payload,
            rings_core::swarm::OfferReply::Answer(None) => {
                return Err(ServerError::AnswerOffer(
                    rings_core::error::Error::Transport(
                        rings_transport::error::Error::UnsupportedOperation(
                            "HTTP answerOffer requires a responder reply payload".to_string(),
                        ),
                    ),
                )
                .into());
            }
            rings_core::swarm::OfferReply::CounterOffer(payload) => payload,
        };

        tracing::debug!("connect_peer_via_ice response: {:?}", answer_payload);
        let encoded = answer_payload
            .encode()
            .map_err(|_| ServerError::EncodeError)?;
        Ok(AnswerOfferResponse {
            answer: encoded.to_string(),
        })
    }

    (AcceptAnswerRequest => AcceptAnswerResponse) (self, req) {
        if req.answer.is_empty() {
            return Err(Error::invalid_params("Answer is empty"));
        }
        let encoded = Encoded::from(req.answer);
        let answer_payload = decode_handshake_payload(&encoded)?;
        answer_payload.transaction.signer();

        let next_offer = match self
            .swarm
            .accept_answer_step(answer_payload)
            .await
            .map_err(ServerError::AcceptAnswer)?
        {
            Some(payload) => Some(
                payload
                    .encode()
                    .map_err(|_| ServerError::EncodeError)?
                    .to_string(),
            ),
            None => None,
        };
        Ok(AcceptAnswerResponse { next_offer })
    }

    (DisconnectRequest => DisconnectResponse) (self, req) {
        let did = s2d(&req.did)?;
        self.disconnect(did).await?;
        Ok(DisconnectResponse {})
    }

    (SendBackendMessageRequest => SendBackendMessageResponse) (self, req) {
        let destination = s2d(&req.destination_did)?;
        let payload = base64::decode(req.data.as_str())
            .map_err(|e| Error::invalid_params(format!("data is not valid base64: {e:?}")))?;
        self.send_app_namespace(destination, &req.namespace, bytes::Bytes::from(payload))
            .await?;
        Ok(SendBackendMessageResponse {})
    }

    (SendE2eHandshakeRequest => SendE2eHandshakeResponse) (self, req) {
        let destination = s2d(&req.destination_did)?;
        let tx_id = self.send_e2e_handshake(destination).await?;
        Ok(SendE2eHandshakeResponse {
            tx_id: tx_id.to_string(),
        })
    }

    (SendE2eMessageRequest => SendE2eMessageResponse) (self, req) {
        let destination = s2d(&req.destination_did)?;
        let recipient_public_key = s2kem_pk(&req.recipient_public_key)?;
        let payload = base64::decode(req.data.as_str())
            .map_err(|e| Error::invalid_params(format!("data is not valid base64: {e:?}")))?;
        let frame_len = if req.max_plaintext_frame_len == 0 {
            e2e::DEFAULT_E2E_PLAINTEXT_FRAME_LEN
        } else {
            req.max_plaintext_frame_len as usize
        };

        let stream_id = self
            .send_e2e_message_with_frame_len(destination, recipient_public_key, &payload, frame_len)
            .await?;
        Ok(SendE2eMessageResponse {
            stream_id: stream_id.to_string(),
        })
    }

    (PublishMessageToTopicRequest => PublishMessageToTopicResponse) (self, req) {
        self.append_text_element(&req.topic, req.data).await?;
        Ok(PublishMessageToTopicResponse {})
    }

    (FetchTopicMessagesRequest => FetchTopicMessagesResponse) (self, req) {
        let skip = usize::try_from(req.skip).map_err(|_| {
            Error::invalid_params("skip must be a non-negative integer within platform bounds")
        })?;
        let data = self.fetch_text_elements(&req.topic, skip).await?;
        Ok(FetchTopicMessagesResponse { data })
    }

    (RegisterServiceRequest => RegisterServiceResponse) (self, req) {
        self.register_service(&req.name).await?;
        Ok(RegisterServiceResponse {})
    }

    (LookupServiceRequest => LookupServiceResponse) (self, req) {
        let dids = self.fetch_text_elements(&req.name, 0).await?;
        Ok(LookupServiceResponse { dids })
    }

    (LookupOnlineNodesRequest => LookupOnlineNodesResponse) (self, req) {
        let nodes = self.lookup_online_nodes(req.include_expired).await?;
        Ok(LookupOnlineNodesResponse {
            nodes: crate::rpc_dto::online_node_descriptor_infos(nodes)?,
        })
    }

    (LookupOnionExitsRequest => LookupOnionExitsResponse) (self, req) {
        let exits = self
            .lookup_onion_exits(&req.service, req.include_expired)
            .await?;
        Ok(LookupOnionExitsResponse {
            exits: crate::rpc_dto::onion_exit_descriptor_infos(exits)?,
        })
    }

    (NodeInfoRequest => NodeInfoResponse) (self, _req) {
        self.get_node_info()
            .await
            .map_err(|_| Error::new(ErrorCode::InternalError))
    }

    (PeerMeasurementRequest => PeerMeasurementResponse) (self, req) {
        let did = s2d(&req.did)?;
        Ok(PeerMeasurementResponse {
            measurement: crate::rpc_dto::optional_peer_measurement_info(
                self.peer_measurement(did).await,
            ),
        })
    }

    (ListPeerMeasurementsRequest => ListPeerMeasurementsResponse) (self, req) {
        let (after, limit) = peer_measurement_page_request(&req)?;
        let page = self.peer_measurements_page(after, limit).await;
        Ok(ListPeerMeasurementsResponse {
            measurements: crate::rpc_dto::peer_measurement_infos(page.measurements),
            next_cursor: page.next_cursor.map(|did| did.to_string()),
        })
    }

    (NodeDidRequest => NodeDidResponse) (self, _req) {
        Ok(NodeDidResponse {
            did: self.did().to_string(),
            wire_version: Some(WIRE_VERSION),
        })
    }
}

/// Validates and decodes the cursor and bounded page size of a `listPeerMeasurements` request.
fn peer_measurement_page_request(
    request: &ListPeerMeasurementsRequest,
) -> Result<(Option<Did>, NonZeroUsize)> {
    let requested = request.limit.unwrap_or(DEFAULT_PEER_MEASUREMENT_PAGE_SIZE);
    let limit = usize::try_from(requested)
        .ok()
        .and_then(NonZeroUsize::new)
        .filter(|limit| limit.get() <= MAX_PEER_MEASUREMENT_PAGE_SIZE as usize)
        .ok_or_else(|| {
            Error::invalid_params(format!(
                "measurement page limit must be between 1 and {MAX_PEER_MEASUREMENT_PAGE_SIZE}"
            ))
        })?;
    let after = request.cursor.as_deref().map(s2d).transpose()?;
    Ok((after, limit))
}

/// Get did from string or return InvalidParam Error
fn s2d(s: &str) -> Result<Did> {
    Did::from_str(s).map_err(|_| Error::invalid_params(format!("Invalid Did: {s}")))
}

/// Parses a Base58Check or hex-encoded `Secp256k1MlKem768PublicKey`, or returns `InvalidParams`.
fn s2kem_pk(s: &str) -> Result<Secp256k1MlKem768PublicKey> {
    Secp256k1MlKem768PublicKey::from_encoded_str(s)
        .map_err(|_| Error::invalid_params("Invalid Secp256k1MlKem768 public key"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_measurement_page_request_applies_defaults_and_parses_cursor() {
        let request = ListPeerMeasurementsRequest {
            limit: None,
            cursor: Some(Did::from(2_u32).to_string()),
        };
        let (after, limit) = peer_measurement_page_request(&request)
            .unwrap_or_else(|error| panic!("bounded page request must parse: {error}"));
        assert_eq!(after, Some(Did::from(2_u32)));
        assert_eq!(limit.get(), DEFAULT_PEER_MEASUREMENT_PAGE_SIZE as usize);
    }

    #[test]
    fn peer_measurement_page_rejects_unbounded_or_zero_limit() {
        let too_large = ListPeerMeasurementsRequest {
            limit: Some(MAX_PEER_MEASUREMENT_PAGE_SIZE + 1),
            cursor: None,
        };
        let zero = ListPeerMeasurementsRequest {
            limit: Some(0),
            cursor: None,
        };
        assert!(peer_measurement_page_request(&too_large).is_err());
        assert!(peer_measurement_page_request(&zero).is_err());
    }
}
