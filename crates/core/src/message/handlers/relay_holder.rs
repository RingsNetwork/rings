//! Handlers of relay custody (see `dht::relay_holder`): custody routing across storage-less runs
//! (`RelayCustodyRoute`), recipient relay-inbox fetches/reports, and relay-chain hold replication
//! and acknowledgements/refusals.

use async_trait::async_trait;

use crate::dht::entry::inbox::inbox_key;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryOperation;
use crate::dht::relay_holder::RelayHolder;
use crate::dht::Chord;
use crate::dht::PeerRingAction;
use crate::dht::ReplicaAcknowledgement;
use crate::dht::StorageKey;
use crate::error::Error;
use crate::error::Result;
use crate::message::effects::CoreEffect;
use crate::message::handlers::inbox::send_relay_hold;
use crate::message::handlers::relay_replica::ask_owner;
use crate::message::handlers::relay_replica::connect_relay_chain_neighbours;
use crate::message::handlers::relay_replica::forward;
use crate::message::handlers::relay_replica::replicate_taken_hold;
use crate::message::handlers::relay_replica::resume_relay_replications;
use crate::message::handlers::HandlerContext;
use crate::message::types::EntryMutateReport;
use crate::message::types::EntryQueryReport;
use crate::message::types::Message;
use crate::message::types::OperationDigest;
use crate::message::types::RelayCustodyRoute;
use crate::message::types::StoreOutcome;
use crate::message::HandleMsg;
use crate::message::MessageHandler;
use crate::message::PayloadSender;
use crate::swarm::inbox::SwarmInboxDelivery;

/// Report the live inbox of the authenticated origin to it, iff this node is a member of its inbox
/// key under its own view (`#777`); otherwise refuse with `RelayCarrierNotHeldHere`.
pub(super) async fn handle_fetch_relay_inbox(
    handler: &MessageHandler,
    context: &HandlerContext<'_>,
) -> Result<()> {
    let ctx = context.payload();
    if handler.forward_if_not_terminal(ctx).await? {
        return Ok(());
    }
    let recipient = ctx.transaction.origin();
    if !handler.dht.is_relay_member(inbox_key(recipient))? {
        return Err(Error::RelayCarrierNotHeldHere);
    }
    let inbox = handler
        .dht
        .live_storage_entry(StorageKey::inbox_of(recipient), context.now_ms())
        .await?;
    handler
        .run_effects([CoreEffect::send_report_message(
            ctx,
            Message::EntryQueryReport(EntryQueryReport::RelayInbox { inbox }),
        )])
        .await
}

/// Drain the inbox the authenticated origin reported, iff it is a member of this node's inbox key
/// under this node's own view (see `SwarmInboxDelivery::deliver_fetched`).
pub(super) async fn handle_relay_inbox_report(
    handler: &MessageHandler,
    context: &HandlerContext<'_>,
    inbox: Option<Entry>,
) -> Result<()> {
    SwarmInboxDelivery::new(handler.transport.clone())
        .deliver_fetched(context.payload().transaction.origin(), inbox)
        .await
}

/// Take a hold the authenticated origin forwarded as this node's previous member of its key
/// (`Law (Chain replication)`), forward it on unless this node ends the chain, and acknowledge it
/// to the origin once the rest of the chain did.
pub(super) async fn handle_replicate_relay_hold(
    handler: &MessageHandler,
    context: &HandlerContext<'_>,
    digest: OperationDigest,
    hold: &Option<EntryOperation>,
) -> Result<()> {
    let ctx = context.payload();
    if handler.forward_if_not_terminal(ctx).await? {
        return Ok(());
    }
    let sender = ctx.transaction.origin();
    let (hold, fresh) = match hold {
        Some(hold) => (hold.clone(), true),
        None => match handler.dht.replicated_relay_hold(digest)? {
            Some(hold) => (hold, false),
            None => {
                return handler
                    .run_effects([CoreEffect::send_report_message(
                        ctx,
                        Message::EntryMutateReport(EntryMutateReport::relay_refused(digest)),
                    )])
                    .await;
            }
        },
    };
    if OperationDigest::of(&hold)? != digest {
        return Err(Error::InvalidMessage(
            "forwarded relay hold does not match its digest".to_string(),
        ));
    }
    let EntryOperation::Extend(entry) = &hold else {
        return Err(Error::RelayInboxOperationNotAllowed);
    };
    if !entry.kind.is_relay_inbox() {
        return Err(Error::RelayInboxOperationNotAllowed);
    }
    if !handler.dht.is_previous_relay_member(entry.did, sender)? {
        return Err(Error::RelayCarrierNotHeldHere);
    }
    if fresh {
        let now_ms = context.now_ms();
        let admitted = entry
            .clone()
            .validate_admissible_at(now_ms, handler.transport.network_id)?;
        handler
            .dht
            .join_admitted_storage_entry(now_ms, entry.did, admitted, context.introducer())
            .await?;
    }
    if replicate_taken_hold(&handler.transport, &hold, sender).await? {
        handler
            .run_effects([CoreEffect::send_report_message(
                ctx,
                Message::EntryMutateReport(EntryMutateReport::relay_held(digest)),
            )])
            .await?;
    }
    Ok(())
}

/// Handle a relay custody acknowledgement (`StoreOutcome::Stored`) or refusal
/// (`StoreOutcome::Refused`) for `hold`.
pub(super) async fn handle_relay_custody_mutate_report(
    handler: &MessageHandler,
    context: &HandlerContext<'_>,
    hold: OperationDigest,
    outcome: StoreOutcome,
) -> Result<()> {
    let from = context.payload().transaction.origin();
    match outcome {
        StoreOutcome::Stored => match handler.dht.acknowledge_relay_replica(hold, from)? {
            ReplicaAcknowledgement::NotReplicated => {
                handler.dht.acknowledge_relay_hold(hold, from).map(drop)
            }
            ReplicaAcknowledgement::Held { upstream } if upstream == handler.dht.did => Ok(()),
            ReplicaAcknowledgement::Held { upstream } => handler
                .transport
                .protocol_egress()
                .send_message(
                    Message::EntryMutateReport(EntryMutateReport::relay_held(hold)),
                    upstream,
                )
                .await
                .map(drop),
        },
        StoreOutcome::Refused => {
            if let Some(op) = handler.dht.refused_relay_replica(hold, from)? {
                forward(&handler.transport, hold, Some(op), from).await;
                return Ok(());
            }
            let Some(op) = handler.dht.refused_relay_hold(hold, from)? else {
                return Ok(());
            };
            match handler.dht.relay_holder(op.entry().did)? {
                RelayHolder::Holder(holder) if holder != from => {
                    send_relay_hold(&handler.transport, op).await
                }
                _ => Ok(()),
            }
        }
    }
}

#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
impl HandleMsg<RelayCustodyRoute> for MessageHandler {
    async fn handle(&self, context: &HandlerContext<'_>, msg: &RelayCustodyRoute) -> Result<()> {
        let ctx = context.payload();
        if self.forward_if_not_terminal(ctx).await? {
            return Ok(());
        }
        let origin = ctx.transaction.origin();
        match msg {
            RelayCustodyRoute::Declare(custody) => {
                // Only directly connected peers or peers already referenced in local topology
                // may declare relay custody; rejecting arbitrary remote declarations prevents
                // chain-repair amplification, `next_holder` eviction, and `storage_less` bloat (#1434).
                let known_peer = ctx.forwarder.is_none()
                    && (self.transport.get_connection(origin).is_some()
                        || self.dht.references_peer(origin)?);
                if !known_peer {
                    tracing::debug!(
                        target: "rings_core::dht::relay_custody",
                        local = %self.dht.did,
                        %origin,
                        forwarded = ctx.forwarder.is_some(),
                        "ignoring RelayCustodyRoute::Declare from non-adjacent peer"
                    );
                    return Ok(());
                }
                self.dht.observe_relay_custody(origin, *custody)
            }
            RelayCustodyRoute::AnnouncePrevious(previous) => {
                match self
                    .dht
                    .accept_previous_relay_holder(origin, previous.clone())?
                {
                    true => connect_relay_chain_neighbours(&self.transport).await,
                    false => {
                        tracing::debug!(
                            local = %self.dht.did,
                            from = %origin,
                            ?previous,
                            "previous relay holders not taken"
                        );
                        Ok(())
                    }
                }
            }
            RelayCustodyRoute::FindHolder {
                key,
                request_id,
                excluded,
            } => match self.dht.find_successor(*key)? {
                PeerRingAction::Some(_) => {
                    let (holder, horizon) = self.dht.answer_relay_holder_query(*key, excluded)?;
                    self.run_effects([CoreEffect::send_report_message(
                        ctx,
                        Message::RelayCustodyRoute(RelayCustodyRoute::HolderFound {
                            key: *key,
                            request_id: *request_id,
                            holder,
                            horizon,
                        }),
                    )])
                    .await
                }
                PeerRingAction::RemoteAction(next, _) => {
                    self.run_effects([CoreEffect::reset_destination(ctx, next)])
                        .await
                }
                action => Err(Error::unexpected_peer_ring_action(action)),
            },
            RelayCustodyRoute::HolderFound {
                key,
                request_id,
                holder,
                horizon,
            } => match self.dht.asks_next_relay_holder(*key, *request_id)? {
                true => match self.dht.take_next_relay_holder(
                    *key,
                    *request_id,
                    origin,
                    *holder,
                    *horizon,
                )? {
                    Some((again, request_id)) => {
                        ask_owner(&self.transport, again, request_id).await
                    }
                    None if self.dht.has_resolved_next_relay_holder()? => {
                        resume_relay_replications(&self.transport).await
                    }
                    None => Ok(()),
                },
                false => match self.dht.name_relay_holder(
                    *key,
                    *request_id,
                    origin,
                    *holder,
                    *horizon,
                )? {
                    true => {
                        self.run_effects([CoreEffect::request_storage_repair()])
                            .await
                    }
                    false => Ok(()),
                },
            },
        }
    }
}

#[cfg(all(test, not(all(feature = "wasm", target_family = "wasm"))))]
mod tests {
    use super::*;
    use crate::ecc::tests::gen_ordered_keys;
    use crate::ecc::SecretKey;
    use crate::message::Principal;
    use crate::tests::default::prepare_node;
    use crate::tests::default::wait_for_msgs;
    use crate::tests::manually_establish_connection;

    /// Proves that `HandleMsg<RelayCustodyRoute>` (`HolderFound`) rejects unsolicited,
    /// mismatched-token, inconsistent-origin, and replayed answers, while taking a valid
    /// correlated answer once (#1181).
    #[tokio::test]
    async fn test_relay_holder_found_handler_rejects_unsolicited_mismatched_and_inconsistent_origin(
    ) -> Result<()> {
        let [key1, key2, key3]: [SecretKey; 3] = gen_ordered_keys::<3>();
        let node1 = prepare_node(key1).await;
        let node2 = prepare_node(key2).await;
        let node3 = prepare_node(key3).await;
        manually_establish_connection(&node1.swarm, &node2.swarm).await;
        wait_for_msgs([&node1, &node2]).await;

        let queried_key = node2.did() + crate::dht::Did::from(1u32);
        let handler = MessageHandler::new(node1.swarm.transport.clone());

        // 1. Unsolicited HolderFound is ignored.
        let unsolicited = RelayCustodyRoute::HolderFound {
            key: queried_key,
            request_id: uuid::Uuid::from_u128(701),
            holder: Some(node2.did()),
            horizon: None,
        };
        let payload = node2
            .swarm
            .transport
            .protocol_egress()
            .originate(
                Message::RelayCustodyRoute(unsolicited.clone()),
                node1.did(),
                Some(node1.did()),
            )
            .await?;
        handler
            .handle(
                &HandlerContext::new(&payload, Principal::Local),
                &unsolicited,
            )
            .await?;
        assert!(node1.dht().relay_holder_hints()?.is_empty());

        // 2. Mismatched token leaves the outstanding query intact.
        let token = node1.dht().ask_relay_holder(queried_key)?;
        let mismatched = RelayCustodyRoute::HolderFound {
            key: queried_key,
            request_id: uuid::Uuid::from_u128(702),
            holder: Some(node2.did()),
            horizon: None,
        };
        let payload = node2
            .swarm
            .transport
            .protocol_egress()
            .originate(
                Message::RelayCustodyRoute(mismatched.clone()),
                node1.did(),
                Some(node1.did()),
            )
            .await?;
        handler
            .handle(
                &HandlerContext::new(&payload, Principal::Local),
                &mismatched,
            )
            .await?;
        assert!(node1.dht().relay_holder_hints()?.is_empty());

        // 3. Inconsistent origin (`queried_key = node2 + 1` is outside `(node3, node2]` and
        // `node2 != node3`) is rejected without retiring `token`.
        let forged_origin = RelayCustodyRoute::HolderFound {
            key: queried_key,
            request_id: token,
            holder: Some(node2.did()),
            horizon: None,
        };
        let payload = node3
            .swarm
            .transport
            .protocol_egress()
            .originate(
                Message::RelayCustodyRoute(forged_origin.clone()),
                node1.did(),
                Some(node1.did()),
            )
            .await?;
        handler
            .handle(
                &HandlerContext::new(&payload, Principal::Local),
                &forged_origin,
            )
            .await?;
        assert!(node1.dht().relay_holder_hints()?.is_empty());

        // 4. Matching token from relay-holding owner `node2` naming `node3` for
        // `queried_key = node2 + 1 ∈ (node2, node3]` records `node3` and consumes `token`.
        let matching = RelayCustodyRoute::HolderFound {
            key: queried_key,
            request_id: token,
            holder: Some(node3.did()),
            horizon: None,
        };
        let payload = node2
            .swarm
            .transport
            .protocol_egress()
            .originate(
                Message::RelayCustodyRoute(matching.clone()),
                node1.did(),
                Some(node1.did()),
            )
            .await?;
        handler
            .handle(&HandlerContext::new(&payload, Principal::Local), &matching)
            .await?;
        assert_eq!(
            node1.dht().relay_holder_hints()?.get(&queried_key),
            Some(&node3.did())
        );

        // 5. Replaying `token` cannot overwrite the hint.
        let replay = RelayCustodyRoute::HolderFound {
            key: queried_key,
            request_id: token,
            holder: Some(node2.did()),
            horizon: None,
        };
        let payload = node2
            .swarm
            .transport
            .protocol_egress()
            .originate(
                Message::RelayCustodyRoute(replay.clone()),
                node1.did(),
                Some(node1.did()),
            )
            .await?;
        handler
            .handle(&HandlerContext::new(&payload, Principal::Local), &replay)
            .await?;
        assert_eq!(
            node1.dht().relay_holder_hints()?.get(&queried_key),
            Some(&node3.did())
        );
        Ok(())
    }
}
