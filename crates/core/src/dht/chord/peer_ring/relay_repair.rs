#![deny(missing_docs)]

//! Thin effect shell for Rateless IBLT (`RIBLT`) anti-entropy on [`PeerRing`] (#777, #1381).
//!
//! All pure protocol transitions, set canonicalization, cursor paging, and republication planning
//! live in [`super::reconcile_model`]. Every method here follows strict `Read Snapshot -> Pure
//! Compute -> Commit Storage / Session Effects` discipline.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use super::reconcile_cooldowns::effect_supersedes_fallback_cursor;
use super::reconcile_cooldowns::PeerTransitionGuard;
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

/// Deferred `ReconcileSessions` update produced by [`PeerRing::ingest_reconcile_sketch_with_connection`]
/// and committed only after the outbound `ReconcileRequest` is successfully dispatched, so a
/// cancelled or unreachable report send never advances fallback pagination cursors.
pub(crate) struct DeferredReconcileSession {
    /// Session key `(origin, scope)`.
    session_key: (Did, ReconcileScope),
    /// Priority tier in `ReconcileSessions`.
    pinned: bool,
    /// Committed origin peer topology epoch.
    origin_epoch: u64,
    /// Committed forwarding hop `(hop_did, hop_epoch)` when relayed.
    report_hop_epoch: Option<(Did, u64)>,
    /// Pure session transition to apply once dispatch succeeds.
    effect: SessionEffect,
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
    /// Distinct forwarding hop `(hop_did, hop_epoch)` committed after admission (`None` if direct).
    pub(crate) report_hop_epoch: Option<(Did, u64)>,
    /// Deferred session/cursor transition committed after outbound request dispatch succeeds.
    pub(crate) deferred_session: Option<DeferredReconcileSession>,
}

impl IngestedReconcileSketch {
    /// Wrap a continuation-only request that carries no newly requested divergent `AffineStorage` keys.
    const fn settled(
        request: EntryReconcileRequest,
        fenced_now_ms: u128,
        origin_epoch: u64,
        report_hop_epoch: Option<(Did, u64)>,
        deferred_session: Option<DeferredReconcileSession>,
    ) -> Self {
        Self {
            request,
            divergent_affine_keys: Vec::new(),
            fenced_now_ms,
            origin_epoch,
            report_hop_epoch,
            deferred_session,
        }
    }
}

/// Admitted sketch metadata committed synchronously after `classify_sketch_peer` succeeds.
struct AdmittedSketch {
    /// Captured topology snapshot when `scope == ReconcileScope::AffineStorage`.
    snapshot: Option<StorageTargetSnapshot>,
    /// Whether `(sender, scope)` occupies the pinned topology tier in `ReconcileSessions`.
    pinned: bool,
    /// Committed origin peer topology epoch.
    origin_epoch: u64,
    /// Committed distinct forwarding hop `(hop_did, hop_epoch)` when relayed.
    report_hop_epoch: Option<(Did, u64)>,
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
    /// Distinct forwarding hop `(hop_did, hop_epoch)` committed after admission (`None` if direct).
    report_hop_epoch: Option<(Did, u64)>,
    /// Whether `(sender, scope)` occupies the pinned topology tier in `ReconcileSessions`.
    pinned: bool,
    /// Captured topology snapshot when `scope == ReconcileScope::AffineStorage`.
    snapshot: Option<&'a StorageTargetSnapshot>,
    /// Current logical epoch timestamp (ms).
    now_ms: u128,
}

impl PeerRing {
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

    /// Apply a pure [`SessionEffect`] to [`Self::reconcile_sessions`] atomically iff `key.0`'s
    /// peer topology epoch is still `expected_epoch`, returning `Ok(false)` if the peer
    /// transitioned in flight (strict lock order: `reconcile_cooldowns -> reconcile_sessions`).
    fn commit_session_effect(
        &self,
        key: (Did, ReconcileScope),
        pinned: bool,
        expected_epoch: u64,
        effect: SessionEffect,
    ) -> Result<bool> {
        let mut cooldowns = self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        if cooldowns.active_peer_epoch(key.0) != Some(expected_epoch) {
            return Ok(false);
        }
        if !matches!(effect, SessionEffect::Unchanged) {
            if effect_supersedes_fallback_cursor(&effect) {
                cooldowns.invalidate_pending_cursor_rollbacks(key);
            }
            self.reconcile_sessions
                .lock()
                .map_err(|_| Error::LockPoisoned)?
                .apply(key, pinned, effect);
        }
        Ok(true)
    }

    /// Atomically capture `(snapshot, pinned, origin_epoch)` for an inbound sketch.
    ///
    /// Uses `pre_connection_guard` (registered before `get_connection` when supplied by the
    /// handler) without allocating before `classify_sketch_peer`, so rejected sketches from unseen
    /// peers never evict another peer's epoch/cooldowns, unrelated peer churn never discards a
    /// first sketch, and a disconnect of `sender` itself is rejected cleanly.
    /// Classify an inbound sketch peer and commit `sender`'s (and any distinct forwarding hop's)
    /// topology epoch after admission so rejected sketches never allocate or evict peer epochs.
    fn admit_sketch_with_epoch(
        &self,
        sender: Did,
        scope: ReconcileScope,
        redundancy: u16,
        peer_connected: bool,
        guards: (
            Option<&PeerTransitionGuard>,
            Option<(Did, &PeerTransitionGuard)>,
        ),
    ) -> Result<Option<AdmittedSketch>> {
        let (pre_connection_guard, report_hop_guard) = guards;
        let snapshot = matches!(scope, ReconcileScope::AffineStorage)
            .then(|| self.storage_target_snapshot())
            .transpose()?;
        let Some(pinned) = self.classify_sketch_peer(
            sender,
            scope,
            redundancy,
            peer_connected,
            snapshot.as_ref(),
        )?
        else {
            return Ok(None);
        };
        let origin_epoch = match pre_connection_guard {
            Some(guard) => {
                let Some(epoch) = self.commit_watched_peer_epoch(sender, guard)? else {
                    return Ok(None);
                };
                epoch
            }
            None => self.peer_topology_epoch(sender)?,
        };
        let report_hop_epoch = match report_hop_guard {
            Some((hop, guard)) => {
                let Some(epoch) = self.commit_watched_peer_epoch(hop, guard)? else {
                    return Ok(None);
                };
                Some((hop, epoch))
            }
            None => None,
        };
        Ok(Some(AdmittedSketch {
            snapshot,
            pinned,
            origin_epoch,
            report_hop_epoch,
        }))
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
        // Resolve the current forwarding hop once per filtering pass (borrowed under `topology`,
        // zero `TopologyState` clone) rather than per divergent key.
        let expected_hop = self.current_forwarding_hop_for_owner(ctx.sender)?;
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
                                expected_hop,
                                ctx.now_ms,
                            )?;
                        let throttled_affine = scope == ReconcileScope::AffineStorage
                            && self.is_divergent_reconcile_pull_cooled_down(
                                ctx.sender,
                                candidate.key,
                                ctx.report_hop_epoch.map(|(hop, _)| hop),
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

    /// Return whether both `origin_epoch` and any committed `report_hop_epoch` are still active.
    fn sketch_epochs_still_active(&self, ctx: InboundReconcileContext<'_>) -> Result<bool> {
        if self.active_peer_topology_epoch(ctx.sender)? != Some(ctx.origin_epoch) {
            return Ok(false);
        }
        if let Some((hop, hop_epoch)) = ctx.report_hop_epoch {
            if self.active_peer_topology_epoch(hop)? != Some(hop_epoch) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Commit a deferred [`DeferredReconcileSession`] after the outbound `ReconcileRequest` has
    /// been dispatched, validating `origin_epoch`, `report_hop_epoch`, and `token` atomically
    /// under `reconcile_cooldowns -> reconcile_sessions`. If `token` is still pending, records a
    /// fallback-cursor rollback entry so cancellation before frame admission restores the prior
    /// cursor without overwriting newer session progress.
    pub(crate) fn commit_ingested_reconcile_session(
        &self,
        deferred: Option<DeferredReconcileSession>,
        token: Option<&super::cooldown_table::SendAdmissionToken>,
    ) -> Result<bool> {
        let Some(deferred) = deferred else {
            return Ok(true);
        };
        let mut cooldowns = self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        // Check `token.is_cancelled()` AFTER acquiring `reconcile_cooldowns` so cancellation
        // (`mark_cancelled` -> lock `reconcile_cooldowns`) and session commit + rollback
        // registration are totally ordered under the same mutex.
        if token.is_some_and(super::cooldown_table::SendAdmissionToken::is_cancelled)
            || cooldowns.active_peer_epoch(deferred.session_key.0) != Some(deferred.origin_epoch)
            || deferred
                .report_hop_epoch
                .is_some_and(|(hop, epoch)| cooldowns.active_peer_epoch(hop) != Some(epoch))
        {
            return Ok(false);
        }
        let mut sessions = self
            .reconcile_sessions
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        let prev_cursor = sessions.fallback_cursor(&deferred.session_key);
        // Only invalidate prior fallback-cursor rollbacks when this effect actually supersedes
        // fallback pagination state; a fresh peeling restart leaves `fallback_cursors` untouched
        // so a cancelling fallback request can still restore its undelivered page's cursor.
        if effect_supersedes_fallback_cursor(&deferred.effect) {
            cooldowns.invalidate_pending_cursor_rollbacks(deferred.session_key);
        }
        sessions.apply(deferred.session_key, deferred.pinned, deferred.effect);
        // Do NOT re-filter `!t.is_cancelled()` here: if `on_detached_send_cancelled` set
        // `CANCELLED` after our locked check above, it is currently waiting on `reconcile_cooldowns`
        // and MUST find this rollback record as soon as we drop the lock.
        if let Some(tok) = token.filter(|t| !t.is_admitted()) {
            let new_cursor = sessions.fallback_cursor(&deferred.session_key);
            if new_cursor != prev_cursor {
                cooldowns.record_pending_cursor_rollback(
                    tok.id(),
                    super::reconcile_cooldowns::PendingCursorRollback {
                        key: deferred.session_key,
                        pinned: deferred.pinned,
                        previous_cursor: prev_cursor,
                        applied_cursor: new_cursor,
                    },
                );
            }
        }
        Ok(true)
    }

    /// Commit a [`ReconcileRoundPlan`]'s session effect and materialize the outbound request.
    ///
    /// When an outbound request is produced, defers applying `plan.session` into
    /// [`IngestedReconcileSketch::deferred_session`] so failed or cancelled dispatches never
    /// advance fallback pagination cursors.
    async fn commit_round_plan(
        &self,
        ctx: InboundReconcileContext<'_>,
        sketch: &EntryReconcileSketch,
        plan: ReconcileRoundPlan,
    ) -> Result<Option<IngestedReconcileSketch>> {
        let (wanted_keys, divergent_affine_keys) = if plan.candidates.is_empty() {
            (WantedKeys::try_from_vec(Vec::new())?, Vec::new())
        } else {
            self.filter_wanted_remote_items(ctx, sketch.scope, &plan.candidates)
                .await?
        };
        // Revalidate both origin and forwarding-hop epochs after async storage reads BEFORE
        // committing session/cursor progress so an invalidated route never skips fallback pages.
        if !self.sketch_epochs_still_active(ctx)? {
            return Ok(None);
        }
        let Some(request) = reconcile_model::build_request_if_needed(
            sketch.scope,
            sketch.fingerprint,
            wanted_keys,
            plan.continuation,
        ) else {
            // No outbound request needed (converged); commit session state synchronously now.
            let _ = self.commit_session_effect(
                (ctx.sender, sketch.scope),
                ctx.pinned,
                ctx.origin_epoch,
                plan.session,
            )?;
            return Ok(None);
        };
        Ok(Some(IngestedReconcileSketch {
            request,
            divergent_affine_keys,
            fenced_now_ms: ctx.now_ms,
            origin_epoch: ctx.origin_epoch,
            report_hop_epoch: ctx.report_hop_epoch,
            deferred_session: Some(DeferredReconcileSession {
                session_key: (ctx.sender, sketch.scope),
                pinned: ctx.pinned,
                origin_epoch: ctx.origin_epoch,
                report_hop_epoch: ctx.report_hop_epoch,
                effect: plan.session,
            }),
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
        let Some(ingested) = self
            .ingest_reconcile_sketch_with_connection(
                sender,
                sketch,
                redundancy,
                false,
                (None, None),
                now_ms,
            )
            .await?
        else {
            return Ok(None);
        };
        let _ = self.commit_ingested_reconcile_session(ingested.deferred_session, None)?;
        Ok(Some(ingested.request))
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

    /// Process an inbound [`EntryReconcileSketch`] from `sender` with explicit link-liveness
    /// witness and optional `(origin_guard, report_hop_guard)` transition guards.
    pub(crate) async fn ingest_reconcile_sketch_with_connection(
        &self,
        sender: Did,
        sketch: &EntryReconcileSketch,
        redundancy: u16,
        peer_connected: bool,
        guards: (
            Option<&PeerTransitionGuard>,
            Option<(Did, &PeerTransitionGuard)>,
        ),
        now_ms: u128,
    ) -> Result<Option<IngestedReconcileSketch>> {
        let now_ms = self.read_epoch_ms_for(now_ms);
        let Some(admitted) =
            self.admit_sketch_with_epoch(sender, sketch.scope, redundancy, peer_connected, guards)?
        else {
            return Ok(None);
        };
        let session_key = (sender, sketch.scope);
        let ctx = InboundReconcileContext {
            sender,
            origin_epoch: admitted.origin_epoch,
            redundancy,
            peer_connected,
            report_hop_epoch: admitted.report_hop_epoch,
            pinned: admitted.pinned,
            snapshot: admitted.snapshot.as_ref(),
            now_ms,
        };

        let (precheck, resume_after) =
            self.precheck_reconcile_sketch(&session_key, sketch, now_ms)?;

        // 2. Read storage (only when `NeedsLocalItems`) and evaluate pure round transition.
        let plan = match precheck {
            SketchPrecheck::Settled { session, reply } => {
                if !self.sketch_epochs_still_active(ctx)? {
                    return Ok(None);
                }
                let Some(reply) = reply else {
                    let _ = self.commit_session_effect(
                        session_key,
                        admitted.pinned,
                        admitted.origin_epoch,
                        session,
                    )?;
                    return Ok(None);
                };
                return Ok(Some(IngestedReconcileSketch::settled(
                    reply,
                    now_ms,
                    ctx.origin_epoch,
                    ctx.report_hop_epoch,
                    Some(DeferredReconcileSession {
                        session_key,
                        pinned: admitted.pinned,
                        origin_epoch: admitted.origin_epoch,
                        report_hop_epoch: admitted.report_hop_epoch,
                        effect: session,
                    }),
                )));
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
                let Some(plan) = self
                    .evaluate_local_items_round(ctx, sketch, fallback_pages_remaining, resume_after)
                    .await?
                else {
                    return Ok(None);
                };
                plan
            }
        };

        // 3. Commit session effect and materialize wanted keys.
        self.commit_round_plan(ctx, sketch, plan).await
    }

    /// Read live local storage items and evaluate one symbol or fallback reconciliation round.
    async fn evaluate_local_items_round(
        &self,
        ctx: InboundReconcileContext<'_>,
        sketch: &EntryReconcileSketch,
        fallback_pages_remaining: Option<u16>,
        resume_after: Option<Did>,
    ) -> Result<Option<ReconcileRoundPlan>> {
        let session_key = (ctx.sender, sketch.scope);
        let local_items = self.read_local_reconcile_items(ctx, sketch.scope).await?;
        match &sketch.payload {
            ReconcilePayload::Fallback(page) => {
                let pages_remaining = fallback_pages_remaining.unwrap_or(0);
                match reconcile_model::evaluate_fallback_page(
                    local_items,
                    sketch.fingerprint,
                    page,
                    pages_remaining,
                    ctx.now_ms,
                ) {
                    Some(plan) => Ok(Some(plan)),
                    None => {
                        let _ = self.commit_session_effect(
                            session_key,
                            ctx.pinned,
                            ctx.origin_epoch,
                            SessionEffect::Remove,
                        )?;
                        Ok(None)
                    }
                }
            }
            ReconcilePayload::Symbols {
                start_index,
                symbols,
            } => {
                let decoder = Box::new(RibltDecoder::from_local_items(local_items));
                if decoder.local_fingerprint() == sketch.fingerprint {
                    let _ = self.commit_session_effect(
                        session_key,
                        ctx.pinned,
                        ctx.origin_epoch,
                        SessionEffect::Remove,
                    )?;
                    return Ok(None);
                }
                Ok(Some(reconcile_model::evaluate_symbol_round(
                    decoder,
                    *start_index,
                    symbols,
                    sketch.fingerprint,
                    resume_after,
                    ctx.now_ms,
                )))
            }
        }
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
        let (copies, next_sketch, _) = self
            .answer_reconcile_request_with_connection(
                requester, request, redundancy, false, None, now_ms,
            )
            .await?;
        Ok((copies, next_sketch))
    }

    /// Answer an inbound [`EntryReconcileRequest`] from `requester` without mutating local storage,
    /// returning `(copies, next_sketch, admitted_owner_epoch)` where `admitted_owner_epoch` is
    /// established synchronously after admission (before async storage reads) so unrelated peer
    /// churn during the storage scan cannot invalidate or discard the answer.
    pub(crate) async fn answer_reconcile_request_with_connection(
        &self,
        requester: Did,
        request: &EntryReconcileRequest,
        redundancy: u16,
        peer_connected: bool,
        pre_connection_guard: Option<&PeerTransitionGuard>,
        now_ms: u128,
    ) -> Result<(Vec<PlacedEntry>, Option<EntryReconcileSketch>, Option<u64>)> {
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
        )? || pre_connection_guard.is_some_and(PeerTransitionGuard::is_invalidated)
        {
            return Ok((Vec::new(), None, None));
        }
        let need_items = !matches!(
            request.continuation,
            crate::dht::reconcile::ReconcileContinuation::Complete
        );
        // Commit `requester`'s epoch whenever we will either emit answer batches (any scope) or
        // dispatch a continuation sketch, so every outbound reply stays fenced through async
        // sequence reservation, queue preparation, and frame admission.
        let need_owner_epoch = !request.wanted_keys.is_empty() || need_items;
        let owner_epoch = if need_owner_epoch {
            match pre_connection_guard {
                Some(guard) => {
                    let Some(epoch) = self.commit_watched_peer_epoch(requester, guard)? else {
                        return Ok((Vec::new(), None, None));
                    };
                    Some(epoch)
                }
                None => Some(self.peer_topology_epoch(requester)?),
            }
        } else {
            None
        };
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
        // Discard invalidated answers if `requester` transitioned during the async storage scan.
        if pre_connection_guard.is_some_and(PeerTransitionGuard::is_invalidated) {
            return Ok((Vec::new(), None, None));
        }
        let next_sketch = reconcile_model::build_continuation_sketch(
            request.scope,
            request.target_fingerprint,
            request.continuation,
            items,
        );
        Ok((copies, next_sketch, owner_epoch))
    }
}
