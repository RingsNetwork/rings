//! Sovereign DRanking 2.0 anchor configuration, anchor switching/replay, and local blocklist
//! persistence for `rings-node` (native + WASM, `#1457`).
//!
//! Orthogonal design:
//! - [`DrankingRuntimeParams`]: immutable algorithm, metering, row-cap, window, and DoS policies.
//! - [`SovereignPolicy`]: sole mutable owner of the node's local anchor `s` and blocklist `sl`.
//! - [`SovereignDrankingEngine`]: pure state machine combining `ReceiptWindowPool` (`rings-core`)
//!   with `blocklisted_self_retaining_step` (`rings-dranking`).
//! - [`DrankingSnapshotStore`]: isolated async persistence boundary over `KvStorageInterface`.

pub mod config;
pub mod engine;
pub mod error;
pub mod store;
#[cfg(test)]
mod tests;

pub use config::AnchorSpec;
pub use config::DrankingNodeConfig;
pub use config::DrankingRuntimeParams;
pub use config::SovereignPolicy;
pub use config::ValidatedDrankingConfig;
pub use engine::ArchivedEpochReceipts;
pub use engine::DrankingSnapshot;
pub use engine::SovereignDrankingEngine;
pub use engine::DRANKING_SNAPSHOT_VERSION;
pub use error::DrankingNodeError;
pub use store::DrankingSnapshotStore;
pub use store::DrankingStorage;
pub use store::DRANKING_SNAPSHOT_KEY;
