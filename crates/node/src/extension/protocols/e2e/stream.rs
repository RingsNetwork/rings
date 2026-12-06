//! Stream-amortized post-quantum hybrid (`Secp256k1MlKem768` + `HKDF-SHA256` +
//! `ChaCha20-Poly1305`) E2E framing, encryption, and bounded out-of-order decryption (`#928`,
//! `#1402`).

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::time::Duration;

use chacha20poly1305::aead::Aead;
use chacha20poly1305::aead::KeyInit;
use chacha20poly1305::aead::Payload;
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::Key;
use chacha20poly1305::Nonce;
use hkdf::Hkdf;
use rand::CryptoRng;
use rand::RngCore;
use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
use rings_core::ecc::group::Secp256k1;
use rings_core::ecc::keccak256;
use rings_core::ecc::kem::Secp256k1MlKem768Ciphertext;
use rings_core::ecc::kem::Secp256k1MlKem768PublicKey;
use rings_core::ecc::kem::Secp256k1MlKem768SecretKey;
use rings_core::ecc::prime_order::NonIdentityPoint;
use rings_core::ecc::PublicKey;
use rings_core::message::REORDER_DEADLINE;
use rings_core::message::REORDER_WINDOW;
use rings_core::utils::SystemEntropy;
use sha2::Sha256;
use zeroize::Zeroizing;

use super::E2eError;
use super::E2eFramePosition;
use super::E2eStreamFrame;
use super::E2eStreamId;
use super::Result;
use super::E2E_AEAD_TAG_LEN;
use super::MAX_E2E_FRAME_PLAINTEXT_BYTES;

/// Byte length of the ChaCha20-Poly1305 AEAD key.
const E2E_AEAD_KEY_LEN: usize = 32;
/// Byte length of the ChaCha20-Poly1305 AEAD nonce.
const E2E_AEAD_NONCE_LEN: usize = 12;
/// Domain prefix bound into `Secp256k1MlKem768` stream-root encapsulation.
const E2E_KEM_DOMAIN_PREFIX: &[u8] = b"rings-node:e2e-kem-v3\0";
/// HKDF salt prefix for stream-amortized E2E v3 frame key derivation.
const E2E_STREAM_SALT_PREFIX: &[u8] = b"rings-node:e2e-stream-v3:salt\0";
/// HKDF info prefix for per-sequence ChaCha20-Poly1305 key/nonce expansion.
const E2E_STREAM_INFO_PREFIX: &[u8] = b"rings-node:e2e-stream-v3:frame\0";
/// Domain tag prefix bound into E2E v3 associated authenticated data.
const E2E_STREAM_AAD_TAG: &[u8] = b"rings-node:e2e-stream-v3:aad\0";
/// Fixed byte length of the serialized E2E v3 AAD buffer.
const E2E_STREAM_AAD_LEN: usize = E2E_STREAM_AAD_TAG.len() + 16 + 20 + 33 + 8 + 1 + 32;

/// Borrowed slice of plaintext paired with its end-of-stream flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct E2ePlaintextFrame<'a> {
    /// Plaintext bytes for this frame.
    plaintext: &'a [u8],
    /// Whether this frame terminates the stream.
    is_final: bool,
}

/// Iterator slicing a plaintext buffer into [`E2ePlaintextFrame`] items, including an empty final
/// frame for empty inputs.
struct E2ePlaintextFrames<'a> {
    /// Peekable slice chunks iterator over the input plaintext.
    chunks: std::iter::Peekable<std::slice::Chunks<'a, u8>>,
    /// Whether the original input slice was empty.
    plaintext_is_empty: bool,
    /// Whether the synthetic empty final frame has already been yielded.
    emitted_empty_final: bool,
}

/// Lazy iterator that encrypts one E2E stream frame per iteration.
pub struct E2eStreamFrames<'a, R: RngCore + CryptoRng> {
    /// Source iterator yielding plaintext slices and final markers.
    plaintext_frames: E2ePlaintextFrames<'a>,
    /// Stateful stream encryptor tracking sequence numbers and stream root secret.
    encryptor: E2eStreamEncryptor,
    /// Random number generator used to encapsulate frame `0`'s hybrid KEM secret.
    rng: R,
}

/// Stateful streaming encryptor for post-quantum hybrid KEM body frames.
pub struct E2eStreamEncryptor {
    /// Stream identifier bound into every emitted frame.
    stream_id: E2eStreamId,
    /// Sender's hybrid session delegatee DID (`origin_delegatee`).
    sender_delegatee: Did,
    /// Recipient's hybrid `Secp256k1MlKem768` session encapsulation key.
    recipient_public_key: Secp256k1MlKem768PublicKey,
    /// Stream root secret encapsulated on frame `0` and reused across continuation frames.
    stream_root_secret: Option<Zeroizing<[u8; 32]>>,
    /// Next frame sequence number to emit.
    next_sequence: u64,
    /// Whether a final frame has already been emitted.
    closed: bool,
}

/// Recipient hybrid KEM decapsulation capability held inside [`E2eStreamDecryptor`].
#[derive(Clone)]
pub(super) enum RecipientDecryptionKey {
    /// Session [`DelegateeKey`] from [`Processor::decryption_keys_at`](crate::processor::Processor).
    Delegatee(DelegateeKey),
    /// Explicit [`Secp256k1MlKem768SecretKey`] supplied directly by a caller or test.
    HybridSecret(Secp256k1MlKem768SecretKey),
}

impl RecipientDecryptionKey {
    /// Borrow a decapsulation capability without duplicating its secret material.
    fn borrowed(&self) -> RecipientDecryptionKeyRef<'_> {
        match self {
            Self::Delegatee(key) => RecipientDecryptionKeyRef::Delegatee(key),
            Self::HybridSecret(secret) => RecipientDecryptionKeyRef::HybridSecret(secret),
        }
    }
}

/// Borrowed recipient capability used while authenticating the finite supplied key ring.
enum RecipientDecryptionKeyRef<'a> {
    /// Borrowed active or retained session key.
    Delegatee(&'a DelegateeKey),
    /// Borrowed explicit hybrid secret key.
    HybridSecret(&'a Secp256k1MlKem768SecretKey),
}

impl RecipientDecryptionKeyRef<'_> {
    /// Full hybrid public identity; the classical component alone only filters candidates.
    fn public_key(&self) -> &Secp256k1MlKem768PublicKey {
        match self {
            Self::Delegatee(key) => key.kem_public_key_ref(),
            Self::HybridSecret(secret) => secret.public_key_ref(),
        }
    }

    /// Whether the frame's classical recipient component permits trying this candidate.
    fn matches_recipient(&self, recipient_public_key: PublicKey<33>) -> bool {
        self.public_key().secp256k1() == recipient_public_key
    }

    /// Decapsulate `kem_capsule` under `domain` into the `32`-byte stream root secret.
    fn decapsulate(
        &self,
        domain: &[u8],
        kem_capsule: &Secp256k1MlKem768Ciphertext,
    ) -> Result<Zeroizing<[u8; 32]>> {
        match self {
            Self::Delegatee(key) => key
                .decapsulate_kem(domain, kem_capsule)
                .map_err(|err| E2eError::DecryptionFailed(err.to_string())),
            Self::HybridSecret(secret) => secret
                .decapsulate(domain, kem_capsule)
                .map_err(|err| E2eError::DecryptionFailed(err.to_string())),
        }
    }
}

/// Initial plaintext and the exact recipient identity established by its AEAD authentication.
pub(super) struct OpenedInitialFrame {
    /// Authenticated stream root secret, zeroized when dropped.
    pub(super) root_secret: Zeroizing<[u8; 32]>,
    /// Plaintext authenticated under `root_secret`.
    pub(super) plaintext: Vec<u8>,
    /// Full hybrid key that successfully opened the initial frame.
    pub(super) recipient_public_key: Secp256k1MlKem768PublicKey,
}

/// Cached stream root secret and key-pair binding established when frame `0` opens.
struct EstablishedStreamRoot {
    /// Sender hybrid session delegatee DID authenticated on frame `0`.
    sender_delegatee: Did,
    /// Recipient session public key matched on frame `0`.
    recipient_public_key: PublicKey<33>,
    /// `32`-byte hybrid KEM shared secret (`ZeroizeOnDrop`).
    secret: Zeroizing<[u8; 32]>,
}

/// Maximum unauthenticated pre-initial candidate frames buffered per sequence number before
/// frame `0` arrives, preventing a forged pre-initial frame from blocking the genuine frame.
const MAX_PRE_INITIAL_CANDIDATES_PER_SEQ: usize = 4;

/// Out-of-order continuation frame whose AEAD authentication tag has already been verified.
struct AuthenticatedPendingFrame {
    /// Authenticated plaintext bytes awaiting contiguous release.
    plaintext: Vec<u8>,
    /// Whether this authenticated frame terminates the stream.
    is_final: bool,
    /// Original frame retained only to distinguish idempotent duplicates from conflicting frames.
    frame: E2eStreamFrame,
}

/// Stateful streaming decryptor for post-quantum hybrid KEM body frames.
pub struct E2eStreamDecryptor {
    /// Expected stream identifier for all frames in this stream.
    stream_id: E2eStreamId,
    /// Expected authenticated sender session-key DID (`origin_delegatee`).
    expected_sender_delegatee: Did,
    /// Candidate recipient session keys (active key plus any retained unexpired rotated keys).
    recipient_keys: Vec<RecipientDecryptionKey>,
    /// Cached stream root secret once frame `0` has been decapsulated and authenticated.
    established_root: Option<EstablishedStreamRoot>,
    /// Next contiguous frame sequence number awaiting decryption.
    next_sequence: u64,
    /// Authenticated sequence number of the final frame, once an AEAD-verified `is_final` frame
    /// arrives.
    final_sequence: Option<u64>,
    /// Whether the final frame has been decrypted and released.
    seen_final: bool,
    /// Maximum out-of-order distance ahead of `next_sequence` buffered in pending maps.
    reorder_window: u64,
    /// Unauthenticated continuation candidates received before frame `0` establishes the root.
    /// These never set `final_sequence` and are verified or discarded once frame `0` opens.
    pre_initial_frames: BTreeMap<u64, Vec<E2eStreamFrame>>,
    /// AEAD-authenticated continuation frames buffered ahead of a gap until contiguous.
    authenticated_pending: BTreeMap<u64, AuthenticatedPendingFrame>,
    /// How long the stream may go without progress before it is stalled.
    stall_deadline: Duration,
    /// When the stream last made progress: its creation, or the latest frame that released
    /// plaintext.
    progress_ms: u128,
}

/// Classification of a validated inbound E2E stream frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameAcceptance {
    /// Frame is new and should be buffered and decrypted when contiguous.
    New,
    /// Frame is an idempotent duplicate of an already-seen frame.
    Duplicate,
}

impl<'a> E2ePlaintextFrames<'a> {
    /// Create a frame iterator over `plaintext` with chunks of at most `max_plaintext_frame_len`
    /// bytes (`<= MAX_E2E_FRAME_PLAINTEXT_BYTES`).
    fn new(plaintext: &'a [u8], max_plaintext_frame_len: usize) -> Result<Self> {
        if max_plaintext_frame_len > MAX_E2E_FRAME_PLAINTEXT_BYTES {
            return Err(E2eError::PlaintextFrameTooLarge {
                actual: max_plaintext_frame_len,
                max: MAX_E2E_FRAME_PLAINTEXT_BYTES,
            });
        }
        Ok(Self {
            chunks: plaintext.chunks(max_plaintext_frame_len.max(1)).peekable(),
            plaintext_is_empty: plaintext.is_empty(),
            emitted_empty_final: false,
        })
    }
}

impl<R: RngCore + CryptoRng> Iterator for E2eStreamFrames<'_, R> {
    type Item = Result<E2eStreamFrame>;

    fn next(&mut self) -> Option<Self::Item> {
        self.plaintext_frames
            .next()
            .map(|frame| self.encryptor.encrypt_plaintext_frame(frame, &mut self.rng))
    }
}

impl<'a> Iterator for E2ePlaintextFrames<'a> {
    type Item = E2ePlaintextFrame<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.plaintext_is_empty {
            if self.emitted_empty_final {
                return None;
            }
            self.emitted_empty_final = true;
            return Some(E2ePlaintextFrame {
                plaintext: &[],
                is_final: true,
            });
        }

        let plaintext = self.chunks.next()?;
        Some(E2ePlaintextFrame {
            plaintext,
            is_final: self.chunks.peek().is_none(),
        })
    }
}

impl E2eStreamEncryptor {
    /// Create a stream-amortized post-quantum hybrid KEM encryptor for `recipient_public_key`.
    pub fn new(
        stream_id: E2eStreamId,
        sender_delegatee: Did,
        recipient_public_key: Secp256k1MlKem768PublicKey,
    ) -> Result<Self> {
        if sender_delegatee == Did::default() {
            return Err(E2eError::InvalidPublicKey(
                "sender delegatee DID must be non-zero".to_owned(),
            ));
        }
        ensure_valid_public_key(recipient_public_key.secp256k1())?;
        Ok(Self {
            stream_id,
            sender_delegatee,
            recipient_public_key,
            stream_root_secret: None,
            next_sequence: 0,
            closed: false,
        })
    }

    /// Encrypt one non-final plaintext frame.
    pub fn encrypt_next(
        &mut self,
        plaintext: &[u8],
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<E2eStreamFrame> {
        self.encrypt_frame(plaintext, false, rng)
    }

    /// Encrypt the final plaintext frame and close this stream.
    pub fn encrypt_final(
        &mut self,
        plaintext: &[u8],
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<E2eStreamFrame> {
        self.encrypt_frame(plaintext, true, rng)
    }

    /// Encrypt one [`E2ePlaintextFrame`], dispatching to [`Self::encrypt_final`] or [`Self::encrypt_next`].
    fn encrypt_plaintext_frame(
        &mut self,
        frame: E2ePlaintextFrame<'_>,
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<E2eStreamFrame> {
        if frame.is_final {
            self.encrypt_final(frame.plaintext, rng)
        } else {
            self.encrypt_next(frame.plaintext, rng)
        }
    }

    /// Encrypt `plaintext` into the next [`E2eStreamFrame`], encapsulating the stream root secret
    /// once on `sequence == 0` and deriving per-frame AEAD keys via `HKDF-SHA256`.
    fn encrypt_frame(
        &mut self,
        plaintext: &[u8],
        is_final: bool,
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<E2eStreamFrame> {
        if plaintext.len() > MAX_E2E_FRAME_PLAINTEXT_BYTES {
            return Err(E2eError::PlaintextFrameTooLarge {
                actual: plaintext.len(),
                max: MAX_E2E_FRAME_PLAINTEXT_BYTES,
            });
        }
        if self.closed {
            return Err(E2eError::FrameAfterFinal);
        }

        let sequence = self.next_sequence;
        let recipient_k256 = self.recipient_public_key.secp256k1();
        let (position, root_secret) = if let Some(seq_nz) = NonZeroU64::new(sequence) {
            let root = self.stream_root_secret.clone().ok_or_else(|| {
                E2eError::EncryptionFailed("missing E2E stream root secret".to_owned())
            })?;
            (E2eFramePosition::Continuation { sequence: seq_nz }, root)
        } else {
            let domain =
                build_e2e_kem_domain(self.stream_id, self.sender_delegatee, recipient_k256);
            let (kem_capsule, root) = self
                .recipient_public_key
                .encapsulate_with_rng(&domain, rng)
                .map_err(|err| E2eError::EncryptionFailed(err.to_string()))?;
            if !is_final {
                self.stream_root_secret = Some(root.clone());
            }
            (E2eFramePosition::Initial { kem_capsule }, root)
        };

        if is_final {
            self.closed = true;
            self.stream_root_secret = None;
        } else {
            self.next_sequence = next_sequence(sequence)?;
        }

        let derived = derive_e2e_frame_key_and_nonce(self.stream_id, &root_secret, sequence, true)?;
        let aad = e2e_stream_aad(
            self.stream_id,
            self.sender_delegatee,
            recipient_k256,
            &position,
            is_final,
        );
        let cipher = ChaCha20Poly1305::new(Key::from_slice(derived.key.as_slice()));
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(derived.nonce.as_slice()), Payload {
                msg: plaintext,
                aad: aad.as_slice(),
            })
            .map_err(|_| E2eError::EncryptionFailed("E2E AEAD seal failed".to_owned()))?;
        debug_assert_eq!(ciphertext.len(), plaintext.len() + E2E_AEAD_TAG_LEN);

        Ok(E2eStreamFrame {
            stream_id: self.stream_id,
            sender_delegatee: self.sender_delegatee,
            recipient_public_key: recipient_k256,
            position,
            is_final,
            ciphertext,
        })
    }
}

impl E2eStreamDecryptor {
    /// Create a post-quantum hybrid KEM streaming decryptor for a single recipient
    /// [`Secp256k1MlKem768SecretKey`], at `now_ms`.
    pub fn new(
        stream_id: E2eStreamId,
        expected_sender_delegatee: Did,
        recipient_secret_key: Secp256k1MlKem768SecretKey,
        now_ms: u128,
    ) -> Self {
        Self::from_recipient_keys(
            stream_id,
            expected_sender_delegatee,
            vec![RecipientDecryptionKey::HybridSecret(recipient_secret_key)],
            now_ms,
        )
    }

    /// Create a post-quantum hybrid KEM streaming decryptor backed by a node's active and retained
    /// session [`DelegateeKey`] ring (`#1153`), at `now_ms`.
    pub fn with_delegatee_keys(
        stream_id: E2eStreamId,
        expected_sender_delegatee: Did,
        delegatee_keys: Vec<DelegateeKey>,
        now_ms: u128,
    ) -> Self {
        Self::from_recipient_keys(
            stream_id,
            expected_sender_delegatee,
            delegatee_keys
                .into_iter()
                .map(RecipientDecryptionKey::Delegatee)
                .collect(),
            now_ms,
        )
    }

    /// Shared constructor initializing stream state over `recipient_keys`.
    fn from_recipient_keys(
        stream_id: E2eStreamId,
        expected_sender_delegatee: Did,
        recipient_keys: Vec<RecipientDecryptionKey>,
        now_ms: u128,
    ) -> Self {
        Self {
            stream_id,
            expected_sender_delegatee,
            recipient_keys,
            established_root: None,
            next_sequence: 0,
            final_sequence: None,
            seen_final: false,
            reorder_window: REORDER_WINDOW,
            pre_initial_frames: BTreeMap::new(),
            authenticated_pending: BTreeMap::new(),
            stall_deadline: REORDER_DEADLINE,
            progress_ms: now_ms,
        }
    }

    /// This decryptor with the future-frame reorder window `reorder_window` instead of
    /// [`REORDER_WINDOW`], beyond which a missing frame can no longer arrive.
    pub fn with_reorder_window(mut self, reorder_window: u64) -> Self {
        self.reorder_window = reorder_window;
        self
    }

    /// This decryptor with the stall deadline `deadline` instead of [`REORDER_DEADLINE`].
    pub fn with_stall_deadline(mut self, deadline: Duration) -> Self {
        self.stall_deadline = deadline;
        self
    }

    /// Decrypt one frame arriving at `now_ms` and return newly contiguous plaintext bytes.
    pub fn decrypt_next(&mut self, frame: &E2eStreamFrame, now_ms: u128) -> Result<Vec<u8>> {
        let progressed_from = (self.next_sequence, self.seen_final);
        let plaintext = self.accept(frame)?;
        if (self.next_sequence, self.seen_final) != progressed_from {
            self.progress_ms = now_ms;
        }
        self.check(now_ms)?;
        Ok(plaintext)
    }

    /// Whether the stream is still live at `now_ms`: complete, or with progress within its
    /// stall deadline.
    pub fn check(&self, now_ms: u128) -> Result<()> {
        let stalled_ms = now_ms.saturating_sub(self.progress_ms);
        if self.seen_final || stalled_ms <= self.stall_deadline.as_millis() {
            return Ok(());
        }
        Err(E2eError::StreamStalled {
            next_sequence: self.next_sequence,
            buffered: self.authenticated_pending.len() + self.pre_initial_frames.len(),
            stalled_ms,
        })
    }

    /// Verify that the stream ended with an authenticated final frame.
    pub fn finish(&self) -> Result<()> {
        if self.seen_final {
            Ok(())
        } else {
            Err(E2eError::MissingFinalFrame)
        }
    }

    /// Take one frame into the stream and return the plaintext it made contiguous.
    pub(super) fn accept(&mut self, frame: &E2eStreamFrame) -> Result<Vec<u8>> {
        if self.validate_frame(frame)? == FrameAcceptance::Duplicate {
            return Ok(Vec::new());
        }

        match &frame.position {
            E2eFramePosition::Initial { kem_capsule } => self.accept_initial(frame, kem_capsule),
            E2eFramePosition::Continuation { sequence } => {
                self.accept_continuation(frame, sequence.get())
            }
        }
    }

    /// Validate `frame`'s stream ID, sender delegatee, recipient session key, sequence bounds,
    /// and authenticated final-frame invariants.
    fn validate_frame(&self, frame: &E2eStreamFrame) -> Result<FrameAcceptance> {
        if frame.stream_id != self.stream_id {
            return Err(E2eError::StreamIdMismatch {
                expected: self.stream_id,
                actual: frame.stream_id,
            });
        }

        frame.verify_sender(self.expected_sender_delegatee)?;
        if !self.has_recipient_candidate(frame.recipient_public_key) {
            return Err(E2eError::RecipientKeyUnavailable {
                recipient_public_key: frame.recipient_public_key,
            });
        }

        if self.is_consumed_duplicate(frame) {
            return Ok(FrameAcceptance::Duplicate);
        }

        let seq = frame.sequence();
        if let Some(pending) = self.authenticated_pending.get(&seq) {
            if pending.frame == *frame {
                return Ok(FrameAcceptance::Duplicate);
            }
            return Err(E2eError::FrameSequenceMismatch {
                expected: self.next_sequence,
                actual: seq,
            });
        }

        if self
            .pre_initial_frames
            .get(&seq)
            .is_some_and(|candidates| candidates.iter().any(|existing| existing == frame))
        {
            return Ok(FrameAcceptance::Duplicate);
        }

        if self.seen_final {
            return Err(E2eError::FrameAfterFinal);
        }

        if self.exceeds_reorder_window(seq) {
            return Err(E2eError::FrameReorderWindowExceeded {
                next_sequence: self.next_sequence,
                actual: seq,
                window: self.reorder_window,
            });
        }

        if let Some(final_sequence) = self.final_sequence {
            if seq > final_sequence {
                return Err(E2eError::FrameAfterFinal);
            }
            if frame.is_final && seq != final_sequence {
                return Err(E2eError::FrameSequenceMismatch {
                    expected: final_sequence,
                    actual: seq,
                });
            }
        }

        Ok(FrameAcceptance::New)
    }

    /// Whether any retained key matches the frame's classical recipient component.
    fn has_recipient_candidate(&self, recipient_public_key: PublicKey<33>) -> bool {
        self.recipient_keys
            .iter()
            .any(|key| key.borrowed().matches_recipient(recipient_public_key))
    }

    /// Authenticate frame `0` by decapsulation + AEAD before mutating any stream state, then
    /// verify and drain any pre-initial buffered candidates.
    fn accept_initial(
        &mut self,
        frame: &E2eStreamFrame,
        kem_capsule: &Secp256k1MlKem768Ciphertext,
    ) -> Result<Vec<u8>> {
        let opened = decrypt_initial_frame_with_keys(
            frame,
            kem_capsule,
            self.recipient_keys
                .iter()
                .map(RecipientDecryptionKey::borrowed),
        )?;

        let pre_initial = std::mem::take(&mut self.pre_initial_frames);
        if frame.is_final {
            self.final_sequence = Some(0);
            self.seen_final = true;
            self.established_root = None;
            return Ok(opened.plaintext);
        }

        self.next_sequence = next_sequence(0)?;
        self.established_root = Some(EstablishedStreamRoot {
            sender_delegatee: frame.sender_delegatee,
            recipient_public_key: frame.recipient_public_key,
            secret: opened.root_secret,
        });
        self.promote_pre_initial_frames(pre_initial);

        let mut plaintext = opened.plaintext;
        self.drain_authenticated_pending(&mut plaintext)?;
        Ok(plaintext)
    }

    /// Authenticate pre-initial candidates against the newly established root secret, dropping any
    /// tampered or post-final candidates without losing valid frames.
    fn promote_pre_initial_frames(&mut self, pre_initial: BTreeMap<u64, Vec<E2eStreamFrame>>) {
        let Some(established) = self.established_root.as_ref() else {
            return;
        };
        for (seq, candidates) in pre_initial {
            if self.final_sequence.is_some_and(|final_seq| seq > final_seq) {
                break;
            }
            for candidate in candidates {
                if candidate.sender_delegatee != established.sender_delegatee
                    || candidate.recipient_public_key != established.recipient_public_key
                {
                    continue;
                }
                if let Ok(frame_plaintext) =
                    decrypt_frame_with_root_secret(&candidate, &established.secret)
                {
                    if candidate.is_final {
                        self.final_sequence = Some(seq);
                    }
                    self.authenticated_pending
                        .insert(seq, AuthenticatedPendingFrame {
                            plaintext: frame_plaintext,
                            is_final: candidate.is_final,
                            frame: candidate,
                        });
                    break;
                }
            }
        }
    }

    /// Authenticate a continuation frame immediately when the stream root is established, or stage
    /// it as an unauthenticated pre-initial candidate until frame `0` arrives.
    fn accept_continuation(&mut self, frame: &E2eStreamFrame, seq: u64) -> Result<Vec<u8>> {
        if let Some(established) = self.established_root.as_ref() {
            if established.sender_delegatee != frame.sender_delegatee
                || established.recipient_public_key != frame.recipient_public_key
            {
                return Err(E2eError::DecryptionFailed(
                    "continuation frame key mismatch against initial frame".to_owned(),
                ));
            }
            let frame_plaintext = decrypt_frame_with_root_secret(frame, &established.secret)?;
            if frame.is_final && self.has_authenticated_pending_after(seq) {
                return Err(E2eError::FrameAfterFinal);
            }
            if frame.is_final {
                self.final_sequence = Some(seq);
            }
            self.authenticated_pending
                .insert(seq, AuthenticatedPendingFrame {
                    plaintext: frame_plaintext,
                    is_final: frame.is_final,
                    frame: frame.clone(),
                });
            let mut plaintext = Vec::new();
            self.drain_authenticated_pending(&mut plaintext)?;
            return Ok(plaintext);
        }

        let candidates = self.pre_initial_frames.entry(seq).or_default();
        if candidates.len() >= MAX_PRE_INITIAL_CANDIDATES_PER_SEQ {
            candidates.remove(0);
        }
        candidates.push(frame.clone());
        Ok(Vec::new())
    }

    /// Release all contiguous already-authenticated pending frames starting at `self.next_sequence`.
    fn drain_authenticated_pending(&mut self, plaintext: &mut Vec<u8>) -> Result<()> {
        while let Some(entry) = self.authenticated_pending.remove(&self.next_sequence) {
            plaintext.extend_from_slice(&entry.plaintext);
            if entry.is_final {
                self.seen_final = true;
                self.established_root = None;
                break;
            }
            self.next_sequence = next_sequence(self.next_sequence)?;
        }
        Ok(())
    }

    /// Return whether any authenticated pending frame has a sequence strictly greater than
    /// `sequence`.
    fn has_authenticated_pending_after(&self, sequence: u64) -> bool {
        self.authenticated_pending
            .last_key_value()
            .is_some_and(|(pending_sequence, _)| *pending_sequence > sequence)
    }

    /// Return whether `frame` falls within the already-decrypted sequence range.
    fn is_consumed_duplicate(&self, frame: &E2eStreamFrame) -> bool {
        let seq = frame.sequence();
        if seq < self.next_sequence {
            return true;
        }
        self.seen_final
            && self
                .final_sequence
                .is_some_and(|final_sequence| seq <= final_sequence)
    }

    /// Return whether `sequence` lies beyond the configured reorder window from `self.next_sequence`.
    fn exceeds_reorder_window(&self, sequence: u64) -> bool {
        sequence.saturating_sub(self.next_sequence) > self.reorder_window
    }
}

/// Authenticate frame `0` against active and retained session keys, returning the successful
/// hybrid recipient identity together with its plaintext and stream root.
pub(super) fn decrypt_initial_frame_with_delegatee_keys(
    frame: &E2eStreamFrame,
    kem_capsule: &Secp256k1MlKem768Ciphertext,
    delegatee_keys: &[DelegateeKey],
) -> Result<OpenedInitialFrame> {
    decrypt_initial_frame_with_keys(
        frame,
        kem_capsule,
        delegatee_keys
            .iter()
            .map(RecipientDecryptionKeyRef::Delegatee),
    )
}

/// Try each matching candidate until initial-frame authentication identifies the full KEM key.
///
/// A rotation may retain the same secp256k1 component while replacing ML-KEM. Decapsulation's
/// implicit rejection yields a secret even for the wrong ML-KEM key; only AEAD success selects
/// a candidate. Failed candidate secrets are dropped and zeroized before trying the next key.
fn decrypt_initial_frame_with_keys<'a>(
    frame: &E2eStreamFrame,
    kem_capsule: &Secp256k1MlKem768Ciphertext,
    recipient_keys: impl IntoIterator<Item = RecipientDecryptionKeyRef<'a>>,
) -> Result<OpenedInitialFrame> {
    frame.verify_ciphertext_bounds()?;
    let domain = build_e2e_kem_domain(
        frame.stream_id,
        frame.sender_delegatee,
        frame.recipient_public_key,
    );
    let mut failure = E2eError::RecipientKeyUnavailable {
        recipient_public_key: frame.recipient_public_key,
    };
    for key in recipient_keys {
        if !key.matches_recipient(frame.recipient_public_key) {
            continue;
        }
        let opened = key
            .decapsulate(&domain, kem_capsule)
            .and_then(|root_secret| {
                let plaintext = decrypt_frame_with_root_secret(frame, &root_secret)?;
                Ok(OpenedInitialFrame {
                    root_secret,
                    plaintext,
                    recipient_public_key: key.public_key().clone(),
                })
            });
        match opened {
            Ok(opened) => return Ok(opened),
            Err(error) => failure = error,
        }
    }
    Err(failure)
}

/// Open any [`E2eStreamFrame`] (`Initial` or `Continuation`) given its `32`-byte `root_secret`.
pub(super) fn decrypt_frame_with_root_secret(
    frame: &E2eStreamFrame,
    root_secret: &[u8; 32],
) -> Result<Vec<u8>> {
    frame.verify_ciphertext_bounds()?;
    let derived =
        derive_e2e_frame_key_and_nonce(frame.stream_id, root_secret, frame.sequence(), false)?;
    let aad = e2e_stream_aad(
        frame.stream_id,
        frame.sender_delegatee,
        frame.recipient_public_key,
        &frame.position,
        frame.is_final,
    );
    let cipher = ChaCha20Poly1305::new(Key::from_slice(derived.key.as_slice()));
    cipher
        .decrypt(Nonce::from_slice(derived.nonce.as_slice()), Payload {
            msg: frame.ciphertext.as_slice(),
            aad: aad.as_slice(),
        })
        .map_err(|_| E2eError::DecryptionFailed("E2E AEAD open failed".to_owned()))
}

/// Construct the canonical `91`-byte KEM domain binding `(stream_id, sender_delegatee, recipient_pk)`.
fn build_e2e_kem_domain(
    stream_id: E2eStreamId,
    sender_delegatee: Did,
    recipient_public_key: PublicKey<33>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(E2E_KEM_DOMAIN_PREFIX.len() + 16 + 20 + 33);
    out.extend_from_slice(E2E_KEM_DOMAIN_PREFIX);
    out.extend_from_slice(stream_id.as_bytes());
    out.extend_from_slice(sender_delegatee.as_bytes());
    out.extend_from_slice(&recipient_public_key.0);
    out
}

/// Zeroized AEAD key and nonce material derived from `stream_root_secret` via `HKDF-SHA256`.
struct E2eDerivedMaterial {
    /// 32-byte ChaCha20-Poly1305 key.
    key: Zeroizing<[u8; E2E_AEAD_KEY_LEN]>,
    /// 12-byte ChaCha20-Poly1305 nonce.
    nonce: Zeroizing<[u8; E2E_AEAD_NONCE_LEN]>,
}

/// Derive the per-frame ChaCha20-Poly1305 `(key, nonce)` for `sequence` from `root_secret`.
fn derive_e2e_frame_key_and_nonce(
    stream_id: E2eStreamId,
    root_secret: &[u8; 32],
    sequence: u64,
    encrypt_side: bool,
) -> Result<E2eDerivedMaterial> {
    let mut salt = [0_u8; E2E_STREAM_SALT_PREFIX.len() + 16];
    if let Some(prefix) = salt.get_mut(..E2E_STREAM_SALT_PREFIX.len()) {
        prefix.copy_from_slice(E2E_STREAM_SALT_PREFIX);
    }
    if let Some(suffix) = salt.get_mut(E2E_STREAM_SALT_PREFIX.len()..) {
        suffix.copy_from_slice(stream_id.as_bytes());
    }

    let seq_bytes = sequence.to_be_bytes();
    let info_slices: [&[u8]; 2] = [E2E_STREAM_INFO_PREFIX, &seq_bytes];
    let mut okm = Zeroizing::new([0_u8; E2E_AEAD_KEY_LEN + E2E_AEAD_NONCE_LEN]);
    Hkdf::<Sha256>::new(Some(&salt), root_secret)
        .expand_multi_info(&info_slices, okm.as_mut_slice())
        .map_err(|_| {
            if encrypt_side {
                E2eError::EncryptionFailed("E2E key derivation failed".to_owned())
            } else {
                E2eError::DecryptionFailed("E2E key derivation failed".to_owned())
            }
        })?;
    let (key_bytes, nonce_bytes) = okm.split_at(E2E_AEAD_KEY_LEN);
    let mut key = Zeroizing::<[u8; E2E_AEAD_KEY_LEN]>::default();
    key.copy_from_slice(key_bytes);
    let mut nonce = Zeroizing::<[u8; E2E_AEAD_NONCE_LEN]>::default();
    nonce.copy_from_slice(nonce_bytes);
    Ok(E2eDerivedMaterial { key, nonce })
}

/// Assemble the fixed-length associated authenticated data binding stream metadata and any
/// initial KEM capsule digest to a frame.
fn e2e_stream_aad(
    stream_id: E2eStreamId,
    sender_delegatee: Did,
    recipient_public_key: PublicKey<33>,
    position: &E2eFramePosition,
    is_final: bool,
) -> [u8; E2E_STREAM_AAD_LEN] {
    let capsule_tag = match position {
        E2eFramePosition::Initial { kem_capsule } => keccak256(&kem_capsule.to_bytes()),
        E2eFramePosition::Continuation { .. } => [0_u8; 32],
    };
    let seq_bytes = position.sequence().to_be_bytes();
    let final_byte = [u8::from(is_final)];
    let mut aad = [0_u8; E2E_STREAM_AAD_LEN];
    let mut offset = 0usize;
    for part in [
        E2E_STREAM_AAD_TAG,
        stream_id.as_bytes().as_slice(),
        sender_delegatee.as_bytes(),
        recipient_public_key.0.as_slice(),
        seq_bytes.as_slice(),
        final_byte.as_slice(),
        capsule_tag.as_slice(),
    ] {
        let next = offset + part.len();
        if let Some(slot) = aad.get_mut(offset..next) {
            slot.copy_from_slice(part);
        }
        offset = next;
    }
    debug_assert_eq!(offset, E2E_STREAM_AAD_LEN);
    aad
}

/// Encrypt a byte slice lazily into post-quantum hybrid KEM-authenticated E2E stream frames.
pub fn encrypt_stream_frames_with_rng<R: RngCore + CryptoRng>(
    plaintext: &[u8],
    stream_id: E2eStreamId,
    sender_delegatee: Did,
    recipient_public_key: Secp256k1MlKem768PublicKey,
    max_plaintext_frame_len: usize,
    rng: R,
) -> Result<E2eStreamFrames<'_, R>> {
    Ok(E2eStreamFrames {
        plaintext_frames: E2ePlaintextFrames::new(plaintext, max_plaintext_frame_len)?,
        encryptor: E2eStreamEncryptor::new(stream_id, sender_delegatee, recipient_public_key)?,
        rng,
    })
}

/// Encrypt a byte slice lazily with the default system entropy source.
pub fn encrypt_stream_frames(
    plaintext: &[u8],
    stream_id: E2eStreamId,
    sender_delegatee: Did,
    recipient_public_key: Secp256k1MlKem768PublicKey,
    max_plaintext_frame_len: usize,
) -> Result<E2eStreamFrames<'_, SystemEntropy>> {
    encrypt_stream_frames_with_rng(
        plaintext,
        stream_id,
        sender_delegatee,
        recipient_public_key,
        max_plaintext_frame_len,
        SystemEntropy,
    )
}

/// Encrypt a byte slice into post-quantum hybrid KEM-authenticated E2E stream frames.
pub fn encrypt_stream_with_rng(
    plaintext: &[u8],
    stream_id: E2eStreamId,
    sender_delegatee: Did,
    recipient_public_key: Secp256k1MlKem768PublicKey,
    max_plaintext_frame_len: usize,
    rng: &mut (impl RngCore + CryptoRng),
) -> Result<Vec<E2eStreamFrame>> {
    encrypt_stream_frames_with_rng(
        plaintext,
        stream_id,
        sender_delegatee,
        recipient_public_key,
        max_plaintext_frame_len,
        rng,
    )?
    .collect()
}

/// Decrypt a complete post-quantum hybrid KEM-authenticated E2E frame sequence into bytes.
pub fn decrypt_stream(
    frames: &[E2eStreamFrame],
    stream_id: E2eStreamId,
    expected_sender_delegatee: Did,
    recipient_secret_key: Secp256k1MlKem768SecretKey,
) -> Result<Vec<u8>> {
    let mut decryptor = E2eStreamDecryptor::new(
        stream_id,
        expected_sender_delegatee,
        recipient_secret_key,
        0,
    );
    let mut plaintext = Vec::new();

    for frame in frames {
        let frame_plaintext = decryptor.accept(frame)?;
        plaintext.extend_from_slice(&frame_plaintext);
    }

    decryptor.finish()?;
    Ok(plaintext)
}

/// Verify that `public_key` hashes to the expected delegatee DID.
pub fn ensure_public_key_matches_did(public_key: PublicKey<33>, expected: Did) -> Result<()> {
    let actual = Did::from(public_key.address());
    if actual == expected {
        Ok(())
    } else {
        Err(E2eError::PublicKeyDidMismatch { expected, actual })
    }
}

/// Validate that `public_key` decodes to a valid non-identity secp256k1 curve point.
pub fn ensure_valid_public_key(public_key: PublicKey<33>) -> Result<()> {
    let _: NonIdentityPoint<Secp256k1> = public_key
        .try_into()
        .map_err(|err: rings_core::error::Error| E2eError::InvalidPublicKey(err.to_string()))?;
    Ok(())
}

/// Increment a frame sequence counter, failing with [`E2eError::FrameSequenceOverflow`] on overflow.
fn next_sequence(sequence: u64) -> Result<u64> {
    sequence
        .checked_add(1)
        .ok_or(E2eError::FrameSequenceOverflow)
}
