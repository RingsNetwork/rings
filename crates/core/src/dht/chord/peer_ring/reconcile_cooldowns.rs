#![deny(missing_docs)]

//! Bounded cooldown, push-throttle, and per-peer topology-epoch state for `AffineStorage`
//! reconciliation and storage repair.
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
const PEER_ENTRY_PUSH_COOLDOWN_MS: i64 = 180_000;

/// Maximum number of `(peer, placement_key)` divergent-pull cooldowns tracked simultaneously.
const MAX_DIVERGENT_PULL_COOLDOWNS: usize = 256;

/// Maximum number of `(peer, placement_key)` push cooldowns tracked simultaneously.
const MAX_PEER_ENTRY_PUSH_COOLDOWNS: usize = 512;

/// Maximum number of per-peer topology-epoch counters tracked simultaneously.
const MAX_PEER_TOPOLOGY_EPOCHS: usize = 512;

/// Maximum number of recently cancelled protocol send `tx_id`s remembered to fence races where
/// a detached send cancels synchronously before its caller records the provisional cooldown.
const MAX_CANCELLED_TX_IDS: usize = 64;

/// Recorded divergent-pull cooldown stamp, optionally linked to the detached request `tx_id`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DivergentPullStamp {
    /// Fenced read-clock timestamp (ms) when the divergent pull was emitted.
    pulled_at_ms: u128,
    /// Transaction ID of the outbound `ReconcileRequest`, if sent via detached protocol egress.
    tx_id: Option<uuid::Uuid>,
}

/// Recorded additive data-entry push cooldown stamp bound to a specific peer topology epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PeerPushStamp {
    /// Epoch timestamp (ms) when the push completed or was queued.
    sent_at_ms: i64,
    /// Globally unique peer topology epoch captured before dispatch.
    owner_epoch: u64,
    /// Transaction ID of the outbound `EntrySync::Push`, if sent via detached protocol egress.
    tx_id: Option<uuid::Uuid>,
}

impl PeerPushStamp {
    /// Return whether this push stamp is still active at `now_ms` for `current_owner_epoch`.
    const fn is_active(self, now_ms: i64, current_owner_epoch: u64) -> bool {
        self.owner_epoch == current_owner_epoch
            && now_ms >= self.sent_at_ms
            && now_ms.saturating_sub(self.sent_at_ms) < PEER_ENTRY_PUSH_COOLDOWN_MS
    }

    /// Return whether this stamp should survive pruning at `now_ms` (never evicts newer stamps).
    const fn survives_prune(self, now_ms: i64) -> bool {
        self.sent_at_ms > now_ms
            || now_ms.saturating_sub(self.sent_at_ms) < PEER_ENTRY_PUSH_COOLDOWN_MS
    }
}

/// Bounded per-peer reconciliation cooldowns and globally monotonic peer topology-epoch counters.
#[derive(Debug, Default)]
pub(super) struct ReconcileCooldowns {
    /// Last divergent `AffineStorage` pull stamp keyed by `(peer, placement_key)`.
    divergent_pulls: BTreeMap<(Did, Did), DivergentPullStamp>,
    /// Insertion-order queue bounding `divergent_pulls` at [`MAX_DIVERGENT_PULL_COOLDOWNS`].
    divergent_pull_order: VecDeque<(Did, Did)>,
    /// Last additive data-entry push stamp keyed by `(peer, placement_key)`.
    peer_entry_pushes: BTreeMap<(Did, Did), PeerPushStamp>,
    /// Globally monotonic allocator for peer topology epochs (never reused after eviction).
    next_peer_epoch: u64,
    /// Current topology epoch per peer, bumped on real membership transitions (join/remove/leave).
    peer_epochs: BTreeMap<Did, u64>,
    /// Insertion-order queue bounding `peer_epochs` at [`MAX_PEER_TOPOLOGY_EPOCHS`].
    peer_epoch_order: VecDeque<Did>,
    /// Bounded FIFO of recently cancelled detached protocol `tx_id`s.
    cancelled_tx_ids: VecDeque<uuid::Uuid>,
}

impl ReconcileCooldowns {
    /// Return the current topology epoch for `peer` (`0` if never transitioned or evicted).
    pub(super) fn peer_topology_epoch(&self, peer: Did) -> u64 {
        self.peer_epochs.get(&peer).copied().unwrap_or(0)
    }

    /// Assign `peer` a fresh globally unique topology epoch and clear its cooldowns.
    pub(super) fn bump_peer_epoch(&mut self, peer: Did) {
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
            self.clear_peer_push_cooldowns(oldest);
        }
        self.peer_epoch_order.push_back(peer);
        self.peer_epochs.insert(peer, next);
        self.clear_peer_divergent_pulls(peer);
        self.clear_peer_push_cooldowns(peer);
    }

    /// Drop all divergent-pull cooldowns recorded for `peer`.
    pub(super) fn clear_peer_divergent_pulls(&mut self, peer: Did) {
        if self.divergent_pulls.keys().any(|&(p, _)| p == peer) {
            self.divergent_pulls.retain(|&(p, _), _| p != peer);
            self.divergent_pull_order.retain(|&(p, _)| p != peer);
        }
    }

    /// Drop all push cooldowns recorded for `peer`.
    fn clear_peer_push_cooldowns(&mut self, peer: Did) {
        self.peer_entry_pushes.retain(|&(p, _), _| p != peer);
    }

    /// Revoke any provisional pull or push cooldown tagged with `tx_id`, and remember `tx_id`
    /// briefly so a synchronous cancellation cannot be overwritten by the returning caller.
    pub(super) fn revoke_cancelled_tx(&mut self, tx_id: uuid::Uuid) {
        self.divergent_pulls
            .retain(|_, stamp| stamp.tx_id != Some(tx_id));
        self.divergent_pull_order
            .retain(|key| self.divergent_pulls.contains_key(key));
        self.peer_entry_pushes
            .retain(|_, stamp| stamp.tx_id != Some(tx_id));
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

    /// Return whether a divergent pull of already-held `(peer, key)` is still in cooldown at `now_ms`.
    pub(super) fn is_divergent_pull_cooled_down(&self, peer: Did, key: Did, now_ms: u128) -> bool {
        self.divergent_pulls.get(&(peer, key)).is_some_and(|stamp| {
            now_ms >= stamp.pulled_at_ms
                && now_ms.saturating_sub(stamp.pulled_at_ms) < AFFINE_DIVERGENT_PULL_COOLDOWN_MS
        })
    }

    /// Record that a divergent pull for already-held `(peer, key)` was queued under `tx_id` at
    /// `now_ms` (fenced read clock), skipping if `tx_id` already cancelled.
    pub(super) fn record_divergent_pull(
        &mut self,
        peer: Did,
        key: Did,
        now_ms: u128,
        tx_id: Option<uuid::Uuid>,
    ) {
        if self.is_tx_cancelled(tx_id) {
            return;
        }
        let map_key = (peer, key);
        let stamp = match self.divergent_pulls.remove(&map_key) {
            Some(prev) if prev.pulled_at_ms > now_ms => prev,
            _ => DivergentPullStamp {
                pulled_at_ms: now_ms,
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
    /// cooldown at `now_ms`.
    pub(super) fn is_peer_entry_push_cooled_down(
        &self,
        peer: Did,
        placement_key: Did,
        now_ms: i64,
    ) -> bool {
        let current_epoch = self.peer_topology_epoch(peer);
        self.peer_entry_pushes
            .get(&(peer, placement_key))
            .is_some_and(|stamp| stamp.is_active(now_ms, current_epoch))
    }

    /// Record an additive data-entry push to `peer` for `placement_key` if `expected_owner_epoch`
    /// is still current and `tx_id` has not already cancelled.
    pub(super) fn record_peer_entry_push_sent(
        &mut self,
        peer: Did,
        placement_key: Did,
        now_ms: i64,
        expected_owner_epoch: u64,
        tx_id: Option<uuid::Uuid>,
    ) {
        if self.is_tx_cancelled(tx_id) || self.peer_topology_epoch(peer) != expected_owner_epoch {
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
