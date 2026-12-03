//! Deterministic replay and sleep-free clock tests for [`HandlerCtx`](super::HandlerCtx) and
//! [`SharedRng`](crate::utils::SharedRng).

use std::sync::Arc;

use bytes::Bytes;

use crate::consts::MAX_RELAY_INBOX_TTL_MS;
use crate::delegation::DelegateeKey;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryKind;
use crate::dht::entry::EntryOperation;
use crate::dht::entry::PlacedEntryOperation;
use crate::dht::Chord;
use crate::dht::PeerRing;
use crate::dht::StorageKey;
use crate::ecc::elgamal::impls::secp256k1;
use crate::ecc::keys::Ed25519SecretKey;
use crate::ecc::keys::SigningSecretKey;
use crate::ecc::SecretKey;
use crate::error::Result;
use crate::message::types::AppMessage;
use crate::message::types::EntryMutate;
use crate::message::types::EntryQuery;
use crate::message::HandleMsg;
use crate::message::HandlerCtx;
use crate::message::Message;
use crate::message::MessageHandler;
use crate::message::MessagePayload;
use crate::message::MessageSigner;
use crate::message::Principal;
use crate::storage::MemStorage;
use crate::swarm::SwarmBuilder;
use crate::tests::TEST_NETWORK_ID;
use crate::utils::Clock;
use crate::utils::ManualClock;
use crate::utils::SharedRng;

const INITIAL_MS: u128 = 1_700_000_000_000;

#[test]
fn test_seeded_rng_and_clock_replay_identical_elgamal_keys_and_dht_tokens() -> Result<()> {
    let run_trace = |seed: u64| -> Result<_> {
        let clock = Arc::new(ManualClock::new(INITIAL_MS));
        let rng = SharedRng::seed_from_u64(seed);

        let sender = SecretKey::random_with_rng(&mut rng.lock_rng());
        let recipient = SecretKey::random_with_rng(&mut rng.lock_rng());
        let ed_key = Ed25519SecretKey::random_with_rng(&mut rng.lock_rng()).to_bytes();
        let bls_pk = SigningSecretKey::random_bls12381_with_rng(&mut rng.lock_rng())?
            .public_key()?
            .did();

        let stream_id = rng.next_uuid();
        let ciphertext = secp256k1::encrypt_bytes_with_rng(
            b"deterministic payload across blocks",
            recipient.pubkey(),
            &mut rng.lock_rng(),
        )?;

        let ring =
            PeerRing::new_with_storage(sender.address().into(), 3, Box::new(MemStorage::new()))
                .with_clock(clock)
                .with_rng(rng.clone());
        let peer_did = recipient.address().into();
        ring.admit_connected(peer_did, None)?;
        let jitter = ring.finger_jitter_entropy();
        let stab = format!("{:?}", ring.pre_stabilize()?);
        let fix = format!("{:?}", ring.fix_fingers()?);

        Ok((
            sender.address(),
            recipient.address(),
            ed_key,
            bls_pk,
            stream_id,
            ciphertext,
            jitter,
            stab,
            fix,
        ))
    };

    let first = run_trace(1230)?;
    let second = run_trace(1230)?;
    let different = run_trace(1231)?;

    assert_eq!(first, second, "same seed and clock must replay identically");
    assert_ne!(first, different, "distinct seeds must diverge");
    Ok(())
}

#[tokio::test]
async fn test_handler_ctx_clock_drives_storage_hold_expiry_without_sleeps() -> Result<()> {
    let base_ms = crate::utils::get_epoch_ms();
    let clock = ManualClock::new(base_ms);
    let shared_clock = Arc::new(clock.clone());
    let rng = SharedRng::seed_from_u64(1230);

    let local_sk = SecretKey::random_with_rng(&mut rng.lock_rng());
    let sender_sk = SecretKey::random_with_rng(&mut rng.lock_rng());

    let local_del = DelegateeKey::new_with_seckey(&local_sk)?;
    let sender_del = DelegateeKey::new_with_seckey(&sender_sk)?;

    let swarm = SwarmBuilder::new(
        TEST_NETWORK_ID,
        crate::tests::test_transport(""),
        Box::new(MemStorage::new()),
        local_del.clone(),
    )
    .relay_storage(crate::tests::volatile_relay_storage())
    .relay_replication(crate::tests::ungated_relay_replication())
    .replay_storage(crate::tests::volatile_replay_storage())
    .clock(shared_clock)
    .rng(rng.clone())
    .build();
    let handler = MessageHandler::new(swarm.transport.clone());

    let offline_sk = SecretKey::random_with_rng(&mut rng.lock_rng());

    // Offline relay inbox hold + storage expiry driven purely by ManualClock without sleeps.
    clock.set(base_ms);
    let offline_did = offline_sk.address().into();
    let custom = AppMessage::raw(Bytes::from_static(b"offline-held"));
    let offline_payload = MessagePayload::new_send(
        Message::App(custom.clone()),
        MessageSigner::new(&sender_del, TEST_NETWORK_ID),
        swarm.did(),
        offline_did,
    )?;
    // Single-node ring is responsible for every position; offline_did has no connection, so
    // handling CustomMessage holds it in local relay storage at `clock.now_ms() == base_ms`.
    let hold_ctx = HandlerCtx::new_with_clock(&offline_payload, Principal::Local, &clock);
    handler.handle(&hold_ctx, &custom).await?;

    let inbox_key = StorageKey::inbox_of(offline_did);
    assert!(
        swarm
            .dht
            .live_storage_entry(inbox_key, base_ms + 1_000)
            .await?
            .is_some(),
        "held message must be live at base_ms + 1s"
    );

    // Advance ManualClock past MAX_RELAY_INBOX_TTL_MS: the held entry expires immediately with
    // zero sleeps, and FetchRelayInbox at that HandlerCtx clock observes an empty/expired carrier.
    let after_ttl_ms = base_ms + u128::from(MAX_RELAY_INBOX_TTL_MS) + 1_000;
    clock.set(after_ttl_ms);
    assert!(
        swarm
            .dht
            .live_storage_entry(inbox_key, clock.now_ms())
            .await?
            .is_none(),
        "held message must expire once ManualClock advances past MAX_RELAY_INBOX_TTL_MS"
    );

    let offline_del = DelegateeKey::new_with_seckey(&offline_sk)?;
    let fetch_payload = MessagePayload::new_send(
        Message::EntryQuery(EntryQuery::RelayInbox),
        MessageSigner::new(&offline_del, TEST_NETWORK_ID),
        swarm.did(),
        swarm.did(),
    )?;
    let fetch_ctx = HandlerCtx::new_with_clock(&fetch_payload, Principal::Local, &clock);
    let _ = handler.handle(&fetch_ctx, &EntryQuery::RelayInbox).await;

    // 3. Direct PlacedEntryOperation stamping uses HandlerCtx's ManualClock.
    let now_ms = base_ms + 2_000;
    clock.set(now_ms);
    let resource_did = swarm.did();
    let entry = crate::tests::with_retention(
        Entry::new(resource_did, Vec::new(), EntryKind::Data),
        now_ms + 60_000,
    );
    let op = EntryOperation::Overwrite(entry)
        .stamped(now_ms, swarm.did())?
        .with_author_proofs(
            swarm.did(),
            MessageSigner::new(&local_del, TEST_NETWORK_ID),
            now_ms,
        )?;
    let placed = PlacedEntryOperation {
        placement: resource_did,
        op,
        report: false,
    };
    let op_payload = MessagePayload::new_send(
        Message::EntryMutate(EntryMutate::Placed(placed.clone())),
        MessageSigner::new(&local_del, TEST_NETWORK_ID),
        swarm.did(),
        swarm.did(),
    )?;
    let op_ctx = HandlerCtx::new_with_clock(&op_payload, Principal::Local, &clock);
    handler
        .handle(&op_ctx, &EntryMutate::Placed(placed))
        .await?;

    Ok(())
}

#[cfg(not(target_family = "wasm"))]
#[tracing_test::traced_test]
#[tokio::test]
async fn test_run_prioritized_dht_effects_logs_transient_routing_refusal_at_debug() -> Result<()> {
    use super::CoreEffect;
    use crate::dht::Did;
    use crate::message::types::QueryForTopoInfoSend;

    let session = DelegateeKey::new_with_seckey(&SecretKey::random())?;
    let swarm = SwarmBuilder::new(
        TEST_NETWORK_ID,
        crate::tests::test_transport(""),
        Box::new(MemStorage::new()),
        session,
    )
    .replay_storage(crate::tests::volatile_replay_storage())
    .build();
    let handler = MessageHandler::new(swarm.transport.clone());
    let absent_peer: Did = SecretKey::random().address().into();

    handler
        .run_prioritized_dht_effects(vec![CoreEffect::send_direct_message(
            Message::QueryForTopoInfoSend(QueryForTopoInfoSend::new_for_stab(
                absent_peer,
                uuid::Uuid::new_v4(),
            )),
            absent_peer,
        )])
        .await?;

    logs_assert(|lines: &[&str]| {
        let matches = lines
            .iter()
            .filter(|line| line.contains("Failed on handle multi action"))
            .copied()
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [line] if line.contains("DEBUG") && !line.contains("ERROR") => Ok(()),
            _ => Err(format!(
                "expected one DEBUG 'Failed on handle multi action' log without ERROR, got {matches:?}"
            )),
        }
    });
    Ok(())
}
