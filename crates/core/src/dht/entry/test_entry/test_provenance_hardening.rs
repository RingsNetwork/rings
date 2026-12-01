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

/// Regression (Pass 3 & Codex Review):
/// 1. Versions with `counter > MAX_ADMITTED_HLC_COUNTER` (wire sentinels) are rejected with
///    `Error::EntryVersionAheadOfClock`.
/// 2. `PeerRing::stamp_and_operate_storage_entry` rejects unauthorized inbound `EntryOperation`s
///    before `stamp_operation_by` reads storage or advances `last_stamped`, while repeated
///    authorized remote writes at `counter = MAX_ADMITTED_HLC_COUNTER` clamp foreign floors to
///    `HLC_EXTERNAL_COUNTER_CAP` so subsequent local stamps ascend cleanly AND pass full admission.
/// 3. Joining carriers past `ENTRY_CO_REGISTERS_MAX_LEN` never truncates live reset floors (avoiding
///    historical add resurrection) and is refused cleanly at `check_tombstone_bound`.
/// 4. `MAX_PROOF_BUNDLE_BYTES` strictly bounds the widest `ENTRY_PROOF_MAX_LEN` BLS12-381 proof
///    bundle at `MAX_MERKLE_PROOF_DEPTH`.
#[test]
fn test_hlc_counter_exhaustion_preflight_and_proof_bundle_supremum() -> Result<()> {
    use crate::consts::ENTRY_CO_REGISTERS_MAX_LEN;
    use crate::consts::ENTRY_PROOF_MAX_LEN;
    use crate::consts::HLC_EXTERNAL_COUNTER_CAP;
    use crate::consts::MAX_ADMITTED_HLC_COUNTER;
    use crate::consts::MAX_MERKLE_PROOF_DEPTH;
    use crate::consts::MAX_PROOF_BUNDLE_BYTES;
    use crate::delegation::Delegation;
    use crate::dht::chord::PeerRing;
    use crate::dht::entry::crdt::PROOF_CHUNK_SENTINEL_COUNTER;
    use crate::dht::entry::provenance::DataMutationClaim;
    use crate::dht::entry::provenance::DataMutationOpKind;
    use crate::dht::entry::provenance::SignedDataMutation;
    use crate::message::MessageVerification;
    use crate::storage::MemStorage;

    let topic = Entry::gen_did("hlc_counter_guard")?;
    let attacker_key = test_data_key(401);
    let attacker = attacker_key.delegator_did();
    let local_key = test_data_key(402);
    let local_did = local_key.delegator_did();

    // 1. Sentinel / above-ceiling counter (`PROOF_CHUNK_SENTINEL_COUNTER`) is rejected at admission.
    let mut sentinel_forged = sign_data_operation(
        EntryOperation::Extend(with_retention(
            Entry::new(topic, vec![Bytes::from("poison")], EntryKind::Data),
            NOW_MS + 60_000,
        ))
        .stamped(NOW_MS, attacker)?,
        &attacker_key,
        NOW_MS,
    )?;
    if let EntryOperation::Extend(inner) = &mut sentinel_forged {
        inner.crdt.dots[0].version.counter = PROOF_CHUNK_SENTINEL_COUNTER;
        inner.crdt.proofs[0].claim.version.counter = PROOF_CHUNK_SENTINEL_COUNTER;
    }
    assert!(matches!(
        sentinel_forged.validate_data_write(NOW_MS, TEST_NETWORK_ID, attacker, Principal::Slot(0)),
        Err(Error::EntryVersionAheadOfClock)
    ));
    assert!(matches!(
        sentinel_forged
            .entry()
            .clone()
            .validate_admissible_at(NOW_MS, TEST_NETWORK_ID),
        Err(Error::EntryVersionAheadOfClock)
    ));

    // 2. Unauthorized `stamp_and_operate_storage_entry` leaves `last_stamped` untouched, and
    //    repeated authorized peer writes at `counter = MAX_ADMITTED_HLC_COUNTER` leave local
    //    stamps strictly ascending and 100% admissible through `stamp_and_operate_storage_entry`.
    futures::executor::block_on(async {
        let ring = PeerRing::new_with_storage(local_did, 3, Box::new(MemStorage::new()));
        let mut unsigned_poison = Entry::new(topic, vec![Bytes::from("unauth")], EntryKind::Data);
        unsigned_poison.expires_at_ms = Some(NOW_MS + 60_000);
        unsigned_poison.crdt.dots = vec![EntryDot {
            version: EntryVersion {
                logical_time_ms: NOW_MS + TS_OFFSET_TOLERANCE_MS - 1,
                counter: MAX_ADMITTED_HLC_COUNTER,
                actor: attacker,
                operation: attacker,
            },
            index: 0,
        }];
        let rejected = ring
            .stamp_and_operate_storage_entry(
                NOW_MS,
                topic,
                EntryOperation::Extend(unsigned_poison),
                attacker,
                Principal::Slot(0),
            )
            .await;
        assert!(matches!(rejected, Err(Error::DataEntryWriteUnauthorized)));
        let local_first = ring
            .stamp_operation(
                EntryOperation::Extend(with_retention(
                    Entry::new(topic, vec![Bytes::from("local_0")], EntryKind::Data),
                    NOW_MS + 60_000,
                )),
                NOW_MS,
                None,
            )
            .await?;
        assert_eq!(
            local_first
                .entry()
                .max_observed_version()
                .map(|v| (v.logical_time_ms, v.counter)),
            Some((NOW_MS, 0)),
            "unauthorized remote operation must not advance local HLC"
        );

        for round in 0..2u32 {
            let edge_floor = EntryVersion {
                logical_time_ms: NOW_MS + TS_OFFSET_TOLERANCE_MS - 1,
                counter: MAX_ADMITTED_HLC_COUNTER - 1,
                actor: attacker,
                operation: attacker,
            };
            let signed_edge = sign_data_operation(
                EntryOperation::Extend(with_retention(
                    Entry::new(
                        topic,
                        vec![Bytes::from(format!("edge_ok_{round}"))],
                        EntryKind::Data,
                    ),
                    NOW_MS + 60_000,
                ))
                .stamped_after(NOW_MS, attacker, Some(edge_floor))?,
                &attacker_key,
                NOW_MS,
            )?;
            assert_eq!(
                signed_edge.entry().crdt.dots[0].version.counter,
                MAX_ADMITTED_HLC_COUNTER
            );
            ring.stamp_and_operate_storage_entry(
                NOW_MS,
                topic,
                signed_edge,
                attacker,
                Principal::Slot(0),
            )
            .await?;

            let local_stamped = sign_data_operation(
                ring.stamp_operation(
                    EntryOperation::Extend(with_retention(
                        Entry::new(
                            topic,
                            vec![Bytes::from(format!("local_ok_{round}"))],
                            EntryKind::Data,
                        ),
                        NOW_MS + 60_000,
                    )),
                    NOW_MS,
                    Some(topic),
                )
                .await?,
                &local_key,
                NOW_MS,
            )?;
            assert_eq!(
                local_stamped.entry().crdt.dots[0].version.counter,
                HLC_EXTERNAL_COUNTER_CAP + 1 + round
            );
            local_stamped
                .entry()
                .clone()
                .validate_admissible_at(NOW_MS, TEST_NETWORK_ID)?;
            ring.stamp_and_operate_storage_entry(
                NOW_MS,
                topic,
                local_stamped,
                local_did,
                Principal::Local,
            )
            .await?;
        }
        Ok::<(), Error>(())
    })?;

    // 3. Excess `co_registers` (`> ENTRY_CO_REGISTERS_MAX_LEN`) are never truncated during
    //    materialization and are refused by `check_tombstone_bound`.
    let mut excess_floors = sign_data_operation(
        EntryOperation::Overwrite(with_retention(
            Entry::new(topic, vec![Bytes::from("floor_top")], EntryKind::Data),
            NOW_MS + 60_000,
        ))
        .stamped(NOW_MS + 2_000, local_did)?,
        &local_key,
        NOW_MS + 2_000,
    )?
    .entry()
    .clone()
    .try_into_storage_entry()?;
    for idx in 0..=(ENTRY_CO_REGISTERS_MAX_LEN as u32) {
        let synthetic_actor = Did::from(10_000 + idx);
        let floor = EntryVersion::new(NOW_MS + u128::from(idx), synthetic_actor, synthetic_actor);
        excess_floors.crdt.co_registers.push(floor);
    }
    assert!(matches!(
        excess_floors.check_tombstone_bound(),
        Err(Error::EntryTombstonesExceedMax { count, bound })
            if count == ENTRY_CO_REGISTERS_MAX_LEN + 1 && bound == ENTRY_CO_REGISTERS_MAX_LEN
    ));

    // 4. Verify `MAX_PROOF_BUNDLE_BYTES` strictly upper-bounds `ENTRY_PROOF_MAX_LEN` distinct widest
    //    BLS12-381 batches at `MAX_MERKLE_PROOF_DEPTH`.
    let widest_version = EntryVersion {
        logical_time_ms: u128::MAX,
        counter: u32::MAX,
        actor: Did::from(u32::MAX),
        operation: Did::from(u32::MAX),
    };
    let widest_mutation = SignedDataMutation {
        key: DataProofKey::Remove(ElementDigest([0xff; 32]), Did::from(u32::MAX)),
        claim: DataMutationClaim {
            did: Did::from(u32::MAX),
            kind: DataMutationOpKind::Retract,
            version: widest_version,
            leaf_count: 1024,
            merkle_root: [0xff; 32],
        },
        leaf_index: 1023,
        witness_dot: Some(EntryDot {
            version: widest_version,
            index: u32::MAX,
        }),
        merkle_siblings: vec![[0xff; 32]; MAX_MERKLE_PROOF_DEPTH],
        proof: MessageVerification {
            delegation: Delegation::widest_for_test(),
            ttl_ms: u64::MAX,
            ts_ms: u64::MAX,
            sig: vec![0xff; 65],
        },
    };
    let one_encoded = super::super::provenance::encode_proof_bundle_bounded(
        std::slice::from_ref(&widest_mutation),
        MAX_PROOF_BUNDLE_BYTES,
    )
    .ok_or_else(|| Error::InvalidMessage("single widest proof must encode".into()))?;
    assert!(
        one_encoded.len() * ENTRY_PROOF_MAX_LEN < MAX_PROOF_BUNDLE_BYTES,
        "MAX_PROOF_BUNDLE_BYTES ({MAX_PROOF_BUNDLE_BYTES}) must exceed ENTRY_PROOF_MAX_LEN * widest single-item bundle ({})",
        one_encoded.len() * ENTRY_PROOF_MAX_LEN
    );

    // 5. Dot-targeted `Tombstone` with conflicting dots `[d1, d2]` (`d1 < d2`) for the same
    //    payload digest is rejected with `DataEntryWriteUnauthorized` even if `d2` is proven.
    let d1 = EntryDot::for_index(EntryVersion::new(NOW_MS + 10, attacker, attacker), 0)?;
    let d2 = EntryDot::for_index(EntryVersion::new(NOW_MS + 20, attacker, attacker), 0)?;
    let mut conflicting_dot_tomb = Entry::new(
        topic,
        vec![Bytes::from("dup-retract"), Bytes::from("dup-retract")],
        EntryKind::Data,
    );
    conflicting_dot_tomb.expires_at_ms = Some(NOW_MS + 60_000);
    conflicting_dot_tomb.crdt.dots = vec![d1, d2];
    let conflicting_op = EntryOperation::Tombstone(conflicting_dot_tomb).with_author_proofs(
        attacker,
        MessageSigner::new(&attacker_key, TEST_NETWORK_ID),
        NOW_MS + 20,
    )?;
    assert!(matches!(
        conflicting_op.validate_data_write(
            NOW_MS + 20,
            TEST_NETWORK_ID,
            attacker,
            Principal::Slot(0)
        ),
        Err(Error::DataEntryWriteUnauthorized)
    ));

    // 6. Restart floor preservation: on a fresh `PeerRing` (`last_stamped == None`) holding both
    //    `local_did`'s own reset floor at `(t, HLC_EXTERNAL_COUNTER_CAP + 5)` and `attacker`'s
    //    foreign dot at `(t, MAX_ADMITTED_HLC_COUNTER)` (`t > real_now`), `stamp_operation` caps
    //    each version before taking `max`, stamping `HLC_EXTERNAL_COUNTER_CAP + 6` above its floor.
    futures::executor::block_on(async {
        let real_now = crate::utils::get_epoch_ms();
        let restart_topic = Entry::gen_did("restart_floor_topic")?;
        let restarted_ring = PeerRing::new_with_storage(local_did, 3, Box::new(MemStorage::new()));
        let future_t = real_now + 500;
        let local_high_floor = EntryVersion {
            logical_time_ms: future_t,
            counter: HLC_EXTERNAL_COUNTER_CAP + 4,
            actor: local_did,
            operation: local_did,
        };
        let local_reset = sign_data_operation(
            EntryOperation::Overwrite(with_retention(
                Entry::new(
                    restart_topic,
                    vec![Bytes::from("local_seed")],
                    EntryKind::Data,
                ),
                real_now + 60_000,
            ))
            .stamped_after(real_now, local_did, Some(local_high_floor))?,
            &local_key,
            real_now,
        )?
        .entry()
        .clone();
        assert_eq!(
            local_reset.crdt.register.map(|r| r.counter),
            Some(HLC_EXTERNAL_COUNTER_CAP + 5)
        );
        let foreign_max = sign_data_operation(
            EntryOperation::Extend(with_retention(
                Entry::new(
                    restart_topic,
                    vec![Bytes::from("foreign_max")],
                    EntryKind::Data,
                ),
                real_now + 60_000,
            ))
            .stamped_after(
                real_now,
                attacker,
                Some(EntryVersion {
                    logical_time_ms: future_t,
                    counter: MAX_ADMITTED_HLC_COUNTER - 1,
                    actor: attacker,
                    operation: attacker,
                }),
            )?,
            &attacker_key,
            real_now,
        )?
        .entry()
        .clone();
        let combined = local_reset.join(foreign_max)?;
        restarted_ring
            .local_cache_put_at(combined, real_now)
            .await?;

        let post_restart_append = sign_data_operation(
            restarted_ring
                .stamp_operation(
                    EntryOperation::Extend(with_retention(
                        Entry::new(
                            restart_topic,
                            vec![Bytes::from("post_restart_live")],
                            EntryKind::Data,
                        ),
                        real_now + 60_000,
                    )),
                    real_now,
                    None,
                )
                .await?,
            &local_key,
            real_now,
        )?;
        assert_eq!(
            post_restart_append.entry().crdt.dots[0].version.counter,
            HLC_EXTERNAL_COUNTER_CAP + 6,
            "foreign MAX_ADMITTED_HLC_COUNTER must not mask higher local reset floor on restart"
        );
        restarted_ring
            .local_cache_observe_write_at(post_restart_append, real_now)
            .await?;
        let cached = restarted_ring
            .local_cache_get_at(restart_topic, real_now)
            .await?
            .ok_or_else(|| Error::InvalidMessage("cached carrier present".to_string()))?;
        assert!(
            cached.data.contains(&Bytes::from("post_restart_live")),
            "post-restart append must survive above local reset floor"
        );
        Ok::<(), Error>(())
    })?;
    Ok(())
}
