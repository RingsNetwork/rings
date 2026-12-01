//! Security regression tests for mandatory `SignedDataMutation` provenance, proven-first
//! water-filling retention, structural cardinality bounds, proof deduplication, and `O(N + P)`
//! single-pass payload hashing.

use bytes::Bytes;

use super::super::provenance_hashes_computed;
use super::super::reset_provenance_hashes;
use super::super::DataProofKey;
use super::super::ElementDigest;
use super::super::Entry;
use super::super::EntryCrdt;
use super::super::EntryDot;
use super::super::EntryKind;
use super::super::EntryOperation;
use super::super::EntryTombstone;
use super::super::EntryVersion;
use super::NOW_MS;
use crate::consts::ENTRY_CO_DOTS_MAX_LEN;
use crate::consts::ENTRY_DATA_MAX_LEN;
use crate::consts::ENTRY_PAYLOAD_MAX_BYTES;
use crate::consts::MAX_TTL_MS;
use crate::consts::TS_OFFSET_TOLERANCE_MS;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::message::MessageSigner;
use crate::message::Principal;
use crate::tests::sign_data_operation;
use crate::tests::test_data_key;
use crate::tests::with_retention;
use crate::tests::TEST_NETWORK_ID;

/// Regression (Issue 1): a synced or fetched `EntryKind::Data` carrier carrying `ENTRY_DATA_MAX_LEN`
/// unsigned elements across 1,024 synthetic actor DIDs (`proofs = []`) is rejected at both
/// `validate_admissible_at` and `validate_data_sync_on_local`, and even under direct CRDT join or
/// water-filling materialization, unproven synthetic actors are stripped and ranked strictly below
/// all cryptographically proven writers.
#[test]
fn test_unsigned_multi_actor_sync_carrier_rejected_and_cannot_evict_proven_writers() -> Result<()> {
    let topic = Entry::gen_did("online_nodes")?;
    let honest_key_a = test_data_key(101);
    let honest_key_b = test_data_key(102);
    let honest_a = honest_key_a.delegator_did();
    let honest_b = honest_key_b.delegator_did();

    let op_a = sign_data_operation(
        EntryOperation::Extend(with_retention(
            Entry::new(topic, vec![Bytes::from("honest-node-a")], EntryKind::Data),
            NOW_MS + u128::from(MAX_TTL_MS),
        ))
        .stamped(NOW_MS, honest_a)?,
        &honest_key_a,
        NOW_MS,
    )?;
    let op_b = sign_data_operation(
        EntryOperation::Extend(with_retention(
            Entry::new(topic, vec![Bytes::from("honest-node-b")], EntryKind::Data),
            NOW_MS + u128::from(MAX_TTL_MS),
        ))
        .stamped(NOW_MS + 1, honest_b)?,
        &honest_key_b,
        NOW_MS + 1,
    )?;
    let honest_live = op_a
        .entry()
        .clone()
        .join(op_b.entry().clone())?
        .try_into_storage_entry()?;
    honest_live
        .clone()
        .validate_admissible_at(NOW_MS + 1, TEST_NETWORK_ID)?;

    // Craft the exact single-peer 1,024-synthetic-actor unsigned carrier (`proofs = []`) with
    // maximum clock skew `NOW_MS + TS_OFFSET_TOLERANCE_MS`.
    let max_skew_ms = NOW_MS + TS_OFFSET_TOLERANCE_MS;
    let mut poison_data = Vec::with_capacity(ENTRY_DATA_MAX_LEN);
    let mut poison_dots = Vec::with_capacity(ENTRY_DATA_MAX_LEN);
    for idx in 0..ENTRY_DATA_MAX_LEN {
        let synthetic_actor = Did::from(u32::try_from(idx + 1).unwrap_or(1));
        poison_data.push(Bytes::from(format!("poison-{idx}")));
        poison_dots.push(EntryDot {
            version: EntryVersion::new(max_skew_ms, synthetic_actor, synthetic_actor),
            index: 0,
        });
    }
    let unsigned_poison = Entry {
        did: topic,
        data: poison_data,
        kind: EntryKind::Data,
        crdt: EntryCrdt {
            dots: poison_dots,
            ..EntryCrdt::default()
        },
        expires_at_ms: Some(NOW_MS + u128::from(MAX_TTL_MS)),
    };

    assert!(matches!(
        unsigned_poison
            .clone()
            .validate_admissible_at(NOW_MS + 1, TEST_NETWORK_ID),
        Err(Error::DataEntryWriteUnauthorized)
    ));
    assert!(matches!(
        unsigned_poison.validate_data_sync_on_local(None),
        Err(Error::DataEntryWriteUnauthorized)
    ));
    assert!(matches!(
        unsigned_poison.validate_data_sync_on_local(Some(&honest_live)),
        Err(Error::DataEntryWriteUnauthorized)
    ));

    // Attach one real attacker proof alongside 1,023 unsigned synthetic actors: still rejected by
    // bijective proof coverage, and stripped to only the 1 signed element in `Entry::join`.
    let attacker_key = test_data_key(999);
    let attacker_did = attacker_key.delegator_did();
    let signed_one = sign_data_operation(
        EntryOperation::Extend(with_retention(
            Entry::new(topic, vec![Bytes::from("attacker-signed")], EntryKind::Data),
            NOW_MS + u128::from(MAX_TTL_MS),
        ))
        .stamped(NOW_MS + 2, attacker_did)?,
        &attacker_key,
        NOW_MS + 2,
    )?
    .entry()
    .clone();
    let mut mixed_poison = unsigned_poison.clone();
    if let (Some(first_data), Some(first_dot)) = (
        mixed_poison.data.first_mut(),
        mixed_poison.crdt.dots.first_mut(),
    ) {
        *first_data = Bytes::from("attacker-signed");
        *first_dot = signed_one.crdt.dots[0];
    }
    mixed_poison.crdt.proofs = signed_one.crdt.proofs.clone();

    assert!(matches!(
        mixed_poison
            .clone()
            .validate_admissible_at(NOW_MS + 2, TEST_NETWORK_ID),
        Err(Error::DataEntryWriteUnauthorized)
    ));
    assert!(matches!(
        mixed_poison.validate_data_sync_on_local(Some(&honest_live)),
        Err(Error::DataEntryWriteUnauthorized)
    ));

    // Defense-in-depth at the pure CRDT layer: joining `honest_live` with `unsigned_poison` drops
    // all 1,024 unsigned synthetic elements and retains both honest signed elements + their proofs.
    let joined = honest_live.join(unsigned_poison)?;
    assert_eq!(joined.data, vec![
        Bytes::from("honest-node-a"),
        Bytes::from("honest-node-b")
    ]);
    assert_eq!(joined.crdt.proofs.len(), 2);
    Ok(())
}

/// Regression (Issue 1): synced reset floors and tombstones without cryptographic
/// `SignedDataMutation` proofs are rejected even when `local` is `None` or carries matching SHA-1
/// `operation_digest_for` witnesses.
#[test]
fn test_unsigned_floor_and_tombstone_sha1_fallback_removed() -> Result<()> {
    let topic = Entry::gen_did("turn_services")?;
    let victim_key = test_data_key(201);
    let victim = victim_key.delegator_did();

    let forged_overwrite = EntryOperation::Overwrite(with_retention(
        Entry::new(topic, vec![Bytes::from("forged")], EntryKind::Data),
        NOW_MS + 60_000,
    ))
    .stamped(NOW_MS + 10, victim)?
    .entry()
    .clone();
    assert!(matches!(
        forged_overwrite
            .clone()
            .validate_admissible_at(NOW_MS + 10, TEST_NETWORK_ID),
        Err(Error::DataEntryWriteUnauthorized)
    ));
    assert!(matches!(
        forged_overwrite.validate_data_sync_on_local(None),
        Err(Error::DataEntryWriteUnauthorized)
    ));

    let op_digest = forged_overwrite.operation_digest_for(victim, &[Bytes::from("target")])?;
    let rem_dot = EntryDot {
        version: EntryVersion::new(NOW_MS + 20, victim, op_digest),
        index: 0,
    };
    let mut forged_tombstone = with_retention(
        Entry::new(topic, Vec::new(), EntryKind::Data),
        NOW_MS + 60_000,
    );
    forged_tombstone.crdt.tombstones = vec![EntryTombstone::of(&Bytes::from("target"), rem_dot)];
    assert!(matches!(
        forged_tombstone
            .clone()
            .validate_admissible_at(NOW_MS + 20, TEST_NETWORK_ID),
        Err(Error::DataEntryWriteUnauthorized)
    ));
    assert!(matches!(
        forged_tombstone.validate_data_sync_on_local(None),
        Err(Error::DataEntryWriteUnauthorized)
    ));
    Ok(())
}

/// Regression (Issue 2): structural cardinality bounds reject oversized elements, co-dots, and
/// duplicate proof items before hashing payloads, `validate_data_write` rejects `co_dots` before
/// hashing, and `validate_admissible_at` hashes each payload in `entry.data` strictly once (`O(N)`).
#[test]
fn test_structural_bounds_proof_dedup_and_single_pass_payload_hashing() -> Result<()> {
    let topic = Entry::gen_did("issue-2-bounds")?;
    let writer_key = test_data_key(301);
    let writer = writer_key.delegator_did();

    // 1. Oversized `data.len() > ENTRY_DATA_MAX_LEN` is rejected in O(1) with `EntryElementsExceedMax`.
    let oversized_elements = Entry {
        did: topic,
        data: vec![Bytes::from_static(b"x"); ENTRY_DATA_MAX_LEN + 1],
        kind: EntryKind::Data,
        crdt: EntryCrdt::default(),
        expires_at_ms: Some(NOW_MS + 60_000),
    };
    reset_provenance_hashes();
    assert!(matches!(
        oversized_elements.validate_admissible_at(NOW_MS, TEST_NETWORK_ID),
        Err(Error::EntryElementsExceedMax {
            count,
            bound: ENTRY_DATA_MAX_LEN
        }) if count == ENTRY_DATA_MAX_LEN + 1
    ));
    assert_eq!(provenance_hashes_computed(), 0);

    // 2. Direct write carrying `co_dots` or excess proofs is rejected BEFORE hashing payloads!
    let large_payload = Bytes::from(vec![0xABu8; ENTRY_PAYLOAD_MAX_BYTES]);
    let mut valid_extend = sign_data_operation(
        EntryOperation::Extend(with_retention(
            Entry::new(topic, vec![large_payload.clone()], EntryKind::Data),
            NOW_MS + 60_000,
        ))
        .stamped(NOW_MS, writer)?,
        &writer_key,
        NOW_MS,
    )?;
    if let EntryOperation::Extend(ref mut inner) = valid_extend {
        let co_writer = test_data_key(302).delegator_did();
        inner.crdt.co_dots.push((0, EntryDot {
            version: EntryVersion::new(NOW_MS, co_writer, co_writer),
            index: 0,
        }));
    }
    reset_provenance_hashes();
    assert!(matches!(
        valid_extend.validate_data_write(NOW_MS, TEST_NETWORK_ID, writer, Principal::Unbound),
        Err(Error::DataEntryWriteUnauthorized)
    ));
    assert_eq!(
        provenance_hashes_computed(),
        0,
        "DataProvenance::try_new must reject non-empty co_dots before hashing 32 KiB payloads"
    );

    // 3. Duplicate proof keys on a carrier are rejected without extra payload hashing, and wire
    //    deserialization rejects oversized `co_dots` (`> ENTRY_CO_DOTS_MAX_LEN`).
    let single_carrier = sign_data_operation(
        EntryOperation::Extend(with_retention(
            Entry::new(topic, vec![large_payload.clone()], EntryKind::Data),
            NOW_MS + 60_000,
        ))
        .stamped(NOW_MS, writer)?,
        &writer_key,
        NOW_MS,
    )?
    .entry()
    .clone();
    let mut dup_proof_carrier = single_carrier.clone();
    let first_proof = dup_proof_carrier.crdt.proofs[0].clone();
    dup_proof_carrier.crdt.proofs.push(first_proof);
    assert!(matches!(
        dup_proof_carrier.validate_admissible_at(NOW_MS, TEST_NETWORK_ID),
        Err(Error::DataEntryWriteUnauthorized)
    ));

    let mut wire_flood = single_carrier;
    wire_flood.crdt.co_dots = (0..(ENTRY_CO_DOTS_MAX_LEN + 1))
        .map(|i| {
            (0u32, EntryDot {
                version: EntryVersion::new(NOW_MS, writer, writer),
                index: u32::try_from(i).unwrap_or(0),
            })
        })
        .collect();
    let encoded = rings_codec::serialize(&wire_flood).map_err(Error::CodecSerialize)?;
    assert!(rings_codec::deserialize::<Entry>(&encoded).is_err());

    // 4. Multi-co-author carrier with 12 co-authors on each 32 KiB element preserves all 12
    //    attributions without per-element truncation, proves merge associativity across tombstone
    //    join orders, and computes `keccak256(payload)` strictly ONCE per element in `data`!
    const CO_AUTHORS: usize = 12;
    let shared_a = Bytes::from(vec![0x11u8; ENTRY_PAYLOAD_MAX_BYTES]);
    let shared_b = Bytes::from(vec![0x22u8; ENTRY_PAYLOAD_MAX_BYTES]);
    let mut author_deltas = Vec::with_capacity(CO_AUTHORS);
    let mut multi_carrier: Option<Entry> = None;
    for seed in 0..(CO_AUTHORS as u32) {
        let key = test_data_key(400 + seed);
        let did = key.delegator_did();
        let ts = NOW_MS + u128::from(seed);
        let delta = EntryOperation::Extend(with_retention(
            Entry::new(
                topic,
                vec![shared_a.clone(), shared_b.clone()],
                EntryKind::Data,
            ),
            NOW_MS + 60_000,
        ))
        .stamped(ts, did)?
        .with_author_proofs(did, MessageSigner::new(&key, TEST_NETWORK_ID), ts)?
        .entry()
        .clone()
        .try_into_storage_entry()?;
        author_deltas.push(delta.clone());
        multi_carrier = Some(match multi_carrier {
            None => delta,
            Some(acc) => acc.join(delta)?,
        });
    }
    let carrier =
        multi_carrier.ok_or_else(|| Error::InvalidMessage("carrier built".to_string()))?;
    assert_eq!(carrier.data.len(), 2);
    assert_eq!(carrier.crdt.co_dots.len(), 2 * (CO_AUTHORS - 1));
    assert_eq!(
        carrier.crdt.proofs.len(),
        2 * CO_AUTHORS,
        "24 distinct (Add, actor) proofs across 2 shared 32 KiB elements"
    );

    // Verify merge associativity across 12 co-authors + tombstone of the newest author:
    // `((A_0 ⊔ ... ⊔ A_11) ⊔ Tomb(A_11)) == (A_0 ⊔ ((A_1 ⊔ ... ⊔ A_11) ⊔ Tomb(A_11)))`.
    let newest_key = test_data_key(400 + (CO_AUTHORS as u32) - 1);
    let newest_did = newest_key.delegator_did();
    let newest_tomb_op = sign_data_operation(
        EntryOperation::Tombstone(with_retention(
            Entry::new(topic, vec![shared_a.clone()], EntryKind::Data),
            NOW_MS + 60_000,
        ))
        .stamped(NOW_MS + 50, newest_did)?,
        &newest_key,
        NOW_MS + 50,
    )?;
    let lhs_assoc = carrier
        .clone()
        .operate(NOW_MS + 50, newest_tomb_op.clone(), newest_did)?;
    let tail_joined = author_deltas[1..]
        .iter()
        .cloned()
        .try_fold(None::<Entry>, |acc, item| {
            Ok::<_, Error>(Some(match acc {
                None => item,
                Some(prev) => prev.join(item)?,
            }))
        })?
        .ok_or_else(|| Error::InvalidMessage("tail built".to_string()))?;
    let rhs_assoc = author_deltas[0].clone().join(tail_joined.operate(
        NOW_MS + 50,
        newest_tomb_op,
        newest_did,
    )?)?;
    assert_eq!(
        lhs_assoc, rhs_assoc,
        "co-author join + tombstone must be associative"
    );

    reset_provenance_hashes();
    carrier
        .clone()
        .validate_admissible_at(NOW_MS + 20, TEST_NETWORK_ID)?;
    assert_eq!(
        provenance_hashes_computed(),
        carrier.data.len(),
        "each 32 KiB payload must be hashed once (2 total, not 20 * 20 = 400)"
    );

    // Tampering with one co-author proof's key fails validation cleanly.
    let mut tampered = carrier;
    if let Some(last_proof) = tampered.crdt.proofs.last_mut() {
        last_proof.key = DataProofKey::Add(ElementDigest([0x99; 32]), last_proof.key.actor());
    }
    assert!(matches!(
        tampered.validate_admissible_at(NOW_MS + 20, TEST_NETWORK_ID),
        Err(Error::DataEntryWriteUnauthorized)
    ));
    Ok(())
}

/// Regression (second-pass review):
/// 1. Dot-targeted `Tombstone` binds `(ElementDigest, EntryDot)` inside the Merkle root so an
///    attacker cannot swap the outer `DataProofKey::Remove` digest onto an earlier live element
///    while keeping `temp_dot > keep_dot`.
/// 2. `verify_proof_timestamps` binds `claim.version.logical_time_ms <= proof.ts_ms + σ` so a
///    compromised expired `DelegateeKey` cannot sign current-epoch claims using a historical
///    `proof.ts_ms`.
/// 3. Value-targeted `Tombstone` uses exact HLC order (`remove_dot.version <= claim.version`),
///    supporting `> 64` same-millisecond writes while forbidding same-millisecond replay against
///    subsequent re-adds (`c + 1`).
#[test]
fn test_dot_retract_digest_binding_expired_delegatee_and_same_ms_hlc_retract() -> Result<()> {
    let topic = Entry::gen_did("topic:second-pass-review")?;
    let key = test_data_key(501);
    let actor = key.delegator_did();
    let signer = MessageSigner::new(&key, TEST_NETWORK_ID);

    // 1. Cross-element `(digest_keep, temp_dot)` swap attack is rejected.
    let keep_entry = sign_data_operation(
        EntryOperation::Extend(with_retention(
            Entry::new(topic, vec![Bytes::from("keep-me")], EntryKind::Data),
            NOW_MS + 60_000,
        ))
        .stamped(NOW_MS, actor)?,
        &key,
        NOW_MS,
    )?
    .entry()
    .clone()
    .try_into_storage_entry()?;

    let temp_op = sign_data_operation(
        EntryOperation::Extend(with_retention(
            Entry::new(topic, vec![Bytes::from("temp")], EntryKind::Data),
            NOW_MS + 60_000,
        ))
        .stamped(NOW_MS + 10, actor)?,
        &key,
        NOW_MS + 10,
    )?;
    let temp_dot = temp_op.entry().crdt.dots[0];
    let both = keep_entry.join(temp_op.entry().clone())?;

    let mut dot_retract = Entry::new(topic, vec![Bytes::from("temp")], EntryKind::Data);
    dot_retract.crdt.dots = vec![temp_dot];
    let signed_retract = EntryOperation::Tombstone(dot_retract)
        .stamped(NOW_MS + 11, actor)?
        .with_author_proofs(actor, signer, NOW_MS + 11)?;
    let after_retract = both.operate(NOW_MS + 11, signed_retract, actor)?;
    after_retract
        .clone()
        .validate_admissible_at(NOW_MS + 11, TEST_NETWORK_ID)?;
    assert_eq!(after_retract.data, vec![Bytes::from("keep-me")]);

    let keep_digest = ElementDigest::of(&Bytes::from("keep-me"));
    let mut swapped = after_retract;
    swapped.data.clear();
    swapped.crdt.dots.clear();
    swapped.crdt.tombstones = vec![EntryTombstone {
        element: keep_digest,
        dot: temp_dot,
    }];
    swapped.crdt.proofs.retain(|p| !p.key.is_element_add());
    if let Some(rem_proof) = swapped.crdt.proofs.first_mut() {
        rem_proof.key = DataProofKey::Remove(keep_digest, actor);
    }
    assert!(matches!(
        swapped.validate_admissible_at(NOW_MS + 12, TEST_NETWORK_ID),
        Err(Error::DataEntryWriteUnauthorized)
    ));

    // 2. Compromised long-expired `DelegateeKey` with historical `proof.ts_ms` and current
    //    `claim.version.logical_time_ms` is rejected.
    let expired_sk = crate::ecc::SecretKey::from_bytes(crate::ecc::keccak256(b"expired-session"))?;
    let expired_del =
        crate::delegation::DelegateeKey::new_with_seckey_at(&expired_sk, 5_000, 1_000)?;
    let expired_actor = expired_del.delegator_did();
    let far_now_ms: u128 = 10_000_000_000;
    let forged_modern = EntryOperation::Extend(with_retention(
        Entry::new(topic, vec![Bytes::from("forged-now")], EntryKind::Data),
        far_now_ms + 60_000,
    ))
    .stamped(far_now_ms, expired_actor)?
    .with_author_proofs(
        expired_actor,
        MessageSigner::new(&expired_del, TEST_NETWORK_ID),
        2_000,
    )?
    .entry()
    .clone();
    assert!(matches!(
        forged_modern.validate_admissible_at(far_now_ms, TEST_NETWORK_ID),
        Err(Error::DataEntryWriteUnauthorized)
    ));

    // 3. Same-millisecond HLC counter = 100 (> 64) value retraction succeeds, while replaying that
    //    retraction proof onto a subsequent `counter = 102` re-add in the same millisecond fails.
    let mut high_counter_floor = Some(EntryVersion {
        logical_time_ms: NOW_MS,
        counter: 99,
        actor,
        operation: actor,
    });
    let add_100 = sign_data_operation(
        EntryOperation::Extend(with_retention(
            Entry::new(topic, vec![Bytes::from("burst")], EntryKind::Data),
            NOW_MS + 60_000,
        ))
        .stamped_after(NOW_MS, actor, high_counter_floor)?,
        &key,
        NOW_MS,
    )?
    .entry()
    .clone()
    .try_into_storage_entry()?;
    assert_eq!(add_100.crdt.dots[0].version.counter, 100);
    high_counter_floor = add_100.max_observed_version();

    let raw_tomb = with_retention(
        Entry::new(topic, vec![Bytes::from("burst")], EntryKind::Data),
        NOW_MS + 60_000,
    );
    let retract_v101 = raw_tomb.issue_version_after(NOW_MS, actor, high_counter_floor)?;
    assert_eq!(retract_v101.counter, 101);
    let tomb_101 = EntryOperation::Tombstone(raw_tomb)
        .stamped(NOW_MS, actor)?
        .with_author_proofs_versioned(actor, signer, NOW_MS, Some(retract_v101))?;
    let retracted_101 = add_100.operate(NOW_MS, tomb_101.clone(), actor)?;
    retracted_101
        .clone()
        .validate_admissible_at(NOW_MS, TEST_NETWORK_ID)?;
    assert!(retracted_101.data.is_empty());
    assert_eq!(retracted_101.crdt.proofs.len(), 1);

    let readd_102 = sign_data_operation(
        EntryOperation::Extend(with_retention(
            Entry::new(topic, vec![Bytes::from("burst")], EntryKind::Data),
            NOW_MS + 60_000,
        ))
        .stamped_after(NOW_MS, actor, Some(retract_v101))?,
        &key,
        NOW_MS,
    )?
    .entry()
    .clone()
    .try_into_storage_entry()?;
    let dot_102 = readd_102.crdt.dots[0];
    assert_eq!(dot_102.version.counter, 102);

    // Legitimate join keeps `readd_102` visible (`102 > 100`).
    let joined_legit = retracted_101.clone().join(readd_102.clone())?;
    assert_eq!(joined_legit.data, vec![Bytes::from("burst")]);

    // Out-of-order operation delivery (`tomb_101` arriving AFTER `readd_102`) preserves `readd_102`
    // and keeps the carrier 100% cryptographically admissible (never creating an unsigned tombstone).
    let reordered = readd_102.operate(NOW_MS, tomb_101, actor)?;
    assert_eq!(reordered.data, vec![Bytes::from("burst")]);
    assert_eq!(reordered.crdt.dots, vec![dot_102]);
    assert!(reordered.crdt.tombstones.is_empty());
    reordered.validate_admissible_at(NOW_MS, TEST_NETWORK_ID)?;

    // Forged carrier bumping `tombstone.dot` to `dot_102` under `retract_v101`'s proof is rejected!
    let mut forged_replay_102 = retracted_101;
    forged_replay_102.crdt.tombstones[0].dot = dot_102;
    assert!(matches!(
        forged_replay_102.validate_admissible_at(NOW_MS, TEST_NETWORK_ID),
        Err(Error::DataEntryWriteUnauthorized)
    ));
    Ok(())
}
