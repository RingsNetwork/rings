//! Algebraic module-lattice abstractions and pure post-quantum lattice primitives.
//!
//! This module has zero dependency on [`crate::ecc`]:
//!
//! - [`crate::lattice::ring`] defines the generic cyclotomic polynomial ring `R_q = Z_q[X]/(X^N + 1)`,
//!   finite-rank free module `R_q^K`, and FIPS 203/204 NTT domains implementing
//!   [`rings_algebra`] traits (`MlKemRing`, `MlKemNtt`, `MlDsaRing`, `MlDsaNtt`).
//! - [`crate::lattice::ml_dsa`] provides NIST FIPS 204 `ML-DSA-44` digital signatures.

/// NIST FIPS 204 `ML-DSA-44` signature scheme.
pub mod ml_dsa;
/// Cyclotomic quotient polynomial rings, free module vectors, and NTT domains.
pub mod ring;
