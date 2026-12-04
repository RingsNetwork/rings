//! Bounded per-stream root-secret state machine and pre-initial continuation frame staging for
//! [`E2eInterpret`](super::E2eInterpret) (`#928`, `#1402`).
//!
//! Under stream-amortized post-quantum E2E encryption, only frame `0`
//! ([`E2eFramePosition::Initial`](super::E2eFramePosition::Initial)) carries the `1,121`-byte
//! `Secp256k1MlKem768Ciphertext` capsule, while continuation frames (`sequence >= 1`) derive their
//! per-frame AEAD keys from frame `0`'s `32`-byte stream root secret. Because overlay links make no
//! ordering guarantee, continuation frames may arrive at [`E2eInterpret`](super::E2eInterpret)
//! before frame `0`.
//!
//! Safety & Conservation Laws:
//! - **Single-Root Immutability**: Once frame `0` authenticates for `(from, stream_id)`, no later
//!   `Initial` frame can re-key or overwrite that stream's root secret.
//! - **Final-Frame Closure**: Any frame with `sequence > final_sequence`, conflicting `is_final`
//!   markers, or retroactive `is_final` below an already-opened higher sequence is rejected
//!   (including staged `sequence >= 1` frames when frame `0` arrives with `is_final == true`).
//! - **Per-Stream Replay Suppression**: Each `(from, stream_id, sequence)` opens at most once even
//!   if re-sent inside a fresh overlay `Transaction`.
//! - **Immediate Secret Zeroization**: As soon as all contiguous frames `0..=final_sequence` have
//!   opened, `root_secret` is dropped (`ZeroizeOnDrop`), leaving only a compact tombstone to
//!   suppress late replays.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;

use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
use rings_core::ecc::PublicKey;
use rings_core::message::REORDER_WINDOW;
use zeroize::Zeroizing;

use super::stream;
use super::E2eEvent;
use super::E2eFramePosition;
use super::E2ePacket;
use super::E2eStreamFrame;
use super::E2eStreamId;

/// Maximum authenticated active/tombstoned streams retained in [`E2eInboxStreams`].
const MAX_ACTIVE_INBOX_STREAMS: usize = 256;

/// Maximum unkeyed streams (where `sequence >= 1` arrived before `sequence == 0`) staged concurrently.
const MAX_PENDING_UNKEYED_STREAMS: usize = 32;

/// Maximum aggregate ciphertext bytes staged across all pre-initial continuation frames (`4 MiB`).
const MAX_PENDING_UNKEYED_BYTES: usize = 4 * 1024 * 1024;

/// Composite stream key scoping E2E streams to their authenticated origin account DID and UUID.
type InboxStreamKey = (Did, E2eStreamId);

/// Authenticated stream state established once frame `0` opens.
struct ActiveInboxStream {
    /// Authenticated sender session public key from frame `0`.
    sender_public_key: PublicKey<33>,
    /// Target recipient session public key from frame `0`.
    recipient_public_key: PublicKey<33>,
    /// Full hybrid recipient identity selected by frame `0`'s successful AEAD authentication.
    recipient_kem_b58: String,
    /// Decapsulated `32`-byte hybrid KEM shared secret (`None` once `0..=final_sequence` complete).
    root_secret: Option<Zeroizing<[u8; 32]>>,
    /// Authenticated final sequence number once an `is_final` frame opens.
    final_sequence: Option<u64>,
    /// Exclusive upper bound of the contiguous prefix `[0 .. contiguous_opened)` already opened.
    contiguous_opened: u64,
    /// Out-of-order sequences `>= contiguous_opened` already opened (`len <= REORDER_WINDOW`).
    sparse_opened: BTreeSet<u64>,
}

impl ActiveInboxStream {
    /// Construct an established stream after frame `0` opens, immediately zeroizing `root_secret`
    /// when frame `0` itself is final.
    fn from_initial(
        frame: &E2eStreamFrame,
        root_secret: Zeroizing<[u8; 32]>,
        recipient_kem_b58: String,
    ) -> Self {
        let (secret, final_sequence) = if frame.is_final {
            drop(root_secret);
            (None, Some(0))
        } else {
            (Some(root_secret), None)
        };
        Self {
            sender_public_key: frame.sender_public_key,
            recipient_public_key: frame.recipient_public_key,
            recipient_kem_b58,
            root_secret: secret,
            final_sequence,
            contiguous_opened: 1,
            sparse_opened: BTreeSet::new(),
        }
    }

    /// Whether `seq` has already been authenticated and opened on this stream.
    fn has_opened(&self, seq: u64) -> bool {
        seq < self.contiguous_opened || self.sparse_opened.contains(&seq)
    }

    /// Highest sequence number already opened on this stream (`>= 0` since frame `0` opened).
    fn max_opened(&self) -> u64 {
        self.sparse_opened
            .last()
            .copied()
            .unwrap_or_else(|| self.contiguous_opened.saturating_sub(1))
    }

    /// Validate sequence/finality bounds, AEAD-open `frame` against `self.root_secret`, advance the
    /// seen-sequence window, and zeroize `self.root_secret` once `0..=final_sequence` completes.
    fn try_open_continuation(&mut self, frame: &E2eStreamFrame, seq: u64) -> Option<Vec<u8>> {
        if self.sender_public_key != frame.sender_public_key
            || self.recipient_public_key != frame.recipient_public_key
            || self.has_opened(seq)
        {
            return None;
        }
        if let Some(final_seq) = self.final_sequence {
            if seq > final_seq || (frame.is_final && seq != final_seq) {
                return None;
            }
        }
        if frame.is_final && self.max_opened() > seq {
            return None;
        }
        if seq.saturating_sub(self.contiguous_opened) > REORDER_WINDOW {
            return None;
        }
        let secret = self.root_secret.as_ref()?;
        let plaintext = match stream::decrypt_frame_with_root_secret(frame, secret) {
            Ok(pt) => pt,
            Err(err) => {
                tracing::debug!(
                    stream_id = %frame.stream_id,
                    sequence = seq,
                    error = %err,
                    "dropping undecryptable continuation E2E stream frame before inbox admission"
                );
                return None;
            }
        };
        self.record_opened(seq, frame.is_final);
        Some(plaintext)
    }

    /// Record `seq` as opened and drop `root_secret` if all frames through `final_sequence` opened.
    fn record_opened(&mut self, seq: u64, is_final: bool) {
        if is_final {
            self.final_sequence = Some(seq);
        }
        if seq == self.contiguous_opened {
            self.contiguous_opened = self.contiguous_opened.saturating_add(1);
            while self.sparse_opened.remove(&self.contiguous_opened) {
                self.contiguous_opened = self.contiguous_opened.saturating_add(1);
            }
        } else {
            self.sparse_opened.insert(seq);
        }
        if self
            .final_sequence
            .is_some_and(|final_seq| self.contiguous_opened > final_seq)
        {
            self.root_secret = None;
        }
    }
}

/// Bounded state machine opening inbound [`E2ePacket`] items into [`E2eEvent`] records for [`super::E2eInbox`].
#[derive(Default)]
pub(super) struct E2eInboxStreams {
    /// Established streams (active or completed tombstones) keyed by `(from, stream_id)`.
    active: BTreeMap<InboxStreamKey, ActiveInboxStream>,
    /// FIFO eviction queue over `active` keys (`<= MAX_ACTIVE_INBOX_STREAMS`).
    active_order: VecDeque<InboxStreamKey>,
    /// Continuation frames (`1..=REORDER_WINDOW`) awaiting arrival of frame `0`.
    pending: BTreeMap<InboxStreamKey, BTreeMap<u64, E2eStreamFrame>>,
    /// Eviction queue over `pending` stream keys (`<= MAX_PENDING_UNKEYED_STREAMS`).
    pending_order: VecDeque<InboxStreamKey>,
    /// Total `ciphertext.len()` bytes currently held across `pending`.
    pending_bytes: usize,
}

impl E2eInboxStreams {
    /// Return whether `(from, stream_id)` currently retains a live (unzeroized) stream root secret
    /// (test witness for prompt completion zeroization).
    #[cfg(test)]
    pub(super) fn has_live_root_secret(&self, from: Did, stream_id: E2eStreamId) -> bool {
        self.active
            .get(&(from, stream_id))
            .is_some_and(|entry| entry.root_secret.is_some())
    }

    /// Convert a verified `(from, packet)` pair into zero, one, or more decrypted [`E2eEvent`]
    /// items ready for [`super::E2eInbox::push`].
    pub(super) fn process_packet(
        &mut self,
        from: Did,
        packet: &E2ePacket,
        decryption_keys: &[DelegateeKey],
    ) -> crate::error::Result<Vec<E2eEvent>> {
        match packet {
            E2ePacket::HandshakeRequest(request) => {
                let pk = request
                    .requester_public_key
                    .to_base58_check()
                    .map_err(|_| crate::error::Error::InvalidData)?;
                Ok(vec![handshake_event("handshakeRequest", from, pk)])
            }
            E2ePacket::HandshakeResponse(response) => {
                let pk = response
                    .responder_public_key
                    .to_base58_check()
                    .map_err(|_| crate::error::Error::InvalidData)?;
                Ok(vec![handshake_event("handshakeResponse", from, pk)])
            }
            E2ePacket::StreamFrame(frame) => {
                self.process_stream_frame(from, frame, decryption_keys)
            }
        }
    }

    /// Decrypt an inbound [`E2eStreamFrame`] (and any newly unblocked continuation frames) against
    /// `decryption_keys`.
    fn process_stream_frame(
        &mut self,
        from: Did,
        frame: &E2eStreamFrame,
        decryption_keys: &[DelegateeKey],
    ) -> crate::error::Result<Vec<E2eEvent>> {
        let key = (from, frame.stream_id);
        match &frame.position {
            E2eFramePosition::Initial { kem_capsule } => {
                self.process_initial_frame(from, key, frame, kem_capsule, decryption_keys)
            }
            E2eFramePosition::Continuation { sequence } => {
                self.process_continuation_frame(from, key, frame, sequence.get(), decryption_keys)
            }
        }
    }

    /// Decapsulate frame `0`, reject duplicate/re-keying `Initial` frames, enforce final-frame
    /// closure on staged continuations, and drain valid staged continuation frames in order.
    fn process_initial_frame(
        &mut self,
        from: Did,
        key: InboxStreamKey,
        frame: &E2eStreamFrame,
        kem_capsule: &rings_core::ecc::kem::Secp256k1MlKem768Ciphertext,
        decryption_keys: &[DelegateeKey],
    ) -> crate::error::Result<Vec<E2eEvent>> {
        if self.active.contains_key(&key) {
            return Ok(Vec::new());
        }
        let opened = match stream::decrypt_initial_frame_with_delegatee_keys(
            frame,
            kem_capsule,
            decryption_keys,
        ) {
            Ok(opened) => opened,
            Err(err) => {
                tracing::debug!(
                    sender = %from,
                    stream_id = %frame.stream_id,
                    sequence = 0,
                    error = %err,
                    "dropping undecryptable initial E2E stream frame before inbox admission"
                );
                return Ok(Vec::new());
            }
        };
        let recipient_kem_b58 = opened
            .recipient_public_key
            .to_base58_check()
            .map_err(|_| crate::error::Error::InvalidData)?;
        let mut events = vec![stream_frame_event(
            from,
            frame,
            recipient_kem_b58.clone(),
            &opened.plaintext,
        )?];
        let staged = self.take_pending_stream(&key);
        let mut stream_state =
            ActiveInboxStream::from_initial(frame, opened.root_secret, recipient_kem_b58);
        if !frame.is_final {
            for (seq, cont_frame) in staged {
                if let Some(pt) = stream_state.try_open_continuation(&cont_frame, seq) {
                    events.push(stream_frame_event(
                        from,
                        &cont_frame,
                        stream_state.recipient_kem_b58.clone(),
                        &pt,
                    )?);
                }
            }
        }
        self.insert_active(key, stream_state);
        Ok(events)
    }

    /// Decrypt a continuation frame against an established stream, or stage it if frame `0` has
    /// not yet arrived.
    fn process_continuation_frame(
        &mut self,
        from: Did,
        key: InboxStreamKey,
        frame: &E2eStreamFrame,
        sequence: u64,
        decryption_keys: &[DelegateeKey],
    ) -> crate::error::Result<Vec<E2eEvent>> {
        if let Some(stream_state) = self.active.get_mut(&key) {
            let Some(pt) = stream_state.try_open_continuation(frame, sequence) else {
                return Ok(Vec::new());
            };
            return Ok(vec![stream_frame_event(
                from,
                frame,
                stream_state.recipient_kem_b58.clone(),
                &pt,
            )?]);
        }
        let has_recipient_candidate = decryption_keys
            .iter()
            .any(|key| key.kem_public_key_ref().secp256k1() == frame.recipient_public_key);
        if has_recipient_candidate && sequence <= REORDER_WINDOW {
            self.stage_pending_continuation(key, sequence, frame);
        }
        Ok(Vec::new())
    }

    /// Record a newly established stream state, evicting the oldest entry when full.
    fn insert_active(&mut self, key: InboxStreamKey, state: ActiveInboxStream) {
        if !self.active.contains_key(&key) {
            while self.active.len() >= MAX_ACTIVE_INBOX_STREAMS {
                let Some(oldest) = self.active_order.pop_front() else {
                    break;
                };
                self.active.remove(&oldest);
            }
            self.active_order.push_back(key);
        }
        self.active.insert(key, state);
    }

    /// Buffer an out-of-order continuation frame awaiting frame `0`, respecting strict count and
    /// byte caps.
    fn stage_pending_continuation(
        &mut self,
        key: InboxStreamKey,
        seq: u64,
        frame: &E2eStreamFrame,
    ) {
        let frame_bytes = frame.ciphertext.len();
        if frame_bytes > MAX_PENDING_UNKEYED_BYTES {
            return;
        }
        if let Some(existing) = self.pending.get(&key) {
            if existing.contains_key(&seq) || existing.len() >= REORDER_WINDOW as usize {
                return;
            }
        } else {
            while self.pending.len() >= MAX_PENDING_UNKEYED_STREAMS {
                let Some(oldest) = self.pending_order.pop_front() else {
                    break;
                };
                self.remove_pending_entry(&oldest);
            }
        }
        while self.pending_bytes.saturating_add(frame_bytes) > MAX_PENDING_UNKEYED_BYTES {
            let Some(oldest) = self.pending_order.pop_front() else {
                return;
            };
            self.remove_pending_entry(&oldest);
        }
        let is_new_stream = !self.pending.contains_key(&key);
        self.pending
            .entry(key)
            .or_default()
            .insert(seq, frame.clone());
        if is_new_stream {
            self.pending_order.push_back(key);
        }
        self.pending_bytes = self.pending_bytes.saturating_add(frame_bytes);
    }

    /// Remove and return all staged continuation frames for `key`.
    fn take_pending_stream(&mut self, key: &InboxStreamKey) -> BTreeMap<u64, E2eStreamFrame> {
        self.pending_order.retain(|item| item != key);
        self.remove_pending_entry(key).unwrap_or_default()
    }

    /// Remove `key` from `self.pending` and subtract its ciphertext bytes from `self.pending_bytes`.
    fn remove_pending_entry(
        &mut self,
        key: &InboxStreamKey,
    ) -> Option<BTreeMap<u64, E2eStreamFrame>> {
        let removed = self.pending.remove(key)?;
        let freed: usize = removed.values().map(|f| f.ciphertext.len()).sum();
        self.pending_bytes = self.pending_bytes.saturating_sub(freed);
        Some(removed)
    }
}

/// Construct a handshake [`E2eEvent`] with Base58Check-encoded `public_key`.
fn handshake_event(kind: &str, from: Did, public_key: String) -> E2eEvent {
    E2eEvent {
        kind: kind.to_owned(),
        from: from.to_string(),
        public_key: Some(public_key),
        recipient_public_key: None,
        kem_capsule: None,
        stream_id: None,
        sequence: None,
        is_final: None,
        ciphertext_blocks: None,
        ciphertext: None,
        plaintext: None,
    }
}

/// Construct a decrypted `"streamFrame"` [`E2eEvent`].
fn stream_frame_event(
    from: Did,
    frame: &E2eStreamFrame,
    recipient_public_key: String,
    plaintext_bytes: &[u8],
) -> crate::error::Result<E2eEvent> {
    let kem_capsule = match &frame.position {
        E2eFramePosition::Initial { kem_capsule } => Some(
            kem_capsule
                .to_base58_check()
                .map_err(|_| crate::error::Error::InvalidData)?,
        ),
        E2eFramePosition::Continuation { .. } => None,
    };
    Ok(E2eEvent {
        kind: "streamFrame".to_owned(),
        from: from.to_string(),
        public_key: Some(super::public_key_json_string(frame.sender_public_key)?),
        recipient_public_key: Some(recipient_public_key),
        kem_capsule,
        stream_id: Some(frame.stream_id.to_string()),
        sequence: Some(frame.sequence()),
        is_final: Some(frame.is_final),
        ciphertext_blocks: Some(frame.ciphertext_blocks()),
        ciphertext: Some(base64::encode(&frame.ciphertext)),
        plaintext: Some(base64::encode(plaintext_bytes)),
    })
}
