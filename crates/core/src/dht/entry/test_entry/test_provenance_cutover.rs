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
            sig: vec![0xff; 65],
        },
    };
    let one_encoded = super::super::provenance::encode_proof_bundle_bounded(
        std::slice::from_ref(&widest_mutation),
        MAX_PROOF_BUNDLE_BYTES,
    )
    .ok_or_else(|| Error::InvalidMessage("single widest proof must encode".into()))?;
    assert!(one_encoded.len() * ENTRY_PROOF_MAX_LEN < MAX_PROOF_BUNDLE_BYTES);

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
        upgrade_ring
            .removal_storage
            .put(&cutover_topic.to_string(), &legacy_record)
            .await?;
        upgrade_ring
            .storage
            .put(&cutover_topic.to_string(), &stale_add_5)
            .await?;

        let held_before_horizon = upgrade_ring
            .live_storage_entry(
                StorageKey::new(EntryKind::Data, cutover_topic),
                cutover_now + 10,
            )
            .await?
            .ok_or_else(|| Error::InvalidMessage("legacy removal still unstable".to_string()))?;
        assert!(held_before_horizon.data.is_empty());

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
        assert!(still_suppressed.data.is_empty());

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
