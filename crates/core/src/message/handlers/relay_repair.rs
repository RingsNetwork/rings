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
use crate::dht::Did;
use crate::dht::PeerRingAction;
use crate::dht::StorageSyncDestination;
use crate::error::Result;
use crate::message::effects::core_actor_steps;
use crate::message::effects::yield_core_actor_step;
use crate::message::handlers::HandlerContext;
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
    let Some(ingested) = handler
        .dht
        .ingest_reconcile_sketch_with_connection(
            origin,
            sketch,
            handler.transport.storage_redundancy(),
            peer_connected,
            Some(&origin_guard),
            context.now_ms(),
        )
        .await?
    else {
        return Ok(());
    };
    let reply = Message::EntrySyncReport(EntrySyncReport::ReconcileRequest(ingested.request));
    let egress = handler.transport.protocol_egress();
    // Allocate a per-send admission token fenced to `origin_epoch` (and, for relayed reports, the
    // resolved forwarding hop's epoch) so relayed multi-page requests cannot reuse `tx_id` or
    // remain cooled down if the forwarding hop fails/changes.
    let (token, _hop_guard) = if peer_connected {
        (
            Arc::new(crate::dht::SendAdmissionToken::for_peer_epoch(
                origin,
                ingested.origin_epoch,
            )),
            None,
        )
    } else {
        let reply_via = ctx
            .transaction
            .reply_via
            .filter(|_| reply.returns_through_reply_via());
        let report_hop = egress
            .next_hop_toward(
                origin,
                crate::dht::delivery::RouteStage::replying_via(reply_via),
            )?
            .peer;
        if report_hop != origin && report_hop != handler.dht.did {
            let hop_guard = handler.dht.watch_peer_transitions(report_hop)?;
            let hop_epoch = handler.dht.peer_topology_epoch(report_hop)?;
            (
                Arc::new(crate::dht::SendAdmissionToken::for_peer_epoch_pair(
                    origin,
                    ingested.origin_epoch,
                    report_hop,
                    hop_epoch,
                )),
                Some(hop_guard),
            )
        } else {
            (
                Arc::new(crate::dht::SendAdmissionToken::for_peer_epoch(
                    origin,
                    ingested.origin_epoch,
                )),
                None,
            )
        }
    };
    let tracked_egress = egress.with_admission_token(&token);
    if peer_connected {
        let _ = tracked_egress.send_direct_message(reply, origin).await?;
    } else {
        tracked_egress.send_report_message(ctx, reply).await?;
    }
    // Arm divergent pull cooldowns bound to this send's `token` and pre-captured `origin_epoch`;
    // if the peer transitions or this detached send cancels, the entries are skipped or revoked.
    handler.dht.record_divergent_reconcile_pulls(
        origin,
        &ingested.divergent_affine_keys,
        ingested.fenced_now_ms,
        ingested.origin_epoch,
        Some(&token),
    )
}

/// Answer an inbound [`EntryReconcileRequest`] from the authenticated origin by copying any
/// requested entries as additive repair and sending the next sketch window if requested.
pub(super) async fn handle_reconcile_request(
    handler: &MessageHandler,
    context: &HandlerContext<'_>,
    request: &EntryReconcileRequest,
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
    let egress = handler.transport.protocol_egress();
    if !copies.is_empty() {
        let copy = PeerRingAction::sync_entries_for_repair(
            StorageSyncDestination::PhysicalOwner(requester),
            copies,
        );
        for (delivery, has_next) in core_actor_steps(copy.coalesced_storage_sync_deliveries()?) {
            if requester_guard.is_invalidated() {
                return Ok(());
            }
            let push = EntrySyncPush::from_delivery(delivery);
            let pushed_data_keys: Vec<Did> = if owner_epoch.is_some() {
                push.data
                    .iter()
                    .filter(|placed| !placed.entry.kind.is_relay_inbox())
                    .map(|placed| placed.key)
                    .collect()
            } else {
                Vec::new()
            };
            let (token, _hop_guard) = match owner_epoch {
                Some(epoch) => {
                    handler
                        .transport
                        .fenced_push_token(requester, epoch, push.destination)?
                }
                None => (Arc::new(crate::dht::SendAdmissionToken::new()), None),
            };
            let tracked_egress = egress.with_admission_token(&token);
            let outcome = handler
                .transport
                .send_storage_sync_or_defer(push, &tracked_egress, "reconcile_request_answer")
                .await?;
            // Record `(requester, placement_key)` cooldown bound to the pre-read `owner_epoch`
            // and per-send `token`, only for batches actually queued (`Sent`).
            if let Some(owner_epoch) = owner_epoch {
                if matches!(outcome, StorageSyncOutcome::Sent(_)) && !pushed_data_keys.is_empty() {
                    let completed_at_ms = handler.transport.now_ms();
                    handler.transport.record_peer_entry_pushes_sent(
                        requester,
                        &pushed_data_keys,
                        completed_at_ms,
                        owner_epoch,
                        Some(&token),
                    )?;
                }
            }
            if has_next {
                yield_core_actor_step().await;
            }
        }
    }
    if let Some(sketch) = next_sketch {
        if requester_guard.is_invalidated() {
            return Ok(());
        }
        let msg = Message::EntrySync(EntrySync::ReconcileSketch(sketch));
        // Bind continuation sketch dispatch to `owner_epoch` so a requester disconnect/rejoin
        // during async sequence reservation or queueing never sends a stale session's sketch.
        let token = reconcile_send_token(requester, owner_epoch);
        let tracked_egress = egress.with_admission_token(&token);
        if peer_connected {
            let _ = tracked_egress.send_direct_message(msg, requester).await?;
        } else {
            tracked_egress.send_report_message(ctx, msg).await?;
        }
    }
    Ok(())
}

/// Allocate a per-send admission token optionally fenced to `(peer, owner_epoch)`.
fn reconcile_send_token(
    peer: Did,
    owner_epoch: Option<u64>,
) -> Arc<crate::dht::SendAdmissionToken> {
    Arc::new(match owner_epoch {
        Some(epoch) => crate::dht::SendAdmissionToken::for_peer_epoch(peer, epoch),
        None => crate::dht::SendAdmissionToken::new(),
    })
}
