//! Platform-neutral snapshot persistence for [`SovereignDrankingEngine`] (native + WASM).

use std::sync::Arc;

use rings_core::dht::Did;
use rings_core::storage::KvStorageInterface;

use crate::dranking::config::ValidatedDrankingConfig;
use crate::dranking::engine::DrankingSnapshot;
use crate::dranking::engine::SovereignDrankingEngine;
use crate::dranking::error::DrankingNodeError;

/// Storage key under which the versioned [`DrankingSnapshot`] is persisted.
pub const DRANKING_SNAPSHOT_KEY: &str = "SovereignDrankingSnapshot";

/// Platform-neutral key-value storage handle for DRanking snapshots (native Sled/Redb and WASM IndexedDB).
pub type DrankingStorage =
    Arc<rings_runtime::maybe_send_sync!(dyn KvStorageInterface<DrankingSnapshot>)>;

/// Async persistence adapter for loading and saving [`DrankingSnapshot`] records.
#[derive(Clone)]
pub struct DrankingSnapshotStore {
    /// Underlying key-value backend.
    storage: DrankingStorage,
}

impl DrankingSnapshotStore {
    /// Wraps a `KvStorageInterface<DrankingSnapshot>` handle.
    pub fn new(storage: DrankingStorage) -> Self {
        Self { storage }
    }

    /// Loads and validates a persisted snapshot if present, or initializes a fresh engine.
    pub async fn load_or_init(
        &self,
        self_did: Did,
        network_id: u32,
        config: ValidatedDrankingConfig,
    ) -> Result<SovereignDrankingEngine, DrankingNodeError> {
        match self
            .storage
            .get(DRANKING_SNAPSHOT_KEY)
            .await
            .map_err(rings_core::error::Error::from)?
        {
            Some(snapshot) => SovereignDrankingEngine::from_snapshot(
                self_did,
                network_id,
                config.runtime,
                snapshot,
            ),
            None => SovereignDrankingEngine::new(self_did, network_id, config),
        }
    }

    /// Persists the engine's current [`DrankingSnapshot`] atomically under [`DRANKING_SNAPSHOT_KEY`].
    pub async fn save(&self, engine: &SovereignDrankingEngine) -> Result<(), DrankingNodeError> {
        self.storage
            .put(DRANKING_SNAPSHOT_KEY, &engine.snapshot())
            .await
            .map_err(rings_core::error::Error::from)?;
        Ok(())
    }
}
