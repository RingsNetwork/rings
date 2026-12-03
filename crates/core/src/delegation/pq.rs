//! Post-quantum hybrid session delegation (`HybridDelegation`, `HybridDelegateeKey`,
//! `HybridDelegationBuilder`).
//!
//! Basis & Security Invariants (#928, #1401):
//! 1. **Explicit Non-Recoverable Session Keys**: Lattice signatures (`ML-DSA-44`) cannot recover a
//!    public key from a signature, so [`HybridDelegation`] explicitly embeds both the hybrid
//!    signing verification key ([`Secp256k1MlDsa44PublicKey`](crate::ecc::signers::hybrid::Secp256k1MlDsa44PublicKey), `1,345` bytes) and the hybrid KEM
//!    encapsulation key ([`Secp256k1MlKem768PublicKey`](crate::ecc::kem::Secp256k1MlKem768PublicKey), `1,217` bytes).
//! 2. **Unified 20-Byte `delegatee_did` Binding**: Both session public keys are bound into the
//!    20-byte `delegatee_did`:
//!    `keccak256("rings-delegatee-v2\0" ‖ signing_pk_bytes ‖ kem_pk_bytes)[12..]`.
//!    External Web3/WebAuthn wallets (`EIP191`, `Ed25519`, `Secp256r1`, `BIP137`, `Secp256k1`,
//!    `Bls12381`) and native post-quantum roots (`MlDsa44`, `SlhDsaSha2_128s`) sign the exact same
//!    short ASCII `rings-delegation-v1\n...` transcript, locking in all session keys with zero
//!    wallet UX changes.
//! 3. **Compact `128`-Byte Seed Persistence & WASM Heap Layout**: [`HybridDelegateeKey`] serializes
//!    only its `128`-byte compact seed (`32 B` `secp256k1` scalar + `32 B` `ML-DSA-44` `ξ` + `64 B`
//!    `ML-KEM-768` `d ‖ z`) to configuration files and IndexedDB, expanding lattice matrices onto
//!    the heap (`Box` / `Zeroizing`) at load time so `wasm32`'s `1 MiB` linear stack stays small.

#![deny(missing_docs)]

use std::str::FromStr;

use rand::RngCore;
use rings_derive::wasm_export;
use serde::Deserialize;
use serde::Serialize;
use zeroize::Zeroizing;

use super::model::pack_delegation;
use super::model::pack_delegation_parts;
use super::model::DelegatorAuthorization;
use super::Account;
use super::DelegationDigest;
use crate::consts::DEFAULT_DELEGATION_TTL_MS;
use crate::consts::TS_OFFSET_TOLERANCE_MS;
use crate::dht::Did;
use crate::ecc::keccak256;
use crate::ecc::kem::Secp256k1MlKem768Ciphertext;
use crate::ecc::kem::Secp256k1MlKem768PublicKey;
use crate::ecc::kem::Secp256k1MlKem768SecretKey;
use crate::ecc::kem::HYBRID_KEM_SHARED_SECRET_BYTES;
use crate::ecc::kem::ML_KEM_768_SEED_BYTES;
use crate::ecc::keys::AccountVerifier;
use crate::ecc::keys::SigningSecretKey;
use crate::ecc::signers::hybrid::Secp256k1MlDsa44PublicKey;
use crate::ecc::signers::hybrid::Secp256k1MlDsa44SecretKey;
use crate::ecc::signers::hybrid::HYBRID_SIGNATURE_BYTES;
use crate::ecc::signers::ml_dsa::MlDsa44SecretKey;
use crate::ecc::signers::ml_dsa::ML_DSA_44_SEED_BYTES;
use crate::ecc::PublicKeyAddress;
use crate::ecc::SecretKey;
use crate::error::Error;
use crate::error::Result;
use crate::utils;
use crate::utils::SystemEntropy;

/// Compact seed length in bytes for [`HybridDelegateeKey`] (`32 B` `secp256k1` + `32 B` `ML-DSA-44`
/// + `64 B` `ML-KEM-768` = `128` bytes).
pub const HYBRID_DELEGATEE_SEED_BYTES: usize = 32 + ML_DSA_44_SEED_BYTES + ML_KEM_768_SEED_BYTES;

/// Domain-separation prefix for deriving [`hybrid_delegatee_did`].
const HYBRID_DELEGATEE_DID_DOMAIN: &[u8] = b"rings-delegatee-v2\0";

/// Compute the canonical 20-byte `delegatee_did` committing to both hybrid session public keys.
pub fn hybrid_delegatee_did(
    signing_pubkey: &Secp256k1MlDsa44PublicKey,
    kem_pubkey: &Secp256k1MlKem768PublicKey,
) -> Did {
    let sig_bytes = signing_pubkey.to_bytes();
    let kem_bytes = kem_pubkey.to_bytes();
    let mut transcript =
        Vec::with_capacity(HYBRID_DELEGATEE_DID_DOMAIN.len() + sig_bytes.len() + kem_bytes.len());
    transcript.extend_from_slice(HYBRID_DELEGATEE_DID_DOMAIN);
    transcript.extend_from_slice(&sig_bytes);
    transcript.extend_from_slice(&kem_bytes);
    let digest = keccak256(&transcript);
    let mut addr = [0u8; 20];
    if let Some(tail) = digest.get(12..) {
        addr.copy_from_slice(tail);
    }
    Did::from(PublicKeyAddress::from(addr))
}

/// A serializable post-quantum hybrid session authorization signed by an [`Account`] delegator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "UncheckedHybridDelegation")]
pub struct HybridDelegation {
    /// Derived 20-byte delegatee DID committing to both hybrid public keys.
    delegatee_did: Did,
    /// Explicit hybrid signing verification key (`1,345` bytes).
    delegatee_signing_pubkey: Secp256k1MlDsa44PublicKey,
    /// Explicit hybrid KEM encapsulation key (`1,217` bytes).
    delegatee_kem_pubkey: Secp256k1MlKem768PublicKey,
    /// Authorizing root [`Account`].
    delegator: Account,
    /// Authorized lifetime in milliseconds.
    ttl_ms: u64,
    /// Creation timestamp in Unix epoch milliseconds.
    ts_ms: u64,
    /// Signature by `delegator` over [`Self::pack`].
    delegator_signature: Vec<u8>,
}

/// Raw deserialization mirror validated by [`HybridDelegation::try_from`].
#[derive(Deserialize)]
struct UncheckedHybridDelegation {
    /// Claimed delegatee DID checked against the embedded hybrid public keys.
    delegatee_did: Did,
    /// Embedded hybrid signing public key candidate.
    delegatee_signing_pubkey: Secp256k1MlDsa44PublicKey,
    /// Embedded hybrid KEM public key candidate.
    delegatee_kem_pubkey: Secp256k1MlKem768PublicKey,
    /// Claimed authorizing [`Account`].
    delegator: Account,
    /// Claimed TTL in milliseconds.
    ttl_ms: u64,
    /// Claimed creation timestamp in milliseconds.
    ts_ms: u64,
    /// Claimed delegator signature bytes.
    delegator_signature: Vec<u8>,
}

impl TryFrom<UncheckedHybridDelegation> for HybridDelegation {
    type Error = Error;

    fn try_from(raw: UncheckedHybridDelegation) -> Result<Self> {
        Self::new(
            raw.delegatee_signing_pubkey,
            raw.delegatee_kem_pubkey,
            raw.delegator,
            raw.ttl_ms,
            raw.ts_ms,
            raw.delegator_signature,
        )
        .and_then(|delegation| {
            if delegation.delegatee_did != raw.delegatee_did {
                return Err(Error::DelegateeKeyMismatch {
                    expected: raw.delegatee_did,
                    actual: delegation.delegatee_did,
                });
            }
            Ok(delegation)
        })
    }
}

impl HybridDelegation {
    /// Construct a [`HybridDelegation`] whose `delegatee_did` is deterministically derived from
    /// `(delegatee_signing_pubkey, delegatee_kem_pubkey)`.
    pub fn new(
        delegatee_signing_pubkey: Secp256k1MlDsa44PublicKey,
        delegatee_kem_pubkey: Secp256k1MlKem768PublicKey,
        delegator: Account,
        ttl_ms: u64,
        ts_ms: u64,
        delegator_signature: Vec<u8>,
    ) -> Result<Self> {
        let delegatee_did = hybrid_delegatee_did(&delegatee_signing_pubkey, &delegatee_kem_pubkey);
        Ok(Self {
            delegatee_did,
            delegatee_signing_pubkey,
            delegatee_kem_pubkey,
            delegator,
            ttl_ms,
            ts_ms,
            delegator_signature,
        })
    }

    /// Content-addressed 20-byte digest of this entire [`HybridDelegation`].
    pub fn digest(&self) -> Result<DelegationDigest> {
        let encoded = rings_codec::serialize(self).map_err(Error::CodecSerialize)?;
        let hash = keccak256(&encoded);
        let mut bytes = [0u8; 20];
        if let Some(tail) = hash.get(12..) {
            bytes.copy_from_slice(tail);
        }
        Ok(DelegationDigest::from_bytes(bytes))
    }

    /// Pack the domain-separated ASCII delegation transcript signed by `self.delegator`.
    pub fn pack(&self) -> Vec<u8> {
        pack_delegation(&self.delegator, self.delegatee_did, self.ts_ms, self.ttl_ms).into_bytes()
    }

    /// Return the 20-byte [`Did`] derived from the hybrid delegatee public keys.
    pub const fn delegatee_did(&self) -> Did {
        self.delegatee_did
    }

    /// Borrow the explicit hybrid delegatee signing public key (`1,345` bytes).
    pub const fn delegatee_signing_pubkey(&self) -> &Secp256k1MlDsa44PublicKey {
        &self.delegatee_signing_pubkey
    }

    /// Borrow the explicit hybrid delegatee KEM public key (`1,217` bytes).
    pub const fn delegatee_kem_pubkey(&self) -> &Secp256k1MlKem768PublicKey {
        &self.delegatee_kem_pubkey
    }

    /// Borrow the authorizing [`Account`].
    pub const fn delegator(&self) -> &Account {
        &self.delegator
    }

    /// Return the [`Did`] of the authorizing [`Account`].
    pub fn delegator_did(&self) -> Did {
        self.delegator.did()
    }

    /// Return the typed [`AccountVerifier`] for the authorizing [`Account`].
    pub fn delegator_verifier(&self) -> AccountVerifier {
        self.delegator.account_verifier()
    }

    /// Creation timestamp in Unix epoch milliseconds.
    pub const fn created_at_ms(&self) -> u128 {
        self.ts_ms as u128
    }

    /// Authorized lifetime in milliseconds.
    pub const fn ttl_ms(&self) -> u64 {
        self.ttl_ms
    }

    /// Saturating expiration timestamp in Unix epoch milliseconds.
    pub const fn expires_at_ms(&self) -> u128 {
        (self.ts_ms as u128).saturating_add(self.ttl_ms as u128)
    }

    /// Return whether this delegation is not yet valid at `at_ms` beyond [`TS_OFFSET_TOLERANCE_MS`].
    pub const fn is_not_yet_valid_at(&self, at_ms: u128) -> bool {
        (self.ts_ms as u128).saturating_sub(TS_OFFSET_TOLERANCE_MS) > at_ms
    }

    /// Return whether this delegation had expired at `at_ms`.
    pub const fn is_expired_at(&self, at_ms: u128) -> bool {
        at_ms > self.expires_at_ms()
    }

    /// Check the `[ts_ms - TS_OFFSET_TOLERANCE_MS, ts_ms + ttl_ms]` validity window at `at_ms`.
    fn check_validity_window_at(&self, at_ms: u128) -> Result<()> {
        if self.is_not_yet_valid_at(at_ms) {
            return Err(Error::DelegationNotYetValid);
        }
        if self.is_expired_at(at_ms) {
            return Err(Error::DelegationExpired);
        }
        Ok(())
    }

    /// Verify that `self.delegator_signature` is valid over [`Self::pack`] and that `self.delegatee_did`
    /// matches the embedded hybrid public keys.
    pub fn verify_delegator_signature(&self) -> Result<()> {
        let expected =
            hybrid_delegatee_did(&self.delegatee_signing_pubkey, &self.delegatee_kem_pubkey);
        if self.delegatee_did != expected {
            return Err(Error::DelegateeKeyMismatch {
                expected: self.delegatee_did,
                actual: expected,
            });
        }
        let auth_bytes = self.pack();
        if !self
            .delegator
            .account_verifier()
            .verify(&auth_bytes, &self.delegator_signature)
        {
            return Err(Error::VerifySignatureFailed);
        }
        Ok(())
    }

    /// Verify delegator authorization and validity window at `at_ms`.
    pub fn verify_delegator_authorization_at(&self, at_ms: u128) -> Result<()> {
        self.check_validity_window_at(at_ms)?;
        self.verify_delegator_signature()
    }

    /// Verify delegator authorization and validity window as of now.
    pub fn verify_delegator_authorization(&self) -> Result<()> {
        self.verify_delegator_authorization_at(utils::get_epoch_ms())
    }

    /// Verify a `2,485`-byte hybrid session signature over `msg` at `at_ms` without public-key
    /// recovery.
    pub fn verify_at(&self, msg: &[u8], sig: impl AsRef<[u8]>, at_ms: u128) -> Result<()> {
        self.verify_under(msg, sig, at_ms, DelegatorAuthorization::Verify)
    }

    /// Verify a `2,485`-byte hybrid session signature over `msg` as of now.
    pub fn verify(&self, msg: &[u8], sig: impl AsRef<[u8]>) -> Result<()> {
        self.verify_at(msg, sig, utils::get_epoch_ms())
    }

    /// Verify a hybrid session signature under the caller's [`DelegatorAuthorization`] mode.
    pub(crate) fn verify_under(
        &self,
        msg: &[u8],
        sig: impl AsRef<[u8]>,
        at_ms: u128,
        authorization: DelegatorAuthorization,
    ) -> Result<()> {
        match authorization {
            DelegatorAuthorization::Verify => self.verify_delegator_authorization_at(at_ms)?,
            DelegatorAuthorization::Established => self.check_validity_window_at(at_ms)?,
        }
        if !self.delegatee_signing_pubkey.verify(msg, sig.as_ref()) {
            return Err(Error::VerifySignatureFailed);
        }
        Ok(())
    }
}

/// Compact `128`-byte seed wrapper for serializing [`HybridDelegateeKey`] secrets.
struct Seed128Codec(Zeroizing<[u8; HYBRID_DELEGATEE_SEED_BYTES]>);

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
                let raw = Zeroizing::new(hex::decode(value).map_err(E::custom)?);
                self.visit_bytes(&raw)
            }

            fn visit_bytes<E: serde::de::Error>(
                self,
                value: &[u8],
            ) -> std::result::Result<Self::Value, E> {
                if value.len() != HYBRID_DELEGATEE_SEED_BYTES {
                    return Err(E::custom(Error::PrivateKeyBadFormat));
                }
                let mut out = Zeroizing::new([0u8; HYBRID_DELEGATEE_SEED_BYTES]);
                out.copy_from_slice(value);
                Ok(Seed128Codec(out))
            }
        }
        if deserializer.is_human_readable() {
            deserializer.deserialize_str(Visitor)
        } else {
            deserializer.deserialize_bytes(Visitor)
        }
    }
}

/// Heap-boxed, verified post-quantum hybrid session signing & KEM key (`128`-byte compact seed).
///
/// Invariant: every constructed or deserialized `HybridDelegateeKey` satisfies:
/// 1. `signing_secret` and `kem_secret` derive `delegation.delegatee_signing_pubkey()` and
///    `delegation.delegatee_kem_pubkey()`,
/// 2. `delegation.delegatee_did()` equals [`hybrid_delegatee_did`] of those public keys, and
/// 3. `delegation.verify_delegator_signature()` holds.
#[wasm_export]
#[derive(Clone, PartialEq, Eq)]
pub struct HybridDelegateeKey {
    /// Heap-boxed verified [`HybridDelegation`].
    delegation: Box<HybridDelegation>,
    /// Hybrid session signing secret key.
    signing_secret: Secp256k1MlDsa44SecretKey,
    /// Hybrid session KEM decapsulation secret key.
    kem_secret: Secp256k1MlKem768SecretKey,
}

impl std::fmt::Debug for HybridDelegateeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HybridDelegateeKey")
            .field("delegation", &self.delegation)
            .field("secrets", &"<redacted>")
            .finish()
    }
}

/// Borrowing serialization view writing [`HybridDelegateeKey`] with its `128`-byte compact seed.
#[derive(Serialize)]
struct SerializedHybridDelegateeKey<'a> {
    /// Public hybrid delegation authorization.
    delegation: &'a HybridDelegation,
    /// Compact `128`-byte session private seed.
    delegatee_seed: Seed128Codec,
}

/// Raw deserialization mirror verified by [`HybridDelegateeKey::try_from_seed_and_delegation`].
#[derive(Deserialize)]
struct UnverifiedHybridDelegateeKey {
    /// Deserialized [`HybridDelegation`] candidate.
    delegation: HybridDelegation,
    /// Deserialized `128`-byte compact seed candidate.
    delegatee_seed: Seed128Codec,
}

impl Serialize for HybridDelegateeKey {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where S: serde::Serializer {
        let view = SerializedHybridDelegateeKey {
            delegation: &self.delegation,
            delegatee_seed: Seed128Codec(self.to_seed()),
        };
        view.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for HybridDelegateeKey {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where D: serde::Deserializer<'de> {
        let raw = UnverifiedHybridDelegateeKey::deserialize(deserializer)?;
        Self::try_from_seed_and_delegation(*raw.delegatee_seed.0, raw.delegation)
            .map_err(serde::de::Error::custom)
    }
}

impl FromStr for HybridDelegateeKey {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let raw = crate::base58_check::decode(s).map_err(|_| Error::Decode)?;
        serde_json::from_slice(&raw).map_err(Error::Deserialize)
    }
}

/// Expand a `128`-byte compact seed into `(Secp256k1MlDsa44SecretKey, Secp256k1MlKem768SecretKey)`.
fn expand_seed_128(
    seed: &[u8; HYBRID_DELEGATEE_SEED_BYTES],
) -> Result<(Secp256k1MlDsa44SecretKey, Secp256k1MlKem768SecretKey)> {
    let mut k256_arr = Zeroizing::new([0u8; 32]);
    let mut mldsa_arr = Zeroizing::new([0u8; ML_DSA_44_SEED_BYTES]);
    let mut mlkem_arr = Zeroizing::new([0u8; ML_KEM_768_SEED_BYTES]);
    if let Some(slice) = seed.get(..32) {
        k256_arr.copy_from_slice(slice);
    }
    if let Some(slice) = seed.get(32..64) {
        mldsa_arr.copy_from_slice(slice);
    }
    if let Some(slice) = seed.get(64..128) {
        mlkem_arr.copy_from_slice(slice);
    }
    let k256_sk = SecretKey::from_bytes(*k256_arr)?;
    let mldsa_sk = MlDsa44SecretKey::from_seed(*mldsa_arr);
    let signing_secret = Secp256k1MlDsa44SecretKey::from_parts(k256_sk.clone(), mldsa_sk);
    let kem_secret = Secp256k1MlKem768SecretKey::from_parts(k256_sk, *mlkem_arr);
    Ok((signing_secret, kem_secret))
}

impl HybridDelegateeKey {
    /// Restore and cryptographically verify a [`HybridDelegateeKey`] from its `128`-byte compact
    /// seed and [`HybridDelegation`].
    pub fn try_from_seed_and_delegation(
        seed: [u8; HYBRID_DELEGATEE_SEED_BYTES],
        delegation: HybridDelegation,
    ) -> Result<Self> {
        let wrapped = Zeroizing::new(seed);
        let (signing_secret, kem_secret) = expand_seed_128(&wrapped)?;
        let candidate = Self {
            delegation: Box::new(delegation),
            signing_secret,
            kem_secret,
        };
        candidate.verify_binding()?;
        candidate.delegation.verify_delegator_signature()?;
        Ok(candidate)
    }

    /// Mint a self-authorized [`HybridDelegateeKey`] from any [`SigningSecretKey`] (`Secp256k1`,
    /// `Eip191`, `Bip137`, `Secp256r1`, `Ed25519`, `Bls12381`, `MlDsa44`, or `SlhDsaSha2_128s`)
    /// using an explicit RNG.
    pub fn new_with_signing_key_and_rng(
        account_key: &SigningSecretKey,
        ttl_ms: u64,
        ts_ms: u128,
        rng: &mut (impl RngCore + rand::CryptoRng),
    ) -> Result<Self> {
        let delegator = Account::from(account_key.public_key()?);
        let builder = HybridDelegationBuilder::from_account_with_rng(delegator, rng)
            .set_ttl(ttl_ms)
            .set_ts(ts_ms);
        let proof = builder.try_unsigned_proof()?;
        let sig = match account_key {
            SigningSecretKey::MlDsa44(sk) => sk.sign_with_rng(proof.as_bytes(), rng)?.to_vec(),
            SigningSecretKey::SlhDsaSha2_128s(sk) => {
                sk.sign_with_rng(proof.as_bytes(), rng)?.to_vec()
            }
            other => other.sign_raw(proof.as_bytes())?,
        };
        builder.set_delegator_signature(sig).build_at(ts_ms)
    }

    /// Mint a self-authorized [`HybridDelegateeKey`] from `account_key` using [`SystemEntropy`].
    pub fn new_with_signing_key(account_key: &SigningSecretKey) -> Result<Self> {
        Self::new_with_signing_key_and_rng(
            account_key,
            DEFAULT_DELEGATION_TTL_MS,
            utils::get_epoch_ms(),
            &mut SystemEntropy,
        )
    }

    /// Verify that `self`'s private signing and KEM seeds derive `self.delegation`'s embedded
    /// public keys and `delegatee_did`.
    pub fn verify_binding(&self) -> Result<()> {
        let actual_sig_pk = self.signing_secret.public_key()?;
        let actual_kem_pk = self.kem_secret.public_key()?;
        if &actual_sig_pk != self.delegation.delegatee_signing_pubkey()
            || &actual_kem_pk != self.delegation.delegatee_kem_pubkey()
        {
            let actual = hybrid_delegatee_did(&actual_sig_pk, &actual_kem_pk);
            return Err(Error::DelegateeKeyMismatch {
                expected: self.delegation.delegatee_did(),
                actual,
            });
        }
        let actual_did = hybrid_delegatee_did(&actual_sig_pk, &actual_kem_pk);
        if actual_did != self.delegation.delegatee_did() {
            return Err(Error::DelegateeKeyMismatch {
                expected: self.delegation.delegatee_did(),
                actual: actual_did,
            });
        }
        Ok(())
    }

    /// Verify key binding, delegator signature, and validity window at `at_ms`.
    pub fn verify_at(&self, at_ms: u128) -> Result<()> {
        self.verify_binding()?;
        self.delegation.verify_delegator_authorization_at(at_ms)
    }

    /// Export a zeroizing `128`-byte compact seed (`32 B` `secp256k1` + `32 B` `ML-DSA-44` +
    /// `64 B` `ML-KEM-768`).
    pub fn to_seed(&self) -> Zeroizing<[u8; HYBRID_DELEGATEE_SEED_BYTES]> {
        let mut out = Zeroizing::new([0u8; HYBRID_DELEGATEE_SEED_BYTES]);
        let sig_seed = self.signing_secret.to_seed();
        let kem_seed = self.kem_secret.ml_kem_seed();
        if let Some(prefix) = out.get_mut(..64) {
            prefix.copy_from_slice(&*sig_seed);
        }
        if let Some(suffix) = out.get_mut(64..128) {
            suffix.copy_from_slice(&*kem_seed);
        }
        out
    }

    /// Clone the public [`HybridDelegation`].
    pub fn delegation(&self) -> HybridDelegation {
        (*self.delegation).clone()
    }

    /// Borrow the public [`HybridDelegation`].
    pub fn delegation_ref(&self) -> &HybridDelegation {
        &self.delegation
    }

    /// Return the delegator's [`Did`].
    pub fn delegator_did(&self) -> Did {
        self.delegation.delegator_did()
    }

    /// Return the delegatee's [`Did`].
    pub const fn delegatee_did(&self) -> Did {
        self.delegation.delegatee_did()
    }

    /// Borrow the hybrid session signing public key (`1,345` bytes).
    pub const fn signing_public_key(&self) -> &Secp256k1MlDsa44PublicKey {
        self.delegation.delegatee_signing_pubkey()
    }

    /// Borrow the hybrid session KEM public key (`1,217` bytes).
    pub const fn kem_public_key(&self) -> &Secp256k1MlKem768PublicKey {
        self.delegation.delegatee_kem_pubkey()
    }

    /// Sign `msg` with this hybrid delegatee key using `rng`, returning `2,485` signature bytes on
    /// the heap.
    pub fn sign_with_rng(
        &self,
        msg: &[u8],
        rng: &mut impl RngCore,
    ) -> Result<Box<[u8; HYBRID_SIGNATURE_BYTES]>> {
        self.signing_secret.sign_with_rng(msg, rng)
    }

    /// Sign `msg` with this hybrid delegatee key using [`SystemEntropy`].
    pub fn sign(&self, msg: &[u8]) -> Result<Vec<u8>> {
        Ok(self.signing_secret.sign(msg)?.to_vec())
    }

    /// Decapsulate a [`Secp256k1MlKem768Ciphertext`] under `domain`.
    pub fn decapsulate_kem(
        &self,
        domain: &[u8],
        ciphertext: &Secp256k1MlKem768Ciphertext,
    ) -> Result<Zeroizing<[u8; HYBRID_KEM_SHARED_SECRET_BYTES]>> {
        self.kem_secret.decapsulate(domain, ciphertext)
    }

    /// Dump this [`HybridDelegateeKey`] as a Base58Check JSON string (matching [`super::DelegateeKey::dump`]).
    pub fn dump(&self) -> Result<String> {
        let json = Zeroizing::new(serde_json::to_string(self).map_err(|_| Error::SerializeError)?);
        base58_monero::encode_check(json.as_bytes()).map_err(|_| Error::Encode)
    }
}

/// Builder assembling a [`HybridDelegateeKey`] from an external wallet or post-quantum [`Account`]
/// signature.
#[wasm_export]
pub struct HybridDelegationBuilder {
    /// Ephemeral hybrid session signing secret key.
    signing_secret: Secp256k1MlDsa44SecretKey,
    /// Ephemeral hybrid session KEM secret key.
    kem_secret: Secp256k1MlKem768SecretKey,
    /// Pre-parsed [`Account`] when constructed via [`Self::from_account_with_rng`].
    delegator_override: Option<Account>,
    /// Encoded delegator account entity string.
    delegator_entity: String,
    /// Lowercase delegator signature algorithm string.
    delegator_type: String,
    /// Requested delegation lifetime in milliseconds.
    ttl_ms: u64,
    /// Creation timestamp in Unix epoch milliseconds.
    ts_ms: u64,
    /// Attached delegator signature over [`Self::unsigned_proof`].
    delegator_signature: Vec<u8>,
}

#[wasm_export]
impl HybridDelegationBuilder {
    /// Create a new [`HybridDelegationBuilder`] generating fresh hybrid session keys from
    /// [`SystemEntropy`].
    pub fn new(delegator_entity: String, delegator_type: String) -> Self {
        Self::new_with_rng(delegator_entity, delegator_type, &mut SystemEntropy)
    }

    /// Construct the domain-separated ASCII proof string that the external account must sign.
    pub fn unsigned_proof(&self) -> String {
        self.try_unsigned_proof().unwrap_or_else(|_| {
            let delegatee_did = self.compute_delegatee_did().unwrap_or_default();
            pack_delegation_parts(
                &self.delegator_type,
                Did::default(),
                delegatee_did,
                self.ts_ms,
                self.ttl_ms,
            )
        })
    }

    /// Attach the delegator's signature over [`Self::unsigned_proof`].
    pub fn set_delegator_signature(mut self, delegator_signature: Vec<u8>) -> Self {
        self.delegator_signature = delegator_signature;
        self
    }

    /// Configure the delegation lifetime in milliseconds.
    pub fn set_ttl(mut self, ttl_ms: u64) -> Self {
        self.ttl_ms = ttl_ms;
        self
    }

    /// Verify the authorization as of now and build the [`HybridDelegateeKey`].
    pub fn build(self) -> Result<HybridDelegateeKey> {
        self.build_at(utils::get_epoch_ms())
    }
}

impl HybridDelegationBuilder {
    /// Create a new [`HybridDelegationBuilder`] using an explicit RNG.
    pub fn new_with_rng(
        delegator_entity: String,
        delegator_type: String,
        rng: &mut impl RngCore,
    ) -> Self {
        let k256_sk = SecretKey::random_with_rng(rng);
        let mut mldsa_seed = Zeroizing::new([0u8; ML_DSA_44_SEED_BYTES]);
        rng.fill_bytes(&mut *mldsa_seed);
        let mut mlkem_seed = Zeroizing::new([0u8; ML_KEM_768_SEED_BYTES]);
        rng.fill_bytes(&mut *mlkem_seed);
        let signing_secret = Secp256k1MlDsa44SecretKey::from_parts(
            k256_sk.clone(),
            MlDsa44SecretKey::from_seed(*mldsa_seed),
        );
        let kem_secret = Secp256k1MlKem768SecretKey::from_parts(k256_sk, *mlkem_seed);
        Self {
            signing_secret,
            kem_secret,
            delegator_override: None,
            delegator_entity,
            delegator_type,
            ttl_ms: DEFAULT_DELEGATION_TTL_MS,
            ts_ms: u64::try_from(utils::get_epoch_ms()).unwrap_or(u64::MAX),
            delegator_signature: Vec::new(),
        }
    }

    /// Create a new [`HybridDelegationBuilder`] directly for an already-typed [`Account`].
    pub fn from_account_with_rng(delegator: Account, rng: &mut impl RngCore) -> Self {
        let alg = delegator.account_verifier().algorithm().as_str().to_owned();
        let mut builder = Self::new_with_rng(String::new(), alg, rng);
        builder.delegator_override = Some(delegator);
        builder
    }

    /// Resolve the authorizing [`Account`] from `delegator_override` or `(delegator_entity, delegator_type)`.
    fn resolve_delegator(&self) -> Result<Account> {
        if let Some(account) = &self.delegator_override {
            return Ok(account.clone());
        }
        Account::try_from((self.delegator_entity.clone(), self.delegator_type.clone()))
    }

    /// Derive the 20-byte [`Did`] committing to this builder's hybrid session public keys.
    fn compute_delegatee_did(&self) -> Result<Did> {
        let sig_pk = self.signing_secret.public_key()?;
        let kem_pk = self.kem_secret.public_key()?;
        Ok(hybrid_delegatee_did(&sig_pk, &kem_pk))
    }

    /// Construct the validated unsigned proof string for external signing.
    pub fn try_unsigned_proof(&self) -> Result<String> {
        let delegator = self.resolve_delegator()?;
        let delegatee_did = self.compute_delegatee_did()?;
        Ok(pack_delegation(
            &delegator,
            delegatee_did,
            self.ts_ms,
            self.ttl_ms,
        ))
    }

    /// Configure the creation timestamp in Unix epoch milliseconds.
    pub fn set_ts(mut self, ts_ms: u128) -> Self {
        self.ts_ms = u64::try_from(ts_ms).unwrap_or(u64::MAX);
        self
    }

    /// Verify the authorization at `at_ms` and build the [`HybridDelegateeKey`].
    pub fn build_at(self, at_ms: u128) -> Result<HybridDelegateeKey> {
        let delegator = self.resolve_delegator()?;
        let sig_pk = self.signing_secret.public_key()?;
        let kem_pk = self.kem_secret.public_key()?;
        let delegation = HybridDelegation::new(
            sig_pk,
            kem_pk,
            delegator,
            self.ttl_ms,
            self.ts_ms,
            self.delegator_signature,
        )?;
        delegation.verify_delegator_authorization_at(at_ms)?;
        Ok(HybridDelegateeKey {
            delegation: Box::new(delegation),
            signing_secret: self.signing_secret,
            kem_secret: self.kem_secret,
        })
    }
}
