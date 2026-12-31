#![deny(missing_docs)]

use std::collections::BTreeSet;
use std::sync::Arc;

use async_recursion::async_recursion;
use async_trait::async_trait;
use futures::future::join_all;
use rerouted::LookupPlacement;
use rerouted::OperatePlacement;

use crate::dht::entry::AdmittedEntry;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryOperation;
use crate::dht::entry::PlacedEntryOperation;
use crate::dht::entry::PlacementMiss;
use crate::dht::entry::SyncedEntryAck;
use crate::dht::relay_holder::is_unplaced_hold;
use crate::dht::ChordStorageSync;
use crate::dht::Did;
use crate::dht::OperateRoute;
use crate::dht::PeerRingAction;
use crate::dht::PeerRingRemoteAction;
use crate::dht::StorageSyncDestination;
use crate::dht::StorageSyncPurpose;
use crate::error::Error;
use crate::error::Result;
use crate::error::SendClass;
use crate::message::effects::core_actor_steps;
use crate::message::effects::yield_core_actor_step;
use crate::message::effects::CoreEffect;
use crate::message::handlers::relay_holder::handle_fetch_relay_inbox;
use crate::message::handlers::relay_holder::handle_relay_custody_mutate_report;
use crate::message::handlers::relay_holder::handle_relay_inbox_report;
use crate::message::handlers::relay_holder::handle_replicate_relay_hold;
use crate::message::handlers::relay_repair::handle_delta_reverse_offer;
use crate::message::handlers::relay_repair::handle_reconcile_delta_request;
use crate::message::handlers::relay_repair::handle_reconcile_request;
use crate::message::handlers::relay_repair::handle_reconcile_sketch;
use crate::message::handlers::relay_replica::replicate_taken_hold;
use crate::message::handlers::HandlerContext;
use crate::message::types::EntryMutate;
use crate::message::types::EntryMutateReport;
use crate::message::types::EntryQuery;
use crate::message::types::EntryQueryReport;
use crate::message::types::EntrySync;
use crate::message::types::EntrySyncAck;
use crate::message::types::EntrySyncPush;
use crate::message::types::EntrySyncReport;
use crate::message::types::FoundEntry;
use crate::message::types::Message;
use crate::message::types::OperationDigest;
use crate::message::types::StoreOutcome;
use crate::message::HandleMsg;
use crate::message::MessageHandler;
use crate::message::MessagePayload;
use crate::message::Principal;
use crate::swarm::transport::egress::Application;
use crate::swarm::transport::egress::Discipline;
use crate::swarm::transport::egress::Egress;
use crate::swarm::transport::reroute;
use crate::swarm::transport::store_reports::StoreQuorum;
use crate::swarm::transport::store_reports::StoreReceipt;
use crate::swarm::transport::Attempts;
use crate::swarm::transport::Route;
use crate::swarm::transport::SwarmTransport;

/// Join the results of an operation's placements, which all ran to completion.
///
/// `Ok` iff every placement succeeded. Otherwise the error reported is the join of the
/// placements' acceptance classes: an `Ambiguous` error when any placement's effect is unknown
/// (so a caller never mistakes a possibly-applied operation for an unapplied one), else the
/// first error; every other error is logged, not dropped.
fn join_placements(results: Vec<Result<()>>) -> Result<()> {
    let mut errors = results
        .into_iter()
        .filter_map(Result::err)
        .collect::<Vec<_>>();
    if errors.is_empty() {
        return Ok(());
    }
    let reported = errors
        .iter()
        .position(|error| error.send_class() == SendClass::Ambiguous)
        .unwrap_or(0);
    let error = errors.swap_remove(reported);
    for other in errors {
        tracing::warn!(%other, "another placement of the storage operation failed");
    }
    Err(error)
}

/// Assert that a completed storage action resolved to [`PeerRingAction::None`].
fn finish_storage_action(act: PeerRingAction) -> Result<()> {
    match act {
        PeerRingAction::None => Ok(()),
        act => Err(Error::unexpected_peer_ring_action(act)),
    }
}

/// Forward a storage message by resetting its relay destination to `next`.
async fn reset_storage_relay_destination(
    handler: &MessageHandler,
    ctx: &MessagePayload,
    next: Did,
) -> Result<()> {
    handler
        .run_effects([CoreEffect::reset_destination(ctx, next)])
        .await
}

/// Repair the misses a remote lookup observed for an already-admitted `admitted` entry, whose
/// reply `introducer` delivered; a handler runs it, so each repair is only queued.
async fn repair_observed_storage_misses(
    transport: Arc<SwarmTransport>,
    admitted: AdmittedEntry,
    introducer: Principal,
    redundancy: u16,
) -> Result<()> {
    let misses = transport.take_storage_misses(admitted.as_entry().did, redundancy)?;
    let repair = transport
        .dht
        .read_repair_admitted_entry(admitted, introducer, &misses, redundancy)
        .await?;
    run_storage_repair_transport_effects(&transport, &transport.protocol_egress(), repair).await
}

/// Cache an already-admitted `admitted` reply to the lookup round of `(resource, redundancy)` at
/// `now_ms`, and count it as the round's answer iff the cache now serves it.
///
/// Law (an answer is what a reader can read): the reply marker advances only for a value the
/// cache serves at this clock. A carrier read just before its retention bound and cached just
/// after it (or under a clock up to σ ahead) is admitted, since an unstable remove or register
/// holds it live, but it is served as absent; counting it would end a fetcher's wait on a cache
/// that holds nothing to read while another placement's reply may still be in flight.
async fn cache_admitted_lookup_reply_at(
    transport: &SwarmTransport,
    resource: Did,
    redundancy: u16,
    admitted: AdmittedEntry,
    now_ms: u128,
) -> Result<()> {
    transport
        .dht
        .local_cache_put_admitted_at(admitted, now_ms)
        .await?;
    let read_ms = transport.dht.read_epoch_ms_for(now_ms);
    if transport
        .dht
        .local_cache_get_at(resource, read_ms)
        .await?
        .is_some()
    {
        transport.answer_storage_lookup(resource, redundancy)?;
    }
    Ok(())
}

/// Apply the local cache, miss-observation, and read-repair effects of an inbound `FoundEntry`
/// reply at `now_ms`.
pub(crate) async fn admit_storage_lookup_reply(
    transport: Arc<SwarmTransport>,
    resource: Did,
    redundancy: u16,
    found_entry: Option<Entry>,
    misses: Vec<PlacementMiss>,
    introducer: Principal,
    now_ms: u128,
) -> Result<()> {
    transport.ensure_storage_lookup_active(resource, redundancy)?;
    transport.observe_storage_misses(resource, redundancy, misses.iter().copied())?;
    if let Some(data) = found_entry {
        if data.did != resource || data.kind.is_relay_inbox() {
            return Err(Error::InvalidMessage(
                "found entry does not match lookup resource or data kind".to_string(),
            ));
        }
        let admitted = data.validate_admissible_at(now_ms, transport.dht.network_id())?;
        cache_admitted_lookup_reply_at(&transport, resource, redundancy, admitted.clone(), now_ms)
            .await?;
        repair_observed_storage_misses(transport, admitted, introducer, redundancy).await?;
    } else if !misses.is_empty() {
        let read_ms = transport.dht.read_epoch_ms_for(now_ms);
        if let Some(entry) = transport.dht.local_cache_held(resource, read_ms).await? {
            repair_observed_storage_misses(
                transport,
                AdmittedEntry::stored(entry),
                introducer,
                redundancy,
            )
            .await?;
        }
    }
    Ok(())
}

/// Return whether `act` contains any remote `FindEntry` lookup leaf.
fn action_has_remote_fetch(act: &PeerRingAction) -> bool {
    match act {
        PeerRingAction::RemoteAction(_, PeerRingRemoteAction::FindEntry(_)) => true,
        PeerRingAction::MultiActions(acts) => acts.iter().any(action_has_remote_fetch),
        _ => false,
    }
}

/// Execute storage fetch actions for the Swarm-facing storage API: each remote lookup is a
/// placement making the `attempts` given (`reroute`, #859), each read repair is sent through
/// `sender`, the application boundary's egress.
pub(crate) async fn handle_storage_fetch_act(
    transport: Arc<SwarmTransport>,
    sender: &Egress<'_, Application>,
    resource: Did,
    act: PeerRingAction,
    redundancy: u16,
    attempts: Attempts,
) -> Result<()> {
    let mark_local_answered = !action_has_remote_fetch(&act);
    handle_storage_fetch_act_inner(
        transport,
        sender,
        resource,
        act,
        redundancy,
        attempts,
        mark_local_answered,
    )
    .await
}

/// Recursively execute storage-fetch actions, seeding local hits and dispatching remote lookups.
#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_recursion(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_recursion)]
async fn handle_storage_fetch_act_inner(
    transport: Arc<SwarmTransport>,
    sender: &Egress<'_, Application>,
    resource: Did,
    act: PeerRingAction,
    redundancy: u16,
    attempts: Attempts,
    mark_local_answered: bool,
) -> Result<()> {
    match act {
        PeerRingAction::SomeEntry(evidence) => {
            let now_ms = transport.now_ms();
            let admitted = AdmittedEntry::stored(evidence.entry);
            if mark_local_answered {
                cache_admitted_lookup_reply_at(
                    &transport,
                    resource,
                    redundancy,
                    admitted.clone(),
                    now_ms,
                )
                .await?;
            } else {
                // Local replica hit while remote placements are also being queried: seed the
                // fetch cache without advancing the answer clock prematurely, so the caller
                // waits for remote `FoundEntry` replies to join into the cache (and still falls
                // back to this cached local value if every remote placement misses or fails).
                transport
                    .dht
                    .local_cache_put_admitted_at(admitted.clone(), now_ms)
                    .await?;
            }
            let misses = evidence.misses;
            let repair = transport
                .dht
                .read_repair_admitted_entry(admitted, Principal::Local, &misses, redundancy)
                .await?;
            run_storage_repair_transport_effects(&transport, sender, repair).await?;
        }
        PeerRingAction::RemoteAction(next, PeerRingRemoteAction::FindEntry(query)) => {
            tracing::debug!("storage_fetch SearchEntry({query:?}) to {next:?}");
            let placement = LookupPlacement { query, redundancy };
            let message = placement.message(query);
            reroute(
                &transport,
                &placement,
                Route::Remote { next, message },
                attempts,
            )
            .await?;
        }
        PeerRingAction::MultiActions(acts) => {
            // Apply local hits and miss observations before remote `SearchEntry` messages leave so
            // `local_cache_held` already holds any local carrier if a remote miss reply arrives
            // immediately. Placements are independent: remote sends run concurrently off the core
            // actor so one waiting for its trigger must not hold the others.
            let (remote_acts, local_acts): (Vec<_>, Vec<_>) =
                acts.into_iter().partition(action_has_remote_fetch);
            for act in local_acts {
                handle_storage_fetch_act_inner(
                    transport.clone(),
                    sender,
                    resource,
                    act,
                    redundancy,
                    attempts.clone(),
                    mark_local_answered,
                )
                .await?;
            }
            if !remote_acts.is_empty() {
                join_placements(
                    join_all(remote_acts.into_iter().map(|act| {
                        handle_storage_fetch_act_inner(
                            transport.clone(),
                            sender,
                            resource,
                            act,
                            redundancy,
                            attempts.clone(),
                            mark_local_answered,
                        )
                    }))
                    .await,
                )?;
            }
        }
        PeerRingAction::EntryMisses(misses) => {
            transport.observe_storage_misses(resource, redundancy, misses)?;
        }
        act => finish_storage_action(act)?,
    }
    Ok(())
}

/// Execute storage store actions: each remote operation is a placement making the `attempts`
/// given (`reroute`, #859), sent under the egress discipline they imply.
///
/// ```text
/// MultiActions under Rerouted ⇒ concurrently: placements are independent, and one waiting
///                                for its trigger must not hold the others (the Swarm API runs
///                                off the core actor)
///                 under Single   ⇒ one by one, yielding to the core actor between steps (the
///                                protocol context runs on it)
/// ```
#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_recursion(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_recursion)]
pub(super) async fn handle_storage_store_act(
    transport: Arc<SwarmTransport>,
    act: PeerRingAction,
    attempts: Attempts,
) -> Result<()> {
    match act {
        PeerRingAction::RemoteAction(next, PeerRingRemoteAction::FindEntryForOperate(op)) => {
            let placement = OperatePlacement(*op);
            let message = placement.message();
            reroute(
                &transport,
                &placement,
                Route::Remote { next, message },
                attempts,
            )
            .await?;
        }
        PeerRingAction::MultiActions(acts) => {
            match attempts {
                Attempts::Rerouted(_) => join_placements(
                    join_all(acts.into_iter().map(|act| {
                        handle_storage_store_act(transport.clone(), act, attempts.clone())
                    }))
                    .await,
                )?,
                Attempts::Single => {
                    for (act, has_next) in core_actor_steps(acts) {
                        handle_storage_store_act(transport.clone(), act, Attempts::Single).await?;
                        if has_next {
                            yield_core_actor_step().await;
                        }
                    }
                }
            }
        }
        act => finish_storage_action(act)?,
    }
    Ok(())
}

/// Apply or route `msg`. A relay hold from another node is answered to its writer: the holder
/// replicates one it took to the other members of its key and acknowledges it
/// (`RelayCarrierHeld`) once they all hold it, at once when they already do (`Law (Replicated
/// hold)`, #777); a target refuses one it does not take (`is_unplaced_hold`,
/// `RelayCarrierRefused`). The writer keeps the hold until acknowledged, so an answer that is
/// lost costs a resend, not the hold.
async fn handle_placed_entry_operation(
    handler: &MessageHandler,
    context: &HandlerContext<'_>,
    msg: &PlacedEntryOperation,
) -> Result<()> {
    let ctx = context.payload();
    if msg.op.kind().is_relay_inbox() && ctx.should_forward_from(handler.dht.did) {
        return handler
            .run_effects([CoreEffect::forward_payload(ctx, None)])
            .await;
    }
    let result = place_entry_operation(handler, context, msg).await;
    let is_hold = matches!(&msg.op, EntryOperation::Extend(entry) if entry.kind.is_relay_inbox());
    if is_hold && ctx.transaction.origin() != handler.dht.did {
        let hold = OperationDigest::of(&msg.op)?;
        let answer = match &result {
            Ok(()) => replicate_taken_hold(&handler.transport, &msg.op, ctx.transaction.origin())
                .await?
                .then_some(Message::EntryMutateReport(EntryMutateReport::relay_held(
                    hold,
                ))),
            Err(error) if is_unplaced_hold(error) => Some(Message::EntryMutateReport(
                EntryMutateReport::relay_refused(hold),
            )),
            Err(_) => None,
        };
        if let Some(answer) = answer {
            if let Err(error) = handler
                .run_effects([CoreEffect::send_report_message(ctx, answer)])
                .await
            {
                tracing::debug!(
                    ?error,
                    "relay hold answer not sent; the writer sends it again"
                );
            }
        }
    }
    result
}

/// Apply `msg` here when this node accepts its placement, or route it on.
async fn place_entry_operation(
    handler: &MessageHandler,
    context: &HandlerContext<'_>,
    msg: &PlacedEntryOperation,
) -> Result<()> {
    let ctx = context.payload();
    msg.validate_placement(handler.transport.storage_redundancy())?;

    let dht = &handler.dht;
    // A recipient removes from the member it read its inbox from, which applies the removal as a
    // member of the key; repair carries the tombstone to the other members (#777).
    let route = match &msg.op {
        EntryOperation::Tombstone(entry)
            if entry.kind.is_relay_inbox() && dht.is_relay_member(msg.placement)? =>
        {
            OperateRoute::Owned
        }
        op => dht.operate_route(msg.placement, op.kind())?,
    };
    match route {
        OperateRoute::Owned => {
            let now_ms = context.now_ms();
            let writer = ctx.transaction.origin();
            let applied = dht
                .stamp_and_operate_storage_entry(
                    now_ms,
                    msg.placement,
                    msg.op.clone(),
                    writer,
                    context.introducer(),
                )
                .await;
            report_store(handler, ctx, msg, applied.is_ok()).await;
            applied
        }
        // A relay carrier is sent to the holder its writer's view names, never routed toward
        // one: a holder that disagrees refuses it rather than pass it on (`dht::relay_holder`).
        OperateRoute::Remote(_) if msg.op.kind().is_relay_inbox() => {
            Err(Error::RelayCarrierNotHeldHere)
        }
        OperateRoute::Remote(next) => reset_storage_relay_destination(handler, ctx, next).await,
    }
}

/// Report `msg` to its origin as stored or refused here, the owner of its placement, iff it asks
/// a report and comes from another node (the one-report law of `message::types::store_report`).
/// A report that cannot be sent is lost: its origin's receipt waits, and its next publish asks
/// again.
async fn report_store(
    handler: &MessageHandler,
    ctx: &MessagePayload,
    msg: &PlacedEntryOperation,
    stored: bool,
) {
    if !msg.report || ctx.transaction.origin() == handler.dht.did {
        return;
    }
    let operation = match OperationDigest::of(&msg.op) {
        Ok(operation) => operation,
        Err(error) => {
            tracing::debug!(
                ?error,
                "store report not encoded; the origin publishes again"
            );
            return;
        }
    };
    let report = Message::EntryMutateReport(EntryMutateReport::Affine {
        operation,
        placement: msg.placement,
        outcome: if stored {
            StoreOutcome::Stored
        } else {
            StoreOutcome::Refused
        },
    });
    if let Err(error) = handler
        .run_effects([CoreEffect::send_report_message(ctx, report)])
        .await
    {
        tracing::debug!(?error, "store report not sent; the origin publishes again");
    }
}

/// Execute copy-only storage repair actions through `egress`, under its discipline: the Swarm
/// storage API waits for each repair's admission, a handler only queues it.
pub(crate) async fn run_storage_repair_transport_effects<D: Discipline>(
    transport: &SwarmTransport,
    egress: &Egress<'_, D>,
    act: PeerRingAction,
) -> Result<()> {
    for (delivery, has_next) in core_actor_steps(act.coalesced_storage_sync_deliveries()?) {
        let msg = EntrySyncPush::from_delivery(delivery);
        transport
            .send_storage_sync_or_defer(msg, egress, "storage_repair")
            .await?;
        if has_next {
            yield_core_actor_step().await;
        }
    }
    Ok(())
}

/// Execute storage search actions emitted by inbound message handlers.
#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_recursion(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_recursion)]
async fn handle_storage_search_act(
    handler: &MessageHandler,
    ctx: &MessagePayload,
    act: PeerRingAction,
    resource: Did,
    redundancy: u16,
) -> Result<()> {
    match act {
        PeerRingAction::SomeEntry(evidence) => {
            handler
                .run_effects([CoreEffect::send_report_message(
                    ctx,
                    Message::EntryQueryReport(EntryQueryReport::Affine(FoundEntry {
                        data: Some(evidence.entry),
                        misses: evidence.misses,
                        resource,
                        redundancy,
                    })),
                )])
                .await
        }
        PeerRingAction::EntryMisses(misses) => {
            handler
                .run_effects([CoreEffect::send_report_message(
                    ctx,
                    Message::EntryQueryReport(EntryQueryReport::Affine(FoundEntry {
                        data: None,
                        misses,
                        resource,
                        redundancy,
                    })),
                )])
                .await
        }
        PeerRingAction::RemoteAction(next, _) => {
            reset_storage_relay_destination(handler, ctx, next).await
        }
        PeerRingAction::MultiActions(acts) => {
            for (act, has_next) in core_actor_steps(acts) {
                handle_storage_search_act(handler, ctx, act, resource, redundancy).await?;
                if has_next {
                    yield_core_actor_step().await;
                }
            }

            Ok(())
        }
        act => finish_storage_action(act),
    }
}

/// Apply `operation` under the transport's configured redundancy: locally where this node is
/// an accepted placement and by `OperateEntry` toward every remote one, each remote placement
/// making the `attempts` given.
///
/// The Swarm storage API reroutes (`Attempts::Rerouted`), its sends under the application
/// discipline; the protocol context makes one attempt (`Attempts::Single`), its sends under the
/// protocol discipline, so no inbound lane waits on a peer (see `swarm::transport::Attempts`).
pub(crate) async fn operate_entry(
    transport: &Arc<SwarmTransport>,
    operation: EntryOperation,
    attempts: Attempts,
) -> Result<()> {
    let action = transport
        .dht
        .entry_operate(operation, transport.storage_redundancy())
        .await?;
    handle_storage_store_act(transport.clone(), action, attempts).await
}

/// [`operate_entry`] whose remote placements ask their owners for a store report
/// (`message::types::store_report`, #866): the receipt resolves once their reports decide
/// `quorum`, or with why they will not (`swarm::transport::store_reports`).
///
/// The reports are awaited before the operation leaves, so none can precede the receipt. A
/// placement settled here after a deferral reports itself (`OperatePlacement::settle`), and one
/// settled here at once is not awaited: it is stored, since a refusal here fails the operation,
/// so it decides [`StoreQuorum::Any`] at once.
pub(crate) async fn operate_entry_reported(
    transport: &Arc<SwarmTransport>,
    operation: EntryOperation,
    attempts: Attempts,
    quorum: StoreQuorum,
) -> Result<StoreReceipt> {
    let redundancy = transport.storage_redundancy();
    let placed = usize::from(operation.kind().replication(redundancy));
    let action = transport
        .dht
        .entry_operate_reported(operation, redundancy)
        .await?;
    let mut placements = BTreeSet::new();
    let mut digest = None;
    collect_reported_placements(&action, &mut digest, &mut placements)?;
    // The operation's placements are `placed` distinct rotations of its key
    // (`Did::rotate_affine`), each one settled here or among the remote `placements`; one
    // settled here is stored.
    let decided_here = placed > placements.len() && quorum.decided_by(StoreOutcome::Stored);
    let receipt = match digest {
        Some(digest) if !decided_here => transport.store_reports.expect(digest, placements, quorum),
        _ => StoreReceipt::stored(),
    };
    handle_storage_store_act(transport.clone(), action, attempts).await?;
    Ok(receipt)
}

/// Add to `placements` every remote placement of `action` that asks a store report, and set
/// `digest` to the digest of the operation they carry: one stamped operation, so one digest.
fn collect_reported_placements(
    action: &PeerRingAction,
    digest: &mut Option<OperationDigest>,
    placements: &mut BTreeSet<Did>,
) -> Result<()> {
    match action {
        PeerRingAction::RemoteAction(_, PeerRingRemoteAction::FindEntryForOperate(placed))
            if placed.report =>
        {
            if digest.is_none() {
                *digest = Some(OperationDigest::of(&placed.op)?);
            }
            placements.insert(placed.placement);
            Ok(())
        }
        PeerRingAction::MultiActions(actions) => actions
            .iter()
            .try_for_each(|action| collect_reported_placements(action, digest, placements)),
        _ => Ok(()),
    }
}

/// Remove `removal`, the recipient's tombstone of elements of its inbox, at `member`, the member
/// of its inbox key it read them from, in one attempt (`Attempts::Single`): the member applies it
/// as a member of the key, and repair carries it to the other members (#777). At this node
/// itself, when it is that member, it is applied here.
pub(crate) async fn remove_relay_elements_at(
    transport: &Arc<SwarmTransport>,
    removal: Entry,
    member: Did,
) -> Result<()> {
    let action = transport
        .dht
        .operate_relay_removal_at(EntryOperation::Tombstone(removal), member)
        .await?;
    handle_storage_store_act(transport.clone(), action, Attempts::Single).await
}

/// Validate an `EntrySyncPush` destination and resolve its next hop, or `None` if local.
fn next_hop_for_sync_entries(
    handler: &MessageHandler,
    ctx: &MessagePayload,
    msg: &EntrySyncPush,
) -> Result<Option<Did>> {
    if msg.destination.did() != ctx.relay.destination {
        return Err(Error::InvalidMessage(format!(
            "sync destination {:?} does not match relay destination {}",
            msg.destination, ctx.relay.destination
        )));
    }

    if ctx.is_relay_destination_for(handler.dht.did) {
        return Ok(None);
    }

    handler.dht.next_hop_for_storage_sync(msg.destination)
}

/// Send an [`EntrySyncReport::Persisted`] acknowledging durably persisted `acks`.
async fn report_synced_entries(
    handler: &MessageHandler,
    ctx: &MessagePayload,
    purpose: StorageSyncPurpose,
    destination: StorageSyncDestination,
    acks: Vec<SyncedEntryAck>,
) -> Result<()> {
    handler
        .run_effects([CoreEffect::send_report_message(
            ctx,
            Message::EntrySyncReport(EntrySyncReport::Persisted(EntrySyncAck::new(
                purpose,
                destination,
                handler.dht.did,
                acks,
            ))),
        )])
        .await
}

#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
impl HandleMsg<EntryQuery> for MessageHandler {
    async fn handle(&self, context: &HandlerContext<'_>, msg: &EntryQuery) -> Result<()> {
        match msg {
            EntryQuery::Affine {
                resource,
                placement,
                redundancy,
            } => {
                let ctx = context.payload();
                // Redundancy 1: the lookup covers `placement` alone; the sender's other placements
                // are interrogated by their own queries.
                let action = self.dht.entry_lookup(*placement, 1).await?;
                handle_storage_search_act(self, ctx, action, *resource, *redundancy).await
            }
            EntryQuery::RelayInbox => handle_fetch_relay_inbox(self, context).await,
        }
    }
}

#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
impl HandleMsg<EntryQueryReport> for MessageHandler {
    async fn handle(&self, context: &HandlerContext<'_>, msg: &EntryQueryReport) -> Result<()> {
        let ctx = context.payload();
        if self.forward_if_not_terminal(ctx).await? {
            return Ok(());
        }
        match msg {
            EntryQueryReport::Affine(found) => {
                let found_entry = found.single_entry()?.cloned();
                self.run_effects([CoreEffect::admit_storage_lookup_reply(
                    found.resource,
                    found.redundancy,
                    found_entry,
                    found.misses.clone(),
                    context.introducer(),
                    context.now_ms(),
                )])
                .await
            }
            EntryQueryReport::RelayInbox { inbox } => {
                handle_relay_inbox_report(self, context, inbox.clone()).await
            }
        }
    }
}

#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
impl HandleMsg<EntryMutate> for MessageHandler {
    async fn handle(&self, context: &HandlerContext<'_>, msg: &EntryMutate) -> Result<()> {
        match msg {
            EntryMutate::Placed(op) => handle_placed_entry_operation(self, context, op).await,
            EntryMutate::RelayReplica { digest, hold } => {
                handle_replicate_relay_hold(self, context, *digest, hold).await
            }
        }
    }
}

#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
impl HandleMsg<EntryMutateReport> for MessageHandler {
    async fn handle(&self, context: &HandlerContext<'_>, msg: &EntryMutateReport) -> Result<()> {
        let ctx = context.payload();
        if self.forward_if_not_terminal(ctx).await? {
            return Ok(());
        }
        match msg {
            EntryMutateReport::Affine {
                operation,
                placement,
                outcome,
            } => {
                self.run_effects([CoreEffect::record_store_report(
                    *operation, *placement, *outcome,
                )])
                .await
            }
            EntryMutateReport::RelayCustody { hold, outcome } => {
                handle_relay_custody_mutate_report(self, context, *hold, *outcome).await
            }
        }
    }
}

#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
impl HandleMsg<EntrySync> for MessageHandler {
    async fn handle(&self, context: &HandlerContext<'_>, msg: &EntrySync) -> Result<()> {
        let ctx = context.payload();
        match msg {
            EntrySync::Push(push) => {
                if let Some(next) = next_hop_for_sync_entries(self, ctx, push)? {
                    return self
                        .run_effects([CoreEffect::forward_payload(ctx, Some(next))])
                        .await;
                }
                let sender = ctx.transaction.origin();
                let (acks, reverse_repairs) = self
                    .transport
                    .persist_storage_sync_entries_with_repairs(push, sender, context.introducer())
                    .await?;
                self.transport
                    .send_reverse_reconcile_repairs(sender, &reverse_repairs)
                    .await?;
                if push.purpose.permits_source_cleanup() {
                    if let Err(e) =
                        report_synced_entries(self, ctx, push.purpose, push.destination, acks).await
                    {
                        tracing::warn!("Failed to report synced entries: {e:?}");
                    }
                }
                Ok(())
            }
            EntrySync::ReconcileSketch(sketch) => {
                if self.forward_if_not_terminal(ctx).await? {
                    return Ok(());
                }
                handle_reconcile_sketch(self, context, sketch).await
            }
            EntrySync::DeltaReverseOffer(summaries) => {
                // `DeltaReverseOffer` is strictly direct-link only; drop nonterminal offers at the
                // first hop instead of spending relay bandwidth forwarding a message the target
                // would reject.
                if ctx.relay.destination != self.dht.did {
                    return Ok(());
                }
                handle_delta_reverse_offer(self, context, summaries).await
            }
        }
    }
}

#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
impl HandleMsg<EntrySyncReport> for MessageHandler {
    async fn handle(&self, context: &HandlerContext<'_>, msg: &EntrySyncReport) -> Result<()> {
        let ctx = context.payload();
        if self.forward_if_not_terminal(ctx).await? {
            return Ok(());
        }
        match msg {
            EntrySyncReport::Persisted(ack) => {
                let origin = ctx.transaction.origin();
                if origin != ack.receiver {
                    return Err(Error::InvalidMessage(
                        "storage sync report receiver does not match signed report origin"
                            .to_string(),
                    ));
                }
                let acks = self.transport.take_pending_storage_sync_ack(
                    ctx.transaction.tx_id,
                    origin,
                    ack,
                )?;
                let action = self.dht.acknowledge_synced_entries(&acks).await?;
                finish_storage_action(action)
            }
            EntrySyncReport::ReconcileRequest(request) => {
                handle_reconcile_request(self, context, request).await
            }
            EntrySyncReport::ReconcileDeltaRequest(request) => {
                handle_reconcile_delta_request(self, context, request).await
            }
        }
    }
}

mod rerouted;
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
#[cfg(test)]
mod tests;
