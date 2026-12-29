use std::collections::BTreeSet;
use std::hash::Hash;
use std::hash::Hasher;

use futures::future::select;
use futures::future::Either;

use super::Stabilizer;
use super::STABILIZATION_STOP_POLL_INTERVAL;
use super::STORAGE_REPAIR_MAX_DELIVERIES_PER_STEP;
use crate::dht::topology;
use crate::dht::types::Chord;
use crate::dht::ChordStorageSync;
use crate::dht::Did;
use crate::dht::PeerRingAction;
use crate::dht::StorageSyncDelivery;
use crate::error::Result;
use crate::lifecycle::StopToken;
use crate::message::handlers::inbox::send_relay_hold;
use crate::message::handlers::relay_repair::offer_relay_repair;
use crate::message::handlers::relay_repair::send_reconcile_sketches;
use crate::message::handlers::relay_replica::resume_relay_replications;
use crate::message::EntrySyncPush;
use crate::message::Message;
use crate::message::PayloadSender;
use crate::message::ReconcileScope;
use crate::message::RelayCustodyRoute;
use crate::swarm::transport::StorageSyncOutcome;
use crate::swarm::transport::TransportReadiness;
use crate::swarm::transport::CHAIN_NEIGHBOUR_LIVENESS_PERIOD_MS;
use crate::utils::try_sleep;
use crate::utils::Instant;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// Observable completion state for one bounded storage repair pass.
pub enum StorageRepairOutcome {
    /// Every selected delivery completed.
    Complete,
    /// At least one delivery was deferred; repair remains pending for a later pass.
    Deferred,
}

impl StorageRepairOutcome {
    /// Return whether this pass completed all selected deliveries.
    pub const fn is_complete(self) -> bool {
        matches!(self, Self::Complete)
    }
}

/// Reason why a storage-repair delivery was deferred instead of sent immediately.
#[derive(Clone, Copy, Debug)]
enum StorageRepairDeferReason {
    /// No next-hop route could be resolved for the destination.
    MissingNextHop,
    /// The resolved next hop does not have an active admitted attempt.
    NextHopNotAdmitted,
    /// The admitted next hop currently has no live transport connection.
    NextHopTransportMissing,
    /// The next hop's transport is not yet ready to make forward progress.
    NextHopTransportNotReady(TransportReadiness),
}

/// Result of bounded cooldown filtering: `(eligible_indices, last_examined, examined_count, cooldown_window)`.
type BoundedCooldownFilterOutcome = (
    Vec<usize>,
    Option<crate::dht::StorageSyncDeliveryCursor>,
    usize,
    Option<(i64, i64)>,
);

/// Outcome of attempting to dispatch a single storage-repair delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RepairDeliveryResult {
    /// The repair delivery was handed to the transport.
    Sent,
    /// The repair delivery was deferred for a later pass.
    Deferred,
}

impl StorageRepairDeferReason {
    /// Return a static log-friendly label for this defer reason.
    const fn as_str(self) -> &'static str {
        match self {
            Self::MissingNextHop => "missing_next_hop",
            Self::NextHopNotAdmitted => "next_hop_not_admitted",
            Self::NextHopTransportMissing => "next_hop_transport_missing",
            Self::NextHopTransportNotReady(_) => "next_hop_transport_not_ready",
        }
    }

    /// Return the underlying transport readiness when deferred due to readiness.
    const fn transport_readiness(self) -> Option<TransportReadiness> {
        match self {
            Self::NextHopTransportNotReady(readiness) => Some(readiness),
            _ => None,
        }
    }
}

/// The chain task's probe period, `CHAIN_NEIGHBOUR_LIVENESS_PERIOD_MS` as its monotonic clock
/// counts it.
const CHAIN_PROBE_PERIOD_MS: u64 = CHAIN_NEIGHBOUR_LIVENESS_PERIOD_MS.unsigned_abs();

impl Stabilizer {
    /// Plan, throttle, and dispatch storage-repair deliveries produced by DHT stabilization,
    /// binding bounded scan progress to `(topology_epoch, storage_rev, connected_digest)`
    /// captured before planning.
    async fn handle_storage_repair_action(
        &self,
        act: PeerRingAction,
        snapshot_fence: (u64, (u64, bool), u64),
    ) -> Result<StorageRepairOutcome> {
        let (topology_epoch, storage_rev, connected_digest) = snapshot_fence;
        let now_ms = self.transport.now_ms_i64();
        let (deliveries, has_unexamined) = self
            .select_eligible_repair_window(
                act.coalesced_storage_sync_deliveries()?,
                topology_epoch,
                now_ms,
                (storage_rev, connected_digest),
            )
            .await?;
        if deliveries.is_empty() {
            tracing::debug!(
                target: "rings_core::dht::stabilization",
                local = %self.dht.did,
                has_unexamined,
                "STABILIZATION storage repair has no eligible deliveries in examined window"
            );
            return Ok(if has_unexamined {
                StorageRepairOutcome::Deferred
            } else {
                StorageRepairOutcome::Complete
            });
        }

        tracing::debug!(
            target: "rings_core::dht::stabilization",
            local = %self.dht.did,
            deliveries = deliveries.len(),
            "STABILIZATION storage repair deliveries prepared"
        );

        let mut sent = 0usize;
        let mut deferred = 0usize;
        for planned in deliveries {
            match self
                .send_planned_storage_repair(planned, topology_epoch, now_ms)
                .await?
            {
                RepairDeliveryResult::Sent => sent = sent.saturating_add(1),
                RepairDeliveryResult::Deferred => deferred = deferred.saturating_add(1),
            }
        }

        if deferred > 0 {
            tracing::debug!(
                target: "rings_core::dht::stabilization",
                local = %self.dht.did,
                sent,
                deferred,
                "STABILIZATION storage repair deliveries finished with deferrals"
            );
            return Ok(StorageRepairOutcome::Deferred);
        }
        Ok(StorageRepairOutcome::Complete)
    }

    /// Compute a canonical digest over the currently connected/ready peer set so readiness shifts
    /// that switch a placement between sketch advertisement and additive repair reset bounded scans.
    fn connected_peers_digest(connected: &BTreeSet<Did>) -> u64 {
        use std::hash::Hash;
        use std::hash::Hasher;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        connected.hash(&mut hasher);
        hasher.finish()
    }

    /// Snapshot the current connected-peer set digest from `self.transport`.
    fn current_connected_peers_digest(&self) -> u64 {
        let current: BTreeSet<Did> = self.transport.get_connection_ids().into_iter().collect();
        Self::connected_peers_digest(&current)
    }

    /// Return whether storage, topology, or peer readiness mutated relative to the planning fence.
    fn plan_snapshot_mutated(
        &self,
        topology_epoch: u64,
        storage_rev: u64,
        connected_digest: u64,
    ) -> bool {
        self.dht.storage_write_rev().0 != storage_rev
            || self.dht.topology_epoch().current() != topology_epoch
            || self.current_connected_peers_digest() != connected_digest
    }

    /// Digest binding cooldown-only scan progress to the ordered plan, revisions, and optional
    /// content digest (for untracked storage backends whose `mutation_count()` returns `None`).
    fn repair_plan_digest(
        ordered: &[crate::dht::StorageSyncDeliveryCursor],
        revisions: (u64, u64, u64, u64, u64),
        content_digest: Option<u64>,
    ) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        ordered.hash(&mut hasher);
        revisions.hash(&mut hasher);
        content_digest.hash(&mut hasher);
        hasher.finish()
    }

    /// Content-bound plan digest computed in cooperatively yielding chunks for untracked backends.
    async fn untracked_plan_content_digest(
        ordered_deliveries: &[StorageSyncDelivery],
        chunk_size: usize,
    ) -> Result<u64> {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for (idx, delivery) in ordered_deliveries.iter().enumerate() {
            if idx > 0 && idx % chunk_size == 0 {
                crate::message::yield_core_actor_step().await;
            }
            crate::swarm::transport::delivery_content_fingerprint(delivery.data())?
                .hash(&mut hasher);
        }
        Ok(hasher.finish())
    }

    /// Commit a cooldown-only scan slice after filtering found zero eligible deliveries, returning
    /// `Ok(true)` to defer when state mutated, expiry elapsed, or unexamined candidates remain.
    fn commit_cooldown_only_scan(
        &self,
        ordered: &[crate::dht::StorageSyncDeliveryCursor],
        slice: (
            Option<crate::dht::StorageSyncDeliveryCursor>,
            Option<crate::dht::StorageSyncDeliveryCursor>,
            usize,
            usize,
        ),
        fence: (u64, u64, Option<u64>, u64, u64, u64, u64),
        clock: (i64, Option<(i64, i64)>),
    ) -> Result<bool> {
        let (first_examined, last_examined, start, examined) = slice;
        let (
            topology_epoch,
            storage_rev,
            content_digest,
            connected_digest,
            peer_epoch_gen,
            cooldown_rev,
            cursor_gen,
        ) = fence;
        let (now_ms, cooldown_window) = clock;
        let post_filter_now_ms = self
            .transport
            .projected_repair_cooldown_now_ms(now_ms)?
            .max(cooldown_window.map_or(i64::MIN, |(observed_now, _)| observed_now));
        let min_expiry_ms = cooldown_window.map_or(i64::MAX, |(_, min_exp)| min_exp);
        let mutated = self.plan_snapshot_mutated(topology_epoch, storage_rev, connected_digest)
            || self.dht.peer_epoch_generation()? != peer_epoch_gen
            || self.transport.storage_repair_cooldown_rev()? != cooldown_rev
            || post_filter_now_ms >= min_expiry_ms;
        match (first_examined, last_examined) {
            (_, Some(last)) if mutated => {
                self.transport.advance_storage_repair_cursor(last)?;
                Ok(true)
            }
            (Some(first), Some(last)) if examined < ordered.len() => {
                match ordered.get((start + examined) % ordered.len()) {
                    Some(next_cursor) => self.transport.advance_storage_repair_cooldown_scan(
                        (
                            Self::repair_plan_digest(
                                ordered,
                                (
                                    topology_epoch,
                                    storage_rev,
                                    connected_digest,
                                    peer_epoch_gen,
                                    cooldown_rev,
                                ),
                                content_digest,
                            ),
                            post_filter_now_ms,
                            min_expiry_ms,
                            cursor_gen,
                        ),
                        first,
                        last,
                        next_cursor,
                    ),
                    None => {
                        self.transport.advance_storage_repair_cursor(last)?;
                        Ok(false)
                    }
                }
            }
            (_, Some(last)) => {
                self.transport.advance_storage_repair_cursor(last)?;
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    /// Select up to [`STORAGE_REPAIR_MAX_DELIVERIES_PER_STEP`] eligible deliveries in fair
    /// rotating cursor order, bounding examined candidates per step. Returns `(selected, has_unexamined)`.
    async fn select_eligible_repair_window(
        &self,
        deliveries: Vec<StorageSyncDelivery>,
        topology_epoch: u64,
        now_ms: i64,
        plan_fence: ((u64, bool), u64),
    ) -> Result<(Vec<StorageSyncDelivery>, bool)> {
        /// Maximum candidate deliveries inspected per stabilization pass when skipping cooled entries.
        const MAX_EXAMINED_PER_STEP: usize = 8;

        let ((storage_rev, backends_tracked), connected_digest) = plan_fence;
        let total = deliveries.len();
        if total == 0 {
            self.transport.clear_storage_repair_cooldown_scan()?;
            let mutated = self.plan_snapshot_mutated(topology_epoch, storage_rev, connected_digest);
            return Ok((Vec::new(), mutated));
        }
        let mut keyed = deliveries
            .into_iter()
            .map(|delivery| (delivery.cursor_key(), delivery))
            .collect::<Vec<_>>();
        keyed.sort_by(|(left, _), (right, _)| left.cmp(right));
        let ordered = keyed
            .iter()
            .map(|(cursor, _)| cursor.clone())
            .collect::<Vec<_>>();
        let (start, cursor_gen) = self
            .transport
            .storage_repair_window_start(&ordered, STORAGE_REPAIR_MAX_DELIVERIES_PER_STEP)?;
        let peer_epoch_gen = self.dht.peer_epoch_generation()?;
        let cooldown_rev = self.transport.storage_repair_cooldown_rev()?;
        keyed.rotate_left(start);
        let first_examined = keyed.first().map(|(cursor, _)| cursor.clone());
        let mut rotated: Vec<StorageSyncDelivery> =
            keyed.into_iter().map(|(_, delivery)| delivery).collect();
        let (selected_indices, last_examined, examined, cooldown_window) = self
            .filter_cooled_down_deliveries_bounded(
                &rotated,
                topology_epoch,
                now_ms,
                Some((
                    STORAGE_REPAIR_MAX_DELIVERIES_PER_STEP,
                    MAX_EXAMINED_PER_STEP,
                )),
            )?;
        if !selected_indices.is_empty() {
            let mut slots: Vec<_> = rotated.into_iter().map(Some).collect();
            let selected: Vec<_> = selected_indices
                .into_iter()
                .filter_map(|i| slots.get_mut(i).and_then(Option::take))
                .collect();
            if let Some(last) = selected.last() {
                self.transport
                    .advance_storage_repair_cursor(last.cursor_key())?;
            }
            return Ok((selected, false));
        }
        let content_digest = if !backends_tracked && examined < ordered.len() {
            rotated.rotate_right(start);
            Some(Self::untracked_plan_content_digest(&rotated, MAX_EXAMINED_PER_STEP).await?)
        } else {
            None
        };
        let has_unexamined = self.commit_cooldown_only_scan(
            &ordered,
            (first_examined, last_examined, start, examined),
            (
                topology_epoch,
                storage_rev,
                content_digest,
                connected_digest,
                peer_epoch_gen,
                cooldown_rev,
                cursor_gen,
            ),
            (now_ms, cooldown_window),
        )?;
        Ok((Vec::new(), has_unexamined))
    }

    /// Filter out cooled-down repair deliveries, stopping early once either `max_eligible` eligible
    /// deliveries are selected or `max_examined` candidates have been checked, and returning
    /// `(eligible_indices, last_examined_cursor, examined_count, cooldown_window)`.
    fn filter_cooled_down_deliveries_bounded(
        &self,
        deliveries: &[StorageSyncDelivery],
        topology_epoch: u64,
        now_ms: i64,
        bounds: Option<(usize, usize)>,
    ) -> Result<BoundedCooldownFilterOutcome> {
        let cap = bounds.map_or(deliveries.len(), |(max_el, _)| max_el.min(deliveries.len()));
        let mut eligible = Vec::with_capacity(cap);
        let mut last_examined = None;
        let mut examined = 0usize;
        let mut cooldown_window: Option<(i64, i64)> = None;
        let mut routes = std::collections::BTreeMap::new();
        let mut ownership_snapshot = None;
        for (idx, delivery) in deliveries.iter().enumerate() {
            if bounds.is_some_and(|(max_el, max_ex)| eligible.len() >= max_el || examined >= max_ex)
            {
                break;
            }
            let cursor = delivery.cursor_key();
            examined = examined.saturating_add(1);
            last_examined = Some(cursor.clone());
            if !self.transport.has_storage_repair_cooldown(&cursor)? {
                eligible.push(idx);
                continue;
            }
            let destination = cursor.destination();
            let route = match routes.get(&destination) {
                Some(&cached) => cached,
                None => {
                    let resolved = self
                        .transport
                        .active_destination_cooldown_route(destination)?;
                    routes.insert(destination, resolved);
                    resolved
                }
            };
            let cooldown_expiry = match route {
                Some(current_route) => {
                    let (snap_epoch, snap) = match ownership_snapshot {
                        Some((epoch, ref cached)) => (epoch, cached),
                        None => {
                            let (epoch, cached) = ownership_snapshot
                                .insert(self.dht.storage_target_snapshot_with_epoch()?);
                            (*epoch, &*cached)
                        }
                    };
                    let ownership_fingerprint = if matches!(
                        destination,
                        crate::dht::StorageSyncDestination::PhysicalOwner(_)
                    ) {
                        snap.ownership_fingerprint(cursor.placement_keys())
                    } else {
                        0
                    };
                    self.transport.storage_repair_cooldown_expiry_for_route(
                        &cursor,
                        snap_epoch.max(topology_epoch),
                        now_ms,
                        (current_route, ownership_fingerprint),
                        || crate::swarm::transport::delivery_content_fingerprint(delivery.data()),
                    )?
                }
                None => None,
            };
            match cooldown_expiry {
                Some((expiry_ms, projected_now_ms)) => {
                    cooldown_window = Some(match cooldown_window {
                        Some((prev_now, prev_min_exp)) => {
                            (prev_now.max(projected_now_ms), prev_min_exp.min(expiry_ms))
                        }
                        None => (projected_now_ms, expiry_ms),
                    });
                }
                None => eligible.push(idx),
            }
        }
        Ok((eligible, last_examined, examined, cooldown_window))
    }

    /// Record repair and per-key push cooldowns for a completed tracked `AdditiveRepair` send.
    /// Arm a provisional per-key push cooldown BEFORE a tracked `PhysicalOwner` repair becomes
    /// visible on the wire so an early reverse-repair reply cannot bounce another push; the
    /// returned guard promotes the stamp on completion or revokes it on cancellation/failure/drop.
    fn arm_tracked_push_cooldown(
        &self,
        destination: crate::dht::StorageSyncDestination,
        expected_route: Option<crate::swarm::transport::CooldownRoute>,
        pushed_data_keys: &[Did],
    ) -> Result<Option<crate::dht::DetachedSendWatchGuard>> {
        let (crate::dht::StorageSyncDestination::PhysicalOwner(peer), Some(route)) =
            (destination, expected_route)
        else {
            return Ok(None);
        };
        if pushed_data_keys.is_empty() {
            return Ok(None);
        }
        let hop_epoch = route
            .1
            .filter(|&(hop, _)| hop != peer && hop != self.dht.did);
        let token = std::sync::Arc::new(match hop_epoch {
            Some((hop, he)) => {
                crate::dht::SendAdmissionToken::for_peer_epoch_pair(peer, route.0, hop, he)
            }
            None => crate::dht::SendAdmissionToken::for_peer_epoch(peer, route.0),
        });
        let guard = self.dht.detached_send_watch_guard(
            peer,
            uuid::Uuid::nil(),
            Some(std::sync::Arc::clone(&token)),
        );
        self.transport.record_peer_entry_pushes_sent_with_hop(
            peer,
            pushed_data_keys,
            self.transport.now_ms(),
            route.0,
            hop_epoch,
            Some(&token),
        )?;
        Ok(Some(guard))
    }

    /// Record the repair-delivery cooldown after a tracked storage repair succeeds (the per-key
    /// push cooldown guard was already attached to the transfer and settled on final-frame delivery).
    fn record_sent_storage_repair_cooldowns(
        &self,
        cursor: crate::dht::StorageSyncDeliveryCursor,
        topology_epoch: u64,
        now_ms: i64,
        expected: (crate::swarm::transport::CooldownRoute, u64, [u8; 32]),
    ) -> Result<()> {
        let completed_at_ms = self.transport.now_ms_i64().max(now_ms);
        let _ = self.transport.record_storage_repair_sent(
            cursor,
            topology_epoch,
            completed_at_ms,
            expected,
        )?;
        Ok(())
    }

    /// Extract `EntryKind::Data` placement keys when `msg` is a physical-owner `AdditiveRepair`.
    fn physical_owner_additive_data_keys(msg: &EntrySyncPush) -> Vec<Did> {
        match (msg.purpose, msg.destination) {
            (
                crate::dht::StorageSyncPurpose::AdditiveRepair,
                crate::dht::StorageSyncDestination::PhysicalOwner(_),
            ) => msg
                .data
                .iter()
                .filter(|placed| !placed.entry.kind.is_relay_inbox())
                .map(|placed| {
                    crate::swarm::transport::carrier_push_cooldown_key(placed.key, placed.entry.did)
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Resolve the next hop for `delivery`, send it through tracked storage sync, and record the
    /// repair cooldown only when the message was actually dispatched (`StorageSyncOutcome::Sent`).
    async fn send_planned_storage_repair(
        &self,
        delivery: StorageSyncDelivery,
        topology_epoch: u64,
        now_ms: i64,
    ) -> Result<RepairDeliveryResult> {
        let cursor = delivery.cursor_key();
        let msg = EntrySyncPush::from_delivery(delivery);
        let purpose = msg.purpose;
        let destination = msg.destination;
        let entries = msg.data.len();
        let pushed_data_keys = Self::physical_owner_additive_data_keys(&msg);
        let next_hop = self.dht.next_hop_for_storage_sync(destination)?;
        if let Some(reason) = self.storage_repair_defer_reason(next_hop)? {
            self.log_storage_repair_deferred(destination, next_hop, entries, reason);
            return Ok(RepairDeliveryResult::Deferred);
        }
        let _pinned_route =
            self.pin_and_capture_repair_route(purpose, destination, &cursor, next_hop)?;
        let expected_route = _pinned_route.as_ref().map(|(route, _, _)| *route);
        let expected_ownership = _pinned_route.as_ref().map_or(0, |(_, fp, _)| *fp);
        let content_fingerprint = if expected_route.is_some() {
            crate::swarm::transport::delivery_content_fingerprint(&msg.data)?
        } else {
            [0u8; 32]
        };
        let push_guard =
            self.arm_tracked_push_cooldown(destination, expected_route, &pushed_data_keys)?;
        tracing::debug!(
            target: "rings_core::dht::stabilization",
            local = %self.dht.did,
            purpose = ?purpose,
            destination = ?destination,
            next_hop = ?next_hop,
            entries,
            "STABILIZATION storage repair send start"
        );
        match self
            .transport
            .send_storage_sync_tracked_on_route(msg, expected_route, push_guard)
            .await
        {
            Ok(StorageSyncOutcome::Sent(tx_id)) => {
                if let Some(expected_route) = expected_route {
                    self.record_sent_storage_repair_cooldowns(
                        cursor,
                        topology_epoch,
                        now_ms,
                        (expected_route, expected_ownership, content_fingerprint),
                    )?;
                }
                #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
                crate::simulation::record_repair_entries(entries);
                tracing::debug!(
                    target: "rings_core::dht::stabilization",
                    local = %self.dht.did,
                    tx_id = %tx_id,
                    destination = ?destination,
                    next_hop = ?next_hop,
                    entries,
                    "STABILIZATION storage repair send complete"
                );
                Ok(RepairDeliveryResult::Sent)
            }
            Ok(StorageSyncOutcome::PersistedLocally) => {
                tracing::debug!(
                    target: "rings_core::dht::stabilization",
                    local = %self.dht.did,
                    destination = ?destination,
                    entries,
                    "STABILIZATION storage repair persisted locally"
                );
                Ok(RepairDeliveryResult::Sent)
            }
            Ok(StorageSyncOutcome::Deferred) => {
                tracing::warn!(
                    target: "rings_core::dht::stabilization",
                    local = %self.dht.did,
                    destination = ?destination,
                    next_hop = ?next_hop,
                    entries,
                    "STABILIZATION storage repair delivery cancelled and deferred"
                );
                Ok(RepairDeliveryResult::Deferred)
            }
            Err(error) if error.is_deferrable_data_plane_send() => {
                tracing::warn!(
                    target: "rings_core::dht::stabilization",
                    local = %self.dht.did,
                    destination = ?destination,
                    next_hop = ?next_hop,
                    entries,
                    error = ?error,
                    "STABILIZATION storage repair deferred by transport readiness"
                );
                Ok(RepairDeliveryResult::Deferred)
            }
            Err(error) => Err(error),
        }
    }

    /// Pin the owner and forwarding hop against unrelated FIFO epoch eviction before capturing
    /// `destination`'s cooldown route and placement ownership fingerprint for a ready
    /// `AdditiveRepair` send.
    fn pin_and_capture_repair_route(
        &self,
        purpose: crate::dht::StorageSyncPurpose,
        destination: crate::dht::StorageSyncDestination,
        cursor: &crate::dht::StorageSyncDeliveryCursor,
        next_hop: Option<Did>,
    ) -> Result<
        Option<(
            crate::swarm::transport::CooldownRoute,
            u64,
            Vec<crate::dht::PeerTransitionGuard>,
        )>,
    > {
        if purpose != crate::dht::StorageSyncPurpose::AdditiveRepair {
            return Ok(None);
        }
        let mut guards = Vec::with_capacity(2);
        if let crate::dht::StorageSyncDestination::PhysicalOwner(owner) = destination {
            guards.push(self.dht.watch_peer_transitions(owner)?);
        }
        if let Some(hop) = next_hop {
            if hop != self.dht.did {
                guards.push(self.dht.watch_peer_transitions(hop)?);
            }
        }
        let route = self.transport.destination_cooldown_route(destination)?;
        if let Some((bridge, _)) = route.1 {
            if Some(bridge) != next_hop && bridge != self.dht.did {
                guards.push(self.dht.watch_peer_transitions(bridge)?);
            }
        }
        let ownership = self.transport.cursor_ownership_fingerprint(cursor)?;
        Ok(Some((route, ownership, guards)))
    }

    /// Emit a structured debug log when a storage-repair delivery is deferred.
    fn log_storage_repair_deferred(
        &self,
        destination: crate::dht::StorageSyncDestination,
        next_hop: Option<Did>,
        entries: usize,
        reason: StorageRepairDeferReason,
    ) {
        tracing::debug!(
            target: "rings_core::dht::stabilization",
            local = %self.dht.did,
            destination = ?destination,
            next_hop = ?next_hop,
            entries,
            reason = reason.as_str(),
            transport_readiness = ?reason.transport_readiness(),
            "STABILIZATION storage repair deferred"
        );
    }

    /// Check whether `next_hop` is admitted and transport-ready, returning a defer reason if not.
    fn storage_repair_defer_reason(
        &self,
        next_hop: Option<Did>,
    ) -> Result<Option<StorageRepairDeferReason>> {
        let Some(next_hop) = next_hop else {
            return Ok(Some(StorageRepairDeferReason::MissingNextHop));
        };
        if self.transport.active_attempt(next_hop)?.is_none() {
            return Ok(Some(StorageRepairDeferReason::NextHopNotAdmitted));
        }
        let Some(next_hop_connection) = self.transport.admitted_connection(next_hop)? else {
            return Ok(Some(StorageRepairDeferReason::NextHopTransportMissing));
        };
        let readiness = next_hop_connection.readiness();
        if !readiness.can_make_progress() {
            return Ok(Some(StorageRepairDeferReason::NextHopTransportNotReady(
                readiness,
            )));
        }
        Ok(None)
    }

    /// Pass the previous relay holder this node knows (itself, when it holds relay mail) to its
    /// successor head (`dht::relay_holder`), and forget the relay declarations of peers it no
    /// longer deals with. A record that is not queued is passed again by the next pass, as the
    /// periodic repair pass repeats it anyway, so a node that restarted learns its run again.
    async fn maintain_relay_custody(&self) -> Result<()> {
        let mut stale = Vec::new();
        for peer in self.dht.relay_storage_less_peers()? {
            if !self.transport.has_connection_attempt(peer)? {
                stale.push(peer);
            }
        }
        self.dht.forget_stale_relay_custody(&stale)?;
        self.declare_opened_relay_custody().await?;
        self.dht.prune_relay_replications(self.transport.now_ms())?;
        self.resend_unacknowledged_relay_holds().await?;
        self.repair_relay_chain().await?;
        self.ask_owners_of_unplaced_relay_keys().await?;
        let Some((head, previous)) = self.dht.previous_relay_holder_to_pass()? else {
            return Ok(());
        };
        let record = Message::RelayCustodyRoute(RelayCustodyRoute::AnnouncePrevious(previous));
        if let Err(error) = self
            .transport
            .protocol_egress()
            .send_message(record, head)
            .await
        {
            tracing::debug!(
                target: "rings_core::dht::stabilization",
                local = %self.dht.did,
                %head,
                error = ?error,
                "STABILIZATION previous relay holder not queued; passed again next pass"
            );
        }
        Ok(())
    }

    /// Run the chain exchange at once on every change of this node's chains, until `stop` (`Law
    /// (Event-driven repair)`, #777): a chain neighbour lost, suspected or cleared. It resumes
    /// the holds whose next member changed and offers one digest set to each chain neighbour,
    /// without waiting for the maintenance schedule's repair window, which guards bulk storage
    /// sync and not these two messages. The periodic repair pass remains the backstop. Every
    /// `CHAIN_NEIGHBOUR_LIVENESS_PERIOD_MS` it also probes the chain neighbours and suspects one
    /// that has not answered (#1070), which is such a change.
    ///
    /// `Law (Wake)`: the listener is registered before the due flag is checked, so no loss is
    /// missed; `stop` is observed between waits of at most `STABILIZATION_STOP_POLL_INTERVAL`.
    ///
    /// Bound: exchanges per second ≤ chain changes per second (losses, suspicions, clearings).
    /// Each exchange is run by taking the due flag, which only a change sets, and changes that
    /// arrive before it is taken share one exchange. It cannot amplify itself: an exchange sends
    /// digest offers, copies and forwards, removes no peer and probes none, while a change is a
    /// topology removal, an unanswered probe, or an answer, which no exchange causes.
    pub(crate) async fn repair_relay_chain_on_loss(&self, stop: &StopToken) {
        let origin = Instant::now();
        let mut next_probe_ms: u64 = 0;
        loop {
            if stop.should_stop() {
                return;
            }
            let elapsed_ms = u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX);
            if elapsed_ms >= next_probe_ms {
                next_probe_ms = elapsed_ms.saturating_add(CHAIN_PROBE_PERIOD_MS);
                if let Err(error) = self.probe_relay_chain_neighbours().await {
                    tracing::warn!(
                        target: "rings_core::dht::stabilization",
                        local = %self.dht.did,
                        error = ?error,
                        "STABILIZATION relay chain neighbour probe failed; probed again next period"
                    );
                }
            }
            let loss = self.dht.listen_relay_chain_loss();
            if self.dht.take_relay_chain_repair_due() {
                if let Err(error) = self.repair_relay_chain().await {
                    tracing::warn!(
                        target: "rings_core::dht::stabilization",
                        local = %self.dht.did,
                        error = ?error,
                        "STABILIZATION relay chain repair after a loss failed; the pass repeats it"
                    );
                }
                continue;
            }
            let poll = Box::pin(try_sleep(STABILIZATION_STOP_POLL_INTERVAL));
            if let Either::Right((false, _)) = select(loss, poll).await {
                return;
            }
        }
    }

    /// The chain exchange: resume the holds whose next member is to be resolved again, ensure
    /// direct links to the current chain neighbours (#1182), and offer one digest set to each
    /// chain neighbour (`Law (Chain repair)`).
    pub(crate) async fn repair_relay_chain(&self) -> Result<()> {
        resume_relay_replications(&self.transport).await?;
        offer_relay_repair(&self.transport).await
    }

    /// Declare to every connected peer not declared to yet that this node holds relay mail, once
    /// its age gate opened (`Law (Age gate)`, #777): those peers may have read its handshake while
    /// it held none. A peer is recorded with the declaration's transaction ID before queueing and
    /// cleared if the transfer fails or is dropped before first-frame admission, so a lost
    /// declaration is sent again on the next pass to that peer alone.
    async fn declare_opened_relay_custody(&self) -> Result<()> {
        let custody = self.dht.relay_custody();
        let connected = self.transport.get_connection_ids();
        let egress = self.transport.protocol_egress();
        for peer in self.dht.undeclared_relay_custody_peers(connected)? {
            let declaration = Message::RelayCustodyRoute(RelayCustodyRoute::Declare(custody));
            let payload = egress.originate(declaration, peer, None).await?;
            let tx_id = payload.transaction.tx_id;
            self.dht.record_relay_custody_declaration(peer, tx_id)?;
            if let Err(error) = egress.send_payload(payload).await {
                self.dht.clear_relay_custody_declaration(peer, tx_id)?;
                tracing::debug!(
                    target: "rings_core::dht::stabilization",
                    local = %self.dht.did,
                    %peer,
                    error = ?error,
                    "STABILIZATION relay custody declaration not queued; sent again next pass"
                );
            }
        }
        Ok(())
    }

    /// Send again every hold this node keeps unacknowledged, to the holder its view now names
    /// (`Law (Acknowledged)`, `Law (Convergence)`). A hold whose sender proof has expired, which
    /// no holder admits any longer, is forgotten and logged at `warn`.
    async fn resend_unacknowledged_relay_holds(&self) -> Result<()> {
        let now_ms = self.transport.now_ms();
        for (digest, hold) in self.dht.unacknowledged_relay_holds()? {
            if !hold.hold_is_live_at(now_ms) {
                self.dht.forget_relay_hold(digest)?;
                tracing::warn!(
                    target: "rings_core::dht::stabilization",
                    local = %self.dht.did,
                    "STABILIZATION relay hold dropped: sender proof expired before a holder took it"
                );
                continue;
            }
            if let Err(error) = send_relay_hold(&self.transport, hold).await {
                tracing::debug!(
                    target: "rings_core::dht::stabilization",
                    local = %self.dht.did,
                    error = ?error,
                    "STABILIZATION relay hold not placed on this pass"
                );
            }
        }
        Ok(())
    }

    /// Ask the owner of every relay key kept here whose owner this view does not place for the
    /// key's holder (`FindRelayHolder`, `Law (Owner places)`); its answer names the holder the
    /// next pass offers the carrier to. A query that is not queued is asked again next pass.
    /// Bound: at most one query per kept key whose owner this view does not place, per pass.
    async fn ask_owners_of_unplaced_relay_keys(&self) -> Result<()> {
        let excluded = self.dht.relay_excluded_holders()?;
        for carrier_key in self
            .dht
            .unplaced_relay_keys(self.transport.now_ms())
            .await?
        {
            let mut query_key = self.dht.relay_holder_query_key(carrier_key)?;
            let mut action = self.dht.find_successor(query_key)?;
            if !matches!(action, PeerRingAction::RemoteAction(_, _)) {
                self.dht.reset_relay_holder_query(carrier_key)?;
                if query_key != carrier_key {
                    query_key = carrier_key;
                    action = self.dht.find_successor(query_key)?;
                }
            }
            let PeerRingAction::RemoteAction(next, _) = action else {
                continue;
            };
            let (query_key, request_id) = self.dht.ask_relay_holder_query(carrier_key)?;
            let query = Message::RelayCustodyRoute(RelayCustodyRoute::FindHolder {
                key: query_key,
                request_id,
                excluded: excluded.clone(),
            });
            if let Err(error) = self
                .transport
                .protocol_egress()
                .send_message(query, next)
                .await
            {
                tracing::debug!(
                    target: "rings_core::dht::stabilization",
                    local = %self.dht.did,
                    %carrier_key,
                    %query_key,
                    error = ?error,
                    "STABILIZATION relay holder query not queued; asked again next pass"
                );
            }
        }
        Ok(())
    }

    /// One bounded pass restoring the placement invariant of local storage.
    ///
    /// Invariant: every live local data entry lies in `(self, head]` and at each of its affine
    /// owners, and every relay carrier lies with its holder (`dht::relay_holder`). The pass
    /// offers the data entries beyond the head to the head and each relay carrier this node does
    /// not hold to its holder (ownership hand-offs, whose local cleanup is ack-gated), and
    /// republishes local entries to missing affine owners (additive), then sends the deliveries
    /// through one repair window; last, it passes the previous relay holder it knows to the head.
    /// Placement is a function
    /// of the ring state, so the pass is the same whichever input moved the head; a head change
    /// only requests it. A ready, locally admitted next hop needs no connection-age grace:
    /// the receiver's bounded pre-admission hold queues early frames until its own admission
    /// completes. Repetition is idempotent: deliveries are joins and every local removal is
    /// acknowledged first.
    pub async fn repair_storage(&self) -> Result<StorageRepairOutcome> {
        tracing::debug!(
            target: "rings_core::dht::stabilization",
            local = %self.dht.did,
            redundancy = self.transport.storage_redundancy(),
            "STABILIZATION repair_storage start"
        );
        // Settle any caller-cancelled in-flight carrier writes, then capture topology epoch,
        // committed storage revision, and peer connectivity BEFORE reading storage for
        // handoff/republish so any mutation, ownership, or readiness change invalidates scans.
        self.dht.settle_in_flight_storage_writes().await;
        let topology_epoch = self.dht.topology_epoch().current();
        let storage_rev = self.dht.storage_write_rev();
        let handoff = match self.dht.with_topology_state(topology::successor_head)? {
            Some(head) => self.dht.sync_entries_with_successor(head).await?,
            None => PeerRingAction::None,
        };
        let connected: BTreeSet<Did> = self.transport.get_connection_ids().into_iter().collect();
        let connected_digest = Self::connected_peers_digest(&connected);
        let (republish, affine_sketches) = self
            .dht
            .plan_storage_republish(
                self.transport.storage_redundancy(),
                &connected,
                self.transport.now_ms(),
            )
            .await?;
        let action = PeerRingAction::MultiActions(vec![handoff, republish]);
        let action_outcome = self
            .handle_storage_repair_action(action, (topology_epoch, storage_rev, connected_digest))
            .await?;
        let sketch_outcome = send_reconcile_sketches(
            &self.transport,
            ReconcileScope::AffineStorage,
            affine_sketches,
        )
        .await?;
        self.maintain_relay_custody().await?;
        let outcome = if matches!(action_outcome, StorageRepairOutcome::Deferred)
            || matches!(sketch_outcome, StorageRepairOutcome::Deferred)
        {
            StorageRepairOutcome::Deferred
        } else {
            StorageRepairOutcome::Complete
        };
        tracing::debug!(
            target: "rings_core::dht::stabilization",
            local = %self.dht.did,
            "STABILIZATION repair_storage complete"
        );
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    impl Stabilizer {
        fn filter_cooled_down_deliveries(
            &self,
            deliveries: Vec<StorageSyncDelivery>,
            topology_epoch: u64,
            now_ms: i64,
        ) -> Result<Vec<StorageSyncDelivery>> {
            let indices = self
                .filter_cooled_down_deliveries_bounded(&deliveries, topology_epoch, now_ms, None)?
                .0;
            let mut slots: Vec<_> = deliveries.into_iter().map(Some).collect();
            Ok(indices
                .into_iter()
                .filter_map(|i| slots.get_mut(i).and_then(Option::take))
                .collect())
        }
    }
    use crate::delegation::DelegateeKey;
    use crate::dht::entry::EntryKind;
    use crate::dht::entry::PlacedEntry;
    use crate::dht::StorageSyncDestination;
    use crate::ecc::SecretKey;
    use crate::storage::MemStorage;
    use crate::swarm::SwarmBuilder;
    use crate::tests::live_entry;

    fn repair_deliveries(values: &[u32]) -> Result<Vec<StorageSyncDelivery>> {
        let actions = values
            .iter()
            .copied()
            .map(|value| {
                let destination = StorageSyncDestination::PlacementKey(Did::from(value));
                let entry = live_entry(Did::from(value + 100), vec![], EntryKind::Data);
                PeerRingAction::sync_entries_for_repair(destination, vec![PlacedEntry::new(
                    destination.did(),
                    entry,
                )])
            })
            .collect();
        PeerRingAction::MultiActions(actions).coalesced_storage_sync_deliveries()
    }

    fn selected_destination(stabilizer: &Stabilizer, values: &[u32]) -> Result<Did> {
        let epoch = stabilizer.dht.topology_epoch().current();
        let now_ms = stabilizer.transport.now_ms_i64();
        let connected: BTreeSet<Did> = stabilizer
            .transport
            .get_connection_ids()
            .into_iter()
            .collect();
        let (mut selected, _) =
            futures::executor::block_on(stabilizer.select_eligible_repair_window(
                repair_deliveries(values)?,
                epoch,
                now_ms,
                (
                    stabilizer.dht.storage_write_rev(),
                    Stabilizer::connected_peers_digest(&connected),
                ),
            ))?;
        let Some(planned) = selected.pop() else {
            return Err(crate::error::Error::InvalidMessage(
                "repair window selected no delivery".to_string(),
            ));
        };
        let destination = planned.into_message_parts().1.did();
        Ok(destination)
    }

    #[test]
    fn test_changing_delivery_sets_preserve_repair_progress_across_stabilizers() -> Result<()> {
        let session = DelegateeKey::new_with_seckey(&SecretKey::random())?;
        let swarm = rings_runtime::shared(
            SwarmBuilder::new(
                0,
                crate::tests::test_transport("stun://stun.l.google.com:19302"),
                Box::new(MemStorage::new()),
                session,
            )
            .replay_storage(crate::tests::volatile_replay_storage())
            .build(),
        );

        let selected = [
            selected_destination(&swarm.stabilizer(), &[1, 2, 3])?,
            selected_destination(&swarm.stabilizer(), &[2, 3])?,
            selected_destination(&swarm.stabilizer(), &[1, 2, 3])?,
            selected_destination(&swarm.stabilizer(), &[1, 2, 3])?,
        ];

        assert_eq!(selected, [
            Did::from(1u32),
            Did::from(2u32),
            Did::from(3u32),
            Did::from(1u32),
        ]);
        // Cooling down destination 2 skips it in production rotation while still advancing fairly.
        let cooled = repair_deliveries(&[2])?
            .pop()
            .ok_or_else(|| crate::error::Error::InvalidMessage("missing delivery".to_string()))?;
        let fp = crate::swarm::transport::delivery_content_fingerprint(cooled.data())?;
        swarm.transport.record_storage_repair_sent(
            cooled.cursor_key(),
            swarm.dht().topology_epoch().current(),
            swarm.transport.now_ms_i64(),
            ((0, None), 0, fp),
        )?;
        assert_eq!(
            selected_destination(&swarm.stabilizer(), &[1, 2, 3])?,
            Did::from(3u32)
        );
        // With 9 all-cooled deliveries (exceeding MAX_EXAMINED_PER_STEP = 8), pass 1 defers with
        // unexamined candidates remaining and pass 2 completes the full cooldown-only rotation.
        let epoch = swarm.dht().topology_epoch().current();
        let now_ms = swarm.transport.now_ms_i64();
        let nine = repair_deliveries(&[1, 2, 3, 4, 5, 6, 7, 8, 9])?;
        for item in &nine {
            let fp = crate::swarm::transport::delivery_content_fingerprint(item.data())?;
            swarm.transport.record_storage_repair_sent(
                item.cursor_key(),
                epoch,
                now_ms,
                ((0, None), 0, fp),
            )?;
        }
        let conn_digest = Stabilizer::connected_peers_digest(
            &swarm.transport.get_connection_ids().into_iter().collect(),
        );
        let (sel1, more1) =
            futures::executor::block_on(swarm.stabilizer().select_eligible_repair_window(
                repair_deliveries(&[1, 2, 3, 4, 5, 6, 7, 8, 9])?,
                epoch,
                now_ms,
                (swarm.dht().storage_write_rev(), conn_digest),
            ))?;
        assert!(sel1.is_empty() && more1);
        let (sel2, more2) =
            futures::executor::block_on(swarm.stabilizer().select_eligible_repair_window(
                repair_deliveries(&[1, 2, 3, 4, 5, 6, 7, 8, 9])?,
                epoch,
                now_ms,
                (swarm.dht().storage_write_rev(), conn_digest),
            ))?;
        assert!(sel2.is_empty() && !more2);
        Ok(())
    }

    #[test]
    fn test_deferred_delivery_rotates_without_losing_its_retry() -> Result<()> {
        let session = DelegateeKey::new_with_seckey(&SecretKey::random())?;
        let swarm = rings_runtime::shared(
            SwarmBuilder::new(
                0,
                crate::tests::test_transport("stun://stun.l.google.com:19302"),
                Box::new(MemStorage::new()),
                session,
            )
            .replay_storage(crate::tests::volatile_replay_storage())
            .build(),
        );
        let stabilizer = swarm.stabilizer();

        let selected = [
            selected_destination(&stabilizer, &[1, 2])?,
            selected_destination(&stabilizer, &[1, 2])?,
            selected_destination(&stabilizer, &[1, 2])?,
        ];

        assert_eq!(selected, [
            Did::from(1u32),
            Did::from(2u32),
            Did::from(1u32)
        ]);
        Ok(())
    }

    /// Build coalesced `OwnershipHandoff` deliveries for cooldown exemption tests.
    fn handoff_deliveries(values: &[u32]) -> Result<Vec<StorageSyncDelivery>> {
        let actions = values
            .iter()
            .copied()
            .map(|value| {
                let destination = StorageSyncDestination::PhysicalOwner(Did::from(value));
                let entry = live_entry(Did::from(value + 100), vec![], EntryKind::Data);
                PeerRingAction::sync_entries_for_handoff(destination, vec![PlacedEntry::new(
                    destination.did(),
                    entry,
                )])
            })
            .collect();
        PeerRingAction::MultiActions(actions).coalesced_storage_sync_deliveries()
    }

    /// Verify additive-repair cooldown suppression, expiration, epoch reset, and handoff exemption.
    #[test]
    fn test_repair_cooldown_suppresses_unchanged_topology_expires_and_resets_on_epoch() -> Result<()>
    {
        use crate::swarm::transport::STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS;
        use crate::utils::ManualClock;

        let clock = Arc::new(ManualClock::new(1_000_000));
        let session = DelegateeKey::new_with_seckey(&SecretKey::random())?;
        let swarm = rings_runtime::shared(
            SwarmBuilder::new(
                0,
                crate::tests::test_transport("stun://stun.l.google.com:19302"),
                Box::new(MemStorage::new()),
                session,
            )
            .dht_virtual_nodes(0)
            .replay_storage(crate::tests::volatile_replay_storage())
            .clock(clock.clone())
            .build(),
        );
        let stabilizer = swarm.stabilizer();
        let repair_action = PeerRingAction::MultiActions(vec![
            PeerRingAction::sync_entries_for_repair(
                StorageSyncDestination::PlacementKey(Did::from(1u32)),
                vec![PlacedEntry::new(
                    Did::from(1u32),
                    live_entry(Did::from(101u32), vec![], EntryKind::Data),
                )],
            ),
            PeerRingAction::sync_entries_for_repair(
                StorageSyncDestination::PlacementKey(Did::from(2u32)),
                vec![PlacedEntry::new(
                    Did::from(2u32),
                    live_entry(Did::from(102u32), vec![], EntryKind::Data),
                )],
            ),
        ]);
        let deliveries = repair_action.clone().coalesced_storage_sync_deliveries()?;
        let epoch0 = swarm.dht().topology_epoch().current();
        let now_ms = swarm.transport.now_ms_i64();

        let delivery0_fp =
            crate::swarm::transport::delivery_content_fingerprint(deliveries[0].data())?;
        // Recording only delivery[0] cools delivery[0] while leaving delivery[1] eligible.
        swarm.transport.record_storage_repair_sent(
            deliveries[0].cursor_key(),
            epoch0,
            now_ms,
            ((0, None), 0, delivery0_fp),
        )?;
        let filtered = stabilizer.filter_cooled_down_deliveries(
            repair_action.clone().coalesced_storage_sync_deliveries()?,
            epoch0,
            now_ms,
        )?;
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].cursor_key(), deliveries[1].cursor_key());

        // Still inside cooldown just before expiry boundary.
        clock.set(
            1_000_000 + u128::try_from(STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS - 1).unwrap_or(0),
        );
        let before_expiry = swarm.transport.now_ms_i64();
        let filtered_before = stabilizer.filter_cooled_down_deliveries(
            repair_action.clone().coalesced_storage_sync_deliveries()?,
            epoch0,
            before_expiry,
        )?;
        assert_eq!(filtered_before.len(), 1);

        // Once cooldown elapses, both deliveries become eligible again.
        clock.set(1_000_000 + u128::try_from(STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS).unwrap_or(0));
        let at_expiry = swarm.transport.now_ms_i64();
        let filtered_at_expiry = stabilizer.filter_cooled_down_deliveries(
            repair_action.clone().coalesced_storage_sync_deliveries()?,
            epoch0,
            at_expiry,
        )?;
        assert_eq!(filtered_at_expiry.len(), 2);

        // Re-record delivery[0], then advance topology_epoch: cooldown clears immediately.
        swarm.transport.record_storage_repair_sent(
            deliveries[0].cursor_key(),
            epoch0,
            at_expiry,
            ((0, None), 0, delivery0_fp),
        )?;
        let peer: Did = SecretKey::random().address().into();
        let _ = swarm.dht().admit_connected(peer, None)?;
        let epoch1 = swarm.dht().topology_epoch().current();
        assert!(epoch1 > epoch0);
        let filtered_new_epoch = stabilizer.filter_cooled_down_deliveries(
            repair_action.coalesced_storage_sync_deliveries()?,
            epoch1,
            at_expiry,
        )?;
        assert_eq!(filtered_new_epoch.len(), 2);

        // OwnershipHandoff deliveries are never throttled by cooldown.
        let handoff = handoff_deliveries(&[3, 4])?;
        for item in &handoff {
            let item_fp = crate::swarm::transport::delivery_content_fingerprint(item.data())?;
            swarm.transport.record_storage_repair_sent(
                item.cursor_key(),
                epoch1,
                at_expiry,
                ((0, None), 0, item_fp),
            )?;
        }
        assert_eq!(
            stabilizer
                .filter_cooled_down_deliveries(handoff, epoch1, at_expiry)?
                .len(),
            2
        );
        Ok(())
    }

    /// Verify that the tracked repair cooldown table never exceeds its bounded entry cap.
    #[test]
    fn test_repair_cooldown_map_is_bounded() -> Result<()> {
        let session = DelegateeKey::new_with_seckey(&SecretKey::random())?;
        let swarm = rings_runtime::shared(
            SwarmBuilder::new(
                0,
                crate::tests::test_transport("stun://stun.l.google.com:19302"),
                Box::new(MemStorage::new()),
                session,
            )
            .replay_storage(crate::tests::volatile_replay_storage())
            .build(),
        );
        let epoch = swarm.dht().topology_epoch().current();
        for i in 1..=600u32 {
            let delivery = PeerRingAction::sync_entries_for_repair(
                StorageSyncDestination::PlacementKey(Did::from(i)),
                vec![PlacedEntry::new(
                    Did::from(i),
                    live_entry(Did::from(i), vec![], EntryKind::Data),
                )],
            )
            .coalesced_storage_sync_deliveries()?
            .pop()
            .ok_or_else(|| crate::error::Error::InvalidMessage("expected delivery".to_string()))?;
            let delivery_fp =
                crate::swarm::transport::delivery_content_fingerprint(delivery.data())?;
            swarm.transport.record_storage_repair_sent(
                delivery.cursor_key(),
                epoch,
                10_000 + i64::from(i),
                ((0, None), 0, delivery_fp),
            )?;
        }
        assert_eq!(swarm.transport.storage_repair_cooldown_len_for_test()?, 512);
        Ok(())
    }

    /// Verify that `PhysicalOwner` repair cooldowns survive unrelated `topology_epoch` bumps
    /// while `PlacementKey` cooldowns still clear immediately on topology change.
    #[test]
    fn test_physical_owner_repair_cooldown_survives_unrelated_topology_epoch() -> Result<()> {
        use crate::swarm::transport::STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS;
        use crate::utils::ManualClock;

        let clock = Arc::new(ManualClock::new(2_000_000));
        let session = DelegateeKey::new_with_seckey(&SecretKey::random())?;
        let swarm = rings_runtime::shared(
            SwarmBuilder::new(
                0,
                crate::tests::test_transport("stun://stun.l.google.com:19302"),
                Box::new(MemStorage::new()),
                session,
            )
            .dht_virtual_nodes(0)
            .replay_storage(crate::tests::volatile_replay_storage())
            .clock(clock.clone())
            .build(),
        );
        let stabilizer = swarm.stabilizer();
        let peer_a: Did = SecretKey::random().address().into();
        let peer_b: Did = SecretKey::random().address().into();
        // Order deterministically clockwise from `local` so `owner_peer` remains the direct
        // successor when `unrelated_peer` joins farther around the ring.
        let (owner_peer, unrelated_peer) =
            if Did::cmp_from_observer(swarm.did(), peer_a, peer_b) == std::cmp::Ordering::Less {
                (peer_a, peer_b)
            } else {
                (peer_b, peer_a)
            };
        let _ = swarm.dht().admit_connected(owner_peer, None)?;
        let repair_action = PeerRingAction::MultiActions(vec![
            PeerRingAction::sync_entries_for_repair(
                StorageSyncDestination::PlacementKey(Did::from(10u32)),
                vec![PlacedEntry::new(
                    Did::from(10u32),
                    live_entry(Did::from(110u32), vec![], EntryKind::Data),
                )],
            ),
            PeerRingAction::sync_entries_for_repair(
                StorageSyncDestination::PhysicalOwner(owner_peer),
                vec![PlacedEntry::new(
                    owner_peer,
                    live_entry(Did::from(111u32), vec![], EntryKind::Data),
                )],
            ),
        ]);
        let deliveries = repair_action.clone().coalesced_storage_sync_deliveries()?;
        let epoch0 = swarm.dht().topology_epoch().current();
        let now_ms = swarm.transport.now_ms_i64();
        for delivery in &deliveries {
            let cursor = delivery.cursor_key();
            let expected_route = swarm
                .transport
                .destination_cooldown_route(cursor.destination())?;
            let expected_ownership = swarm.transport.cursor_ownership_fingerprint(&cursor)?;
            let content_fp =
                crate::swarm::transport::delivery_content_fingerprint(delivery.data())?;
            swarm.transport.record_storage_repair_sent(
                cursor,
                epoch0,
                now_ms,
                (expected_route, expected_ownership, content_fp),
            )?;
        }

        // Unrelated peer admission advances `topology_epoch`: PlacementKey clears immediately,
        // whereas PhysicalOwner remains cooled down to prevent churn-induced rebroadcast storms.
        let _ = swarm.dht().admit_connected(unrelated_peer, None)?;
        let epoch1 = swarm.dht().topology_epoch().current();
        assert!(epoch1 > epoch0);

        let filtered = stabilizer.filter_cooled_down_deliveries(
            repair_action.clone().coalesced_storage_sync_deliveries()?,
            epoch1,
            now_ms,
        )?;
        assert_eq!(filtered.len(), 1);
        assert_eq!(
            filtered[0].cursor_key().destination(),
            StorageSyncDestination::PlacementKey(Did::from(10u32))
        );

        // Updating entry content at the same PhysicalOwner placement key MUST bypass the retained
        // cooldown even though the destination, route, and ownership key set are unchanged.
        let updated_owner_action = PeerRingAction::sync_entries_for_repair(
            StorageSyncDestination::PhysicalOwner(owner_peer),
            vec![PlacedEntry::new(
                owner_peer,
                live_entry(
                    Did::from(111u32),
                    vec![bytes::Bytes::from_static(b"updated-payload")],
                    EntryKind::Data,
                ),
            )],
        );
        let filtered_updated = stabilizer.filter_cooled_down_deliveries(
            updated_owner_action.coalesced_storage_sync_deliveries()?,
            epoch1,
            now_ms,
        )?;
        assert_eq!(
            filtered_updated.len(),
            1,
            "updated entry content at the same PhysicalOwner placement must not be throttled"
        );

        // Once the cooldown window elapses, PhysicalOwner becomes eligible again.
        clock.set(2_000_000 + u128::try_from(STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS).unwrap_or(0));
        let after_expiry = swarm.transport.now_ms_i64();
        let filtered_after = stabilizer.filter_cooled_down_deliveries(
            repair_action.clone().coalesced_storage_sync_deliveries()?,
            epoch1,
            after_expiry,
        )?;
        assert_eq!(filtered_after.len(), 2);

        // Re-record the actual PhysicalOwner(owner_peer) cursor and confirm it is cooled before
        // `owner_peer` rejoins; then have `owner_peer` join and verify its cooldown clears
        // immediately while repeated admission of an already-live peer preserves cooldowns.
        let owner_delivery = deliveries
            .iter()
            .find(|d| {
                d.cursor_key().destination() == StorageSyncDestination::PhysicalOwner(owner_peer)
            })
            .ok_or_else(|| crate::error::Error::InvalidMessage("missing owner delivery".into()))?;
        let owner_cursor = owner_delivery.cursor_key();
        let owner_content_fp =
            crate::swarm::transport::delivery_content_fingerprint(owner_delivery.data())?;
        let owner_route_before = swarm
            .transport
            .destination_cooldown_route(owner_cursor.destination())?;
        let unrelated_epoch = swarm.dht().peer_topology_epoch(unrelated_peer)?;
        let after_expiry_u128 = swarm.transport.now_ms();
        let owner_ownership_before = swarm
            .transport
            .cursor_ownership_fingerprint(&owner_cursor)?;
        swarm.transport.record_storage_repair_sent(
            owner_cursor.clone(),
            epoch1,
            after_expiry,
            (owner_route_before, owner_ownership_before, owner_content_fp),
        )?;
        assert!(swarm.transport.is_storage_repair_cooled_down(
            &owner_cursor,
            epoch1,
            after_expiry,
            owner_content_fp,
        )?);
        swarm.transport.record_peer_entry_push_sent(
            unrelated_peer,
            Did::from(99u32),
            after_expiry_u128 + 5_000,
            unrelated_epoch,
            None,
        )?;
        swarm.transport.record_peer_entry_push_sent(
            owner_peer,
            Did::from(11u32),
            after_expiry_u128,
            owner_route_before.0,
            None,
        )?;
        assert!(swarm.transport.is_peer_entry_push_cooled_down(
            unrelated_peer,
            Did::from(99u32),
            after_expiry_u128 + 5_000,
        )?);

        // Removing and re-admitting `owner_peer` is a real membership transition and clears its
        // cooldowns immediately.
        let _ = swarm.dht().remove(owner_peer)?;
        let _ = swarm.dht().admit_connected(owner_peer, None)?;
        let epoch2 = swarm.dht().topology_epoch().current();
        assert!(!swarm.transport.is_storage_repair_cooled_down(
            &owner_cursor,
            epoch2,
            after_expiry,
            owner_content_fp,
        )?);
        assert!(!swarm.transport.is_peer_entry_push_cooled_down(
            owner_peer,
            Did::from(11u32),
            after_expiry_u128,
        )?);

        // Repeated `admit_connected` on an already-live `owner_peer` preserves its cooldowns.
        let owner_route_live = swarm
            .transport
            .destination_cooldown_route(owner_cursor.destination())?;
        let owner_ownership_live = swarm
            .transport
            .cursor_ownership_fingerprint(&owner_cursor)?;
        swarm.transport.record_storage_repair_sent(
            owner_cursor.clone(),
            epoch2,
            after_expiry,
            (owner_route_live, owner_ownership_live, owner_content_fp),
        )?;
        let _ = swarm.dht().admit_connected(owner_peer, None)?;
        let epoch3 = swarm.dht().topology_epoch().current();
        assert!(swarm.transport.is_storage_repair_cooled_down(
            &owner_cursor,
            epoch3,
            after_expiry,
            owner_content_fp,
        )?);
        // A stale topology snapshot (epoch0 < epoch3) MUST NOT rewind or clear newer cooldowns.
        assert!(swarm.transport.is_storage_repair_cooled_down(
            &owner_cursor,
            epoch0,
            after_expiry,
            owner_content_fp,
        )?);
        assert!(swarm.transport.is_storage_repair_cooled_down(
            &owner_cursor,
            epoch3,
            after_expiry,
            owner_content_fp,
        )?);

        // A wall-clock rollback exceeding 180 s (even after admitting an HLC-bearing entry that
        // raises the HLC floor) must keep push throttling active on rollback AND still expire it
        // once 180 s of elapsed time passes on the injected clock.
        let mut hlc_entry = live_entry(Did::from(77u32), vec![], EntryKind::Data);
        hlc_entry.crdt.register = Some(crate::dht::entry::EntryVersion::new(
            after_expiry_u128,
            owner_peer,
            owner_peer,
        ));
        swarm.dht().observe_admitted_entry_hlc(&hlc_entry);
        swarm.transport.record_peer_entry_push_sent(
            owner_peer,
            Did::from(77u32),
            after_expiry_u128,
            owner_route_live.0,
            None,
        )?;
        let rolled_back_ms = after_expiry_u128.saturating_sub(3_600_000);
        clock.set(rolled_back_ms);
        assert!(
            swarm.dht().read_epoch_ms_for(rolled_back_ms + 180_000) > rolled_back_ms + 180_000,
            "HLC floor must pin read_epoch_ms_for while cooldown clock remains independent"
        );
        assert!(swarm.transport.is_peer_entry_push_cooled_down(
            owner_peer,
            Did::from(77u32),
            rolled_back_ms,
        )?);
        clock.set(rolled_back_ms + 180_000);
        assert!(!swarm.transport.is_peer_entry_push_cooled_down(
            owner_peer,
            Did::from(77u32),
            rolled_back_ms + 180_000,
        )?);
        Ok(())
    }

    /// Verify that a deferred repair delivery does not enter the rebroadcast cooldown table.
    #[cfg_attr(target_family = "wasm", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_family = "wasm"), tokio::test)]
    async fn test_deferred_repair_delivery_is_not_recorded_in_cooldown() -> Result<()> {
        let session = DelegateeKey::new_with_seckey(&SecretKey::random())?;
        let swarm = rings_runtime::shared(
            SwarmBuilder::new(
                0,
                crate::tests::test_transport("stun://stun.l.google.com:19302"),
                Box::new(MemStorage::new()),
                session,
            )
            .replay_storage(crate::tests::volatile_replay_storage())
            .build(),
        );
        let stabilizer = swarm.stabilizer();
        let peer: Did = SecretKey::random().address().into();
        let _ = swarm.dht().admit_connected(peer, None)?;
        let delivery = PeerRingAction::sync_entries_for_repair(
            StorageSyncDestination::PhysicalOwner(peer),
            vec![PlacedEntry::new(
                peer,
                live_entry(peer, vec![], EntryKind::Data),
            )],
        );
        // No transport connection exists to `peer`, so delivery is Deferred.
        let conn_digest = Stabilizer::connected_peers_digest(
            &swarm.transport.get_connection_ids().into_iter().collect(),
        );
        let outcome = stabilizer
            .handle_storage_repair_action(
                delivery,
                (
                    swarm.dht().topology_epoch().current(),
                    swarm.dht().storage_write_rev(),
                    conn_digest,
                ),
            )
            .await?;
        assert_eq!(outcome, StorageRepairOutcome::Deferred);
        assert_eq!(swarm.transport.storage_repair_cooldown_len_for_test()?, 0);
        Ok(())
    }

    /// Verify that a bounded multi-pass cooldown scan resets instead of reporting `Complete` when
    /// local storage mutates or a previously examined cooldown expires between passes.
    #[cfg_attr(target_family = "wasm", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_family = "wasm"), tokio::test)]
    async fn test_bounded_cooldown_scan_invalidates_on_storage_write_and_expiry() -> Result<()> {
        let clock = std::sync::Arc::new(crate::utils::ManualClock::new(10_000));
        let shared_storage = std::sync::Arc::new(MemStorage::new());
        let session = DelegateeKey::new_with_seckey(&SecretKey::random())?;
        let swarm = rings_runtime::shared(
            SwarmBuilder::new(
                0,
                crate::tests::test_transport("stun://stun.l.google.com:19302"),
                Box::new(std::sync::Arc::clone(&shared_storage)),
                session,
            )
            .clock(clock.clone())
            .replay_storage(crate::tests::volatile_replay_storage())
            .build(),
        );
        let stabilizer = swarm.stabilizer();
        let peer: Did = SecretKey::random().address().into();
        let _ = swarm.dht().admit_connected(peer, None)?;
        let epoch = swarm.dht().topology_epoch().current();
        let route = swarm
            .transport
            .destination_cooldown_route(StorageSyncDestination::PhysicalOwner(peer))?;

        let make_plan = || -> Result<Vec<crate::dht::StorageSyncDelivery>> {
            let mut out = Vec::new();
            for i in 1u32..=16 {
                let key = Did::from(i);
                let act = PeerRingAction::sync_entries_for_repair(
                    StorageSyncDestination::PhysicalOwner(peer),
                    vec![PlacedEntry::new(
                        key,
                        live_entry(key, vec![], EntryKind::Data),
                    )],
                );
                out.extend(act.coalesced_storage_sync_deliveries()?);
            }
            Ok(out)
        };
        let initial_plan = make_plan()?;
        // Record last 8 at t=10_000 (expire first) and first 8 at t=20_000 (expire 10 s later),
        // since Case 1 finishes with the cursor at index 7 so Case 2 starts scanning indices 8..15.
        for delivery in initial_plan.iter().skip(8) {
            let sent_ms = 10_000i64;
            clock.set(sent_ms as u128);
            let cursor = delivery.cursor_key();
            let ownership_fp = swarm.transport.cursor_ownership_fingerprint(&cursor)?;
            let fp = crate::swarm::transport::delivery_content_fingerprint(delivery.data())?;
            swarm.transport.record_storage_repair_sent(
                cursor,
                epoch,
                sent_ms,
                (route, ownership_fp, fp),
            )?;
        }
        for delivery in initial_plan.iter().take(8) {
            let sent_ms = 20_000i64;
            clock.set(sent_ms as u128);
            let cursor = delivery.cursor_key();
            let ownership_fp = swarm.transport.cursor_ownership_fingerprint(&cursor)?;
            let fp = crate::swarm::transport::delivery_content_fingerprint(delivery.data())?;
            swarm.transport.record_storage_repair_sent(
                cursor,
                epoch,
                sent_ms,
                (route, ownership_fp, fp),
            )?;
        }

        // Case 1: local storage write between pass 1 and pass 2 invalidates scan completion.
        let conn_digest = Stabilizer::connected_peers_digest(
            &swarm.transport.get_connection_ids().into_iter().collect(),
        );
        clock.set(30_000);
        let (sel1, more1) = stabilizer
            .select_eligible_repair_window(
                make_plan()?,
                epoch,
                30_000,
                (swarm.dht().storage_write_rev(), conn_digest),
            )
            .await?;
        assert!(sel1.is_empty() && more1);
        swarm.dht().bump_storage_write_rev();
        let (sel2, more2) = stabilizer
            .select_eligible_repair_window(
                make_plan()?,
                epoch,
                30_000,
                (swarm.dht().storage_write_rev(), conn_digest),
            )
            .await?;
        assert!(
            sel2.is_empty() && more2,
            "storage write between passes must reset cooldown scan instead of reporting Complete"
        );
        // Next unchanged pass completes the full rotation over the stable plan.
        let (sel3, more3) = stabilizer
            .select_eligible_repair_window(
                make_plan()?,
                epoch,
                30_000,
                (swarm.dht().storage_write_rev(), conn_digest),
            )
            .await?;
        assert!(sel3.is_empty() && !more3);

        // Case 2: cooldown expiry of first half between pass 1 and pass 2 invalidates scan completion.
        let before_first_expiry =
            10_000 + crate::swarm::transport::STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS - 1_000;
        let after_first_expiry =
            10_000 + crate::swarm::transport::STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS + 1_000;
        clock.set(before_first_expiry as u128);
        let (sel4, more4) = stabilizer
            .select_eligible_repair_window(
                make_plan()?,
                epoch,
                before_first_expiry,
                (swarm.dht().storage_write_rev(), conn_digest),
            )
            .await?;
        assert!(sel4.is_empty() && more4);
        clock.set(after_first_expiry as u128);
        let (sel5, more5) = stabilizer
            .select_eligible_repair_window(
                make_plan()?,
                epoch,
                after_first_expiry,
                (swarm.dht().storage_write_rev(), conn_digest),
            )
            .await?;
        assert!(
            sel5.is_empty() && more5,
            "expiry of previously examined cooldowns must defer instead of reporting Complete"
        );
        // Pass 3 now revisits the expired first half and selects eligible deliveries!
        let (sel6, _) = stabilizer
            .select_eligible_repair_window(
                make_plan()?,
                epoch,
                after_first_expiry,
                (swarm.dht().storage_write_rev(), conn_digest),
            )
            .await?;
        assert!(!sel6.is_empty());

        // Case 3: a storage write committing mid-plan (`storage_rev` stale vs current) MUST
        // invalidate scan completion and defer even if the caller passed the pre-write revision.
        let pre_write_rev = swarm.dht().storage_write_rev();
        clock.set(30_000);
        for delivery in make_plan()? {
            let cursor = delivery.cursor_key();
            let ownership_fp = swarm.transport.cursor_ownership_fingerprint(&cursor)?;
            let fp = crate::swarm::transport::delivery_content_fingerprint(delivery.data())?;
            swarm.transport.record_storage_repair_sent(
                cursor,
                epoch,
                30_000,
                (route, ownership_fp, fp),
            )?;
        }
        let (sel7, more7) = stabilizer
            .select_eligible_repair_window(
                make_plan()?,
                epoch,
                30_000,
                (pre_write_rev, conn_digest),
            )
            .await?;
        assert!(sel7.is_empty() && more7);
        swarm.dht().bump_storage_write_rev();
        let (sel8, more8) = stabilizer
            .select_eligible_repair_window(
                make_plan()?,
                epoch,
                30_000,
                (pre_write_rev, conn_digest),
            )
            .await?;
        assert!(
            sel8.is_empty() && more8,
            "mid-plan storage mutation must defer instead of reporting Complete"
        );

        // Case 4: mutating an already-examined placement through a shared `Arc<MemStorage>` handle
        // advances `storage_write_rev` via `Arc::mutation_count` and invalidates scan completion.
        let rev_before_shared = swarm.dht().storage_write_rev();
        let (sel9, more9) = stabilizer
            .select_eligible_repair_window(
                make_plan()?,
                epoch,
                30_000,
                (rev_before_shared, conn_digest),
            )
            .await?;
        assert!(sel9.is_empty() && more9);
        rings_storage::KvStorageInterface::put(
            shared_storage.as_ref(),
            &Did::from(1u32).to_string(),
            &live_entry(Did::from(1u32), vec![], EntryKind::Data),
        )
        .await?;
        assert!(swarm.dht().storage_write_rev() > rev_before_shared);
        let (sel10, more10) = stabilizer
            .select_eligible_repair_window(
                make_plan()?,
                epoch,
                30_000,
                (rev_before_shared, conn_digest),
            )
            .await?;
        assert!(
            sel10.is_empty() && more10,
            "mutation through shared Arc<MemStorage> handle must invalidate cooldown scan"
        );

        // Colliding carriers at the same placement key with distinct entry DIDs must produce
        // distinct repair cooldown cursors so they never overwrite each other's suppression.
        let shared_placement = Did::from(42u32);
        let d_a = PeerRingAction::sync_entries_for_repair(
            StorageSyncDestination::PhysicalOwner(peer),
            vec![PlacedEntry::new(
                shared_placement,
                live_entry(Did::from(1001u32), vec![], EntryKind::Data),
            )],
        )
        .coalesced_storage_sync_deliveries()?;
        let d_b = PeerRingAction::sync_entries_for_repair(
            StorageSyncDestination::PhysicalOwner(peer),
            vec![PlacedEntry::new(
                shared_placement,
                live_entry(Did::from(1002u32), vec![], EntryKind::Data),
            )],
        )
        .coalesced_storage_sync_deliveries()?;
        assert_ne!(d_a[0].cursor_key(), d_b[0].cursor_key());
        Ok(())
    }
}
