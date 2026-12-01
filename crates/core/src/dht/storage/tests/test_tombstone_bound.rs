//! The tombstone bound of a data carrier (#921; removal-stability paper, Law 5 and Prop. 4): a
//! carrier holds at most `DATA_TOMBSTONE_MAX_LEN` unstable removes, a delta past it is
//! inadmissible, a join or operation past it is refused and changes nothing, and a carrier at
//! every bound encodes in exactly `DATA_CARRIER_WIRE_MAX` bytes.

use bytes::Bytes;

use super::super::super::chord::PeerRing;
use crate::consts::DATA_CARRIER_WIRE_MAX;
use crate::consts::DATA_TOMBSTONE_MAX_LEN;
use crate::consts::ENTRY_CARRIER_HEADER_WIRE_MAX;
use crate::consts::ENTRY_DATA_MAX_LEN;
use crate::consts::ENTRY_DOT_WIRE_MAX;
use crate::consts::ENTRY_ELEMENT_PREFIX_WIRE_MAX;
use crate::consts::ENTRY_PAYLOAD_MAX_BYTES;
use crate::consts::ENTRY_REGISTER_WIRE_MAX;
use crate::consts::ENTRY_TOMBSTONE_WIRE_MAX;
use crate::consts::REMOVAL_STORED_ITEM_WIRE_MAX;
use crate::consts::TS_OFFSET_TOLERANCE_MS;
use crate::dht::entry::ElementDigest;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryCrdt;
use crate::dht::entry::EntryDot;
use crate::dht::entry::EntryKind;
use crate::dht::entry::EntryOperation;
use crate::dht::entry::EntryTombstone;
use crate::dht::entry::EntryVersion;
use crate::dht::ChargedRegister;
use crate::dht::ChargedRemove;
use crate::dht::Did;
use crate::dht::RemovalRecord;
use crate::dht::StorageKey;
use crate::error::Error;
use crate::error::Result;
use crate::message::Principal;
use crate::storage::MemStorage;
use crate::tests::removes_only_carrier;
use crate::tests::stamped_operation;
use crate::utils::get_epoch_ms;

/// The widest version: every field at its widest encoding.
fn widest_version() -> EntryVersion {
    EntryVersion {
        counter: u32::MAX,
        ..EntryVersion::new(u128::MAX, Did::from(u32::MAX), Did::from(u32::MAX))
    }
}

/// The widest dot.
fn widest_dot() -> EntryDot {
    EntryDot {
        version: widest_version(),
        index: u32::MAX,
    }
}

/// The encoded size of `value`.
fn wire_size<T: serde::Serialize>(value: &T) -> Result<usize> {
    let size = rings_codec::serialized_size(value).map_err(Error::CodecSerialize)?;
    usize::try_from(size).map_err(|_| Error::MessageSizeOverflow)
}

/// The suprema of `consts` are the encodings of the widest values, with equality, and a carrier
/// at every bound encodes in exactly `DATA_CARRIER_WIRE_MAX` bytes.
#[test]
fn test_carrier_wire_suprema_are_the_widest_encodings() -> Result<()> {
    let tombstone = EntryTombstone {
        element: ElementDigest([0xff; 32]),
        dot: widest_dot(),
    };
    assert_eq!(wire_size(&widest_dot())?, ENTRY_DOT_WIRE_MAX);
    assert_eq!(wire_size(&tombstone)?, ENTRY_TOMBSTONE_WIRE_MAX);
    assert_eq!(wire_size(&Some(widest_version()))?, ENTRY_REGISTER_WIRE_MAX);
    let element = Bytes::from(vec![0u8; ENTRY_PAYLOAD_MAX_BYTES]);
    assert_eq!(
        wire_size(&element)?,
        ENTRY_PAYLOAD_MAX_BYTES + ENTRY_ELEMENT_PREFIX_WIRE_MAX
    );

    let full = Entry {
        did: Did::from(u32::MAX),
        data: (0..ENTRY_DATA_MAX_LEN)
            .map(|index| {
                let mut bytes = vec![0u8; ENTRY_PAYLOAD_MAX_BYTES];
                bytes[..8].copy_from_slice(&index.to_be_bytes());
                Bytes::from(bytes)
            })
            .collect(),
        kind: EntryKind::Data,
        crdt: EntryCrdt {
            register: Some(widest_version()),
            dots: vec![widest_dot(); ENTRY_DATA_MAX_LEN],
            co_dots: Vec::new(),
            co_registers: Vec::new(),
            proofs: Vec::new(),
            tombstones: vec![tombstone; DATA_TOMBSTONE_MAX_LEN],
        },
        expires_at_ms: Some(u128::MAX),
    };
    let header = Entry {
        data: Vec::new(),
        crdt: EntryCrdt::default(),
        ..full.clone()
    };
    // The header's three empty vectors and its absent register encode in one byte each; at the
    // bounds each vector prefix takes two bytes, and the register, tag included, is counted on
    // its own.
    assert_eq!(wire_size(&header)?, ENTRY_CARRIER_HEADER_WIRE_MAX - 3 + 1);
    assert_eq!(wire_size(&full)?, DATA_CARRIER_WIRE_MAX);

    // A removal record of one remove at its widest, filed with its storage key as a key-value
    // store files a pair: the widest per item of the removal store.
    let did = Did::from(u32::MAX);
    let one_remove = RemovalRecord {
        did,
        register: None,
        removes: vec![ChargedRemove {
            tombstone,
            charge: Principal::Slot(u16::MAX),
        }],
    };
    let key = StorageKey::new(EntryKind::Data, did).to_string();
    assert_eq!(
        wire_size(&(&key, &one_remove))?,
        REMOVAL_STORED_ITEM_WIRE_MAX
    );
    let one_register = RemovalRecord {
        removes: Vec::new(),
        register: Some(ChargedRegister {
            version: widest_version(),
            charge: Principal::Slot(u16::MAX),
        }),
        ..one_remove
    };
    assert!(wire_size(&(&key, &one_register))? < REMOVAL_STORED_ITEM_WIRE_MAX);
    Ok(())
}

/// The data carrier stored at `did` on `node`.
async fn stored(node: &PeerRing, did: Did, now_ms: u128) -> Result<Option<Entry>> {
    node.live_storage_entry(StorageKey::new(EntryKind::Data, did), now_ms)
        .await
}

/// A delta carrying more removes than the bound is inadmissible, whatever the slot holds.
#[tokio::test]
async fn test_a_delta_past_the_tombstone_bound_is_inadmissible() -> Result<()> {
    let node = PeerRing::new_with_storage(Did::from(0u32), 3, Box::new(MemStorage::new()));
    let did = Did::from(10u32);
    let now_ms = get_epoch_ms();
    let forged = removes_only_carrier(did, DATA_TOMBSTONE_MAX_LEN + 1, now_ms, "forged")?;

    assert!(matches!(
        node.join_storage_entry(now_ms, did, forged, Principal::Local).await,
        Err(Error::EntryTombstonesExceedMax { count, bound })
            if count == DATA_TOMBSTONE_MAX_LEN + 1 && bound == DATA_TOMBSTONE_MAX_LEN
    ));
    assert_eq!(stored(&node, did, now_ms).await?, None);
    Ok(())
}

/// A sync delta that fills the bound is admitted; one more remove, though admissible on its
/// own, is refused at the join, and the slot keeps what it held.
#[tokio::test]
async fn test_a_join_past_the_tombstone_bound_is_refused_and_changes_nothing() -> Result<()> {
    let node = PeerRing::new_with_storage(Did::from(0u32), 3, Box::new(MemStorage::new()));
    let did = Did::from(10u32);
    let now_ms = get_epoch_ms();
    node.join_storage_entry(
        now_ms,
        did,
        removes_only_carrier(did, DATA_TOMBSTONE_MAX_LEN, now_ms, "full")?,
        Principal::Local,
    )
    .await?;
    let before = stored(&node, did, now_ms).await?;
    assert_eq!(
        before.as_ref().map(|entry| entry.crdt.tombstones.len()),
        Some(DATA_TOMBSTONE_MAX_LEN)
    );

    assert!(matches!(
        node.join_storage_entry(
            now_ms,
            did,
            removes_only_carrier(did, 1, now_ms, "one-more")?,
            Principal::Local
        )
        .await,
        Err(Error::EntryTombstonesExceedMax { .. })
    ));
    assert_eq!(stored(&node, did, now_ms).await?, before);
    Ok(())
}

/// A writer's remove past the bound is refused and removes nothing; once the held removes are
/// stable, `H + σ` after their dots, they retire and the same remove is applied.
#[tokio::test]
async fn test_a_remove_past_the_bound_is_refused_until_the_held_removes_are_stable() -> Result<()> {
    let node = PeerRing::new_with_storage(Did::from(0u32), 3, Box::new(MemStorage::new()));
    let writer = crate::tests::test_data_did(7);
    let now_ms = get_epoch_ms();
    let did = Did::from(10u32);
    let added = stamped_operation(EntryOperation::Extend, did, &["a"], now_ms, writer)?;
    let horizon_ms = u128::from(EntryKind::Data.max_lifetime_ms());
    let held_at_ms = now_ms - horizon_ms;
    node.operate_storage_entry(now_ms, did, added, writer, Principal::Unbound)
        .await?;
    node.join_storage_entry(
        now_ms,
        did,
        removes_only_carrier(did, DATA_TOMBSTONE_MAX_LEN, held_at_ms, "held")?,
        Principal::Local,
    )
    .await?;
    let before = stored(&node, did, now_ms).await?;

    let remove = |at_ms| stamped_operation(EntryOperation::Tombstone, did, &["a"], at_ms, writer);
    assert!(matches!(
        node.operate_storage_entry(now_ms, did, remove(now_ms)?, writer, Principal::Unbound)
            .await,
        Err(Error::EntryTombstonesExceedMax { .. })
    ));
    assert_eq!(stored(&node, did, now_ms).await?, before);

    let stable_ms = held_at_ms + horizon_ms + TS_OFFSET_TOLERANCE_MS;
    node.operate_storage_entry(
        stable_ms,
        did,
        remove(stable_ms)?,
        writer,
        Principal::Unbound,
    )
    .await?;
    let after = stored(&node, did, stable_ms).await?;
    assert_eq!(after.as_ref().map(|entry| entry.data.len()), Some(0));
    assert_eq!(after.map(|entry| entry.crdt.tombstones.len()), Some(1));
    Ok(())
}

/// A legacy v0.39.0 3-field `EntryCrdt` embedded inside a persisted `(String, Entry)` record
/// decodes losslessly into `Entry`, while a new `Entry` carrying `co_dots` round-trips through the
/// same 3-field wire representation without breaking positional fields after `crdt`.
#[test]
fn test_legacy_persisted_entry_record_decodes_and_co_dots_round_trip() -> Result<()> {
    #[derive(serde::Serialize)]
    struct LegacyEntryCrdt {
        register: Option<EntryVersion>,
        dots: Vec<EntryDot>,
        tombstones: Vec<EntryTombstone>,
    }
    #[derive(serde::Serialize)]
    struct LegacyEntry {
        did: Did,
        data: Vec<Bytes>,
        kind: EntryKind,
        crdt: LegacyEntryCrdt,
        expires_at_ms: Option<u128>,
    }

    let did = Did::from(42u32);
    let writer = Did::from(7u32);
    let key = StorageKey::new(EntryKind::Data, did).to_string();
    let dot = EntryDot {
        version: EntryVersion::new(1_700_000_000_000, did, writer),
        index: 0,
    };
    let elem = Bytes::from_static(b"relay-mail-payload");
    let legacy_record = (key.clone(), LegacyEntry {
        did,
        data: vec![elem.clone()],
        kind: EntryKind::Data,
        crdt: LegacyEntryCrdt {
            register: None,
            dots: vec![dot],
            tombstones: Vec::new(),
        },
        expires_at_ms: Some(1_700_000_060_000),
    });
    let bytes = rings_codec::serialize(&legacy_record).map_err(Error::CodecSerialize)?;
    let (decoded_key, decoded_entry): (String, Entry) =
        rings_codec::deserialize(&bytes).map_err(Error::CodecDeserialize)?;
    assert_eq!(decoded_key, key);
    assert_eq!(decoded_entry.did, did);
    assert_eq!(decoded_entry.data, vec![elem]);
    assert_eq!(decoded_entry.crdt.dots, vec![dot]);
    assert!(decoded_entry.crdt.co_dots.is_empty());
    assert_eq!(decoded_entry.expires_at_ms, Some(1_700_000_060_000));

    let co_dot = EntryDot {
        version: EntryVersion::new(1_700_000_000_001, did, writer),
        index: 65_536,
    };
    let mut with_co_dots = decoded_entry;
    with_co_dots.crdt.co_dots.push((0, co_dot));
    let roundtrip_bytes =
        rings_codec::serialize(&(&key, &with_co_dots)).map_err(Error::CodecSerialize)?;
    let (_, roundtrip_entry): (String, Entry) =
        rings_codec::deserialize(&roundtrip_bytes).map_err(Error::CodecDeserialize)?;
    assert_eq!(roundtrip_entry, with_co_dots);
    assert_eq!(roundtrip_entry.crdt.co_dots[0].1.index, 65_536);
    Ok(())
}

/// An `Overwrite` whose TTL has expired at `now_ms` produces a live carrier with empty `data` and
/// `tombstones`, an unstable `crdt.register`, and its original nonzero `expires_at_ms`; syncing
/// that reset-floor carrier onto a replica succeeds and suppresses older pre-reset values.
#[tokio::test]
async fn test_expired_overwrite_reset_floor_syncs_across_replicas() -> Result<()> {
    let source = PeerRing::new_with_storage(Did::from(1u32), 3, Box::new(MemStorage::new()));
    let target = PeerRing::new_with_storage(Did::from(2u32), 3, Box::new(MemStorage::new()));
    let did = Did::from(99u32);
    let writer_key = crate::tests::test_data_key(7);
    let writer = writer_key.delegator_did();
    let now_ms = get_epoch_ms();

    let initial = stamped_operation(EntryOperation::Extend, did, &["stale"], now_ms, writer)?;
    target
        .operate_storage_entry(now_ms, did, initial, writer, Principal::Unbound)
        .await?;

    let overwrite = crate::tests::sign_data_operation(
        EntryOperation::Overwrite(crate::tests::with_retention(
            Entry::new(did, vec![Bytes::from_static(b"ephemeral")], EntryKind::Data),
            now_ms + 1_000,
        ))
        .stamped(now_ms + 10, writer)?,
        &writer_key,
        now_ms + 10,
    )?;
    source
        .operate_storage_entry(now_ms + 10, did, overwrite, writer, Principal::Unbound)
        .await?;

    let after_expiry_ms = now_ms + 1_001;
    let reset_floor = stored(&source, did, after_expiry_ms)
        .await?
        .ok_or_else(|| Error::InvalidMessage("expected live reset floor".to_string()))?;
    assert!(reset_floor.data.is_empty());
    assert!(reset_floor.crdt.tombstones.is_empty());
    assert!(reset_floor.crdt.register.is_some());
    assert_eq!(reset_floor.expires_at_ms, Some(now_ms + 1_000));

    target
        .join_storage_entry(after_expiry_ms, did, reset_floor, Principal::Slot(0))
        .await?;
    let target_live = stored(&target, did, after_expiry_ms)
        .await?
        .ok_or_else(|| Error::InvalidMessage("expected synced reset floor".to_string()))?;
    assert!(target_live.data.is_empty());
    assert!(target_live.crdt.register.is_some());
    Ok(())
}
