//! Hybrid `secp256k1` ECDH + NIST FIPS 203 `ML-KEM-768` Key Encapsulation Mechanism
//! (`Secp256k1MlKem768`).
//!
//! Basis & Security Laws:
//! - **Tightness**: [`Secp256k1MlKem768PublicKey`](crate::hybrid::kem::Secp256k1MlKem768PublicKey) validates both the SEC1 compressed non-identity
//!   `secp256k1` curve point (`NonIdentityPoint<Secp256k1>`) and the FIPS 203 §7.2 `ML-KEM-768`
//!   modulus check (`EncapsulationKey768::new`) once at construction and deserialization, caching
//!   the parsed heap-boxed `EncapsulationKey768`.
//! - **IND-CCA2 Hybrid Combiner**: The `32`-byte shared secret derives via `HKDF-SHA256` over
//!   `ss_k256 (32 B) ‖ ss_mlkem768 (32 B)` salted by caller `domain` and bound in `info` to the
//!   complete public-key and ciphertext transcript
//!   (`"rings-core:hybrid-kem:secp256k1-mlkem768:v1\0" ‖ pk_k256 ‖ pk_mlkem ‖ ct_k256 ‖ ct_mlkem`),
//!   preserving IND-CCA2 security whenever *either* `secp256k1` CDH or `ML-KEM-768` Module-LWE
//!   remains secure (#928, #1401).
//! - **Seed-First & Heap-Boxed WASM Layout**: Secret keys persist as `96`-byte seeds
//!   (`32 B` `secp256k1` + `64 B` `ML-KEM-768` `d ‖ z`), caching their derived public key and
//!   expanded NTT decapsulation matrices on the heap (`Box` / `Zeroizing`), protecting `wasm32`'s
//!   `1 MiB` linear stack and avoiding per-decapsulation scalar multiplications.

#![deny(missing_docs)]

/// Post-quantum hybrid `Secp256k1MlKem768` + `ChaCha20-Poly1305` sealed envelope.
pub mod aead;
pub use aead::*;
use hkdf::Hkdf;
use ml_kem::kem::Decapsulate;
use ml_kem::kem::KeyExport;
use ml_kem::Ciphertext as MlKemCiphertext;
use ml_kem::DecapsulationKey768;
use ml_kem::EncapsulationKey768;
use ml_kem::MlKem768;
use ml_kem::Seed as MlKemSeed;
use ml_kem::B32 as MlKemB32;
use rand::CryptoRng;
use rand::RngCore;
use serde::Deserialize;
use serde::Serialize;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use zeroize::Zeroize;
use zeroize::Zeroizing;

use crate::ecc::group::Secp256k1;
use crate::ecc::prime_order::NonIdentityPoint;
use crate::ecc::prime_order::NonZeroScalar;
use crate::ecc::SecretKey;
use crate::entropy::SystemEntropy;
use crate::error::CryptoError as Error;
use crate::error::Result;
use crate::types::BoxedPublicKey;
use crate::types::PublicKey;

/// Seed byte length for `ML-KEM-768` (`d ‖ z`, 64 bytes; FIPS 203 §7.1).
pub const ML_KEM_768_SEED_BYTES: usize = 64;

/// Encoded encapsulation (public) key byte length for `ML-KEM-768` (`1,184` bytes; FIPS 203 Table 2).
pub const ML_KEM_768_PUBLIC_KEY_BYTES: usize = 1184;

/// Encoded ciphertext byte length for `ML-KEM-768` (`1,088` bytes; FIPS 203 Table 2).
pub const ML_KEM_768_CIPHERTEXT_BYTES: usize = 1088;

/// Compact seed byte length for `Secp256k1MlKem768` (`32 B` `secp256k1` + `64 B` `ML-KEM-768`).
pub const HYBRID_KEM_SEED_BYTES: usize = 32 + ML_KEM_768_SEED_BYTES;

/// Canonical public-key byte length for `Secp256k1MlKem768` (`33 B` + `1,184 B` = `1,217` bytes).
pub const HYBRID_KEM_PUBLIC_KEY_BYTES: usize = 33 + ML_KEM_768_PUBLIC_KEY_BYTES;

/// Canonical ciphertext byte length for `Secp256k1MlKem768` (`33 B` + `1,088 B` = `1,121` bytes).
pub const HYBRID_KEM_CIPHERTEXT_BYTES: usize = 33 + ML_KEM_768_CIPHERTEXT_BYTES;

/// Shared secret byte length produced by [`Secp256k1MlKem768PublicKey::encapsulate_with_rng`].
pub const HYBRID_KEM_SHARED_SECRET_BYTES: usize = 32;

/// Domain-separation label for the `HKDF-SHA256` IND-CCA2 hybrid KEM combiner.
const HYBRID_KEM_COMBINER_LABEL: &[u8] = b"rings-core:hybrid-kem:secp256k1-mlkem768:v1\0";

/// Domain-separation prefix for the `32`-byte `Delegation`
/// commitment over a [`Secp256k1MlKem768PublicKey`].
const DELEGATEE_KEM_COMMITMENT_DOMAIN: &[u8] = b"rings-core:delegatee-kem-commitment:v1\0";

/// Compute the `32`-byte `Keccak-256` commitment digest over `(secp256k1, ml_kem_768)`.
fn compute_kem_commitment_digest(secp256k1: PublicKey<33>, ml_kem_768: &[u8]) -> [u8; 32] {
    let mut buf =
        Vec::with_capacity(DELEGATEE_KEM_COMMITMENT_DOMAIN.len() + HYBRID_KEM_PUBLIC_KEY_BYTES);
    buf.extend_from_slice(DELEGATEE_KEM_COMMITMENT_DOMAIN);
    buf.extend_from_slice(&secp256k1.0);
    buf.extend_from_slice(ml_kem_768);
    crate::hash::keccak256(&buf)
}

/// Heap-allocated `ML-KEM-768` encapsulation public key (`1,184` bytes).
pub type MlKem768PublicKey = BoxedPublicKey<ML_KEM_768_PUBLIC_KEY_BYTES>;

/// Heap-allocated `ML-KEM-768` ciphertext (`1,088` bytes).
pub type MlKem768Ciphertext = BoxedPublicKey<ML_KEM_768_CIPHERTEXT_BYTES>;

/// Validated hybrid `secp256k1` + `ML-KEM-768` encapsulation (public) key (`1,217` raw bytes).
#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "UncheckedHybridKemPublicKey")]
pub struct Secp256k1MlKem768PublicKey {
    /// Classical SEC1 compressed `secp256k1` public key (`33` bytes).
    secp256k1: PublicKey<33>,
    /// Post-quantum FIPS 203 `ML-KEM-768` encapsulation key (`1,184` bytes, heap-boxed).
    ml_kem_768: MlKem768PublicKey,
    /// Pre-validated heap-boxed `EncapsulationKey768` derived bijectively from `ml_kem_768`.
    #[serde(skip)]
    parsed_ek: Box<EncapsulationKey768>,
}

impl std::fmt::Debug for Secp256k1MlKem768PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secp256k1MlKem768PublicKey")
            .field("secp256k1", &self.secp256k1)
            .field("ml_kem_768", &self.ml_kem_768)
            .finish()
    }
}

impl PartialEq for Secp256k1MlKem768PublicKey {
    fn eq(&self, other: &Self) -> bool {
        self.secp256k1 == other.secp256k1 && self.ml_kem_768 == other.ml_kem_768
    }
}

impl Eq for Secp256k1MlKem768PublicKey {}

/// Raw deserialization mirror validated by [`Secp256k1MlKem768PublicKey::new`].
#[derive(Deserialize)]
#[serde(rename = "Secp256k1MlKem768PublicKey")]
struct UncheckedHybridKemPublicKey {
    /// Raw SEC1 `secp256k1` public key candidate.
    secp256k1: PublicKey<33>,
    /// Raw `ML-KEM-768` encapsulation key candidate.
    ml_kem_768: MlKem768PublicKey,
}

impl TryFrom<UncheckedHybridKemPublicKey> for Secp256k1MlKem768PublicKey {
    type Error = Error;

    fn try_from(raw: UncheckedHybridKemPublicKey) -> Result<Self> {
        Self::new(raw.secp256k1, raw.ml_kem_768)
    }
}

/// Hybrid `secp256k1` + `ML-KEM-768` ciphertext (`1,121` raw bytes; heap-backed).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "UncheckedHybridKemCiphertext")]
pub struct Secp256k1MlKem768Ciphertext {
    /// Ephemeral SEC1 compressed `secp256k1` public key (`33` bytes).
    secp256k1_ephemeral: PublicKey<33>,
    /// Post-quantum FIPS 203 `ML-KEM-768` ciphertext (`1,088` bytes, heap-boxed).
    ml_kem_768: MlKem768Ciphertext,
}

/// Raw deserialization mirror validated by [`Secp256k1MlKem768Ciphertext::new`].
#[derive(Deserialize)]
#[serde(rename = "Secp256k1MlKem768Ciphertext")]
struct UncheckedHybridKemCiphertext {
    /// Raw ephemeral SEC1 `secp256k1` public key candidate.
    secp256k1_ephemeral: PublicKey<33>,
    /// Raw `ML-KEM-768` ciphertext candidate.
    ml_kem_768: MlKem768Ciphertext,
}

impl TryFrom<UncheckedHybridKemCiphertext> for Secp256k1MlKem768Ciphertext {
    type Error = Error;

    fn try_from(raw: UncheckedHybridKemCiphertext) -> Result<Self> {
        Self::new(raw.secp256k1_ephemeral, raw.ml_kem_768)
    }
}

impl Secp256k1MlKem768Ciphertext {
    /// Construct a validated hybrid ciphertext after verifying that `secp256k1_ephemeral` is a
    /// valid non-identity curve point.
    pub fn new(secp256k1_ephemeral: PublicKey<33>, ml_kem_768: MlKem768Ciphertext) -> Result<Self> {
        let _ = NonIdentityPoint::<Secp256k1>::try_from(secp256k1_ephemeral)?;
        Ok(Self {
            secp256k1_ephemeral,
            ml_kem_768,
        })
    }

    /// Decode a hybrid ciphertext from its canonical `1,121`-byte concatenation
    /// `secp256k1_ephemeral (33 B) ‖ ml_kem_768 (1,088 B)`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let (ephem_raw, kem_raw) = bytes
            .split_at_checked(33)
            .ok_or(Error::PublicKeyBadFormat)?;
        let secp256k1_ephemeral = PublicKey::<33>::from_exact_u8(ephem_raw)?;
        let ml_kem_768 = MlKem768Ciphertext::from_exact_u8(kem_raw)?;
        Self::new(secp256k1_ephemeral, ml_kem_768)
    }

    /// Encode the canonical `1,121`-byte concatenation.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HYBRID_KEM_CIPHERTEXT_BYTES);
        out.extend_from_slice(&self.secp256k1_ephemeral.0);
        out.extend_from_slice(self.ml_kem_768.as_bytes());
        out
    }

    /// Encode the canonical `1,121`-byte ciphertext as Base58Check (`base58_monero`).
    pub fn to_base58_check(&self) -> Result<String> {
        let raw = self.to_bytes();
        base58_monero::encode_check(&raw).map_err(|_| Error::Encode)
    }

    /// Decode a hybrid ciphertext from Base58Check or hex (with optional `0x` prefix).
    pub fn from_encoded_str(encoded: &str) -> Result<Self> {
        let raw = decode_base58_or_hex(encoded, HYBRID_KEM_CIPHERTEXT_BYTES)?;
        Self::from_bytes(&raw)
    }

    /// Return the ephemeral `secp256k1` public key (`33` bytes).
    pub const fn secp256k1_ephemeral(&self) -> PublicKey<33> {
        self.secp256k1_ephemeral
    }

    /// Borrow the `1,088`-byte `ML-KEM-768` ciphertext.
    pub const fn ml_kem_768(&self) -> &MlKem768Ciphertext {
        &self.ml_kem_768
    }
}

impl Secp256k1MlKem768PublicKey {
    /// Construct a validated hybrid encapsulation key after checking both the `secp256k1` curve
    /// point and the FIPS 203 §7.2 `ML-KEM-768` modulus invariant.
    pub fn new(secp256k1: PublicKey<33>, ml_kem_768: MlKem768PublicKey) -> Result<Self> {
        let _ = NonIdentityPoint::<Secp256k1>::try_from(secp256k1)?;
        let parsed_ek = parse_encapsulation_key(&ml_kem_768)?;
        Ok(Self {
            secp256k1,
            ml_kem_768,
            parsed_ek,
        })
    }

    /// Decode from the canonical `1,217`-byte concatenation `secp256k1 (33 B) ‖ ml_kem_768 (1,184 B)`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let (k256_raw, kem_raw) = bytes
            .split_at_checked(33)
            .ok_or(Error::PublicKeyBadFormat)?;
        let secp256k1 = PublicKey::<33>::from_exact_u8(k256_raw)?;
        let ml_kem_768 = MlKem768PublicKey::from_exact_u8(kem_raw)?;
        Self::new(secp256k1, ml_kem_768)
    }

    /// Encode the canonical `1,217`-byte concatenation `secp256k1 (33 B) ‖ ml_kem_768 (1,184 B)`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HYBRID_KEM_PUBLIC_KEY_BYTES);
        out.extend_from_slice(&self.secp256k1.0);
        out.extend_from_slice(self.ml_kem_768.as_bytes());
        out
    }

    /// Encode the canonical `1,217`-byte hybrid public key as Base58Check (`base58_monero`).
    pub fn to_base58_check(&self) -> Result<String> {
        let raw = self.to_bytes();
        base58_monero::encode_check(&raw).map_err(|_| Error::Encode)
    }

    /// Decode a hybrid public key from Base58Check or hex (with optional `0x` prefix).
    pub fn from_encoded_str(encoded: &str) -> Result<Self> {
        let raw = decode_base58_or_hex(encoded, HYBRID_KEM_PUBLIC_KEY_BYTES)?;
        Self::from_bytes(&raw)
    }

    /// Return the `secp256k1` component public key (`33` bytes).
    pub const fn secp256k1(&self) -> PublicKey<33> {
        self.secp256k1
    }

    /// Borrow the `ML-KEM-768` component encapsulation key (`1,184` bytes).
    pub const fn ml_kem_768(&self) -> &MlKem768PublicKey {
        &self.ml_kem_768
    }

    /// Compute the canonical `32`-byte `Keccak-256` commitment digest bound into a session
    /// `Delegation` (`256`-bit output, `128`-bit post-quantum
    /// Grover preimage resistance).
    pub fn commitment_digest(&self) -> [u8; 32] {
        compute_kem_commitment_digest(self.secp256k1, self.ml_kem_768.as_bytes())
    }

    /// Encapsulate a fresh `32`-byte shared secret to `self` under `domain` using `rng`.
    pub fn encapsulate_with_rng(
        &self,
        domain: &[u8],
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<(
        Secp256k1MlKem768Ciphertext,
        Zeroizing<[u8; HYBRID_KEM_SHARED_SECRET_BYTES]>,
    )> {
        let ephem_sk = SecretKey::random_with_rng(rng);
        let mut kem_rand = Zeroizing::new([0u8; 32]);
        rng.fill_bytes(&mut *kem_rand);
        self.encapsulate_deterministic(domain, &ephem_sk, &kem_rand)
    }

    /// Encapsulate a fresh `32`-byte shared secret to `self` under `domain` using [`SystemEntropy`].
    pub fn encapsulate(
        &self,
        domain: &[u8],
    ) -> Result<(
        Secp256k1MlKem768Ciphertext,
        Zeroizing<[u8; HYBRID_KEM_SHARED_SECRET_BYTES]>,
    )> {
        self.encapsulate_with_rng(domain, &mut SystemEntropy)
    }

    /// Deterministic encapsulation over explicit ephemeral randomness `(ephem_sk, kem_m)`.
    pub fn encapsulate_deterministic(
        &self,
        domain: &[u8],
        ephem_sk: &SecretKey,
        kem_m: &[u8; 32],
    ) -> Result<(
        Secp256k1MlKem768Ciphertext,
        Zeroizing<[u8; HYBRID_KEM_SHARED_SECRET_BYTES]>,
    )> {
        let peer_point = NonIdentityPoint::<Secp256k1>::try_from(self.secp256k1)?;
        let ephem_scalar = NonZeroScalar::from_secret_key(ephem_sk);
        let ss_k256 = peer_point.shared_secret(&ephem_scalar);
        let ephem_pk = ephem_sk.pubkey();

        let m_arr = Zeroizing::new(MlKemB32::from(*kem_m));
        let (ct_kem, ss_kem_raw) = self.parsed_ek.encapsulate_deterministic(&m_arr);
        let mut ss_kem = Zeroizing::new([0u8; 32]);
        ss_kem.copy_from_slice(ss_kem_raw.as_slice());

        let ct_boxed = MlKem768Ciphertext::from_exact_u8(ct_kem.as_slice())?;
        let ciphertext = Secp256k1MlKem768Ciphertext {
            secp256k1_ephemeral: ephem_pk,
            ml_kem_768: ct_boxed,
        };
        let combined = combine_shared_secrets(domain, &ss_k256, &ss_kem, self, &ciphertext);
        Ok((ciphertext, combined))
    }
}

/// Parse and modulus-validate a `1,184`-byte FIPS 203 `ML-KEM-768` encapsulation key onto the heap.
fn parse_encapsulation_key(pk: &MlKem768PublicKey) -> Result<Box<EncapsulationKey768>> {
    let key_arr = ml_kem::kem::Key::<EncapsulationKey768>::try_from(pk.as_bytes().as_slice())
        .map_err(|_| Error::PublicKeyBadFormat)?;
    let ek = EncapsulationKey768::new(&key_arr).map_err(|_| Error::PublicKeyBadFormat)?;
    Ok(Box::new(ek))
}

/// Decode a fixed-length binary payload from Base58Check (`base58_monero`) or hex.
fn decode_base58_or_hex(encoded: &str, expected_len: usize) -> Result<Vec<u8>> {
    if let Some(hex_body) = encoded
        .strip_prefix("0x")
        .or_else(|| encoded.strip_prefix("0X"))
    {
        let raw = hex::decode(hex_body).map_err(|_| Error::PublicKeyBadFormat)?;
        if raw.len() == expected_len {
            return Ok(raw);
        }
        return Err(Error::PublicKeyBadFormat);
    }
    if encoded.len() == expected_len.saturating_mul(2) {
        if let Ok(raw) = hex::decode(encoded) {
            if raw.len() == expected_len {
                return Ok(raw);
            }
        }
    }
    let raw = crate::base58_check::decode(encoded).map_err(|_| Error::PublicKeyBadFormat)?;
    if raw.len() != expected_len {
        return Err(Error::PublicKeyBadFormat);
    }
    Ok(raw)
}

/// Derive the transcript-bound `32`-byte IND-CCA2 hybrid shared secret via `HKDF-SHA256`.
fn combine_shared_secrets(
    domain: &[u8],
    ss_k256: &[u8; 32],
    ss_mlkem: &[u8; 32],
    pk: &Secp256k1MlKem768PublicKey,
    ct: &Secp256k1MlKem768Ciphertext,
) -> Zeroizing<[u8; HYBRID_KEM_SHARED_SECRET_BYTES]> {
    let mut ikm = Zeroizing::new([0u8; 64]);
    if let Some(first) = ikm.get_mut(..32) {
        first.copy_from_slice(ss_k256);
    }
    if let Some(second) = ikm.get_mut(32..) {
        second.copy_from_slice(ss_mlkem);
    }
    let hkdf = Hkdf::<Sha256>::new(Some(domain), &*ikm);
    let mut out = Zeroizing::new([0u8; HYBRID_KEM_SHARED_SECRET_BYTES]);
    let info_slices: [&[u8]; 5] = [
        HYBRID_KEM_COMBINER_LABEL,
        &pk.secp256k1.0,
        pk.ml_kem_768.as_bytes(),
        &ct.secp256k1_ephemeral.0,
        ct.ml_kem_768.as_bytes(),
    ];
    // `HYBRID_KEM_SHARED_SECRET_BYTES == 32 <= 255 * 32`, so HKDF-SHA256 expand is total.
    let _ = hkdf.expand_multi_info(&info_slices, &mut *out);
    out
}

/// Heap-boxed, zeroize-on-drop hybrid `secp256k1` + `ML-KEM-768` decapsulation (secret) key.
#[derive(Clone)]
pub struct Secp256k1MlKem768SecretKey {
    /// Classical `secp256k1` decapsulation scalar.
    secp256k1: SecretKey,
    /// Zeroizing `64`-byte `ML-KEM-768` seed `d ‖ z`.
    ml_kem_seed: Zeroizing<[u8; ML_KEM_768_SEED_BYTES]>,
    /// Heap-allocated expanded FIPS 203 `ML-KEM-768` decapsulation key.
    ml_kem_dk: Box<DecapsulationKey768>,
    /// Precomputed heap-boxed hybrid encapsulation key reused during [`Self::decapsulate`].
    cached_pk: Box<Secp256k1MlKem768PublicKey>,
}

impl std::fmt::Debug for Secp256k1MlKem768SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Secp256k1MlKem768SecretKey")
            .field(&"<redacted>")
            .finish()
    }
}

impl PartialEq for Secp256k1MlKem768SecretKey {
    fn eq(&self, other: &Self) -> bool {
        self.secp256k1 == other.secp256k1
            && bool::from(
                self.ml_kem_seed
                    .as_slice()
                    .ct_eq(other.ml_kem_seed.as_slice()),
            )
    }
}

impl Eq for Secp256k1MlKem768SecretKey {}

impl Secp256k1MlKem768SecretKey {
    /// Construct a hybrid decapsulation key from a `secp256k1` [`SecretKey`] and a borrowed
    /// `64`-byte `ML-KEM-768` seed `d ‖ z`.
    pub fn from_parts(
        secp256k1: SecretKey,
        ml_kem_seed: &[u8; ML_KEM_768_SEED_BYTES],
    ) -> Result<Self> {
        let seed_zeroizing = Zeroizing::new(*ml_kem_seed);
        let mut seed_arr = MlKemSeed::from(*seed_zeroizing);
        let dk = Box::new(DecapsulationKey768::from_seed(seed_arr));
        seed_arr.zeroize();
        let ek_bytes = dk.encapsulation_key().to_bytes();
        let ml_kem_pk = MlKem768PublicKey::from_exact_u8(ek_bytes.as_slice())?;
        let cached_pk = Box::new(Secp256k1MlKem768PublicKey::new(
            secp256k1.pubkey(),
            ml_kem_pk,
        )?);
        Ok(Self {
            secp256k1,
            ml_kem_seed: seed_zeroizing,
            ml_kem_dk: dk,
            cached_pk,
        })
    }

    /// Construct from a compact `96`-byte seed `k256_scalar (32 B) ‖ mlkem768_seed (64 B)`.
    pub fn from_seed(seed: &[u8; HYBRID_KEM_SEED_BYTES]) -> Result<Self> {
        Self::from_seed_slice(seed.as_slice())
    }

    /// Construct from an exact `96`-byte seed slice.
    pub fn from_seed_slice(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != HYBRID_KEM_SEED_BYTES {
            return Err(Error::PrivateKeyBadFormat);
        }
        let (k256_raw, kem_raw) = bytes
            .split_at_checked(32)
            .ok_or(Error::PrivateKeyBadFormat)?;
        let mut k256_arr = Zeroizing::new([0u8; 32]);
        k256_arr.copy_from_slice(k256_raw);
        let mut kem_arr = Zeroizing::new([0u8; ML_KEM_768_SEED_BYTES]);
        kem_arr.copy_from_slice(kem_raw);
        let secp256k1 = SecretKey::from_bytes(*k256_arr)?;
        Self::from_parts(secp256k1, &kem_arr)
    }

    /// Generate a fresh hybrid decapsulation key from an explicit cryptographic RNG.
    pub fn random_with_rng(rng: &mut (impl RngCore + CryptoRng)) -> Result<Self> {
        Ok(Self::generate_with_rng(rng))
    }

    /// Generate a fresh hybrid decapsulation key from an explicit cryptographic RNG without a
    /// fallible re-parsing round-trip: `SecretKey::random_with_rng` always yields a valid non-zero
    /// scalar and `DecapsulationKey768::from_seed` always yields a valid FIPS 203 encapsulation
    /// key.
    pub fn generate_with_rng(rng: &mut (impl RngCore + CryptoRng)) -> Self {
        let secp256k1 = SecretKey::random_with_rng(rng);
        let mut kem_seed = Zeroizing::new([0u8; ML_KEM_768_SEED_BYTES]);
        rng.fill_bytes(&mut *kem_seed);
        let mut seed_arr = MlKemSeed::from(*kem_seed);
        let dk = Box::new(DecapsulationKey768::from_seed(seed_arr));
        seed_arr.zeroize();
        let parsed_ek = Box::new(dk.encapsulation_key().clone());
        let ek_bytes: [u8; ML_KEM_768_PUBLIC_KEY_BYTES] = dk.encapsulation_key().to_bytes().into();
        let ml_kem_pk = MlKem768PublicKey::from_boxed(Box::new(ek_bytes));
        let cached_pk = Box::new(Secp256k1MlKem768PublicKey {
            secp256k1: secp256k1.pubkey(),
            ml_kem_768: ml_kem_pk,
            parsed_ek,
        });
        Self {
            secp256k1,
            ml_kem_seed: kem_seed,
            ml_kem_dk: dk,
            cached_pk,
        }
    }

    /// Generate a fresh hybrid decapsulation key using [`SystemEntropy`].
    pub fn random() -> Result<Self> {
        Self::random_with_rng(&mut SystemEntropy)
    }

    /// Export a zeroizing `96`-byte seed `k256_scalar (32 B) ‖ mlkem768_seed (64 B)`.
    pub fn to_seed(&self) -> Zeroizing<[u8; HYBRID_KEM_SEED_BYTES]> {
        let mut out = Zeroizing::new([0u8; HYBRID_KEM_SEED_BYTES]);
        let k256_bytes = self.secp256k1.ser();
        if let Some(prefix) = out.get_mut(..32) {
            prefix.copy_from_slice(&*k256_bytes);
        }
        if let Some(suffix) = out.get_mut(32..) {
            suffix.copy_from_slice(&*self.ml_kem_seed);
        }
        out
    }

    /// Return the `64`-byte `ML-KEM-768` seed `d ‖ z`.
    pub fn ml_kem_seed(&self) -> Zeroizing<[u8; ML_KEM_768_SEED_BYTES]> {
        self.ml_kem_seed.clone()
    }

    /// Borrow the classical `secp256k1` secret key.
    pub const fn secp256k1(&self) -> &SecretKey {
        &self.secp256k1
    }

    /// Borrow the cached [`Secp256k1MlKem768PublicKey`].
    pub fn public_key_ref(&self) -> &Secp256k1MlKem768PublicKey {
        &self.cached_pk
    }

    /// Compute the `32`-byte commitment digest of this secret key's public encapsulation key.
    pub fn commitment_digest(&self) -> [u8; 32] {
        self.cached_pk.commitment_digest()
    }

    /// Return a clone of the cached [`Secp256k1MlKem768PublicKey`].
    pub fn public_key(&self) -> Result<Secp256k1MlKem768PublicKey> {
        Ok((*self.cached_pk).clone())
    }

    /// Decapsulate `ciphertext` under `domain`, returning the `32`-byte hybrid shared secret.
    ///
    /// Invalid `ML-KEM-768` ciphertexts trigger FIPS 203 constant-time implicit rejection (`J(z ‖ c)`),
    /// yielding a pseudorandom key unrelated to the sender's shared secret without leaking timing.
    pub fn decapsulate(
        &self,
        domain: &[u8],
        ciphertext: &Secp256k1MlKem768Ciphertext,
    ) -> Result<Zeroizing<[u8; HYBRID_KEM_SHARED_SECRET_BYTES]>> {
        let ephem_point = NonIdentityPoint::<Secp256k1>::try_from(ciphertext.secp256k1_ephemeral)?;
        let sk_scalar = NonZeroScalar::from_secret_key(&self.secp256k1);
        let ss_k256 = ephem_point.shared_secret(&sk_scalar);

        let ct_arr =
            MlKemCiphertext::<MlKem768>::try_from(ciphertext.ml_kem_768.as_bytes().as_slice())
                .map_err(|_| Error::PublicKeyBadFormat)?;
        let ss_kem_raw = self.ml_kem_dk.decapsulate(&ct_arr);
        let mut ss_kem = Zeroizing::new([0u8; 32]);
        ss_kem.copy_from_slice(ss_kem_raw.as_slice());

        Ok(combine_shared_secrets(
            domain,
            &ss_k256,
            &ss_kem,
            &self.cached_pk,
            ciphertext,
        ))
    }
}
