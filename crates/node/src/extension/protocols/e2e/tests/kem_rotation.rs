//! KEM-only renewal preserves in-flight plaintext and the authenticated hybrid recipient.

use super::*;

/// Two valid sessions with the same classical component and different ML-KEM seeds.
fn kem_only_rotation() -> (DelegateeKey, DelegateeKey) {
    let account = sender_key();
    let old_seed = [0x42; 128];
    let mut next_seed = old_seed;
    next_seed[64..].fill(0x99);
    let old = DelegateeKey::from_deterministic_seed(&account, old_seed, 1_000, 600_000).unwrap();
    let next = DelegateeKey::from_deterministic_seed(&account, next_seed, 2_000, 600_000).unwrap();
    assert_eq!(
        old.kem_public_key_ref().secp256k1(),
        next.kem_public_key_ref().secp256k1()
    );
    assert_ne!(old.kem_public_key_ref(), next.kem_public_key_ref());
    (old, next)
}

/// A multi-frame stream addressed to a concrete hybrid recipient key.
fn encrypted_to(recipient: &DelegateeKey) -> (E2eStreamId, Vec<E2eStreamFrame>, Vec<u8>) {
    let stream_id = uuid::Uuid::new_v4();
    let plaintext = b"in-flight plaintext across a KEM-only rotation".to_vec();
    let frames = encrypt_stream_with_rng(
        &plaintext,
        stream_id,
        sender_key().address().into(),
        recipient.kem_public_key().unwrap(),
        8,
        &mut ChaCha20Rng::seed_from_u64(1411),
    )
    .unwrap();
    assert!(frames.len() > 2);
    (stream_id, frames, plaintext)
}

#[test]
fn test_kem_only_rotation_decryptor_authenticates_retained_candidates() {
    let (old, next) = kem_only_rotation();
    let (stream_id, frames, expected) = encrypted_to(&old);
    let sender = sender_key().address().into();
    for keys in [vec![old.clone()], vec![next.clone(), old.clone()], vec![
        old,
        next.clone(),
    ]] {
        let mut decryptor = E2eStreamDecryptor::with_delegatee_keys(stream_id, sender, keys, 0);
        let mut plaintext = Vec::new();
        for frame in &frames {
            plaintext.extend(decryptor.decrypt_next(frame, 0).unwrap());
        }
        decryptor.finish().unwrap();
        assert_eq!(plaintext, expected);
    }

    let mut wrong_key_only =
        E2eStreamDecryptor::with_delegatee_keys(stream_id, sender, vec![next], 0);
    assert!(matches!(
        wrong_key_only.decrypt_next(&frames[0], 0),
        Err(E2eError::DecryptionFailed(_))
    ));
    assert!(wrong_key_only.finish().is_err());
}

#[test]
fn test_kem_only_rotation_inbox_pins_authenticated_recipient() {
    let (old, next) = kem_only_rotation();
    let (stream_id, frames, expected) = encrypted_to(&old);
    let sender = sender_key().address().into();
    let expected_recipient = old.kem_public_key().unwrap().to_base58_check().unwrap();
    let keys = vec![next.clone(), old];
    let mut inbox = inbox_streams::E2eInboxStreams::default();
    let mut process = |index: usize, keys: &[DelegateeKey]| {
        inbox
            .process_packet(
                sender,
                &E2ePacket::StreamFrame(frames[index].clone()),
                keys,
                0,
            )
            .unwrap()
    };

    // The wrong ML-KEM candidate authenticates nothing and establishes no stream state.
    assert!(process(0, std::slice::from_ref(&next)).is_empty());
    assert!(process(1, &keys).is_empty());
    let mut events = process(0, &keys);
    assert_eq!(
        events.len(),
        2,
        "initial frame also releases its staged continuation"
    );
    for index in 2..frames.len() {
        // A completed initial authentication pins both the root and full recipient identity;
        // later key-ring changes cannot relabel continuation events with the new ML-KEM key.
        events.extend(process(index, std::slice::from_ref(&next)));
    }
    assert_eq!(events.len(), frames.len());
    let mut plaintext = Vec::new();
    for event in events {
        assert_eq!(
            event.recipient_public_key.as_deref(),
            Some(expected_recipient.as_str())
        );
        plaintext.extend(base64::decode(event.plaintext.unwrap()).unwrap());
    }
    assert_eq!(plaintext, expected);
    assert!(!inbox.has_live_root_secret(sender, stream_id));
}
