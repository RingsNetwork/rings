//! Bounded repair-delivery cooldown table for [`super::SwarmTransport`].

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::SwarmTransport;
use super::STORAGE_REPAIR_COOLDOWN_MAX_ENTRIES;
use super::STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS;
use crate::dht::Did;
use crate::dht::StorageSyncDeliveryCursor;
use crate::dht::StorageSyncDestination;
use crate::dht::StorageSyncPurpose;
use crate::error::Error;
use crate::error::Result;

/// Route identity for a repair cooldown: `(owner_epoch, next_hop_with_epoch)`.
///
/// For `PlacementKey(_)`, this is `(0, None)`. For `PhysicalOwner(peer)`, it captures both `peer`'s
/// epoch and the resolved forwarding next hop with its own epoch, so reconnecting either the owner
/// or its bridge invalidates the cooldown immediately.
pub(crate) type CooldownRoute = (u64, Option<(Did, u64)>);

/// Canonical push-cooldown key binding `(placement_key, entry_did)` so colliding affine-coset
/// carriers that target the same placement key never starve each other across split wire batches.
///
/// Preserves `placement_key` directly when `placement_key == entry_did` (primary placement).
pub(crate) fn carrier_push_cooldown_key(placement_key: Did, entry_did: Did) -> Did {
    if placement_key == entry_did {
        return placement_key;
    }
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"rings-push-cooldown-key\0");
    hasher.update(placement_key.as_bytes());
    hasher.update(entry_did.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 20];
    for (dst, src) in bytes.iter_mut().zip(digest.iter()) {
        *dst = *src;
    }
    Did::from(ethereum_types::H160::from(bytes))
}

/// Compute the canonical content fingerprint for a repair delivery's placed entries so updated
/// local carriers at the same placement key bypass any retained repair cooldown immediately.
pub(crate) fn delivery_content_fingerprint(
    entries: &[crate::dht::entry::PlacedEntry],
) -> Result<[u8; 32]> {
    let mut items = Vec::with_capacity(entries.len());
    for placed in entries {
        items.push(crate::algebra::ReconcileItem::of_entry(
            placed.key,
            &placed.entry,
        )?);
    }
    Ok(crate::algebra::SetFingerprint::of_items(items).0)
}

/// Recorded send timestamp, validated topology epoch, route identity, placement ownership bracket
/// fingerprint, and payload content fingerprint for a bounded repair cooldown entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CooldownStamp {
    /// Monotonic elapsed-projected timestamp in milliseconds when the delivery was sent.
    sent_at_ms: i64,
    /// Most recent `topology_epoch` for which this stamp's route/ownership was validated.
    validated_epoch: u64,
    /// Route identity captured before dispatch.
    route: CooldownRoute,
    /// Ownership-bracket fingerprint of the delivery's placement keys at send time.
    ownership_fingerprint: u64,
    /// Canonical content fingerprint of the delivered entries at send time.
    content_fingerprint: [u8; 32],
}

impl CooldownStamp {
    /// Return whether this stamp's metadata (time window, route, and ownership bracket) is still
    /// active at projected `now_ms`, before hashing the candidate payload's content fingerprint.
    fn matches_metadata(
        self,
        now_ms: i64,
        current_route: CooldownRoute,
        ownership_fingerprint: u64,
    ) -> bool {
        self.route == current_route
            && self.ownership_fingerprint == ownership_fingerprint
            && now_ms >= self.sent_at_ms
            && now_ms.saturating_sub(self.sent_at_ms) < STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS
    }

    /// Return whether this stamp should survive pruning at projected `now_ms`.
    const fn survives_prune(self, now_ms: i64) -> bool {
        self.sent_at_ms > now_ms
            || now_ms.saturating_sub(self.sent_at_ms) < STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS
    }
}

/// Maximum number of per-peer reverse `ReconcileSketch` scan timestamps tracked simultaneously.
const MAX_REVERSE_SKETCH_SCANS: usize = 512;

/// Cooldown (30 s) between full-store reverse `ReconcileSketch` scans for the same peer.
const REVERSE_SKETCH_SCAN_COOLDOWN_MS: i64 = 30_000;

/// Node-wide window (1 s) for reverse `ReconcileSketch` full-store scans across all peers so
/// simultaneous inbound hints from many peers cannot serialize `storage_transition`.
const GLOBAL_REVERSE_SKETCH_SCAN_WINDOW_MS: i64 = 1_000;

/// Maximum number of reverse `ReconcileSketch` full-store scans permitted node-wide per window.
const MAX_GLOBAL_REVERSE_SKETCH_SCANS_PER_WINDOW: usize = 4;

/// Maximum number of reverse `ReconcileSketch` full-store scans allowed in flight concurrently
/// so slow scans holding `storage_transition` never queue up behind each other.
const MAX_IN_FLIGHT_REVERSE_SKETCH_SCANS: usize = 1;

/// RAII permit bounding concurrent in-flight reverse `ReconcileSketch` store scans.
pub(crate) struct ReverseSketchScanPermit {
    /// Shared in-flight scan counter decremented automatically on drop.
    in_flight: Arc<AtomicUsize>,
}

impl Drop for ReverseSketchScanPermit {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Result of attempting to reserve a reverse `ReconcileSketch` store-scan slot for a peer.
pub(crate) enum ReverseSketchScanReservation {
    /// Scan slot reserved with an in-flight permit and monotonic reservation generation.
    Reserved {
        /// RAII guard releasing the in-flight scan slot once storage scanning completes.
        permit: ReverseSketchScanPermit,
        /// Monotonic generation fencing later coverage updates to this exact reservation.
        reservation_gen: u64,
    },
    /// Peer already scanned within 30 s and its detached send token was not cancelled; reuse
    /// `(placement_key, entry_did) -> advertised_digest` only for carriers whose current digest
    /// still matches what the sketch advertised.
    Cached(BTreeMap<(Did, Did), [u8; 32]>),
    /// Scan declined (stale epoch, in-flight scan busy, global budget hit, or table saturated).
    Declined,
}

/// Per-peer reverse `ReconcileSketch` scan record fenced to `owner_epoch` and `reservation_gen`.
#[derive(Debug, Default)]
struct ReverseSketchRecord {
    /// Peer topology epoch at which the scan was reserved.
    owner_epoch: u64,
    /// Monotonic generation identifying the specific reservation that owns this record.
    reservation_gen: u64,
    /// Monotonic elapsed-clock timestamp (ms) when the scan was reserved.
    scanned_at_ms: i64,
    /// Admission token of the queued reverse sketch; if cancelled/timed out before first-frame
    /// admission, cached coverage is automatically revoked.
    token: Option<Arc<crate::dht::SendAdmissionToken>>,
    /// Hinted `(placement_key, entry_did) -> advertised_digest` pairs covered by the sketch.
    covered_digests: BTreeMap<(Did, Did), [u8; 32]>,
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
    /// Per-peer reverse `ReconcileSketch` scan records, isolated from `peer_entry_pushes` so
    /// carrier cooldown overflow cannot evict scan throttling and sketch offers never suppress
    /// ordinary `AdditiveRepair` pushes.
    reverse_sketch_scans: BTreeMap<Did, ReverseSketchRecord>,
    /// Node-wide timestamps (ms) of recent reverse `ReconcileSketch` store scans.
    global_reverse_sketch_scans: VecDeque<i64>,
    /// Number of currently running reverse `ReconcileSketch` full-store scans.
    in_flight_reverse_scans: Arc<AtomicUsize>,
    /// Monotonic allocator fencing reverse-sketch coverage updates to their exact reservation.
    next_reverse_sketch_gen: u64,
    /// Monotonic revision bumped whenever retained suppression is cleared, evicted, removed, or replaced.
    table_rev: u64,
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

    /// Advance `topology_epoch` in O(1) for single-step transitions so per-stamp ownership
    /// revalidation stays bounded by the caller's examined scan window, while conservatively
    /// clearing all stamps when multiple topology transitions elapsed unobserved. Returns `false`
    /// without mutating state when `topology_epoch` is stale (`< current`).
    fn sync_epoch(&mut self, topology_epoch: u64) -> bool {
        if topology_epoch < self.topology_epoch {
            return false;
        }
        if topology_epoch > self.topology_epoch.saturating_add(1) && !self.sent.is_empty() {
            self.sent.clear();
            self.table_rev = self.table_rev.wrapping_add(1);
        }
        self.topology_epoch = topology_epoch;
        true
    }

    /// Return whether `stamp` can still be valid at `topology_epoch` (before checking ownership).
    fn epoch_still_reachable(
        cursor: &StorageSyncDeliveryCursor,
        stamp: CooldownStamp,
        topology_epoch: u64,
    ) -> bool {
        if stamp.validated_epoch == topology_epoch {
            true
        } else {
            matches!(
                cursor.destination(),
                StorageSyncDestination::PhysicalOwner(_)
            ) && stamp.validated_epoch.saturating_add(1) == topology_epoch
        }
    }

    /// Return whether `cursor` currently has a recorded cooldown stamp.
    pub(super) fn contains_cursor(&self, cursor: &StorageSyncDeliveryCursor) -> bool {
        self.sent.contains_key(cursor)
    }

    /// Return `(content_fingerprint, expiry_ms, projected_now_ms)` if `cursor` has an unexpired
    /// cooldown stamp matching `(topology_epoch, current_route, ownership_fingerprint)`, lazily
    /// revalidating single-step `PhysicalOwner` epoch advances ONLY for this examined cursor.
    pub(super) fn active_content_fingerprint(
        &mut self,
        cursor: &StorageSyncDeliveryCursor,
        topology_epoch: u64,
        clock: (i64, bool),
        expected: (CooldownRoute, u64),
    ) -> Option<([u8; 32], i64, i64)> {
        let (raw_now_ms, allow_rollback_rebase) = clock;
        let (current_route, ownership_fingerprint) = expected;
        let now_ms = self.fence_now_ms(raw_now_ms, allow_rollback_rebase);
        // Ignore stale topology snapshots without rewinding, promoting, or evicting newer stamps.
        let is_current_epoch = self.sync_epoch(topology_epoch);
        let effective_epoch = self.topology_epoch;
        let stamp = self.sent.get_mut(cursor)?;
        if stamp.validated_epoch != effective_epoch {
            if !is_current_epoch {
                return None;
            }
            let single_step_owner_ok = matches!(
                cursor.destination(),
                StorageSyncDestination::PhysicalOwner(_)
            ) && stamp.validated_epoch.saturating_add(1)
                == effective_epoch
                && stamp.ownership_fingerprint == ownership_fingerprint;
            if single_step_owner_ok {
                stamp.validated_epoch = effective_epoch;
            } else {
                self.sent.remove(cursor);
                self.table_rev = self.table_rev.wrapping_add(1);
                return None;
            }
        }
        let stamp = *stamp;
        if !stamp.matches_metadata(now_ms, current_route, ownership_fingerprint) {
            return None;
        }
        Some((
            stamp.content_fingerprint,
            stamp
                .sent_at_ms
                .saturating_add(STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS),
            now_ms,
        ))
    }

    /// Record a send for `cursor` at `(topology_epoch, raw_now_ms, current_route, ownership_fingerprint, content_fingerprint)`.
    /// Returns `false` if `topology_epoch` is stale (`< self.topology_epoch`).
    pub(super) fn record_sent(
        &mut self,
        cursor: StorageSyncDeliveryCursor,
        topology_epoch: u64,
        raw_now_ms: i64,
        allow_rollback_rebase: bool,
        expected: (CooldownRoute, u64, [u8; 32]),
    ) -> bool {
        let (current_route, ownership_fingerprint, content_fingerprint) = expected;
        let now_ms = self.fence_now_ms(raw_now_ms, allow_rollback_rebase);
        if !self.sync_epoch(topology_epoch) {
            return false;
        }
        let before_prune = self.sent.len();
        self.sent.retain(|key, stamp| {
            stamp.survives_prune(now_ms) && Self::epoch_still_reachable(key, *stamp, topology_epoch)
        });
        if self.sent.len() != before_prune {
            self.table_rev = self.table_rev.wrapping_add(1);
        }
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
                self.table_rev = self.table_rev.wrapping_add(1);
            }
        }
        let stamp = CooldownStamp {
            sent_at_ms: now_ms,
            validated_epoch: topology_epoch,
            route: current_route,
            ownership_fingerprint,
            content_fingerprint,
        };
        let mut replaced = false;
        self.sent
            .entry(cursor)
            .and_modify(|existing| {
                if existing.route != current_route
                    || existing.ownership_fingerprint != ownership_fingerprint
                    || existing.content_fingerprint != content_fingerprint
                    || now_ms > existing.sent_at_ms
                {
                    *existing = stamp;
                    replaced = true;
                }
            })
            .or_insert(stamp);
        if replaced {
            self.table_rev = self.table_rev.wrapping_add(1);
        }
        true
    }

    /// Try to reserve a per-peer reverse `ReconcileSketch` store-scan slot fenced to
    /// `owner_epoch`, enforcing the 30 s per-peer cooldown, node-wide scan rate budget, and
    /// bounded concurrent in-flight scan limit.
    pub(super) fn try_reserve_reverse_sketch_scan(
        &mut self,
        peer: Did,
        owner_epoch: u64,
        clock: (i64, bool),
    ) -> ReverseSketchScanReservation {
        let (raw_now_ms, allow_rollback_rebase) = clock;
        let now_ms = self.fence_now_ms(raw_now_ms, allow_rollback_rebase);
        if let Some(record) = self.reverse_sketch_scans.get(&peer) {
            if owner_epoch < record.owner_epoch {
                return ReverseSketchScanReservation::Declined;
            }
            if owner_epoch == record.owner_epoch
                && now_ms.saturating_sub(record.scanned_at_ms) < REVERSE_SKETCH_SCAN_COOLDOWN_MS
            {
                // If the queued sketch's detached admission token was cancelled or timed out,
                // revoke cached coverage so follow-up hints immediately fall back to targeted push.
                let active = record
                    .token
                    .as_ref()
                    .is_some_and(|token| !token.is_cancelled());
                return ReverseSketchScanReservation::Cached(if active {
                    record.covered_digests.clone()
                } else {
                    BTreeMap::new()
                });
            }
        }
        while self
            .global_reverse_sketch_scans
            .front()
            .is_some_and(|&ts| now_ms.saturating_sub(ts) >= GLOBAL_REVERSE_SKETCH_SCAN_WINDOW_MS)
        {
            self.global_reverse_sketch_scans.pop_front();
        }
        if self.global_reverse_sketch_scans.len() >= MAX_GLOBAL_REVERSE_SKETCH_SCANS_PER_WINDOW {
            return ReverseSketchScanReservation::Declined;
        }
        if self.reverse_sketch_scans.len() >= MAX_REVERSE_SKETCH_SCANS
            && !self.reverse_sketch_scans.contains_key(&peer)
        {
            self.reverse_sketch_scans.retain(|_, record| {
                now_ms.saturating_sub(record.scanned_at_ms) < REVERSE_SKETCH_SCAN_COOLDOWN_MS
            });
            // Preserve unexpired scan reservations under table pressure so >512 peers cannot
            // thrash-evict active throttles; decline the scan and fall back to targeted push.
            if self.reverse_sketch_scans.len() >= MAX_REVERSE_SKETCH_SCANS {
                return ReverseSketchScanReservation::Declined;
            }
        }
        if self
            .in_flight_reverse_scans
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_IN_FLIGHT_REVERSE_SKETCH_SCANS).then_some(count + 1)
            })
            .is_err()
        {
            return ReverseSketchScanReservation::Declined;
        }
        self.next_reverse_sketch_gen = self.next_reverse_sketch_gen.wrapping_add(1).max(1);
        let reservation_gen = self.next_reverse_sketch_gen;
        self.global_reverse_sketch_scans.push_back(now_ms);
        self.reverse_sketch_scans.insert(peer, ReverseSketchRecord {
            owner_epoch,
            reservation_gen,
            scanned_at_ms: now_ms,
            token: None,
            covered_digests: BTreeMap::new(),
        });
        ReverseSketchScanReservation::Reserved {
            permit: ReverseSketchScanPermit {
                in_flight: Arc::clone(&self.in_flight_reverse_scans),
            },
            reservation_gen,
        }
    }

    /// Record the hinted `(placement_key, entry_did) -> advertised_digest` pairs and detached
    /// `token` for a queued reverse `ReconcileSketch`, fenced to `(owner_epoch, reservation_gen)`
    /// so a slow older scan cannot overwrite a newer reservation's record.
    pub(super) fn record_reverse_sketch_covered(
        &mut self,
        peer: Did,
        owner_epoch: u64,
        reservation_gen: u64,
        token: Arc<crate::dht::SendAdmissionToken>,
        covered_digests: BTreeMap<(Did, Did), [u8; 32]>,
    ) {
        if let Some(record) = self.reverse_sketch_scans.get_mut(&peer) {
            if record.owner_epoch == owner_epoch && record.reservation_gen == reservation_gen {
                record.token = Some(token);
                record.covered_digests = covered_digests;
            }
        }
    }

    /// Return the current number of entries tracked in the cooldown map.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.sent.len()
    }
}

impl SwarmTransport {
    /// Reserve a per-peer reverse `ReconcileSketch` store-scan slot fenced to `owner_epoch`,
    /// returning `Cached` if a recent sketch already ran or `Declined` if the epoch is stale or
    /// the node-wide scan budget is exhausted.
    pub(crate) fn try_reserve_reverse_sketch_scan(
        &self,
        peer: Did,
        owner_epoch: u64,
        now_ms: u128,
    ) -> Result<ReverseSketchScanReservation> {
        if self.dht.active_peer_topology_epoch(peer)? != Some(owner_epoch) {
            return Ok(ReverseSketchScanReservation::Declined);
        }
        let sample = self.dht.cooldown_clock_reading(now_ms);
        let raw_now_ms = i64::try_from(sample.now_ms).unwrap_or(i64::MAX);
        Ok(self
            .storage_repair_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .try_reserve_reverse_sketch_scan(
                peer,
                owner_epoch,
                (raw_now_ms, sample.allow_rollback_rebase),
            ))
    }

    /// Record the hinted `(placement_key, entry_did) -> advertised_digest` pairs and detached
    /// `token` covered by a queued reverse `ReconcileSketch` for `(peer, owner_epoch, reservation_gen)`.
    pub(super) fn record_reverse_sketch_covered(
        &self,
        peer: Did,
        owner_epoch: u64,
        reservation_gen: u64,
        token: Arc<crate::dht::SendAdmissionToken>,
        covered_digests: BTreeMap<(Did, Did), [u8; 32]>,
    ) -> Result<()> {
        self.storage_repair_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .record_reverse_sketch_covered(
                peer,
                owner_epoch,
                reservation_gen,
                token,
                covered_digests,
            );
        Ok(())
    }

    /// Return `(owner_epoch, next_hop_with_epoch)` bound to `destination` (`(0, None)` for `PlacementKey`).
    pub(crate) fn destination_cooldown_route(
        &self,
        destination: StorageSyncDestination,
    ) -> Result<CooldownRoute> {
        match destination {
            StorageSyncDestination::PhysicalOwner(peer) => {
                let owner_epoch = self.dht.peer_topology_epoch(peer)?;
                let next_hop = match self.dht.next_hop_for_storage_sync(destination)? {
                    Some(hop) => Some((hop, self.dht.peer_topology_epoch(hop)?)),
                    None => None,
                };
                Ok((owner_epoch, next_hop))
            }
            StorageSyncDestination::PlacementKey(_) => Ok((0, None)),
        }
    }

    /// Return `(owner_epoch, next_hop_with_epoch)` bound to `destination` without allocating any
    /// new peer topology epoch (`Ok(None)` if a physical owner or its hop has no active epoch).
    pub(crate) fn active_destination_cooldown_route(
        &self,
        destination: StorageSyncDestination,
    ) -> Result<Option<CooldownRoute>> {
        match destination {
            StorageSyncDestination::PhysicalOwner(peer) => {
                let Some(owner_epoch) = self.dht.active_peer_topology_epoch(peer)? else {
                    return Ok(None);
                };
                let next_hop = match self.dht.next_hop_for_storage_sync(destination)? {
                    Some(hop) => {
                        let Some(hop_epoch) = self.dht.active_peer_topology_epoch(hop)? else {
                            return Ok(None);
                        };
                        Some((hop, hop_epoch))
                    }
                    None => None,
                };
                Ok(Some((owner_epoch, next_hop)))
            }
            StorageSyncDestination::PlacementKey(_) => Ok(Some((0, None))),
        }
    }

    /// Return whether `cursor` currently has a recorded cooldown entry (fast-path check).
    pub(crate) fn has_storage_repair_cooldown(
        &self,
        cursor: &StorageSyncDeliveryCursor,
    ) -> Result<bool> {
        if cursor.purpose() != StorageSyncPurpose::AdditiveRepair {
            return Ok(false);
        }
        Ok(self
            .storage_repair_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .contains_cursor(cursor))
    }

    /// Compute the ownership-bracket fingerprint for `cursor`'s placement keys (0 for `PlacementKey`).
    pub(crate) fn cursor_ownership_fingerprint(
        &self,
        cursor: &StorageSyncDeliveryCursor,
    ) -> Result<u64> {
        if !matches!(
            cursor.destination(),
            StorageSyncDestination::PhysicalOwner(_)
        ) {
            return Ok(0);
        }
        Ok(self
            .dht
            .storage_target_snapshot()?
            .ownership_fingerprint(cursor.placement_keys()))
    }

    /// Allocate a per-send admission token fenced to `(target, owner_epoch)` AND, when
    /// `destination` routes through a distinct forwarding hop (finger or bridge), pin and fence
    /// that hop's topology epoch as well. Returns `Ok(None)` if the forwarding hop transitioned
    /// while pinning its epoch so the caller defers the push cleanly.
    pub(crate) fn fenced_push_token(
        &self,
        target: Did,
        owner_epoch: u64,
        destination: StorageSyncDestination,
    ) -> Result<
        Option<(
            Arc<crate::dht::SendAdmissionToken>,
            Option<crate::dht::PeerTransitionGuard>,
        )>,
    > {
        if let Some(hop) = self.dht.next_hop_for_storage_sync(destination)? {
            if hop != target && hop != self.dht.did {
                let hop_guard = self.dht.watch_peer_transitions(hop)?;
                // Re-resolve the route AFTER registering `hop_guard` so a route change or
                // disconnect/reconnect before watcher registration defers cleanly.
                if self.dht.next_hop_for_storage_sync(destination)? != Some(hop) {
                    return Ok(None);
                }
                let Some(hop_epoch) = self.dht.commit_watched_peer_epoch(hop, &hop_guard)? else {
                    return Ok(None);
                };
                return Ok(Some((
                    Arc::new(crate::dht::SendAdmissionToken::for_peer_epoch_pair(
                        target,
                        owner_epoch,
                        hop,
                        hop_epoch,
                    )),
                    Some(hop_guard),
                )));
            }
        }
        Ok(Some((
            Arc::new(crate::dht::SendAdmissionToken::for_peer_epoch(
                target,
                owner_epoch,
            )),
            None,
        )))
    }

    /// Return the monotonic revision bumped whenever repair cooldown suppression is removed/replaced.
    pub(crate) fn storage_repair_cooldown_rev(&self) -> Result<u64> {
        Ok(self
            .storage_repair_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .table_rev)
    }

    /// Sample the current projected monotonic cooldown clock (ms) AFTER filtering/hashing so
    /// expiry checks never rely on a stale pre-hash timestamp.
    pub(crate) fn projected_repair_cooldown_now_ms(&self, raw_now_ms: i64) -> Result<i64> {
        let sample = self
            .dht
            .cooldown_clock_reading(u128::try_from(raw_now_ms.max(0)).unwrap_or(0));
        let fenced_ms = i64::try_from(sample.now_ms).unwrap_or(i64::MAX);
        Ok(self
            .storage_repair_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .fence_now_ms(fenced_ms, sample.allow_rollback_rebase))
    }

    /// Evaluate whether `cursor` is cooled down against a pre-resolved `(current_route,
    /// ownership_fingerprint)`, returning `Ok(Some((expiry_ms, projected_now_ms)))` when suppressed
    /// so bounded scan tracking can invalidate when any previously examined stamp expires.
    pub(crate) fn storage_repair_cooldown_expiry_for_route(
        &self,
        cursor: &StorageSyncDeliveryCursor,
        topology_epoch: u64,
        now_ms: i64,
        expected: (CooldownRoute, u64),
        mut content_fingerprint_of: impl FnMut() -> Result<[u8; 32]>,
    ) -> Result<Option<(i64, i64)>> {
        let sample = self
            .dht
            .cooldown_clock_reading(u128::try_from(now_ms.max(0)).unwrap_or(0));
        let fenced_ms = i64::try_from(sample.now_ms).unwrap_or(i64::MAX);
        let recorded = self
            .storage_repair_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .active_content_fingerprint(
                cursor,
                topology_epoch,
                (fenced_ms, sample.allow_rollback_rebase),
                expected,
            );
        match recorded {
            Some((expected_fp, expiry_ms, projected_now_ms))
                if expected_fp == content_fingerprint_of()? =>
            {
                Ok(Some((expiry_ms, projected_now_ms)))
            }
            _ => Ok(None),
        }
    }

    /// Boolean wrapper over [`Self::storage_repair_cooldown_expiry_for_route`].
    #[cfg(test)]
    pub(crate) fn is_storage_repair_cooled_down_for_route(
        &self,
        cursor: &StorageSyncDeliveryCursor,
        topology_epoch: u64,
        now_ms: i64,
        expected: (CooldownRoute, u64),
        content_fingerprint_of: impl FnMut() -> Result<[u8; 32]>,
    ) -> Result<bool> {
        Ok(self
            .storage_repair_cooldown_expiry_for_route(
                cursor,
                topology_epoch,
                now_ms,
                expected,
                content_fingerprint_of,
            )?
            .is_some())
    }

    /// Whether steady-state [`StorageSyncPurpose::AdditiveRepair`] for `cursor` is still inside
    /// its unchanged-topology rebroadcast cooldown at `(topology_epoch, now_ms)`.
    #[cfg(test)]
    pub(crate) fn is_storage_repair_cooled_down(
        &self,
        cursor: &StorageSyncDeliveryCursor,
        topology_epoch: u64,
        now_ms: i64,
        content_fingerprint: [u8; 32],
    ) -> Result<bool> {
        if !self.has_storage_repair_cooldown(cursor)? {
            return Ok(false);
        }
        let Some(current_route) = self.active_destination_cooldown_route(cursor.destination())?
        else {
            return Ok(false);
        };
        let snapshot = self.dht.storage_target_snapshot()?;
        let ownership_fingerprint = if matches!(
            cursor.destination(),
            StorageSyncDestination::PhysicalOwner(_)
        ) {
            snapshot.ownership_fingerprint(cursor.placement_keys())
        } else {
            0
        };
        self.is_storage_repair_cooled_down_for_route(
            cursor,
            topology_epoch,
            now_ms,
            (current_route, ownership_fingerprint),
            || Ok(content_fingerprint),
        )
    }

    /// Record that steady-state [`StorageSyncPurpose::AdditiveRepair`] for `cursor` was sent at
    /// `(topology_epoch, now_ms)` for `(expected_route, expected_ownership, content_fingerprint)`,
    /// returning `Ok(true)` if recorded or `Ok(false)` if skipped because the purpose was not
    /// `AdditiveRepair`, the owner/bridge route transitioned, or placement ownership changed.
    pub(crate) fn record_storage_repair_sent(
        &self,
        cursor: StorageSyncDeliveryCursor,
        topology_epoch: u64,
        now_ms: i64,
        expected: (CooldownRoute, u64, [u8; 32]),
    ) -> Result<bool> {
        let (expected_route, expected_ownership, content_fingerprint) = expected;
        if cursor.purpose() != StorageSyncPurpose::AdditiveRepair {
            return Ok(false);
        }
        let Some(current_route) = self.active_destination_cooldown_route(cursor.destination())?
        else {
            return Ok(false);
        };
        if current_route != expected_route {
            return Ok(false);
        }
        let (snap_epoch, snapshot) = self.dht.storage_target_snapshot_with_epoch()?;
        let is_physical_owner = matches!(
            cursor.destination(),
            StorageSyncDestination::PhysicalOwner(_)
        );
        // Non-`PhysicalOwner` destinations depend on the exact ring epoch, so any topology step
        // invalidates the send. For `PhysicalOwner`, a single unrelated peer transition bumps
        // `snap_epoch` to `topology_epoch + 1` while keeping `current_route == expected_route`
        // and `current_ownership == expected_ownership` intact; preserve the completed cooldown
        // under `snap_epoch` while still rejecting multi-step jumps where an intermediate owner
        // could have appeared and left in flight.
        let epoch_valid = snap_epoch == topology_epoch
            || (is_physical_owner && snap_epoch == topology_epoch.saturating_add(1));
        if !epoch_valid {
            return Ok(false);
        }
        let current_ownership = if is_physical_owner {
            snapshot.ownership_fingerprint(cursor.placement_keys())
        } else {
            0
        };
        if current_ownership != expected_ownership {
            return Ok(false);
        }
        let sample = self
            .dht
            .cooldown_clock_reading(u128::try_from(now_ms.max(0)).unwrap_or(0));
        let fenced_ms = i64::try_from(sample.now_ms).unwrap_or(i64::MAX);
        let recorded = self
            .storage_repair_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .record_sent(
                cursor,
                snap_epoch,
                fenced_ms,
                sample.allow_rollback_rebase,
                (current_route, current_ownership, content_fingerprint),
            );
        Ok(recorded)
    }

    /// Return whether an additive data-entry push to `peer` for `placement_key` is still inside
    /// its cooldown window at `now_ms`.
    #[cfg(test)]
    pub(crate) fn is_peer_entry_push_cooled_down(
        &self,
        peer: Did,
        placement_key: Did,
        now_ms: u128,
    ) -> Result<bool> {
        self.dht
            .is_peer_entry_push_cooled_down(peer, placement_key, now_ms)
    }

    /// Pre-arm provisional per-key push cooldowns BEFORE submitting a detached push to the
    /// outbound worker, returning a drop-safe watch guard that callers disarm on `Sent` (handing
    /// ownership to the worker) or drop to auto-revoke on `Deferred` / `Err` / task cancellation.
    pub(crate) fn pre_arm_detached_push_cooldown(
        &self,
        peer: Did,
        placement_keys: &[Did],
        owner_epoch: u64,
        token: &Arc<crate::dht::SendAdmissionToken>,
    ) -> Result<Option<crate::dht::DetachedSendWatchGuard>> {
        if placement_keys.is_empty() {
            return Ok(None);
        }
        let guard =
            self.dht
                .detached_send_watch_guard(peer, uuid::Uuid::nil(), Some(Arc::clone(token)));
        self.record_peer_entry_pushes_sent(
            peer,
            placement_keys,
            self.now_ms(),
            owner_epoch,
            Some(token),
        )?;
        Ok(Some(guard))
    }

    /// Record a batch of additive data-entry pushes to `peer` for `placement_keys` at `now_ms`
    /// under a single cooldown lock if `expected_owner_epoch` is still current and `token` has
    /// not cancelled.
    pub(crate) fn record_peer_entry_pushes_sent(
        &self,
        peer: Did,
        placement_keys: &[Did],
        now_ms: u128,
        expected_owner_epoch: u64,
        token: Option<&crate::dht::SendAdmissionToken>,
    ) -> Result<()> {
        self.record_peer_entry_pushes_sent_with_hop(
            peer,
            placement_keys,
            now_ms,
            expected_owner_epoch,
            None,
            token,
        )
    }

    /// Record a batch of additive data-entry pushes to `peer` bound to an explicit forwarding
    /// `hop_epoch` (for confirmed tracked repairs) or a detached `token`.
    pub(crate) fn record_peer_entry_pushes_sent_with_hop(
        &self,
        peer: Did,
        placement_keys: &[Did],
        now_ms: u128,
        expected_owner_epoch: u64,
        hop_epoch: Option<(Did, u64)>,
        token: Option<&crate::dht::SendAdmissionToken>,
    ) -> Result<()> {
        self.dht.record_peer_entry_pushes_sent(
            peer,
            placement_keys,
            now_ms,
            expected_owner_epoch,
            hop_epoch,
            token,
        )
    }

    /// Record a single additive data-entry push to `peer` for `placement_key` at `now_ms`.
    #[cfg(test)]
    pub(crate) fn record_peer_entry_push_sent(
        &self,
        peer: Did,
        placement_key: Did,
        now_ms: u128,
        expected_owner_epoch: u64,
        token: Option<&crate::dht::SendAdmissionToken>,
    ) -> Result<()> {
        let hop_epoch = if token.is_none() {
            self.destination_cooldown_route(StorageSyncDestination::PhysicalOwner(peer))?
                .1
                .filter(|&(hop, _)| hop != peer && hop != self.dht.did)
        } else {
            None
        };
        self.record_peer_entry_pushes_sent_with_hop(
            peer,
            &[placement_key],
            now_ms,
            expected_owner_epoch,
            hop_epoch,
            token,
        )
    }

    /// Return the current entry count in the repair cooldown table for unit tests.
    #[cfg(test)]
    pub(crate) fn storage_repair_cooldown_len_for_test(&self) -> Result<usize> {
        let cooldowns = self
            .storage_repair_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        Ok(cooldowns.len())
    }
}
