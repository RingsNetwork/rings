//! Bounded repair-delivery cooldown table for [`super::SwarmTransport`].

use std::collections::BTreeMap;

use super::STORAGE_REPAIR_COOLDOWN_MAX_ENTRIES;
use super::STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS;
use crate::dht::Did;
use crate::dht::StorageSyncDeliveryCursor;
use crate::dht::StorageSyncDestination;

/// Route identity for a repair cooldown: `(owner_epoch, next_hop_with_epoch)`.
///
/// For `PlacementKey(_)`, this is `(0, None)`. For `PhysicalOwner(peer)`, it captures both `peer`'s
/// epoch and the resolved forwarding next hop with its own epoch, so reconnecting either the owner
/// or its bridge invalidates the cooldown immediately.
pub(crate) type CooldownRoute = (u64, Option<(Did, u64)>);

/// Recorded send timestamp and route identity for a bounded repair cooldown entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CooldownStamp {
    /// Monotonic elapsed-projected timestamp in milliseconds when the delivery was sent.
    sent_at_ms: i64,
    /// Route identity captured before dispatch.
    route: CooldownRoute,
}

impl CooldownStamp {
    /// Return whether this stamp is still active at projected `now_ms` for `current_route`.
    fn is_active(self, now_ms: i64, current_route: CooldownRoute) -> bool {
        self.route == current_route
            && now_ms >= self.sent_at_ms
            && now_ms.saturating_sub(self.sent_at_ms) < STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS
    }

    /// Return whether this stamp should survive pruning at projected `now_ms`.
    const fn survives_prune(self, now_ms: i64) -> bool {
        self.sent_at_ms > now_ms
            || now_ms.saturating_sub(self.sent_at_ms) < STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS
    }
}

/// Per-epoch cooldown state suppressing redundant unchanged-topology additive repairs.
#[derive(Debug, Default)]
pub(super) struct StorageRepairCooldowns {
    /// Topology epoch for which `sent` timestamps were recorded.
    topology_epoch: u64,
    /// Most recent raw timestamp observed for elapsed-time monotonic projection.
    last_raw_ms: Option<i64>,
    /// Monotonically non-decreasing elapsed projection in milliseconds.
    monotonic_ms: i64,
    /// Last send stamp keyed by destination/purpose cursor.
    sent: BTreeMap<StorageSyncDeliveryCursor, CooldownStamp>,
}

impl StorageRepairCooldowns {
    /// Project `raw_ms` onto an elapsed-time monotonic clock.
    ///
    /// When `allow_rollback_rebase` is `false` (OS-monotonic production clock), a backward sample
    /// is a stale pre-await snapshot and must NOT rebase `last_raw_ms` (which would double-count
    /// elapsed time on the next fresh reading). When `true` (injected `ManualClock` in tests), a
    /// backward step rebases `last_raw_ms` so cooldowns still expire after a simulated rollback.
    fn fence_now_ms(&mut self, raw_ms: i64, allow_rollback_rebase: bool) -> i64 {
        match self.last_raw_ms {
            None => {
                self.last_raw_ms = Some(raw_ms);
                self.monotonic_ms = raw_ms;
            }
            Some(prev) => {
                if raw_ms > prev {
                    self.monotonic_ms = self
                        .monotonic_ms
                        .saturating_add(raw_ms.saturating_sub(prev));
                    self.last_raw_ms = Some(raw_ms);
                } else if allow_rollback_rebase {
                    self.last_raw_ms = Some(raw_ms);
                }
            }
        }
        self.monotonic_ms
    }

    /// Advance `topology_epoch`, clearing `PlacementKey` cooldowns while retaining unexpired
    /// `PhysicalOwner` cooldowns.
    fn sync_epoch(&mut self, topology_epoch: u64, now_ms: i64) {
        if self.topology_epoch != topology_epoch {
            self.sent.retain(|key, stamp| {
                matches!(key.destination(), StorageSyncDestination::PhysicalOwner(_))
                    && stamp.survives_prune(now_ms)
            });
            self.topology_epoch = topology_epoch;
        }
    }

    /// Return whether `cursor` currently has a recorded cooldown stamp.
    pub(super) fn contains_cursor(&self, cursor: &StorageSyncDeliveryCursor) -> bool {
        self.sent.contains_key(cursor)
    }

    /// Return whether `cursor` is cooled down for `(topology_epoch, raw_now_ms, current_route)`.
    pub(super) fn is_cooled_down(
        &mut self,
        cursor: &StorageSyncDeliveryCursor,
        topology_epoch: u64,
        raw_now_ms: i64,
        allow_rollback_rebase: bool,
        current_route: CooldownRoute,
    ) -> bool {
        let now_ms = self.fence_now_ms(raw_now_ms, allow_rollback_rebase);
        self.sync_epoch(topology_epoch, now_ms);
        self.sent
            .get(cursor)
            .is_some_and(|stamp| stamp.is_active(now_ms, current_route))
    }

    /// Record a send for `cursor` at `(topology_epoch, raw_now_ms, current_route)`.
    pub(super) fn record_sent(
        &mut self,
        cursor: StorageSyncDeliveryCursor,
        topology_epoch: u64,
        raw_now_ms: i64,
        allow_rollback_rebase: bool,
        current_route: CooldownRoute,
    ) {
        let now_ms = self.fence_now_ms(raw_now_ms, allow_rollback_rebase);
        self.sync_epoch(topology_epoch, now_ms);
        self.sent.retain(|_, stamp| stamp.survives_prune(now_ms));
        if self.sent.len() >= STORAGE_REPAIR_COOLDOWN_MAX_ENTRIES
            && !self.sent.contains_key(&cursor)
        {
            if let Some(oldest) = self
                .sent
                .iter()
                .min_by_key(|(_, stamp)| stamp.sent_at_ms)
                .map(|(key, _)| key.clone())
            {
                self.sent.remove(&oldest);
            }
        }
        let stamp = CooldownStamp {
            sent_at_ms: now_ms,
            route: current_route,
        };
        self.sent
            .entry(cursor)
            .and_modify(|existing| {
                if existing.route != current_route || now_ms > existing.sent_at_ms {
                    *existing = stamp;
                }
            })
            .or_insert(stamp);
    }

    /// Return the current number of entries tracked in the cooldown map.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.sent.len()
    }
}
