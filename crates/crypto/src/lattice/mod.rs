//! Algebraic module-lattice abstractions and post-quantum lattice primitives.
//!
//! - [`ring`] defines the generic cyclotomic polynomial ring `R_q = Z_q[X]/(X^N + 1)`
//!   and finite-rank free module `R_q^K` implementing [`rings_algebra`] traits, with
//!   parameterizations for `ML-KEM` (`Q = 3329`, `N = 256`) and `ML-DSA`
//!   (`Q = 8_380_417`, `N = 256`).
//! - [`kem`] provides hybrid `secp256k1` + `ML-KEM-768` key encapsulation and
//!   KEM-AEAD envelope encryption.
//! - [`ml_dsa`] provides NIST FIPS 204 `ML-DSA-44` digital signatures.
//! - [`hybrid`] provides hybrid `secp256k1` + `ML-DSA-44` session signatures.

/// Hybrid `secp256k1` + `ML-DSA-44` session signature scheme.
pub mod hybrid;
/// Hybrid post-quantum key encapsulation (`Secp256k1MlKem768`) and KEM-AEAD.
pub mod kem;
/// NIST FIPS 204 `ML-DSA-44` signature scheme.
pub mod ml_dsa;
/// Cyclotomic quotient polynomial rings and free module vectors over `R_q`.
pub mod ring;

#[cfg(test)]
mod test_pq;
