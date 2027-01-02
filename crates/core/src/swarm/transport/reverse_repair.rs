#![deny(missing_docs)]

//! One-shot reverse `AdditiveRepair` dispatch and dominance bookkeeping for inbound storage sync.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use super::repair_cooldown::carrier_push_cooldown_key;
use super::storage_sync::ReverseReconcileCandidate;
use super::storage_sync::StorageSyncOutcome;
use super::SwarmTransport;
use crate::dht::Did;
use crate::dht::PeerRingAction;
use crate::dht::SendAdmissionToken;
use crate::dht::StorageSyncDestination;
use crate::dht::StorageSyncTarget;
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
        let knows_sender = self
            .dispatch_symmetric_delta_reverse_sketches(sender, owner_epoch, reverse_repairs)
            .await?;
        let (reverse_actions, needs_reverse_did) =
            self.collect_reverse_repair_actions(sender, reverse_repairs, knows_sender)?;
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

    /// Build reverse-repair actions for every candidate whose joined entry requires pushing back
    /// (skipping symmetric `DeltaRepair` hints already handled by reverse `ReconcileSketch`).
    fn collect_reverse_repair_actions(
        &self,
        sender: Did,
        reverse_repairs: &[ReverseReconcileCandidate],
        knows_sender: bool,
    ) -> Result<(Vec<PeerRingAction>, BTreeSet<Did>)> {
        let redundancy = self.storage_redundancy();
        let mut reverse_actions = Vec::with_capacity(reverse_repairs.len());
        let mut needs_reverse_did = BTreeSet::new();
        for candidate in reverse_repairs {
            if !candidate.cache_dominance && knows_sender {
                continue;
            }
            let action =
                self.dht
                    .reverse_repair_action_for_peer(sender, &candidate.entry, redundancy)?;
            if !matches!(action, PeerRingAction::None) {
                needs_reverse_did.insert(candidate.entry.did);
                reverse_actions.push(action);
            }
        }
        Ok((reverse_actions, needs_reverse_did))
    }

    /// On symmetric edges (`knows_vnode_owner(sender)`), dispatch a reverse `ReconcileSketch` for
    /// `DeltaRepair` reverse hints (`!cache_dominance`) so concurrent hot-key writes converge via
    /// ~10 KB deltas instead of full `AdditiveRepair` pushes; returns `knows_vnode_owner(sender)`.
    async fn dispatch_symmetric_delta_reverse_sketches(
        &self,
        sender: Did,
        owner_epoch: u64,
        reverse_repairs: &[ReverseReconcileCandidate],
    ) -> Result<bool> {
        let snapshot = self.dht.storage_target_snapshot()?;
        let knows_sender = snapshot.knows_vnode_owner(sender);
        if knows_sender {
            let sketch_dids: Vec<Did> = reverse_repairs
                .iter()
                .filter(|c| !c.cache_dominance)
                .map(|c| c.entry.did)
                .collect();
            if !sketch_dids.is_empty() {
                self.send_reverse_delta_reconcile_sketch(
                    sender,
                    owner_epoch,
                    &sketch_dids,
                    &snapshot,
                    self.now_ms(),
                )
                .await?;
            }
        }
        Ok(knows_sender)
    }

    /// Trigger reverse element-level delta convergence on a symmetric edge by reserving
    /// `PEER_ENTRY_PUSH_COOLDOWN_MS` for `carrier_dids` and sending one ~1 KB `AffineStorage`
    /// [`EntrySync::ReconcileSketch`] directly to `peer` instead of pushing full carriers (#1467).
    pub(crate) async fn send_reverse_delta_reconcile_sketch(
        &self,
        peer: Did,
        owner_epoch: u64,
        carrier_dids: &[Did],
        snapshot: &crate::dht::StorageTargetSnapshot,
        now_ms: u128,
    ) -> Result<()> {
        let redundancy = self.storage_redundancy();
        if redundancy <= 1 || carrier_dids.is_empty() || !snapshot.knows_vnode_owner(peer) {
            return Ok(());
        }
        let peer_target = StorageSyncTarget::Remote(StorageSyncDestination::PhysicalOwner(peer));
        let mut cooldown_keys = Vec::new();
        let mut seen_dids = BTreeSet::new();
        for &carrier_did in carrier_dids {
            if !seen_dids.insert(carrier_did) {
                continue;
            }
            for remote_key in carrier_did.rotate_affine(redundancy)? {
                if snapshot.target_for(remote_key) == peer_target {
                    cooldown_keys.push(carrier_push_cooldown_key(remote_key, carrier_did));
                }
            }
        }
        if cooldown_keys.is_empty() {
            return Ok(());
        }
        let token = Arc::new(SendAdmissionToken::for_direct_reverse_push(
            peer,
            owner_epoch,
        ));
        let mut pre_queue_guard =
            self.dht
                .detached_send_watch_guard(peer, uuid::Uuid::nil(), Some(Arc::clone(&token)));
        let reserved = self.dht.filter_and_reserve_peer_entry_pushes(
            peer,
            &cooldown_keys,
            now_ms,
            owner_epoch,
            &token,
        )?;
        if reserved.is_empty() {
            return Ok(());
        }
        let Some(sketch) = self
            .dht
            .affine_reconcile_sketch_for_known_peer(peer, redundancy, now_ms)
            .await?
        else {
            return Ok(());
        };
        if self.dht.active_peer_topology_epoch(peer)? != Some(owner_epoch) {
            return Ok(());
        }
        let egress = self.protocol_egress();
        if egress
            .with_admission_token(&token)
            .send_direct_message(Message::EntrySync(EntrySync::ReconcileSketch(sketch)), peer)
            .await
            .is_ok()
        {
            pre_queue_guard.disarm();
        }
        Ok(())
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
