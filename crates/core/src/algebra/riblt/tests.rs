//! Unit and algebraic law tests for Rateless IBLT (`RIBLT`) reconciliation.

use std::collections::BTreeSet;

use serde::Serialize;

use super::next_xoshiro256pp;
use super::CodedSymbol;
use super::DecodeOutcome;
use super::ReconcileItem;
use super::RibltDecodeError;
use super::RibltDecoder;
use super::RibltEncoder;
use super::RibltMapping;
use super::SetFingerprint;
use super::MAX_RIBLT_SYMBOL_COUNT;
use super::MAX_RIBLT_TOTAL_SYMBOLS;
use crate::algebra::assert_abelian_group_laws;
use crate::algebra::Zero;
use crate::dht::Did;
use crate::ecc::keccak256;

fn make_item(seed: u64) -> ReconcileItem {
    let mut s = [seed | 1, seed.wrapping_add(1), 0x9e37_79b9, 0x7f4a_7c15];
    let h1 = next_xoshiro256pp(&mut s);
    let h2 = next_xoshiro256pp(&mut s);
    let h3 = next_xoshiro256pp(&mut s);
    let mut key_bytes = [0_u8; 20];
    key_bytes[..8].copy_from_slice(&h1.to_le_bytes());
    key_bytes[8..16].copy_from_slice(&h2.to_le_bytes());
    let mut entry_did_bytes = key_bytes;
    entry_did_bytes[16..20].copy_from_slice(&h3.to_le_bytes()[..4]);
    let key: Did = ethereum_types::H160::from(key_bytes).into();
    let entry_did: Did = ethereum_types::H160::from(entry_did_bytes).into();
    let digest = keccak256(&seed.to_le_bytes());
    ReconcileItem::new(key, entry_did, digest)
}

#[test]
fn test_coded_symbol_satisfies_abelian_group_laws_and_set_fingerprint_resists_f2_elimination() {
    let items: Vec<ReconcileItem> = (1..=6).map(make_item).collect();

    let extreme = CodedSymbol {
        count: i64::MAX,
        key_xor: [0xff; 20],
        entry_did_xor: [0xcc; 20],
        digest_xor: [0xaa; 32],
        checksum: u64::MAX,
    };
    let min_extreme = CodedSymbol {
        count: i64::MIN,
        key_xor: [0x55; 20],
        entry_did_xor: [0x77; 20],
        digest_xor: [0x33; 32],
        checksum: 1,
    };
    let syms: Vec<CodedSymbol> = std::iter::once(CodedSymbol::zero())
        .chain(items.iter().map(ReconcileItem::to_symbol))
        .chain([extreme, min_extreme])
        .collect();
    assert_abelian_group_laws(&syms);

    // Witness against Codex P1 (F_2 Gaussian elimination): solve a non-empty subset among 260
    // items whose individual 256-bit hashes XOR to 0, and verify `SetFingerprint::of_items`
    // is neither `EMPTY` nor equal to any strict subset.
    let pool: Vec<ReconcileItem> = (1..=260).map(make_item).collect();
    let item_hashes: Vec<[u128; 2]> = pool
        .iter()
        .map(|it| {
            let h = keccak256(&it.digest);
            let lo = u128::from_le_bytes(h[..16].try_into().expect("16B"));
            let hi = u128::from_le_bytes(h[16..].try_into().expect("16B"));
            [lo, hi]
        })
        .collect();
    // Gaussian basis over GF(2)^256 tracking combination bitmasks (5 x u64 = 320 bits).
    let mut basis: Vec<Option<([u128; 2], [u64; 5])>> = vec![None; 256];
    let mut zero_xor_mask = None;
    for (idx, &vec256) in item_hashes.iter().enumerate() {
        let mut cur = vec256;
        let mut mask = [0_u64; 5];
        mask[idx / 64] |= 1_u64 << (idx % 64);
        for (bit, slot) in basis.iter_mut().enumerate() {
            let set = if bit < 128 {
                (cur[0] >> bit) & 1 == 1
            } else {
                (cur[1] >> (bit - 128)) & 1 == 1
            };
            if !set {
                continue;
            }
            if let Some((b_vec, b_mask)) = *slot {
                cur[0] ^= b_vec[0];
                cur[1] ^= b_vec[1];
                for (m, &bm) in mask.iter_mut().zip(b_mask.iter()) {
                    *m ^= bm;
                }
            } else {
                *slot = Some((cur, mask));
                cur = [0, 0];
                break;
            }
        }
        if cur == [0, 0] && basis.iter().flatten().all(|(_, bm)| *bm != mask) {
            zero_xor_mask = Some(mask);
            break;
        }
    }
    let mask = zero_xor_mask.expect("260 vectors in GF(2)^256 must have a linear dependency");
    let subset: Vec<ReconcileItem> = pool
        .iter()
        .copied()
        .enumerate()
        .filter(|(i, _)| (mask[i / 64] >> (i % 64)) & 1 == 1)
        .map(|(_, it)| it)
        .collect();
    assert!(!subset.is_empty());
    let fp = SetFingerprint::of_items(subset.iter().copied());
    assert!(!fp.is_empty_set());
    assert_ne!(fp, SetFingerprint::EMPTY);
    assert_ne!(fp, SetFingerprint::of_items(subset[1..].iter().copied()));
}

#[test]
fn test_peel_rejects_pure_symbol_placed_at_unmapped_index() {
    let item = make_item(77);
    let mut dec = RibltDecoder::from_local_items([]);
    let mut candidate_item = item;
    for s in 1..1000_u64 {
        let probe = make_item(s);
        let mut m = RibltMapping::new(&probe);
        let _ = m.next_symbol_index();
        if m.next_symbol_index() > 1 {
            candidate_item = probe;
            break;
        }
    }
    let forged_window = [CodedSymbol::zero(), candidate_item.to_symbol()];
    let res = dec.ingest_window(
        0,
        &forged_window,
        SetFingerprint::of_items([candidate_item]),
    );
    assert_eq!(res, Err(RibltDecodeError::InconsistentSymbolStream));
}

#[test]
fn test_identical_large_sets_converge_with_zero_symbols() {
    let shared: Vec<ReconcileItem> = (0..5_000).map(make_item).collect();
    let enc = RibltEncoder::from_items(shared.iter().copied());
    let mut dec = RibltDecoder::from_local_items(shared);
    let outcome = dec
        .ingest_window(0, &[], enc.fingerprint())
        .expect("empty window valid when fingerprints match");
    assert_eq!(outcome, DecodeOutcome::Converged);
    assert!(dec.remote_only().is_empty());
    assert!(dec.local_only().is_empty());
}

#[test]
fn test_single_difference_peels_in_one_symbol() {
    let shared: Vec<ReconcileItem> = (0..2_000).map(make_item).collect();
    let extra = make_item(999_999);
    let mut remote = shared.clone();
    remote.push(extra);

    let mut enc = RibltEncoder::from_items(remote);
    let first_sym = enc.produce_window(0, 1);
    let mut dec = RibltDecoder::from_local_items(shared);
    let outcome = dec
        .ingest_window(0, &first_sym, enc.fingerprint())
        .expect("1-symbol peel must succeed");
    assert_eq!(outcome, DecodeOutcome::Converged);
    assert_eq!(dec.remote_only().len(), 1);
    assert!(dec.remote_only().contains(&extra));
    assert!(dec.local_only().is_empty());
}

#[test]
fn test_rateless_streaming_scales_with_difference_independent_of_base_size() {
    for base_size in [0_u64, 500, 3_000] {
        let shared: Vec<ReconcileItem> = (0..base_size).map(make_item).collect();
        for diff_half in [1_u64, 4, 16, 48] {
            let mut set_a = shared.clone();
            let mut set_b = shared.clone();
            let expected_a_only: BTreeSet<ReconcileItem> = (0..diff_half)
                .map(|k| make_item(100_000 + base_size * 100 + k))
                .collect();
            let expected_b_only: BTreeSet<ReconcileItem> = (0..diff_half)
                .map(|k| make_item(500_000 + base_size * 100 + k))
                .collect();
            set_a.extend(expected_a_only.iter().copied());
            set_b.extend(expected_b_only.iter().copied());

            let mut enc_a = RibltEncoder::from_items(set_a);
            let mut dec_b = RibltDecoder::from_local_items(set_b);

            let mut cursor = 0_u32;
            let mut batch = 4_usize;
            let mut converged = false;
            while usize::try_from(cursor).unwrap_or(usize::MAX) < MAX_RIBLT_TOTAL_SYMBOLS {
                let count =
                    batch.min(MAX_RIBLT_TOTAL_SYMBOLS - usize::try_from(cursor).unwrap_or(0));
                let syms = enc_a.produce_window(cursor, count);
                let outcome = dec_b
                    .ingest_window(cursor, &syms, enc_a.fingerprint())
                    .expect("rateless window ingest must succeed");
                cursor = cursor.saturating_add(u32::try_from(count).unwrap_or(0));
                if outcome.is_converged() {
                    converged = true;
                    break;
                }
                batch = (batch * 2).min(64);
            }

            let total_diff = (diff_half * 2) as u32;
            assert!(
                converged,
                "failed to converge for base={base_size}, |Δ|={total_diff}"
            );
            assert_eq!(dec_b.remote_only(), &expected_a_only);
            assert_eq!(dec_b.local_only(), &expected_b_only);
            assert!(
                cursor <= total_diff * 3 + 8,
                "excessive symbols {cursor} for |Δ|={total_diff} (base={base_size})"
            );
        }
    }
}

#[test]
fn test_wire_deserialization_rejects_out_of_bounds_symbol_count() {
    #[derive(Serialize)]
    struct RawCodedSymbol {
        count: i64,
        key_xor: [u8; 20],
        entry_did_xor: [u8; 20],
        digest_xor: [u8; 32],
        checksum: u64,
    }

    for bad_count in [i64::MIN, i64::MAX, (MAX_RIBLT_SYMBOL_COUNT as i64) + 1] {
        let raw = rings_codec::serialize(&RawCodedSymbol {
            count: bad_count,
            key_xor: [0; 20],
            entry_did_xor: [0; 20],
            digest_xor: [0; 32],
            checksum: 0,
        })
        .expect("raw serialize ok");
        let decoded: std::result::Result<CodedSymbol, _> = rings_codec::deserialize(&raw);
        assert!(decoded.is_err(), "expected rejection for count={bad_count}");
    }
}

#[test]
fn test_failed_ingest_window_leaves_decoder_state_untouched() {
    let mut unmapped_at_one = (1..1000_u64).map(make_item).filter(|probe| {
        let mut m = RibltMapping::new(probe);
        let _ = m.next_symbol_index();
        m.next_symbol_index() > 1
    });
    let valid_first = unmapped_at_one.next().expect("first unmapped item");
    let forged_second = unmapped_at_one.next().expect("second unmapped item");
    let mut dec = RibltDecoder::from_local_items([]);
    // Index 0 peels `valid_first`, then index 1 rejects `forged_second` (`1 ∉ M`) -> atomic rollback!
    let bad = [valid_first.to_symbol(), forged_second.to_symbol()];
    let res = dec.ingest_window(0, &bad, SetFingerprint::of_items([valid_first]));
    assert_eq!(res, Err(RibltDecodeError::InconsistentSymbolStream));
    assert_eq!(dec.symbols_ingested(), 0);
    assert!(dec.remote_only().is_empty());
}
