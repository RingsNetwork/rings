//! Regression tests for E2E stream decryptor authentication before buffering (#4) and
//! per-sender inbox stream isolation, expiry, and tombstone-first eviction (#6).

use rings_core::message::REORDER_DEADLINE;

use super::*;

#[test]
fn test_tampered_frame_followed_by_genuine_frame_recovers() {
    let sender = sender_key();
    let recipient = recipient_key();
    let sender_did: Did = sender.address().into();
    let payload = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let (stream_id, frames) = encrypted(payload, 16, 401);
    assert_eq!(frames.len(), 4);

    // 1. Tampered initial frame 0 fails without occupying a slot; genuine frame 0 recovers.
    let mut decryptor = E2eStreamDecryptor::new(stream_id, sender_did, recipient.clone(), 0);
    let mut bad0 = frames[0].clone();
    bad0.ciphertext[0] ^= 0x80;
    assert!(matches!(
        decryptor.decrypt_next(&bad0, 0),
        Err(E2eError::DecryptionFailed(_))
    ));
    let mut plaintext = decryptor.decrypt_next(&frames[0], 0).unwrap();

    // 2. Tampered contiguous continuation frame 1 fails without blocking genuine frame 1.
    let mut bad1 = frames[1].clone();
    bad1.ciphertext[0] ^= 0x40;
    assert!(matches!(
        decryptor.decrypt_next(&bad1, 0),
        Err(E2eError::DecryptionFailed(_))
    ));
    plaintext.extend_from_slice(&decryptor.decrypt_next(&frames[1], 0).unwrap());

    // 3. Tampered out-of-order continuation frame 3 fails without blocking genuine frame 3.
    let mut bad3 = frames[3].clone();
    bad3.ciphertext[0] ^= 0x20;
    assert!(matches!(
        decryptor.decrypt_next(&bad3, 0),
        Err(E2eError::DecryptionFailed(_))
    ));
    assert!(decryptor.decrypt_next(&frames[3], 0).unwrap().is_empty());
    plaintext.extend_from_slice(&decryptor.decrypt_next(&frames[2], 0).unwrap());
    decryptor.finish().unwrap();
    assert_eq!(plaintext, payload);

    // 4. Tampered pre-initial continuation frame 1 before frame 0 cannot block genuine frame 1.
    let mut pre_decryptor = E2eStreamDecryptor::new(stream_id, sender_did, recipient, 0);
    assert!(pre_decryptor.decrypt_next(&bad1, 0).unwrap().is_empty());
    assert!(pre_decryptor
        .decrypt_next(&frames[1], 0)
        .unwrap()
        .is_empty());
    let mut recovered = pre_decryptor.decrypt_next(&frames[0], 0).unwrap();
    assert_eq!(recovered, &payload[..32]);
    recovered.extend_from_slice(&pre_decryptor.decrypt_next(&frames[2], 0).unwrap());
    recovered.extend_from_slice(&pre_decryptor.decrypt_next(&frames[3], 0).unwrap());
    pre_decryptor.finish().unwrap();
    assert_eq!(recovered, payload);
}

#[test]
fn test_forged_is_final_frame_cannot_truncate_stream() {
    let sender = sender_key();
    let recipient = recipient_key();
    let sender_did: Did = sender.address().into();
    let payload = b"aaaabbbbccccdddd1111222233334444eeeeffffgggghhhh5555666677778888";
    let (stream_id, frames) = encrypted(payload, 16, 402);
    assert_eq!(frames.len(), 4);

    let mut forged_final_1 = frames[1].clone();
    forged_final_1.is_final = true;

    // Case A: Forged is_final after frame 0 is rejected immediately and does not set final_sequence.
    let mut after_root = E2eStreamDecryptor::new(stream_id, sender_did, recipient.clone(), 0);
    let mut pt = after_root.decrypt_next(&frames[0], 0).unwrap();
    assert!(matches!(
        after_root.decrypt_next(&forged_final_1, 0),
        Err(E2eError::DecryptionFailed(_))
    ));
    for frame in &frames[1..] {
        pt.extend_from_slice(&after_root.decrypt_next(frame, 0).unwrap());
    }
    after_root.finish().unwrap();
    assert_eq!(pt, payload);

    // Case B: Forged is_final before frame 0 does not set final_sequence or block higher frames.
    let mut before_root = E2eStreamDecryptor::new(stream_id, sender_did, recipient.clone(), 0);
    assert!(before_root
        .decrypt_next(&forged_final_1, 0)
        .unwrap()
        .is_empty());
    assert!(before_root.decrypt_next(&frames[2], 0).unwrap().is_empty());
    assert!(before_root.decrypt_next(&frames[3], 0).unwrap().is_empty());
    let mut pt_before = before_root.decrypt_next(&frames[0], 0).unwrap();
    pt_before.extend_from_slice(&before_root.decrypt_next(&frames[1], 0).unwrap());
    before_root.finish().unwrap();
    assert_eq!(pt_before, payload);

    // Case C: Forged initial frame with is_final=true cannot close the stream.
    let mut forged_final_0 = frames[0].clone();
    forged_final_0.is_final = true;
    let mut initial_case = E2eStreamDecryptor::new(stream_id, sender_did, recipient, 0);
    assert!(matches!(
        initial_case.decrypt_next(&forged_final_0, 0),
        Err(E2eError::DecryptionFailed(_))
    ));
    let mut pt_init = Vec::new();
    for frame in &frames {
        pt_init.extend_from_slice(&initial_case.decrypt_next(frame, 0).unwrap());
    }
    initial_case.finish().unwrap();
    assert_eq!(pt_init, payload);
}

#[test]
fn test_gap_filled_buffered_plaintext_is_not_lost_on_later_failure() {
    let sender = sender_key();
    let recipient = recipient_key();
    let sender_did: Did = sender.address().into();
    let payload = b"frame-zero-data!frame-one-data!!frame-two-data!!frame-three-end!";
    let (stream_id, frames) = encrypted(payload, 16, 403);
    assert_eq!(frames.len(), 4);

    // Pre-initial: valid seq 1, tampered seq 2, valid seq 3 arrive before seq 0.
    // When seq 0 arrives, seq 0 + seq 1 plaintext must be returned (not lost), tampered seq 2
    // must be dropped, and genuine seq 2 later releases seq 2 + seq 3.
    let mut bad2 = frames[2].clone();
    bad2.ciphertext[0] ^= 0xFF;

    let mut decryptor = E2eStreamDecryptor::new(stream_id, sender_did, recipient, 0);
    assert!(decryptor.decrypt_next(&frames[1], 0).unwrap().is_empty());
    assert!(decryptor.decrypt_next(&bad2, 0).unwrap().is_empty());
    assert!(decryptor.decrypt_next(&frames[3], 0).unwrap().is_empty());

    let first_release = decryptor.decrypt_next(&frames[0], 0).unwrap();
    assert_eq!(first_release, &payload[..32]);

    let second_release = decryptor.decrypt_next(&frames[2], 0).unwrap();
    assert_eq!(second_release, &payload[32..]);
    decryptor.finish().unwrap();
}

#[test]
fn test_noisy_sender_cannot_evict_another_senders_in_progress_stream() {
    let recipient_account = SecretKey::random();
    let recipient_session = DelegateeKey::new_with_seckey(&recipient_account).unwrap();
    let recipient_kem_pk = recipient_session.kem_public_key().unwrap();
    let keys = vec![recipient_session];
    let mut rng = ChaCha20Rng::seed_from_u64(601);

    let victim_account = SecretKey::random();
    let victim_session = DelegateeKey::new_with_seckey(&victim_account).unwrap();
    let victim_did = victim_session.delegator_did();

    let noisy_account = SecretKey::random();
    let noisy_session = DelegateeKey::new_with_seckey(&noisy_account).unwrap();
    let noisy_did = noisy_session.delegator_did();

    let victim_stream_id = uuid::Uuid::new_v4();
    let victim_payload = b"victim-multi-frame-stream-must-survive";
    let victim_frames = encrypt_stream_with_rng(
        victim_payload,
        victim_stream_id,
        victim_session.delegatee_public_key(),
        recipient_kem_pk.clone(),
        10,
        &mut rng,
    )
    .unwrap();
    assert!(victim_frames.len() >= 3);

    let mut inbox = inbox_streams::E2eInboxStreams::default();

    // Victim opens frame 0 of its in-progress stream.
    let first = inbox
        .process_packet(
            victim_did,
            &E2ePacket::StreamFrame(victim_frames[0].clone()),
            &keys,
            1_000,
        )
        .unwrap();
    assert_eq!(first.len(), 1);
    assert!(inbox.has_live_root_secret(victim_did, victim_stream_id));

    // Noisy sender floods more than MAX_ACTIVE_INBOX_STREAMS single-frame streams AND
    // more than MAX_ACTIVE_STREAMS_PER_SENDER live multi-frame streams.
    for _ in 0..(inbox_streams::MAX_ACTIVE_INBOX_STREAMS + 32) {
        let flood_id = uuid::Uuid::new_v4();
        let flood_frames = encrypt_stream_with_rng(
            b"flood",
            flood_id,
            noisy_session.delegatee_public_key(),
            recipient_kem_pk.clone(),
            64,
            &mut rng,
        )
        .unwrap();
        let _ = inbox
            .process_packet(
                noisy_did,
                &E2ePacket::StreamFrame(flood_frames[0].clone()),
                &keys,
                1_000,
            )
            .unwrap();
    }
    for _ in 0..(inbox_streams::MAX_ACTIVE_STREAMS_PER_SENDER + 16) {
        let flood_id = uuid::Uuid::new_v4();
        let flood_frames = encrypt_stream_with_rng(
            b"flood-live-multi-frame",
            flood_id,
            noisy_session.delegatee_public_key(),
            recipient_kem_pk.clone(),
            8,
            &mut rng,
        )
        .unwrap();
        let _ = inbox
            .process_packet(
                noisy_did,
                &E2ePacket::StreamFrame(flood_frames[0].clone()),
                &keys,
                1_000,
            )
            .unwrap();
    }

    // Victim's in-progress stream must still be intact and decrypt all remaining frames.
    assert!(inbox.has_live_root_secret(victim_did, victim_stream_id));
    let mut reassembled = base64::decode(first[0].plaintext.as_ref().unwrap()).unwrap();
    for frame in &victim_frames[1..] {
        let events = inbox
            .process_packet(
                victim_did,
                &E2ePacket::StreamFrame(frame.clone()),
                &keys,
                1_000,
            )
            .unwrap();
        assert_eq!(events.len(), 1);
        reassembled
            .extend_from_slice(&base64::decode(events[0].plaintext.as_ref().unwrap()).unwrap());
    }
    assert_eq!(reassembled, victim_payload);
    assert!(!inbox.has_live_root_secret(victim_did, victim_stream_id));
}

#[test]
fn test_noisy_sender_cannot_evict_another_senders_pending_unkeyed_stream() {
    let recipient_account = SecretKey::random();
    let recipient_session = DelegateeKey::new_with_seckey(&recipient_account).unwrap();
    let recipient_kem_pk = recipient_session.kem_public_key().unwrap();
    let keys = vec![recipient_session];
    let mut rng = ChaCha20Rng::seed_from_u64(602);

    let victim_session = DelegateeKey::new_with_seckey(&SecretKey::random()).unwrap();
    let victim_did = victim_session.delegator_did();
    let noisy_session = DelegateeKey::new_with_seckey(&SecretKey::random()).unwrap();
    let noisy_did = noisy_session.delegator_did();

    let victim_stream_id = uuid::Uuid::new_v4();
    let victim_payload = b"staged-before-frame-zero";
    let victim_frames = encrypt_stream_with_rng(
        victim_payload,
        victim_stream_id,
        victim_session.delegatee_public_key(),
        recipient_kem_pk.clone(),
        12,
        &mut rng,
    )
    .unwrap();
    assert_eq!(victim_frames.len(), 2);

    let mut inbox = inbox_streams::E2eInboxStreams::default();

    // Victim stages frame 1 before frame 0 arrives.
    assert!(inbox
        .process_packet(
            victim_did,
            &E2ePacket::StreamFrame(victim_frames[1].clone()),
            &keys,
            1_000,
        )
        .unwrap()
        .is_empty());
    assert!(inbox.has_pending_stream(victim_did, victim_stream_id));

    // Noisy sender floods more than MAX_PENDING_UNKEYED_STREAMS unkeyed continuations.
    for _ in 0..(inbox_streams::MAX_PENDING_UNKEYED_STREAMS + 16) {
        let flood_id = uuid::Uuid::new_v4();
        let flood_frames = encrypt_stream_with_rng(
            b"flood-pending-stream",
            flood_id,
            noisy_session.delegatee_public_key(),
            recipient_kem_pk.clone(),
            8,
            &mut rng,
        )
        .unwrap();
        let _ = inbox
            .process_packet(
                noisy_did,
                &E2ePacket::StreamFrame(flood_frames[1].clone()),
                &keys,
                1_000,
            )
            .unwrap();
    }

    assert!(inbox.has_pending_stream(victim_did, victim_stream_id));
    let events = inbox
        .process_packet(
            victim_did,
            &E2ePacket::StreamFrame(victim_frames[0].clone()),
            &keys,
            1_000,
        )
        .unwrap();
    assert_eq!(events.len(), 2);
    let reassembled: Vec<u8> = events
        .into_iter()
        .flat_map(|ev| base64::decode(ev.plaintext.unwrap()).unwrap())
        .collect();
    assert_eq!(reassembled, victim_payload);
}

#[test]
fn test_inbox_streams_expire_after_reorder_deadline_and_zeroize_root_secret() {
    let recipient_session = DelegateeKey::new_with_seckey(&SecretKey::random()).unwrap();
    let recipient_kem_pk = recipient_session.kem_public_key().unwrap();
    let keys = vec![recipient_session];
    let sender_session = DelegateeKey::new_with_seckey(&SecretKey::random()).unwrap();
    let sender_did = sender_session.delegator_did();
    let mut rng = ChaCha20Rng::seed_from_u64(603);

    let live_id = uuid::Uuid::new_v4();
    let live_frames = encrypt_stream_with_rng(
        b"expires-if-stalled",
        live_id,
        sender_session.delegatee_public_key(),
        recipient_kem_pk.clone(),
        8,
        &mut rng,
    )
    .unwrap();
    assert!(live_frames.len() >= 2);

    let pending_id = uuid::Uuid::new_v4();
    let pending_frames = encrypt_stream_with_rng(
        b"pending-expires-too",
        pending_id,
        sender_session.delegatee_public_key(),
        recipient_kem_pk,
        8,
        &mut rng,
    )
    .unwrap();

    let mut inbox = inbox_streams::E2eInboxStreams::default();
    let t0 = 10_000_u128;
    let deadline_ms = REORDER_DEADLINE.as_millis();

    assert_eq!(
        inbox
            .process_packet(
                sender_did,
                &E2ePacket::StreamFrame(live_frames[0].clone()),
                &keys,
                t0,
            )
            .unwrap()
            .len(),
        1
    );
    assert!(inbox
        .process_packet(
            sender_did,
            &E2ePacket::StreamFrame(pending_frames[1].clone()),
            &keys,
            t0,
        )
        .unwrap()
        .is_empty());
    assert!(inbox.has_live_root_secret(sender_did, live_id));
    assert!(inbox.has_pending_stream(sender_did, pending_id));

    // Past REORDER_DEADLINE, pruning drops both the stalled live root secret and pending frames.
    assert!(inbox
        .process_packet(
            sender_did,
            &E2ePacket::StreamFrame(live_frames[1].clone()),
            &keys,
            t0 + deadline_ms + 1,
        )
        .unwrap()
        .is_empty());
    assert!(!inbox.has_live_root_secret(sender_did, live_id));
    assert!(!inbox.has_pending_stream(sender_did, pending_id));
}

#[test]
fn test_global_eviction_prefers_tombstones_over_other_senders_live_streams() {
    let recipient_session = DelegateeKey::new_with_seckey(&SecretKey::random()).unwrap();
    let recipient_kem_pk = recipient_session.kem_public_key().unwrap();
    let keys = vec![recipient_session];
    let mut rng = ChaCha20Rng::seed_from_u64(604);

    let victim_session = DelegateeKey::new_with_seckey(&SecretKey::random()).unwrap();
    let victim_did = victim_session.delegator_did();
    let victim_id = uuid::Uuid::new_v4();
    let victim_payload = b"live-stream-beats-tombstones";
    let victim_frames = encrypt_stream_with_rng(
        victim_payload,
        victim_id,
        victim_session.delegatee_public_key(),
        recipient_kem_pk.clone(),
        10,
        &mut rng,
    )
    .unwrap();

    let mut inbox = inbox_streams::E2eInboxStreams::default();

    // Victim opens 1 live multi-frame stream first (oldest entry in active_order).
    let first = inbox
        .process_packet(
            victim_did,
            &E2ePacket::StreamFrame(victim_frames[0].clone()),
            &keys,
            1_000,
        )
        .unwrap();
    assert_eq!(first.len(), 1);

    // Fill the remaining MAX_ACTIVE_INBOX_STREAMS - 1 slots plus overflow using distinct senders
    // creating completed single-frame tombstones (each staying within per-sender cap).
    let senders_needed =
        inbox_streams::MAX_ACTIVE_INBOX_STREAMS / inbox_streams::MAX_ACTIVE_STREAMS_PER_SENDER + 2;
    for _ in 0..senders_needed {
        let sender = DelegateeKey::new_with_seckey(&SecretKey::random()).unwrap();
        let sender_did = sender.delegator_did();
        for _ in 0..inbox_streams::MAX_ACTIVE_STREAMS_PER_SENDER {
            let sid = uuid::Uuid::new_v4();
            let frames = encrypt_stream_with_rng(
                b"done",
                sid,
                sender.delegatee_public_key(),
                recipient_kem_pk.clone(),
                64,
                &mut rng,
            )
            .unwrap();
            let _ = inbox
                .process_packet(
                    sender_did,
                    &E2ePacket::StreamFrame(frames[0].clone()),
                    &keys,
                    1_000,
                )
                .unwrap();
        }
    }

    // Even though victim's live stream was the oldest entry, tombstones were evicted instead.
    assert!(inbox.has_live_root_secret(victim_did, victim_id));
    let mut reassembled = base64::decode(first[0].plaintext.as_ref().unwrap()).unwrap();
    for frame in &victim_frames[1..] {
        let events = inbox
            .process_packet(
                victim_did,
                &E2ePacket::StreamFrame(frame.clone()),
                &keys,
                1_000,
            )
            .unwrap();
        assert_eq!(events.len(), 1);
        reassembled
            .extend_from_slice(&base64::decode(events[0].plaintext.as_ref().unwrap()).unwrap());
    }
    assert_eq!(reassembled, victim_payload);
}
