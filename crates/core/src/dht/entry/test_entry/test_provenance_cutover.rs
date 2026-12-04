//! Regression tests for HLC counter bounds, preflight write gating, proof bundle suprema,
//! conflicting dot-tombstone digests, restart floor preservation, and fail-closed upgrade cutover.

use bytes::Bytes;

use super::super::DataProofKey;
use super::super::ElementDigest;
use super::super::Entry;
use super::super::EntryDot;
use super::super::EntryKind;
use super::super::EntryOperation;
use super::super::EntryVersion;
use super::NOW_MS;
use crate::consts::ENTRY_CO_REGISTERS_MAX_LEN;
use crate::consts::ENTRY_PROOF_MAX_LEN;
use crate::consts::HLC_EXTERNAL_COUNTER_CAP;
use crate::consts::MAX_ADMITTED_HLC_COUNTER;
use crate::consts::MAX_MERKLE_PROOF_DEPTH;
use crate::consts::MAX_PROOF_BUNDLE_BYTES;
use crate::consts::TS_OFFSET_TOLERANCE_MS;
use crate::delegation::Delegation;
use crate::dht::chord::PeerRing;
use crate::dht::entry::crdt::PROOF_CHUNK_SENTINEL_COUNTER;
use crate::dht::entry::provenance::DataMutationClaim;
use crate::dht::entry::provenance::DataMutationOpKind;
use crate::dht::entry::provenance::SignedDataMutation;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::message::MessageSigner;
use crate::message::MessageVerification;
use crate::message::Principal;
use crate::storage::MemStorage;
use crate::tests::sign_data_operation;
use crate::tests::test_data_key;
use crate::tests::with_retention;
use crate::tests::TEST_NETWORK_ID;

/// Verify sentinel HLC counter rejection, preflight HLC isolation on unauthorized writes, and
/// admissible local HLC ascent after repeated `MAX_ADMITTED_HLC_COUNTER` peer writes.
#[test]
fn test_hlc_counter_exhaustion_and_preflight_isolation() -> Result<()> {
    let topic = Entry::gen_did("hlc_counter_guard")?;
    let attacker_key = test_data_key(401);
    let attacker = attacker_key.delegator_did();
    let local_key = test_data_key(402);
    let local_did = local_key.delegator_did();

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
            Some((NOW_MS, 0))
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
    })
}

/// Verify excess reset-floor refusal, widest proof-bundle supremum, conflicting dot-tombstone
/// digest rejection, and post-restart local reset-floor preservation against high foreign counters.
#[test]
fn test_floor_bounds_proof_supremum_conflicting_retract_and_restart_floor() -> Result<()> {
    let topic = Entry::gen_did("supremum_and_restart")?;
    let attacker_key = test_data_key(401);
    let attacker = attacker_key.delegator_did();
    let local_key = test_data_key(402);
    let local_did = local_key.delegator_did();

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
        excess_floors.crdt.co_registers.push(EntryVersion::new(
            NOW_MS + u128::from(idx),
            synthetic_actor,
            synthetic_actor,
        ));
    }
    assert!(matches!(
        excess_floors.check_tombstone_bound(),
        Err(Error::EntryTombstonesExceedMax { count, bound })
            if count == ENTRY_CO_REGISTERS_MAX_LEN + 1 && bound == ENTRY_CO_REGISTERS_MAX_LEN
    ));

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
            sig: vec![0xff; crate::ecc::signers::hybrid::HYBRID_SIGNATURE_BYTES],
        },
    };
    let one_encoded = super::super::provenance::encode_proof_bundle_bounded(
        std::slice::from_ref(&widest_mutation),
        MAX_PROOF_BUNDLE_BYTES,
    )
    .ok_or_else(|| Error::InvalidMessage("single widest proof must encode".into()))?;
    // Single widest SLH-DSA-128s + Secp256k1MlDsa44 proof item (`12,379 B < 12,500`).
    assert!(one_encoded.len() < 12_500);
    assert!(one_encoded.len() * crate::consts::ENTRY_DATA_MAX_LEN < MAX_PROOF_BUNDLE_BYTES);
    let shared_slh_batches: Vec<SignedDataMutation> = (0..ENTRY_PROOF_MAX_LEN)
        .map(|idx| {
            let mut item = widest_mutation.clone();
            item.leaf_index = u32::try_from(idx % 1024).unwrap_or(0);
            item.claim.version.counter = u32::try_from(idx).unwrap_or(0);
            item
        })
        .collect();
    let dedup_len = super::super::provenance::encoded_proof_bundle_len(&shared_slh_batches)?;
    assert!(dedup_len < MAX_PROOF_BUNDLE_BYTES);

    let mut widest_classical = widest_mutation.clone();
    widest_classical.proof.delegation = Delegation::widest_classical_for_test();
    let one_classical = super::super::provenance::encode_proof_bundle_bounded(
        std::slice::from_ref(&widest_classical),
        MAX_PROOF_BUNDLE_BYTES,
    )
    .ok_or_else(|| Error::InvalidMessage("single widest classical proof must encode".into()))?;
    assert!(one_classical.len() * crate::consts::ENTRY_DATA_MAX_LEN < MAX_PROOF_BUNDLE_BYTES);

    // Refusal law (#1401): when distinct `SLH-DSA-SHA2-128s` delegations exceed
    // `MAX_PROOF_BUNDLE_BYTES`, `check_tombstone_bound` refuses with `EntryElementsExceedMax`
    // rather than admitting a carrier whose proofs `WireEntryCrdt` would silently truncate.
    let overflow_distinct_count = (MAX_PROOF_BUNDLE_BYTES / one_encoded.len()) + 32;
    let mut overflow_entry = Entry::new(topic, vec![Bytes::from("x")], EntryKind::Data);
    overflow_entry.crdt.proofs = (0..overflow_distinct_count)
        .map(|idx| {
            let mut item = widest_mutation.clone();
            let mut pk_bytes = [0xAAu8; 32];
            pk_bytes[..8].copy_from_slice(&(idx as u64).to_le_bytes());
            item.proof.delegation = Delegation::widest_with_slh_pubkey_for_test(pk_bytes);
            item
        })
        .collect();
    assert!(matches!(
        overflow_entry.check_tombstone_bound(),
        Err(Error::EntryElementsExceedMax { count, bound })
            if count > bound && bound == MAX_PROOF_BUNDLE_BYTES
    ));

    // Unverified pre-admission soundness: even a single proof item carrying an oversized
    // `delegator_signature` (`> MAX_PROOF_BUNDLE_BYTES`) cannot slip past `check_tombstone_bound`.
    let mut single_oversized_sig_entry = Entry::new(topic, vec![Bytes::from("x")], EntryKind::Data);
    let mut single_oversized_item = widest_mutation.clone();
    single_oversized_item.proof.sig = vec![0xEE; MAX_PROOF_BUNDLE_BYTES + 64];
    single_oversized_sig_entry.crdt.proofs = vec![single_oversized_item];
    assert!(matches!(
        single_oversized_sig_entry.check_tombstone_bound(),
        Err(Error::EntryElementsExceedMax { count, bound })
            if count > bound && bound == MAX_PROOF_BUNDLE_BYTES
    ));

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

    futures::executor::block_on(async {
        let real_now = crate::utils::get_epoch_ms();
        let restart_topic = Entry::gen_did("restart_floor_topic")?;
        let restarted_ring = PeerRing::new_with_storage(local_did, 3, Box::new(MemStorage::new()));
        let future_t = real_now + 500;
        let local_reset = sign_data_operation(
            EntryOperation::Overwrite(with_retention(
                Entry::new(
                    restart_topic,
                    vec![Bytes::from("local_seed")],
                    EntryKind::Data,
                ),
                real_now + 60_000,
            ))
            .stamped_after(
                real_now,
                local_did,
                Some(EntryVersion {
                    logical_time_ms: future_t,
                    counter: HLC_EXTERNAL_COUNTER_CAP + 4,
                    actor: local_did,
                    operation: local_did,
                }),
            )?,
            &local_key,
            real_now,
        )?
        .entry()
        .clone();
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
        restarted_ring
            .local_cache_put_at(local_reset.join(foreign_max)?, real_now)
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
            HLC_EXTERNAL_COUNTER_CAP + 6
        );
        restarted_ring
            .local_cache_observe_write_at(post_restart_append, real_now)
            .await?;
        let cached = restarted_ring
            .local_cache_get_at(restart_topic, real_now)
            .await?
            .ok_or_else(|| Error::InvalidMessage("cached carrier present".to_string()))?;
        assert!(cached.data.contains(&Bytes::from("post_restart_live")));
        Ok::<(), Error>(())
    })
}

/// Verify fail-closed upgrade cutover for persisted pre-14 `RemovalRecord`s (`claim.counter == 0`
/// covering `remove_dot.counter == 5`), preventing resurrection until `τ + H + σ` elapses.
#[cfg(not(target_family = "wasm"))]
#[test]
fn test_upgrade_cutover_fails_closed_until_legacy_removal_stabilizes() -> Result<()> {
    use super::super::EntryTombstone;
    use crate::consts::MAX_TTL_MS;
    use crate::dht::RemovalRecord;
    use crate::dht::StorageKey;

    let attacker_key = test_data_key(401);
    let attacker = attacker_key.delegator_did();
    let local_key = test_data_key(402);
    let local_did = local_key.delegator_did();

    futures::executor::block_on(async {
        let cutover_now = crate::utils::get_epoch_ms();
        let cutover_topic = Entry::gen_did("upgrade_cutover_tombstone")?;
        let upgrade_ring = PeerRing::new_with_storage(local_did, 3, Box::new(MemStorage::new()));

        let stale_add_5 = sign_data_operation(
            EntryOperation::Extend(with_retention(
                Entry::new(
                    cutover_topic,
                    vec![Bytes::from("deleted_secret")],
                    EntryKind::Data,
                ),
                cutover_now + 60_000,
            ))
            .stamped_after(
                cutover_now,
                attacker,
                Some(EntryVersion {
                    logical_time_ms: cutover_now,
                    counter: 4,
                    actor: attacker,
                    operation: attacker,
                }),
            )?,
            &attacker_key,
            cutover_now,
        )?
        .entry()
        .clone()
        .try_into_storage_entry()?;
        let dot_5 = stale_add_5.crdt.dots[0];
        assert_eq!(dot_5.version.counter, 5);

        let legacy_tomb_op = EntryOperation::Tombstone(with_retention(
            Entry::new(
                cutover_topic,
                vec![Bytes::from("deleted_secret")],
                EntryKind::Data,
            ),
            cutover_now + 60_000,
        ))
        .stamped(cutover_now, attacker)?
        .with_author_proofs(
            attacker,
            MessageSigner::new(&attacker_key, TEST_NETWORK_ID),
            cutover_now,
        )?;
        let mut legacy_carrier = Entry::new(cutover_topic, Vec::new(), EntryKind::Data);
        legacy_carrier.expires_at_ms = Some(0);
        legacy_carrier.crdt.tombstones =
            vec![EntryTombstone::of(&Bytes::from("deleted_secret"), dot_5)];
        legacy_carrier.crdt.proofs = legacy_tomb_op.entry().crdt.proofs.clone();
        assert_eq!(legacy_carrier.crdt.proofs[0].claim.version.counter, 0);
        assert!(legacy_carrier.has_unproven_data_removals());

        let legacy_record = RemovalRecord::for_test(&legacy_carrier, Principal::Local)
            .ok_or_else(|| Error::InvalidMessage("legacy record present".to_string()))?;
        let uncovered_live = sign_data_operation(
            EntryOperation::Extend(with_retention(
                Entry::new(
                    cutover_topic,
                    vec![Bytes::from("concurrent_live_payload")],
                    EntryKind::Data,
                ),
                cutover_now + u128::from(MAX_TTL_MS),
            ))
            .stamped(cutover_now + 5, local_did)?,
            &local_key,
            cutover_now + 5,
        )?
        .entry()
        .clone();
        let stored_element_side = stale_add_5.join(uncovered_live)?;
        upgrade_ring
            .removal_storage
            .put(&cutover_topic.to_string(), &legacy_record)
            .await?;
        upgrade_ring
            .storage
            .put(&cutover_topic.to_string(), &stored_element_side)
            .await?;

        let held_before_horizon = upgrade_ring
            .live_storage_entry(
                StorageKey::new(EntryKind::Data, cutover_topic),
                cutover_now + 10,
            )
            .await?
            .ok_or_else(|| Error::InvalidMessage("legacy removal still unstable".to_string()))?;
        assert_eq!(held_before_horizon.data, vec![Bytes::from(
            "concurrent_live_payload"
        )]);

        assert!(matches!(
            upgrade_ring
                .join_storage_entry(
                    cutover_now + 10,
                    cutover_topic,
                    stale_add_5,
                    Principal::Slot(0),
                )
                .await,
            Err(Error::DataEntryWriteUnauthorized)
        ));
        let still_suppressed = upgrade_ring
            .live_storage_entry(
                StorageKey::new(EntryKind::Data, cutover_topic),
                cutover_now + 10,
            )
            .await?
            .ok_or_else(|| Error::InvalidMessage("legacy removal still held".to_string()))?;
        assert_eq!(still_suppressed.data, vec![Bytes::from(
            "concurrent_live_payload"
        )]);

        let stable_ms = cutover_now + u128::from(MAX_TTL_MS) + TS_OFFSET_TOLERANCE_MS + 1;
        let fresh_after_horizon = sign_data_operation(
            EntryOperation::Extend(with_retention(
                Entry::new(
                    cutover_topic,
                    vec![Bytes::from("fresh_post_horizon")],
                    EntryKind::Data,
                ),
                stable_ms + 60_000,
            ))
            .stamped(stable_ms, local_did)?,
            &local_key,
            stable_ms,
        )?
        .entry()
        .clone();
        let stored_post_horizon = upgrade_ring
            .join_storage_entry(
                stable_ms,
                cutover_topic,
                fresh_after_horizon,
                Principal::Local,
            )
            .await?;
        assert_eq!(stored_post_horizon.data, vec![Bytes::from(
            "fresh_post_horizon"
        )]);
        Ok::<(), Error>(())
    })
}

/// Regression test: signed `Overwrite`, `Extend`, and dot-`Tombstone` operations carrying
/// `(counter == 0, operation == Did::default())` (`!has_write_witness()`) are rejected before
/// stamping can replace their versions or persist a proofless reset that blocks the topic.
#[cfg(not(target_family = "wasm"))]
#[test]
fn test_unstamped_witness_shape_rejected_without_persisting_proofless_reset() -> Result<()> {
    use crate::dht::PeerRing;
    use crate::dht::StorageKey;
    use crate::message::Principal;
    use crate::storage::MemStorage;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::InvalidMessage(e.to_string()))?;
    rt.block_on(async {
        let now_ms = crate::utils::get_epoch_ms();
        let topic_did = Entry::gen_did("zero-witness-overwrite-regression")?;
        let attacker_key = test_data_key(41);
        let attacker = attacker_key.delegator_did();
        let honest_key = test_data_key(42);
        let honest = honest_key.delegator_did();
        let ring = PeerRing::new_with_storage(honest, 3, Box::new(MemStorage::new()));

        let zero_witness_version = EntryVersion {
            logical_time_ms: now_ms,
            counter: 0,
            actor: attacker,
            operation: Did::default(),
        };

        let mut raw_overwrite = with_retention(
            Entry::new(topic_did, vec![Bytes::from("poison")], EntryKind::Data),
            now_ms + 60_000,
        );
        raw_overwrite.crdt.register = Some(zero_witness_version);
        raw_overwrite.crdt.dots = vec![EntryDot::for_index(zero_witness_version, 0)?];
        assert!(!raw_overwrite.crdt.has_write_witness());
        let signed_zero_overwrite = sign_data_operation(
            EntryOperation::Overwrite(raw_overwrite),
            &attacker_key,
            now_ms,
        )?;

        assert!(matches!(
            ring.stamp_and_operate_storage_entry(
                now_ms,
                topic_did,
                signed_zero_overwrite.clone(),
                attacker,
                Principal::Slot(0),
            )
            .await,
            Err(Error::DataEntryWriteUnauthorized)
        ));
        assert!(matches!(
            ring.operate_storage_entry(
                now_ms,
                topic_did,
                signed_zero_overwrite,
                attacker,
                Principal::Slot(0),
            )
            .await,
            Err(Error::DataEntryWriteUnauthorized)
        ));

        let mut raw_extend = with_retention(
            Entry::new(topic_did, vec![Bytes::from("poison-ext")], EntryKind::Data),
            now_ms + 60_000,
        );
        raw_extend.crdt.dots = vec![EntryDot::for_index(zero_witness_version, 0)?];
        let signed_zero_extend =
            sign_data_operation(EntryOperation::Extend(raw_extend), &attacker_key, now_ms)?;
        assert!(matches!(
            ring.stamp_and_operate_storage_entry(
                now_ms,
                topic_did,
                signed_zero_extend,
                attacker,
                Principal::Slot(0),
            )
            .await,
            Err(Error::DataEntryWriteUnauthorized)
        ));

        let mut raw_dot_tomb = with_retention(
            Entry::new(topic_did, vec![Bytes::from("poison-ext")], EntryKind::Data),
            now_ms + 60_000,
        );
        raw_dot_tomb.crdt.dots = vec![EntryDot::for_index(zero_witness_version, 0)?];
        let signed_zero_tomb = sign_data_operation(
            EntryOperation::Tombstone(raw_dot_tomb),
            &attacker_key,
            now_ms,
        )?;
        assert!(matches!(
            ring.stamp_and_operate_storage_entry(
                now_ms,
                topic_did,
                signed_zero_tomb,
                attacker,
                Principal::Slot(0),
            )
            .await,
            Err(Error::DataEntryWriteUnauthorized)
        ));

        // Slot remains completely clear and subsequent honest writes succeed immediately.
        assert!(ring
            .live_storage_entry(StorageKey::new(EntryKind::Data, topic_did), now_ms)
            .await?
            .is_none());
        let honest_op = sign_data_operation(
            ring.stamp_operation_by(
                EntryOperation::Extend(with_retention(
                    Entry::new(topic_did, vec![Bytes::from("honest-live")], EntryKind::Data),
                    now_ms + 60_000,
                )),
                now_ms,
                honest,
                Some(topic_did),
            )
            .await?,
            &honest_key,
            now_ms,
        )?;
        ring.stamp_and_operate_storage_entry(
            now_ms,
            topic_did,
            honest_op,
            honest,
            Principal::Local,
        )
        .await?;
        let stored = ring
            .live_storage_entry(StorageKey::new(EntryKind::Data, topic_did), now_ms)
            .await?
            .ok_or_else(|| Error::InvalidMessage("honest write stored".to_string()))?;
        assert_eq!(stored.data, vec![Bytes::from("honest-live")]);
        Ok::<(), Error>(())
    })
}

/// Regression test: when an ahead-of-wall value retraction (`t + 1_000`) removes an older add (`t`),
/// restarting at `t + 100` recovers `t + 1_000` from the retained retraction proof claim (both via
/// lookup cache reload and via durable replica placements), preventing old retraction proof replay
/// against a subsequent re-add.
#[cfg(not(target_family = "wasm"))]
#[test]
fn test_retained_retraction_claim_recovers_hlc_floor_after_restart() -> Result<()> {
    use crate::dht::entry::EntryTombstone;
    use crate::dht::PeerRing;
    use crate::message::Principal;
    use crate::storage::MemStorage;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::InvalidMessage(e.to_string()))?;
    rt.block_on(async {
        let now_ms = crate::utils::get_epoch_ms();
        let topic_did = Entry::gen_did("retained-retract-claim-hlc-floor")?;
        let writer_key = test_data_key(43);
        let writer = writer_key.delegator_did();

        let add_op = sign_data_operation(
            EntryOperation::Extend(with_retention(
                Entry::new(topic_did, vec![Bytes::from("secret")], EntryKind::Data),
                now_ms + 60_000,
            ))
            .stamped(now_ms, writer)?,
            &writer_key,
            now_ms,
        )?;
        let initial_carrier = add_op.entry().clone().try_into_storage_entry()?;

        // Value retraction issued with an ahead-of-wall HLC ceiling `now_ms + 1_000` while removing
        // the add dot at `now_ms`.
        let raw_tomb = with_retention(
            Entry::new(topic_did, vec![Bytes::from("secret")], EntryKind::Data),
            now_ms + 60_000,
        );
        let ahead_retract_version = EntryVersion::new(now_ms + 1_000, writer, Did::from(99u32));
        let tomb_op = EntryOperation::Tombstone(raw_tomb).with_author_proofs_versioned(
            writer,
            MessageSigner::new(&writer_key, TEST_NETWORK_ID),
            now_ms,
            Some(ahead_retract_version),
        )?;
        let old_retract_proof = tomb_op.entry().crdt.proofs[0].clone();
        let mut removal_carrier = initial_carrier.operate(now_ms, tomb_op, writer)?;
        assert_eq!(
            removal_carrier.crdt.tombstones[0].dot.version,
            ahead_retract_version
        );
        // Also pin `tombstones[0].dot` back to `now_ms` so Path A & Path B explicitly verify that
        // `max_observed_version()` recovers the higher `proofs[0].claim.version` (`ahead_retract_version`)
        // even when a persisted carrier's tombstone dot sits at an older timestamp (`now_ms`).
        removal_carrier.crdt.tombstones[0].dot.version = initial_carrier.crdt.dots[0].version;
        assert_eq!(
            removal_carrier.crdt.tombstones[0]
                .dot
                .version
                .logical_time_ms,
            now_ms
        );
        assert_eq!(
            removal_carrier.crdt.proofs[0].claim.version,
            ahead_retract_version
        );

        let restart_ms = now_ms + 100;

        // Path A: restarted node reloads `removal_carrier` into `local_cache`, then stamps a re-add.
        let restarted_cached = PeerRing::new_with_storage(writer, 3, Box::new(MemStorage::new()));
        restarted_cached
            .local_cache_put_at(removal_carrier.clone(), restart_ms)
            .await?;
        let readd_cached = sign_data_operation(
            restarted_cached
                .stamp_operation(
                    EntryOperation::Extend(with_retention(
                        Entry::new(topic_did, vec![Bytes::from("secret")], EntryKind::Data),
                        restart_ms + 60_000,
                    )),
                    restart_ms,
                    None,
                )
                .await?,
            &writer_key,
            restart_ms,
        )?;
        let new_dot_cached = readd_cached.entry().crdt.dots[0];
        assert!(new_dot_cached.version > ahead_retract_version);

        // Path B: restarted node holds `removal_carrier` in durable replica storage without a warm
        // fetch cache, then stamps a re-add across affine placements.
        let placements = topic_did.rotate_affine(3)?;
        let restarted_replica = PeerRing::new_with_storage(writer, 3, Box::new(MemStorage::new()));
        restarted_replica
            .join_storage_entry(
                restart_ms,
                placements[1],
                removal_carrier.clone(),
                Principal::Local,
            )
            .await?;
        let readd_replica = sign_data_operation(
            restarted_replica
                .stamp_operation_across_placements(
                    EntryOperation::Extend(with_retention(
                        Entry::new(topic_did, vec![Bytes::from("secret")], EntryKind::Data),
                        restart_ms + 60_000,
                    )),
                    restart_ms,
                    writer,
                    &placements,
                )
                .await?,
            &writer_key,
            restart_ms,
        )?;
        let new_dot_replica = readd_replica.entry().crdt.dots[0];
        assert!(new_dot_replica.version > ahead_retract_version);

        // Replaying the old value-retraction proof (`ahead_retract_version`) forged onto the new add
        // dot is rejected by sync admission and cannot erase the re-added payload.
        let mut replay_carrier = with_retention(
            Entry::new(topic_did, Vec::new(), EntryKind::Data),
            restart_ms + 60_000,
        );
        replay_carrier.crdt.tombstones =
            vec![EntryTombstone::of(&Bytes::from("secret"), new_dot_cached)];
        replay_carrier.crdt.proofs = vec![old_retract_proof];
        assert!(matches!(
            replay_carrier.validate_admissible_at(restart_ms, TEST_NETWORK_ID),
            Err(Error::DataEntryWriteUnauthorized)
        ));
        Ok::<(), Error>(())
    })
}

/// Regression test: when an already-stable pre-cutover `RemovalRecord` coexists on disk with newer
/// live elements (because retirement is lazy), upgrading and recovering `CarrierStore` suppresses
/// only covered stale adds, retires the expired legacy removal on read projection, and preserves
/// the newer live elements intact.
#[cfg(not(target_family = "wasm"))]
#[test]
fn test_upgrade_recovery_retires_expired_legacy_removal_preserving_live_elements() -> Result<()> {
    use crate::consts::MAX_TTL_MS;
    use crate::dht::entry::EntryTombstone;
    use crate::dht::PeerRing;
    use crate::dht::RemovalRecord;
    use crate::dht::StorageKey;
    use crate::message::Principal;
    use crate::storage::MemStorage;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::InvalidMessage(e.to_string()))?;
    rt.block_on(async {
        let legacy_ms: u128 = 10_000;
        let upgrade_now_ms = legacy_ms + u128::from(MAX_TTL_MS) + TS_OFFSET_TOLERANCE_MS + 5_000;
        let recent_add_ms = upgrade_now_ms - 1_000;

        let topic_did = Entry::gen_did("lazy-expired-legacy-removal-preserves-live")?;
        let key_a = test_data_key(44);
        let actor_a = key_a.delegator_did();
        let key_b = test_data_key(45);
        let actor_b = key_b.delegator_did();

        let upgrade_ring = PeerRing::new_with_storage(actor_b, 3, Box::new(MemStorage::new()))
            .with_removal_storage(Box::new(MemStorage::new()));

        // Persisted unretired pre-cutover `RemovalRecord` at `legacy_ms` (`claim.counter == 0`
        // covering `dot_5.counter == 5`), whose stability horizon has already elapsed by
        // `upgrade_now_ms`.
        let mut legacy_dot_5 =
            EntryDot::for_index(EntryVersion::new(legacy_ms, actor_a, Did::from(501u32)), 0)?;
        legacy_dot_5.version.counter = 5;
        let legacy_tomb_op = EntryOperation::Tombstone(with_retention(
            Entry::new(topic_did, vec![Bytes::from("old_deleted")], EntryKind::Data),
            legacy_ms + 60_000,
        ))
        .stamped(legacy_ms, actor_a)?
        .with_author_proofs(
            actor_a,
            MessageSigner::new(&key_a, TEST_NETWORK_ID),
            legacy_ms,
        )?;
        let mut legacy_remove_carrier = Entry::new(topic_did, Vec::new(), EntryKind::Data);
        legacy_remove_carrier.expires_at_ms = Some(0);
        legacy_remove_carrier.crdt.tombstones = vec![EntryTombstone::of(
            &Bytes::from("old_deleted"),
            legacy_dot_5,
        )];
        legacy_remove_carrier.crdt.proofs = legacy_tomb_op.entry().crdt.proofs.clone();
        assert!(legacy_remove_carrier.has_unproven_data_removals());
        let legacy_record = RemovalRecord::for_test(&legacy_remove_carrier, Principal::Local)
            .ok_or_else(|| Error::InvalidMessage("legacy record present".to_string()))?;

        // Newer live element side persisted before upgrade alongside the unretired legacy removal.
        let newer_live_entry = sign_data_operation(
            EntryOperation::Extend(with_retention(
                Entry::new(
                    topic_did,
                    vec![Bytes::from("newer_live_payload")],
                    EntryKind::Data,
                ),
                recent_add_ms + 60_000,
            ))
            .stamped(recent_add_ms, actor_b)?,
            &key_b,
            recent_add_ms,
        )?
        .entry()
        .clone();

        let slot = StorageKey::new(EntryKind::Data, topic_did);
        upgrade_ring
            .removal_storage
            .put(&slot.to_string(), &legacy_record)
            .await?;
        upgrade_ring
            .storage
            .put(&slot.to_string(), &newer_live_entry)
            .await?;

        // Recovery + read at `upgrade_now_ms` retires the expired legacy removal and preserves
        // `newer_live_payload` along with its valid cryptographic proof.
        let recovered = upgrade_ring
            .live_storage_entry(slot, upgrade_now_ms)
            .await?
            .ok_or_else(|| Error::InvalidMessage("newer live payload preserved".to_string()))?;
        assert_eq!(recovered.data, vec![Bytes::from("newer_live_payload")]);
        assert!(recovered.crdt.tombstones.is_empty());
        assert!(!recovered.has_unproven_data_removals());
        recovered.validate_admissible_at(upgrade_now_ms, TEST_NETWORK_ID)?;

        // Subsequent writes at `upgrade_now_ms` succeed cleanly and retain `newer_live_payload`.
        let append_after = sign_data_operation(
            EntryOperation::Extend(with_retention(
                Entry::new(
                    topic_did,
                    vec![Bytes::from("post_upgrade_append")],
                    EntryKind::Data,
                ),
                upgrade_now_ms + 60_000,
            ))
            .stamped(upgrade_now_ms, actor_a)?,
            &key_a,
            upgrade_now_ms,
        )?;
        upgrade_ring
            .stamp_and_operate_storage_entry(
                upgrade_now_ms,
                topic_did,
                append_after,
                actor_a,
                Principal::Slot(0),
            )
            .await?;
        let final_held = upgrade_ring
            .live_storage_entry(slot, upgrade_now_ms)
            .await?
            .ok_or_else(|| Error::InvalidMessage("both live payloads held".to_string()))?;
        assert_eq!(final_held.data, vec![
            Bytes::from("newer_live_payload"),
            Bytes::from("post_upgrade_append"),
        ]);
        Ok::<(), Error>(())
    })
}
