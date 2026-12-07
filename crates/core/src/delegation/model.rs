use serde::Deserialize;
use serde::Serialize;

use super::pq::compute_delegatee_did;
use super::pq::compute_session_keys_digest;
use super::Account;
use crate::consts::TS_OFFSET_TOLERANCE_MS;
use crate::crypto::hybrid::sig::Secp256k1MlDsa44PublicKey;
use crate::dht::Did;
use crate::ecc::keys::AccountVerifier;
#[cfg(test)]
use crate::ecc::keys::SignatureAlgorithm;
use crate::ecc::keys::VerificationPublicKey;
use crate::ecc::PublicKey;
use crate::error::Error;
use crate::error::Result;
use crate::utils;

/// Format canonical v2 delegation fields (binding both `delegatee_did` and the `256`-bit
/// `session_keys_digest` commitment over `(Secp256k1MlDsa44PublicKey, delegatee_kem_digest)`) into
/// the signable ASCII payload string (#1402, #1410).
pub(super) fn pack_delegation_parts(
    algorithm: &str,
    delegator_did: Did,
    delegatee_did: Did,
    session_keys_digest: &[u8; 32],
    ts_ms: u64,
    ttl_ms: u64,
) -> String {
    format!(
        "rings-delegation-v2\n{algorithm}\n{delegator_did}\n{delegatee_did}\n0x{}\n{ts_ms}\n{ttl_ms}",
        hex::encode(session_keys_digest),
    )
}

/// Format a delegator [`Account`] and v2 delegation parameters into the signable payload string.
pub(super) fn pack_delegation(
    delegator: &Account,
    delegatee_did: Did,
    session_keys_digest: &[u8; 32],
    ts_ms: u64,
    ttl_ms: u64,
) -> String {
    let verifier = delegator.account_verifier();
    pack_delegation_parts(
        verifier.algorithm().as_str(),
        verifier.did(),
        delegatee_did,
        session_keys_digest,
        ts_ms,
        ttl_ms,
    )
}

/// How a verification treats a delegation's delegator authorization: the delegator's signature
/// over the delegation, the costly part of verifying it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DelegatorAuthorization {
    /// Verify the delegator's signature.
    Verify,
    /// The delegator's signature over this exact delegation was verified earlier: a delegation a
    /// link resolved from its lessor table (#1089). Only its expiry and the delegatee's hybrid
    /// signature remain to check. Crate-private, so that it comes only from
    /// `SlotEncoding::delegator_authorization`.
    Established,
}

/// Post-quantum hybrid session authorization signed by an [`Account`] delegator (#928, #1401,
/// #1402, #1410).
///
/// Basis & Wire Invariants:
/// - Embeds the explicit [`Secp256k1MlDsa44PublicKey`] (`1,345` bytes) for non-recoverable
///   conjunctive `secp256k1` + `ML-DSA-44` session signature verification.
/// - Commits the session's `1,217`-byte [`crate::crypto::hybrid::kem::Secp256k1MlKem768PublicKey`] via its
///   `32`-byte `Keccak-256` [`Self::delegatee_kem_digest`] so `MIN_MAX_MESSAGE_SIZE` (`16,346 B`)
///   remains strictly below the `16,384`-byte browser WebRTC data-channel floor even under
///   `7,856`-byte `SLH-DSA-SHA2-128s` root signatures.
/// - `delegator_signature` signs [`Self::pack`] (`rings-delegation-v2`), binding both
///   `delegatee_signing_pubkey` and `delegatee_kem_digest` with `256`-bit `Keccak-256` commitment
///   strength across all 8 classical and post-quantum [`Account`] schemes.
#[derive(Deserialize, Serialize, PartialEq, Eq, Debug, Clone)]
#[serde(try_from = "UncheckedDelegation")]
pub struct Delegation {
    /// Derived 20-byte delegatee DID committing to `(delegatee_signing_pubkey, delegatee_kem_digest)`.
    pub(super) delegatee_did: Did,
    /// Explicit hybrid session signing verification key (`1,345` bytes).
    pub(super) delegatee_signing_pubkey: Secp256k1MlDsa44PublicKey,
    /// `32`-byte `Keccak-256` commitment over the session's `Secp256k1MlKem768PublicKey`.
    pub(super) delegatee_kem_digest: [u8; 32],
    /// Account identity that authorized this delegation.
    pub(super) delegator: Account,
    /// Delegation lifetime in milliseconds.
    pub(super) ttl_ms: u64,
    /// Timestamp when the delegation was created in Unix epoch milliseconds.
    pub(super) ts_ms: u64,
    /// Delegator signature authorizing the delegatee key.
    pub(super) delegator_signature: Vec<u8>,
}

/// Raw deserialization mirror validated by [`Delegation::try_from`].
#[derive(Deserialize)]
#[serde(rename = "Delegation")]
struct UncheckedDelegation {
    /// Claimed delegatee DID checked against `(delegatee_signing_pubkey, delegatee_kem_digest)`.
    delegatee_did: Did,
    /// Embedded hybrid signing public key candidate.
    delegatee_signing_pubkey: Secp256k1MlDsa44PublicKey,
    /// Claimed `32`-byte KEM commitment digest.
    delegatee_kem_digest: [u8; 32],
    /// Claimed authorizing [`Account`].
    delegator: Account,
    /// Claimed TTL in milliseconds.
    ttl_ms: u64,
    /// Claimed creation timestamp in milliseconds.
    ts_ms: u64,
    /// Claimed delegator signature bytes.
    delegator_signature: Vec<u8>,
}

impl TryFrom<UncheckedDelegation> for Delegation {
    type Error = Error;

    fn try_from(raw: UncheckedDelegation) -> Result<Self> {
        Self::new(
            raw.delegatee_signing_pubkey,
            raw.delegatee_kem_digest,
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
    /// Construct a structurally validated [`Delegation`] whose `delegatee_did` is deterministically
    /// derived from `(delegatee_signing_pubkey, delegatee_kem_digest)`.
    pub fn new(
        delegatee_signing_pubkey: Secp256k1MlDsa44PublicKey,
        delegatee_kem_digest: [u8; 32],
        delegator: Account,
        ttl_ms: u64,
        ts_ms: u64,
        delegator_signature: Vec<u8>,
    ) -> Result<Self> {
        let expected_sig_len = delegator.account_verifier().algorithm().signature_len();
        if delegator_signature.len() != expected_sig_len {
            return Err(Error::Crypto(
                rings_crypto::error::CryptoError::VerifySignatureFailed,
            ));
        }
        let delegatee_did = compute_delegatee_did(&delegatee_signing_pubkey, &delegatee_kem_digest);
        Ok(Self {
            delegatee_did,
            delegatee_signing_pubkey,
            delegatee_kem_digest,
            delegator,
            ttl_ms,
            ts_ms,
            delegator_signature,
        })
    }

    /// Pack the domain-separated delegator identity, delegatee DID, `256`-bit session-keys
    /// commitment digest, and validity period for signature verification.
    pub fn pack(&self) -> Vec<u8> {
        let session_digest =
            compute_session_keys_digest(&self.delegatee_signing_pubkey, &self.delegatee_kem_digest);
        pack_delegation(
            &self.delegator,
            self.delegatee_did,
            &session_digest,
            self.ts_ms,
            self.ttl_ms,
        )
        .into_bytes()
    }

    /// Allocation-free strict upper bound on the Postcard-encoded byte length of `self`, valid
    /// even before `delegator_signature` length verification.
    pub(crate) fn encoded_upper_bound_bytes(&self) -> usize {
        // `delegatee_did` (20) + `delegatee_signing_pubkey` (`33 + 2 + 1312 = 1347`) +
        // `delegatee_kem_digest` (32) + widest `Account::MlDsa44` (`1 + 2 + 1312 = 1315`) +
        // `ttl_ms` (<= 10) + `ts_ms` (<= 10) + `delegator_signature` varint (<= 10) = 2744 <= 2800.
        2_800usize.saturating_add(self.delegator_signature.len())
    }

    /// Return the DID derived from the delegatee session keys.
    pub const fn delegatee_did(&self) -> Did {
        self.delegatee_did
    }

    /// Borrow the explicit hybrid delegatee signing public key (`1,345` bytes).
    pub const fn delegatee_signing_pubkey(&self) -> &Secp256k1MlDsa44PublicKey {
        &self.delegatee_signing_pubkey
    }

    /// Return the classical `secp256k1` component (`33` bytes) of [`Self::delegatee_signing_pubkey`].
    pub const fn delegatee_public_key(&self) -> PublicKey<33> {
        self.delegatee_signing_pubkey.secp256k1()
    }

    /// Return the `32`-byte `Keccak-256` commitment digest over the session's
    /// [`crate::crypto::hybrid::kem::Secp256k1MlKem768PublicKey`].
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

    /// Verify the delegator's cryptographic signature over this delegation's packed transcript and
    /// check `delegatee_did` binding, independent of wall-clock time.
    pub(super) fn verify_delegator_signature(&self) -> Result<()> {
        let expected_did =
            compute_delegatee_did(&self.delegatee_signing_pubkey, &self.delegatee_kem_digest);
        if self.delegatee_did != expected_did {
            return Err(Error::DelegateeKeyMismatch {
                expected: self.delegatee_did,
                actual: expected_did,
            });
        }
        let auth_bytes = self.pack();
        if !self
            .delegator
            .account_verifier()
            .verify(&auth_bytes, &self.delegator_signature)
        {
            return Err(Error::Crypto(
                rings_crypto::error::CryptoError::VerifySignatureFailed,
            ));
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

    /// Verify a `2,485`-byte hybrid message signature signed by the delegatee key under this
    /// delegation.
    pub fn verify(&self, msg: &[u8], sig: impl AsRef<[u8]>) -> Result<()> {
        self.verify_at(msg, sig, utils::get_epoch_ms())
    }

    /// Verify a `2,485`-byte hybrid message signature signed by the delegatee key at `at_ms`.
    pub fn verify_at(&self, msg: &[u8], sig: impl AsRef<[u8]>, at_ms: u128) -> Result<()> {
        self.verify_under(msg, sig, at_ms, DelegatorAuthorization::Verify)
    }

    /// Verify a `2,485`-byte hybrid message signature signed by the delegatee key at `at_ms` under
    /// `authorization`.
    ///
    /// Law: `verify_under(m, s, t, Established) = verify_at(m, s, t)` for every delegation whose
    /// delegator signature verifies; the validity window (`[ts_ms - TS_OFFSET_TOLERANCE_MS,
    /// ts_ms + ttl_ms]`) and both `secp256k1` + `ML-DSA-44` session signature halves are checked
    /// under both.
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
            return Err(Error::Crypto(
                rings_crypto::error::CryptoError::VerifySignatureFailed,
            ));
        }
        Ok(())
    }

    /// Verify `sig` over `msg` at `at_ms` under `authorization` and return the session's
    /// classical `secp256k1` [`PublicKey<33>`].
    pub(crate) fn signer_under(
        &self,
        msg: &[u8],
        sig: impl AsRef<[u8]>,
        at_ms: u128,
        authorization: DelegatorAuthorization,
    ) -> Result<PublicKey<33>> {
        self.verify_under(msg, sig, at_ms, authorization)?;
        Ok(self.delegatee_public_key())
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
    /// Construct a valid widest-width [`Secp256k1MlDsa44PublicKey`] for envelope supremum tests.
    fn widest_test_signing_pubkey() -> Secp256k1MlDsa44PublicKey {
        let k256 = crate::ecc::SecretKey::from_bytes([1u8; 32])
            .expect("scalar 1 is valid")
            .pubkey();
        let mldsa =
            crate::crypto::lattice::ml_dsa::MlDsa44PublicKey::from_boxed(Box::new([0u8; 1312]));
        Secp256k1MlDsa44PublicKey::new(k256, mldsa).expect("zero ML-DSA-44 pk decodes")
    }

    /// The delegation of the widest wire encoding: the widest account + signature pair
    /// (`Account::SlhDsaSha2_128s`, `32` public-key bytes + `7,856` signature bytes), a full
    /// `1,345`-byte `Secp256k1MlDsa44PublicKey`, `32`-byte `delegatee_kem_digest`, and every varint
    /// field at its maximum.
    pub(crate) fn widest_for_test() -> Self {
        let delegatee_signing_pubkey = Self::widest_test_signing_pubkey();
        let delegatee_kem_digest = [u8::MAX; 32];
        let delegatee_did = compute_delegatee_did(&delegatee_signing_pubkey, &delegatee_kem_digest);
        Self {
            delegatee_did,
            delegatee_signing_pubkey,
            delegatee_kem_digest,
            delegator: Account::SlhDsaSha2_128s(PublicKey([u8::MAX; 32])),
            ttl_ms: u64::MAX,
            ts_ms: u64::MAX,
            delegator_signature: vec![u8::MAX; SignatureAlgorithm::SlhDsaSha2_128s.signature_len()],
        }
    }

    /// A second widest delegation distinct from [`Self::widest_for_test`], so non-diagonal
    /// (`origin != hop`) envelope supremum and proof-bundle tests exercise distinct delegations.
    pub(crate) fn widest_distinct_for_test() -> Self {
        let delegatee_signing_pubkey = Self::widest_test_signing_pubkey();
        let delegatee_kem_digest = [u8::MAX - 1; 32];
        let delegatee_did = compute_delegatee_did(&delegatee_signing_pubkey, &delegatee_kem_digest);
        Self {
            delegatee_did,
            delegatee_kem_digest,
            ..Self::widest_for_test()
        }
    }

    /// The widest classical delegation (`Account::Bls12381`, `48` public-key bytes + `96`
    /// signature bytes).
    pub(crate) fn widest_classical_for_test() -> Self {
        Self {
            delegator: Account::Bls12381(PublicKey([u8::MAX; 48])),
            delegator_signature: vec![u8::MAX; SignatureAlgorithm::Bls12381.signature_len()],
            ..Self::widest_for_test()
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
