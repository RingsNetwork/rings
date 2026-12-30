//! Unified Rateless IBLT (`RIBLT`) anti-entropy message handlers (#777, #1381).
//!
//! Dispatches round-0 [`EntryReconcileSketch`] offers, ingests multi-round symbol windows or
//! cursor-paged fallback slices, and answers [`EntryReconcileRequest`]s with additive entry
//! copies plus optional continuation sketches across [`ReconcileScope::RelayChain`] and
//! [`ReconcileScope::AffineStorage`].

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::algebra::ReconcileItem;
use crate::dht::build_initial_reconcile_sketch;
use crate::dht::entry::DeltaComparison;
use crate::dht::entry::EntryDeltaSummary;
use crate::dht::entry::EntryKind;
use crate::dht::entry::PlacedEntry;
use crate::dht::Did;
use crate::dht::PeerRingAction;
use crate::dht::StorageSyncDestination;
use crate::error::Result;
use crate::message::effects::core_actor_steps;
use crate::message::effects::yield_core_actor_step;
use crate::message::handlers::HandlerContext;
use crate::message::types::DeltaSummaries;
use crate::message::types::EntryReconcileDeltaRequest;
use crate::message::types::EntryReconcileRequest;
use crate::message::types::EntryReconcileSketch;
use crate::message::types::EntrySync;
use crate::message::types::EntrySyncPush;
use crate::message::types::EntrySyncReport;
use crate::message::types::Message;
use crate::message::types::ReconcileScope;
use crate::message::MessageHandler;
use crate::message::PayloadSender;
use crate::swarm::stabilization::StorageRepairOutcome;
use crate::swarm::transport::carrier_push_cooldown_key;
use crate::swarm::transport::StorageSyncOutcome;
use crate::swarm::transport::SwarmTransport;

/// Send round-0 [`EntryReconcileSketch`] offers to each target peer in `offers`, returning
/// [`StorageRepairOutcome::Deferred`] if any send could not be queued immediately.
pub(crate) async fn send_reconcile_sketches(
    transport: &Arc<SwarmTransport>,
    scope: ReconcileScope,
    offers: BTreeMap<Did, Vec<ReconcileItem>>,
) -> Result<StorageRepairOutcome> {
    let mut outcome = StorageRepairOutcome::Complete;
    for (peer, items) in offers {
        let Some(sketch) = build_initial_reconcile_sketch(scope, items) else {
            continue;
        };
        let msg = Message::EntrySync(EntrySync::ReconcileSketch(sketch));
        let send_res = if transport.get_connection(peer).is_some() {
            transport
                .protocol_egress()
                .send_direct_message(msg, peer)
                .await
        } else {
            transport.protocol_egress().send_message(msg, peer).await
        };
        if let Err(error) = send_res {
            outcome = StorageRepairOutcome::Deferred;
            tracing::debug!(
                local = %transport.dht.did,
                %peer,
                ?scope,
                ?error,
                "RIBLT reconcile sketch not queued; retried on next repair pass"
            );
        }
    }
    if scope == ReconcileScope::AffineStorage
        && matches!(
            retry_pending_reverse_delta_fallbacks(transport).await?,
            StorageRepairOutcome::Deferred
        )
    {
        outcome = StorageRepairOutcome::Deferred;
    }
    Ok(outcome)
}

/// Retry pending rejected reverse-delta fallback offers bounded by TTL and peer epoch (#1467).
async fn retry_pending_reverse_delta_fallbacks(
    transport: &Arc<SwarmTransport>,
) -> Result<StorageRepairOutcome> {
    let now_ms = transport.now_ms();
    let mut outcome = StorageRepairOutcome::Complete;
    for (peer, target) in transport.dht.pending_reverse_fallbacks_to_retry(now_ms)? {
        let Some(summaries) = (transport.get_connection(peer).is_some())
            .then(|| target.to_fallback_summaries())
            .flatten()
        else {
            continue;
        };
        let msg = Message::EntrySync(EntrySync::DeltaReverseOffer(summaries));
        let tok = Arc::new(match target.owner_epoch {
            Some(e) => crate::dht::SendAdmissionToken::for_peer_epoch(peer, e),
            None => crate::dht::SendAdmissionToken::new(),
        });
        let res = transport
            .protocol_egress()
            .with_admission_token(&tok)
            .send_direct_message(msg, peer)
            .await;
        if res.is_ok() {
            let (did, req) = (target.carrier_did, target.request_id);
            transport
                .dht
                .bind_reverse_fallback_token(peer, did, req, &tok, now_ms)?;
        } else {
            outcome = StorageRepairOutcome::Deferred;
        }
    }
    Ok(outcome)
}

/// Send this pass's relay-chain repair offers: one round-0 RIBLT sketch to each chain neighbour
/// (`Law (Chain repair)`, #777, #1381), best effort.
pub(crate) async fn offer_relay_repair(transport: &Arc<SwarmTransport>) -> Result<()> {
    let offers = transport
        .dht
        .relay_repair_offers(transport.now_ms())
        .await?;
    let _ = send_reconcile_sketches(transport, ReconcileScope::RelayChain, offers).await?;
    Ok(())
}

/// Ingest an inbound [`EntryReconcileSketch`] from the authenticated origin and emit an
/// [`EntryReconcileRequest`] when missing/divergent keys or further symbols are needed.
pub(super) async fn handle_reconcile_sketch(
    handler: &MessageHandler,
    context: &HandlerContext<'_>,
    sketch: &EntryReconcileSketch,
) -> Result<()> {
    let ctx = context.payload();
    let origin = ctx.transaction.origin();
    // Register an ephemeral per-peer transition guard BEFORE reading `get_connection` so a
    // disconnect of `origin` is caught while unrelated peer churn never discards first sketches.
    let origin_guard = handler.dht.watch_peer_transitions(origin)?;
    let peer_connected =
        ctx.forwarder.is_none() && handler.transport.get_connection(origin).is_some();
    let egress = handler.transport.protocol_egress();
    // Resolve the relayed report hop and register ONLY an ephemeral transition watcher BEFORE
    // ingestion so rejected sketches never allocate or evict retained peer epochs, while admitted
    // sketches commit and fence the exact forwarding hop before any pagination state advances.
    let watched_route = if peer_connected {
        None
    } else {
        let Some(route) = watch_report_route(&handler.dht, &egress, origin)? else {
            // No stable forwarding route for a non-direct reply: defer cleanly BEFORE ingestion
            // so we never mutate session state or cancel an in-flight relayed request without a
            // replacement route.
            return Ok(());
        };
        Some(route)
    };
    let hop_guard_arg = watched_route.as_ref().and_then(|route| {
        route
            .distinct_hop
            .as_ref()
            .map(|(hop, guard)| (*hop, guard))
    });
    let Some(ingested) = handler
        .dht
        .ingest_reconcile_sketch_with_connection(
            origin,
            sketch,
            handler.transport.storage_redundancy(),
            peer_connected,
            (Some(&origin_guard), hop_guard_arg),
            context.now_ms(),
        )
        .await?
    else {
        return Ok(());
    };
    let (token, relayed_hop) = build_reconcile_reply_token(
        origin,
        peer_connected,
        watched_route,
        ingested.origin_epoch,
        ingested.report_hop_epoch,
    )?;
    let (reply, summarized_baselines, forced_full_carriers) = build_reconcile_reply_message(
        handler,
        origin,
        ingested.request,
        &ingested.divergent_affine_keys,
        token.id(),
        context.now_ms(),
    )
    .await?;
    // Fence stale reconciliation rounds AND reserve provisional divergent-pull cooldowns
    // atomically BEFORE dispatching any network message; keep a drop-safe watch guard until
    // dispatch hands off to the outbound worker so pre-queue errors/drops roll back both.
    if !handler.dht.commit_ingested_reconcile_session(
        ingested.deferred_session,
        (&ingested.divergent_affine_keys, ingested.fenced_now_ms),
        Some(&token),
    )? {
        return Ok(());
    }
    let mut pre_queue_rollback =
        handler
            .dht
            .detached_send_watch_guard(origin, uuid::Uuid::nil(), Some(Arc::clone(&token)));
    if let Some(route) = relayed_hop {
        egress
            .with_admission_token(&token)
            .send_report_message_via(ctx, reply, route.hop)
            .await?;
    } else {
        let _ = egress
            .with_admission_token(&token)
            .send_direct_message(reply, origin)
            .await?;
    }
    pre_queue_rollback.disarm();
    record_reconcile_reply_delta_state(
        handler,
        origin,
        ingested.origin_epoch,
        &summarized_baselines,
        &forced_full_carriers,
        &token,
        context.now_ms(),
    )
}

/// Bind post-dispatch delta reverse-offer authorizations and forced full-retry tokens after a
/// reconcile reply has been queued with `token` (#1467).
fn record_reconcile_reply_delta_state(
    handler: &MessageHandler,
    origin: Did,
    origin_epoch: u64,
    summarized_baselines: &[(Did, Did, [u8; 32])],
    forced_full_keys: &[Did],
    token: &Arc<crate::dht::SendAdmissionToken>,
    now_ms: u128,
) -> Result<()> {
    if !summarized_baselines.is_empty() {
        handler.dht.authorize_delta_reverse_keys(
            origin,
            summarized_baselines,
            origin_epoch,
            token,
            now_ms,
        )?;
    }
    if !forced_full_keys.is_empty() {
        handler.dht.bind_force_full_token(
            origin,
            forced_full_keys,
            crate::dht::ForceFullDirection::ForwardPull,
            token,
        )?;
    }
    Ok(())
}

/// Build the outbound reconcile reply, attaching per-key [`DeltaSummaries`] for locally held
/// divergent `AffineStorage` keys when available so the responder sends element-level deltas (#1467).
async fn build_reconcile_reply_message(
    handler: &MessageHandler,
    peer: Did,
    request: EntryReconcileRequest,
    divergent_affine_keys: &[Did],
    request_id: u64,
    now_ms: u128,
) -> Result<(Message, Vec<(Did, Did, [u8; 32])>, Vec<Did>)> {
    if request.scope == ReconcileScope::AffineStorage && !divergent_affine_keys.is_empty() {
        let (summaries, baselines, forced_full_carriers) = handler
            .dht
            .delta_summaries_for_keys(peer, divergent_affine_keys, request_id, now_ms)
            .await?;
        if !summaries.is_empty() {
            return Ok((
                Message::EntrySyncReport(EntrySyncReport::ReconcileDeltaRequest(
                    EntryReconcileDeltaRequest {
                        base: request,
                        summaries,
                    },
                )),
                baselines,
                forced_full_carriers,
            ));
        }
        return Ok((
            Message::EntrySyncReport(EntrySyncReport::ReconcileRequest(request)),
            Vec::new(),
            forced_full_carriers,
        ));
    }
    Ok((
        Message::EntrySyncReport(EntrySyncReport::ReconcileRequest(request)),
        Vec::new(),
        Vec::new(),
    ))
}

/// Answer an inbound [`EntryReconcileRequest`] from the authenticated origin by copying any
/// requested entries as additive repair and sending the next sketch window if requested.
pub(super) async fn handle_reconcile_request(
    handler: &MessageHandler,
    context: &HandlerContext<'_>,
    request: &EntryReconcileRequest,
) -> Result<()> {
    handle_reconcile_request_inner(handler, context, request, None).await
}

/// Answer an inbound [`EntryReconcileDeltaRequest`] from the authenticated origin by sending
/// element-level deltas for summarized `AffineStorage` keys and full copies for remaining keys (#1467).
pub(super) async fn handle_reconcile_delta_request(
    handler: &MessageHandler,
    context: &HandlerContext<'_>,
    request: &EntryReconcileDeltaRequest,
) -> Result<()> {
    handle_reconcile_request_inner(handler, context, &request.base, Some(request)).await
}

/// Shared implementation for [`handle_reconcile_request`] and [`handle_reconcile_delta_request`].
async fn handle_reconcile_request_inner(
    handler: &MessageHandler,
    context: &HandlerContext<'_>,
    request: &EntryReconcileRequest,
    delta_request: Option<&EntryReconcileDeltaRequest>,
) -> Result<()> {
    let ctx = context.payload();
    let requester = ctx.transaction.origin();
    // Register an ephemeral per-peer transition guard BEFORE reading `get_connection` and commit
    // `requester`'s epoch synchronously on admission so unrelated peer churn never affects it.
    let requester_guard = handler.dht.watch_peer_transitions(requester)?;
    let peer_connected =
        ctx.forwarder.is_none() && handler.transport.get_connection(requester).is_some();
    let (copies, next_sketch, owner_epoch) = handler
        .dht
        .answer_reconcile_request_with_connection(
            requester,
            request,
            handler.transport.storage_redundancy(),
            peer_connected,
            Some(&requester_guard),
            context.now_ms(),
        )
        .await?;
    let (full_copies, delta_copies, reverse_summaries) = match delta_request {
        Some(delta_req) => {
            extract_reconcile_deltas_yielding(
                handler,
                requester,
                copies,
                &delta_req.summaries,
                &requester_guard,
            )
            .await?
        }
        None => (copies, Vec::new(), Vec::new()),
    };
    let mut actions = Vec::new();
    if !full_copies.is_empty() {
        actions.push(PeerRingAction::sync_entries_for_repair(
            StorageSyncDestination::PhysicalOwner(requester),
            full_copies,
        ));
    }
    for (placed, baseline_digest, request_id) in delta_copies {
        actions.push(PeerRingAction::sync_entries_for_delta_repair(
            StorageSyncDestination::PhysicalOwner(requester),
            baseline_digest,
            request_id,
            false,
            vec![placed],
        ));
    }
    if !actions.is_empty() {
        dispatch_reconcile_answer_copies(
            handler,
            requester,
            owner_epoch,
            &requester_guard,
            PeerRingAction::from(actions),
        )
        .await?;
    }
    if peer_connected && !reverse_summaries.is_empty() && !requester_guard.is_invalidated() {
        let fallback_targets: Vec<(Did, Did, u64, [u8; 32])> = reverse_summaries
            .iter()
            .map(|(carrier_did, rev)| (*carrier_did, rev.key, rev.request_id, rev.baseline_digest))
            .collect();
        handler.dht.record_reverse_fallback_targets(
            requester,
            owner_epoch,
            &fallback_targets,
            context.now_ms(),
        )?;
        let summaries: Vec<EntryDeltaSummary> =
            reverse_summaries.into_iter().map(|(_, rev)| rev).collect();
        send_delta_reverse_offer(handler, requester, owner_epoch, summaries).await?;
    }
    if let Some(sketch) = next_sketch {
        if requester_guard.is_invalidated() {
            return Ok(());
        }
        send_fenced_continuation_sketch(
            handler,
            ctx,
            requester,
            owner_epoch,
            peer_connected,
            sketch,
        )
        .await?;
    }
    Ok(())
}

/// Partition `copies` into `(full_copies, delta_copies, reverse_summaries)`, yielding between
/// summarized placements so responder-side delta extraction stays bounded per executor poll (#1467).
///
/// Honors `force_full_next` keyed by `(requester, carrier_did)` so rejected reverse deltas on
/// asymmetric edges fall back to a full `AdditiveRepair` answer even across distinct affine
/// placement keys, triggering a full reverse repair from `requester`.
async fn extract_reconcile_deltas_yielding(
    handler: &MessageHandler,
    requester: Did,
    copies: Vec<PlacedEntry>,
    summaries: &DeltaSummaries,
    requester_guard: &crate::dht::PeerTransitionGuard,
) -> Result<(
    Vec<PlacedEntry>,
    Vec<(PlacedEntry, [u8; 32], u64)>,
    Vec<(Did, EntryDeltaSummary)>,
)> {
    let mut full_copies = Vec::new();
    let mut delta_copies = Vec::new();
    let mut reverse_summaries = Vec::new();
    for placed in copies {
        if requester_guard.is_invalidated() {
            return Ok((Vec::new(), Vec::new(), Vec::new()));
        }
        if placed.entry.kind == EntryKind::Data
            && !handler.dht.is_force_full(
                requester,
                placed.entry.did,
                crate::dht::ForceFullDirection::ReverseAnswer,
            )?
        {
            if let Some(summary) = summaries.get(placed.key) {
                match placed.entry.delta_against(summary)? {
                    DeltaComparison::FallbackFull => full_copies.push(placed),
                    DeltaComparison::Delta {
                        delta,
                        reverse_summary,
                    } => {
                        if let Some(delta_entry) = delta {
                            delta_copies.push((
                                PlacedEntry::new(placed.key, *delta_entry),
                                summary.baseline_digest,
                                summary.request_id,
                            ));
                        }
                        if let Some(rev) = reverse_summary {
                            reverse_summaries.push((placed.entry.did, rev));
                        }
                    }
                }
                yield_core_actor_step().await;
                continue;
            }
        }
        full_copies.push(placed);
    }
    Ok((full_copies, delta_copies, reverse_summaries))
}

/// Send a bounded [`EntrySync::DeltaReverseOffer`] back to connected `requester` so asymmetric
/// replica edges still converge via minimal `DeltaRepair` pushes (#1467).
async fn send_delta_reverse_offer(
    handler: &MessageHandler,
    requester: Did,
    owner_epoch: Option<u64>,
    mut reverse_summaries: Vec<EntryDeltaSummary>,
) -> Result<()> {
    reverse_summaries.sort_by_key(|s| s.key);
    reverse_summaries.dedup_by_key(|s| s.key);
    reverse_summaries.truncate(crate::dht::reconcile::MAX_DELTA_SUMMARIES_PER_REQUEST);
    let Some(summaries) = DeltaSummaries::try_from_sorted(reverse_summaries) else {
        return Ok(());
    };
    if summaries.is_empty() {
        return Ok(());
    }
    let egress = handler.transport.protocol_egress();
    let msg = Message::EntrySync(EntrySync::DeltaReverseOffer(summaries));
    match owner_epoch {
        Some(epoch) => {
            let token = Arc::new(crate::dht::SendAdmissionToken::for_peer_epoch(
                requester, epoch,
            ));
            let _ = egress
                .with_admission_token(&token)
                .send_direct_message(msg, requester)
                .await;
        }
        None => {
            let _ = egress.send_direct_message(msg, requester).await;
        }
    }
    Ok(())
}

/// Answer an inbound [`EntrySync::DeltaReverseOffer`] from a directly connected peer by pushing
/// only the missing/updated `DeltaRepair` entries (throttled by `PEER_ENTRY_PUSH_COOLDOWN_MS`,
/// never chaining another reverse offer) (#1467).
pub(super) async fn handle_delta_reverse_offer(
    handler: &MessageHandler,
    context: &HandlerContext<'_>,
    summaries: &DeltaSummaries,
) -> Result<()> {
    let ctx = context.payload();
    let origin = ctx.transaction.origin();
    let origin_guard = handler.dht.watch_peer_transitions(origin)?;
    if ctx.forwarder.is_some()
        || handler.transport.get_connection(origin).is_none()
        || summaries.is_empty()
    {
        return Ok(());
    }
    let redundancy = handler.transport.storage_redundancy();
    let requested: Vec<(Did, u64, bool)> = summaries
        .as_slice()
        .iter()
        .map(|s| (s.key, s.request_id, s.is_full_fallback))
        .collect();
    let Some((by_placement, effective_snapshot, owner_epoch, authorized_fallbacks)) = handler
        .dht
        .snapshot_for_delta_reverse_offer(
            origin,
            &requested,
            redundancy,
            &origin_guard,
            context.now_ms(),
        )
        .await?
    else {
        return Ok(());
    };
    let (full_copies, delta_copies) = build_merged_reverse_delta_copies(
        origin,
        redundancy,
        summaries,
        &by_placement,
        &effective_snapshot,
        &origin_guard,
    )
    .await?;
    let fallback_carriers: std::collections::BTreeSet<Did> = authorized_fallbacks
        .iter()
        .filter_map(|k| by_placement.get(k).map(|e| e.did))
        .collect();
    let (one_shot_full, normal_full): (Vec<PlacedEntry>, Vec<PlacedEntry>) = full_copies
        .into_iter()
        .partition(|p| fallback_carriers.contains(&p.entry.did));
    if !one_shot_full.is_empty() && !origin_guard.is_invalidated() {
        dispatch_reverse_delta_copies(
            handler,
            origin,
            owner_epoch,
            &origin_guard,
            PeerRingAction::sync_entries_for_repair(
                StorageSyncDestination::PhysicalOwner(origin),
                one_shot_full,
            ),
            context.now_ms(),
            Some(&authorized_fallbacks),
        )
        .await?;
    }
    let mut actions = Vec::new();
    if !normal_full.is_empty() {
        actions.push(PeerRingAction::sync_entries_for_repair(
            StorageSyncDestination::PhysicalOwner(origin),
            normal_full,
        ));
    }
    for (placed, baseline_digest, request_id) in delta_copies {
        actions.push(PeerRingAction::sync_entries_for_delta_repair(
            StorageSyncDestination::PhysicalOwner(origin),
            baseline_digest,
            request_id,
            true,
            vec![placed],
        ));
    }
    if actions.is_empty() || origin_guard.is_invalidated() {
        return Ok(());
    }
    dispatch_reverse_delta_copies(
        handler,
        origin,
        owner_epoch,
        &origin_guard,
        PeerRingAction::from(actions),
        context.now_ms(),
        None,
    )
    .await
}

/// Coalesce local placements by carrier DID and merge reverse deltas ONCE per carrier DID before
/// expanding to remote target placements so redundant placements never repeat `Entry::join` (#1467).
async fn build_merged_reverse_delta_copies(
    origin: Did,
    redundancy: u16,
    summaries: &DeltaSummaries,
    by_placement: &BTreeMap<Did, crate::dht::entry::Entry>,
    effective_snapshot: &crate::dht::StorageTargetSnapshot,
    origin_guard: &crate::dht::PeerTransitionGuard,
) -> Result<(Vec<PlacedEntry>, Vec<(PlacedEntry, [u8; 32], u64)>)> {
    let peer_target =
        crate::dht::StorageSyncTarget::Remote(StorageSyncDestination::PhysicalOwner(origin));
    let mut coalesced_by_did: BTreeMap<Did, crate::dht::entry::Entry> = BTreeMap::new();
    for entry in by_placement.values() {
        if origin_guard.is_invalidated() {
            return Ok((Vec::new(), Vec::new()));
        }
        match coalesced_by_did.entry(entry.did) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(entry.clone());
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                let merged = slot.get().join(entry.clone())?;
                slot.insert(merged);
                yield_core_actor_step().await;
            }
        }
    }
    // Group authorized summaries by `carrier_did` BEFORE running `delta_against`:
    // - If every summary for `carrier_did` shares the same `(baseline_digest, request_id)` and
    //   none asks for full fallback, extract the delta ONCE instead of once per replica.
    // - If any summary asks for `is_full_fallback` or placements advertise conflicting baselines,
    //   skip `delta_against` completely and emit the coalesced full `AdditiveRepair`.
    let mut grouped_summaries: BTreeMap<Did, Option<&EntryDeltaSummary>> = BTreeMap::new();
    for summary in summaries.as_slice() {
        let Some(local_at_slot) = by_placement.get(&summary.key) else {
            continue;
        };
        let carrier_did = local_at_slot.did;
        if summary.is_full_fallback {
            grouped_summaries.insert(carrier_did, None);
            continue;
        }
        match grouped_summaries.entry(carrier_did) {
            std::collections::btree_map::Entry::Vacant(v) => {
                v.insert(Some(summary));
            }
            std::collections::btree_map::Entry::Occupied(mut occ) => {
                if let Some(prev) = *occ.get() {
                    if prev.baseline_digest != summary.baseline_digest
                        || prev.request_id != summary.request_id
                    {
                        *occ.get_mut() = None;
                    }
                }
            }
        }
    }
    let mut full_copies = Vec::new();
    let mut delta_copies = Vec::new();
    for (carrier_did, summary_opt) in grouped_summaries {
        if origin_guard.is_invalidated() {
            return Ok((Vec::new(), Vec::new()));
        }
        let Some(local_entry) = coalesced_by_did.get(&carrier_did) else {
            continue;
        };
        let (baseline_opt, payload) = match summary_opt {
            None => (None, local_entry.clone()),
            Some(summary) => match local_entry.delta_against(summary)? {
                DeltaComparison::FallbackFull => (None, local_entry.clone()),
                DeltaComparison::Delta {
                    delta: Some(delta_entry),
                    ..
                } => (
                    Some((summary.baseline_digest, summary.request_id)),
                    *delta_entry,
                ),
                DeltaComparison::Delta { delta: None, .. } => {
                    yield_core_actor_step().await;
                    continue;
                }
            },
        };
        for key in carrier_did.rotate_affine(redundancy)? {
            if effective_snapshot.target_for(key) == peer_target {
                let placed = PlacedEntry::new(key, payload.clone());
                match baseline_opt {
                    Some((digest, req_id)) => delta_copies.push((placed, digest, req_id)),
                    None => full_copies.push(placed),
                }
            }
        }
        yield_core_actor_step().await;
    }
    Ok((full_copies, delta_copies))
}

/// Dispatch reverse delta pushes filtered through `PEER_ENTRY_PUSH_COOLDOWN_MS` and fenced to
/// `owner_epoch`, preventing ping-pong loops on hot keys (#1467).
async fn dispatch_reverse_delta_copies(
    handler: &MessageHandler,
    origin: Did,
    owner_epoch: u64,
    origin_guard: &crate::dht::PeerTransitionGuard,
    copy: PeerRingAction,
    now_ms: u128,
    fallback_auth_keys: Option<&[Did]>,
) -> Result<()> {
    let egress = handler.transport.protocol_egress();
    for (delivery, has_next) in core_actor_steps(copy.coalesced_storage_sync_deliveries()?) {
        if origin_guard.is_invalidated() {
            return Ok(());
        }
        let mut push = EntrySyncPush::from_delivery(delivery);
        // Authorized reverse copies (both `DeltaRepair` and `FallbackFull` `AdditiveRepair`) are
        // sent directly to connected `origin` under an epoch-fenced direct permit so asymmetric
        // edges without `origin` in local routing tables still converge (#1467).
        let token = Arc::new(crate::dht::SendAdmissionToken::for_direct_reverse_push(
            origin,
            owner_epoch,
        ));
        let mut pre_queue_guard = handler.dht.detached_send_watch_guard(
            origin,
            uuid::Uuid::nil(),
            Some(Arc::clone(&token)),
        );
        if fallback_auth_keys.is_none() {
            let candidate_keys: Vec<Did> = push
                .data
                .iter()
                .filter(|placed| !placed.entry.kind.is_relay_inbox())
                .map(|placed| carrier_push_cooldown_key(placed.key, placed.entry.did))
                .collect();
            let reserved = handler.dht.filter_and_reserve_peer_entry_pushes(
                origin,
                &candidate_keys,
                now_ms,
                owner_epoch,
                &token,
            )?;
            push.data.retain(|placed| {
                placed.entry.kind.is_relay_inbox()
                    || reserved.contains(&carrier_push_cooldown_key(placed.key, placed.entry.did))
            });
            if push.data.is_empty() {
                continue;
            }
        }
        let tracked_egress = egress.with_admission_token(&token);
        if tracked_egress
            .send_direct_message(Message::EntrySync(EntrySync::Push(push)), origin)
            .await
            .is_ok()
        {
            pre_queue_guard.disarm();
            if let Some(auth_keys) = fallback_auth_keys {
                handler
                    .dht
                    .bind_reverse_offer_fallback_token(origin, auth_keys, &token)?;
            }
        }
        if has_next {
            yield_core_actor_step().await;
        }
    }
    Ok(())
}

/// Dispatch coalesced `AdditiveRepair` / `DeltaRepair` answer copies fenced to `owner_epoch`.
async fn dispatch_reconcile_answer_copies(
    handler: &MessageHandler,
    requester: Did,
    owner_epoch: Option<u64>,
    requester_guard: &crate::dht::PeerTransitionGuard,
    copy: PeerRingAction,
) -> Result<()> {
    let egress = handler.transport.protocol_egress();
    for (delivery, has_next) in core_actor_steps(copy.coalesced_storage_sync_deliveries()?) {
        if requester_guard.is_invalidated() {
            return Ok(());
        }
        let push = EntrySyncPush::from_delivery(delivery);
        let pushed_data_keys: Vec<Did> = if owner_epoch.is_some() {
            push.data
                .iter()
                .filter(|placed| !placed.entry.kind.is_relay_inbox())
                .map(|placed| carrier_push_cooldown_key(placed.key, placed.entry.did))
                .collect()
        } else {
            Vec::new()
        };
        let (token, _hop_guard) = match owner_epoch {
            Some(epoch) => {
                match handler
                    .transport
                    .fenced_push_token(requester, epoch, push.destination)?
                {
                    Some(pair) => pair,
                    None => continue,
                }
            }
            None => (Arc::new(crate::dht::SendAdmissionToken::new()), None),
        };
        let mut pre_queue_guard = owner_epoch
            .map(|epoch| {
                handler.transport.pre_arm_detached_push_cooldown(
                    requester,
                    &pushed_data_keys,
                    epoch,
                    &token,
                )
            })
            .transpose()?
            .flatten();
        let full_data_carriers: Vec<Did> = if !push.purpose.is_delta() {
            push.data
                .iter()
                .filter(|placed| placed.entry.kind == EntryKind::Data)
                .map(|placed| placed.entry.did)
                .collect()
        } else {
            Vec::new()
        };
        let tracked_egress = egress.with_admission_token(&token);
        let outcome = handler
            .transport
            .send_storage_sync_or_defer(push, &tracked_egress, "reconcile_request_answer")
            .await?;
        if matches!(outcome, StorageSyncOutcome::Sent(_)) {
            if let Some(guard) = pre_queue_guard.as_mut() {
                guard.disarm();
            }
            if !full_data_carriers.is_empty() {
                handler.dht.bind_force_full_token(
                    requester,
                    &full_data_carriers,
                    crate::dht::ForceFullDirection::ReverseAnswer,
                    &token,
                )?;
            }
        }
        if has_next {
            yield_core_actor_step().await;
        }
    }
    Ok(())
}

/// Construct the fenced [`SendAdmissionToken`] and optional relayed [`WatchedReportRoute`] for
/// an inbound sketch reply, failing explicitly if a relayed reply had no pre-ingestion route.
fn build_reconcile_reply_token(
    origin: Did,
    peer_connected: bool,
    watched_route: Option<WatchedReportRoute>,
    origin_epoch: u64,
    report_hop_epoch: Option<(Did, u64)>,
) -> Result<(
    Arc<crate::dht::SendAdmissionToken>,
    Option<WatchedReportRoute>,
)> {
    if peer_connected {
        return Ok((
            Arc::new(crate::dht::SendAdmissionToken::for_peer_epoch(
                origin,
                origin_epoch,
            )),
            None,
        ));
    }
    let Some(route) = watched_route else {
        return Err(crate::error::Error::RelayDestinationUnreachable {
            destination: origin,
        });
    };
    let token = match report_hop_epoch {
        Some((hop, hop_epoch)) => Arc::new(crate::dht::SendAdmissionToken::for_peer_epoch_pair(
            origin,
            origin_epoch,
            hop,
            hop_epoch,
        )),
        None => Arc::new(crate::dht::SendAdmissionToken::for_peer_epoch(
            origin,
            origin_epoch,
        )),
    };
    Ok((token, Some(route)))
}

/// Pre-resolved relayed report hop paired with an ephemeral transition watcher (no retained peer
/// epoch allocated until sketch admission succeeds).
struct WatchedReportRoute {
    /// Concrete `NextHop` to pass to `send_report_message_via`.
    hop: crate::dht::delivery::NextHop,
    /// `(hop_did, hop_guard)` when `hop.peer` is a distinct intermediate forwarder.
    distinct_hop: Option<(Did, crate::dht::PeerTransitionGuard)>,
}

/// Resolve the relayed report hop toward `peer` and register only an ephemeral transition watcher
/// when the hop is a distinct intermediate forwarder.
fn watch_report_route(
    dht: &Arc<crate::dht::PeerRing>,
    egress: &impl PayloadSender,
    peer: Did,
) -> Result<Option<WatchedReportRoute>> {
    let hop =
        match egress.next_hop_toward(peer, crate::dht::delivery::RouteStage::replying_via(None)) {
            Ok(hop) => hop,
            Err(crate::error::Error::RelayDestinationUnreachable { .. }) => return Ok(None),
            Err(err) => return Err(err),
        };
    if hop.peer == peer || hop.peer == dht.did {
        return Ok(Some(WatchedReportRoute {
            hop,
            distinct_hop: None,
        }));
    }
    let guard = dht.watch_peer_transitions(hop.peer)?;
    // Re-resolve the route AFTER registering `guard` so a disconnect/reconnect or route switch
    // in the window between the first lookup and watcher registration is caught and deferred.
    let rechecked =
        match egress.next_hop_toward(peer, crate::dht::delivery::RouteStage::replying_via(None)) {
            Ok(next) => next,
            Err(crate::error::Error::RelayDestinationUnreachable { .. }) => return Ok(None),
            Err(err) => return Err(err),
        };
    if guard.is_invalidated() || rechecked != hop {
        return Ok(None);
    }
    Ok(Some(WatchedReportRoute {
        hop,
        distinct_hop: Some((hop.peer, guard)),
    }))
}

/// Dispatch a continuation [`EntryReconcileSketch`] fenced to `owner_epoch` (and, for relayed
/// replies, the pre-resolved forwarding hop's epoch).
async fn send_fenced_continuation_sketch(
    handler: &MessageHandler,
    ctx: &crate::message::MessagePayload,
    requester: Did,
    owner_epoch: Option<u64>,
    peer_connected: bool,
    sketch: EntryReconcileSketch,
) -> Result<()> {
    let egress = handler.transport.protocol_egress();
    let msg = Message::EntrySync(EntrySync::ReconcileSketch(sketch));
    if peer_connected {
        let token = match owner_epoch {
            Some(epoch) => Arc::new(crate::dht::SendAdmissionToken::for_peer_epoch(
                requester, epoch,
            )),
            None => Arc::new(crate::dht::SendAdmissionToken::new()),
        };
        let _ = egress
            .with_admission_token(&token)
            .send_direct_message(msg, requester)
            .await?;
        return Ok(());
    }
    let Some(route) = watch_report_route(&handler.dht, &egress, requester)? else {
        return Err(crate::error::Error::RelayDestinationUnreachable {
            destination: requester,
        });
    };
    let token = match (owner_epoch, route.distinct_hop.as_ref()) {
        (Some(epoch), Some((hop, guard))) => {
            let Some(hop_epoch) = handler.dht.commit_watched_peer_epoch(*hop, guard)? else {
                return Ok(());
            };
            Arc::new(crate::dht::SendAdmissionToken::for_peer_epoch_pair(
                requester, epoch, *hop, hop_epoch,
            ))
        }
        (Some(epoch), None) => Arc::new(crate::dht::SendAdmissionToken::for_peer_epoch(
            requester, epoch,
        )),
        (None, _) => Arc::new(crate::dht::SendAdmissionToken::new()),
    };
    egress
        .with_admission_token(&token)
        .send_report_message_via(ctx, msg, route.hop)
        .await
}
