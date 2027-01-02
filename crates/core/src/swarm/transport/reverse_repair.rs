#![deny(missing_docs)]

//! One-shot reverse `AdditiveRepair` dispatch and dominance bookkeeping for inbound storage sync.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use super::repair_cooldown::carrier_push_cooldown_key;
use super::repair_cooldown::ReverseSketchScanReservation;
use super::storage_sync::ReverseReconcileCandidate;
use super::storage_sync::StorageSyncOutcome;
use super::SwarmTransport;
use crate::dht::Did;
use crate::dht::PeerRingAction;
use crate::dht::SendAdmissionToken;
use crate::error::Result;
use crate::message::EntrySync;
use crate::message::EntrySyncPush;
use crate::message::Message;
use crate::message::PayloadSender;

impl SwarmTransport {
    /// Send one-shot reverse `AdditiveRepair` deliveries back to `sender` when local join
    /// produced strictly newer carriers than `sender`'s pushed entries.
    ///
    /// Actions across all candidates are coalesced before cooldown filtering so multiple local
    /// placements of the same entry join cleanly into one reverse payload. Per-`(sender, key)`
    /// push cooldowns break ping-pong loops on hot `EntryKind::Data` carriers under concurrent
    /// writes, and dominance digests are recorded only for candidates whose reverse deliveries
    /// were all queued (or unnecessary), preserving asymmetric-edge convergence after expiry.
    pub(crate) async fn send_reverse_reconcile_repairs(
        &self,
        sender: Did,
        reverse_repairs: &[ReverseReconcileCandidate],
    ) -> Result<()> {
        let Some(first) = reverse_repairs.first() else {
            return Ok(());
        };
        if self.get_connection(sender).is_none() {
            return Ok(());
        }
        // Use the `owner_epoch` captured before the inbound batch persisted its entries and
        // discard stale work immediately if `sender` was already replaced.
        let owner_epoch = first.owner_epoch;
        if self.dht.active_peer_topology_epoch(sender)? != Some(owner_epoch) {
            return Ok(());
        }
        let covered_sketch_pairs = self
            .dispatch_symmetric_delta_reverse_sketches(sender, owner_epoch, reverse_repairs)
            .await?;
        let (reverse_actions, needs_reverse_did) =
            self.collect_reverse_repair_actions(sender, reverse_repairs, &covered_sketch_pairs)?;
        if reverse_actions.is_empty() && !reverse_repairs.iter().any(|c| c.cache_dominance) {
            return Ok(());
        }
        let egress = self.protocol_egress();
        let mut incomplete_dids = BTreeSet::new();
        let mut sent_tokens_by_did: BTreeMap<Did, Vec<Arc<SendAdmissionToken>>> = BTreeMap::new();
        let mut _hop_guards = Vec::new();
        for delivery in PeerRingAction::from(reverse_actions).coalesced_storage_sync_deliveries()? {
            let mut push = EntrySyncPush::from_delivery(delivery);
            if self.dht.active_peer_topology_epoch(sender)? != Some(owner_epoch) {
                return Ok(());
            }
            // Capture ONE fenced route BEFORE filtering `push.data` so cooldown checks and
            // dispatch (which defers if routing switches away from `token`'s hop) use the exact
            // same forwarding route.
            let Some((token, hop_guard)) =
                self.fenced_push_token(sender, owner_epoch, push.destination)?
            else {
                incomplete_dids.extend(push.data.iter().map(|placed| placed.entry.did));
                continue;
            };
            // Atomically check cooldown eligibility AND reserve provisional push cooldowns for all
            // eligible `EntryKind::Data` keys under one cooldown lock so concurrent reverse repairs
            // on different inbound connections cannot race past throttling.
            let mut pre_queue_guard = self.dht.detached_send_watch_guard(
                sender,
                uuid::Uuid::nil(),
                Some(Arc::clone(&token)),
            );
            let eligible = self.filter_and_reserve_reverse_push_entries(
                sender,
                owner_epoch,
                &token,
                push.data,
                &mut incomplete_dids,
            )?;
            if eligible.is_empty() {
                continue;
            }
            let mut batch_dids: Vec<Did> = eligible.iter().map(|placed| placed.entry.did).collect();
            batch_dids.sort_unstable();
            batch_dids.dedup();
            push.data = eligible;
            if let Some(guard) = hop_guard {
                _hop_guards.push(guard);
            }
            let tracked_egress = egress.with_admission_token(&token);
            let outcome = self
                .send_storage_sync_or_defer(push, &tracked_egress, "reverse_reconcile_repair")
                .await?;
            if matches!(outcome, StorageSyncOutcome::Sent(_)) {
                pre_queue_guard.disarm();
                for did in batch_dids {
                    sent_tokens_by_did
                        .entry(did)
                        .or_default()
                        .push(Arc::clone(&token));
                }
            } else {
                incomplete_dids.extend(batch_dids);
            }
        }
        self.record_reverse_reconcile_dominance(
            sender,
            owner_epoch,
            reverse_repairs,
            &needs_reverse_did,
            &incomplete_dids,
            &sent_tokens_by_did,
        )
    }

    /// Atomically filter out cooled-down `EntryKind::Data` entries and reserve provisional push
    /// cooldowns for every eligible key under one cooldown lock, marking skipped DIDs in
    /// `incomplete_dids` so dominance waits for the next unthrottled repair.
    fn filter_and_reserve_reverse_push_entries(
        &self,
        sender: Did,
        owner_epoch: u64,
        token: &SendAdmissionToken,
        entries: Vec<crate::dht::entry::PlacedEntry>,
        incomplete_dids: &mut BTreeSet<Did>,
    ) -> Result<Vec<crate::dht::entry::PlacedEntry>> {
        let candidate_data_keys: Vec<Did> = entries
            .iter()
            .filter(|placed| !placed.entry.kind.is_relay_inbox())
            .map(|placed| {
                super::repair_cooldown::carrier_push_cooldown_key(placed.key, placed.entry.did)
            })
            .collect();
        let reserved = self.dht.filter_and_reserve_peer_entry_pushes(
            sender,
            &candidate_data_keys,
            self.now_ms(),
            owner_epoch,
            token,
        )?;
        let mut eligible = Vec::with_capacity(entries.len());
        for placed in entries {
            if !placed.entry.kind.is_relay_inbox()
                && !reserved.contains(&super::repair_cooldown::carrier_push_cooldown_key(
                    placed.key,
                    placed.entry.did,
                ))
            {
                incomplete_dids.insert(placed.entry.did);
                continue;
            }
            eligible.push(placed);
        }
        Ok(eligible)
    }

    /// Build reverse-repair actions for every candidate whose joined entry requires pushing back,
    /// dropping individual `(placement_key, entry_did)` copies for symmetric `DeltaRepair` hints
    /// already advertised by a delivered reverse `ReconcileSketch`.
    fn collect_reverse_repair_actions(
        &self,
        sender: Did,
        reverse_repairs: &[ReverseReconcileCandidate],
        covered_sketch_pairs: &BTreeSet<(Did, Did)>,
    ) -> Result<(Vec<PeerRingAction>, BTreeSet<Did>)> {
        let redundancy = self.storage_redundancy();
        let mut reverse_actions = Vec::with_capacity(reverse_repairs.len());
        let mut needs_reverse_did = BTreeSet::new();
        for candidate in reverse_repairs {
            let excluded = (!candidate.cache_dominance && !covered_sketch_pairs.is_empty())
                .then_some(covered_sketch_pairs);
            let action = self.dht.reverse_repair_action_for_peer(
                sender,
                &candidate.entry,
                redundancy,
                excluded,
            )?;
            if !matches!(action, PeerRingAction::None) {
                needs_reverse_did.insert(candidate.entry.did);
                reverse_actions.push(action);
            }
        }
        Ok((reverse_actions, needs_reverse_did))
    }

    /// On symmetric edges (`knows_vnode_owner(sender)`), dispatch a reverse `ReconcileSketch` for
    /// `DeltaRepair` reverse hints (`!cache_dominance`) so concurrent hot-key writes converge via
    /// ~10 KB deltas instead of full `AdditiveRepair` pushes.
    ///
    /// Returns the exact `(placement_key, entry_did)` pairs advertised by the delivered sketch so
    /// uncovered placements (such as coset-colliding noncanonical occupants) keep targeted full
    /// push fallback.
    async fn dispatch_symmetric_delta_reverse_sketches(
        &self,
        sender: Did,
        owner_epoch: u64,
        reverse_repairs: &[ReverseReconcileCandidate],
    ) -> Result<BTreeSet<(Did, Did)>> {
        // Avoid building a virtual-node snapshot on ordinary additive or relay-only batches.
        if !reverse_repairs.iter().any(|c| !c.cache_dominance) {
            return Ok(BTreeSet::new());
        }
        let redundancy = self.storage_redundancy();
        if redundancy <= 1 {
            return Ok(BTreeSet::new());
        }
        let snapshot = self.dht.storage_target_snapshot()?;
        if !snapshot.knows_vnode_owner(sender) {
            return Ok(BTreeSet::new());
        }
        let now_ms = self.now_ms();
        let peer_target = crate::dht::StorageSyncTarget::Remote(
            crate::dht::StorageSyncDestination::PhysicalOwner(sender),
        );
        // Only hint carriers that have at least one target placement on `sender` NOT already
        // suppressed by an active direct push cooldown, matching `snapshot_for_delta_reverse_offer`
        // so hot-key bounce writes do not trigger redundant sketches and answers. If multiple
        // candidates for the same DID in this batch have distinct `stored_digest`s, exclude that
        // DID from digest-based sketch suppression so all versions are joined and pushed cleanly.
        let mut hinted_digests: BTreeMap<Did, [u8; 32]> = BTreeMap::new();
        let mut conflicting_dids: BTreeSet<Did> = BTreeSet::new();
        for candidate in reverse_repairs.iter().filter(|c| !c.cache_dominance) {
            if conflicting_dids.contains(&candidate.entry.did) {
                continue;
            }
            if let Some(&existing) = hinted_digests.get(&candidate.entry.did) {
                if existing != candidate.stored_digest {
                    hinted_digests.remove(&candidate.entry.did);
                    conflicting_dids.insert(candidate.entry.did);
                }
                continue;
            }
            let mut has_uncooled = false;
            for placement_key in candidate.entry.did.rotate_affine(redundancy)? {
                if snapshot.target_for(placement_key) == peer_target
                    && !self.dht.is_direct_peer_entry_push_cooled_down(
                        sender,
                        carrier_push_cooldown_key(placement_key, candidate.entry.did),
                        now_ms,
                    )?
                {
                    has_uncooled = true;
                    break;
                }
            }
            if has_uncooled {
                hinted_digests.insert(candidate.entry.did, candidate.stored_digest);
            }
        }
        if hinted_digests.is_empty() {
            return Ok(BTreeSet::new());
        }
        let reservation = self.try_reserve_reverse_sketch_scan(sender, owner_epoch, now_ms)?;
        self.dispatch_reserved_reverse_delta_sketch(
            sender,
            owner_epoch,
            reservation,
            &hinted_digests,
            &snapshot,
            now_ms,
        )
        .await
    }

    /// Complete a pre-reserved reverse `ReconcileSketch` dispatch on a symmetric edge (#1467).
    ///
    /// Returns only the hinted `(placement_key, entry_did)` pairs whose advertised digest matches
    /// `hinted_digests` AND whose detached `SendAdmissionToken` has not been cancelled:
    /// - Matching canonical placements covered by an uncancelled sketch skip full pushes.
    /// - Digest mismatches (e.g. placement handoff or newer local write), cancelled/failed sketch
    ///   deliveries, noncanonical occupants, or declined scans return empty coverage for targeted
    ///   full-push fallback.
    pub(crate) async fn dispatch_reserved_reverse_delta_sketch(
        &self,
        peer: Did,
        owner_epoch: u64,
        reservation: ReverseSketchScanReservation,
        hinted_digests: &BTreeMap<Did, [u8; 32]>,
        snapshot: &crate::dht::StorageTargetSnapshot,
        now_ms: u128,
    ) -> Result<BTreeSet<(Did, Did)>> {
        let redundancy = self.storage_redundancy();
        if redundancy <= 1 || hinted_digests.is_empty() || !snapshot.knows_vnode_owner(peer) {
            return Ok(BTreeSet::new());
        }
        let (scan_permit, reservation_gen) = match reservation {
            ReverseSketchScanReservation::Reserved {
                permit,
                reservation_gen,
            } => (permit, reservation_gen),
            ReverseSketchScanReservation::Cached(cached_digests) => {
                return Ok(cached_digests
                    .into_iter()
                    .filter(|&((_, entry_did), digest)| {
                        hinted_digests.get(&entry_did) == Some(&digest)
                    })
                    .map(|(pair, _)| pair)
                    .collect());
            }
            ReverseSketchScanReservation::Declined => return Ok(BTreeSet::new()),
        };
        let hinted_dids: BTreeSet<Did> = hinted_digests.keys().copied().collect();
        let sketch_result = self
            .dht
            .affine_reconcile_sketch_for_known_peer(
                peer,
                snapshot,
                redundancy,
                &hinted_dids,
                now_ms,
            )
            .await;
        // Release the in-flight scan permit immediately once the storage scan finishes.
        drop(scan_permit);
        let (sketch, covered_items) = match sketch_result {
            Ok((Some(sketch), covered_items)) => (sketch, covered_items),
            Ok((None, _)) => return Ok(BTreeSet::new()),
            Err(err) => {
                tracing::warn!(
                    %peer,
                    error = %err,
                    "reverse delta reconcile sketch construction failed; falling back to targeted push"
                );
                return Ok(BTreeSet::new());
            }
        };
        if self.dht.active_peer_topology_epoch(peer)? != Some(owner_epoch) {
            return Ok(BTreeSet::new());
        }
        let token = Arc::new(SendAdmissionToken::for_direct_reverse_push(
            peer,
            owner_epoch,
        ));
        let egress = self.protocol_egress();
        if egress
            .with_admission_token(&token)
            .send_direct_message(Message::EntrySync(EntrySync::ReconcileSketch(sketch)), peer)
            .await
            .is_err()
            || token.is_cancelled()
        {
            return Ok(BTreeSet::new());
        }
        let covered_digests: BTreeMap<(Did, Did), [u8; 32]> = covered_items
            .iter()
            .map(|&(remote_key, entry_did, digest)| ((remote_key, entry_did), digest))
            .collect();
        // Exclude a pair from the caller's targeted push ONLY if the freshly scanned sketch
        // advertised the exact digest the caller captured (avoiding stale suppression if a newer
        // placement was handed off between the hint and the store scan).
        let matching_covered: BTreeSet<(Did, Did)> = covered_digests
            .iter()
            .filter(|&(&(_, entry_did), digest)| hinted_digests.get(&entry_did) == Some(digest))
            .map(|(&pair, _)| pair)
            .collect();
        self.record_reverse_sketch_covered(
            peer,
            owner_epoch,
            reservation_gen,
            token,
            covered_digests,
        )?;
        Ok(matching_covered)
    }

    /// Record permanent dominance (fenced by `owner_epoch`) for candidates needing no reverse push
    /// and provisional token-bound dominance for candidates whose reverse batches were all queued.
    fn record_reverse_reconcile_dominance(
        &self,
        sender: Did,
        owner_epoch: u64,
        reverse_repairs: &[ReverseReconcileCandidate],
        needs_reverse_did: &BTreeSet<Did>,
        incomplete_dids: &BTreeSet<Did>,
        sent_tokens_by_did: &BTreeMap<Did, Vec<Arc<SendAdmissionToken>>>,
    ) -> Result<()> {
        for candidate in reverse_repairs {
            if !candidate.cache_dominance {
                continue;
            }
            if !needs_reverse_did.contains(&candidate.entry.did) {
                self.dht.record_dominated_reconcile_digest(
                    sender,
                    candidate.key,
                    candidate.remote_digest,
                    candidate.stored_digest,
                    Some(owner_epoch),
                )?;
            } else if !incomplete_dids.contains(&candidate.entry.did) {
                if let Some(tokens) = sent_tokens_by_did.get(&candidate.entry.did) {
                    let recorded_at_ms = self.now_ms();
                    self.dht.record_provisional_dominated_reconcile_digest(
                        sender,
                        candidate.key,
                        (candidate.remote_digest, candidate.stored_digest),
                        owner_epoch,
                        recorded_at_ms,
                        tokens,
                    )?;
                }
            }
        }
        Ok(())
    }
}
