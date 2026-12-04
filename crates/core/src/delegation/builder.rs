use rings_derive::wasm_export;

use super::model::pack_delegation;
use super::Account;
use super::DelegateeKey;
use super::Delegation;
use crate::consts::DEFAULT_DELEGATION_TTL_MS;
use crate::ecc::kem::Secp256k1MlKem768SecretKey;
use crate::error::Result;
use crate::utils;
use crate::utils::SystemEntropy;

/// Builds a [`DelegateeKey`] from an external account authorization.
#[wasm_export]
pub struct DelegationBuilder {
    /// Ephemeral `secp256k1` + independent `ML-KEM-768` session secret key generated for the delegatee.
    delegatee_kem_key: Secp256k1MlKem768SecretKey,
    /// `32`-byte `Keccak-256` commitment over `delegatee_kem_key`'s hybrid KEM public key.
    delegatee_kem_digest: [u8; 32],
    /// Encoded delegator account identifier (e.g. address or public key).
    delegator_entity: String,
    /// Lowercase signature algorithm name for the delegator account.
    delegator_type: String,
    /// Requested delegation time-to-live in milliseconds.
    ttl_ms: u64,
    /// Creation timestamp in Unix epoch milliseconds.
    ts_ms: u64,
    /// Delegator signature bytes over the unsigned delegation proof.
    delegator_signature: Vec<u8>,
}

#[wasm_export]
impl DelegationBuilder {
    /// Create a new `DelegationBuilder`.
    ///
    /// `delegator_type` is the lowercase account algorithm name and `delegator_entity` is the encoded
    /// entity accepted by that account algorithm.
    pub fn new(delegator_entity: String, delegator_type: String) -> DelegationBuilder {
        let mut rng = SystemEntropy;
        let delegatee_kem_key = loop {
            if let Ok(key) = Secp256k1MlKem768SecretKey::random_with_rng(&mut rng) {
                break key;
            }
        };
        let delegatee_kem_digest = delegatee_kem_key.commitment_digest();
        Self {
            delegatee_kem_key,
            delegatee_kem_digest,
            delegator_entity,
            delegator_type,
            ttl_ms: DEFAULT_DELEGATION_TTL_MS,
            ts_ms: u64::try_from(utils::get_epoch_ms()).unwrap_or(u64::MAX),
            delegator_signature: vec![],
        }
    }

    /// Construct the proof string that the external account must sign.
    pub fn unsigned_proof(&self) -> String {
        self.try_unsigned_proof().unwrap_or_else(|_| {
            let delegatee_did = self.delegatee_kem_key.secp256k1().address().into();
            super::model::pack_delegation_parts(
                &self.delegator_type,
                crate::dht::Did::default(),
                delegatee_did,
                &self.delegatee_kem_digest,
                self.ts_ms,
                self.ttl_ms,
            )
        })
    }

    /// Set the delegator signature authorizing this delegation.
    pub fn set_delegator_signature(mut self, delegator_signature: Vec<u8>) -> Self {
        self.delegator_signature = delegator_signature;
        self
    }

    /// Set the delegation lifetime.
    pub fn set_ttl(mut self, ttl_ms: u64) -> Self {
        self.ttl_ms = ttl_ms;
        self
    }

    /// Verify the authorization and build the delegatee key.
    pub fn build(self) -> Result<DelegateeKey> {
        let now_ms = utils::get_epoch_ms();
        self.build_at(now_ms)
    }
}

impl DelegationBuilder {
    /// Construct the proof string that the external account must sign, validating the
    /// `(delegator_entity, delegator_type)` account pair upfront.
    pub fn try_unsigned_proof(&self) -> Result<String> {
        let delegatee_did = self.delegatee_kem_key.secp256k1().address().into();
        let delegator =
            Account::try_from((self.delegator_entity.clone(), self.delegator_type.clone()))?;
        Ok(pack_delegation(
            &delegator,
            delegatee_did,
            &self.delegatee_kem_digest,
            self.ts_ms,
            self.ttl_ms,
        ))
    }

    /// Set the delegation creation timestamp in milliseconds since the Unix epoch.
    pub fn set_ts(mut self, ts_ms: u128) -> Self {
        self.ts_ms = u64::try_from(ts_ms).unwrap_or(u64::MAX);
        self
    }

    /// Verify the authorization at `at_ms` and build the delegatee key.
    pub fn build_at(self, at_ms: u128) -> Result<DelegateeKey> {
        let delegator = Account::try_from((self.delegator_entity, self.delegator_type))?;
        let delegation = Delegation {
            delegatee_did: self.delegatee_kem_key.secp256k1().address().into(),
            delegatee_kem_digest: self.delegatee_kem_digest,
            delegator,
            ttl_ms: self.ttl_ms,
            ts_ms: self.ts_ms,
            delegator_signature: self.delegator_signature,
        };

        delegation.verify_delegator_authorization_at(at_ms)?;
        Ok(DelegateeKey::from_kem_parts(
            delegation,
            self.delegatee_kem_key,
        ))
    }
}
