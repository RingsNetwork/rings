#![deny(missing_docs)]

//! Bounded cooldown, push-throttle, provisional dominance, and per-peer topology-epoch state for
//! `AffineStorage` reconciliation and storage repair.
//!
//! Kept separate from `reconcile_model` so session/cooldown bookkeeping stays modular and within
//! the CI file-size gate.

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

use crate::dht::reconcile::MAX_RECONCILE_WANTED_KEYS;
use crate::dht::Did;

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
/// Sized to at least one full [`MAX_RECONCILE_WANTED_KEYS`] fallback batch so a single divergent
/// request never evicts its own earlier cooldown stamps.
const MAX_DIVERGENT_PULL_COOLDOWNS: usize = MAX_RECONCILE_WANTED_KEYS;

/// Maximum number of `(peer, placement_key)` push cooldowns tracked simultaneously.
const MAX_PEER_ENTRY_PUSH_COOLDOWNS: usize = 512;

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

/// Recorded divergent-pull cooldown stamp, optionally linked to a detached send identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DivergentPullStamp {
    /// Monotonic elapsed-clock timestamp (ms) when the divergent pull was emitted.
    pulled_at_ms: u128,
    /// Globally unique peer topology epoch captured after peer classification.
    owner_epoch: u64,
    /// Per-send admission token identity of the outbound `ReconcileRequest`, if pending admission.
    send_id: Option<u64>,
}

/// Return whether `sent_at_ms` is within the active push cooldown window at `now_ms`.
const fn is_within_push_cooldown(sent_at_ms: u128, now_ms: u128) -> bool {
    now_ms >= sent_at_ms && now_ms.saturating_sub(sent_at_ms) < PEER_ENTRY_PUSH_COOLDOWN_MS
}

/// Return whether `sent_at_ms` should survive pruning at `now_ms` (never evicts newer stamps).
const fn survives_push_prune(sent_at_ms: u128, now_ms: u128) -> bool {
    sent_at_ms > now_ms || now_ms.saturating_sub(sent_at_ms) < PEER_ENTRY_PUSH_COOLDOWN_MS
}

/// Active push cooldown state for one `(peer, placement_key)` under a single peer topology epoch.
///
/// Tracks the latest confirmed (non-revocable, `send_id: None`) push separately from provisional
/// detached sends (`send_id: Some(..)`) so cancelling a later detached send never erases an earlier
/// confirmed or still-active provisional cooldown.
#[derive(Clone, Debug, Eq, PartialEq)]
struct PeerPushEntry {
    /// Globally unique peer topology epoch for all timestamps in this entry.
    owner_epoch: u64,
    /// Latest confirmed (non-revocable) push timestamp (ms), if any.
    confirmed_at_ms: Option<u128>,
    /// Active provisional detached pushes `(sent_at_ms, send_id)`.
    provisional: Vec<(u128, u64)>,
}

impl PeerPushEntry {
    /// Create a new push cooldown entry with a single confirmed or provisional stamp.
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
    fn is_active(&self, now_ms: u128, current_owner_epoch: u64) -> bool {
        self.owner_epoch == current_owner_epoch
            && (self
                .confirmed_at_ms
                .is_some_and(|ts| is_within_push_cooldown(ts, now_ms))
                || self
                    .provisional
                    .iter()
                    .any(|&(ts, _)| is_within_push_cooldown(ts, now_ms)))
    }

    /// Return the newest timestamp recorded in this entry (used for capacity eviction).
    fn latest_sent_at_ms(&self) -> u128 {
        self.provisional
            .iter()
            .map(|&(ts, _)| ts)
            .chain(self.confirmed_at_ms)
            .max()
            .unwrap_or(0)
    }

    /// Drop expired timestamps and return `true` if any active stamp remains.
    fn prune(&mut self, now_ms: u128) -> bool {
        if self
            .confirmed_at_ms
            .is_some_and(|ts| !survives_push_prune(ts, now_ms))
        {
            self.confirmed_at_ms = None;
        }
        self.provisional
            .retain(|&(ts, _)| survives_push_prune(ts, now_ms));
        self.confirmed_at_ms.is_some() || !self.provisional.is_empty()
    }

    /// Revoke only provisional stamps matching `send_id`, returning `true` if any stamp remains.
    fn revoke_send(&mut self, send_id: u64) -> bool {
        self.provisional.retain(|&(_, id)| id != send_id);
        self.confirmed_at_ms.is_some() || !self.provisional.is_empty()
    }

    /// Promote any provisional stamp matching `send_id` into the confirmed (non-revocable) stamp.
    fn confirm_send(&mut self, send_id: u64) {
        let mut promoted = None;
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

    /// Record a confirmed (`send_id: None`) or provisional (`send_id: Some(..)`) push at `now_ms`.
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

/// Bounded per-peer reconciliation cooldowns, provisional dominance witnesses, and globally
/// monotonic peer topology-epoch counters.
#[derive(Debug, Default)]
pub(super) struct ReconcileCooldowns {
    /// Last divergent `AffineStorage` pull stamp keyed by `(peer, placement_key)`.
    divergent_pulls: BTreeMap<(Did, Did), DivergentPullStamp>,
    /// Insertion-order queue bounding `divergent_pulls` at [`MAX_DIVERGENT_PULL_COOLDOWNS`].
    divergent_pull_order: VecDeque<(Did, Did)>,
    /// Active additive data-entry push cooldowns keyed by `(peer, placement_key)`.
    peer_entry_pushes: BTreeMap<(Did, Did), PeerPushEntry>,
    /// Provisional reverse-repair dominance witnesses keyed by `(peer, placement_key)`.
    provisional_dominated: BTreeMap<(Did, Did), ProvisionalDominated>,
    /// Insertion-order queue bounding `provisional_dominated` at [`MAX_PROVISIONAL_DOMINATED`].
    provisional_dominated_order: VecDeque<(Did, Did)>,
    /// Globally monotonic allocator for non-zero peer topology epochs (never reused after eviction).
    next_peer_epoch: u64,
    /// Current non-zero topology epoch per peer, allocated on first observation and bumped on
    /// real membership transitions (join/remove/acted leave).
    peer_epochs: BTreeMap<Did, u64>,
    /// Insertion-order queue bounding `peer_epochs` at [`MAX_PEER_TOPOLOGY_EPOCHS`].
    peer_epoch_order: VecDeque<Did>,
    /// Index from pending `send_id` to `(peer, placement_key)` entries in `peer_entry_pushes`,
    /// so admission confirmation/cancellation is O(batch_size) instead of scanning all 512 entries.
    provisional_push_index: BTreeMap<u64, Vec<(Did, Did)>>,
    /// Index from pending `send_id` to `(peer, placement_key)` entries in `divergent_pulls`.
    divergent_pull_index: BTreeMap<u64, Vec<(Did, Did)>>,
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
            self.clear_peer_state(oldest);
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

    /// Assign `peer` a fresh globally unique topology epoch and clear its cooldowns and
    /// provisional dominance witnesses.
    pub(super) fn bump_peer_epoch(&mut self, peer: Did) {
        let _ = self.insert_fresh_peer_epoch(peer);
        self.clear_peer_state(peer);
    }

    /// Drop all divergent-pull cooldowns, push cooldowns, and provisional dominance for `peer`.
    fn clear_peer_state(&mut self, peer: Did) {
        if self.divergent_pulls.keys().any(|&(p, _)| p == peer) {
            self.divergent_pulls.retain(|&(p, _), _| p != peer);
            self.divergent_pull_order.retain(|&(p, _)| p != peer);
        }
        self.peer_entry_pushes.retain(|&(p, _), _| p != peer);
        if self.provisional_dominated.keys().any(|&(p, _)| p == peer) {
            self.provisional_dominated.retain(|&(p, _), _| p != peer);
            self.provisional_dominated_order.retain(|&(p, _)| p != peer);
        }
    }

    /// Revoke any provisional pull cooldown, push cooldown, or dominance witness tagged with
    /// `send_id` (O(batch_size) for indexed pull/push entries).
    pub(super) fn revoke_cancelled_send(&mut self, send_id: u64) {
        if let Some(keys) = self.divergent_pull_index.remove(&send_id) {
            let mut removed_any = false;
            for key in keys {
                if self
                    .divergent_pulls
                    .get(&key)
                    .is_some_and(|stamp| stamp.send_id == Some(send_id))
                {
                    self.divergent_pulls.remove(&key);
                    removed_any = true;
                }
            }
            if removed_any {
                self.divergent_pull_order
                    .retain(|key| self.divergent_pulls.contains_key(key));
            }
        }
        if let Some(keys) = self.provisional_push_index.remove(&send_id) {
            for key in keys {
                if let Some(entry) = self.peer_entry_pushes.get_mut(&key) {
                    if !entry.revoke_send(send_id) {
                        self.peer_entry_pushes.remove(&key);
                    }
                }
            }
        }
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

    /// Promote any provisional push cooldown tagged with `send_id` to confirmed and release its
    /// pending send index entries (O(batch_size)).
    pub(super) fn confirm_admitted_send(&mut self, send_id: u64) {
        if let Some(keys) = self.provisional_push_index.remove(&send_id) {
            for key in keys {
                if let Some(entry) = self.peer_entry_pushes.get_mut(&key) {
                    entry.confirm_send(send_id);
                }
            }
        }
        if let Some(keys) = self.divergent_pull_index.remove(&send_id) {
            for key in keys {
                if let Some(stamp) = self.divergent_pulls.get_mut(&key) {
                    if stamp.send_id == Some(send_id) {
                        stamp.send_id = None;
                    }
                }
            }
        }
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

    /// Return whether a divergent pull of already-held `(peer, key)` is still in cooldown at `sample`.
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
        self.divergent_pulls.get(&(peer, key)).is_some_and(|stamp| {
            stamp.owner_epoch == current_epoch
                && now_ms >= stamp.pulled_at_ms
                && now_ms.saturating_sub(stamp.pulled_at_ms) < AFFINE_DIVERGENT_PULL_COOLDOWN_MS
        })
    }

    /// Record that a divergent pull for already-held `(peer, key)` was queued under `token` at
    /// `sample`, skipping if `expected_owner_epoch` is stale or `token` already cancelled.
    pub(super) fn record_divergent_pull(
        &mut self,
        peer: Did,
        key: Did,
        sample: CooldownSample,
        expected_owner_epoch: u64,
        token: Option<&SendAdmissionToken>,
    ) {
        let now_ms = self.elapsed_clock.advance(sample);
        if token.is_some_and(SendAdmissionToken::is_cancelled)
            || self.active_peer_epoch(peer) != Some(expected_owner_epoch)
        {
            return;
        }
        let send_id = token.and_then(|t| (!t.is_admitted()).then_some(t.id()));
        let map_key = (peer, key);
        let stamp = match self.divergent_pulls.remove(&map_key) {
            Some(prev)
                if prev.owner_epoch == expected_owner_epoch && prev.pulled_at_ms > now_ms =>
            {
                prev
            }
            _ => DivergentPullStamp {
                pulled_at_ms: now_ms,
                owner_epoch: expected_owner_epoch,
                send_id,
            },
        };
        self.divergent_pull_order
            .retain(|existing| existing != &map_key);
        while self.divergent_pulls.len() >= MAX_DIVERGENT_PULL_COOLDOWNS {
            let Some(oldest) = self.divergent_pull_order.pop_front() else {
                break;
            };
            self.divergent_pulls.remove(&oldest);
        }
        self.divergent_pull_order.push_back(map_key);
        self.divergent_pulls.insert(map_key, stamp);
        if let Some(id) = stamp.send_id {
            self.divergent_pull_index
                .entry(id)
                .or_default()
                .push(map_key);
        }
    }

    /// Return whether an additive data-entry push to `peer` for `placement_key` is still in
    /// cooldown at `sample`.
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
            .get(&(peer, placement_key))
            .is_some_and(|stamp| stamp.is_active(now_ms, current_epoch))
    }

    /// Record an additive data-entry push to `peer` for `placement_key` at `sample` if
    /// `expected_owner_epoch` is still current and `token` has not already cancelled.
    pub(super) fn record_peer_entry_push_sent(
        &mut self,
        peer: Did,
        placement_key: Did,
        sample: CooldownSample,
        expected_owner_epoch: u64,
        token: Option<&SendAdmissionToken>,
    ) {
        let now_ms = self.elapsed_clock.advance(sample);
        if token.is_some_and(SendAdmissionToken::is_cancelled)
            || self.active_peer_epoch(peer) != Some(expected_owner_epoch)
        {
            return;
        }
        let send_id = token.and_then(|t| (!t.is_admitted()).then_some(t.id()));
        self.peer_entry_pushes
            .retain(|_, entry| entry.prune(now_ms));
        let key = (peer, placement_key);
        if self.peer_entry_pushes.len() >= MAX_PEER_ENTRY_PUSH_COOLDOWNS
            && !self.peer_entry_pushes.contains_key(&key)
        {
            if let Some(oldest) = self
                .peer_entry_pushes
                .iter()
                .min_by_key(|(_, entry)| entry.latest_sent_at_ms())
                .map(|(&k, _)| k)
            {
                self.peer_entry_pushes.remove(&oldest);
            }
        }
        self.peer_entry_pushes
            .entry(key)
            .and_modify(|existing| existing.record(now_ms, expected_owner_epoch, send_id))
            .or_insert_with(|| PeerPushEntry::new(now_ms, expected_owner_epoch, send_id));
        if let Some(id) = send_id {
            self.provisional_push_index.entry(id).or_default().push(key);
        }
    }
}
