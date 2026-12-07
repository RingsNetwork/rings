//! Hybrid `secp256k1` + `ML-DSA-44` session signature scheme (`Secp256k1MlDsa44`).
//!
//! Basis & Security Law (Conjunctive Soundness):
//! - Public key is `(secp256k1: PublicKey<33>, ml_dsa_44: MlDsa44PublicKey)` (`1,345` canonical
//!   bytes), validated on construction so `secp256k1` is a valid non-identity curve point.
//! - Signature is `sig_k256 (65 B) ‖ sig_mldsa44 (2,420 B)` (`2,485` bytes).
//! - [`Secp256k1MlDsa44PublicKey::verify`](crate::hybrid::sig::Secp256k1MlDsa44PublicKey::verify)
//!   returns `true` iff **both** the classical `secp256k1` signature over
//!   `keccak256(HYBRID_SIG_DOMAIN ‖ H(pk_hybrid) ‖ msg)` AND the post-quantum FIPS 204 `ML-DSA-44`
//!   signature over `HYBRID_SIG_DOMAIN ‖ H(pk_hybrid) ‖ msg` (with non-empty hybrid context
//!   `HYBRID_ML_DSA_CONTEXT`) verify against their respective component public keys. Binding the
//!   composite public-key digest into both halves prevents stripping or re-wrapping either component
//!   signature under a different peer half; forging a session signature requires breaking **both**
//!   ECDLP and Module-SIS/LWE (#928, #1401).

#![deny(missing_docs)]

use rand::CryptoRng;
use rand::RngCore;
use serde::Deserialize;
use serde::Serialize;
use zeroize::Zeroizing;

use crate::ecc::group::Secp256k1;
use crate::ecc::prime_order::NonIdentityPoint;
use crate::ecc::signers::secp256k1;
use crate::ecc::signers::RECOVERABLE_SIGNATURE_LEN;
use crate::ecc::SecretKey;
use crate::entropy::SystemEntropy;
use crate::error::CryptoError as Error;
use crate::error::Result;
use crate::hash::keccak256;
use crate::lattice::ml_dsa;
use crate::lattice::ml_dsa::MlDsa44PublicKey;
use crate::lattice::ml_dsa::MlDsa44SecretKey;
use crate::lattice::ml_dsa::MlDsa44VerifyingKey;
use crate::lattice::ml_dsa::ML_DSA_44_PUBLIC_KEY_BYTES;
use crate::lattice::ml_dsa::ML_DSA_44_SEED_BYTES;
use crate::lattice::ml_dsa::ML_DSA_44_SIGNATURE_BYTES;
use crate::types::PublicKey;

/// Compact seed length in bytes (`32 B` `secp256k1` scalar + `32 B` `ML-DSA-44` seed `ξ`).
pub const HYBRID_SIG_SEED_BYTES: usize = 32 + ML_DSA_44_SEED_BYTES;

/// Canonical raw public-key byte length (`33 B` SEC1 `secp256k1` + `1,312 B` `ML-DSA-44`).
pub const HYBRID_SIG_PUBLIC_KEY_BYTES: usize = 33 + ML_DSA_44_PUBLIC_KEY_BYTES;

/// Canonical hybrid signature byte length (`65 B` `secp256k1` + `2,420 B` `ML-DSA-44`).
pub const HYBRID_SIGNATURE_BYTES: usize = RECOVERABLE_SIGNATURE_LEN + ML_DSA_44_SIGNATURE_BYTES;

/// Domain-separation prefix bound into both the `secp256k1` and `ML-DSA-44` signing transcripts
/// alongside the composite public-key digest `H(pk_k256 ‖ pk_mldsa44)`.
const HYBRID_SIG_DOMAIN: &[u8] = b"rings-core:hybrid-sig:secp256k1-mldsa44:v2\0";

/// Non-empty FIPS 204 context string for the `ML-DSA-44` half of a composite hybrid signature,
/// separating it from standalone `ML-DSA-44` account signatures (`ctx = b""`).
const HYBRID_ML_DSA_CONTEXT: &[u8] = b"rings-core:hybrid-sig:secp256k1-mldsa44:v2";

/// Compute the `32`-byte `Keccak-256` digest of the canonical `1,345`-byte composite public key
/// `secp256k1 (33 B) ‖ ml_dsa_44 (1,312 B)`.
fn composite_pubkey_digest(secp256k1: &PublicKey<33>, ml_dsa_44: &MlDsa44PublicKey) -> [u8; 32] {
    let mut buf = Vec::with_capacity(HYBRID_SIG_PUBLIC_KEY_BYTES);
    buf.extend_from_slice(&secp256k1.0);
    buf.extend_from_slice(ml_dsa_44.as_bytes());
    keccak256(&buf)
}

/// Construct the bound composite signing transcript `HYBRID_SIG_DOMAIN ‖ pk_digest ‖ msg`.
fn composite_signing_transcript(pk_digest: &[u8; 32], msg: &[u8]) -> Vec<u8> {
    let mut transcript = Vec::with_capacity(HYBRID_SIG_DOMAIN.len() + 32 + msg.len());
    transcript.extend_from_slice(HYBRID_SIG_DOMAIN);
    transcript.extend_from_slice(pk_digest);
    transcript.extend_from_slice(msg);
    transcript
}

/// Heap-boxed pre-decoded verification state for [`Secp256k1MlDsa44PublicKey`].
#[derive(Clone)]
struct ParsedHybridVerifier {
    /// Pre-decoded `ML-DSA-44` verifying key (`Â` and `tr` expanded once).
    vk: MlDsa44VerifyingKey,
    /// Precomputed `Keccak-256` digest over `secp256k1 (33 B) ‖ ml_dsa_44 (1,312 B)`.
    pubkey_digest: [u8; 32],
}

/// Validated hybrid `secp256k1` + `ML-DSA-44` verification key (`1,345` raw bytes; heap-backed).
#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "UncheckedHybridSigPublicKey")]
pub struct Secp256k1MlDsa44PublicKey {
    /// Classical SEC1 compressed `secp256k1` public key (`33` bytes).
    secp256k1: PublicKey<33>,
    /// Post-quantum FIPS 204 `ML-DSA-44` public key (`1,312` bytes, heap-boxed).
    ml_dsa_44: MlDsa44PublicKey,
    /// Pre-decoded heap-boxed `ML-DSA-44` verifying key and composite public-key digest.
    #[serde(skip)]
    parsed: Box<ParsedHybridVerifier>,
}

impl std::fmt::Debug for Secp256k1MlDsa44PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secp256k1MlDsa44PublicKey")
            .field("secp256k1", &self.secp256k1)
            .field("ml_dsa_44", &self.ml_dsa_44)
            .finish()
    }
}

impl PartialEq for Secp256k1MlDsa44PublicKey {
    fn eq(&self, other: &Self) -> bool {
        self.secp256k1 == other.secp256k1 && self.ml_dsa_44 == other.ml_dsa_44
    }
}

impl Eq for Secp256k1MlDsa44PublicKey {}

/// Raw deserialization mirror validated by [`Secp256k1MlDsa44PublicKey::new`].
#[derive(Deserialize)]
#[serde(rename = "Secp256k1MlDsa44PublicKey")]
struct UncheckedHybridSigPublicKey {
    /// Raw SEC1 `secp256k1` public key candidate.
    secp256k1: PublicKey<33>,
    /// Raw `ML-DSA-44` public key candidate.
    ml_dsa_44: MlDsa44PublicKey,
}

impl TryFrom<UncheckedHybridSigPublicKey> for Secp256k1MlDsa44PublicKey {
    type Error = Error;

    fn try_from(raw: UncheckedHybridSigPublicKey) -> Result<Self> {
        Self::new(raw.secp256k1, raw.ml_dsa_44)
    }
}

impl Secp256k1MlDsa44PublicKey {
    /// Construct a validated hybrid verification key after checking that `secp256k1` decodes to a
    /// non-identity SEC1 compressed `secp256k1` curve point and pre-decoding `ml_dsa_44`.
    pub fn new(secp256k1: PublicKey<33>, ml_dsa_44: MlDsa44PublicKey) -> Result<Self> {
        let _ = NonIdentityPoint::<Secp256k1>::try_from(secp256k1)?;
        let vk = *ml_dsa::decode_verifying_key(&ml_dsa_44)?;
        let pubkey_digest = composite_pubkey_digest(&secp256k1, &ml_dsa_44);
        Ok(Self {
            secp256k1,
            ml_dsa_44,
            parsed: Box::new(ParsedHybridVerifier { vk, pubkey_digest }),
        })
    }

    /// Parse a hybrid verification key from its canonical `1,345`-byte concatenation
    /// `secp256k1 (33 B) ‖ ml_dsa_44 (1,312 B)`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let (k256_bytes, mldsa_bytes) = bytes
            .split_at_checked(33)
            .ok_or(Error::PublicKeyBadFormat)?;
        let secp256k1 = PublicKey::<33>::from_exact_u8(k256_bytes)?;
        let ml_dsa_44 = MlDsa44PublicKey::from_exact_u8(mldsa_bytes)?;
        Self::new(secp256k1, ml_dsa_44)
    }

    /// Encode the canonical `1,345`-byte concatenation `secp256k1 (33 B) ‖ ml_dsa_44 (1,312 B)`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HYBRID_SIG_PUBLIC_KEY_BYTES);
        out.extend_from_slice(&self.secp256k1.0);
        out.extend_from_slice(self.ml_dsa_44.as_bytes());
        out
    }

    /// Return the classical `secp256k1` component public key.
    pub const fn secp256k1(&self) -> PublicKey<33> {
        self.secp256k1
    }

    /// Borrow the post-quantum `ML-DSA-44` component public key.
    pub const fn ml_dsa_44(&self) -> &MlDsa44PublicKey {
        &self.ml_dsa_44
    }

    /// Verify a `2,485`-byte bound composite hybrid signature over `msg`.
    ///
    /// Law (Conjunctive Bound Soundness): returns `true` iff `sig` has exact length
    /// [`HYBRID_SIGNATURE_BYTES`] and **both** `secp256k1` and `ML-DSA-44` (under
    /// `HYBRID_ML_DSA_CONTEXT`) verify over `HYBRID_SIG_DOMAIN ‖ H(pk_hybrid) ‖ msg`.
    pub fn verify(&self, msg: &[u8], sig: &[u8]) -> bool {
        if sig.len() != HYBRID_SIGNATURE_BYTES {
            return false;
        }
        let Some((k256_sig, mldsa_sig)) = sig.split_at_checked(RECOVERABLE_SIGNATURE_LEN) else {
            return false;
        };
        let transcript = composite_signing_transcript(&self.parsed.pubkey_digest, msg);
        secp256k1::verify(&transcript, &self.secp256k1.address(), k256_sig)
            && ml_dsa::verify_decoded_with_context(
                &transcript,
                HYBRID_ML_DSA_CONTEXT,
                mldsa_sig,
                &self.parsed.vk,
            )
    }
}

/// Heap-backed, zeroize-on-drop hybrid `secp256k1` + `ML-DSA-44` signing key.
#[derive(Clone, PartialEq, Eq)]
pub struct Secp256k1MlDsa44SecretKey {
    /// Classical `secp256k1` secret key.
    secp256k1: SecretKey,
    /// Post-quantum `ML-DSA-44` secret key.
    ml_dsa_44: MlDsa44SecretKey,
}

impl std::fmt::Debug for Secp256k1MlDsa44SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Secp256k1MlDsa44SecretKey")
            .field(&"<redacted>")
            .finish()
    }
}

impl Secp256k1MlDsa44SecretKey {
    /// Construct from component secret keys.
    pub const fn from_parts(secp256k1: SecretKey, ml_dsa_44: MlDsa44SecretKey) -> Self {
        Self {
            secp256k1,
            ml_dsa_44,
        }
    }

    /// Construct from a borrowed `64`-byte seed `k256_scalar (32 B) ‖ mldsa44_seed (32 B)`.
    pub fn from_seed(seed: &[u8; HYBRID_SIG_SEED_BYTES]) -> Result<Self> {
        Self::from_seed_slice(seed.as_slice())
    }

    /// Construct from an exact `64`-byte seed slice.
    pub fn from_seed_slice(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != HYBRID_SIG_SEED_BYTES {
            return Err(Error::PrivateKeyBadFormat);
        }
        let (k256_raw, mldsa_raw) = bytes
            .split_at_checked(32)
            .ok_or(Error::PrivateKeyBadFormat)?;
        let mut k256_arr = Zeroizing::new([0u8; 32]);
        k256_arr.copy_from_slice(k256_raw);
        let secp256k1 = SecretKey::from_bytes(*k256_arr)?;
        let ml_dsa_44 = MlDsa44SecretKey::from_seed_slice(mldsa_raw)?;
        Ok(Self {
            secp256k1,
            ml_dsa_44,
        })
    }

    /// Generate a fresh hybrid signing key from an explicit cryptographic RNG.
    pub fn random_with_rng(rng: &mut (impl RngCore + CryptoRng)) -> Self {
        let secp256k1 = SecretKey::random_with_rng(rng);
        let ml_dsa_44 = MlDsa44SecretKey::random_with_rng(rng);
        Self {
            secp256k1,
            ml_dsa_44,
        }
    }

    /// Generate a fresh hybrid signing key using [`SystemEntropy`].
    pub fn random() -> Self {
        Self::random_with_rng(&mut SystemEntropy)
    }

    /// Export a zeroizing `64`-byte compact seed `k256_scalar (32 B) ‖ mldsa44_seed (32 B)`.
    pub fn to_seed(&self) -> Zeroizing<[u8; HYBRID_SIG_SEED_BYTES]> {
        let mut out = Zeroizing::new([0u8; HYBRID_SIG_SEED_BYTES]);
        let k256_bytes = self.secp256k1.ser();
        let mldsa_seed = self.ml_dsa_44.to_seed();
        if let Some(prefix) = out.get_mut(..32) {
            prefix.copy_from_slice(&*k256_bytes);
        }
        if let Some(suffix) = out.get_mut(32..) {
            suffix.copy_from_slice(&*mldsa_seed);
        }
        out
    }

    /// Borrow the classical `secp256k1` secret key.
    pub const fn secp256k1(&self) -> &SecretKey {
        &self.secp256k1
    }

    /// Borrow the post-quantum `ML-DSA-44` secret key.
    pub const fn ml_dsa_44(&self) -> &MlDsa44SecretKey {
        &self.ml_dsa_44
    }

    /// Derive the validated hybrid public key.
    pub fn public_key(&self) -> Result<Secp256k1MlDsa44PublicKey> {
        Secp256k1MlDsa44PublicKey::new(self.secp256k1.pubkey(), self.ml_dsa_44.public_key()?)
    }

    /// Sign `msg` as a bound composite signature over `HYBRID_SIG_DOMAIN ‖ H(pk_hybrid) ‖ msg`
    /// with both `secp256k1` (RFC 6979) and hedged `ML-DSA-44` (under `HYBRID_ML_DSA_CONTEXT`)
    /// using `rng`, returning the `2,485`-byte signature on the heap.
    pub fn sign_with_rng(
        &self,
        msg: &[u8],
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<Box<[u8; HYBRID_SIGNATURE_BYTES]>> {
        let pk_digest =
            composite_pubkey_digest(&self.secp256k1.pubkey(), &self.ml_dsa_44.public_key()?);
        let transcript = composite_signing_transcript(&pk_digest, msg);
        let k256_sig = secp256k1::sign(&self.secp256k1, &keccak256(&transcript))?;
        let mldsa_sig =
            self.ml_dsa_44
                .sign_with_context_and_rng(&transcript, HYBRID_ML_DSA_CONTEXT, rng)?;
        concat_hybrid_sig(&k256_sig, &mldsa_sig)
    }

    /// Sign `msg` using [`SystemEntropy`].
    pub fn sign(&self, msg: &[u8]) -> Result<Box<[u8; HYBRID_SIGNATURE_BYTES]>> {
        self.sign_with_rng(msg, &mut SystemEntropy)
    }

    /// Sign `msg` deterministically as a bound composite signature over
    /// `HYBRID_SIG_DOMAIN ‖ H(pk_hybrid) ‖ msg` with both `secp256k1` and deterministic `ML-DSA-44`
    /// (under `HYBRID_ML_DSA_CONTEXT`).
    pub fn sign_deterministic(&self, msg: &[u8]) -> Result<Box<[u8; HYBRID_SIGNATURE_BYTES]>> {
        let pk_digest =
            composite_pubkey_digest(&self.secp256k1.pubkey(), &self.ml_dsa_44.public_key()?);
        let transcript = composite_signing_transcript(&pk_digest, msg);
        let k256_sig = secp256k1::sign(&self.secp256k1, &keccak256(&transcript))?;
        let mldsa_sig = self
            .ml_dsa_44
            .sign_deterministic_with_context(&transcript, HYBRID_ML_DSA_CONTEXT)?;
        concat_hybrid_sig(&k256_sig, &mldsa_sig)
    }
}

/// Concatenate the `65`-byte `secp256k1` and `2,420`-byte `ML-DSA-44` halves onto the heap.
fn concat_hybrid_sig(
    k256_sig: &[u8; RECOVERABLE_SIGNATURE_LEN],
    mldsa_sig: &[u8; ML_DSA_44_SIGNATURE_BYTES],
) -> Result<Box<[u8; HYBRID_SIGNATURE_BYTES]>> {
    let mut vec = Vec::with_capacity(HYBRID_SIGNATURE_BYTES);
    vec.extend_from_slice(k256_sig);
    vec.extend_from_slice(mldsa_sig);
    vec.into_boxed_slice()
        .try_into()
        .map_err(|_| Error::VerifySignatureFailed)
}
