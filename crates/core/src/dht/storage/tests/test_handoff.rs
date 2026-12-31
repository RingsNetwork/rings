//! Ownership hand-off to the successor: batching, acknowledgement-gated cleanup, and the
//! shape a relay carrier is offered in.

use super::super::super::chord::PeerRing;
use super::super::super::chord::PeerRingAction;
use super::super::sync::sync_entries_batch_wire_cost;
use super::super::sync::sync_entries_batch_wire_cost_for;
use super::super::sync::sync_entries_batches;
use super::super::sync::SYNC_BATCH_MAX_BYTES;
use crate::consts::MAX_PAYLOAD_ENVELOPE_OVERHEAD;
use crate::dht::entry::PlacedEntry;
use crate::dht::entry::SyncedEntryAck;
use crate::dht::storage::tests::collect_sync_batches;
use crate::dht::storage::tests::data_entry;
use crate::dht::storage::tests::data_entry_with_data;
use crate::dht::storage::tests::data_entry_with_payload_len;
use crate::dht::storage::tests::placed_entries_by_key;
use crate::dht::types::ChordStorageSync;
use crate::dht::Did;
use crate::dht::StorageSyncDestination;
use crate::dht::StorageSyncPurpose;
use crate::error::Error;
use crate::error::Result;
use crate::message::types::EntrySync;
use crate::message::types::EntrySyncPush;
use crate::message::types::Message;
use crate::storage::MemStorage;
#[tokio::test]
async fn test_sync_without_ack_retains_entry_for_next_handoff() -> Result<()> {
    let node_did = Did::from(0u32);
    let new_successor = Did::from(50u32);
    let placement_key = Did::from(100u32);
    let resource_id = Did::from(10u32);
    let entry = data_entry(resource_id);
    let node = PeerRing::new_with_storage(node_did, 3, Box::new(MemStorage::new()));
    node.storage.put(&placement_key.to_string(), &entry).await?;

    let action = node.sync_entries_with_successor(new_successor).await?;
    let retried_action = node.sync_entries_with_successor(new_successor).await?;
    let expected = vec![(new_successor, vec![PlacedEntry::new(
        placement_key,
        entry.clone(),
    )])];

    assert_eq!(collect_sync_batches(action)?, expected);
    assert_eq!(collect_sync_batches(retried_action)?, expected);
    assert_eq!(
        node.storage.get(&placement_key.to_string()).await?,
        Some(entry)
    );
    Ok(())
}

#[tokio::test]
async fn test_sync_ack_deletes_local_entry_after_copy() -> Result<()> {
    let node = PeerRing::new_with_storage(Did::from(0u32), 3, Box::new(MemStorage::new()));
    let new_successor = Did::from(50u32);
    let placement_key = Did::from(100u32);
    let entry = data_entry(Did::from(10u32));
    node.storage.put(&placement_key.to_string(), &entry).await?;

    let action = node.sync_entries_with_successor(new_successor).await?;
    let batches = collect_sync_batches(action)?;
    assert_eq!(batches.len(), 1);
    let incarnation = batches[0].1[0]
        .custody_incarnation()
        .ok_or_else(|| Error::InvalidMessage("expected custody incarnation".to_string()))?;

    let ack_action = node
        .acknowledge_synced_entries(&[
            SyncedEntryAck::new(placement_key, entry).with_custody_incarnation(incarnation)
        ])
        .await?;

    assert_eq!(ack_action, PeerRingAction::None);
    assert_eq!(node.storage.get(&placement_key.to_string()).await?, None);
    Ok(())
}

#[tokio::test]
async fn test_sync_ack_retains_changed_local_value() -> Result<()> {
    let node = PeerRing::new_with_storage(Did::from(0u32), 3, Box::new(MemStorage::new()));
    let new_successor = Did::from(50u32);
    let placement_key = Did::from(100u32);
    let resource_id = Did::from(10u32);
    let copied_entry = data_entry_with_data(resource_id, "copied");
    let local_write = data_entry_with_data(resource_id, "local-write");
    node.storage
        .put(&placement_key.to_string(), &copied_entry)
        .await?;

    let action = node.sync_entries_with_successor(new_successor).await?;
    assert_eq!(collect_sync_batches(action)?.len(), 1);
    node.storage
        .put(&placement_key.to_string(), &local_write)
        .await?;

    node.acknowledge_synced_entries(&[SyncedEntryAck::new(placement_key, copied_entry)])
        .await?;

    assert_eq!(
        node.storage.get(&placement_key.to_string()).await?,
        Some(local_write)
    );
    Ok(())
}

#[tokio::test]
async fn test_sync_partial_ack_retains_unacked_entries() -> Result<()> {
    let node = PeerRing::new_with_storage(Did::from(0u32), 3, Box::new(MemStorage::new()));
    let acked_key = Did::from(100u32);
    let pending_key = Did::from(120u32);
    let acked_entry = data_entry(Did::from(10u32));
    let pending_entry = data_entry(Did::from(20u32));
    node.storage
        .put(&acked_key.to_string(), &acked_entry)
        .await?;
    node.storage
        .put(&pending_key.to_string(), &pending_entry)
        .await?;
    let acked_incarnation = node.observe_storage_handoff_incarnation(
        crate::dht::StorageKey::new(acked_entry.kind, acked_key),
    )?;

    node.acknowledge_synced_entries(&[
        SyncedEntryAck::new(acked_key, acked_entry).with_custody_incarnation(acked_incarnation)
    ])
    .await?;

    assert_eq!(node.storage.get(&acked_key.to_string()).await?, None);
    assert_eq!(
        node.storage.get(&pending_key.to_string()).await?,
        Some(pending_entry)
    );
    Ok(())
}

#[tokio::test]
async fn test_sync_ack_deletes_placement_key_not_entry_identity() -> Result<()> {
    let node = PeerRing::new_with_storage(Did::from(0u32), 3, Box::new(MemStorage::new()));
    let placement_key = Did::from(100u32);
    let resource_id = Did::from(10u32);
    let placed_entry = data_entry(resource_id);
    let identity_entry = data_entry(resource_id);
    node.storage
        .put(&placement_key.to_string(), &placed_entry)
        .await?;
    node.storage
        .put(&resource_id.to_string(), &identity_entry)
        .await?;
    let placed_incarnation = node.observe_storage_handoff_incarnation(
        crate::dht::StorageKey::new(placed_entry.kind, placement_key),
    )?;

    node.acknowledge_synced_entries(&[SyncedEntryAck::new(placement_key, placed_entry)
        .with_custody_incarnation(placed_incarnation)])
        .await?;

    assert_eq!(node.storage.get(&placement_key.to_string()).await?, None);
    assert_eq!(
        node.storage.get(&resource_id.to_string()).await?,
        Some(identity_entry)
    );
    Ok(())
}

#[tokio::test]
async fn test_sync_entries_with_successor_batches_by_wire_budget() -> Result<()> {
    let node = PeerRing::new_with_storage(Did::from(0u32), 3, Box::new(MemStorage::new()));
    let new_successor = Did::from(50u32);
    let payload_len = (SYNC_BATCH_MAX_BYTES - MAX_PAYLOAD_ENVELOPE_OVERHEAD) * 3 / 5;
    let entries = vec![
        PlacedEntry::new(
            Did::from(100u32),
            data_entry_with_payload_len(Did::from(10u32), payload_len),
        ),
        PlacedEntry::new(
            Did::from(120u32),
            data_entry_with_payload_len(Did::from(20u32), payload_len),
        ),
        PlacedEntry::new(
            Did::from(140u32),
            data_entry_with_payload_len(Did::from(30u32), payload_len),
        ),
    ];
    for placed in &entries {
        node.storage
            .put(&placed.key.to_string(), &placed.entry)
            .await?;
    }

    let batches = collect_sync_batches(node.sync_entries_with_successor(new_successor).await?)?;

    assert!(
        batches.len() > 1,
        "entries should be split into more than one sync batch"
    );
    for (target, batch) in &batches {
        assert_eq!(*target, new_successor);
        assert!(
            sync_entries_batch_wire_cost(batch)? <= SYNC_BATCH_MAX_BYTES,
            "sync batch exceeds byte budget"
        );
    }
    let actual =
        placed_entries_by_key(batches.into_iter().flat_map(|(_, batch)| batch.into_iter()));
    let expected = placed_entries_by_key(entries);
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn test_sync_entries_batching_emits_oversized_single_entry_alone() -> Result<()> {
    let placed = PlacedEntry::new(
        Did::from(100u32),
        data_entry_with_data(Did::from(10u32), "x"),
    );

    assert!(sync_entries_batch_wire_cost(std::slice::from_ref(&placed))? > 1);
    let batches = sync_entries_batches(
        StorageSyncPurpose::OwnershipHandoff,
        vec![placed.clone()],
        1,
    )?;

    assert_eq!(batches, vec![vec![placed]]);
    Ok(())
}

#[test]
fn test_sync_entries_batching_preserves_input_order_across_batches() -> Result<()> {
    let entries = vec![
        PlacedEntry::new(
            Did::from(100u32),
            data_entry_with_data(Did::from(10u32), "first"),
        ),
        PlacedEntry::new(
            Did::from(120u32),
            data_entry_with_data(Did::from(20u32), "second"),
        ),
        PlacedEntry::new(
            Did::from(140u32),
            data_entry_with_data(Did::from(30u32), "third"),
        ),
    ];
    let expected_order = entries.iter().map(|placed| placed.key).collect::<Vec<_>>();

    let batches = sync_entries_batches(StorageSyncPurpose::OwnershipHandoff, entries, 1)?;

    assert_eq!(batches.len(), 3);
    let actual_order = batches
        .iter()
        .flat_map(|batch| batch.iter().map(|placed| placed.key))
        .collect::<Vec<_>>();
    assert_eq!(actual_order, expected_order);
    Ok(())
}

#[test]
fn test_sync_entries_batch_wire_cost_matches_serialized_message_cost() -> Result<()> {
    let entries = vec![
        PlacedEntry::new(
            Did::from(100u32),
            data_entry_with_data(Did::from(10u32), "first"),
        ),
        PlacedEntry::new(
            Did::from(120u32),
            data_entry_with_data(Did::from(20u32), "second"),
        ),
    ];
    let message = Message::EntrySync(EntrySync::Push(EntrySyncPush {
        purpose: StorageSyncPurpose::OwnershipHandoff,
        destination: StorageSyncDestination::PhysicalOwner(Did::from(50u32)),
        data: entries.clone(),
    }));
    let serialized_bytes = rings_codec::serialized_size(&message).map_err(Error::CodecSerialize)?;
    let message_bytes =
        usize::try_from(serialized_bytes).map_err(|_| Error::MessageSizeOverflow)?;
    let expected = message_bytes
        .checked_add(MAX_PAYLOAD_ENVELOPE_OVERHEAD)
        .ok_or(Error::MessageSizeOverflow)?;

    assert_eq!(sync_entries_batch_wire_cost(&entries)?, expected);

    // Near-boundary `DeltaRepair` batch must account for its extra digests + request_id bytes.
    let delta_purpose = StorageSyncPurpose::DeltaRepair([0x11; 32], u64::MAX, [0x22; 32]);
    let delta_cost = sync_entries_batch_wire_cost_for(delta_purpose, &entries)?;
    assert!(delta_cost > expected);
    let delta_batches = sync_entries_batches(delta_purpose, entries.clone(), delta_cost - 1)?;
    assert_eq!(delta_batches.len(), 2);
    for batch in &delta_batches {
        assert!(sync_entries_batch_wire_cost_for(delta_purpose, batch)? < delta_cost);
    }
    Ok(())
}

#[tokio::test]
async fn test_sync_batch_ack_deletes_acked_batch_and_retries_unacked_batches() -> Result<()> {
    let node = PeerRing::new_with_storage(Did::from(0u32), 3, Box::new(MemStorage::new()));
    let new_successor = Did::from(50u32);
    let payload_len = (SYNC_BATCH_MAX_BYTES - MAX_PAYLOAD_ENVELOPE_OVERHEAD) * 3 / 5;
    let entries = vec![
        PlacedEntry::new(
            Did::from(100u32),
            data_entry_with_payload_len(Did::from(10u32), payload_len),
        ),
        PlacedEntry::new(
            Did::from(120u32),
            data_entry_with_payload_len(Did::from(20u32), payload_len),
        ),
        PlacedEntry::new(
            Did::from(140u32),
            data_entry_with_payload_len(Did::from(30u32), payload_len),
        ),
    ];
    for placed in &entries {
        node.storage
            .put(&placed.key.to_string(), &placed.entry)
            .await?;
    }
    let batches = collect_sync_batches(node.sync_entries_with_successor(new_successor).await?)?;
    let Some((_, acked_batch)) = batches.first() else {
        return Err(Error::InvalidMessage("expected sync batch".to_string()));
    };
    let acked_batch = acked_batch.clone();
    let acks = acked_batch
        .iter()
        .cloned()
        .map(|placed| {
            let incarnation = placed.custody_incarnation();
            let mut ack = SyncedEntryAck::new(placed.key, placed.entry);
            if let Some(incarnation) = incarnation {
                ack = ack.with_custody_incarnation(incarnation);
            }
            ack
        })
        .collect::<Vec<_>>();

    node.acknowledge_synced_entries(&acks).await?;

    for placed in &acked_batch {
        assert_eq!(node.storage.get(&placed.key.to_string()).await?, None);
    }
    let retried = collect_sync_batches(node.sync_entries_with_successor(new_successor).await?)?;
    let retried_entries =
        placed_entries_by_key(retried.into_iter().flat_map(|(_, batch)| batch.into_iter()));
    let expected_remaining = placed_entries_by_key(
        entries
            .into_iter()
            .filter(|placed| !acked_batch.iter().any(|acked| acked.key == placed.key)),
    );
    assert_eq!(retried_entries, expected_remaining);
    Ok(())
}

/// A delayed hand-off acknowledgement from an earlier custody incarnation must not delete a
/// re-acquired entry of the exact same value, while a fresh hand-off acknowledgement from the new
/// custody incarnation still cleans up normally (#1207).
#[tokio::test]
async fn test_stale_sync_ack_from_prior_custody_incarnation_retains_reacquired_same_value(
) -> Result<()> {
    let node = PeerRing::new_with_storage(Did::from(0u32), 3, Box::new(MemStorage::new()));
    let new_successor = Did::from(50u32);
    let key = Did::from(100u32);
    let value = data_entry(Did::from(10u32));

    // Incarnation 1: store `value`, hand off, acknowledge hand-off, and verify local cleanup.
    node.storage.put(&key.to_string(), &value).await?;
    let first_batches =
        collect_sync_batches(node.sync_entries_with_successor(new_successor).await?)?;
    assert_eq!(first_batches.len(), 1);
    assert_eq!(first_batches[0].1[0].custody_incarnation(), Some(1));
    let old_ack = SyncedEntryAck::new(key, value.clone()).with_custody_incarnation(1);
    node.acknowledge_synced_entries(std::slice::from_ref(&old_ack))
        .await?;
    assert!(node.storage.get(&key.to_string()).await?.is_none());

    // Re-acquire the exact same `value`; a delayed `old_ack` from incarnation 1 must not delete
    // it.
    node.storage.put(&key.to_string(), &value).await?;
    node.acknowledge_synced_entries(&[old_ack]).await?;
    assert_eq!(
        node.storage.get(&key.to_string()).await?.as_ref(),
        Some(&value)
    );

    // A new hand-off in the next incarnation stamps its `PlacedEntry` with incarnation 2, and an
    // ack bound to incarnation 2 deletes the second custody epoch cleanly.
    let batches = collect_sync_batches(node.sync_entries_with_successor(new_successor).await?)?;
    assert_eq!(batches.len(), 1);
    let fresh_placed = &batches[0].1[0];
    assert_eq!(fresh_placed.custody_incarnation(), Some(2));
    let fresh_ack = SyncedEntryAck::new(key, value.clone()).with_custody_incarnation(2);
    node.acknowledge_synced_entries(&[fresh_ack]).await?;
    assert!(node.storage.get(&key.to_string()).await?.is_none());
    Ok(())
}

/// Custody incarnation metadata stays bounded by currently resident keys even when bounded storage
/// evicts older keys across repeated writes and hand-offs (#1207).
#[tokio::test]
async fn test_custody_metadata_stays_bounded_when_elements_are_evicted() -> Result<()> {
    use std::num::NonZeroU32;

    use crate::fair_admission::Principal;
    use crate::utils::get_epoch_ms;

    let node = PeerRing::new_with_storage(
        Did::from(0u32),
        3,
        Box::new(MemStorage::bounded(NonZeroU32::MIN)),
    );
    let new_successor = Did::from(50u32);
    let now_ms = get_epoch_ms();

    for i in 0..100u32 {
        let key = Did::from(100u32 + i);
        let value = data_entry(key);
        node.join_storage_entry(now_ms, key, value, Principal::Local)
            .await?;
    }
    assert_eq!(node.storage.count().await?, 1);
    assert!(
        node.storage_custody_incarnations
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .len()
            <= 1
    );

    for i in 100..200u32 {
        let key = Did::from(100u32 + i);
        let value = data_entry(key);
        node.join_storage_entry(now_ms, key, value, Principal::Local)
            .await?;
        let _ = node.sync_entries_with_successor(new_successor).await?;
    }
    assert_eq!(node.storage.count().await?, 1);
    assert!(
        node.storage_custody_incarnations
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .len()
            <= 1
    );
    Ok(())
}
