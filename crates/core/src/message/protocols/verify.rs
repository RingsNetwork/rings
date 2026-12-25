#![deny(missing_docs)]

//! Implementation of Message Verification.
//!
//! Domain-separated signing primitives ([`DomainTag`], [`SigningDomain`], [`MessageSigner`],
//! [`MessageVerification`]) live in [`rings_identity::signing`] and are re-exported here alongside
//! [`MessageVerificationExt`], which binds a typed `rings-core` message to its [`DomainTag`].

pub use rings_identity::signing::is_proof_stamp_live_at;
pub use rings_identity::signing::DomainTag;
pub use rings_identity::signing::MessageSigner;
pub use rings_identity::signing::MessageVerification;
pub use rings_identity::signing::SigningDomain;

use crate::delegation::DelegatorAuthorization;
use crate::dht::Did;
use crate::error::Result;
use crate::utils::get_epoch_ms;

/// Name a message family from a literal in a `const`, so a label longer than the one-byte
/// length prefix allows is refused at compile time.
#[macro_export]
macro_rules! domain_tag {
    ($label:literal) => {{
        const TAG: $crate::message::DomainTag = $crate::message::DomainTag::new($label);
        TAG
    }};
}

/// [`MessageVerificationExt::verify_at`] with the delegator authorization of `message`'s
/// delegation treated as `authorization` says. `DelegatorAuthorization::Established` requires an
/// opaque [`EstablishedDelegation`](crate::delegation::EstablishedDelegation) witness bound to the
/// delegation's digest, so skipping delegator re-verification always requires prior verification.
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
    use crate::delegation::DelegateeKey;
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
}
