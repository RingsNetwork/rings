use std::str::FromStr;

use rings_derive::wasm_export;
use serde::Deserialize;
use serde::Serialize;
use zeroize::Zeroize;
use zeroize::Zeroizing;

use super::Delegation;
use super::DelegationBuilder;
use crate::dht::Did;
use crate::ecc::keccak256;
use crate::ecc::kem::Secp256k1MlKem768Ciphertext;
use crate::ecc::kem::Secp256k1MlKem768PublicKey;
use crate::ecc::kem::Secp256k1MlKem768SecretKey;
use crate::ecc::kem::HYBRID_KEM_SHARED_SECRET_BYTES;
use crate::ecc::kem::ML_KEM_768_SEED_BYTES;
use crate::ecc::keys::AccountVerifier;
use crate::ecc::prime_order::NonIdentityPoint;
use crate::ecc::prime_order::NonZeroScalar;
use crate::ecc::prime_order::SHARED_SECRET_BYTES;
use crate::ecc::signers;
use crate::ecc::PublicKey;
use crate::ecc::Secp256k1;
use crate::ecc::SecretKey;
use crate::error::Error;
use crate::error::Result;
use crate::utils;

/// A verified [`Delegation`] paired with the delegatee's signing and hybrid `Secp256k1MlKem768`
/// decapsulation secret key.
///
/// Invariant:
/// - Every non-test `DelegateeKey` constructed, deserialized, or parsed via [`FromStr`] satisfies
///   `Did::from(delegatee_kem_key.secp256k1().address()) == delegation.delegatee_did()`,
///   `delegatee_kem_key.commitment_digest() == delegation.delegatee_kem_digest()`, and carries a
///   cryptographically valid delegator signature over `delegation`.
/// - **Quantum Entropy Independence Law**: `delegatee_kem_key.ml_kem_seed()` (`64` bytes) is sampled
///   independently from `delegatee_kem_key.secp256k1()` via [`crate::utils::SystemEntropy`], never
///   derived from the `secp256k1` scalar whose public curve point `d·G` travels on the wire (#928,
///   #1402).
///
/// Clone law: cloning a `DelegateeKey` duplicates the same in-memory signing and decryption
/// authority. The clone preserves the delegator DID, delegatee identity, and hybrid KEM public
/// key; it does not mint, rotate, or narrow the capability.
#[wasm_export]
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone)]
#[serde(try_from = "SerializedDelegateeKey", into = "SerializedDelegateeKey")]
pub struct DelegateeKey {
    /// Verified delegation authorizing `delegatee_kem_key` to act for the delegator.
    delegation: Delegation,
    /// Delegatee's combined `secp256k1` + independent `ML-KEM-768` secret key.
    delegatee_kem_key: Secp256k1MlKem768SecretKey,
}

/// Wire and configuration serialization carrier for [`DelegateeKey`].
#[derive(Serialize, Deserialize)]
struct SerializedDelegateeKey {
    /// Verified or candidate delegation payload.
    delegation: Delegation,
    /// Delegatee `secp256k1` signing and ECDH scalar.
    delegatee_secret_key: SecretKey,
    /// Hex-encoded `64`-byte `ML-KEM-768` seed (`d ‖ z`).
    delegatee_kem_seed: String,
}

impl From<DelegateeKey> for SerializedDelegateeKey {
    fn from(key: DelegateeKey) -> Self {
        let kem_seed = key.delegatee_kem_key.ml_kem_seed();
        Self {
            delegation: key.delegation,
            delegatee_secret_key: key.delegatee_kem_key.secp256k1().clone(),
            delegatee_kem_seed: hex::encode(*kem_seed),
        }
    }
}

impl TryFrom<SerializedDelegateeKey> for DelegateeKey {
    type Error = Error;

    fn try_from(mut raw: SerializedDelegateeKey) -> Result<Self> {
        let decoded = {
            let seed_str = raw
                .delegatee_kem_seed
                .strip_prefix("0x")
                .or_else(|| raw.delegatee_kem_seed.strip_prefix("0X"))
                .unwrap_or(raw.delegatee_kem_seed.as_str());
            Zeroizing::new(hex::decode(seed_str).map_err(|_| {
                raw.delegatee_kem_seed.zeroize();
                Error::PrivateKeyBadFormat
            })?)
        };
        raw.delegatee_kem_seed.zeroize();
        if decoded.len() != ML_KEM_768_SEED_BYTES {
            return Err(Error::PrivateKeyBadFormat);
        }
        let mut kem_seed = Zeroizing::new([0u8; ML_KEM_768_SEED_BYTES]);
        kem_seed.copy_from_slice(&decoded);
        Self::try_from_parts_with_kem_seed(raw.delegation, raw.delegatee_secret_key, *kem_seed)
    }
}

impl FromStr for DelegateeKey {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let s = crate::base58_check::decode(s).map_err(|_| Error::Decode)?;
        serde_json::from_slice(&s).map_err(Error::Deserialize)
    }
}

impl DelegateeKey {
    /// Construct a [`DelegateeKey`] directly from a verified [`Delegation`] and
    /// [`Secp256k1MlKem768SecretKey`] without re-running verification.
    pub(super) const fn from_kem_parts(
        delegation: Delegation,
        delegatee_kem_key: Secp256k1MlKem768SecretKey,
    ) -> Self {
        Self {
            delegation,
            delegatee_kem_key,
        }
    }

    /// Construct a [`DelegateeKey`] from an explicit `delegatee_secret_key` and `64`-byte
    /// `ML-KEM-768` seed after verifying both `secp256k1` DID binding and the `32`-byte
    /// `ML-KEM-768` commitment inside `delegation`, plus the delegator signature, without
    /// enforcing wall-clock expiry so genuinely bound historical keys used solely for decryption
    /// can still be restored.
    pub fn try_from_parts_with_kem_seed(
        delegation: Delegation,
        delegatee_secret_key: SecretKey,
        kem_seed: [u8; ML_KEM_768_SEED_BYTES],
    ) -> Result<Self> {
        let kem_key = Secp256k1MlKem768SecretKey::from_parts(delegatee_secret_key, &kem_seed)?;
        let candidate = Self::from_kem_parts(delegation, kem_key);
        candidate.verify_binding()?;
        candidate.delegation.verify_delegator_signature()?;
        Ok(candidate)
    }

    /// Verify that this key's private scalar derives `delegation.delegatee_did()` and that its
    /// hybrid `Secp256k1MlKem768PublicKey` commitment matches `delegation.delegatee_kem_digest()`.
    pub fn verify_binding(&self) -> Result<()> {
        let actual = Did::from(self.delegatee_kem_key.secp256k1().address());
        let expected = self.delegation.delegatee_did();
        if actual != expected {
            return Err(Error::DelegateeKeyMismatch { expected, actual });
        }
        if self.delegatee_kem_key.commitment_digest() != self.delegation.delegatee_kem_digest() {
            return Err(Error::DelegateeKemDigestMismatch);
        }
        Ok(())
    }

    /// Verify private-key binding, delegator signature, and delegation validity window as of now.
    pub fn verify(&self) -> Result<()> {
        self.verify_at(utils::get_epoch_ms())
    }

    /// Verify private-key binding, delegator signature, and delegation validity window at `at_ms`.
    pub fn verify_at(&self, at_ms: u128) -> Result<()> {
        self.verify_binding()?;
        self.delegation.verify_delegator_authorization_at(at_ms)
    }

    #[cfg(test)]
    /// Construct a deterministic delegation for cross-target wire fixtures.
    pub(crate) fn from_test_keys(
        account_key: &SecretKey,
        delegatee_key: SecretKey,
        ts_ms: u128,
        ttl_ms: u64,
    ) -> Result<Self> {
        let ts_u64 = u64::try_from(ts_ms).unwrap_or(u64::MAX);
        let k256_bytes = delegatee_key.ser();
        let mut d_in = Vec::with_capacity(64);
        d_in.extend_from_slice(b"rings-core:test-delegatee-kem-d:v1\0");
        d_in.extend_from_slice(&*k256_bytes);
        let mut z_in = Vec::with_capacity(64);
        z_in.extend_from_slice(b"rings-core:test-delegatee-kem-z:v1\0");
        z_in.extend_from_slice(&*k256_bytes);
        let mut kem_seed = [0u8; ML_KEM_768_SEED_BYTES];
        if let Some(first) = kem_seed.get_mut(..32) {
            first.copy_from_slice(&keccak256(&d_in));
        }
        if let Some(second) = kem_seed.get_mut(32..) {
            second.copy_from_slice(&keccak256(&z_in));
        }
        let delegatee_did = Did::from(delegatee_key.address());
        let kem_key = Secp256k1MlKem768SecretKey::from_parts(delegatee_key, &kem_seed)?;
        let delegatee_kem_digest = kem_key.commitment_digest();
        let delegator = super::Account::Secp256k1(account_key.address().into());
        let proof = super::model::pack_delegation(
            &delegator,
            delegatee_did,
            &delegatee_kem_digest,
            ts_u64,
            ttl_ms,
        );
        let delegation = Delegation {
            delegatee_did,
            delegatee_kem_digest,
            delegator,
            ttl_ms,
            ts_ms: ts_u64,
            delegator_signature: account_key.sign(&proof)?.to_vec(),
        };
        delegation.verify_delegator_authorization_at(ts_ms)?;
        Ok(Self::from_kem_parts(delegation, kem_key))
    }

    /// Generate a self-delegated key from an existing private key. Only use this for unit tests.
    ///
    /// To protect account private keys in production, use [`DelegationBuilder`] instead.
    pub fn new_with_seckey(key: &SecretKey) -> Result<Self> {
        Self::new_with_seckey_at(
            key,
            crate::consts::DEFAULT_DELEGATION_TTL_MS,
            crate::utils::get_epoch_ms(),
        )
    }

    /// Mint a fresh [`DelegateeKey`] authorized by `key` for `ttl_ms` starting at `ts_ms`.
    pub fn new_with_seckey_at(key: &SecretKey, ttl_ms: u64, ts_ms: u128) -> Result<Self> {
        let account_entity = Did::from(key.address()).to_string();
        let account_type = "secp256k1".to_string();
        let builder = DelegationBuilder::new(account_entity, account_type)
            .set_ttl(ttl_ms)
            .set_ts(ts_ms);
        let sig = key.sign(&builder.try_unsigned_proof()?)?;
        builder
            .set_delegator_signature(sig.to_vec())
            .build_at(ts_ms)
    }

    /// Clone the public delegation proof.
    pub fn delegation(&self) -> Delegation {
        self.delegation.clone()
    }

    /// Return the secp256k1 delegatee public key used for ElGamal/ECDH and DID binding.
    pub fn delegatee_public_key(&self) -> PublicKey<33> {
        self.delegatee_kem_key.secp256k1().pubkey()
    }

    /// Derive the hybrid `Secp256k1MlKem768PublicKey` (`1,217` bytes) bound to this delegatee key.
    pub fn kem_public_key(&self) -> Result<Secp256k1MlKem768PublicKey> {
        self.delegatee_kem_key.public_key()
    }

    /// Decapsulate a [`Secp256k1MlKem768Ciphertext`] under `domain` using this delegatee key.
    pub fn decapsulate_kem(
        &self,
        domain: &[u8],
        ciphertext: &Secp256k1MlKem768Ciphertext,
    ) -> Result<Zeroizing<[u8; HYBRID_KEM_SHARED_SECRET_BYTES]>> {
        self.delegatee_kem_key.decapsulate(domain, ciphertext)
    }

    /// Decrypt an ElGamal-AEAD envelope with this delegatee key.
    pub fn decrypt_elgamal_aead(
        &self,
        sealed: &crate::ecc::elgamal::impls::secp256k1::AeadCiphertext,
        aad: &[u8],
    ) -> Result<Vec<u8>> {
        crate::ecc::elgamal::impls::secp256k1::decrypt_aead(
            sealed,
            aad,
            self.delegatee_kem_key.secp256k1(),
        )
    }

    /// The Diffie–Hellman shared secret `x(P·d)` of a peer element `P` and the delegatee secret
    /// `d`, zeroized on drop.
    ///
    /// Law: for every `x ∈ Z_n^*`, `diffie_hellman(x·G) = (d·G)·x` in its x-coordinate, so a
    /// sender holding `x` and [`Self::delegatee_public_key`] derives the same secret. `P ≠ O` by
    /// its type, and the secret scalar is only ever held in a zeroizing `Z_n^*` value.
    pub fn diffie_hellman(
        &self,
        peer: &NonIdentityPoint<Secp256k1>,
    ) -> Zeroizing<[u8; SHARED_SECRET_BYTES]> {
        peer.shared_secret(&NonZeroScalar::from_secret_key(
            self.delegatee_kem_key.secp256k1(),
        ))
    }

    /// Sign a message with this delegatee key.
    pub fn sign(&self, msg: &[u8]) -> Result<Vec<u8>> {
        let h = keccak256(msg);
        Ok(signers::secp256k1::sign(self.delegatee_kem_key.secp256k1(), &h)?.to_vec())
    }

    /// Get the DID of the delegator.
    pub fn delegator_did(&self) -> Did {
        self.delegation.delegator_did()
    }

    /// Get the delegator account verifier from this delegation.
    pub fn delegator_verifier(&self) -> AccountVerifier {
        self.delegation.delegator_verifier()
    }

    /// Encode this delegatee key for storage in a configuration file.
    ///
    /// Restore it with [`DelegateeKey::from_str`].
    pub fn dump(&self) -> Result<String> {
        let s = serde_json::to_string(self).map_err(|_| Error::SerializeError)?;
        base58_monero::encode_check(s.as_bytes()).map_err(|_| Error::Encode)
    }
}
