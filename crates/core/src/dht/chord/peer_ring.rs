//! Effectful shell around the pure Chord topology model.
//!
//! [`PeerRing`] owns the mutable routing state of one node inside a single `RingTopology`
//! carrier (`TopologyState` + successor-sync and connect-lookup correlation tokens) protected by
//! one mutex (`topology`, #1377). Every mutation is the image of one pure transition
//! `topology::step : TopologyState × TopologyEvent → TopologyStep`, committed directly in place
//! without multi-lock snapshot/commit copies, and translated into [`PeerRingAction`]s.
//!
//! A commit that changes the routes (`TopologyState::routes_equal` is false) advances the
//! topology epoch, the event a data-plane operation deferred on a stale hop waits for:
//!
//! ```text
//! Law (Epoch) : commit(s, s') ∧ ¬RoutesEqual(s, s') ⇒ epoch' = epoch + 1
//!               commit(s, s') ∧  RoutesEqual(s, s') ⇒ epoch' = epoch
//! ```

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;
use std::sync::PoisonError;

use futures::lock::Mutex as FuturesMutex;

use super::carrier_store::CarrierStore;
use super::carrier_store::RemovalIndex;
use super::carrier_store::RemovalStorage;
use super::carrier_store::REMOVAL_SHARES;
use super::storage::StorageKey;
use super::PeerRingAction;
use super::RemoteAction;
use crate::consts::LOCAL_CACHE_CAPACITY;
use crate::consts::TS_OFFSET_TOLERANCE_MS;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryKind;
use crate::dht::entry::EntryVersion;
use crate::dht::finger::FingerApplyOutcome;
use crate::dht::finger::FingerConvergenceStatus;
use crate::dht::finger::FingerDeferOutcome;
use crate::dht::finger::FingerRetireOutcome;
use crate::dht::finger::DEFAULT_FINGER_TABLE_SIZE;
use crate::dht::relay_holder::RelayNeighborhood;
use crate::dht::relay_holder::RelayReplication;
use crate::dht::topology;
use crate::dht::topology::edge_slots;
use crate::dht::topology::FindSuccessorStep;
use crate::dht::topology::SuccessorRemoval;
use crate::dht::topology::TopologyAction;
use crate::dht::topology::TopologyEvent;
use crate::dht::topology::TopologyRemoval;
use crate::dht::topology::TopologyState;
use crate::dht::topology::TopologyStep;
use crate::dht::types::Chord;
use crate::dht::types::OperationDigest;
use crate::dht::virtual_node::VirtualNodeConfig;
use crate::dht::Did;
use crate::dht::FingerFixRequest;
#[cfg(all(test, not(all(feature = "wasm", target_family = "wasm"))))]
use crate::dht::FingerTable;
use crate::error::Error;
use crate::error::Result;
use crate::fair_admission::SlotFloorUse;
use crate::fair_admission::SlotRoster;
use crate::fair_admission::TableAccounting;
use crate::lifecycle::epoch::Epoch;
use crate::storage::KvStorageInterface;
use crate::storage::MemStorage;
use crate::utils::ClockFloor;
use crate::utils::Instant;
use crate::utils::OsInstant;
use crate::utils::SharedClock;
use crate::utils::SharedRng;
use crate::utils::SystemClock;

mod relay_custody;
use relay_custody::KeptRelayHold;
use relay_custody::RelayHolderHints;
/// Pure state transitions and planners for Rateless IBLT reconciliation (#1381).
mod cooldown_table;
mod reconcile_cooldowns;
pub(crate) use cooldown_table::PeerEpochFence;
pub(crate) use cooldown_table::SendAdmissionToken;
pub(crate) use reconcile_cooldowns::DetachedSendWatchGuard;
pub(crate) use reconcile_cooldowns::PeerTransitionGuard;
mod reconcile_model;
mod reconcile_session_commit;
pub(crate) use reconcile_model::build_initial_reconcile_sketch;
/// Thin effect shell binding [`reconcile_model`] to [`PeerRing`] storage and locks (#1381).
mod relay_repair;
pub(crate) use relay_repair::is_skippable_local_republish_error;
mod relay_replicas;
use relay_replicas::NextHolder;
use relay_replicas::PendingReplication;
pub(crate) use relay_replicas::ReplicaAcknowledgement;
pub(crate) use relay_replicas::ReplicationStep;

/// The holds a holder replicates to the other members of their keys (see `relay_replicas`).
type RelayReplications = BTreeMap<OperationDigest, PendingReplication>;
mod views;

/// Storage accepted by [`PeerRing::new_with_storage`].
pub type EntryStorage = Box<rings_runtime::maybe_send_sync!(dyn KvStorageInterface<Entry>)>;

/// Canonical single-lock topology carrier of a [`PeerRing`] (#1377).
#[derive(Debug)]
pub(crate) struct RingTopology {
    /// Pure routing, convergence, and stabilization state.
    pub(crate) state: TopologyState,
    /// Per-successor ownership of outstanding successor-list synchronization queries.
    pub(crate) successor_sync: topology::SuccessorSyncState,
    /// Bounded FIFO tokens of outstanding `FindSuccessorReportHandler::Connect` lookups.
    pub(crate) connect_lookup: VecDeque<(Did, uuid::Uuid)>,
}

/// Chord routing and replicated-storage state for one network peer.
pub struct PeerRing {
    /// The DID of the current node.
    pub did: Did,
    /// Canonical routing topology and maintenance tokens under a single mutex (#1377).
    topology: Arc<Mutex<RingTopology>>,
    /// Configured upper bound on committed successors.
    successor_capacity: u8,
    /// Persistent replicated-entry storage of the data namespace: the element sides of the
    /// overlay's replicated topics, rebuildable from their replicas, which its budget may evict
    /// (see `chord::carrier_store`).
    pub(crate) storage: EntryStorage,
    /// The remove sides of the data namespace (#920): a `RecordAuthority::Retained` store, which
    /// refuses and never evicts, given by [`Self::with_removal_storage`]; an in-memory one until
    /// then, whose loss at a restart makes this node a fresh replica (removal-stability paper,
    /// Section IV).
    pub(crate) removal_storage: Arc<RemovalStorage>,
    /// The charge index of [`Self::removal_storage`](PeerRing#structfield.removal_storage).
    removal_index: RemovalIndex,
    /// The connection slots of this node, which every table under slot accounting charges
    /// (load-bounds paper, Law 1); the transport gives an edge a slot as it admits the edge and
    /// frees it as it retires the edge.
    edges: Arc<SlotRoster>,
    /// Storage of the relay-inbox namespace: this node's copy of the mail it holds as a member of
    /// a carrier's key (a relay carrier is replicated to the members alone, #777, never cached,
    /// and fetched by its recipient alone), so it must be a `RecordAuthority::Retained` store
    /// (#1021). `None` until [`Self::with_relay_storage`] gives it one.
    pub(crate) relay_storage: Option<EntryStorage>,
    /// Local fetched-entry cache, bounded at [`LOCAL_CACHE_CAPACITY`] entries: each carrier is
    /// the join of the replies observed for its key (#864).
    pub(crate) cache: EntryStorage,
    /// Virtual ownership layout used by storage placement.
    storage_virtual_node_config: VirtualNodeConfig,
    /// Origin of the monotonic clock behind every finger deadline and retry floor.
    clock_origin: Instant,
    /// Origin of the platform OS monotonic clock paired with [`SystemClock`] in
    /// [`Self::read_epoch_ms_for`] (#1332).
    read_clock_origin: OsInstant,
    /// Injectable epoch clock capability used by storage and carrier retention decisions.
    clock: SharedClock,
    /// Monotonic and Byzantine-safe admitted-HLC floor for CRDT read projection (#1332).
    read_clock_floor: Mutex<ClockFloor>,
    /// Whether [`Self::read_epoch_ms`] advances the monotonic component from `read_clock_origin`.
    monotonic_read_guard: bool,
    /// Rate-limit timestamp (ms) for lagging wall-clock warnings in [`Self::read_epoch_ms_with`].
    last_clock_lag_warned_ms: AtomicU64,
    /// Injectable cryptographic RNG capability used for request tokens and finger jitter.
    rng: SharedRng,
    /// Lazily initialized entropy used to phase automatic finger maintenance.
    finger_jitter_entropy: OnceLock<uuid::Uuid>,
    /// Serializes every read-modify-write of a storage slot (see `chord::storage`).
    pub(super) storage_transition: FuturesMutex<()>,
    /// Monotonic allocator of non-zero local custody incarnation tokens (#1207).
    pub(super) next_storage_custody_incarnation: AtomicU64,
    /// Round-robin cursor for periodic `TopoInfo` bridge-hint synchronization across connected
    /// non-head topology peers (#1256).
    bridge_sync_cursor: std::sync::atomic::AtomicUsize,
    /// Active outgoing hand-off custody incarnation tokens by slot (#1207).
    pub(crate) storage_custody_incarnations: Mutex<BTreeMap<StorageKey, u64>>,
    /// Serializes every read-modify-write of a fetch-cache slot (see `chord::storage`).
    pub(super) cache_transition: FuturesMutex<()>,
    /// Count of committed transitions that changed the routes (`Law (Epoch)`).
    topology_epoch: Epoch,
    /// The relay custody this node knows of its neighbours (see `relay_custody`).
    relay_neighborhood: Mutex<RelayNeighborhood>,
    /// The relay holds this node wrote and no holder acknowledged yet (see `relay_custody`).
    unacknowledged_relay_holds: Mutex<BTreeMap<OperationDigest, KeptRelayHold>>,
    /// The greatest version this node has stamped or forwarded through
    /// [`Self::stamp_operation`]: the floor of its next stamp, so its own operations are
    /// totally ordered in issue order (#1075).
    pub(super) last_stamped: Mutex<Option<EntryVersion>>,
    /// The queries asked of, and the holders named by, the owners of the relay keys kept here
    /// that this view does not place (see `relay_custody`).
    relay_holder_hints: Mutex<RelayHolderHints>,
    /// The holds this node took as their key's holder and replicates (see `relay_replicas`).
    relay_replications: Mutex<RelayReplications>,
    /// How relay custody is replicated: `r` and the age gate (see `relay_replicas`).
    relay_replication: RelayReplication,
    /// Effective age-gate threshold in milliseconds.
    relay_age_gate_ms: AtomicU64,
    /// The peers this node declared to that it holds relay mail, once its age gate opened,
    /// keyed by the transaction ID of the outstanding or admitted declaration.
    relay_custody_declared: Mutex<BTreeMap<Did, uuid::Uuid>>,
    /// The first holder after this node past its successor list (see `relay_replicas`).
    relay_next_holder: Mutex<NextHolder>,
    /// Whether a chain neighbour was lost and the chain exchange has not run since.
    relay_chain_repair_due: AtomicBool,
    /// Count of chain-neighbour losses, which wakes the chain repair task (`Law (Wake)`).
    relay_chain_losses: Epoch,
    /// Bounded FIFO cache of active multi-round RIBLT reconciliation decoders (#1381).
    reconcile_sessions: Mutex<reconcile_model::ReconcileSessions>,
    /// Bounded per-peer reconciliation pull cooldowns and peer topology-epoch counters.
    reconcile_cooldowns: Mutex<reconcile_cooldowns::ReconcileCooldowns>,
}

/// Construction.
impl PeerRing {
    /// Construct a peer ring with caller-provided entry storage.
    pub fn new_with_storage(did: Did, succ_max: u8, storage: EntryStorage) -> Self {
        Self::new_with_storage_and_finger_table_size(
            did,
            succ_max,
            storage,
            DEFAULT_FINGER_TABLE_SIZE,
        )
    }

    /// Construct a peer ring with caller-provided storage and finger-table size.
    ///
    /// `Did` is 160-bit. Sizes above [`DEFAULT_FINGER_TABLE_SIZE`] are clamped; zero disables
    /// finger maintenance.
    pub fn new_with_storage_and_finger_table_size(
        did: Did,
        succ_max: u8,
        storage: EntryStorage,
        finger_table_size: usize,
    ) -> Self {
        Self::new_with_storage_finger_table_size_and_virtual_nodes(
            did,
            succ_max,
            storage,
            finger_table_size,
            VirtualNodeConfig::disabled(),
        )
    }

    /// Construct a peer ring with storage and virtual ownership configuration.
    pub fn new_with_storage_finger_table_size_and_virtual_nodes(
        did: Did,
        succ_max: u8,
        storage: EntryStorage,
        finger_table_size: usize,
        virtual_nodes: VirtualNodeConfig,
    ) -> Self {
        let edges = Arc::new(SlotRoster::new(edge_slots(usize::from(succ_max))));
        let topology = Arc::new(Mutex::new(RingTopology {
            state: TopologyState::empty(did, finger_table_size),
            successor_sync: topology::SuccessorSyncState::default(),
            connect_lookup: VecDeque::new(),
        }));
        Self {
            did,
            topology,
            successor_capacity: succ_max,
            storage,
            removal_storage: Arc::new(Box::new(MemStorage::new())),
            removal_index: RemovalIndex::new(TableAccounting::new(REMOVAL_SHARES)),
            edges,
            relay_storage: None,
            cache: Box::new(MemStorage::bounded(LOCAL_CACHE_CAPACITY)),
            storage_virtual_node_config: virtual_nodes,
            clock_origin: Instant::now(),
            read_clock_origin: OsInstant::now(),
            clock: Arc::new(SystemClock),
            read_clock_floor: Mutex::new(ClockFloor::new()),
            monotonic_read_guard: true,
            last_clock_lag_warned_ms: AtomicU64::new(0),
            rng: SharedRng::system(),
            finger_jitter_entropy: OnceLock::new(),
            storage_transition: FuturesMutex::new(()),
            next_storage_custody_incarnation: AtomicU64::new(1),
            bridge_sync_cursor: std::sync::atomic::AtomicUsize::new(0),
            storage_custody_incarnations: Mutex::new(BTreeMap::new()),
            cache_transition: FuturesMutex::new(()),
            topology_epoch: Epoch::default(),
            relay_neighborhood: Mutex::new(RelayNeighborhood::default()),
            unacknowledged_relay_holds: Mutex::new(BTreeMap::new()),
            last_stamped: Mutex::new(None),
            relay_holder_hints: Mutex::new(RelayHolderHints::default()),
            relay_replications: Mutex::new(BTreeMap::new()),
            relay_age_gate_ms: AtomicU64::new(RelayReplication::default().age_gate_ms),
            relay_replication: RelayReplication::default(),
            relay_custody_declared: Mutex::new(BTreeMap::new()),
            relay_next_holder: Mutex::new(NextHolder::default()),
            relay_chain_repair_due: AtomicBool::new(false),
            relay_chain_losses: Epoch::default(),
            reconcile_sessions: Mutex::new(reconcile_model::ReconcileSessions::default()),
            reconcile_cooldowns: Mutex::new(reconcile_cooldowns::ReconcileCooldowns::default()),
        }
    }

    /// Configure the epoch [`SharedClock`] capability read by this ring's storage decisions.
    pub fn with_clock(mut self, clock: SharedClock) -> Self {
        self.monotonic_read_guard = clock.is_wall_clock();
        self.clock = clock;
        self
    }

    /// Configure the [`SharedRng`] capability used by this ring's topology tokens and jitter.
    pub fn with_rng(mut self, rng: SharedRng) -> Self {
        self.rng = rng;
        self
    }

    /// Return the epoch [`SharedClock`] capability bound to this ring.
    pub fn clock(&self) -> &SharedClock {
        &self.clock
    }

    /// Read the current Unix epoch timestamp in milliseconds from this ring's [`SharedClock`].
    pub fn epoch_ms(&self) -> u128 {
        self.clock.now_ms()
    }

    /// Read the current read-projection timestamp in milliseconds, fenced against lagging local
    /// wall clocks via the monotonic and admitted-HLC floors (#1332).
    pub fn read_epoch_ms(&self) -> u128 {
        self.read_epoch_ms_for(self.epoch_ms())
    }

    /// Evaluate the fenced read-projection timestamp for an explicitly supplied `wall_ms`
    /// instant, advancing the monotonic floor only when `monotonic_read_guard` is active (#1332).
    pub(crate) fn read_epoch_ms_for(&self, wall_ms: u128) -> u128 {
        let monotonic_ms = (self.monotonic_read_guard && !crate::utils::is_simulated_epoch_ms())
            .then(|| self.read_clock_origin.elapsed().as_millis());
        self.read_epoch_ms_with(wall_ms, monotonic_ms)
    }

    /// Evaluate and advance [`Self::read_clock_floor`] against `wall_ms` and optional
    /// monotonic elapsed milliseconds `monotonic_ms` (#1332).
    pub(crate) fn read_epoch_ms_with(&self, wall_ms: u128, monotonic_ms: Option<u128>) -> u128 {
        let mut floor = self
            .read_clock_floor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let effective = match monotonic_ms {
            Some(mono_ms) => floor.observe_wall(wall_ms, mono_ms),
            None => wall_ms.max(floor.observed_hlc_floor_ms()),
        };
        drop(floor);

        let lag_ms = effective.saturating_sub(wall_ms);
        if lag_ms > TS_OFFSET_TOLERANCE_MS {
            let stamp = u64::try_from(monotonic_ms.unwrap_or(effective))
                .unwrap_or(u64::MAX)
                .max(1);
            let prev = self.last_clock_lag_warned_ms.load(Ordering::Relaxed);
            if (prev == 0 || stamp.saturating_sub(prev) >= 60_000)
                && self
                    .last_clock_lag_warned_ms
                    .compare_exchange(prev, stamp, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                tracing::warn!(
                    lag_ms,
                    wall_ms,
                    effective_ms = effective,
                    "local wall clock lags monotonic/HLC floor; fencing CRDT read projection against wake-clock resurrection (#1332)"
                );
            }
        }
        effective
    }

    /// Record the maximum HLC timestamp observed on an already-admitted or locally stored
    /// carrier into [`Self::read_clock_floor`] minus `TS_OFFSET_TOLERANCE_MS` (#1332).
    pub(crate) fn observe_admitted_entry_hlc(&self, entry: &Entry) {
        let Some(version) = entry.hlc_versions().max() else {
            return;
        };
        self.read_clock_floor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .observe_admitted_hlc(version.logical_time_ms, TS_OFFSET_TOLERANCE_MS);
    }

    /// Return the [`SharedRng`] capability bound to this ring.
    pub fn rng(&self) -> &SharedRng {
        &self.rng
    }

    /// This ring with `storage` as the store of its relay-inbox namespace (see
    /// [`Self::relay_storage`](PeerRing#structfield.relay_storage)).
    pub fn with_relay_storage(mut self, storage: EntryStorage) -> Self {
        self.relay_storage = Some(storage);
        self
    }

    /// This ring with `storage` as the store of the data namespace's remove sides (#920).
    pub fn with_removal_storage(mut self, storage: RemovalStorage) -> Self {
        self.removal_storage = rings_runtime::shared(storage);
        self
    }

    /// Whether this node's view names `node` as a previous owner of the placements it now owns:
    /// its predecessor or one of its successors.
    pub(crate) fn names_previous_owner(&self, node: Did) -> Result<bool> {
        self.with_topology_state(|state| {
            state.predecessor() == Some(node)
                || state.predecessors.contains(&node)
                || state.successors.contains(&node)
        })
    }

    /// The connection slots of this node (see [`Self::edges`](PeerRing#structfield.edges)).
    pub fn edges(&self) -> &Arc<SlotRoster> {
        &self.edges
    }

    /// The floor use of every slot in the removal store at `now_ms` (load-bounds paper, Def. 1).
    pub(crate) fn removal_floor_use_at(&self, now_ms: u128) -> SlotFloorUse {
        self.removal_index.floor_use_at(now_ms)
    }

    /// The number of items held by `principal` in the removal store's accounting.
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(crate) fn removal_held(&self, principal: crate::fair_admission::Principal) -> usize {
        self.removal_index.held(principal)
    }

    /// This ring replicating relay custody as `replication` says (#777).
    pub fn with_relay_replication(mut self, replication: RelayReplication) -> Self {
        let replication = RelayReplication {
            replicas: replication.replicas.max(1),
            ..replication
        };
        self.relay_age_gate_ms
            .store(replication.age_gate_ms, Ordering::Relaxed);
        self.relay_replication = replication;
        self.relay_neighborhood =
            Mutex::new(RelayNeighborhood::with_replicas(replication.replicas));
        self
    }

    /// The store of the carriers of `kind`, if this node keeps one.
    pub(crate) fn carrier_storage(&self, kind: EntryKind) -> Option<CarrierStore<'_>> {
        match kind {
            EntryKind::Data => Some(CarrierStore::Factored {
                elements: &self.storage,
                removals: &self.removal_storage,
                index: &self.removal_index,
            }),
            EntryKind::RelayMessage => self
                .relay_storage
                .as_ref()
                .map(|store| CarrierStore::Whole(store, Some(&self.removal_index))),
        }
    }

    /// The store a write of a carrier of `kind` goes to (the custody law of #1021).
    pub(crate) fn carrier_store_for_write(&self, kind: EntryKind) -> Result<CarrierStore<'_>> {
        self.carrier_storage(kind)
            .ok_or(Error::RelayStorageUnavailable)
    }

    /// Record a committed local storage mutation in tests.
    #[cfg(test)]
    pub(crate) fn bump_storage_write_rev(&self) {
        self.removal_index.bump_write_rev();
    }

    /// Return `(storage_write_rev, all_backends_tracked)` combining `removal_index.write_rev()`
    /// with every available backend `mutation_count()`. Always preserves the local carrier-store
    /// revision even when an attached backend is untracked (`all_backends_tracked == false`).
    pub(crate) fn storage_write_rev(&self) -> (u64, bool) {
        let data = self.storage.mutation_count();
        let removal = self.removal_storage.mutation_count();
        let (relay, relay_tracked) = match self.relay_storage.as_ref() {
            Some(store) => {
                let count = store.mutation_count();
                (count.unwrap_or(0), count.is_some())
            }
            None => (0, true),
        };
        let rev = self
            .removal_index
            .write_rev()
            .wrapping_add(data.unwrap_or(0))
            .wrapping_add(removal.unwrap_or(0))
            .wrapping_add(relay);
        let tracked = data.is_some() && removal.is_some() && relay_tracked;
        (rev, tracked)
    }

    /// Await any caller-cancelled in-flight remove-side writes so `storage_write_rev` and
    /// subsequent storage reads observe a settled state.
    pub(crate) async fn settle_in_flight_storage_writes(&self) {
        self.removal_index.settle_in_flight_writes().await;
    }
}

/// Transition core: in-place `step → commit` under `PeerRing::topology`.
impl PeerRing {
    /// Configured successor capacity as `usize`.
    pub(super) const fn successor_capacity_usize(&self) -> usize {
        self.successor_capacity as usize
    }

    /// Acquire the single mutex guarding [`RingTopology`].
    pub(super) fn lock_topology(&self) -> Result<MutexGuard<'_, RingTopology>> {
        self.topology.lock().map_err(|_| Error::LockPoisoned)
    }

    /// Monotonic milliseconds since this ring was constructed: the clock domain of every finger
    /// deadline and retry floor.
    fn now_ms(&self) -> u64 {
        u64::try_from(self.clock_origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Run one pure transition against the current [`TopologyState`] and commit it in place under
    /// [`Self::topology`].
    fn transition<Outcome>(
        &self,
        transition: impl FnOnce(&TopologyState, u64) -> (TopologyStep, Outcome),
    ) -> Result<(Vec<TopologyAction>, Outcome)> {
        let mut topology = self.lock_topology()?;
        let (next, outcome) = transition(&topology.state, self.now_ms());
        let successors_changed = next.state.successors != topology.state.successors;
        let old_referenced = topology.state.referenced_peers();
        let new_referenced = next.state.referenced_peers();
        let referenced_changed = new_referenced != old_referenced;
        let bridged_changed = topology.state.bridged != next.state.bridged;
        let routes_changed = !next.state.routes_equal(&topology.state);
        if referenced_changed {
            let referenced: Vec<Did> = new_referenced.iter().copied().collect();
            topology.successor_sync.retain_current(&referenced);
        }
        let membership_changed: BTreeSet<Did> = if referenced_changed || bridged_changed {
            // Detect direct referenced-set and bridged-set membership transitions independently
            // so a bridged owner promoted to directly referenced (or demoted back to bridged)
            // also receives a fresh per-peer topology epoch and invalidates stale cooldowns.
            let mut changed: BTreeSet<Did> = old_referenced
                .symmetric_difference(&new_referenced)
                .copied()
                .collect();
            if bridged_changed {
                // Include added/removed bridged owners AND retained owners whose forwarding bridge
                // changed so per-key push cooldowns and provisional dominance reset on bridge swap.
                for (&owner, old_bridge) in &topology.state.bridged {
                    if next.state.bridged.get(&owner) != Some(old_bridge) {
                        changed.insert(owner);
                    }
                }
                for (&owner, new_bridge) in &next.state.bridged {
                    if topology.state.bridged.get(&owner) != Some(new_bridge) {
                        changed.insert(owner);
                    }
                }
            }
            changed
        } else {
            BTreeSet::new()
        };
        topology.state = next.state;
        if successors_changed {
            self.forget_next_relay_holder(None)?;
        }
        if !membership_changed.is_empty() {
            // Invalidate affected peers' epochs, cooldowns, and reconcile sessions atomically
            // under `topology -> reconcile_cooldowns -> reconcile_sessions` before releasing
            // `topology` or advancing `topology_epoch`.
            self.bump_peer_topology_epochs(&membership_changed)?;
        }
        if routes_changed {
            self.topology_epoch.advance();
        }
        drop(topology);
        Ok((next.actions, outcome))
    }

    /// Apply one [`TopologyEvent`] and commit the result.
    fn transition_topology(&self, event: TopologyEvent) -> Result<Vec<TopologyAction>> {
        self.transition_topology_at(|_| event)
    }

    /// Apply an event that carries the transition's own clock reading.
    fn transition_topology_at(
        &self,
        event: impl FnOnce(u64) -> TopologyEvent,
    ) -> Result<Vec<TopologyAction>> {
        self.transition(|state, now_ms| (self.step(state, event(now_ms)), ()))
            .map(|(actions, ())| actions)
    }

    /// The pure transition, closed over this ring's successor capacity.
    fn step(&self, state: &TopologyState, event: TopologyEvent) -> TopologyStep {
        topology::step(state, event, self.successor_capacity_usize())
    }

    /// Translate a transition's actions for callers of the single-action API:
    /// `None` for no action, the action itself for one, a batch otherwise.
    fn topology_leaf_actions(&self, actions: Vec<TopologyAction>) -> PeerRingAction {
        let mut actions = self.map_topology_actions(actions);
        match actions.len() {
            0 => PeerRingAction::None,
            1 => actions.pop().unwrap_or(PeerRingAction::None),
            _ => PeerRingAction::MultiActions(actions),
        }
    }

    /// Translate a transition's actions for callers that always execute a batch.
    fn topology_multi_actions(&self, actions: Vec<TopologyAction>) -> PeerRingAction {
        PeerRingAction::MultiActions(self.map_topology_actions(actions))
    }

    /// Convert pure [`TopologyAction`]s into effectful [`PeerRingAction`]s for `self.did`.
    fn map_topology_actions(&self, actions: Vec<TopologyAction>) -> Vec<PeerRingAction> {
        let local = self.did;
        actions
            .into_iter()
            .map(|action| action.into_peer_ring_action(local))
            .collect()
    }
}

/// Membership: admitting connected peers and removing unreachable ones.
impl PeerRing {
    /// Atomically admit a connected peer and the finger proof, if any, that waited on it.
    pub(crate) fn admit_connected(
        &self,
        peer: Did,
        deferred_proof: Option<FingerFixRequest>,
    ) -> Result<PeerRingAction> {
        let actions = self.transition_topology_at(|now_ms| TopologyEvent::Admit {
            peer,
            deferred_proof,
            now_ms,
        })?;
        Ok(self.topology_multi_actions(actions))
    }

    /// Remove a node from finger, predecessor, and successor state.
    pub fn remove(&self, did: Did) -> Result<TopologyRemoval> {
        self.remove_with_successor_evidence(did, SuccessorRemoval::Preserve)
    }

    /// Remove an unavailable node using transport-validated successor evidence.
    pub(crate) fn remove_unavailable(
        &self,
        did: Did,
        replacements: Vec<Did>,
    ) -> Result<TopologyRemoval> {
        self.remove_with_successor_evidence(did, SuccessorRemoval::ReplaceWith(replacements))
    }

    /// Remove `did` under `successor` evidence, pruning relay custody and connect-lookup tokens.
    fn remove_with_successor_evidence(
        &self,
        did: Did,
        successor: SuccessorRemoval,
    ) -> Result<TopologyRemoval> {
        let (previous, next) = self.relay_chain_neighbours()?;
        let chain_neighbour = previous == Some(did) || next == Some(did);
        let (_, removal) = self.transition(|state, _| {
            let removal = TopologyRemoval::of(state, did);
            let event = TopologyEvent::Remove {
                peer: did,
                successor,
            };
            (self.step(state, event), removal)
        })?;
        self.forget_relay_custody(did)?;
        self.bump_peer_topology_epochs(&BTreeSet::from([did]))?;
        self.cancel_connect_lookup_for_peer(did)?;
        if chain_neighbour {
            self.relay_chain_changed();
        }
        Ok(if chain_neighbour {
            TopologyRemoval::Referenced
        } else {
            removal
        })
    }

    /// Apply a voluntary `Leave` from `sender` iff this node holds `sender` as its predecessor
    /// or successor (#1057).
    pub(crate) fn handle_leave(
        &self,
        sender: Did,
        successor_list: &[Did],
        is_routable: impl Fn(Did) -> bool,
    ) -> Result<Option<TopologyRemoval>> {
        (sender != self.did)
            .then(|| {
                self.clear_reconcile_sessions_for_peer(sender)?;
                let (previous, next) = self.relay_chain_neighbours()?;
                let chain_neighbour = previous == Some(sender) || next == Some(sender);
                let (_, acted) = self.transition(|state, _| {
                    match (
                        state.predecessor() == Some(sender) || state.predecessors.contains(&sender),
                        state.successors.contains(&sender),
                    ) {
                        (false, false) => (
                            TopologyStep {
                                state: state.clone(),
                                actions: Vec::new(),
                            },
                            false,
                        ),
                        (_, held_as_successor) => {
                            let replacements = if held_as_successor {
                                successor_list
                                    .iter()
                                    .copied()
                                    .filter(|&candidate| {
                                        candidate != state.local
                                            && candidate != sender
                                            && is_routable(candidate)
                                    })
                                    .collect()
                            } else {
                                Vec::new()
                            };
                            let step = self.step(state, TopologyEvent::Remove {
                                peer: sender,
                                successor: SuccessorRemoval::PromoteReplacements(replacements),
                            });
                            (step, true)
                        }
                    }
                })?;
                acted
                    .then(|| -> Result<TopologyRemoval> {
                        self.forget_relay_custody(sender)?;
                        chain_neighbour.then(|| self.relay_chain_changed());
                        Ok(TopologyRemoval::Referenced)
                    })
                    .transpose()
            })
            .transpose()
            .map(Option::flatten)
    }
}

/// Finger convergence.
impl PeerRing {
    /// Per-ring entropy used to spread automatic finger work.
    pub(crate) fn finger_jitter_entropy(&self) -> uuid::Uuid {
        *self
            .finger_jitter_entropy
            .get_or_init(|| self.rng.next_uuid())
    }

    /// The scheduler's view of finger convergence relative to the current monotonic clock.
    pub(crate) fn finger_convergence_status(&self) -> Result<FingerConvergenceStatus> {
        let now_ms = self.now_ms();
        self.with_topology_state(|state| state.finger_convergence_status(now_ms))
    }

    /// Begin a finger-table revalidation pass without emitting a lookup.
    pub(crate) fn begin_finger_revalidation(&self) -> Result<PeerRingAction> {
        let actions = self.transition_topology(TopologyEvent::BeginFingerRevalidation)?;
        Ok(self.topology_leaf_actions(actions))
    }

    /// Advance finger convergence by at most one externally visible step.
    pub(crate) fn advance_finger_convergence(&self) -> Result<PeerRingAction> {
        let request_id = self.rng.next_uuid();
        let actions = self.transition_topology_at(|now_ms| {
            TopologyEvent::AdvanceFingerConvergence { now_ms, request_id }
        })?;
        Ok(self.topology_leaf_actions(actions))
    }

    /// Apply a finger report whose successor is already connected.
    pub(crate) fn apply_fixed_finger(
        &self,
        request: FingerFixRequest,
        successor: Did,
    ) -> Result<FingerApplyOutcome> {
        let capacity = self.successor_capacity_usize();
        self.transition(|state, now_ms| {
            topology::step_apply_finger(state, request, successor, now_ms, capacity)
        })
        .map(|(_, outcome)| outcome)
    }

    /// Park a valid finger proof under an admission lease while transport connects its successor.
    pub(crate) fn defer_fixed_finger(
        &self,
        request: FingerFixRequest,
        successor: Did,
    ) -> Result<FingerDeferOutcome> {
        self.transition(|state, now_ms| topology::defer_finger(state, request, successor, now_ms))
            .map(|(_, outcome)| outcome)
    }

    /// Release a parked finger proof whose admission cannot complete.
    pub(crate) fn retire_finger_candidate(
        &self,
        request: FingerFixRequest,
        successor: Did,
    ) -> Result<FingerRetireOutcome> {
        self.transition(|state, now_ms| {
            topology::retire_finger_candidate(state, request, successor, now_ms)
        })
        .map(|(_, outcome)| outcome)
    }

    /// Cancel an outstanding finger lookup and charge it as one failed attempt.
    pub(crate) fn cancel_finger_lookup(&self, request: FingerFixRequest) -> Result<()> {
        self.transition_topology_at(|now_ms| TopologyEvent::CancelFinger { request, now_ms })
            .map(|_| ())
    }
}

/// Test RAII guard projecting a [`FingerTable`] view over `RingTopology::state` without holding
/// the topology mutex across compound expressions, committing any mutation on drop.
#[cfg(all(test, not(all(feature = "wasm", target_family = "wasm"))))]
pub(crate) struct FingerGuard<'a> {
    /// Owning peer ring written back on drop if mutated.
    ring: &'a PeerRing,
    /// Projected finger table view.
    table: Option<FingerTable>,
    /// Whether `DerefMut` was taken.
    mutated: bool,
}

#[cfg(all(test, not(all(feature = "wasm", target_family = "wasm"))))]
impl std::ops::Deref for FingerGuard<'_> {
    type Target = FingerTable;

    fn deref(&self) -> &Self::Target {
        match &self.table {
            Some(table) => table,
            None => unreachable!("FingerGuard::table is populated until Drop"),
        }
    }
}

#[cfg(all(test, not(all(feature = "wasm", target_family = "wasm"))))]
impl std::ops::DerefMut for FingerGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.mutated = true;
        match &mut self.table {
            Some(table) => table,
            None => unreachable!("FingerGuard::table is populated until Drop"),
        }
    }
}

#[cfg(all(test, not(all(feature = "wasm", target_family = "wasm"))))]
impl Drop for FingerGuard<'_> {
    fn drop(&mut self) {
        if self.mutated {
            if let (Some(table), Ok(mut guard)) = (self.table.take(), self.ring.lock_topology()) {
                guard.state.set_fingers_from_table(table);
            }
        }
    }
}

/// Test RAII guard projecting `Option<Did>` over [`TopologyState::predecessor`] without holding
/// the topology mutex across compound expressions, syncing `predecessors` on drop if mutated.
#[cfg(test)]
pub(crate) struct PredecessorGuard<'a> {
    /// Owning peer ring written back on drop if mutated.
    ring: &'a PeerRing,
    /// Snapshot or mutated primary predecessor value.
    value: Option<Did>,
    /// Whether `DerefMut` was taken.
    mutated: bool,
}

#[cfg(test)]
impl std::ops::Deref for PredecessorGuard<'_> {
    type Target = Option<Did>;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

#[cfg(test)]
impl std::ops::DerefMut for PredecessorGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.mutated = true;
        &mut self.value
    }
}

#[cfg(test)]
impl Drop for PredecessorGuard<'_> {
    fn drop(&mut self) {
        if self.mutated {
            if let Ok(mut guard) = self.ring.lock_topology() {
                guard.state.predecessors = self.value.into_iter().collect();
            }
        }
    }
}

/// Test hooks that read or seed backing state directly, or hold a transition open.
#[cfg(test)]
impl PeerRing {
    /// Apply `event` after running `hold` on the state inside the lock.
    #[cfg(not(all(feature = "wasm", target_family = "wasm")))]
    pub(crate) fn transition_topology_holding(
        &self,
        event: TopologyEvent,
        hold: impl FnOnce(&TopologyState),
    ) -> Result<TopologyStep> {
        let (actions, state) = self.transition(|state, _| {
            hold(state);
            let step = self.step(state, event);
            let committed = step.state.clone();
            (step, committed)
        })?;
        Ok(TopologyStep { state, actions })
    }

    /// Borrow a test [`FingerTable`] projection from the committed topology state.
    #[cfg(not(all(feature = "wasm", target_family = "wasm")))]
    pub(crate) fn lock_finger(&self) -> Result<FingerGuard<'_>> {
        let table = self.lock_topology()?.state.to_finger_table_for_test();
        Ok(FingerGuard {
            ring: self,
            table: Some(table),
            mutated: false,
        })
    }

    /// Borrow a test `Option<Did>` predecessor projection from the committed topology state.
    pub(crate) fn lock_predecessor(&self) -> Result<PredecessorGuard<'_>> {
        let value = self.lock_topology()?.state.predecessor();
        Ok(PredecessorGuard {
            ring: self,
            value,
            mutated: false,
        })
    }

    /// Seed the finger table with fixture hints, bypassing the pure transition.
    pub(crate) fn replace_fingers_for_test(&self, fingers: &[(usize, Did)]) -> Result<()> {
        self.lock_topology()?
            .state
            .replace_fingers_for_test(fingers)
    }
}

impl Chord<PeerRingAction> for PeerRing {
    fn find_successor(&self, did: Did) -> Result<PeerRingAction> {
        let (result, successors) = self.with_topology_state(|state| {
            let step = match topology::find_successor(state, did) {
                FindSuccessorStep::Local(successor) => PeerRingAction::Some(successor),
                FindSuccessorStep::Remote { next, did } => {
                    PeerRingAction::RemoteAction(next, RemoteAction::FindSuccessor(did))
                }
            };
            (step, state.successors.clone())
        })?;

        tracing::debug!(
            "find_successor: self: {}, did: {}, successor: {:?}, result: {:?}",
            self.did,
            did,
            successors,
            result
        );
        Ok(result)
    }

    fn notify(&self, did: Did) -> Result<Did> {
        let (_, predecessor) = self.transition(|state, _| {
            let step = self.step(state, TopologyEvent::Notify { predecessor: did });
            let pred = step.state.predecessor();
            (step, pred)
        })?;
        predecessor.ok_or(Error::PeerRingInvalidAction)
    }

    /// One repair pass: begin revalidation, then emit the first due lookup.
    fn fix_fingers(&self) -> Result<PeerRingAction> {
        self.begin_finger_revalidation()?;
        self.advance_finger_convergence()
    }
}

impl PeerRing {
    /// Apply a predecessor candidate only when it is consistent with the current topology.
    pub(crate) fn notify_within_topology(&self, did: Did) -> Result<Option<Did>> {
        let (_, predecessor) = self.transition(|state, _| {
            let step = self.step(state, TopologyEvent::NotifyWithinTopology {
                predecessor: did,
            });
            let pred = step.state.predecessor();
            (step, pred)
        })?;
        Ok(predecessor)
    }
}

/// The first half of the HMCC/Zave stabilize operation.
impl PeerRing {
    /// Query the successor head for its predecessor and successor list.
    pub fn pre_stabilize(&self) -> Result<PeerRingAction> {
        self.begin_stabilization(self.rng.next_uuid())
    }
}

/// The stabilization and successor-sync report rounds: their claims and transitions.
mod report_rounds;
