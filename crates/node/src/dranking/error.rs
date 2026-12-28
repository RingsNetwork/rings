//! Error types for sovereign DRanking node configuration, replay, and persistence.

use rings_core::dranking::DrankingReceiptError;
use rings_dranking::DrankingError;
use thiserror::Error;

/// Failure in `rings-node`'s sovereign DRanking configuration, engine, or snapshot persistence.
#[derive(Debug, Error)]
pub enum DrankingNodeError {
    /// Invalid row cap `w_max` (must be finite and strictly positive).
    #[error("invalid dranking row_cap_w_max={0}: must be finite and > 0")]
    InvalidRowCap(f64),

    /// Anchor or blocklist configuration revoked every peer in the anchor support (`S_surv == 0`).
    #[error("all anchor peers are blocklisted; configure a replacement anchor before proceeding")]
    AllAnchorsRevoked,

    /// Attempted to advance an epoch that was already applied or older than the last applied epoch.
    #[error("epoch {epoch} is not newer than last applied epoch {last_applied}")]
    NonMonotonicEpoch {
        /// Requested epoch index.
        epoch: u64,
        /// Last epoch already applied to the trust state.
        last_applied: u64,
    },

    /// Loaded snapshot had an unsupported schema version.
    #[error("unsupported dranking snapshot version {actual} (expected {expected})")]
    UnsupportedSnapshotVersion {
        /// Expected snapshot schema version.
        expected: u32,
        /// Version found in persisted snapshot.
        actual: u32,
    },

    /// Loaded snapshot belonged to a different local node DID.
    #[error("dranking snapshot self_did mismatch")]
    SnapshotIdentityMismatch,

    /// Loaded snapshot violated an internal consistency invariant (e.g., mismatched epoch key or
    /// nonzero trust mass on a blocklisted peer).
    #[error("invalid dranking snapshot: {0}")]
    InvalidSnapshot(&'static str),

    /// Error propagated from the pure `rings-dranking` trust algebra crate.
    #[error("dranking algebra error: {0}")]
    Algebra(#[from] DrankingError),

    /// Error propagated from `rings-core`'s signed receipt verification or window pool.
    #[error("dranking receipt error: {0}")]
    Receipt(#[from] DrankingReceiptError),

    /// Persistent key-value storage backend failed.
    #[error("dranking storage failed: {0}")]
    Storage(#[from] rings_core::error::Error),
}
