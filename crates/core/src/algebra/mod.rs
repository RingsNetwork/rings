#![deny(missing_docs)]

//! Algebraic structure traits shared by DHT identifiers, elliptic-curve
//! groups, and module-lattice cryptography.
//!
//! Core algebraic traits and law witnesses live in [`rings_algebra`] and are
//! re-exported here alongside the Rateless Invertible Bloom Lookup Table
//! (`RIBLT`) set-reconciliation module.

/// Rateless Invertible Bloom Lookup Tables (`RIBLT`) set reconciliation.
pub mod riblt;

pub use riblt::CodedSymbol;
pub use riblt::DecodeOutcome;
pub use riblt::PeelDirection;
pub use riblt::ReconcileItem;
pub use riblt::RibltDecodeError;
pub use riblt::RibltDecoder;
pub use riblt::RibltEncoder;
pub use riblt::RibltMapping;
pub use riblt::SetFingerprint;
#[cfg(test)]
pub use rings_algebra::laws::*;
pub use rings_algebra::*;
