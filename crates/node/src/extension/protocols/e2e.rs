//! Session-keyed end-to-end authenticated encryption (`"e2e"` built-in extension).
//!
//! Peers negotiate secp256k1 session encryption keys via [`E2eHandshakeRequest`] and
//! [`E2eHandshakeResponse`], and exchange per-frame ephemeral-key ECIES
//! (`ECDH` + `HKDF-SHA256` + `ChaCha20-Poly1305`) stream frames ([`E2eStreamFrame`]) serialized as
//! [`E2ePacket`] payloads under [`ProtocolId::E2E`](rings_core::message::ProtocolId::E2E).
//!
//! ## Session-Key Binding, Multi-Curve Support & Bounded Inbox Conservation
//!
//! Every [`MessagePayload`](rings_core::message::MessagePayload) already proves via
//! [`Delegation`](rings_core::delegation::Delegation) that `origin_delegatee` is an authorized
//! secp256k1 session key for `origin` (regardless of whether `origin` is `Secp256k1`, `Eip191`,
//! `Bip137`, `Ed25519`, `Secp256r1`, or `Bls12381`, or held inside an external wallet).
//!
//! [`E2eProtocol::decode`] binds every handshake public key and stream `sender_public_key` directly
//! to `wire.origin_delegatee` (`Did::from(pk.address()) == wire.origin_delegatee`) and bounds each
//! frame's ciphertext to [`MAX_E2E_FRAME_CIPHERTEXT_BYTES`]. The `"e2e"` interpreter shell then
//! opens every inbound [`E2eStreamFrame`] against the node's active and retained session keys
//! (`decryption_keys_at`), dropping undecryptable or unauthenticated frames before they enter the
//! bounded inbox, which enforces both [`E2E_EVENT_CAPACITY`] and [`MAX_E2E_INBOX_BYTES`].

mod stream;

use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;

use bytes::Bytes;
use rings_core::dht::Did;
use rings_core::ecc::elgamal::impls::secp256k1;
use rings_core::ecc::PublicKey;
use serde::Deserialize;
use serde::Serialize;
pub use stream::decrypt_stream;
pub use stream::encrypt_stream_frames;
pub use stream::encrypt_stream_frames_with_rng;
pub use stream::encrypt_stream_with_rng;
pub use stream::ensure_public_key_matches_did;
pub use stream::ensure_valid_public_key;
pub use stream::E2eStreamDecryptor;
pub use stream::E2eStreamEncryptor;
pub use stream::E2eStreamFrames;

use crate::error::Error;
use crate::extension::ext::Ctx;
use crate::extension::ext::EffectScope;
use crate::extension::ext::Interpret;
use crate::extension::ext::Protocol;
use crate::extension::ext::Reject;
use crate::extension::ext::Transition;
use crate::extension::ext::Wire;

/// Built-in extension namespace for session-keyed E2E messaging.
pub const NAMESPACE: &str = "e2e";

/// Plaintext bytes per logical E2E block unit.
pub const E2E_PLAINTEXT_BLOCK_LEN: usize = secp256k1::PLAINTEXT_BLOCK_SIZE;

/// Default plaintext bytes per encrypted E2E stream frame.
pub const DEFAULT_E2E_PLAINTEXT_FRAME_LEN: usize = E2E_PLAINTEXT_BLOCK_LEN * 16;

/// Byte length of the Poly1305 authentication tag.
pub(super) const E2E_AEAD_TAG_LEN: usize = 16;

/// Maximum plaintext bytes carried by a single [`E2eStreamFrame`] (`1 MiB`).
pub const MAX_E2E_FRAME_PLAINTEXT_BYTES: usize = 1024 * 1024;

/// Maximum ciphertext bytes carried by a single [`E2eStreamFrame`] (`1 MiB` + 16-byte AEAD tag).
pub const MAX_E2E_FRAME_CIPHERTEXT_BYTES: usize = MAX_E2E_FRAME_PLAINTEXT_BYTES + E2E_AEAD_TAG_LEN;

/// Maximum serialized [`E2ePacket`] byte length accepted before deserialization (`1 MiB` + 16-byte
/// AEAD tag + 160-byte fixed header ceiling), preventing multi-megabyte chunked `AppMessage`
/// payloads from transiently allocating a second buffer inside `rings_codec::deserialize` (R2-05).
pub const MAX_E2E_PACKET_WIRE_BYTES: usize = MAX_E2E_FRAME_CIPHERTEXT_BYTES + 160;

/// Maximum E2E events retained in a provider's bounded E2E inbox before further events drop.
pub const E2E_EVENT_CAPACITY: usize = 4096;

/// Maximum total retained heap bytes across all queued events in a provider's E2E inbox (`16 MiB`),
/// preserving bounded memory after `NamespaceRouter` releases its dispatch permit.
pub const MAX_E2E_INBOX_BYTES: usize = 16 * 1024 * 1024;

/// Identifier shared by all frames of one encrypted E2E stream.
pub type E2eStreamId = uuid::Uuid;

/// Result alias for E2E protocol operations.
pub type Result<T> = std::result::Result<T, E2eError>;

/// Errors produced by session-keyed E2E handshake validation, framing, and AEAD encryption.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum E2eError {
    /// Public key does not hash to the expected delegatee DID.
    #[error("E2E public key DID mismatch: expected {expected}, got {actual}")]
    PublicKeyDidMismatch {
        /// Expected delegatee DID.
        expected: Did,
        /// Actual DID derived from the carried public key.
        actual: Did,
    },
    /// Compressed secp256k1 point failed curve validation.
    #[error("invalid E2E secp256k1 public key: {0}")]
    InvalidPublicKey(String),
    /// Frame ciphertext length lies outside `E2E_AEAD_TAG_LEN..=MAX_E2E_FRAME_CIPHERTEXT_BYTES`.
    #[error("E2E frame ciphertext size {actual} outside {min}..={max}")]
    CiphertextSizeOutOfBounds {
        /// Observed ciphertext byte length.
        actual: usize,
        /// Minimum valid AEAD ciphertext length (tag bytes).
        min: usize,
        /// Maximum permitted ciphertext byte length per frame.
        max: usize,
    },
    /// Caller-requested plaintext frame chunk exceeds [`MAX_E2E_FRAME_PLAINTEXT_BYTES`].
    #[error("E2E plaintext frame size {actual} exceeds maximum {max}")]
    PlaintextFrameTooLarge {
        /// Requested plaintext byte length.
        actual: usize,
        /// Maximum permitted plaintext byte length per frame.
        max: usize,
    },
    /// Frame targets a recipient session public key not held in this decryptor's key ring.
    #[error("recipient session key unavailable for E2E stream frame")]
    RecipientKeyUnavailable {
        /// Target recipient session public key named on the frame.
        recipient_public_key: PublicKey<33>,
    },
    /// Frame carries a stream identifier different from the decryptor's stream.
    #[error("E2E stream id mismatch: expected {expected}, got {actual}")]
    StreamIdMismatch {
        /// Expected stream UUID.
        expected: E2eStreamId,
        /// Observed stream UUID on the frame.
        actual: E2eStreamId,
    },
    /// Frame carries a conflicting payload for an already-buffered sequence or final marker.
    #[error("E2E frame sequence mismatch: expected {expected}, got {actual}")]
    FrameSequenceMismatch {
        /// Expected sequence number.
        expected: u64,
        /// Observed sequence number.
        actual: u64,
    },
    /// Out-of-order frame lies beyond the bounded reorder window.
    #[error(
        "E2E frame {actual} exceeds reorder window {window} from next sequence {next_sequence}"
    )]
    FrameReorderWindowExceeded {
        /// Next contiguous sequence awaited by the decryptor.
        next_sequence: u64,
        /// Observed sequence number on the frame.
        actual: u64,
        /// Maximum permitted lookahead window.
        window: u64,
    },
    /// Stream sequence number overflowed `u64::MAX`.
    #[error("E2E frame sequence overflow")]
    FrameSequenceOverflow,
    /// Frame arrived or was emitted after the stream's final frame.
    #[error("E2E frame after final frame")]
    FrameAfterFinal,
    /// Stream ended before an authenticated final frame was observed.
    #[error("E2E stream missing final frame")]
    MissingFinalFrame,
    /// Stream made no contiguous decryption progress within its stall deadline.
    #[error(
        "E2E stream stalled at sequence {next_sequence} after {stalled_ms} ms ({buffered} buffered)"
    )]
    StreamStalled {
        /// Next missing sequence number blocking contiguous release.
        next_sequence: u64,
        /// Number of future frames currently buffered ahead of the gap.
        buffered: usize,
        /// Elapsed milliseconds since last contiguous progress.
        stalled_ms: u128,
    },
    /// Key derivation or ChaCha20-Poly1305 sealing failed on the sender.
    #[error("E2E encryption failed: {0}")]
    EncryptionFailed(String),
    /// Key derivation or ChaCha20-Poly1305 opening failed on the recipient.
    #[error("E2E decryption failed: {0}")]
    DecryptionFailed(String),
    /// Wire encoding or decoding of an [`E2ePacket`] failed.
    #[error("E2E packet codec error: {0}")]
    Codec(String),
}

/// An invitation to start E2E encryption with the requester's active session public key.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub struct E2eHandshakeRequest {
    /// Compressed secp256k1 session public key owned by `origin_delegatee`.
    pub requester_public_key: PublicKey<33>,
}

/// An acceptance of an E2E handshake with the responder's active session public key.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub struct E2eHandshakeResponse {
    /// Compressed secp256k1 session public key owned by `origin_delegatee`.
    pub responder_public_key: PublicKey<33>,
}

/// One ordered ECIES-authenticated stream frame.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct E2eStreamFrame {
    /// Stream identifier shared by all frames in this body stream.
    pub stream_id: E2eStreamId,
    /// Session public key owned by the sender's `origin_delegatee` DID.
    pub sender_public_key: PublicKey<33>,
    /// Recipient session public key this frame was encrypted to (bound in AEAD AAD).
    pub recipient_public_key: PublicKey<33>,
    /// Per-frame ephemeral secp256k1 public key for ECDH key agreement.
    pub ephemeral_public_key: PublicKey<33>,
    /// Monotonic frame counter checked by the decryptor and bound in AEAD AAD.
    pub sequence: u64,
    /// End-of-stream marker authenticated by AEAD AAD and the transaction signature.
    pub is_final: bool,
    /// ChaCha20-Poly1305 ciphertext and 16-byte authentication tag.
    pub ciphertext: Vec<u8>,
}

impl E2eHandshakeRequest {
    /// Build a handshake request for a sender session public key.
    pub fn new(requester_public_key: PublicKey<33>) -> Self {
        Self {
            requester_public_key,
        }
    }

    /// Verify that the requester public key hashes to `requester_delegatee` and lies on secp256k1.
    pub fn verify_requester(&self, requester_delegatee: Did) -> Result<()> {
        ensure_valid_public_key(self.requester_public_key)?;
        ensure_public_key_matches_did(self.requester_public_key, requester_delegatee)
    }
}

impl E2eHandshakeResponse {
    /// Build a handshake response for a responder session public key.
    pub fn new(responder_public_key: PublicKey<33>) -> Self {
        Self {
            responder_public_key,
        }
    }

    /// Verify that the responder public key hashes to `responder_delegatee` and lies on secp256k1.
    pub fn verify_responder(&self, responder_delegatee: Did) -> Result<()> {
        ensure_valid_public_key(self.responder_public_key)?;
        ensure_public_key_matches_did(self.responder_public_key, responder_delegatee)
    }
}

impl E2eStreamFrame {
    /// Verify that `ciphertext.len()` lies within `E2E_AEAD_TAG_LEN..=MAX_E2E_FRAME_CIPHERTEXT_BYTES`.
    pub fn verify_ciphertext_bounds(&self) -> Result<()> {
        let actual = self.ciphertext.len();
        if !(E2E_AEAD_TAG_LEN..=MAX_E2E_FRAME_CIPHERTEXT_BYTES).contains(&actual) {
            return Err(E2eError::CiphertextSizeOutOfBounds {
                actual,
                min: E2E_AEAD_TAG_LEN,
                max: MAX_E2E_FRAME_CIPHERTEXT_BYTES,
            });
        }
        Ok(())
    }

    /// Verify that `sender_public_key` hashes to `sender_delegatee`, all public keys on the frame
    /// are valid non-identity secp256k1 curve points, and `ciphertext` satisfies frame bounds.
    pub fn verify_sender(&self, sender_delegatee: Did) -> Result<()> {
        self.verify_ciphertext_bounds()?;
        ensure_valid_public_key(self.sender_public_key)?;
        ensure_public_key_matches_did(self.sender_public_key, sender_delegatee)?;
        ensure_valid_public_key(self.recipient_public_key)?;
        ensure_valid_public_key(self.ephemeral_public_key)
    }

    /// Logical ciphertext block count (`>= 1` for every valid AEAD frame, including an empty
    /// final frame carrying only the 16-byte authentication tag).
    pub fn ciphertext_blocks(&self) -> usize {
        self.ciphertext
            .len()
            .saturating_sub(E2E_AEAD_TAG_LEN)
            .div_ceil(E2E_PLAINTEXT_BLOCK_LEN)
            .max(1)
    }
}

/// Canonical wire union carried inside `AppMessage { proto: ProtocolId::E2E, payload }`.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub enum E2ePacket {
    /// Session-key discovery request (`0`).
    HandshakeRequest(E2eHandshakeRequest),
    /// Session-key discovery response (`1`).
    HandshakeResponse(E2eHandshakeResponse),
    /// Encrypted stream frame (`2`).
    StreamFrame(E2eStreamFrame),
}

impl E2ePacket {
    /// Serialize this packet into canonical `rings_codec` payload bytes.
    pub fn encode(&self) -> Result<Bytes> {
        if let Self::StreamFrame(frame) = self {
            frame.verify_ciphertext_bounds()?;
        }
        rings_codec::serialize(self)
            .map(Bytes::from)
            .map_err(|err| E2eError::Codec(err.to_string()))
    }

    /// Deserialize an [`E2ePacket`] from canonical `rings_codec` payload bytes, enforcing both
    /// pre-decode wire size (`MAX_E2E_PACKET_WIRE_BYTES`) and frame ciphertext bounds.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_E2E_PACKET_WIRE_BYTES {
            return Err(E2eError::CiphertextSizeOutOfBounds {
                actual: bytes.len(),
                min: E2E_AEAD_TAG_LEN,
                max: MAX_E2E_FRAME_CIPHERTEXT_BYTES,
            });
        }
        let packet: Self =
            rings_codec::deserialize(bytes).map_err(|err| E2eError::Codec(err.to_string()))?;
        if let Self::StreamFrame(frame) = &packet {
            frame.verify_ciphertext_bounds()?;
        }
        Ok(packet)
    }

    /// Verify that the public key carried by this packet belongs to `origin_delegatee` and that
    /// all carried curve points and ciphertext bounds are valid.
    pub fn verify_origin_delegatee(&self, origin_delegatee: Did) -> Result<()> {
        match self {
            Self::HandshakeRequest(req) => req.verify_requester(origin_delegatee),
            Self::HandshakeResponse(resp) => resp.verify_responder(origin_delegatee),
            Self::StreamFrame(frame) => frame.verify_sender(origin_delegatee),
        }
    }
}

/// One inbound E2E handshake or decrypted stream-frame event retained by
/// [`Provider`](crate::provider::Provider).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct E2eEvent {
    /// Event kind (`"handshakeRequest"`, `"handshakeResponse"`, or `"streamFrame"`).
    pub kind: String,
    /// Verified sender account DID.
    pub from: String,
    /// Sender / responder compressed secp256k1 session public key when present.
    pub public_key: Option<String>,
    /// Recipient compressed secp256k1 session public key for `"streamFrame"` events.
    pub recipient_public_key: Option<String>,
    /// Per-frame ECIES ephemeral secp256k1 public key for `"streamFrame"` events.
    pub ephemeral_public_key: Option<String>,
    /// Stream UUID for `"streamFrame"` events.
    pub stream_id: Option<String>,
    /// Stream sequence number for `"streamFrame"` events.
    pub sequence: Option<u64>,
    /// Whether this frame terminates the stream.
    pub is_final: Option<bool>,
    /// Logical ciphertext block count reported for `"streamFrame"` events.
    pub ciphertext_blocks: Option<usize>,
    /// Base64-encoded ciphertext payload for `"streamFrame"` events.
    pub ciphertext: Option<String>,
    /// Base64-encoded AEAD-authenticated plaintext payload for `"streamFrame"` events.
    pub plaintext: Option<String>,
}

impl E2eEvent {
    /// Deterministic upper-bound byte footprint of this event inside [`E2eInbox`].
    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.kind.len())
            .saturating_add(self.from.len())
            .saturating_add(self.public_key.as_ref().map_or(0, String::len))
            .saturating_add(self.recipient_public_key.as_ref().map_or(0, String::len))
            .saturating_add(self.ephemeral_public_key.as_ref().map_or(0, String::len))
            .saturating_add(self.stream_id.as_ref().map_or(0, String::len))
            .saturating_add(self.ciphertext.as_ref().map_or(0, String::len))
            .saturating_add(self.plaintext.as_ref().map_or(0, String::len))
    }
}

/// Snapshot returned when draining retained E2E events from [`Provider`](crate::provider::Provider).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TakeE2eEventsResponse {
    /// Events retained since the previous drain.
    pub events: Vec<E2eEvent>,
    /// Cumulative events dropped since provider creation because the bounded inbox was full.
    pub dropped: u64,
}

/// Synchronized state inside [`E2eInbox`] tracking both event count and retained heap bytes.
#[derive(Default)]
struct E2eInboxState {
    /// Queued inbound E2E events awaiting drain.
    events: Vec<E2eEvent>,
    /// Total [`E2eEvent::retained_bytes`] currently held in `events`.
    queued_bytes: usize,
}

/// Bounded in-memory buffer retaining inbound E2E events until drained by the host.
#[derive(Default)]
pub(crate) struct E2eInbox {
    /// Synchronized queue and byte ledger.
    state: Mutex<E2eInboxState>,
    /// Cumulative count of events dropped because count or byte capacity was reached.
    dropped: AtomicU64,
}

impl E2eInbox {
    /// Drains all retained E2E events and returns them alongside the cumulative drop counter.
    pub(crate) fn take(&self) -> crate::error::Result<TakeE2eEventsResponse> {
        let mut state = self.state.lock().map_err(|_| Error::Lock)?;
        state.queued_bytes = 0;
        Ok(TakeE2eEventsResponse {
            events: std::mem::take(&mut state.events),
            dropped: self.dropped.load(Ordering::Relaxed),
        })
    }

    /// Appends an E2E event to the bounded inbox if both [`E2E_EVENT_CAPACITY`] and
    /// [`MAX_E2E_INBOX_BYTES`] admit it; otherwise increments `dropped`.
    pub(crate) fn push(&self, event: E2eEvent) -> crate::error::Result<()> {
        let event_bytes = event.retained_bytes();
        let mut state = self.state.lock().map_err(|_| Error::Lock)?;
        let next_bytes = state.queued_bytes.saturating_add(event_bytes);
        if state.events.len() < E2E_EVENT_CAPACITY && next_bytes <= MAX_E2E_INBOX_BYTES {
            state.queued_bytes = next_bytes;
            state.events.push(event);
        } else {
            let dropped = self
                .dropped
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            tracing::debug!(
                dropped,
                queued_events = state.events.len(),
                queued_bytes = state.queued_bytes,
                event_bytes,
                "provider E2E event inbox full; event dropped"
            );
        }
        Ok(())
    }
}

/// Verified inbound E2E event handed to [`E2eProtocol::step`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedE2ePacket {
    /// Authenticated sender account DID (`Wire::from`).
    pub from: Did,
    /// Decoded and delegatee-verified E2E packet.
    pub packet: E2ePacket,
}

/// Pure effect algebra emitted by [`E2eProtocol`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum E2eEffect {
    /// Reply to `to` with this node's active session [`E2eHandshakeResponse`].
    ReplyHandshake {
        /// Destination peer account DID.
        to: Did,
    },
    /// Record an inbound [`E2ePacket`] in the provider's bounded E2E event inbox.
    RecordEvent {
        /// Authenticated sender account DID.
        from: Did,
        /// Verified packet to decrypt (if a stream frame) and project into an [`E2eEvent`].
        packet: E2ePacket,
    },
}

/// Pure built-in `"e2e"` protocol state machine.
#[derive(Default)]
pub struct E2eProtocol;

impl Protocol for E2eProtocol {
    type State = ();
    type Event = VerifiedE2ePacket;
    type Effect = E2eEffect;

    fn namespace(&self) -> &str {
        NAMESPACE
    }

    fn init(&self) {}

    fn decode(&self, wire: Wire<'_>) -> std::result::Result<Self::Event, Reject> {
        let packet = E2ePacket::decode(wire.payload).map_err(|err| Reject(err.to_string()))?;
        packet
            .verify_origin_delegatee(wire.origin_delegatee)
            .map_err(|err| Reject(err.to_string()))?;
        Ok(VerifiedE2ePacket {
            from: wire.from,
            packet,
        })
    }

    fn step(&self, ctx: Ctx<'_, ()>, event: VerifiedE2ePacket) -> Transition<(), E2eEffect> {
        let needs_reply =
            matches!(event.packet, E2ePacket::HandshakeRequest(_)) && event.from != ctx.did;
        let mut effects = Vec::with_capacity(if needs_reply { 2 } else { 1 });
        effects.push(E2eEffect::RecordEvent {
            from: event.from,
            packet: event.packet,
        });
        if needs_reply {
            effects.push(E2eEffect::ReplyHandshake { to: event.from });
        }
        Transition::with((), effects)
    }
}

/// Imperative interpreter shell for [`E2eProtocol`].
pub(crate) struct E2eInterpret {
    /// Bounded inbox shared with [`Node::take_e2e_events`](crate::node::Node::take_e2e_events).
    inbox: Arc<E2eInbox>,
}

impl E2eInterpret {
    /// Bind an E2E interpreter to `inbox`.
    pub(crate) fn new(inbox: Arc<E2eInbox>) -> Self {
        Self { inbox }
    }
}

#[cfg_attr(rings_browser, async_trait::async_trait(?Send))]
#[cfg_attr(rings_native, async_trait::async_trait)]
impl Interpret for E2eInterpret {
    type Effect = E2eEffect;

    async fn run(
        &self,
        scope: &EffectScope,
        effect: E2eEffect,
    ) -> crate::error::Result<Vec<Bytes>> {
        match effect {
            E2eEffect::ReplyHandshake { to } => {
                let delegatee = scope.active_delegatee_key()?;
                let responder_public_key = delegatee.delegatee_public_key();
                let payload =
                    E2ePacket::HandshakeResponse(E2eHandshakeResponse::new(responder_public_key))
                        .encode()?;
                scope.try_send_with_delegatee_best_effort(to, payload, &delegatee)?;
            }
            E2eEffect::RecordEvent { from, packet } => {
                let event = if matches!(packet, E2ePacket::StreamFrame(_)) {
                    let keys = scope.decryption_keys_at(scope.now_ms());
                    e2e_event_from_packet(from, &packet, &keys)?
                } else {
                    e2e_event_from_packet(from, &packet, &[])?
                };
                if let Some(event) = event {
                    self.inbox.push(event)?;
                }
            }
        }
        Ok(Vec::new())
    }
}

/// Converts a verified `(from, packet)` pair into its JSON-safe [`E2eEvent`], opening
/// [`E2ePacket::StreamFrame`] payloads against `decryption_keys` and dropping frames that fail
/// recipient-key matching or ChaCha20-Poly1305 authentication.
fn e2e_event_from_packet(
    from: Did,
    packet: &E2ePacket,
    decryption_keys: &[rings_core::delegation::DelegateeKey],
) -> crate::error::Result<Option<E2eEvent>> {
    let from_str = from.to_string();
    Ok(match packet {
        E2ePacket::HandshakeRequest(request) => Some(E2eEvent {
            kind: "handshakeRequest".to_owned(),
            from: from_str,
            public_key: Some(public_key_json_string(request.requester_public_key)?),
            recipient_public_key: None,
            ephemeral_public_key: None,
            stream_id: None,
            sequence: None,
            is_final: None,
            ciphertext_blocks: None,
            ciphertext: None,
            plaintext: None,
        }),
        E2ePacket::HandshakeResponse(response) => Some(E2eEvent {
            kind: "handshakeResponse".to_owned(),
            from: from_str,
            public_key: Some(public_key_json_string(response.responder_public_key)?),
            recipient_public_key: None,
            ephemeral_public_key: None,
            stream_id: None,
            sequence: None,
            is_final: None,
            ciphertext_blocks: None,
            ciphertext: None,
            plaintext: None,
        }),
        E2ePacket::StreamFrame(frame) => {
            match stream::decrypt_ecies_frame_with_delegatee_keys(frame, decryption_keys) {
                Ok(plaintext_bytes) => Some(E2eEvent {
                    kind: "streamFrame".to_owned(),
                    from: from_str,
                    public_key: Some(public_key_json_string(frame.sender_public_key)?),
                    recipient_public_key: Some(public_key_json_string(frame.recipient_public_key)?),
                    ephemeral_public_key: Some(public_key_json_string(frame.ephemeral_public_key)?),
                    stream_id: Some(frame.stream_id.to_string()),
                    sequence: Some(frame.sequence),
                    is_final: Some(frame.is_final),
                    ciphertext_blocks: Some(frame.ciphertext_blocks()),
                    ciphertext: Some(base64::encode(&frame.ciphertext)),
                    plaintext: Some(base64::encode(&plaintext_bytes)),
                }),
                Err(err) => {
                    tracing::debug!(
                        sender = %from,
                        stream_id = %frame.stream_id,
                        sequence = frame.sequence,
                        error = %err,
                        "dropping undecryptable inbound E2E stream frame before inbox admission"
                    );
                    None
                }
            }
        }
    })
}

/// Encodes a 33-byte compressed public key as its canonical JSON string representation.
fn public_key_json_string(public_key: PublicKey<33>) -> crate::error::Result<String> {
    let value = serde_json::to_value(public_key)?;
    value.as_str().map(str::to_owned).ok_or(Error::InvalidData)
}

#[cfg(test)]
mod tests;
