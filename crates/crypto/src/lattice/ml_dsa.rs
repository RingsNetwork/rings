//! NIST FIPS 204 Module-Lattice Digital Signature Standard (`ML-DSA-44`).
//!
//! Security & memory invariants:
//! - Private key persistence uses only the canonical 32-byte seed `ξ` (`ML-DSA.KeyGen_internal`),
//!   while the expanded NTT matrix and secret vectors reside on the heap inside `ml-dsa`'s
//!   `ZeroizeOnDrop` `MaybeBox` (`alloc` enabled) plus an outer `Box`, keeping stack frames
//!   pointer-sized on `wasm32-unknown-unknown`.
//! - Signing runs FIPS 204 Algorithm 2 (`ML-DSA.Sign` with empty context `ctx = b""`), drawing
//!   32 bytes of hedged randomness from [`crate::entropy::SystemEntropy`] so production signatures
//!   resist fault injection while `dummy_simulation` replays remain deterministic.

#![deny(missing_docs)]

use ml_dsa::signature::rand_core::TryCryptoRng;
use ml_dsa::signature::rand_core::TryRng;
use ml_dsa::signature::Keypair;
use ml_dsa::EncodedSignature;
use ml_dsa::EncodedVerifyingKey;
use ml_dsa::MlDsa44;
use ml_dsa::Seed;
use ml_dsa::Signature;
use ml_dsa::SigningKey;
use ml_dsa::VerifyingKey;
use rand::CryptoRng;
use rand::RngCore;
use serde::Deserialize;
use serde::Serialize;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::ecc::types::BoxedPublicKey;
use crate::entropy::SystemEntropy;
use crate::error::CryptoError as Error;
use crate::error::Result;

/// Seed length in bytes for `ML-DSA-44` (`ξ`, FIPS 204 §6.1).
pub const ML_DSA_44_SEED_BYTES: usize = 32;

/// Encoded public verifying key length in bytes for `ML-DSA-44` (FIPS 204 Table 2).
pub const ML_DSA_44_PUBLIC_KEY_BYTES: usize = 1312;

/// Encoded signature length in bytes for `ML-DSA-44` (FIPS 204 Table 2).
pub const ML_DSA_44_SIGNATURE_BYTES: usize = 2420;

/// Heap-allocated `ML-DSA-44` public key (`1,312` bytes).
pub type MlDsa44PublicKey = BoxedPublicKey<ML_DSA_44_PUBLIC_KEY_BYTES>;

/// Pre-decoded FIPS 204 `ML-DSA-44` verifying key with cached NTT matrix `Â` and transcript hash `tr`.
pub(super) type MlDsa44VerifyingKey = VerifyingKey<MlDsa44>;

/// Adapter bridging `rand` 0.8's [`RngCore`] + [`CryptoRng`] (including [`SystemEntropy`]
/// simulation overrides) to `ml-dsa`'s `rand_core` 0.10 [`TryCryptoRng`] trait without enabling
/// `getrandom` on `ml-dsa`.
struct Rand08TryCryptoRng<'a, R: RngCore + CryptoRng + ?Sized>(&'a mut R);

impl<R: RngCore + CryptoRng + ?Sized> TryRng for Rand08TryCryptoRng<'_, R> {
    type Error = core::convert::Infallible;

    fn try_next_u32(&mut self) -> core::result::Result<u32, Self::Error> {
        Ok(self.0.next_u32())
    }

    fn try_next_u64(&mut self) -> core::result::Result<u64, Self::Error> {
        Ok(self.0.next_u64())
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> core::result::Result<(), Self::Error> {
        self.0.fill_bytes(dst);
        Ok(())
    }
}

impl<R: RngCore + CryptoRng + ?Sized> TryCryptoRng for Rand08TryCryptoRng<'_, R> {}

/// Heap-boxed, zeroize-on-drop `ML-DSA-44` signing key initialized from a 32-byte seed.
#[derive(Clone)]
pub struct MlDsa44SecretKey {
    /// Heap-allocated FIPS 204 signing key (`ZeroizeOnDrop`).
    inner: Box<SigningKey<MlDsa44>>,
}

impl std::fmt::Debug for MlDsa44SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("MlDsa44SecretKey")
            .field(&"<redacted>")
            .finish()
    }
}

impl PartialEq for MlDsa44SecretKey {
    fn eq(&self, other: &Self) -> bool {
        bool::from(
            self.inner
                .as_seed()
                .as_slice()
                .ct_eq(other.inner.as_seed().as_slice()),
        )
    }
}

impl Eq for MlDsa44SecretKey {}

impl MlDsa44SecretKey {
    /// Expand an `ML-DSA-44` signing key deterministically from its borrowed 32-byte seed `ξ`.
    pub fn from_seed(seed: &[u8; ML_DSA_44_SEED_BYTES]) -> Self {
        let seed_arr = Zeroizing::new(Seed::from(*seed));
        let key = SigningKey::<MlDsa44>::from_seed(&seed_arr);
        Self {
            inner: Box::new(key),
        }
    }

    /// Construct an `ML-DSA-44` signing key from an exact 32-byte seed slice.
    pub fn from_seed_slice(bytes: &[u8]) -> Result<Self> {
        let seed: &[u8; ML_DSA_44_SEED_BYTES] =
            bytes.try_into().map_err(|_| Error::PrivateKeyBadFormat)?;
        Ok(Self::from_seed(seed))
    }

    /// Generate a fresh `ML-DSA-44` signing key from an explicit cryptographic RNG.
    pub fn random_with_rng(rng: &mut (impl RngCore + CryptoRng)) -> Self {
        let mut seed = Zeroizing::new([0u8; ML_DSA_44_SEED_BYTES]);
        rng.fill_bytes(&mut *seed);
        Self::from_seed(&seed)
    }

    /// Generate a fresh `ML-DSA-44` signing key using [`SystemEntropy`].
    pub fn random() -> Self {
        Self::random_with_rng(&mut SystemEntropy)
    }

    /// Export a zeroizing copy of the 32-byte seed `ξ`.
    pub fn to_seed(&self) -> Zeroizing<[u8; ML_DSA_44_SEED_BYTES]> {
        let mut out = Zeroizing::new([0u8; ML_DSA_44_SEED_BYTES]);
        out.copy_from_slice(self.inner.as_seed().as_slice());
        out
    }

    /// Derive the heap-allocated `1,312`-byte [`MlDsa44PublicKey`].
    pub fn public_key(&self) -> Result<MlDsa44PublicKey> {
        let encoded = self.inner.verifying_key().encode();
        MlDsa44PublicKey::from_exact_u8(encoded.as_slice())
    }

    /// Sign `msg` under FIPS 204 Algorithm 2 with an explicit context `ctx` using hedged
    /// randomness from `rng`, returning the `2,420`-byte signature on the heap.
    pub(super) fn sign_with_context_and_rng(
        &self,
        msg: &[u8],
        ctx: &[u8],
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<Box<[u8; ML_DSA_44_SIGNATURE_BYTES]>> {
        let mut adapter = Rand08TryCryptoRng(rng);
        let sig = self
            .inner
            .expanded_key()
            .sign_randomized(msg, ctx, &mut adapter)
            .map_err(|_| Error::VerifySignatureFailed)?;
        encode_signature_boxed(&sig)
    }

    /// Sign `msg` under FIPS 204 Algorithm 2 (`ctx = b""`) using hedged randomness from `rng`,
    /// returning the `2,420`-byte signature on the heap.
    pub fn sign_with_rng(
        &self,
        msg: &[u8],
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<Box<[u8; ML_DSA_44_SIGNATURE_BYTES]>> {
        self.sign_with_context_and_rng(msg, &[], rng)
    }

    /// Sign `msg` under FIPS 204 Algorithm 2 (`ctx = b""`) using [`SystemEntropy`].
    pub fn sign(&self, msg: &[u8]) -> Result<Box<[u8; ML_DSA_44_SIGNATURE_BYTES]>> {
        self.sign_with_rng(msg, &mut SystemEntropy)
    }

    /// Sign `msg` deterministically under FIPS 204 Algorithm 2 (`rnd = 0^32`) with an explicit
    /// context `ctx`, returning the `2,420`-byte signature on the heap.
    pub(super) fn sign_deterministic_with_context(
        &self,
        msg: &[u8],
        ctx: &[u8],
    ) -> Result<Box<[u8; ML_DSA_44_SIGNATURE_BYTES]>> {
        let sig = self
            .inner
            .expanded_key()
            .sign_deterministic(msg, ctx)
            .map_err(|_| Error::VerifySignatureFailed)?;
        encode_signature_boxed(&sig)
    }

    /// Sign `msg` deterministically under FIPS 204 Algorithm 2 (`rnd = 0^32`, `ctx = b""`),
    /// returning the `2,420`-byte signature on the heap.
    pub fn sign_deterministic(&self, msg: &[u8]) -> Result<Box<[u8; ML_DSA_44_SIGNATURE_BYTES]>> {
        self.sign_deterministic_with_context(msg, &[])
    }
}

/// Encode a FIPS 204 [`Signature<MlDsa44>`] directly onto the heap (`Box<[u8; 2420]>`).
fn encode_signature_boxed(
    sig: &Signature<MlDsa44>,
) -> Result<Box<[u8; ML_DSA_44_SIGNATURE_BYTES]>> {
    let encoded: EncodedSignature<MlDsa44> = sig.encode();
    let vec = encoded.as_slice().to_vec();
    vec.into_boxed_slice()
        .try_into()
        .map_err(|_| Error::VerifySignatureFailed)
}

impl Serialize for MlDsa44SecretKey {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where S: serde::Serializer {
        let seed = self.to_seed();
        if serializer.is_human_readable() {
            let hex_seed = Zeroizing::new(hex::encode(seed.as_slice()));
            serializer.serialize_str(&hex_seed)
        } else {
            serializer.serialize_bytes(seed.as_slice())
        }
    }
}

/// Serde visitor for deserializing [`MlDsa44SecretKey`].
struct MlDsa44SecretKeyVisitor;

impl<'de> serde::de::Visitor<'de> for MlDsa44SecretKeyVisitor {
    type Value = MlDsa44SecretKey;

    fn expecting(&self, formatter: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(
            formatter,
            "a 64-character hex string or {ML_DSA_44_SEED_BYTES} seed bytes for ML-DSA-44"
        )
    }

    fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
    where E: serde::de::Error {
        let raw = Zeroizing::new(hex::decode(value).map_err(E::custom)?);
        MlDsa44SecretKey::from_seed_slice(&raw).map_err(E::custom)
    }

    fn visit_bytes<E>(self, value: &[u8]) -> std::result::Result<Self::Value, E>
    where E: serde::de::Error {
        MlDsa44SecretKey::from_seed_slice(value).map_err(E::custom)
    }

    fn visit_byte_buf<E>(self, value: Vec<u8>) -> std::result::Result<Self::Value, E>
    where E: serde::de::Error {
        let raw = Zeroizing::new(value);
        self.visit_bytes(&raw)
    }
}

impl<'de> Deserialize<'de> for MlDsa44SecretKey {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where D: serde::Deserializer<'de> {
        if deserializer.is_human_readable() {
            deserializer.deserialize_str(MlDsa44SecretKeyVisitor)
        } else {
            deserializer.deserialize_bytes(MlDsa44SecretKeyVisitor)
        }
    }
}

/// Decode a `1,312`-byte [`MlDsa44PublicKey`] onto the heap with pre-expanded `Â` and `tr`.
pub(super) fn decode_verifying_key(pubkey: &MlDsa44PublicKey) -> Result<Box<MlDsa44VerifyingKey>> {
    let enc_vk = EncodedVerifyingKey::<MlDsa44>::try_from(pubkey.as_bytes().as_slice())
        .map_err(|_| Error::PublicKeyBadFormat)?;
    Ok(Box::new(VerifyingKey::<MlDsa44>::decode(&enc_vk)))
}

/// Verify a `2,420`-byte `ML-DSA-44` signature over `msg` with explicit context `ctx` against a
/// pre-decoded [`MlDsa44VerifyingKey`].
pub(super) fn verify_decoded_with_context(
    msg: &[u8],
    ctx: &[u8],
    sig: &[u8],
    vk: &MlDsa44VerifyingKey,
) -> bool {
    if sig.len() != ML_DSA_44_SIGNATURE_BYTES {
        return false;
    }
    let Ok(parsed_sig) = Signature::<MlDsa44>::try_from(sig) else {
        return false;
    };
    vk.verify_with_context(msg, ctx, &parsed_sig)
}

/// Verify a `2,420`-byte `ML-DSA-44` signature over `msg` (`ctx = b""`) against a pre-decoded
/// [`MlDsa44VerifyingKey`].
pub(super) fn verify_decoded(msg: &[u8], sig: &[u8], vk: &MlDsa44VerifyingKey) -> bool {
    verify_decoded_with_context(msg, &[], sig, vk)
}

/// Verify a `2,420`-byte `ML-DSA-44` signature over `msg` (`ctx = b""`) against `pubkey`.
pub fn verify(msg: &[u8], sig: &[u8], pubkey: &MlDsa44PublicKey) -> bool {
    if sig.len() != ML_DSA_44_SIGNATURE_BYTES {
        return false;
    }
    let Ok(vk) = decode_verifying_key(pubkey) else {
        return false;
    };
    verify_decoded(msg, sig, &vk)
}
