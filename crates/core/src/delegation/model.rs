use serde::Deserialize;
use serde::Serialize;

use super::Account;
use crate::consts::TS_OFFSET_TOLERANCE_MS;
use crate::dht::Did;
use crate::ecc::keys::AccountVerifier;
#[cfg(test)]
use crate::ecc::keys::SignatureAlgorithm;
use crate::ecc::keys::VerificationPublicKey;
use crate::ecc::signers;
use crate::ecc::PublicKey;
use crate::error::Error;
use crate::error::Result;
use crate::utils;

/// Format canonical v1 delegation fields (where `delegatee_did` already commits to all session
/// keys, as in [`super::HybridDelegation`]) into the signable payload string.
pub(super) fn pack_delegation_v1_parts(
    algorithm: &str,
    delegator_did: Did,
    delegatee_did: Did,
    ts_ms: u64,
    ttl_ms: u64,
) -> String {
    format!("rings-delegation-v1\n{algorithm}\n{delegator_did}\n{delegatee_did}\n{ts_ms}\n{ttl_ms}")
}

/// Format a delegator [`Account`] and v1 delegation parameters into the signable payload string.
pub(super) fn pack_delegation_v1(
    delegator: &Account,
    delegatee_did: Did,
    ts_ms: u64,
    ttl_ms: u64,
) -> String {
    let verifier = delegator.account_verifier();
    pack_delegation_v1_parts(
        verifier.algorithm().as_str(),
        verifier.did(),
        delegatee_did,
        ts_ms,
        ttl_ms,
    )
}

/// Format canonical v2 delegation fields (binding both `delegatee_did` and the `256`-bit
/// `delegatee_kem_digest` commitment over `Secp256k1MlKem768PublicKey`) into the signable payload
/// string.
pub(super) fn pack_delegation_parts(
    algorithm: &str,
    delegator_did: Did,
    delegatee_did: Did,
    delegatee_kem_digest: &[u8; 32],
    ts_ms: u64,
    ttl_ms: u64,
) -> String {
    format!(
        "rings-delegation-v2\n{algorithm}\n{delegator_did}\n{delegatee_did}\n0x{}\n{ts_ms}\n{ttl_ms}",
        hex::encode(delegatee_kem_digest),
    )
}

/// Format a delegator [`Account`] and v2 delegation parameters into the signable payload string.
pub(super) fn pack_delegation(
    delegator: &Account,
    delegatee_did: Did,
    delegatee_kem_digest: &[u8; 32],
    ts_ms: u64,
    ttl_ms: u64,
) -> String {
    let verifier = delegator.account_verifier();
    pack_delegation_parts(
        verifier.algorithm().as_str(),
        verifier.did(),
        delegatee_did,
        delegatee_kem_digest,
        ts_ms,
        ttl_ms,
    )
}

/// How a verification treats a delegation's delegator authorization: the delegator's signature
/// over the delegation, the costly part of verifying it (an ECDSA public-key recovery for a
/// secp256k1 delegator).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DelegatorAuthorization {
    /// Verify the delegator's signature.
    Verify,
    /// The delegator's signature over this exact delegation was verified earlier: a delegation a
    /// link resolved from its lessor table (#1089). Only its expiry and the delegatee's
    /// signature remain to check. Crate-private, so that it comes only from
    /// `SlotEncoding::delegator_authorization`.
    Established,
}

/// A serializable authorization proof signed by a delegator for a delegatee key.
///
/// Physical wire-size constraint (`#1402`): browser WebRTC data channels enforce a `16,384`-byte
/// message floor alongside `7,856`-byte `SLH-DSA-SHA2-128s` root signatures and `5,332`-byte
/// `ConnectNode` offers. [`Delegation`] therefore binds the session's `1,217`-byte
/// `Secp256k1MlKem768PublicKey` via its `32`-byte `Keccak-256` [`Self::delegatee_kem_digest`]
/// signed directly by `delegator` (`MIN_MAX_MESSAGE_SIZE = 14,874 < 16,384`), while
/// [`super::HybridDelegation`] provides the full inline `Secp256k1MlDsa44` carrier.
#[derive(Deserialize, Serialize, PartialEq, Eq, Debug, Clone)]
pub struct Delegation {
    /// DID derived from the delegatee public signing key.
    pub(super) delegatee_did: Did,
    /// `32`-byte `Keccak-256` commitment over the session's `Secp256k1MlKem768PublicKey`.
    pub(super) delegatee_kem_digest: [u8; 32],
    /// Account identity that authorized this delegation.
    pub(super) delegator: Account,
    /// Delegation lifetime.
    pub(super) ttl_ms: u64,
    /// Timestamp when the delegation was created in Unix epoch milliseconds.
    pub(super) ts_ms: u64,
    /// Delegator signature authorizing the delegatee key.
    pub(super) delegator_signature: Vec<u8>,
}

/// Saturating expiration instant `ts_ms + ttl_ms` in Unix epoch milliseconds.
pub(super) const fn delegation_expires_at_ms(ts_ms: u64, ttl_ms: u64) -> u128 {
    (ts_ms as u128).saturating_add(ttl_ms as u128)
}

/// Return whether a delegation stamped at `ts_ms` is not yet valid at `at_ms` beyond
/// [`TS_OFFSET_TOLERANCE_MS`].
pub(super) const fn delegation_not_yet_valid_at(ts_ms: u64, at_ms: u128) -> bool {
    (ts_ms as u128).saturating_sub(TS_OFFSET_TOLERANCE_MS) > at_ms
}

/// Return whether a delegation stamped at `(ts_ms, ttl_ms)` has expired at `at_ms`.
pub(super) const fn delegation_expired_at(ts_ms: u64, ttl_ms: u64, at_ms: u128) -> bool {
    at_ms > delegation_expires_at_ms(ts_ms, ttl_ms)
}

/// Enforce both ends of the validity window `[ts_ms - TS_OFFSET_TOLERANCE_MS, ts_ms + ttl_ms]`.
pub(super) const fn check_delegation_window_at(ts_ms: u64, ttl_ms: u64, at_ms: u128) -> Result<()> {
    if delegation_not_yet_valid_at(ts_ms, at_ms) {
        return Err(Error::DelegationNotYetValid);
    }
    if delegation_expired_at(ts_ms, ttl_ms, at_ms) {
        return Err(Error::DelegationExpired);
    }
    Ok(())
}

impl Delegation {
    /// Pack the domain-separated delegator identity, delegatee DID, KEM commitment digest, and
    /// validity period for signature verification.
    pub fn pack(&self) -> Vec<u8> {
        pack_delegation(
            &self.delegator,
            self.delegatee_did,
            &self.delegatee_kem_digest,
            self.ts_ms,
            self.ttl_ms,
        )
        .into_bytes()
    }

    /// Allocation-free strict upper bound on the Postcard-encoded byte length of `self`, valid
    /// even before `delegator_signature` length verification.
    pub(crate) fn encoded_upper_bound_bytes(&self) -> usize {
        // `delegatee_did` (20) + `delegatee_kem_digest` (32) + widest `Account::MlDsa44`
        // (`1 + 2 + 1312 = 1315`) + `ttl_ms` (<= 10) + `ts_ms` (<= 10) + `delegator_signature`
        // varint (<= 10) = 1397 <= 1432.
        1_432usize.saturating_add(self.delegator_signature.len())
    }

    /// Return the DID derived from the delegatee public signing key.
    pub fn delegatee_did(&self) -> Did {
        self.delegatee_did
    }

    /// Return the `32`-byte `Keccak-256` commitment digest over the session's
    /// [`crate::ecc::kem::Secp256k1MlKem768PublicKey`].
    pub const fn delegatee_kem_digest(&self) -> [u8; 32] {
        self.delegatee_kem_digest
    }

    /// Return the Unix epoch millisecond at which this delegation became valid.
    pub const fn created_at_ms(&self) -> u128 {
        self.ts_ms as u128
    }

    /// Return the authorized lifetime of this delegation in milliseconds.
    pub const fn ttl_ms(&self) -> u64 {
        self.ttl_ms
    }

    /// Return the Unix epoch millisecond at which this delegation expires.
    pub const fn expires_at_ms(&self) -> u128 {
        delegation_expires_at_ms(self.ts_ms, self.ttl_ms)
    }

    /// Check whether this delegation is not yet valid at `at_ms`, allowing up to
    /// [`TS_OFFSET_TOLERANCE_MS`] of future clock skew.
    pub const fn is_not_yet_valid_at(&self, at_ms: u128) -> bool {
        delegation_not_yet_valid_at(self.ts_ms, at_ms)
    }

    /// Check whether this delegation has expired.
    pub fn is_expired(&self) -> bool {
        self.is_expired_at(utils::get_epoch_ms())
    }

    /// Check whether this delegation had expired at the instant `at_ms`.
    pub const fn is_expired_at(&self, at_ms: u128) -> bool {
        delegation_expired_at(self.ts_ms, self.ttl_ms, at_ms)
    }

    /// Verify the delegator's cryptographic signature over this delegation's packed transcript,
    /// independent of wall-clock time.
    pub(super) fn verify_delegator_signature(&self) -> Result<()> {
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

    /// Enforce both ends of the validity interval `[ts_ms - TS_OFFSET_TOLERANCE_MS, ts_ms + ttl_ms]`.
    pub(crate) fn check_validity_window_at(&self, at_ms: u128) -> Result<()> {
        check_delegation_window_at(self.ts_ms, self.ttl_ms, at_ms)
    }

    /// Verify that the delegator authorized this currently live delegation.
    pub fn verify_delegator_authorization(&self) -> Result<()> {
        self.verify_delegator_authorization_at(utils::get_epoch_ms())
    }

    /// Verify that the delegator authorized this delegation and that `at_ms` falls within its
    /// validity window `[ts_ms - TS_OFFSET_TOLERANCE_MS, ts_ms + ttl_ms]`.
    pub fn verify_delegator_authorization_at(&self, at_ms: u128) -> Result<()> {
        self.check_validity_window_at(at_ms)?;
        self.verify_delegator_signature()
    }

    /// Verify a message signed by the delegatee key under this delegation.
    pub fn verify(&self, msg: &[u8], sig: impl AsRef<[u8]>) -> Result<()> {
        self.verify_at(msg, sig, utils::get_epoch_ms())
    }

    /// Verify a message signed by the delegatee key at `at_ms`: the delegation must
    /// have been live then, whatever it is now.
    pub fn verify_at(&self, msg: &[u8], sig: impl AsRef<[u8]>, at_ms: u128) -> Result<()> {
        self.verify_under(msg, sig, at_ms, DelegatorAuthorization::Verify)
    }

    /// Verify a message signed by the delegatee key at `at_ms` under `authorization`: the
    /// delegation must have been live then, and its delegator's signature is verified unless
    /// `authorization` is [`DelegatorAuthorization::Established`].
    ///
    /// Law: `verify_under(m, s, t, Established) = verify_at(m, s, t)` for every delegation whose
    /// delegator signature verifies; the validity window (`[ts_ms - TS_OFFSET_TOLERANCE_MS,
    /// ts_ms + ttl_ms]`) and the delegatee's signature are checked under both.
    pub(crate) fn verify_under(
        &self,
        msg: &[u8],
        sig: impl AsRef<[u8]>,
        at_ms: u128,
        authorization: DelegatorAuthorization,
    ) -> Result<()> {
        self.signer_under(msg, sig, at_ms, authorization).map(drop)
    }

    /// The delegatee key that signed `msg` with `sig` at `at_ms` under `authorization`: the key
    /// `sig` recovers to, once [`Self::verify_under`]'s checks pass, recovered once.
    ///
    /// Law: `verify_under(m, s, t, a) = signer_under(m, s, t, a).map(drop)`, and `Ok(k)` implies
    /// `Did::from(k.address()) = self.delegatee_did`.
    pub(crate) fn signer_under(
        &self,
        msg: &[u8],
        sig: impl AsRef<[u8]>,
        at_ms: u128,
        authorization: DelegatorAuthorization,
    ) -> Result<PublicKey<33>> {
        match authorization {
            DelegatorAuthorization::Verify => self.verify_delegator_authorization_at(at_ms)?,
            DelegatorAuthorization::Established => self.check_validity_window_at(at_ms)?,
        }
        signers::secp256k1::recover(msg, sig)
            .ok()
            .filter(|key| Did::from(key.address()) == self.delegatee_did)
            .ok_or(Error::VerifySignatureFailed)
    }

    /// Verify both the delegator authorization (and validity window at `at_ms`) and the delegatee
    /// signature `sig` over `msg`, returning the recovered delegatee secp256k1 [`PublicKey<33>`].
    pub fn recover_signer_at(
        &self,
        msg: &[u8],
        sig: impl AsRef<[u8]>,
        at_ms: u128,
    ) -> Result<PublicKey<33>> {
        self.signer_under(msg, sig, at_ms, DelegatorAuthorization::Verify)
    }

    /// Verify the delegation validity window at `at_ms` (assuming delegator authorization was
    /// already verified and cached) and the delegatee signature `sig` over `msg`, returning the
    /// recovered delegatee secp256k1 [`PublicKey<33>`].
    pub fn recover_established_signer_at(
        &self,
        msg: &[u8],
        sig: impl AsRef<[u8]>,
        at_ms: u128,
    ) -> Result<PublicKey<33>> {
        self.signer_under(msg, sig, at_ms, DelegatorAuthorization::Established)
    }

    /// Get the legacy secp256k1-compatible delegator public key.
    ///
    /// Use [`Delegation::delegator_verification_pubkey`] for typed delegator verification keys.
    pub fn delegator_pubkey(&self) -> Result<PublicKey<33>> {
        match self.delegator_verification_pubkey()? {
            VerificationPublicKey::Secp256k1(pk)
            | VerificationPublicKey::Eip191(pk)
            | VerificationPublicKey::Bip137(pk) => Ok(pk),
            VerificationPublicKey::Secp256r1(_)
            | VerificationPublicKey::Ed25519(_)
            | VerificationPublicKey::Bls12381(_)
            | VerificationPublicKey::MlDsa44(_)
            | VerificationPublicKey::SlhDsaSha2_128s(_) => Err(Error::UnknownAccount),
        }
    }

    /// Get the typed delegator verification public key from this delegation proof.
    pub fn delegator_verification_pubkey(&self) -> Result<VerificationPublicKey> {
        self.delegator
            .account_verifier()
            .verification_key_from_signature(&self.pack(), &self.delegator_signature)
    }

    /// Get the typed account verifier.
    pub fn delegator_verifier(&self) -> AccountVerifier {
        self.delegator.account_verifier()
    }

    /// Borrow the authorizing [`Account`].
    pub const fn delegator(&self) -> &Account {
        &self.delegator
    }

    /// Get the DID of the delegator that authorized this delegation.
    pub fn delegator_did(&self) -> Did {
        self.delegator.account_verifier().did()
    }
}

#[cfg(test)]
impl Delegation {
    /// The delegation of the widest wire encoding: the widest account + signature pair
    /// (`Account::SlhDsaSha2_128s`, `32` public-key bytes + `7,856` signature bytes) and every
    /// varint field at its maximum.
    ///
    /// It authorizes nothing; it witnesses the envelope bounds of `consts`, which take its
    /// encoded size in both delegation slots. That it is the widest is itself witnessed by
    /// `test_the_widest_delegation_bounds_every_account`.
    pub(crate) fn widest_for_test() -> Self {
        Self {
            delegatee_did: Did::from(u32::MAX),
            delegatee_kem_digest: [u8::MAX; 32],
            delegator: Account::SlhDsaSha2_128s(PublicKey([u8::MAX; 32])),
            ttl_ms: u64::MAX,
            ts_ms: u64::MAX,
            delegator_signature: vec![u8::MAX; SignatureAlgorithm::SlhDsaSha2_128s.signature_len()],
        }
    }

    /// A second widest delegation distinct from [`Self::widest_for_test`], so non-diagonal
    /// (`origin != hop`) envelope supremum tests exercise `PacketRoute::Forwarded`.
    pub(crate) fn widest_distinct_for_test() -> Self {
        Self {
            delegatee_did: Did::from(u32::MAX - 1),
            ..Self::widest_for_test()
        }
    }

    /// The widest classical delegation (`Account::Bls12381`, `48` public-key bytes + `96`
    /// signature bytes).
    pub(crate) fn widest_classical_for_test() -> Self {
        Self {
            delegatee_did: Did::from(u32::MAX),
            delegatee_kem_digest: [u8::MAX; 32],
            delegator: Account::Bls12381(PublicKey([u8::MAX; 48])),
            ttl_ms: u64::MAX,
            ts_ms: u64::MAX,
            delegator_signature: vec![u8::MAX; SignatureAlgorithm::Bls12381.signature_len()],
        }
    }

    /// Widest `SLH-DSA-SHA2-128s` delegation parameterized by `pk_bytes` for distinct-delegator
    /// proof-bundle capacity tests.
    pub(crate) fn widest_with_slh_pubkey_for_test(pk_bytes: [u8; 32]) -> Self {
        Self {
            delegator: Account::SlhDsaSha2_128s(PublicKey(pk_bytes)),
            ..Self::widest_for_test()
        }
    }
}
