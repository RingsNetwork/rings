//! The one storage double of the replay tests: a memory store decorated with hooks that run
//! before its operations, so each double states only the behaviour it changes.
//!
//! ```text
//! Hooked<H> = H ∘ MemStorage     put k ↦ H.before_put k;
//!                                put_batch ks ↦ H.before_batch ks; ∀k ∈ ks: H.before_put k;
//!                                get_all, scan ↦ H.before_scan; remove k ↦ H.before_remove k;
//!                                remove_batch ks ↦ ∀k ∈ ks: H.before_remove k
//! ```
//!
//! A hook that fails fails the operation before the store is touched; every other operation,
//! and every operation of the default hooks, is the memory store's own.

use rings_storage::Result as StorageResult;

use crate::error::Error;
use crate::error::Result;
use crate::message::replay::ReplayRecord;
use crate::storage::KvStorageInterface;
use crate::storage::KvStorageScan;
use crate::storage::MemStorage;
use crate::storage::ScannedRecord;

/// Map a hook's core error into the storage trait's error type.
fn to_storage_err(err: Error) -> rings_storage::Error {
    match err {
        Error::ServiceIOError(io) => rings_storage::Error::ServiceIOError(io),
        other => rings_storage::Error::ServiceIOError(std::io::Error::other(other.to_string())),
    }
}

/// The behaviour a test double adds in front of its memory store; each hook passes by default.
#[async_trait::async_trait]
pub(super) trait StorageHooks: Send + Sync {
    /// Runs before every `put` of `key`; an error fails the write.
    async fn before_put(&self, _key: &str) -> Result<()> {
        Ok(())
    }

    /// Runs before every batch of `keys`, before each key's `before_put`; an error fails the
    /// batch.
    async fn before_batch(&self, _keys: &[&str]) -> Result<()> {
        Ok(())
    }

    /// Runs before every whole-store read (`get_all` and `scan`); an error fails the read.
    async fn before_scan(&self) -> Result<()> {
        Ok(())
    }

    /// Runs before every `remove` of `key`; an error fails the removal.
    async fn before_remove(&self, _key: &str) -> Result<()> {
        Ok(())
    }
}

/// A memory store behind `hooks` (see the module documentation).
pub(super) struct Hooked<H> {
    /// The stored records, reachable directly by the test.
    pub(super) inner: MemStorage<ReplayRecord>,
    /// The behaviour in front of the store.
    pub(super) hooks: H,
}

impl<H> Hooked<H> {
    /// An empty store behind `hooks`.
    pub(super) fn new(hooks: H) -> Self {
        Self {
            inner: MemStorage::new(),
            hooks,
        }
    }
}

#[async_trait::async_trait]
impl<H: StorageHooks> KvStorageInterface<ReplayRecord> for Hooked<H> {
    /// The memory store's `get` (the replay runtime reads only by scan).
    async fn get(&self, key: &str) -> StorageResult<Option<ReplayRecord>> {
        self.inner.get(key).await
    }

    /// The hook, then the memory store's `put`.
    async fn put(&self, key: &str, value: &ReplayRecord) -> StorageResult<()> {
        self.hooks.before_put(key).await.map_err(to_storage_err)?;
        self.inner.put(key, value).await
    }

    /// The scan hook, then the memory store's `get_all`.
    async fn get_all(&self) -> StorageResult<Vec<(String, ReplayRecord)>> {
        self.hooks.before_scan().await.map_err(to_storage_err)?;
        self.inner.get_all().await
    }

    /// The hook, then the memory store's `remove`.
    async fn remove(&self, key: &str) -> StorageResult<()> {
        self.hooks
            .before_remove(key)
            .await
            .map_err(to_storage_err)?;
        self.inner.remove(key).await
    }

    /// The memory store's `clear`.
    async fn clear(&self) -> StorageResult<()> {
        self.inner.clear().await
    }

    /// The memory store's `count`.
    async fn count(&self) -> StorageResult<u32> {
        self.inner.count().await
    }
}

#[async_trait::async_trait]
impl<H: StorageHooks> KvStorageScan<ReplayRecord> for Hooked<H> {
    /// The scan hook, then the memory store's `scan`.
    async fn scan(&self) -> StorageResult<Vec<ScannedRecord<ReplayRecord>>> {
        self.hooks.before_scan().await.map_err(to_storage_err)?;
        self.inner.scan().await
    }

    /// The memory store's naming: the key itself.
    fn record_name(&self, key: &str) -> String {
        self.inner.record_name(key)
    }

    /// The batch hook, the `put` hook of every key in order, then the memory store's
    /// `put_batch`: a failing hook fails the whole batch before the store is touched.
    async fn put_batch(&self, records: &[(String, ReplayRecord)]) -> StorageResult<()> {
        let keys = records
            .iter()
            .map(|(key, _)| key.as_str())
            .collect::<Vec<_>>();
        self.hooks
            .before_batch(&keys)
            .await
            .map_err(to_storage_err)?;
        for (key, _) in records {
            self.hooks.before_put(key).await.map_err(to_storage_err)?;
        }
        self.inner.put_batch(records).await
    }

    /// The `remove` hook of every key in order, then the memory store's `remove_batch`.
    async fn remove_batch(&self, keys: &[String]) -> StorageResult<()> {
        for key in keys {
            self.hooks
                .before_remove(key)
                .await
                .map_err(to_storage_err)?;
        }
        self.inner.remove_batch(keys).await
    }
}
