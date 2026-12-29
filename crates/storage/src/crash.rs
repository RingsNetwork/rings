#![deny(missing_docs)]

//! Seed-driven crash-consistent key-value storage modeling [`RecordAuthority`] (`Crash × Meaning`).
//!
//! # Model
//!
//! `SimCrashStorage<V>` separates a process's live page-cache view from stable storage so
//! deterministic simulation tests (#1380) can inject sudden power-loss crashes and boot a fresh
//! `Swarm` over an isolated surviving disk image:
//!
//! - **Durable authorities (`DurableCache`, `Retained`, `Authoritative`)**: every completed
//!   `put`, `remove`, `put_batch`, and `remove_batch` flushes its target state to `durable` in
//!   caller write order (and updates `witnessed` presence markers iff `authority.witnesses()`).
//! - **Cached authority (`Disposable`)**: completed mutations (including automatic retirement of
//!   torn records on read) update `live` while appending chronological operations to `dirty`
//!   without mutating `durable`. On power loss, `dirty` replays in exact syscall order so
//!   intermediate unflushed writes (`put(k, 1); put(k, 2); crash`) and unflushed retirements
//!   remain reachable.
//! - **Mid-syscall crash injection ([`SimCrashStorage::crash_mid_put`],
//!   [`SimCrashStorage::crash_mid_remove`])**: settles all pending page-cache operations followed
//!   by a bounded prefix of the authority's `put_plan` / `remove_plan` in one power-loss event.

use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::RwLockReadGuard;
use std::sync::RwLockWriteGuard;

use async_trait::async_trait;

use super::write_ordered::WriteOrderedMap;
use crate::error::Error;
use crate::error::Result;
use crate::KvStorageInterface;
use crate::KvStorageScan;
use crate::PutStep;
use crate::RecordAuthority;
use crate::RemoveStep;
use crate::ScannedRecord;
use crate::UndecodableRecord;

/// Deterministic SplitMix64 PRNG step for crash-bit sampling.
const fn next_splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Draw one deterministic coin flip from `state`.
const fn next_bool(state: &mut u64) -> bool {
    (next_splitmix64(state) & 1) == 1
}

/// Stored state of one record slot on disk.
#[derive(Clone, Debug, Eq, PartialEq)]
enum DiskCell<V> {
    /// Complete decodable value.
    Whole(V),
    /// Torn record whose rename survived power loss without flushed data.
    Torn,
}

/// Chronological unflushed page-cache syscall recorded on `Disposable` stores.
#[derive(Clone, Debug, Eq, PartialEq)]
enum DirtyOp<V> {
    /// Unflushed `WriteTemporary` + `Rename` placing `V` in the page cache.
    Put(V),
    /// Unflushed `unlink` removing `key` from the page cache.
    Remove,
}

/// Outcome summary of one simulated power-loss crash on [`SimCrashStorage`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CrashSummary {
    /// Unflushed writes whose new value survived whole.
    pub survived_new: usize,
    /// Unflushed writes or removals that reverted to their prior state.
    pub reverted_old: usize,
    /// Unflushed writes whose rename survived without flushed data, leaving a torn record.
    pub torn_records: usize,
    /// Unflushed removals that survived on disk.
    pub survived_removals: usize,
}

/// Internal pure state table separating page-cache (`live` + `dirty`) from disk (`durable`).
#[derive(Debug)]
struct CrashTable<V> {
    /// Authority governing durability, eviction, retirement, and presence markers.
    authority: RecordAuthority,
    /// Optional upper bound on stored key count.
    capacity: Option<NonZeroU32>,
    /// Live view served while the process is running.
    live: WriteOrderedMap<DiskCell<V>>,
    /// Stable disk image surviving power loss prior to settling `dirty`.
    durable: WriteOrderedMap<DiskCell<V>>,
    /// Chronological log of unflushed page-cache mutations, preserving intermediate same-key writes.
    dirty: VecDeque<(String, DirtyOp<V>)>,
    /// Durable `<key>.p` presence markers maintained when `authority.witnesses()`.
    witnessed: BTreeSet<String>,
}

impl<V: Clone> CrashTable<V> {
    /// Construct an empty crash table for `authority` and `capacity`.
    fn new(authority: RecordAuthority, capacity: Option<NonZeroU32>) -> Self {
        Self {
            authority,
            capacity,
            live: WriteOrderedMap::default(),
            durable: WriteOrderedMap::default(),
            dirty: VecDeque::new(),
            witnessed: BTreeSet::new(),
        }
    }

    /// Deep-clone the table preserving exact write order across `live`, `durable`, and `dirty`.
    fn clone_snapshot(&self) -> Self {
        let mut live = WriteOrderedMap::default();
        for (k, v) in self.live.iter_in_write_order() {
            live.insert(k.to_owned(), v.clone());
        }
        let mut durable = WriteOrderedMap::default();
        for (k, v) in self.durable.iter_in_write_order() {
            durable.insert(k.to_owned(), v.clone());
        }
        Self {
            authority: self.authority,
            capacity: self.capacity,
            live,
            durable,
            dirty: self.dirty.clone(),
            witnessed: self.witnessed.clone(),
        }
    }

    /// Validate capacity for `incoming` and return the count of old keys that must be evicted.
    fn check_batch_budget(&self, incoming: &WriteOrderedMap<V>) -> Result<usize> {
        let Some(cap) = self.capacity else {
            return Ok(0);
        };
        let cap_usize = cap.get() as usize;
        let cap_u64 = u64::from(cap.get());
        let incoming_len =
            u64::try_from(incoming.len()).map_err(|_| Error::StorageCountOverflow)?;
        if self.authority.evicts() && incoming.len() > cap_usize {
            return Err(Error::StorageValueExceedsCapacity {
                required: incoming_len,
                capacity: cap_u64,
            });
        }
        let new_keys = incoming
            .iter()
            .filter(|(key, _)| !self.live.contains(key))
            .count();
        if new_keys == 0 || self.live.len().saturating_add(new_keys) <= cap_usize {
            return Ok(0);
        }
        if !self.authority.evicts() {
            let used_u64 =
                u64::try_from(self.live.len()).map_err(|_| Error::StorageCountOverflow)?;
            let req_u64 = u64::try_from(new_keys).map_err(|_| Error::StorageCountOverflow)?;
            return Err(Error::StorageBudgetExhausted {
                used: used_u64,
                required: req_u64,
                capacity: cap_u64,
            });
        }
        Ok(self.live.len().saturating_add(new_keys) - cap_usize)
    }

    /// Ensure `incoming` fits `capacity`, evicting oldest keys when `authority.evicts()`.
    fn ensure_room_for_batch(&mut self, incoming: &WriteOrderedMap<V>) -> Result<()> {
        let excess = self.check_batch_budget(incoming)?;
        if excess == 0 {
            return Ok(());
        }
        let excluded: BTreeSet<&str> = incoming.iter().map(|(k, _)| k).collect();
        for _ in 0..excess {
            let Some(oldest) = self.live.oldest_excluding(&excluded).map(str::to_owned) else {
                break;
            };
            self.apply_remove_internal(&oldest);
        }
        Ok(())
    }

    /// Apply a single write to `live` and either flush to `durable` or append to `dirty`.
    fn apply_put_internal(&mut self, key: String, value: V) {
        let cell = DiskCell::Whole(value.clone());
        self.live.insert(key.clone(), cell.clone());
        if self.authority.flushes() {
            self.durable.insert(key.clone(), cell);
            if self.authority.witnesses() {
                self.witnessed.insert(key);
            }
        } else {
            self.dirty.push_back((key, DirtyOp::Put(value)));
        }
    }

    /// Apply a single removal to `live` and either flush to `durable` or append to `dirty`.
    fn apply_remove_internal(&mut self, key: &str) {
        let had_live = self.live.remove(key).is_some();
        if self.authority.flushes() {
            if self.authority.witnesses() {
                self.witnessed.remove(key);
            }
            self.durable.remove(key);
        } else if had_live || self.durable.contains(key) {
            self.dirty.push_back((key.to_owned(), DirtyOp::Remove));
        }
    }

    /// Flush all pending page-cache operations to `durable` in exact chronological order.
    fn sync_all(&mut self) {
        while let Some((key, op)) = self.dirty.pop_front() {
            match op {
                DirtyOp::Put(current) => {
                    self.durable.insert(key.clone(), DiskCell::Whole(current));
                    if self.authority.witnesses() {
                        self.witnessed.insert(key);
                    }
                }
                DirtyOp::Remove => {
                    if self.authority.witnesses() {
                        self.witnessed.remove(&key);
                    }
                    self.durable.remove(&key);
                }
            }
        }
    }

    /// Rebuild `live` from `durable` in exact write order, marking every indexed durable record
    /// (`Whole` or `Torn`) when `authority.witnesses()` (`FileStore::open` presence law) and
    /// retiring oldest excess records when `authority.evicts()`.
    ///
    /// Law (Unflushed Open Eviction): for `Disposable` (`!flushes()`), opening-time capacity
    /// evictions remove from `live` and append `DirtyOp::Remove` to `dirty` **without** mutating
    /// `durable`, matching `FileStore::open`'s non-flushed unlink so a consecutive crash before
    /// `sync()` can resurrect an opening-time eviction.
    fn reopen_from_durable(&mut self) {
        self.live = WriteOrderedMap::default();
        let snapshot: Vec<(String, DiskCell<V>)> = self
            .durable
            .iter_in_write_order()
            .map(|(k, v)| (k.to_owned(), v.clone()))
            .collect();
        for (key, cell) in snapshot {
            if self.authority.witnesses() {
                self.witnessed.insert(key.clone());
            }
            self.live.insert(key, cell);
        }
        if self.authority.evicts() {
            if let Some(cap) = self.capacity {
                let cap_usize = cap.get() as usize;
                while self.live.len() > cap_usize {
                    let Some((oldest, _)) = self.live.pop_oldest() else {
                        break;
                    };
                    if self.authority.flushes() {
                        self.durable.remove(&oldest);
                    } else {
                        self.dirty.push_back((oldest, DirtyOp::Remove));
                    }
                }
            }
        }
    }

    /// Replay and settle all pending `dirty` operations deterministically from `rng`.
    fn settle_dirty_with_rng(&mut self, rng: &mut u64, summary: &mut CrashSummary) {
        while let Some((key, op)) = self.dirty.pop_front() {
            match op {
                DirtyOp::Put(current) => {
                    let rename_survives = next_bool(rng);
                    let data_survives = next_bool(rng);
                    match (rename_survives, data_survives) {
                        (true, true) => {
                            self.durable.insert(key, DiskCell::Whole(current));
                            summary.survived_new = summary.survived_new.saturating_add(1);
                        }
                        (true, false) => {
                            self.durable.insert(key, DiskCell::Torn);
                            summary.torn_records = summary.torn_records.saturating_add(1);
                        }
                        (false, _) => {
                            summary.reverted_old = summary.reverted_old.saturating_add(1);
                        }
                    }
                }
                DirtyOp::Remove => {
                    if next_bool(rng) {
                        if self.durable.remove(&key).is_some() {
                            summary.survived_removals = summary.survived_removals.saturating_add(1);
                        }
                    } else if self.durable.contains(&key) {
                        summary.reverted_old = summary.reverted_old.saturating_add(1);
                    }
                }
            }
        }
    }

    /// Count `DiskCell::Torn` records currently present on `durable`.
    fn durable_torn_count(&self) -> usize {
        self.durable
            .iter()
            .filter(|(_, cell)| matches!(cell, DiskCell::Torn))
            .count()
    }

    /// Execute one power-loss crash and reopen `live` from `durable`.
    fn crash_with_rng(&mut self, rng: &mut u64) -> CrashSummary {
        let mut summary = CrashSummary::default();
        self.settle_dirty_with_rng(rng, &mut summary);
        self.reopen_from_durable();
        summary.torn_records = self.durable_torn_count();
        summary
    }

    /// Execute `self.authority.put_plan()[..completed_steps]` from the shared [`RecordAuthority`]
    /// single source of truth (`PutStep`), settling any prior unflushed `dirty` prefix first.
    fn crash_mid_put_with_rng(
        &mut self,
        key: &str,
        value: &V,
        completed_steps: usize,
        rng: &mut u64,
    ) -> Result<CrashSummary> {
        let mut incoming = WriteOrderedMap::default();
        incoming.insert(key.to_owned(), value.clone());
        let excess = self.check_batch_budget(&incoming)?;
        let (mut wrote_temp, mut synced_temp, mut renamed, mut synced_dir, mut marked) =
            (false, false, false, false, false);
        for &step in self.authority.put_plan().iter().take(completed_steps) {
            match step {
                PutStep::WriteTemporary => wrote_temp = true,
                PutStep::SyncTemporary => synced_temp = true,
                PutStep::Rename => renamed = true,
                PutStep::SyncDirectory => synced_dir = true,
                PutStep::Witness => marked = true,
            }
        }
        let mut summary = CrashSummary::default();
        if renamed && self.authority.evicts() && excess > 0 {
            let excluded = BTreeSet::from([key]);
            for _ in 0..excess {
                let Some(oldest) = self.live.oldest_excluding(&excluded).map(str::to_owned) else {
                    break;
                };
                self.live.remove(&oldest);
                if synced_dir {
                    if self.durable.remove(&oldest).is_some() {
                        summary.survived_removals = summary.survived_removals.saturating_add(1);
                    }
                } else {
                    self.dirty.push_back((oldest, DirtyOp::Remove));
                }
            }
        }
        // Settle prior chronological `dirty` operations first so intermediate unflushed versions of
        // `key` remain recoverable if this in-flight `Rename` does not survive.
        self.settle_dirty_with_rng(rng, &mut summary);

        let data_survives = synced_temp || (wrote_temp && next_bool(rng));
        let rename_survives = synced_dir || (renamed && next_bool(rng));
        if marked {
            self.witnessed.insert(key.to_owned());
        }
        match (rename_survives, data_survives) {
            (true, true) => {
                self.durable
                    .insert(key.to_owned(), DiskCell::Whole(value.clone()));
                summary.survived_new = summary.survived_new.saturating_add(1);
            }
            (true, false) => {
                self.durable.insert(key.to_owned(), DiskCell::Torn);
                summary.torn_records = summary.torn_records.saturating_add(1);
            }
            (false, _) if wrote_temp => {
                summary.reverted_old = summary.reverted_old.saturating_add(1);
            }
            (false, _) => {}
        }
        self.reopen_from_durable();
        summary.torn_records = self.durable_torn_count();
        Ok(summary)
    }

    /// Execute `self.authority.remove_plan()[..completed_steps]` from the shared
    /// [`RecordAuthority`] single source of truth (`RemoveStep`).
    fn crash_mid_remove_with_rng(
        &mut self,
        key: &str,
        completed_steps: usize,
        rng: &mut u64,
    ) -> CrashSummary {
        let (mut unwitnessed, mut synced_unwitness, mut removed, mut synced_remove) =
            (false, false, false, false);
        for &step in self.authority.remove_plan().iter().take(completed_steps) {
            match step {
                RemoveStep::Unwitness => unwitnessed = true,
                RemoveStep::Remove => removed = true,
                RemoveStep::SyncDirectory => {
                    if removed {
                        synced_remove = true;
                    } else {
                        synced_unwitness = true;
                    }
                }
            }
        }
        let mut summary = CrashSummary::default();
        self.settle_dirty_with_rng(rng, &mut summary);

        let unwitness_survives = synced_unwitness || (unwitnessed && next_bool(rng));
        if unwitness_survives {
            self.witnessed.remove(key);
        }
        let remove_survives = synced_remove || (removed && next_bool(rng));
        if remove_survives {
            if self.durable.remove(key).is_some() {
                summary.survived_removals = summary.survived_removals.saturating_add(1);
            }
        } else if removed && self.durable.contains(key) {
            summary.reverted_old = summary.reverted_old.saturating_add(1);
        }
        self.reopen_from_durable();
        summary.torn_records = self.durable_torn_count();
        summary
    }

    /// Inject an out-of-band external record loss (`delete_record = true`) or in-place bit-rot
    /// (`delete_record = false`) on `self`.
    fn apply_external_fault(&mut self, key: &str, delete_record: bool) {
        self.dirty.retain(|(k, _)| k != key);
        if delete_record {
            self.durable.remove(key);
            self.live.remove(key);
        } else {
            let _ = self.durable.replace_existing(key, DiskCell::Torn);
            let _ = self.live.replace_existing(key, DiskCell::Torn);
        }
    }

    /// Read `key`, retiring undecodable records via `Self::apply_remove_internal` so `Disposable`
    /// retirement respects non-flushed unlink durability (`FileStore::retire_observed`).
    fn read_key(&mut self, key: &str) -> Result<Option<V>> {
        match self.live.get(key).cloned() {
            Some(DiskCell::Whole(value)) => Ok(Some(value)),
            Some(DiskCell::Torn) => {
                if self.authority.retires_undecodable() {
                    self.authority.report_retired(key);
                    self.apply_remove_internal(key);
                    Ok(None)
                } else {
                    Err(Error::StorageRecordUndecodable(UndecodableRecord {
                        name: key.to_owned(),
                    }))
                }
            }
            None => {
                if self.authority.witnesses() && self.witnessed.contains(key) {
                    Err(Error::StorageRecordMissing(UndecodableRecord {
                        name: key.to_owned(),
                    }))
                } else {
                    Ok(None)
                }
            }
        }
    }
}

/// Shareable crash-injectable key-value store parameterized by [`RecordAuthority`].
///
/// Acts strictly as a thin synchronization shell delegating all state transitions to `CrashTable`.
#[derive(Debug)]
pub struct SimCrashStorage<V> {
    /// Shared lock-protected crash table.
    inner: Arc<RwLock<CrashTable<V>>>,
    /// Shared monotonic count of committed mutations across all clones.
    mutations: Arc<std::sync::atomic::AtomicU64>,
}

impl<V> Clone for SimCrashStorage<V> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            mutations: Arc::clone(&self.mutations),
        }
    }
}

impl<V: Clone> SimCrashStorage<V> {
    /// Open an unbounded crash-consistent store with the laws of `authority`.
    pub fn new(authority: RecordAuthority) -> Self {
        Self {
            inner: Arc::new(RwLock::new(CrashTable::new(authority, None))),
            mutations: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// Open a bounded crash-consistent store holding at most `key_capacity` keys under `authority`.
    pub fn bounded(authority: RecordAuthority, key_capacity: NonZeroU32) -> Self {
        Self {
            inner: Arc::new(RwLock::new(CrashTable::new(authority, Some(key_capacity)))),
            mutations: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// Return the [`RecordAuthority`] governing this store.
    pub fn authority(&self) -> Result<RecordAuthority> {
        Ok(self.read()?.authority)
    }

    /// Explicitly flush any pending page-cache mutations to stable storage in exact write order.
    pub fn sync(&self) -> Result<()> {
        self.write()?.sync_all();
        Ok(())
    }

    /// Simulate a sudden power-loss crash in-place driven deterministically by `seed`.
    pub fn crash_from_seed(&self, mut seed: u64) -> Result<CrashSummary> {
        // Hold the write guard through the revision bump so no concurrent reader can observe the
        // reopened post-crash table with the pre-crash `mutation_count`.
        let mut guard = self.write()?;
        let summary = guard.crash_with_rng(&mut seed);
        self.mutations
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok(summary)
    }

    /// Fork an isolated post-crash disk image driven by `seed` before killing a running process,
    /// ensuring old handles cannot leak writes into the surviving disk image.
    pub fn fork_crashed(&self, mut seed: u64) -> Result<(Self, CrashSummary)> {
        let mut forked = self.read()?.clone_snapshot();
        let summary = forked.crash_with_rng(&mut seed);
        Ok((
            Self {
                inner: Arc::new(RwLock::new(forked)),
                mutations: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            },
            summary,
        ))
    }

    /// Simulate power loss after executing at most `completed_steps` of a single `put(key, value)`
    /// plan on this store's authority in one unified crash event.
    pub fn crash_mid_put(
        &self,
        key: &str,
        value: &V,
        completed_steps: usize,
        mut seed: u64,
    ) -> Result<CrashSummary> {
        let mut table = self.write()?;
        let summary = table.crash_mid_put_with_rng(key, value, completed_steps, &mut seed)?;
        self.mutations
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok(summary)
    }

    /// Simulate power loss after executing at most `completed_steps` of `remove(key)` in one
    /// unified crash event.
    pub fn crash_mid_remove(
        &self,
        key: &str,
        completed_steps: usize,
        mut seed: u64,
    ) -> Result<CrashSummary> {
        let mut table = self.write()?;
        let summary = table.crash_mid_remove_with_rng(key, completed_steps, &mut seed);
        self.mutations
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok(summary)
    }

    /// Inject an out-of-band external record loss (`delete_record = true`, testing
    /// [`Error::StorageRecordMissing`] on witnessed authoritative stores) or in-place bit-rot
    /// corruption (`delete_record = false`, preserving write recency and capacity bounds).
    pub fn inject_external_fault(&self, key: &str, delete_record: bool) -> Result<()> {
        let mut table = self.write()?;
        table.apply_external_fault(key, delete_record);
        self.mutations
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// Acquire a shared read guard over the crash table.
    fn read(&self) -> Result<RwLockReadGuard<'_, CrashTable<V>>> {
        self.inner.read().map_err(|_| Error::LockPoisoned)
    }

    /// Acquire an exclusive write guard over the crash table.
    fn write(&self) -> Result<RwLockWriteGuard<'_, CrashTable<V>>> {
        self.inner.write().map_err(|_| Error::LockPoisoned)
    }
}

#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
impl<V> KvStorageInterface<V> for SimCrashStorage<V>
where V: Clone + Send + Sync
{
    async fn get(&self, key: &str) -> Result<Option<V>> {
        let mut table = self.write()?;
        let before = table.live.len();
        let res = table.read_key(key);
        if table.live.len() != before {
            self.mutations
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        res
    }

    async fn put(&self, key: &str, value: &V) -> Result<()> {
        let mut incoming = WriteOrderedMap::default();
        incoming.insert(key.to_owned(), value.clone());
        let mut table = self.write()?;
        table.ensure_room_for_batch(&incoming)?;
        table.apply_put_internal(key.to_owned(), value.clone());
        self.mutations
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    async fn get_all(&self) -> Result<Vec<(String, V)>> {
        let mut table = self.write()?;
        let before = table.live.len();
        let mut names: BTreeSet<String> = table.live.iter().map(|(k, _)| k.to_owned()).collect();
        if table.authority.witnesses() {
            for witnessed in &table.witnessed {
                names.insert(witnessed.clone());
            }
        }
        let mut results = Vec::with_capacity(names.len());
        for key in names {
            if let Some(value) = table.read_key(&key)? {
                results.push((key, value));
            }
        }
        if table.live.len() != before {
            self.mutations
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        Ok(results)
    }

    async fn remove(&self, key: &str) -> Result<()> {
        let mut table = self.write()?;
        table.apply_remove_internal(key);
        self.mutations
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    async fn clear(&self) -> Result<()> {
        let mut table = self.write()?;
        let keys: Vec<String> = table
            .live
            .iter_in_write_order()
            .map(|(k, _)| k.to_owned())
            .collect();
        for key in keys {
            table.apply_remove_internal(&key);
        }
        if table.authority.witnesses() {
            table.witnessed.clear();
        }
        self.mutations
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    async fn count(&self) -> Result<u32> {
        let len = self.read()?.live.len();
        u32::try_from(len).map_err(|_| Error::StorageCountOverflow)
    }

    fn mutation_count(&self) -> Option<u64> {
        Some(self.mutations.load(std::sync::atomic::Ordering::Acquire))
    }
}

#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
impl<V> KvStorageScan<V> for SimCrashStorage<V>
where V: Clone + Send + Sync
{
    async fn scan(&self) -> Result<Vec<ScannedRecord<V>>> {
        let table = self.read()?;
        let mut records = Vec::with_capacity(table.live.len());
        let mut seen = BTreeSet::new();
        for (key, cell) in table.live.iter() {
            seen.insert(key.to_owned());
            match cell {
                DiskCell::Whole(value) => records.push(ScannedRecord::Filed {
                    key: key.to_owned(),
                    value: value.clone(),
                }),
                DiskCell::Torn => records.push(ScannedRecord::Undecodable(UndecodableRecord {
                    name: key.to_owned(),
                })),
            }
        }
        if table.authority.witnesses() {
            for marker in &table.witnessed {
                if !seen.contains(marker) {
                    records.push(ScannedRecord::Missing(UndecodableRecord {
                        name: marker.clone(),
                    }));
                }
            }
        }
        Ok(records)
    }

    fn record_name(&self, key: &str) -> String {
        key.to_owned()
    }

    async fn put_batch(&self, records: &[(String, V)]) -> Result<()> {
        let mut deduplicated = WriteOrderedMap::default();
        for (key, value) in records {
            deduplicated.insert(key.clone(), value.clone());
        }
        let mut table = self.write()?;
        table.ensure_room_for_batch(&deduplicated)?;
        while let Some((key, value)) = deduplicated.pop_oldest() {
            table.apply_put_internal(key, value);
        }
        if !records.is_empty() {
            self.mutations
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        Ok(())
    }

    async fn remove_batch(&self, keys: &[String]) -> Result<()> {
        let mut table = self.write()?;
        for key in keys {
            table.apply_remove_internal(key);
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
#[expect(clippy::panic, clippy::unwrap_used)]
mod tests {
    use std::num::NonZeroU32;

    use super::SimCrashStorage;
    use crate::error::Error;
    use crate::error::Result;
    use crate::KvStorageInterface;
    use crate::KvStorageScan;
    use crate::RecordAuthority;
    use crate::ScannedRecord;

    fn cap(n: u32) -> NonZeroU32 {
        NonZeroU32::new(n).unwrap()
    }

    #[tokio::test]
    async fn test_durable_mid_put_never_tears_or_orphans_marker() -> Result<()> {
        for authority in [
            RecordAuthority::Authoritative,
            RecordAuthority::Retained,
            RecordAuthority::DurableCache,
        ] {
            for step in 0..=5 {
                for seed in 0..64_u64 {
                    let store = SimCrashStorage::new(authority);
                    store.put("k", &10_u32).await?;
                    let summary = store.crash_mid_put("k", &20_u32, step, seed)?;
                    assert_eq!(
                        summary.torn_records, 0,
                        "{authority:?} tore at step {step} seed {seed}"
                    );
                    if step == 0 {
                        assert_eq!(summary.reverted_old, 0);
                    }
                    let scanned = store.scan().await?;
                    assert_eq!(scanned.len(), 1);
                    match scanned.first().unwrap() {
                        ScannedRecord::Filed { key, value } => {
                            assert_eq!(key, "k");
                            assert!(*value == 10 || *value == 20);
                        }
                        other => panic!("unexpected scan state {other:?} for {authority:?}"),
                    }
                    if step == 5 {
                        assert_eq!(store.get("k").await?, Some(20));
                    }
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_disposable_intermediate_mutations_and_unflushed_torn_retirement() -> Result<()> {
        let mut observed_torn = false;
        let mut observed_intermediate_one = false;
        let mut observed_final_two = false;
        let mut observed_torn_resurrected = false;

        for seed in 0..256_u64 {
            // `put(k, 1); put(k, 2); crash`: intermediate value `1` must be reachable when
            // write 1's rename+data survive while write 2's rename does not!
            let store = SimCrashStorage::new(RecordAuthority::Disposable);
            store.put("k", &1_u32).await?;
            store.put("k", &2_u32).await?;
            let summary = store.crash_from_seed(seed)?;
            if summary.torn_records > 0
                && matches!(store.scan().await?.as_slice(), [
                    ScannedRecord::Undecodable(_)
                ])
            {
                observed_torn = true;
                assert_eq!(store.get("k").await?, None);
                assert_eq!(store.count().await?, 0);
                // Because `Disposable` unlink of a retired torn record is NOT flushed, a second
                // crash can resurrect the torn record on disk before `sync()`.
                let _ = store.crash_from_seed(seed.wrapping_add(1))?;
                if matches!(store.scan().await?.as_slice(), [
                    ScannedRecord::Undecodable(_)
                ]) {
                    observed_torn_resurrected = true;
                }
            } else {
                match store.get("k").await? {
                    Some(1) => observed_intermediate_one = true,
                    Some(2) => observed_final_two = true,
                    _ => {}
                }
            }
        }
        assert!(observed_torn, "must sample torn record");
        assert!(
            observed_intermediate_one,
            "must recover intermediate unflushed write `1`"
        );
        assert!(observed_final_two, "must recover final unflushed write `2`");
        assert!(
            observed_torn_resurrected,
            "unflushed disposable torn retirement must be able to resurrect on second crash"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_authoritative_four_step_removal_plan_and_witness_laws() -> Result<()> {
        let store = SimCrashStorage::new(RecordAuthority::Authoritative);
        store.put("stream-1", &42_u64).await?;
        store.inject_external_fault("stream-1", false)?;
        // Step 2 (`Unwitness` + `SyncDirectory`, before step 3 `Remove`): record must NEVER be
        // deleted yet, and reopen re-marks the torn file!
        store.crash_mid_remove("stream-1", 2, 0x99)?;
        store.inject_external_fault("stream-1", true)?;
        assert!(matches!(
            store.get("stream-1").await,
            Err(Error::StorageRecordMissing(_))
        ));

        let mut step3_kept = false;
        let mut step3_removed = false;
        for step in 0..=4 {
            for seed in 0..32_u64 {
                let clone_store = SimCrashStorage::new(RecordAuthority::Authoritative);
                clone_store.put("stream-2", &99_u64).await?;
                clone_store.crash_mid_remove("stream-2", step, seed)?;
                for rec in clone_store.scan().await? {
                    assert!(!matches!(rec, ScannedRecord::Missing(_)));
                }
                let val = clone_store.get("stream-2").await?;
                if step <= 2 {
                    assert_eq!(
                        val,
                        Some(99),
                        "steps 0..=2 precede Remove and must retain record"
                    );
                } else if step == 3 {
                    if val.is_some() {
                        step3_kept = true;
                    } else {
                        step3_removed = true;
                    }
                } else {
                    assert_eq!(
                        val, None,
                        "step 4 completed final SyncDirectory and must delete"
                    );
                }
            }
        }
        assert!(
            step3_kept && step3_removed,
            "step 3 (before final SyncDirectory) must sample both rollback and removal"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_write_recency_preserved_across_sync_and_reverted_crash() -> Result<()> {
        let store = SimCrashStorage::bounded(RecordAuthority::Disposable, cap(2));
        store.put("z", &1_u8).await?;
        store.put("a", &2_u8).await?;
        store.sync()?;
        store.crash_from_seed(0x42)?;
        store.put("m", &3_u8).await?;
        assert_eq!(store.get("z").await?, None);
        assert_eq!(store.get("a").await?, Some(2));
        assert_eq!(store.get("m").await?, Some(3));

        for refusing in [RecordAuthority::Retained, RecordAuthority::Authoritative] {
            let bstore = SimCrashStorage::bounded(refusing, cap(2));
            bstore.put("a", &1_u8).await?;
            bstore.put("b", &2_u8).await?;
            assert!(matches!(
                bstore.put("c", &3_u8).await,
                Err(Error::StorageBudgetExhausted { .. })
            ));
        }
        for evicting in [RecordAuthority::Disposable, RecordAuthority::DurableCache] {
            let estore = SimCrashStorage::bounded(evicting, cap(2));
            estore.put("a", &1_u8).await?;
            estore.put("b", &2_u8).await?;
            estore.sync()?;
            estore.crash_mid_put("c", &3_u8, 1, 0x1234)?;
            assert_eq!(estore.get("a").await?, Some(1));
            assert_eq!(estore.get("b").await?, Some(2));
        }

        // Consecutive-crash witness: when a `Disposable` eviction of `"a"` rolls back on crash #1
        // while `"c"` survives (`durable` temporarily has 3 records > cap 2), reopen #1 evicts
        // `"a"` into `dirty` (NOT `durable`). If `"b"` is then unlinked and crash #2 rolls back
        // `"a"`'s opening-time eviction while persisting `"b"`'s removal, `"a"` resurrects!
        let mut resurrected_open_eviction = false;
        for s1 in 1..128_u64 {
            for s2 in 1..64_u64 {
                let dstore = SimCrashStorage::bounded(RecordAuthority::Disposable, cap(2));
                dstore.put("a", &10_u8).await?;
                dstore.put("b", &20_u8).await?;
                dstore.sync()?;
                dstore.put("c", &30_u8).await?;
                let _ = dstore.crash_from_seed(s1)?;
                if dstore.get("c").await? != Some(30) || dstore.get("a").await?.is_some() {
                    continue;
                }
                dstore.remove("b").await?;
                let _ = dstore.crash_from_seed(s2)?;
                if dstore.get("a").await? == Some(10) && dstore.get("b").await?.is_none() {
                    resurrected_open_eviction = true;
                    break;
                }
            }
            if resurrected_open_eviction {
                break;
            }
        }
        assert!(
            resurrected_open_eviction,
            "unflushed Disposable reopen eviction must remain recoverable across a second crash"
        );
        Ok(())
    }
}
