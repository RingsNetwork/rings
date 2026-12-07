#![deny(missing_docs)]

//! Implementation of Message Verification.
//!
//! A [`MessageVerification`] is a delegatee signature over a *domain-separated* transcript:
//!
//! ```text
//! transcript(d, ts, ttl, m) = len(tag(d)) || tag(d) || network_id(d) || ts || ttl || m
//! ```
//!
//! where `d : SigningDomain = (tag, network_id)` names the message family and the overlay, all
//! integers are big-endian, and `len(tag)` is one byte. The length prefix makes the tag component
//! prefix-free, so transcripts of distinct domains never collide for any `m`. Binding `network_id`
//! makes a signature non-portable across overlays that share a delegatee key; binding the tag makes
//! it non-portable across message families that share a signing surface.
//!
//! Authority: every signature is issued by a [`MessageSigner`], a delegatee key paired with the
//! overlay it acts in, and every verification is performed against the *receiver's* domain, never
//! against a value carried in the message. A type that embeds a verification implements
//! [`MessageVerificationExt`] with its own [`DomainTag`] and verifies under the receiver's
//! `network_id`.

use std::borrow::Borrow;

use serde::Deserialize;
use serde::Serialize;

use crate::consts::DEFAULT_TTL_MS;
use crate::consts::MAX_TTL_MS;
use crate::consts::TS_OFFSET_TOLERANCE_MS;
use crate::delegation::DelegateeKey;
use crate::delegation::Delegation;
use crate::delegation::DelegatorAuthorization;
use crate::dht::Did;
use crate::ecc::PublicKey;
use crate::error::Result;
use crate::utils::get_epoch_ms;

/// Name of one signed message family; the first component of a [`SigningDomain`].
///
/// Law: `label.len() <= u8::MAX`, so the label fits its one-byte length prefix in the
/// transcript. Construct tags with [`domain_tag!`](crate::domain_tag), which enforces the law at
/// compile time; [`DomainTag::new`] enforces the same precondition at runtime when called outside a
/// `const` context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DomainTag(&'static str);

impl DomainTag {
    /// Name a message family.
    ///
    /// # Panics
    ///
    /// Panics (or fails `const` evaluation) if `label.len() > u8::MAX as usize`, because the
    /// signing transcript prefixes `label` with a one-byte length.
    pub const fn new(label: &'static str) -> Self {
        assert!(
            label.len() <= u8::MAX as usize,
            "domain tag label must fit its one-byte length prefix"
        );
        Self(label)
    }

    /// The label bytes.
    pub const fn as_bytes(self) -> &'static [u8] {
        self.0.as_bytes()
    }

    /// The label as one byte, valid by the constructor law.
    const fn len_byte(self) -> u8 {
        self.0.len() as u8
    }
}

/// Name a message family from a literal in a `const`, so a label longer than the one-byte
/// length prefix allows is refused at compile time.
#[macro_export]
macro_rules! domain_tag {
    ($label:literal) => {{
        const TAG: $crate::message::DomainTag = $crate::message::DomainTag::new($label);
        TAG
    }};
}

/// The message family and overlay a signature transcript is bound to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SigningDomain {
    /// Domain tag identifying the message family.
    tag: DomainTag,
    /// Overlay network identifier separating signatures across networks.
    network_id: u32,
}

impl SigningDomain {
    /// Bind a message family to an overlay.
    pub const fn new(tag: DomainTag, network_id: u32) -> Self {
        Self { tag, network_id }
    }

    /// The message family.
    pub const fn tag(self) -> DomainTag {
        self.tag
    }

    /// The overlay.
    pub const fn network_id(self) -> u32 {
        self.network_id
    }

    /// The signed bytes for `data` stamped `(ts_ms, ttl_ms)` under this domain.
    ///
    /// Law (injectivity & durable-proof stability): `transcript(d, ts, ttl, m) = transcript(d', ts', ttl', m')`
    /// implies `(d, ts, ttl, m) = (d', ts', ttl', m')`, because every component before `m` has a
    /// fixed width or a length prefix. `ts_ms` is encoded in its historical 16-byte big-endian
    /// `u128` width (`u128::from(ts_ms).to_be_bytes()`) so persisted pre-`v7` `SignedDataMutation`
    /// and `SignedDescriptor` proofs continue to verify seamlessly after `MessageVerification.ts_ms`
    /// narrowed to `u64` on the wire.
    pub(crate) fn transcript(self, data: &[u8], ts_ms: u64, ttl_ms: u64) -> Vec<u8> {
        let tag = self.tag.as_bytes();
        let mut msg = Vec::with_capacity(1 + tag.len() + 4 + 16 + 8 + data.len());

        msg.push(self.tag.len_byte());
        msg.extend_from_slice(tag);
        msg.extend_from_slice(&self.network_id.to_be_bytes());
        msg.extend_from_slice(&u128::from(ts_ms).to_be_bytes());
        msg.extend_from_slice(&ttl_ms.to_be_bytes());
        msg.extend_from_slice(data);

        msg
    }
}

/// A delegatee key acting inside one overlay: the authority that issues every
/// [`MessageVerification`] a node signs.
///
/// Signing is the map `(delegatee_key, network_id) × (tag, data) → MessageVerification`. This
/// type fixes the first component, so message constructors take one authority instead of a key
/// and an overlay that could be paired inconsistently. `S` is how the key is held: a borrowed
/// authority `MessageSigner<&DelegateeKey>` is `Copy` and is what signing functions take; an owned
/// authority `MessageSigner<DelegateeKey>` is what long-lived runtimes store, so the pairing is
/// never split across two fields.
///
/// Law: copying or cloning an authority is semantically invisible, since it names the same key
/// and the same overlay.
#[derive(Clone, Copy, Debug)]
pub struct MessageSigner<S> {
    /// Owned or borrowed delegatee signing key.
    delegatee_key: S,
    /// Overlay network identifier bound into every signature produced by this signer.
    network_id: u32,
}

impl<S> MessageSigner<S>
where S: Borrow<DelegateeKey>
{
    /// Let `delegatee_key` sign on behalf of the overlay `network_id`.
    pub const fn new(delegatee_key: S, network_id: u32) -> Self {
        Self {
            delegatee_key,
            network_id,
        }
    }

    /// Borrow the underlying [`DelegateeKey`].
    fn delegatee_key(&self) -> &DelegateeKey {
        self.delegatee_key.borrow()
    }

    /// The public key of the session this authority signs with.
    pub fn delegatee_public_key(&self) -> PublicKey<33> {
        self.delegatee_key().delegatee_public_key()
    }

    /// The hybrid `Secp256k1MlKem768PublicKey` committed by the session this authority signs with.
    pub fn kem_public_key(&self) -> Result<crate::crypto::hybrid::kem::Secp256k1MlKem768PublicKey> {
        self.delegatee_key().kem_public_key()
    }

    /// The delegation authorizing the session this authority signs with.
    pub fn delegation(&self) -> Delegation {
        self.delegatee_key().delegation()
    }

    /// The overlay this authority signs for.
    pub const fn network_id(&self) -> u32 {
        self.network_id
    }

    /// The account DID that authorized the delegatee key.
    pub fn delegator_did(&self) -> Did {
        self.delegatee_key().delegator_did()
    }

    /// This authority borrowing its key: the form signing functions take.
    pub fn by_ref(&self) -> MessageSigner<&DelegateeKey> {
        MessageSigner::new(self.delegatee_key(), self.network_id)
    }

    /// This authority owning a copy of its key: the form long-lived runtimes store.
    pub fn owned(&self) -> MessageSigner<DelegateeKey> {
        MessageSigner::new(self.delegatee_key().clone(), self.network_id)
    }

    /// Sign `data` as a member of the message family `tag` inside this overlay, stamped with
    /// the current time and the default TTL.
    pub fn sign(&self, tag: DomainTag, data: &[u8]) -> Result<MessageVerification> {
        self.sign_at(tag, data, get_epoch_ms())
    }

    /// Sign `data` as a member of the message family `tag` inside this overlay, stamped with
    /// the instant `ts_ms` and the default TTL.
    pub fn sign_at(&self, tag: DomainTag, data: &[u8], ts_ms: u128) -> Result<MessageVerification> {
        let domain = SigningDomain::new(tag, self.network_id);
        let ttl_ms = DEFAULT_TTL_MS;
        let ts_u64 = u64::try_from(ts_ms).unwrap_or(u64::MAX);
        let msg = domain.transcript(data, ts_u64, ttl_ms);
        Ok(MessageVerification {
            delegation: self.delegatee_key().delegation(),
            sig: self.delegatee_key().sign(&msg)?,
            ttl_ms,
            ts_ms: ts_u64,
        })
    }

    /// Sign `data` as a member of the message family `tag` inside this overlay at `ts_ms` using
    /// an explicit cryptographic `rng` (enabling deterministic cross-crate wire golden fixtures).
    pub fn sign_at_with_rng(
        &self,
        tag: DomainTag,
        data: &[u8],
        ts_ms: u128,
        rng: &mut (impl rand::RngCore + rand::CryptoRng),
    ) -> Result<MessageVerification> {
        let domain = SigningDomain::new(tag, self.network_id);
        let ttl_ms = DEFAULT_TTL_MS;
        let ts_u64 = u64::try_from(ts_ms).unwrap_or(u64::MAX);
        let msg = domain.transcript(data, ts_u64, ttl_ms);
        Ok(MessageVerification {
            delegation: self.delegatee_key().delegation(),
            sig: self.delegatee_key().sign_with_rng(&msg, rng)?.to_vec(),
            ttl_ms,
            ts_ms: ts_u64,
        })
    }
}

/// Message Verification is based on session, and sig.
/// it also included ttl time and created ts.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct MessageVerification {
    /// The [Delegation] of the [DelegateeKey]. Used to identify a sender and verify the signature.
    pub delegation: Delegation,
    /// The time to live of the message in milliseconds.
    pub ttl_ms: u64,
    /// The timestamp of the message in Unix epoch milliseconds.
    pub ts_ms: u64,
    /// The signature of the message. Signed by [DelegateeKey]. Can be verified by [Delegation].
    pub sig: Vec<u8>,
}

/// Canonical liveness window check shared by [`MessageVerification`] and link-MAC hop proofs:
/// `ttl_ms <= MAX_TTL_MS`, `ts_ms - TS_OFFSET_TOLERANCE_MS <= now_ms`, and `now_ms <= ts_ms + ttl_ms`.
pub(crate) const fn is_proof_stamp_live_at(ttl_ms: u64, ts_ms: u64, now_ms: u128) -> bool {
    ttl_ms <= MAX_TTL_MS
        && (ts_ms as u128).saturating_sub(TS_OFFSET_TOLERANCE_MS) <= now_ms
        && now_ms <= (ts_ms as u128).saturating_add(ttl_ms as u128)
}

impl MessageVerification {
    /// Verify the signature over `data` under the receiver's `domain`, with the signing session
    /// judged as of now.
    pub fn verify(&self, domain: SigningDomain, data: &[u8]) -> bool {
        self.verify_at(domain, data, get_epoch_ms())
    }

    /// Verify the signature over `data` under the receiver's `domain`, with the signing session
    /// judged as of the instant `at_ms`.
    ///
    /// Post: `true` implies the session was authorized and live at `at_ms` and signed the
    /// transcript of `(domain, data, ts_ms, ttl_ms)`. Proof liveness is not judged here; see
    /// [`Self::is_live_at`].
    pub fn verify_at(&self, domain: SigningDomain, data: &[u8], at_ms: u128) -> bool {
        self.verify_under(domain, data, at_ms, DelegatorAuthorization::Verify)
    }

    /// The classical `secp256k1` session public key component of the hybrid delegatee key that
    /// signed `data` under `domain`, when the full hybrid signature verifies as of `at_ms`.
    ///
    /// Law: `signer_key_at(d, m, t) = Some(k)` iff `verify_at(d, m, t)`, and then
    /// `k == self.delegation.delegatee_public_key()` while `self.delegation.delegatee_did()`
    /// commits to `(self.delegation.delegatee_signing_pubkey(),
    /// self.delegation.delegatee_kem_digest())`.
    pub fn signer_key_at(
        &self,
        domain: SigningDomain,
        data: &[u8],
        at_ms: u128,
    ) -> Option<PublicKey<33>> {
        self.signer_under(domain, data, at_ms, DelegatorAuthorization::Verify)
    }

    /// [`Self::verify_at`] with the delegation's delegator authorization treated as
    /// `authorization` says (see [`DelegatorAuthorization`]).
    pub(crate) fn verify_under(
        &self,
        domain: SigningDomain,
        data: &[u8],
        at_ms: u128,
        authorization: DelegatorAuthorization,
    ) -> bool {
        self.signer_under(domain, data, at_ms, authorization)
            .is_some()
    }

    /// The delegatee key that signed `data` under `domain`, judged at `at_ms` under
    /// `authorization` (`Delegation::signer_under`); a failure is logged and is `None`.
    fn signer_under(
        &self,
        domain: SigningDomain,
        data: &[u8],
        at_ms: u128,
        authorization: DelegatorAuthorization,
    ) -> Option<PublicKey<33>> {
        let msg = domain.transcript(data, self.ts_ms, self.ttl_ms);
        self.delegation
            .signer_under(&msg, &self.sig, at_ms, authorization)
            .map_err(|e| {
                tracing::warn!("MessageVerification verify failed: {:?}", e);
            })
            .ok()
    }

    /// Return whether the verification timestamp is outside its accepted lifetime.
    pub fn is_expired(&self) -> bool {
        !self.is_live_at(get_epoch_ms())
    }

    /// Return whether the verification timestamp and TTL describe a currently live proof: the
    /// one liveness predicate.
    ///
    /// Pre: `now_ms` is the receiver's current wall-clock time.
    /// Post: `true` implies `ttl_ms <= MAX_TTL_MS`, the timestamp is not beyond the accepted future
    /// skew, and `now_ms` has not passed `ts_ms + ttl_ms`.
    pub fn is_live_at(&self, now_ms: u128) -> bool {
        is_proof_stamp_live_at(self.ttl_ms, self.ts_ms, now_ms)
    }

    /// Return whether both the proof liveness window and the attached delegation's validity
    /// window admit `at_ms`, without re-running signature cryptography.
    pub fn is_live_with_delegation_at(&self, at_ms: u128) -> bool {
        self.is_live_at(at_ms) && self.delegation.check_validity_window_at(at_ms).is_ok()
    }

    /// Verify the signature only when the proof is live now.
    pub fn verify_live(&self, domain: SigningDomain, data: &[u8]) -> bool {
        self.verify_live_at(domain, data, get_epoch_ms())
    }

    /// Verify the signature as of `at_ms`, requiring the proof to have been live then: the one
    /// composition of liveness, session validity, and signature every verifying path uses.
    pub fn verify_live_at(&self, domain: SigningDomain, data: &[u8], at_ms: u128) -> bool {
        self.verify_live_under(domain, data, at_ms, DelegatorAuthorization::Verify)
    }

    /// [`Self::verify_live_at`] with the delegator authorization treated as `authorization`
    /// says.
    pub(crate) fn verify_live_under(
        &self,
        domain: SigningDomain,
        data: &[u8],
        at_ms: u128,
        authorization: DelegatorAuthorization,
    ) -> bool {
        if !self.is_live_at(at_ms) {
            tracing::warn!("message proof not live at the judged instant");
            return false;
        }
        self.verify_under(domain, data, at_ms, authorization)
    }
}

/// [`MessageVerificationExt::verify_at`] with the delegator authorization of `message`'s
/// delegation treated as `authorization` says. Crate-private, as [`DelegatorAuthorization`] is:
/// outside the crate every verification checks the delegator's signature.
pub(crate) fn verify_message_under<M: MessageVerificationExt + ?Sized>(
    message: &M,
    network_id: u32,
    at_ms: u128,
    authorization: DelegatorAuthorization,
) -> bool {
    let Ok(data) = message.verification_data() else {
        tracing::warn!("MessageVerificationExt verify get verification_data failed");
        return false;
    };

    message.verification().verify_live_under(
        SigningDomain::new(M::DOMAIN_TAG, network_id),
        &data,
        at_ms,
        authorization,
    )
}

/// This trait helps a struct with `MessageVerification` field to `verify` itself.
/// It also provides a `signer` method to let receiver know who sent the message.
pub trait MessageVerificationExt {
    /// The message family this type is signed under. Paired with the receiver's overlay it
    /// fixes the [`SigningDomain`] of [`Self::verification`].
    const DOMAIN_TAG: DomainTag;

    /// Give the data to be verified.
    fn verification_data(&self) -> Result<Vec<u8>>;

    /// Give the verification field for verifying.
    fn verification(&self) -> &MessageVerification;

    /// Checks whether the message is expired.
    fn is_expired(&self) -> bool {
        self.verification().is_expired()
    }

    /// Verifies the message as of the instant `at_ms`: its proof was live then, its session was
    /// authorized and live then, and the signature was issued for this message family inside
    /// the overlay `network_id`.
    ///
    /// Every transport path judges as of now through [`Self::verify`]; a relay inbox judges a
    /// held message as of the instant its holder received it, so a sender's session expiring
    /// afterwards does not retroactively unverify a message that was valid when held.
    fn verify_at(&self, network_id: u32, at_ms: u128) -> bool {
        verify_message_under(self, network_id, at_ms, DelegatorAuthorization::Verify)
    }

    /// Verifies that the message is not expired and that the signature was issued for this
    /// message family inside the overlay `network_id`, as of now.
    fn verify(&self, network_id: u32) -> bool {
        self.verify_at(network_id, get_epoch_ms())
    }

    /// Get signer did from verification.
    fn signer(&self) -> Did {
        self.verification().delegation.delegator_did()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ecc::SecretKey;

    const FIXTURE_TAG: DomainTag = domain_tag!("rings-core:test:fixture");
    const OTHER_TAG: DomainTag = domain_tag!("rings-core:test:other");
    const NETWORK_ID: u32 = 7;

    struct VerifiedFixture {
        verification: MessageVerification,
    }

    impl MessageVerificationExt for VerifiedFixture {
        const DOMAIN_TAG: DomainTag = FIXTURE_TAG;

        fn verification_data(&self) -> Result<Vec<u8>> {
            Ok(Vec::new())
        }

        fn verification(&self) -> &MessageVerification {
            &self.verification
        }
    }

    fn fixture_domain() -> SigningDomain {
        SigningDomain::new(FIXTURE_TAG, NETWORK_ID)
    }

    fn fixture_signer(delegatee_key: &DelegateeKey) -> MessageSigner<&DelegateeKey> {
        MessageSigner::new(delegatee_key, NETWORK_ID)
    }

    #[test]
    fn test_expiration_handles_timestamp_below_tolerance_without_underflow() -> Result<()> {
        let key = SecretKey::random();
        let delegatee_key = DelegateeKey::new_with_seckey(&key)?;
        let mut verification = fixture_signer(&delegatee_key).sign(FIXTURE_TAG, &[])?;
        verification.ts_ms = 0;
        let fixture = VerifiedFixture { verification };

        assert!(fixture.is_expired());
        Ok(())
    }

    fn signed_verification(
        data: &[u8],
        delegatee_key: &DelegateeKey,
        ts_ms: u128,
        ttl_ms: u64,
    ) -> Result<MessageVerification> {
        let ts_u64 = u64::try_from(ts_ms).unwrap_or(u64::MAX);
        let msg = fixture_domain().transcript(data, ts_u64, ttl_ms);
        Ok(MessageVerification {
            delegation: delegatee_key.delegation(),
            ttl_ms,
            ts_ms: ts_u64,
            sig: delegatee_key.sign(&msg)?,
        })
    }

    #[test]
    fn test_verify_live_rejects_ttl_above_max() -> Result<()> {
        let key = SecretKey::random();
        let delegatee_key = DelegateeKey::new_with_seckey(&key)?;
        let proof = signed_verification(&[], &delegatee_key, get_epoch_ms(), MAX_TTL_MS + 1)?;

        assert!(proof.is_expired());
        assert!(!proof.verify_live(fixture_domain(), &[]));
        Ok(())
    }

    #[test]
    fn test_verify_live_rejects_timestamp_beyond_future_tolerance() -> Result<()> {
        let key = SecretKey::random();
        let delegatee_key = DelegateeKey::new_with_seckey(&key)?;
        let proof = signed_verification(
            &[],
            &delegatee_key,
            get_epoch_ms() + TS_OFFSET_TOLERANCE_MS + 60_000,
            1_000,
        )?;

        assert!(proof.is_expired());
        assert!(!proof.verify_live(fixture_domain(), &[]));
        Ok(())
    }

    /// The signer-key law: a verifying signature recovers to its delegatee's key, and one that
    /// does not verify, here under another overlay, recovers to nothing.
    #[test]
    fn test_signer_key_is_the_delegatee_key_of_a_verifying_signature() -> Result<()> {
        let delegatee_key = DelegateeKey::new_with_seckey(&SecretKey::random())?;
        let proof = fixture_signer(&delegatee_key).sign(FIXTURE_TAG, b"data")?;
        let now_ms = get_epoch_ms();

        let key = proof.signer_key_at(fixture_domain(), b"data", now_ms);
        assert_eq!(key, Some(delegatee_key.delegatee_public_key()));
        let other_overlay = SigningDomain::new(FIXTURE_TAG, NETWORK_ID + 1);
        assert_eq!(proof.signer_key_at(other_overlay, b"data", now_ms), None);
        Ok(())
    }

    /// Law: the transcript is the length-prefixed tag, the overlay, the stamp, then the data.
    #[test]
    fn test_transcript_layout_is_length_prefixed_tag_then_overlay_then_stamp() {
        let transcript = fixture_domain().transcript(b"data", 3, 5);
        let tag = FIXTURE_TAG.as_bytes();

        let mut expected = vec![tag.len() as u8];
        expected.extend_from_slice(tag);
        expected.extend_from_slice(&NETWORK_ID.to_be_bytes());
        expected.extend_from_slice(&3u128.to_be_bytes());
        expected.extend_from_slice(&5u64.to_be_bytes());
        expected.extend_from_slice(b"data");
        assert_eq!(transcript, expected);
    }

    /// Law: a label longer than the one-byte length prefix is not a tag.
    #[test]
    #[should_panic(expected = "domain tag label must fit its one-byte length prefix")]
    fn test_domain_tag_rejects_label_beyond_length_prefix() {
        const LONG: &str = "rings-core:test:long-label - 0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789";
        assert!(LONG.len() > usize::from(u8::MAX));
        let _ = DomainTag::new(LONG);
    }

    /// Law: a signature issued for overlay `n` does not verify under overlay `n' != n`.
    #[test]
    fn test_signature_is_bound_to_the_overlay() -> Result<()> {
        let key = SecretKey::random();
        let delegatee_key = DelegateeKey::new_with_seckey(&key)?;
        let verification = fixture_signer(&delegatee_key).sign(FIXTURE_TAG, b"data")?;

        assert!(verification.verify(fixture_domain(), b"data"));
        assert!(!verification.verify(SigningDomain::new(FIXTURE_TAG, NETWORK_ID + 1), b"data"));
        Ok(())
    }

    /// Law: a signature issued for message family `t` does not verify under `t' != t`.
    #[test]
    fn test_signature_is_bound_to_the_message_family() -> Result<()> {
        let key = SecretKey::random();
        let delegatee_key = DelegateeKey::new_with_seckey(&key)?;
        let verification = fixture_signer(&delegatee_key).sign(FIXTURE_TAG, b"data")?;

        assert!(!verification.verify(SigningDomain::new(OTHER_TAG, NETWORK_ID), b"data"));
        Ok(())
    }

    /// Law: `MessageVerificationExt::verify` checks the type's own tag against the receiver's
    /// overlay, so a fixture signed elsewhere is rejected even with identical data.
    #[test]
    fn test_ext_verify_uses_type_tag_and_receiver_overlay() -> Result<()> {
        let key = SecretKey::random();
        let delegatee_key = DelegateeKey::new_with_seckey(&key)?;
        let signer = fixture_signer(&delegatee_key);
        let fixture = VerifiedFixture {
            verification: signer.sign(FIXTURE_TAG, &[])?,
        };

        assert!(fixture.verify(NETWORK_ID));
        assert!(!fixture.verify(NETWORK_ID + 1));

        let mislabeled = VerifiedFixture {
            verification: signer.sign(OTHER_TAG, &[])?,
        };
        assert!(!mislabeled.verify(NETWORK_ID));
        Ok(())
    }

    /// Law: the owned and borrowed forms of one authority sign identically verifiable proofs.
    #[test]
    fn test_owned_and_borrowed_authorities_are_the_same_signer() -> Result<()> {
        let key = SecretKey::random();
        let delegatee_key = DelegateeKey::new_with_seckey(&key)?;
        let owned = fixture_signer(&delegatee_key).owned();
        let proof = owned.by_ref().sign(FIXTURE_TAG, b"data")?;

        assert_eq!(owned.network_id(), NETWORK_ID);
        assert_eq!(owned.delegator_did(), delegatee_key.delegator_did());
        assert!(proof.verify(fixture_domain(), b"data"));
        Ok(())
    }
}
