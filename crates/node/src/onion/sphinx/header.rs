//! The fixed-length hybrid post-quantum KEM-Sphinx header `χ = (B, γ)` (#834 L5', D6''; #1404).
//!
//! Basis: `(Secp256k1MlKem768, SlotBlock = ct_i ‖ enc(λ_i), OnionHeader = B ‖ γ, OnionCompactHeader)`
//! Span: Covers position-blinded `1..=14`-hop forward loops and `2`-hop `Credit` SURBs with
//! IND-CCA2 post-quantum confidentiality against harvest-now-decrypt-later adversaries.
//! Minimality: Every hop receives an independent `1,121`-byte `Secp256k1MlKem768` capsule,
//! eliminating classical group scalar blinding while preserving exact constant-width slot shifting
//! (`L = K + M = 1,121 + 205 = 1,326` bytes per slot, `|B| = 14 * 1,326 = 18,564` bytes,
//! `|χ| = 18,580` bytes).
//!
//! At position `i`:
//!
//! ```text
//! ct_i = B_i[0 .. K],   enc_λ_i = B_i[K .. L]                    (K = 1121, M = 205, L = 1326)
//! ss_i = Decaps(sk_i, ONION_KEM_DOMAIN, ct_i)
//! (ρ-key, μ-key) = HKDF-SHA256(salt = D, ikm = ct_i ‖ ss_i; "prg", "mac")
//! γ_i ?= HMAC-SHA256_{μ-key}(b ‖ B_i)[0 .. 16]                   (verified in constant time first)
//! ρ_i = (ρ_layer: 205 B) ‖ (ρ_slots: 14 * 1326 B) = ChaCha20_{ρ-key}(0^{M + Ĥ·L})
//! (λ_i, γ_{i+1}) = decode(enc_λ_i xor ρ_layer)
//! B_{i+1} = (B_i[L .. Ĥ·L] ‖ 0^L) xor ρ_slots
//! ```
//!
//! All `18.5 KiB` routing and stream buffers are heap-boxed (`Box<Routing>` / `Zeroizing<Box<Routing>>`)
//! so `wasm32`'s `1 MiB` linear stack never holds wide header arrays.

use std::borrow::Borrow;

use arrayref::array_ref;
use arrayref::array_refs;
use chacha20::cipher::KeyIvInit;
use chacha20::cipher::StreamCipher;
use chacha20::ChaCha20;
use hmac::digest::Key;
use hmac::Hmac;
use hmac::KeyInit;
use hmac::Mac;
use rand::CryptoRng;
use rand::RngCore;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768Ciphertext;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use rings_core::crypto::hybrid::kem::HYBRID_KEM_CIPHERTEXT_BYTES;
use rings_core::crypto::hybrid::kem::HYBRID_KEM_SHARED_SECRET_BYTES;
use sha2::Sha256;
use subtle::Choice;
use subtle::ConstantTimeEq;
use zeroize::Zeroize;
use zeroize::Zeroizing;

use super::class::OnionLoopClass;
use super::hkdf_expand;
use super::hkdf_extract;
use super::layer::OnionLayer;
use super::layer::OnionLayerError;
use super::layer::ONION_LAYER_BYTES;
use super::xor_in_place;
use crate::onion::loop_shape::MAX_ONION_LOOP_HOPS;
use crate::onion::loop_shape::ONION_SEGMENT_RELAYS;

/// Domain-separation label passed to `Secp256k1MlKem768` encapsulation and decapsulation (#1404).
pub(crate) const ONION_KEM_DOMAIN: &[u8] = b"rings-node:onion-kem-sphinx-v1";

/// `K = |ct_i| = 1,121` bytes (`33 B` SEC1 `secp256k1` + `1,088 B` `ML-KEM-768`).
pub(crate) const ONION_KEM_CIPHERTEXT_BYTES: usize = HYBRID_KEM_CIPHERTEXT_BYTES;

/// `L = K + M = 1,121 + 205 = 1,326` bytes: one per-hop KEM + uniform-layer routing slot.
pub(crate) const ONION_SLOT_BYTES: usize = ONION_KEM_CIPHERTEXT_BYTES + ONION_LAYER_BYTES;

/// `|γ|`, the truncated header MAC.
pub(crate) const ONION_HEADER_MAC_BYTES: usize = 16;

/// `|B| = Ĥ·L = 14 * 1,326 = 18,564` bytes: `Ĥ` fixed-width slots regardless of loop length `H` (L5').
pub(crate) const ONION_HEADER_ROUTING_BYTES: usize = MAX_ONION_LOOP_HOPS * ONION_SLOT_BYTES;

/// `|χ| = |B| + |γ| = 18,580` bytes.
pub(crate) const ONION_HEADER_BYTES: usize = ONION_HEADER_ROUTING_BYTES + ONION_HEADER_MAC_BYTES;

/// Seed width expanding the `12` trailing pseudorandom slots of a `2`-hop `Credit` SURB (#1404).
pub(crate) const ONION_COMPACT_HEADER_SEED_BYTES: usize = 32;

/// Number of trailing slots expanded from `pad_seed` in a `2`-hop `Credit` SURB (`14 - 2 = 12`).
const COMPACT_TAIL_SLOTS: usize = MAX_ONION_LOOP_HOPS - ONION_SEGMENT_RELAYS;

/// Wire byte width of [`OnionCompactHeader`]: `2 * 1,326 + 32 + 16 = 2,700` bytes.
pub(crate) const ONION_COMPACT_HEADER_BYTES: usize = ONION_SEGMENT_RELAYS * ONION_SLOT_BYTES
    + ONION_COMPACT_HEADER_SEED_BYTES
    + ONION_HEADER_MAC_BYTES;

/// Public domain-separation salt `D` of the per-hop KEM-Sphinx key schedule.
///
/// Freshness comes from each position's independently encapsulated `ct_i || ss_i`, not this
/// label. HKDF permits a fixed, reusable salt; this is not a password-hashing salt or secret
/// key (RFC 5869 §3.1). Changing it changes the protocol's derived keys.
pub(crate) const HEADER_KDF_SALT: &[u8] = b"rings-node:onion-kem-sphinx-header";

/// HKDF info label of the stream-cipher key.
pub(crate) const STREAM_INFO: &[u8] = b"prg";

/// HKDF info label of the MAC key.
pub(crate) const MAC_INFO: &[u8] = b"mac";

/// Width of the stream-cipher key.
const STREAM_KEY_BYTES: usize = 32;

/// Width of the MAC key: one SHA-256 block, so HMAC uses it without hashing.
const MAC_KEY_BYTES: usize = 64;

/// One `L`-byte slot `ct_i ‖ enc(λ_i)` inside `B` or `ρ_slots`.
pub(crate) type SlotBlock = [u8; ONION_SLOT_BYTES];

/// `B`, `Ĥ` routing slots of `L = 1,326` bytes (`18,564` bytes total, heap-allocated).
type Routing = [SlotBlock; MAX_ONION_LOOP_HOPS];

/// Allocate a zero-initialized [`Routing`] directly on the heap without touching the `wasm32` stack.
fn zeroed_boxed_routing() -> Box<Routing> {
    match vec![[0_u8; ONION_SLOT_BYTES]; MAX_ONION_LOOP_HOPS]
        .into_boxed_slice()
        .try_into()
    {
        Ok(boxed) => boxed,
        Err(_) => Box::new([[0_u8; ONION_SLOT_BYTES]; MAX_ONION_LOOP_HOPS]),
    }
}

/// Heap-boxed [`Routing`] buffer that zeroizes all `18,564` bytes on drop.
struct ZeroizingRouting(Box<Routing>);

impl ZeroizingRouting {
    /// Allocate a zero-initialized heap routing buffer.
    fn zeroed() -> Self {
        Self(zeroed_boxed_routing())
    }
}

impl core::ops::Deref for ZeroizingRouting {
    type Target = Routing;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl core::ops::DerefMut for ZeroizingRouting {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for ZeroizingRouting {
    fn drop(&mut self) {
        self.0.as_flattened_mut().zeroize();
    }
}

/// Expand `pad_seed` via `ChaCha20` into `dest`.
///
/// This is a deterministic padding PRG, not encryption of a message. Each compact header draws
/// a fresh 32-byte seed and carries that seed so its decoder can reproduce these exact bytes.
/// A fixed zero IV is intentional: repeated expansion of one seed must yield the same padding.
fn expand_compact_tail(pad_seed: &[u8; ONION_COMPACT_HEADER_SEED_BYTES], dest: &mut [u8]) {
    dest.fill(0);
    ChaCha20::new(pad_seed.into(), &[0_u8; 12].into()).apply_keystream(dest);
}

/// Write slot `0` (`ct_bytes (1,121 B) ‖ (plain_layer xor layer_mask) (205 B)`) in place.
fn write_slot_zero(
    slot: &mut SlotBlock,
    ct_bytes: &[u8; ONION_KEM_CIPHERTEXT_BYTES],
    plain_layer: &[u8; ONION_LAYER_BYTES],
    layer_mask: &[u8; ONION_LAYER_BYTES],
) {
    if let Some((ct_dst, layer_dst)) = slot.split_first_chunk_mut::<ONION_KEM_CIPHERTEXT_BYTES>() {
        *ct_dst = *ct_bytes;
        layer_dst
            .iter_mut()
            .zip(plain_layer.iter().zip(layer_mask.iter()))
            .for_each(|(dst, (plain, mask))| *dst = plain ^ mask);
    }
}

/// `γ`, a truncated HMAC-SHA256; compared only in constant time.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OnionHeaderMac([u8; ONION_HEADER_MAC_BYTES]);

/// The client's loop tag `t_⋄ = γ_{H+1}` (#834 D6', H2), uniform, drawn by [`OnionHeader::build`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct OnionLoopTag([u8; ONION_HEADER_MAC_BYTES]);

impl OnionLoopTag {
    /// Wrap the `γ` bytes of a cell arriving at the client.
    pub(crate) const fn new(bytes: [u8; ONION_HEADER_MAC_BYTES]) -> Self {
        Self(bytes)
    }

    /// The `γ` bytes of the tag.
    #[cfg(all(test, rings_native))]
    pub(crate) const fn as_bytes(&self) -> &[u8; ONION_HEADER_MAC_BYTES] {
        &self.0
    }
}

/// The hybrid KEM-Sphinx header `χ = (B, γ)`, exactly `|χ| = 18,580` bytes on the wire.
#[derive(Clone, Debug)]
pub(crate) struct OnionHeader {
    /// Heap-boxed `Ĥ` routing slots `B`.
    routing: Box<Routing>,
    /// `γ = MAC(b ‖ B)`.
    mac: OnionHeaderMac,
}

/// Compressed-tail `2`-hop KEM-Sphinx header carried inside `OnionFrame::Credit` (#1404).
///
/// Stores the two active return-path slots `B_1[0..2]` (`2,652` B), the `32`-byte `ChaCha20`
/// `pad_seed` generating `B_1[2..14]`, and `γ_1` (`16` B), expanding deterministically to the
/// exact `18,580`-byte [`OnionHeader`] when spent at the exit.
#[derive(Clone, Debug)]
pub(crate) struct OnionCompactHeader {
    /// First two slots `B_1[0..2]` for `r_{1,1}` and `g`.
    head_slots: [SlotBlock; ONION_SEGMENT_RELAYS],
    /// One-time `ChaCha20` seed generating `B_1[2..14]` (`12 * 1,326` bytes).
    pad_seed: Zeroizing<[u8; ONION_COMPACT_HEADER_SEED_BYTES]>,
    /// `γ_1 = MAC_1(b ‖ B_1)`.
    mac: OnionHeaderMac,
}

/// One position of a loop as the client builds it: the hop's hybrid KEM public key and its layer.
pub(crate) struct OnionHeaderHop {
    /// `pk_i`, the hybrid `Secp256k1MlKem768PublicKey` of the hop at this position.
    pub(crate) public_key: Secp256k1MlKem768PublicKey,
    /// `λ_i` without `γ_{i+1}`, which the builder computes.
    pub(crate) layer: OnionLayer,
}

/// The positions `1 ... H` of a loop, `1 <= H <= Ĥ`: the outer positions and the last one.
pub(crate) struct OnionHeaderRoute {
    /// Positions `1 ... H - 1`, in visiting order.
    outer: Vec<OnionHeaderHop>,
    /// Position `H`, the guard facing the client.
    last: OnionHeaderHop,
}

/// The result of peeling one header value in tests: this hop's layer and the header it forwards.
#[cfg(test)]
pub(crate) struct OnionPeeledHeader {
    /// `λ_i`.
    pub(crate) layer: OnionLayer,
    /// `χ_{i+1}`.
    pub(crate) next: OnionHeader,
}

/// Why a loop's positions are not a valid header route.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum OnionHeaderRouteError {
    /// The loop has no position or more than `Ĥ`.
    #[error("loop of {0} positions is outside 1..={MAX_ONION_LOOP_HOPS}")]
    HopCount(usize),
}

/// Hybrid KEM encapsulation failed when constructing a header.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("onion header KEM encapsulation failed")]
pub(crate) struct OnionKemError;

/// Why a hop did not peel a header.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum OnionPeelError {
    /// `ct_i`'s `secp256k1` curve point is invalid or `γ_i` does not verify: one outcome, charged alike.
    #[error("onion header is invalid")]
    Invalid,
    /// The peeled layer is not a canonical layer encoding.
    #[error(transparent)]
    Layer(#[from] OnionLayerError),
}

/// Per-hop symmetric stream and MAC secrets derived from `(ct_i, ss_i)`, zeroized on drop.
struct OnionHopSecrets {
    /// `205`-byte mask `ρ_layer` for `enc(λ_i)`.
    layer_mask: Zeroizing<[u8; ONION_LAYER_BYTES]>,
    /// Heap-boxed `18,564`-byte mask `ρ_slots` for `(B_i[L..Ĥ·L] ‖ 0^L)`.
    slot_masks: ZeroizingRouting,
    /// `64`-byte HMAC-SHA256 key `μ_i` for `γ_i`.
    mac_key: Zeroizing<[u8; MAC_KEY_BYTES]>,
}

/// Compute `γ = HMAC-SHA256_{mac_key}(b ‖ routing_bytes)[0..16]`.
fn compute_header_mac(
    mac_key: &[u8; MAC_KEY_BYTES],
    class: OnionLoopClass,
    routing_bytes: &[u8],
) -> OnionHeaderMac {
    let mut key = Zeroizing::new(Key::<Hmac<Sha256>>::default());
    key.iter_mut()
        .zip(mac_key.iter())
        .for_each(|(slot, byte)| *slot = *byte);
    let mut mac = <Hmac<Sha256> as KeyInit>::new(&key);
    mac.update(&class.mac_label());
    mac.update(routing_bytes);
    let mut truncated = [0_u8; ONION_HEADER_MAC_BYTES];
    truncated
        .iter_mut()
        .zip(mac.finalize().into_bytes())
        .for_each(|(slot, byte)| *slot = byte);
    OnionHeaderMac(truncated)
}

/// Expand `(layer_mask, slot_masks)` on the heap from `stream_key`.
///
/// Each header position derives a fresh key from its own KEM capsule/shared secret, even when
/// several positions use the same relay public key. Zero is the single IV for that key's PRG
/// stream (RFC 8439 §2.3 requires nonce uniqueness per key). Both masks consume one continuous
/// stream here; peeling regenerates that same stream, never a second plaintext under the key.
fn expand_stream_masks(
    stream_key: &[u8; STREAM_KEY_BYTES],
) -> (Zeroizing<[u8; ONION_LAYER_BYTES]>, ZeroizingRouting) {
    let mut cipher = ChaCha20::new(stream_key.into(), &[0_u8; 12].into());
    let mut layer_mask = Zeroizing::new([0_u8; ONION_LAYER_BYTES]);
    let mut slot_masks = ZeroizingRouting::zeroed();
    cipher.apply_keystream(layer_mask.as_mut_slice());
    cipher.apply_keystream(slot_masks.as_flattened_mut());
    (layer_mask, slot_masks)
}

impl OnionHeaderMac {
    /// Wrap MAC bytes.
    pub(crate) const fn new(bytes: [u8; ONION_HEADER_MAC_BYTES]) -> Self {
        Self(bytes)
    }

    /// Return the MAC bytes.
    pub(crate) const fn to_bytes(self) -> [u8; ONION_HEADER_MAC_BYTES] {
        self.0
    }
}

impl ConstantTimeEq for OnionHeaderMac {
    fn ct_eq(&self, other: &Self) -> Choice {
        self.0.ct_eq(&other.0)
    }
}

impl OnionHeaderRoute {
    /// Accept the positions `hops = (pk_i, λ_i)_{i=1...H}` of a loop (`1 <= H <= Ĥ`).
    pub(crate) fn new(mut hops: Vec<OnionHeaderHop>) -> Result<Self, OnionHeaderRouteError> {
        let count = hops.len();
        hops.pop()
            .filter(|_| count <= MAX_ONION_LOOP_HOPS)
            .map(|last| Self { outer: hops, last })
            .ok_or(OnionHeaderRouteError::HopCount(count))
    }
}

impl OnionHopSecrets {
    /// Derive `(layer_mask, slot_masks, mac_key)` from `ct_i` bytes and `ss_i`.
    fn derive(
        ct_bytes: &[u8; ONION_KEM_CIPHERTEXT_BYTES],
        shared: &[u8; HYBRID_KEM_SHARED_SECRET_BYTES],
    ) -> Self {
        let kdf = hkdf_extract(HEADER_KDF_SALT, &[ct_bytes.as_slice(), shared.as_slice()]);
        let stream_key: Zeroizing<[u8; STREAM_KEY_BYTES]> = hkdf_expand(&kdf, &[STREAM_INFO]);
        let (layer_mask, slot_masks) = expand_stream_masks(&stream_key);
        Self {
            layer_mask,
            slot_masks,
            mac_key: hkdf_expand(&kdf, &[MAC_INFO]),
        }
    }

    /// Encapsulate to `pk` and derive `(ct_bytes, secrets)` for one client-built position.
    fn encapsulate_position(
        pk: &Secp256k1MlKem768PublicKey,
        rng: &mut (impl CryptoRng + RngCore),
    ) -> Result<([u8; ONION_KEM_CIPHERTEXT_BYTES], Self), OnionKemError> {
        let (ct, ss) = pk
            .encapsulate_with_rng(ONION_KEM_DOMAIN, rng)
            .map_err(|_| OnionKemError)?;
        let ct_vec = ct.to_bytes();
        let ct_bytes: [u8; ONION_KEM_CIPHERTEXT_BYTES] =
            ct_vec.as_slice().try_into().map_err(|_| OnionKemError)?;
        let secrets = Self::derive(&ct_bytes, &ss);
        Ok((ct_bytes, secrets))
    }

    /// `γ = HMAC-SHA256_{μ}(b ‖ B)[0..16]`.
    fn mac(&self, class: OnionLoopClass, routing_bytes: &[u8]) -> OnionHeaderMac {
        compute_header_mac(&self.mac_key, class, routing_bytes)
    }
}

impl OnionHeader {
    /// Decode `B ‖ γ` from an exact `|χ|`-byte reference onto the heap.
    pub(super) fn of(bytes: &[u8; ONION_HEADER_BYTES]) -> Self {
        let (routing_raw, mac_raw) =
            array_refs![bytes, ONION_HEADER_ROUTING_BYTES, ONION_HEADER_MAC_BYTES];
        let mut routing = zeroed_boxed_routing();
        routing.iter_mut().enumerate().for_each(|(slot_idx, dst)| {
            *dst = *array_ref![routing_raw, slot_idx * ONION_SLOT_BYTES, ONION_SLOT_BYTES];
        });
        Self {
            routing,
            mac: OnionHeaderMac(*mac_raw),
        }
    }

    /// Append `B ‖ γ`, exactly `|χ| = 18,580` bytes, to `bytes`.
    pub(super) fn encode_into(&self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(self.routing.as_flattened());
        bytes.extend_from_slice(self.mac.0.as_slice());
    }

    /// Return `B ‖ γ` as a freshly allocated `Vec<u8>`.
    #[cfg(test)]
    pub(super) fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(ONION_HEADER_BYTES);
        self.encode_into(&mut bytes);
        bytes
    }

    /// `t_⋄ = γ_{H+1}`: the loop tag read by the client from the header the guard forwards.
    #[cfg(test)]
    pub(super) const fn loop_tag(&self) -> OnionLoopTag {
        OnionLoopTag(self.mac.0)
    }

    /// Build `χ_1` for a loop of class `b` over `route`, returning `(header, t_⋄)`.
    pub(super) fn build(
        route: &OnionHeaderRoute,
        class: OnionLoopClass,
        rng: &mut (impl CryptoRng + RngCore),
    ) -> Result<(Self, OnionLoopTag), OnionKemError> {
        let mut tag = OnionLoopTag([0_u8; ONION_HEADER_MAC_BYTES]);
        rng.fill_bytes(&mut tag.0);
        let outer = route
            .outer
            .iter()
            .map(|hop| OnionHopSecrets::encapsulate_position(&hop.public_key, rng))
            .collect::<Result<Vec<_>, _>>()?;
        let (last_ct, last_secrets) =
            OnionHopSecrets::encapsulate_position(&route.last.public_key, rng)?;

        let filler = outer.iter().fold(
            Vec::<SlotBlock>::with_capacity(outer.len()),
            |mut filler, (_, secrets)| {
                filler.push([0_u8; ONION_SLOT_BYTES]);
                filler
                    .iter_mut()
                    .rev()
                    .zip(secrets.slot_masks.iter().rev())
                    .for_each(|(block, mask)| xor_in_place(block.iter_mut(), mask.iter()));
                filler
            },
        );

        let mut routing = zeroed_boxed_routing();
        let random_slots_end = MAX_ONION_LOOP_HOPS.saturating_sub(filler.len());
        if let Some(random_tail) = routing.get_mut(1..random_slots_end) {
            rng.fill_bytes(random_tail.as_flattened_mut());
        }
        routing
            .iter_mut()
            .rev()
            .zip(filler.iter().rev())
            .for_each(|(slot, phi)| *slot = *phi);
        {
            let [first, ..] = &mut *routing;
            write_slot_zero(
                first,
                &last_ct,
                &route.last.layer.encode(&OnionHeaderMac(tag.0)),
                &last_secrets.layer_mask,
            );
        }
        let innermost = Self {
            mac: last_secrets.mac(class, routing.as_flattened()),
            routing,
        };

        let header = route.outer.iter().zip(outer.iter()).rev().fold(
            innermost,
            |mut next, (position, (ct_bytes, secrets))| {
                next.routing.rotate_right(1);
                let [first, shifted @ ..] = &mut *next.routing;
                shifted
                    .iter_mut()
                    .zip(secrets.slot_masks.iter())
                    .for_each(|(slot, mask)| xor_in_place(slot.iter_mut(), mask.iter()));
                write_slot_zero(
                    first,
                    ct_bytes,
                    &position.layer.encode(&next.mac),
                    &secrets.layer_mask,
                );
                let mac = secrets.mac(class, next.routing.as_flattened());
                Self {
                    routing: next.routing,
                    mac,
                }
            },
        );
        Ok((header, tag))
    }

    /// Peel `χ_i` of a class-`b` cell in tests on an owned heap copy.
    #[cfg(test)]
    pub(super) fn peel(
        &self,
        class: OnionLoopClass,
        key: &Secp256k1MlKem768SecretKey,
    ) -> Result<OnionPeeledHeader, OnionPeelError> {
        let mut bytes = self.to_bytes();
        let arr = bytes
            .first_chunk_mut::<ONION_HEADER_BYTES>()
            .ok_or(OnionPeelError::Invalid)?;
        let layer = peel_in_place(arr, class, std::slice::from_ref(&key))?;
        let next = Self::of(arr);
        Ok(OnionPeeledHeader { layer, next })
    }
}

impl OnionCompactHeader {
    /// Decode `head_slots (2,652 B) ‖ pad_seed (32 B) ‖ mac (16 B)` from an exact `2,700`-byte array.
    pub(super) fn of(bytes: &[u8; ONION_COMPACT_HEADER_BYTES]) -> Self {
        let (slots_raw, seed_raw, mac_raw) = array_refs![
            bytes,
            ONION_SEGMENT_RELAYS * ONION_SLOT_BYTES,
            ONION_COMPACT_HEADER_SEED_BYTES,
            ONION_HEADER_MAC_BYTES
        ];
        Self {
            head_slots: std::array::from_fn(|idx| {
                *array_ref![slots_raw, idx * ONION_SLOT_BYTES, ONION_SLOT_BYTES]
            }),
            pad_seed: Zeroizing::new(*seed_raw),
            mac: OnionHeaderMac(*mac_raw),
        }
    }

    /// Encode `head_slots ‖ pad_seed ‖ mac` (`2,700` bytes) into `bytes`.
    pub(super) fn encode_into(&self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(self.head_slots.as_flattened());
        bytes.extend_from_slice(self.pad_seed.as_slice());
        bytes.extend_from_slice(self.mac.0.as_slice());
    }

    /// Expand this compact header directly into its `18,580`-byte [`OnionHeader`] wire layout inside `bytes`.
    pub(super) fn expand_header_into(&self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(self.head_slots.as_flattened());
        let tail_start = bytes.len();
        let tail_bytes = COMPACT_TAIL_SLOTS * ONION_SLOT_BYTES;
        bytes.resize(tail_start + tail_bytes, 0);
        if let Some(tail_dst) = bytes.get_mut(tail_start..tail_start + tail_bytes) {
            expand_compact_tail(&self.pad_seed, tail_dst);
        }
        bytes.extend_from_slice(self.mac.0.as_slice());
    }

    /// Build a compact `2`-hop `Credit` SURB header over `[hop_1, hop_2]`, returning `(header, t_⋄)`.
    pub(super) fn build(
        hops: [OnionHeaderHop; ONION_SEGMENT_RELAYS],
        class: OnionLoopClass,
        rng: &mut (impl CryptoRng + RngCore),
    ) -> Result<(Self, OnionLoopTag), OnionKemError> {
        let [hop_1, hop_2] = hops;
        let mut tag = OnionLoopTag([0_u8; ONION_HEADER_MAC_BYTES]);
        rng.fill_bytes(&mut tag.0);
        let mut pad_seed = Zeroizing::new([0_u8; ONION_COMPACT_HEADER_SEED_BYTES]);
        rng.fill_bytes(pad_seed.as_mut_slice());

        let (ct_1, secrets_1) = OnionHopSecrets::encapsulate_position(&hop_1.public_key, rng)?;
        let (ct_2, secrets_2) = OnionHopSecrets::encapsulate_position(&hop_2.public_key, rng)?;

        let mut b1 = zeroed_boxed_routing();
        if let Some(tail_slots) = b1.get_mut(ONION_SEGMENT_RELAYS..) {
            expand_compact_tail(&pad_seed, tail_slots.as_flattened_mut());
        }

        // Compute `B_2` as `r_{1,1}` will forward it (`B_2[1..13] = tail xor ρ_1[1..13]`, `B_2[13] = ρ_1[13]`).
        let mut b2 = zeroed_boxed_routing();
        {
            let [b2_slot0, b2_rest @ ..] = &mut *b2;
            write_slot_zero(
                b2_slot0,
                &ct_2,
                &hop_2.layer.encode(&OnionHeaderMac(tag.0)),
                &secrets_2.layer_mask,
            );
            if let Some(b1_tail) = b1.get(ONION_SEGMENT_RELAYS..) {
                b2_rest
                    .iter_mut()
                    .zip(b1_tail.iter())
                    .for_each(|(dst, src)| *dst = *src);
            }
            if let Some(masks_after_0) = secrets_1.slot_masks.get(1..) {
                b2_rest
                    .iter_mut()
                    .zip(masks_after_0.iter())
                    .for_each(|(dst, mask)| xor_in_place(dst.iter_mut(), mask.iter()));
            }
        }
        let gamma_2 = secrets_2.mac(class, b2.as_flattened());

        // Assemble `B_1[0]` and `B_1[1] = B_2[0] xor ρ_1[0]`, then compute `γ_1 = MAC_1(b ‖ B_1)`.
        let head_slots = {
            let [b2_slot0, ..] = &*b2;
            let [mask_0, ..] = &*secrets_1.slot_masks;
            let [b1_slot0, b1_slot1, ..] = &mut *b1;
            *b1_slot1 = *b2_slot0;
            xor_in_place(b1_slot1.iter_mut(), mask_0.iter());
            write_slot_zero(
                b1_slot0,
                &ct_1,
                &hop_1.layer.encode(&gamma_2),
                &secrets_1.layer_mask,
            );
            [*b1_slot0, *b1_slot1]
        };
        let gamma_1 = secrets_1.mac(class, b1.as_flattened());

        Ok((
            Self {
                head_slots,
                pad_seed,
                mac: gamma_1,
            },
            tag,
        ))
    }
}

/// Peel `χ_i` in place inside `bytes`, replacing it by `χ_{i+1}` only after `ct_i`, `γ_i`, and
/// `OnionLayer::decode` all succeed.
///
/// `keys` lists the hop's active `Secp256k1MlKem768SecretKey` followed by any retained unexpired
/// previous keys across rotation.
#[cfg(test)]
pub(super) fn peel_in_place<K: Borrow<Secp256k1MlKem768SecretKey>>(
    bytes: &mut [u8; ONION_HEADER_BYTES],
    class: OnionLoopClass,
    keys: &[K],
) -> Result<OnionLayer, OnionPeelError> {
    peel_in_place_with(bytes, class, keys, || true)
}

/// Peel `χ_i` in place inside `bytes`, invoking `authorize_retry` before each additional
/// decapsulation attempt beyond the first key in `keys`.
///
/// Random link cover fails at the 33-byte SEC1 curve-point check before any decapsulation or
/// retry authorization occurs. If `authorize_retry` returns `false`, peeling stops immediately
/// without decapsulating under the next key.
pub(super) fn peel_in_place_with<K, F>(
    bytes: &mut [u8; ONION_HEADER_BYTES],
    class: OnionLoopClass,
    keys: &[K],
    mut authorize_retry: F,
) -> Result<OnionLayer, OnionPeelError>
where
    K: Borrow<Secp256k1MlKem768SecretKey>,
    F: FnMut() -> bool,
{
    let (routing_bytes, mac_bytes) = bytes
        .split_last_chunk_mut::<ONION_HEADER_MAC_BYTES>()
        .ok_or(OnionPeelError::Invalid)?;
    let first_slot = routing_bytes
        .first_chunk::<ONION_SLOT_BYTES>()
        .ok_or(OnionPeelError::Invalid)?;
    let (ct_raw, enc_layer) = first_slot
        .split_first_chunk::<ONION_KEM_CIPHERTEXT_BYTES>()
        .ok_or(OnionPeelError::Invalid)?;

    // Reject random link cover at the 33-byte SEC1 curve-point check (`~99.6%` probability)
    // before running ML-KEM-768 decapsulation.
    let ciphertext =
        Secp256k1MlKem768Ciphertext::from_bytes(ct_raw).map_err(|_| OnionPeelError::Invalid)?;
    let expected_mac = OnionHeaderMac(*mac_bytes);

    let mut matched_kdf = None;
    for (attempt, key) in keys.iter().enumerate() {
        if attempt > 0 && !authorize_retry() {
            break;
        }
        let Ok(ss) = key.borrow().decapsulate(ONION_KEM_DOMAIN, &ciphertext) else {
            continue;
        };
        let kdf = hkdf_extract(HEADER_KDF_SALT, &[ct_raw.as_slice(), ss.as_slice()]);
        let mac_key: Zeroizing<[u8; MAC_KEY_BYTES]> = hkdf_expand(&kdf, &[MAC_INFO]);
        if bool::from(compute_header_mac(&mac_key, class, routing_bytes).ct_eq(&expected_mac)) {
            matched_kdf = Some(kdf);
            break;
        }
    }
    let kdf = matched_kdf.ok_or(OnionPeelError::Invalid)?;

    let stream_key: Zeroizing<[u8; STREAM_KEY_BYTES]> = hkdf_expand(&kdf, &[STREAM_INFO]);
    let (layer_mask, slot_masks) = expand_stream_masks(&stream_key);

    let mut plain_layer = Zeroizing::new([0_u8; ONION_LAYER_BYTES]);
    plain_layer
        .iter_mut()
        .zip(enc_layer.iter().zip(layer_mask.iter()))
        .for_each(|(dst, (enc, mask))| *dst = enc ^ mask);
    let (layer, next_mac) = OnionLayer::decode(plain_layer.as_slice())?;

    routing_bytes.copy_within(ONION_SLOT_BYTES.., 0);
    if let Some(last_slot) = routing_bytes.get_mut(ONION_HEADER_ROUTING_BYTES - ONION_SLOT_BYTES..)
    {
        last_slot.fill(0);
    }
    xor_in_place(routing_bytes.iter_mut(), slot_masks.as_flattened().iter());
    *mac_bytes = next_mac.to_bytes();
    Ok(layer)
}
