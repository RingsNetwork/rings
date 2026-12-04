use std::str::FromStr;

use rand::RngCore;
use rings_derive::wasm_export;
use serde::Deserialize;
use serde::Serialize;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use super::model::pack_delegation;
use super::pq::compute_delegatee_did;
use super::pq::compute_session_keys_digest;
use super::pq::derive_delegatee_k256_subkey;
use super::pq::expand_seed_128;
use super::pq::Seed128Codec;
use super::pq::CLASSICAL_MASTER_SEED_BYTES;
use super::pq::DELEGATEE_K256_KEM_INFO;
use super::pq::DELEGATEE_K256_SIGNING_INFO;
use super::pq::HYBRID_DELEGATEE_SEED_BYTES;
use super::Account;
use super::Delegation;
use super::DelegationBuilder;
use crate::consts::DEFAULT_DELEGATION_TTL_MS;
use crate::dht::Did;
#[cfg(test)]
use crate::ecc::keccak256;
use crate::ecc::kem::Secp256k1MlKem768Ciphertext;
use crate::ecc::kem::Secp256k1MlKem768PublicKey;
use crate::ecc::kem::Secp256k1MlKem768SecretKey;
use crate::ecc::kem::HYBRID_KEM_SHARED_SECRET_BYTES;
use crate::ecc::keys::AccountVerifier;
use crate::ecc::keys::SigningSecretKey;
use crate::ecc::prime_order::NonIdentityPoint;
use crate::ecc::prime_order::NonZeroScalar;
use crate::ecc::prime_order::SHARED_SECRET_BYTES;
use crate::ecc::signers::hybrid::Secp256k1MlDsa44PublicKey;
use crate::ecc::signers::hybrid::Secp256k1MlDsa44SecretKey;
use crate::ecc::signers::hybrid::HYBRID_SIGNATURE_BYTES;
use crate::ecc::PublicKey;
use crate::ecc::Secp256k1;
use crate::ecc::SecretKey;
use crate::error::Error;
use crate::error::Result;
use crate::utils;
use crate::utils::SystemEntropy;

/// Heap-boxed, verified post-quantum hybrid session signing & KEM key (`128`-byte compact seed,
/// `#928`, `#1401`, `#1402`, `#1410`).
///
/// Invariants:
/// 1. `classical_seed` derives distinct `signing_secret.secp256k1()` and `kem_secret.secp256k1()`
///    scalars via domain-separated `HKDF-SHA256` (zero ECDSA/ECDH scalar reuse),
/// 2. `signing_secret` (`Secp256k1MlDsa44SecretKey`) and `kem_secret`
///    (`Secp256k1MlKem768SecretKey`) match `delegation.delegatee_signing_pubkey()` and
///    `delegation.delegatee_kem_digest()`,
/// 3. `delegation.delegatee_did()` equals [`compute_delegatee_did`], and
/// 4. `delegation.verify_delegator_signature()` holds.
#[wasm_export]
#[derive(Clone)]
pub struct DelegateeKey {
    /// Heap-boxed verified [`Delegation`].
    delegation: Box<Delegation>,
    /// Zeroizing `32`-byte master seed for domain-separated `secp256k1` signing & KEM subkeys.
    classical_seed: Zeroizing<[u8; CLASSICAL_MASTER_SEED_BYTES]>,
    /// Hybrid session signing secret key (`secp256k1` + `ML-DSA-44`).
    signing_secret: Secp256k1MlDsa44SecretKey,
    /// Hybrid session KEM decapsulation secret key (`secp256k1` + `ML-KEM-768`).
    kem_secret: Secp256k1MlKem768SecretKey,
}

impl PartialEq for DelegateeKey {
    fn eq(&self, other: &Self) -> bool {
        self.delegation == other.delegation
            && bool::from(
                self.classical_seed
                    .as_slice()
                    .ct_eq(other.classical_seed.as_slice()),
            )
            && self.signing_secret == other.signing_secret
            && self.kem_secret == other.kem_secret
    }
}

impl Eq for DelegateeKey {}

impl std::fmt::Debug for DelegateeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DelegateeKey")
            .field("delegation", &self.delegation)
            .field("secrets", &"<redacted>")
            .finish()
    }
}

/// Borrowing serialization view writing [`DelegateeKey`] with its `128`-byte compact seed.
#[derive(Serialize)]
struct SerializedDelegateeKey<'a> {
    /// Public hybrid delegation authorization.
    delegation: &'a Delegation,
    /// Compact `128`-byte session private seed.
    delegatee_seed: Seed128Codec,
}

/// Raw deserialization mirror verified by [`DelegateeKey::try_from_seed_reduce`].
#[derive(Deserialize)]
#[serde(rename = "DelegateeKey")]
struct UnverifiedDelegateeKey {
    /// Deserialized [`Delegation`] candidate.
    delegation: Delegation,
    /// Deserialized `128`-byte compact seed candidate.
    delegatee_seed: Seed128Codec,
}

impl Serialize for DelegateeKey {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where S: serde::Serializer {
        let view = SerializedDelegateeKey {
            delegation: &self.delegation,
            delegatee_seed: Seed128Codec(self.to_seed()),
        };
        view.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for DelegateeKey {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where D: serde::Deserializer<'de> {
        let raw = UnverifiedDelegateeKey::deserialize(deserializer)?;
        Self::try_from_seed_reduce(&raw.delegatee_seed.0, raw.delegation)
            .map_err(serde::de::Error::custom)
    }
}

impl FromStr for DelegateeKey {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let raw = crate::base58_check::decode(s).map_err(|_| Error::Decode)?;
        serde_json::from_slice(&raw).map_err(Error::Deserialize)
    }
}

impl DelegateeKey {
    /// Construct a [`DelegateeKey`] directly from verified components.
    pub(super) fn from_verified_parts(
        delegation: Delegation,
        classical_seed: Zeroizing<[u8; CLASSICAL_MASTER_SEED_BYTES]>,
        signing_secret: Secp256k1MlDsa44SecretKey,
        kem_secret: Secp256k1MlKem768SecretKey,
    ) -> Self {
        Self {
            delegation: Box::new(delegation),
            classical_seed,
            signing_secret,
            kem_secret,
        }
    }

    /// Restore and cryptographically verify a [`DelegateeKey`] from a borrowed `128`-byte compact
    /// seed and [`Delegation`], without enforcing wall-clock expiry so genuinely bound historical
    /// keys used solely for decryption still restore.
    fn try_from_seed_reduce(
        seed: &[u8; HYBRID_DELEGATEE_SEED_BYTES],
        delegation: Delegation,
    ) -> Result<Self> {
        let (classical_seed, signing_secret, kem_secret) = expand_seed_128(seed)?;
        let candidate =
            Self::from_verified_parts(delegation, classical_seed, signing_secret, kem_secret);
        candidate.verify_binding()?;
        candidate.delegation.verify_delegator_signature()?;
        Ok(candidate)
    }

    /// Restore and cryptographically verify a [`DelegateeKey`] from its `128`-byte compact seed and
    /// [`Delegation`].
    pub fn try_from_seed_and_delegation(
        seed: [u8; HYBRID_DELEGATEE_SEED_BYTES],
        delegation: Delegation,
    ) -> Result<Self> {
        let wrapped = Zeroizing::new(seed);
        Self::try_from_seed_reduce(&wrapped, delegation)
    }

    /// Mint a deterministic [`DelegateeKey`] authorized by `account_key` over an explicit `128`-byte
    /// session seed for reproducible cross-crate wire golden fixtures.
    pub fn from_deterministic_seed(
        account_key: &SecretKey,
        seed: [u8; HYBRID_DELEGATEE_SEED_BYTES],
        ts_ms: u128,
        ttl_ms: u64,
    ) -> Result<Self> {
        let wrapped = Zeroizing::new(seed);
        let (classical_seed, signing_secret, kem_secret) = expand_seed_128(&wrapped)?;
        let sig_pk = signing_secret.public_key()?;
        let kem_digest = kem_secret.commitment_digest();
        let delegatee_did = compute_delegatee_did(&sig_pk, &kem_digest);
        let session_digest = compute_session_keys_digest(&sig_pk, &kem_digest);
        let delegator = Account::Secp256k1(account_key.address().into());
        let ts_u64 = u64::try_from(ts_ms).unwrap_or(u64::MAX);
        let proof = pack_delegation(&delegator, delegatee_did, &session_digest, ts_u64, ttl_ms);
        let delegation = Delegation::new(
            sig_pk,
            kem_digest,
            delegator,
            ttl_ms,
            ts_u64,
            account_key.sign(&proof)?.to_vec(),
        )?;
        delegation.verify_delegator_authorization_at(ts_ms)?;
        let built =
            Self::from_verified_parts(delegation, classical_seed, signing_secret, kem_secret);
        built.verify_binding()?;
        Ok(built)
    }

    #[cfg(test)]
    /// Construct a deterministic [`DelegateeKey`] from `account_key` and `delegatee_key` for
    /// cross-target wire and replay fixtures.
    pub(crate) fn from_test_keys(
        account_key: &SecretKey,
        delegatee_key: SecretKey,
        ts_ms: u128,
        ttl_ms: u64,
    ) -> Result<Self> {
        let k256_bytes = delegatee_key.ser();
        let mut seed = [0u8; HYBRID_DELEGATEE_SEED_BYTES];
        for (idx, chunk) in seed.chunks_exact_mut(32).enumerate() {
            let mut domain = Vec::with_capacity(64);
            domain.extend_from_slice(b"rings-core:test-delegatee-seed:v2:");
            domain.push(u8::try_from(idx).unwrap_or(0));
            domain.extend_from_slice(&*k256_bytes);
            chunk.copy_from_slice(&keccak256(&domain));
        }
        Self::from_deterministic_seed(account_key, seed, ts_ms, ttl_ms)
    }

    /// Mint a self-authorized [`DelegateeKey`] from any [`SigningSecretKey`] (`Secp256k1`,
    /// `Eip191`, `Bip137`, `Secp256r1`, `Ed25519`, `Bls12381`, `MlDsa44`, or `SlhDsaSha2_128s`)
    /// using an explicit RNG.
    pub fn new_with_signing_key_and_rng(
        account_key: &SigningSecretKey,
        ttl_ms: u64,
        ts_ms: u128,
        rng: &mut (impl RngCore + rand::CryptoRng),
    ) -> Result<Self> {
        let delegator = Account::from(account_key.public_key()?);
        let builder = DelegationBuilder::from_account_with_rng(delegator, rng)?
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

    /// Mint a self-authorized [`DelegateeKey`] from `account_key` using [`SystemEntropy`].
    pub fn new_with_signing_key(account_key: &SigningSecretKey) -> Result<Self> {
        Self::new_with_signing_key_and_rng(
            account_key,
            DEFAULT_DELEGATION_TTL_MS,
            utils::get_epoch_ms(),
            &mut SystemEntropy,
        )
    }

    /// Generate a self-delegated key from an existing `secp256k1` private key.
    pub fn new_with_seckey(key: &SecretKey) -> Result<Self> {
        Self::new_with_seckey_at(key, DEFAULT_DELEGATION_TTL_MS, utils::get_epoch_ms())
    }

    /// Mint a fresh [`DelegateeKey`] authorized by `key` for `ttl_ms` starting at `ts_ms`.
    pub fn new_with_seckey_at(key: &SecretKey, ttl_ms: u64, ts_ms: u128) -> Result<Self> {
        let account_entity = Did::from(key.address()).to_string();
        let builder = DelegationBuilder::new(account_entity, "secp256k1".to_string())
            .set_ttl(ttl_ms)
            .set_ts(ts_ms);
        let sig = key.sign(&builder.try_unsigned_proof()?)?;
        builder
            .set_delegator_signature(sig.to_vec())
            .build_at(ts_ms)
    }

    /// Verify that `self`'s private signing and KEM seeds derive domain-separated `secp256k1`
    /// subkeys and match `self.delegation`'s embedded signing key, KEM commitment, and DID.
    pub fn verify_binding(&self) -> Result<()> {
        let expected_sig_k256 =
            derive_delegatee_k256_subkey(&self.classical_seed, DELEGATEE_K256_SIGNING_INFO, None)?;
        let expected_kem_k256 = derive_delegatee_k256_subkey(
            &self.classical_seed,
            DELEGATEE_K256_KEM_INFO,
            Some(&expected_sig_k256),
        )?;
        if self.signing_secret.secp256k1() != &expected_sig_k256
            || self.kem_secret.secp256k1() != &expected_kem_k256
            || self.signing_secret.secp256k1() == self.kem_secret.secp256k1()
        {
            return Err(Error::PrivateKeyBadFormat);
        }
        let actual_sig_pk = self.signing_secret.public_key()?;
        let actual_kem_digest = self.kem_secret.commitment_digest();
        let actual_did = compute_delegatee_did(&actual_sig_pk, &actual_kem_digest);
        if &actual_sig_pk != self.delegation.delegatee_signing_pubkey() {
            return Err(Error::DelegateeKeyMismatch {
                expected: self.delegation.delegatee_did(),
                actual: actual_did,
            });
        }
        if actual_kem_digest != self.delegation.delegatee_kem_digest() {
            return Err(Error::DelegateeKemDigestMismatch);
        }
        if actual_did != self.delegation.delegatee_did() {
            return Err(Error::DelegateeKeyMismatch {
                expected: self.delegation.delegatee_did(),
                actual: actual_did,
            });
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

    /// Export a zeroizing `128`-byte compact seed (`32 B` classical master seed + `32 B`
    /// `ML-DSA-44` `ξ` + `64 B` `ML-KEM-768` `d ‖ z`).
    pub fn to_seed(&self) -> Zeroizing<[u8; HYBRID_DELEGATEE_SEED_BYTES]> {
        let mut out = Zeroizing::new([0u8; HYBRID_DELEGATEE_SEED_BYTES]);
        let mldsa_seed = self.signing_secret.ml_dsa_44().to_seed();
        let kem_seed = self.kem_secret.ml_kem_seed();
        if let Some(first) = out.get_mut(..32) {
            first.copy_from_slice(&*self.classical_seed);
        }
        if let Some(second) = out.get_mut(32..64) {
            second.copy_from_slice(&*mldsa_seed);
        }
        if let Some(third) = out.get_mut(64..128) {
            third.copy_from_slice(&*kem_seed);
        }
        out
    }

    /// Clone the public [`Delegation`].
    pub fn delegation(&self) -> Delegation {
        (*self.delegation).clone()
    }

    /// Borrow the public [`Delegation`].
    pub fn delegation_ref(&self) -> &Delegation {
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

    /// Get the delegator account verifier from this delegation.
    pub fn delegator_verifier(&self) -> AccountVerifier {
        self.delegation.delegator_verifier()
    }

    /// Borrow the hybrid session signing public key (`1,345` bytes).
    pub const fn signing_public_key(&self) -> &Secp256k1MlDsa44PublicKey {
        self.delegation.delegatee_signing_pubkey()
    }

    /// Return the classical `secp256k1` component (`33` bytes) of [`Self::signing_public_key`].
    pub const fn delegatee_public_key(&self) -> PublicKey<33> {
        self.delegation.delegatee_public_key()
    }

    /// Borrow the cached hybrid session `Secp256k1MlKem768PublicKey` (`1,217` bytes).
    pub fn kem_public_key_ref(&self) -> &Secp256k1MlKem768PublicKey {
        self.kem_secret.public_key_ref()
    }

    /// Clone the hybrid session `Secp256k1MlKem768PublicKey` (`1,217` bytes) bound to this key.
    pub fn kem_public_key(&self) -> Result<Secp256k1MlKem768PublicKey> {
        self.kem_secret.public_key()
    }

    /// Decapsulate a [`Secp256k1MlKem768Ciphertext`] under `domain` using this delegatee key.
    pub fn decapsulate_kem(
        &self,
        domain: &[u8],
        ciphertext: &Secp256k1MlKem768Ciphertext,
    ) -> Result<Zeroizing<[u8; HYBRID_KEM_SHARED_SECRET_BYTES]>> {
        self.kem_secret.decapsulate(domain, ciphertext)
    }

    /// Decrypt a post-quantum hybrid [`crate::ecc::kem::KemAeadCiphertext`] envelope with this
    /// delegatee key.
    pub fn decrypt_kem_aead(
        &self,
        sealed: &crate::ecc::kem::KemAeadCiphertext,
        aad: &[u8],
    ) -> Result<Vec<u8>> {
        crate::ecc::kem::decrypt_kem_aead(sealed, aad, &self.kem_secret)
    }

    /// Diffie-Hellman shared secret `x(P·d)` over [`Self::delegatee_public_key`]'s scalar `d`,
    /// zeroized on drop.
    pub fn diffie_hellman(
        &self,
        peer: &NonIdentityPoint<Secp256k1>,
    ) -> Zeroizing<[u8; SHARED_SECRET_BYTES]> {
        peer.shared_secret(&NonZeroScalar::from_secret_key(
            self.signing_secret.secp256k1(),
        ))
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

    /// Encode this delegatee key as a Base58Check JSON string for configuration persistence.
    pub fn dump(&self) -> Result<String> {
        let json = Zeroizing::new(serde_json::to_string(self).map_err(|_| Error::SerializeError)?);
        base58_monero::encode_check(json.as_bytes()).map_err(|_| Error::Encode)
    }
}
