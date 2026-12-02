//! Thin effect shell for Rateless IBLT (`RIBLT`) anti-entropy on [`PeerRing`] (#777, #1381).
//!
//! All pure protocol transitions, set canonicalization, cursor paging, and republication planning
//! live in [`super::reconcile_model`]. Every method here follows strict `Read Snapshot -> Pure
//! Compute -> Commit Storage / Session Effects` discipline.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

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
use crate::dht::storage::coalesce_by_key;
use crate::dht::storage::StorageSyncTarget;
use crate::dht::storage::StorageTargetSnapshot;
use crate::dht::Did;
use crate::dht::PeerRingAction;
use crate::dht::StorageKey;
use crate::error::Error;
use crate::error::Result;
use crate::fair_admission::Principal;
use crate::message::EntryReconcileRequest;
use crate::message::EntryReconcileSketch;
use crate::message::ReconcilePayload;
use crate::message::ReconcileScope;
use crate::message::WantedKeys;
use crate::message::MAX_RECONCILE_WANTED_KEYS;

/// Return whether `err` from a local self-placement join should skip only that slot rather than
/// aborting the entire storage republication pass.
const fn is_skippable_local_republish_error(err: &Error) -> bool {
    matches!(
        err,
        Error::InvalidMessage(_)
            | Error::EntryDidNotEqual
            | Error::EntryTombstonesExceedMax { .. }
            | Error::RemovalCapacityExhausted { .. }
            | Error::DataEntryWriteUnauthorized
    )
}

/// Per-frame topology and clock context shared across inbound sketch shell steps.
#[derive(Clone, Copy)]
struct InboundReconcileContext<'a> {
    /// Authenticated message origin.
    sender: Did,
    /// Protocol mode `storage_redundancy`.
    redundancy: u16,
    /// Whether `sender` currently holds a live direct transport connection with this node.
    peer_connected: bool,
    /// Captured topology snapshot when `scope == ReconcileScope::AffineStorage`.
    snapshot: Option<&'a StorageTargetSnapshot>,
    /// Current logical epoch timestamp (ms).
    now_ms: u128,
}

impl PeerRing {
    /// Drop all active RIBLT reconciliation sessions for `peer`.
    pub(super) fn clear_reconcile_sessions_for_peer(&self, peer: Did) -> Result<()> {
        self.reconcile_sessions
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .remove_peer(peer);
        Ok(())
    }

    /// Apply a pure [`SessionEffect`] to [`Self::reconcile_sessions`].
    fn commit_session_effect(
        &self,
        key: (Did, ReconcileScope),
        effect: SessionEffect,
    ) -> Result<()> {
        if matches!(effect, SessionEffect::Unchanged) {
            return Ok(());
        }
        self.reconcile_sessions
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .apply(key, effect);
        Ok(())
    }

    /// Return whether `peer` is an authorized partner for `scope`.
    ///
    /// For `AffineStorage`, Chord topology references are directed: `A` may reference connected
    /// peer `B` (suppressing `EntrySync::Push` in favor of a sketch) before `B`'s routing table
    /// includes `A`. Admitting `peer_connected || knows_vnode_owner(peer)` preserves asymmetric
    /// push-parity while still rejecting unreferenced non-neighbor Sybils in `O(1)`.
    fn permits_reconcile_peer(
        &self,
        peer: Did,
        scope: ReconcileScope,
        redundancy: u16,
        peer_connected: bool,
        snapshot: Option<&StorageTargetSnapshot>,
    ) -> Result<bool> {
        if peer == self.did {
            return Ok(false);
        }
        match scope {
            ReconcileScope::RelayChain => {
                let (prev, next) = self.relay_chain_neighbours()?;
                Ok(prev == Some(peer) || next == Some(peer))
            }
            ReconcileScope::AffineStorage => Ok(redundancy > 1
                && (peer_connected || snapshot.is_some_and(|s| s.knows_vnode_owner(peer)))),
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

    /// Read all live `Data` entries both by placement key and coalesced by `(kind, did)`.
    async fn live_data_by_placement_and_coalesced(
        &self,
        now_ms: u128,
    ) -> Result<(BTreeMap<Did, Entry>, Vec<Entry>)> {
        let mut by_placement = BTreeMap::new();
        for (key, entry) in self
            .live_storage_entries_of_kind(EntryKind::Data, now_ms)
            .await?
        {
            by_placement.insert(key.placement(), entry);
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

    /// Filter pure candidate items against live storage slots to find keys missing or divergent.
    async fn filter_wanted_remote_items(
        &self,
        ctx: InboundReconcileContext<'_>,
        scope: ReconcileScope,
        candidates: &[ReconcileItem],
    ) -> Result<WantedKeys> {
        let mut wanted = BTreeSet::new();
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
            let should_pull = match held {
                None => true,
                Some(entry) => {
                    // Only pull when `candidate` updates the same carrier `entry.did`. If the
                    // local slot is already occupied by a distinct coset-colliding `Entry::did`,
                    // `Entry::join` would refuse it with `EntryDidNotEqual`, so skipping here
                    // prevents doomed pull loops while keeping same-carrier CRDT updates intact.
                    entry.did == candidate.entry_did
                        && ReconcileItem::of_entry(candidate.key, &entry)? != *candidate
                }
            };
            if should_pull {
                wanted.insert(candidate.key);
            }
        }
        WantedKeys::try_from_vec(wanted.into_iter().collect())
    }

    /// Commit a [`ReconcileRoundPlan`]'s session effect and materialize the outbound request.
    async fn commit_round_plan(
        &self,
        ctx: InboundReconcileContext<'_>,
        sketch: &EntryReconcileSketch,
        plan: ReconcileRoundPlan,
    ) -> Result<Option<EntryReconcileRequest>> {
        self.commit_session_effect((ctx.sender, sketch.scope), plan.session)?;
        let wanted_keys = if plan.candidates.is_empty() {
            WantedKeys::try_from_vec(Vec::new())?
        } else {
            self.filter_wanted_remote_items(ctx, sketch.scope, &plan.candidates)
                .await?
        };
        Ok(reconcile_model::build_request_if_needed(
            sketch.scope,
            sketch.fingerprint,
            wanted_keys,
            plan.continuation,
        ))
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
        self.ingest_reconcile_sketch_with_connection(sender, sketch, redundancy, false, now_ms)
            .await
    }

    /// Process an inbound [`EntryReconcileSketch`] from `sender` with explicit link-liveness witness.
    pub(crate) async fn ingest_reconcile_sketch_with_connection(
        &self,
        sender: Did,
        sketch: &EntryReconcileSketch,
        redundancy: u16,
        peer_connected: bool,
        now_ms: u128,
    ) -> Result<Option<EntryReconcileRequest>> {
        let now_ms = self.read_epoch_ms_for(now_ms);
        let snapshot = matches!(sketch.scope, ReconcileScope::AffineStorage)
            .then(|| self.storage_target_snapshot())
            .transpose()?;
        if !self.permits_reconcile_peer(
            sender,
            sketch.scope,
            redundancy,
            peer_connected,
            snapshot.as_ref(),
        )? {
            return Ok(None);
        }
        let session_key = (sender, sketch.scope);
        let ctx = InboundReconcileContext {
            sender,
            redundancy,
            peer_connected,
            snapshot: snapshot.as_ref(),
            now_ms,
        };

        // 1. Pure precheck against session state before performing any storage reads.
        let precheck = {
            let sessions = self
                .reconcile_sessions
                .lock()
                .map_err(|_| Error::LockPoisoned)?;
            reconcile_model::precheck_sketch(&sessions, &session_key, sketch, now_ms)?
        };

        // 2. Read storage (only when `NeedsLocalItems`) and evaluate pure round transition.
        let plan = match precheck {
            SketchPrecheck::Settled { session, reply } => {
                self.commit_session_effect(session_key, session)?;
                return Ok(reply);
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
                        now_ms,
                    )
                }
                ReconcilePayload::Fallback(_) => return Ok(None),
            },
            SketchPrecheck::NeedsLocalItems => {
                let local_items = self.read_local_reconcile_items(ctx, sketch.scope).await?;
                match &sketch.payload {
                    ReconcilePayload::Fallback(page) => {
                        match reconcile_model::evaluate_fallback_page(
                            local_items,
                            sketch.fingerprint,
                            page,
                        ) {
                            Some(plan) => plan,
                            None => {
                                self.commit_session_effect(session_key, SessionEffect::Remove)?;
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
                            self.commit_session_effect(session_key, SessionEffect::Remove)?;
                            return Ok(None);
                        }
                        reconcile_model::evaluate_symbol_round(
                            decoder,
                            *start_index,
                            symbols,
                            sketch.fingerprint,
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
        if !self.permits_reconcile_peer(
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
            crate::message::ReconcileContinuation::Complete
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
                    let augmented;
                    let effective = if peer_connected && !snap.knows_vnode_owner(requester) {
                        augmented = snap.with_vnode_peer(requester);
                        &augmented
                    } else {
                        snap
                    };
                    let (_, coalesced) = self.live_data_by_placement_and_coalesced(now_ms).await?;
                    reconcile_model::compute_affine_answer(
                        effective,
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
