//! Post-quantum hybrid E2E handshake, multi-scheme session-key binding, rotation, and
//! stream-amortized decryption tests (`#928`, `#1402`).

use std::num::NonZeroU64;
use std::time::Duration;

use rand::RngCore;
use rand::SeedableRng;
use rand_chacha::ChaCha20Rng;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use rings_core::delegation::DelegateeKey;
use rings_core::delegation::DelegationBuilder;
use rings_core::ecc::signers;
use rings_core::ecc::SecretKey;

use super::*;

mod kem_rotation;
mod security_regressions;

/// The fixed hybrid KEM secret key the test streams are encrypted to.
fn recipient_key() -> Secp256k1MlKem768SecretKey {
    let k256 =
        SecretKey::try_from("65860affb4b570dba06db294aa7c676f68e04a5bf2721243ad3cbc05a79c68c0")
            .unwrap();
    Secp256k1MlKem768SecretKey::from_parts(k256, &[0x65; 64]).unwrap()
}

/// The fixed session secret key that signs and encrypts the test streams.
fn sender_key() -> SecretKey {
    SecretKey::try_from("1f9275dbafdfba81942eb3330b07f38cbee4ebb86bdc2174af9648d5f5509a54").unwrap()
}

/// The fixed hybrid KEM secret key for the sender in handshake tests.
fn sender_kem_key() -> Secp256k1MlKem768SecretKey {
    Secp256k1MlKem768SecretKey::from_parts(sender_key(), &[0x1f; 64]).unwrap()
}

/// A fresh stream of `payload` from [`sender_key`] to [`recipient_key`] in frames of at most
/// `frame_len` plaintext bytes, encrypted with the randomness of `seed`: its id and frames.
fn encrypted(payload: &[u8], frame_len: usize, seed: u64) -> (E2eStreamId, Vec<E2eStreamFrame>) {
    let stream_id = uuid::Uuid::new_v4();
    let frames = encrypt_stream_with_rng(
        payload,
        stream_id,
        sender_key().address().into(),
        recipient_key().public_key().unwrap(),
        frame_len,
        &mut ChaCha20Rng::seed_from_u64(seed),
    )
    .unwrap();
    (stream_id, frames)
}

#[test]
fn test_public_key_must_match_did() {
    let sender = sender_key();
    let recipient = recipient_key();

    assert!(ensure_public_key_matches_did(sender.pubkey(), sender.address().into()).is_ok());
    assert!(matches!(
        ensure_public_key_matches_did(sender.pubkey(), recipient.secp256k1().address().into()),
        Err(E2eError::PublicKeyDidMismatch { .. })
    ));
}

#[test]
fn test_handshake_messages_verify_signed_delegatee_owner() {
    let sender = sender_kem_key();
    let recipient = recipient_key();
    let request = E2eHandshakeRequest::new(sender.public_key().unwrap());
    let response = E2eHandshakeResponse::new(recipient.public_key().unwrap());

    request
        .verify_requester(sender.secp256k1().address().into())
        .unwrap();
    response
        .verify_responder(recipient.secp256k1().address().into())
        .unwrap();
    assert!(request
        .verify_requester(recipient.secp256k1().address().into())
        .is_err());
    assert!(response
        .verify_responder(sender.secp256k1().address().into())
        .is_err());
}

#[test]
fn test_round_trip_random_binary_payloads_and_frame_sizes() {
    let sender = sender_key();
    let recipient = recipient_key();
    let recipient_pk = recipient.public_key().unwrap();
    let mut rng = ChaCha20Rng::seed_from_u64(608);
    let payload_lens = [0usize, 1, 15, 16, 17, 31, 32, 255, 1024, 4097];
    const SEVERAL_BLOCKS: usize = 64;
    const _: () = assert!(
        SEVERAL_BLOCKS > E2E_PLAINTEXT_BLOCK_LEN
            && !SEVERAL_BLOCKS.is_multiple_of(E2E_PLAINTEXT_BLOCK_LEN)
    );
    let frame_limits = [1usize, E2E_PLAINTEXT_BLOCK_LEN, SEVERAL_BLOCKS, 511];

    for payload_len in payload_lens {
        for frame_limit in frame_limits {
            let mut payload = vec![0u8; payload_len];
            rng.fill_bytes(&mut payload);
            let stream_id = uuid::Uuid::new_v4();

            let frames = encrypt_stream_with_rng(
                &payload,
                stream_id,
                sender.address().into(),
                recipient_pk.clone(),
                frame_limit,
                &mut rng,
            )
            .unwrap();
            assert_eq!(
                frames.len(),
                payload_len.div_ceil(frame_limit.max(1)).max(1)
            );
            assert!(frames[0].kem_capsule().is_some());
            assert!(frames[1..].iter().all(|f| f.kem_capsule().is_none()));
            assert_eq!(
                decrypt_stream(
                    &frames,
                    stream_id,
                    sender.address().into(),
                    recipient.clone(),
                )
                .unwrap(),
                payload
            );
        }
    }
}

#[test]
fn test_empty_plaintext_sends_final_stream_frame() {
    let sender = sender_key();
    let recipient = recipient_key();

    let (stream_id, frames) = encrypted(&[], 8, 7);

    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].stream_id, stream_id);
    assert_eq!(frames[0].sequence(), 0);
    assert!(frames[0].kem_capsule().is_some());
    assert!(frames[0].is_final);
    assert_eq!(
        decrypt_stream(&frames, stream_id, sender.address().into(), recipient).unwrap(),
        Vec::<u8>::new()
    );
}

#[test]
fn test_streaming_decryptor_accepts_ordered_final_frame() {
    let sender = sender_key();
    let recipient = recipient_key();
    let stream_id = uuid::Uuid::new_v4();
    let mut rng = ChaCha20Rng::seed_from_u64(42);
    let mut encryptor = E2eStreamEncryptor::new(
        stream_id,
        sender.address().into(),
        recipient.public_key().unwrap(),
    )
    .unwrap();

    let first = encryptor.encrypt_next(b"\0hello", &mut rng).unwrap();
    let second = encryptor.encrypt_final(b"\xFFworld", &mut rng).unwrap();
    assert!(first.kem_capsule().is_some());
    assert!(second.kem_capsule().is_none());

    let mut decryptor = E2eStreamDecryptor::new(stream_id, sender.address().into(), recipient, 0);

    let mut plaintext = decryptor.decrypt_next(&first, 0).unwrap();
    plaintext.extend_from_slice(&decryptor.decrypt_next(&second, 0).unwrap());
    decryptor.finish().unwrap();

    assert_eq!(plaintext, b"\0hello\xFFworld");
}

#[test]
fn test_truncation_is_rejected_without_final_frame() {
    let sender = sender_key();
    let recipient = recipient_key();
    let payload = vec![9u8; 96];
    let (stream_id, mut frames) = encrypted(&payload, 16, 9);

    frames.pop();

    assert!(matches!(
        decrypt_stream(&frames, stream_id, sender.address().into(), recipient),
        Err(E2eError::MissingFinalFrame)
    ));
}

#[test]
fn test_reordered_frames_are_buffered_until_contiguous() {
    let sender = sender_key();
    let recipient = recipient_key();
    let payload = vec![10u8; 96];
    let (stream_id, mut frames) = encrypted(&payload, 16, 10);

    frames.swap(0, 1);

    assert_eq!(
        decrypt_stream(&frames, stream_id, sender.address().into(), recipient).unwrap(),
        payload
    );
}

#[test]
fn test_replayed_consumed_frame_is_idempotent() {
    let sender = sender_key();
    let recipient = recipient_key();
    let payload = vec![16u8; 96];
    let (stream_id, frames) = encrypted(&payload, 16, 16);
    let final_frame = frames.last().unwrap().clone();
    let mut decryptor = E2eStreamDecryptor::new(stream_id, sender.address().into(), recipient, 0);
    let mut plaintext = Vec::new();

    plaintext.extend_from_slice(&decryptor.decrypt_next(&frames[0], 0).unwrap());
    assert_eq!(
        decryptor.decrypt_next(&frames[0], 0).unwrap(),
        Vec::<u8>::new()
    );

    for frame in &frames[1..] {
        plaintext.extend_from_slice(&decryptor.decrypt_next(frame, 0).unwrap());
    }
    decryptor.finish().unwrap();

    assert_eq!(
        decryptor.decrypt_next(&final_frame, 0).unwrap(),
        Vec::<u8>::new()
    );
    assert_eq!(plaintext, payload);
}

#[test]
fn test_replayed_buffered_frame_is_idempotent() {
    let sender = sender_key();
    let recipient = recipient_key();
    let payload = vec![17u8; 96];
    let (stream_id, frames) = encrypted(&payload, 16, 17);
    let mut decryptor = E2eStreamDecryptor::new(stream_id, sender.address().into(), recipient, 0);
    let mut plaintext = Vec::new();

    assert_eq!(
        decryptor.decrypt_next(&frames[1], 0).unwrap(),
        Vec::<u8>::new()
    );
    assert_eq!(
        decryptor.decrypt_next(&frames[1], 0).unwrap(),
        Vec::<u8>::new()
    );

    for frame in &frames {
        plaintext.extend_from_slice(&decryptor.decrypt_next(frame, 0).unwrap());
    }
    decryptor.finish().unwrap();

    assert_eq!(plaintext, payload);
}

#[test]
fn test_future_frame_outside_reorder_window_is_rejected() {
    let sender = sender_key();
    let recipient = recipient_key();
    let (stream_id, frames) = encrypted(&[18u8; 5], 1, 18);
    let mut decryptor = E2eStreamDecryptor::new(stream_id, sender.address().into(), recipient, 0)
        .with_reorder_window(2);

    assert!(matches!(
        decryptor.decrypt_next(&frames[3], 0),
        Err(E2eError::FrameReorderWindowExceeded {
            next_sequence: 0,
            actual: 3,
            window: 2
        })
    ));
}

#[test]
fn test_final_frame_can_arrive_before_gap_is_filled() {
    let sender = sender_key();
    let recipient = recipient_key();
    let payload = vec![14u8; 96];
    let (stream_id, mut frames) = encrypted(&payload, 16, 14);
    frames.rotate_right(1);

    let mut decryptor = E2eStreamDecryptor::new(stream_id, sender.address().into(), recipient, 0);
    let mut plaintext = Vec::new();

    assert_eq!(
        decryptor.decrypt_next(&frames[0], 0).unwrap(),
        Vec::<u8>::new()
    );
    assert!(matches!(
        decryptor.finish(),
        Err(E2eError::MissingFinalFrame)
    ));

    for frame in &frames[1..] {
        plaintext.extend_from_slice(&decryptor.decrypt_next(frame, 0).unwrap());
    }
    decryptor.finish().unwrap();

    assert_eq!(plaintext, payload);
}

#[test]
fn test_frame_after_buffered_final_is_rejected() {
    let sender = sender_key();
    let recipient = recipient_key();
    let (stream_id, frames) = encrypted(&[15u8; 96], 16, 15);
    let final_frame = frames.last().unwrap();
    let mut frame_after_final = frames[1].clone();
    frame_after_final.position = E2eFramePosition::Continuation {
        sequence: NonZeroU64::new(final_frame.sequence().checked_add(1).unwrap()).unwrap(),
    };

    let mut decryptor = E2eStreamDecryptor::new(stream_id, sender.address().into(), recipient, 0);
    assert_eq!(decryptor.decrypt_next(&frames[0], 0).unwrap().len(), 16);
    assert_eq!(
        decryptor.decrypt_next(final_frame, 0).unwrap(),
        Vec::<u8>::new()
    );
    assert!(matches!(
        decryptor.decrypt_next(&frame_after_final, 0),
        Err(E2eError::FrameAfterFinal)
    ));
}

#[test]
fn test_wrong_stream_id_is_rejected() {
    let sender = sender_key();
    let recipient = recipient_key();
    let (_, frames) = encrypted(b"wrong-stream", 16, 19);
    let wrong_id = uuid::Uuid::new_v4();

    assert!(matches!(
        decrypt_stream(&frames, wrong_id, sender.address().into(), recipient),
        Err(E2eError::StreamIdMismatch { .. })
    ));
}

#[test]
fn test_forged_sender_public_key_is_rejected() {
    let sender = sender_key();
    let recipient = recipient_key();
    let (stream_id, mut frames) = encrypted(b"forged-sender", 16, 20);
    frames[0].sender_delegatee = recipient.secp256k1().address().into();

    assert!(matches!(
        decrypt_stream(&frames, stream_id, sender.address().into(), recipient),
        Err(E2eError::PublicKeyDidMismatch { .. })
    ));
}

/// The stall deadline of the stall tests, in milliseconds.
const STALL_MS: u128 = 1_000;

/// A stream of five frames of `payload`, and a decryptor for it created at time 0 with the
/// stall deadline [`STALL_MS`].
fn stalling_stream(payload: &[u8]) -> (Vec<E2eStreamFrame>, E2eStreamDecryptor) {
    let sender = sender_key();
    let recipient = recipient_key();
    let (stream_id, frames) = encrypted(payload, 16, 23);
    assert_eq!(frames.len(), 5);
    let decryptor = E2eStreamDecryptor::new(stream_id, sender.address().into(), recipient, 0)
        .with_stall_deadline(Duration::from_millis(STALL_MS as u64));
    (frames, decryptor)
}

#[test]
fn test_a_lost_frame_stalls_the_stream_after_its_prefix() {
    let payload: Vec<u8> = (0..80).collect();
    for lost in 0..5u64 {
        let (frames, mut decryptor) = stalling_stream(&payload);
        let mut plaintext = Vec::new();
        for frame in frames.iter().filter(|frame| frame.sequence() != lost) {
            plaintext.extend(decryptor.decrypt_next(frame, 10).unwrap());
        }
        let prefix_len = usize::try_from(lost).unwrap() * 16;
        assert_eq!(plaintext, payload[..prefix_len], "frame {lost} lost");
        assert!(decryptor.check(STALL_MS).is_ok(), "within its deadline");
        assert!(
            matches!(
                decryptor.check(11 + STALL_MS),
                Err(E2eError::StreamStalled { next_sequence, .. }) if next_sequence == lost
            ),
            "frame {lost} lost: the stream stalls at it"
        );
    }
}

#[test]
fn test_progress_restarts_the_stall_deadline_and_completion_ends_it() {
    let payload: Vec<u8> = (0..80).collect();
    let (frames, mut decryptor) = stalling_stream(&payload);
    let mut plaintext = decryptor.decrypt_next(&frames[0], STALL_MS).unwrap();
    assert!(decryptor
        .decrypt_next(&frames[2], STALL_MS)
        .unwrap()
        .is_empty());
    plaintext.extend(decryptor.decrypt_next(&frames[1], 2 * STALL_MS).unwrap());
    let (late, mut stalled) = stalling_stream(&payload);
    assert!(stalled.decrypt_next(&late[1], 0).unwrap().is_empty());
    assert!(matches!(
        stalled.decrypt_next(&late[2], STALL_MS + 1),
        Err(E2eError::StreamStalled {
            next_sequence: 0,
            buffered: 2,
            ..
        })
    ));
    for frame in &frames[3..] {
        plaintext.extend(decryptor.decrypt_next(frame, 2 * STALL_MS).unwrap());
    }
    decryptor.finish().unwrap();
    assert_eq!(plaintext, payload);
    assert!(
        decryptor.check(u128::MAX).is_ok(),
        "a complete stream never stalls"
    );
}

#[test]
fn test_pq_stream_frame_rejects_ciphertext_bitflip_sequence_swap_and_stream_transplant() {
    let sender = sender_key();
    let recipient = recipient_key();
    let sender_did: Did = sender.address().into();
    let payload = b"authenticated stream frames resist tampering";
    let (stream_id, frames) = encrypted(payload, 16, 77);
    assert!(frames.len() >= 3);
    assert!(frames.iter().all(|f| f.ciphertext_blocks() >= 1));

    let mut flipped = frames.clone();
    flipped[0].ciphertext[0] ^= 0x01;
    assert!(matches!(
        decrypt_stream(&flipped, stream_id, sender_did, recipient.clone()),
        Err(E2eError::DecryptionFailed(_))
    ));

    let mut swapped_sequence = frames.clone();
    swapped_sequence.swap(1, 2);
    let pos1 = swapped_sequence[1].position.clone();
    let pos2 = swapped_sequence[2].position.clone();
    swapped_sequence[1].position = pos2;
    swapped_sequence[2].position = pos1;
    swapped_sequence[1].is_final = false;
    swapped_sequence[2].is_final = true;
    assert!(matches!(
        decrypt_stream(&swapped_sequence, stream_id, sender_did, recipient.clone()),
        Err(E2eError::DecryptionFailed(_))
    ));

    let other_stream_id = uuid::Uuid::new_v4();
    let mut transplanted = frames;
    for frame in &mut transplanted {
        frame.stream_id = other_stream_id;
    }
    assert!(matches!(
        decrypt_stream(&transplanted, other_stream_id, sender_did, recipient),
        Err(E2eError::DecryptionFailed(_))
    ));
}

#[test]
fn test_e2e_protocol_accepts_non_secp256k1_delegator_account_and_rejects_delegatee_spoofing() {
    let delegator_entity = "17a6afd392fcbe4ac9270a599a9c5732c4f838ce35ea2234d389d8f0c367f3f5dcab906352e27289002c7f2c96039ddce7c1b5aad8b87ba94984d4c8b4f95702";
    let signing_key =
        SecretKey::try_from("2544acda37415a476d42312969926dc48e529867036cec71922d4177ea9c1038")
            .unwrap();
    let mut builder = DelegationBuilder::new(delegator_entity.to_string(), "secp256r1".to_string());
    let proof = builder.unsigned_proof().unwrap();
    let sig = signers::secp256r1::sign(&signing_key, &signers::secp256r1::hash(proof.as_bytes()))
        .unwrap();
    builder = builder.set_delegator_signature(sig.to_vec());
    let sender_session = builder.build().unwrap();
    assert!(
        sender_session.delegation().delegator_pubkey().is_err(),
        "secp256r1 account has no secp256k1 delegator pubkey"
    );

    let sender_account_did = sender_session.delegator_did();
    let sender_delegatee_did = sender_session.delegation().delegatee_did();
    assert_ne!(sender_account_did, sender_delegatee_did);

    let receiver_did = Did::from(recipient_key().secp256k1().address());
    let protocol = E2eProtocol;

    let sender_kem_digest = sender_session.delegation().delegatee_kem_digest();
    let handshake_packet = E2ePacket::HandshakeRequest(E2eHandshakeRequest::new(
        sender_session.kem_public_key().unwrap(),
    ));
    let wire_bytes = handshake_packet.encode().unwrap();
    let decoded = protocol
        .decode(Wire {
            from: sender_account_did,
            origin_delegatee: sender_delegatee_did,
            origin_kem_digest: sender_kem_digest,
            me: receiver_did,
            payload: wire_bytes.as_ref(),
        })
        .expect("secp256r1 account handshake bound to session delegatee must verify");
    let transition = protocol.step(
        Ctx {
            did: receiver_did,
            state: &(),
        },
        decoded,
    );
    assert_eq!(transition.effects, vec![
        E2eEffect::RecordEvent {
            from: sender_account_did,
            packet: handshake_packet,
        },
        E2eEffect::ReplyHandshake {
            to: sender_account_did,
        },
    ]);

    let spoofed_session = DelegateeKey::new_with_seckey(&SecretKey::random()).unwrap();
    assert!(
        protocol
            .decode(Wire {
                from: sender_account_did,
                origin_delegatee: spoofed_session.delegation().delegatee_did(),
                origin_kem_digest: spoofed_session.delegation().delegatee_kem_digest(),
                me: receiver_did,
                payload: wire_bytes.as_ref(),
            })
            .is_err(),
        "handshake carrying a KEM key not committed to wire.origin_kem_digest must be rejected"
    );

    let stream_frames = encrypt_stream_with_rng(
        b"delegatee-bound stream frame",
        uuid::Uuid::new_v4(),
        sender_session.delegatee_did(),
        recipient_key().public_key().unwrap(),
        32,
        &mut ChaCha20Rng::seed_from_u64(518),
    )
    .unwrap();
    let stream_wire = E2ePacket::StreamFrame(stream_frames[0].clone())
        .encode()
        .unwrap();
    assert!(
        protocol
            .decode(Wire {
                from: sender_account_did,
                origin_delegatee: spoofed_session.delegation().delegatee_did(),
                origin_kem_digest: spoofed_session.delegation().delegatee_kem_digest(),
                me: receiver_did,
                payload: stream_wire.as_ref(),
            })
            .is_err(),
        "stream frame carrying a sender_public_key that does not hash to wire.origin_delegatee must be rejected"
    );

    // Rogue ML-KEM-768 substitution under the exact same secp256k1 delegatee DID MUST fail!
    let rogue_kem_pk = Secp256k1MlKem768PublicKey::new(
        sender_session.delegatee_public_key(),
        Secp256k1MlKem768SecretKey::random()
            .unwrap()
            .public_key()
            .unwrap()
            .ml_kem_768()
            .clone(),
    )
    .unwrap();
    let rogue_wire = E2ePacket::HandshakeRequest(E2eHandshakeRequest::new(rogue_kem_pk))
        .encode()
        .unwrap();
    assert!(
        protocol
            .decode(Wire {
                from: sender_account_did,
                origin_delegatee: sender_delegatee_did,
                origin_kem_digest: sender_kem_digest,
                me: receiver_did,
                payload: rogue_wire.as_ref(),
            })
            .is_err(),
        "rogue ML-KEM-768 key under matching secp256k1 DID must fail Delegation KEM commitment"
    );
}

#[test]
fn test_session_key_rotation_decrypts_inflight_frames_with_retained_delegatee_key() {
    let sender_account = SecretKey::random();
    let sender_session = DelegateeKey::new_with_seckey(&sender_account).unwrap();
    let recipient_account = SecretKey::random();
    let old_recipient_session = DelegateeKey::new_with_seckey(&recipient_account).unwrap();
    let rotated_recipient_session = DelegateeKey::new_with_seckey(&recipient_account).unwrap();
    assert_ne!(
        old_recipient_session.delegatee_public_key(),
        rotated_recipient_session.delegatee_public_key()
    );

    let mut rng = ChaCha20Rng::seed_from_u64(909);
    let stream_id = uuid::Uuid::new_v4();
    let body = b"in-flight encrypted stream across session key rotation";
    let frames = encrypt_stream_with_rng(
        body,
        stream_id,
        sender_session.delegatee_did(),
        old_recipient_session.kem_public_key().unwrap(),
        12,
        &mut rng,
    )
    .unwrap();
    assert!(frames.len() > 2);

    // Decryptor holds [rotated_active_key, retained_old_key], matching Processor::decryption_keys_at.
    let mut decryptor = E2eStreamDecryptor::with_delegatee_keys(
        stream_id,
        sender_session.delegation().delegatee_did(),
        vec![
            rotated_recipient_session.clone(),
            old_recipient_session.clone(),
        ],
        0,
    );
    let mut plaintext = Vec::new();
    for frame in &frames {
        plaintext.extend_from_slice(&decryptor.decrypt_next(frame, 0).unwrap());
    }
    decryptor.finish().unwrap();
    assert_eq!(plaintext, body);

    // Once the old session key expires out of the retained ring, frames encrypted to it fail closed.
    let mut expired_decryptor = E2eStreamDecryptor::with_delegatee_keys(
        stream_id,
        sender_session.delegation().delegatee_did(),
        vec![rotated_recipient_session],
        0,
    );
    assert!(matches!(
        expired_decryptor.decrypt_next(&frames[0], 0),
        Err(E2eError::RecipientKeyUnavailable { .. })
    ));
}

#[test]
fn test_e2e_inbox_byte_budget_and_out_of_order_host_event_decryption_across_rotation() {
    let sender_account = SecretKey::random();
    let sender_session = DelegateeKey::new_with_seckey(&sender_account).unwrap();
    let recipient_account = SecretKey::random();
    let old_recipient_session = DelegateeKey::new_with_seckey(&recipient_account).unwrap();
    let rotated_recipient_session = DelegateeKey::new_with_seckey(&recipient_account).unwrap();

    // F-03: Oversized (> 1 MiB + 16) or truncated (< 16) ciphertexts are rejected on decode.
    let mut rng = ChaCha20Rng::seed_from_u64(404);
    let stream_id = uuid::Uuid::new_v4();
    let valid_frames = encrypt_stream_with_rng(
        b"host-decrypted across rotation",
        stream_id,
        sender_session.delegatee_did(),
        old_recipient_session.kem_public_key().unwrap(),
        10,
        &mut rng,
    )
    .unwrap();
    assert!(valid_frames.len() > 2);

    let mut truncated = valid_frames[0].clone();
    truncated.ciphertext.truncate(E2E_AEAD_TAG_LEN - 1);
    let raw_truncated = rings_codec::serialize(&E2ePacket::StreamFrame(truncated)).unwrap();
    assert!(matches!(
        E2ePacket::decode(&raw_truncated),
        Err(E2eError::CiphertextSizeOutOfBounds { .. })
    ));

    let mut oversized = valid_frames[0].clone();
    oversized.ciphertext = vec![0xAA; MAX_E2E_FRAME_CIPHERTEXT_BYTES + 1];
    let raw_oversized = rings_codec::serialize(&E2ePacket::StreamFrame(oversized)).unwrap();
    assert!(matches!(
        E2ePacket::decode(&raw_oversized),
        Err(E2eError::CiphertextSizeOutOfBounds { .. })
    ));

    // F-04 & PQ stream amortization: `E2eInboxStreams` decrypts even when continuation frames
    // (`sequence >= 1`) arrive BEFORE initial frame `0`, emitting Base64 `plaintext`, `kem_capsule`
    // on frame `0` (`None` on continuations), and dropping tampered frames!
    let key_ring = vec![
        rotated_recipient_session.clone(),
        old_recipient_session.clone(),
    ];
    let mut stream_state = inbox_streams::E2eInboxStreams::default();
    let mut emitted_events = Vec::new();
    for frame in valid_frames.iter().rev() {
        let batch = stream_state
            .process_packet(
                sender_session.delegator_did(),
                &E2ePacket::StreamFrame(frame.clone()),
                &key_ring,
                0,
            )
            .unwrap();
        emitted_events.extend(batch);
    }
    assert_eq!(emitted_events.len(), valid_frames.len());
    emitted_events.sort_by_key(|ev| ev.sequence);
    assert!(emitted_events[0].kem_capsule.is_some());
    assert!(emitted_events[1..]
        .iter()
        .all(|ev| ev.kem_capsule.is_none()));
    let reassembled: Vec<u8> = emitted_events
        .into_iter()
        .flat_map(|ev| base64::decode(ev.plaintext.unwrap()).unwrap())
        .collect();
    assert_eq!(reassembled, b"host-decrypted across rotation");

    let mut tampered = valid_frames[0].clone();
    tampered.ciphertext[0] ^= 0xFF;
    assert!(
        stream_state
            .process_packet(
                sender_session.delegator_did(),
                &E2ePacket::StreamFrame(tampered),
                &key_ring,
                0,
            )
            .unwrap()
            .is_empty(),
        "tampered AEAD frame must never enter E2eInbox"
    );

    // F-03: `E2eInbox` enforces `MAX_E2E_INBOX_BYTES` (16 MiB) even well below `4096` events,
    // incrementing `dropped` and recovering capacity cleanly after `take()`.
    let inbox = E2eInbox::default();
    let big_b64 = "A".repeat(512 * 1024);
    for seq in 0..40_u64 {
        inbox
            .push(E2eEvent {
                kind: "streamFrame".to_owned(),
                from: sender_session.delegator_did().to_string(),
                public_key: None,
                recipient_public_key: None,
                kem_capsule: None,
                stream_id: Some(stream_id.to_string()),
                sequence: Some(seq),
                is_final: Some(false),
                ciphertext_blocks: Some(1),
                ciphertext: Some(big_b64.clone()),
                plaintext: Some(big_b64.clone()),
            })
            .unwrap();
    }
    let drained = inbox.take().unwrap();
    assert!(drained.events.len() < 40);
    assert!(drained.dropped > 0);

    // After `take()`, byte ledger resets to 0 so new events are admitted again.
    inbox
        .push(E2eEvent {
            kind: "handshakeRequest".to_owned(),
            from: sender_session.delegator_did().to_string(),
            public_key: None,
            recipient_public_key: None,
            kem_capsule: None,
            stream_id: None,
            sequence: None,
            is_final: None,
            ciphertext_blocks: None,
            ciphertext: None,
            plaintext: None,
        })
        .unwrap();
    let after_reset = inbox.take().unwrap();
    assert_eq!(after_reset.events.len(), 1);
}

#[test]
fn test_e2e_step_records_before_reply_skips_self_and_bounds_raw_wire_decode() {
    let local_account = SecretKey::random();
    let local_did: Did = local_account.address().into();
    let peer_account = SecretKey::random();
    let peer_session = DelegateeKey::new_with_seckey(&peer_account).unwrap();
    let peer_did = peer_session.delegator_did();
    let req_packet = E2ePacket::HandshakeRequest(E2eHandshakeRequest::new(
        peer_session.kem_public_key().unwrap(),
    ));

    // 1. Remote HandshakeRequest emits `[RecordEvent, ReplyHandshake]` so inbox delivery precedes egress.
    let remote_step = E2eProtocol.step(
        Ctx {
            did: local_did,
            state: &(),
        },
        VerifiedE2ePacket {
            from: peer_did,
            packet: req_packet.clone(),
        },
    );
    assert_eq!(remote_step.effects, vec![
        E2eEffect::RecordEvent {
            from: peer_did,
            packet: req_packet.clone(),
        },
        E2eEffect::ReplyHandshake { to: peer_did },
    ]);

    // 2. Self-addressed HandshakeRequest (`from == ctx.did`) records the event without self-replying.
    let self_step = E2eProtocol.step(
        Ctx {
            did: peer_did,
            state: &(),
        },
        VerifiedE2ePacket {
            from: peer_did,
            packet: req_packet,
        },
    );
    assert_eq!(self_step.effects.len(), 1);
    assert!(matches!(
        self_step.effects[0],
        E2eEffect::RecordEvent { .. }
    ));

    // 3. Oversized raw wire slice (`> MAX_E2E_PACKET_WIRE_BYTES`) fails BEFORE `rings_codec::deserialize`.
    let huge_wire = vec![0xFF; MAX_E2E_PACKET_WIRE_BYTES + 1];
    assert!(matches!(
        E2ePacket::decode(&huge_wire),
        Err(E2eError::CiphertextSizeOutOfBounds { .. })
    ));
}

#[test]
fn test_e2e_inbox_streams_enforces_finality_immutability_dedup_and_zeroization() {
    let sender_account = SecretKey::random();
    let sender_session = DelegateeKey::new_with_seckey(&sender_account).unwrap();
    let from = sender_session.delegator_did();
    let recipient_account = SecretKey::random();
    let recipient_session = DelegateeKey::new_with_seckey(&recipient_account).unwrap();
    let recipient_kem_pk = recipient_session.kem_public_key().unwrap();
    let keys = vec![recipient_session];
    let mut rng = ChaCha20Rng::seed_from_u64(140_299);

    // 1. Staged continuation (`seq >= 1`) before a single-frame `seq == 0 (is_final = true)` stream
    // MUST be discarded (`FrameAfterFinal`), and `root_secret` MUST be zeroized immediately.
    let single_id = uuid::Uuid::new_v4();
    let single_frames = encrypt_stream_with_rng(
        b"one-shot",
        single_id,
        sender_session.delegatee_did(),
        recipient_kem_pk.clone(),
        64,
        &mut rng,
    )
    .unwrap();
    assert_eq!(single_frames.len(), 1);
    assert!(single_frames[0].is_final);

    // Craft a synthetic `seq = 1` frame on `single_id` staged before frame `0` arrives.
    let mut bogus_enc = E2eStreamEncryptor::new(
        single_id,
        sender_session.delegatee_did(),
        recipient_kem_pk.clone(),
    )
    .unwrap();
    let _ = bogus_enc.encrypt_next(b"ignored-0", &mut rng).unwrap();
    let staged_seq1 = bogus_enc.encrypt_final(b"post-final", &mut rng).unwrap();

    let mut inbox_streams = inbox_streams::E2eInboxStreams::default();
    assert!(inbox_streams
        .process_packet(from, &E2ePacket::StreamFrame(staged_seq1), &keys, 0)
        .unwrap()
        .is_empty());
    let single_events = inbox_streams
        .process_packet(
            from,
            &E2ePacket::StreamFrame(single_frames[0].clone()),
            &keys,
            0,
        )
        .unwrap();
    assert_eq!(single_events.len(), 1);
    assert_eq!(single_events[0].sequence, Some(0));
    assert!(!inbox_streams.has_live_root_secret(from, single_id));

    // 2. Multi-frame stream: duplicate frames are suppressed, a second `Initial` frame on the same
    // `(from, stream_id)` cannot overwrite `root_secret` mid-stream, `root_secret` stays live while
    // a gap exists, and wipes immediately once `0..=final_sequence` completes!
    let multi_id = uuid::Uuid::new_v4();
    let multi_frames = encrypt_stream_with_rng(
        b"0123456789abcdef01234567",
        multi_id,
        sender_session.delegatee_did(),
        recipient_kem_pk.clone(),
        8,
        &mut rng,
    )
    .unwrap();
    assert_eq!(multi_frames.len(), 3);

    // Open frame `0` (`is_final = false`).
    assert_eq!(
        inbox_streams
            .process_packet(
                from,
                &E2ePacket::StreamFrame(multi_frames[0].clone()),
                &keys,
                0,
            )
            .unwrap()
            .len(),
        1
    );
    assert!(inbox_streams.has_live_root_secret(from, multi_id));

    // Attempt mid-stream re-key via a second `Initial` frame on the same `(from, multi_id)`.
    let rekey_frames = encrypt_stream_with_rng(
        b"attacker-rekey-attempt",
        multi_id,
        sender_session.delegatee_did(),
        recipient_kem_pk,
        8,
        &mut rng,
    )
    .unwrap();
    assert!(inbox_streams
        .process_packet(
            from,
            &E2ePacket::StreamFrame(rekey_frames[0].clone()),
            &keys,
            0,
        )
        .unwrap()
        .is_empty());
    assert!(inbox_streams
        .process_packet(
            from,
            &E2ePacket::StreamFrame(rekey_frames[1].clone()),
            &keys,
            0,
        )
        .unwrap()
        .is_empty());

    // Deliver final frame `2` out-of-order before frame `1`: `root_secret` remains live until `1` arrives!
    assert_eq!(
        inbox_streams
            .process_packet(
                from,
                &E2ePacket::StreamFrame(multi_frames[2].clone()),
                &keys,
                0,
            )
            .unwrap()
            .len(),
        1
    );
    assert!(inbox_streams.has_live_root_secret(from, multi_id));

    // Duplicate of frame `2` in a new transaction is suppressed.
    assert!(inbox_streams
        .process_packet(
            from,
            &E2ePacket::StreamFrame(multi_frames[2].clone()),
            &keys,
            0,
        )
        .unwrap()
        .is_empty());

    // Deliver missing frame `1`: `0..=2` is now contiguous, so `root_secret` wipes immediately!
    assert_eq!(
        inbox_streams
            .process_packet(
                from,
                &E2ePacket::StreamFrame(multi_frames[1].clone()),
                &keys,
                0,
            )
            .unwrap()
            .len(),
        1
    );
    assert!(!inbox_streams.has_live_root_secret(from, multi_id));

    // Duplicate of frame `1` after completion is also suppressed.
    assert!(inbox_streams
        .process_packet(
            from,
            &E2ePacket::StreamFrame(multi_frames[1].clone()),
            &keys,
            0,
        )
        .unwrap()
        .is_empty());
}
