//! Pure ECIES (`ECDH` + `HKDF-SHA256` + `ChaCha20-Poly1305`) stream framing, encryption, and
//! bounded out-of-order decryption for the built-in `"e2e"` protocol.

use std::collections::BTreeMap;
use std::time::Duration;

use chacha20poly1305::aead::Aead;
use chacha20poly1305::aead::KeyInit;
use chacha20poly1305::aead::Payload;
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::Key;
use chacha20poly1305::Nonce;
use hkdf::Hkdf;
use rand::RngCore;
use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
use rings_core::ecc::group::Point;
use rings_core::ecc::group::Secp256k1;
use rings_core::ecc::prime_order::NonIdentityPoint;
use rings_core::ecc::prime_order::NonZeroScalar;
use rings_core::ecc::prime_order::SHARED_SECRET_BYTES;
use rings_core::ecc::PublicKey;
use rings_core::ecc::SecretKey;
use rings_core::message::REORDER_DEADLINE;
use rings_core::message::REORDER_WINDOW;
use rings_core::utils::SystemEntropy;
use sha2::Sha256;
use zeroize::Zeroizing;

use super::E2eError;
use super::E2eStreamFrame;
use super::E2eStreamId;
use super::Result;
use super::E2E_AEAD_TAG_LEN;
use super::MAX_E2E_FRAME_PLAINTEXT_BYTES;

/// Byte length of the ChaCha20-Poly1305 AEAD key.
const E2E_AEAD_KEY_LEN: usize = 32;
/// Byte length of the ChaCha20-Poly1305 AEAD nonce.
const E2E_AEAD_NONCE_LEN: usize = 12;
/// HKDF salt for E2E ECIES v2 session-keyed derivation.
const E2E_ECIES_SALT: &[u8] = b"rings-node:e2e-ecies-v2:salt";
/// HKDF info label for E2E ECIES v2 ChaCha20-Poly1305 key/nonce expansion.
const E2E_ECIES_INFO: &[u8] = b"rings-node:e2e-ecies-v2:chacha20poly1305";
/// Domain tag prefix bound into E2E ECIES v2 associated authenticated data.
const E2E_ECIES_AAD_TAG: &[u8] = b"rings-node:e2e-ecies-v2:aad";
/// Fixed byte length of the serialized E2E ECIES v2 AAD buffer.
const E2E_ECIES_AAD_LEN: usize = E2E_ECIES_AAD_TAG.len() + 16 + 33 + 33 + 33 + 8 + 1;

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
pub struct E2eStreamFrames<'a, R: RngCore> {
    /// Source iterator yielding plaintext slices and final markers.
    plaintext_frames: E2ePlaintextFrames<'a>,
    /// Stateful stream encryptor tracking sequence numbers and keys.
    encryptor: E2eStreamEncryptor,
    /// Random number generator used to sample per-frame ephemeral keys.
    rng: R,
}

/// Stateful streaming encryptor for ECIES body frames.
pub struct E2eStreamEncryptor {
    /// Stream identifier bound into every emitted frame.
    stream_id: E2eStreamId,
    /// Sender's compressed secp256k1 session public key.
    sender_public_key: PublicKey<33>,
    /// Recipient's compressed secp256k1 session public key.
    recipient_public_key: PublicKey<33>,
    /// Next frame sequence number to emit.
    next_sequence: u64,
    /// Whether a final frame has already been emitted.
    closed: bool,
}

/// Recipient decryption capability held inside [`E2eStreamDecryptor`].
#[derive(Clone)]
pub(super) enum RecipientDecryptionKey {
    /// Session [`DelegateeKey`] from [`Processor::decryption_keys_at`](crate::processor::Processor).
    Delegatee(DelegateeKey),
    /// Explicit raw secp256k1 [`SecretKey`] supplied directly by a caller or test.
    Secret(SecretKey),
}

impl RecipientDecryptionKey {
    /// Return the compressed secp256k1 public key corresponding to this secret key.
    pub(super) fn public_key(&self) -> PublicKey<33> {
        match self {
            Self::Delegatee(key) => key.delegatee_public_key(),
            Self::Secret(secret) => secret.pubkey(),
        }
    }

    /// Compute the zeroized ECDH shared secret with `ephemeral_point`.
    fn diffie_hellman(
        &self,
        ephemeral_point: &NonIdentityPoint<Secp256k1>,
    ) -> Zeroizing<[u8; SHARED_SECRET_BYTES]> {
        match self {
            Self::Delegatee(key) => key.diffie_hellman(ephemeral_point),
            Self::Secret(secret) => {
                ephemeral_point.shared_secret(&NonZeroScalar::<Secp256k1>::from_secret_key(secret))
            }
        }
    }
}

/// Stateful streaming decryptor for ECIES body frames.
pub struct E2eStreamDecryptor {
    /// Expected stream identifier for all frames in this stream.
    stream_id: E2eStreamId,
    /// Expected authenticated sender session-key DID (`origin_delegatee`).
    expected_sender_delegatee: Did,
    /// Candidate recipient session keys (active key plus any retained unexpired rotated keys).
    recipient_keys: Vec<RecipientDecryptionKey>,
    /// Next contiguous frame sequence number awaiting decryption.
    next_sequence: u64,
    /// Observed sequence number of the final frame, once received.
    final_sequence: Option<u64>,
    /// Whether the final frame has been decrypted and released.
    seen_final: bool,
    /// Maximum out-of-order distance ahead of `next_sequence` buffered in `pending_frames`.
    reorder_window: u64,
    /// Out-of-order frames buffered by sequence number until gaps arrive.
    pending_frames: BTreeMap<u64, E2eStreamFrame>,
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

impl<R: RngCore> Iterator for E2eStreamFrames<'_, R> {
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
    /// Create an ECIES streaming encryptor for `recipient_public_key`.
    pub fn new(
        stream_id: E2eStreamId,
        sender_public_key: PublicKey<33>,
        recipient_public_key: PublicKey<33>,
    ) -> Result<Self> {
        ensure_valid_public_key(sender_public_key)?;
        ensure_valid_public_key(recipient_public_key)?;
        Ok(Self {
            stream_id,
            sender_public_key,
            recipient_public_key,
            next_sequence: 0,
            closed: false,
        })
    }

    /// Encrypt one non-final plaintext frame.
    pub fn encrypt_next(
        &mut self,
        plaintext: &[u8],
        rng: &mut impl RngCore,
    ) -> Result<E2eStreamFrame> {
        self.encrypt_frame(plaintext, false, rng)
    }

    /// Encrypt the final plaintext frame and close this stream.
    pub fn encrypt_final(
        &mut self,
        plaintext: &[u8],
        rng: &mut impl RngCore,
    ) -> Result<E2eStreamFrame> {
        self.encrypt_frame(plaintext, true, rng)
    }

    /// Encrypt one [`E2ePlaintextFrame`], dispatching to [`Self::encrypt_final`] or [`Self::encrypt_next`].
    fn encrypt_plaintext_frame(
        &mut self,
        frame: E2ePlaintextFrame<'_>,
        rng: &mut impl RngCore,
    ) -> Result<E2eStreamFrame> {
        if frame.is_final {
            self.encrypt_final(frame.plaintext, rng)
        } else {
            self.encrypt_next(frame.plaintext, rng)
        }
    }

    /// Encrypt `plaintext` into the next [`E2eStreamFrame`], marking the stream closed if `is_final`.
    fn encrypt_frame(
        &mut self,
        plaintext: &[u8],
        is_final: bool,
        rng: &mut impl RngCore,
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
        if is_final {
            self.closed = true;
        } else {
            self.next_sequence = next_sequence(sequence)?;
        }

        let recipient_point = NonIdentityPoint::<Secp256k1>::try_from(self.recipient_public_key)
            .map_err(|err| E2eError::InvalidPublicKey(err.to_string()))?;
        let ephemeral_secret_key = SecretKey::random_with_rng(rng);
        let ephemeral_scalar = NonZeroScalar::<Secp256k1>::from_secret_key(&ephemeral_secret_key);
        let ephemeral_public_key =
            PublicKey::from(&NonIdentityPoint::generator_mul(&ephemeral_scalar));
        let shared_secret = recipient_point.shared_secret(&ephemeral_scalar);
        let derived = derive_e2e_key_and_nonce(shared_secret.as_slice(), true)?;
        let aad = e2e_ecies_aad(
            self.stream_id,
            self.sender_public_key,
            self.recipient_public_key,
            ephemeral_public_key,
            sequence,
            is_final,
        );
        let cipher = ChaCha20Poly1305::new(Key::from_slice(derived.key.as_slice()));
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(derived.nonce.as_slice()), Payload {
                msg: plaintext,
                aad: aad.as_slice(),
            })
            .map_err(|_| E2eError::EncryptionFailed("E2E AEAD seal failed".to_string()))?;
        debug_assert_eq!(ciphertext.len(), plaintext.len() + E2E_AEAD_TAG_LEN);

        Ok(E2eStreamFrame {
            stream_id: self.stream_id,
            sender_public_key: self.sender_public_key,
            recipient_public_key: self.recipient_public_key,
            ephemeral_public_key,
            sequence,
            is_final,
            ciphertext,
        })
    }
}

impl E2eStreamDecryptor {
    /// Create an ECIES streaming decryptor for a single recipient [`SecretKey`], at `now_ms`.
    pub fn new(
        stream_id: E2eStreamId,
        expected_sender_delegatee: Did,
        recipient_secret_key: SecretKey,
        now_ms: u128,
    ) -> Self {
        Self::from_recipient_keys(
            stream_id,
            expected_sender_delegatee,
            vec![RecipientDecryptionKey::Secret(recipient_secret_key)],
            now_ms,
        )
    }

    /// Create an ECIES streaming decryptor backed by a node's active and retained session
    /// [`DelegateeKey`] ring (`#1153`), at `now_ms`.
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
            next_sequence: 0,
            final_sequence: None,
            seen_final: false,
            reorder_window: REORDER_WINDOW,
            pending_frames: BTreeMap::new(),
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
    ///
    /// Out-of-order future frames are buffered and return an empty vector until the missing
    /// lower sequence numbers arrive. Fails with [`E2eError::StreamStalled`] when, even after
    /// this frame, the stream has made no progress for its stall deadline.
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
    /// stall deadline. A caller polls this while no frame arrives, so a lost final frame is
    /// reported, not waited for.
    pub fn check(&self, now_ms: u128) -> Result<()> {
        let stalled_ms = now_ms.saturating_sub(self.progress_ms);
        if self.seen_final || stalled_ms <= self.stall_deadline.as_millis() {
            return Ok(());
        }
        Err(E2eError::StreamStalled {
            next_sequence: self.next_sequence,
            buffered: self.pending_frames.len(),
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

        if frame.is_final {
            self.final_sequence = Some(frame.sequence);
        }
        self.pending_frames.insert(frame.sequence, frame.clone());
        self.decrypt_ready_frames()
    }

    /// Validate `frame`'s stream ID, sender delegatee, recipient session key, sequence bounds,
    /// and final-frame invariants.
    fn validate_frame(&self, frame: &E2eStreamFrame) -> Result<FrameAcceptance> {
        if frame.stream_id != self.stream_id {
            return Err(E2eError::StreamIdMismatch {
                expected: self.stream_id,
                actual: frame.stream_id,
            });
        }

        frame.verify_sender(self.expected_sender_delegatee)?;
        let _ = self.matching_recipient_key(frame.recipient_public_key)?;

        if self.is_consumed_duplicate(frame) {
            return Ok(FrameAcceptance::Duplicate);
        }

        if let Some(pending_frame) = self.pending_frames.get(&frame.sequence) {
            if pending_frame == frame {
                return Ok(FrameAcceptance::Duplicate);
            }

            return Err(E2eError::FrameSequenceMismatch {
                expected: self.next_sequence,
                actual: frame.sequence,
            });
        }

        if self.seen_final {
            return Err(E2eError::FrameAfterFinal);
        }

        if self.exceeds_reorder_window(frame.sequence) {
            return Err(E2eError::FrameReorderWindowExceeded {
                next_sequence: self.next_sequence,
                actual: frame.sequence,
                window: self.reorder_window,
            });
        }

        if let Some(final_sequence) = self.final_sequence {
            if frame.sequence > final_sequence {
                return Err(E2eError::FrameAfterFinal);
            }

            if frame.is_final && frame.sequence != final_sequence {
                return Err(E2eError::FrameSequenceMismatch {
                    expected: final_sequence,
                    actual: frame.sequence,
                });
            }
        }

        if frame.is_final && self.has_pending_frame_after(frame.sequence) {
            return Err(E2eError::FrameAfterFinal);
        }

        Ok(FrameAcceptance::New)
    }

    /// Resolve the recipient decryption key matching `recipient_public_key`.
    fn matching_recipient_key(
        &self,
        recipient_public_key: PublicKey<33>,
    ) -> Result<&RecipientDecryptionKey> {
        self.recipient_keys
            .iter()
            .find(|key| key.public_key() == recipient_public_key)
            .ok_or(E2eError::RecipientKeyUnavailable {
                recipient_public_key,
            })
    }

    /// Decrypt and drain all contiguous pending frames starting from `self.next_sequence`.
    fn decrypt_ready_frames(&mut self) -> Result<Vec<u8>> {
        let mut plaintext = Vec::new();

        while let Some(frame) = self.pending_frames.get(&self.next_sequence) {
            let recipient_key = self.matching_recipient_key(frame.recipient_public_key)?;
            let frame_plaintext = decrypt_ecies_frame(frame, recipient_key)?;
            let is_final = frame.is_final;
            plaintext.extend_from_slice(&frame_plaintext);
            self.pending_frames.remove(&self.next_sequence);

            if is_final {
                self.seen_final = true;
                break;
            }

            self.next_sequence = next_sequence(self.next_sequence)?;
        }

        Ok(plaintext)
    }

    /// Return whether any buffered pending frame has a sequence strictly greater than `sequence`.
    fn has_pending_frame_after(&self, sequence: u64) -> bool {
        self.pending_frames
            .last_key_value()
            .is_some_and(|(pending_sequence, _)| *pending_sequence > sequence)
    }

    /// Return whether `frame` falls within the already-decrypted sequence range.
    fn is_consumed_duplicate(&self, frame: &E2eStreamFrame) -> bool {
        if frame.sequence < self.next_sequence {
            return true;
        }

        self.seen_final
            && self
                .final_sequence
                .is_some_and(|final_sequence| frame.sequence <= final_sequence)
    }

    /// Return whether `sequence` lies beyond the configured reorder window from `self.next_sequence`.
    fn exceeds_reorder_window(&self, sequence: u64) -> bool {
        sequence.saturating_sub(self.next_sequence) > self.reorder_window
    }
}

/// Match `frame.recipient_public_key` against `delegatee_keys` and AEAD-open one [`E2eStreamFrame`].
pub(super) fn decrypt_ecies_frame_with_delegatee_keys(
    frame: &E2eStreamFrame,
    delegatee_keys: &[DelegateeKey],
) -> Result<Vec<u8>> {
    let matched = delegatee_keys
        .iter()
        .find(|key| key.delegatee_public_key() == frame.recipient_public_key)
        .ok_or(E2eError::RecipientKeyUnavailable {
            recipient_public_key: frame.recipient_public_key,
        })?;
    decrypt_ecies_frame(frame, &RecipientDecryptionKey::Delegatee(matched.clone()))
}

/// Perform ECDH key agreement and ChaCha20-Poly1305 AEAD decryption for one [`E2eStreamFrame`].
pub(super) fn decrypt_ecies_frame(
    frame: &E2eStreamFrame,
    recipient_key: &RecipientDecryptionKey,
) -> Result<Vec<u8>> {
    frame.verify_ciphertext_bounds()?;
    let ephemeral_point = NonIdentityPoint::<Secp256k1>::try_from(frame.ephemeral_public_key)
        .map_err(|err| E2eError::InvalidPublicKey(err.to_string()))?;
    let shared_secret = recipient_key.diffie_hellman(&ephemeral_point);
    let derived = derive_e2e_key_and_nonce(shared_secret.as_slice(), false)?;
    let aad = e2e_ecies_aad(
        frame.stream_id,
        frame.sender_public_key,
        frame.recipient_public_key,
        frame.ephemeral_public_key,
        frame.sequence,
        frame.is_final,
    );
    let cipher = ChaCha20Poly1305::new(Key::from_slice(derived.key.as_slice()));
    cipher
        .decrypt(Nonce::from_slice(derived.nonce.as_slice()), Payload {
            msg: frame.ciphertext.as_slice(),
            aad: aad.as_slice(),
        })
        .map_err(|_| E2eError::DecryptionFailed("E2E AEAD open failed".to_string()))
}

/// Zeroized AEAD key and nonce material derived from an ECDH shared secret via HKDF-SHA256.
struct E2eDerivedMaterial {
    /// 32-byte ChaCha20-Poly1305 key.
    key: Zeroizing<[u8; E2E_AEAD_KEY_LEN]>,
    /// 12-byte ChaCha20-Poly1305 nonce.
    nonce: Zeroizing<[u8; E2E_AEAD_NONCE_LEN]>,
}

/// Derive the per-frame ChaCha20-Poly1305 key and nonce from `shared_secret` using HKDF-SHA256.
fn derive_e2e_key_and_nonce(
    shared_secret: &[u8],
    encrypt_side: bool,
) -> Result<E2eDerivedMaterial> {
    let mut okm = Zeroizing::new(vec![u8::default(); E2E_AEAD_KEY_LEN + E2E_AEAD_NONCE_LEN]);
    Hkdf::<Sha256>::new(Some(E2E_ECIES_SALT), shared_secret)
        .expand(E2E_ECIES_INFO, okm.as_mut_slice())
        .map_err(|_| {
            if encrypt_side {
                E2eError::EncryptionFailed("E2E key derivation failed".to_string())
            } else {
                E2eError::DecryptionFailed("E2E key derivation failed".to_string())
            }
        })?;
    let (key_bytes, nonce_bytes) = okm.split_at(E2E_AEAD_KEY_LEN);
    let mut key = Zeroizing::<[u8; E2E_AEAD_KEY_LEN]>::default();
    key.copy_from_slice(key_bytes);
    let mut nonce = Zeroizing::<[u8; E2E_AEAD_NONCE_LEN]>::default();
    nonce.copy_from_slice(nonce_bytes);
    Ok(E2eDerivedMaterial { key, nonce })
}

/// Assemble the fixed-length associated authenticated data binding stream metadata to a frame.
fn e2e_ecies_aad(
    stream_id: E2eStreamId,
    sender_public_key: PublicKey<33>,
    recipient_public_key: PublicKey<33>,
    ephemeral_public_key: PublicKey<33>,
    sequence: u64,
    is_final: bool,
) -> [u8; E2E_ECIES_AAD_LEN] {
    let mut aad = [0u8; E2E_ECIES_AAD_LEN];
    let mut offset = 0usize;
    for part in [
        E2E_ECIES_AAD_TAG,
        stream_id.as_bytes().as_slice(),
        sender_public_key.0.as_slice(),
        recipient_public_key.0.as_slice(),
        ephemeral_public_key.0.as_slice(),
        sequence.to_be_bytes().as_slice(),
        [u8::from(is_final)].as_slice(),
    ] {
        let next = offset + part.len();
        if let Some(slot) = aad.get_mut(offset..next) {
            slot.copy_from_slice(part);
        }
        offset = next;
    }
    debug_assert_eq!(offset, E2E_ECIES_AAD_LEN);
    aad
}

/// Encrypt a byte slice lazily into ECIES-authenticated E2E stream frames.
pub fn encrypt_stream_frames_with_rng<R: RngCore>(
    plaintext: &[u8],
    stream_id: E2eStreamId,
    sender_public_key: PublicKey<33>,
    recipient_public_key: PublicKey<33>,
    max_plaintext_frame_len: usize,
    rng: R,
) -> Result<E2eStreamFrames<'_, R>> {
    Ok(E2eStreamFrames {
        plaintext_frames: E2ePlaintextFrames::new(plaintext, max_plaintext_frame_len)?,
        encryptor: E2eStreamEncryptor::new(stream_id, sender_public_key, recipient_public_key)?,
        rng,
    })
}

/// Encrypt a byte slice lazily with the default system entropy source.
pub fn encrypt_stream_frames(
    plaintext: &[u8],
    stream_id: E2eStreamId,
    sender_public_key: PublicKey<33>,
    recipient_public_key: PublicKey<33>,
    max_plaintext_frame_len: usize,
) -> Result<E2eStreamFrames<'_, SystemEntropy>> {
    encrypt_stream_frames_with_rng(
        plaintext,
        stream_id,
        sender_public_key,
        recipient_public_key,
        max_plaintext_frame_len,
        SystemEntropy,
    )
}

/// Encrypt a byte slice into ECIES-authenticated E2E stream frames.
pub fn encrypt_stream_with_rng(
    plaintext: &[u8],
    stream_id: E2eStreamId,
    sender_public_key: PublicKey<33>,
    recipient_public_key: PublicKey<33>,
    max_plaintext_frame_len: usize,
    rng: &mut impl RngCore,
) -> Result<Vec<E2eStreamFrame>> {
    encrypt_stream_frames_with_rng(
        plaintext,
        stream_id,
        sender_public_key,
        recipient_public_key,
        max_plaintext_frame_len,
        rng,
    )?
    .collect()
}

/// Decrypt a complete ECIES-authenticated E2E frame sequence into bytes.
pub fn decrypt_stream(
    frames: &[E2eStreamFrame],
    stream_id: E2eStreamId,
    expected_sender_delegatee: Did,
    recipient_secret_key: SecretKey,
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
    let _: Point<Secp256k1> = public_key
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
