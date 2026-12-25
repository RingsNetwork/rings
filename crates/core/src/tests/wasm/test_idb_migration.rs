//! Browser regression test ensuring a legacy pre-#874 `Entry` row with bare-dot tombstones is
//! retired cleanly by the disposable IndexedDB entry store instead of poisoning subsequent scans.

use serde::Deserialize;
use serde::Serialize;
use wasm_bindgen_test::wasm_bindgen_test;

use crate::dht::entry::Entry;
use crate::dht::entry::EntryDot;
use crate::dht::entry::EntryKind;
use crate::dht::entry::EntryVersion;
use crate::dht::Did;
use crate::message::Encoded;
use crate::storage::idb::IdbStorage;
use crate::storage::KvStorageInterface;

/// The shape of `EntryCrdt` before #874: tombstones were bare dots.
#[derive(Serialize, Deserialize)]
struct LegacyEntryCrdt {
    /// The reset register.
    register: Option<EntryVersion>,
    /// The element dots.
    dots: Vec<EntryDot>,
    /// The removes, as bare dots.
    tombstones: Vec<EntryDot>,
}

/// The shape of `Entry` before #874.
#[derive(Serialize, Deserialize)]
struct LegacyEntry {
    /// The ring key.
    did: Did,
    /// The payloads, as base58-check text (before #926).
    data: Vec<Encoded>,
    /// The kind.
    kind: EntryKind,
    /// The CRDT metadata of the old shape.
    crdt: LegacyEntryCrdt,
    /// The retention bound.
    expires_at_ms: Option<u128>,
}

/// The cutover premise: a carrier stored with a tombstone of the old shape does not decode as the
/// current `Entry`, and the disposable entry store retires it on read instead of failing scans.
#[wasm_bindgen_test]
async fn test_legacy_tombstone_entry_row_is_retired_by_the_entry_store() {
    let instance = IdbStorage::new_with_cap_and_name(4, &uuid::Uuid::new_v4().to_string())
        .await
        .unwrap();
    let dot = EntryDot {
        version: EntryVersion::new(1_790_000_000_000, Did::from(1u32), Did::from(2u32)),
        index: 0,
    };
    let legacy = LegacyEntry {
        did: Did::from(10u32),
        data: vec![],
        kind: EntryKind::Data,
        crdt: LegacyEntryCrdt {
            register: None,
            dots: vec![],
            tombstones: vec![dot],
        },
        expires_at_ms: Some(1_790_000_600_000),
    };
    instance.put("legacy", &legacy).await.unwrap();

    let scanned: Vec<(String, Entry)> = instance.get_all().await.unwrap();
    assert!(scanned.is_empty());
    assert_eq!(
        <IdbStorage as KvStorageInterface<Entry>>::count(&instance)
            .await
            .unwrap(),
        0
    );
}
