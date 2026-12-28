#![deny(missing_docs)]

//! Bounded cooldown, push-throttle, provisional dominance, and per-peer topology-epoch state for
//! `AffineStorage` reconciliation and storage repair.
//!
//! Kept separate from `reconcile_model` so session/cooldown bookkeeping stays modular and within
//! the CI file-size gate.

use std::collections::BTreeMap;
use std::collections::VecDeque;

use crate::dht::Did;

/// Cooldown before re-pulling an already-held divergent `AffineStorage` key from the same peer.
///
/// Matches `STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS` (180 s): normal writes already replicate
/// directly to all affine owners, so anti-entropy only needs to re-reconcile hot keys periodically.
pub(super) const AFFINE_DIVERGENT_PULL_COOLDOWN_MS: u128 = 180_000;

/// Cooldown before resending an additive data-entry push to the same `(peer, placement_key)`.
pub(super) const PEER_ENTRY_PUSH_COOLDOWN_MS: u128 = 180_000;

/// Maximum number of `(peer, placement_key)` divergent-pull cooldowns tracked simultaneously.
const MAX_DIVERGENT_PULL_COOLDOWNS: usize = 256;

/// Maximum number of `(peer, placement_key)` push cooldowns tracked simultaneously.
const MAX_PEER_ENTRY_PUSH_COOLDOWNS: usize = 512;

/// Maximum number of provisional reverse-repair dominance witnesses tracked simultaneously.
const MAX_PROVISIONAL_DOMINATED: usize = 256;

/// Maximum number of per-peer topology-epoch counters tracked simultaneously.
const MAX_PEER_TOPOLOGY_EPOCHS: usize = 512;

/// Maximum number of recently cancelled protocol send `tx_id`s remembered to fence races where
/// a detached send cancels synchronously before its caller records the provisional entry.
const MAX_CANCELLED_TX_IDS: usize = 64;

/// Recorded divergent-pull cooldown stamp, optionally linked to the detached request `tx_id`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DivergentPullStamp {
    /// Fenced read-clock timestamp (ms) when the divergent pull was emitted.
    pulled_at_ms: u128,
    /// Globally unique peer topology epoch captured before processing the sketch.
    owner_epoch: u64,
    /// Transaction ID of the outbound `ReconcileRequest`, if sent via detached protocol egress.
    tx_id: Option<uuid::Uuid>,
}

/// Recorded additive data-entry push cooldown stamp bound to a specific peer topology epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PeerPushStamp {
    /// Monotonic fenced read-clock timestamp (ms) when the push completed or was queued.
    sent_at_ms: u128,
    /// Globally unique peer topology epoch captured before dispatch.
    owner_epoch: u64,
    /// Transaction ID of the outbound `EntrySync::Push`, if sent via detached protocol egress.
    tx_id: Option<uuid::Uuid>,
}

impl PeerPushStamp {
    /// Return whether this push stamp is still active at `now_ms` for `current_owner_epoch`.
    const fn is_active(self, now_ms: u128, current_owner_epoch: u64) -> bool {
        self.owner_epoch == current_owner_epoch
            && now_ms >= self.sent_at_ms
            && now_ms.saturating_sub(self.sent_at_ms) < PEER_ENTRY_PUSH_COOLDOWN_MS
    }

    /// Return whether this stamp should survive pruning at `now_ms` (never evicts newer stamps).
    const fn survives_prune(self, now_ms: u128) -> bool {
        self.sent_at_ms > now_ms
            || now_ms.saturating_sub(self.sent_at_ms) < PEER_ENTRY_PUSH_COOLDOWN_MS
    }
}

/// Provisional semilattice-dominance witness bound to every detached reverse-repair `tx_id`
/// required to deliver `local_digest` and the peer's epoch; revoked if ANY required batch cancels
/// or the peer is replaced.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ProvisionalDominated {
    /// Digest of the sender's pushed entry before local join.
    remote_digest: [u8; 32],
    /// Digest of the locally joined entry.
    local_digest: [u8; 32],
    /// Globally unique peer topology epoch captured before reverse dispatch.
    owner_epoch: u64,
    /// Every detached reverse `EntrySync::Push` transaction ID required to deliver this entry.
    tx_ids: Vec<uuid::Uuid>,
}

/// Bounded per-peer reconciliation cooldowns, provisional dominance witnesses, and globally
/// monotonic peer topology-epoch counters.
#[derive(Debug, Default)]
pub(super) struct ReconcileCooldowns {
    /// Last divergent `AffineStorage` pull stamp keyed by `(peer, placement_key)`.
    divergent_pulls: BTreeMap<(Did, Did), DivergentPullStamp>,
    /// Insertion-order queue bounding `divergent_pulls` at [`MAX_DIVERGENT_PULL_COOLDOWNS`].
    divergent_pull_order: VecDeque<(Did, Did)>,
    /// Last additive data-entry push stamp keyed by `(peer, placement_key)`.
    peer_entry_pushes: BTreeMap<(Did, Did), PeerPushStamp>,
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
    /// Bounded FIFO of recently cancelled detached protocol `tx_id`s.
    cancelled_tx_ids: VecDeque<uuid::Uuid>,
    /// Monotonic floor (ms) fencing cooldown checks and records against clock rollbacks.
    clock_floor_ms: u128,
}

impl ReconcileCooldowns {
    /// Fence `now_ms` against backward clock steps so rollback never disarms active throttles.
    fn fence_now_ms(&mut self, now_ms: u128) -> u128 {
        self.clock_floor_ms = self.clock_floor_ms.max(now_ms);
        self.clock_floor_ms
    }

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
    fn active_peer_epoch(&self, peer: Did) -> Option<u64> {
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
    /// `tx_id`, and remember `tx_id` briefly to fence synchronous cancellation races.
    pub(super) fn revoke_cancelled_tx(&mut self, tx_id: uuid::Uuid) {
        self.divergent_pulls
            .retain(|_, stamp| stamp.tx_id != Some(tx_id));
        self.divergent_pull_order
            .retain(|key| self.divergent_pulls.contains_key(key));
        self.peer_entry_pushes
            .retain(|_, stamp| stamp.tx_id != Some(tx_id));
        self.provisional_dominated
            .retain(|_, witness| !witness.tx_ids.contains(&tx_id));
        self.provisional_dominated_order
            .retain(|key| self.provisional_dominated.contains_key(key));
        if !self.cancelled_tx_ids.contains(&tx_id) {
            if self.cancelled_tx_ids.len() >= MAX_CANCELLED_TX_IDS {
                self.cancelled_tx_ids.pop_front();
            }
            self.cancelled_tx_ids.push_back(tx_id);
        }
    }

    /// Return whether `tx_id` was already observed as cancelled by the detached admission watcher.
    fn is_tx_cancelled(&self, tx_id: Option<uuid::Uuid>) -> bool {
        tx_id.is_some_and(|id| self.cancelled_tx_ids.contains(&id))
    }

    /// Record a provisional dominance witness bound to all `tx_ids` and `expected_owner_epoch`.
    pub(super) fn record_provisional_dominated(
        &mut self,
        peer: Did,
        key: Did,
        remote_digest: [u8; 32],
        local_digest: [u8; 32],
        expected_owner_epoch: u64,
        tx_ids: Vec<uuid::Uuid>,
    ) {
        if tx_ids.is_empty()
            || tx_ids.iter().any(|&id| self.is_tx_cancelled(Some(id)))
            || self.active_peer_epoch(peer) != Some(expected_owner_epoch)
        {
            return;
        }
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
                tx_ids,
            });
    }

    /// Return whether `(peer, key, remote_digest)` has an active provisional dominance witness
    /// matching `local_digest` and the peer's current topology epoch.
    pub(super) fn is_provisional_dominated(
        &self,
        peer: Did,
        key: Did,
        remote_digest: [u8; 32],
        local_digest: [u8; 32],
    ) -> bool {
        let Some(current_epoch) = self.active_peer_epoch(peer) else {
            return false;
        };
        self.provisional_dominated
            .get(&(peer, key))
            .is_some_and(|w| {
                w.owner_epoch == current_epoch
                    && w.remote_digest == remote_digest
                    && w.local_digest == local_digest
            })
    }

    /// Return whether a divergent pull of already-held `(peer, key)` is still in cooldown at `now_ms`.
    pub(super) fn is_divergent_pull_cooled_down(&self, peer: Did, key: Did, now_ms: u128) -> bool {
        let Some(current_epoch) = self.active_peer_epoch(peer) else {
            return false;
        };
        self.divergent_pulls.get(&(peer, key)).is_some_and(|stamp| {
            stamp.owner_epoch == current_epoch
                && now_ms >= stamp.pulled_at_ms
                && now_ms.saturating_sub(stamp.pulled_at_ms) < AFFINE_DIVERGENT_PULL_COOLDOWN_MS
        })
    }

    /// Record that a divergent pull for already-held `(peer, key)` was queued under `tx_id` at
    /// `now_ms` (fenced read clock), skipping if `expected_owner_epoch` is stale or `tx_id` cancelled.
    pub(super) fn record_divergent_pull(
        &mut self,
        peer: Did,
        key: Did,
        now_ms: u128,
        expected_owner_epoch: u64,
        tx_id: Option<uuid::Uuid>,
    ) {
        if self.is_tx_cancelled(tx_id) || self.active_peer_epoch(peer) != Some(expected_owner_epoch)
        {
            return;
        }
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
                tx_id,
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
    }

    /// Return whether an additive data-entry push to `peer` for `placement_key` is still in
    /// cooldown at monotonic fenced `now_ms`.
    pub(super) fn is_peer_entry_push_cooled_down(
        &mut self,
        peer: Did,
        placement_key: Did,
        now_ms: u128,
    ) -> bool {
        let now_ms = self.fence_now_ms(now_ms);
        let Some(current_epoch) = self.active_peer_epoch(peer) else {
            return false;
        };
        self.peer_entry_pushes
            .get(&(peer, placement_key))
            .is_some_and(|stamp| stamp.is_active(now_ms, current_epoch))
    }

    /// Record an additive data-entry push to `peer` for `placement_key` at monotonic fenced
    /// `now_ms` if `expected_owner_epoch` is still current and `tx_id` has not already cancelled.
    pub(super) fn record_peer_entry_push_sent(
        &mut self,
        peer: Did,
        placement_key: Did,
        now_ms: u128,
        expected_owner_epoch: u64,
        tx_id: Option<uuid::Uuid>,
    ) {
        let now_ms = self.fence_now_ms(now_ms);
        if self.is_tx_cancelled(tx_id) || self.active_peer_epoch(peer) != Some(expected_owner_epoch)
        {
            return;
        }
        self.peer_entry_pushes
            .retain(|_, stamp| stamp.survives_prune(now_ms));
        let key = (peer, placement_key);
        if self.peer_entry_pushes.len() >= MAX_PEER_ENTRY_PUSH_COOLDOWNS
            && !self.peer_entry_pushes.contains_key(&key)
        {
            if let Some(oldest) = self
                .peer_entry_pushes
                .iter()
                .min_by_key(|(_, stamp)| stamp.sent_at_ms)
                .map(|(&k, _)| k)
            {
                self.peer_entry_pushes.remove(&oldest);
            }
        }
        let stamp = PeerPushStamp {
            sent_at_ms: now_ms,
            owner_epoch: expected_owner_epoch,
            tx_id,
        };
        self.peer_entry_pushes
            .entry(key)
            .and_modify(|existing| {
                if existing.owner_epoch != expected_owner_epoch || now_ms > existing.sent_at_ms {
                    *existing = stamp;
                }
            })
            .or_insert(stamp);
    }
}
