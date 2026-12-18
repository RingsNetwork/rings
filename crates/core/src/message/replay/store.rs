//! Per-stream records of the replay store: the pure codec between the in-memory replay tables
//! and the key-value records that persist them.
//!
//! Every stream of either table is one record under its own storage key:
//!
//! ```text
//! record_key(table, key) ≜ "rings-core:transaction-replay:stream:" ‖ table ‖ ":" ‖ hex(enc(key))
//! record(Sender, key)    ≜ enc(Sender { key, leased })
//! record(Receiver, key)  ≜ enc(Receiver { key, state, custody, charge })
//! ```
//!
//! A receiver record carries its stream's charge (load-bounds paper, Law 2): the principal that
//! introduced the stream and the instant it is spent, so a restart recovers the charges.
//!
//! **Law (locality).** A transition of one stream writes exactly that stream's record, so a
//! write is bounded by [`TRANSACTION_REPLAY_RECORD_MAX_BYTES`] whatever the number of streams
//! retained; the whole-snapshot rewrite it replaces grew with the table.
//!
//! **Law (faithful restore).** [`restore`] ∘ `write*` is the identity on the receiver tables
//! and on each sender stream's lease: every record carries its own [`StreamKey`] and is written
//! under `record_key` of that key, and a record restores its stream iff it decodes and holds a
//! valid window. A sender record holds only its lease, so its allocator restores as
//! `SenderLease::restored`, the whole lease counted as issued (the laws of `lease`).
//!
//! **Law (fail closed per stream).** Let `name` be the storage's
//! [`record_name`](crate::storage::KvStorageScan::record_name) and `U` the names of the records
//! that do not restore: those the storage reports undecodable for their name (a torn, corrupt or
//! unreadable file, or one holding another key's record, reported by name and never deleted),
//! those it reports missing (witnessed as written, and no longer held), and those that decode
//! but fail the conditions above. Then
//!
//! ```text
//! unavailable(table, key) ⟺ name(record_key(table, key)) ∈ U
//! ```
//!
//! and an unavailable stream refuses every transition until its record is cleared, so no replay
//! is admitted from a stream whose record is damaged, and no sequence of such a sender stream is
//! reused. The law is pointwise for the streams in the store: a record in `U` changes no other
//! restored stream's state or availability, so each keeps its replay guarantee; a new stream is
//! affected only through the bounded-slots law below. [`restore`] is therefore total: it never
//! fails as a whole.
//!
//! **Law (bounded slots).** A record in `U` may belong to either table (its name need not say),
//! so it counts against both tables' stream bounds: a table admits a new stream only while its
//! streams and `|U|` together stay below [`TRANSACTION_REPLAY_STREAM_CAPACITY`], so no new stream
//! takes the store past [`TRANSACTION_REPLAY_STORE_MAX_RECORDS`] records, however many are
//! unavailable. [`restore`] does not re-check the table bounds: admission maintains them, so only a
//! state outside the program could exceed one.
//!
//! The laws cover every record the storage witnesses, provided the storage drops none itself.
//! The native daemon opens the replay store as an authoritative file store (#909), which evicts
//! nothing, flushes each write before its rename and the directory after it (a write-through
//! rename on Windows), so a crash leaves a record whole at its previous or its new value, and
//! keeps a presence marker per record (#915), so a record removed, renamed or lost outside the
//! store is reported missing by its file name rather than read as a stream never seen; a record
//! file that cannot be read, or that is not the whole record of its own key, is reported by its
//! file name and never deleted. The browser store loses only whole databases and evicts
//! nothing (#923), so it needs no marker. A store lost whole is a stream never seen, for every
//! stream: the documented reset.
//!
//! The record is an opaque byte string to the storage, so browser storage never sees structured
//! keys or `u64` counters.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::Deserialize;
use serde::Serialize;

use super::custody::RelayCustody;
use super::custody::RELAY_CUSTODY_CAPACITY;
use super::lease::SenderLease;
use super::SequenceState;
use super::StreamKey;
use super::PERSISTED_REPLAY_STREAM_CAPACITY;
use super::TRANSACTION_REPLAY_STREAM_CAPACITY;
use super::TRANSACTION_REPLAY_WINDOW;
use crate::error::Error;
use crate::error::Result;
use crate::fair_admission::Principal;
use crate::fair_admission::ShareRefusal;
use crate::fair_admission::SlotAccounting;
use crate::storage::ScannedRecord;
use crate::storage::UndecodableRecord;

/// Common prefix of the storage key of every stream record.
const RECORD_KEY_PREFIX: &str = "rings-core:transaction-replay:stream";
/// Largest canonical encoding of a [`StreamKey`]: the network id as a `u32` varint (5), two
/// DIDs (43 each: a one-byte length and 42 hex characters) and the class tag (1).
const STREAM_KEY_MAX_BYTES: usize = 5 + 2 * 43 + 1;
/// Largest canonical encoding of a `u64` varint.
const U64_MAX_BYTES: usize = 10;
/// Largest canonical encoding of a [`SequenceState`]: `high`, then each window slot as a
/// presence tag and a 32-byte digest.
const SEQUENCE_STATE_MAX_BYTES: usize = U64_MAX_BYTES + TRANSACTION_REPLAY_WINDOW * (1 + 32);
/// Largest encoded sender stream: the variant tag, the key and the leased bound.
const SENDER_STREAM_MAX_BYTES: usize = 1 + STREAM_KEY_MAX_BYTES + U64_MAX_BYTES;
/// Largest canonical encoding of a `u128` varint.
const U128_MAX_BYTES: usize = 19;
/// Largest canonical encoding of one relay delivery in custody: its sequence, its digest and
/// its spent instant.
const RELAY_DELIVERY_MAX_BYTES: usize = U64_MAX_BYTES + 32 + U128_MAX_BYTES;
/// Largest canonical encoding of a `u16` varint.
const U16_MAX_BYTES: usize = 3;
/// Largest canonical encoding of a [`StreamCharge`]: the principal's tag and slot, then the
/// spent instant.
const STREAM_CHARGE_MAX_BYTES: usize = 1 + U16_MAX_BYTES + U128_MAX_BYTES;
/// Largest encoded custody of one receiver stream: a one-byte length (at most
/// `RELAY_CUSTODY_CAPACITY` `< 2^7` entries, asserted) and its deliveries.
const CUSTODY_MAX_BYTES: usize = 1 + RELAY_CUSTODY_CAPACITY * RELAY_DELIVERY_MAX_BYTES;
/// Largest encoded receiver stream whose custody is empty: the variant tag, the key, the window,
/// the empty custody's length and the charge.
const RECEIVER_STREAM_UNHELD_MAX_BYTES: usize =
    1 + STREAM_KEY_MAX_BYTES + SEQUENCE_STATE_MAX_BYTES + 1 + STREAM_CHARGE_MAX_BYTES;
/// Largest encoded receiver stream: the variant tag, the key, the window, a full custody and the
/// charge.
const RECEIVER_STREAM_MAX_BYTES: usize = 1
    + STREAM_KEY_MAX_BYTES
    + SEQUENCE_STATE_MAX_BYTES
    + CUSTODY_MAX_BYTES
    + STREAM_CHARGE_MAX_BYTES;
const _: () = assert!(RELAY_CUSTODY_CAPACITY < 1 << 7);
/// Width of the varint length prefix of a `len`-byte string: one byte below `2^7`, two below
/// `2^14` (records and storage keys stay below `2^14`, asserted).
const fn length_prefix_bytes(len: usize) -> usize {
    if len < 1 << 7 {
        1
    } else {
        2
    }
}
/// Largest storage key of a record of `table`: the prefix, the table label and the hex key.
const fn record_key_max_bytes(table: ReplayTable) -> usize {
    RECORD_KEY_PREFIX.len() + table.label().len() + 2 + 2 * STREAM_KEY_MAX_BYTES
}
/// Largest canonical `(storage key, record)` pair of `table`, as a key-value store encodes it.
const fn stored_pair_max_bytes(table: ReplayTable, stream_bytes: usize) -> usize {
    let key_bytes = record_key_max_bytes(table);
    length_prefix_bytes(key_bytes) + key_bytes + length_prefix_bytes(stream_bytes) + stream_bytes
}

/// Largest single record of the replay store, in bytes: a receiver stream's key, full window
/// and full custody. Every replay transition writes exactly one record, so this is also the
/// largest single write of the store, whatever the number of streams it retains.
pub const TRANSACTION_REPLAY_RECORD_MAX_BYTES: usize =
    length_prefix_bytes(RECEIVER_STREAM_MAX_BYTES) + RECEIVER_STREAM_MAX_BYTES;
/// Most records a persistent replay store may hold on open: preserves the pre-`v7` `2 * 16_384 =
/// 32_768` record ceiling so existing authoritative stores open cleanly before retired `E2e` rows
/// are pruned.
pub const TRANSACTION_REPLAY_STORE_MAX_RECORDS: usize = 2 * PERSISTED_REPLAY_STREAM_CAPACITY;
/// Upper bound of the canonical `(storage key, record)` encodings of a full persistent replay
/// store (`PERSISTED_REPLAY_STREAM_CAPACITY` pairs plus `RELAY_CUSTODY_CAPACITY` deliveries).
pub const TRANSACTION_REPLAY_STORE_MAX_BYTES: usize = PERSISTED_REPLAY_STREAM_CAPACITY
    * (stored_pair_max_bytes(ReplayTable::Sender, SENDER_STREAM_MAX_BYTES)
        + stored_pair_max_bytes(ReplayTable::Receiver, RECEIVER_STREAM_UNHELD_MAX_BYTES))
    + RELAY_CUSTODY_CAPACITY * RELAY_DELIVERY_MAX_BYTES;
const _: () = assert!(
    length_prefix_bytes(RECEIVER_STREAM_UNHELD_MAX_BYTES)
        == length_prefix_bytes(RECEIVER_STREAM_MAX_BYTES)
);
const _: () = assert!(TRANSACTION_REPLAY_RECORD_MAX_BYTES < 1 << 14);
const _: () = assert!(record_key_max_bytes(ReplayTable::Receiver) < 1 << 14);

/// One stored record of the replay store: the opaque canonical encoding of one stream.
///
/// Only the replay runtime constructs and reads records; the storage sees a byte string.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReplayRecord(pub(super) Vec<u8>);

/// The two tables of the replay store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ReplayTable {
    /// Sender allocators: the durable lease of sequences per stream.
    Sender,
    /// Receiver windows: the accepted-sequence window per stream.
    Receiver,
}

impl ReplayTable {
    /// The table's segment of a record's storage key.
    const fn label(self) -> &'static str {
        match self {
            Self::Sender => "sender",
            Self::Receiver => "receiver",
        }
    }
}

/// The charge of one receiver stream (load-bounds paper, Law 2): the principal that introduced
/// it, and the instant it is spent, after which forgetting it reopens no replay.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(super) struct StreamCharge {
    /// The edge that delivered the stream's first transaction, or this node.
    pub(super) introducer: Principal,
    /// `x_s + ι + σ`: the instant the stream is spent (`super::spent_at`).
    pub(super) spent_at_ms: u128,
}

impl StreamCharge {
    /// Test builds: a stream of this node that is never spent.
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) const fn local_for_test() -> Self {
        Self {
            introducer: Principal::Local,
            spent_at_ms: u128::MAX,
        }
    }
}

/// The in-memory replay tables: sender allocators and receiver windows, by stream.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct ReplayTables {
    /// The allocator per sender stream: its last issued sequence and its lease.
    pub(super) sender: BTreeMap<StreamKey, SenderLease>,
    /// Accepted-sequence window per receiver stream.
    pub(super) receiver: BTreeMap<StreamKey, SequenceState>,
    /// The relay deliveries in custody per receiver stream, only for streams that hold any
    /// (the custody law); persisted in the stream's receiver record.
    pub(super) custody: BTreeMap<StreamKey, RelayCustody>,
    /// The charge of every receiver stream; persisted in its record.
    charges: BTreeMap<StreamKey, StreamCharge>,
    /// The receiver streams by the instant they are spent: `(spent_at_ms, key)` for every
    /// charge, so the spent streams are a prefix.
    spent: BTreeSet<(u128, StreamKey)>,
}

impl ReplayTables {
    /// The charge of receiver stream `key`.
    pub(super) fn charge(&self, key: &StreamKey) -> Option<StreamCharge> {
        self.charges.get(key).copied()
    }

    /// Set receiver stream `key`'s charge to `next` (`None`: none), keeping the spent index and
    /// `accounting` in step, and return the previous one: the one transition of a charge, which
    /// an undo applies with the previous charge.
    ///
    /// Law: `accounting` holds one item `(introducer, spent_at_ms)` per charge of the table.
    pub(super) fn set_charge(
        &mut self,
        key: StreamKey,
        next: Option<StreamCharge>,
        accounting: &mut SlotAccounting,
    ) -> Option<StreamCharge> {
        let previous = match next {
            Some(charge) => self.charges.insert(key, charge),
            None => self.charges.remove(&key),
        };
        if let Some(previous) = previous {
            self.spent.remove(&(previous.spent_at_ms, key));
            accounting.discharge(previous.introducer, previous.spent_at_ms);
        }
        if let Some(charge) = next {
            self.spent.insert((charge.spent_at_ms, key));
            accounting.charge(charge.introducer, charge.spent_at_ms);
        }
        previous
    }

    /// The receiver streams spent at `now_ms` (pure): forgetting one reopens no replay
    /// (Lemma 2).
    pub(super) fn spent_streams(&self, now_ms: u128) -> Vec<StreamKey> {
        self.spent
            .iter()
            .take_while(|(spent_at_ms, _)| *spent_at_ms <= now_ms)
            .map(|(_, key)| *key)
            .collect()
    }

    /// The storage key and record of receiver stream `key` as the tables hold it.
    pub(super) fn receiver_record(&self, key: &StreamKey) -> Result<(String, ReplayRecord)> {
        let state = self
            .receiver
            .get(key)
            .ok_or(Error::TransactionReplayStateInvalid)?;
        let charge = self
            .charge(key)
            .ok_or(Error::TransactionReplayStateInvalid)?;
        let custody = self.custody.get(key).cloned().unwrap_or_default();
        receiver_record(key, state, &custody, &charge)
    }

    /// Charge every receiver stream to `accounting`, as a restore found them.
    pub(super) fn charge_all(&self, accounting: &mut SlotAccounting) {
        for charge in self.charges.values() {
            accounting.charge(charge.introducer, charge.spent_at_ms);
        }
    }
}

/// One stream as a record encodes it, borrowed for encoding.
#[derive(Serialize)]
enum StoredStreamRef<'a> {
    /// A sender stream and the last sequence its lease covers.
    Sender {
        /// Stream key identifying the sender sequence table entry.
        key: &'a StreamKey,
        /// Highest sequence number covered by the durable lease.
        leased: u64,
    },
    /// A receiver stream, its window, its relay custody and its charge.
    Receiver {
        /// Stream key identifying the receiver replay window.
        key: &'a StreamKey,
        /// Accepted sequence window state.
        state: &'a SequenceState,
        /// Relay custody metadata retained for this stream.
        custody: &'a RelayCustody,
        /// Principal charge accounting for this stream's slot.
        charge: &'a StreamCharge,
    },
}

/// One stream as a record decodes; the owned mirror of [`StoredStreamRef`].
#[derive(Deserialize)]
enum StoredStream {
    /// A sender stream and the last sequence its lease covers.
    Sender {
        /// Stream key identifying the sender sequence table entry.
        key: StreamKey,
        /// Highest sequence number covered by the durable lease.
        leased: u64,
    },
    /// A receiver stream and its window, boxed so the decoded sender variant stays small; a box
    /// encodes as its contents, so the record is that of [`StoredStreamRef::Receiver`].
    Receiver {
        /// Stream key identifying the receiver replay window.
        key: StreamKey,
        /// Boxed accepted sequence window state.
        state: Box<SequenceState>,
        /// Relay custody metadata retained for this stream.
        custody: RelayCustody,
        /// Principal charge accounting for this stream's slot.
        charge: StreamCharge,
    },
}

/// The storage key of `key`'s record in `table`.
pub(super) fn record_key(table: ReplayTable, key: &StreamKey) -> Result<String> {
    let encoded = rings_codec::serialize(key).map_err(Error::CodecSerialize)?;
    Ok(format!(
        "{RECORD_KEY_PREFIX}:{}:{}",
        table.label(),
        hex::encode(encoded)
    ))
}

/// Encode one stream as a record.
fn encode(stream: &StoredStreamRef<'_>) -> Result<ReplayRecord> {
    rings_codec::serialize(stream)
        .map(ReplayRecord)
        .map_err(Error::CodecSerialize)
}

/// The storage key and record of sender stream `key`, whose lease covers every sequence up to
/// `leased`.
pub(super) fn sender_record(key: &StreamKey, leased: u64) -> Result<(String, ReplayRecord)> {
    Ok((
        record_key(ReplayTable::Sender, key)?,
        encode(&StoredStreamRef::Sender { key, leased })?,
    ))
}

/// The storage key and record of receiver stream `key`, whose window is `state`, whose relay
/// deliveries in custody are `custody` and whose charge is `charge`.
pub(super) fn receiver_record(
    key: &StreamKey,
    state: &SequenceState,
    custody: &RelayCustody,
    charge: &StreamCharge,
) -> Result<(String, ReplayRecord)> {
    Ok((
        record_key(ReplayTable::Receiver, key)?,
        encode(&StoredStreamRef::Receiver {
            key,
            state,
            custody,
            charge,
        })?,
    ))
}

/// Why an entry of `U` fails its stream closed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum RestoreFailure {
    /// The storage reports the record undecodable for its name: a torn, corrupt or unreadable
    /// record, or one holding another key's record.
    Undecodable,
    /// The storage witnessed the record as written and no longer holds it: removed, renamed or
    /// lost outside the store (#915).
    Missing,
    /// The record stored under `key` decodes whole but is not a valid record of that key.
    Defective {
        /// Its storage key.
        key: String,
        /// What is wrong with it.
        defect: Defect,
    },
}

/// What is wrong with a record that decodes whole but does not restore its stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Defect {
    /// Its bytes decode as no stream.
    NotAStream,
    /// It holds a receiver window that violates its invariant.
    InvalidWindow,
    /// Its decoded `(table, StreamKey)` does not match the storage key it was filed under.
    KeyMismatch,
}

/// The replay store as one load restores it: the tables and the records that fail closed.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct ReplayStore {
    /// The restored tables.
    pub(super) tables: ReplayTables,
    /// The records that do not restore, by storage record name: the set `U` of the module
    /// documentation.
    pub(super) unrestorable: BTreeMap<String, RestoreFailure>,
}

impl ReplayStore {
    /// The record name of stream `key` of `table` if it is in `U`, so that the stream fails
    /// closed; `None` for an available stream (pure). `name` is the storage's record naming.
    /// The lookup is one record key and one map probe, and none when `U` is empty.
    pub(super) fn unavailable_record(
        &self,
        table: ReplayTable,
        key: &StreamKey,
        name: impl Fn(&str) -> String,
    ) -> Result<Option<String>> {
        if self.unrestorable.is_empty() {
            return Ok(None);
        }
        let record = name(&record_key(table, key)?);
        Ok(self.unrestorable.contains_key(&record).then_some(record))
    }

    /// Whether `table` may open one more stream: its streams and the unrestorable records,
    /// each of which may hold a slot of either table, stay below the table bound (the bounded
    /// slots law); `Err(TableFull)` otherwise.
    pub(super) fn admits_new_stream(
        &self,
        table: ReplayTable,
    ) -> std::result::Result<(), ShareRefusal> {
        let streams = match table {
            ReplayTable::Sender => self.tables.sender.len(),
            ReplayTable::Receiver => self.tables.receiver.len(),
        };
        let held = streams.saturating_add(self.unrestorable.len());
        match held < TRANSACTION_REPLAY_STREAM_CAPACITY {
            true => Ok(()),
            false => Err(ShareRefusal::TableFull {
                held,
                bound: TRANSACTION_REPLAY_STREAM_CAPACITY,
            }),
        }
    }
}

/// Historical pre-`v7` [`StreamKey`] carrying the retired `MessageCategory::E2e` (`tag == 2`)
/// variant, recognized on scan so obsolete `E2e` records retire cleanly without aliasing
/// `Application` (`tag == 3`) or consuming `Unrestorable` stream capacity (`R2-06`).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct LegacyE2eStreamKey {
    /// Overlay in which the transaction signature was valid.
    network_id: u32,
    /// Account DID recovered from the transaction's delegation.
    #[serde(with = "super::persisted_did")]
    origin_account: crate::dht::Did,
    /// Final logical destination of the transaction.
    #[serde(with = "super::persisted_did")]
    destination: crate::dht::Did,
    /// Raw persisted category tag (must equal [`super::persisted_category::LEGACY_E2E_TAG`]).
    class_tag: u32,
}

/// Owned mirror of [`StoredStream`] restricted to [`LegacyE2eStreamKey`].
#[derive(Deserialize)]
enum LegacyE2eStoredStream {
    /// Historical `E2e`-class sender record.
    Sender {
        /// Historical `E2e` stream key.
        key: LegacyE2eStreamKey,
        /// Leased sequence bound (deserialized to match legacy wire schema, unused after migration).
        #[serde(rename = "leased")]
        _leased: u64,
    },
    /// Historical `E2e`-class receiver record.
    Receiver {
        /// Historical `E2e` stream key.
        key: LegacyE2eStreamKey,
        /// Receiver window state (must still satisfy `is_valid()`).
        state: Box<SequenceState>,
        /// Historical relay custody (deserialized to match legacy wire schema, unused after migration).
        #[serde(rename = "custody")]
        _custody: RelayCustody,
        /// Historical stream charge (deserialized to match legacy wire schema, unused after migration).
        #[serde(rename = "charge")]
        _charge: StreamCharge,
    },
}

/// Storage key under which a historical [`LegacyE2eStreamKey`] was filed in `table`.
fn legacy_e2e_record_key(table: ReplayTable, key: &LegacyE2eStreamKey) -> Result<String> {
    let encoded = rings_codec::serialize(key).map_err(Error::CodecSerialize)?;
    Ok(format!(
        "{RECORD_KEY_PREFIX}:{}:{}",
        table.label(),
        hex::encode(encoded)
    ))
}

/// One restored stream: its table, its key and its state, or a verified retired legacy `E2e` record.
enum RestoredStream {
    /// A sender stream and the last sequence its lease covers.
    Sender(StreamKey, u64),
    /// A receiver stream, its window (still boxed as it decoded, so the sender variant stays
    /// small), its relay custody and its charge.
    Receiver(StreamKey, Box<SequenceState>, RelayCustody, StreamCharge),
    /// A valid pre-`v7` `MessageCategory::E2e` (`tag == 2`) stream retired across the `v7` cutover.
    RetiredLegacyE2e(ReplayTable, LegacyE2eStreamKey),
}

/// Restore one decoded record (pure): its stream, or what is wrong with it.
fn restore_record(bytes: &[u8]) -> std::result::Result<RestoredStream, Defect> {
    match rings_codec::deserialize::<StoredStream>(bytes) {
        Ok(StoredStream::Sender { key, leased }) => Ok(RestoredStream::Sender(key, leased)),
        Ok(StoredStream::Receiver {
            key,
            state,
            custody,
            charge,
        }) if state.is_valid() => Ok(RestoredStream::Receiver(key, state, custody, charge)),
        Ok(StoredStream::Receiver { .. }) => Err(Defect::InvalidWindow),
        Err(_) => match rings_codec::deserialize::<LegacyE2eStoredStream>(bytes) {
            Ok(LegacyE2eStoredStream::Sender { key, .. })
                if key.class_tag == super::persisted_category::LEGACY_E2E_TAG =>
            {
                Ok(RestoredStream::RetiredLegacyE2e(ReplayTable::Sender, key))
            }
            Ok(LegacyE2eStoredStream::Receiver { key, state, .. })
                if key.class_tag == super::persisted_category::LEGACY_E2E_TAG =>
            {
                if state.is_valid() {
                    Ok(RestoredStream::RetiredLegacyE2e(ReplayTable::Receiver, key))
                } else {
                    Err(Defect::InvalidWindow)
                }
            }
            Ok(_) | Err(_) => Err(Defect::NotAStream),
        },
    }
}

/// What one scanned record contributes to the restored store.
enum Contribution {
    /// A restored stream.
    Stream(RestoredStream),
    /// A verified retired pre-`v7` `MessageCategory::E2e` record whose backing storage `key` is
    /// removed on load so it occupies neither `tables`, `unrestorable`, nor persistent quota.
    RetiredLegacy(String),
    /// A record that does not restore, under its storage record name.
    Unrestorable {
        /// Its storage record name.
        name: String,
        /// Why it does not restore.
        failure: RestoreFailure,
    },
}

impl RestoredStream {
    /// Expected storage key of this decoded record.
    fn expected_record_key(&self) -> Result<String> {
        match self {
            Self::Sender(key, _) => record_key(ReplayTable::Sender, key),
            Self::Receiver(key, _, _, _) => record_key(ReplayTable::Receiver, key),
            Self::RetiredLegacyE2e(table, key) => legacy_e2e_record_key(*table, key),
        }
    }
}

/// Classify one scanned record (pure): a restored stream, a retired legacy `E2e` record, or an
/// unrestorable record under its name.
///
/// By the scan law a `Filed` record of key `k` is filed under `name(k)`; `name(k)` is computed
/// only for a record that does not restore.
fn classify(record: ScannedRecord<ReplayRecord>, name: &impl Fn(&str) -> String) -> Contribution {
    match record {
        ScannedRecord::Undecodable(UndecodableRecord { name }) => Contribution::Unrestorable {
            name,
            failure: RestoreFailure::Undecodable,
        },
        ScannedRecord::Missing(UndecodableRecord { name }) => Contribution::Unrestorable {
            name,
            failure: RestoreFailure::Missing,
        },
        ScannedRecord::Filed {
            key,
            value: ReplayRecord(bytes),
        } => match restore_record(&bytes) {
            Ok(stream) => {
                if matches!(stream.expected_record_key(), Ok(ref expected) if expected == &key) {
                    if matches!(stream, RestoredStream::RetiredLegacyE2e(_, _)) {
                        Contribution::RetiredLegacy(key)
                    } else {
                        Contribution::Stream(stream)
                    }
                } else {
                    Contribution::Unrestorable {
                        name: name(&key),
                        failure: RestoreFailure::Defective {
                            key,
                            defect: Defect::KeyMismatch,
                        },
                    }
                }
            }
            Err(defect) => Contribution::Unrestorable {
                name: name(&key),
                failure: RestoreFailure::Defective { key, defect },
            },
        },
    }
}

/// Restore the store from every record a scan returned, returning `(restored_store, retired_keys)`
/// (pure and total).
///
/// `name` is the storage's record naming. Each record either restores its stream, yields its
/// verified pre-`v7` `E2e` storage key for backing-store deletion, or joins the unrestorable
/// records under its name (the fail-closed-per-stream law).
pub(super) fn restore_with_retired(
    records: Vec<ScannedRecord<ReplayRecord>>,
    name: impl Fn(&str) -> String,
) -> (ReplayStore, Vec<String>) {
    records
        .into_iter()
        .map(|record| classify(record, &name))
        .fold(
            (ReplayStore::default(), Vec::new()),
            |(mut restored, mut retired_keys), contribution| {
                match contribution {
                    Contribution::Stream(RestoredStream::Sender(key, leased)) => {
                        restored
                            .tables
                            .sender
                            .insert(key, SenderLease::restored(leased));
                    }
                    Contribution::Stream(RestoredStream::Receiver(key, state, custody, charge)) => {
                        restored.tables.receiver.insert(key, *state);
                        if !custody.is_empty() {
                            restored.tables.custody.insert(key, custody);
                        }
                        restored.tables.charges.insert(key, charge);
                        restored.tables.spent.insert((charge.spent_at_ms, key));
                    }
                    Contribution::Stream(RestoredStream::RetiredLegacyE2e(_, _)) => {}
                    Contribution::RetiredLegacy(key) => {
                        retired_keys.push(key);
                    }
                    Contribution::Unrestorable { name, failure } => {
                        restored.unrestorable.insert(name, failure);
                    }
                }
                (restored, retired_keys)
            },
        )
}

/// Pure wrapper over [`restore_with_retired`] returning only the in-memory [`ReplayStore`].
#[cfg(test)]
pub(super) fn restore(
    records: Vec<ScannedRecord<ReplayRecord>>,
    name: impl Fn(&str) -> String,
) -> ReplayStore {
    restore_with_retired(records, name).0
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
