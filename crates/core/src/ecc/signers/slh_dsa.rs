//! NIST FIPS 205 Stateless Hash-Based Digital Signature Standard (`SLH-DSA-SHA2-128s`).
//!
//! Security & memory invariants:
//! - Relies exclusively on SHA-256 preimage / second-preimage / PRF properties (zero lattice or
//!   number-theoretic assumptions), suited for cold root `Account` identities and long-lived
//!   non-repudiable evidence (#928 F4/F5, #1401).
//! - Both the 64-byte private key (`ZeroizeOnDrop`) and 7,856-byte signatures are heap-allocated
//!   (`Box`) so verification and signing never stage multi-kilobyte buffers on `wasm32`'s `1 MiB`
//!   linear stack.

#![deny(missing_docs)]

use fips205::slh_dsa_sha2_128s;
use fips205::traits::SerDes;
use fips205::traits::Signer;
use fips205::traits::Verifier;
use rand::CryptoRng;
use rand::RngCore;
use serde::Deserialize;
use serde::Serialize;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::ecc::PublicKey;
use crate::error::Error;
use crate::error::Result;
use crate::utils::SystemEntropy;

/// Private key byte length for `SLH-DSA-SHA2-128s` (`SK.seed ‖ SK.prf ‖ PK.seed ‖ PK.root`).
pub const SLH_DSA_SHA2_128S_SECRET_KEY_BYTES: usize = slh_dsa_sha2_128s::SK_LEN;

/// Public key byte length for `SLH-DSA-SHA2-128s` (`PK.seed ‖ PK.root`, 32 bytes).
pub const SLH_DSA_SHA2_128S_PUBLIC_KEY_BYTES: usize = slh_dsa_sha2_128s::PK_LEN;

/// Signature byte length for `SLH-DSA-SHA2-128s` (`7,856` bytes).
pub const SLH_DSA_SHA2_128S_SIGNATURE_BYTES: usize = slh_dsa_sha2_128s::SIG_LEN;

/// `32`-byte `SLH-DSA-SHA2-128s` public key.
pub type SlhDsa128sPublicKey = PublicKey<SLH_DSA_SHA2_128S_PUBLIC_KEY_BYTES>;

/// Heap-boxed, zeroize-on-drop `SLH-DSA-SHA2-128s` signing key (`64` bytes canonical form).
#[derive(Clone)]
pub struct SlhDsa128sSecretKey {
    /// Heap-allocated FIPS 205 private key (`ZeroizeOnDrop`).
    inner: Box<slh_dsa_sha2_128s::PrivateKey>,
}

impl std::fmt::Debug for SlhDsa128sSecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SlhDsa128sSecretKey")
            .field(&"<redacted>")
            .finish()
    }
}

impl PartialEq for SlhDsa128sSecretKey {
    fn eq(&self, other: &Self) -> bool {
        let lhs = Zeroizing::new(self.inner.clone().into_bytes());
        let rhs = Zeroizing::new(other.inner.clone().into_bytes());
        bool::from(lhs.as_slice().ct_eq(rhs.as_slice()))
    }
}

impl Eq for SlhDsa128sSecretKey {}

impl SlhDsa128sSecretKey {
    /// Construct an `SLH-DSA-SHA2-128s` secret key from its canonical 64-byte encoding.
    pub fn from_bytes(bytes: [u8; SLH_DSA_SHA2_128S_SECRET_KEY_BYTES]) -> Result<Self> {
        let wrapped = Zeroizing::new(bytes);
        let sk = slh_dsa_sha2_128s::PrivateKey::try_from_bytes(*wrapped)
            .map_err(|_| Error::PrivateKeyBadFormat)?;
        Ok(Self {
            inner: Box::new(sk),
        })
    }

    /// Construct an `SLH-DSA-SHA2-128s` secret key from a 64-byte slice.
    pub fn from_slice(bytes: &[u8]) -> Result<Self> {
        let arr: [u8; SLH_DSA_SHA2_128S_SECRET_KEY_BYTES] =
            bytes.try_into().map_err(|_| Error::PrivateKeyBadFormat)?;
        Self::from_bytes(arr)
    }

    /// Generate a fresh `SLH-DSA-SHA2-128s` signing key from an explicit cryptographic RNG.
    pub fn random_with_rng(rng: &mut (impl RngCore + CryptoRng)) -> Result<Self> {
        let (_pk, sk) =
            slh_dsa_sha2_128s::try_keygen_with_rng(rng).map_err(|_| Error::PrivateKeyBadFormat)?;
        Ok(Self {
            inner: Box::new(sk),
        })
    }

    /// Generate a fresh `SLH-DSA-SHA2-128s` signing key using [`SystemEntropy`].
    pub fn random() -> Result<Self> {
        Self::random_with_rng(&mut SystemEntropy)
    }

    /// Export a zeroizing copy of the canonical 64-byte private key.
    pub fn to_bytes(&self) -> Zeroizing<[u8; SLH_DSA_SHA2_128S_SECRET_KEY_BYTES]> {
        Zeroizing::new(self.inner.clone().into_bytes())
    }

    /// Derive the `32`-byte [`SlhDsa128sPublicKey`].
    pub fn public_key(&self) -> SlhDsa128sPublicKey {
        PublicKey(self.inner.get_public_key().into_bytes())
    }

    /// Sign `msg` under FIPS 205 Algorithm 22 (`ctx = b""`, hedged `hedged = true`) using `rng`,
    /// returning the `7,856`-byte signature allocated on the heap.
    pub fn sign_with_rng(
        &self,
        msg: &[u8],
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<Box<[u8; SLH_DSA_SHA2_128S_SIGNATURE_BYTES]>> {
        let sig_vec = self
            .inner
            .try_sign_with_rng(rng, msg, &[], true)
            .map_err(|_| Error::VerifySignatureFailed)?
            .to_vec();
        sig_vec
            .into_boxed_slice()
            .try_into()
            .map_err(|_| Error::VerifySignatureFailed)
    }

    /// Sign `msg` under FIPS 205 Algorithm 22 (`ctx = b""`, hedged) using [`SystemEntropy`].
    pub fn sign(&self, msg: &[u8]) -> Result<Box<[u8; SLH_DSA_SHA2_128S_SIGNATURE_BYTES]>> {
        self.sign_with_rng(msg, &mut SystemEntropy)
    }

    /// Sign `msg` deterministically under FIPS 205 Algorithm 22 (`ctx = b""`, `hedged = false`).
    pub fn sign_deterministic(
        &self,
        msg: &[u8],
    ) -> Result<Box<[u8; SLH_DSA_SHA2_128S_SIGNATURE_BYTES]>> {
        let mut dummy_rng = SystemEntropy;
        let sig_vec = self
            .inner
            .try_sign_with_rng(&mut dummy_rng, msg, &[], false)
            .map_err(|_| Error::VerifySignatureFailed)?
            .to_vec();
        sig_vec
            .into_boxed_slice()
            .try_into()
            .map_err(|_| Error::VerifySignatureFailed)
    }
}

impl Serialize for SlhDsa128sSecretKey {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where S: serde::Serializer {
        let raw = self.to_bytes();
        if serializer.is_human_readable() {
            let encoded = Zeroizing::new(hex::encode(raw.as_slice()));
            serializer.serialize_str(&encoded)
        } else {
            serializer.serialize_bytes(raw.as_slice())
        }
    }
}

/// Serde visitor for deserializing [`SlhDsa128sSecretKey`].
struct SlhDsa128sSecretKeyVisitor;

impl<'de> serde::de::Visitor<'de> for SlhDsa128sSecretKeyVisitor {
    type Value = SlhDsa128sSecretKey;

    fn expecting(&self, formatter: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(
            formatter,
            "a 128-character hex string or {SLH_DSA_SHA2_128S_SECRET_KEY_BYTES} bytes for SLH-DSA-SHA2-128s"
        )
    }

    fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
    where E: serde::de::Error {
        let raw = Zeroizing::new(hex::decode(value).map_err(E::custom)?);
        SlhDsa128sSecretKey::from_slice(&raw).map_err(E::custom)
    }

    fn visit_bytes<E>(self, value: &[u8]) -> std::result::Result<Self::Value, E>
    where E: serde::de::Error {
        SlhDsa128sSecretKey::from_slice(value).map_err(E::custom)
    }
}

impl<'de> Deserialize<'de> for SlhDsa128sSecretKey {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where D: serde::Deserializer<'de> {
        if deserializer.is_human_readable() {
            deserializer.deserialize_str(SlhDsa128sSecretKeyVisitor)
        } else {
            deserializer.deserialize_bytes(SlhDsa128sSecretKeyVisitor)
        }
    }
}

/// Verify a `7,856`-byte `SLH-DSA-SHA2-128s` signature over `msg` (`ctx = b""`) against `pubkey`.
pub fn verify(msg: &[u8], sig: &[u8], pubkey: &SlhDsa128sPublicKey) -> bool {
    if sig.len() != SLH_DSA_SHA2_128S_SIGNATURE_BYTES {
        return false;
    }
    let Ok(pk) = slh_dsa_sha2_128s::PublicKey::try_from_bytes(pubkey.0) else {
        return false;
    };
    let Ok(boxed_sig): std::result::Result<Box<[u8; SLH_DSA_SHA2_128S_SIGNATURE_BYTES]>, _> =
        sig.to_vec().into_boxed_slice().try_into()
    else {
        return false;
    };
    pk.verify(msg, &boxed_sig, &[])
}
