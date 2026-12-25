//! Post-quantum hybrid `Secp256k1MlKem768` link session keys, per-lane `ChaCha20-Poly1305` frame
//! encryption (`FrameKind::Encrypted`), and `16`-byte `HMAC-SHA256-128` forwarding-hop MACs
//! (`#928`, `#1402`).
//!
//! Basis & Security Laws:
//! - **HNDL Forward Secrecy**: Every 2+-step connection handshake generates a fresh ephemeral
//!   [`Secp256k1MlKem768SecretKey`](crate::crypto::hybrid::kem::Secp256k1MlKem768SecretKey) on the initiator
//!   (`ConnectLinkKem::Offer`), encapsulated by the responder (`ConnectLinkKem::Answer`), and
//!   consumes/zeroizes the ephemeral decapsulation key immediately upon step-1 completion.
//! - **Transcript & Directional Separation**: `kem_domain` binds `(network_id, initiator_did,
//!   responder_did)`, and `HKDF-SHA256` derives four independent `32`-byte keys (`i2r_aead`,
//!   `r2i_aead`, `i2r_hop_mac`, `r2i_hop_mac`) so initiator-to-responder and responder-to-initiator
//!   keys have zero overlap (`<i2r, r2i> = 0`).
//! - **Lane-Orthogonal Anti-Replay**: Each transport [`ChannelLane`] (`0..CHANNEL_POOL_SIZE`,
//!   plus unlaned `0xff` at slot [`CHANNEL_POOL_SIZE`]) owns an independent monotonic `u64`
//!   sequence counter and `256`-packet sliding replay window, preventing cross-lane head-of-line
//!   scheduling skew from evicting valid control or data nonces while rejecting replays and
//!   cross-lane splicing.

#![deny(missing_docs)]

use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Mutex;

use bytes::Bytes;
use chacha20poly1305::aead::Aead;
use chacha20poly1305::aead::KeyInit;
use chacha20poly1305::aead::Payload;
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::Key;
use chacha20poly1305::Nonce;
use hkdf::Hkdf;
use rand::CryptoRng;
use rand::RngCore;
use rings_transport::core::frame::encode_frame_bytes;
use rings_transport::core::frame::split_protocol_frame;
use rings_transport::core::frame::FrameKind;
use rings_transport::core::frame::FRAME_HEADER_LEN;
use rings_transport::core::frame::FRAME_MAGIC;
use rings_transport::core::frame::WIRE_VERSION;
use rings_transport::core::pool::ChannelLane;
use rings_transport::core::pool::CHANNEL_POOL_SIZE;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use crate::crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::message::LinkKemAnswer;

/// Sentinel lane tag carried by [`FrameKind::Encrypted`] frames emitted outside a numbered
/// [`ChannelLane`] (for example direct callback unit tests).
pub(crate) const UNLANED_ENCRYPTED_TAG: u8 = 0xff;

/// Total independent nonce/replay slots per link (`CHANNEL_POOL_SIZE` lanes + 1 unlaned slot).
const LINK_NONCE_SLOTS: usize = (CHANNEL_POOL_SIZE as usize) + 1;

/// Byte length of the per-frame `(lane_tag: u8, sequence: [u8; 8])` prefix inside an encrypted
/// frame body.
const ENCRYPTED_FRAME_PREFIX_LEN: usize = 1 + 8;

/// Byte length of the `ChaCha20-Poly1305` authentication tag.
const POLY1305_TAG_LEN: usize = 16;

/// Exact byte overhead added when sealing a canonical `LinkFrame` into [`FrameKind::Encrypted`]:
/// `1`-byte `lane_tag` + `8`-byte sequence + `1`-byte encrypted inner `FrameKind` + `16`-byte
/// `Poly1305` authentication tag = `26` bytes.
pub const LINK_AEAD_OVERHEAD: usize = ENCRYPTED_FRAME_PREFIX_LEN + 1 + POLY1305_TAG_LEN;
const _: () = assert!(LINK_AEAD_OVERHEAD == rings_chunk::consts::LINK_AEAD_OVERHEAD);

/// Truncated `HMAC-SHA256-128` tag width in bytes for [`crate::message::ForwarderProof::LinkMac`].
pub const LINK_HOP_MAC_BYTES: usize = 16;

/// Byte length of the step-`1` responder key-confirmation tag carried in [`LinkKemAnswer`].
pub const LINK_KEY_CONFIRM_BYTES: usize = 32;

/// Domain-separation prefix for the hybrid KEM link handshake encapsulation.
const LINK_KEM_DOMAIN_PREFIX: &[u8] = b"rings-core:link-kem:secp256k1-mlkem768:v1\0";

/// HKDF salt for expanding link AEAD and hop-MAC keys from the hybrid KEM shared secret.
const LINK_KDF_SALT: &[u8] = b"rings-core:link-kdf:v1";

/// HKDF info label for initiator-to-responder `ChaCha20-Poly1305` frame key.
const INFO_AEAD_I2R: &[u8] = b"rings-core:link-aead:i2r:v1";
/// HKDF info label for responder-to-initiator `ChaCha20-Poly1305` frame key.
const INFO_AEAD_R2I: &[u8] = b"rings-core:link-aead:r2i:v1";
/// HKDF info label for initiator-to-responder `HMAC-SHA256-128` hop MAC key.
const INFO_HOP_MAC_I2R: &[u8] = b"rings-core:link-hop-mac:i2r:v1";
/// HKDF info label for responder-to-initiator `HMAC-SHA256-128` hop MAC key.
const INFO_HOP_MAC_R2I: &[u8] = b"rings-core:link-hop-mac:r2i:v1";
/// HKDF info label for the step-`1` responder key-confirmation tag.
const INFO_KEY_CONFIRM_R2I: &[u8] = b"rings-core:link-key-confirm:r2i:v1";

/// Domain-separation prefix for `HMAC-SHA256-128` forwarding-hop MAC transcripts.
const HOP_MAC_TRANSCRIPT_PREFIX: &[u8] = b"rings-core:link-hop-mac-msg:v1\0";

/// Endpoint role in a 1-RTT `ConnectNode` hybrid KEM handshake.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LinkHandshakeRole {
    /// Sent `ConnectLinkKem::Offer` at step `0` and decapsulates `ConnectLinkKem::Answer` at step `1`.
    Initiator,
    /// Received `ConnectLinkKem::Offer` at step `0` and encapsulates `ConnectLinkKem::Answer` at step `1`.
    Responder,
}

/// Sliding `256`-packet anti-replay window for one link lane.
#[derive(Debug, Default)]
struct LaneReplayWindow {
    /// Highest accepted sequence number (`None` before any packet is accepted on this lane).
    highest: Option<u64>,
    /// `256`-bit bitmap of accepted sequences `[highest - 255 ..= highest]`, where bit `0` of
    /// `bitmap[0]` marks `highest`.
    bitmap: [u64; 4],
}

impl LaneReplayWindow {
    /// Check whether `seq` is fresh within the `256`-packet window without mutating state.
    const fn accepts(&self, seq: u64) -> bool {
        let Some(highest) = self.highest else {
            return true;
        };
        if seq > highest {
            return true;
        }
        let delta = highest - seq;
        if delta >= 256 {
            return false;
        }
        let word = (delta / 64) as usize;
        let bit = delta % 64;
        match self.bitmap.as_slice() {
            [w0, w1, w2, w3] => {
                let target = match word {
                    0 => *w0,
                    1 => *w1,
                    2 => *w2,
                    _ => *w3,
                };
                (target & (1_u64 << bit)) == 0
            }
            _ => false,
        }
    }

    /// Commit `seq` as accepted after AEAD authentication succeeds. Returns `false` if a
    /// concurrent caller already committed `seq` or pushed it past the window.
    fn commit(&mut self, seq: u64) -> bool {
        if !self.accepts(seq) {
            return false;
        }
        let Some(highest) = self.highest else {
            self.highest = Some(seq);
            self.bitmap = [1, 0, 0, 0];
            return true;
        };
        if seq > highest {
            let shift = seq - highest;
            self.shift_left(shift);
            self.highest = Some(seq);
            if let Some(w0) = self.bitmap.first_mut() {
                *w0 |= 1;
            }
            return true;
        }
        let delta = highest - seq;
        let word = (delta / 64) as usize;
        let bit = delta % 64;
        if let Some(slot) = self.bitmap.get_mut(word) {
            *slot |= 1_u64 << bit;
            return true;
        }
        false
    }

    /// Shift the `256`-bit bitmap by `shift` positions when `highest` advances.
    fn shift_left(&mut self, shift: u64) {
        if shift >= 256 {
            self.bitmap = [0; 4];
            return;
        }
        let word_shift = (shift / 64) as usize;
        let bit_shift = (shift % 64) as u32;
        let mut next = [0_u64; 4];
        for (dst_idx, dst) in next.iter_mut().enumerate().rev() {
            if dst_idx >= word_shift {
                let src_idx = dst_idx - word_shift;
                let mut val = self
                    .bitmap
                    .get(src_idx)
                    .copied()
                    .unwrap_or(0)
                    .checked_shl(bit_shift)
                    .unwrap_or(0);
                if bit_shift > 0 && src_idx > 0 {
                    let carry = self
                        .bitmap
                        .get(src_idx - 1)
                        .copied()
                        .unwrap_or(0)
                        .checked_shr(64 - bit_shift)
                        .unwrap_or(0);
                    val |= carry;
                }
                *dst = val;
            }
        }
        self.bitmap = next;
    }
}

/// Directional AEAD and symmetric hop-MAC session keys established for one connection generation.
pub(crate) struct LinkSessionKeys {
    /// Outbound `ChaCha20-Poly1305` frame key (`32` bytes).
    aead_send_key: Zeroizing<[u8; 32]>,
    /// Inbound `ChaCha20-Poly1305` frame key (`32` bytes).
    aead_recv_key: Zeroizing<[u8; 32]>,
    /// Outbound `HMAC-SHA256-128` forwarding-hop MAC key (`32` bytes).
    hop_mac_send_key: Zeroizing<[u8; 32]>,
    /// Inbound `HMAC-SHA256-128` forwarding-hop MAC key (`32` bytes).
    hop_mac_recv_key: Zeroizing<[u8; 32]>,
    /// Per-lane monotonic outbound sequence counters.
    send_sequences: [AtomicU64; LINK_NONCE_SLOTS],
    /// Per-lane inbound anti-replay windows.
    recv_windows: [Mutex<LaneReplayWindow>; LINK_NONCE_SLOTS],
}

impl std::fmt::Debug for LinkSessionKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkSessionKeys")
            .field("keys", &"<redacted>")
            .finish()
    }
}

/// Build the canonical `86`-byte hybrid KEM domain binding `(network_id, initiator, responder)`.
fn build_kem_domain(network_id: u32, initiator: Did, responder: Did) -> Vec<u8> {
    let mut domain = Vec::with_capacity(LINK_KEM_DOMAIN_PREFIX.len() + 4 + 20 + 20);
    domain.extend_from_slice(LINK_KEM_DOMAIN_PREFIX);
    domain.extend_from_slice(&network_id.to_be_bytes());
    domain.extend_from_slice(initiator.as_bytes());
    domain.extend_from_slice(responder.as_bytes());
    domain
}

/// Map a transport `carrier` lane into `(lane_tag, slot_index)`.
fn lane_tag_and_slot(carrier: Option<ChannelLane>) -> Result<(u8, usize)> {
    match carrier {
        Some(lane) => {
            let idx = usize::from(lane.index());
            if idx >= CHANNEL_POOL_SIZE as usize {
                return Err(Error::InvalidMessage(format!(
                    "encrypted frame carrier lane {} out of bounds",
                    lane.index()
                )));
            }
            Ok((lane.index(), idx))
        }
        None => Ok((UNLANED_ENCRYPTED_TAG, CHANNEL_POOL_SIZE as usize)),
    }
}

/// Map an inbound `lane_tag` byte to its `recv_windows` slot index.
fn slot_from_lane_tag(lane_tag: u8) -> Result<usize> {
    if lane_tag == UNLANED_ENCRYPTED_TAG {
        return Ok(CHANNEL_POOL_SIZE as usize);
    }
    let idx = usize::from(lane_tag);
    if idx < CHANNEL_POOL_SIZE as usize {
        Ok(idx)
    } else {
        Err(Error::InvalidMessage(format!(
            "invalid encrypted frame lane tag {lane_tag}"
        )))
    }
}

/// Encode the lane namespace as `u32` little-endian and the sequence as `u64` big-endian.
///
/// The disjoint fields make this encoding injective in `(lane_tag, seq)`. The lane namespace
/// separates counters sharing one directional key; `seal_frame` reserves each sequence once
/// and refuses counter exhaustion. A new connection uses fresh KEM-derived directional keys.
/// The canonical bytes remain `[lane_tag, 0, 0, 0, seq_be_8B]`.
fn build_aead_nonce(lane_tag: u8, seq: u64) -> [u8; 12] {
    let [l0, l1, l2, l3] = u32::from(lane_tag).to_le_bytes();
    let [s0, s1, s2, s3, s4, s5, s6, s7] = seq.to_be_bytes();
    [l0, l1, l2, l3, s0, s1, s2, s3, s4, s5, s6, s7]
}

/// Construct the `18`-byte AEAD associated data `MAGIC (6B) ‖ WIRE_VERSION (2B) ‖ Encrypted (1B) ‖ lane_tag (1B) ‖ seq (8B)`.
const fn build_aead_aad(
    lane_tag: u8,
    seq_bytes: &[u8; 8],
) -> [u8; FRAME_HEADER_LEN + ENCRYPTED_FRAME_PREFIX_LEN] {
    let [m0, m1, m2, m3, m4, m5] = *FRAME_MAGIC;
    let [v0, v1] = WIRE_VERSION.to_be_bytes();
    let [s0, s1, s2, s3, s4, s5, s6, s7] = *seq_bytes;
    [
        m0,
        m1,
        m2,
        m3,
        m4,
        m5,
        v0,
        v1,
        FrameKind::Encrypted.byte(),
        lane_tag,
        s0,
        s1,
        s2,
        s3,
        s4,
        s5,
        s6,
        s7,
    ]
}

/// Compute the truncated `16`-byte `HMAC-SHA256-128` tag over a forwarded hop's metadata and
/// `tx_signed_hash`.
fn compute_hop_mac_tag(
    key: &[u8; 32],
    network_id: u32,
    hop_did: Did,
    ttl_ms: u64,
    ts_ms: u64,
    tx_signed_hash: &[u8; 32],
) -> [u8; LINK_HOP_MAC_BYTES] {
    let mut msg = Vec::with_capacity(HOP_MAC_TRANSCRIPT_PREFIX.len() + 4 + 20 + 8 + 8 + 32);
    msg.extend_from_slice(HOP_MAC_TRANSCRIPT_PREFIX);
    msg.extend_from_slice(&network_id.to_be_bytes());
    msg.extend_from_slice(hop_did.as_bytes());
    msg.extend_from_slice(&ttl_ms.to_be_bytes());
    msg.extend_from_slice(&ts_ms.to_be_bytes());
    msg.extend_from_slice(tx_signed_hash);
    // By RFC 5869 §2.2, `Hkdf::extract(Some(key), msg)` is `HMAC-SHA256(key, msg)` and wipes its
    // internal SHA-256 block state on drop via `sha2`'s `zeroize` feature.
    let (prk, _) = Hkdf::<Sha256>::extract(Some(key), &msg);
    let prk = Zeroizing::new(prk);
    let mut tag = [0_u8; LINK_HOP_MAC_BYTES];
    if let Some(prefix) = prk.as_slice().get(..LINK_HOP_MAC_BYTES) {
        tag.copy_from_slice(prefix);
    }
    tag
}

/// Derive the step-`1` key-confirmation tag for deterministic test fixtures.
#[cfg(test)]
pub(crate) fn derive_key_confirm_tag_for_test(
    domain: &[u8],
    root_secret: &[u8; 32],
) -> [u8; LINK_KEY_CONFIRM_BYTES] {
    let (_, confirm_tag) = LinkSessionKeys::derive_session_and_confirm(
        domain,
        root_secret,
        LinkHandshakeRole::Responder,
    );
    *confirm_tag
}

impl LinkSessionKeys {
    /// Responder-side KEM encapsulation: encapsulate to `initiator_pk` under `(network_id,
    /// initiator, responder)` and return `(LinkKemAnswer { ciphertext, confirm_tag }, responder_session_keys)`.
    pub(crate) fn responder_encapsulate(
        network_id: u32,
        initiator: Did,
        responder: Did,
        initiator_pk: &Secp256k1MlKem768PublicKey,
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<(LinkKemAnswer, Self)> {
        let domain = build_kem_domain(network_id, initiator, responder);
        let (ciphertext, root_secret) = initiator_pk.encapsulate_with_rng(&domain, rng)?;
        let (keys, confirm_tag) =
            Self::derive_session_and_confirm(&domain, &root_secret, LinkHandshakeRole::Responder);
        Ok((
            LinkKemAnswer {
                ciphertext,
                confirm_tag: *confirm_tag,
            },
            keys,
        ))
    }

    /// Initiator-side KEM decapsulation: decapsulate `responder_answer.ciphertext` with
    /// `initiator_sk` under `(network_id, initiator, responder)`, verify
    /// `responder_answer.confirm_tag` in constant time to catch ML-KEM implicit rejection, and
    /// return matching initiator session keys.
    pub(crate) fn initiator_decapsulate(
        network_id: u32,
        initiator: Did,
        responder: Did,
        initiator_sk: &Secp256k1MlKem768SecretKey,
        responder_answer: &LinkKemAnswer,
    ) -> Result<Self> {
        let domain = build_kem_domain(network_id, initiator, responder);
        let root_secret = initiator_sk.decapsulate(&domain, &responder_answer.ciphertext)?;
        let (keys, expected_confirm_tag) =
            Self::derive_session_and_confirm(&domain, &root_secret, LinkHandshakeRole::Initiator);
        if !bool::from(expected_confirm_tag.ct_eq(&responder_answer.confirm_tag)) {
            return Err(Error::InvalidMessage(
                "link KEM key confirmation failed".to_owned(),
            ));
        }
        Ok(keys)
    }

    /// Deterministically derive directional AEAD and hop-MAC keys from `root_secret`.
    #[cfg(test)]
    pub(crate) fn from_root_secret(
        domain: &[u8],
        root_secret: &[u8; 32],
        role: LinkHandshakeRole,
    ) -> Self {
        Self::derive_session_and_confirm(domain, root_secret, role).0
    }

    /// Deterministically derive directional AEAD keys, hop-MAC keys, and the step-`1`
    /// responder key-confirmation tag from `root_secret`, zeroizing intermediate PRK material.
    fn derive_session_and_confirm(
        domain: &[u8],
        root_secret: &[u8; 32],
        role: LinkHandshakeRole,
    ) -> (Self, Zeroizing<[u8; LINK_KEY_CONFIRM_BYTES]>) {
        let mut salt = Vec::with_capacity(LINK_KDF_SALT.len() + domain.len());
        salt.extend_from_slice(LINK_KDF_SALT);
        salt.extend_from_slice(domain);
        let (prk, hkdf) = Hkdf::<Sha256>::extract(Some(&salt), root_secret);
        let _prk = Zeroizing::new(prk);

        let mut i2r_aead = Zeroizing::new([0_u8; 32]);
        let mut r2i_aead = Zeroizing::new([0_u8; 32]);
        let mut i2r_mac = Zeroizing::new([0_u8; 32]);
        let mut r2i_mac = Zeroizing::new([0_u8; 32]);
        let mut confirm_tag = Zeroizing::new([0_u8; LINK_KEY_CONFIRM_BYTES]);
        let _ = hkdf.expand(INFO_AEAD_I2R, &mut *i2r_aead);
        let _ = hkdf.expand(INFO_AEAD_R2I, &mut *r2i_aead);
        let _ = hkdf.expand(INFO_HOP_MAC_I2R, &mut *i2r_mac);
        let _ = hkdf.expand(INFO_HOP_MAC_R2I, &mut *r2i_mac);
        let _ = hkdf.expand(INFO_KEY_CONFIRM_R2I, &mut *confirm_tag);

        let (aead_send_key, aead_recv_key, hop_mac_send_key, hop_mac_recv_key) = match role {
            LinkHandshakeRole::Initiator => (i2r_aead, r2i_aead, i2r_mac, r2i_mac),
            LinkHandshakeRole::Responder => (r2i_aead, i2r_aead, r2i_mac, i2r_mac),
        };

        (
            Self {
                aead_send_key,
                aead_recv_key,
                hop_mac_send_key,
                hop_mac_recv_key,
                send_sequences: std::array::from_fn(|_| AtomicU64::new(0)),
                recv_windows: std::array::from_fn(|_| Mutex::new(LaneReplayWindow::default())),
            },
            confirm_tag,
        )
    }

    /// Seal a canonical protocol frame (`Payload`, `CompressedPayload`, `LinkControl`, or
    /// `Fragment`) into a [`FrameKind::Encrypted`] wire datagram on `carrier`.
    pub(crate) fn seal_frame(
        &self,
        plain_frame: &[u8],
        carrier: Option<ChannelLane>,
    ) -> Result<Bytes> {
        let (inner_kind, inner_body) = split_protocol_frame(plain_frame).map_err(Error::from)?;
        if inner_kind == FrameKind::Encrypted {
            return Err(Error::InvalidMessage(
                "refusing nested FrameKind::Encrypted sealing".to_owned(),
            ));
        }
        let (lane_tag, slot) = lane_tag_and_slot(carrier)?;
        let seq_counter = self
            .send_sequences
            .get(slot)
            .ok_or_else(|| Error::InvalidMessage("invalid link nonce slot".to_owned()))?;
        let seq = seq_counter
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                cur.checked_add(1)
            })
            .map_err(|_| Error::InvalidMessage("link AEAD sequence exhausted".to_owned()))?;
        let seq_bytes = seq.to_be_bytes();
        let nonce = build_aead_nonce(lane_tag, seq);
        let aad = build_aead_aad(lane_tag, &seq_bytes);

        let mut plaintext = Zeroizing::new(Vec::with_capacity(1 + inner_body.len()));
        plaintext.push(inner_kind.byte());
        plaintext.extend_from_slice(inner_body);

        let cipher = ChaCha20Poly1305::new(Key::from_slice(self.aead_send_key.as_slice()));
        let sealed = cipher
            .encrypt(Nonce::from_slice(&nonce), Payload {
                msg: plaintext.as_slice(),
                aad: &aad,
            })
            .map_err(|_| Error::InvalidMessage("link AEAD encryption failed".to_owned()))?;

        let mut body = Vec::with_capacity(ENCRYPTED_FRAME_PREFIX_LEN + sealed.len());
        body.push(lane_tag);
        body.extend_from_slice(&seq_bytes);
        body.extend_from_slice(&sealed);

        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
        if let Some(poly_tag) = sealed
            .get(sealed.len().saturating_sub(POLY1305_TAG_LEN)..)
            .and_then(|s| <[u8; POLY1305_TAG_LEN]>::try_from(s).ok())
        {
            crate::simulation::record_link_aead_key(poly_tag, *self.aead_send_key);
        }

        encode_frame_bytes(FrameKind::Encrypted, &body).ok_or(Error::MessageSizeOverflow)
    }

    /// Authenticate, anti-replay-check, and decrypt an inbound [`FrameKind::Encrypted`] wire
    /// datagram arriving on `carrier`, reconstructing the inner canonical protocol frame.
    pub(crate) fn open_frame(&self, wire: &[u8], carrier: Option<ChannelLane>) -> Result<Bytes> {
        let (outer_kind, body) = split_protocol_frame(wire).map_err(Error::from)?;
        if outer_kind != FrameKind::Encrypted {
            return Err(Error::InvalidMessage(
                "unencrypted frame rejected on keyed link".to_owned(),
            ));
        }
        let (prefix, ciphertext) = body
            .split_at_checked(ENCRYPTED_FRAME_PREFIX_LEN)
            .ok_or_else(|| Error::InvalidMessage("truncated encrypted link frame".to_owned()))?;
        if ciphertext.len() < 1 + POLY1305_TAG_LEN {
            return Err(Error::InvalidMessage(
                "encrypted link frame shorter than AEAD tag".to_owned(),
            ));
        }
        let lane_tag = prefix.first().copied().unwrap_or(UNLANED_ENCRYPTED_TAG);
        if let Some(expected_lane) = carrier {
            if lane_tag != expected_lane.index() {
                return Err(Error::InvalidMessage(format!(
                    "encrypted frame lane tag {lane_tag} mismatches carrier lane {}",
                    expected_lane.index()
                )));
            }
        }
        let slot = slot_from_lane_tag(lane_tag)?;
        let seq_bytes: [u8; 8] = prefix
            .get(1..9)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| {
                Error::InvalidMessage("malformed encrypted frame sequence".to_owned())
            })?;
        let seq = u64::from_be_bytes(seq_bytes);

        {
            let window = self
                .recv_windows
                .get(slot)
                .ok_or_else(|| Error::InvalidMessage("invalid link replay slot".to_owned()))?
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !window.accepts(seq) {
                return Err(Error::InvalidMessage(
                    "replayed or stale encrypted link frame".to_owned(),
                ));
            }
        }

        let plaintext =
            decrypt_encrypted_body(&self.aead_recv_key, lane_tag, &seq_bytes, ciphertext)?;
        let (inner_tag, inner_body) = plaintext
            .split_first()
            .ok_or_else(|| Error::InvalidMessage("empty decrypted link frame".to_owned()))?;
        let inner_kind = FrameKind::from_byte(*inner_tag)
            .filter(|k| *k != FrameKind::Encrypted)
            .ok_or_else(|| Error::InvalidMessage("invalid inner link FrameKind".to_owned()))?;

        {
            let mut window = self
                .recv_windows
                .get(slot)
                .ok_or_else(|| Error::InvalidMessage("invalid link replay slot".to_owned()))?
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !window.commit(seq) {
                return Err(Error::InvalidMessage(
                    "replayed encrypted link frame".to_owned(),
                ));
            }
        }

        encode_frame_bytes(inner_kind, inner_body).ok_or(Error::MessageSizeOverflow)
    }

    /// Compute the `16`-byte `HMAC-SHA256-128` forwarding-hop MAC tag for an outbound relayed
    /// payload emitted by `local_hop_did`.
    pub(crate) fn sign_hop_mac(
        &self,
        network_id: u32,
        local_hop_did: Did,
        ttl_ms: u64,
        ts_ms: u64,
        tx_signed_hash: &[u8; 32],
    ) -> [u8; LINK_HOP_MAC_BYTES] {
        compute_hop_mac_tag(
            &self.hop_mac_send_key,
            network_id,
            local_hop_did,
            ttl_ms,
            ts_ms,
            tx_signed_hash,
        )
    }

    /// Constant-time verification of an inbound `16`-byte `HMAC-SHA256-128` forwarding-hop MAC tag
    /// received from `peer_hop_did`.
    pub(crate) fn verify_hop_mac(
        &self,
        network_id: u32,
        peer_hop_did: Did,
        ttl_ms: u64,
        ts_ms: u64,
        tx_signed_hash: &[u8; 32],
        candidate_tag: &[u8; LINK_HOP_MAC_BYTES],
    ) -> bool {
        let expected = compute_hop_mac_tag(
            &self.hop_mac_recv_key,
            network_id,
            peer_hop_did,
            ttl_ms,
            ts_ms,
            tx_signed_hash,
        );
        bool::from(expected.ct_eq(candidate_tag))
    }
}

/// Pure `ChaCha20-Poly1305` decryption core shared by `open_frame` and deterministic `simulation`
/// queue inspection.
fn decrypt_encrypted_body(
    key: &[u8; 32],
    lane_tag: u8,
    seq_bytes: &[u8; 8],
    ciphertext: &[u8],
) -> Result<Zeroizing<Vec<u8>>> {
    let seq = u64::from_be_bytes(*seq_bytes);
    let nonce = build_aead_nonce(lane_tag, seq);
    let aad = build_aead_aad(lane_tag, seq_bytes);
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    cipher
        .decrypt(Nonce::from_slice(&nonce), Payload {
            msg: ciphertext,
            aad: &aad,
        })
        .map(Zeroizing::new)
        .map_err(|_| Error::InvalidMessage("link AEAD authentication failed".to_owned()))
}

/// Statelessly open an encrypted wire frame using a recorded `aead_key` during deterministic
/// `simulation` queue inspection (`simulation::delivery::inspect_message`), without advancing the
/// receiver's anti-replay window.
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(crate) fn open_encrypted_frame_stateless_for_simulation(
    wire: &[u8],
    key: &[u8; 32],
) -> Result<Bytes> {
    let (outer_kind, body) = split_protocol_frame(wire).map_err(Error::from)?;
    if outer_kind != FrameKind::Encrypted {
        return Ok(Bytes::copy_from_slice(wire));
    }
    let (prefix, ciphertext) = body
        .split_at_checked(ENCRYPTED_FRAME_PREFIX_LEN)
        .ok_or_else(|| Error::InvalidMessage("truncated encrypted link frame".to_owned()))?;
    let lane_tag = prefix.first().copied().unwrap_or(UNLANED_ENCRYPTED_TAG);
    let _ = slot_from_lane_tag(lane_tag)?;
    let seq_bytes: [u8; 8] = prefix
        .get(1..9)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::InvalidMessage("malformed encrypted frame sequence".to_owned()))?;
    let plaintext = decrypt_encrypted_body(key, lane_tag, &seq_bytes, ciphertext)?;
    let (inner_tag, inner_body) = plaintext
        .split_first()
        .ok_or_else(|| Error::InvalidMessage("empty decrypted link frame".to_owned()))?;
    let inner_kind = FrameKind::from_byte(*inner_tag)
        .filter(|k| *k != FrameKind::Encrypted)
        .ok_or_else(|| Error::InvalidMessage("invalid inner link FrameKind".to_owned()))?;
    encode_frame_bytes(inner_kind, inner_body).ok_or(Error::MessageSizeOverflow)
}

/// Extract the trailing `16`-byte `Poly1305` authentication tag from an encrypted wire frame for
/// `simulation` key lookup.
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(crate) fn encrypted_frame_poly_tag_for_simulation(
    wire: &[u8],
) -> Option<[u8; POLY1305_TAG_LEN]> {
    let (outer_kind, body) = split_protocol_frame(wire).ok()?;
    if outer_kind != FrameKind::Encrypted
        || body.len() < ENCRYPTED_FRAME_PREFIX_LEN + 1 + POLY1305_TAG_LEN
    {
        return None;
    }
    let tail = body.get(body.len() - POLY1305_TAG_LEN..)?;
    <[u8; POLY1305_TAG_LEN]>::try_from(tail).ok()
}

#[cfg(test)]
mod nonce_tests;

#[cfg(test)]
mod tests {
    use rand::SeedableRng;
    use rand_hc::Hc128Rng;

    use super::*;

    #[test]
    fn link_kem_round_trip_seals_opens_rejects_replay_and_verifies_hop_mac() {
        let mut rng = Hc128Rng::seed_from_u64(1402);
        let init_did = Did::from(ethereum_types::H160::from([0x11; 20]));
        let resp_did = Did::from(ethereum_types::H160::from([0x22; 20]));
        let network_id = 1_u32;

        let init_kem_sk = Secp256k1MlKem768SecretKey::random_with_rng(&mut rng).expect("init sk");
        let init_kem_pk = init_kem_sk.public_key().expect("init pk");

        let (ct, resp_keys) = LinkSessionKeys::responder_encapsulate(
            network_id,
            init_did,
            resp_did,
            &init_kem_pk,
            &mut rng,
        )
        .expect("responder encapsulate");
        let init_keys = LinkSessionKeys::initiator_decapsulate(
            network_id,
            init_did,
            resp_did,
            &init_kem_sk,
            &ct,
        )
        .expect("initiator decapsulate");

        // Frame AEAD round-trip + exact `LINK_AEAD_OVERHEAD` witness.
        let lane0 = Some(ChannelLane::new(0));
        let lane1 = Some(ChannelLane::new(1));
        let plain = encode_frame_bytes(FrameKind::Payload, b"hello post-quantum link")
            .expect("plain frame");
        let sealed = init_keys.seal_frame(&plain, lane0).expect("seal");
        assert_eq!(sealed.len(), plain.len() + LINK_AEAD_OVERHEAD);

        // Cross-lane splicing (`lane1` instead of `lane0`) must fail.
        assert!(resp_keys.open_frame(&sealed, lane1).is_err());

        // Reflection (`init_keys` opening its own outbound frame) must fail.
        assert!(init_keys.open_frame(&sealed, lane0).is_err());

        // Authentic open succeeds, and exact replay on the same lane fails.
        let opened = resp_keys.open_frame(&sealed, lane0).expect("open");
        assert_eq!(opened, plain);
        assert!(resp_keys.open_frame(&sealed, lane0).is_err());

        // Cross-lane skew: 300 frames on `lane1` never evict `lane0`'s unread frame!
        let lane0_delayed = init_keys.seal_frame(&plain, lane0).expect("seal delayed");
        for _ in 0..300 {
            let f = init_keys.seal_frame(&plain, lane1).expect("seal lane1");
            assert_eq!(resp_keys.open_frame(&f, lane1).expect("open lane1"), plain);
        }
        assert_eq!(
            resp_keys
                .open_frame(&lane0_delayed, lane0)
                .expect("lane0 unaffected by lane1"),
            plain
        );

        // Hop MAC round-trip + directionality + tamper rejection.
        let tx_hash = [0xab; 32];
        let tag =
            resp_keys.sign_hop_mac(network_id, resp_did, 600_000, 1_700_000_000_000, &tx_hash);
        assert!(init_keys.verify_hop_mac(
            network_id,
            resp_did,
            600_000,
            1_700_000_000_000,
            &tx_hash,
            &tag
        ));
        assert!(!resp_keys.verify_hop_mac(
            network_id,
            resp_did,
            600_000,
            1_700_000_000_000,
            &tx_hash,
            &tag
        ));
        assert!(!init_keys.verify_hop_mac(
            network_id,
            init_did,
            600_000,
            1_700_000_000_000,
            &tx_hash,
            &tag
        ));
    }

    #[test]
    fn initiator_decapsulate_rejects_wrong_public_key_and_tampered_confirm_tag() {
        let mut rng = Hc128Rng::seed_from_u64(141_116);
        let init_did = Did::from(ethereum_types::H160::from([0x11; 20]));
        let resp_did = Did::from(ethereum_types::H160::from([0x22; 20]));
        let network_id = 1_u32;

        let init_kem_sk = Secp256k1MlKem768SecretKey::random_with_rng(&mut rng).expect("init sk");
        let init_kem_pk = init_kem_sk.public_key().expect("init pk");
        let other_kem_sk = Secp256k1MlKem768SecretKey::random_with_rng(&mut rng).expect("other sk");
        let other_kem_pk = other_kem_sk.public_key().expect("other pk");

        // Encapsulate to a different public key: ML-KEM implicit rejection yields a distinct root
        // secret and explicit key confirmation must fail closed.
        let (wrong_pk_answer, _) = LinkSessionKeys::responder_encapsulate(
            network_id,
            init_did,
            resp_did,
            &other_kem_pk,
            &mut rng,
        )
        .expect("responder encapsulate to other pk");
        let err = LinkSessionKeys::initiator_decapsulate(
            network_id,
            init_did,
            resp_did,
            &init_kem_sk,
            &wrong_pk_answer,
        )
        .expect_err("wrong public key must fail key confirmation");
        assert!(
            matches!(err, Error::InvalidMessage(ref msg) if msg.contains("key confirmation")),
            "unexpected error: {err:?}"
        );

        // Tampering with confirm_tag on an otherwise valid ciphertext must also fail.
        let (mut tampered_answer, _) = LinkSessionKeys::responder_encapsulate(
            network_id,
            init_did,
            resp_did,
            &init_kem_pk,
            &mut rng,
        )
        .expect("responder encapsulate to init pk");
        tampered_answer.confirm_tag[0] ^= 0x01;
        let err = LinkSessionKeys::initiator_decapsulate(
            network_id,
            init_did,
            resp_did,
            &init_kem_sk,
            &tampered_answer,
        )
        .expect_err("tampered confirm_tag must fail key confirmation");
        assert!(
            matches!(err, Error::InvalidMessage(ref msg) if msg.contains("key confirmation")),
            "unexpected error: {err:?}"
        );
    }
}
