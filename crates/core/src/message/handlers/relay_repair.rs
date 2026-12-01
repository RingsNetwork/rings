//! Chain repair of relay carriers (#777, `Law (Chain repair)`, `Law (Event-driven repair)`;
//! durable-records, Section X): each repair pass, periodic or brought forward by the loss of a
//! chain neighbour, offers one digest set to each chain neighbour; a neighbour asks for the
//! carriers it lacks or holds otherwise, and they are copied to it as additive repair.

use std::sync::Arc;

use super::storage::run_storage_repair_transport_effects;
use crate::dht::entry::PlacedEntry;
use crate::dht::Did;
use crate::dht::PeerRingAction;
use crate::dht::StorageSyncDestination;
use crate::error::Result;
use crate::message::effects::CoreEffect;
use crate::message::handlers::HandlerContext;
use crate::message::types::EntrySync;
use crate::message::types::EntrySyncReport;
use crate::message::types::Message;
use crate::message::types::RelayCarrierDigest;
use crate::message::MessageHandler;
use crate::message::PayloadSender;
use crate::swarm::transport::SwarmTransport;

/// Send this pass's repair offers: one digest set to each chain neighbour (`Law (Chain
/// repair)`), best effort, as the next pass offers again.
pub(crate) async fn offer_relay_repair(transport: &Arc<SwarmTransport>) -> Result<()> {
    for (neighbour, carriers) in transport
        .dht
        .relay_repair_offers(transport.now_ms())
        .await?
    {
        let offer = Message::EntrySync(EntrySync::OfferRelayDigests { carriers });
        if let Err(error) = transport
            .protocol_egress()
            .send_message(offer, neighbour)
            .await
        {
            tracing::debug!(
                local = %transport.dht.did,
                %neighbour,
                ?error,
                "relay repair offer not queued; offered again next pass"
            );
        }
    }
    Ok(())
}

/// Ask the authenticated origin, a chain neighbour, for the offered carriers this node lacks or
/// holds otherwise, of the keys whose chain makes the origin its neighbour.
pub(super) async fn handle_offer_relay_digests(
    handler: &MessageHandler,
    context: &HandlerContext<'_>,
    carriers: &[RelayCarrierDigest],
) -> Result<()> {
    let ctx = context.payload();
    let keys = handler
        .dht
        .wanted_relay_carriers(ctx.transaction.origin(), carriers, context.now_ms())
        .await?;
    if keys.is_empty() {
        return Ok(());
    }
    handler
        .run_effects([CoreEffect::send_report_message(
            ctx,
            Message::EntrySyncReport(EntrySyncReport::RelayCarriersWanted { keys }),
        )])
        .await
}

/// Copy to the authenticated origin, a chain neighbour, the carriers it asked for after this
/// node's offer, as additive repair: the origin admits each as a copy from its neighbour, and no
/// copy removes anything here.
pub(super) async fn handle_relay_carriers_wanted(
    handler: &MessageHandler,
    context: &HandlerContext<'_>,
    keys: &[Did],
) -> Result<()> {
    let requester = context.payload().transaction.origin();
    let carriers = handler
        .dht
        .relay_carriers_wanted_by(requester, keys, context.now_ms())
        .await?;
    if carriers.is_empty() {
        return Ok(());
    }
    let copy = PeerRingAction::sync_entries_for_repair(
        StorageSyncDestination::PhysicalOwner(requester),
        carriers
            .into_iter()
            .map(|(key, carrier)| PlacedEntry::new(key, carrier))
            .collect(),
    );
    run_storage_repair_transport_effects(
        &handler.transport,
        &handler.transport.protocol_egress(),
        copy,
    )
    .await
}
