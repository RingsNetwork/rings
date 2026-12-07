//! Hybrid classical + post-quantum cryptographic combiners.
//!
//! This module is the explicit composition layer over [`crate::ecc`] and
//! [`crate::lattice`], keeping both underlying families independent of one
//! another:
//!
//! - [`crate::hybrid::kem`] provides hybrid `secp256k1` ECDH + `ML-KEM-768` key encapsulation
//!   and KEM-AEAD sealed envelopes (`Secp256k1MlKem768`).
//! - [`crate::hybrid::sig`] provides hybrid `secp256k1` ECDSA + `ML-DSA-44` conjunctive
//!   signatures (`Secp256k1MlDsa44`).

/// Hybrid post-quantum key encapsulation (`Secp256k1MlKem768`) and KEM-AEAD.
pub mod kem;
/// Hybrid `secp256k1` + `ML-DSA-44` session signature scheme.
pub mod sig;

pub use sig::*;

#[cfg(test)]
mod test_pq;
