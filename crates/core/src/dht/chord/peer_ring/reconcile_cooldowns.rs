#![deny(missing_docs)]

//! Bounded cooldown, push-throttle, provisional dominance, and per-peer topology-epoch state for
//! `AffineStorage` reconciliation and storage repair.
//!
//! Kept separate from `reconcile_model` so session/cooldown bookkeeping stays modular and within
//! the CI file-size gate.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::cooldown_table::CooldownSample;
pub(crate) use super::cooldown_table::DetachedSendWatchGuard;
use super::cooldown_table::ElapsedClock;
use super::cooldown_table::PeerEpochFence;
use super::cooldown_table::SendAdmissionToken;
use super::cooldown_table::TwoTierCooldownTable;
use super::reconcile_session_commit::restore_tail_cursor_transition;
pub(crate) use super::reconcile_session_commit::PeerTransitionGuard;
use super::reconcile_session_commit::PendingCursorChains;
use super::PeerRing;
use crate::dht::reconcile::ReconcileScope;
use crate::dht::reconcile::MAX_RECONCILE_WANTED_KEYS;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;

/// Cooldown (30 s) before re-pulling an already-held divergent `AffineStorage` key from the same
/// peer. Matches the 30 s default registry heartbeat cadence and stays strictly within the 90 s
/// descriptor freshness window so a replica relying on affine reconciliation never loses live
/// registrants while still capping per-key anti-entropy pulls during hot-key churn.
pub(super) const AFFINE_DIVERGENT_PULL_COOLDOWN_MS: u128 = 30_000;

/// Absolute retry bound (60 s) for unconfirmed provisional divergent-pull reservations even after
/// final-frame admission, keeping retries strictly within the 90 s registry freshness window if a
/// storage frame stalls while unrelated peer lanes continue making delivery progress.
const MAX_PROVISIONAL_DIVERGENT_PULL_MS: u128 = AFFINE_DIVERGENT_PULL_COOLDOWN_MS * 2;

/// Cooldown (30 s) before resending an additive data-entry push to the same `(peer, placement_key)`
/// and retry bound for unconfirmed provisional reverse-repair dominance witnesses. Matches the
/// 30 s default registry heartbeat cadence so asymmetric-edge reverse repairs stay strictly within
/// the 90 s descriptor freshness window while still breaking concurrent-write ping-pong loops.
pub(super) const PEER_ENTRY_PUSH_COOLDOWN_MS: u128 = 30_000;

/// Absolute retry bound (60 s) for unconfirmed provisional push reservations even after
/// final-frame admission, preventing stalled frames from suppressing reverse repairs beyond the
/// 90 s registry freshness window while unrelated lanes keep peer progress alive.
const MAX_PROVISIONAL_PEER_ENTRY_PUSH_MS: u128 = PEER_ENTRY_PUSH_COOLDOWN_MS * 2;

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

/// Maximum key-specific overflow push cooldowns tracked when `peer_entry_pushes` is saturated
/// (one full `MAX_RECONCILE_WANTED_KEYS` = 512-key fallback page).
const MAX_OVERFLOW_ENTRY_PUSH_COOLDOWNS: usize = MAX_RECONCILE_WANTED_KEYS;
/// Maximum provisional reverse-repair dominance witnesses tracked simultaneously.
const MAX_PROVISIONAL_DOMINATED: usize = 256;
/// Maximum per-peer topology-epoch counters tracked simultaneously.
const MAX_PEER_TOPOLOGY_EPOCHS: usize = 512;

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
    /// Distinct forwarding hop `(hop_did, hop_epoch)` pairs used by the reverse batches.
    hop_epochs: Vec<(Did, u64)>,
    /// Monotonic elapsed-clock timestamp (ms) when this provisional witness was recorded.
    recorded_at_ms: u128,
    /// Every detached reverse `EntrySync::Push` send identity required to deliver this entry.
    send_ids: Vec<u64>,
}

/// Bounded per-peer reconciliation cooldowns, provisional dominance witnesses, and globally
/// monotonic peer topology-epoch counters.
#[derive(Debug, Default)]
pub(super) struct ReconcileCooldowns {
    /// Active divergent `AffineStorage` pull cooldowns (primary + key-specific overflow), bounded
    /// to 30 s so failed answers, reverse-repair retries, and registry heartbeats stay fresh.
    pub(super) divergent_pulls: TwoTierCooldownTable<
        MAX_DIVERGENT_PULL_COOLDOWNS,
        MAX_OVERFLOW_DIVERGENT_PULL_COOLDOWNS,
        AFFINE_DIVERGENT_PULL_COOLDOWN_MS,
        MAX_PROVISIONAL_DIVERGENT_PULL_MS,
    >,
    /// Active additive data-entry push cooldowns (primary + key-specific overflow).
    peer_entry_pushes: TwoTierCooldownTable<
        MAX_PEER_ENTRY_PUSH_COOLDOWNS,
        MAX_OVERFLOW_ENTRY_PUSH_COOLDOWNS,
        PEER_ENTRY_PUSH_COOLDOWN_MS,
        MAX_PROVISIONAL_PEER_ENTRY_PUSH_MS,
    >,
    /// Provisional reverse-repair dominance witnesses keyed by `(peer, placement_key)`.
    provisional_dominated: BTreeMap<(Did, Did), ProvisionalDominated>,
    /// Insertion-order queue bounding `provisional_dominated` at [`MAX_PROVISIONAL_DOMINATED`].
    provisional_dominated_order: VecDeque<(Did, Did)>,
    /// Ordered per-session chains of pending fallback-cursor transitions.
    pub(super) pending_cursor_chains: PendingCursorChains,
    /// Confirmed fallback resume `(cursor, pages_remaining)` preserved while an active `Peeling`
    /// or retry session replaces a saturation-only active fallback session whose saved cursor was
    /// refused (`len <= 64`). `None` tracks a pending first-page (`None -> B`) advance or explicit
    /// confirmed empty frontier so late confirmation populates `B` or clears the frontier.
    pub(super) peeling_resume_cursors: BTreeMap<(Did, ReconcileScope), Option<(Did, u16)>>,
    /// Globally monotonic revision counter fencing deferred session commits against session mutations.
    next_mutation_rev: u32,
    /// Globally monotonic revision counter fencing cursor-dependent retries against confirmations.
    next_confirm_rev: u32,
    /// Per-`(peer, scope)` `(mutation_rev, confirm_rev)` pair packed into `u64` by `session_revision`.
    session_revisions: BTreeMap<(Did, ReconcileScope), (u32, u32)>,
    /// Globally monotonic allocator for non-zero peer topology epochs (never reused after eviction).
    next_peer_epoch: u64,
    /// Monotonic revision bumped on every `peer_epochs` insert, removal, or idle eviction.
    peer_epoch_table_rev: u64,
    /// Current non-zero topology epoch per peer, allocated on first observation and bumped on
    /// real membership transitions (join/remove/acted leave).
    pub(super) peer_epochs: BTreeMap<Did, u64>,
    /// Insertion-order queue bounding `peer_epochs` at [`MAX_PEER_TOPOLOGY_EPOCHS`].
    peer_epoch_order: VecDeque<Did>,
    /// Monotonic allocator for ephemeral [`PeerTransitionGuard`] registrations.
    next_watcher_id: u64,
    /// Ephemeral per-peer transition flags for currently running operations, cleaned up on `Drop`.
    in_flight_watchers: BTreeMap<Did, Vec<(u64, Arc<AtomicBool>)>>,
    /// Elapsed-time monotonic projection shared by all reconcile/push cooldowns and dominance expiry.
    pub(super) elapsed_clock: ElapsedClock,
}

impl ReconcileCooldowns {
    /// Evict oldest `peer_epochs` entries down to `max_len`, skipping peers currently pinned by
    /// an active [`PeerTransitionGuard`] or an unsettled pending cursor transition so unrelated
    /// peer churn never evicts an in-flight epoch or drops a needed cursor rollback.
    pub(super) fn evict_idle_peer_epochs(&mut self, max_len: usize) {
        let mut deferred = Vec::new();
        while self.peer_epochs.len() > max_len {
            let Some(oldest) = self.peer_epoch_order.pop_front() else {
                break;
            };
            if self.in_flight_watchers.contains_key(&oldest)
                || self.pending_cursor_chains.has_pending_for_peer(oldest)
            {
                deferred.push(oldest);
                continue;
            }
            if self.peer_epochs.remove(&oldest).is_some() {
                self.peer_epoch_table_rev = self.peer_epoch_table_rev.wrapping_add(1);
            }
            self.clear_peers_state(&BTreeSet::from([oldest]));
        }
        for peer in deferred.into_iter().rev() {
            self.peer_epoch_order.push_front(peer);
        }
    }

    /// Trim any temporary `peer_epochs` overflow down to [`MAX_PEER_TOPOLOGY_EPOCHS`].
    pub(super) fn trim_overflow_peer_epochs(&mut self) {
        self.evict_idle_peer_epochs(MAX_PEER_TOPOLOGY_EPOCHS);
    }

    /// Allocate a fresh globally unique non-zero epoch for `peer`, evicting the oldest idle peer
    /// if at cap.
    fn insert_fresh_peer_epoch(&mut self, peer: Did) -> u64 {
        self.next_peer_epoch = self.next_peer_epoch.saturating_add(1);
        let next = self.next_peer_epoch;
        if self.peer_epochs.remove(&peer).is_some() {
            self.peer_epoch_order.retain(|existing| existing != &peer);
        }
        self.evict_idle_peer_epochs(MAX_PEER_TOPOLOGY_EPOCHS.saturating_sub(1));
        self.peer_epoch_order.push_back(peer);
        self.peer_epochs.insert(peer, next);
        self.peer_epoch_table_rev = self.peer_epoch_table_rev.wrapping_add(1);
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

    /// Register an ephemeral per-peer transition flag without allocating a retained epoch slot.
    fn register_peer_watcher(&mut self, peer: Did) -> (u64, Arc<AtomicBool>) {
        self.next_watcher_id = self.next_watcher_id.saturating_add(1);
        let id = self.next_watcher_id;
        let flag = Arc::new(AtomicBool::new(false));
        self.in_flight_watchers
            .entry(peer)
            .or_default()
            .push((id, Arc::clone(&flag)));
        (id, flag)
    }

    /// Remove an expired watcher registration, drop the peer bucket once empty, and trim any
    /// temporary epoch-table overflow now that the peer is idle.
    pub(super) fn unwatch_peer_transitions(&mut self, peer: Did, id: u64) {
        let remove_bucket = if let Some(watchers) = self.in_flight_watchers.get_mut(&peer) {
            watchers.retain(|(wid, _)| *wid != id);
            watchers.is_empty()
        } else {
            false
        };
        if remove_bucket {
            self.in_flight_watchers.remove(&peer);
            if self.peer_epochs.len() > MAX_PEER_TOPOLOGY_EPOCHS {
                self.evict_idle_peer_epochs(MAX_PEER_TOPOLOGY_EPOCHS);
            }
        }
    }

    /// Atomically check `guard` and allocate/reuse `peer`'s topology epoch only when needed.
    pub(super) fn commit_watched_peer_epoch(
        &mut self,
        peer: Did,
        guard: &PeerTransitionGuard,
    ) -> Option<u64> {
        if guard.is_invalidated() {
            return None;
        }
        Some(self.peer_topology_epoch(peer))
    }

    /// Invalidate epochs and clear cooldowns for all `peers` in one batched pass per table,
    /// skipping table scans completely for peers that never held a retained epoch.
    pub(super) fn bump_peer_epochs(&mut self, peers: &BTreeSet<Did>) {
        if peers.is_empty() {
            return;
        }
        let mut had_retained = BTreeSet::new();
        for &peer in peers {
            if let Some(watchers) = self.in_flight_watchers.remove(&peer) {
                for (_, flag) in watchers {
                    flag.store(true, Ordering::Release);
                }
            }
            if self.peer_epochs.remove(&peer).is_some() {
                self.peer_epoch_table_rev = self.peer_epoch_table_rev.wrapping_add(1);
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
            self.provisional_dominated.retain(|&(p, _), witness| {
                !peers.contains(&p) && !witness.hop_epochs.iter().any(|(h, _)| peers.contains(h))
            });
            if self.provisional_dominated.len() != before {
                self.provisional_dominated_order
                    .retain(|key| self.provisional_dominated.contains_key(key));
            }
        }
        self.pending_cursor_chains.clear_peers(peers);
        self.peeling_resume_cursors
            .retain(|&(p, _), _| !peers.contains(&p));
        self.session_revisions
            .retain(|&(p, _), _| !peers.contains(&p));
    }

    /// Return the packed `(mutation_rev << 32) | confirm_rev` for `key` (`0` if never mutated).
    pub(super) fn session_revision(&self, key: &(Did, ReconcileScope)) -> u64 {
        let (mut_rev, conf_rev) = self.session_revisions.get(key).copied().unwrap_or((0, 0));
        (u64::from(mut_rev) << 32) | u64::from(conf_rev)
    }

    /// Advance `key`'s mutation revision (high 32 bits) so any stale concurrent commit is rejected.
    pub(super) fn bump_session_revision(&mut self, key: (Did, ReconcileScope)) -> u64 {
        self.next_mutation_rev = self.next_mutation_rev.wrapping_add(1).max(1);
        let entry = self.session_revisions.entry(key).or_insert((0, 0));
        entry.0 = self.next_mutation_rev;
        self.session_revision(&key)
    }

    /// Advance `key`'s confirmation revision (low 32 bits) so cursor-dependent retries are fenced
    /// against concurrent confirmation while valid fallback continuations still commit.
    pub(super) fn bump_confirm_revision(&mut self, key: (Did, ReconcileScope)) -> u64 {
        self.next_confirm_rev = self.next_confirm_rev.wrapping_add(1).max(1);
        let entry = self.session_revisions.entry(key).or_insert((0, 0));
        entry.1 = self.next_confirm_rev;
        self.session_revision(&key)
    }

    /// Invalidate any pending fallback-cursor chain and advance session revisions for `peer`
    /// monotonically (when `peer` is tracked) so in-flight sketches that captured revision `0`
    /// before `clear_reconcile_sessions_for_peer` cannot recreate the cleared session afterward.
    pub(super) fn invalidate_pending_cursor_rollbacks_for_peer(&mut self, peer: Did) {
        self.pending_cursor_chains.clear_peer(peer);
        self.peeling_resume_cursors.retain(|&(p, _), _| p != peer);
        if self.peer_epochs.contains_key(&peer) {
            for scope in [ReconcileScope::AffineStorage, ReconcileScope::RelayChain] {
                self.bump_session_revision((peer, scope));
            }
        }
    }

    /// Revoke any provisional pull cooldown, push cooldown, or dominance witness tagged with
    /// `send_id` (O(batch_size * log P) for indexed pull/push entries), pruning expired stamps at
    /// `sample` before checking whether an earlier overlapping pending send must be restored.
    pub(super) fn revoke_cancelled_send(&mut self, send_id: u64, sample: CooldownSample) {
        let now_ms = self.elapsed_clock.advance(sample);
        self.divergent_pulls.revoke_send(send_id, now_ms);
        self.peer_entry_pushes.revoke_send(send_id, now_ms);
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

    /// Refresh provisional push and divergent-pull reservations for `send_id` when its final frame
    /// is admitted so slow multi-frame transfers stay suppressed until delivery or cancellation.
    pub(super) fn refresh_pending_push_send(&mut self, send_id: u64, sample: CooldownSample) {
        let now_ms = self.elapsed_clock.advance(sample);
        self.peer_entry_pushes.refresh_pending_send(send_id, now_ms);
        self.divergent_pulls.refresh_pending_send(send_id, now_ms);
    }

    /// Promote any provisional push or pull cooldown tagged with `send_id` to confirmed, even if
    /// >4 overlapping sends evicted its provisional slot, and release its pending index entries.
    ///
    /// Both push and divergent-pull cooldowns refresh their start timestamp to terminal completion
    /// (`completed_at_ms`) so slow multi-frame or credit-delayed transfers still get a full
    /// post-delivery suppression window instead of expiring in flight.
    pub(super) fn confirm_admitted_send(&mut self, send_id: u64, sample: CooldownSample) {
        let completed_at_ms = self.elapsed_clock.advance(sample);
        let peer_epochs = &self.peer_epochs;
        self.peer_entry_pushes
            .confirm_send(send_id, completed_at_ms, true, |p| {
                peer_epochs.get(&p).copied()
            });
        self.divergent_pulls
            .confirm_send(send_id, completed_at_ms, true, |p| {
                peer_epochs.get(&p).copied()
            });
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
        let hop_epochs: Vec<(Did, u64)> = tokens
            .iter()
            .filter_map(|token| token.expected_peer_epoch().and_then(|f| f.secondary))
            .collect();
        if tokens.is_empty()
            || tokens.iter().any(|token| token.is_cancelled())
            || self.active_peer_epoch(peer) != Some(expected_owner_epoch)
            || hop_epochs
                .iter()
                .any(|&(hop, epoch)| self.active_peer_epoch(hop) != Some(epoch))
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
                hop_epochs,
                recorded_at_ms,
                send_ids,
            });
    }

    /// Return whether `(peer, key, remote_digest)` has an active, unexpired provisional dominance
    /// witness matching `local_digest`, `peer`'s epoch, and the currently selected forwarding hop.
    pub(super) fn is_provisional_dominated(
        &mut self,
        peer: Did,
        key: Did,
        remote_digest: [u8; 32],
        local_digest: [u8; 32],
        expected_hop: Option<Did>,
        sample: CooldownSample,
    ) -> bool {
        let now_ms = self.elapsed_clock.advance(sample);
        let Some(current_epoch) = self.active_peer_epoch(peer) else {
            return false;
        };
        let peer_epochs = &self.peer_epochs;
        self.provisional_dominated
            .get(&(peer, key))
            .is_some_and(|w| {
                let hop_matches = match expected_hop {
                    None => w.hop_epochs.is_empty(),
                    Some(hop) => {
                        !w.hop_epochs.is_empty()
                            && w.hop_epochs.iter().all(|&(h, epoch)| {
                                h == hop && peer_epochs.get(&h).copied() == Some(epoch)
                            })
                    }
                };
                w.owner_epoch == current_epoch
                    && hop_matches
                    && w.remote_digest == remote_digest
                    && w.local_digest == local_digest
                    && now_ms >= w.recorded_at_ms
                    && now_ms.saturating_sub(w.recorded_at_ms) < PEER_ENTRY_PUSH_COOLDOWN_MS
            })
    }

    /// Return whether a divergent pull of already-held `(peer, key)` is still in cooldown at
    /// `sample` for the currently selected `expected_report_hop` (checking primary scan-resistant
    /// state first, then key-specific overflow).
    pub(super) fn is_divergent_pull_cooled_down(
        &mut self,
        peer: Did,
        key: Did,
        expected_report_hop: Option<Did>,
        sample: CooldownSample,
    ) -> bool {
        let now_ms = self.elapsed_clock.advance(sample);
        let Some(current_epoch) = self.active_peer_epoch(peer) else {
            return false;
        };
        let peer_epochs = &self.peer_epochs;
        self.divergent_pulls
            .is_active(peer, key, now_ms, current_epoch, expected_report_hop, |p| {
                peer_epochs.get(&p).copied()
            })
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
        let hop_epoch = token.and_then(|t| t.expected_peer_epoch().and_then(|f| f.secondary));
        if hop_epoch.is_some_and(|(hop, epoch)| self.active_peer_epoch(hop) != Some(epoch)) {
            return;
        }
        self.divergent_pulls.record_batch(
            peer,
            keys,
            now_ms,
            expected_owner_epoch,
            hop_epoch,
            send_id,
        );
    }

    /// Return whether an additive data-entry push to `peer` for `placement_key` is still in
    /// cooldown at `sample` for the currently selected `expected_hop` (checking primary per-key
    /// state first, then key-specific overflow).
    #[cfg(test)]
    pub(super) fn is_peer_entry_push_cooled_down(
        &mut self,
        peer: Did,
        placement_key: Did,
        expected_hop: Option<Did>,
        sample: CooldownSample,
    ) -> bool {
        let now_ms = self.elapsed_clock.advance(sample);
        let Some(current_epoch) = self.active_peer_epoch(peer) else {
            return false;
        };
        let peer_epochs = &self.peer_epochs;
        self.peer_entry_pushes.is_active(
            peer,
            placement_key,
            now_ms,
            current_epoch,
            expected_hop,
            |p| peer_epochs.get(&p).copied(),
        )
    }

    /// Atomically filter `placement_keys` against active push cooldowns for `(peer, hop)` AND
    /// reserve provisional cooldown stamps for every eligible key under a single cooldown lock,
    /// returning the set of newly reserved keys so concurrent reverse repairs cannot race.
    pub(super) fn filter_and_reserve_peer_entry_pushes(
        &mut self,
        peer: Did,
        placement_keys: &[Did],
        sample: CooldownSample,
        expected_owner_epoch: u64,
        token: &SendAdmissionToken,
    ) -> BTreeSet<Did> {
        let now_ms = self.elapsed_clock.advance(sample);
        let hop_epoch = token.expected_peer_epoch().and_then(|f| f.secondary);
        if placement_keys.is_empty()
            || token.is_cancelled()
            || self.active_peer_epoch(peer) != Some(expected_owner_epoch)
            || hop_epoch.is_some_and(|(hop, epoch)| self.active_peer_epoch(hop) != Some(epoch))
        {
            return BTreeSet::new();
        }
        let expected_hop = hop_epoch.map(|(hop, _)| hop);
        let peer_epochs = &self.peer_epochs;
        let mut reserved = Vec::with_capacity(placement_keys.len());
        let mut reserved_set = BTreeSet::new();
        for &key in placement_keys {
            if reserved_set.contains(&key) {
                continue;
            }
            if !self.peer_entry_pushes.is_active(
                peer,
                key,
                now_ms,
                expected_owner_epoch,
                expected_hop,
                |p| peer_epochs.get(&p).copied(),
            ) {
                reserved_set.insert(key);
                reserved.push(key);
            }
        }
        if !reserved.is_empty() {
            let send_id = (!token.is_admitted()).then_some(token.id());
            self.peer_entry_pushes.record_batch(
                peer,
                &reserved,
                now_ms,
                expected_owner_epoch,
                hop_epoch,
                send_id,
            );
        }
        reserved_set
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
        explicit_hop_epoch: Option<(Did, u64)>,
        token: Option<&SendAdmissionToken>,
    ) {
        let now_ms = self.elapsed_clock.advance(sample);
        let hop_epoch = explicit_hop_epoch
            .or_else(|| token.and_then(|t| t.expected_peer_epoch().and_then(|f| f.secondary)));
        if placement_keys.is_empty()
            || token.is_some_and(SendAdmissionToken::is_cancelled)
            || self.active_peer_epoch(peer) != Some(expected_owner_epoch)
            || hop_epoch.is_some_and(|(hop, epoch)| self.active_peer_epoch(hop) != Some(epoch))
        {
            return;
        }
        let send_id = token.and_then(|t| (!t.is_admitted()).then_some(t.id()));
        self.peer_entry_pushes.record_batch(
            peer,
            placement_keys,
            now_ms,
            expected_owner_epoch,
            hop_epoch,
            send_id,
        );
    }
}

impl PeerRing {
    /// Resolve the live cooldown clock reading and whether `ElapsedClock` may rebase on backward
    /// readings (only when an injected non-monotonic test clock is active).
    ///
    /// In production (`monotonic_read_guard && !is_simulated_epoch_ms()`), samples the ring's OS
    /// monotonic elapsed clock (`read_clock_origin.elapsed()`) directly so neither forward/backward
    /// wall-clock adjustments nor admitted HLC floors can prematurely expire cooldowns.
    pub(crate) fn cooldown_clock_reading(&self, _caller_now_ms: u128) -> CooldownSample {
        let now_ms = if self.monotonic_read_guard && !crate::utils::is_simulated_epoch_ms() {
            self.read_clock_origin.elapsed().as_millis()
        } else {
            self.clock.now_ms()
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

    /// Return the monotonic peer-epoch table revision bumped on every insert, removal, or eviction.
    pub(crate) fn peer_epoch_generation(&self) -> Result<u64> {
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .peer_epoch_table_rev)
    }

    /// Observe `peer`'s existing topology epoch without allocating or evicting any peer.
    pub(crate) fn active_peer_topology_epoch(&self, peer: Did) -> Result<Option<u64>> {
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .active_peer_epoch(peer))
    }

    /// Return whether an optional [`PeerEpochFence`] still matches every fenced peer's active epoch.
    pub(crate) fn peer_epoch_matches(&self, expected: Option<PeerEpochFence>) -> Result<bool> {
        let Some(fence) = expected else {
            return Ok(true);
        };
        let cooldowns = self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        let primary_ok = cooldowns.active_peer_epoch(fence.primary.0) == Some(fence.primary.1);
        let secondary_ok = fence
            .secondary
            .is_none_or(|(peer, epoch)| cooldowns.active_peer_epoch(peer) == Some(epoch));
        Ok(primary_ok && secondary_ok)
    }

    /// Create a drop-safe watch guard for a detached send so abandoning its admission watch still
    /// cancels the token and cleans up any provisional cooldowns and `pending_index` entries.
    pub(crate) fn detached_send_watch_guard(
        self: &Arc<Self>,
        peer: Did,
        tx_id: uuid::Uuid,
        token: Option<Arc<SendAdmissionToken>>,
    ) -> DetachedSendWatchGuard {
        DetachedSendWatchGuard::new(Arc::clone(self), peer, tx_id, token)
    }

    /// Register an ephemeral RAII per-peer transition guard without allocating a retained epoch.
    pub(crate) fn watch_peer_transitions(
        self: &Arc<Self>,
        peer: Did,
    ) -> Result<PeerTransitionGuard> {
        let (id, invalidated) = self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .register_peer_watcher(peer);
        Ok(PeerTransitionGuard::new(
            Arc::clone(self),
            peer,
            id,
            invalidated,
        ))
    }

    /// Atomically allocate/reuse `peer`'s epoch iff `guard` did not observe `peer` transition.
    pub(crate) fn commit_watched_peer_epoch(
        &self,
        peer: Did,
        guard: &PeerTransitionGuard,
    ) -> Result<Option<u64>> {
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .commit_watched_peer_epoch(peer, guard))
    }

    /// Return whether a divergent pull of already-held `(peer, key)` is inside its cooldown window
    /// for the currently selected `expected_report_hop`.
    pub(super) fn is_divergent_reconcile_pull_cooled_down(
        &self,
        peer: Did,
        key: Did,
        expected_report_hop: Option<Did>,
        now_ms: u128,
    ) -> Result<bool> {
        let sample = self.cooldown_clock_reading(now_ms);
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .is_divergent_pull_cooled_down(peer, key, expected_report_hop, sample))
    }

    /// Return the distinct forwarding hop currently selected for `PhysicalOwner(peer)` (`None`
    /// when routed directly to `peer` or locally).
    pub(super) fn current_forwarding_hop_for_owner(&self, peer: Did) -> Result<Option<Did>> {
        Ok(self
            .next_hop_for_storage_sync(crate::dht::StorageSyncDestination::PhysicalOwner(peer))?
            .filter(|&hop| hop != peer && hop != self.did))
    }

    /// Atomically filter `placement_keys` against active push cooldowns for `token`'s fenced route
    /// AND reserve provisional cooldown stamps for every eligible key under one cooldown lock.
    pub(crate) fn filter_and_reserve_peer_entry_pushes(
        &self,
        peer: Did,
        placement_keys: &[Did],
        now_ms: u128,
        expected_owner_epoch: u64,
        token: &SendAdmissionToken,
    ) -> Result<BTreeSet<Did>> {
        if placement_keys.is_empty() {
            return Ok(BTreeSet::new());
        }
        let sample = self.cooldown_clock_reading(now_ms);
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .filter_and_reserve_peer_entry_pushes(
                peer,
                placement_keys,
                sample,
                expected_owner_epoch,
                token,
            ))
    }

    /// Return whether an additive data-entry push to `peer` for `placement_key` is in cooldown
    /// for an explicit pre-resolved `expected_hop` under the monotonic cooldown clock.
    #[cfg(test)]
    pub(crate) fn is_peer_entry_push_cooled_down_for_hop(
        &self,
        peer: Did,
        placement_key: Did,
        expected_hop: Option<Did>,
        now_ms: u128,
    ) -> Result<bool> {
        let sample = self.cooldown_clock_reading(now_ms);
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .is_peer_entry_push_cooled_down(peer, placement_key, expected_hop, sample))
    }

    /// Return whether an additive data-entry push to `peer` for `placement_key` is in cooldown
    /// for the currently selected forwarding route under the monotonic cooldown clock.
    #[cfg(test)]
    pub(crate) fn is_peer_entry_push_cooled_down(
        &self,
        peer: Did,
        placement_key: Did,
        now_ms: u128,
    ) -> Result<bool> {
        // Resolve the current forwarding hop under `topology` BEFORE locking `reconcile_cooldowns`
        // to preserve strict lock ordering (`topology -> reconcile_cooldowns`).
        let expected_hop = self.current_forwarding_hop_for_owner(peer)?;
        self.is_peer_entry_push_cooled_down_for_hop(peer, placement_key, expected_hop, now_ms)
    }

    /// Record a batch of additive data-entry pushes to `peer` for `placement_keys` under a single
    /// cooldown lock, optionally bound to an explicit forwarding `hop_epoch` (for confirmed tracked
    /// repairs) or a detached `token` carrying its own fence.
    pub(crate) fn record_peer_entry_pushes_sent(
        &self,
        peer: Did,
        placement_keys: &[Did],
        now_ms: u128,
        expected_owner_epoch: u64,
        hop_epoch: Option<(Did, u64)>,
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
                hop_epoch,
                token,
            );
        Ok(())
    }

    /// Drop all active RIBLT reconciliation sessions and dominance witnesses for `peer`.
    pub(super) fn clear_reconcile_sessions_for_peer(&self, peer: Did) -> Result<()> {
        let mut cooldowns = self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        let mut sessions = self
            .reconcile_sessions
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        cooldowns.invalidate_pending_cursor_rollbacks_for_peer(peer);
        sessions.remove_peers(&BTreeSet::from([peer]));
        Ok(())
    }

    /// Record that `local_digest` absorbed `remote_digest` from `peer` at `key` via `Entry::join`
    /// so subsequent sketches from `peer` offering the same stale `remote_digest` settle silently.
    ///
    /// When `expected_owner_epoch` is `Some(epoch)`, validates that `peer` has not been replaced
    /// since `epoch` was captured (locking `reconcile_cooldowns -> reconcile_sessions` atomically).
    pub(crate) fn record_dominated_reconcile_digest(
        &self,
        peer: Did,
        key: Did,
        remote_digest: [u8; 32],
        local_digest: [u8; 32],
        expected_owner_epoch: Option<u64>,
    ) -> Result<()> {
        if peer == self.did || remote_digest == local_digest {
            return Ok(());
        }
        let _epoch_guard = if let Some(expected_epoch) = expected_owner_epoch {
            let cooldowns = self
                .reconcile_cooldowns
                .lock()
                .map_err(|_| Error::LockPoisoned)?;
            if cooldowns.active_peer_epoch(peer) != Some(expected_epoch) {
                return Ok(());
            }
            Some(cooldowns)
        } else {
            None
        };
        self.reconcile_sessions
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .record_dominated_digest(peer, key, remote_digest, local_digest);
        Ok(())
    }

    /// Record a provisional dominance witness tied to all detached reverse-repair `tokens`,
    /// `expected_owner_epoch`, and a bounded retry window starting at `now_ms`; automatically
    /// revoked if any required batch cancels, the peer is replaced, or the window elapses.
    pub(crate) fn record_provisional_dominated_reconcile_digest(
        &self,
        peer: Did,
        key: Did,
        digests: ([u8; 32], [u8; 32]),
        expected_owner_epoch: u64,
        now_ms: u128,
        tokens: &[std::sync::Arc<SendAdmissionToken>],
    ) -> Result<()> {
        if peer == self.did || digests.0 == digests.1 {
            return Ok(());
        }
        let sample = self.cooldown_clock_reading(now_ms);
        self.reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .record_provisional_dominated(peer, key, digests, expected_owner_epoch, sample, tokens);
        Ok(())
    }

    /// Return whether `(peer, key, remote_digest)` was already proven dominated by `local_digest`
    /// under `expected_hop` (resolved once per filtering pass without cloning topology per key).
    pub(super) fn is_dominated_reconcile_digest(
        &self,
        peer: Did,
        key: Did,
        remote_digest: [u8; 32],
        local_digest: [u8; 32],
        expected_hop: Option<Did>,
        now_ms: u128,
    ) -> Result<bool> {
        if self
            .reconcile_sessions
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .is_dominated_digest(peer, key, remote_digest, local_digest)
        {
            return Ok(true);
        }
        let sample = self.cooldown_clock_reading(now_ms);
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .is_provisional_dominated(peer, key, remote_digest, local_digest, expected_hop, sample))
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
        sessions.remove_peers(peers);
        Ok(())
    }

    /// Refresh provisional push cooldown timestamps when the final frame of a detached or tracked
    /// transfer is admitted to the wire, keeping slow multi-frame pushes suppressed through delivery.
    pub(crate) fn on_detached_send_final_frame_admitted(
        &self,
        token: Option<&SendAdmissionToken>,
    ) -> Result<()> {
        let Some(token) = token else {
            return Ok(());
        };
        let sample = self.cooldown_clock_reading(self.epoch_ms());
        self.reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .refresh_pending_push_send(token.id(), sample);
        Ok(())
    }

    /// Handle admission of a detached protocol send: does zero work for unrelated sends (`None`),
    /// and promotes provisional push/pull cooldowns and confirms any pending fallback cursor
    /// advancement for cooldown-tracked sends (`Some(token)`).
    pub(crate) fn on_detached_send_admitted(
        &self,
        token: Option<&SendAdmissionToken>,
    ) -> Result<()> {
        let Some(token) = token else {
            return Ok(());
        };
        token.mark_admitted();
        let sample = self.cooldown_clock_reading(self.epoch_ms());
        let mut cooldowns = self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        let mut sessions = self
            .reconcile_sessions
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        cooldowns.confirm_admitted_send(token.id(), sample);
        cooldowns.confirm_pending_cursor_rollback(token.id(), sample, &mut sessions);
        Ok(())
    }

    /// Handle cancellation/drop of a detached protocol send: revokes any relay-custody declaration
    /// for `(peer, tx_id)` and, if cooldown-tracked (`Some(token)`), marks `token` cancelled,
    /// revokes its provisional cooldowns/dominance witnesses, and rolls back any unconfirmed
    /// fallback cursor advancement without overwriting newer session progress.
    pub(crate) fn on_detached_send_cancelled(
        &self,
        peer: Did,
        tx_id: uuid::Uuid,
        token: Option<&SendAdmissionToken>,
    ) -> Result<()> {
        self.clear_relay_custody_declaration(peer, tx_id)?;
        if let Some(token) = token {
            token.mark_cancelled();
            let sample = self.cooldown_clock_reading(self.epoch_ms());
            let mut cooldowns = self
                .reconcile_cooldowns
                .lock()
                .map_err(|_| Error::LockPoisoned)?;
            let mut sessions = self
                .reconcile_sessions
                .lock()
                .map_err(|_| Error::LockPoisoned)?;
            cooldowns.revoke_cancelled_send(token.id(), sample);
            if let Some((key, transition)) = cooldowns.cancel_pending_cursor_transition(token.id())
            {
                if restore_tail_cursor_transition(&mut sessions, key, transition) {
                    cooldowns.bump_session_revision(key);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::reconcile_model::ReconcileSessions;
    use super::super::reconcile_model::SessionPhase;
    use super::super::reconcile_model::RECONCILE_SESSION_IDLE_TTL_MS;
    use super::super::reconcile_session_commit::effect_supersedes_fallback_cursor;
    use super::super::reconcile_session_commit::PendingCursorTransition;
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
            .all(|&k| cooldowns.is_divergent_pull_cooled_down(peer, k, None, t1)));
        assert!(page2
            .iter()
            .all(|&k| cooldowns.is_divergent_pull_cooled_down(peer, k, None, t1)));

        // Even a burst exceeding the 2,048-entry primary cap cannot evict active page 1/page 2
        // entries, AND a 5th divergent page (512 keys) is still throttled via key-specific overflow.
        let page3_4: Vec<Did> = (1025..=2048u32).map(Did::from).collect();
        let page5: Vec<Did> = (2049..=2560u32).map(Did::from).collect();
        cooldowns.record_divergent_pulls(peer, &page3_4, t1, epoch, None);
        cooldowns.record_divergent_pulls(peer, &page5, t1, epoch, None);
        assert!(page1
            .iter()
            .all(|&k| cooldowns.is_divergent_pull_cooled_down(peer, k, None, t1)));
        assert!(page2
            .iter()
            .all(|&k| cooldowns.is_divergent_pull_cooled_down(peer, k, None, t1)));
        assert!(page5
            .iter()
            .all(|&k| cooldowns.is_divergent_pull_cooled_down(peer, k, None, t1)));

        // Unrelated membership churn of >512 departing peers must NOT evict `peer`'s active epoch.
        for churn in 10_000..10_600u32 {
            cooldowns.bump_peer_epochs(&BTreeSet::from([Did::from(churn)]));
        }
        assert!(cooldowns.is_divergent_pull_cooled_down(peer, page1[0], None, t1));

        // After 30 s, expired entries prune cleanly and new pages can be admitted.
        let t2 = CooldownSample {
            now_ms: 1_200_000,
            allow_rollback_rebase: false,
        };
        assert!(!cooldowns.is_divergent_pull_cooled_down(peer, page1[0], None, t2));
        cooldowns.record_divergent_pulls(peer, &overflow_page[..512], t2, epoch, None);
        assert!(cooldowns.is_divergent_pull_cooled_down(peer, overflow_page[0], None, t2));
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
        cooldowns.record_peer_entry_pushes_sent(peer, &saturated_keys, t0, epoch, None, None);
        assert!(!cooldowns.is_peer_entry_push_cooled_down(peer, hot_overflow_key, None, t0));

        // Pushing the overflow key arms key-specific overflow throttling without starving other
        // unsent placements for the same peer.
        let token = SendAdmissionToken::new();
        cooldowns.record_peer_entry_pushes_sent(
            peer,
            &[hot_overflow_key],
            t0,
            epoch,
            None,
            Some(&token),
        );
        assert!(cooldowns.is_peer_entry_push_cooled_down(peer, hot_overflow_key, None, t0));
        assert!(!cooldowns.is_peer_entry_push_cooled_down(peer, unsent_overflow_key, None, t0));

        // Cancelling that send revokes the overflow cooldown immediately.
        token.mark_cancelled();
        cooldowns.revoke_cancelled_send(token.id(), t0);
        assert!(!cooldowns.is_peer_entry_push_cooled_down(peer, hot_overflow_key, None, t0));

        // A confirmed overflow push stays active for 30 s and expires cleanly afterward.
        let token2 = SendAdmissionToken::new();
        cooldowns.record_peer_entry_pushes_sent(
            peer,
            &[hot_overflow_key],
            t0,
            epoch,
            None,
            Some(&token2),
        );
        token2.mark_admitted();
        cooldowns.confirm_admitted_send(token2.id(), t0);
        let t1 = CooldownSample {
            now_ms: 5_015_000,
            allow_rollback_rebase: false,
        };
        assert!(cooldowns.is_peer_entry_push_cooled_down(peer, hot_overflow_key, None, t1));
        let t2 = CooldownSample {
            now_ms: 5_200_000,
            allow_rollback_rebase: false,
        };
        assert!(!cooldowns.is_peer_entry_push_cooled_down(peer, hot_overflow_key, None, t2));
    }

    /// A peeling restart (changed fingerprint) leaves `fallback_cursors` untouched and must NOT
    /// invalidate a pending rollback from an earlier in-flight fallback request; cancelling that
    /// earlier request must still restore the prior fallback cursor while keeping the peeling
    /// session intact.
    #[test]
    fn test_peeling_restart_preserves_pending_fallback_cursor_rollback() {
        let peer = Did::from(0x42u32);
        let key = (peer, ReconcileScope::AffineStorage);
        let prev_cursor = Did::from(0x10u32);
        let advanced_cursor = Did::from(0x20u32);
        let mut sessions = ReconcileSessions::default();
        let mut cooldowns = ReconcileCooldowns::default();

        // 1. Prior fallback cursor at `prev_cursor`, then a pending fallback request advances it
        //    to `advanced_cursor` and appends to the pending chain.
        sessions.put_fallback_cursor(key, prev_cursor, true);
        sessions.put_fallback_cursor(key, advanced_cursor, true);
        let fallback_send = Arc::new(SendAdmissionToken::new());
        cooldowns.record_pending_cursor_transition(key, PendingCursorTransition {
            send_id: fallback_send.id(),
            token: Arc::clone(&fallback_send),
            pinned: true,
            previous_cursor: Some(prev_cursor),
            previous_active_fallback: None,
            applied_cursor: Some(advanced_cursor),
            applied_active_fallback: None,
            recorded_at_ms: 1_000,
        });

        // 2. A round-0 peeling sketch with a changed fingerprint stores a Peeling session without
        //    touching `fallback_cursors` or superseding `fallback_send`'s rollback.
        let peeling_effect = super::super::reconcile_model::SessionEffect::Store {
            remote_fingerprint: crate::algebra::SetFingerprint::EMPTY,
            phase: SessionPhase::Peeling(Box::new(crate::algebra::RibltDecoder::from_local_items(
                std::iter::empty(),
            ))),
            updated_at_ms: 1_000,
        };
        assert!(!effect_supersedes_fallback_cursor(&peeling_effect));
        sessions.apply(key, true, peeling_effect);
        assert_eq!(sessions.fallback_cursor(&key), Some(advanced_cursor));
        assert!(sessions.entries.contains_key(&key));

        // 3. The earlier fallback request cancels before frame admission: rollback restores
        //    `prev_cursor` while leaving the active Peeling session intact.
        let (rollback_key, transition) = cooldowns
            .cancel_pending_cursor_transition(fallback_send.id())
            .expect("peeling restart must preserve pending fallback rollback");
        assert!(restore_tail_cursor_transition(
            &mut sessions,
            rollback_key,
            transition
        ));
        assert_eq!(sessions.fallback_cursor(&key), Some(prev_cursor));
        assert!(matches!(
            sessions.entries.get(&key).map(|s| &s.phase),
            Some(SessionPhase::Peeling(_))
        ));
    }

    /// A stalled multi-frame pending cursor transition must expire after
    /// `RECONCILE_SESSION_IDLE_TTL_MS`, rolling back its cursor/active fallback session and
    /// unblocking subsequent round-0 offers.
    #[test]
    fn test_expired_pending_cursor_transition_rolls_back_and_unblocks_restarts() {
        let peer = Did::from(0x43u32);
        let key = (peer, ReconcileScope::AffineStorage);
        let prev_cursor = Did::from(0x11u32);
        let stalled_cursor = Did::from(0x22u32);
        let mut sessions = ReconcileSessions::default();
        let mut cooldowns = ReconcileCooldowns::default();

        sessions.put_fallback_cursor(key, prev_cursor, true);
        sessions.apply(
            key,
            true,
            super::super::reconcile_model::SessionEffect::Store {
                remote_fingerprint: crate::algebra::SetFingerprint::EMPTY,
                phase: SessionPhase::Fallback {
                    expected_after: Some(stalled_cursor),
                    pages_remaining: 63,
                },
                updated_at_ms: 1_000,
            },
        );
        let stalled_send = Arc::new(SendAdmissionToken::new());
        let t0 = CooldownSample {
            now_ms: 1_000,
            allow_rollback_rebase: false,
        };
        let recorded_at_ms = cooldowns.advance_elapsed_clock(t0);
        cooldowns.record_pending_cursor_transition(key, PendingCursorTransition {
            send_id: stalled_send.id(),
            token: Arc::clone(&stalled_send),
            pinned: true,
            previous_cursor: Some(prev_cursor),
            previous_active_fallback: None,
            applied_cursor: Some(stalled_cursor),
            applied_active_fallback: None,
            recorded_at_ms,
        });

        // Before TTL elapses, the pending transition remains active and intact.
        let before_ttl = CooldownSample {
            now_ms: 1_000 + RECONCILE_SESSION_IDLE_TTL_MS - 1,
            allow_rollback_rebase: false,
        };
        assert!(!cooldowns.expire_pending_cursor_transitions(key, &mut sessions, before_ttl));
        assert!(cooldowns.has_pending_cursor_transition(&key));
        assert!(!stalled_send.is_cancelled());
        assert_eq!(sessions.fallback_cursor(&key), Some(stalled_cursor));

        // Once TTL elapses, expiration rolls back `stalled_cursor` to `prev_cursor`, clears the
        // stalled active Fallback session, marks the stalled pre-admission token cancelled, and
        // clears `has_pending_cursor_transition`.
        let at_ttl = CooldownSample {
            now_ms: 1_000 + RECONCILE_SESSION_IDLE_TTL_MS,
            allow_rollback_rebase: false,
        };
        assert!(cooldowns.expire_pending_cursor_transitions(key, &mut sessions, at_ttl));
        assert!(!cooldowns.has_pending_cursor_transition(&key));
        assert!(stalled_send.is_cancelled());
        assert_eq!(sessions.fallback_cursor(&key), Some(prev_cursor));
        assert!(!sessions.entries.contains_key(&key));
        // Late cancellation of the stalled send is a safe no-op.
        assert!(cooldowns
            .cancel_pending_cursor_transition(stalled_send.id())
            .is_none());
    }

    /// Cancelling a duplicate round-0 reply (`SessionEffect::Unchanged`) while `fallback_cursor`
    /// is absent (refused/evicted) and an active fallback session holds `expected_after = Some(x)`
    /// must NOT register a rollback or erase the confirmed active fallback session.
    #[test]
    fn test_cancelled_unchanged_duplicate_preserves_confirmed_active_fallback() {
        let ring = PeerRing::new_with_storage(
            Did::from(0x01u32),
            3,
            Box::new(crate::storage::MemStorage::new()),
        );
        let peer = Did::from(0x44u32);
        let key = (peer, ReconcileScope::AffineStorage);
        let confirmed_after = Did::from(0x33u32);
        let origin_epoch = ring.peer_topology_epoch(peer).unwrap();

        // Install a confirmed active Fallback session whose saved cursor was refused/evicted.
        {
            let mut sessions = ring.reconcile_sessions.lock().unwrap();
            sessions.apply(
                key,
                false,
                super::super::reconcile_model::SessionEffect::Store {
                    remote_fingerprint: crate::algebra::SetFingerprint::EMPTY,
                    phase: SessionPhase::Fallback {
                        expected_after: Some(confirmed_after),
                        pages_remaining: 63,
                    },
                    updated_at_ms: 1_000,
                },
            );
            sessions.remove_fallback_cursor(&key);
            assert_eq!(sessions.fallback_cursor(&key), None);
        }

        let dup_token = Arc::new(SendAdmissionToken::new());
        let deferred = super::super::reconcile_session_commit::DeferredReconcileSession {
            session_key: key,
            pinned: false,
            origin_epoch,
            report_hop_epoch: None,
            expected_session_revision: 0,
            effect: super::super::reconcile_model::SessionEffect::Unchanged,
        };
        assert!(ring
            .commit_ingested_reconcile_session(Some(deferred), (&[], 1_000), Some(&dup_token))
            .unwrap());
        ring.on_detached_send_cancelled(peer, uuid::Uuid::nil(), Some(&dup_token))
            .unwrap();

        let sessions = ring.reconcile_sessions.lock().unwrap();
        assert!(matches!(
            sessions.entries.get(&key).map(|s| &s.phase),
            Some(SessionPhase::Fallback {
                expected_after: Some(after),
                ..
            }) if after == &confirmed_after
        ));
    }

    /// Reusable fixture with a `ManualClock`, a `PeerRing` whose `fallback_cursors` table is
    /// saturated with 64 pinned peers, and helpers for driving real `precheck_reconcile_sketch`
    /// and `commit_ingested_reconcile_session` transitions.
    struct SaturatedFallbackFixture {
        clock: Arc<crate::utils::ManualClock>,
        ring: PeerRing,
        peer: Did,
        key: (Did, ReconcileScope),
        origin_epoch: u64,
        offer: crate::dht::reconcile::EntryReconcileSketch,
        followup_changed: crate::dht::reconcile::EntryReconcileSketch,
    }

    impl SaturatedFallbackFixture {
        fn new(initial_ms: u128) -> Self {
            let clock = Arc::new(crate::utils::ManualClock::new(initial_ms));
            let ring = PeerRing::new_with_storage(
                Did::from(0x01u32),
                3,
                Box::new(crate::storage::MemStorage::new()),
            )
            .with_clock(clock.clone());
            let peer = Did::from(0x45u32);
            let key = (peer, ReconcileScope::AffineStorage);
            let origin_epoch = ring.peer_topology_epoch(peer).unwrap();
            {
                let mut sessions = ring.reconcile_sessions.lock().unwrap();
                for i in 1u32..=64u32 {
                    sessions.put_fallback_cursor(
                        (Did::from(0x1000u32 + i), ReconcileScope::AffineStorage),
                        Did::from(i),
                        true,
                    );
                }
            }
            let offer = crate::dht::reconcile::EntryReconcileSketch {
                scope: ReconcileScope::AffineStorage,
                fingerprint: crate::algebra::SetFingerprint::of_items([
                    crate::algebra::ReconcileItem::new(
                        Did::from(0x77u32),
                        Did::from(0x77u32),
                        [7u8; 32],
                    ),
                ]),
                payload: crate::dht::reconcile::ReconcilePayload::Symbols {
                    start_index: 0,
                    symbols: crate::dht::reconcile::SymbolWindow::try_from_vec(vec![
                        crate::algebra::CodedSymbol::default(),
                    ])
                    .unwrap(),
                },
            };
            let followup_changed = crate::dht::reconcile::EntryReconcileSketch {
                scope: ReconcileScope::AffineStorage,
                fingerprint: crate::algebra::SetFingerprint::of_items([
                    crate::algebra::ReconcileItem::new(
                        Did::from(0x78u32),
                        Did::from(0x78u32),
                        [9u8; 32],
                    ),
                ]),
                payload: crate::dht::reconcile::ReconcilePayload::Symbols {
                    start_index: 4,
                    symbols: crate::dht::reconcile::SymbolWindow::try_from_vec(vec![
                        crate::algebra::CodedSymbol::default(),
                    ])
                    .unwrap(),
                },
            };
            Self {
                clock,
                ring,
                peer,
                key,
                origin_epoch,
                offer,
                followup_changed,
            }
        }

        fn seed_fallback(&self, after: Option<Did>, pages_remaining: u16, updated_at_ms: u128) {
            let mut sessions = self.ring.reconcile_sessions.lock().unwrap();
            sessions.apply(
                self.key,
                false,
                super::super::reconcile_model::SessionEffect::Store {
                    remote_fingerprint: self.offer.fingerprint,
                    phase: SessionPhase::Fallback {
                        expected_after: after,
                        pages_remaining,
                    },
                    updated_at_ms,
                },
            );
            assert_eq!(sessions.fallback_cursor(&self.key), None);
        }

        fn revision(&self) -> u64 {
            self.ring
                .reconcile_cooldowns
                .lock()
                .unwrap()
                .session_revision(&self.key)
        }

        fn commit(
            &self,
            expected_rev: u64,
            effect: super::super::reconcile_model::SessionEffect,
            now_ms: u128,
            token: Option<&Arc<SendAdmissionToken>>,
        ) -> bool {
            let deferred = super::super::reconcile_session_commit::DeferredReconcileSession {
                session_key: self.key,
                pinned: false,
                origin_epoch: self.origin_epoch,
                report_hop_epoch: None,
                expected_session_revision: expected_rev,
                effect,
            };
            self.ring
                .commit_ingested_reconcile_session(Some(deferred), (&[], now_ms), token)
                .unwrap()
        }

        fn fallback_effect(
            &self,
            after: Option<Did>,
            pages_remaining: u16,
            updated_at_ms: u128,
        ) -> super::super::reconcile_model::SessionEffect {
            super::super::reconcile_model::SessionEffect::Store {
                remote_fingerprint: self.offer.fingerprint,
                phase: SessionPhase::Fallback {
                    expected_after: after,
                    pages_remaining,
                },
                updated_at_ms,
            }
        }

        fn peeling_effect(
            &self,
            updated_at_ms: u128,
        ) -> super::super::reconcile_model::SessionEffect {
            super::super::reconcile_model::SessionEffect::Store {
                remote_fingerprint: self.offer.fingerprint,
                phase: SessionPhase::Peeling(Box::new(
                    crate::algebra::RibltDecoder::from_local_items(std::iter::empty()),
                )),
                updated_at_ms,
            }
        }

        fn active_fallback_state(&self) -> Option<(Option<Did>, u16)> {
            let sessions = self.ring.reconcile_sessions.lock().unwrap();
            match sessions.entries.get(&self.key).map(|s| &s.phase) {
                Some(SessionPhase::Fallback {
                    expected_after,
                    pages_remaining,
                }) => Some((*expected_after, *pages_remaining)),
                _ => None,
            }
        }
    }

    /// When `fallback_cursors` is saturated with pinned peers while an active fallback session
    /// holds confirmed `expected_after = Some(A)`, cancelling either an advance `A -> B` or a
    /// terminal `Remove` must restore `A` with its remaining page budget intact, and a post-TTL
    /// round-0 precheck must still resume at `A`.
    #[test]
    fn test_cancelled_fallback_advance_preserves_confirmed_active_frontier() {
        let fx = SaturatedFallbackFixture::new(1_000);
        let cursor_a = Did::from(0x31u32);
        let cursor_b = Did::from(0x32u32);
        fx.seed_fallback(Some(cursor_a), 63, 1_000);

        // Advance `cursor_a -> cursor_b` with a pending detached token, then cancel it.
        let advance_token = Arc::new(SendAdmissionToken::new());
        assert!(fx.commit(
            fx.revision(),
            fx.fallback_effect(Some(cursor_b), 62, 2_000),
            2_000,
            Some(&advance_token),
        ));
        fx.ring
            .on_detached_send_cancelled(fx.peer, uuid::Uuid::nil(), Some(&advance_token))
            .unwrap();
        assert_eq!(fx.active_fallback_state(), Some((Some(cursor_a), 63)));

        // Cancel a terminal `Remove` under the same saturation: `cursor_a` and budget must restore.
        let terminal_token = Arc::new(SendAdmissionToken::new());
        assert!(fx.commit(
            fx.revision(),
            super::super::reconcile_model::SessionEffect::Remove,
            3_000,
            Some(&terminal_token),
        ));
        assert!(!fx
            .ring
            .reconcile_sessions
            .lock()
            .unwrap()
            .entries
            .contains_key(&fx.key));
        fx.ring
            .on_detached_send_cancelled(fx.peer, uuid::Uuid::nil(), Some(&terminal_token))
            .unwrap();
        assert_eq!(fx.active_fallback_state(), Some((Some(cursor_a), 63)));

        // Drive a post-TTL round-0 offer through `ManualClock` + `precheck_reconcile_sketch`.
        let post_ttl_ms = 1_000 + RECONCILE_SESSION_IDLE_TTL_MS;
        fx.clock.set(post_ttl_ms);
        let (precheck, (resume_after, _), _) = fx
            .ring
            .precheck_reconcile_sketch(&fx.key, &fx.offer, fx.origin_epoch, None, post_ttl_ms)
            .unwrap()
            .expect("post-TTL round-0 offer must proceed");
        assert!(matches!(
            precheck,
            super::super::reconcile_model::SketchPrecheck::NeedsLocalItems {
                fallback_pages_remaining: None
            }
        ));
        assert_eq!(resume_after, Some(cursor_a));
    }

    /// Under pinned cursor-table saturation, transitioning from confirmed `Fallback(A)` to
    /// `Peeling` (and receiving `SessionEffect::Unchanged` or cancelling a terminal `Remove` or a
    /// `FIRST_FRAME_CLAIMED` advance `A -> B`) must preserve confirmed `cursor_a` across restarts.
    #[test]
    fn test_peeling_restart_and_unchanged_preserve_saturated_fallback_cursor() {
        let fx = SaturatedFallbackFixture::new(1_000);
        let cursor_a = Did::from(0x31u32);
        let cursor_b = Did::from(0x32u32);
        fx.seed_fallback(Some(cursor_a), 63, 1_000);

        let t_peel = 1_000 + RECONCILE_SESSION_IDLE_TTL_MS;
        fx.clock.set(t_peel);
        assert!(fx.commit(fx.revision(), fx.peeling_effect(t_peel), t_peel, None));

        // Duplicate `SessionEffect::Unchanged` must not erase `peeling_resume_cursors`.
        assert!(fx.commit(
            fx.revision(),
            super::super::reconcile_model::SessionEffect::Unchanged,
            t_peel + 100,
            None,
        ));

        // Nonzero symbol window triggering fallback from Peeling must resume from `Some(cursor_a)`.
        let (fallback_precheck, (fallback_resume, _), _) = fx
            .ring
            .precheck_reconcile_sketch(
                &fx.key,
                &fx.followup_changed,
                fx.origin_epoch,
                None,
                t_peel + 500,
            )
            .unwrap()
            .expect("followup nonzero window must settle into fallback");
        assert_eq!(fallback_resume, Some(cursor_a));
        assert!(matches!(
            fallback_precheck,
            super::super::reconcile_model::SketchPrecheck::Settled {
                reply: Some(crate::dht::reconcile::EntryReconcileRequest {
                    continuation: crate::dht::reconcile::ReconcileContinuation::FallbackItems {
                        after,
                    },
                    ..
                }),
                ..
            } if after == Some(cursor_a)
        ));

        // Cancelling a pending terminal `Remove` directly from `Peeling` restores `cursor_a`.
        let peel_remove_token = Arc::new(SendAdmissionToken::new());
        assert!(fx.commit(
            fx.revision(),
            super::super::reconcile_model::SessionEffect::Remove,
            t_peel + 600,
            Some(&peel_remove_token),
        ));
        fx.ring
            .on_detached_send_cancelled(fx.peer, uuid::Uuid::nil(), Some(&peel_remove_token))
            .unwrap();
        assert_eq!(
            fx.active_fallback_state().map(|(a, _)| a),
            Some(Some(cursor_a))
        );

        // A `FIRST_FRAME_CLAIMED` advance `A -> B` that outlives TTL and later fails after a
        // `Peeling` restart must still fall back to confirmed `cursor_a` (not speculative `B`).
        let claimed_advance = Arc::new(SendAdmissionToken::new());
        assert!(fx.commit(
            fx.revision(),
            fx.fallback_effect(Some(cursor_b), 62, 200_000),
            200_000,
            Some(&claimed_advance),
        ));
        assert_eq!(claimed_advance.try_claim_first_frame(), Some(true));
        let t_over = 200_000 + RECONCILE_SESSION_IDLE_TTL_MS;
        fx.clock.set(t_over);
        assert!(fx.commit(fx.revision(), fx.peeling_effect(t_over), t_over, None));
        fx.ring
            .on_detached_send_cancelled(fx.peer, uuid::Uuid::nil(), Some(&claimed_advance))
            .unwrap();
        let (_, (resume_after_fail, _), _) = fx
            .ring
            .precheck_reconcile_sketch(
                &fx.key,
                &fx.followup_changed,
                fx.origin_epoch,
                None,
                t_over + 100,
            )
            .unwrap()
            .expect("fallback after failed claimed advance must proceed");
        assert_eq!(resume_after_fail, Some(cursor_a));
    }

    /// Late confirmation of a `FIRST_FRAME_CLAIMED` advance (`A -> B` or first-page `None -> B`)
    /// while `Peeling` is active must propagate `B` into `peeling_resume_cursors`, and a stale
    /// `origin_epoch` precheck must return `Ok(None)`.
    #[test]
    fn test_late_confirmation_over_peeling_and_first_page_advances_resume_cursor() {
        let fx = SaturatedFallbackFixture::new(300_000);
        let cursor_a = Did::from(0x31u32);
        let cursor_b = Did::from(0x32u32);
        fx.seed_fallback(Some(cursor_a), 63, 300_000);

        let late_confirm_tok = Arc::new(SendAdmissionToken::new());
        assert!(fx.commit(
            fx.revision(),
            fx.fallback_effect(Some(cursor_b), 62, 300_000),
            300_000,
            Some(&late_confirm_tok),
        ));
        assert_eq!(late_confirm_tok.try_claim_first_frame(), Some(true));
        let t_peel = 300_000 + RECONCILE_SESSION_IDLE_TTL_MS;
        fx.clock.set(t_peel);
        assert!(fx.commit(fx.revision(), fx.peeling_effect(t_peel), t_peel, None));
        fx.ring
            .on_detached_send_admitted(Some(&late_confirm_tok))
            .unwrap();
        let (_, (resume_after_confirm, _), _) = fx
            .ring
            .precheck_reconcile_sketch(
                &fx.key,
                &fx.followup_changed,
                fx.origin_epoch,
                None,
                t_peel + 100,
            )
            .unwrap()
            .expect("fallback after late confirmed advance must proceed");
        assert_eq!(resume_after_confirm, Some(cursor_b));

        // First-page case (`None -> cursor_b`) on a fresh fixture with no prior session.
        let fx_first = SaturatedFallbackFixture::new(400_000);
        let first_page_tok = Arc::new(SendAdmissionToken::new());
        assert!(fx_first.commit(
            fx_first.revision(),
            fx_first.fallback_effect(Some(cursor_b), 63, 400_000),
            400_000,
            Some(&first_page_tok),
        ));
        assert_eq!(first_page_tok.try_claim_first_frame(), Some(true));
        let t_first_peel = 400_000 + RECONCILE_SESSION_IDLE_TTL_MS;
        fx_first.clock.set(t_first_peel);
        assert!(fx_first.commit(
            fx_first.revision(),
            fx_first.peeling_effect(t_first_peel),
            t_first_peel,
            None,
        ));
        fx_first
            .ring
            .on_detached_send_admitted(Some(&first_page_tok))
            .unwrap();
        let (_, (resume_after_first_confirm, _), _) = fx_first
            .ring
            .precheck_reconcile_sketch(
                &fx_first.key,
                &fx_first.followup_changed,
                fx_first.origin_epoch,
                None,
                t_first_peel + 100,
            )
            .unwrap()
            .expect("fallback after late-confirmed first page must proceed");
        assert_eq!(resume_after_first_confirm, Some(cursor_b));

        // A stale `origin_epoch` must return `Ok(None)` without mutating state.
        assert!(fx_first
            .ring
            .precheck_reconcile_sketch(
                &fx_first.key,
                &fx_first.followup_changed,
                fx_first.origin_epoch.wrapping_add(99),
                None,
                t_first_peel + 200,
            )
            .unwrap()
            .is_none());
    }

    /// Late confirmation of `A -> B` (with remaining page budget 62) over an initial `Fallback`
    /// retry must fence stale retries, propagate `B` with its remaining budget `62` (not reset to
    /// `64`), and rebase surviving rollback snapshots so cancelling a subsequent `B -> C` or
    /// `A -> C` restores `(Some(B), 62)`.
    #[test]
    fn test_late_confirmation_over_fallback_retry_fences_and_rebases_budget() {
        let fx = SaturatedFallbackFixture::new(500_000);
        let cursor_a = Did::from(0x31u32);
        let cursor_b = Did::from(0x32u32);
        let cursor_c = Did::from(0x33u32);
        fx.seed_fallback(Some(cursor_a), 63, 500_000);

        let fb_retry_tok = Arc::new(SendAdmissionToken::new());
        assert!(fx.commit(
            fx.revision(),
            fx.fallback_effect(Some(cursor_b), 62, 500_000),
            500_000,
            Some(&fb_retry_tok),
        ));
        assert_eq!(fb_retry_tok.try_claim_first_frame(), Some(true));
        let t_retry = 500_000 + RECONCILE_SESSION_IDLE_TTL_MS;
        fx.clock.set(t_retry);
        assert!(fx.commit(
            fx.revision(),
            fx.fallback_effect(Some(cursor_a), 64, t_retry),
            t_retry,
            None,
        ));
        let rev_before_confirm = fx.revision();
        fx.ring
            .on_detached_send_admitted(Some(&fb_retry_tok))
            .unwrap();

        // Confirming `fb_retry_tok` fences a concurrent non-superseding retry prechecked against A.
        assert!(!fx.commit(
            rev_before_confirm,
            fx.fallback_effect(Some(cursor_a), 64, t_retry + 50),
            t_retry + 50,
            None,
        ));
        let (_, (resume_after_fb_confirm, _), rev_after_fb_confirm) = fx
            .ring
            .precheck_reconcile_sketch(
                &fx.key,
                &fx.followup_changed,
                fx.origin_epoch,
                None,
                t_retry + 100,
            )
            .unwrap()
            .expect("fallback after late confirmation over initial retry must proceed");
        assert_eq!(resume_after_fb_confirm, Some(cursor_b));

        // Cancelling a subsequent `B -> C` advance must restore `cursor_b` with budget `62`.
        let adv_c_tok = Arc::new(SendAdmissionToken::new());
        assert!(fx.commit(
            rev_after_fb_confirm,
            fx.fallback_effect(Some(cursor_c), 61, t_retry + 150),
            t_retry + 150,
            Some(&adv_c_tok),
        ));
        fx.ring
            .on_detached_send_cancelled(fx.peer, uuid::Uuid::nil(), Some(&adv_c_tok))
            .unwrap();
        assert_eq!(fx.active_fallback_state(), Some((Some(cursor_b), 62)));

        // Independent rebase check: pending `A -> B` (budget 62), retry installs `A`, pending
        // `A -> C`, then `B` confirms -> rebases `C`'s rollback to `(Some(B), 62)`.
        let fx_rebase = SaturatedFallbackFixture::new(600_000);
        fx_rebase.seed_fallback(Some(cursor_a), 63, 600_000);
        let tok_b = Arc::new(SendAdmissionToken::new());
        assert!(fx_rebase.commit(
            fx_rebase.revision(),
            fx_rebase.fallback_effect(Some(cursor_b), 62, 600_000),
            600_000,
            Some(&tok_b),
        ));
        let t_reb = 600_000 + RECONCILE_SESSION_IDLE_TTL_MS;
        fx_rebase.clock.set(t_reb);
        assert!(fx_rebase.commit(
            fx_rebase.revision(),
            fx_rebase.fallback_effect(Some(cursor_a), 64, t_reb),
            t_reb,
            None,
        ));
        let tok_c = Arc::new(SendAdmissionToken::new());
        assert!(fx_rebase.commit(
            fx_rebase.revision(),
            fx_rebase.fallback_effect(Some(cursor_c), 63, t_reb + 10),
            t_reb + 10,
            Some(&tok_c),
        ));
        fx_rebase
            .ring
            .on_detached_send_admitted(Some(&tok_b))
            .unwrap();
        fx_rebase
            .ring
            .on_detached_send_cancelled(fx_rebase.peer, uuid::Uuid::nil(), Some(&tok_c))
            .unwrap();
        assert_eq!(
            fx_rebase.active_fallback_state(),
            Some((Some(cursor_b), 62))
        );

        // Changed-fingerprint rebase under saturation: old-fp `A -> B` (62) confirms while new-fp
        // retry `(A, 64)` already queued `A -> C` (63); cancelling `C` must restore `(B, 64)` so
        // shrunk-snapshot wraparound remains eligible, AND a standalone changed-fingerprint restart
        // `(A, 64)` over a stale `(A, 63)` override must restore `(A, 64)` on cancel.
        let new_fp = fx_rebase.followup_changed.fingerprint;
        let fx_fp_rebase = SaturatedFallbackFixture::new(650_000);
        fx_fp_rebase.seed_fallback(Some(cursor_a), 63, 650_000);
        let tok_old_b = Arc::new(SendAdmissionToken::new());
        assert!(fx_fp_rebase.commit(
            fx_fp_rebase.revision(),
            fx_fp_rebase.fallback_effect(Some(cursor_b), 62, 650_000),
            650_000,
            Some(&tok_old_b),
        ));
        let t_new = 650_000 + RECONCILE_SESSION_IDLE_TTL_MS;
        fx_fp_rebase.clock.set(t_new);
        assert!(fx_fp_rebase.commit(
            fx_fp_rebase.revision(),
            super::super::reconcile_model::SessionEffect::Store {
                remote_fingerprint: new_fp,
                phase: SessionPhase::Fallback {
                    expected_after: Some(cursor_a),
                    pages_remaining: 64,
                },
                updated_at_ms: t_new,
            },
            t_new,
            None,
        ));
        let tok_new_c = Arc::new(SendAdmissionToken::new());
        assert!(fx_fp_rebase.commit(
            fx_fp_rebase.revision(),
            super::super::reconcile_model::SessionEffect::Store {
                remote_fingerprint: new_fp,
                phase: SessionPhase::Fallback {
                    expected_after: Some(cursor_c),
                    pages_remaining: 63,
                },
                updated_at_ms: t_new + 10,
            },
            t_new + 10,
            Some(&tok_new_c),
        ));
        fx_fp_rebase
            .ring
            .on_detached_send_admitted(Some(&tok_old_b))
            .unwrap();
        fx_fp_rebase
            .ring
            .on_detached_send_cancelled(fx_fp_rebase.peer, uuid::Uuid::nil(), Some(&tok_new_c))
            .unwrap();
        assert_eq!(
            fx_fp_rebase.active_fallback_state(),
            Some((Some(cursor_b), 64))
        );

        // Saturated changed-fingerprint restart `(A, 64)` over `(A, 63)` override: cancelling next
        // page `A -> C` must preserve budget `64` (not downgrade to `63`).
        let fx_sat_wrap = SaturatedFallbackFixture::new(660_000);
        fx_sat_wrap.seed_fallback(Some(cursor_a), 63, 660_000);
        assert!(fx_sat_wrap.commit(
            fx_sat_wrap.revision(),
            super::super::reconcile_model::SessionEffect::Store {
                remote_fingerprint: new_fp,
                phase: SessionPhase::Fallback {
                    expected_after: Some(cursor_a),
                    pages_remaining: 64,
                },
                updated_at_ms: 660_100,
            },
            660_100,
            None,
        ));
        let tok_wrap_c = Arc::new(SendAdmissionToken::new());
        assert!(fx_sat_wrap.commit(
            fx_sat_wrap.revision(),
            super::super::reconcile_model::SessionEffect::Store {
                remote_fingerprint: new_fp,
                phase: SessionPhase::Fallback {
                    expected_after: Some(cursor_c),
                    pages_remaining: 63,
                },
                updated_at_ms: 660_200,
            },
            660_200,
            Some(&tok_wrap_c),
        ));
        fx_sat_wrap
            .ring
            .on_detached_send_cancelled(fx_sat_wrap.peer, uuid::Uuid::nil(), Some(&tok_wrap_c))
            .unwrap();
        assert_eq!(
            fx_sat_wrap.active_fallback_state(),
            Some((Some(cursor_a), 64))
        );

        // Saturated changed-fingerprint `Peeling` restart over `(A, 63)` must reset the stored
        // peeling resume budget to `64` so cancelling a terminal `Remove` from that peeling
        // session restores `(A, 64)` (preserving wraparound eligibility for a shrunk snapshot).
        let fx_peel_fp = SaturatedFallbackFixture::new(670_000);
        fx_peel_fp.seed_fallback(Some(cursor_a), 63, 670_000);
        assert!(fx_peel_fp.commit(
            fx_peel_fp.revision(),
            super::super::reconcile_model::SessionEffect::Store {
                remote_fingerprint: new_fp,
                phase: SessionPhase::Peeling(Box::new(
                    crate::algebra::RibltDecoder::from_local_items(std::iter::empty()),
                )),
                updated_at_ms: 670_100,
            },
            670_100,
            None,
        ));
        let tok_peel_rm = Arc::new(SendAdmissionToken::new());
        assert!(fx_peel_fp.commit(
            fx_peel_fp.revision(),
            super::super::reconcile_model::SessionEffect::Remove,
            670_200,
            Some(&tok_peel_rm),
        ));
        fx_peel_fp
            .ring
            .on_detached_send_cancelled(fx_peel_fp.peer, uuid::Uuid::nil(), Some(&tok_peel_rm))
            .unwrap();
        assert_eq!(
            fx_peel_fp.active_fallback_state(),
            Some((Some(cursor_a), 64))
        );

        // When a newer transition confirms while an older predecessor is still `PENDING`, the
        // predecessor's token MUST be cancelled and its provisional pull cooldown revoked.
        let fx_supersede = SaturatedFallbackFixture::new(680_000);
        fx_supersede.seed_fallback(Some(cursor_a), 63, 680_000);
        let tok_stale_pred = Arc::new(SendAdmissionToken::new());
        let pulled_key = Did::from(0x55u32);
        assert!(fx_supersede
            .ring
            .commit_ingested_reconcile_session(
                Some(
                    super::super::reconcile_session_commit::DeferredReconcileSession {
                        session_key: fx_supersede.key,
                        pinned: false,
                        origin_epoch: fx_supersede.origin_epoch,
                        report_hop_epoch: None,
                        expected_session_revision: fx_supersede.revision(),
                        effect: fx_supersede.fallback_effect(Some(cursor_b), 62, 680_000),
                    }
                ),
                (&[pulled_key], 680_000),
                Some(&tok_stale_pred),
            )
            .unwrap());
        let tok_replacement = Arc::new(SendAdmissionToken::new());
        assert!(fx_supersede.commit(
            fx_supersede.revision(),
            fx_supersede.fallback_effect(Some(cursor_c), 61, 680_100),
            680_100,
            Some(&tok_replacement),
        ));
        fx_supersede
            .ring
            .on_detached_send_admitted(Some(&tok_replacement))
            .unwrap();
        assert!(tok_stale_pred.is_cancelled());
        assert!(!fx_supersede
            .ring
            .is_divergent_reconcile_pull_cooled_down(fx_supersede.peer, pulled_key, None, 680_100)
            .unwrap());

        // Synchronous convergence (`Remove` with `token: None`) must ALSO cancel any still-PENDING
        // predecessor and revoke its provisional pull cooldown.
        let fx_sync_conv = SaturatedFallbackFixture::new(690_000);
        fx_sync_conv.seed_fallback(Some(cursor_a), 63, 690_000);
        let tok_sync_pred = Arc::new(SendAdmissionToken::new());
        assert!(fx_sync_conv
            .ring
            .commit_ingested_reconcile_session(
                Some(
                    super::super::reconcile_session_commit::DeferredReconcileSession {
                        session_key: fx_sync_conv.key,
                        pinned: false,
                        origin_epoch: fx_sync_conv.origin_epoch,
                        report_hop_epoch: None,
                        expected_session_revision: fx_sync_conv.revision(),
                        effect: fx_sync_conv.fallback_effect(Some(cursor_b), 62, 690_000),
                    }
                ),
                (&[pulled_key], 690_000),
                Some(&tok_sync_pred),
            )
            .unwrap());
        assert!(fx_sync_conv.commit(
            fx_sync_conv.revision(),
            super::super::reconcile_model::SessionEffect::Remove,
            690_100,
            None,
        ));
        assert!(tok_sync_pred.is_cancelled());
        assert!(!fx_sync_conv
            .ring
            .is_divergent_reconcile_pull_cooled_down(fx_sync_conv.peer, pulled_key, None, 690_100)
            .unwrap());

        // Late confirmation of old-fp `A -> B` (62) while a newer-fp `Peeling` session is active
        // under saturation must rebase the peeling resume budget to `64` so cancelling a terminal
        // `Remove` from that peeling session restores `(B, 64)`.
        let fx_late_peel = SaturatedFallbackFixture::new(695_000);
        fx_late_peel.seed_fallback(Some(cursor_a), 63, 695_000);
        let tok_late_b = Arc::new(SendAdmissionToken::new());
        assert!(fx_late_peel.commit(
            fx_late_peel.revision(),
            fx_late_peel.fallback_effect(Some(cursor_b), 62, 695_000),
            695_000,
            Some(&tok_late_b),
        ));
        assert_eq!(tok_late_b.try_claim_first_frame(), Some(true));
        let t_lp = 695_000 + RECONCILE_SESSION_IDLE_TTL_MS;
        fx_late_peel.clock.set(t_lp);
        assert!(fx_late_peel.commit(
            fx_late_peel.revision(),
            super::super::reconcile_model::SessionEffect::Store {
                remote_fingerprint: new_fp,
                phase: SessionPhase::Peeling(Box::new(
                    crate::algebra::RibltDecoder::from_local_items(std::iter::empty()),
                )),
                updated_at_ms: t_lp,
            },
            t_lp,
            None,
        ));
        fx_late_peel
            .ring
            .on_detached_send_admitted(Some(&tok_late_b))
            .unwrap();
        let tok_lp_rm = Arc::new(SendAdmissionToken::new());
        assert!(fx_late_peel.commit(
            fx_late_peel.revision(),
            super::super::reconcile_model::SessionEffect::Remove,
            t_lp + 50,
            Some(&tok_lp_rm),
        ));
        fx_late_peel
            .ring
            .on_detached_send_cancelled(fx_late_peel.peer, uuid::Uuid::nil(), Some(&tok_lp_rm))
            .unwrap();
        assert_eq!(
            fx_late_peel.active_fallback_state(),
            Some((Some(cursor_b), 64))
        );

        // Out-of-order cancel splice: confirmed `(A, 63)` (old_fp), pending `A -> B`, then new-fp
        // retry installs `(A, 64)` and queues `A -> C` (63). Cancelling `B` FIRST then `C` must
        // preserve `new_fp` and restore `(A, 64)` (not old_fp's `63`).
        let fx_ooo_cancel = SaturatedFallbackFixture::new(698_000);
        fx_ooo_cancel.seed_fallback(Some(cursor_a), 63, 698_000);
        let tok_ooo_b = Arc::new(SendAdmissionToken::new());
        assert!(fx_ooo_cancel.commit(
            fx_ooo_cancel.revision(),
            fx_ooo_cancel.fallback_effect(Some(cursor_b), 62, 698_000),
            698_000,
            Some(&tok_ooo_b),
        ));
        let t_oc = 698_000 + RECONCILE_SESSION_IDLE_TTL_MS;
        fx_ooo_cancel.clock.set(t_oc);
        assert!(fx_ooo_cancel.commit(
            fx_ooo_cancel.revision(),
            super::super::reconcile_model::SessionEffect::Store {
                remote_fingerprint: new_fp,
                phase: SessionPhase::Fallback {
                    expected_after: Some(cursor_a),
                    pages_remaining: 64,
                },
                updated_at_ms: t_oc,
            },
            t_oc,
            None,
        ));
        let tok_ooo_c = Arc::new(SendAdmissionToken::new());
        assert!(fx_ooo_cancel.commit(
            fx_ooo_cancel.revision(),
            super::super::reconcile_model::SessionEffect::Store {
                remote_fingerprint: new_fp,
                phase: SessionPhase::Fallback {
                    expected_after: Some(cursor_c),
                    pages_remaining: 63,
                },
                updated_at_ms: t_oc + 10,
            },
            t_oc + 10,
            Some(&tok_ooo_c),
        ));
        // Cancel predecessor `B` BEFORE successor `C`.
        // First, while both `B` (old_fp) and `C` (new_fp) are pending, a route-switch retry for
        // `new_fp` on another hop must reset its budget to `64` (not inherit `old_fp`'s `63`).
        let hop_alt = Did::from(0x98u32);
        let hop_alt_epoch = fx_ooo_cancel.ring.peer_topology_epoch(hop_alt).unwrap();
        let new_fp_offer = crate::dht::reconcile::EntryReconcileSketch {
            scope: ReconcileScope::AffineStorage,
            fingerprint: new_fp,
            payload: fx_ooo_cancel.offer.payload.clone(),
        };
        let (new_fp_retry_precheck, (new_fp_retry_resume, _), _) = fx_ooo_cancel
            .ring
            .precheck_reconcile_sketch(
                &fx_ooo_cancel.key,
                &new_fp_offer,
                fx_ooo_cancel.origin_epoch,
                Some((hop_alt, hop_alt_epoch)),
                t_oc + 20,
            )
            .unwrap()
            .expect("changed-fingerprint route-switch retry must proceed");
        assert_eq!(new_fp_retry_resume, Some(cursor_a));
        assert!(matches!(
            new_fp_retry_precheck,
            super::super::reconcile_model::SketchPrecheck::Settled {
                session: super::super::reconcile_model::SessionEffect::RestoreFallback(
                    _,
                    Some(after),
                    64,
                    _,
                ),
                ..
            } if after == cursor_a
        ));
        fx_ooo_cancel
            .ring
            .on_detached_send_cancelled(fx_ooo_cancel.peer, uuid::Uuid::nil(), Some(&tok_ooo_b))
            .unwrap();
        fx_ooo_cancel
            .ring
            .on_detached_send_cancelled(fx_ooo_cancel.peer, uuid::Uuid::nil(), Some(&tok_ooo_c))
            .unwrap();
        assert_eq!(
            fx_ooo_cancel.active_fallback_state(),
            Some((Some(cursor_a), 64))
        );
        assert_eq!(
            fx_ooo_cancel
                .ring
                .reconcile_sessions
                .lock()
                .unwrap()
                .entries
                .get(&fx_ooo_cancel.key)
                .map(|s| s.remote_fingerprint),
            Some(new_fp)
        );
    }

    /// Superseding fallback continuations commit across predecessor confirmation; late-confirmed
    /// terminal `Remove` records an explicit empty frontier (`None`); first-page rebase populates
    /// a missing rollback snapshot with its preserved page budget; and out-of-order terminal
    /// confirmation clears a restored retry cursor.
    #[test]
    fn test_superseding_continuation_and_out_of_order_terminal_removal() {
        let cursor_b = Did::from(0x32u32);
        let cursor_c = Did::from(0x33u32);
        let cursor_d = Did::from(0x34u32);

        // 1. Superseding continuation commits even if predecessor confirms during async reads.
        let fx_cont = SaturatedFallbackFixture::new(700_000);
        fx_cont.seed_fallback(Some(cursor_b), 63, 700_000);
        let pred_tok = Arc::new(SendAdmissionToken::new());
        assert!(fx_cont.commit(
            fx_cont.revision(),
            fx_cont.fallback_effect(Some(cursor_c), 62, 700_000),
            700_000,
            Some(&pred_tok),
        ));
        let rev_during_read = fx_cont.revision();
        fx_cont
            .ring
            .on_detached_send_admitted(Some(&pred_tok))
            .unwrap();
        assert!(fx_cont.commit(
            rev_during_read,
            fx_cont.fallback_effect(Some(cursor_d), 61, 700_100),
            700_100,
            None,
        ));

        // 2. Late-confirmed terminal `Remove` over an initial retry resolves `resume_after == None`.
        let term_tok = Arc::new(SendAdmissionToken::new());
        assert!(fx_cont.commit(
            fx_cont.revision(),
            super::super::reconcile_model::SessionEffect::Remove,
            800_000,
            Some(&term_tok),
        ));
        let t_term = 800_000 + RECONCILE_SESSION_IDLE_TTL_MS;
        fx_cont.clock.set(t_term);
        assert!(fx_cont.commit(
            fx_cont.revision(),
            fx_cont.fallback_effect(Some(cursor_d), 64, t_term),
            t_term,
            None,
        ));
        fx_cont
            .ring
            .on_detached_send_admitted(Some(&term_tok))
            .unwrap();
        let (_, (resume_after_term, _), _) = fx_cont
            .ring
            .precheck_reconcile_sketch(
                &fx_cont.key,
                &fx_cont.followup_changed,
                fx_cont.origin_epoch,
                None,
                t_term + 100,
            )
            .unwrap()
            .expect("precheck after late-confirmed terminal removal must proceed");
        assert_eq!(resume_after_term, None);

        // 3. First-page rebase (`None -> B`, budget 63): confirming `B` populates `C`'s missing
        //    rollback snapshot with `(Some(B), 63)`.
        let fx_fp = SaturatedFallbackFixture::new(900_000);
        let tok_fp_b = Arc::new(SendAdmissionToken::new());
        assert!(fx_fp.commit(
            fx_fp.revision(),
            fx_fp.fallback_effect(Some(cursor_b), 63, 900_000),
            900_000,
            Some(&tok_fp_b),
        ));
        assert_eq!(tok_fp_b.try_claim_first_frame(), Some(true));
        let t_fp = 900_000 + RECONCILE_SESSION_IDLE_TTL_MS;
        fx_fp.clock.set(t_fp);
        let (_, (retry_resume, _), rev_fp1) = fx_fp
            .ring
            .precheck_reconcile_sketch(&fx_fp.key, &fx_fp.offer, fx_fp.origin_epoch, None, t_fp)
            .unwrap()
            .expect("claimed first-page retry past TTL must pass precheck");
        assert_eq!(retry_resume, None);
        let tok_fp_c = Arc::new(SendAdmissionToken::new());
        assert!(fx_fp.commit(
            rev_fp1,
            fx_fp.fallback_effect(Some(cursor_c), 63, t_fp),
            t_fp,
            Some(&tok_fp_c),
        ));
        fx_fp
            .ring
            .on_detached_send_admitted(Some(&tok_fp_b))
            .unwrap();
        fx_fp
            .ring
            .on_detached_send_cancelled(fx_fp.peer, uuid::Uuid::nil(), Some(&tok_fp_c))
            .unwrap();
        assert_eq!(fx_fp.active_fallback_state(), Some((Some(cursor_b), 63)));

        // 4. Out-of-order settlement: retry `B -> C` cancels first (restoring `B`), then original
        //    terminal `Remove` confirms -> must clear `B` so next precheck resolves `None`.
        let fx_ooo = SaturatedFallbackFixture::new(1_000_000);
        fx_ooo.seed_fallback(Some(cursor_b), 63, 1_000_000);
        let tok_ooo_remove = Arc::new(SendAdmissionToken::new());
        assert!(fx_ooo.commit(
            fx_ooo.revision(),
            super::super::reconcile_model::SessionEffect::Remove,
            1_000_000,
            Some(&tok_ooo_remove),
        ));
        assert_eq!(tok_ooo_remove.try_claim_first_frame(), Some(true));
        let t_ooo = 1_000_000 + RECONCILE_SESSION_IDLE_TTL_MS;
        fx_ooo.clock.set(t_ooo);
        let (_, (ooo_retry_resume, _), rev_ooo1) = fx_ooo
            .ring
            .precheck_reconcile_sketch(&fx_ooo.key, &fx_ooo.offer, fx_ooo.origin_epoch, None, t_ooo)
            .unwrap()
            .expect("retry past TTL must pass precheck");
        assert_eq!(ooo_retry_resume, Some(cursor_b));
        let tok_ooo_c = Arc::new(SendAdmissionToken::new());
        assert!(fx_ooo.commit(
            rev_ooo1,
            fx_ooo.fallback_effect(Some(cursor_c), 62, t_ooo),
            t_ooo,
            Some(&tok_ooo_c),
        ));
        fx_ooo
            .ring
            .on_detached_send_cancelled(fx_ooo.peer, uuid::Uuid::nil(), Some(&tok_ooo_c))
            .unwrap();
        fx_ooo
            .ring
            .on_detached_send_admitted(Some(&tok_ooo_remove))
            .unwrap();
        let (_, (resume_after_ooo_remove, _), _) = fx_ooo
            .ring
            .precheck_reconcile_sketch(
                &fx_ooo.key,
                &fx_ooo.followup_changed,
                fx_ooo.origin_epoch,
                None,
                t_ooo + 100,
            )
            .unwrap()
            .expect("precheck after out-of-order terminal removal must proceed");
        assert_eq!(resume_after_ooo_remove, None);
    }

    /// On an unsaturated table:
    /// 1. Late confirmation of `A -> B` after a route-switch retry reverted the active session to
    ///    `A` must reconcile the active session to `(Some(B), 62)` so cancelling a subsequent
    ///    `B -> C` restores `(Some(B), 62)` instead of `A`.
    /// 2. Cancelling a first-page `None -> B` advance from an initial `Fallback { None, 64 }`
    ///    session must restore `(None, 64)` (and a route-switch retry before cancellation must
    ///    preserve budget `64`, not inherit speculative `63`).
    #[test]
    fn test_unsaturated_late_confirm_and_initial_first_page_cancel_preserve_active_session() {
        use super::super::reconcile_model::MAX_RECONCILE_FALLBACK_PAGES;
        let clock = Arc::new(crate::utils::ManualClock::new(1_000));
        let ring = PeerRing::new_with_storage(
            Did::from(0x01u32),
            3,
            Box::new(crate::storage::MemStorage::new()),
        )
        .with_clock(clock.clone());
        let peer = Did::from(0x46u32);
        let key = (peer, ReconcileScope::AffineStorage);
        let origin_epoch = ring.peer_topology_epoch(peer).unwrap();
        let cursor_a = Did::from(0x31u32);
        let cursor_b = Did::from(0x32u32);
        let cursor_c = Did::from(0x33u32);
        let offer = crate::dht::reconcile::EntryReconcileSketch {
            scope: ReconcileScope::AffineStorage,
            fingerprint: crate::algebra::SetFingerprint::of_items([
                crate::algebra::ReconcileItem::new(
                    Did::from(0x77u32),
                    Did::from(0x77u32),
                    [7u8; 32],
                ),
            ]),
            payload: crate::dht::reconcile::ReconcilePayload::Symbols {
                start_index: 0,
                symbols: crate::dht::reconcile::SymbolWindow::try_from_vec(vec![
                    crate::algebra::CodedSymbol::default(),
                ])
                .unwrap(),
            },
        };
        let active_state = || {
            let sessions = ring.reconcile_sessions.lock().unwrap();
            match sessions.entries.get(&key).map(|s| &s.phase) {
                Some(SessionPhase::Fallback {
                    expected_after,
                    pages_remaining,
                }) => Some((*expected_after, *pages_remaining)),
                _ => None,
            }
        };

        // 1. Unsaturated `A -> B` pending, route-switch retry reverts active session to `(A, 63)`,
        //    then `A -> B` confirms -> active session must reconcile to `(B, 62)`.
        {
            let mut sessions = ring.reconcile_sessions.lock().unwrap();
            sessions.apply(
                key,
                true,
                super::super::reconcile_model::SessionEffect::Store {
                    remote_fingerprint: offer.fingerprint,
                    phase: SessionPhase::Fallback {
                        expected_after: Some(cursor_a),
                        pages_remaining: 63,
                    },
                    updated_at_ms: 1_000,
                },
            );
        }
        let tok_ab = Arc::new(SendAdmissionToken::new());
        let rev0 = ring
            .reconcile_cooldowns
            .lock()
            .unwrap()
            .session_revision(&key);
        assert!(ring
            .commit_ingested_reconcile_session(
                Some(
                    super::super::reconcile_session_commit::DeferredReconcileSession {
                        session_key: key,
                        pinned: true,
                        origin_epoch,
                        report_hop_epoch: None,
                        expected_session_revision: rev0,
                        effect: super::super::reconcile_model::SessionEffect::Store {
                            remote_fingerprint: offer.fingerprint,
                            phase: SessionPhase::Fallback {
                                expected_after: Some(cursor_b),
                                pages_remaining: 62,
                            },
                            updated_at_ms: 1_000,
                        },
                    }
                ),
                (&[], 1_000),
                Some(&tok_ab),
            )
            .unwrap());
        let rev1 = ring
            .reconcile_cooldowns
            .lock()
            .unwrap()
            .session_revision(&key);
        assert!(ring
            .commit_ingested_reconcile_session(
                Some(
                    super::super::reconcile_session_commit::DeferredReconcileSession {
                        session_key: key,
                        pinned: true,
                        origin_epoch,
                        report_hop_epoch: None,
                        expected_session_revision: rev1,
                        effect: super::super::reconcile_model::SessionEffect::RestoreFallback(
                            offer.fingerprint,
                            Some(cursor_a),
                            63,
                            1_100,
                        ),
                    }
                ),
                (&[], 1_100),
                None,
            )
            .unwrap());
        assert_eq!(active_state(), Some((Some(cursor_a), 63)));
        ring.on_detached_send_admitted(Some(&tok_ab)).unwrap();
        assert_eq!(active_state(), Some((Some(cursor_b), 62)));
        let rev2 = ring
            .reconcile_cooldowns
            .lock()
            .unwrap()
            .session_revision(&key);
        let tok_bc = Arc::new(SendAdmissionToken::new());
        assert!(ring
            .commit_ingested_reconcile_session(
                Some(
                    super::super::reconcile_session_commit::DeferredReconcileSession {
                        session_key: key,
                        pinned: true,
                        origin_epoch,
                        report_hop_epoch: None,
                        expected_session_revision: rev2,
                        effect: super::super::reconcile_model::SessionEffect::Store {
                            remote_fingerprint: offer.fingerprint,
                            phase: SessionPhase::Fallback {
                                expected_after: Some(cursor_c),
                                pages_remaining: 61,
                            },
                            updated_at_ms: 1_200,
                        },
                    }
                ),
                (&[], 1_200),
                Some(&tok_bc),
            )
            .unwrap());
        ring.on_detached_send_cancelled(peer, uuid::Uuid::nil(), Some(&tok_bc))
            .unwrap();
        assert_eq!(active_state(), Some((Some(cursor_b), 62)));

        // 2. Initial `Fallback { None, 64 }` -> pending `None -> B` (`63`): route-switch retry
        //    must restore `(None, 64)` and cancellation must restore `(None, 64)`.
        {
            let mut sessions = ring.reconcile_sessions.lock().unwrap();
            sessions.remove(&key);
            sessions.remove_fallback_cursor(&key);
            sessions.apply(
                key,
                true,
                super::super::reconcile_model::SessionEffect::Store {
                    remote_fingerprint: offer.fingerprint,
                    phase: SessionPhase::Fallback {
                        expected_after: None,
                        pages_remaining: MAX_RECONCILE_FALLBACK_PAGES,
                    },
                    updated_at_ms: 2_000,
                },
            );
        }
        clock.set(2_000);
        let rev_init = ring
            .reconcile_cooldowns
            .lock()
            .unwrap()
            .session_revision(&key);
        let tok_first = Arc::new(SendAdmissionToken::new());
        assert!(ring
            .commit_ingested_reconcile_session(
                Some(
                    super::super::reconcile_session_commit::DeferredReconcileSession {
                        session_key: key,
                        pinned: true,
                        origin_epoch,
                        report_hop_epoch: None,
                        expected_session_revision: rev_init,
                        effect: super::super::reconcile_model::SessionEffect::Store {
                            remote_fingerprint: offer.fingerprint,
                            phase: SessionPhase::Fallback {
                                expected_after: Some(cursor_b),
                                pages_remaining: MAX_RECONCILE_FALLBACK_PAGES - 1,
                            },
                            updated_at_ms: 2_000,
                        },
                    }
                ),
                (&[], 2_000),
                Some(&tok_first),
            )
            .unwrap());
        // Route-switch retry (different hop) must restore `(None, 64)`, NOT inherit `63`.
        let hop2 = Did::from(0x99u32);
        let hop2_epoch = ring.peer_topology_epoch(hop2).unwrap();
        let (retry_precheck, (retry_resume, _), rev_retry) = ring
            .precheck_reconcile_sketch(&key, &offer, origin_epoch, Some((hop2, hop2_epoch)), 2_100)
            .unwrap()
            .expect("route-switch retry on alternate hop must proceed");
        assert_eq!(retry_resume, None);
        let super::super::reconcile_model::SketchPrecheck::Settled {
            session: retry_effect,
            ..
        } = retry_precheck
        else {
            panic!("expected Settled RestoreFallback");
        };
        assert!(matches!(
            retry_effect,
            super::super::reconcile_model::SessionEffect::RestoreFallback(
                _,
                None,
                MAX_RECONCILE_FALLBACK_PAGES,
                2_100,
            )
        ));
        // Commit the route-switch retry, cancel the original first-page send, then commit and
        // cancel a subsequent first-page advance: `(None, 64)` MUST still be restored!
        assert!(ring
            .commit_ingested_reconcile_session(
                Some(
                    super::super::reconcile_session_commit::DeferredReconcileSession {
                        session_key: key,
                        pinned: true,
                        origin_epoch,
                        report_hop_epoch: Some((hop2, hop2_epoch)),
                        expected_session_revision: rev_retry,
                        effect: retry_effect,
                    }
                ),
                (&[], 2_100),
                None,
            )
            .unwrap());
        ring.on_detached_send_cancelled(peer, uuid::Uuid::nil(), Some(&tok_first))
            .unwrap();
        assert_eq!(active_state(), Some((None, MAX_RECONCILE_FALLBACK_PAGES)));
        let rev_after_first_cancel = ring
            .reconcile_cooldowns
            .lock()
            .unwrap()
            .session_revision(&key);
        let tok_first_retry = Arc::new(SendAdmissionToken::new());
        assert!(ring
            .commit_ingested_reconcile_session(
                Some(
                    super::super::reconcile_session_commit::DeferredReconcileSession {
                        session_key: key,
                        pinned: true,
                        origin_epoch,
                        report_hop_epoch: None,
                        expected_session_revision: rev_after_first_cancel,
                        effect: super::super::reconcile_model::SessionEffect::Store {
                            remote_fingerprint: offer.fingerprint,
                            phase: SessionPhase::Fallback {
                                expected_after: Some(cursor_b),
                                pages_remaining: MAX_RECONCILE_FALLBACK_PAGES - 1,
                            },
                            updated_at_ms: 2_150,
                        },
                    }
                ),
                (&[], 2_150),
                Some(&tok_first_retry),
            )
            .unwrap());
        ring.on_detached_send_cancelled(peer, uuid::Uuid::nil(), Some(&tok_first_retry))
            .unwrap();
        assert_eq!(active_state(), Some((None, MAX_RECONCILE_FALLBACK_PAGES)));

        // 3. Terminal `Remove` on an initial `Fallback { None, 64 }` (e.g. `FallbackPage::Last`
        //    with wanted keys) must register rollback so cancelling it restores `(None, 64)`.
        let rev_last = ring
            .reconcile_cooldowns
            .lock()
            .unwrap()
            .session_revision(&key);
        let tok_last = Arc::new(SendAdmissionToken::new());
        assert!(ring
            .commit_ingested_reconcile_session(
                Some(
                    super::super::reconcile_session_commit::DeferredReconcileSession {
                        session_key: key,
                        pinned: true,
                        origin_epoch,
                        report_hop_epoch: None,
                        expected_session_revision: rev_last,
                        effect: super::super::reconcile_model::SessionEffect::Remove,
                    }
                ),
                (&[], 2_200),
                Some(&tok_last),
            )
            .unwrap());
        assert_eq!(active_state(), None);
        ring.on_detached_send_cancelled(peer, uuid::Uuid::nil(), Some(&tok_last))
            .unwrap();
        assert_eq!(active_state(), Some((None, MAX_RECONCILE_FALLBACK_PAGES)));

        // 4. Late confirmation of `A -> B` (old fingerprint) over a changed-fingerprint retry
        //    must carry `B` with `MAX_RECONCILE_FALLBACK_PAGES` so shrunk-snapshot wraparound
        //    remains eligible in `precheck_fallback`.
        let new_fp =
            crate::algebra::SetFingerprint::of_items([crate::algebra::ReconcileItem::new(
                Did::from(0x88u32),
                Did::from(0x88u32),
                [8u8; 32],
            )]);
        let rev_wrap0 = ring
            .reconcile_cooldowns
            .lock()
            .unwrap()
            .session_revision(&key);
        let tok_old_b = Arc::new(SendAdmissionToken::new());
        assert!(ring
            .commit_ingested_reconcile_session(
                Some(
                    super::super::reconcile_session_commit::DeferredReconcileSession {
                        session_key: key,
                        pinned: true,
                        origin_epoch,
                        report_hop_epoch: None,
                        expected_session_revision: rev_wrap0,
                        effect: super::super::reconcile_model::SessionEffect::Store {
                            remote_fingerprint: offer.fingerprint,
                            phase: SessionPhase::Fallback {
                                expected_after: Some(cursor_b),
                                pages_remaining: 62,
                            },
                            updated_at_ms: 3_000,
                        },
                    }
                ),
                (&[], 3_000),
                Some(&tok_old_b),
            )
            .unwrap());
        let rev_wrap1 = ring
            .reconcile_cooldowns
            .lock()
            .unwrap()
            .session_revision(&key);
        assert!(ring
            .commit_ingested_reconcile_session(
                Some(
                    super::super::reconcile_session_commit::DeferredReconcileSession {
                        session_key: key,
                        pinned: true,
                        origin_epoch,
                        report_hop_epoch: None,
                        expected_session_revision: rev_wrap1,
                        effect: super::super::reconcile_model::SessionEffect::Store {
                            remote_fingerprint: new_fp,
                            phase: SessionPhase::Fallback {
                                expected_after: None,
                                pages_remaining: MAX_RECONCILE_FALLBACK_PAGES,
                            },
                            updated_at_ms: 3_100,
                        },
                    }
                ),
                (&[], 3_100),
                None,
            )
            .unwrap());
        ring.on_detached_send_admitted(Some(&tok_old_b)).unwrap();
        assert_eq!(
            active_state(),
            Some((Some(cursor_b), MAX_RECONCILE_FALLBACK_PAGES))
        );

        // 5. Direct `Peeling -> first FallbackPage::More` (`None -> B`, budget `63`, no prior
        //    fallback snapshot): a route-switch retry on another hop must restore `(None, 64)`
        //    rather than inheriting the speculative `63`-page budget.
        {
            let mut sessions = ring.reconcile_sessions.lock().unwrap();
            sessions.remove(&key);
            sessions.remove_fallback_cursor(&key);
            sessions.apply(
                key,
                true,
                super::super::reconcile_model::SessionEffect::Store {
                    remote_fingerprint: offer.fingerprint,
                    phase: SessionPhase::Peeling(Box::new(
                        crate::algebra::RibltDecoder::from_local_items(std::iter::empty()),
                    )),
                    updated_at_ms: 4_000,
                },
            );
        }
        clock.set(4_000);
        let rev_peel_fb = ring
            .reconcile_cooldowns
            .lock()
            .unwrap()
            .session_revision(&key);
        let tok_peel_fb = Arc::new(SendAdmissionToken::new());
        assert!(ring
            .commit_ingested_reconcile_session(
                Some(
                    super::super::reconcile_session_commit::DeferredReconcileSession {
                        session_key: key,
                        pinned: true,
                        origin_epoch,
                        report_hop_epoch: None,
                        expected_session_revision: rev_peel_fb,
                        effect: super::super::reconcile_model::SessionEffect::Store {
                            remote_fingerprint: offer.fingerprint,
                            phase: SessionPhase::Fallback {
                                expected_after: Some(cursor_b),
                                pages_remaining: MAX_RECONCILE_FALLBACK_PAGES - 1,
                            },
                            updated_at_ms: 4_000,
                        },
                    }
                ),
                (&[], 4_000),
                Some(&tok_peel_fb),
            )
            .unwrap());
        let (peel_retry_precheck, (peel_retry_resume, _), _) = ring
            .precheck_reconcile_sketch(&key, &offer, origin_epoch, Some((hop2, hop2_epoch)), 4_100)
            .unwrap()
            .expect("peeling-to-fallback route-switch retry must proceed");
        assert_eq!(peel_retry_resume, None);
        assert!(matches!(
            peel_retry_precheck,
            super::super::reconcile_model::SketchPrecheck::Settled {
                session: super::super::reconcile_model::SessionEffect::RestoreFallback(
                    _,
                    None,
                    MAX_RECONCILE_FALLBACK_PAGES,
                    4_100,
                ),
                ..
            }
        ));
    }

    /// When both primary and overflow cooldown tiers are saturated with confirmed entries, a
    /// provisional detached reservation must stay in `pending_index`/`pending_by_key` without
    /// evicting confirmed overflow entries, so cancelling it preserves all confirmed throttles.
    #[test]
    fn test_cancelled_provisional_batch_does_not_evict_confirmed_overflow_cooldowns() {
        let mut cooldowns = ReconcileCooldowns::default();
        let peer = Did::from(0x55u32);
        let epoch = cooldowns.peer_topology_epoch(peer);
        let t0 = CooldownSample {
            now_ms: 1_000_000,
            allow_rollback_rebase: false,
        };

        // Saturate both primary (`MAX_PEER_ENTRY_PUSH_COOLDOWNS`) and overflow
        // (`MAX_OVERFLOW_ENTRY_PUSH_COOLDOWNS`) with confirmed push cooldowns.
        let total_confirmed = MAX_PEER_ENTRY_PUSH_COOLDOWNS + MAX_OVERFLOW_ENTRY_PUSH_COOLDOWNS;
        let confirmed_keys: Vec<Did> = (1u32..=(total_confirmed as u32)).map(Did::from).collect();
        cooldowns.record_peer_entry_pushes_sent(peer, &confirmed_keys, t0, epoch, None, None);
        let oldest_overflow_key = confirmed_keys[MAX_PEER_ENTRY_PUSH_COOLDOWNS];
        assert!(cooldowns.is_peer_entry_push_cooled_down(peer, oldest_overflow_key, None, t0));

        // Record a provisional detached batch while both tiers are saturated.
        let provisional_token = SendAdmissionToken::new();
        let provisional_key = Did::from((total_confirmed as u32) + 100);
        cooldowns.record_peer_entry_pushes_sent(
            peer,
            &[provisional_key],
            t0,
            epoch,
            None,
            Some(&provisional_token),
        );
        // Both the oldest confirmed overflow entry AND the pending provisional key are active.
        assert!(cooldowns.is_peer_entry_push_cooled_down(peer, oldest_overflow_key, None, t0));
        assert!(cooldowns.is_peer_entry_push_cooled_down(peer, provisional_key, None, t0));

        // Revoking the cancelled provisional send clears only the provisional key and preserves
        // the confirmed overflow entry untouched.
        cooldowns.revoke_cancelled_send(provisional_token.id(), t0);
        assert!(!cooldowns.is_peer_entry_push_cooled_down(peer, provisional_key, None, t0));
        assert!(cooldowns.is_peer_entry_push_cooled_down(peer, oldest_overflow_key, None, t0));

        // Even with 1 free overflow slot (255 confirmed overflow entries), a pending send A must
        // stay in `pending_index` so a second send B that confirms first takes the free slot
        // instead of evicting the oldest confirmed overflow entry.
        let mut cooldowns_one_free = ReconcileCooldowns::default();
        let epoch2 = cooldowns_one_free.peer_topology_epoch(peer);
        let almost_full = MAX_PEER_ENTRY_PUSH_COOLDOWNS + MAX_OVERFLOW_ENTRY_PUSH_COOLDOWNS - 1;
        let base_keys: Vec<Did> = (1u32..=(almost_full as u32)).map(Did::from).collect();
        cooldowns_one_free.record_peer_entry_pushes_sent(peer, &base_keys, t0, epoch2, None, None);
        let oldest_confirmed = base_keys[MAX_PEER_ENTRY_PUSH_COOLDOWNS];

        let token_a = SendAdmissionToken::new();
        let token_b = SendAdmissionToken::new();
        let key_a = Did::from(0xA000_0001u32);
        let key_b = Did::from(0xA000_0002u32);
        cooldowns_one_free.record_peer_entry_pushes_sent(
            peer,
            &[key_a],
            t0,
            epoch2,
            None,
            Some(&token_a),
        );
        cooldowns_one_free.record_peer_entry_pushes_sent(
            peer,
            &[key_b],
            t0,
            epoch2,
            None,
            Some(&token_b),
        );
        cooldowns_one_free.confirm_admitted_send(token_b.id(), t0);
        cooldowns_one_free.revoke_cancelled_send(token_a.id(), t0);
        assert!(cooldowns_one_free.is_peer_entry_push_cooled_down(
            peer,
            oldest_confirmed,
            None,
            t0
        ));
        assert!(cooldowns_one_free.is_peer_entry_push_cooled_down(peer, key_b, None, t0));
        assert!(!cooldowns_one_free.is_peer_entry_push_cooled_down(peer, key_a, None, t0));

        // When overflow is full (256 confirmed) and primary has 1 free slot (after clearing an
        // unrelated peer), a pending send A must NOT occupy that free primary slot, so a
        // confirming send B takes the free primary slot instead of evicting confirmed overflow.
        let mut cooldowns_primary_free = ReconcileCooldowns::default();
        let peer_other = Did::from(0x56u32);
        let epoch_p = cooldowns_primary_free.peer_topology_epoch(peer);
        let epoch_other = cooldowns_primary_free.peer_topology_epoch(peer_other);
        let primary_minus_one: Vec<Did> = (1u32..=(MAX_PEER_ENTRY_PUSH_COOLDOWNS as u32 - 1))
            .map(Did::from)
            .collect();
        cooldowns_primary_free.record_peer_entry_pushes_sent(
            peer,
            &primary_minus_one,
            t0,
            epoch_p,
            None,
            None,
        );
        cooldowns_primary_free.record_peer_entry_pushes_sent(
            peer_other,
            &[Did::from(0x9000_0001u32)],
            t0,
            epoch_other,
            None,
            None,
        );
        let overflow_keys: Vec<Did> = (1u32..=(MAX_OVERFLOW_ENTRY_PUSH_COOLDOWNS as u32))
            .map(|i| Did::from(0x5000_0000u32 + i))
            .collect();
        cooldowns_primary_free.record_peer_entry_pushes_sent(
            peer,
            &overflow_keys,
            t0,
            epoch_p,
            None,
            None,
        );
        // Clearing `peer_other` frees 1 primary slot while overflow remains full (256 confirmed).
        cooldowns_primary_free.bump_peer_epochs(&BTreeSet::from([peer_other]));
        let oldest_ovf = overflow_keys[0];
        let pend_a = SendAdmissionToken::new();
        let pend_b = SendAdmissionToken::new();
        let k_a = Did::from(0xB000_0001u32);
        let k_b = Did::from(0xB000_0002u32);
        cooldowns_primary_free.record_peer_entry_pushes_sent(
            peer,
            &[k_a],
            t0,
            epoch_p,
            None,
            Some(&pend_a),
        );
        cooldowns_primary_free.record_peer_entry_pushes_sent(
            peer,
            &[k_b],
            t0,
            epoch_p,
            None,
            Some(&pend_b),
        );
        cooldowns_primary_free.confirm_admitted_send(pend_b.id(), t0);
        cooldowns_primary_free.revoke_cancelled_send(pend_a.id(), t0);
        assert!(cooldowns_primary_free.is_peer_entry_push_cooled_down(peer, oldest_ovf, None, t0));
        assert!(cooldowns_primary_free.is_peer_entry_push_cooled_down(peer, k_b, None, t0));
        assert!(!cooldowns_primary_free.is_peer_entry_push_cooled_down(peer, k_a, None, t0));

        // A final-frame-in-flight push (`refresh_pending_push_send`) stays suppressed even >30 s
        // after final-frame admission, revokes immediately on failure, and starts the bounded 30 s
        // confirmed window upon completion.
        let slow_tok = SendAdmissionToken::new();
        let slow_key = Did::from(0xC000_0001u32);
        cooldowns_primary_free.record_peer_entry_pushes_sent(
            peer,
            &[slow_key],
            t0,
            epoch_p,
            None,
            Some(&slow_tok),
        );
        cooldowns_primary_free.refresh_pending_push_send(slow_tok.id(), t0);
        let after_45s = CooldownSample {
            now_ms: t0.now_ms + PEER_ENTRY_PUSH_COOLDOWN_MS + 15_000,
            allow_rollback_rebase: false,
        };
        assert!(
            cooldowns_primary_free.is_peer_entry_push_cooled_down(peer, slow_key, None, after_45s)
        );
        // Past the 60 s absolute provisional cap, a stalled push must stop suppressing retries
        // while retaining `pending_index` so late terminal confirmation still promotes cleanly.
        let at_60s = CooldownSample {
            now_ms: t0.now_ms + MAX_PROVISIONAL_PEER_ENTRY_PUSH_MS,
            allow_rollback_rebase: false,
        };
        assert!(
            !cooldowns_primary_free.is_peer_entry_push_cooled_down(peer, slow_key, None, at_60s)
        );
        cooldowns_primary_free.confirm_admitted_send(slow_tok.id(), at_60s);
        let after_80s = CooldownSample {
            now_ms: at_60s.now_ms + PEER_ENTRY_PUSH_COOLDOWN_MS - 10_000,
            allow_rollback_rebase: false,
        };
        assert!(
            cooldowns_primary_free.is_peer_entry_push_cooled_down(peer, slow_key, None, after_80s)
        );
        let after_90s = CooldownSample {
            now_ms: at_60s.now_ms + PEER_ENTRY_PUSH_COOLDOWN_MS,
            allow_rollback_rebase: false,
        };
        assert!(
            !cooldowns_primary_free.is_peer_entry_push_cooled_down(peer, slow_key, None, after_90s)
        );

        // After saturating primary (2,048), confirming a full 512-key fallback page must retain
        // ALL 512 keys in the overflow tier without evicting the first half of the page.
        let mut cooldowns_full_page = ReconcileCooldowns::default();
        let ep_fp = cooldowns_full_page.peer_topology_epoch(peer);
        let sat_primary: Vec<Did> = (1u32..=(MAX_PEER_ENTRY_PUSH_COOLDOWNS as u32))
            .map(Did::from)
            .collect();
        cooldowns_full_page.record_peer_entry_pushes_sent(
            peer,
            &sat_primary,
            t0,
            ep_fp,
            None,
            None,
        );
        let full_page: Vec<Did> = (1u32..=(MAX_RECONCILE_WANTED_KEYS as u32))
            .map(|i| Did::from(0xD000_0000u32 + i))
            .collect();
        let page_tok = SendAdmissionToken::new();
        cooldowns_full_page.record_peer_entry_pushes_sent(
            peer,
            &full_page,
            t0,
            ep_fp,
            None,
            Some(&page_tok),
        );
        cooldowns_full_page.confirm_admitted_send(page_tok.id(), t0);
        for &k in &full_page {
            assert!(cooldowns_full_page.is_peer_entry_push_cooled_down(peer, k, None, t0));
        }

        // Refreshing the oldest overflow key in a subsequent confirmed batch that also inserts a
        // new overflow key must move the refreshed key to the back of LRU so it is NOT evicted.
        let oldest_page_key = full_page[0];
        let extra_new_key = Did::from(0xE000_0001u32);
        let t_refresh = CooldownSample {
            now_ms: t0.now_ms + 1_000,
            allow_rollback_rebase: false,
        };
        cooldowns_full_page.record_peer_entry_pushes_sent(
            peer,
            &[oldest_page_key, extra_new_key],
            t_refresh,
            ep_fp,
            None,
            None,
        );
        assert!(cooldowns_full_page.is_peer_entry_push_cooled_down(
            peer,
            oldest_page_key,
            None,
            t_refresh
        ));
        assert!(cooldowns_full_page.is_peer_entry_push_cooled_down(
            peer,
            extra_new_key,
            None,
            t_refresh
        ));
    }

    /// At the TTL boundary, a token already marked `ADMITTED` (before `on_detached_send_admitted`
    /// acquires `reconcile_cooldowns`) must be treated as confirmed rather than rolled back, and
    /// `try_claim_first_frame` must be strictly mutually exclusive with `cancel_if_pending`.
    #[test]
    fn test_admitted_token_preserved_at_ttl_and_first_frame_claim_is_exclusive() {
        let peer = Did::from(0x46u32);
        let key = (peer, ReconcileScope::AffineStorage);
        let prev_cursor = Did::from(0x11u32);
        let delivered_cursor = Did::from(0x22u32);
        let mut sessions = ReconcileSessions::default();
        let mut cooldowns = ReconcileCooldowns::default();

        sessions.put_fallback_cursor(key, prev_cursor, true);
        sessions.put_fallback_cursor(key, delivered_cursor, true);
        let admitted_send = Arc::new(SendAdmissionToken::new());
        let t0 = CooldownSample {
            now_ms: 1_000,
            allow_rollback_rebase: false,
        };
        let recorded_at_ms = cooldowns.advance_elapsed_clock(t0);
        cooldowns.record_pending_cursor_transition(key, PendingCursorTransition {
            send_id: admitted_send.id(),
            token: Arc::clone(&admitted_send),
            pinned: true,
            previous_cursor: Some(prev_cursor),
            previous_active_fallback: None,
            applied_cursor: Some(delivered_cursor),
            applied_active_fallback: None,
            recorded_at_ms,
        });

        // Simulate `on_detached_send_admitted` marking `ADMITTED` just before TTL expiration runs.
        assert_eq!(admitted_send.try_claim_first_frame(), Some(true));
        admitted_send.mark_admitted();
        let at_ttl = CooldownSample {
            now_ms: 1_000 + RECONCILE_SESSION_IDLE_TTL_MS,
            allow_rollback_rebase: false,
        };
        // Returns `false` because `sessions` itself was not rolled back (only `confirm_revision`
        // bumped inside `expire_pending_cursor_transitions`).
        assert!(!cooldowns.expire_pending_cursor_transitions(key, &mut sessions, at_ttl));
        assert!(!cooldowns.has_pending_cursor_transition(&key));
        assert_eq!(sessions.fallback_cursor(&key), Some(delivered_cursor));

        // Verify hardware-atomic mutual exclusion between `try_claim_first_frame` and
        // `cancel_if_pending` (returning single-observation `CancelPendingOutcome`), plus rollback
        // of an unclaimed first frame.
        let tok_a = SendAdmissionToken::new();
        assert_eq!(tok_a.try_claim_first_frame(), Some(true));
        assert_eq!(
            tok_a.cancel_if_pending(),
            super::super::cooldown_table::CancelPendingOutcome::FirstFrameClaimed
        );
        tok_a.rollback_first_frame_claim();
        assert_eq!(
            tok_a.cancel_if_pending(),
            super::super::cooldown_table::CancelPendingOutcome::Cancelled
        );
        assert_eq!(tok_a.try_claim_first_frame(), None);

        // A `FIRST_FRAME_CLAIMED` transition at TTL must be retained until terminal settlement
        // (neither rolled back nor evicted from `send_keys`), while
        // `has_unexpired_pending_cursor_transition` becomes `false` so round-0 restarts unblock
        // and nonzero changed-fingerprint prechecks use the confirmed cursor `prev_cursor`.
        let claimed_send = Arc::new(SendAdmissionToken::new());
        assert_eq!(claimed_send.try_claim_first_frame(), Some(true));
        let key2 = (Did::from(0x47u32), ReconcileScope::AffineStorage);
        sessions.put_fallback_cursor(key2, prev_cursor, true);
        sessions.put_fallback_cursor(key2, delivered_cursor, true);
        let rec2 = cooldowns.advance_elapsed_clock(at_ttl);
        cooldowns.record_pending_cursor_transition(key2, PendingCursorTransition {
            send_id: claimed_send.id(),
            token: Arc::clone(&claimed_send),
            pinned: true,
            previous_cursor: Some(prev_cursor),
            previous_active_fallback: None,
            applied_cursor: Some(delivered_cursor),
            applied_active_fallback: None,
            recorded_at_ms: rec2,
        });
        let at_ttl2 = CooldownSample {
            now_ms: at_ttl.now_ms + RECONCILE_SESSION_IDLE_TTL_MS,
            allow_rollback_rebase: false,
        };
        assert!(!cooldowns.expire_pending_cursor_transitions(key2, &mut sessions, at_ttl2));
        assert!(cooldowns.has_pending_cursor_transition(&key2));
        assert!(!cooldowns.has_unexpired_pending_cursor_transition(&key2, None, at_ttl2));
        assert_eq!(sessions.fallback_cursor(&key2), Some(delivered_cursor));
        let confirmed_resume = cooldowns
            .confirmed_resume_cursor(&key2)
            .unwrap_or_else(|| sessions.fallback_cursor(&key2));
        assert_eq!(confirmed_resume, Some(prev_cursor));
        let nonzero_changed = crate::dht::reconcile::EntryReconcileSketch {
            scope: ReconcileScope::AffineStorage,
            fingerprint: crate::algebra::SetFingerprint::of_items([
                crate::algebra::ReconcileItem::new(
                    Did::from(0x88u32),
                    Did::from(0x88u32),
                    [8u8; 32],
                ),
            ]),
            payload: crate::dht::reconcile::ReconcilePayload::Symbols {
                start_index: 4,
                symbols: crate::dht::reconcile::SymbolWindow::try_from_vec(vec![
                    crate::algebra::CodedSymbol::default(),
                ])
                .unwrap(),
            },
        };
        let precheck = super::super::reconcile_model::precheck_sketch(
            &sessions,
            &key2,
            &nonzero_changed,
            (confirmed_resume, Some(63)),
            at_ttl2.now_ms,
        )
        .unwrap();
        assert!(matches!(
            precheck,
            super::super::reconcile_model::SketchPrecheck::Settled {
                reply: Some(crate::dht::reconcile::EntryReconcileRequest {
                    continuation: crate::dht::reconcile::ReconcileContinuation::FallbackItems {
                        after,
                    },
                    ..
                }),
                ..
            } if after == Some(prev_cursor)
        ));
        // Also verify same-fingerprint round-0 retry while the active fallback session still
        // appears fresh (e.g., HLC-pinned read clock) uses confirmed `prev_cursor`, NOT
        // speculative `delivered_cursor`.
        let same_fp =
            crate::algebra::SetFingerprint::of_items([crate::algebra::ReconcileItem::new(
                Did::from(0x89u32),
                Did::from(0x89u32),
                [9u8; 32],
            )]);
        sessions.apply(
            key2,
            true,
            super::super::reconcile_model::SessionEffect::Store {
                remote_fingerprint: same_fp,
                phase: SessionPhase::Fallback {
                    expected_after: Some(delivered_cursor),
                    pages_remaining: 62,
                },
                updated_at_ms: at_ttl2.now_ms,
            },
        );
        let same_fp_round0 = crate::dht::reconcile::EntryReconcileSketch {
            scope: ReconcileScope::AffineStorage,
            fingerprint: same_fp,
            payload: crate::dht::reconcile::ReconcilePayload::Symbols {
                start_index: 0,
                symbols: crate::dht::reconcile::SymbolWindow::try_from_vec(vec![
                    crate::algebra::CodedSymbol::default(),
                ])
                .unwrap(),
            },
        };
        let same_fp_precheck = super::super::reconcile_model::precheck_sketch(
            &sessions,
            &key2,
            &same_fp_round0,
            (confirmed_resume, Some(63)),
            at_ttl2.now_ms,
        )
        .unwrap();
        let super::super::reconcile_model::SketchPrecheck::Settled {
            session: retry_effect,
            reply:
                Some(crate::dht::reconcile::EntryReconcileRequest {
                    continuation:
                        crate::dht::reconcile::ReconcileContinuation::FallbackItems { after },
                    ..
                }),
        } = same_fp_precheck
        else {
            panic!("expected Settled FallbackItems retry");
        };
        assert_eq!(after, Some(prev_cursor));
        // Applying `retry_effect` aligns the active session frontier to `prev_cursor` so the
        // requested fallback page containing keys in `(prev_cursor, delivered_cursor]` is accepted
        // by `precheck_fallback` instead of being rejected as non-advancing!
        sessions.apply(key2, true, retry_effect);
        let page_in_gap = crate::dht::reconcile::EntryReconcileSketch {
            scope: ReconcileScope::AffineStorage,
            fingerprint: same_fp,
            payload: crate::dht::reconcile::ReconcilePayload::Fallback(
                crate::dht::reconcile::FallbackPage::More(
                    crate::dht::reconcile::NonEmptyAscItems::try_from_vec(vec![
                        crate::algebra::ReconcileItem::new(
                            Did::from(0x15u32),
                            Did::from(0x15u32),
                            [5u8; 32],
                        ),
                    ])
                    .unwrap(),
                ),
            ),
        };
        assert!(matches!(
            super::super::reconcile_model::precheck_sketch(
                &sessions,
                &key2,
                &page_in_gap,
                (confirmed_resume, Some(63)),
                at_ttl2.now_ms,
            )
            .unwrap(),
            super::super::reconcile_model::SketchPrecheck::NeedsLocalItems {
                fallback_pages_remaining: Some(63),
            }
        ));
        // Terminal confirmation still finds and clears the retained transition cleanly.
        cooldowns.confirm_pending_cursor_rollback(claimed_send.id(), at_ttl2, &mut sessions);
        assert!(!cooldowns.has_pending_cursor_transition(&key2));
        assert_eq!(sessions.fallback_cursor(&key2), Some(delivered_cursor));

        // When a relayed pending cursor transition's forwarding hop transitions,
        // `expire_pending_cursor_transitions` immediately cancels and rolls it back (before TTL)
        // so replacement routes are not blocked.
        let origin = Did::from(0x48u32);
        let hop = Did::from(0x49u32);
        let origin_ep = cooldowns.peer_topology_epoch(origin);
        let hop_ep = cooldowns.peer_topology_epoch(hop);
        let key3 = (origin, ReconcileScope::AffineStorage);
        let relayed_tok = Arc::new(SendAdmissionToken::for_peer_epoch_pair(
            origin, origin_ep, hop, hop_ep,
        ));
        sessions.put_fallback_cursor(key3, prev_cursor, true);
        sessions.put_fallback_cursor(key3, delivered_cursor, true);
        let rec3 = cooldowns.advance_elapsed_clock(at_ttl2);
        cooldowns.record_pending_cursor_transition(key3, PendingCursorTransition {
            send_id: relayed_tok.id(),
            token: Arc::clone(&relayed_tok),
            pinned: true,
            previous_cursor: Some(prev_cursor),
            previous_active_fallback: None,
            applied_cursor: Some(delivered_cursor),
            applied_active_fallback: None,
            recorded_at_ms: rec3,
        });
        let pulled_key = Did::from(0x50u32);
        cooldowns.record_divergent_pulls(
            origin,
            &[pulled_key],
            at_ttl2,
            origin_ep,
            Some(relayed_tok.as_ref()),
        );
        assert!(cooldowns.is_divergent_pull_cooled_down(origin, pulled_key, Some(hop), at_ttl2));
        assert!(cooldowns.has_unexpired_pending_cursor_transition(&key3, Some(hop), at_ttl2));
        // Switching to a replacement route (`hop2` or direct `None`) while `hop`'s epoch is still
        // valid immediately unblocks the replacement route without cancelling the live send on `hop`.
        let hop2 = Did::from(0x4Au32);
        assert!(!cooldowns.has_unexpired_pending_cursor_transition(&key3, Some(hop2), at_ttl2));
        assert!(!cooldowns.has_unexpired_pending_cursor_transition(&key3, None, at_ttl2));
        assert!(!cooldowns.expire_pending_cursor_transitions(key3, &mut sessions, at_ttl2));
        assert!(!relayed_tok.is_cancelled());
        // Departing `hop` invalidates `hop_ep` -> `expire_pending_cursor_transitions` immediately
        // cancels the pending transition AND revokes its provisional divergent-pull cooldown.
        cooldowns.bump_peer_epochs(&BTreeSet::from([hop]));
        assert!(cooldowns.expire_pending_cursor_transitions(key3, &mut sessions, at_ttl2));
        assert!(relayed_tok.is_cancelled());
        assert!(!cooldowns.has_pending_cursor_transition(&key3));
        assert_eq!(sessions.fallback_cursor(&key3), Some(prev_cursor));
        assert!(!cooldowns.is_divergent_pull_cooled_down(origin, pulled_key, Some(hop), at_ttl2));
    }

    #[test]
    fn test_provisional_divergent_pull_bounded_after_final_frame_refresh() {
        let mut cooldowns = ReconcileCooldowns::default();
        let peer = Did::from(0x61u32);
        let key = Did::from(0x62u32);
        let epoch = cooldowns.peer_topology_epoch(peer);
        let tok1 = SendAdmissionToken::for_peer_epoch(peer, epoch);
        let t0 = CooldownSample {
            now_ms: 1_000,
            allow_rollback_rebase: true,
        };
        cooldowns.record_divergent_pulls(peer, &[key], t0, epoch, Some(&tok1));
        assert!(cooldowns.is_divergent_pull_cooled_down(peer, key, None, t0));

        // Final-frame refresh at +40 s extends suppression up to the 60 s absolute cap (strictly
        // within the 90 s registry freshness window) instead of suppressing indefinitely.
        let t40 = CooldownSample {
            now_ms: 41_000,
            allow_rollback_rebase: true,
        };
        cooldowns.refresh_pending_push_send(tok1.id(), t40);
        let t59 = CooldownSample {
            now_ms: 60_999,
            allow_rollback_rebase: true,
        };
        assert!(cooldowns.is_divergent_pull_cooled_down(peer, key, None, t59));
        let t60 = CooldownSample {
            now_ms: 61_000,
            allow_rollback_rebase: true,
        };
        assert!(!cooldowns.is_divergent_pull_cooled_down(peer, key, None, t60));

        // A retry dispatched after the 60 s cap must not be shadowed by expired `tok1`, and late
        // terminal confirmation of `tok1` still promotes its cooldown bookkeeping cleanly.
        let tok2 = SendAdmissionToken::for_peer_epoch(peer, epoch);
        cooldowns.record_divergent_pulls(peer, &[key], t60, epoch, Some(&tok2));
        let t70 = CooldownSample {
            now_ms: 71_000,
            allow_rollback_rebase: true,
        };
        assert!(cooldowns.is_divergent_pull_cooled_down(peer, key, None, t70));
        cooldowns.revoke_cancelled_send(tok2.id(), t70);
        assert!(!cooldowns.is_divergent_pull_cooled_down(peer, key, None, t70));
        cooldowns.confirm_admitted_send(tok1.id(), t70);
        assert!(cooldowns.is_divergent_pull_cooled_down(peer, key, None, t70));
    }
}
