//! Messages a processor sends: raw application payloads, namespaced [`AppMessage`] frames, and
//! session-keyed end-to-end encrypted handshakes and streams.

use bytes::Bytes;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use rings_core::dht::Did;
use rings_core::message::AppMessage;
use rings_core::message::ProtocolId;
use rings_core::swarm::application::ApplicationData;

use super::Processor;
use crate::error::Error;
use crate::error::Result;
use crate::extension::protocols::e2e;
use crate::extension::protocols::e2e::E2eHandshakeRequest;
use crate::extension::protocols::e2e::E2eHandshakeResponse;
use crate::extension::protocols::e2e::E2ePacket;
use crate::extension::protocols::e2e::E2eStreamDecryptor;
use crate::extension::protocols::e2e::E2eStreamFrame;

impl Processor {
    /// Send a raw (`ProtocolId::Raw`) application payload to `destination`.
    pub async fn send_message(&self, destination: Did, msg: &[u8]) -> Result<uuid::Uuid> {
        tracing::trace!(size = msg.len(), %destination, "send_message");

        self.swarm
            .send_message(ApplicationData::custom(msg), destination)
            .await
            .map_err(Error::SendMessage)
    }

    /// Send a raw (`ProtocolId::Raw`) application payload to an already connected peer without
    /// Chord routing.
    pub async fn send_direct_message(&self, destination: Did, msg: &[u8]) -> Result<uuid::Uuid> {
        tracing::trace!(size = msg.len(), %destination, "send_direct_message");

        self.swarm
            .send_direct_message(ApplicationData::custom(msg), destination)
            .await
            .map_err(Error::SendMessage)
    }

    /// Send a typed [`ProtocolId`] application payload to `destination` over the P2P overlay.
    pub async fn send_app(
        &self,
        destination: Did,
        proto: ProtocolId,
        payload: Bytes,
    ) -> Result<uuid::Uuid> {
        self.swarm
            .send_message(
                ApplicationData::App(AppMessage::new(proto, payload)),
                destination,
            )
            .await
            .map_err(Error::SendMessage)
    }

    /// Send a typed [`ProtocolId`] application payload to `destination` over the P2P overlay,
    /// signing the transaction with a caller-pinned `delegatee` session key.
    async fn send_app_with_delegatee(
        &self,
        destination: Did,
        proto: ProtocolId,
        payload: Bytes,
        delegatee: &rings_core::delegation::DelegateeKey,
    ) -> Result<uuid::Uuid> {
        self.swarm
            .send_message_with_delegatee(
                ApplicationData::App(AppMessage::new(proto, payload)),
                destination,
                delegatee,
            )
            .await
            .map_err(Error::SendMessage)
    }

    /// Send a typed [`ProtocolId`] application payload directly to an already connected peer.
    pub async fn send_direct_app(
        &self,
        destination: Did,
        proto: ProtocolId,
        payload: Bytes,
    ) -> Result<uuid::Uuid> {
        self.swarm
            .send_direct_message(
                ApplicationData::App(AppMessage::new(proto, payload)),
                destination,
            )
            .await
            .map_err(Error::SendMessage)
    }

    /// Send a namespaced application payload to `destination` over the P2P overlay.
    pub async fn send_app_namespace(
        &self,
        destination: Did,
        namespace: &str,
        payload: Bytes,
    ) -> Result<uuid::Uuid> {
        let proto = ProtocolId::from_namespace(namespace)
            .map_err(|err| Error::ExtensionError(err.to_string()))?;
        self.send_app(destination, proto, payload).await
    }

    /// Send a namespaced application payload directly to an already connected peer.
    pub async fn send_direct_app_namespace(
        &self,
        destination: Did,
        namespace: &str,
        payload: Bytes,
    ) -> Result<uuid::Uuid> {
        let proto = ProtocolId::from_namespace(namespace)
            .map_err(|err| Error::ExtensionError(err.to_string()))?;
        self.send_direct_app(destination, proto, payload).await
    }

    /// Synchronously admit a typed [`ProtocolId`] application payload send to `destination` over
    /// the P2P overlay without `.await`ing network I/O (`#1231`, `#1375`).
    pub fn try_send_app(&self, destination: Did, proto: ProtocolId, payload: Bytes) -> Result<()> {
        self.swarm
            .try_send_app(AppMessage::new(proto, payload), destination)
            .map_err(Error::SendMessage)
    }

    /// Synchronously admit a typed [`ProtocolId`] application payload send directly to an already
    /// connected peer `destination`.
    pub fn try_send_direct_app(
        &self,
        destination: Did,
        proto: ProtocolId,
        payload: Bytes,
    ) -> Result<()> {
        self.swarm
            .try_send_direct_app(AppMessage::new(proto, payload), destination)
            .map_err(Error::SendMessage)
    }

    /// Synchronously admit a namespaced application payload send to `destination` over the P2P
    /// overlay.
    pub fn try_send_app_namespace(
        &self,
        destination: Did,
        namespace: &str,
        payload: Bytes,
    ) -> Result<()> {
        let proto = ProtocolId::from_namespace(namespace)
            .map_err(|err| Error::ExtensionError(err.to_string()))?;
        self.try_send_app(destination, proto, payload)
    }

    /// Synchronously admit a namespaced application payload send directly to an already connected
    /// peer `destination`.
    pub fn try_send_direct_app_namespace(
        &self,
        destination: Did,
        namespace: &str,
        payload: Bytes,
    ) -> Result<()> {
        let proto = ProtocolId::from_namespace(namespace)
            .map_err(|err| Error::ExtensionError(err.to_string()))?;
        self.try_send_direct_app(destination, proto, payload)
    }

    /// Send an E2E handshake request advertising this node's active hybrid KEM session key to
    /// `destination`, pinning the same session key for both the request body and transaction proof.
    pub async fn send_e2e_handshake(&self, destination: Did) -> Result<uuid::Uuid> {
        let delegatee = self.delegatee_key();
        let public_key = delegatee.kem_public_key()?;
        let payload = E2ePacket::HandshakeRequest(E2eHandshakeRequest::new(public_key)).encode()?;
        self.send_app_with_delegatee(destination, ProtocolId::E2E, payload, &delegatee)
            .await
    }

    /// Send a post-quantum hybrid KEM-encrypted E2E message to `destination` under
    /// `recipient_public_key` (the peer's negotiated session encapsulation key).
    ///
    /// Returns the stream id shared by all emitted E2E stream frames.
    pub async fn send_e2e_message(
        &self,
        destination: Did,
        recipient_public_key: Secp256k1MlKem768PublicKey,
        msg: &[u8],
    ) -> Result<uuid::Uuid> {
        self.send_e2e_message_with_frame_len(
            destination,
            recipient_public_key,
            msg,
            e2e::DEFAULT_E2E_PLAINTEXT_FRAME_LEN,
        )
        .await
    }

    /// Send a post-quantum hybrid KEM-encrypted E2E stream with an explicit plaintext frame size,
    /// pinning one snapped `DelegateeKey` across every emitted frame so concurrent session renewal
    /// never desynchronizes `frame.sender_delegatee` from `origin_delegatee`.
    ///
    /// Returns the stream id shared by all emitted E2E stream frames.
    pub async fn send_e2e_message_with_frame_len(
        &self,
        destination: Did,
        recipient_public_key: Secp256k1MlKem768PublicKey,
        msg: &[u8],
        max_plaintext_frame_len: usize,
    ) -> Result<uuid::Uuid> {
        e2e::ensure_valid_public_key(recipient_public_key.secp256k1())?;
        let delegatee = self.delegatee_key();
        let sender_delegatee = delegatee.delegatee_did();
        let stream_id = self.rng().next_uuid();
        let frames = e2e::encrypt_stream_frames_with_rng(
            msg,
            stream_id,
            sender_delegatee,
            recipient_public_key,
            max_plaintext_frame_len,
            self.rng().clone(),
        )?
        .collect::<e2e::Result<Vec<_>>>()?;

        for frame in frames {
            let payload = E2ePacket::StreamFrame(frame).encode()?;
            self.send_app_with_delegatee(destination, ProtocolId::E2E, payload, &delegatee)
                .await?;
        }

        Ok(stream_id)
    }

    /// Verify an E2E handshake request against the sender's verified [`Delegation`](rings_core::delegation::Delegation)
    /// (`origin_delegatee` DID and `32`-byte KEM commitment digest) and return the requester's
    /// hybrid KEM session public key.
    pub fn verify_e2e_handshake_request(
        &self,
        requester_delegation: &rings_core::delegation::Delegation,
        request: &E2eHandshakeRequest,
    ) -> Result<Secp256k1MlKem768PublicKey> {
        request.verify_requester_with_kem_digest(
            requester_delegation.delegatee_did(),
            requester_delegation.delegatee_kem_digest(),
        )?;
        Ok(request.requester_public_key.clone())
    }

    /// Verify an E2E handshake response against the responder's verified [`Delegation`](rings_core::delegation::Delegation)
    /// (`origin_delegatee` DID and `32`-byte KEM commitment digest) and return the responder's
    /// hybrid KEM session public key.
    pub fn verify_e2e_handshake_response(
        &self,
        responder_delegation: &rings_core::delegation::Delegation,
        response: &E2eHandshakeResponse,
    ) -> Result<Secp256k1MlKem768PublicKey> {
        response.verify_responder_with_kem_digest(
            responder_delegation.delegatee_did(),
            responder_delegation.delegatee_kem_digest(),
        )?;
        Ok(response.responder_public_key.clone())
    }

    /// Create an E2E stream decryptor backed by this node's active and retained unexpired session
    /// [`DelegateeKey`](rings_core::delegation::DelegateeKey) ring (`#1153`); its stall deadline
    /// runs from now.
    pub fn e2e_stream_decryptor(
        &self,
        expected_sender_delegatee: Did,
        stream_id: e2e::E2eStreamId,
    ) -> E2eStreamDecryptor {
        let now_ms = self.clock().now_ms();
        E2eStreamDecryptor::with_delegatee_keys(
            stream_id,
            expected_sender_delegatee,
            self.decryption_keys_at(now_ms),
            now_ms,
        )
    }

    /// Decrypt one E2E stream frame arriving now with an already-created stream decryptor.
    /// Fails with [`e2e::E2eError::StreamStalled`] once the stream has made no progress for its
    /// stall deadline.
    pub fn decrypt_e2e_stream_frame(
        &self,
        decryptor: &mut E2eStreamDecryptor,
        frame: &E2eStreamFrame,
    ) -> Result<Vec<u8>> {
        Ok(decryptor.decrypt_next(frame, self.clock().now_ms())?)
    }

    /// Whether an E2E stream is still live now; poll it while no frame of the stream arrives,
    /// so a lost frame (the final one included) is reported rather than waited for.
    pub fn check_e2e_stream(&self, decryptor: &E2eStreamDecryptor) -> Result<()> {
        Ok(decryptor.check(self.clock().now_ms())?)
    }
}
