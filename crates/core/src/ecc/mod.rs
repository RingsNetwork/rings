//! Elliptic-curve, ElGamal, and post-quantum cryptography compatibility facade.
//!
//! Pure cryptographic primitives live in [`rings_crypto`]; this module
//! re-exports them alongside [`keys`] (which binds signing keys to Rings
//! [`Did`](crate::dht::Did) account identity).

pub use rings_identity::keys;
/// Signature schemes used by DID identity and provider login.
pub mod signers;

pub use rings_crypto::ecc::domain_separated_address;
pub use rings_crypto::ecc::elgamal;
pub use rings_crypto::ecc::group;
pub use rings_crypto::ecc::group::*;
pub use rings_crypto::ecc::keccak256;
pub use rings_crypto::ecc::prime_order;
pub use rings_crypto::ecc::recover;
pub use rings_crypto::ecc::recover_hash;
pub use rings_crypto::ecc::types;
pub use rings_crypto::ecc::BoxedPublicKey;
pub use rings_crypto::ecc::CurveEle;
pub use rings_crypto::ecc::HashStr;
pub use rings_crypto::ecc::PublicKey;
pub use rings_crypto::ecc::PublicKeyAddress;
pub use rings_crypto::ecc::SecretKey;
pub use rings_crypto::ecc::SigBytes;
#[deprecated(
    note = "use `rings_crypto::hybrid::kem` or `rings_core::crypto::hybrid::kem` instead"
)]
pub use rings_crypto::hybrid::kem;
pub use rings_identity::keys::*;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn verification_public_key_stays_small_on_stack_for_wasm() {
        assert!(std::mem::size_of::<VerificationPublicKey>() <= 64);
    }

    pub(crate) fn gen_ordered_key_vec(n: usize) -> Vec<SecretKey> {
        let mut keys = Vec::from_iter(std::iter::repeat_with(SecretKey::random).take(n));
        keys.sort_by(|a, b| {
            if a.address() < b.address() {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }
        });
        keys
    }

    /// The secret key whose scalar is `index + 1`: a fixed, valid key per index, so a test
    /// built on it replays the same identities, ring positions and routes on every run.
    #[cfg(all(feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn deterministic_key(index: usize) -> SecretKey {
        let mut bytes = [0_u8; 32];
        let scalar = u64::try_from(index)
            .expect("key index must fit u64")
            .saturating_add(1);
        bytes[24..].copy_from_slice(&scalar.to_be_bytes());
        SecretKey::from_bytes(bytes).expect("positive test scalar must be a valid secret key")
    }

    #[allow(dead_code)]
    pub(crate) fn gen_ordered_keys<const N: usize>() -> [SecretKey; N] {
        let mut keys = std::array::from_fn(|_| SecretKey::random());
        keys.sort_by(|a, b| {
            if a.address() < b.address() {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }
        });
        keys
    }
}
