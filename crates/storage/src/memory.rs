//! In-memory key value storage.
//!
//! Budget law: a storage built with [`MemStorage::bounded`] never holds more than `capacity`
//! keys. When a `put` of a new key would exceed the bound, the least recently written keys are
//! retired first, one per excess key, so the bound restores before the new key is stored. A
//! `put` that rewrites an existing key never retires another key. A storage built with
//! [`MemStorage::new`] is unbounded.

use std::num::NonZeroU32;
use std::sync::RwLock;
use std::sync::RwLockReadGuard;
use std::sync::RwLockWriteGuard;

use async_trait::async_trait;

use super::write_ordered::WriteOrderedMap;
use crate::error::Error;
use crate::error::Result;
use crate::KvStorageInterface;
use crate::KvStorageScan;
use crate::ScannedRecord;

/// The table behind the lock together with its key budget.
#[derive(Debug)]
struct MemTable<V> {
    /// Stored entries ordered by write recency.
    slots: WriteOrderedMap<V>,
    /// Optional maximum number of retained keys.
    capacity: Option<NonZeroU32>,
}

impl<V> MemTable<V> {
    /// Create an empty in-memory table with an optional key `capacity`.
    fn new(capacity: Option<NonZeroU32>) -> Self {
        Self {
            slots: WriteOrderedMap::default(),
            capacity,
        }
    }

    /// The key budget storing `key` must first restore: the bound, when one is set and `key`
    /// is new; a rewrite competes with no other key.
    fn budget_to_restore_for(&self, key: &str) -> Option<usize> {
        let capacity = self.capacity?;
        (!self.slots.contains(key)).then_some(capacity.get() as usize)
    }

    /// Store `value` under `key`, restoring the key budget first.
    ///
    /// Post: `slots.len() <= capacity` when a bound is set.
    fn put(&mut self, key: String, value: V) {
        if let Some(capacity) = self.budget_to_restore_for(&key) {
            // `len >= capacity >= 1` guarantees an oldest key to retire.
            while self.slots.len() >= capacity && self.slots.pop_oldest().is_some() {}
        }
        self.slots.insert(key, value);
    }
}

/// In-memory storage implementation ordered by write recency.
#[derive(Debug)]
pub struct MemStorage<V> {
    /// Synchronized in-memory key-value table.
    table: RwLock<MemTable<V>>,
    /// Monotonic count of completed in-memory mutations.
    mutations: std::sync::atomic::AtomicU64,
}

impl<V> Default for MemStorage<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V> MemStorage<V> {
    /// Create an unbounded memory storage table.
    pub fn new() -> Self {
        Self {
            table: RwLock::new(MemTable::new(None)),
            mutations: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Create a memory storage table holding at most `key_capacity` keys.
    pub fn bounded(key_capacity: NonZeroU32) -> Self {
        Self {
            table: RwLock::new(MemTable::new(Some(key_capacity))),
            mutations: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Acquire a read guard on the underlying table.
    fn read(&self) -> Result<RwLockReadGuard<'_, MemTable<V>>> {
        self.table.read().map_err(|_| Error::LockPoisoned)
    }

    /// Acquire a write guard on the underlying table.
    fn write(&self) -> Result<RwLockWriteGuard<'_, MemTable<V>>> {
        self.table.write().map_err(|_| Error::LockPoisoned)
    }
}

#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
impl<V> KvStorageInterface<V> for MemStorage<V>
where V: Clone + Send + Sync
{
    async fn get(&self, key: &str) -> Result<Option<V>> {
        Ok(self.read()?.slots.get(key).cloned())
    }

    async fn put(&self, key: &str, value: &V) -> Result<()> {
        let mut table = self.write()?;
        table.put(key.to_owned(), value.clone());
        self.mutations
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    async fn get_all(&self) -> Result<Vec<(String, V)>> {
        Ok(self
            .read()?
            .slots
            .iter()
            .map(|(key, value)| (key.to_owned(), value.clone()))
            .collect())
    }

    async fn remove(&self, key: &str) -> Result<()> {
        let mut table = self.write()?;
        table.slots.remove(key);
        self.mutations
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    async fn clear(&self) -> Result<()> {
        let mut table = self.write()?;
        table.slots.clear();
        self.mutations
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    async fn count(&self) -> Result<u32> {
        let count = self.read()?.slots.len();
        u32::try_from(count).map_err(|_| Error::StorageCountOverflow)
    }

    fn mutation_count(&self) -> Option<u64> {
        Some(self.mutations.load(std::sync::atomic::Ordering::Acquire))
    }
}

/// A memory store holds values, not bytes, so every record decodes and each is named by its key.
#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
impl<V> KvStorageScan<V> for MemStorage<V>
where V: Clone + Send + Sync
{
    /// Every stored value, each decoded by construction.
    async fn scan(&self) -> Result<Vec<ScannedRecord<V>>> {
        Ok(self
            .get_all()
            .await?
            .into_iter()
            .map(|(key, value)| ScannedRecord::Filed { key, value })
            .collect())
    }

    /// The key itself: a memory store files each value under its key.
    fn record_name(&self, key: &str) -> String {
        key.to_owned()
    }

    /// Every pair in order under one write lock, so the batch is atomic as a whole.
    async fn put_batch(&self, records: &[(String, V)]) -> Result<()> {
        let mut deduplicated = WriteOrderedMap::default();
        for (key, value) in records {
            deduplicated.insert(key.to_owned(), value.clone());
        }
        let mut table = self.write()?;
        if let Some(capacity) = table.capacity {
            let required =
                u64::try_from(deduplicated.len()).map_err(|_| Error::StorageCountOverflow)?;
            let capacity = u64::from(capacity.get());
            if required > capacity {
                return Err(Error::StorageValueExceedsCapacity { required, capacity });
            }
        }
        for (key, _) in deduplicated.iter() {
            table.slots.remove(key);
        }
        while let Some((key, value)) = deduplicated.pop_oldest() {
            table.put(key, value);
        }
        if !records.is_empty() {
            self.mutations
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        Ok(())
    }

    /// Every key removed under one write lock, so the batch is atomic as a whole.
    async fn remove_batch(&self, keys: &[String]) -> Result<()> {
        let mut table = self.write()?;
        for key in keys {
            table.slots.remove(key);
        }
        if !keys.is_empty() {
            self.mutations
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        Ok(())
    }
}

#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn capacity(keys: u32) -> NonZeroU32 {
        NonZeroU32::new(keys).unwrap()
    }

    #[tokio::test]
    async fn test_memstorage_basic_interface_should_work() {
        let store = MemStorage::new();
        let addr = "0x0000000000000000000000000000000000000001".to_string();

        assert_eq!(store.get(&addr).await.unwrap(), None);

        store.put(&addr, &"value 1".to_string()).await.unwrap();
        assert_eq!(store.get(&addr).await.unwrap(), Some("value 1".into()));

        store.put(&addr, &"value 2".to_string()).await.unwrap();
        assert_eq!(store.get(&addr).await.unwrap(), Some("value 2".into()));
    }

    /// Budget law: a new key beyond the bound retires the least recently written key.
    #[tokio::test]
    async fn test_bounded_put_retires_least_recently_written_key() -> Result<()> {
        let store = MemStorage::bounded(capacity(2));
        store.put("a", &1u8).await?;
        store.put("b", &2u8).await?;
        store.put("c", &3u8).await?;

        assert_eq!(store.count().await?, 2);
        assert_eq!(store.get("a").await?, None);
        assert_eq!(store.get("b").await?, Some(2));
        assert_eq!(store.get("c").await?, Some(3));
        Ok(())
    }

    /// Budget law: rewriting a stored key retires nothing and makes it the newest key.
    #[tokio::test]
    async fn test_bounded_rewrite_keeps_other_keys_and_refreshes_recency() -> Result<()> {
        let store = MemStorage::bounded(capacity(2));
        store.put("a", &1u8).await?;
        store.put("b", &2u8).await?;
        store.put("a", &3u8).await?;
        assert_eq!(store.count().await?, 2);
        assert_eq!(store.get("b").await?, Some(2));

        store.put("c", &4u8).await?;
        assert_eq!(store.get("b").await?, None);
        assert_eq!(store.get("a").await?, Some(3));
        assert_eq!(store.get("c").await?, Some(4));
        Ok(())
    }

    /// An unbounded storage never retires a key.
    #[tokio::test]
    async fn test_unbounded_storage_keeps_every_key() -> Result<()> {
        let store = MemStorage::new();
        for index in 0..64u8 {
            store.put(&index.to_string(), &index).await?;
        }
        assert_eq!(store.count().await?, 64);
        assert_eq!(store.get("0").await?, Some(0));
        Ok(())
    }

    /// Law (batch): `put_batch` on a bounded memory store deduplicates by last write, preserves
    /// existing keys rewritten by the batch, and refuses a deduplicated batch exceeding capacity
    /// without mutating existing records.
    #[tokio::test]
    async fn test_bounded_put_batch_deduplicates_and_refuses_oversized_batch() -> Result<()> {
        let store = MemStorage::bounded(capacity(2));
        store.put("a", &1u8).await?;
        store.put("b", &2u8).await?;

        store
            .put_batch(&[
                ("c".to_owned(), 3u8),
                ("a".to_owned(), 4u8),
                ("c".to_owned(), 5u8),
            ])
            .await?;
        assert_eq!(store.count().await?, 2);
        assert_eq!(store.get("b").await?, None);
        assert_eq!(store.get("a").await?, Some(4));
        assert_eq!(store.get("c").await?, Some(5));

        let refused = store
            .put_batch(&[
                ("x".to_owned(), 1u8),
                ("y".to_owned(), 2u8),
                ("z".to_owned(), 3u8),
            ])
            .await;
        assert!(matches!(
            refused,
            Err(Error::StorageValueExceedsCapacity {
                required: 3,
                capacity: 2,
            })
        ));
        assert_eq!(store.get("a").await?, Some(4));
        assert_eq!(store.get("c").await?, Some(5));
        assert_eq!(store.get("x").await?, None);
        Ok(())
    }
}
