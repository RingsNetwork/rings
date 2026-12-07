//! Header correctness, client loop tag, class binding, L5' fixed widths, L8 unlinkability,
//! compact 2-hop SURB header expansion, and rejection outcomes of [`OnionHeader::peel`] (#1404).

use std::collections::BTreeSet;

use rand::RngCore;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768SecretKey;

use super::admitted;
use super::charged;
use super::fixture_keys;
use super::fixture_layer;
use super::fixture_rng;
use super::fixture_route;
use super::hop_key;
use crate::onion::loop_shape::MAX_ONION_LOOP_HOPS;
use crate::onion::loop_shape::ONION_SEGMENT_RELAYS;
use crate::onion::sphinx::cell::OnionCell;
use crate::onion::sphinx::cell::OnionCellWidth;
use crate::onion::sphinx::cell::OnionStep;
use crate::onion::sphinx::class::OnionLoopClass;
use crate::onion::sphinx::header::OnionCompactHeader;
use crate::onion::sphinx::header::OnionHeader;
use crate::onion::sphinx::header::OnionHeaderHop;
use crate::onion::sphinx::header::OnionHeaderRoute;
use crate::onion::sphinx::header::OnionHeaderRouteError;
use crate::onion::sphinx::header::OnionLoopTag;
use crate::onion::sphinx::header::OnionPeelError;
use crate::onion::sphinx::header::ONION_COMPACT_HEADER_BYTES;
use crate::onion::sphinx::header::ONION_COMPACT_HEADER_SEED_BYTES;
use crate::onion::sphinx::header::ONION_HEADER_BYTES;
use crate::onion::sphinx::header::ONION_HEADER_ROUTING_BYTES;
use crate::onion::sphinx::header::ONION_KEM_CIPHERTEXT_BYTES;
use crate::onion::sphinx::header::ONION_SLOT_BYTES;
use crate::onion::sphinx::seed::OnionSegmentSeed;

/// Width of the SEC1 compressed `secp256k1` ephemeral point prefix inside `ct_i`.
const ALPHA_BYTES: usize = 33;

/// Build a fixture header over `keys` in `OnionLoopClass::DEFAULT`.
fn fixture_header(seed: u64, keys: &[Secp256k1MlKem768SecretKey]) -> (OnionHeader, OnionLoopTag) {
    OnionHeader::build(
        &fixture_route(seed, keys),
        OnionLoopClass::DEFAULT,
        &mut fixture_rng(seed),
    )
    .expect("build the header")
}

/// Decode a header back from its `18,580` wire bytes.
fn decode(bytes: &[u8]) -> OnionHeader {
    OnionHeader::of(bytes.try_into().expect("header width"))
}

/// For every `1 <= H <= Ĥ` and every position `1 <= i <= H`, peeling `χ_i` under hop `i`'s hybrid
/// KEM key yields `λ_i`, preserves `|χ| = 18,580` (L5'), and delivers `t_⋄` to the client (H2).
#[test]
fn test_every_position_of_every_loop_length_peels_its_own_layer() {
    let class = OnionLoopClass::DEFAULT;
    for hops in 1..=MAX_ONION_LOOP_HOPS {
        let seed = u64::try_from(hops).expect("small");
        let keys = fixture_keys(hops);
        let (header, tag) = fixture_header(seed, &keys);

        let client = keys
            .iter()
            .enumerate()
            .fold(header, |header, (position, key)| {
                assert_eq!(header.to_bytes().len(), ONION_HEADER_BYTES);
                let peeled = header
                    .peel(class, key)
                    .unwrap_or_else(|error| panic!("H = {hops}, i = {position}: {error}"));
                assert_eq!(
                    peeled.layer,
                    fixture_layer(seed, position, hops),
                    "H = {hops}, i = {position}"
                );
                peeled.next
            });

        assert_eq!(client.to_bytes().len(), ONION_HEADER_BYTES);
        assert_eq!(client.loop_tag(), tag, "H = {hops}");
    }
}

/// Repeating a relay within one route and rebuilding that route draw independent per-position
/// capsules; the zero-IV header PRG therefore does not reuse a key across those encryptions.
#[test]
fn test_successive_headers_draw_distinct_capsules_for_repeated_relay_positions() {
    let class = OnionLoopClass::DEFAULT;
    let keys = [hop_key(0), hop_key(0), hop_key(0)];
    let route = fixture_route(91, &keys);
    let mut rng = fixture_rng(91);
    let mut capsules = BTreeSet::new();

    for _ in 0..2 {
        let (mut header, tag) = OnionHeader::build(&route, class, &mut rng).expect("build header");
        for (position, key) in keys.iter().enumerate() {
            let bytes = header.to_bytes();
            let capsule = bytes
                .get(..ONION_KEM_CIPHERTEXT_BYTES)
                .expect("capsule prefix")
                .to_vec();
            assert!(
                capsules.insert(capsule),
                "reused capsule at position {position}"
            );
            let peeled = header.peel(class, key).expect("peel repeated relay");
            assert_eq!(peeled.layer, fixture_layer(91, position, keys.len()));
            header = peeled.next;
        }
        assert_eq!(header.loop_tag(), tag);
    }
    assert_eq!(capsules.len(), 2 * keys.len());
}

/// Compact `2`-hop `Credit` header round-trips at `2,700` bytes and expands into a full `18,580`-byte
/// header that peels cleanly across both return relays (`r_{1,1}` and `g`).
#[test]
fn test_compact_two_hop_header_round_trips_and_peels_identically() {
    let class = OnionLoopClass::DEFAULT;
    let keys = fixture_keys(2);
    let (compact, tag) = OnionCompactHeader::build(
        [
            OnionHeaderHop {
                public_key: keys[0].public_key_ref().clone(),
                layer: fixture_layer(90, 0, 2),
            },
            OnionHeaderHop {
                public_key: keys[1].public_key_ref().clone(),
                layer: fixture_layer(90, 1, 2),
            },
        ],
        class,
        &mut fixture_rng(90),
    )
    .expect("compact header");

    let mut wire = Vec::new();
    compact.encode_into(&mut wire);
    assert_eq!(wire.len(), ONION_COMPACT_HEADER_BYTES);
    let decoded_compact = OnionCompactHeader::of(wire.as_slice().try_into().expect("compact len"));
    let mut reencoded = Vec::new();
    decoded_compact.encode_into(&mut reencoded);
    assert_eq!(reencoded, wire);

    let mut expanded = Vec::new();
    decoded_compact.expand_header_into(&mut expanded);
    assert_eq!(expanded.len(), ONION_HEADER_BYTES);
    let full = decode(&expanded);
    let step_1 = full.peel(class, &keys[0]).expect("peel hop 1");
    assert_eq!(step_1.layer, fixture_layer(90, 0, 2));
    let step_2 = step_1.next.peel(class, &keys[1]).expect("peel hop 2");
    assert_eq!(step_2.layer, fixture_layer(90, 1, 2));
    assert_eq!(step_2.next.loop_tag(), tag);
}

/// Compact padding has a fresh seed for each header, but both direct and decoded expansion of
/// one header produce identical bytes. Its fixed-IV PRG does not encrypt secret plaintext.
#[test]
fn test_compact_headers_draw_fresh_padding_seeds_with_reproducible_expansion() {
    let class = OnionLoopClass::DEFAULT;
    let keys = fixture_keys(ONION_SEGMENT_RELAYS);
    let mut rng = fixture_rng(92);
    let mut seeds = BTreeSet::new();
    let mut tails = BTreeSet::new();
    let seed_start = ONION_SEGMENT_RELAYS * ONION_SLOT_BYTES;
    let seed_end = seed_start + ONION_COMPACT_HEADER_SEED_BYTES;

    for _ in 0..2 {
        let hops = std::array::from_fn(|position| OnionHeaderHop {
            public_key: keys[position].public_key_ref().clone(),
            layer: fixture_layer(92, position, ONION_SEGMENT_RELAYS),
        });
        let (compact, _) =
            OnionCompactHeader::build(hops, class, &mut rng).expect("compact header");
        let mut wire = Vec::new();
        compact.encode_into(&mut wire);
        let seed = wire
            .get(seed_start..seed_end)
            .expect("padding seed")
            .to_vec();
        assert!(seeds.insert(seed), "reused compact padding seed");

        let mut expanded = Vec::new();
        compact.expand_header_into(&mut expanded);
        let decoded = OnionCompactHeader::of(wire.as_slice().try_into().expect("compact width"));
        let mut reproduced = Vec::new();
        decoded.expand_header_into(&mut reproduced);
        assert_eq!(expanded, reproduced);
        let tail = expanded
            .get(seed_start..ONION_HEADER_ROUTING_BYTES)
            .expect("expanded padding")
            .to_vec();
        assert!(
            tails.insert(tail),
            "distinct seeds produced the same padding"
        );
    }
}

/// H1 at the cell level: a colluding hop that re-pads a 32 KiB cell to 12 MiB forwards a cell
/// whose parsed class is the new length, and the next honest hop rejects it as invalid.
#[test]
fn test_relabelled_cell_dies_at_the_next_honest_hop() {
    let keys = fixture_keys(5);
    let mut rng = fixture_rng(20);
    let (_, segment_keys) = OnionSegmentSeed::draw(&mut rng).expect("strong segment");
    let (cell, _) = OnionCell::client(
        &fixture_route(20, &keys),
        OnionLoopClass::DEFAULT,
        &segment_keys,
        b"value",
        &mut rng,
    )
    .expect("client cell");
    let OnionStep::Relayed {
        cell: forwarded, ..
    } = admitted(cell.into_bytes(), &keys[0])
        .step()
        .expect("strong key")
    else {
        panic!("position 1 is a relay");
    };
    let honest = forwarded.into_bytes();
    let large = OnionLoopClass::MiB12;
    let mut relabelled = honest.clone();
    relabelled.resize(large.cell_bytes(), 0);

    let relabelled = charged(relabelled);
    assert_eq!(relabelled.value().class(), large);
    assert_eq!(
        relabelled
            .peel(std::slice::from_ref(&keys[1]))
            .err()
            .map(|error| error.to_string()),
        Some(OnionPeelError::Invalid.to_string())
    );
    assert!(charged(honest).peel(std::slice::from_ref(&keys[1])).is_ok());
}

/// A string whose length is no class is no cell, and `into_bytes ∘ parse = id` on cells.
#[test]
fn test_cell_parser_admits_exactly_the_class_lengths() {
    for width in [
        0,
        ONION_HEADER_BYTES,
        16 * 1024,
        32 * 1024 - 1,
        32 * 1024 + 1,
    ] {
        assert_eq!(
            OnionCell::parse(&vec![0; width]).err(),
            Some(OnionCellWidth(width))
        );
    }
    let mut bytes = vec![0; 32 * 1024];
    fixture_rng(26).fill_bytes(&mut bytes);
    let cell = OnionCell::parse(&bytes).expect("a 32 KiB cell");
    assert_eq!(cell.class(), OnionLoopClass::DEFAULT);
    assert_eq!(cell.into_bytes(), bytes);
}

/// L7 guard closure: one guard key at positions `1` and `H` peels both of its layers.
#[test]
fn test_guard_key_at_first_and_last_position() {
    let class = OnionLoopClass::DEFAULT;
    let mut keys = fixture_keys(4);
    keys.push(hop_key(0));
    let (header, tag) = fixture_header(21, &keys);

    let client = keys
        .iter()
        .enumerate()
        .fold(header, |header, (position, key)| {
            let peeled = header.peel(class, key).expect("peel");
            assert_eq!(peeled.layer, fixture_layer(21, position, keys.len()));
            peeled.next
        });

    assert_eq!(client.loop_tag(), tag);
}

/// L8 on the header: `χ_i != χ_{i+1}` on every edge and no forwarded header exposes an all-zero slot.
#[test]
fn test_header_bytes_change_on_every_edge_and_show_no_padding() {
    let class = OnionLoopClass::DEFAULT;
    for hops in 1..=MAX_ONION_LOOP_HOPS {
        let seed = 100 + u64::try_from(hops).expect("small");
        let keys = fixture_keys(hops);
        let (header, _) = fixture_header(seed, &keys);

        keys.iter().fold(header, |header, key| {
            let next = header.peel(class, key).expect("peel").next;
            let (before, after) = (header.to_bytes(), next.to_bytes());
            assert_ne!(
                before[..ONION_KEM_CIPHERTEXT_BYTES],
                after[..ONION_KEM_CIPHERTEXT_BYTES]
            );
            assert_ne!(
                before[ONION_KEM_CIPHERTEXT_BYTES..],
                after[ONION_KEM_CIPHERTEXT_BYTES..]
            );
            assert!(after[..ONION_HEADER_BYTES - 16]
                .chunks(ONION_SLOT_BYTES)
                .all(|slot| slot.iter().any(|byte| *byte != 0)));
            next
        });
    }
}

/// Wrong KEM key, negated `secp256k1` ephemeral y-parity, tampered `ML-KEM-768` ciphertext, or any
/// flipped bit in `B` or `γ` is rejected as `OnionPeelError::Invalid` without mutating header bytes.
#[test]
fn test_wrong_key_tampered_capsule_or_flipped_bit_is_invalid() {
    let class = OnionLoopClass::DEFAULT;
    let keys = fixture_keys(5);
    let (header, _) = fixture_header(22, &keys);

    assert_eq!(
        header.peel(class, &hop_key(9)).err(),
        Some(OnionPeelError::Invalid)
    );
    let mut negated = header.to_bytes();
    negated[0] ^= 0x02 ^ 0x03;
    assert_eq!(
        decode(&negated).peel(class, &keys[0]).err(),
        Some(OnionPeelError::Invalid)
    );
    for bit in [
        8 * ALPHA_BYTES + 3,
        8 * ONION_KEM_CIPHERTEXT_BYTES,
        8 * ONION_SLOT_BYTES + 5,
        8 * (ONION_HEADER_BYTES - 16) - 1,
        8 * ONION_HEADER_BYTES - 1,
    ] {
        let mut bytes = header.to_bytes();
        bytes[bit / 8] ^= 1 << (bit % 8);
        assert_eq!(
            decode(&bytes).peel(class, &keys[0]).err(),
            Some(OnionPeelError::Invalid),
            "bit {bit}"
        );
    }
}

/// Invalid `secp256k1` curve points and uniformly random link-cover headers are rejected as `Invalid`.
#[test]
fn test_invalid_group_element_and_random_headers_are_invalid() {
    let class = OnionLoopClass::DEFAULT;
    let keys = fixture_keys(1);
    let valid = fixture_header(23, &keys).0.to_bytes();

    for alpha in [[0_u8; ALPHA_BYTES], [0xff; ALPHA_BYTES]] {
        let mut bytes = valid.clone();
        bytes[..ALPHA_BYTES].copy_from_slice(&alpha);
        assert_eq!(
            decode(&bytes).peel(class, &keys[0]).err(),
            Some(OnionPeelError::Invalid)
        );
    }
    let mut rng = fixture_rng(24);
    for _ in 0..32 {
        let mut bytes = vec![0_u8; ONION_HEADER_BYTES];
        rng.fill_bytes(&mut bytes);
        assert_eq!(
            decode(&bytes).peel(class, &keys[0]).err(),
            Some(OnionPeelError::Invalid)
        );
    }
}

/// A loop route requires `1 <= H <= Ĥ` positions.
#[test]
fn test_route_rejects_bad_lengths() {
    let overlong = fixture_keys(MAX_ONION_LOOP_HOPS + 1)
        .iter()
        .map(|key| OnionHeaderHop {
            public_key: key.public_key_ref().clone(),
            layer: fixture_layer(25, 0, 2),
        })
        .collect();

    assert_eq!(
        OnionHeaderRoute::new(Vec::new()).err(),
        Some(OnionHeaderRouteError::HopCount(0))
    );
    assert_eq!(
        OnionHeaderRoute::new(overlong).err(),
        Some(OnionHeaderRouteError::HopCount(MAX_ONION_LOOP_HOPS + 1))
    );
}

/// Key-rotation grace: `peel_in_place` with `[current, retired]` and `[retired, current]` peels
/// headers sealed to either key, and fails once the retired key is evicted (`[current]` only).
#[test]
fn test_peel_in_place_multi_key_both_orders_and_eviction() {
    use crate::onion::sphinx::header::peel_in_place;
    use crate::onion::sphinx::header::peel_in_place_with;

    let class = OnionLoopClass::DEFAULT;
    let current = hop_key(31);
    let retired = hop_key(32);

    let (retired_header, _) = fixture_header(41, std::slice::from_ref(&retired));
    let (current_header, _) = fixture_header(42, std::slice::from_ref(&current));
    let expected_retired = fixture_layer(41, 0, 1);
    let expected_current = fixture_layer(42, 0, 1);

    for key_order in [[&current, &retired], [&retired, &current]] {
        let mut buf_retired: [u8; ONION_HEADER_BYTES] =
            retired_header.to_bytes().try_into().expect("header width");
        let layer_retired =
            peel_in_place(&mut buf_retired, class, &key_order).expect("retired key peels in grace");
        assert_eq!(layer_retired, expected_retired);

        let mut buf_current: [u8; ONION_HEADER_BYTES] =
            current_header.to_bytes().try_into().expect("header width");
        let layer_current =
            peel_in_place(&mut buf_current, class, &key_order).expect("current key peels in grace");
        assert_eq!(layer_current, expected_current);
    }

    // After eviction (`[current]` only), the header sealed for `retired` is rejected.
    let mut buf_evicted: [u8; ONION_HEADER_BYTES] =
        retired_header.to_bytes().try_into().expect("header width");
    assert_eq!(
        peel_in_place(&mut buf_evicted, class, std::slice::from_ref(&current)).err(),
        Some(OnionPeelError::Invalid)
    );

    // If retry authorization is denied, the second key is never attempted even when it would match.
    let mut buf_denied: [u8; ONION_HEADER_BYTES] =
        retired_header.to_bytes().try_into().expect("header width");
    let mut retries = 0_usize;
    assert_eq!(
        peel_in_place_with(&mut buf_denied, class, &[&current, &retired], || {
            retries += 1;
            false
        })
        .err(),
        Some(OnionPeelError::Invalid)
    );
    assert_eq!(retries, 1, "retry callback consulted before second key");
}
