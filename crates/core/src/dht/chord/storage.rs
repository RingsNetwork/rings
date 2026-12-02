use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::Ordering;

use async_trait::async_trait;

use super::carrier_store::CarrierStore;
use super::PeerRing;
use super::PeerRingAction;
use super::RemoteAction;
use crate::consts::HLC_EXTERNAL_COUNTER_CAP;
use crate::consts::MAX_ADMITTED_HLC_COUNTER;
use crate::consts::TS_OFFSET_TOLERANCE_MS;
use crate::dht::entry::inbox::inbox_destination;
use crate::dht::entry::inbox::inbox_key;
use crate::dht::entry::AdmittedEntry;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryKind;
use crate::dht::entry::EntryLookupEvidence;
use crate::dht::entry::EntryLookupKey;
use crate::dht::entry::EntryOperation;
use crate::dht::entry::EntryVersion;
use crate::dht::entry::PlacedEntryOperation;
use crate::dht::entry::PlacementMiss;
use crate::dht::entry::SyncedEntryAck;
use crate::dht::relay_holder::RelayHolder;
use crate::dht::topology;
use crate::dht::types::ChordStorageCache;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::fair_admission::Principal;
use crate::utils::SlowLockGuard;

/// A lookup placement settled here.
#[derive(Debug)]
pub(crate) enum LookupSettlement {
    /// A live value is stored here.
    Found(Box<Entry>),
    /// This node owns the placement and stores nothing for it.
    Missed(PlacementMiss),
}

/// The step one placement of a lookup takes (see [`PeerRing::lookup_placement`]).
#[derive(Debug)]
pub(crate) enum PlacementLookup {
    /// The placement settles here.
    Settled(LookupSettlement),
    /// Ask `next` for `query`.
    Remote {
        /// The node the query goes to.
        next: Did,
        /// The placement the query interrogates.
        query: EntryLookupKey,
    },
}

/// Where one placement of an operation is applied (see [`PeerRing::operate_route`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OperateRoute {
    /// This node accepts the placement.
    Owned,
    /// The operation is routed through `next`.
    Remote(Did),
}

/// The identity of a stored carrier: its kind and its placement.
///
/// Storage is partitioned by kind, so the two carriers one position can name (a data topic,
/// which any node may place at any position through an overwrite, and the relay inbox of the
/// peer just before that position) never contend for one slot: a topic parked at `d + 1` cannot
/// shadow the inbox kept for `d`. The data namespace keeps the historical rendering of a bare
/// placement, so values written by earlier builds stay addressable.
///
/// Law: `StorageKey::from_str(&key.to_string()) == Ok(key)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct StorageKey {
    /// Entry kind selecting the storage namespace.
    kind: EntryKind,
    /// Ring placement DID for this carrier.
    placement: Did,
}

impl StorageKey {
    /// The rendering prefix of the relay-inbox namespace; the data namespace has none.
    const RELAY_INBOX_PREFIX: &'static str = "relay:";

    /// The slot of a carrier of `kind` placed at `placement`.
    pub(crate) const fn new(kind: EntryKind, placement: Did) -> Self {
        Self { kind, placement }
    }

    /// The slot of the relay inbox kept for `destination`.
    pub(crate) fn inbox_of(destination: Did) -> Self {
        Self::new(EntryKind::RelayMessage, inbox_key(destination))
    }

    /// The placement of the carrier.
    pub(crate) const fn placement(self) -> Did {
        self.placement
    }

    /// The kind of the carrier, which names the store it lives in.
    pub(crate) const fn kind(self) -> EntryKind {
        self.kind
    }
}

impl fmt::Display for StorageKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            EntryKind::Data => write!(f, "{}", self.placement),
            EntryKind::RelayMessage => write!(f, "{}{}", Self::RELAY_INBOX_PREFIX, self.placement),
        }
    }
}

impl FromStr for StorageKey {
    type Err = Error;

    fn from_str(key: &str) -> Result<Self> {
        let (kind, placement) = match key.strip_prefix(Self::RELAY_INBOX_PREFIX) {
            Some(placement) => (EntryKind::RelayMessage, placement),
            None => (EntryKind::Data, key),
        };
        Ok(Self::new(kind, Did::from_str(placement)?))
    }
}

/// What a read does with a projection that retired something.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Projection {
    /// Write it back, so retired payload bytes stop occupying the store: the store is the
    /// replicated storage, whose reads run under the storage transition, and the reader writes
    /// nothing of its own.
    WrittenBack,
    /// Return it only, writing nothing, not even the retirement of a value no longer live: the
    /// reader writes the slot itself under the transition (a join or an operation), whose write
    /// subsumes the write-back and the retirement, or the store is the fetch cache, whose reads
    /// take no transition (only its read-join puts and its writer's observations take the cache
    /// transition), so a read's write or removal could undo a concurrent put. A dead cached value
    /// stays until a put replaces it or the cache's count bound evicts it, and is reported absent
    /// meanwhile.
    ReturnedOnly,
}

impl Projection {
    /// Whether the read writes its projection back to the store.
    fn writes_back(self) -> bool {
        self == Self::WrittenBack
    }
}

/// Read `key` from `store`, retiring a value that is no longer live.
///
/// Pre: the caller holds the ring's storage transition when `projection` is
/// [`Projection::WrittenBack`], since a retirement is a write.
/// Post: `Ok(Some(entry))` implies `entry.is_live_at(now_ms)` and `entry` is projected by
/// [`Entry::retired_at`]`(now_ms)`. A stored value whose retention bound has elapsed (or that
/// predates retention bounds) and holds no unstable remove or register is reported absent on
/// every read path (storage, sync hand-off, lookups, the fetch cache), and removed by a
/// [`Projection::WrittenBack`] read, so expiry, like the element horizon, is enforced lazily
/// instead of by a sweeper.
async fn live_entry(
    store: &CarrierStore<'_>,
    key: &str,
    now_ms: u128,
    projection: Projection,
) -> Result<Option<Entry>> {
    match store.get(key).await? {
        Some(entry) => retire_unless_live(store, key, entry, now_ms, projection).await,
        None => Ok(None),
    }
}

/// The counts a projection can change: elements, element dots, co-dots, removes, and whether a
/// register is held. On a stored value, which is normalized, [`Entry::retired_at`] only drops,
/// so a projection with the same shape is the same value.
fn projection_shape(entry: &Entry) -> (usize, usize, usize, usize, usize, usize, bool) {
    (
        entry.data.len(),
        entry.crdt.dots.len(),
        entry.crdt.co_dots.len(),
        entry.crdt.co_registers.len(),
        entry.crdt.proofs.len(),
        entry.crdt.tombstones.len(),
        entry.crdt.register.is_some(),
    )
}

/// Keep `entry`, read from `store` at `key` and projected to its element horizon, iff it is live
/// at `now_ms`; otherwise report it absent, and remove it under [`Projection::WrittenBack`].
///
/// A live projection that retired something is written back under
/// [`Projection::WrittenBack`], so a carrier held live past its bound by a remove or register
/// holds only its remove side on disk, and no retired payload occupies the byte budget or the
/// row cap. Without a write-back (the fetch cache), the stored value is at most less retired
/// than the one returned: `retire_t ∘ retire_s = retire_max(s, t)`, so every later read
/// returns a value at least as retired.
async fn retire_unless_live(
    store: &CarrierStore<'_>,
    key: &str,
    entry: Entry,
    now_ms: u128,
    projection: Projection,
) -> Result<Option<Entry>> {
    let stored_shape = projection_shape(&entry);
    let Some(entry) = entry.live_at(now_ms) else {
        if projection.writes_back() {
            store.remove(key).await?;
        }
        return Ok(None);
    };
    if projection.writes_back() && projection_shape(&entry) != stored_shape {
        // A retirement raises no remove, so it is charged to nobody and never refused for room.
        store.put(key, &entry, Principal::Local, now_ms).await?;
    }
    Ok(Some(entry))
}

/// Join the `admitted` value into the live value stored at `key`, project the join to its
/// element horizon at `now_ms`, and store it.
///
/// Pre: the caller holds the transition of `store`.
/// Post: the stored value is `(live ⊔ admitted).retired_at(now_ms)` when a live value exists,
/// otherwise `admitted.retired_at(now_ms)`, normalized for storage either way (the join
/// normalizes the union, the admission normalized `admitted`); it is returned. A result past
/// its tombstone bound is refused with `EntryTombstonesExceedMax`, and one whose raised removes
/// the removal store's accounting refuses for `introducer` with `RemovalCapacityExhausted`;
/// either way the slot is unchanged (#920, #921, #907).
async fn join_live_entry(
    store: &CarrierStore<'_>,
    key: &str,
    admitted: AdmittedEntry,
    introducer: Principal,
    now_ms: u128,
) -> Result<Entry> {
    let admitted = admitted.into_entry();
    let live = live_entry(store, key, now_ms, Projection::ReturnedOnly).await?;
    store
        .enforces_data_provenance(admitted.kind)
        .then(|| admitted.validate_data_sync_on_local(live.as_ref()))
        .transpose()?;
    let joined = match live {
        Some(live) => live.join(admitted)?,
        None => admitted,
    }
    .retired_at(now_ms);
    if store.enforces_data_provenance(joined.kind) && joined.has_unproven_data_removals() {
        return Err(Error::DataEntryWriteUnauthorized);
    }
    joined.check_tombstone_bound()?;
    store.put(key, &joined, introducer, now_ms).await?;
    Ok(joined)
}

/// Apply `op` to the live value stored at `key`, or to the operation's empty carrier `⊥` when
/// none is live, and store the result iff it is live at `now_ms`: the operation transition an
/// owner applies to replicated storage and a writer to its own fetch cache.
///
/// Pre: the caller holds the transition of `store`, and `op` passed the admission law.
/// Post: the slot holds `(live or ⊥).operate(op)` when that is live at `now_ms`, and is clear
/// otherwise, since a stored value is always live when written; a result past its tombstone
/// bound, or raising removes the removal store's accounting refuses for `introducer`, is
/// refused and the slot is unchanged (#920, #921, #907).
async fn operate_live_entry(
    store: &CarrierStore<'_>,
    key: &str,
    op: EntryOperation,
    actor: Did,
    introducer: Principal,
    now_ms: u128,
) -> Result<Option<Entry>> {
    let live = live_entry(store, key, now_ms, Projection::ReturnedOnly).await?;
    store
        .enforces_data_provenance(op.kind())
        .then(|| op.validate_data_write_on_local(live.as_ref(), actor))
        .transpose()?;
    let local = match live {
        Some(local) => local,
        None => op.gen_default_entry()?,
    };
    match local.operate(now_ms, op, actor)?.live_at(now_ms) {
        Some(value) => {
            if store.enforces_data_provenance(value.kind) && value.has_unproven_data_removals() {
                return Err(Error::DataEntryWriteUnauthorized);
            }
            value.check_tombstone_bound()?;
            store.put(key, &value, introducer, now_ms).await?;
            Ok(Some(value))
        }
        None => {
            store.remove(key).await?;
            Ok(None)
        }
    }
}

/// Transition law: every read-modify-write of a slot (an operation, a join, an acknowledged
/// removal, and the retirement a read performs) runs under its store's transition, one at a
/// time: the storage transition for replicated storage, the cache transition for the fetch
/// cache. The two stores share no slot and no invariant, so each has its own lock, and no path
/// holds both. The inbound actor and the stabilizer write the same slots concurrently (a hold
/// arriving while the recipient drains its inbox, a hand-off joining while a repair pass reads,
/// two fetch replies, or a reply and the writer's own write, meeting in one cache slot), and a
/// store itself only orders single puts, so without this serialization one of two interleaved
/// read-modify-writes would overwrite the other and a held message, an observed reply or an
/// observed write could be lost. The transition is held across the store's own awaits and
/// nothing else, so it never nests and never waits on the network.
impl PeerRing {
    /// Read the live replicated entry of `kind` stored at `placement` on this node, projected at
    /// `now_ms` as every storage read is: test support for the controlled-network tests of
    /// downstream crates, which observe one replica; production reads a key through a lookup.
    /// The stores are crate-private, so no reader bypasses the projection.
    ///
    /// Post: read only. Unlike a read under the storage transition, it neither writes the
    /// projection back nor retires a value that is no longer live; it reports that as absent.
    #[cfg(feature = "dummy")]
    pub async fn stored_entry_at(
        &self,
        kind: EntryKind,
        placement: Did,
        now_ms: u128,
    ) -> Result<Option<Entry>> {
        let key = StorageKey::new(kind, placement).to_string();
        let Some(store) = self.carrier_storage(kind) else {
            return Ok(None);
        };
        live_entry(&store, &key, now_ms, Projection::ReturnedOnly).await
    }

    /// Read the live replicated entry stored at `key`.
    pub(crate) async fn live_storage_entry(
        &self,
        key: StorageKey,
        now_ms: u128,
    ) -> Result<Option<Entry>> {
        let Some(store) = self.carrier_storage(key.kind()) else {
            return Ok(None);
        };
        let _transition = SlowLockGuard::acquire(
            "PeerRing::storage_transition",
            self.storage_transition.lock(),
        )
        .await;
        let live = live_entry(&store, &key.to_string(), now_ms, Projection::WrittenBack).await?;
        if live.is_none() {
            self.advance_storage_custody_incarnation(key)?;
        }
        Ok(live)
    }

    /// Every live entry of both namespaces with its key, retiring the rest. Each store yields
    /// only the carriers of its own kind: a relay carrier an earlier version kept in the data
    /// store is never read again, and leaves that store with its budget (#1021).
    ///
    /// Post: every returned entry satisfies `is_live_at(now_ms)`; every stored entry that does
    /// not has been removed.
    pub(crate) async fn live_storage_entries(
        &self,
        now_ms: u128,
    ) -> Result<Vec<(StorageKey, Entry)>> {
        let _transition = SlowLockGuard::acquire(
            "PeerRing::storage_transition",
            self.storage_transition.lock(),
        )
        .await;
        let mut live = Vec::new();
        for kind in [EntryKind::Data, EntryKind::RelayMessage] {
            let Some(store) = self.carrier_storage(kind) else {
                continue;
            };
            for (key, entry) in store.get_all().await? {
                let slot = StorageKey::from_str(&key)?;
                if slot.kind() != kind {
                    continue;
                }
                if let Some(entry) =
                    retire_unless_live(&store, &key, entry, now_ms, Projection::WrittenBack).await?
                {
                    live.push((slot, entry));
                }
            }
        }
        let live_keys = live.iter().map(|(slot, _)| *slot).collect::<BTreeSet<_>>();
        self.storage_custody_incarnations
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .retain(|slot, _| live_keys.contains(slot));
        Ok(live)
    }

    /// Every live entry of the single `kind` namespace with its key, retiring expired entries in
    /// that store alone without scanning the disjoint store (#1381).
    pub(crate) async fn live_storage_entries_of_kind(
        &self,
        kind: EntryKind,
        now_ms: u128,
    ) -> Result<Vec<(StorageKey, Entry)>> {
        let Some(store) = self.carrier_storage(kind) else {
            return Ok(Vec::new());
        };
        let _transition = SlowLockGuard::acquire(
            "PeerRing::storage_transition",
            self.storage_transition.lock(),
        )
        .await;
        let mut live = Vec::new();
        for (key, entry) in store.get_all().await? {
            let slot = StorageKey::from_str(&key)?;
            if slot.kind() != kind {
                continue;
            }
            if let Some(entry) =
                retire_unless_live(&store, &key, entry, now_ms, Projection::WrittenBack).await?
            {
                live.push((slot, entry));
            }
        }
        let live_keys = live.iter().map(|(slot, _)| *slot).collect::<BTreeSet<_>>();
        self.storage_custody_incarnations
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .retain(|slot, _| slot.kind() != kind || live_keys.contains(slot));
        Ok(live)
    }

    /// Current local custody incarnation for `key` (`0` when no active hand-off incarnation is
    /// registered for `key`).
    pub(crate) fn storage_custody_incarnation(&self, key: StorageKey) -> Result<u64> {
        let incarnations = self
            .storage_custody_incarnations
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        Ok(incarnations.get(&key).copied().unwrap_or(0))
    }

    /// Record that an outgoing hand-off has observed the current custody incarnation of `key`,
    /// returning that incarnation so the resulting acknowledgement can be bound to it (#1207).
    pub(crate) fn observe_storage_handoff_incarnation(&self, key: StorageKey) -> Result<u64> {
        let mut incarnations = self
            .storage_custody_incarnations
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        let incarnation = *incarnations.entry(key).or_insert_with(|| {
            self.next_storage_custody_incarnation
                .fetch_add(1, Ordering::Relaxed)
        });
        Ok(incarnation)
    }

    /// Clear any active hand-off custody incarnation of `key` after its local custody epoch ends,
    /// invalidating any still-in-flight hand-off acknowledgements from the retired epoch (#1207).
    pub(crate) fn advance_storage_custody_incarnation(&self, key: StorageKey) -> Result<()> {
        let mut incarnations = self
            .storage_custody_incarnations
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        incarnations.remove(&key);
        Ok(())
    }

    /// Record a local write or inbound join at `key`. Clearing any active hand-off incarnation
    /// invalidates that hand-off's cleanup authority so a delayed acknowledgement cannot delete
    /// the newly written or re-acquired custody state, while keeping untracked keys out of the map
    /// (#1207).
    pub(crate) fn note_storage_custody_write(&self, key: StorageKey) -> Result<()> {
        self.advance_storage_custody_incarnation(key)
    }

    /// Remove the value stored at `key` iff `ack` proves the receiver holds exactly that
    /// value and is bound to the current local custody incarnation: the ack-gated local cleanup
    /// of an ownership hand-off (#1207).
    ///
    /// Post: a value written or re-acquired after the hand-off copy was taken either differs from
    /// the acked one or sits at a newer custody incarnation and stays; the comparison and the
    /// removal are one storage transition, so a write landing between them cannot be removed by
    /// an ack for an older value or an earlier custody incarnation.
    pub(crate) async fn remove_storage_entry_confirmed_by(
        &self,
        key: StorageKey,
        now_ms: u128,
        ack: &SyncedEntryAck,
    ) -> Result<()> {
        let Some(store) = self.carrier_storage(key.kind()) else {
            return Ok(());
        };
        let _transition = SlowLockGuard::acquire(
            "PeerRing::storage_transition",
            self.storage_transition.lock(),
        )
        .await;
        let Some(local) =
            live_entry(&store, &key.to_string(), now_ms, Projection::WrittenBack).await?
        else {
            self.advance_storage_custody_incarnation(key)?;
            return Ok(());
        };
        if self.storage_custody_incarnation(key)? == ack.custody_incarnation()
            && ack.confirms_local_value(&local, now_ms)
        {
            store.remove(&key.to_string()).await?;
            self.advance_storage_custody_incarnation(key)?;
        }
        Ok(())
    }

    /// Join a peer-supplied replicated value into local storage at time `now_ms`.
    ///
    /// Pre: `incoming` is the value a peer supplied, not a local join result; it is judged by
    /// the admission law of [`Entry::validate_admissible_at`] here, so every replication path
    /// shares one rule.
    /// Post: the stored value is the least upper bound of the previous live local
    /// value and `incoming` when a previous value exists; otherwise it is
    /// `incoming` normalized for storage. Either is projected to its element horizon at
    /// `now_ms`, which commutes with the join. A result past its tombstone bound is refused with
    /// `EntryTombstonesExceedMax`, and one whose raised removes the removal store's accounting
    /// refuses for `introducer`, the principal that delivered it, with
    /// `RemovalCapacityExhausted`; either way the slot is unchanged (#920, #921, #907), so an
    /// unacknowledged hand-off stays with its sender.
    pub(crate) async fn join_storage_entry(
        &self,
        now_ms: u128,
        key: Did,
        incoming: Entry,
        introducer: Principal,
    ) -> Result<Entry> {
        incoming.check_admissible_at(now_ms, self.network_id())?;
        let store = self.carrier_store_for_write(incoming.kind)?;
        let slot = StorageKey::new(incoming.kind, key);
        let key = slot.to_string();
        let _transition = SlowLockGuard::acquire(
            "PeerRing::storage_transition",
            self.storage_transition.lock(),
        )
        .await;
        // The join normalizes the union once, so the incoming value is normalized on its own
        // only when there is nothing to join it with (`join_live_entry` takes an admitted value,
        // normalized first, so it would hash every element twice).
        let local = live_entry(&store, &key, now_ms, Projection::ReturnedOnly).await?;
        store
            .enforces_data_provenance(incoming.kind)
            .then(|| incoming.validate_data_sync_on_local(local.as_ref()))
            .transpose()?;
        let stored = match local {
            Some(local) => local.join(incoming)?,
            None => incoming.try_into_storage_entry()?,
        }
        .retired_at(now_ms);
        if store.enforces_data_provenance(stored.kind) && stored.has_unproven_data_removals() {
            return Err(Error::DataEntryWriteUnauthorized);
        }
        stored.check_tombstone_bound()?;
        store.put(&key, &stored, introducer, now_ms).await?;
        self.observe_admitted_entry_hlc(&stored);
        self.note_storage_custody_write(slot)?;
        Ok(stored)
    }

    /// [`Self::join_storage_entry`] for a value already admitted, so its admission (signatures
    /// included) runs once, where the value entered: a peer's storage sync batch, or this node's
    /// own storage.
    ///
    /// Post: the stored value is the least upper bound of the previous live local value and
    /// `admitted` when a previous value exists; otherwise it is `admitted`, normalized by its
    /// admission. Either is projected to its element horizon at `now_ms`, which commutes with
    /// the join; the raised removes are charged to `introducer` as in
    /// [`Self::join_storage_entry`].
    pub(crate) async fn join_admitted_storage_entry(
        &self,
        now_ms: u128,
        key: Did,
        admitted: AdmittedEntry,
        introducer: Principal,
    ) -> Result<Entry> {
        let store = self.carrier_store_for_write(admitted.kind())?;
        let slot = StorageKey::new(admitted.kind(), key);
        let key = slot.to_string();
        let _transition = SlowLockGuard::acquire(
            "PeerRing::storage_transition",
            self.storage_transition.lock(),
        )
        .await;
        let stored = join_live_entry(&store, &key, admitted, introducer, now_ms).await?;
        self.observe_admitted_entry_hlc(&stored);
        self.note_storage_custody_write(slot)?;
        Ok(stored)
    }

    /// Validate an inbound [`EntryOperation`] before stamping, disk reads, or HLC observation,
    /// then stamp any unstamped relay witness and apply it at `placement`.
    pub(crate) async fn stamp_and_operate_storage_entry(
        &self,
        now_ms: u128,
        placement: Did,
        op: EntryOperation,
        writer: Did,
        introducer: Principal,
    ) -> Result<()> {
        let pre_stamp_crdt = (op.kind() == EntryKind::Data).then(|| op.entry().crdt.clone());
        match op.entry().kind {
            EntryKind::Data => {
                op.validate_data_write(now_ms, self.network_id(), writer, introducer)?;
            }
            EntryKind::RelayMessage => {
                op.entry().validate_pre_stamp_bounds_at(now_ms)?;
                let admitted = match op {
                    EntryOperation::Extend(_) => {
                        self.admits_relay_hold(inbox_destination(placement), writer)?
                    }
                    _ => false,
                };
                op.validate_inbox_write(writer, admitted, now_ms, self.network_id())?;
            }
        }
        let stamped = self
            .stamp_operation_by(op, now_ms, writer, Some(placement))
            .await?;
        match stamped.kind() {
            EntryKind::Data => {
                if pre_stamp_crdt.as_ref() != Some(&stamped.entry().crdt) {
                    stamped.validate_data_write(now_ms, self.network_id(), writer, introducer)?;
                } else {
                    stamped.entry().validate_bounds_at(now_ms)?;
                }
            }
            EntryKind::RelayMessage => {
                stamped.entry().validate_bounds_at(now_ms)?;
            }
        }
        self.apply_validated_storage_operation(now_ms, placement, stamped, writer, introducer)
            .await
    }

    /// Apply a stamped operation issued by `writer`, delivered by `introducer`, to the value
    /// stored at `placement` at time `now_ms`; the removes it raises are charged to
    /// `introducer`.
    ///
    /// Pre: `op` is stamped, and `writer` is its signer as the shell verified it (this node for
    /// a local operation). Admission is checked on the delta `op` carries, never on the join
    /// result, so a locally derived version (an overwrite floor bumped by one step) is never
    /// mistaken for a peer clock running ahead; a relay inbox also passes the authority law
    /// under this node's own routing view.
    /// Post: the slot holds `local.operate(op)` normalized for storage and projected to its
    /// element horizon at `now_ms`, where `local` is the live stored value or the operation's
    /// default carrier, when that result is live; a result
    /// with no retention (a removal against nothing held) leaves the slot empty, so a stored
    /// value is always live when written.
    pub(crate) async fn operate_storage_entry(
        &self,
        now_ms: u128,
        placement: Did,
        op: EntryOperation,
        writer: Did,
        introducer: Principal,
    ) -> Result<()> {
        match op.entry().kind {
            EntryKind::Data => {
                op.validate_data_write(now_ms, self.network_id(), writer, introducer)?
            }
            EntryKind::RelayMessage => {
                op.entry().validate_bounds_at(now_ms)?;
                // Only a hold needs to know who is responsible for the recipient.
                let admitted = match op {
                    EntryOperation::Extend(_) => {
                        self.admits_relay_hold(inbox_destination(placement), writer)?
                    }
                    _ => false,
                };
                op.validate_inbox_write(writer, admitted, now_ms, self.network_id())?;
            }
        }
        self.apply_validated_storage_operation(now_ms, placement, op, writer, introducer)
            .await
    }

    /// Persist `op` at `placement` once kind-specific write authorization and bounds have passed.
    async fn apply_validated_storage_operation(
        &self,
        now_ms: u128,
        placement: Did,
        op: EntryOperation,
        writer: Did,
        introducer: Principal,
    ) -> Result<()> {
        let store = self.carrier_store_for_write(op.kind())?;
        let slot = StorageKey::new(op.kind(), placement);
        let key = slot.to_string();
        let _transition = SlowLockGuard::acquire(
            "PeerRing::storage_transition",
            self.storage_transition.lock(),
        )
        .await;
        match operate_live_entry(&store, &key, op, writer, introducer, now_ms).await? {
            Some(stored) => {
                self.observe_admitted_entry_hlc(&stored);
                self.note_storage_custody_write(slot)?;
            }
            None => {
                self.advance_storage_custody_incarnation(slot)?;
            }
        }
        Ok(())
    }

    /// The step one placement of a lookup takes under the topology and local storage at
    /// `now_ms`: the per-placement `Compute` shared by a whole lookup and by the rerouting of one
    /// placement.
    ///
    /// ```text
    /// find_storage_owner(placement)
    ///   ├─ Some(owner) ─▶ [live value stored here?] ── yes ─▶ Found(value)
    ///   │                        │ no
    ///   │                        ├─ ¬virtual nodes ──────────────────▶ Missed(placement, self)
    ///   │                        ├─ owner ≠ self ────────────────────▶ Remote(owner)
    ///   │                        └─ owner = self ─▶ [fallback ∧ ∃ head]
    ///   │                                              ├─ yes ─▶ Remote(head)
    ///   │                                              └─ no  ─▶ Missed(placement, self)
    ///   └─ RemoteAction(next, FindSuccessor(id)) ──────────────────▶ Remote(next) for id
    /// ```
    pub(crate) async fn lookup_placement(
        &self,
        query: EntryLookupKey,
        fallback_on_local_virtual_miss: bool,
        now_ms: u128,
    ) -> Result<PlacementLookup> {
        match self.find_storage_owner(query.placement)? {
            PeerRingAction::Some(owner) => {
                // A lookup reads the data namespace: a relay inbox is never fetched, its
                // recipient drains it from local storage, so a lookup at its position sees it as
                // absent.
                let key = StorageKey::new(EntryKind::Data, query.placement);
                // A carrier past its retention bound serves no element: it answers as a miss,
                // so the lookup asks the next placement and read-repair joins the missed one,
                // instead of an empty value shadowing a replica with data.
                let served = self
                    .live_storage_entry(key, now_ms)
                    .await?
                    .filter(|value| value.bound_live_at(now_ms));
                if let Some(value) = served {
                    return Ok(PlacementLookup::Settled(LookupSettlement::Found(Box::new(
                        value,
                    ))));
                }
                tracing::debug!("Cannot find entry in local storage, try to query from successor");
                if !self.storage_virtual_nodes_enabled()? {
                    return Ok(PlacementLookup::Settled(LookupSettlement::Missed(
                        PlacementMiss::new(query.placement, self.did),
                    )));
                }
                if owner != self.did {
                    return Ok(PlacementLookup::Remote { next: owner, query });
                }
                let head = if fallback_on_local_virtual_miss {
                    self.with_topology_state(topology::successor_head)?
                } else {
                    None
                };
                Ok(match head {
                    Some(next) => PlacementLookup::Remote { next, query },
                    None => PlacementLookup::Settled(LookupSettlement::Missed(PlacementMiss::new(
                        query.placement,
                        owner,
                    ))),
                })
            }
            PeerRingAction::RemoteAction(next, RemoteAction::FindSuccessor(id)) => {
                Ok(PlacementLookup::Remote {
                    next,
                    query: EntryLookupKey::new(query.resource, id),
                })
            }
            action => Err(Error::unexpected_peer_ring_action(action)),
        }
    }

    /// Whether an inbound single-placement `SearchEntry` for `placement` settles locally at
    /// `now_ms` (`!matches!(lookup_placement(..., false, now_ms), PlacementLookup::Remote { .. })`),
    /// decided without pre-admission storage write-backs or duplicate storage reads when topology
    /// alone determines ownership.
    pub(crate) async fn search_entry_terminates_locally(
        &self,
        placement: Did,
        now_ms: u128,
    ) -> Result<bool> {
        match self.find_storage_owner(placement)? {
            PeerRingAction::Some(owner) => {
                if owner == self.did || !self.storage_virtual_nodes_enabled()? {
                    return Ok(true);
                }
                let Some(store) = self.carrier_storage(EntryKind::Data) else {
                    return Ok(false);
                };
                let key = StorageKey::new(EntryKind::Data, placement).to_string();
                Ok(live_entry(&store, &key, now_ms, Projection::ReturnedOnly)
                    .await?
                    .is_some_and(|value| value.bound_live_at(now_ms)))
            }
            PeerRingAction::RemoteAction(_, RemoteAction::FindSuccessor(_)) => Ok(false),
            action => Err(Error::unexpected_peer_ring_action(action)),
        }
    }

    /// Look up every placement of `entry_key`.
    ///
    /// When `query_all_placements` is `false` (used by remote single-placement `SearchEntry`
    /// handling via [`Self::entry_lookup`]), the first locally stored value short-circuits the
    /// lookup with the misses observed before it. When `query_all_placements` is `true` (used by
    /// [`Self::entry_lookup_for_fetch`]), all `redundancy` placements are interrogated so locally
    /// held CRDT replicas are joined and remote placements still emit `FindEntry` queries instead
    /// of letting a partial local split-brain replica shadow remote state.
    async fn entry_lookup_inner(
        &self,
        entry_key: Did,
        fallback_on_local_virtual_miss: bool,
        query_all_placements: bool,
        redundancy: u16,
    ) -> Result<PeerRingAction> {
        let now_ms = self.read_epoch_ms();
        let mut ret = vec![];
        let mut misses = vec![];
        let mut local_found: Option<Entry> = None;
        for placement_key in entry_key.rotate_affine(redundancy)? {
            let query = EntryLookupKey::new(entry_key, placement_key);
            match self
                .lookup_placement(query, fallback_on_local_virtual_miss, now_ms)
                .await?
            {
                PlacementLookup::Settled(LookupSettlement::Found(value)) => {
                    if !query_all_placements {
                        return Ok(PeerRingAction::SomeEntry(EntryLookupEvidence::new(
                            *value, misses,
                        )));
                    }
                    local_found = Some(match local_found {
                        Some(existing) => existing.join(*value)?,
                        None => *value,
                    });
                }
                PlacementLookup::Settled(LookupSettlement::Missed(miss)) => misses.push(miss),
                PlacementLookup::Remote { next, query } => {
                    ret.push(PeerRingAction::RemoteAction(
                        next,
                        RemoteAction::FindEntry(query),
                    ));
                }
            }
        }
        if let Some(entry) = local_found {
            let evidence = PeerRingAction::SomeEntry(EntryLookupEvidence::new(entry, misses));
            if ret.is_empty() {
                return Ok(evidence);
            }
            ret.insert(0, evidence);
            return Ok(ret.into());
        }
        if !misses.is_empty() {
            ret.push(PeerRingAction::EntryMisses(misses));
        }
        Ok(ret.into())
    }

    /// Look up an [`Entry`] for a local storage fetch across all `redundancy` placements.
    ///
    /// A fresh node with storage virtual nodes enabled can observe itself as the
    /// owner for an existing placement before sync has copied historical data
    /// locally, or briefly diverge from global virtual ownership under partial
    /// topology views and hold only its own writes locally. Local fetches therefore
    /// interrogate all `redundancy` placements—joining any locally stored replicas
    /// and querying every remote placement—and enable successor fallback on a local
    /// virtual miss. Remote `SearchEntry` handling uses [`Self::entry_lookup`] and
    /// intentionally interrogates one placement without fallback.
    pub(crate) async fn entry_lookup_for_fetch(
        &self,
        entry_key: Did,
        redundancy: u16,
    ) -> Result<PeerRingAction> {
        self.entry_lookup_inner(entry_key, true, true, redundancy)
            .await
    }

    /// Look up an [`Entry`] by its ring key under `redundancy` placements, always
    /// through the DHT and never the local cache.
    ///
    /// An [`Entry`] key has the same representation as a node [`Did`], but it is
    /// not a node identity: it only chooses the node responsible for storing the
    /// entry. The returned action forwards the lookup when the storing node is
    /// not this one.
    pub(crate) async fn entry_lookup(
        &self,
        entry_key: Did,
        redundancy: u16,
    ) -> Result<PeerRingAction> {
        self.entry_lookup_inner(entry_key, false, false, redundancy)
            .await
    }

    /// Where an operation of `kind` at `placement` is applied under the topology now: the
    /// per-placement `Compute` shared by [`Self::entry_operate`] and the rerouting of one
    /// placement.
    ///
    /// A relay carrier goes to its holder (`dht::relay_holder`, `Law (Holder)`), which this
    /// node's view names whenever it writes one: a holder places the inbox key of a destination
    /// it is responsible for, and a recipient owns its own. A view that names no holder refuses
    /// the operation to its sender with `RelayHolderUnavailable` (`Law (Bound)`).
    pub(crate) fn operate_route(&self, placement: Did, kind: EntryKind) -> Result<OperateRoute> {
        if kind.is_relay_inbox() {
            return match self.relay_holder(placement)? {
                RelayHolder::Holder(holder) if holder == self.did => Ok(OperateRoute::Owned),
                RelayHolder::Holder(holder) => Ok(OperateRoute::Remote(holder)),
                RelayHolder::Unheld | RelayHolder::Unknown => Err(Error::RelayHolderUnavailable),
            };
        }
        match self.find_storage_owner(placement)? {
            PeerRingAction::Some(_) => Ok(OperateRoute::Owned),
            PeerRingAction::RemoteAction(next, RemoteAction::FindSuccessor(_)) => {
                Ok(OperateRoute::Remote(next))
            }
            action => Err(Error::unexpected_peer_ring_action(action)),
        }
    }

    /// Stamp `op` as this node's next operation at `now_ms`: the issue law of a hybrid logical
    /// clock (#1075, #1033; folds in #1076).
    ///
    /// ```text
    ///   observed = max_version(cache[k]) ⊔ max_version(replica[placement])      what it read
    ///   floor    = cap(last ⊔ observed)        cap(v) = v with l = min(l, now + σ − 1)
    ///   op'      = op.stamped_after(now, self, floor)
    ///              v = (now, 0) if it exceeds floor, else (l_floor, c_floor + 1)  the HLC pair
    ///   last    ← floor ⊔ cap(max_version(op'))
    /// ```
    ///
    /// Laws:
    /// - Issue order: every version a call issues is strictly after every version this node
    ///   stamped or passed through before it, below the cap, so its operations are ordered as it
    ///   issued them: two in one millisecond, or across a step back of its clock, and an append
    ///   after an overwrite is never shadowed by that overwrite's reset floor.
    /// - Read order: a write follows every value its writer read at its key: the key's cached
    ///   carrier (which holds the writer's own earlier writes, #982) and, for an owner stamping
    ///   at `placement`, the replica it holds there.
    /// - Bound: the floor's millisecond is capped one tick below `now + σ`, and strict ascent
    ///   raises the counter, never the millisecond (`EntryVersion::after`), so every version a
    ///   call issues has `l ≤ now + σ − 1`, which every owner admits, and leads this node's
    ///   clock by less than `σ`, however many writes it issues in one millisecond and however
    ///   far ahead the versions it read or passed through are; a value read above the cap is
    ///   followed only up to it. A writer is never blocked to wait for its clock.
    /// - Clock: when the clock has passed the floor, the issued version is `(now, 0, …)`, so the
    ///   millisecond of every dot is its issue time and the counter steps only within it.
    /// - Counter: `c < 2³²` per millisecond; at the bound the write is refused with
    ///   `EntryVersionAheadOfClock` (`EntryVersion::after`), unreachable below `4·10¹²` writes a
    ///   second.
    ///
    /// An operation that already carries its witnesses keeps them and raises the floor to them.
    pub(crate) async fn stamp_operation(
        &self,
        op: EntryOperation,
        now_ms: u128,
        placement: Option<Did>,
    ) -> Result<EntryOperation> {
        self.stamp_operation_by(op, now_ms, self.did, placement)
            .await
    }

    /// Construct the per-actor HLC ceiling clamp at `now_ms`.
    fn hlc_version_cap(&self, now_ms: u128) -> impl Copy + Fn(EntryVersion) -> EntryVersion {
        let self_did = self.did;
        let ceiling = now_ms
            .saturating_add(TS_OFFSET_TOLERANCE_MS)
            .saturating_sub(1);
        move |version: EntryVersion| EntryVersion {
            logical_time_ms: version.logical_time_ms.min(ceiling),
            counter: if version.actor == self_did {
                version.counter.min(MAX_ADMITTED_HLC_COUNTER)
            } else {
                version.counter.min(HLC_EXTERNAL_COUNTER_CAP)
            },
            ..version
        }
    }

    /// [`Self::stamp_operation`] attributing any newly issued write witness to `actor` (#1179).
    pub(crate) async fn stamp_operation_by(
        &self,
        op: EntryOperation,
        now_ms: u128,
        actor: Did,
        placement: Option<Did>,
    ) -> Result<EntryOperation> {
        self.stamp_operation_across_placements(op, now_ms, actor, placement.as_slice())
            .await
    }

    /// [`Self::stamp_operation_by`] observing HLC versions across `placements` in local replica
    /// storage as well as the fetch cache.
    pub(crate) async fn stamp_operation_across_placements(
        &self,
        op: EntryOperation,
        now_ms: u128,
        actor: Did,
        placements: &[Did],
    ) -> Result<EntryOperation> {
        let cap = self.hlc_version_cap(now_ms);
        let observed = self
            .observed_version_capped(&op, now_ms, placements, cap)
            .await?;
        let mut last = self.last_stamped.lock().map_err(|_| Error::LockPoisoned)?;
        let floor = (*last).map(cap).max(observed);
        let stamped = op.stamped_after(now_ms, actor, floor)?;
        // Every CRDT and retained proof version is capped per actor before `.max()`, so a foreign
        // version above `HLC_EXTERNAL_COUNTER_CAP` never masks or overwrites a higher local counter.
        *last = floor.max(stamped.entry().hlc_versions().map(cap).max());
        Ok(stamped)
    }

    /// Issue a strictly ascending HLC [`EntryVersion`] for a value-witness data `Tombstone` at
    /// `now_ms`, observing HLC versions across `placements` in local replica storage as well as the
    /// fetch cache and advancing `last_stamped` so same-millisecond retractions and subsequent
    /// re-adds are strictly ordered without counter slack.
    pub(crate) async fn issue_retract_version_across_placements(
        &self,
        op: &EntryOperation,
        now_ms: u128,
        actor: Did,
        placements: &[Did],
    ) -> Result<Option<EntryVersion>> {
        let EntryOperation::Tombstone(entry) = op else {
            return Ok(None);
        };
        if entry.kind != EntryKind::Data || !entry.crdt.dots.is_empty() {
            return Ok(None);
        };
        let cap = self.hlc_version_cap(now_ms);
        let observed = self
            .observed_version_capped(op, now_ms, placements, cap)
            .await?;
        let mut last = self.last_stamped.lock().map_err(|_| Error::LockPoisoned)?;
        let floor = (*last).map(cap).max(observed);
        let issued = entry.issue_version_after(now_ms, actor, floor)?;
        *last = floor.max(Some(cap(issued)));
        Ok(Some(issued))
    }

    /// Read the live local replica at `key` without write-back or custody mutation, for read-only
    /// HLC floor recovery.
    async fn replica_held(&self, key: StorageKey, now_ms: u128) -> Result<Option<Entry>> {
        let Some(store) = self.carrier_storage(key.kind()) else {
            return Ok(None);
        };
        live_entry(&store, &key.to_string(), now_ms, Projection::ReturnedOnly).await
    }

    /// The greatest capped HLC version this node has read at `op`'s key across CRDT state and
    /// retained proof claims: applying `cap` to each individual version in the cached carrier and
    /// local replicas before taking `max` so a high foreign counter never shadows this node's own
    /// higher capped floor, and retained value-retraction claims prevent post-restart version reuse.
    async fn observed_version_capped(
        &self,
        op: &EntryOperation,
        now_ms: u128,
        placements: &[Did],
        cap: impl Copy + Fn(EntryVersion) -> EntryVersion,
    ) -> Result<Option<EntryVersion>> {
        let entry = op.entry();
        let mut best = match entry.kind {
            EntryKind::Data => self
                .local_cache_held(entry.did, now_ms)
                .await?
                .and_then(|held| held.hlc_versions().map(cap).max()),
            EntryKind::RelayMessage => None,
        };
        for &placement in placements {
            let replica = self
                .replica_held(StorageKey::new(entry.kind, placement), now_ms)
                .await?
                .and_then(|held| held.hlc_versions().map(cap).max());
            best = best.max(replica);
        }
        Ok(best)
    }

    /// The recipient's removal `op` of elements of its inbox, sent to `member`, the member of its
    /// inbox key it read them from (#777): applied here when this node is that member, otherwise
    /// a [`RemoteAction::FindEntryForOperate`] to it, which it applies as a member of the key.
    pub(crate) async fn operate_relay_removal_at(
        &self,
        op: EntryOperation,
        member: Did,
    ) -> Result<PeerRingAction> {
        let now_ms = self.epoch_ms();
        let op = self.stamp_operation(op, now_ms, None).await?;
        let placement = op.did()?;
        if member == self.did {
            self.operate_storage_entry(now_ms, placement, op, self.did, Principal::Local)
                .await?;
            return Ok(PeerRingAction::None);
        }
        Ok(PeerRingAction::RemoteAction(
            member,
            RemoteAction::FindEntryForOperate(Box::new(PlacedEntryOperation {
                placement,
                op,
                report: false,
            })),
        ))
    }

    /// Apply `op` under a runtime `redundancy`: locally at every accepted placement, and as a
    /// [`RemoteAction::FindEntryForOperate`] toward every remote one.
    pub(crate) async fn entry_operate(
        &self,
        op: EntryOperation,
        redundancy: u16,
    ) -> Result<PeerRingAction> {
        self.entry_operate_with(op, redundancy, false).await
    }

    /// [`Self::entry_operate`] whose remote placements ask their owners for a store report
    /// (`message::types::store_report`, #866).
    pub(crate) async fn entry_operate_reported(
        &self,
        op: EntryOperation,
        redundancy: u16,
    ) -> Result<PeerRingAction> {
        self.entry_operate_with(op, redundancy, true).await
    }

    /// [`Self::entry_operate`], each remote placement asking a store report iff `report`.
    async fn entry_operate_with(
        &self,
        op: EntryOperation,
        redundancy: u16,
        report: bool,
    ) -> Result<PeerRingAction> {
        let now_ms = self.epoch_ms();
        let entry_key = op.did()?;
        let kind = op.entry().kind;
        let placements = entry_key.rotate_affine(kind.replication(redundancy))?;
        let op = self
            .stamp_operation_across_placements(op, now_ms, self.did, &placements)
            .await?;
        let mut ret = vec![];
        for placement in placements {
            match self.operate_route(placement, kind)? {
                OperateRoute::Owned => {
                    self.operate_storage_entry(
                        now_ms,
                        placement,
                        op.clone(),
                        self.did,
                        Principal::Local,
                    )
                    .await?;
                }
                OperateRoute::Remote(next) => ret.push(PeerRingAction::RemoteAction(
                    next,
                    RemoteAction::FindEntryForOperate(Box::new(PlacedEntryOperation {
                        placement,
                        op: op.clone(),
                        report,
                    })),
                )),
            }
        }
        Ok(ret.into())
    }
}

impl PeerRing {
    /// Read the cached carrier at `entry_key` as the cache holds it, for read-repair of a missed
    /// placement.
    ///
    /// Post: the live carrier projected at the current clock, a carrier past its retention
    /// bound included: such a carrier serves no element and is absent from
    /// [`ChordStorageCache::local_cache_get`] (see [`Entry::bound_live_at`]), but the
    /// removes and register that hold it live are what the repair spreads.
    ///
    /// `held` ⊇ `served`: `local_cache_get = filter(bound_live_at) ∘ local_cache_held`.
    /// A cache read takes no transition (only the cache's read-join puts do), so the
    /// projection is returned only.
    pub(crate) async fn local_cache_held(
        &self,
        entry_key: Did,
        now_ms: u128,
    ) -> Result<Option<Entry>> {
        live_entry(
            &CarrierStore::Whole(&self.cache),
            &entry_key.to_string(),
            now_ms,
            Projection::ReturnedOnly,
        )
        .await
    }

    /// Whether this node's own data write `op` is authorized against any live entry already held
    /// in its local fetch cache (#1179).
    pub(crate) async fn local_cache_can_observe(
        &self,
        op: &EntryOperation,
        now_ms: u128,
    ) -> Result<bool> {
        match op.kind().is_relay_inbox() {
            true => Ok(false),
            false => Ok(op
                .validate_data_write_on_local(
                    self.local_cache_held(op.entry().did, now_ms)
                        .await?
                        .as_ref(),
                    self.did,
                )
                .is_ok()),
        }
    }

    /// Observe this node's own write `op` in its local fetch cache iff [`Self::local_cache_can_observe`]
    /// admits it at `now_ms` (#1179).
    pub(crate) async fn local_cache_observe_write_at(
        &self,
        op: EntryOperation,
        now_ms: u128,
    ) -> Result<()> {
        match self.local_cache_can_observe(&op, now_ms).await? {
            true => self.local_cache_observe_write(op).await,
            false => Ok(()),
        }
    }
    /// Join a fetched entry into the cache at `now_ms`.
    pub(crate) async fn local_cache_put_at(&self, entry: Entry, now_ms: u128) -> Result<()> {
        if entry.kind.is_relay_inbox() {
            return Err(Error::RelayInboxOperationNotAllowed);
        }
        let key = entry.did.to_string();
        let admitted = entry.validate_admissible_at(now_ms, self.network_id())?;
        let _transition = self.cache_transition.lock().await;
        let stored = join_live_entry(
            &CarrierStore::Whole(&self.cache),
            &key,
            admitted,
            Principal::Local,
            now_ms,
        )
        .await?;
        self.observe_admitted_entry_hlc(&stored);
        Ok(())
    }

    /// Read a cached entry at `now_ms`, as a lookup serves it.
    pub(crate) async fn local_cache_get_at(
        &self,
        entry_key: Did,
        now_ms: u128,
    ) -> Result<Option<Entry>> {
        let held = self.local_cache_held(entry_key, now_ms).await?;
        Ok(held.filter(|entry| entry.bound_live_at(now_ms)))
    }
}

#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
impl ChordStorageCache<PeerRingAction> for PeerRing {
    /// Join a fetched entry into the cache: `cache[k] ← cache[k] ⊔ entry` (#864).
    ///
    /// Pre: `entry` satisfies the same admission law as a replicated write, so a peer cannot
    /// pin a fetched value in the cache past the retention bound it could obtain in storage.
    /// Post: the cached carrier is the join of every live reply observed for its key since the
    /// key last became resident, with this node's own writes applied
    /// ([`Self::local_cache_observe_write`]), so, within one residency, it does not depend on
    /// the order in which replicas answer; it is projected to its element horizon, as every
    /// stored value is.
    /// The read-join-write is one cache transition, so two concurrent replies cannot lose one
    /// side.
    async fn local_cache_put(&self, entry: Entry) -> Result<()> {
        self.local_cache_put_at(entry, self.epoch_ms()).await
    }

    /// Observe this node's own write `op` in the cache: `cache[k] ← (cache[k] or ⊥).operate(op)`,
    /// the transition every owner applies (#982).
    ///
    /// Pre: `op` is stamped, as the owners receive it; stamping is idempotent, so its dots are
    /// the ones every owner applies.
    /// Post: an overwrite or an extend leaves `cache[k] ⊔ stamped(op)`, below every replica
    /// that has applied `op` (`R.operate(op) = R ⊔ stamped(op)`), so the cache still ascends in
    /// `⊑`; a tombstone leaves covering removes at the dots of its values the cache holds, the
    /// dots this writer observed and asked to remove. An operation the admission law refuses,
    /// which no owner applies, and a relay inbox, which no lookup reads, are not observed.
    async fn local_cache_observe_write(&self, op: EntryOperation) -> Result<()> {
        let now_ms = self.epoch_ms();
        if op.kind().is_relay_inbox()
            || op
                .validate_data_write(now_ms, self.network_id(), self.did, Principal::Local)
                .is_err()
        {
            return Ok(());
        }
        let key = op.entry().did.to_string();
        let _transition = self.cache_transition.lock().await;
        match operate_live_entry(
            &CarrierStore::Whole(&self.cache),
            &key,
            op,
            self.did,
            Principal::Local,
            now_ms,
        )
        .await
        {
            Ok(Some(stored)) => {
                self.observe_admitted_entry_hlc(&stored);
                Ok(())
            }
            Ok(None) | Err(Error::DataEntryWriteUnauthorized) => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Read a cached entry, as a lookup serves it.
    ///
    /// Post: a cached carrier past its retention bound, held live only by an unstable remove or
    /// register, is served as absent, as a replica serves it: a cache entry that serves no
    /// element must not answer a fetch as a found, empty topic while the owners hold live data.
    async fn local_cache_get(&self, entry_key: Did) -> Result<Option<Entry>> {
        self.local_cache_get_at(entry_key, self.read_epoch_ms())
            .await
    }
}
