//! Session-keyed post-quantum hybrid end-to-end authenticated encryption (`"e2e"` built-in
//! extension, `#928`, `#1402`).
//!
//! Peers negotiate hybrid `Secp256k1MlKem768` session encapsulation keys via
//! [`E2eHandshakeRequest`] and [`E2eHandshakeResponse`], and exchange stream-amortized hybrid KEM
//! (`Secp256k1MlKem768` + `HKDF-SHA256` + `ChaCha20-Poly1305`) stream frames ([`E2eStreamFrame`])
//! serialized as [`E2ePacket`] payloads under [`ProtocolId::E2E`](rings_core::message::ProtocolId::E2E).
//!
//! ## Session-Key Binding, Multi-Scheme Support & Bounded Inbox Conservation
//!
//! Every [`MessagePayload`](rings_core::message::MessagePayload) already proves via
//! [`Delegation`](rings_core::delegation::Delegation) that `origin_delegatee` is an authorized
//! session key for `origin` across all classical and post-quantum root `Account` schemes
//! (`Secp256k1`, `Eip191`, `Bip137`, `Ed25519`, `Secp256r1`, `Bls12381`, `MlDsa44`, and
//! `SlhDsaSha2_128s`).
//!
//! [`E2eProtocol::decode`] verifies every handshake public key against the 32-byte KEM commitment
//! digest (`wire.origin_kem_digest`) signed inside the sender's `Delegation`, binds each stream
//! frame's `sender_public_key` to `wire.origin_delegatee`
//! (`Did::from(pk.address()) == wire.origin_delegatee`), and bounds each frame's ciphertext to
//! [`MAX_E2E_FRAME_CIPHERTEXT_BYTES`]. Only frame `0` ([`E2eFramePosition::Initial`]) carries the
//! `1,121`-byte `Secp256k1MlKem768Ciphertext` capsule; continuation frames (`sequence >= 1`) derive
//! per-frame AEAD keys from frame `0`'s stream root secret with zero KEM overhead.

mod inbox_streams;
mod stream;

use std::num::NonZeroU64;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;

use bytes::Bytes;
use rings_core::dht::Did;
use rings_core::ecc::elgamal::impls::secp256k1;
use rings_core::ecc::kem::Secp256k1MlKem768Ciphertext;
use rings_core::ecc::kem::Secp256k1MlKem768PublicKey;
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
/// AEAD tag + `1,600`-byte header/KEM-capsule ceiling), preventing multi-megabyte chunked
/// `AppMessage` payloads from transiently allocating a second buffer inside `rings_codec::deserialize`
/// (R2-05).
pub const MAX_E2E_PACKET_WIRE_BYTES: usize = MAX_E2E_FRAME_CIPHERTEXT_BYTES + 1600;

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
    /// Compressed secp256k1 point or hybrid KEM key failed validation.
    #[error("invalid E2E public key: {0}")]
    InvalidPublicKey(String),
    /// Handshake hybrid KEM public key commitment does not match the `32`-byte digest signed inside
    /// the sender's [`rings_core::delegation::Delegation`].
    #[error("E2E hybrid KEM public key does not match sender Delegation commitment")]
    KemCommitmentMismatch,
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

/// An invitation to start E2E encryption with the requester's active hybrid KEM session key.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct E2eHandshakeRequest {
    /// Hybrid `Secp256k1MlKem768` session encapsulation key owned by `origin_delegatee`.
    pub requester_public_key: Secp256k1MlKem768PublicKey,
}

/// An acceptance of an E2E handshake with the responder's active hybrid KEM session key.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct E2eHandshakeResponse {
    /// Hybrid `Secp256k1MlKem768` session encapsulation key owned by `origin_delegatee`.
    pub responder_public_key: Secp256k1MlKem768PublicKey,
}

/// Tight sequence and KEM-capsule discriminant of an [`E2eStreamFrame`] (`|Rep| == |Spec|`).
///
/// Frame `0` (`Initial`) carries the `1,121`-byte `Secp256k1MlKem768Ciphertext` capsule, while
/// every continuation frame (`sequence >= 1`) carries only its non-zero sequence number.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub enum E2eFramePosition {
    /// Initial frame (`sequence == 0`) carrying the stream-root hybrid KEM ciphertext.
    Initial {
        /// Hybrid `Secp256k1MlKem768` ciphertext encapsulating the `32`-byte stream root secret.
        kem_capsule: Secp256k1MlKem768Ciphertext,
    },
    /// Continuation frame (`sequence >= 1`) keyed from frame `0`'s stream root secret.
    Continuation {
        /// Positive monotonic frame counter (`>= 1`).
        sequence: NonZeroU64,
    },
}

impl E2eFramePosition {
    /// Zero-based sequence number of this frame (`0` for `Initial`, `sequence.get()` for
    /// `Continuation`).
    pub const fn sequence(&self) -> u64 {
        match self {
            Self::Initial { .. } => 0,
            Self::Continuation { sequence } => sequence.get(),
        }
    }

    /// Borrow the hybrid KEM ciphertext capsule when this frame is `Initial` (`sequence == 0`).
    pub const fn kem_capsule(&self) -> Option<&Secp256k1MlKem768Ciphertext> {
        match self {
            Self::Initial { kem_capsule } => Some(kem_capsule),
            Self::Continuation { .. } => None,
        }
    }
}

/// One ordered post-quantum hybrid KEM-authenticated stream frame.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct E2eStreamFrame {
    /// Stream identifier shared by all frames in this body stream.
    pub stream_id: E2eStreamId,
    /// Session public key owned by the sender's `origin_delegatee` DID.
    pub sender_public_key: PublicKey<33>,
    /// Recipient session `secp256k1` identifier this stream was encapsulated to (bound in KEM
    /// domain and AEAD AAD).
    pub recipient_public_key: PublicKey<33>,
    /// Tight frame position (`Initial` with KEM capsule at `0`, or `Continuation` at `>= 1`).
    pub position: E2eFramePosition,
    /// End-of-stream marker authenticated by AEAD AAD and the transaction signature.
    pub is_final: bool,
    /// ChaCha20-Poly1305 ciphertext and 16-byte authentication tag.
    pub ciphertext: Vec<u8>,
}

impl E2eHandshakeRequest {
    /// Build a handshake request for a sender hybrid KEM session public key.
    pub fn new(requester_public_key: Secp256k1MlKem768PublicKey) -> Self {
        Self {
            requester_public_key,
        }
    }

    /// Verify that the requester public key hashes to `requester_delegatee` and lies on secp256k1.
    pub fn verify_requester(&self, requester_delegatee: Did) -> Result<()> {
        ensure_valid_public_key(self.requester_public_key.secp256k1())?;
        ensure_public_key_matches_did(self.requester_public_key.secp256k1(), requester_delegatee)
    }

    /// Verify that `requester_public_key` has a valid non-identity `secp256k1` component, a
    /// non-default `requester_delegatee`, and matches the `32`-byte `expected_kem_digest` signed
    /// inside the sender's `Delegation`.
    pub fn verify_requester_with_kem_digest(
        &self,
        requester_delegatee: Did,
        expected_kem_digest: [u8; 32],
    ) -> Result<()> {
        ensure_valid_public_key(self.requester_public_key.secp256k1())?;
        if requester_delegatee == Did::default() {
            return Err(E2eError::PublicKeyDidMismatch {
                expected: requester_delegatee,
                actual: Did::from(self.requester_public_key.secp256k1().address()),
            });
        }
        if self.requester_public_key.commitment_digest() != expected_kem_digest {
            return Err(E2eError::KemCommitmentMismatch);
        }
        Ok(())
    }
}

impl E2eHandshakeResponse {
    /// Build a handshake response for a responder hybrid KEM session public key.
    pub fn new(responder_public_key: Secp256k1MlKem768PublicKey) -> Self {
        Self {
            responder_public_key,
        }
    }

    /// Verify that the responder public key hashes to `responder_delegatee` and lies on secp256k1.
    pub fn verify_responder(&self, responder_delegatee: Did) -> Result<()> {
        ensure_valid_public_key(self.responder_public_key.secp256k1())?;
        ensure_public_key_matches_did(self.responder_public_key.secp256k1(), responder_delegatee)
    }

    /// Verify that `responder_public_key` has a valid non-identity `secp256k1` component, a
    /// non-default `responder_delegatee`, and matches the `32`-byte `expected_kem_digest` signed
    /// inside the responder's `Delegation`.
    pub fn verify_responder_with_kem_digest(
        &self,
        responder_delegatee: Did,
        expected_kem_digest: [u8; 32],
    ) -> Result<()> {
        ensure_valid_public_key(self.responder_public_key.secp256k1())?;
        if responder_delegatee == Did::default() {
            return Err(E2eError::PublicKeyDidMismatch {
                expected: responder_delegatee,
                actual: Did::from(self.responder_public_key.secp256k1().address()),
            });
        }
        if self.responder_public_key.commitment_digest() != expected_kem_digest {
            return Err(E2eError::KemCommitmentMismatch);
        }
        Ok(())
    }
}

impl E2eStreamFrame {
    /// Zero-based sequence number of this frame (`0` for `Initial`, `>= 1` for `Continuation`).
    pub const fn sequence(&self) -> u64 {
        self.position.sequence()
    }

    /// Borrow the hybrid KEM capsule when this frame is `Initial` (`sequence == 0`).
    pub const fn kem_capsule(&self) -> Option<&Secp256k1MlKem768Ciphertext> {
        self.position.kem_capsule()
    }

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

    /// Verify that `sender_public_key` hashes to `sender_delegatee`, all carried curve points are
    /// valid non-identity secp256k1 points, and `ciphertext` satisfies frame bounds.
    pub fn verify_sender(&self, sender_delegatee: Did) -> Result<()> {
        self.verify_ciphertext_bounds()?;
        ensure_valid_public_key(self.sender_public_key)?;
        ensure_public_key_matches_did(self.sender_public_key, sender_delegatee)?;
        ensure_valid_public_key(self.recipient_public_key)?;
        if let Some(kem_capsule) = self.position.kem_capsule() {
            ensure_valid_public_key(kem_capsule.secp256k1_ephemeral())?;
        }
        Ok(())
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

    /// Verify that the public key carried by this packet matches both `origin_delegatee` and, for
    /// handshake packets, the `32`-byte `origin_kem_digest` signed inside the sender's
    /// [`rings_core::delegation::Delegation`].
    pub fn verify_origin_session(
        &self,
        origin_delegatee: Did,
        origin_kem_digest: [u8; 32],
    ) -> Result<()> {
        match self {
            Self::HandshakeRequest(req) => {
                req.verify_requester_with_kem_digest(origin_delegatee, origin_kem_digest)
            }
            Self::HandshakeResponse(resp) => {
                resp.verify_responder_with_kem_digest(origin_delegatee, origin_kem_digest)
            }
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
    /// Base58Check-encoded `Secp256k1MlKem768PublicKey` on handshake events, or compressed
    /// `secp256k1` sender public key on `"streamFrame"` events.
    pub public_key: Option<String>,
    /// Recipient Base58Check-encoded `Secp256k1MlKem768PublicKey` for `"streamFrame"` events.
    pub recipient_public_key: Option<String>,
    /// Base58Check-encoded `Secp256k1MlKem768Ciphertext` on initial (`sequence == 0`)
    /// `"streamFrame"` events (`None` on continuation frames and handshakes).
    pub kem_capsule: Option<String>,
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
            .saturating_add(self.kem_capsule.as_ref().map_or(0, String::len))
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
            .verify_origin_session(wire.origin_delegatee, wire.origin_kem_digest)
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
    /// Bounded per-stream root-secret cache and out-of-order continuation buffer.
    streams: Mutex<inbox_streams::E2eInboxStreams>,
}

impl E2eInterpret {
    /// Bind an E2E interpreter to `inbox`.
    pub(crate) fn new(inbox: Arc<E2eInbox>) -> Self {
        Self {
            inbox,
            streams: Mutex::new(inbox_streams::E2eInboxStreams::default()),
        }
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
                let responder_public_key = delegatee.kem_public_key()?;
                let payload =
                    E2ePacket::HandshakeResponse(E2eHandshakeResponse::new(responder_public_key))
                        .encode()?;
                scope.try_send_with_delegatee_best_effort(to, payload, &delegatee)?;
            }
            E2eEffect::RecordEvent { from, packet } => {
                let now_ms = scope.now_ms();
                let keys = if matches!(packet, E2ePacket::StreamFrame(_)) {
                    scope.decryption_keys_at(now_ms)
                } else {
                    Vec::new()
                };
                let events = {
                    let mut streams = self.streams.lock().map_err(|_| Error::Lock)?;
                    streams.process_packet(from, &packet, &keys, now_ms)?
                };
                for event in events {
                    self.inbox.push(event)?;
                }
            }
        }
        Ok(Vec::new())
    }
}

/// Encodes a 33-byte compressed public key as its canonical JSON string representation.
pub(super) fn public_key_json_string(public_key: PublicKey<33>) -> crate::error::Result<String> {
    let value = serde_json::to_value(public_key)?;
    value.as_str().map(str::to_owned).ok_or(Error::InvalidData)
}

#[cfg(test)]
mod tests;
