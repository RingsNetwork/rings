//! Sovereign DRanking 2.0 anchor configuration, anchor switching/replay, and local blocklist
//! persistence for `rings-node` (native + WASM, `#1457`).
//!
//! Each node chooses its own local anchor `s` (subjective `s = e_u`, uniform community seed
//! list, or custom weighted seeds), maintains a persistent local blocklist `sl`, and can switch
//! or fork anchors locally over the same portable receipt store without global coordination.

pub mod config;
pub mod engine;
pub mod error;
pub mod store;
#[cfg(test)]
mod tests;

pub use config::AnchorSpec;
pub use config::DrankingNodeConfig;
pub use config::ValidatedDrankingConfig;
pub use engine::ArchivedEpochReceipts;
pub use engine::DrankingSnapshot;
pub use engine::SovereignDrankingEngine;
pub use engine::DRANKING_SNAPSHOT_VERSION;
pub use error::DrankingNodeError;
pub use store::DrankingSnapshotStore;
pub use store::DrankingStorage;
pub use store::DRANKING_SNAPSHOT_KEY;
