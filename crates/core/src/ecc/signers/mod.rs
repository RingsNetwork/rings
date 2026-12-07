//! Signature schemes re-exported from [`rings_crypto`].

pub use rings_crypto::ecc::signers::bip137;
pub use rings_crypto::ecc::signers::bls;
pub use rings_crypto::ecc::signers::ed25519;
pub use rings_crypto::ecc::signers::eip191;
pub use rings_crypto::ecc::signers::secp256k1;
pub use rings_crypto::ecc::signers::secp256r1;
pub use rings_crypto::ecc::signers::RECOVERABLE_SIGNATURE_LEN;
#[deprecated(
    note = "use `rings_crypto::hybrid::sig` or `rings_core::crypto::hybrid::sig` instead"
)]
pub use rings_crypto::hybrid::sig as hybrid;
#[deprecated(
    note = "use `rings_crypto::lattice::ml_dsa` or `rings_core::crypto::lattice::ml_dsa` instead"
)]
pub use rings_crypto::lattice::ml_dsa;
#[deprecated(note = "use `rings_crypto::slh_dsa` or `rings_core::crypto::slh_dsa` instead")]
pub use rings_crypto::slh_dsa;
