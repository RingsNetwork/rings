//! Classical elliptic-curve signature schemes.

pub mod bip137;
pub mod bls;
pub mod ed25519;
pub mod eip191;
pub mod secp256k1;
pub mod secp256r1;

use ecdsa::EcdsaCurve;
use elliptic_curve::scalar::IsHigh;
use elliptic_curve::CurveArithmetic;

use crate::error::CryptoError as Error;
use crate::error::Result;

/// Canonical length of a recoverable signature `r ‖ s ‖ v` (secp256k1, EIP-191, BIP-137).
pub const RECOVERABLE_SIGNATURE_LEN: usize = 65;

/// Return whether the `s` component of `signature` is in the upper half of the curve order.
pub(crate) fn ecdsa_signature_s_is_high<C>(signature: &ecdsa::Signature<C>) -> bool
where C: EcdsaCurve + CurveArithmetic {
    bool::from(signature.s().is_high())
}

/// Normalize a signature recovery byte `v` against `base` into a `0..=3` recovery ID.
pub(crate) fn recovery_id_from_v(v: u8, base: u8) -> Result<u8> {
    let Some(max) = base.checked_add(3) else {
        return Err(Error::InvalidRecoverId(v));
    };
    if (base..=max).contains(&v) {
        Ok(v - base)
    } else {
        Err(Error::InvalidRecoverId(v))
    }
}

/// Parse `sig` as a 65-byte recoverable signature `r ‖ s ‖ v`, refusing any other length
/// with [`Error::InvalidSignatureLength`].
pub(crate) fn recoverable_signature(
    algorithm: &'static str,
    sig: &[u8],
) -> Result<[u8; RECOVERABLE_SIGNATURE_LEN]> {
    sig.try_into().map_err(|_| Error::InvalidSignatureLength {
        algorithm,
        expected: RECOVERABLE_SIGNATURE_LEN,
        actual: sig.len(),
    })
}
