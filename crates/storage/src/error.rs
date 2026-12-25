//! Error types for key-value storage backends (`MemStorage`, `FileStorage`, `IdbStorage`).

use std::path::PathBuf;

use thiserror::Error;

use crate::UndecodableRecord;

/// Result alias for `rings-storage`.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors produced by key-value storage operations across native and browser backends.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum Error {
    /// Postcard serialization failed.
    #[error("Codec serialize error: {0}")]
    CodecSerialize(rings_codec::Error),
    /// Postcard deserialization failed.
    #[error("Codec deserialize error: {0}")]
    CodecDeserialize(rings_codec::Error),
    /// Filesystem I/O failed.
    #[error("Storage I/O error: {0}")]
    ServiceIOError(#[from] std::io::Error),
    /// A storage directory is already locked by another process.
    #[error("Storage directory locked: {0}")]
    StorageDirectoryLocked(PathBuf),
    /// A storage blocking task could not be scheduled on the runtime.
    #[cfg(any(feature = "std", all(feature = "wasm", target_family = "wasm")))]
    #[error("Storage blocking work unscheduled: {0}")]
    StorageWorkUnscheduled(rings_runtime::DetachedError),
    /// A storage capacity parameter was zero or invalid.
    #[error("Invalid storage capacity")]
    InvalidCapacity,
    /// A storage count or byte length overflowed its integer representation.
    #[error("Storage count overflow")]
    StorageCountOverflow,
    /// An authoritative or retained store exhausted its row or byte budget.
    #[error("Storage budget exhausted: used {used}, required {required}, capacity {capacity}")]
    StorageBudgetExhausted {
        /// Units currently used.
        used: u64,
        /// Additional units required.
        required: u64,
        /// Configured capacity ceiling.
        capacity: u64,
    },
    /// A single value or batch exceeded the store's total capacity.
    #[error("Storage value exceeds capacity: required {required}, capacity {capacity}")]
    StorageValueExceedsCapacity {
        /// Units required by the value or batch.
        required: u64,
        /// Configured capacity ceiling.
        capacity: u64,
    },
    /// An authoritative record exists on disk/IDB but could not be decoded.
    #[error("Storage record undecodable: {0:?}")]
    StorageRecordUndecodable(UndecodableRecord),
    /// A witnessed authoritative record is missing from storage.
    #[error("Storage record missing: {0:?}")]
    StorageRecordMissing(UndecodableRecord),
    /// An internal `RwLock` was poisoned.
    #[error("Storage lock poisoned")]
    LockPoisoned,
    /// IndexedDB access clock record is missing.
    #[cfg(all(feature = "wasm", target_family = "wasm"))]
    #[error("IndexedDB access clock missing")]
    IdbAccessClockMissing,
    /// IndexedDB access clock reached the exact-integer limit.
    #[cfg(all(feature = "wasm", target_family = "wasm"))]
    #[error("IndexedDB access clock exhausted at {0}")]
    IdbAccessClockExhausted(u64),
    /// IndexedDB browser API error.
    #[cfg(all(feature = "wasm", target_family = "wasm"))]
    #[error("IndexedDB error: {0}")]
    IDBError(String),
    /// `serde-wasm-bindgen` conversion error.
    #[cfg(all(feature = "wasm", target_family = "wasm"))]
    #[error("serde-wasm-bindgen error: {0}")]
    SerdeWasmBindgenError(serde_wasm_bindgen::Error),
    /// JavaScript value conversion error.
    #[cfg(all(feature = "wasm", target_family = "wasm"))]
    #[error("JavaScript error: {0}")]
    JsError(String),
}
