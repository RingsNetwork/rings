pub mod bip137;
pub mod bls;
pub mod ed25519;
pub mod eip191;
/// Hybrid `secp256k1` + `ML-DSA-44` session signature scheme.
pub mod hybrid;
/// NIST FIPS 204 `ML-DSA-44` signature scheme.
pub mod ml_dsa;
pub mod secp256k1;
pub mod secp256r1;
/// NIST FIPS 205 `SLH-DSA-SHA2-128s` stateless hash-based signature scheme.
pub mod slh_dsa;

use ecdsa::EcdsaCurve;
use elliptic_curve::scalar::IsHigh;
use elliptic_curve::CurveArithmetic;

use crate::error::Error;
use crate::error::Result;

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
