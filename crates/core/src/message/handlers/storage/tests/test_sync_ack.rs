use bytes::Bytes;

use super::test_support::next_payload_for_tx;
use super::test_support::storage_sync_report_payload;
use crate::dht::entry::EntryKind;
use crate::dht::entry::PlacedEntry;
use crate::dht::entry::SyncedEntryAck;
use crate::dht::Did;
use crate::dht::StorageSyncDestination;
use crate::dht::StorageSyncPurpose;
use crate::ecc::SecretKey;
use crate::error::Error;
use crate::error::Result;
use crate::message::handlers::HandlerContext;
use crate::message::types::EntrySync;
use crate::message::types::EntrySyncAck;
use crate::message::types::EntrySyncPush;
use crate::message::types::EntrySyncReport;
use crate::message::types::Message;
use crate::message::HandleMsg;
use crate::message::MessageHandler;
use crate::message::MessagePayload;
use crate::tests::default::assert_no_more_msg;
use crate::tests::default::prepare_node;
use crate::tests::default::wait_for_msgs;
use crate::tests::live_entry;
use crate::tests::manually_establish_connection;
use crate::tests::non_affine_placement;

#[tokio::test]
async fn test_sync_entries_report_handler_deletes_only_acked_keys() -> Result<()> {
    let node = prepare_node(SecretKey::random()).await;
    let handler = MessageHandler::new(node.swarm.transport.clone());
    let acked_key = Did::from(100u32);
    let pending_key = Did::from(120u32);
    let acked_entry = live_entry(
        Did::from(10u32),
        vec![Bytes::from_static(b"v")],
        EntryKind::Data,
    );
    let acked_storage_entry = acked_entry.clone().try_into_storage_entry()?;
    let pending_entry = live_entry(Did::from(20u32), vec![], EntryKind::Data);
    let sync_msg = EntrySyncPush {
        purpose: StorageSyncPurpose::OwnershipHandoff,
        destination: StorageSyncDestination::PhysicalOwner(node.did()),
        data: vec![PlacedEntry::new(acked_key, acked_entry.clone())],
    };
    let request = MessagePayload::new_send(
        Message::EntrySync(EntrySync::Push(sync_msg.clone())),
        node.swarm.transport.message_signer(),
        node.did(),
        node.did(),
    )?;
    node.swarm.transport.record_pending_storage_sync_ack(
        request.transaction.tx_id,
        sync_msg.purpose,
        sync_msg.destination,
        node.did(),
        &sync_msg.data,
    )?;
    node.dht()
        .storage
        .put(&acked_key.to_string(), &acked_entry)
        .await?;
    node.dht()
        .storage
        .put(&pending_key.to_string(), &pending_entry)
        .await?;

    let report = EntrySyncAck::new(sync_msg.purpose, sync_msg.destination, node.did(), vec![
        SyncedEntryAck::new(acked_key, acked_storage_entry),
    ]);
    let context = storage_sync_report_payload(
        &request,
        report.clone(),
        node.swarm.transport.message_signer(),
        node.did(),
        node.did(),
    )?;

    handler
        .handle(
            &HandlerContext::unbound_for_test(&context),
            &EntrySyncReport::Persisted(report.clone()),
        )
        .await?;

    assert_eq!(node.dht().storage.get(&acked_key.to_string()).await?, None);
    assert_eq!(
        node.dht().storage.get(&pending_key.to_string()).await?,
        Some(pending_entry)
    );
    Ok(())
}

#[tokio::test]
async fn test_sync_entries_report_handler_rejects_untracked_acks() -> Result<()> {
    let node = prepare_node(SecretKey::random()).await;
    let handler = MessageHandler::new(node.swarm.transport.clone());
    let acked_key = Did::from(100u32);
    let acked_entry = live_entry(
        Did::from(10u32),
        vec![Bytes::from_static(b"v")],
        EntryKind::Data,
    );
    let acked_storage_entry = acked_entry.clone().try_into_storage_entry()?;
    node.dht()
        .storage
        .put(&acked_key.to_string(), &acked_entry)
        .await?;

    let sync_msg = EntrySyncPush {
        purpose: StorageSyncPurpose::OwnershipHandoff,
        destination: StorageSyncDestination::PhysicalOwner(node.did()),
        data: vec![PlacedEntry::new(acked_key, acked_entry.clone())],
    };
    let request = MessagePayload::new_send(
        Message::EntrySync(EntrySync::Push(sync_msg.clone())),
        node.swarm.transport.message_signer(),
        node.did(),
        node.did(),
    )?;
    let report = EntrySyncAck::new(sync_msg.purpose, sync_msg.destination, node.did(), vec![
        SyncedEntryAck::new(acked_key, acked_storage_entry),
    ]);
    let context = storage_sync_report_payload(
        &request,
        report.clone(),
        node.swarm.transport.message_signer(),
        node.did(),
        node.did(),
    )?;

    let result = handler
        .handle(
            &HandlerContext::unbound_for_test(&context),
            &EntrySyncReport::Persisted(report.clone()),
        )
        .await;

    assert!(matches!(
        result,
        Err(Error::InvalidMessage(message)) if message.contains("no pending capability")
    ));
    assert_eq!(
        node.dht().storage.get(&acked_key.to_string()).await?,
        Some(acked_entry)
    );
    Ok(())
}

#[tokio::test]
async fn test_sync_entries_report_handler_forwards_before_pending_capability_check() -> Result<()> {
    let sender = prepare_node(SecretKey::random()).await;
    let relay = prepare_node(SecretKey::random()).await;
    let receiver = prepare_node(SecretKey::random()).await;
    manually_establish_connection(&sender.swarm, &relay.swarm).await;
    wait_for_msgs([&sender, &relay]).await;
    assert_no_more_msg([&sender, &relay]).await;

    let handler = MessageHandler::new(relay.swarm.transport.clone());
    let sync_msg = EntrySyncPush {
        purpose: StorageSyncPurpose::OwnershipHandoff,
        destination: StorageSyncDestination::PhysicalOwner(receiver.did()),
        data: vec![],
    };
    let request = MessagePayload::new_send(
        Message::EntrySync(EntrySync::Push(sync_msg.clone())),
        sender.swarm.transport.message_signer(),
        receiver.did(),
        receiver.did(),
    )?;
    let report = EntrySyncAck::new(
        sync_msg.purpose,
        sync_msg.destination,
        receiver.did(),
        vec![],
    );
    let context = storage_sync_report_payload(
        &request,
        report.clone(),
        receiver.swarm.transport.message_signer(),
        relay.did(),
        sender.did(),
    )?;

    handler
        .handle(
            &HandlerContext::unbound_for_test(&context),
            &EntrySyncReport::Persisted(report.clone()),
        )
        .await?;

    let forwarded = next_payload_for_tx(&sender, request.transaction.tx_id).await?;
    match forwarded.transaction.data::<Message>()? {
        Message::EntrySyncReport(EntrySyncReport::Persisted(forwarded_report)) => {
            assert_eq!(forwarded_report.purpose, report.purpose);
            assert_eq!(forwarded_report.destination, report.destination);
            assert_eq!(forwarded_report.receiver, report.receiver);
            assert_eq!(forwarded_report.acks, report.acks);
        }
        message => {
            return Err(Error::InvalidMessage(format!(
                "expected EntrySyncReport::Persisted, got {message:?}"
            )))
        }
    }
    Ok(())
}

#[tokio::test]
async fn test_additive_repair_sync_cannot_create_pending_cleanup_capability() -> Result<()> {
    let node = prepare_node(SecretKey::random()).await;
    let placement_key = Did::from(100u32);
    let entry = live_entry(
        Did::from(100u32),
        vec![Bytes::from_static(b"v")],
        EntryKind::Data,
    );
    let sync_msg = EntrySyncPush {
        purpose: StorageSyncPurpose::AdditiveRepair,
        destination: StorageSyncDestination::PhysicalOwner(node.did()),
        data: vec![PlacedEntry::new(placement_key, entry)],
    };
    let request = MessagePayload::new_send(
        Message::EntrySync(EntrySync::Push(sync_msg.clone())),
        node.swarm.transport.message_signer(),
        node.did(),
        node.did(),
    )?;

    let result = node.swarm.transport.record_pending_storage_sync_ack(
        request.transaction.tx_id,
        sync_msg.purpose,
        sync_msg.destination,
        node.did(),
        &sync_msg.data,
    );

    assert!(matches!(
        result,
        Err(Error::InvalidMessage(message))
            if message.contains("does not permit pending cleanup ack")
    ));
    Ok(())
}

#[tokio::test]
async fn test_send_storage_sync_applies_local_destination_without_transport_send() -> Result<()> {
    let node = prepare_node(SecretKey::random()).await;
    let entry = live_entry(
        Did::from(100u32),
        vec![Bytes::from_static(b"v")],
        EntryKind::Data,
    );
    let placement_key = entry.did;
    let stored_entry = entry.clone().try_into_storage_entry()?;
    let sync_msg = EntrySyncPush {
        purpose: StorageSyncPurpose::AdditiveRepair,
        destination: StorageSyncDestination::PhysicalOwner(node.did()),
        data: vec![PlacedEntry::new(placement_key, entry)],
    };

    node.swarm
        .transport
        .send_storage_sync_or_defer(
            sync_msg,
            &node.swarm.transport.application_egress_for_test(),
            "test",
        )
        .await?;

    assert_eq!(
        node.dht().storage.get(&placement_key.to_string()).await?,
        Some(stored_entry)
    );
    assert_no_more_msg([&node]).await;
    Ok(())
}

#[tokio::test]
async fn test_local_storage_sync_validates_entire_batch_before_persisting() -> Result<()> {
    let node = prepare_node(SecretKey::random()).await;
    let valid_entry = live_entry(
        Did::from(101u32),
        vec![Bytes::from_static(b"v")],
        EntryKind::Data,
    );
    let valid_key = valid_entry.did;
    let invalid_entry = live_entry(
        Did::from(102u32),
        vec![Bytes::from_static(b"v")],
        EntryKind::Data,
    );
    let invalid_key = non_affine_placement(invalid_entry.did, node.swarm.storage_redundancy())?;
    let sync_msg = EntrySyncPush {
        purpose: StorageSyncPurpose::AdditiveRepair,
        destination: StorageSyncDestination::PhysicalOwner(node.did()),
        data: vec![
            PlacedEntry::new(valid_key, valid_entry),
            PlacedEntry::new(invalid_key, invalid_entry),
        ],
    };

    let error = node
        .swarm
        .transport
        .send_storage_sync_or_defer(
            sync_msg,
            &node.swarm.transport.application_egress_for_test(),
            "test",
        )
        .await
        .expect_err("an invalid later placement must reject the complete local batch");

    assert!(matches!(error, Error::InvalidMessage(_)));
    assert_eq!(
        node.dht().storage.get(&valid_key.to_string()).await?,
        None,
        "validation must finish before the first storage effect"
    );
    assert_eq!(
        node.dht().storage.get(&invalid_key.to_string()).await?,
        None
    );
    assert_no_more_msg([&node]).await;
    Ok(())
}

#[tokio::test]
async fn test_sync_entries_report_handler_rejects_wrong_physical_receiver() -> Result<()> {
    let sender = prepare_node(SecretKey::random()).await;
    let receiver = prepare_node(SecretKey::random()).await;
    let handler = MessageHandler::new(sender.swarm.transport.clone());
    let acked_key = Did::from(100u32);
    let acked_entry = live_entry(
        Did::from(10u32),
        vec![Bytes::from_static(b"v")],
        EntryKind::Data,
    );
    let acked_storage_entry = acked_entry.clone().try_into_storage_entry()?;
    sender
        .dht()
        .storage
        .put(&acked_key.to_string(), &acked_entry)
        .await?;

    let sync_msg = EntrySyncPush {
        purpose: StorageSyncPurpose::OwnershipHandoff,
        destination: StorageSyncDestination::PhysicalOwner(receiver.did()),
        data: vec![PlacedEntry::new(acked_key, acked_entry.clone())],
    };
    let request = MessagePayload::new_send(
        Message::EntrySync(EntrySync::Push(sync_msg.clone())),
        sender.swarm.transport.message_signer(),
        receiver.did(),
        receiver.did(),
    )?;
    sender.swarm.transport.record_pending_storage_sync_ack(
        request.transaction.tx_id,
        sync_msg.purpose,
        sync_msg.destination,
        receiver.did(),
        &sync_msg.data,
    )?;
    let report = EntrySyncAck::new(sync_msg.purpose, sync_msg.destination, sender.did(), vec![
        SyncedEntryAck::new(acked_key, acked_storage_entry),
    ]);
    let context = storage_sync_report_payload(
        &request,
        report.clone(),
        sender.swarm.transport.message_signer(),
        sender.did(),
        sender.did(),
    )?;

    let result = handler
        .handle(
            &HandlerContext::unbound_for_test(&context),
            &EntrySyncReport::Persisted(report.clone()),
        )
        .await;

    assert!(matches!(
        result,
        Err(Error::InvalidMessage(message)) if message.contains("receiver does not match pending sync")
    ));
    assert_eq!(
        sender.dht().storage.get(&acked_key.to_string()).await?,
        Some(acked_entry)
    );
    Ok(())
}

#[tokio::test]
async fn test_sync_entries_report_handler_rejects_unproven_placement_receiver() -> Result<()> {
    let sender = prepare_node(SecretKey::random()).await;
    let route_next_hop = prepare_node(SecretKey::random()).await;
    let final_receiver = prepare_node(SecretKey::random()).await;
    let handler = MessageHandler::new(sender.swarm.transport.clone());
    let placement_key = Did::from(100u32);
    let acked_entry = live_entry(
        Did::from(10u32),
        vec![Bytes::from_static(b"v")],
        EntryKind::Data,
    );
    let acked_storage_entry = acked_entry.clone().try_into_storage_entry()?;
    sender
        .dht()
        .storage
        .put(&placement_key.to_string(), &acked_entry)
        .await?;

    let sync_msg = EntrySyncPush {
        purpose: StorageSyncPurpose::OwnershipHandoff,
        destination: StorageSyncDestination::PlacementKey(placement_key),
        data: vec![PlacedEntry::new(placement_key, acked_entry.clone())],
    };
    let request = MessagePayload::new_send(
        Message::EntrySync(EntrySync::Push(sync_msg.clone())),
        sender.swarm.transport.message_signer(),
        route_next_hop.did(),
        sync_msg.destination.did(),
    )?;
    sender.swarm.transport.record_pending_storage_sync_ack(
        request.transaction.tx_id,
        sync_msg.purpose,
        sync_msg.destination,
        route_next_hop.did(),
        &sync_msg.data,
    )?;
    let report = EntrySyncAck::new(
        sync_msg.purpose,
        sync_msg.destination,
        final_receiver.did(),
        vec![SyncedEntryAck::new(placement_key, acked_storage_entry)],
    );
    let context = storage_sync_report_payload(
        &request,
        report.clone(),
        final_receiver.swarm.transport.message_signer(),
        sender.did(),
        sender.did(),
    )?;

    let result = handler
        .handle(
            &HandlerContext::unbound_for_test(&context),
            &EntrySyncReport::Persisted(report.clone()),
        )
        .await;

    assert!(matches!(
        result,
        Err(Error::InvalidMessage(message)) if message.contains("receiver does not match pending sync")
    ));
    assert_eq!(
        sender.dht().storage.get(&placement_key.to_string()).await?,
        Some(acked_entry)
    );
    Ok(())
}

/// Production-path regression test for the same-value ABA hand-off race (#1207):
/// 1. Node A holds `V` at incarnation 0 and emits two distinct hand-off transactions `T1` and `T2`
///    for `V` to Node B before `ACK1` arrives.
/// 2. `ACK1` (for `T1`) arrives at Node A and deletes `V`, advancing `placement_key` to custody
///    incarnation 1.
/// 3. Node B hands `V` back to Node A (`join_storage_entry`), re-establishing local custody of the
///    exact same value `V` at incarnation 1.
/// 4. Delayed `ACK2` (for `T2`, arriving in FIFO order `ACK1 -> return handoff -> ACK2`) is
///    handled by Node A: the pending capability for `T2` is retired, and because `ACK2` is bound
///    to incarnation 0, Node A's re-acquired copy of `V` is preserved.
#[tokio::test]
async fn test_delayed_duplicate_handoff_report_does_not_delete_reacquired_same_value_entry(
) -> Result<()> {
    use crate::fair_admission::Principal;
    use crate::utils::get_epoch_ms;

    let node_a = prepare_node(SecretKey::random()).await;
    let node_b = prepare_node(SecretKey::random()).await;
    let handler_a = MessageHandler::new(node_a.swarm.transport.clone());

    let placement_key = Did::from(100u32);
    let value = live_entry(
        Did::from(10u32),
        vec![Bytes::from_static(b"v")],
        EntryKind::Data,
    );
    let storage_value = value.clone().try_into_storage_entry()?;
    node_a
        .dht()
        .join_storage_entry(
            get_epoch_ms(),
            placement_key,
            value.clone(),
            Principal::Local,
        )
        .await?;

    let sync_msg = EntrySyncPush {
        purpose: StorageSyncPurpose::OwnershipHandoff,
        destination: StorageSyncDestination::PhysicalOwner(node_b.did()),
        data: vec![PlacedEntry::new(placement_key, storage_value.clone())],
    };

    // Node A originates two distinct hand-off transactions T1 and T2 during incarnation 0.
    let request_t1 = MessagePayload::new_send(
        Message::EntrySync(EntrySync::Push(sync_msg.clone())),
        node_a.swarm.transport.message_signer(),
        node_b.did(),
        node_b.did(),
    )?;
    node_a.swarm.transport.record_pending_storage_sync_ack(
        request_t1.transaction.tx_id,
        sync_msg.purpose,
        sync_msg.destination,
        node_b.did(),
        &sync_msg.data,
    )?;

    let request_t2 = MessagePayload::new_send(
        Message::EntrySync(EntrySync::Push(sync_msg.clone())),
        node_a.swarm.transport.message_signer(),
        node_b.did(),
        node_b.did(),
    )?;
    assert_ne!(request_t1.transaction.tx_id, request_t2.transaction.tx_id);
    node_a.swarm.transport.record_pending_storage_sync_ack(
        request_t2.transaction.tx_id,
        sync_msg.purpose,
        sync_msg.destination,
        node_b.did(),
        &sync_msg.data,
    )?;

    let report = EntrySyncAck::new(sync_msg.purpose, sync_msg.destination, node_b.did(), vec![
        SyncedEntryAck::new(placement_key, storage_value.clone()),
    ]);

    // Step 1: ACK1 for T1 arrives and deletes V at incarnation 0.
    let report_t1 = storage_sync_report_payload(
        &request_t1,
        report.clone(),
        node_b.swarm.transport.message_signer(),
        node_a.did(),
        node_a.did(),
    )?;
    handler_a
        .handle(
            &HandlerContext::unbound_for_test(&report_t1),
            &EntrySyncReport::Persisted(report.clone()),
        )
        .await?;
    assert_eq!(
        node_a.dht().storage.get(&placement_key.to_string()).await?,
        None
    );

    // Step 2: Node B returns custody of the exact same value V to Node A (incarnation 1).
    node_a
        .dht()
        .join_storage_entry(
            get_epoch_ms(),
            placement_key,
            storage_value.clone(),
            Principal::Local,
        )
        .await?;
    assert_eq!(
        node_a.dht().storage.get(&placement_key.to_string()).await?,
        Some(storage_value.clone())
    );

    // Step 3: Delayed ACK2 for T2 arrives (FIFO order on B -> A: ACK1 -> return handoff -> ACK2).
    let report_t2 = storage_sync_report_payload(
        &request_t2,
        report.clone(),
        node_b.swarm.transport.message_signer(),
        node_a.did(),
        node_a.did(),
    )?;
    handler_a
        .handle(
            &HandlerContext::unbound_for_test(&report_t2),
            &EntrySyncReport::Persisted(report.clone()),
        )
        .await?;

    // Re-acquired value V at incarnation 1 is retained!
    assert_eq!(
        node_a.dht().storage.get(&placement_key.to_string()).await?,
        Some(storage_value)
    );
    Ok(())
}
