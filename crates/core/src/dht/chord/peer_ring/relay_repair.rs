#![deny(missing_docs)]

//! Thin effect shell for Rateless IBLT (`RIBLT`) anti-entropy on [`PeerRing`] (#777, #1381).
//!
//! All pure protocol transitions, set canonicalization, cursor paging, and republication planning
//! live in [`super::reconcile_model`]. Every method here follows strict `Read Snapshot -> Pure
//! Compute -> Commit Storage / Session Effects` discipline.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use super::reconcile_cooldowns::CooldownSample;
use super::reconcile_cooldowns::SendAdmissionToken;
use super::reconcile_model;
use super::reconcile_model::ReconcileRoundPlan;
use super::reconcile_model::SessionEffect;
use super::reconcile_model::SketchPrecheck;
use super::PeerRing;
use crate::algebra::ReconcileItem;
use crate::algebra::RibltDecoder;
use crate::dht::entry::AdmittedEntry;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryKind;
use crate::dht::entry::PlacedEntry;
use crate::dht::reconcile::EntryReconcileRequest;
use crate::dht::reconcile::EntryReconcileSketch;
use crate::dht::reconcile::ReconcilePayload;
use crate::dht::reconcile::ReconcileScope;
use crate::dht::reconcile::WantedKeys;
use crate::dht::reconcile::MAX_RECONCILE_WANTED_KEYS;
use crate::dht::storage::coalesce_by_key;
use crate::dht::storage::StorageSyncTarget;
use crate::dht::storage::StorageTargetSnapshot;
use crate::dht::Did;
use crate::dht::PeerRingAction;
use crate::dht::StorageKey;
use crate::dht::StorageSyncDestination;
use crate::error::Error;
use crate::error::Result;
use crate::fair_admission::Principal;

/// Return whether `err` from a local self-placement join should skip only that slot rather than
/// aborting the entire storage republication pass.
pub(crate) const fn is_skippable_local_republish_error(err: &Error) -> bool {
    matches!(
        err,
        Error::InvalidMessage(_)
            | Error::EntryDidNotEqual
            | Error::EntryElementsExceedMax { .. }
            | Error::EntryTombstonesExceedMax { .. }
            | Error::RemovalCapacityExhausted { .. }
            | Error::DataEntryWriteUnauthorized
    )
}

/// Result of ingesting an inbound [`EntryReconcileSketch`]: the outbound request to emit,
/// any already-held divergent `AffineStorage` keys whose pull cooldowns must be armed once the
/// request is queued, and the fenced read-clock timestamp used for expiry comparison.
pub(crate) struct IngestedReconcileSketch {
    /// Outbound reconciliation request to send back to the sketch origin.
    pub(crate) request: EntryReconcileRequest,
    /// Already-held `AffineStorage` placement keys requested due to digest divergence.
    pub(crate) divergent_affine_keys: Vec<Did>,
    /// Fenced read-epoch timestamp (`read_epoch_ms_for`) matching the cooldown expiry clock.
    pub(crate) fenced_now_ms: u128,
    /// Origin peer topology epoch captured after `classify_sketch_peer` admitted the sketch.
    pub(crate) origin_epoch: u64,
}

impl IngestedReconcileSketch {
    /// Wrap a continuation-only request that carries no newly requested divergent `AffineStorage` keys.
    const fn settled(
        request: EntryReconcileRequest,
        fenced_now_ms: u128,
        origin_epoch: u64,
    ) -> Self {
        Self {
            request,
            divergent_affine_keys: Vec::new(),
            fenced_now_ms,
            origin_epoch,
        }
    }
}

/// Per-frame topology and clock context shared across inbound sketch shell steps.
#[derive(Clone, Copy)]
struct InboundReconcileContext<'a> {
    /// Authenticated message origin.
    sender: Did,
    /// Origin peer topology epoch captured after admission classification.
    origin_epoch: u64,
    /// Protocol mode `storage_redundancy`.
    redundancy: u16,
    /// Whether `sender` currently holds a live direct transport connection with this node.
    peer_connected: bool,
    /// Whether `(sender, scope)` occupies the pinned topology tier in `ReconcileSessions`.
    pinned: bool,
    /// Captured topology snapshot when `scope == ReconcileScope::AffineStorage`.
    snapshot: Option<&'a StorageTargetSnapshot>,
    /// Current logical epoch timestamp (ms).
    now_ms: u128,
}

impl PeerRing {
    /// Drop all active RIBLT reconciliation sessions and dominance witnesses for `peer`.
    pub(super) fn clear_reconcile_sessions_for_peer(&self, peer: Did) -> Result<()> {
        self.reconcile_sessions
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .remove_peer(peer);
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

    /// Resolve the live cooldown clock reading and whether `ElapsedClock` may rebase on backward
    /// readings (only when an injected non-monotonic test clock is active).
    ///
    /// In production (`monotonic_read_guard == true`), `read_epoch_ms_for` already enforces an OS
    /// monotonic floor, so any backward reading is a stale pre-await snapshot and must not rebase
    /// `ElapsedClock`. Taking `caller_now_ms.max(self.clock.now_ms())` also refreshes stale
    /// pre-await timestamps while honoring simulated future timestamps in tests.
    pub(crate) fn cooldown_clock_reading(&self, caller_now_ms: u128) -> CooldownSample {
        let now_ms = if self.monotonic_read_guard {
            self.read_epoch_ms_for(caller_now_ms.max(self.clock.now_ms()))
        } else {
            self.read_epoch_ms_for(caller_now_ms)
        };
        CooldownSample {
            now_ms,
            allow_rollback_rebase: !self.monotonic_read_guard,
        }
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

    /// Return whether `(peer, key, remote_digest)` was already proven dominated by `local_digest`.
    fn is_dominated_reconcile_digest(
        &self,
        peer: Did,
        key: Did,
        remote_digest: [u8; 32],
        local_digest: [u8; 32],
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
            .is_provisional_dominated(peer, key, remote_digest, local_digest, sample))
    }

    /// Return the monotonic topology epoch counter for `peer`.
    pub(crate) fn peer_topology_epoch(&self, peer: Did) -> Result<u64> {
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .peer_topology_epoch(peer))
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
        for &peer in peers {
            cooldowns.bump_peer_epoch(peer);
            sessions.remove_peer(peer);
        }
        Ok(())
    }

    /// Return whether a divergent pull of already-held `(peer, key)` is inside its cooldown window.
    fn is_divergent_reconcile_pull_cooled_down(
        &self,
        peer: Did,
        key: Did,
        now_ms: u128,
    ) -> Result<bool> {
        let sample = self.cooldown_clock_reading(now_ms);
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .is_divergent_pull_cooled_down(peer, key, sample))
    }

    /// Record that divergent pulls for already-held `(peer, keys)` were queued under `token` at
    /// `fenced_now_ms`, skipping if `expected_owner_epoch` is stale or `token` cancelled.
    pub(crate) fn record_divergent_reconcile_pulls(
        &self,
        peer: Did,
        keys: &[Did],
        fenced_now_ms: u128,
        expected_owner_epoch: u64,
        token: Option<&SendAdmissionToken>,
    ) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let sample = self.cooldown_clock_reading(fenced_now_ms);
        self.reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .record_divergent_pulls(peer, keys, sample, expected_owner_epoch, token);
        Ok(())
    }

    /// Return whether an additive data-entry push to `peer` for `placement_key` is in cooldown
    /// under the monotonic fenced read clock.
    pub(crate) fn is_peer_entry_push_cooled_down(
        &self,
        peer: Did,
        placement_key: Did,
        now_ms: u128,
    ) -> Result<bool> {
        let sample = self.cooldown_clock_reading(now_ms);
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .is_peer_entry_push_cooled_down(peer, placement_key, sample))
    }

    /// Record a batch of additive data-entry pushes to `peer` for `placement_keys` under a single
    /// cooldown lock and monotonic fenced read clock if `expected_owner_epoch` is still current
    /// and `token` has not cancelled.
    pub(crate) fn record_peer_entry_pushes_sent(
        &self,
        peer: Did,
        placement_keys: &[Did],
        now_ms: u128,
        expected_owner_epoch: u64,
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
                token,
            );
        Ok(())
    }

    /// Handle admission of a detached protocol send: does zero work for unrelated sends (`None`),
    /// and promotes provisional push cooldowns for cooldown-tracked sends (`Some(token)`).
    pub(crate) fn on_detached_send_admitted(
        &self,
        token: Option<&SendAdmissionToken>,
    ) -> Result<()> {
        let Some(token) = token else {
            return Ok(());
        };
        token.mark_admitted();
        self.reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .confirm_admitted_send(token.id());
        Ok(())
    }

    /// Handle cancellation/drop of a detached protocol send: revokes any relay-custody declaration
    /// for `(peer, tx_id)` and, if cooldown-tracked (`Some(token)`), marks `token` cancelled and
    /// revokes its provisional cooldowns/dominance witnesses.
    pub(crate) fn on_detached_send_cancelled(
        &self,
        peer: Did,
        tx_id: uuid::Uuid,
        token: Option<&SendAdmissionToken>,
    ) -> Result<()> {
        self.clear_relay_custody_declaration(peer, tx_id)?;
        if let Some(token) = token {
            token.mark_cancelled();
            self.reconcile_cooldowns
                .lock()
                .map_err(|_| Error::LockPoisoned)?
                .revoke_cancelled_send(token.id());
        }
        Ok(())
    }

    /// Build a one-shot additive-repair action pushing `joined` back to connected `peer`'s
    /// placements when `joined` strictly dominates the copy `peer` just delivered (#1381, R2-02).
    pub(crate) fn reverse_repair_action_for_peer(
        &self,
        peer: Did,
        joined: &Entry,
        redundancy: u16,
    ) -> Result<PeerRingAction> {
        if peer == self.did || !joined.is_syncable_data_carrier() {
            return Ok(PeerRingAction::None);
        }
        match joined.kind {
            EntryKind::RelayMessage => {
                let (prev, next) = self.relay_chain_neighbours()?;
                if prev != Some(peer) && next != Some(peer) {
                    return Ok(PeerRingAction::None);
                }
                Ok(PeerRingAction::sync_entries_for_repair(
                    StorageSyncDestination::PhysicalOwner(peer),
                    vec![PlacedEntry::new(joined.did, joined.clone())],
                ))
            }
            EntryKind::Data => {
                if redundancy <= 1 {
                    return Ok(PeerRingAction::None);
                }
                let snapshot = self.storage_target_snapshot()?;
                let augmented;
                let effective = if !snapshot.knows_vnode_owner(peer) {
                    augmented = snapshot.with_vnode_peer(peer);
                    &augmented
                } else {
                    &snapshot
                };
                let peer_target =
                    StorageSyncTarget::Remote(StorageSyncDestination::PhysicalOwner(peer));
                let mut copies = Vec::new();
                for placement_key in joined.did.rotate_affine(redundancy)? {
                    if effective.target_for(placement_key) == peer_target {
                        copies.push(PlacedEntry::new(placement_key, joined.clone()));
                    }
                }
                if copies.is_empty() {
                    Ok(PeerRingAction::None)
                } else {
                    Ok(PeerRingAction::sync_entries_for_repair(
                        StorageSyncDestination::PhysicalOwner(peer),
                        copies,
                    ))
                }
            }
        }
    }

    /// Apply a pure [`SessionEffect`] to [`Self::reconcile_sessions`].
    fn commit_session_effect(
        &self,
        key: (Did, ReconcileScope),
        pinned: bool,
        effect: SessionEffect,
    ) -> Result<()> {
        if matches!(effect, SessionEffect::Unchanged) {
            return Ok(());
        }
        self.reconcile_sessions
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .apply(key, pinned, effect);
        Ok(())
    }

    /// Classify whether `sender` may initiate or continue an inbound [`EntryReconcileSketch`],
    /// returning `Some(pinned)` when admitted and `None` when rejected.
    ///
    /// Security & Topology Law (R2-01, R2-03):
    /// - `RelayChain`: admits only direct chain neighbors (`prev` or `next`, `pinned = true`).
    /// - `AffineStorage`: admits direct 1-hop referenced topology peers (`pinned = true`) and
    ///   live direct connections (`peer_connected`, `pinned = is_referenced_peer`) for asymmetric
    ///   directed-edge push parity, while rejecting unconnected 2-hop `bridged` hints so forged
    ///   2-hop identities can never allocate or evict sessions.
    fn classify_sketch_peer(
        &self,
        sender: Did,
        scope: ReconcileScope,
        redundancy: u16,
        peer_connected: bool,
        snapshot: Option<&StorageTargetSnapshot>,
    ) -> Result<Option<bool>> {
        if sender == self.did {
            return Ok(None);
        }
        match scope {
            ReconcileScope::RelayChain => {
                let (prev, next) = self.relay_chain_neighbours()?;
                Ok((prev == Some(sender) || next == Some(sender)).then_some(true))
            }
            ReconcileScope::AffineStorage => {
                let Some(snap) = snapshot.filter(|_| redundancy > 1) else {
                    return Ok(None);
                };
                let referenced = snap.is_referenced_peer(sender);
                Ok((referenced || peer_connected).then_some(referenced))
            }
        }
    }

    /// Return whether `requester` is authorized to pull entries or request continuation sketches
    /// via [`EntryReconcileRequest`].
    ///
    /// Security Law (R2-01):
    /// Unlike [`Self::classify_sketch_peer`], this node only initiates `AffineStorage` sketches to
    /// peers already registered in its own virtual-node ring (`snap.knows_vnode_owner(requester)`).
    /// Requiring `snap.knows_vnode_owner(requester) && (peer_connected || snap.is_referenced_peer(requester))`
    /// prevents unreferenced connected peers from enumerating keys or synthesizing virtual-node
    /// ownership via unsolicited `FallbackItems` requests, and blocks unconnected 2-hop `bridged`
    /// peers from triggering multi-hop relay amplification.
    fn permits_reconcile_request_peer(
        &self,
        requester: Did,
        scope: ReconcileScope,
        redundancy: u16,
        peer_connected: bool,
        snapshot: Option<&StorageTargetSnapshot>,
    ) -> Result<bool> {
        if requester == self.did {
            return Ok(false);
        }
        match scope {
            ReconcileScope::RelayChain => {
                let (prev, next) = self.relay_chain_neighbours()?;
                Ok(prev == Some(requester) || next == Some(requester))
            }
            ReconcileScope::AffineStorage => Ok(redundancy > 1
                && snapshot.is_some_and(|s| {
                    s.knows_vnode_owner(requester)
                        && (peer_connected || s.is_referenced_peer(requester))
                })),
        }
    }

    /// Read all live `RelayMessage` carriers indexed by placement [`Did`].
    async fn live_relay_carriers(&self, now_ms: u128) -> Result<BTreeMap<Did, Entry>> {
        Ok(self
            .live_storage_entries_of_kind(EntryKind::RelayMessage, now_ms)
            .await?
            .into_iter()
            .map(|(key, entry)| (key.placement(), entry))
            .collect())
    }

    /// Read all live, sync-admissible `Data` entries both by placement key and coalesced by `(kind, did)`.
    async fn live_data_by_placement_and_coalesced(
        &self,
        now_ms: u128,
    ) -> Result<(BTreeMap<Did, Entry>, Vec<Entry>)> {
        let mut by_placement = BTreeMap::new();
        for (key, entry) in self
            .live_storage_entries_of_kind(EntryKind::Data, now_ms)
            .await?
        {
            if entry.is_syncable_data_carrier() {
                by_placement.insert(key.placement(), entry);
            }
        }
        let coalesced = coalesce_by_key(
            by_placement.values().cloned(),
            |entry| (entry.kind, entry.did),
            Entry::join,
        )?;
        Ok((by_placement, coalesced))
    }

    /// Apply one local CRDT join planned by [`reconcile_model::plan_affine_republish`].
    async fn apply_local_republish_join(
        &self,
        placement_key: Did,
        entry: Entry,
        now_ms: u128,
    ) -> Result<()> {
        match self
            .join_admitted_storage_entry(
                now_ms,
                placement_key,
                AdmittedEntry::stored(entry),
                Principal::Local,
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(err) if is_skippable_local_republish_error(&err) => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// The offers of one relay chain repair pass (`Law (Chain repair)`).
    pub(crate) async fn relay_repair_offers(
        &self,
        now_ms: u128,
    ) -> Result<BTreeMap<Did, Vec<ReconcileItem>>> {
        let now_ms = self.read_epoch_ms_for(now_ms);
        let mut offers: BTreeMap<Did, Vec<ReconcileItem>> = BTreeMap::new();
        for (key, carrier) in self.live_relay_carriers(now_ms).await? {
            let Some(position) = self.relay_chain_position(key)? else {
                continue;
            };
            let item = ReconcileItem::of_entry(key, &carrier)?;
            let next = self.relay_chain_next(key, position)?;
            for neighbour in position.previous.into_iter().chain(next) {
                offers.entry(neighbour).or_default().push(item);
            }
        }
        Ok(offers)
    }

    /// Read snapshot, run pure [`reconcile_model::plan_affine_republish`], and commit local joins.
    pub(crate) async fn plan_storage_republish(
        &self,
        redundancy: u16,
        connected_peers: &BTreeSet<Did>,
        now_ms: u128,
    ) -> Result<(PeerRingAction, BTreeMap<Did, Vec<ReconcileItem>>)> {
        if redundancy <= 1 {
            return Ok((PeerRingAction::None, BTreeMap::new()));
        }
        let now_ms = self.read_epoch_ms_for(now_ms);
        // 1. Read immutable topology + storage snapshots.
        let snapshot = self.storage_target_snapshot()?;
        let (by_placement, coalesced) = self.live_data_by_placement_and_coalesced(now_ms).await?;

        // 2. Pure Compute: partition into local joins, direct Push actions, and RIBLT sketches.
        let plan = reconcile_model::plan_affine_republish(
            &snapshot,
            &by_placement,
            &coalesced,
            connected_peers,
            redundancy,
        )?;

        // 3. Effect: apply planned local CRDT slot joins.
        for (placement_key, entry) in plan.local_joins {
            self.apply_local_republish_join(placement_key, entry, now_ms)
                .await?;
        }
        Ok((plan.remote_actions, plan.sketches))
    }

    /// Read the local `(key, digest)` set shared with `peer` in `scope`.
    async fn read_local_reconcile_items(
        &self,
        ctx: InboundReconcileContext<'_>,
        scope: ReconcileScope,
    ) -> Result<Vec<ReconcileItem>> {
        match scope {
            ReconcileScope::RelayChain => Ok(reconcile_model::unique_items_by_key(
                self.relay_repair_offers(ctx.now_ms)
                    .await?
                    .remove(&ctx.sender)
                    .unwrap_or_default(),
            )),
            ReconcileScope::AffineStorage => {
                let Some(snapshot) = ctx.snapshot.filter(|_| ctx.redundancy > 1) else {
                    return Ok(Vec::new());
                };
                let augmented;
                let effective = if ctx.peer_connected && !snapshot.knows_vnode_owner(ctx.sender) {
                    augmented = snapshot.with_vnode_peer(ctx.sender);
                    &augmented
                } else {
                    snapshot
                };
                let (by_placement, coalesced) = self
                    .live_data_by_placement_and_coalesced(ctx.now_ms)
                    .await?;
                reconcile_model::compute_local_affine_items(
                    effective,
                    &by_placement,
                    &coalesced,
                    ctx.sender,
                    ctx.redundancy,
                )
            }
        }
    }

    /// Return the local [`EntryKind`] if `candidate_key` is locally owned/admitted from `sender`.
    fn admitted_reconcile_kind(
        &self,
        ctx: InboundReconcileContext<'_>,
        scope: ReconcileScope,
        candidate_key: Did,
    ) -> Result<Option<EntryKind>> {
        match scope {
            ReconcileScope::RelayChain => Ok(self
                .admits_relay_copy(candidate_key, ctx.sender)?
                .then_some(EntryKind::RelayMessage)),
            ReconcileScope::AffineStorage => {
                let owns_key = ctx.redundancy > 1
                    && ctx
                        .snapshot
                        .is_some_and(|s| s.target_for(candidate_key) == StorageSyncTarget::Local);
                Ok(owns_key.then_some(EntryKind::Data))
            }
        }
    }

    /// Filter pure candidate items against live storage slots to find keys missing or divergent,
    /// returning both the wanted keys and the subset that were already-held divergent
    /// `AffineStorage` keys (whose cooldowns are armed only after request admission).
    async fn filter_wanted_remote_items(
        &self,
        ctx: InboundReconcileContext<'_>,
        scope: ReconcileScope,
        candidates: &[ReconcileItem],
    ) -> Result<(WantedKeys, Vec<Did>)> {
        let mut wanted = BTreeSet::new();
        let mut divergent_affine_keys = Vec::new();
        for candidate in candidates {
            if wanted.len() >= MAX_RECONCILE_WANTED_KEYS {
                break;
            }
            let Some(kind) = self.admitted_reconcile_kind(ctx, scope, candidate.key)? else {
                continue;
            };
            let held = self
                .live_storage_entry(StorageKey::new(kind, candidate.key), ctx.now_ms)
                .await?;
            let (should_pull, is_divergent_affine) = match held {
                None => (true, false),
                Some(entry) => {
                    // Skip slots occupied by a distinct coset-colliding `Entry::did`, slots gated
                    // by unmigrated pre-cutover removals, or stale remote digests already proven
                    // dominated by the current local copy (`local_entry >= remote_entry`, R2-02).
                    if entry.did != candidate.entry_did || entry.has_unproven_data_removals() {
                        (false, false)
                    } else {
                        let local_item = ReconcileItem::of_entry(candidate.key, &entry)?;
                        let diverges = local_item != *candidate
                            && !self.is_dominated_reconcile_digest(
                                ctx.sender,
                                candidate.key,
                                candidate.digest,
                                local_item.digest,
                                ctx.now_ms,
                            )?;
                        let throttled_affine = scope == ReconcileScope::AffineStorage
                            && self.is_divergent_reconcile_pull_cooled_down(
                                ctx.sender,
                                candidate.key,
                                ctx.now_ms,
                            )?;
                        if !diverges || throttled_affine {
                            // Skip converged/dominated keys and throttle already-held divergent
                            // hot keys per `(peer, key)` while keeping missing-key pulls immediate.
                            (false, false)
                        } else {
                            (true, scope == ReconcileScope::AffineStorage)
                        }
                    }
                }
            };
            if should_pull {
                if is_divergent_affine {
                    divergent_affine_keys.push(candidate.key);
                }
                wanted.insert(candidate.key);
            }
        }
        Ok((
            WantedKeys::try_from_vec(wanted.into_iter().collect())?,
            divergent_affine_keys,
        ))
    }

    /// Commit a [`ReconcileRoundPlan`]'s session effect and materialize the outbound request.
    async fn commit_round_plan(
        &self,
        ctx: InboundReconcileContext<'_>,
        sketch: &EntryReconcileSketch,
        plan: ReconcileRoundPlan,
    ) -> Result<Option<IngestedReconcileSketch>> {
        self.commit_session_effect((ctx.sender, sketch.scope), ctx.pinned, plan.session)?;
        let (wanted_keys, divergent_affine_keys) = if plan.candidates.is_empty() {
            (WantedKeys::try_from_vec(Vec::new())?, Vec::new())
        } else {
            self.filter_wanted_remote_items(ctx, sketch.scope, &plan.candidates)
                .await?
        };
        Ok(reconcile_model::build_request_if_needed(
            sketch.scope,
            sketch.fingerprint,
            wanted_keys,
            plan.continuation,
        )
        .map(|request| IngestedReconcileSketch {
            request,
            divergent_affine_keys,
            fenced_now_ms: ctx.now_ms,
            origin_epoch: ctx.origin_epoch,
        }))
    }

    /// Process an inbound [`EntryReconcileSketch`] from `sender` (topology-only admission).
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) async fn ingest_reconcile_sketch(
        &self,
        sender: Did,
        sketch: &EntryReconcileSketch,
        redundancy: u16,
        now_ms: u128,
    ) -> Result<Option<EntryReconcileRequest>> {
        Ok(self
            .ingest_reconcile_sketch_with_connection(sender, sketch, redundancy, false, now_ms)
            .await?
            .map(|ingested| ingested.request))
    }

    /// Evaluate the pure session precheck and saved fallback cursor under the session lock.
    fn precheck_reconcile_sketch(
        &self,
        session_key: &(Did, ReconcileScope),
        sketch: &EntryReconcileSketch,
        now_ms: u128,
    ) -> Result<(SketchPrecheck, Option<Did>)> {
        let sessions = self
            .reconcile_sessions
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        Ok((
            reconcile_model::precheck_sketch(&sessions, session_key, sketch, now_ms)?,
            sessions.fallback_cursor(session_key),
        ))
    }

    /// Process an inbound [`EntryReconcileSketch`] from `sender` with explicit link-liveness witness.
    pub(crate) async fn ingest_reconcile_sketch_with_connection(
        &self,
        sender: Did,
        sketch: &EntryReconcileSketch,
        redundancy: u16,
        peer_connected: bool,
        now_ms: u128,
    ) -> Result<Option<IngestedReconcileSketch>> {
        let now_ms = self.read_epoch_ms_for(now_ms);
        let snapshot = matches!(sketch.scope, ReconcileScope::AffineStorage)
            .then(|| self.storage_target_snapshot())
            .transpose()?;
        let Some(pinned) = self.classify_sketch_peer(
            sender,
            sketch.scope,
            redundancy,
            peer_connected,
            snapshot.as_ref(),
        )?
        else {
            return Ok(None);
        };
        let session_key = (sender, sketch.scope);
        let ctx = InboundReconcileContext {
            sender,
            origin_epoch: self.peer_topology_epoch(sender)?,
            redundancy,
            peer_connected,
            pinned,
            snapshot: snapshot.as_ref(),
            now_ms,
        };

        let (precheck, resume_after) =
            self.precheck_reconcile_sketch(&session_key, sketch, now_ms)?;

        // 2. Read storage (only when `NeedsLocalItems`) and evaluate pure round transition.
        let plan = match precheck {
            SketchPrecheck::Settled { session, reply } => {
                self.commit_session_effect(session_key, pinned, session)?;
                return Ok(
                    reply.map(|r| IngestedReconcileSketch::settled(r, now_ms, ctx.origin_epoch))
                );
            }
            SketchPrecheck::ResumeCachedSymbols {
                decoder,
                start_index,
            } => match &sketch.payload {
                ReconcilePayload::Symbols { symbols, .. } => {
                    reconcile_model::evaluate_symbol_round(
                        decoder,
                        start_index,
                        symbols,
                        sketch.fingerprint,
                        resume_after,
                        now_ms,
                    )
                }
                ReconcilePayload::Fallback(_) => return Ok(None),
            },
            SketchPrecheck::NeedsLocalItems {
                fallback_pages_remaining,
            } => {
                let local_items = self.read_local_reconcile_items(ctx, sketch.scope).await?;
                match &sketch.payload {
                    ReconcilePayload::Fallback(page) => {
                        let pages_remaining = fallback_pages_remaining.unwrap_or(0);
                        match reconcile_model::evaluate_fallback_page(
                            local_items,
                            sketch.fingerprint,
                            page,
                            pages_remaining,
                            now_ms,
                        ) {
                            Some(plan) => plan,
                            None => {
                                self.commit_session_effect(
                                    session_key,
                                    pinned,
                                    SessionEffect::Remove,
                                )?;
                                return Ok(None);
                            }
                        }
                    }
                    ReconcilePayload::Symbols {
                        start_index,
                        symbols,
                    } => {
                        let decoder = Box::new(RibltDecoder::from_local_items(local_items));
                        if decoder.local_fingerprint() == sketch.fingerprint {
                            self.commit_session_effect(session_key, pinned, SessionEffect::Remove)?;
                            return Ok(None);
                        }
                        reconcile_model::evaluate_symbol_round(
                            decoder,
                            *start_index,
                            symbols,
                            sketch.fingerprint,
                            resume_after,
                            now_ms,
                        )
                    }
                }
            }
        };

        // 3. Commit session effect and materialize wanted keys.
        self.commit_round_plan(ctx, sketch, plan).await
    }

    /// Answer an inbound [`EntryReconcileRequest`] from `requester` (topology-only admission).
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) async fn answer_reconcile_request(
        &self,
        requester: Did,
        request: &EntryReconcileRequest,
        redundancy: u16,
        now_ms: u128,
    ) -> Result<(Vec<PlacedEntry>, Option<EntryReconcileSketch>)> {
        self.answer_reconcile_request_with_connection(requester, request, redundancy, false, now_ms)
            .await
    }

    /// Answer an inbound [`EntryReconcileRequest`] from `requester` without mutating local storage.
    pub(crate) async fn answer_reconcile_request_with_connection(
        &self,
        requester: Did,
        request: &EntryReconcileRequest,
        redundancy: u16,
        peer_connected: bool,
        now_ms: u128,
    ) -> Result<(Vec<PlacedEntry>, Option<EntryReconcileSketch>)> {
        let now_ms = self.read_epoch_ms_for(now_ms);
        let snapshot = matches!(request.scope, ReconcileScope::AffineStorage)
            .then(|| self.storage_target_snapshot())
            .transpose()?;
        if !self.permits_reconcile_request_peer(
            requester,
            request.scope,
            redundancy,
            peer_connected,
            snapshot.as_ref(),
        )? {
            return Ok((Vec::new(), None));
        }
        let need_items = !matches!(
            request.continuation,
            crate::dht::reconcile::ReconcileContinuation::Complete
        );
        let (copies, items) = match request.scope {
            ReconcileScope::RelayChain => {
                let mut copies = Vec::new();
                for &key in &request.wanted_keys {
                    if !self.admits_relay_copy(key, requester)? {
                        continue;
                    }
                    if let Some(carrier) = self
                        .live_storage_entry(StorageKey::new(EntryKind::RelayMessage, key), now_ms)
                        .await?
                    {
                        copies.push(PlacedEntry::new(key, carrier));
                    }
                }
                let items = if need_items {
                    reconcile_model::unique_items_by_key(
                        self.relay_repair_offers(now_ms)
                            .await?
                            .remove(&requester)
                            .unwrap_or_default(),
                    )
                } else {
                    Vec::new()
                };
                (copies, items)
            }
            ReconcileScope::AffineStorage => match snapshot.as_ref() {
                Some(snap) if !request.wanted_keys.is_empty() || need_items => {
                    let (_, coalesced) = self.live_data_by_placement_and_coalesced(now_ms).await?;
                    reconcile_model::compute_affine_answer(
                        snap,
                        &coalesced,
                        requester,
                        redundancy,
                        &request.wanted_keys,
                        need_items,
                    )?
                }
                _ => (Vec::new(), Vec::new()),
            },
        };
        let next_sketch = reconcile_model::build_continuation_sketch(
            request.scope,
            request.target_fingerprint,
            request.continuation,
            items,
        );
        Ok((copies, next_sketch))
    }
}
