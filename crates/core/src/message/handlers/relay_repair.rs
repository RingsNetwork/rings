//! Unified Rateless IBLT (`RIBLT`) anti-entropy message handlers (#777, #1381).
//!
//! Dispatches round-0 [`EntryReconcileSketch`] offers, ingests multi-round symbol windows or
//! cursor-paged fallback slices, and answers [`EntryReconcileRequest`]s with additive entry
//! copies plus optional continuation sketches across [`ReconcileScope::RelayChain`] and
//! [`ReconcileScope::AffineStorage`].

use std::collections::BTreeMap;
use std::sync::Arc;

use super::storage::run_storage_repair_transport_effects;
use crate::algebra::ReconcileItem;
use crate::dht::build_initial_reconcile_sketch;
use crate::dht::Did;
use crate::dht::PeerRingAction;
use crate::dht::StorageRepairOutcome;
use crate::dht::StorageSyncDestination;
use crate::error::Result;
use crate::message::effects::CoreEffect;
use crate::message::handlers::HandlerContext;
use crate::message::types::EntryReconcileRequest;
use crate::message::types::EntryReconcileSketch;
use crate::message::types::EntrySync;
use crate::message::types::EntrySyncReport;
use crate::message::types::Message;
use crate::message::types::ReconcileScope;
use crate::message::MessageHandler;
use crate::message::PayloadSender;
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
        if items.is_empty() {
            continue;
        }
        let sketch = build_initial_reconcile_sketch(scope, items);
        let msg = Message::EntrySync(EntrySync::ReconcileSketch(sketch));
        if let Err(error) = transport.protocol_egress().send_message(msg, peer).await {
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
    let Some(request) = handler
        .dht
        .ingest_reconcile_sketch(
            ctx.transaction.origin(),
            sketch,
            handler.transport.storage_redundancy(),
            context.now_ms(),
        )
        .await?
    else {
        return Ok(());
    };
    handler
        .run_effects([CoreEffect::send_report_message(
            ctx,
            Message::EntrySyncReport(EntrySyncReport::ReconcileRequest(request)),
        )])
        .await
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
    let (copies, next_sketch) = handler
        .dht
        .answer_reconcile_request(
            requester,
            request,
            handler.transport.storage_redundancy(),
            context.now_ms(),
        )
        .await?;
    if !copies.is_empty() {
        let copy = PeerRingAction::sync_entries_for_repair(
            StorageSyncDestination::PhysicalOwner(requester),
            copies,
        );
        run_storage_repair_transport_effects(
            &handler.transport,
            &handler.transport.protocol_egress(),
            copy,
        )
        .await?;
    }
    if let Some(sketch) = next_sketch {
        handler
            .run_effects([CoreEffect::send_report_message(
                ctx,
                Message::EntrySync(EntrySync::ReconcileSketch(sketch)),
            )])
            .await?;
    }
    Ok(())
}
