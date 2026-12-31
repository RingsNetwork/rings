//! End-to-end and adversarial boundary tests for Rateless IBLT (`RIBLT`) anti-entropy
//! reconciliation across `ReconcileScope::AffineStorage` and `ReconcileScope::RelayChain` (#1381).

use bytes::Bytes;
use serde::Serialize;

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
use crate::message::WantedKeys;
use crate::message::WindowCount;
use crate::message::MAX_RECONCILE_FALLBACK_ITEMS;
use crate::message::MAX_RECONCILE_WANTED_KEYS;
use crate::message::MAX_RECONCILE_WINDOW_SYMBOLS;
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
    let mut current_sketch =
        crate::dht::build_initial_reconcile_sketch(ReconcileScope::AffineStorage, a_items);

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

/// Wire refinement-type defense: invalid `WindowCount` (`0`, `>128`), empty `SymbolWindow`,
/// empty / duplicate / unsorted / oversized `FallbackPage`, and oversized `WantedKeys` are
/// rejected streamingly during deserialization (`|Rep| == |Spec|`).
#[test]
fn test_reconcile_wire_bounds_reject_adversarial_indices_and_unsorted_fallback() -> Result<()> {
    #[derive(Serialize)]
    enum RawContinuation {
        Complete,
        MoreSymbols { next_index: u8, count: u8 },
    }
    #[derive(Serialize)]
    struct RawRequest {
        scope: ReconcileScope,
        target_fingerprint: SetFingerprint,
        wanted_keys: Vec<Did>,
        continuation: RawContinuation,
    }
    let _ = RawContinuation::Complete;

    for bad_count in [0_u8, (MAX_RECONCILE_WINDOW_SYMBOLS as u8) + 1, u8::MAX] {
        let raw = rings_codec::serialize(&RawRequest {
            scope: ReconcileScope::RelayChain,
            target_fingerprint: SetFingerprint::default(),
            wanted_keys: Vec::new(),
            continuation: RawContinuation::MoreSymbols {
                next_index: 4,
                count: bad_count,
            },
        })
        .map_err(crate::error::Error::CodecSerialize)?;
        assert!(
            rings_codec::deserialize::<EntryReconcileRequest>(&raw).is_err(),
            "expected rejection for count={bad_count}"
        );
    }

    let oversized_wanted = rings_codec::serialize(&RawRequest {
        scope: ReconcileScope::RelayChain,
        target_fingerprint: SetFingerprint::default(),
        wanted_keys: vec![Did::from(1_u32); MAX_RECONCILE_WANTED_KEYS + 1],
        continuation: RawContinuation::Complete,
    })
    .map_err(crate::error::Error::CodecSerialize)?;
    assert!(rings_codec::deserialize::<EntryReconcileRequest>(&oversized_wanted).is_err());

    #[derive(Serialize)]
    enum RawFallbackPage {
        Last(Vec<ReconcileItem>),
        More(Vec<ReconcileItem>),
    }
    #[derive(Serialize)]
    enum RawPayload {
        Symbols {
            start_index: u8,
            symbols: Vec<CodedSymbol>,
        },
        Fallback(RawFallbackPage),
    }
    #[derive(Serialize)]
    struct RawSketch {
        scope: ReconcileScope,
        fingerprint: SetFingerprint,
        payload: RawPayload,
    }

    for bad_sym_len in [0_usize, MAX_RECONCILE_WINDOW_SYMBOLS + 1] {
        let raw = rings_codec::serialize(&RawSketch {
            scope: ReconcileScope::AffineStorage,
            fingerprint: SetFingerprint::default(),
            payload: RawPayload::Symbols {
                start_index: 0,
                symbols: vec![CodedSymbol::default(); bad_sym_len],
            },
        })
        .map_err(crate::error::Error::CodecSerialize)?;
        assert!(rings_codec::deserialize::<EntryReconcileSketch>(&raw).is_err());
    }

    let item_low = ReconcileItem::new(Did::from(1_u32), Did::from(1_u32), [1_u8; 32]);
    let item_high = ReconcileItem::new(Did::from(2_u32), Did::from(2_u32), [2_u8; 32]);
    for bad_fallback in [
        RawFallbackPage::Last(Vec::new()),
        RawFallbackPage::More(Vec::new()),
        RawFallbackPage::Last(vec![item_low, item_low]),
        RawFallbackPage::More(vec![item_high, item_low]),
    ] {
        let raw = rings_codec::serialize(&RawSketch {
            scope: ReconcileScope::AffineStorage,
            fingerprint: SetFingerprint::default(),
            payload: RawPayload::Fallback(bad_fallback),
        })
        .map_err(crate::error::Error::CodecSerialize)?;
        assert!(rings_codec::deserialize::<EntryReconcileSketch>(&raw).is_err());
    }
    let _ = ReconcileContinuation::Complete;
    Ok(())
}

/// Law (Coset Non-Starvation, Sybil Gate & Monotonic Mutation Fallback):
/// 1. When two distinct `Data` entries share the same `rotate_affine(4)` placement coset and node B's
///    slot `b_owns[0]` is already occupied by one carrier while node A offers the other alongside
///    normal entries, B neither requests `b_owns[0]` in a pull loop nor aborts innocent entries in
///    live `repair_storage()` / `EntrySync::Push` batches (`EntryDidNotEqual` skips only that slot).
/// 2. Unreferenced Sybil origins are rejected in `O(1)` without allocating decoder sessions.
/// 3. Concurrent set mutations between `Symbols` and `MoreSymbols` switch directly to
///    `Fallback` instead of restarting `(0, 4)` in a ping-pong loop.
#[tokio::test]
async fn test_coset_uniqueness_sybil_gate_and_mutation_fallback_termination() -> Result<()> {
    let k1 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000011")?;
    let k2 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000022")?;
    let redundancy = 4_u16;
    let node_a = build_vnode_node(&k1, redundancy, 16)?;
    let node_b = build_vnode_node(&k2, redundancy, 16)?;
    manually_establish_connection(&node_a.swarm, &node_b.swarm).await;
    wait_for_msgs([&node_a, &node_b]).await;
    node_a.dht().admit_connected(node_b.did(), None)?;
    node_b.dht().admit_connected(node_a.did(), None)?;
    node_a.dht().notify(node_b.did())?;
    node_b.dht().notify(node_a.did())?;

    let now_ms = 1_700_000_000_000_u128;
    let base_did = (0..512_u32)
        .filter_map(|i| Entry::gen_did(&format!("coset-{i}")).ok())
        .find(|&d| {
            shared_affine_placements(&node_a, &node_b, d, redundancy)
                .is_ok_and(|(a, b)| a.len() >= 2 && !b.is_empty())
        })
        .expect("must find coset with >=2 A placements and >=1 B placement");
    let coset = base_did.rotate_affine(redundancy)?;
    let (a_owns, b_owns) = shared_affine_placements(&node_a, &node_b, base_did, redundancy)?;
    let contested_slot = b_owns[0];
    let coset_sibling_did = coset
        .iter()
        .copied()
        .find(|&d| d != base_did)
        .expect("distinct coset sibling");
    // Determine which carrier wins `contested_slot` on A so we occupy B's `contested_slot` with
    // the OTHER carrier, exercising the exact adversarial coset conflict.
    let (winner_did, occupant_did) =
        if (contested_slot - base_did) < (contested_slot - coset_sibling_did) {
            (base_did, coset_sibling_did)
        } else {
            (coset_sibling_did, base_did)
        };
    let entry_winner = live_entry(winner_did, vec![Bytes::from_static(b"e1")], EntryKind::Data);
    let entry_occupant = live_entry(
        occupant_did,
        vec![Bytes::from_static(b"e2")],
        EntryKind::Data,
    );
    node_a
        .dht()
        .storage
        .put(
            &StorageKey::new(EntryKind::Data, a_owns[0]).to_string(),
            &entry_winner,
        )
        .await?;
    node_a
        .dht()
        .storage
        .put(
            &StorageKey::new(EntryKind::Data, a_owns[1]).to_string(),
            &entry_occupant,
        )
        .await?;
    node_b
        .dht()
        .storage
        .put(
            &StorageKey::new(EntryKind::Data, contested_slot).to_string(),
            &entry_occupant,
        )
        .await?;

    let connected = std::collections::BTreeSet::from([node_b.did()]);
    let (_, mut offers) = node_a
        .dht()
        .plan_storage_republish(redundancy, &connected, now_ms)
        .await?;
    let a_items = offers.remove(&node_b.did()).unwrap_or_default();
    let initial_sketch =
        crate::dht::build_initial_reconcile_sketch(ReconcileScope::AffineStorage, a_items)
            .expect("non-empty coset items");

    // 2. Unreferenced Sybil origin must be ignored in O(1).
    let sybil_did = SecretKey::random().address().into();
    assert!(node_b
        .dht()
        .ingest_reconcile_sketch(sybil_did, &initial_sketch, redundancy, now_ms)
        .await?
        .is_none());

    // Occupied `contested_slot` on B holds `occupant_did != winner_did`: B must NOT ask to pull
    // `contested_slot` when ingesting A's sketch!
    if let Some(req) = node_b
        .dht()
        .ingest_reconcile_sketch(node_a.did(), &initial_sketch, redundancy, now_ms)
        .await?
    {
        assert!(
            !req.wanted_keys.contains(&contested_slot),
            "occupied coset slot must never trigger a doomed pull request"
        );
    }

    // 3. Mutate A's set with 6 innocent entries: live `repair_storage()` AND `Fallback` mutation
    // transition must deliver every innocent entry to B without starving behind `contested_slot`.
    let innocent_on_b =
        seed_shared_entries(&node_a, &node_b, redundancy, "mutated", 0, 6, false).await?;
    let req_more = EntryReconcileRequest {
        scope: ReconcileScope::AffineStorage,
        target_fingerprint: initial_sketch.fingerprint,
        wanted_keys: WantedKeys::try_from_vec(Vec::new())?,
        continuation: ReconcileContinuation::MoreSymbols {
            next_index: 4,
            count: WindowCount::new(16).expect("valid count"),
        },
    };
    let (_copies, next_sketch_opt) = node_a
        .dht()
        .answer_reconcile_request(node_b.did(), &req_more, redundancy, now_ms)
        .await?;
    let next_sketch = next_sketch_opt.expect("must emit fallback continuation");
    assert!(matches!(next_sketch.payload, ReconcilePayload::Fallback(_)));
    let wire = rings_codec::serialize(&next_sketch).map_err(crate::error::Error::CodecSerialize)?;
    let decoded: EntryReconcileSketch =
        rings_codec::deserialize(&wire).map_err(crate::error::Error::CodecDeserialize)?;
    assert_eq!(decoded, next_sketch);

    while node_a.try_listen_once().await.is_some() {}
    while node_b.try_listen_once().await.is_some() {}
    node_a.swarm.stabilizer().repair_storage().await?;
    wait_until_result("coset + innocent repair quiescent", || {
        Ok(swarms_quiescent([
            node_a.swarm.as_ref(),
            node_b.swarm.as_ref(),
        ]))
    })
    .await?;
    for &p in &innocent_on_b {
        if p == contested_slot {
            continue;
        }
        let key_str = StorageKey::new(EntryKind::Data, p).to_string();
        assert!(
            node_b.dht().storage.get(&key_str).await?.is_some(),
            "innocent placement {p} starved behind coset-occupied slot"
        );
    }
    let kept_occupant: Entry = node_b
        .dht()
        .storage
        .get(&StorageKey::new(EntryKind::Data, contested_slot).to_string())
        .await?
        .expect("contested slot remains populated");
    assert_eq!(kept_occupant.did, occupant_did);

    node_a.swarm.close().await?;
    node_b.swarm.close().await?;
    Ok(())
}

/// Regression witness for Codex review findings on #1381:
/// 1. Repeated round-0 `Sketch(start_index = 0)` for the same active `fingerprint` (`0, 4, 0, 20`)
///    preserves active multi-round progress instead of resetting the frontier to `4`.
/// 2. `read_epoch_ms_for(now_ms)` fences affine snapshot reads against wall-clock rollback so
///    entries expired past the node's HLC floor are never resurrected into outgoing offers.
#[tokio::test]
async fn test_repeated_initial_sketch_preserves_frontier_and_clock_rollback_is_fenced() -> Result<()>
{
    let k1 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000011")?;
    let k2 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000022")?;
    let redundancy = 4_u16;
    let node_a = build_vnode_node(&k1, redundancy, 8)?;
    let node_b = build_vnode_node(&k2, redundancy, 8)?;
    node_a.dht().admit_connected(node_b.did(), None)?;
    node_b.dht().admit_connected(node_a.did(), None)?;

    let expected_on_b =
        seed_shared_entries(&node_a, &node_b, redundancy, "repeat-r0", 0, 20, false).await?;
    let now_ms = 1_700_000_000_000_u128;
    let connected = std::collections::BTreeSet::from([node_b.did()]);
    let (_, mut offers) = node_a
        .dht()
        .plan_storage_republish(redundancy, &connected, now_ms)
        .await?;
    let a_items = offers.remove(&node_b.did()).unwrap_or_default();
    let sketch_0 =
        crate::dht::build_initial_reconcile_sketch(ReconcileScope::AffineStorage, a_items)
            .expect("round-0 sketch");

    // Round 0 (`start_index = 0`) -> requests `next_index = 4`.
    let req_1 = node_b
        .dht()
        .ingest_reconcile_sketch(node_a.did(), &sketch_0, redundancy, now_ms)
        .await?
        .expect("must request more symbols after round 0");
    let (_, sketch_4_opt) = node_a
        .dht()
        .answer_reconcile_request(node_b.did(), &req_1, redundancy, now_ms)
        .await?;
    let sketch_4 = sketch_4_opt.expect("window at 4");

    // Round 1 (`start_index = 4`) -> advances frontier to `20`, requests `next_index = 20`.
    let req_2 = node_b
        .dht()
        .ingest_reconcile_sketch(node_a.did(), &sketch_4, redundancy, now_ms)
        .await?
        .expect("must request window at 20");
    let (_, sketch_20_opt) = node_a
        .dht()
        .answer_reconcile_request(node_b.did(), &req_2, redundancy, now_ms)
        .await?;

    // Inject duplicate `sketch_0` (`start_index = 0`) BEFORE `sketch_20` arrives (OR when
    // `sketch_20` was lost in transit): preserves frontier `20` AND re-emits `MoreSymbols(20, ..)`
    // so neither in-flight `sketch_20` nor periodic retry after packet loss can stall!
    let dup_reply = node_b
        .dht()
        .ingest_reconcile_sketch(node_a.did(), &sketch_0, redundancy, now_ms)
        .await?
        .expect("duplicate round-0 sketch must re-emit pending continuation request");
    assert!(
        matches!(dup_reply.continuation, ReconcileContinuation::MoreSymbols {
            next_index: 20,
            ..
        }),
        "duplicate round-0 sketch must keep frontier at 20, got {:?}",
        dup_reply.continuation
    );

    // Simulate `sketch_20_opt` being dropped on the wire: `dup_reply` recovers the stream!
    let _dropped = sketch_20_opt;
    let (_, recovered_20_opt) = node_a
        .dht()
        .answer_reconcile_request(node_b.did(), &dup_reply, redundancy, now_ms)
        .await?;

    let mut total_wanted = std::collections::BTreeSet::new();
    let mut cur = recovered_20_opt;
    let mut extra_rounds = 0_usize;
    while let Some(sketch_next) = cur.take() {
        extra_rounds += 1;
        assert!(extra_rounds <= 4);
        let Some(req_next) = node_b
            .dht()
            .ingest_reconcile_sketch(node_a.did(), &sketch_next, redundancy, now_ms)
            .await?
        else {
            break;
        };
        total_wanted.extend(req_next.wanted_keys.iter().copied());
        let (_, follow) = node_a
            .dht()
            .answer_reconcile_request(node_b.did(), &req_next, redundancy, now_ms)
            .await?;
        cur = follow;
    }
    assert_eq!(
        total_wanted,
        expected_on_b
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
    );

    // Clock rollback fence: `node_a` already observed `now_ms`, pinning its monotonic floor `>= now_ms`.
    // Put an entry expiring at `now_ms - 10_000`, then pass a rolled-back timestamp `now_ms - 60_000`
    // (< `expires_at_ms`): `read_epoch_ms_for` fences the read at `>= now_ms` and strips the expired entry.
    let expired_did = (0..256_u32)
        .filter_map(|i| Entry::gen_did(&format!("rollback-exp-{i}")).ok())
        .find(|&d| {
            shared_affine_placements(&node_a, &node_b, d, redundancy)
                .is_ok_and(|(a, b)| !a.is_empty() && !b.is_empty())
        })
        .expect("shared placement for expired entry");
    let mut expired_entry = live_entry(
        expired_did,
        vec![Bytes::from_static(b"expired")],
        EntryKind::Data,
    );
    expired_entry.expires_at_ms = Some(now_ms - 10_000);
    let (a_exp_owns, b_exp_owns) =
        shared_affine_placements(&node_a, &node_b, expired_did, redundancy)?;
    node_a
        .dht()
        .storage
        .put(
            &StorageKey::new(EntryKind::Data, a_exp_owns[0]).to_string(),
            &expired_entry,
        )
        .await?;
    let (_, mut rolled_back_offers) = node_a
        .dht()
        .plan_storage_republish(redundancy, &connected, now_ms - 60_000)
        .await?;
    let offered_items = rolled_back_offers.remove(&node_b.did()).unwrap_or_default();
    assert!(
        offered_items.iter().all(|it| !b_exp_owns.contains(&it.key)),
        "clock rollback must not resurrect expired entries past the node's HLC read floor"
    );

    node_a.swarm.close().await?;
    node_b.swarm.close().await?;
    Ok(())
}

/// Law (Asymmetric Directed Topology Edge Push-Parity):
/// When `node_a` references connected peer `node_b` (`knows_vnode_owner(b) == true`) while
/// `node_b` has NOT admitted `node_a` into `node_b`'s routing table (`knows_vnode_owner(a) == false`),
/// `node_a`'s `repair_storage()` replaces `EntrySync::Push` with `EntryReconcileSketch`, and
/// `node_b` reconciles and persists all missing `b`-owned placements over the direct link without
/// starving behind the asymmetric topology edge.
#[tokio::test]
async fn test_asymmetric_topology_edge_reconciles_affine_storage_without_push_starvation(
) -> Result<()> {
    let k1 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000011")?;
    let k2 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000022")?;
    let k3 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000033")?;
    let redundancy = 4_u16;
    let node_a = build_vnode_node(&k1, redundancy, 8)?;
    let node_b = build_vnode_node(&k2, redundancy, 8)?;
    let node_c = build_vnode_node(&k3, redundancy, 8)?;

    manually_establish_connection(&node_a.swarm, &node_b.swarm).await;
    manually_establish_connection(&node_a.swarm, &node_c.swarm).await;
    manually_establish_connection(&node_b.swarm, &node_c.swarm).await;
    wait_for_msgs([&node_a, &node_b, &node_c]).await;

    // Directed edge `A -> B`: A knows `{A, B, C}`, whereas B only knows `{B, C}` (B excludes A!).
    node_a.dht().admit_connected(node_b.did(), None)?;
    node_a.dht().admit_connected(node_c.did(), None)?;
    node_b.dht().remove(node_a.did())?;
    node_b.dht().admit_connected(node_c.did(), None)?;
    node_c.dht().admit_connected(node_a.did(), None)?;
    node_c.dht().admit_connected(node_b.did(), None)?;
    assert!(node_a
        .dht()
        .storage_target_snapshot()?
        .knows_vnode_owner(node_b.did()));
    assert!(!node_b
        .dht()
        .storage_target_snapshot()?
        .knows_vnode_owner(node_a.did()));

    // Seed 12 entries ONLY at A-owned placements; collect exact push-parity placements `p` that
    // `node_a` targets to `PhysicalOwner(node_b)` and `node_b` admits as `Local`.
    let _ = seed_shared_entries(&node_a, &node_b, redundancy, "asym-edge", 0, 12, false).await?;
    let b_target = crate::dht::StorageSyncTarget::Remote(
        crate::dht::StorageSyncDestination::PhysicalOwner(node_b.did()),
    );
    let mut expected_on_b = Vec::new();
    for (k, entry) in node_a.dht().storage.get_all().await? {
        let entry: Entry = entry;
        for p in entry.did.rotate_affine(redundancy)? {
            if node_a.dht().storage_sync_target(p)? == b_target
                && node_b.dht().storage_sync_target(p)? == StorageSyncTarget::Local
            {
                expected_on_b.push(p);
            }
        }
        let _ = k;
    }
    expected_on_b.sort();
    expected_on_b.dedup();
    assert!(!expected_on_b.is_empty());
    while node_a.try_listen_once().await.is_some() {}
    while node_b.try_listen_once().await.is_some() {}
    while node_c.try_listen_once().await.is_some() {}

    node_a.swarm.stabilizer().repair_storage().await?;
    wait_until_result("asymmetric repair quiescent", || {
        Ok(swarms_quiescent([
            node_a.swarm.as_ref(),
            node_b.swarm.as_ref(),
            node_c.swarm.as_ref(),
        ]))
    })
    .await?;

    for &b_placement in &expected_on_b {
        let key_str = StorageKey::new(EntryKind::Data, b_placement).to_string();
        assert!(
            node_b.dht().storage.get(&key_str).await?.is_some(),
            "asymmetric edge A -> B failed to deliver B-owned placement {b_placement}"
        );
    }

    // Subsequent repair pass must settle silently in 1 sketch with 0 requests and 0 pushes!
    while node_a.try_listen_once().await.is_some() {}
    while node_b.try_listen_once().await.is_some() {}
    while node_c.try_listen_once().await.is_some() {}
    node_a.swarm.stabilizer().repair_storage().await?;
    wait_until_result("asymmetric converged repair quiescent", || {
        Ok(swarms_quiescent([
            node_a.swarm.as_ref(),
            node_b.swarm.as_ref(),
            node_c.swarm.as_ref(),
        ]))
    })
    .await?;
    while let Some(payload) = node_b.try_listen_once().await {
        assert!(
            !matches!(
                payload.transaction.data::<Message>()?,
                Message::EntrySync(EntrySync::Push(_))
            ),
            "converged asymmetric edge must emit zero Push frames"
        );
    }

    node_a.swarm.close().await?;
    node_b.swarm.close().await?;
    node_c.swarm.close().await?;
    Ok(())
}

/// Regression witness for Round-2 findings `R2-01` & `R2-02`:
/// 1. `R2-01`: An unreferenced peer with `peer_connected == true` sending an unsolicited
///    `EntryReconcileRequest(FallbackItems)` receives `(Vec::new(), None)` without enumerating
///    keys or synthesizing virtual-node ownership.
/// 2. `R2-02`: When `node_b` holds strictly newer CRDT / lifetime state (`entry_b > entry_a`) over
///    asymmetric edge `A -> B`, pass 1 reconciles both replicas to `entry_b` via reverse additive
///    repair and pass 2 emits **zero** `ReconcileRequest` and **zero** `EntrySync::Push` frames.
#[tokio::test]
async fn test_unsolicited_request_rejected_and_strictly_newer_receiver_converges() -> Result<()> {
    let k1 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000011")?;
    let k2 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000022")?;
    let k3 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000033")?;
    let redundancy = 4_u16;
    let node_a = build_vnode_node(&k1, redundancy, 8)?;
    let node_b = build_vnode_node(&k2, redundancy, 8)?;
    let node_c = build_vnode_node(&k3, redundancy, 8)?;

    manually_establish_connection(&node_a.swarm, &node_b.swarm).await;
    manually_establish_connection(&node_a.swarm, &node_c.swarm).await;
    manually_establish_connection(&node_b.swarm, &node_c.swarm).await;
    wait_for_msgs([&node_a, &node_b, &node_c]).await;

    // Directed edge `A -> B`: A knows `{A, B, C}`, whereas B only knows `{B, C}` (B excludes A!).
    node_a.dht().admit_connected(node_b.did(), None)?;
    node_a.dht().admit_connected(node_c.did(), None)?;
    node_b.dht().remove(node_a.did())?;
    node_b.dht().admit_connected(node_c.did(), None)?;
    node_c.dht().admit_connected(node_a.did(), None)?;
    node_c.dht().admit_connected(node_b.did(), None)?;

    let b_slots = seed_shared_entries(&node_a, &node_b, redundancy, "r2-dom", 0, 4, true).await?;
    let now_ms = node_b.swarm.transport.now_ms();

    // 1. R2-01: `node_a` is connected to `node_b`, NOT in `node_b`'s vnode ring. An unsolicited
    //    `FallbackItems` request from `node_a` to `node_b` must return empty `(copies, None)`.
    let unsolicited = EntryReconcileRequest {
        scope: ReconcileScope::AffineStorage,
        target_fingerprint: SetFingerprint([0x55; 32]),
        wanted_keys: WantedKeys::try_from_vec(b_slots.clone())?,
        continuation: ReconcileContinuation::FallbackItems { after: None },
    };
    let (leaked_copies, leaked_sketch, _) = node_b
        .dht()
        .answer_reconcile_request_with_connection(
            node_a.did(),
            &unsolicited,
            redundancy,
            true,
            None,
            now_ms,
        )
        .await?;
    assert!(leaked_copies.is_empty() && leaked_sketch.is_none());

    // 2. R2-02: Advance every seeded entry on `node_b` so `entry_b > entry_a` (higher lifetime).
    let expected_a_placements: std::collections::BTreeSet<(String, Did)> = node_a
        .dht()
        .storage
        .get_all()
        .await?
        .into_iter()
        .map(|(slot_key, entry_a)| (slot_key, entry_a.did))
        .collect();
    assert!(!expected_a_placements.is_empty());
    let mut expected_expiry_by_carrier = std::collections::BTreeMap::new();
    for (slot_key, mut entry_b) in node_b.dht().storage.get_all().await? {
        let upgraded = entry_b.expires_at_ms.unwrap_or(now_ms) + 120_000;
        entry_b.expires_at_ms = Some(upgraded);
        expected_expiry_by_carrier.insert(entry_b.did, upgraded);
        node_b.dht().storage.put(&slot_key, &entry_b).await?;
    }
    while node_a.try_listen_once().await.is_some() {}
    while node_b.try_listen_once().await.is_some() {}
    while node_c.try_listen_once().await.is_some() {}

    // Pass 1: `node_a` initiates `repair_storage()`. `node_b` pulls once, joins `entry_b ⊔ entry_a`,
    // records dominance, and pushes `entry_b` back so `node_a` upgrades too.
    node_a.swarm.stabilizer().repair_storage().await?;
    wait_until_result("pass-1 dominance convergence quiescent", || {
        Ok(swarms_quiescent([
            node_a.swarm.as_ref(),
            node_b.swarm.as_ref(),
            node_c.swarm.as_ref(),
        ]))
    })
    .await?;
    while node_a.try_listen_once().await.is_some() {}
    while node_b.try_listen_once().await.is_some() {}
    while node_c.try_listen_once().await.is_some() {}

    // Verify every seeded `(placement, carrier DID)` on `node_a` actually converged to `node_b`'s
    // higher retention bound before asserting pass-2 silence.
    let mut verified_placements = std::collections::BTreeSet::new();
    for (slot_key, entry_a) in node_a.dht().storage.get_all().await? {
        if let Some(&expected) = expected_expiry_by_carrier.get(&entry_a.did) {
            assert_eq!(entry_a.expires_at_ms, Some(expected));
            verified_placements.insert((slot_key, entry_a.did));
        }
    }
    assert_eq!(verified_placements, expected_a_placements);

    // Pass 2: `node_a <-> node_b` is already converged, so `node_b` must emit ZERO
    // `ReconcileRequest`/`ReconcileDeltaRequest` to `node_a` and `node_a` must emit ZERO
    // `EntrySync::Push`/`DeltaReverseOffer` to `node_b` (`node_c` may still catch up to the
    // upgraded retention bound that `node_a` just learned from `node_b` in Pass 1).
    node_a.swarm.stabilizer().repair_storage().await?;
    wait_until_result("pass-2 dominance silence quiescent", || {
        Ok(swarms_quiescent([
            node_a.swarm.as_ref(),
            node_b.swarm.as_ref(),
            node_c.swarm.as_ref(),
        ]))
    })
    .await?;
    while let Some(payload) = node_a.try_listen_once().await {
        if payload.transaction.origin() == node_b.did() {
            let msg = payload.transaction.data::<Message>()?;
            assert!(
                !matches!(
                    msg,
                    Message::EntrySyncReport(
                        EntrySyncReport::ReconcileRequest(_)
                            | EntrySyncReport::ReconcileDeltaRequest(_)
                    )
                ),
                "unexpected reconcile request from converged node_b: {msg:?}"
            );
        }
    }
    while let Some(payload) = node_b.try_listen_once().await {
        assert!(!matches!(
            payload.transaction.data::<Message>()?,
            Message::EntrySync(EntrySync::Push(_) | EntrySync::DeltaReverseOffer(_))
        ));
    }

    node_a.swarm.close().await?;
    node_b.swarm.close().await?;
    node_c.swarm.close().await?;
    Ok(())
}

/// Already-held divergent `AffineStorage` keys are throttled per `(peer, key)` inside the
/// cooldown window so hot registries do not trigger full-entry pulls on every stabilization tick,
/// while missing keys (`held == None`) are still pulled immediately.
#[tokio::test]
async fn test_divergent_affine_pull_is_cooled_down_while_missing_keys_pull_immediately(
) -> Result<()> {
    let k1 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000011")?;
    let k2 =
        SecretKey::try_from("0000000000000000000000000000000000000000000000000000000000000022")?;
    let redundancy = 4_u16;
    let node_a = build_vnode_node(&k1, redundancy, 8)?;
    let now_ms = node_a.swarm.transport.now_ms();
    let clock_b = std::sync::Arc::new(crate::utils::ManualClock::new(now_ms));
    let node_b = {
        let delegatee_key = DelegateeKey::new_with_seckey(&k2)?;
        let builder = SwarmBuilder::new(
            crate::tests::TEST_NETWORK_ID,
            crate::tests::test_transport(TEST_TRAVERSAL_SERVERS),
            Box::new(MemStorage::new()),
            delegatee_key,
        )
        .dht_finger_table_size(TEST_DHT_FINGER_TABLE_SIZE)
        .dht_storage_redundancy(redundancy)
        .dht_virtual_nodes(8)
        .replay_storage(crate::tests::volatile_replay_storage())
        .relay_storage(crate::tests::volatile_relay_storage())
        .relay_replication(crate::tests::ungated_relay_replication())
        .origin_quota(fixture_origin_quota()?)
        .clock(clock_b.clone());
        Node::build(builder)
    };
    node_a.dht().admit_connected(node_b.did(), None)?;
    node_b.dht().admit_connected(node_a.did(), None)?;

    let shared_b_slots =
        seed_shared_entries(&node_a, &node_b, redundancy, "hot-registry", 0, 1, true).await?;
    let hot_slot = shared_b_slots[0];
    let connected = std::collections::BTreeSet::from([node_b.did()]);

    // Bump lifetime on `node_a` so `hot_slot` diverges from `node_b`.
    let node_a_ref = &node_a;
    let bump_a_slot = |offset_ms: u128| async move {
        for (slot_key, mut entry) in node_a_ref.dht().storage.get_all().await? {
            entry.expires_at_ms = Some(now_ms + offset_ms);
            node_a_ref.dht().storage.put(&slot_key, &entry).await?;
        }
        Ok::<(), crate::error::Error>(())
    };
    bump_a_slot(300_000).await?;

    let peel_wanted = |t_ms: u128, commit_cooldowns: bool| {
        let node_a = &node_a;
        let node_b = &node_b;
        let clock_b = &clock_b;
        let connected = &connected;
        async move {
            clock_b.set(t_ms);
            let (_, mut offers) = node_a
                .dht()
                .plan_storage_republish(redundancy, connected, t_ms)
                .await?;
            let mut next_sketch = crate::dht::build_initial_reconcile_sketch(
                ReconcileScope::AffineStorage,
                offers.remove(&node_b.did()).unwrap_or_default(),
            );
            let mut wanted = std::collections::BTreeSet::new();
            for _ in 0..4 {
                let Some(sketch) = next_sketch.take() else {
                    break;
                };
                let Some(ingested) = node_b
                    .dht()
                    .ingest_reconcile_sketch_with_connection(
                        node_a.did(),
                        &sketch,
                        redundancy,
                        false,
                        (None, None),
                        t_ms,
                    )
                    .await?
                else {
                    break;
                };
                if commit_cooldowns {
                    node_b.dht().commit_ingested_reconcile_session(
                        ingested.deferred_session,
                        (&ingested.divergent_affine_keys, ingested.fenced_now_ms),
                        None,
                    )?;
                } else {
                    // Exercise real provisional pull arming followed by detached-send cancellation
                    // so the test fails if cancellation does not revoke the provisional cooldown.
                    let pending =
                        std::sync::Arc::new(crate::dht::SendAdmissionToken::for_peer_epoch(
                            node_a.did(),
                            ingested.origin_epoch,
                        ));
                    node_b.dht().commit_ingested_reconcile_session(
                        ingested.deferred_session,
                        (&ingested.divergent_affine_keys, ingested.fenced_now_ms),
                        Some(&pending),
                    )?;
                    node_b.dht().on_detached_send_cancelled(
                        node_a.did(),
                        uuid::Uuid::nil(),
                        Some(&pending),
                    )?;
                }
                wanted.extend(ingested.request.wanted_keys.iter().copied());
                let (_, cont) = node_a
                    .dht()
                    .answer_reconcile_request(node_b.did(), &ingested.request, redundancy, t_ms)
                    .await?;
                next_sketch = cont;
            }
            Ok::<_, crate::error::Error>(wanted)
        }
    };

    // Unadmitted request (e.g., send failed) must NOT arm the cooldown.
    let wanted_uncommitted = peel_wanted(now_ms, false).await?;
    assert!(wanted_uncommitted.contains(&hot_slot));

    // First admitted divergent pass pulls `hot_slot` once and arms its cooldown.
    let wanted_1 = peel_wanted(now_ms, true).await?;
    assert!(wanted_1.contains(&hot_slot));

    // 15 seconds later, `hot_slot` diverges again (new heartbeat) AND a brand-new missing key
    // appears on `node_a`. `hot_slot` must stay cooled down while the missing key pulls at once.
    bump_a_slot(420_000).await?;
    let missing_b_slots =
        seed_shared_entries(&node_a, &node_b, redundancy, "brand-new-key", 50, 1, false).await?;
    let missing_slot = missing_b_slots[0];
    let wanted_2 = peel_wanted(now_ms + 15_000, true).await?;
    assert!(
        !wanted_2.contains(&hot_slot),
        "already-held divergent hot_slot must be throttled inside cooldown"
    );
    assert!(
        wanted_2.contains(&missing_slot),
        "missing key must not be delayed by divergent pull cooldown"
    );

    // Once the 30 s cooldown elapses (strictly within the 90 s registration freshness window),
    // `hot_slot` becomes eligible to pull again.
    let wanted_3 = peel_wanted(now_ms + 31_000, true).await?;
    assert!(
        wanted_3.contains(&hot_slot),
        "divergent pull must become eligible again after 30 s cooldown"
    );
    Ok(())
}

/// Reverse reconcile repairs must not ping-pong when concurrent writes mutate a hot key in flight:
/// once `node_a` has pushed `(node_b, key)`, a reverse repair arriving from `node_b` that joins
/// with a newer local write on `node_a` must NOT bounce another `EntrySync::Push` back to `node_b`.
#[tokio::test]
async fn test_reverse_reconcile_repair_terminates_under_concurrent_writes() -> Result<()> {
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

    let b_slots = seed_shared_entries(&node_a, &node_b, redundancy, "pingpong", 0, 1, true).await?;
    let now_ms = node_a.swarm.transport.now_ms();

    // Capture `node_b`'s older copy, simulate `node_a` having just pushed all shared placements
    // of this entry to `node_b` (as `handle_reconcile_request` or `send_planned_storage_repair`
    // records), then advance `node_a`'s copy strictly past `live_entry`'s 1-hour retention (to
    // +2h) so the real inbound join genuinely produces a reverse repair.
    let b_epoch = node_a.dht().peer_topology_epoch(node_b.did())?;
    let mut b_older_placed = Vec::new();
    let mut entry_did = None;
    for (slot_key, mut entry_a) in node_a.dht().storage.get_all().await? {
        let placement_did = <StorageKey as std::str::FromStr>::from_str(&slot_key)?.placement();
        entry_did = Some(entry_a.did);
        b_older_placed.push(crate::dht::entry::PlacedEntry::new(
            placement_did,
            entry_a.clone(),
        ));
        entry_a.expires_at_ms = Some(now_ms + 7_200_000);
        node_a.dht().storage.put(&slot_key, &entry_a).await?;
    }
    let entry_did = entry_did.expect("seeded entry on node_a");
    for &slot in &b_slots {
        node_a.swarm.transport.record_peer_entry_push_sent(
            node_b.did(),
            crate::swarm::transport::carrier_push_cooldown_key(slot, entry_did),
            now_ms,
            b_epoch,
            None,
        )?;
    }
    while node_b.try_listen_once().await.is_some() {}

    // Feed `node_b`'s older copy through the real persistence path on `node_a`, then attempt
    // reverse reconcile repair back to `node_b`: must produce candidates AND suppress the bounce.
    let inbound_push = crate::message::EntrySyncPush {
        purpose: crate::dht::StorageSyncPurpose::AdditiveRepair,
        destination: crate::dht::StorageSyncDestination::PhysicalOwner(node_a.did()),
        data: b_older_placed,
    };
    let (_, reverse_candidates) = node_a
        .swarm
        .transport
        .persist_storage_sync_entries_with_repairs(
            &inbound_push,
            node_b.did(),
            crate::message::Principal::Slot(0),
        )
        .await?;
    assert!(
        !reverse_candidates.is_empty(),
        "strictly newer local entry must produce a reverse repair candidate"
    );
    node_a
        .swarm
        .transport
        .send_reverse_reconcile_repairs(node_b.did(), &reverse_candidates)
        .await?;
    wait_until_result("ping-pong suppression quiescent", || {
        Ok(swarms_quiescent([
            node_a.swarm.as_ref(),
            node_b.swarm.as_ref(),
        ]))
    })
    .await?;

    let mut bounced_pushes = 0_usize;
    while let Some(payload) = node_b.try_listen_once().await {
        if matches!(
            payload.transaction.data::<Message>()?,
            Message::EntrySync(EntrySync::Push(_))
        ) {
            bounced_pushes += 1;
        }
    }
    assert_eq!(
        bounced_pushes, 0,
        "reverse reconcile repair must not bounce back to a peer inside its push cooldown"
    );

    node_a.swarm.close().await?;
    node_b.swarm.close().await?;
    Ok(())
}
