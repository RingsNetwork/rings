#![deny(missing_docs)]

//! Generic two-tier cooldown table, elapsed-time clock, and per-send admission lifecycle token
//! shared by [`super::reconcile_cooldowns`].

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

use crate::dht::Did;

/// Maximum concurrent provisional detached sends retained per `(peer, placement_key)`.
const MAX_PROVISIONAL_SENDS_PER_KEY: usize = 4;

/// Global monotonic allocator for per-send cooldown admission tokens (never reused across pages).
static NEXT_SEND_ADMISSION_ID: AtomicU64 = AtomicU64::new(1);

/// Compact stack-allocated fence of 1 or 2 `(peer, topology_epoch)` pairs (e.g., physical owner
/// plus forwarding bridge hop for bridged tracked repairs, or a single peer for direct/reconcile
/// sends).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PeerEpochFence {
    /// Primary fenced `(peer, epoch)` (owner, sender, or requester).
    pub(crate) primary: (Did, u64),
    /// Optional secondary fenced `(peer, epoch)` (distinct forwarding bridge hop).
    pub(crate) secondary: Option<(Did, u64)>,
}

impl PeerEpochFence {
    /// Fence a single `(peer, epoch)`.
    pub(crate) const fn single(peer: Did, epoch: u64) -> Self {
        Self {
            primary: (peer, epoch),
            secondary: None,
        }
    }

    /// Fence both a primary `(peer, epoch)` and a secondary `(other_peer, other_epoch)`.
    pub(crate) const fn pair(peer: Did, epoch: u64, other_peer: Did, other_epoch: u64) -> Self {
        Self {
            primary: (peer, epoch),
            secondary: Some((other_peer, other_epoch)),
        }
    }
}

/// Atomic lifecycle state of a single detached cooldown-tracked outbound send.
#[derive(Debug)]
pub(crate) struct SendAdmissionToken {
    /// Globally unique per-send identity (non-zero, never reused).
    id: u64,
    /// Optional peer-epoch fence enforced through async send preparation and frame admission.
    expected_peer_epoch: Option<PeerEpochFence>,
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
        Self::with_expected_peer_epoch(None)
    }

    /// Allocate a fresh pending admission token fenced to `peer`'s captured topology `epoch`.
    pub(crate) fn for_peer_epoch(peer: Did, epoch: u64) -> Self {
        Self::with_expected_peer_epoch(Some(PeerEpochFence::single(peer, epoch)))
    }

    /// Construct a pending admission token with an optional peer-epoch fence.
    fn with_expected_peer_epoch(expected_peer_epoch: Option<PeerEpochFence>) -> Self {
        Self {
            id: NEXT_SEND_ADMISSION_ID.fetch_add(1, Ordering::Relaxed),
            expected_peer_epoch,
            state: AtomicU8::new(Self::PENDING),
        }
    }

    /// Return this send's unique identity.
    pub(super) const fn id(&self) -> u64 {
        self.id
    }

    /// Return the optional peer-epoch fence bound to this send.
    pub(crate) const fn expected_peer_epoch(&self) -> Option<PeerEpochFence> {
        self.expected_peer_epoch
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
    pub(crate) fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == Self::CANCELLED
    }
}

/// Clock sample passed from [`super::PeerRing`] into [`super::reconcile_cooldowns::ReconcileCooldowns`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct CooldownSample {
    /// Fenced read-epoch timestamp in milliseconds.
    pub(crate) now_ms: u128,
    /// Whether backward steps may rebase `ElapsedClock` (true only for non-monotonic test clocks).
    pub(crate) allow_rollback_rebase: bool,
}

/// Monotonic elapsed-time projection over caller-supplied millisecond readings (`u128`).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ElapsedClock {
    /// Most recent raw reading observed.
    last_raw_ms: Option<u128>,
    /// Monotonically non-decreasing elapsed projection in milliseconds.
    pub(super) monotonic_ms: u128,
}

impl ElapsedClock {
    /// Advance the projected clock using `sample` and return the current monotonic reading.
    pub(super) fn advance(&mut self, sample: CooldownSample) -> u128 {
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
#[derive(Clone, Debug, Eq, PartialEq)]
struct CooldownEntry {
    /// Globally unique peer topology epoch for all timestamps in this entry.
    owner_epoch: u64,
    /// Active cooldown duration (ms) for this entry (may be upgraded on reconciliation).
    cooldown_ms: u128,
    /// True only while an unexpired pull recorded via `record` is still awaiting its first answer.
    awaiting_answer: bool,
    /// Latest confirmed (non-revocable) send timestamp (ms), if any.
    confirmed_at_ms: Option<u128>,
    /// Active provisional detached sends `(sent_at_ms, send_id)`.
    provisional: Vec<(u128, u64)>,
}

impl CooldownEntry {
    /// Create a new cooldown entry with a single confirmed or provisional stamp.
    fn new(now_ms: u128, owner_epoch: u64, send_id: Option<u64>, cooldown_ms: u128) -> Self {
        let mut entry = Self {
            owner_epoch,
            cooldown_ms,
            awaiting_answer: false,
            confirmed_at_ms: None,
            provisional: Vec::new(),
        };
        entry.record(now_ms, owner_epoch, send_id, cooldown_ms);
        entry
    }

    /// Return whether any confirmed or provisional stamp in this entry is active at `now_ms`.
    fn is_active(&self, now_ms: u128, current_owner_epoch: u64) -> bool {
        self.owner_epoch == current_owner_epoch
            && (self
                .confirmed_at_ms
                .is_some_and(|ts| is_within_cooldown(ts, now_ms, self.cooldown_ms))
                || self
                    .provisional
                    .iter()
                    .any(|&(ts, _)| is_within_cooldown(ts, now_ms, self.cooldown_ms)))
    }

    /// Drop expired timestamps and return `true` if any active stamp remains.
    fn prune(&mut self, now_ms: u128) -> bool {
        if self
            .confirmed_at_ms
            .is_some_and(|ts| !survives_prune(ts, now_ms, self.cooldown_ms))
        {
            self.confirmed_at_ms = None;
        }
        self.provisional
            .retain(|&(ts, _)| survives_prune(ts, now_ms, self.cooldown_ms));
        let alive = self.confirmed_at_ms.is_some() || !self.provisional.is_empty();
        if !alive {
            self.awaiting_answer = false;
        }
        alive
    }

    /// Consume an outstanding, unexpired pull and upgrade it to a confirmed stamp with at least
    /// `new_cooldown_ms` duration; ignores expired or already-confirmed entries.
    fn promote_confirmed(&mut self, now_ms: u128, owner_epoch: u64, new_cooldown_ms: u128) {
        if !self.prune(now_ms) || !self.awaiting_answer || !self.is_active(now_ms, owner_epoch) {
            return;
        }
        self.awaiting_answer = false;
        self.cooldown_ms = self.cooldown_ms.max(new_cooldown_ms);
        self.confirmed_at_ms = Some(self.confirmed_at_ms.map_or(now_ms, |prev| prev.max(now_ms)));
    }

    /// Revoke only provisional stamps matching `send_id`, returning `true` if any stamp remains.
    fn revoke_send(&mut self, send_id: u64) -> bool {
        self.provisional.retain(|&(_, id)| id != send_id);
        let alive = self.confirmed_at_ms.is_some() || !self.provisional.is_empty();
        if !alive {
            self.awaiting_answer = false;
        }
        alive
    }

    /// Promote any provisional stamp matching `send_id` into the confirmed (non-revocable) stamp,
    /// using `fallback_sent_at_ms` when `send_id` had been evicted from `provisional`.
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
    fn record(&mut self, now_ms: u128, owner_epoch: u64, send_id: Option<u64>, cooldown_ms: u128) {
        let had_active = self.confirmed_at_ms.is_some() || !self.provisional.is_empty();
        if self.owner_epoch != owner_epoch || !had_active {
            // Reset duration when starting a new epoch or after all prior stamps expired, so a
            // previously promoted 180 s entry reverts to the 30 s retry window on its next pull.
            self.owner_epoch = owner_epoch;
            self.cooldown_ms = cooldown_ms;
            self.confirmed_at_ms = None;
            self.provisional.clear();
        } else {
            self.cooldown_ms = self.cooldown_ms.max(cooldown_ms);
        }
        self.awaiting_answer = true;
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
                if self.provisional.len() >= MAX_PROVISIONAL_SENDS_PER_KEY {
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

/// Indexed metadata for one pending detached send so `confirm_send` can promote its cooldown
/// timestamp even if >4 overlapping sends evicted its provisional slot.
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
/// - Overflow tier (`OVERFLOW_CAP`): key-specific FIFO fallback reclaiming expired entries at most
///   once per batch before evicting active entries, ensuring newly introduced overflow keys are
///   still throttled without ever suppressing unrelated unsent keys.
#[derive(Debug)]
pub(super) struct TwoTierCooldownTable<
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
    pub(super) fn clear_peers(&mut self, peers: &BTreeSet<Did>) {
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
        if !self.pending_index.is_empty() {
            self.pending_index.retain(|_, indexed| {
                indexed
                    .keys
                    .first()
                    .is_none_or(|&(p, _)| !peers.contains(&p))
            });
        }
    }

    /// Insert into the overflow tier, reclaiming expired overflow entries at most once per batch
    /// (`overflow_pruned`) before evicting any active entry in FIFO order at `OVERFLOW_CAP`.
    fn insert_overflow(
        &mut self,
        key: (Did, Did),
        entry: CooldownEntry,
        now_ms: u128,
        overflow_pruned: &mut bool,
    ) {
        if self.overflow.len() >= OVERFLOW_CAP && !*overflow_pruned {
            let before = self.overflow.len();
            self.overflow.retain(|_, existing| existing.prune(now_ms));
            if self.overflow.len() != before {
                self.overflow_order
                    .retain(|k| self.overflow.contains_key(k));
            }
            *overflow_pruned = true;
        }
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
    pub(super) fn is_active(&self, peer: Did, key: Did, now_ms: u128, current_epoch: u64) -> bool {
        let map_key = (peer, key);
        if let Some(entry) = self.primary.get(&map_key) {
            return entry.is_active(now_ms, current_epoch);
        }
        self.overflow
            .get(&map_key)
            .is_some_and(|entry| entry.is_active(now_ms, current_epoch))
    }

    /// Upgrade an already-tracked `(peer, key)` cooldown to confirmed with `new_cooldown_ms`
    /// without allocating any new slot for untracked keys.
    pub(super) fn promote_confirmed(
        &mut self,
        peer: Did,
        key: Did,
        now_ms: u128,
        owner_epoch: u64,
        new_cooldown_ms: u128,
    ) {
        let map_key = (peer, key);
        if let Some(entry) = self.primary.get_mut(&map_key) {
            entry.promote_confirmed(now_ms, owner_epoch, new_cooldown_ms);
        } else if let Some(entry) = self.overflow.get_mut(&map_key) {
            entry.promote_confirmed(now_ms, owner_epoch, new_cooldown_ms);
        }
    }

    /// Record a batch of keys for `peer` at `now_ms`, updating existing keys in O(log N) and
    /// deferring global expiry pruning until an absent key actually needs capacity.
    pub(super) fn record_batch(
        &mut self,
        peer: Did,
        keys: &[Did],
        now_ms: u128,
        owner_epoch: u64,
        send_id: Option<u64>,
    ) {
        let mut primary_pruned = false;
        let mut overflow_pruned = false;
        let mut indexed_keys = send_id.map(|_| Vec::with_capacity(keys.len()));
        for &placement_key in keys {
            let key = (peer, placement_key);
            if let Some(existing) = self.primary.get_mut(&key) {
                existing.prune(now_ms);
                existing.record(now_ms, owner_epoch, send_id, COOLDOWN_MS);
            } else if let Some(existing) = self.overflow.get_mut(&key) {
                existing.prune(now_ms);
                existing.record(now_ms, owner_epoch, send_id, COOLDOWN_MS);
            } else {
                if self.primary.len() >= PRIMARY_CAP && !primary_pruned {
                    self.primary.retain(|_, entry| entry.prune(now_ms));
                    primary_pruned = true;
                }
                let entry = CooldownEntry::new(now_ms, owner_epoch, send_id, COOLDOWN_MS);
                if self.primary.len() < PRIMARY_CAP {
                    self.primary.insert(key, entry);
                } else {
                    self.insert_overflow(key, entry, now_ms, &mut overflow_pruned);
                }
            }
            if let Some(ref mut list) = indexed_keys {
                list.push(key);
            }
        }
        if let (Some(id), Some(list)) = (send_id, indexed_keys) {
            if !list.is_empty() {
                // `send_id` is globally monotonic and `sent_at_ms` is monotonically non-decreasing,
                // so popping expired entries from the front is O(1) amortized (no full-map scan).
                while let Some((&oldest_id, oldest)) = self.pending_index.first_key_value() {
                    if survives_prune(oldest.sent_at_ms, now_ms, COOLDOWN_MS) {
                        break;
                    }
                    self.pending_index.remove(&oldest_id);
                }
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
    pub(super) fn revoke_send(&mut self, send_id: u64) {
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
    pub(super) fn confirm_send(
        &mut self,
        send_id: u64,
        now_ms: u128,
        active_epoch: impl Fn(Did) -> Option<u64>,
    ) {
        let Some(indexed) = self.pending_index.remove(&send_id) else {
            return;
        };
        let mut overflow_pruned = false;
        for key in indexed.keys {
            if active_epoch(key.0) != Some(indexed.owner_epoch) {
                continue;
            }
            if let Some(entry) = self.primary.get_mut(&key) {
                entry.confirm_send_at(send_id, indexed.sent_at_ms, indexed.owner_epoch);
            } else if let Some(entry) = self.overflow.get_mut(&key) {
                entry.confirm_send_at(send_id, indexed.sent_at_ms, indexed.owner_epoch);
            } else if survives_prune(indexed.sent_at_ms, now_ms, COOLDOWN_MS) {
                let confirmed =
                    CooldownEntry::new(indexed.sent_at_ms, indexed.owner_epoch, None, COOLDOWN_MS);
                if self.primary.len() < PRIMARY_CAP {
                    self.primary.insert(key, confirmed);
                } else {
                    self.insert_overflow(key, confirmed, now_ms, &mut overflow_pruned);
                }
            }
        }
    }
}
