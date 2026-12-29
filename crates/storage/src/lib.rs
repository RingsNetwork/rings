//! Key-value storage adapters and their shared behavioral contract.
//!
//! Capacity is backend-specific and always counts the unit named by its constructor:
//! `MemStorage::bounded` and `IdbStorage` count keys/rows, while `FileStorage` counts
//! serialized record bytes. Bounded adapters preserve their
//! documented eviction order; memory and file use write recency, while IndexedDB uses access
//! recency. Replacing one adapter with another can therefore change both budget units and
//! retention order.

#![deny(missing_docs)]
#![deny(clippy::missing_docs_in_private_items)]

pub mod error;
#[cfg(all(feature = "wasm", target_family = "wasm"))]
pub mod js_value;
pub use error::Error;
pub use error::Result;

#[cfg(all(test, target_family = "wasm"))]
wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_browser);

#[cfg(any(test, feature = "dummy", feature = "test-helpers"))]
pub mod crash;
#[cfg(all(feature = "std", not(all(feature = "wasm", target_family = "wasm"))))]
pub mod file;
#[cfg(all(feature = "wasm", target_family = "wasm"))]
pub mod idb;
pub mod memory;
mod write_ordered;

use async_trait::async_trait;

#[cfg(any(test, feature = "dummy", feature = "test-helpers"))]
pub use crate::crash::CrashSummary;
#[cfg(any(test, feature = "dummy", feature = "test-helpers"))]
pub use crate::crash::SimCrashStorage;
pub use crate::memory::MemStorage;

/// The authority of a store's records, fixed when the store is opened: a point of the
/// durable-records lattice, the product of a crash chain (is a completed write kept across a
/// crash?) and a meaning chain (what does an absent record mean to its owner?).
///
/// ```text
///                  crash    absent means            decode    budget    durability
/// Disposable       cached   the owner's default     retire    evict     engine default
/// DurableCache     durable  the owner's default     retire    evict     survives a crash
/// Retained         durable  never written, or       retire    refuse    survives a crash
///                           retired by its owner
/// Authoritative    durable  never written           report    refuse    survives a crash
/// ```
///
/// Every backend that takes an authority shares three laws, each a monotone predicate of it:
///
/// - **Decode.** A store below the authoritative meaning retires a record the current schema
///   cannot decode, on the read that finds it, and reports it absent; an authoritative store
///   reports the record and keeps it.
/// - **Budget (refuse, never evict).** A store whose absent record means the owner's default
///   retires its oldest records (by the backend's own order) to make room; a retained or an
///   authoritative store retires nothing, and a write of a new record into a full store, or an
///   open under a lowered budget, fails with `Error::StorageBudgetExhausted` and changes
///   nothing. An evicted retained record would be a loss its owner never chose (held mail), and
///   an evicted authoritative one would be indistinguishable from one never written, which
///   silently rolls its state back (#923).
/// - **Durability.** A disposable store's latest writes may be lost by a crash; every other
///   store reports a write complete only once it survives a process or a system crash (`FileStorage` flushes the file and its directory; `IdbStorage` commits with
///   `durability: "strict"`, #912).
///
/// The budget's unit and the open laws are per backend and documented there (`FileStorage`
/// counts bytes; `IdbStorage` counts rows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecordAuthority {
    /// A cache its owner can rebuild or do without, whose latest writes a crash may lose.
    Disposable,
    /// State its owner can rebuild, but whose loss costs it something (the onion entry guards,
    /// #911): every completed write survives a crash, while an absent or undecodable record
    /// still means the owner's default. A record it retires as undecodable is logged at `warn`
    /// with its name, since a crash cannot produce one: only a loss outside the store, or a
    /// schema change, can.
    DurableCache,
    /// The only copy of state whose loss is a liveness failure, not a safety one (the relay
    /// inbox carriers, #1021): every completed write survives a crash and nothing is evicted,
    /// so a record is gone only once its owner retired it, while a record that does not decode
    /// is retired (and logged), since failing it closed would protect nothing.
    Retained,
    /// The only copy of its state.
    Authoritative,
}

/// The crash chain of the durable-records lattice: is a completed write kept across a crash?
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Crash {
    /// Lost at every restart (an in-memory store).
    Volatile,
    /// Kept unless a crash loses the latest writes or tears a record.
    Cached,
    /// Kept: a completed write or removal survives a process or a system crash.
    Durable,
}

/// The meaning chain of the durable-records lattice: what does an absent record mean to its
/// owner?
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Meaning {
    /// The owner's default: any record may be dropped and rebuilt.
    Rebuild,
    /// Never written, or retired by the owner: a loss is a liveness failure.
    Retained,
    /// Never written: a loss is a safety failure.
    Authoritative,
}

impl RecordAuthority {
    /// The authority's two components, its point of the lattice (pure). Every law below is a
    /// function of them, never of the variant, so a new point inherits the laws its components
    /// imply.
    pub const fn components(self) -> (Crash, Meaning) {
        match self {
            Self::Disposable => (Crash::Cached, Meaning::Rebuild),
            Self::DurableCache => (Crash::Durable, Meaning::Rebuild),
            Self::Retained => (Crash::Durable, Meaning::Retained),
            Self::Authoritative => (Crash::Durable, Meaning::Authoritative),
        }
    }

    /// The authority's crash component.
    pub const fn crash(self) -> Crash {
        self.components().0
    }

    /// The authority's meaning component.
    pub const fn meaning(self) -> Meaning {
        self.components().1
    }

    /// Whether a read retires a record it cannot decode instead of reporting it (the decode law,
    /// shared by every backend that takes an authority): every meaning below `Authoritative`
    /// retires; only an authoritative owner, whose absent record means "never written", needs
    /// the record kept (fail closed).
    #[cfg(any(
        feature = "std",
        all(feature = "wasm", target_family = "wasm"),
        test,
        feature = "dummy",
        feature = "test-helpers"
    ))]
    pub(crate) const fn retires_undecodable(self) -> bool {
        !matches!(self.meaning(), Meaning::Authoritative)
    }

    /// Whether a completed write must survive a process or a system crash (the durability law,
    /// shared by every backend that takes an authority): `crash = Durable`. The file store
    /// flushes its writes, and IndexedDB commits them with strict durability.
    #[cfg(any(
        feature = "std",
        all(feature = "wasm", target_family = "wasm"),
        test,
        feature = "dummy",
        feature = "test-helpers"
    ))]
    pub(crate) const fn flushes(self) -> bool {
        matches!(self.crash(), Crash::Durable)
    }

    /// Whether the budget retires the oldest records to make room, instead of refusing the write
    /// (the budget law, shared by every backend that takes an authority): `meaning = Rebuild`,
    /// since an evicted record of any higher meaning is a loss.
    #[cfg(any(
        feature = "std",
        all(feature = "wasm", target_family = "wasm"),
        test,
        feature = "dummy",
        feature = "test-helpers"
    ))]
    pub(crate) const fn evicts(self) -> bool {
        matches!(self.meaning(), Meaning::Rebuild)
    }

    /// Whether the store keeps a witness of every record's presence (the presence law):
    /// `meaning = Authoritative`, the one meaning under which an absent record must be told
    /// apart from one never written.
    #[cfg(any(
        all(feature = "std", not(all(feature = "wasm", target_family = "wasm"))),
        test,
        feature = "dummy"
    ))]
    pub(crate) const fn witnesses(self) -> bool {
        matches!(self.meaning(), Meaning::Authoritative)
    }

    /// Log the retirement of the undecodable record `name` under the decode law: at `warn` for a
    /// durable store, whose completed writes a crash never tears, so that only a loss outside the
    /// store or a schema change can explain it, and silently otherwise.
    #[cfg(any(
        feature = "std",
        all(feature = "wasm", target_family = "wasm"),
        test,
        feature = "dummy",
        feature = "test-helpers"
    ))]
    pub(crate) fn report_retired(self, name: &str) {
        if self.flushes() {
            tracing::warn!(
                record = name,
                "durable record does not decode; retired, its owner rebuilds it"
            );
        }
    }

    /// Canonical persistence plan of a single-key `put` (pure; shared single source of truth
    /// between native `FileStorage` and deterministic `SimCrashStorage`).
    #[cfg(any(
        all(feature = "std", not(all(feature = "wasm", target_family = "wasm"))),
        test,
        feature = "dummy"
    ))]
    pub(crate) const fn put_plan(self) -> &'static [PutStep] {
        match (self.flushes(), self.witnesses()) {
            (true, true) => &[
                PutStep::WriteTemporary,
                PutStep::SyncTemporary,
                PutStep::Rename,
                PutStep::SyncDirectory,
                PutStep::Witness,
            ],
            (true, false) => &[
                PutStep::WriteTemporary,
                PutStep::SyncTemporary,
                PutStep::Rename,
                PutStep::SyncDirectory,
            ],
            (false, _) => &[PutStep::WriteTemporary, PutStep::Rename],
        }
    }

    /// Canonical persistence plan of a removal (pure; shared single source of truth between
    /// native `FileStorage` and deterministic `SimCrashStorage`).
    #[cfg(any(
        all(feature = "std", not(all(feature = "wasm", target_family = "wasm"))),
        test,
        feature = "dummy"
    ))]
    pub(crate) const fn remove_plan(self) -> &'static [RemoveStep] {
        match (self.flushes(), self.witnesses()) {
            (true, true) => &[
                RemoveStep::Unwitness,
                RemoveStep::SyncDirectory,
                RemoveStep::Remove,
                RemoveStep::SyncDirectory,
            ],
            (true, false) => &[RemoveStep::Remove, RemoveStep::SyncDirectory],
            (false, _) => &[RemoveStep::Remove],
        }
    }
}

/// One persistence step of a `put`, interpreted identically by `FileStorage` and `SimCrashStorage`.
#[cfg(any(
    all(feature = "std", not(all(feature = "wasm", target_family = "wasm"))),
    test,
    feature = "dummy"
))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PutStep {
    /// Write the record to its temporary file.
    WriteTemporary,
    /// Flush the temporary file's contents to stable storage.
    SyncTemporary,
    /// Rename the temporary file over the record, making room first (the budget law).
    Rename,
    /// Flush the directory's entries (the rename, and any eviction) to stable storage.
    SyncDirectory,
    /// Mark the record present, unless it is, and flush the directory (the presence law).
    Witness,
}

/// One persistence step of a removal, interpreted identically by `FileStorage` and `SimCrashStorage`.
#[cfg(any(
    all(feature = "std", not(all(feature = "wasm", target_family = "wasm"))),
    test,
    feature = "dummy"
))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RemoveStep {
    /// Remove the records' presence markers before directory sync and record unlink.
    Unwitness,
    /// Remove the records and forget them.
    Remove,
    /// Flush the directory's entries (the unwitness or removals) to stable storage.
    SyncDirectory,
}

/// A record a storage cannot serve, named so that its owner can fail closed on it instead of
/// losing it: one it holds but cannot read or decode, or one it witnessed as written and no
/// longer holds.
///
/// A storage that reports such a record keeps whatever it has of it (the record, or its
/// presence marker): only its owner, or an operator, may decide that the state it held is
/// forfeit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UndecodableRecord {
    /// The name the record is filed under: [`KvStorageScan::record_name`] of the key it is
    /// filed as, which is the key itself or the backend's image of it (`FileStorage`: the file
    /// name).
    pub name: String,
}

/// One record of a [`KvStorageScan::scan`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScannedRecord<V> {
    /// A whole record of `key`, filed under that key's own name.
    Filed {
        /// The record's key.
        key: String,
        /// The record's value.
        value: V,
    },
    /// Anything else found under a record's name: a record the storage cannot read or decode,
    /// or one that is not filed under its own key's name.
    Undecodable(UndecodableRecord),
    /// Nothing found under a name the storage witnessed as written: a record lost outside the
    /// store (the presence law of an authoritative store, #915). A storage that keeps no
    /// witness never reports it.
    Missing(UndecodableRecord),
}

impl std::fmt::Display for UndecodableRecord {
    /// The record's name.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "record {}", self.name)
    }
}

/// Backend-neutral operations over stored key-value pairs.
///
/// This interface does not imply a common capacity unit, eviction order, or overwrite effect.
/// Each bounded implementation documents whether its limit counts rows, keys, or serialized
/// bytes, how it chooses entries to retire, and how replacing a value affects the budget.
/// Backend-specific failure guarantees are documented by each implementation.
#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
pub trait KvStorageInterface<V> {
    /// Get a cache entry by `key`.
    async fn get(&self, key: &str) -> Result<Option<V>>;

    /// Put `entry` in the cache under `key`.
    async fn put(&self, key: &str, value: &V) -> Result<()>;

    /// Return every key value pair in this storage.
    async fn get_all(&self) -> Result<Vec<(String, V)>>;

    /// Remove an `entry` by `key`.
    async fn remove(&self, key: &str) -> Result<()>;

    /// Delete all values.
    async fn clear(&self) -> Result<()>;

    /// Get the current storage usage.
    async fn count(&self) -> Result<u32>;

    /// Monotonic count of completed backend mutations (`put` / `remove` / `clear` / batches),
    /// including writes committed on a background pool after caller cancellation. Returns `None`
    /// when the backend does not expose external/shared-handle mutation tracking; in-band writes
    /// through `PeerRing` remain fenced by `RemovalIndex::write_rev`, and each repair slice still
    /// verifies its entries' content fingerprints.
    fn mutation_count(&self) -> Option<u64> {
        None
    }
}

/// A key-value storage that enumerates its records one by one, reporting those it cannot read
/// or decode instead of failing or deleting, together with the naming that ties a reported
/// record back to its key.
///
/// **Law (agreement).** A decoded pair is reported only under its own key's name; anything else
/// found under a record's name is undecodable for that name, and a name the storage witnessed
/// as written with nothing filed under it is missing:
///
/// ```text
/// Filed { k, v }   ⟺  a whole record (k, v) filed under record_name(k)
/// Undecodable(u)   ⟺  anything else filed under u.name
/// Missing(u)       ⟺  u.name witnessed as written, and nothing filed under it
/// ```
///
/// An owner restores exactly the `Filed` records and fails closed on the names of the rest, so
/// both methods are required: a default for either could break the agreement for a backend that
/// overrides the other.
#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
pub trait KvStorageScan<V>: KvStorageInterface<V> {
    /// Return every record of this storage as a [`ScannedRecord`]; a scan deletes nothing.
    async fn scan(&self) -> Result<Vec<ScannedRecord<V>>>;

    /// The name under which this storage files the record of `key`, and under which
    /// [`Self::scan`] reports whatever it finds filed there.
    fn record_name(&self, key: &str) -> String;

    /// Store every pair of `records` at once: one flush, or one commit, for the whole batch
    /// instead of one per record (group commit, #916; durable-records, Law Group commit).
    ///
    /// **Law (batch).** A later pair of one key supersedes an earlier one. `Ok` means every
    /// record is stored and, in a durable store, survives a crash (the durability law). A crash,
    /// or an `Err`, leaves each record whole at its previous or its new value, with any subset
    /// of them new and no order promised across keys; a store that refuses (never evicts)
    /// refuses a batch that does not fit its budget whole, changing nothing. Required, as the
    /// other two methods are: a default of one `put` per record would keep the law but pay one
    /// flush per record, which is what the batch exists to avoid.
    async fn put_batch(&self, records: &[(String, V)]) -> Result<()>;

    /// Remove the record of every key of `keys` at once: one flush, or one commit, for the
    /// whole batch (the batch law of [`Self::put_batch`], for removals).
    ///
    /// **Law (batch removal).** `Ok` means no key holds a record and, in a durable store, none
    /// comes back after a crash; a crash, or an `Err`, leaves any subset of them removed. A key
    /// that holds no record is skipped. Required, for the reason `put_batch` is.
    async fn remove_batch(&self, keys: &[String]) -> Result<()>;
}

#[cfg(all(
    test,
    feature = "std",
    not(all(feature = "wasm", target_family = "wasm"))
))]
mod test_authority;
#[cfg(any(test, feature = "test-helpers"))]
mod test_shared;
