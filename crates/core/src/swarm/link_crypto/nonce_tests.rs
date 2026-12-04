//! Witnesses for canonical nonce encoding and per-key sequence allocation.

use std::collections::BTreeSet;

use rand::Rng;
use rand::SeedableRng;
use rand_hc::Hc128Rng;

use super::*;

/// Build a deterministic test session without performing an unrelated KEM handshake.
fn session_keys() -> LinkSessionKeys {
    let root = Hc128Rng::seed_from_u64(140_206).gen();
    LinkSessionKeys::from_root_secret(b"link-nonce-tests", &root, LinkHandshakeRole::Initiator)
}

/// Read the authenticated lane and sequence fields from a sealed test frame.
fn frame_sequence(wire: &[u8]) -> (u8, u64) {
    let (kind, body) = split_protocol_frame(wire).expect("canonical encrypted frame");
    assert_eq!(kind, FrameKind::Encrypted);
    let seq_bytes: [u8; 8] = body[1..9].try_into().expect("sequence field");
    (body[0], u64::from_be_bytes(seq_bytes))
}

#[test]
fn nonce_encoding_preserves_the_canonical_wire_vector() {
    assert_eq!(build_aead_nonce(2, 0x0102_0304_0506_0708), [
        2, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8
    ]);
}

#[test]
fn lane_and_sequence_boundaries_have_distinct_nonces() {
    let sequences = [
        0,
        1,
        255,
        256,
        u64::from(u32::MAX),
        1_u64 << 32,
        u64::MAX - 1,
        u64::MAX,
    ];
    let mut nonces = BTreeSet::new();
    for (slot, carrier) in (0..CHANNEL_POOL_SIZE)
        .map(|index| Some(ChannelLane::new(index)))
        .chain(std::iter::once(None))
        .enumerate()
    {
        let (lane_tag, actual_slot) = lane_tag_and_slot(carrier).expect("valid lane");
        assert_eq!(actual_slot, slot);
        assert_eq!(slot_from_lane_tag(lane_tag).unwrap(), slot);
        for seq in sequences {
            let nonce = build_aead_nonce(lane_tag, seq);
            assert_eq!(nonce[0], lane_tag);
            assert_eq!(&nonce[4..], &seq.to_be_bytes());
            assert!(
                nonces.insert(nonce),
                "different lane/sequence pair reused a nonce"
            );
        }
    }
    assert!(lane_tag_and_slot(Some(ChannelLane::new(CHANNEL_POOL_SIZE))).is_err());
    assert!(slot_from_lane_tag(CHANNEL_POOL_SIZE).is_err());
    assert_eq!(nonces.len(), LINK_NONCE_SLOTS * sequences.len());
}

#[test]
fn exhausted_lane_counters_never_wrap_or_reset_other_lanes() {
    let keys = session_keys();
    let plain = encode_frame_bytes(FrameKind::Payload, b"exhaustion witness").unwrap();
    for carrier in (0..CHANNEL_POOL_SIZE)
        .map(|index| Some(ChannelLane::new(index)))
        .chain(std::iter::once(None))
    {
        let (lane_tag, slot) = lane_tag_and_slot(carrier).unwrap();
        let first = keys.seal_frame(&plain, carrier).unwrap();
        assert_eq!(frame_sequence(&first), (lane_tag, 0));
        keys.send_sequences[slot].store(u64::MAX - 1, Ordering::Relaxed);
        let last = keys.seal_frame(&plain, carrier).unwrap();
        assert_eq!(frame_sequence(&last), (lane_tag, u64::MAX - 1));
        for _ in 0..2 {
            assert!(matches!(
                keys.seal_frame(&plain, carrier),
                Err(Error::InvalidMessage(message)) if message == "link AEAD sequence exhausted"
            ));
            assert_eq!(keys.send_sequences[slot].load(Ordering::Relaxed), u64::MAX);
        }
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn concurrent_arc_holders_share_one_monotonic_lane_sequence() {
    use std::sync::Arc;
    use std::sync::Barrier;

    const WORKERS: usize = 4;
    const FRAMES_PER_WORKER: usize = 64;
    let keys = Arc::new(session_keys());
    let barrier = Arc::new(Barrier::new(WORKERS));
    let plain = encode_frame_bytes(FrameKind::Payload, b"concurrent nonce witness").unwrap();
    let mut sequences = BTreeSet::new();
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..WORKERS)
            .map(|_| {
                let keys = Arc::clone(&keys);
                let barrier = Arc::clone(&barrier);
                let plain = &plain;
                scope.spawn(move || {
                    barrier.wait();
                    (0..FRAMES_PER_WORKER)
                        .map(|_| {
                            let wire = keys.seal_frame(plain, Some(ChannelLane::PRIORITY)).unwrap();
                            frame_sequence(&wire)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        for worker in workers {
            for (lane_tag, seq) in worker.join().expect("sealing thread") {
                assert_eq!(lane_tag, ChannelLane::PRIORITY.index());
                assert!(sequences.insert(seq), "shared key reused a sequence");
            }
        }
    });
    let total = u64::try_from(WORKERS * FRAMES_PER_WORKER).unwrap();
    assert_eq!(sequences, (0..total).collect());
    assert_eq!(keys.send_sequences[0].load(Ordering::Relaxed), total);
}
