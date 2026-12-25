//! Post-quantum hybrid session seed derivation, commitment helpers, and unified type aliases
//! (`#928`, `#1401`, `#1410`).
//!
//! [`Delegation`](crate::delegation::Delegation),
//! [`DelegateeKey`](crate::delegation::DelegateeKey), and
//! [`DelegationBuilder`](crate::delegation::DelegationBuilder) are unified onto
//! hybrid `Secp256k1MlDsa44` session signatures (`1,345 B` public key, `2,485 B` signature) and
//! `Secp256k1MlKem768` session KEM (`32 B` `Keccak-256` commitment inside
//! [`Delegation`](crate::delegation::Delegation))
//! backed by a compact `128`-byte private seed. [`HybridDelegation`], [`HybridDelegateeKey`], and
//! [`HybridDelegationBuilder`] remain exported as canonical type aliases.

#![deny(missing_docs)]

use hkdf::Hkdf;
use rings_crypto::ecc::keccak256;
use rings_crypto::ecc::PublicKeyAddress;
use rings_crypto::ecc::SecretKey;
use rings_crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use rings_crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use rings_crypto::hybrid::kem::ML_KEM_768_SEED_BYTES;
use rings_crypto::hybrid::sig::Secp256k1MlDsa44PublicKey;
use rings_crypto::hybrid::sig::Secp256k1MlDsa44SecretKey;
use rings_crypto::lattice::ml_dsa::MlDsa44SecretKey;
use rings_crypto::lattice::ml_dsa::ML_DSA_44_SEED_BYTES;
use serde::Deserialize;
use serde::Serialize;
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::did::Did;
use crate::error::Error;
use crate::error::Result;

/// Unified post-quantum hybrid delegation alias (`#1410`).
pub type HybridDelegation = super::Delegation;

/// Unified post-quantum hybrid delegatee key alias (`#1410`).
pub type HybridDelegateeKey = super::DelegateeKey;

/// Unified post-quantum hybrid delegation builder alias (`#1410`).
pub type HybridDelegationBuilder = super::DelegationBuilder;

/// Classical master seed byte length inside [`super::DelegateeKey`] (`32` bytes).
pub(super) const CLASSICAL_MASTER_SEED_BYTES: usize = 32;

/// Compact seed length in bytes for [`super::DelegateeKey`] (`32 B` classical master seed +
/// `32 B` `ML-DSA-44` `ξ` + `64 B` `ML-KEM-768` `d ‖ z` = `128` bytes).
pub const HYBRID_DELEGATEE_SEED_BYTES: usize =
    CLASSICAL_MASTER_SEED_BYTES + ML_DSA_44_SEED_BYTES + ML_KEM_768_SEED_BYTES;

/// Domain-separation prefix for the `256`-bit session-keys commitment signed inside
/// `rings-delegation-v2`.
const SESSION_KEYS_DIGEST_DOMAIN: &[u8] = b"rings-session-keys-v2\0";

/// Domain-separation prefix for deriving the `20`-byte `delegatee_did` from
/// [`compute_session_keys_digest`].
const DELEGATEE_DID_DOMAIN: &[u8] = b"rings-delegatee-did-v2\0";

/// `HKDF-SHA256` salt separating `DelegateeKey` classical subkey derivation.
const DELEGATEE_K256_KDF_SALT: &[u8] = b"rings-core:hybrid-delegatee:k256-kdf:v1";

/// `HKDF-SHA256` info label deriving the session ECDSA signing `secp256k1` scalar.
pub(super) const DELEGATEE_K256_SIGNING_INFO: &[u8] = b"secp256k1-session-signing\0";

/// `HKDF-SHA256` info label deriving the session ECDH KEM `secp256k1` scalar.
pub(super) const DELEGATEE_K256_KEM_INFO: &[u8] = b"secp256k1-session-kem\0";

/// Compute the canonical 20-byte `delegatee_did` committing to the full hybrid session identity
/// `(signing_pubkey, kem_digest)` via domain-separated `Keccak-256` over
/// [`compute_session_keys_digest`].
pub fn compute_delegatee_did(
    signing_pubkey: &Secp256k1MlDsa44PublicKey,
    kem_digest: &[u8; 32],
) -> Did {
    let session_digest = compute_session_keys_digest(signing_pubkey, kem_digest);
    let mut transcript = Vec::with_capacity(DELEGATEE_DID_DOMAIN.len() + session_digest.len());
    transcript.extend_from_slice(DELEGATEE_DID_DOMAIN);
    transcript.extend_from_slice(&session_digest);
    let hash = keccak256(&transcript);
    let [b0, b1, b2, b3, b4, b5, b6, b7, b8, b9, b10, b11, b12, b13, b14, b15, b16, b17, b18, b19, ..] =
        hash;
    Did::from(PublicKeyAddress::from([
        b0, b1, b2, b3, b4, b5, b6, b7, b8, b9, b10, b11, b12, b13, b14, b15, b16, b17, b18, b19,
    ]))
}

/// Compute the canonical 20-byte `delegatee_did` from explicit hybrid signing and KEM public keys.
pub fn hybrid_delegatee_did(
    signing_pubkey: &Secp256k1MlDsa44PublicKey,
    kem_pubkey: &Secp256k1MlKem768PublicKey,
) -> Did {
    compute_delegatee_did(signing_pubkey, &kem_pubkey.commitment_digest())
}

/// Compute the canonical `32`-byte (`256`-bit) `Keccak-256` commitment over both
/// `signing_pubkey` (`1,345 B`) and `kem_digest` (`32 B`) signed directly inside
/// `rings-delegation-v2`.
pub fn compute_session_keys_digest(
    signing_pubkey: &Secp256k1MlDsa44PublicKey,
    kem_digest: &[u8; 32],
) -> [u8; 32] {
    let sig_bytes = signing_pubkey.to_bytes();
    let mut transcript =
        Vec::with_capacity(SESSION_KEYS_DIGEST_DOMAIN.len() + sig_bytes.len() + 32);
    transcript.extend_from_slice(SESSION_KEYS_DIGEST_DOMAIN);
    transcript.extend_from_slice(&sig_bytes);
    transcript.extend_from_slice(kem_digest);
    keccak256(&transcript)
}

/// Derive a domain-separated non-zero `secp256k1` [`SecretKey`] from `classical_seed` and `label`,
/// optionally avoiding `forbidden` to enforce strict ECDSA/ECDH scalar separation.
pub(super) fn derive_delegatee_k256_subkey(
    classical_seed: &[u8; CLASSICAL_MASTER_SEED_BYTES],
    label: &[u8],
    forbidden: Option<&SecretKey>,
) -> Result<SecretKey> {
    let hkdf = Hkdf::<Sha256>::new(Some(DELEGATEE_K256_KDF_SALT), classical_seed);
    let mut candidate = Zeroizing::new([0u8; 32]);
    for counter in 0u8..=u8::MAX {
        let counter_slice = [counter];
        let _ = hkdf.expand_multi_info(&[label, &counter_slice], &mut *candidate);
        if let Ok(secret) = SecretKey::from_bytes(*candidate) {
            if forbidden != Some(&secret) {
                return Ok(secret);
            }
        }
    }
    Err(Error::Crypto(
        rings_crypto::error::CryptoError::PrivateKeyBadFormat,
    ))
}

/// Expanded secret components derived from a `128`-byte compact delegatee seed.
pub(super) type ExpandedDelegateeSecrets = (
    Zeroizing<[u8; CLASSICAL_MASTER_SEED_BYTES]>,
    Secp256k1MlDsa44SecretKey,
    Secp256k1MlKem768SecretKey,
);

/// Expand a `128`-byte compact seed into domain-separated signing and KEM secret keys.
pub(super) fn expand_seed_128(
    seed: &[u8; HYBRID_DELEGATEE_SEED_BYTES],
) -> Result<ExpandedDelegateeSecrets> {
    let mut classical_seed = Zeroizing::new([0u8; CLASSICAL_MASTER_SEED_BYTES]);
    let mut mldsa_arr = Zeroizing::new([0u8; ML_DSA_44_SEED_BYTES]);
    let mut mlkem_arr = Zeroizing::new([0u8; ML_KEM_768_SEED_BYTES]);
    if let Some(slice) = seed.get(..32) {
        classical_seed.copy_from_slice(slice);
    }
    if let Some(slice) = seed.get(32..64) {
        mldsa_arr.copy_from_slice(slice);
    }
    if let Some(slice) = seed.get(64..128) {
        mlkem_arr.copy_from_slice(slice);
    }
    let k256_sig_sk =
        derive_delegatee_k256_subkey(&classical_seed, DELEGATEE_K256_SIGNING_INFO, None)?;
    let k256_kem_sk =
        derive_delegatee_k256_subkey(&classical_seed, DELEGATEE_K256_KEM_INFO, Some(&k256_sig_sk))?;
    let mldsa_sk = MlDsa44SecretKey::from_seed(&mldsa_arr);
    let signing_secret = Secp256k1MlDsa44SecretKey::from_parts(k256_sig_sk, mldsa_sk);
    let kem_secret = Secp256k1MlKem768SecretKey::from_parts(k256_kem_sk, &mlkem_arr)?;
    Ok((classical_seed, signing_secret, kem_secret))
}

/// Compact `128`-byte seed wrapper for serializing [`super::DelegateeKey`] secrets.
pub(super) struct Seed128Codec(pub(super) Zeroizing<[u8; HYBRID_DELEGATEE_SEED_BYTES]>);

impl Serialize for Seed128Codec {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where S: serde::Serializer {
        if serializer.is_human_readable() {
            let hex_str = Zeroizing::new(hex::encode(self.0.as_slice()));
            serializer.serialize_str(&hex_str)
        } else {
            serializer.serialize_bytes(self.0.as_slice())
        }
    }
}

impl<'de> Deserialize<'de> for Seed128Codec {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where D: serde::Deserializer<'de> {
        /// Serde visitor for decoding a `128`-byte hybrid delegatee seed.
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = Seed128Codec;

            fn expecting(&self, formatter: &mut core::fmt::Formatter) -> core::fmt::Result {
                write!(
                    formatter,
                    "a 256-character hex string or {HYBRID_DELEGATEE_SEED_BYTES} seed bytes"
                )
            }

            fn visit_str<E: serde::de::Error>(
                self,
                value: &str,
            ) -> std::result::Result<Self::Value, E> {
                let trimmed = value
                    .strip_prefix("0x")
                    .or_else(|| value.strip_prefix("0X"))
                    .unwrap_or(value);
                let raw = Zeroizing::new(hex::decode(trimmed).map_err(E::custom)?);
                self.visit_bytes(&raw)
            }

            fn visit_bytes<E: serde::de::Error>(
                self,
                value: &[u8],
            ) -> std::result::Result<Self::Value, E> {
                if value.len() != HYBRID_DELEGATEE_SEED_BYTES {
                    return Err(E::custom(Error::Crypto(
                        rings_crypto::error::CryptoError::PrivateKeyBadFormat,
                    )));
                }
                let mut out = Zeroizing::new([0u8; HYBRID_DELEGATEE_SEED_BYTES]);
                out.copy_from_slice(value);
                Ok(Seed128Codec(out))
            }

            fn visit_byte_buf<E: serde::de::Error>(
                self,
                value: Vec<u8>,
            ) -> std::result::Result<Self::Value, E> {
                let raw = Zeroizing::new(value);
                self.visit_bytes(&raw)
            }
        }
        if deserializer.is_human_readable() {
            deserializer.deserialize_str(Visitor)
        } else {
            deserializer.deserialize_bytes(Visitor)
        }
    }
}
