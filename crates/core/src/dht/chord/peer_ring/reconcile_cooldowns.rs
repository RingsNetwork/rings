#![deny(missing_docs)]

//! Bounded cooldown, push-throttle, provisional dominance, and per-peer topology-epoch state for
//! `AffineStorage` reconciliation and storage repair.
//!
//! Kept separate from `reconcile_model` so session/cooldown bookkeeping stays modular and within
//! the CI file-size gate.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

use super::PeerRing;
use crate::dht::reconcile::MAX_RECONCILE_WANTED_KEYS;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;

/// Cooldown before re-pulling an already-held divergent `AffineStorage` key from the same peer.
///
/// Matches `STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS` (180 s): normal writes already replicate
/// directly to all affine owners, so anti-entropy only needs to re-reconcile hot keys periodically.
pub(super) const AFFINE_DIVERGENT_PULL_COOLDOWN_MS: u128 = 180_000;

/// Cooldown before resending an additive data-entry push to the same `(peer, placement_key)` and
/// retry bound for unconfirmed provisional reverse-repair dominance witnesses.
pub(super) const PEER_ENTRY_PUSH_COOLDOWN_MS: u128 = 180_000;

/// Maximum number of `(peer, placement_key)` divergent-pull cooldowns tracked simultaneously.
///
/// Holds up to 4 full [`MAX_RECONCILE_WANTED_KEYS`] fallback pages (2,048 keys), and uses
/// scan-resistant admission (never evicting active unexpired entries) so sequential multi-page
/// fallback scans never thrash-evict earlier pages' cooldowns.
const MAX_DIVERGENT_PULL_COOLDOWNS: usize = MAX_RECONCILE_WANTED_KEYS * 4;

/// Maximum number of key-specific overflow `(peer, placement_key)` divergent-pull cooldowns
/// tracked when `divergent_pulls` is saturated (one full 512-key fallback page), so a 5th
/// divergent page or a second peer's keys are still throttled while missing keys pull immediately.
const MAX_OVERFLOW_DIVERGENT_PULL_COOLDOWNS: usize = MAX_RECONCILE_WANTED_KEYS;

/// Maximum number of `(peer, placement_key)` push cooldowns tracked simultaneously in the
/// scan-resistant primary table.
const MAX_PEER_ENTRY_PUSH_COOLDOWNS: usize = MAX_RECONCILE_WANTED_KEYS * 4;

/// Maximum number of key-specific overflow `(peer, placement_key)` push cooldowns tracked when
/// `peer_entry_pushes` is saturated, ensuring hot keys introduced after saturation break
/// reverse-repair ping-pong without ever suppressing unsent placements for that peer.
const MAX_OVERFLOW_ENTRY_PUSH_COOLDOWNS: usize = 256;

/// Maximum number of concurrent provisional detached pushes retained per `(peer, placement_key)`.
const MAX_PROVISIONAL_PUSHES_PER_KEY: usize = 4;

/// Maximum number of provisional reverse-repair dominance witnesses tracked simultaneously.
const MAX_PROVISIONAL_DOMINATED: usize = 256;

/// Maximum number of per-peer topology-epoch counters tracked simultaneously.
const MAX_PEER_TOPOLOGY_EPOCHS: usize = 512;

/// Global monotonic allocator for per-send cooldown admission tokens (never reused across pages).
static NEXT_SEND_ADMISSION_ID: AtomicU64 = AtomicU64::new(1);

/// Atomic lifecycle state of a single detached cooldown-tracked outbound send.
///
/// Allocated only by sends that arm provisional cooldowns or dominance witnesses, so unrelated
/// protocol traffic pays zero lock or scan cost in `AdmissionWatcher`, reused `tx_id`s never
/// collide across pages, and cancellation/admission evidence stays live as long as the caller
/// holds its `Arc<SendAdmissionToken>`.
#[derive(Debug)]
pub(crate) struct SendAdmissionToken {
    /// Globally unique per-send identity (non-zero, never reused).
    id: u64,
    /// `0` = pending, `1` = admitted (succeeded), `2` = cancelled/failed.
    state: AtomicU8,
}

impl SendAdmissionToken {
    /// Pending admission state.
    const PENDING: u8 = 0;
    /// Admitted (succeeded) state.
    const ADMITTED: u8 = 1;
    /// Cancelled or failed state.
    const CANCELLED: u8 = 2;

    /// Allocate a fresh pending admission token for one outbound detached send.
    pub(crate) fn new() -> Self {
        Self {
            id: NEXT_SEND_ADMISSION_ID.fetch_add(1, Ordering::Relaxed),
            state: AtomicU8::new(Self::PENDING),
        }
    }

    /// Return this send's unique identity.
    pub(super) const fn id(&self) -> u64 {
        self.id
    }

    /// Mark this send as admitted (first frame accepted by transport).
    pub(super) fn mark_admitted(&self) {
        self.state.store(Self::ADMITTED, Ordering::Release);
    }

    /// Mark this send as cancelled or dropped before admission.
    pub(super) fn mark_cancelled(&self) {
        self.state.store(Self::CANCELLED, Ordering::Release);
    }

    /// Return whether this send has already been admitted.
    pub(super) fn is_admitted(&self) -> bool {
        self.state.load(Ordering::Acquire) == Self::ADMITTED
    }

    /// Return whether this send has already been cancelled or dropped.
    pub(super) fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == Self::CANCELLED
    }
}

/// Non-allocating pre-admission observation of a peer's topology epoch.
///
/// Captures either the peer's active epoch (unaffected by unrelated peer churn) or the global
/// membership generation when the peer has no allocated epoch yet, so `commit_admitted_peer_epoch`
/// can detect any intervening transition without retaining slots for departing peers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PeerEpochObservation {
    /// Peer already had an active topology epoch.
    Active(u64),
    /// Peer had no allocated epoch at `membership_gen`.
    Absent {
        /// Global count of `bump_peer_epoch` invalidations observed when the peer was absent.
        membership_gen: u64,
    },
}

/// Clock sample passed from [`PeerRing`] into [`ReconcileCooldowns`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct CooldownSample {
    /// Fenced read-epoch timestamp in milliseconds.
    pub(crate) now_ms: u128,
    /// Whether backward steps may rebase `ElapsedClock` (true only for non-monotonic test clocks).
    pub(crate) allow_rollback_rebase: bool,
}

/// Monotonic elapsed-time projection over caller-supplied millisecond readings (`u128`).
///
/// Forward steps advance the projected clock by the exact elapsed delta; backward steps
/// (wall-clock rollbacks) reset the raw reference without moving the projected clock backward or
/// freezing it until wall time catches up, so a 180 s cooldown still expires 180 s after a
/// 1-hour rollback.
#[derive(Clone, Copy, Debug, Default)]
struct ElapsedClock {
    /// Most recent raw reading observed.
    last_raw_ms: Option<u128>,
    /// Monotonically non-decreasing elapsed projection in milliseconds.
    monotonic_ms: u128,
}

impl ElapsedClock {
    /// Advance the projected clock using `sample` and return the current monotonic reading.
    ///
    /// When `sample.allow_rollback_rebase` is `false` (OS-monotonic production clock), an older
    /// `now_ms` is a stale out-of-order snapshot and must NOT rebase `last_raw_ms` (otherwise the
    /// next fresh reading would double-count elapsed time). When `true` (injected `ManualClock`
    /// in tests), a backward step rebases `last_raw_ms` so cooldowns still expire after rollback.
    fn advance(&mut self, sample: CooldownSample) -> u128 {
        match self.last_raw_ms {
            None => {
                self.last_raw_ms = Some(sample.now_ms);
                self.monotonic_ms = sample.now_ms;
            }
            Some(prev) => {
                if sample.now_ms > prev {
                    self.monotonic_ms = self.monotonic_ms.saturating_add(sample.now_ms - prev);
                    self.last_raw_ms = Some(sample.now_ms);
                } else if sample.allow_rollback_rebase {
                    self.last_raw_ms = Some(sample.now_ms);
                }
            }
        }
        self.monotonic_ms
    }
}

/// Return whether `sent_at_ms` is within `cooldown_ms` at `now_ms`.
const fn is_within_cooldown(sent_at_ms: u128, now_ms: u128, cooldown_ms: u128) -> bool {
    now_ms >= sent_at_ms && now_ms.saturating_sub(sent_at_ms) < cooldown_ms
}

/// Return whether `sent_at_ms` should survive pruning at `now_ms` (never evicts newer stamps).
const fn survives_prune(sent_at_ms: u128, now_ms: u128, cooldown_ms: u128) -> bool {
    sent_at_ms > now_ms || now_ms.saturating_sub(sent_at_ms) < cooldown_ms
}

/// Active cooldown state for one `(peer, placement_key)` under a single peer topology epoch.
///
/// Tracks the latest confirmed (non-revocable, `send_id: None`) send separately from provisional
/// detached sends (`send_id: Some(..)`) so cancelling a later overlapping send never erases an
/// earlier confirmed or still-active provisional cooldown.
#[derive(Clone, Debug, Eq, PartialEq)]
struct CooldownEntry {
    /// Globally unique peer topology epoch for all timestamps in this entry.
    owner_epoch: u64,
    /// Latest confirmed (non-revocable) send timestamp (ms), if any.
    confirmed_at_ms: Option<u128>,
    /// Active provisional detached sends `(sent_at_ms, send_id)`.
    provisional: Vec<(u128, u64)>,
}

impl CooldownEntry {
    /// Create a new cooldown entry with a single confirmed or provisional stamp.
    fn new(now_ms: u128, owner_epoch: u64, send_id: Option<u64>) -> Self {
        let mut entry = Self {
            owner_epoch,
            confirmed_at_ms: None,
            provisional: Vec::new(),
        };
        entry.record(now_ms, owner_epoch, send_id);
        entry
    }

    /// Return whether any confirmed or provisional stamp in this entry is active at `now_ms`.
    fn is_active(&self, now_ms: u128, current_owner_epoch: u64, cooldown_ms: u128) -> bool {
        self.owner_epoch == current_owner_epoch
            && (self
                .confirmed_at_ms
                .is_some_and(|ts| is_within_cooldown(ts, now_ms, cooldown_ms))
                || self
                    .provisional
                    .iter()
                    .any(|&(ts, _)| is_within_cooldown(ts, now_ms, cooldown_ms)))
    }

    /// Drop expired timestamps and return `true` if any active stamp remains.
    fn prune(&mut self, now_ms: u128, cooldown_ms: u128) -> bool {
        if self
            .confirmed_at_ms
            .is_some_and(|ts| !survives_prune(ts, now_ms, cooldown_ms))
        {
            self.confirmed_at_ms = None;
        }
        self.provisional
            .retain(|&(ts, _)| survives_prune(ts, now_ms, cooldown_ms));
        self.confirmed_at_ms.is_some() || !self.provisional.is_empty()
    }

    /// Revoke only provisional stamps matching `send_id`, returning `true` if any stamp remains.
    fn revoke_send(&mut self, send_id: u64) -> bool {
        self.provisional.retain(|&(_, id)| id != send_id);
        self.confirmed_at_ms.is_some() || !self.provisional.is_empty()
    }

    /// Promote any provisional stamp matching `send_id` into the confirmed (non-revocable) stamp,
    /// using `fallback_sent_at_ms` when `send_id` had been evicted from `provisional` by >4
    /// overlapping detached sends for the same key.
    fn confirm_send_at(&mut self, send_id: u64, fallback_sent_at_ms: u128, owner_epoch: u64) {
        if self.owner_epoch != owner_epoch {
            return;
        }
        let mut promoted = Some(fallback_sent_at_ms);
        self.provisional.retain(|&(ts, id)| {
            if id == send_id {
                promoted = Some(promoted.map_or(ts, |prev: u128| prev.max(ts)));
                false
            } else {
                true
            }
        });
        if let Some(ts) = promoted {
            self.confirmed_at_ms = Some(self.confirmed_at_ms.map_or(ts, |prev| prev.max(ts)));
        }
    }

    /// Record a confirmed (`send_id: None`) or provisional (`send_id: Some(..)`) send at `now_ms`.
    fn record(&mut self, now_ms: u128, owner_epoch: u64, send_id: Option<u64>) {
        if self.owner_epoch != owner_epoch {
            self.owner_epoch = owner_epoch;
            self.confirmed_at_ms = None;
            self.provisional.clear();
        }
        match send_id {
            None => {
                self.confirmed_at_ms =
                    Some(self.confirmed_at_ms.map_or(now_ms, |prev| prev.max(now_ms)));
            }
            Some(id) => {
                if let Some(existing) = self.provisional.iter_mut().find(|(_, eid)| *eid == id) {
                    existing.0 = existing.0.max(now_ms);
                    return;
                }
                if self.provisional.len() >= MAX_PROVISIONAL_PUSHES_PER_KEY {
                    if let Some((oldest_idx, _)) = self
                        .provisional
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, (ts, _))| *ts)
                    {
                        self.provisional.remove(oldest_idx);
                    }
                }
                self.provisional.push((now_ms, id));
            }
        }
    }
}

/// Provisional semilattice-dominance witness bound to every detached reverse-repair `send_id`
/// required to deliver `local_digest`, the peer's epoch, and a retry deadline; revoked if ANY
/// required batch cancels, the peer is replaced, or the retry bound elapses unconfirmed.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ProvisionalDominated {
    /// Digest of the sender's pushed entry before local join.
    remote_digest: [u8; 32],
    /// Digest of the locally joined entry.
    local_digest: [u8; 32],
    /// Globally unique peer topology epoch captured before reverse dispatch.
    owner_epoch: u64,
    /// Monotonic elapsed-clock timestamp (ms) when this provisional witness was recorded.
    recorded_at_ms: u128,
    /// Every detached reverse `EntrySync::Push` send identity required to deliver this entry.
    send_ids: Vec<u64>,
}

/// Indexed metadata for one pending detached send so `confirm_admitted_send` can promote its
/// cooldown timestamp even if >4 overlapping sends evicted its provisional slot.
#[derive(Clone, Debug)]
struct IndexedProvisionalSend {
    /// Monotonic elapsed-clock timestamp (ms) when the send was recorded.
    sent_at_ms: u128,
    /// Globally unique peer topology epoch captured before dispatch.
    owner_epoch: u64,
    /// All `(peer, placement_key)` entries armed by this send.
    keys: Vec<(Did, Did)>,
}

/// Two-tier bounded cooldown table keyed by `(peer, placement_key)`.
///
/// - Primary tier (`PRIMARY_CAP`): scan-resistant (prunes expired entries lazily only when an
///   absent key needs space; never evicts active entries so multi-page scans cannot thrash-evict).
/// - Overflow tier (`OVERFLOW_CAP`): key-specific O(1) FIFO fallback used when the primary tier
///   is saturated with active entries, ensuring newly introduced overflow keys are still throttled
///   without ever suppressing unrelated unsent keys.
/// - `pending_index`: maps in-flight detached `send_id` -> `(sent_at_ms, owner_epoch, keys)` for
///   O(batch_size) admission confirmation and cancellation revocation.
#[derive(Debug)]
struct TwoTierCooldownTable<
    const PRIMARY_CAP: usize,
    const OVERFLOW_CAP: usize,
    const COOLDOWN_MS: u128,
> {
    /// Scan-resistant primary cooldown map.
    primary: BTreeMap<(Did, Did), CooldownEntry>,
    /// Key-specific FIFO overflow cooldown map used when `primary` is saturated.
    overflow: BTreeMap<(Did, Did), CooldownEntry>,
    /// Insertion-order queue bounding `overflow` in O(1).
    overflow_order: VecDeque<(Did, Did)>,
    /// Index from pending detached `send_id` to its recorded cooldown keys and timestamp.
    pending_index: BTreeMap<u64, IndexedProvisionalSend>,
}

impl<const PRIMARY_CAP: usize, const OVERFLOW_CAP: usize, const COOLDOWN_MS: u128> Default
    for TwoTierCooldownTable<PRIMARY_CAP, OVERFLOW_CAP, COOLDOWN_MS>
{
    fn default() -> Self {
        Self {
            primary: BTreeMap::new(),
            overflow: BTreeMap::new(),
            overflow_order: VecDeque::new(),
            pending_index: BTreeMap::new(),
        }
    }
}

impl<const PRIMARY_CAP: usize, const OVERFLOW_CAP: usize, const COOLDOWN_MS: u128>
    TwoTierCooldownTable<PRIMARY_CAP, OVERFLOW_CAP, COOLDOWN_MS>
{
    /// Remove all entries belonging to any peer in `peers` in a single pass per tier.
    fn clear_peers(&mut self, peers: &BTreeSet<Did>) {
        if !self.primary.is_empty() {
            self.primary.retain(|&(p, _), _| !peers.contains(&p));
        }
        if !self.overflow.is_empty() {
            let before = self.overflow.len();
            self.overflow.retain(|&(p, _), _| !peers.contains(&p));
            if self.overflow.len() != before {
                self.overflow_order.retain(|&(p, _)| !peers.contains(&p));
            }
        }
    }

    /// Insert into the overflow tier with O(1) FIFO eviction at `OVERFLOW_CAP`.
    fn insert_overflow(&mut self, key: (Did, Did), entry: CooldownEntry) {
        while self.overflow.len() >= OVERFLOW_CAP {
            let Some(oldest) = self.overflow_order.pop_front() else {
                break;
            };
            self.overflow.remove(&oldest);
        }
        self.overflow_order.push_back(key);
        self.overflow.insert(key, entry);
    }

    /// Return whether `(peer, key)` has an active cooldown at `now_ms` for `current_epoch`.
    fn is_active(&self, peer: Did, key: Did, now_ms: u128, current_epoch: u64) -> bool {
        let map_key = (peer, key);
        if let Some(entry) = self.primary.get(&map_key) {
            return entry.is_active(now_ms, current_epoch, COOLDOWN_MS);
        }
        self.overflow
            .get(&map_key)
            .is_some_and(|entry| entry.is_active(now_ms, current_epoch, COOLDOWN_MS))
    }

    /// Record a batch of keys for `peer` at `now_ms`, updating existing keys in O(log N) and
    /// deferring global expiry pruning until an absent key actually needs primary capacity.
    fn record_batch(
        &mut self,
        peer: Did,
        keys: &[Did],
        now_ms: u128,
        owner_epoch: u64,
        send_id: Option<u64>,
    ) {
        let mut pruned = false;
        let mut indexed_keys = send_id.map(|_| Vec::with_capacity(keys.len()));
        for &placement_key in keys {
            let key = (peer, placement_key);
            if let Some(existing) = self.primary.get_mut(&key) {
                existing.prune(now_ms, COOLDOWN_MS);
                existing.record(now_ms, owner_epoch, send_id);
            } else if let Some(existing) = self.overflow.get_mut(&key) {
                existing.prune(now_ms, COOLDOWN_MS);
                existing.record(now_ms, owner_epoch, send_id);
            } else {
                if self.primary.len() >= PRIMARY_CAP && !pruned {
                    self.primary
                        .retain(|_, entry| entry.prune(now_ms, COOLDOWN_MS));
                    pruned = true;
                }
                let entry = CooldownEntry::new(now_ms, owner_epoch, send_id);
                if self.primary.len() < PRIMARY_CAP {
                    self.primary.insert(key, entry);
                } else {
                    self.insert_overflow(key, entry);
                }
            }
            if let Some(ref mut list) = indexed_keys {
                list.push(key);
            }
        }
        if let (Some(id), Some(list)) = (send_id, indexed_keys) {
            if !list.is_empty() {
                self.pending_index
                    .entry(id)
                    .and_modify(|existing| existing.keys.extend(list.iter().copied()))
                    .or_insert(IndexedProvisionalSend {
                        sent_at_ms: now_ms,
                        owner_epoch,
                        keys: list,
                    });
            }
        }
    }

    /// Revoke all provisional stamps tagged with `send_id` in O(batch_size).
    fn revoke_send(&mut self, send_id: u64) {
        let Some(indexed) = self.pending_index.remove(&send_id) else {
            return;
        };
        let mut removed_overflow = false;
        for key in indexed.keys {
            if let Some(entry) = self.primary.get_mut(&key) {
                if !entry.revoke_send(send_id) {
                    self.primary.remove(&key);
                }
            } else if let Some(entry) = self.overflow.get_mut(&key) {
                if !entry.revoke_send(send_id) {
                    self.overflow.remove(&key);
                    removed_overflow = true;
                }
            }
        }
        if removed_overflow {
            self.overflow_order
                .retain(|key| self.overflow.contains_key(key));
        }
    }

    /// Promote all provisional stamps tagged with `send_id` to confirmed, even if >4 overlapping
    /// sends evicted `send_id` from a key's provisional list.
    fn confirm_send(
        &mut self,
        send_id: u64,
        now_ms: u128,
        active_epoch: impl Fn(Did) -> Option<u64>,
    ) {
        let Some(indexed) = self.pending_index.remove(&send_id) else {
            return;
        };
        for key in indexed.keys {
            if active_epoch(key.0) != Some(indexed.owner_epoch) {
                continue;
            }
            if let Some(entry) = self.primary.get_mut(&key) {
                entry.confirm_send_at(send_id, indexed.sent_at_ms, indexed.owner_epoch);
            } else if let Some(entry) = self.overflow.get_mut(&key) {
                entry.confirm_send_at(send_id, indexed.sent_at_ms, indexed.owner_epoch);
            } else if survives_prune(indexed.sent_at_ms, now_ms, COOLDOWN_MS) {
                let confirmed = CooldownEntry::new(indexed.sent_at_ms, indexed.owner_epoch, None);
                if self.primary.len() < PRIMARY_CAP {
                    self.primary.insert(key, confirmed);
                } else {
                    self.insert_overflow(key, confirmed);
                }
            }
        }
    }
}

/// Bounded per-peer reconciliation cooldowns, provisional dominance witnesses, and globally
/// monotonic peer topology-epoch counters.
#[derive(Debug, Default)]
pub(super) struct ReconcileCooldowns {
    /// Active divergent `AffineStorage` pull cooldowns (primary + key-specific overflow).
    divergent_pulls: TwoTierCooldownTable<
        MAX_DIVERGENT_PULL_COOLDOWNS,
        MAX_OVERFLOW_DIVERGENT_PULL_COOLDOWNS,
        AFFINE_DIVERGENT_PULL_COOLDOWN_MS,
    >,
    /// Active additive data-entry push cooldowns (primary + key-specific overflow).
    peer_entry_pushes: TwoTierCooldownTable<
        MAX_PEER_ENTRY_PUSH_COOLDOWNS,
        MAX_OVERFLOW_ENTRY_PUSH_COOLDOWNS,
        PEER_ENTRY_PUSH_COOLDOWN_MS,
    >,
    /// Provisional reverse-repair dominance witnesses keyed by `(peer, placement_key)`.
    provisional_dominated: BTreeMap<(Did, Did), ProvisionalDominated>,
    /// Insertion-order queue bounding `provisional_dominated` at [`MAX_PROVISIONAL_DOMINATED`].
    provisional_dominated_order: VecDeque<(Did, Did)>,
    /// Globally monotonic allocator for non-zero peer topology epochs (never reused after eviction).
    next_peer_epoch: u64,
    /// Monotonic counter incremented on every `bump_peer_epoch` invalidation so absent-peer
    /// observations detect intervening membership transitions without retaining departed peers.
    membership_gen: u64,
    /// Current non-zero topology epoch per peer, allocated on first observation and bumped on
    /// real membership transitions (join/remove/acted leave).
    peer_epochs: BTreeMap<Did, u64>,
    /// Insertion-order queue bounding `peer_epochs` at [`MAX_PEER_TOPOLOGY_EPOCHS`].
    peer_epoch_order: VecDeque<Did>,
    /// Elapsed-time monotonic projection shared by all reconcile/push cooldowns and dominance expiry.
    elapsed_clock: ElapsedClock,
}

impl ReconcileCooldowns {
    /// Allocate a fresh globally unique non-zero epoch for `peer`, evicting the oldest peer if at cap.
    fn insert_fresh_peer_epoch(&mut self, peer: Did) -> u64 {
        self.next_peer_epoch = self.next_peer_epoch.saturating_add(1);
        let next = self.next_peer_epoch;
        if self.peer_epochs.remove(&peer).is_some() {
            self.peer_epoch_order.retain(|existing| existing != &peer);
        }
        while self.peer_epochs.len() >= MAX_PEER_TOPOLOGY_EPOCHS {
            let Some(oldest) = self.peer_epoch_order.pop_front() else {
                break;
            };
            self.peer_epochs.remove(&oldest);
            self.clear_peers_state(&BTreeSet::from([oldest]));
        }
        self.peer_epoch_order.push_back(peer);
        self.peer_epochs.insert(peer, next);
        next
    }

    /// Return the current non-zero topology epoch for `peer`, allocating a fresh unique epoch if
    /// `peer` has not been observed (or was evicted), so evicted epochs can never be reused.
    pub(super) fn peer_topology_epoch(&mut self, peer: Did) -> u64 {
        if let Some(&epoch) = self.peer_epochs.get(&peer) {
            return epoch;
        }
        self.insert_fresh_peer_epoch(peer)
    }

    /// Return `peer`'s currently active epoch if present, without allocating on eviction.
    pub(super) fn active_peer_epoch(&self, peer: Did) -> Option<u64> {
        self.peer_epochs.get(&peer).copied()
    }

    /// Non-allocating observation of `peer`'s current epoch (or `membership_gen` if absent).
    pub(super) fn observe_peer_epoch(&self, peer: Did) -> PeerEpochObservation {
        match self.active_peer_epoch(peer) {
            Some(epoch) => PeerEpochObservation::Active(epoch),
            None => PeerEpochObservation::Absent {
                membership_gen: self.membership_gen,
            },
        }
    }

    /// Commit an admitted peer's epoch iff `observation` is still valid; returns `None` if an
    /// intervening membership transition invalidated the observation.
    pub(super) fn commit_observed_peer_epoch(
        &mut self,
        peer: Did,
        observation: PeerEpochObservation,
    ) -> Option<u64> {
        match observation {
            PeerEpochObservation::Active(expected) => {
                (self.active_peer_epoch(peer) == Some(expected)).then_some(expected)
            }
            PeerEpochObservation::Absent { membership_gen } => {
                if self.membership_gen != membership_gen {
                    return None;
                }
                // Reuse any epoch concurrently allocated for `peer` while `membership_gen`
                // remained unchanged (no membership transition occurred).
                Some(self.peer_topology_epoch(peer))
            }
        }
    }

    /// Invalidate epochs and clear cooldowns for all `peers` in one batched pass per table,
    /// skipping table scans completely for peers that never held a retained epoch.
    pub(super) fn bump_peer_epochs(&mut self, peers: &BTreeSet<Did>) {
        if peers.is_empty() {
            return;
        }
        self.membership_gen = self.membership_gen.saturating_add(1);
        let mut had_retained = BTreeSet::new();
        for &peer in peers {
            if self.peer_epochs.remove(&peer).is_some() {
                had_retained.insert(peer);
            }
        }
        if had_retained.is_empty() {
            return;
        }
        self.peer_epoch_order
            .retain(|existing| !had_retained.contains(existing));
        self.clear_peers_state(&had_retained);
    }

    /// Drop all divergent-pull cooldowns, push cooldowns, and provisional dominance for `peers`.
    fn clear_peers_state(&mut self, peers: &BTreeSet<Did>) {
        self.divergent_pulls.clear_peers(peers);
        self.peer_entry_pushes.clear_peers(peers);
        if !self.provisional_dominated.is_empty() {
            let before = self.provisional_dominated.len();
            self.provisional_dominated
                .retain(|&(p, _), _| !peers.contains(&p));
            if self.provisional_dominated.len() != before {
                self.provisional_dominated_order
                    .retain(|&(p, _)| !peers.contains(&p));
            }
        }
    }

    /// Revoke any provisional pull cooldown, push cooldown, or dominance witness tagged with
    /// `send_id` (O(batch_size) for indexed pull/push entries).
    pub(super) fn revoke_cancelled_send(&mut self, send_id: u64) {
        self.divergent_pulls.revoke_send(send_id);
        self.peer_entry_pushes.revoke_send(send_id);
        if self
            .provisional_dominated
            .values()
            .any(|w| w.send_ids.contains(&send_id))
        {
            self.provisional_dominated
                .retain(|_, witness| !witness.send_ids.contains(&send_id));
            self.provisional_dominated_order
                .retain(|key| self.provisional_dominated.contains_key(key));
        }
    }

    /// Promote any provisional push or pull cooldown tagged with `send_id` to confirmed, even if
    /// >4 overlapping sends evicted its provisional slot, and release its pending index entries.
    pub(super) fn confirm_admitted_send(&mut self, send_id: u64) {
        let now_ms = self.elapsed_clock.monotonic_ms;
        let peer_epochs = &self.peer_epochs;
        self.peer_entry_pushes
            .confirm_send(send_id, now_ms, |p| peer_epochs.get(&p).copied());
        self.divergent_pulls
            .confirm_send(send_id, now_ms, |p| peer_epochs.get(&p).copied());
    }

    /// Record a provisional dominance witness bound to all `tokens`, `expected_owner_epoch`, and
    /// a bounded retry deadline (`PEER_ENTRY_PUSH_COOLDOWN_MS`) starting at `sample`.
    pub(super) fn record_provisional_dominated(
        &mut self,
        peer: Did,
        key: Did,
        digests: ([u8; 32], [u8; 32]),
        expected_owner_epoch: u64,
        sample: CooldownSample,
        tokens: &[std::sync::Arc<SendAdmissionToken>],
    ) {
        let (remote_digest, local_digest) = digests;
        let recorded_at_ms = self.elapsed_clock.advance(sample);
        if tokens.is_empty()
            || tokens.iter().any(|token| token.is_cancelled())
            || self.active_peer_epoch(peer) != Some(expected_owner_epoch)
        {
            return;
        }
        let send_ids: Vec<u64> = tokens.iter().map(|token| token.id()).collect();
        let map_key = (peer, key);
        if self.provisional_dominated.remove(&map_key).is_some() {
            self.provisional_dominated_order
                .retain(|existing| existing != &map_key);
        }
        while self.provisional_dominated.len() >= MAX_PROVISIONAL_DOMINATED {
            let Some(oldest) = self.provisional_dominated_order.pop_front() else {
                break;
            };
            self.provisional_dominated.remove(&oldest);
        }
        self.provisional_dominated_order.push_back(map_key);
        self.provisional_dominated
            .insert(map_key, ProvisionalDominated {
                remote_digest,
                local_digest,
                owner_epoch: expected_owner_epoch,
                recorded_at_ms,
                send_ids,
            });
    }

    /// Return whether `(peer, key, remote_digest)` has an active, unexpired provisional dominance
    /// witness matching `local_digest` and the peer's current topology epoch at `sample`.
    pub(super) fn is_provisional_dominated(
        &mut self,
        peer: Did,
        key: Did,
        remote_digest: [u8; 32],
        local_digest: [u8; 32],
        sample: CooldownSample,
    ) -> bool {
        let now_ms = self.elapsed_clock.advance(sample);
        let Some(current_epoch) = self.active_peer_epoch(peer) else {
            return false;
        };
        self.provisional_dominated
            .get(&(peer, key))
            .is_some_and(|w| {
                w.owner_epoch == current_epoch
                    && w.remote_digest == remote_digest
                    && w.local_digest == local_digest
                    && now_ms >= w.recorded_at_ms
                    && now_ms.saturating_sub(w.recorded_at_ms) < PEER_ENTRY_PUSH_COOLDOWN_MS
            })
    }

    /// Return whether a divergent pull of already-held `(peer, key)` is still in cooldown at
    /// `sample` (checking primary scan-resistant state first, then key-specific overflow).
    pub(super) fn is_divergent_pull_cooled_down(
        &mut self,
        peer: Did,
        key: Did,
        sample: CooldownSample,
    ) -> bool {
        let now_ms = self.elapsed_clock.advance(sample);
        let Some(current_epoch) = self.active_peer_epoch(peer) else {
            return false;
        };
        self.divergent_pulls
            .is_active(peer, key, now_ms, current_epoch)
    }

    /// Record that divergent pulls for already-held `(peer, keys)` were queued under `token` at
    /// `sample`, pruning expired entries lazily and falling back to key-specific FIFO overflow
    /// when the primary 2,048-key table is saturated with active entries.
    pub(super) fn record_divergent_pulls(
        &mut self,
        peer: Did,
        keys: &[Did],
        sample: CooldownSample,
        expected_owner_epoch: u64,
        token: Option<&SendAdmissionToken>,
    ) {
        let now_ms = self.elapsed_clock.advance(sample);
        if keys.is_empty()
            || token.is_some_and(SendAdmissionToken::is_cancelled)
            || self.active_peer_epoch(peer) != Some(expected_owner_epoch)
        {
            return;
        }
        let send_id = token.and_then(|t| (!t.is_admitted()).then_some(t.id()));
        self.divergent_pulls
            .record_batch(peer, keys, now_ms, expected_owner_epoch, send_id);
    }

    /// Return whether an additive data-entry push to `peer` for `placement_key` is still in
    /// cooldown at `sample` (checking primary per-key state first, then key-specific overflow).
    pub(super) fn is_peer_entry_push_cooled_down(
        &mut self,
        peer: Did,
        placement_key: Did,
        sample: CooldownSample,
    ) -> bool {
        let now_ms = self.elapsed_clock.advance(sample);
        let Some(current_epoch) = self.active_peer_epoch(peer) else {
            return false;
        };
        self.peer_entry_pushes
            .is_active(peer, placement_key, now_ms, current_epoch)
    }

    /// Record a batch of additive data-entry pushes to `peer` for `placement_keys` at `sample`.
    ///
    /// Existing keys update in O(log N) without scanning the map; global expiry pruning is
    /// deferred until an absent key actually needs capacity. If the primary table remains
    /// saturated with active entries, records the key in the key-specific FIFO overflow tier so
    /// hot keys still break ping-pong without ever suppressing unsent placements for that peer.
    pub(super) fn record_peer_entry_pushes_sent(
        &mut self,
        peer: Did,
        placement_keys: &[Did],
        sample: CooldownSample,
        expected_owner_epoch: u64,
        token: Option<&SendAdmissionToken>,
    ) {
        let now_ms = self.elapsed_clock.advance(sample);
        if placement_keys.is_empty()
            || token.is_some_and(SendAdmissionToken::is_cancelled)
            || self.active_peer_epoch(peer) != Some(expected_owner_epoch)
        {
            return;
        }
        let send_id = token.and_then(|t| (!t.is_admitted()).then_some(t.id()));
        self.peer_entry_pushes.record_batch(
            peer,
            placement_keys,
            now_ms,
            expected_owner_epoch,
            send_id,
        );
    }
}

impl PeerRing {
    /// Resolve the live cooldown clock reading and whether `ElapsedClock` may rebase on backward
    /// readings (only when an injected non-monotonic test clock is active).
    ///
    /// In production (`monotonic_read_guard == true`), `read_epoch_ms_for` already enforces an OS
    /// monotonic floor, so any backward reading is a stale pre-await snapshot and must not rebase
    /// `ElapsedClock`. For injected test clocks (`monotonic_read_guard == false`), always sample
    /// `self.clock.now_ms()` live at the bookkeeping boundary rather than trusting a potentially
    /// stale pre-await `caller_now_ms` snapshot.
    pub(crate) fn cooldown_clock_reading(&self, caller_now_ms: u128) -> CooldownSample {
        let now_ms = if self.monotonic_read_guard {
            self.read_epoch_ms_for(caller_now_ms.max(self.clock.now_ms()))
        } else {
            self.read_epoch_ms_for(self.clock.now_ms())
        };
        CooldownSample {
            now_ms,
            allow_rollback_rebase: !self.monotonic_read_guard,
        }
    }

    /// Return the monotonic topology epoch counter for `peer`.
    pub(crate) fn peer_topology_epoch(&self, peer: Did) -> Result<u64> {
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .peer_topology_epoch(peer))
    }

    /// Observe `peer`'s existing topology epoch without allocating or evicting any peer.
    pub(crate) fn active_peer_topology_epoch(&self, peer: Did) -> Result<Option<u64>> {
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .active_peer_epoch(peer))
    }

    /// Observe `peer`'s current epoch or global membership generation without allocating.
    pub(crate) fn observe_peer_topology_epoch(&self, peer: Did) -> Result<PeerEpochObservation> {
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .observe_peer_epoch(peer))
    }

    /// Commit an admitted peer's epoch iff `observation` is still valid (allocating only after
    /// admission succeeds); returns `Ok(None)` if an intervening transition invalidated it.
    pub(crate) fn commit_admitted_peer_epoch(
        &self,
        peer: Did,
        observation: PeerEpochObservation,
    ) -> Result<Option<u64>> {
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .commit_observed_peer_epoch(peer, observation))
    }

    /// Advance topology epochs and atomically clear cooldowns, provisional witnesses, and
    /// permanent dominance witnesses/reconcile sessions for all `peers` under the strict
    /// `topology -> reconcile_cooldowns -> reconcile_sessions` lock order.
    pub(super) fn bump_peer_topology_epochs(&self, peers: &BTreeSet<Did>) -> Result<()> {
        let mut cooldowns = self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        let mut sessions = self
            .reconcile_sessions
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        cooldowns.bump_peer_epochs(peers);
        for &peer in peers {
            sessions.remove_peer(peer);
        }
        Ok(())
    }

    /// Return whether a divergent pull of already-held `(peer, key)` is inside its cooldown window.
    pub(super) fn is_divergent_reconcile_pull_cooled_down(
        &self,
        peer: Did,
        key: Did,
        now_ms: u128,
    ) -> Result<bool> {
        let sample = self.cooldown_clock_reading(now_ms);
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .is_divergent_pull_cooled_down(peer, key, sample))
    }

    /// Record that divergent pulls for already-held `(peer, keys)` were queued under `token` at
    /// `fenced_now_ms`, skipping if `expected_owner_epoch` is stale or `token` cancelled.
    pub(crate) fn record_divergent_reconcile_pulls(
        &self,
        peer: Did,
        keys: &[Did],
        fenced_now_ms: u128,
        expected_owner_epoch: u64,
        token: Option<&SendAdmissionToken>,
    ) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let sample = self.cooldown_clock_reading(fenced_now_ms);
        self.reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .record_divergent_pulls(peer, keys, sample, expected_owner_epoch, token);
        Ok(())
    }

    /// Return whether an additive data-entry push to `peer` for `placement_key` is in cooldown
    /// under the monotonic fenced read clock.
    pub(crate) fn is_peer_entry_push_cooled_down(
        &self,
        peer: Did,
        placement_key: Did,
        now_ms: u128,
    ) -> Result<bool> {
        let sample = self.cooldown_clock_reading(now_ms);
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .is_peer_entry_push_cooled_down(peer, placement_key, sample))
    }

    /// Record a batch of additive data-entry pushes to `peer` for `placement_keys` under a single
    /// cooldown lock and monotonic fenced read clock if `expected_owner_epoch` is still current
    /// and `token` has not cancelled.
    pub(crate) fn record_peer_entry_pushes_sent(
        &self,
        peer: Did,
        placement_keys: &[Did],
        now_ms: u128,
        expected_owner_epoch: u64,
        token: Option<&SendAdmissionToken>,
    ) -> Result<()> {
        if placement_keys.is_empty() {
            return Ok(());
        }
        let sample = self.cooldown_clock_reading(now_ms);
        self.reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .record_peer_entry_pushes_sent(
                peer,
                placement_keys,
                sample,
                expected_owner_epoch,
                token,
            );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Multi-page divergent fallback (two full 512-key pages = 1,024 keys) and scans exceeding
    /// the table cap must never thrash-evict earlier pages' active cooldowns across passes.
    #[test]
    fn test_multipage_divergent_pull_cooldowns_resist_scan_eviction() {
        let mut cooldowns = ReconcileCooldowns::default();
        let peer = Did::from(42u32);
        let epoch = cooldowns.peer_topology_epoch(peer);
        let page1: Vec<Did> = (1..=512u32).map(Did::from).collect();
        let page2: Vec<Did> = (513..=1024u32).map(Did::from).collect();
        let overflow_page: Vec<Did> = (1025..=3072u32).map(Did::from).collect();

        let t0 = CooldownSample {
            now_ms: 1_000_000,
            allow_rollback_rebase: false,
        };
        cooldowns.record_divergent_pulls(peer, &page1, t0, epoch, None);
        cooldowns.record_divergent_pulls(peer, &page2, t0, epoch, None);

        // On the next stabilization pass (15 s later), BOTH page 1 and page 2 stay cooled down.
        let t1 = CooldownSample {
            now_ms: 1_015_000,
            allow_rollback_rebase: false,
        };
        assert!(page1
            .iter()
            .all(|&k| cooldowns.is_divergent_pull_cooled_down(peer, k, t1)));
        assert!(page2
            .iter()
            .all(|&k| cooldowns.is_divergent_pull_cooled_down(peer, k, t1)));

        // Even a burst exceeding the 2,048-entry primary cap cannot evict active page 1/page 2
        // entries, AND a 5th divergent page (512 keys) is still throttled via key-specific overflow.
        let page3_4: Vec<Did> = (1025..=2048u32).map(Did::from).collect();
        let page5: Vec<Did> = (2049..=2560u32).map(Did::from).collect();
        cooldowns.record_divergent_pulls(peer, &page3_4, t1, epoch, None);
        cooldowns.record_divergent_pulls(peer, &page5, t1, epoch, None);
        assert!(page1
            .iter()
            .all(|&k| cooldowns.is_divergent_pull_cooled_down(peer, k, t1)));
        assert!(page2
            .iter()
            .all(|&k| cooldowns.is_divergent_pull_cooled_down(peer, k, t1)));
        assert!(page5
            .iter()
            .all(|&k| cooldowns.is_divergent_pull_cooled_down(peer, k, t1)));

        // Unrelated membership churn of >512 departing peers must NOT evict `peer`'s active epoch.
        for churn in 10_000..10_600u32 {
            cooldowns.bump_peer_epochs(&BTreeSet::from([Did::from(churn)]));
        }
        assert!(cooldowns.is_divergent_pull_cooled_down(peer, page1[0], t1));

        // After 180 s, expired entries prune cleanly and new pages can be admitted.
        let t2 = CooldownSample {
            now_ms: 1_200_000,
            allow_rollback_rebase: false,
        };
        assert!(!cooldowns.is_divergent_pull_cooled_down(peer, page1[0], t2));
        cooldowns.record_divergent_pulls(peer, &overflow_page[..512], t2, epoch, None);
        assert!(cooldowns.is_divergent_pull_cooled_down(peer, overflow_page[0], t2));
    }

    /// A hot key pushed after `peer_entry_pushes` is saturated at capacity must still be
    /// throttled via per-peer overflow cooldown, and revoking/expiring it must work cleanly.
    #[test]
    fn test_push_cooldown_throttles_hot_key_after_table_saturation() {
        let mut cooldowns = ReconcileCooldowns::default();
        let peer = Did::from(7u32);
        let epoch = cooldowns.peer_topology_epoch(peer);
        let saturated_keys: Vec<Did> = (1..=(MAX_PEER_ENTRY_PUSH_COOLDOWNS as u32))
            .map(Did::from)
            .collect();
        let hot_overflow_key = Did::from(999_999u32);
        let unsent_overflow_key = Did::from(888_888u32);

        let t0 = CooldownSample {
            now_ms: 5_000_000,
            allow_rollback_rebase: false,
        };
        cooldowns.record_peer_entry_pushes_sent(peer, &saturated_keys, t0, epoch, None);
        assert!(!cooldowns.is_peer_entry_push_cooled_down(peer, hot_overflow_key, t0));

        // Pushing the overflow key arms key-specific overflow throttling without starving other
        // unsent placements for the same peer.
        let token = SendAdmissionToken::new();
        cooldowns.record_peer_entry_pushes_sent(peer, &[hot_overflow_key], t0, epoch, Some(&token));
        assert!(cooldowns.is_peer_entry_push_cooled_down(peer, hot_overflow_key, t0));
        assert!(!cooldowns.is_peer_entry_push_cooled_down(peer, unsent_overflow_key, t0));

        // Cancelling that send revokes the overflow cooldown immediately.
        token.mark_cancelled();
        cooldowns.revoke_cancelled_send(token.id());
        assert!(!cooldowns.is_peer_entry_push_cooled_down(peer, hot_overflow_key, t0));

        // A confirmed overflow push stays active for 180 s and expires cleanly afterward.
        let token2 = SendAdmissionToken::new();
        cooldowns.record_peer_entry_pushes_sent(
            peer,
            &[hot_overflow_key],
            t0,
            epoch,
            Some(&token2),
        );
        token2.mark_admitted();
        cooldowns.confirm_admitted_send(token2.id());
        let t1 = CooldownSample {
            now_ms: 5_015_000,
            allow_rollback_rebase: false,
        };
        assert!(cooldowns.is_peer_entry_push_cooled_down(peer, hot_overflow_key, t1));
        let t2 = CooldownSample {
            now_ms: 5_200_000,
            allow_rollback_rebase: false,
        };
        assert!(!cooldowns.is_peer_entry_push_cooled_down(peer, hot_overflow_key, t2));
    }
}
