use rand::CryptoRng;
use rand::RngCore;
use rings_derive::wasm_export;
use zeroize::Zeroizing;

use super::model::pack_delegation;
use super::pq::compute_delegatee_did;
use super::pq::compute_session_keys_digest;
use super::pq::expand_seed_128;
use super::pq::CLASSICAL_MASTER_SEED_BYTES;
use super::pq::HYBRID_DELEGATEE_SEED_BYTES;
use super::Account;
use super::DelegateeKey;
use super::Delegation;
use crate::consts::DEFAULT_DELEGATION_TTL_MS;
use crate::crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use crate::crypto::hybrid::sig::Secp256k1MlDsa44SecretKey;
use crate::error::Result;
use crate::utils;
use crate::utils::SystemEntropy;

/// Canonical sum type representing the delegator identity source in [`DelegationBuilder`].
enum DelegatorInput {
    /// Already-validated [`Account`] value.
    Account(Account),
    /// Unparsed `(entity, algorithm)` string pair supplied across FFI/WASM boundaries.
    Raw {
        /// Encoded delegator account entity string.
        entity: String,
        /// Lowercase delegator signature algorithm string.
        alg: String,
    },
}

impl DelegatorInput {
    /// Resolve this input into a validated [`Account`].
    fn resolve(&self) -> Result<Account> {
        match self {
            Self::Account(account) => Ok(account.clone()),
            Self::Raw { entity, alg } => Account::try_from((entity.clone(), alg.clone())),
        }
    }
}

/// Builder assembling a post-quantum hybrid [`DelegateeKey`] from an external wallet or
/// post-quantum [`Account`] authorization (`#928`, `#1401`, `#1402`, `#1410`).
#[wasm_export]
pub struct DelegationBuilder {
    /// Zeroizing `32`-byte master seed for domain-separated `secp256k1` signing & KEM subkeys.
    classical_seed: Zeroizing<[u8; CLASSICAL_MASTER_SEED_BYTES]>,
    /// Ephemeral hybrid session signing secret key.
    signing_secret: Secp256k1MlDsa44SecretKey,
    /// Ephemeral hybrid session KEM secret key.
    kem_secret: Secp256k1MlKem768SecretKey,
    /// Delegator identity representation without mutually exclusive optional fields.
    delegator: DelegatorInput,
    /// Requested delegation time-to-live in milliseconds.
    ttl_ms: u64,
    /// Creation timestamp in Unix epoch milliseconds.
    ts_ms: u64,
    /// Attached delegator signature over [`Self::unsigned_proof`].
    delegator_signature: Vec<u8>,
}

#[wasm_export]
impl DelegationBuilder {
    /// Create a new [`DelegationBuilder`] generating fresh hybrid session keys from
    /// [`SystemEntropy`].
    pub fn new(delegator_entity: String, delegator_type: String) -> DelegationBuilder {
        let mut rng = SystemEntropy;
        loop {
            if let Ok(builder) =
                Self::new_with_rng(delegator_entity.clone(), delegator_type.clone(), &mut rng)
            {
                return builder;
            }
        }
    }

    /// Construct the validated domain-separated ASCII proof string that the external account must
    /// sign, failing closed on malformed delegator inputs instead of substituting `Did::default()`.
    pub fn unsigned_proof(&self) -> Result<String> {
        self.try_unsigned_proof()
    }

    /// Set the delegator signature authorizing this delegation.
    pub fn set_delegator_signature(mut self, delegator_signature: Vec<u8>) -> Self {
        self.delegator_signature = delegator_signature;
        self
    }

    /// Set the delegation lifetime in milliseconds.
    pub fn set_ttl(mut self, ttl_ms: u64) -> Self {
        self.ttl_ms = ttl_ms;
        self
    }

    /// Verify the authorization as of now and build the [`DelegateeKey`].
    pub fn build(self) -> Result<DelegateeKey> {
        self.build_at(utils::get_epoch_ms())
    }
}

impl DelegationBuilder {
    /// Sample a fresh `128`-byte seed from `rng` and construct a [`DelegationBuilder`] over
    /// `delegator`.
    fn with_delegator_and_rng(
        delegator: DelegatorInput,
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<Self> {
        let mut seed = Zeroizing::new([0u8; HYBRID_DELEGATEE_SEED_BYTES]);
        rng.fill_bytes(&mut *seed);
        let (classical_seed, signing_secret, kem_secret) = expand_seed_128(&seed)?;
        Ok(Self {
            classical_seed,
            signing_secret,
            kem_secret,
            delegator,
            ttl_ms: DEFAULT_DELEGATION_TTL_MS,
            ts_ms: u64::try_from(utils::get_epoch_ms()).unwrap_or(u64::MAX),
            delegator_signature: Vec::new(),
        })
    }

    /// Create a new [`DelegationBuilder`] using an explicit cryptographic RNG.
    pub fn new_with_rng(
        delegator_entity: String,
        delegator_type: String,
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<Self> {
        Self::with_delegator_and_rng(
            DelegatorInput::Raw {
                entity: delegator_entity,
                alg: delegator_type,
            },
            rng,
        )
    }

    /// Create a new [`DelegationBuilder`] directly for an already-typed [`Account`] using an
    /// explicit cryptographic RNG.
    pub fn from_account_with_rng(
        delegator: Account,
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<Self> {
        Self::with_delegator_and_rng(DelegatorInput::Account(delegator), rng)
    }

    /// Construct the validated unsigned proof string for external signing.
    pub fn try_unsigned_proof(&self) -> Result<String> {
        let delegator = self.delegator.resolve()?;
        let sig_pk = self.signing_secret.public_key()?;
        let kem_digest = self.kem_secret.commitment_digest();
        let delegatee_did = compute_delegatee_did(&sig_pk, &kem_digest);
        let session_digest = compute_session_keys_digest(&sig_pk, &kem_digest);
        Ok(pack_delegation(
            &delegator,
            delegatee_did,
            &session_digest,
            self.ts_ms,
            self.ttl_ms,
        ))
    }

    /// Set the delegation creation timestamp in milliseconds since the Unix epoch.
    pub fn set_ts(mut self, ts_ms: u128) -> Self {
        self.ts_ms = u64::try_from(ts_ms).unwrap_or(u64::MAX);
        self
    }

    /// Verify the authorization at `at_ms` and build the [`DelegateeKey`].
    pub fn build_at(self, at_ms: u128) -> Result<DelegateeKey> {
        let delegator = self.delegator.resolve()?;
        let sig_pk = self.signing_secret.public_key()?;
        let kem_digest = self.kem_secret.commitment_digest();
        let delegation = Delegation::new(
            sig_pk,
            kem_digest,
            delegator,
            self.ttl_ms,
            self.ts_ms,
            self.delegator_signature,
        )?;
        delegation.verify_delegator_authorization_at(at_ms)?;
        let built = DelegateeKey::from_verified_parts(
            delegation,
            self.classical_seed,
            self.signing_secret,
            self.kem_secret,
        );
        built.verify_binding()?;
        Ok(built)
    }
}
