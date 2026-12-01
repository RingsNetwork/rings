//! End-to-end and adversarial boundary tests for Rateless IBLT (`RIBLT`) anti-entropy
//! reconciliation across `ReconcileScope::AffineStorage` and `ReconcileScope::RelayChain` (#1381).

use bytes::Bytes;
use serde::Serialize;

use crate::algebra::riblt::MAX_RIBLT_TOTAL_SYMBOLS;
use crate::algebra::CodedSymbol;
use crate::algebra::ReconcileItem;
use crate::algebra::SetFingerprint;
use crate::delegation::DelegateeKey;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryKind;
use crate::dht::Chord;
use crate::dht::Did;
use crate::dht::StorageKey;
use crate::dht::StorageSyncTarget;
use crate::ecc::tests::gen_ordered_keys;
use crate::ecc::SecretKey;
use crate::error::Result;
use crate::message::EntryReconcileRequest;
use crate::message::EntryReconcileSketch;
use crate::message::EntrySync;
use crate::message::EntrySyncReport;
use crate::message::Message;
use crate::message::ReconcileContinuation;
use crate::message::ReconcilePayload;
use crate::message::ReconcileScope;
use crate::message::MAX_RECONCILE_FALLBACK_ITEMS;
use crate::storage::MemStorage;
use crate::swarm::application::ApplicationData;
use crate::swarm::SwarmBuilder;
use crate::tests::activity::swarms_quiescent;
use crate::tests::default::fixture_origin_quota;
use crate::tests::default::prepare_node;
use crate::tests::default::wait_for_msgs;
use crate::tests::default::wait_until_result;
use crate::tests::default::Node;
use crate::tests::default::TEST_DHT_FINGER_TABLE_SIZE;
use crate::tests::default::TEST_TRAVERSAL_SERVERS;
use crate::tests::live_entry;
use crate::tests::manually_establish_connection;

fn build_vnode_node(key: &SecretKey, redundancy: u16, virtual_nodes: u16) -> Result<Node> {
    let delegatee_key = DelegateeKey::new_with_seckey(key)?;
    let builder = SwarmBuilder::new(
        crate::tests::TEST_NETWORK_ID,
        crate::tests::test_transport(TEST_TRAVERSAL_SERVERS),
        Box::new(MemStorage::new()),
        delegatee_key,
    )
    .dht_finger_table_size(TEST_DHT_FINGER_TABLE_SIZE)
    .dht_storage_redundancy(redundancy)
    .dht_virtual_nodes(virtual_nodes)
    .replay_storage(crate::tests::volatile_replay_storage())
    .relay_storage(crate::tests::volatile_relay_storage())
    .relay_replication(crate::tests::ungated_relay_replication())
    .origin_quota(fixture_origin_quota()?);
    Ok(Node::build(builder))
}

fn shared_affine_placements(
    node_a: &Node,
    node_b: &Node,
    did: Did,
    redundancy: u16,
) -> Result<(Vec<Did>, Vec<Did>)> {
    let placements = did.rotate_affine(redundancy)?;
    let a_owns = placements
        .iter()
        .copied()
        .filter(|&p| {
            matches!(
                node_a.dht().storage_sync_target(p),
                Ok(StorageSyncTarget::Local)
            )
        })
        .collect();
    let b_owns = placements
        .iter()
        .copied()
        .filter(|&p| {
            matches!(
                node_b.dht().storage_sync_target(p),
                Ok(StorageSyncTarget::Local)
            )
        })
        .collect();
    Ok((a_owns, b_owns))
}

async fn seed_shared_entries(
    node_a: &Node,
    node_b: &Node,
    redundancy: u16,
    prefix: &str,
    start_idx: u32,
    target_count: usize,
    seed_on_b: bool,
) -> Result<Vec<Did>> {
    let mut b_placements = Vec::new();
    let mut seeded = 0_usize;
    for idx in start_idx..(start_idx + 8_192) {
        if seeded >= target_count {
            break;
        }
        let did = Entry::gen_did(&format!("{prefix}-{idx}"))?;
        let entry = live_entry(
            did,
            vec![Bytes::from(vec![u8::try_from(idx % 251).unwrap_or(1); 64])],
            EntryKind::Data,
        );
        let (a_owns, b_owns) = shared_affine_placements(node_a, node_b, did, redundancy)?;
        if a_owns.is_empty() || b_owns.is_empty() {
            continue;
        }
        for p in a_owns {
            node_a
                .dht()
                .storage
                .put(&StorageKey::new(EntryKind::Data, p).to_string(), &entry)
                .await?;
        }
        if seed_on_b {
            for &p in &b_owns {
                node_b
                    .dht()
                    .storage
                    .put(&StorageKey::new(EntryKind::Data, p).to_string(), &entry)
                    .await?;
            }
        }
        b_placements.extend(b_owns);
        seeded += 1;
    }
    assert_eq!(seeded, target_count);
    Ok(b_placements)
}

/// Law (Zero-Difference Silence & Multi-Round Rateless Affine Repair):
/// 1. Converged virtual-node replicas exchange one `EntrySync::ReconcileSketch` and emit **zero**
///    `EntrySyncReport::ReconcileRequest` or `EntrySync::Push` frames.
/// 2. Adding 12 divergent entries on node A (`|Δ| > INITIAL_RECONCILE_SYMBOLS = 4`) streams
///    multi-round rateless symbols and copies **only** the missing placements to node B.
#[tokio::test]
async fn test_affine_storage_reconcile_skips_copies_when_converged_and_streams_delta() -> Result<()>
{
    let k1 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000011")?;
    let k2 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000022")?;
    let redundancy = 4_u16;
    let node_a = build_vnode_node(&k1, redundancy, 8)?;
    let node_b = build_vnode_node(&k2, redundancy, 8)?;

    manually_establish_connection(&node_a.swarm, &node_b.swarm).await;
    wait_for_msgs([&node_a, &node_b]).await;
    node_a.dht().admit_connected(node_b.did(), None)?;
    node_b.dht().admit_connected(node_a.did(), None)?;
    node_a.dht().notify(node_b.did())?;
    node_b.dht().notify(node_a.did())?;

    let _ = seed_shared_entries(&node_a, &node_b, redundancy, "riblt-shared", 0, 16, true).await?;
    while node_a.try_listen_once().await.is_some() {}
    while node_b.try_listen_once().await.is_some() {}

    node_a.swarm.stabilizer().repair_storage().await?;
    wait_until_result("converged repair quiescent", || {
        Ok(swarms_quiescent([
            node_a.swarm.as_ref(),
            node_b.swarm.as_ref(),
        ]))
    })
    .await?;

    let (mut sketches_seen, mut sync_copies_seen) = (0_usize, 0_usize);
    while let Some(payload) = node_b.try_listen_once().await {
        match payload.transaction.data::<Message>()? {
            Message::EntrySync(EntrySync::ReconcileSketch(s))
                if s.scope == ReconcileScope::AffineStorage =>
            {
                sketches_seen += 1;
            }
            Message::EntrySync(EntrySync::Push(_)) => sync_copies_seen += 1,
            _ => {}
        }
    }
    let mut requests_seen_at_a = 0_usize;
    while let Some(payload) = node_a.try_listen_once().await {
        if matches!(
            payload.transaction.data::<Message>()?,
            Message::EntrySyncReport(EntrySyncReport::ReconcileRequest(_))
        ) {
            requests_seen_at_a += 1;
        }
    }
    assert_eq!(sketches_seen, 1);
    assert_eq!(requests_seen_at_a, 0);
    assert_eq!(sync_copies_seen, 0);

    let expected_on_b =
        seed_shared_entries(&node_a, &node_b, redundancy, "riblt-delta", 100, 12, false).await?;

    node_a.swarm.stabilizer().repair_storage().await?;
    wait_until_result("delta repair quiescent", || {
        Ok(swarms_quiescent([
            node_a.swarm.as_ref(),
            node_b.swarm.as_ref(),
        ]))
    })
    .await?;

    let mut copied_entries_count = 0_usize;
    while let Some(payload) = node_b.try_listen_once().await {
        if let Message::EntrySync(EntrySync::Push(sync)) = payload.transaction.data::<Message>()? {
            copied_entries_count += sync.data.len();
        }
    }
    for &b_placement in &expected_on_b {
        let key_str = StorageKey::new(EntryKind::Data, b_placement).to_string();
        assert!(node_b.dht().storage.get(&key_str).await?.is_some());
    }
    assert_eq!(copied_entries_count, expected_on_b.len());

    node_a.swarm.close().await?;
    node_b.swarm.close().await?;
    Ok(())
}

/// Multi-carrier `RelayChain` reconciliation repairs >4 missing offline relay inboxes across
/// chain neighbours using multi-round rateless RIBLT streaming.
#[tokio::test]
async fn test_relay_chain_riblt_repairs_multi_carrier_divergence() -> Result<()> {
    let keys = gen_ordered_keys::<16>();
    let holder_a = prepare_node(keys[0].clone()).await;
    let holder_b = prepare_node(keys[8].clone()).await;

    manually_establish_connection(&holder_a.swarm, &holder_b.swarm).await;
    wait_for_msgs([&holder_a, &holder_b]).await;
    holder_a.dht().admit_connected(holder_b.did(), None)?;
    holder_b.dht().admit_connected(holder_a.did(), None)?;
    holder_a.dht().notify(holder_b.did())?;
    holder_b.dht().notify(holder_a.did())?;
    holder_a.swarm.stabilizer().correct_stabilize().await?;
    holder_b.swarm.stabilizer().correct_stabilize().await?;
    wait_for_msgs([&holder_a, &holder_b]).await;

    let mut inbox_keys = Vec::new();
    for offline_key in &keys[1..8] {
        let offline_did = offline_key.address().into();
        inbox_keys.push(StorageKey::inbox_of(offline_did).to_string());
        holder_a
            .swarm
            .send_message(ApplicationData::custom(b"riblt-chain-mail"), offline_did)
            .await?;
    }
    wait_for_msgs([&holder_a, &holder_b]).await;

    let dht_b = holder_b.dht();
    let relay_store_b = dht_b
        .relay_storage
        .as_ref()
        .expect("holder_b has relay storage");
    relay_store_b.clear().await?;
    assert_eq!(relay_store_b.count().await?, 0);

    holder_a.swarm.stabilizer().repair_relay_chain().await?;
    wait_for_msgs([&holder_a, &holder_b]).await;

    for key in &inbox_keys {
        assert!(
            relay_store_b.get(key).await?.is_some(),
            "holder_b failed to recover relay carrier {key} via RIBLT chain repair"
        );
    }

    holder_a.swarm.close().await?;
    holder_b.swarm.close().await?;
    Ok(())
}

/// Law (Fallback Cursor Pagination Completeness): when `|Δ| > MAX_RECONCILE_FALLBACK_ITEMS` (512),
/// fallback reconciliation pages strictly forward via `after: Option<Did>` until every placement
/// beyond the 512-item window is recovered in a single repair pass without tail starvation.
#[tokio::test]
async fn test_fallback_items_cursor_pagination_recovers_beyond_single_page() -> Result<()> {
    let k1 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000011")?;
    let k2 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000022")?;
    let redundancy = 4_u16;
    let node_a = build_vnode_node(&k1, redundancy, 8)?;
    let node_b = build_vnode_node(&k2, redundancy, 8)?;
    node_a.dht().admit_connected(node_b.did(), None)?;
    node_b.dht().admit_connected(node_a.did(), None)?;

    let expected_on_b = seed_shared_entries(
        &node_a,
        &node_b,
        redundancy,
        "riblt-paged-fallback",
        0,
        560,
        false,
    )
    .await?;
    assert!(
        expected_on_b.len() > MAX_RECONCILE_FALLBACK_ITEMS,
        "test requires >512 shared B placements, got {}",
        expected_on_b.len()
    );

    let now_ms = 1_700_000_000_000_u128;
    let connected = std::collections::BTreeSet::from([node_b.did()]);
    let (_, mut offers) = node_a
        .dht()
        .plan_storage_republish(redundancy, &connected, now_ms)
        .await?;
    let a_items = offers.remove(&node_b.did()).unwrap_or_default();
    let mut current_sketch = Some(crate::dht::build_initial_reconcile_sketch(
        ReconcileScope::AffineStorage,
        a_items,
    ));

    let mut total_wanted = std::collections::BTreeSet::new();
    let mut rounds = 0_usize;
    while let Some(sketch) = current_sketch.take() {
        rounds += 1;
        assert!(rounds <= 8, "reconciliation exceeded bounded round budget");
        let Some(req) = node_b
            .dht()
            .ingest_reconcile_sketch(node_a.did(), &sketch, redundancy, now_ms)
            .await?
        else {
            break;
        };
        total_wanted.extend(req.wanted_keys.iter().copied());
        let (_copies, next_sketch) = node_a
            .dht()
            .answer_reconcile_request(node_b.did(), &req, redundancy, now_ms)
            .await?;
        current_sketch = next_sketch;
    }

    let expected_set: std::collections::BTreeSet<Did> = expected_on_b.into_iter().collect();
    assert_eq!(total_wanted, expected_set);

    node_a.swarm.close().await?;
    node_b.swarm.close().await?;
    Ok(())
}

/// Wire DoS defense: out-of-range `start_index` / `next_index` (`>= MAX_RIBLT_TOTAL_SYMBOLS`) and
/// non-ascending `FallbackItems` pages are rejected during deserialization.
#[test]
fn test_reconcile_wire_bounds_reject_adversarial_indices_and_unsorted_fallback() -> Result<()> {
    #[derive(Serialize)]
    enum RawContinuation {
        Complete,
        MoreSymbols { next_index: u32, count: u16 },
    }
    #[derive(Serialize)]
    struct RawRequest {
        scope: ReconcileScope,
        target_fingerprint: SetFingerprint,
        wanted_keys: Vec<Did>,
        continuation: RawContinuation,
    }

    for bad_next in [MAX_RIBLT_TOTAL_SYMBOLS as u32, u32::MAX] {
        let raw = rings_codec::serialize(&RawRequest {
            scope: ReconcileScope::RelayChain,
            target_fingerprint: SetFingerprint::default(),
            wanted_keys: Vec::new(),
            continuation: RawContinuation::MoreSymbols {
                next_index: bad_next,
                count: 1,
            },
        })
        .map_err(crate::error::Error::CodecSerialize)?;
        let decoded: std::result::Result<EntryReconcileRequest, _> = rings_codec::deserialize(&raw);
        assert!(
            decoded.is_err(),
            "expected rejection for next_index={bad_next}"
        );
    }
    let _ = RawContinuation::Complete;

    #[derive(Serialize)]
    enum RawPayload {
        Symbols {
            start_index: u32,
            symbols: Vec<CodedSymbol>,
        },
        FallbackItems {
            items: Vec<ReconcileItem>,
            has_more: bool,
        },
    }
    #[derive(Serialize)]
    struct RawSketch {
        scope: ReconcileScope,
        fingerprint: SetFingerprint,
        payload: RawPayload,
    }

    let raw_bad_start = rings_codec::serialize(&RawSketch {
        scope: ReconcileScope::AffineStorage,
        fingerprint: SetFingerprint::default(),
        payload: RawPayload::Symbols {
            start_index: MAX_RIBLT_TOTAL_SYMBOLS as u32,
            symbols: Vec::new(),
        },
    })
    .map_err(crate::error::Error::CodecSerialize)?;
    assert!(rings_codec::deserialize::<EntryReconcileSketch>(&raw_bad_start).is_err());

    let item_low = ReconcileItem::new(Did::from(1_u32), [1_u8; 32]);
    let item_high = ReconcileItem::new(Did::from(2_u32), [2_u8; 32]);
    let raw_unsorted = rings_codec::serialize(&RawSketch {
        scope: ReconcileScope::AffineStorage,
        fingerprint: SetFingerprint::default(),
        payload: RawPayload::FallbackItems {
            items: vec![item_high, item_low],
            has_more: false,
        },
    })
    .map_err(crate::error::Error::CodecSerialize)?;
    assert!(rings_codec::deserialize::<EntryReconcileSketch>(&raw_unsorted).is_err());
    let _ = ReconcileContinuation::Complete;
    let _ = ReconcilePayload::FallbackItems {
        items: Vec::new(),
        has_more: false,
    };
    Ok(())
}

/// Law (Coset Uniqueness, Sybil Gate & Monotonic Mutation Fallback):
/// 1. Two distinct `Data` entries sharing the same `rotate_affine(4)` placement coset do not
///    abort `plan_storage_republish` and emit strictly ascending unique keys in `FallbackItems`.
/// 2. Unreferenced Sybil origins are rejected in `O(1)` without allocating decoder sessions.
/// 3. Concurrent set mutations between `Symbols` and `MoreSymbols` switch directly to
///    `FallbackItems` instead of restarting `(0, 4)` in a ping-pong loop.
#[tokio::test]
async fn test_coset_uniqueness_sybil_gate_and_mutation_fallback_termination() -> Result<()> {
    let k1 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000011")?;
    let k2 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000022")?;
    let redundancy = 4_u16;
    let node_a = build_vnode_node(&k1, redundancy, 16)?;
    let node_b = build_vnode_node(&k2, redundancy, 16)?;
    node_a.dht().admit_connected(node_b.did(), None)?;
    node_b.dht().admit_connected(node_a.did(), None)?;

    let now_ms = 1_700_000_000_000_u128;
    let base_did = (0..512_u32)
        .filter_map(|i| Entry::gen_did(&format!("coset-{i}")).ok())
        .find(|&d| {
            shared_affine_placements(&node_a, &node_b, d, redundancy)
                .is_ok_and(|(a, b)| a.len() >= 2 && !b.is_empty())
        })
        .expect("must find coset with >=2 A placements and >=1 B placement");
    let coset = base_did.rotate_affine(redundancy)?;
    let (a_owns, _b_owns) = shared_affine_placements(&node_a, &node_b, base_did, redundancy)?;
    let coset_sibling_did = coset[1];
    let entry_1 = live_entry(base_did, vec![Bytes::from_static(b"e1")], EntryKind::Data);
    let entry_2 = live_entry(
        coset_sibling_did,
        vec![Bytes::from_static(b"e2")],
        EntryKind::Data,
    );
    node_a
        .dht()
        .storage
        .put(
            &StorageKey::new(EntryKind::Data, a_owns[0]).to_string(),
            &entry_1,
        )
        .await?;
    node_a
        .dht()
        .storage
        .put(
            &StorageKey::new(EntryKind::Data, a_owns[1]).to_string(),
            &entry_2,
        )
        .await?;

    let connected = std::collections::BTreeSet::from([node_b.did()]);
    let (_, mut offers) = node_a
        .dht()
        .plan_storage_republish(redundancy, &connected, now_ms)
        .await?;
    let a_items = offers.remove(&node_b.did()).unwrap_or_default();
    let initial_sketch =
        crate::dht::build_initial_reconcile_sketch(ReconcileScope::AffineStorage, a_items);

    // 2. Unreferenced Sybil origin must be ignored in O(1).
    let sybil_did = SecretKey::random().address().into();
    assert!(node_b
        .dht()
        .ingest_reconcile_sketch(sybil_did, &initial_sketch, redundancy, now_ms)
        .await?
        .is_none());

    // 3. Mutate A's set before answering `MoreSymbols`: A must transition directly to
    // `FallbackItems` (strictly ascending unique keys on wire), never restarting `Symbols(0)`.
    let _ = seed_shared_entries(&node_a, &node_b, redundancy, "mutated", 0, 6, false).await?;
    let req_more = EntryReconcileRequest {
        scope: ReconcileScope::AffineStorage,
        target_fingerprint: initial_sketch.fingerprint,
        wanted_keys: Vec::new(),
        continuation: ReconcileContinuation::MoreSymbols {
            next_index: 4,
            count: 16,
        },
    };
    let (_copies, next_sketch_opt) = node_a
        .dht()
        .answer_reconcile_request(node_b.did(), &req_more, redundancy, now_ms)
        .await?;
    let next_sketch = next_sketch_opt.expect("must emit fallback continuation");
    assert!(matches!(
        next_sketch.payload,
        ReconcilePayload::FallbackItems { .. }
    ));
    let wire = rings_codec::serialize(&next_sketch).map_err(crate::error::Error::CodecSerialize)?;
    let decoded: EntryReconcileSketch =
        rings_codec::deserialize(&wire).map_err(crate::error::Error::CodecDeserialize)?;
    assert_eq!(decoded, next_sketch);

    node_a.swarm.close().await?;
    node_b.swarm.close().await?;
    Ok(())
}
