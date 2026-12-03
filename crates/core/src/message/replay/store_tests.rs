//! Unit, pointwise exhaustive, and cross-version golden-canary tests for [`super`] (`R2-06`).

use serde::Serialize;

use super::legacy_e2e_record_key;
use super::receiver_record;
use super::record_key;
use super::record_key_max_bytes;
use super::restore;
use super::restore_with_retired;
use super::sender_record;
use super::Defect;
use super::LegacyE2eStreamKey;
use super::RelayCustody;
use super::ReplayRecord;
use super::ReplayStore;
use super::ReplayTable;
use super::ReplayTables;
use super::RestoreFailure;
use super::SenderLease;
use super::StreamCharge;
use super::PERSISTED_REPLAY_STREAM_CAPACITY;
use super::RECEIVER_STREAM_MAX_BYTES;
use super::RELAY_CUSTODY_CAPACITY;
use super::RELAY_DELIVERY_MAX_BYTES;
use super::SENDER_STREAM_MAX_BYTES;
use super::SEQUENCE_STATE_MAX_BYTES;
use super::STREAM_CHARGE_MAX_BYTES;
use super::STREAM_KEY_MAX_BYTES;
use super::TRANSACTION_REPLAY_RECORD_MAX_BYTES;
use super::TRANSACTION_REPLAY_STORE_MAX_BYTES;
use super::TRANSACTION_REPLAY_STORE_MAX_RECORDS;
use super::TRANSACTION_REPLAY_STREAM_CAPACITY;
use super::U64_MAX_BYTES;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::fair_admission::Principal;
use crate::message::replay::RelayDelivery;
use crate::message::replay::SequenceState;
use crate::message::replay::StreamKey;
use crate::message::replay::TransactionDigest;
use crate::message::replay::TRANSACTION_REPLAY_WINDOW;
use crate::message::MessageCategory;
use crate::storage::ScannedRecord;
use crate::storage::UndecodableRecord;

/// Length of the canonical encoding of `value`.
fn encoded_len<T: serde::Serialize>(value: &T) -> Result<usize> {
    rings_codec::serialize(value)
        .map(|bytes| bytes.len())
        .map_err(Error::CodecSerialize)
}

/// A charge whose every field encodes at its maximal length.
fn charge() -> StreamCharge {
    StreamCharge {
        introducer: Principal::Slot(u16::MAX),
        spent_at_ms: u128::MAX,
    }
}

/// A stream key whose every field encodes at its maximal length.
fn maximal_key(origin: u32) -> StreamKey {
    StreamKey::new(
        u32::MAX,
        Did::from(origin),
        Did::from(0_u32),
        MessageCategory::Application,
    )
}

/// A window whose every slot is occupied at the largest sequence.
fn full_window() -> SequenceState {
    SequenceState {
        high: u64::MAX,
        accepted: [Some(TransactionDigest::new([0xff; 32])); TRANSACTION_REPLAY_WINDOW],
    }
}

/// A custody of `RELAY_CUSTODY_CAPACITY` deliveries, each at its maximal encoding.
fn full_custody() -> RelayCustody {
    (0..RELAY_CUSTODY_CAPACITY)
        .map(|slot| RelayDelivery {
            sequence: u64::MAX - u64::try_from(slot).unwrap_or_default(),
            digest: TransactionDigest::new([0xff; 32]),
            spent_at_ms: u128::MAX,
        })
        .collect()
}

/// The record and key bounds are exact at their maxima.
#[test]
fn test_record_bounds_are_exact_at_their_maxima() -> Result<()> {
    let key = maximal_key(u32::MAX);
    assert_eq!(encoded_len(&key)?, STREAM_KEY_MAX_BYTES);
    assert_eq!(encoded_len(&u64::MAX)?, U64_MAX_BYTES);
    assert_eq!(encoded_len(&full_window())?, SEQUENCE_STATE_MAX_BYTES);
    assert_eq!(encoded_len(&charge())?, STREAM_CHARGE_MAX_BYTES);
    let delivery = full_custody()
        .first()
        .copied()
        .ok_or(Error::InvalidCapacity)?;
    assert_eq!(encoded_len(&delivery)?, RELAY_DELIVERY_MAX_BYTES);

    let (sender_key, sender) = sender_record(&key, u64::MAX)?;
    let (receiver_key, receiver) =
        receiver_record(&key, &full_window(), &full_custody(), &charge())?;
    assert_eq!(sender.0.len(), SENDER_STREAM_MAX_BYTES);
    assert_eq!(receiver.0.len(), RECEIVER_STREAM_MAX_BYTES);
    assert_eq!(encoded_len(&receiver)?, TRANSACTION_REPLAY_RECORD_MAX_BYTES);
    assert_eq!(sender_key.len(), record_key_max_bytes(ReplayTable::Sender));
    assert_eq!(
        receiver_key.len(),
        record_key_max_bytes(ReplayTable::Receiver)
    );
    // A full store of maximal pairs, one of which holds the whole custody of the store,
    // reaches the store bound exactly (the bounded custody law).
    let (_, unheld) = receiver_record(&key, &full_window(), &RelayCustody::new(), &charge())?;
    let unheld_pair = encoded_len(&(&receiver_key, unheld))?;
    let pair = encoded_len(&(&sender_key, sender))? + unheld_pair;
    let held = encoded_len(&(&receiver_key, receiver))? - unheld_pair;
    assert_eq!(
        pair * PERSISTED_REPLAY_STREAM_CAPACITY + held,
        TRANSACTION_REPLAY_STORE_MAX_BYTES
    );
    // Persistent backing-store envelope preserves the pre-v7 16,384-pair (`32,768` record) ceiling.
    assert_eq!(TRANSACTION_REPLAY_RECORD_MAX_BYTES, 5_089);
    assert_eq!(TRANSACTION_REPLAY_STORE_MAX_RECORDS, 32_768);
    assert_eq!(TRANSACTION_REPLAY_STORE_MAX_BYTES, 28_692_288);
    Ok(())
}

/// Every record scanned as filed under its own key, as a storage whose records always
/// decode returns them.
fn decoded(records: Vec<(String, ReplayRecord)>) -> Vec<ScannedRecord<ReplayRecord>> {
    records.into_iter().map(filed).collect()
}

/// One record scanned as filed under its own key.
fn filed((key, value): (String, ReplayRecord)) -> ScannedRecord<ReplayRecord> {
    ScannedRecord::Filed { key, value }
}

/// One record scanned as undecodable, filed under `name`.
fn undecodable(name: String) -> ScannedRecord<ReplayRecord> {
    ScannedRecord::Undecodable(UndecodableRecord { name })
}

/// The record naming of a storage that files records by their key.
fn by_key(key: &str) -> String {
    key.to_owned()
}

/// The record naming of a storage that files records under a digest of their key, as the
/// native file store does.
fn by_digest(key: &str) -> String {
    format!("digest:{key}")
}

/// Restore inverts the record writes.
#[test]
fn test_restore_inverts_the_record_writes() -> Result<()> {
    let key = maximal_key(1);
    let window = full_window();
    let records = decoded(vec![
        sender_record(&key, 7)?,
        receiver_record(&key, &window, &RelayCustody::new(), &charge())?,
    ]);
    let restored = restore(records, by_key);
    let mut expected = ReplayTables::default();
    expected.sender.insert(key, SenderLease::restored(7));
    expected.receiver.insert(key, window);
    expected.charges.insert(key, charge());
    expected.spent.insert((charge().spent_at_ms, key));
    assert_eq!(restored.tables, expected);
    assert!(restored.unrestorable.is_empty());
    Ok(())
}

/// Fail closed per stream: a record decoding as no stream and one holding an invalid window
/// each mark only their own slot unrestorable, under the name of their storage key, and
/// restore no stream; the other streams restore unchanged.
#[test]
fn test_restore_fails_closed_only_on_the_slots_of_bad_records() -> Result<()> {
    let intact = maximal_key(9);
    let garbage = record_key(ReplayTable::Receiver, &maximal_key(3))?;
    let mut invalid = full_window();
    invalid.accepted = [None; TRANSACTION_REPLAY_WINDOW];
    let (invalid_slot, invalid_record) =
        receiver_record(&maximal_key(4), &invalid, &RelayCustody::new(), &charge())?;
    let records = decoded(vec![
        sender_record(&intact, 3)?,
        (garbage.clone(), ReplayRecord(vec![0xff; 3])),
        (invalid_slot.clone(), invalid_record),
    ]);

    let restored = restore(records, by_digest);
    let expected = [
        (by_digest(&garbage), RestoreFailure::Defective {
            key: garbage.clone(),
            defect: Defect::NotAStream,
        }),
        (by_digest(&invalid_slot), RestoreFailure::Defective {
            key: invalid_slot.clone(),
            defect: Defect::InvalidWindow,
        }),
    ];
    assert_eq!(
        restored.unrestorable,
        expected
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>()
    );
    let mut tables = ReplayTables::default();
    tables.sender.insert(intact, SenderLease::restored(3));
    assert_eq!(restored.tables, tables);
    Ok(())
}

/// A record the storage cannot decode joins `U` under the storage's name, and the lookup
/// finds exactly the stream whose record key the storage files under that name.
#[test]
fn test_an_undecodable_record_fails_closed_the_stream_it_is_filed_as() -> Result<()> {
    let torn = maximal_key(1);
    let torn_slot = record_key(ReplayTable::Receiver, &torn)?;
    let records = vec![
        undecodable(by_digest(&torn_slot)),
        filed(sender_record(&torn, 5)?),
    ];

    let restored = restore(records, by_digest);
    assert_eq!(
        restored.unrestorable.get(&by_digest(&torn_slot)),
        Some(&RestoreFailure::Undecodable)
    );
    assert_eq!(
        restored.unavailable_record(ReplayTable::Receiver, &torn, by_digest)?,
        Some(by_digest(&torn_slot))
    );
    // The same stream's sender record restored: tables are separate slots.
    assert_eq!(
        restored.unavailable_record(ReplayTable::Sender, &torn, by_digest)?,
        None
    );
    assert_eq!(
        restored.unavailable_record(ReplayTable::Receiver, &maximal_key(2), by_digest)?,
        None
    );
    Ok(())
}

/// The state one stream's record is in, for the exhaustive pointwise check.
#[derive(Clone, Copy, Debug)]
enum RecordState {
    /// A valid record of the stream, under its own key.
    Intact,
    /// Bytes that decode as no stream.
    NotAStream,
    /// A receiver window that violates its invariant.
    InvalidWindow,
    /// A record the storage cannot decode.
    Undecodable,
}

/// Every state a record can be in.
const RECORD_STATES: [RecordState; 4] = [
    RecordState::Intact,
    RecordState::NotAStream,
    RecordState::InvalidWindow,
    RecordState::Undecodable,
];

/// The record of `stream` in a table: a sender record (its last sequence) or a receiver
/// record (a full window), as `(storage key, record)`.
fn table_record(table: ReplayTable, stream: &StreamKey) -> Result<(String, ReplayRecord)> {
    match table {
        ReplayTable::Sender => sender_record(stream, 7),
        ReplayTable::Receiver => {
            receiver_record(stream, &full_window(), &RelayCustody::new(), &charge())
        }
    }
}

/// The scanned record of `stream` in `table` and `state`, and the entry of `U` it must
/// produce (none for an intact record).
fn record_in(
    table: ReplayTable,
    stream: &StreamKey,
    state: RecordState,
) -> Result<(ScannedRecord<ReplayRecord>, Option<RestoreFailure>)> {
    let own = record_key(table, stream)?;
    let defective = |defect| RestoreFailure::Defective {
        key: own.clone(),
        defect,
    };
    Ok(match state {
        RecordState::Intact => (filed(table_record(table, stream)?), None),
        RecordState::NotAStream => (
            filed((own.clone(), ReplayRecord(vec![0xff; 3]))),
            Some(defective(Defect::NotAStream)),
        ),
        RecordState::InvalidWindow => {
            let mut invalid = full_window();
            invalid.accepted = [None; TRANSACTION_REPLAY_WINDOW];
            let (_, record) = receiver_record(stream, &invalid, &RelayCustody::new(), &charge())?;
            (
                filed((own.clone(), record)),
                Some(defective(Defect::InvalidWindow)),
            )
        }
        RecordState::Undecodable => (
            undecodable(by_digest(&own)),
            Some(RestoreFailure::Undecodable),
        ),
    })
}

/// The fail-closed-per-stream law, checked exhaustively over three streams, each holding one
/// record in either table, in every state (8 choices each, 512 stores): the tables are
/// exactly those of the intact records alone, and `U` holds exactly the bad records, each
/// under its own name with its own failure, whatever the other streams' records.
#[test]
fn test_restore_is_pointwise_over_every_store_of_three_streams() -> Result<()> {
    let keys = [maximal_key(1), maximal_key(2), maximal_key(3)];
    let choices = [ReplayTable::Sender, ReplayTable::Receiver]
        .into_iter()
        .flat_map(|table| RECORD_STATES.into_iter().map(move |state| (table, state)))
        .collect::<Vec<_>>();
    for first in choices.iter() {
        for second in choices.iter() {
            for third in choices.iter() {
                let store = [*first, *second, *third];
                let mut records = Vec::new();
                let mut intact = Vec::new();
                let mut expected = std::collections::BTreeMap::new();
                for (index, (table, state)) in store.into_iter().enumerate() {
                    let stream = &keys[index];
                    let (record, failure) = record_in(table, stream, state)?;
                    match failure {
                        None => intact.push(record.clone()),
                        Some(failure) => {
                            expected.insert(by_digest(&record_key(table, stream)?), failure);
                        }
                    }
                    records.push(record);
                }
                let restored = restore(records, by_digest);
                assert_eq!(
                    restored.tables,
                    restore(intact, by_digest).tables,
                    "{store:?}"
                );
                assert_eq!(restored.unrestorable, expected, "{store:?}");
            }
        }
    }
    Ok(())
}

/// Bounded slots: each unrestorable record holds a slot of both tables, so a table admits a
/// new stream only while its streams and `|U|` stay below the table bound.
#[test]
fn test_unrestorable_records_count_against_both_table_bounds() -> Result<()> {
    let mut store = ReplayStore::default();
    let capacity = u32::try_from(TRANSACTION_REPLAY_STREAM_CAPACITY)
        .map_err(|_| Error::TransactionReplayStateInvalid)?;
    for origin in 0..capacity - 1 {
        store
            .tables
            .sender
            .insert(maximal_key(origin), SenderLease::restored(0));
    }
    assert!(store.admits_new_stream(ReplayTable::Sender).is_ok());
    assert!(store.admits_new_stream(ReplayTable::Receiver).is_ok());

    store
        .unrestorable
        .insert("torn".to_owned(), RestoreFailure::Undecodable);
    assert!(store.admits_new_stream(ReplayTable::Sender).is_err());
    assert!(store.admits_new_stream(ReplayTable::Receiver).is_ok());
    Ok(())
}

#[test]
fn test_restore_quarantines_stream_record_filed_under_mismatched_key() -> Result<()> {
    let stream_one = maximal_key(1);
    let stream_two = maximal_key(2);
    let (_own_key, record_one) = sender_record(&stream_one, 7)?;
    let wrong_key = record_key(ReplayTable::Sender, &stream_two)?;
    let scanned = vec![ScannedRecord::Filed {
        key: wrong_key.clone(),
        value: record_one,
    }];
    let restored = restore(scanned, by_digest);
    assert!(restored.tables.sender.is_empty());
    assert_eq!(
        restored.unrestorable.get(&by_digest(&wrong_key)),
        Some(&RestoreFailure::Defective {
            key: wrong_key,
            defect: Defect::KeyMismatch,
        })
    );
    Ok(())
}

/// Cross-version canary (`R2-06`):
/// 1. Pre-`v7` 4-variant `MessageCategory` records (`DhtControl = 0`, `Storage = 1`, `Application = 3`)
///    encode to the **exact** same storage keys and record bytes as `v7` `StreamKey` and restore
///    100% intact across an in-place upgrade.
/// 2. Pre-`v7` `E2e = 2` records retire cleanly on restore: they neither alias `Application` nor
///    enter `unrestorable` (`|U| == 0`), while key-mismatched `E2e = 2` records still fail closed!
#[test]
fn test_pre_v7_persisted_category_application_restores_and_legacy_e2e_retires() -> Result<()> {
    #[derive(Clone, Copy, Serialize)]
    enum PreV7Category {
        DhtControl,
        Storage,
        E2e,
        Application,
    }
    #[derive(Clone, Copy, Serialize)]
    struct PreV7StreamKey {
        network_id: u32,
        #[serde(with = "crate::message::replay::persisted_did")]
        origin_account: Did,
        #[serde(with = "crate::message::replay::persisted_did")]
        destination: Did,
        class: PreV7Category,
    }
    #[derive(Serialize)]
    enum PreV7StoredStream<'a> {
        Sender {
            key: PreV7StreamKey,
            leased: u64,
        },
        Receiver {
            key: PreV7StreamKey,
            state: &'a SequenceState,
            custody: &'a RelayCustody,
            charge: &'a StreamCharge,
        },
    }

    let origin = Did::from(42_u32);
    let dest = Did::from(99_u32);
    for (old_class, new_class) in [
        (PreV7Category::DhtControl, MessageCategory::DhtControl),
        (PreV7Category::Storage, MessageCategory::Storage),
        (PreV7Category::Application, MessageCategory::Application),
    ] {
        let old_key = PreV7StreamKey {
            network_id: 1,
            origin_account: origin,
            destination: dest,
            class: old_class,
        };
        let new_key = StreamKey::new(1, origin, dest, new_class);
        assert_eq!(
            rings_codec::serialize(&old_key).map_err(Error::CodecSerialize)?,
            rings_codec::serialize(&new_key).map_err(Error::CodecSerialize)?,
            "persisted StreamKey wire encoding drifted for {new_class:?}"
        );
    }

    let app_old = PreV7StreamKey {
        network_id: 1,
        origin_account: origin,
        destination: dest,
        class: PreV7Category::Application,
    };
    let app_new = StreamKey::new(1, origin, dest, MessageCategory::Application);
    let app_storage_key = record_key(ReplayTable::Sender, &app_new)?;
    let app_bytes = rings_codec::serialize(&PreV7StoredStream::Sender {
        key: app_old,
        leased: 55,
    })
    .map_err(Error::CodecSerialize)?;

    let e2e_old = PreV7StreamKey {
        network_id: 1,
        origin_account: origin,
        destination: dest,
        class: PreV7Category::E2e,
    };
    let e2e_mirror = LegacyE2eStreamKey {
        network_id: 1,
        origin_account: origin,
        destination: dest,
        class_tag: 2,
    };
    let e2e_sender_key = legacy_e2e_record_key(ReplayTable::Sender, &e2e_mirror)?;
    let e2e_sender_bytes = rings_codec::serialize(&PreV7StoredStream::Sender {
        key: e2e_old,
        leased: 999,
    })
    .map_err(Error::CodecSerialize)?;
    let window = full_window();
    let chg = charge();
    let e2e_recv_key = legacy_e2e_record_key(ReplayTable::Receiver, &e2e_mirror)?;
    let e2e_recv_bytes = rings_codec::serialize(&PreV7StoredStream::Receiver {
        key: e2e_old,
        state: &window,
        custody: &RelayCustody::new(),
        charge: &chg,
    })
    .map_err(Error::CodecSerialize)?;

    let (restored, retired_keys) = restore_with_retired(
        decoded(vec![
            (app_storage_key.clone(), ReplayRecord(app_bytes.clone())),
            (
                e2e_sender_key.clone(),
                ReplayRecord(e2e_sender_bytes.clone()),
            ),
            (e2e_recv_key.clone(), ReplayRecord(e2e_recv_bytes.clone())),
        ]),
        by_digest,
    );
    assert!(restored.unrestorable.is_empty());
    assert_eq!(restored.tables.sender.len(), 1);
    assert_eq!(
        restored.tables.sender.get(&app_new),
        Some(&SenderLease::restored(55))
    );
    assert!(restored.tables.receiver.is_empty());
    assert_eq!(retired_keys, vec![
        e2e_sender_key.clone(),
        e2e_recv_key.clone()
    ]);
    assert_eq!(TRANSACTION_REPLAY_STORE_MAX_RECORDS, 32_768);

    // Tampered key filing on a legacy E2e record STILL fails closed into `unrestorable`!
    let mismatched = restore(
        vec![ScannedRecord::Filed {
            key: record_key(ReplayTable::Sender, &app_new)?,
            value: ReplayRecord(e2e_sender_bytes.clone()),
        }],
        by_digest,
    );
    assert_eq!(mismatched.unrestorable.len(), 1);

    // End-to-end backing-store deletion check via `TransactionReplay::reserve`.
    #[cfg(not(target_family = "wasm"))]
    {
        struct TrackRemovals(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
        #[async_trait::async_trait]
        impl crate::message::replay::test_storage::StorageHooks for TrackRemovals {
            async fn before_remove(&self, key: &str) -> Result<()> {
                self.0.lock().unwrap().push(key.to_owned());
                Ok(())
            }
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            use crate::storage::KvStorageInterface;
            let removed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let backing = crate::message::replay::test_storage::Hooked::new(TrackRemovals(
                std::sync::Arc::clone(&removed),
            ));
            backing
                .put(&app_storage_key, &ReplayRecord(app_bytes))
                .await?;
            backing
                .put(&e2e_sender_key, &ReplayRecord(e2e_sender_bytes))
                .await?;
            backing
                .put(&e2e_recv_key, &ReplayRecord(e2e_recv_bytes))
                .await?;
            assert_eq!(backing.count().await?, 3);

            let replay = crate::message::replay::TransactionReplay::new_shared(Box::new(backing));
            let range = replay.reserve(app_new, std::num::NonZeroU64::MIN).await?;
            assert_eq!(*range.start(), 56);
            // Both retired legacy E2e rows were physically removed from the backing store!
            assert_eq!(*removed.lock().unwrap(), vec![e2e_recv_key, e2e_sender_key]);
            Ok::<(), Error>(())
        })?;
    }
    Ok(())
}
