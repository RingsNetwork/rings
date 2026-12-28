#![deny(missing_docs)]

//! Bounded cooldown and per-peer topology-epoch state for `AffineStorage` reconciliation.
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

/// Maximum number of `(peer, placement_key)` divergent-pull cooldowns tracked simultaneously.
const MAX_DIVERGENT_PULL_COOLDOWNS: usize = 256;

/// Maximum number of per-peer topology-epoch counters tracked simultaneously.
const MAX_PEER_TOPOLOGY_EPOCHS: usize = 512;

/// Bounded per-peer reconciliation cooldowns and admission/removal epoch counters.
#[derive(Debug, Default)]
pub(super) struct ReconcileCooldowns {
    /// Last divergent `AffineStorage` pull timestamp (ms) keyed by `(peer, placement_key)`.
    divergent_pulls: BTreeMap<(Did, Did), u128>,
    /// Insertion-order queue bounding `divergent_pulls` at [`MAX_DIVERGENT_PULL_COOLDOWNS`].
    divergent_pull_order: VecDeque<(Did, Did)>,
    /// Per-peer monotonic counter bumped whenever that peer is admitted, removed, or leaves.
    ///
    /// Allows `PhysicalOwner(peer)` cooldowns to survive unrelated peer churn while invalidating
    /// immediately when `peer` itself disconnects or rejoins (e.g., restarts with empty storage).
    peer_epochs: BTreeMap<Did, u64>,
    /// Insertion-order queue bounding `peer_epochs` at [`MAX_PEER_TOPOLOGY_EPOCHS`].
    peer_epoch_order: VecDeque<Did>,
}

impl ReconcileCooldowns {
    /// Return the current topology epoch counter for `peer` (`0` if never transitioned).
    pub(super) fn peer_topology_epoch(&self, peer: Did) -> u64 {
        self.peer_epochs.get(&peer).copied().unwrap_or(0)
    }

    /// Advance `peer`'s topology epoch and clear its divergent-pull cooldowns.
    pub(super) fn bump_peer_epoch(&mut self, peer: Did) {
        let next = self.peer_topology_epoch(peer).saturating_add(1);
        if self.peer_epochs.remove(&peer).is_some() {
            self.peer_epoch_order.retain(|existing| existing != &peer);
        }
        while self.peer_epochs.len() >= MAX_PEER_TOPOLOGY_EPOCHS {
            let Some(oldest) = self.peer_epoch_order.pop_front() else {
                break;
            };
            self.peer_epochs.remove(&oldest);
        }
        self.peer_epoch_order.push_back(peer);
        self.peer_epochs.insert(peer, next);
        self.clear_peer_divergent_pulls(peer);
    }

    /// Drop all divergent-pull cooldowns recorded for `peer`.
    pub(super) fn clear_peer_divergent_pulls(&mut self, peer: Did) {
        if self.divergent_pulls.keys().any(|&(p, _)| p == peer) {
            self.divergent_pulls.retain(|&(p, _), _| p != peer);
            self.divergent_pull_order.retain(|&(p, _)| p != peer);
        }
    }

    /// Return whether a divergent pull of already-held `(peer, key)` is still in cooldown at `now_ms`.
    pub(super) fn is_divergent_pull_cooled_down(&self, peer: Did, key: Did, now_ms: u128) -> bool {
        self.divergent_pulls
            .get(&(peer, key))
            .is_some_and(|&pulled_at| {
                now_ms >= pulled_at
                    && now_ms.saturating_sub(pulled_at) < AFFINE_DIVERGENT_PULL_COOLDOWN_MS
            })
    }

    /// Record that a divergent pull for already-held `(peer, key)` was admitted at `now_ms`.
    ///
    /// Preserves the maximum timestamp if an out-of-order older `now_ms` arrives concurrently.
    pub(super) fn record_divergent_pull(&mut self, peer: Did, key: Did, now_ms: u128) {
        let map_key = (peer, key);
        let effective_ms = self
            .divergent_pulls
            .remove(&map_key)
            .map_or(now_ms, |prev| prev.max(now_ms));
        self.divergent_pull_order
            .retain(|existing| existing != &map_key);
        while self.divergent_pulls.len() >= MAX_DIVERGENT_PULL_COOLDOWNS {
            let Some(oldest) = self.divergent_pull_order.pop_front() else {
                break;
            };
            self.divergent_pulls.remove(&oldest);
        }
        self.divergent_pull_order.push_back(map_key);
        self.divergent_pulls.insert(map_key, effective_ms);
    }
}
