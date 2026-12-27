//! Pure consensus-free DRanking trust algebra for Rings.
//!
//! This crate implements the zero-IO mathematical core specified in
//! `papers/dranking.tex` and formally verified in Lean 4 at
//! <https://github.com/RingsNetwork/rings-dranking>:
//!
//! - [`receipt`]: Deterministic order-independent aggregation of validated
//!   `Relay` and `Store` service receipts with fail-closed `(beneficiary, epoch, nonce)`
//!   conflict rejection and Law 1 row sub-stochastic normalization.
//! - [`algebra`]: Self-retaining damped trust update ([`self_retaining_step`])
//!   and local blocklist revocation ([`blocklisted_self_retaining_step`]).
//! - [`quantize`]: Single-step global ([`quantize_global`]) and local candidate-set
//!   ([`quantize_candidate_set`]) floor quantization with strict positive-denominator
//!   and relative-share bounds.

pub mod algebra;
pub mod error;
pub mod quantize;
pub mod receipt;

#[cfg(all(test, not(target_family = "wasm")))]
mod model;

pub use algebra::blocklisted_self_retaining_step;
pub use algebra::self_retaining_step;
pub use algebra::Anchor;
pub use algebra::TrustParams;
pub use algebra::TrustState;
pub use error::DrankingError;
pub use quantize::quantize_candidate_set;
pub use quantize::quantize_global;
pub use quantize::QuantizedWeights;
pub use quantize::MAX_QUANTIZE_SCALE;
pub use receipt::aggregate_receipts;
pub use receipt::FreshnessKey;
pub use receipt::NormalizedMatrix;
pub use receipt::ServiceKind;
pub use receipt::ServiceMetering;
pub use receipt::ValidatedReceipt;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::BTreeSet;

    use super::*;

    fn mk_receipt(
        beneficiary: u8,
        provider: u8,
        epoch: u64,
        nonce: u64,
        units: f64,
        digest_byte: u8,
    ) -> ValidatedReceipt<u8> {
        ValidatedReceipt {
            key: FreshnessKey {
                beneficiary,
                epoch,
                nonce,
            },
            provider,
            kind: ServiceKind::Relay,
            units,
            digest: [digest_byte; 32],
        }
    }

    #[test]
    fn fail_closed_conflict_rejection_is_order_independent() -> Result<(), DrankingError> {
        let metering = ServiceMetering::new(1.0, 1.0)?;
        let r_ok = mk_receipt(0, 1, 1, 1, 5.0, 1);
        let r_dup = mk_receipt(0, 1, 1, 1, 5.0, 1);
        let r_c1 = mk_receipt(0, 2, 1, 2, 4.0, 2);
        let r_c2 = mk_receipt(0, 3, 1, 2, 4.0, 3);

        let forward = aggregate_receipts(
            &[r_ok.clone(), r_dup.clone(), r_c1.clone(), r_c2.clone()],
            metering,
            10.0,
        )?;
        let reversed = aggregate_receipts(&[r_c2, r_c1, r_dup, r_ok], metering, 10.0)?;

        assert_eq!(forward, reversed);
        // Key (0, 1, 1) survived deduplication -> 5.0 / 10.0 = 0.5; key (0, 1, 2) was rejected.
        assert!((forward.get(&0, &1) - 0.5).abs() < 1e-12);
        assert_eq!(forward.get(&0, &2), 0.0);
        assert_eq!(forward.get(&0, &3), 0.0);
        Ok(())
    }

    #[test]
    fn unit_mass_conservation_and_no_single_epoch_wipeout() -> Result<(), DrankingError> {
        let params = TrustParams::new(0.85, 0.70)?;
        let anchor = Anchor::uniform([0u8, 1, 2])?;
        let metering = ServiceMetering::new(1.0, 1.0)?;

        let mut receipts = Vec::new();
        let mut nonce = 0u64;
        for b in 0u8..10 {
            for offset in 1u8..=4 {
                nonce += 1;
                receipts.push(mk_receipt(b, (b + offset) % 10, 1, nonce, 0.25, b));
            }
        }
        let mat_active = aggregate_receipts(&receipts, metering, 1.0)?;
        let mut state = anchor.to_initial_state();
        for _ in 0..20 {
            state = self_retaining_step(params, &mat_active, &anchor, &state)?;
            assert!((state.total_mass() - 1.0).abs() < 1e-9);
        }

        // Peer 5 receives zero receipts on epoch 21 (empty matrix).
        let before = state.weight(&5);
        assert!(before > 0.05);
        let after = self_retaining_step(params, &NormalizedMatrix::empty(), &anchor, &state)?;
        assert!((after.total_mass() - 1.0).abs() < 1e-9);
        // Must retain at least gamma * before (in fact rho * before on empty epoch).
        assert!(after.weight(&5) >= params.gamma() * before - 1e-12);
        let expected_empty = params.contraction_rate() * before;
        assert!((after.weight(&5) - expected_empty).abs() < 1e-12);
        Ok(())
    }

    #[test]
    fn empty_epoch_retention_matches_closed_form() -> Result<(), DrankingError> {
        let params = TrustParams::new(0.90, 0.70)?;
        let anchor = Anchor::subjective(0u8);
        let mut init_map = BTreeMap::new();
        init_map.insert(1u8, 1.0);
        let mut state = TrustState::new(init_map)?;

        let empty = NormalizedMatrix::empty();
        for _ in 0..10 {
            state = self_retaining_step(params, &empty, &anchor, &state)?;
        }
        // Closed form: B_{10} = 1 - rho^10 with rho = 0.7 + 0.3 * 0.9 = 0.97 -> 0.26257587...
        let expected = 1.0 - params.contraction_rate().powi(10);
        assert!((state.weight(&0) - expected).abs() < 1e-12);
        assert!((state.total_mass() - 1.0).abs() < 1e-12);
        Ok(())
    }

    #[test]
    fn conditional_fractional_sybil_bound_holds() -> Result<(), DrankingError> {
        let params = TrustParams::new(0.85, 0.70)?;
        let anchor = Anchor::subjective(0u8);
        let metering = ServiceMetering::new(1.0, 1.0)?;

        // Honest node 0 leaks 0.03 to adversary 2 and sends 0.97 to honest peer 1;
        // adversary 2 self-deals 1.0.
        let mat = aggregate_receipts(
            &[
                mk_receipt(0, 1, 1, 1, 0.97, 1),
                mk_receipt(0, 2, 1, 2, 0.03, 2),
                mk_receipt(1, 0, 1, 1, 1.0, 3),
                mk_receipt(2, 2, 1, 1, 1.0, 4),
            ],
            metering,
            1.0,
        )?;

        let adv: BTreeSet<u8> = [2u8].into_iter().collect();
        let mut state = anchor.to_initial_state();
        let mut max_g = 0.0_f64;
        for _ in 0..80 {
            let g_k = mat.get(&0, &2) * state.weight(&0) + mat.get(&1, &2) * state.weight(&1);
            max_g = max_g.max(g_k);
            state = self_retaining_step(params, &mat, &anchor, &state)?;
            assert!((state.total_mass() - 1.0).abs() < 1e-9);
        }
        let bound = params.alpha() * max_g / (1.0 - params.alpha());
        assert!(state.subset_mass(&adv) <= bound + 1e-9);
        Ok(())
    }

    #[test]
    fn blocklist_revocation_invariants_and_all_anchors_fail_closed() -> Result<(), DrankingError> {
        let params = TrustParams::new(0.85, 0.70)?;
        let anchor = Anchor::uniform([0u8, 1])?;
        let metering = ServiceMetering::new(1.0, 1.0)?;
        let mat = aggregate_receipts(
            &[
                mk_receipt(0, 2, 1, 1, 0.5, 1),
                mk_receipt(1, 2, 1, 1, 0.5, 2),
                mk_receipt(2, 2, 1, 1, 1.0, 3),
            ],
            metering,
            1.0,
        )?;

        let mut state = anchor.to_initial_state();
        for _ in 0..10 {
            state = self_retaining_step(params, &mat, &anchor, &state)?;
        }
        assert!(state.weight(&2) > 0.1);

        // Empty blocklist coincides with self_retaining_step.
        let empty_bl = BTreeSet::new();
        let s_plain = self_retaining_step(params, &mat, &anchor, &state)?;
        let s_bl_empty = blocklisted_self_retaining_step(params, &mat, &anchor, &empty_bl, &state)?;
        assert!(s_plain.l1_distance(&s_bl_empty) < 1e-12);

        // Revoking peer 2 and anchor 1 immediately zeroes both while preserving unit mass.
        let bl: BTreeSet<u8> = [1u8, 2u8].into_iter().collect();
        let revoked = blocklisted_self_retaining_step(params, &mat, &anchor, &bl, &state)?;
        assert_eq!(revoked.weight(&1), 0.0);
        assert_eq!(revoked.weight(&2), 0.0);
        assert!((revoked.total_mass() - 1.0).abs() < 1e-12);

        // Revoking all anchor peers fails closed.
        let all_anchors: BTreeSet<u8> = [0u8, 1u8].into_iter().collect();
        let err = blocklisted_self_retaining_step(params, &mat, &anchor, &all_anchors, &state);
        assert_eq!(err, Err(DrankingError::AllAnchorsRevoked));
        Ok(())
    }

    #[test]
    fn output_quantization_global_and_local_candidate_bounds() -> Result<(), DrankingError> {
        // Counterexample vector (5/16, 11/64, 11/64, 11/64, 11/64) at M = 16.
        let mut map = BTreeMap::new();
        map.insert(0u8, 5.0 / 16.0);
        for i in 1u8..5 {
            map.insert(i, 11.0 / 64.0);
        }
        let state = TrustState::new(map)?;
        let adv: BTreeSet<u8> = [0u8].into_iter().collect();

        let q = quantize_global(&state, 16)?;
        assert_eq!(q.total(), 13);
        assert_eq!(q.weight(&0), 5);
        // Floored share 5/13 <= (5/16) / (1 - 5/16) = 5/11.
        let upper = (5.0 / 16.0) / (1.0 - 5.0 / 16.0);
        assert!(q.subset_share(&adv) <= upper + 1e-12);

        // Scale <= N is rejected.
        assert!(matches!(
            quantize_global(&state, 5),
            Err(DrankingError::ScaleTooSmall { .. })
        ));

        // Local candidate set E = {0, 1} with mass 5/16 + 11/64 = 31/64.
        let candidates: BTreeSet<u8> = [0u8, 1u8].into_iter().collect();
        let q_local = quantize_candidate_set(&state, &candidates, 16)?;
        assert_eq!(q_local.total(), 7); // 5 + 2
        let local_upper = (5.0 / 16.0) / ((31.0 / 64.0) - 2.0 / 16.0);
        assert!(q_local.subset_share(&adv) <= local_upper + 1e-12);

        // Tiny remote candidate set with M * T(E) <= |E| fails closed instead of dividing by zero.
        let mut tiny_map = BTreeMap::new();
        tiny_map.insert(0u8, 0.9973);
        tiny_map.insert(1u8, 0.0027);
        let tiny_state = TrustState::new(tiny_map)?;
        let remote_only: BTreeSet<u8> = [1u8].into_iter().collect();
        assert!(matches!(
            quantize_candidate_set(&tiny_state, &remote_only, 16),
            Err(DrankingError::CandidateMassTooSmall { .. })
        ));
        Ok(())
    }

    #[test]
    fn conditional_input_perturbation_bound_holds() -> Result<(), DrankingError> {
        let params = TrustParams::new(0.85, 0.70)?;
        let anchor = Anchor::uniform([0u8, 1])?;
        let metering = ServiceMetering::new(1.0, 1.0)?;

        let mat_full = aggregate_receipts(
            &[
                mk_receipt(0, 2, 1, 1, 0.5, 1),
                mk_receipt(0, 3, 1, 2, 0.5, 2),
                mk_receipt(1, 2, 1, 1, 0.5, 3),
                mk_receipt(1, 3, 1, 2, 0.5, 4),
                mk_receipt(2, 3, 1, 1, 1.0, 5),
                mk_receipt(3, 2, 1, 1, 1.0, 6),
            ],
            metering,
            1.0,
        )?;
        // Peer 2 misses one edge (1 -> 3).
        let mat_partial = aggregate_receipts(
            &[
                mk_receipt(0, 2, 1, 1, 0.5, 1),
                mk_receipt(0, 3, 1, 2, 0.5, 2),
                mk_receipt(1, 2, 1, 1, 0.5, 3),
                mk_receipt(2, 3, 1, 1, 1.0, 5),
                mk_receipt(3, 2, 1, 1, 1.0, 6),
            ],
            metering,
            1.0,
        )?;

        let mut t1 = anchor.to_initial_state();
        let mut t2 = anchor.to_initial_state();
        let mut max_div = 0.0_f64;
        let mut max_delta = 0.0_f64;
        for _ in 0..40 {
            let f1 = algebra::self_retain_flux(&mat_full, &t1);
            let f2 = algebra::self_retain_flux(&mat_partial, &t1);
            let mut keys: BTreeSet<u8> = f1.keys().copied().collect();
            keys.extend(f2.keys().copied());
            let delta_k: f64 = keys
                .into_iter()
                .map(|k| {
                    (f1.get(&k).copied().unwrap_or(0.0) - f2.get(&k).copied().unwrap_or(0.0)).abs()
                })
                .sum();
            max_delta = max_delta.max(delta_k);

            t1 = self_retaining_step(params, &mat_full, &anchor, &t1)?;
            t2 = self_retaining_step(params, &mat_partial, &anchor, &t2)?;
            max_div = max_div.max(t1.l1_distance(&t2));
        }
        let theoretical = (params.alpha() * max_delta / (1.0 - params.alpha())).min(2.0);
        assert!(max_div <= theoretical + 1e-12);
        Ok(())
    }

    #[test]
    fn quantization_rejects_zero_denominator_and_excessive_scale() -> Result<(), DrankingError> {
        // Rounding edge case: 16 candidates at 0.05 - eps each; M=20 gives M * T(E) > 16
        // while each individual M * w floors to 0. Must return ZeroQuantizedTotal, never total=0.
        let mut map = BTreeMap::new();
        for i in 0u8..16 {
            map.insert(i, 0.049_999_999_999_999_996);
        }
        map.insert(16u8, 0.200_000_000_000_000_07);
        let state = TrustState::new(map)?;
        let candidates: BTreeSet<u8> = (0u8..16).collect();
        let err = quantize_candidate_set(&state, &candidates, 20);
        assert!(matches!(
            err,
            Err(DrankingError::ZeroQuantizedTotal | DrankingError::CandidateMassTooSmall { .. })
        ));

        // Scales above 2^53 are rejected to preserve exact f64 representation and prevent overflow.
        assert!(matches!(
            quantize_global(&state, u64::MAX),
            Err(DrankingError::ScaleOutOfRange { .. })
        ));
        assert!(matches!(
            quantize_global(&state, (1u64 << 57) - 16),
            Err(DrankingError::ScaleOutOfRange { .. })
        ));
        Ok(())
    }

    #[test]
    fn receipt_aggregation_guards_overflow_and_strict_law1() -> Result<(), DrankingError> {
        let metering = ServiceMetering::new(2.0, 1.0)?;
        let overflow_r = mk_receipt(0, 1, 1, 1, f64::MAX, 1);
        assert_eq!(
            aggregate_receipts(&[overflow_r], metering, 1.0),
            Err(DrankingError::WeightOverflow)
        );

        // Two finite providers summing past f64::MAX must return WeightOverflow, not [0, 0].
        let m1 = ServiceMetering::new(1.0, 1.0)?;
        let r1 = mk_receipt(0, 1, 1, 1, f64::MAX, 1);
        let r2 = mk_receipt(0, 2, 1, 2, f64::MAX, 2);
        assert_eq!(
            aggregate_receipts(&[r1, r2], m1, 1.0),
            Err(DrankingError::WeightOverflow)
        );

        // Row weights [9, 18, 1] and 25 equal weights both round > 1.0 on naive division;
        // must hold <= 1.0 strictly and survive serde round-trip.
        let mat = aggregate_receipts(
            &[
                mk_receipt(0, 1, 1, 1, 9.0, 1),
                mk_receipt(0, 2, 1, 2, 18.0, 2),
                mk_receipt(0, 3, 1, 3, 1.0, 3),
            ],
            m1,
            1.0,
        )?;
        assert!(mat.row_sum(&0) <= 1.0);

        let twenty_five: Vec<_> = (1u8..=25)
            .map(|p| mk_receipt(0, p, 1, u64::from(p), 1.0, p))
            .collect();
        let mat25 = aggregate_receipts(&twenty_five, m1, 1.0)?;
        assert!(mat25.row_sum(&0) <= 1.0);
        let json25 = serde_json::to_string(&mat25).map_err(|_| DrankingError::WeightOverflow)?;
        let roundtrip25: NormalizedMatrix<u8> =
            serde_json::from_str(&json25).map_err(|_| DrankingError::WeightOverflow)?;
        assert_eq!(mat25, roundtrip25);
        Ok(())
    }

    #[test]
    fn deserialization_enforces_all_type_invariants_and_idempotence() -> Result<(), DrankingError> {
        assert!(serde_json::from_str::<TrustParams>(r#"{"alpha":1.0,"gamma":0.5}"#).is_err());
        assert!(serde_json::from_str::<TrustParams>(r#"{"alpha":0.5,"gamma":-0.1}"#).is_err());
        assert!(serde_json::from_str::<Anchor<u8>>(r#"{"weights":{}}"#).is_err());
        assert!(serde_json::from_str::<TrustState<u8>>(r#"{"weights":{"0":0.5}}"#).is_err());
        assert!(serde_json::from_str::<ServiceMetering>(
            r#"{"relay_weight":-1.0,"store_weight":1.0}"#
        )
        .is_err());
        assert!(serde_json::from_str::<NormalizedMatrix<u8>>(
            r#"{"rows":{"0":{"1":0.7,"2":0.7}}}"#
        )
        .is_err());
        assert!(serde_json::from_str::<QuantizedWeights<u8>>(
            r#"{"scale":16,"weights":{"0":5},"total":0}"#
        )
        .is_err());
        assert!(serde_json::from_str::<QuantizedWeights<u8>>(
            r#"{"scale":16,"weights":{"0":17},"total":17}"#
        )
        .is_err());

        // Simplex serde round-trip must be bit-for-bit idempotent (preserving [2, 3, 2] at M=7).
        let mut map = BTreeMap::new();
        map.insert(0u8, 2.0 / 7.0);
        map.insert(1u8, 3.0 / 7.0);
        map.insert(2u8, 2.0 / 7.0);
        let state = TrustState::new(map)?;
        let json = serde_json::to_string(&state).map_err(|_| DrankingError::WeightOverflow)?;
        let decoded: TrustState<u8> =
            serde_json::from_str(&json).map_err(|_| DrankingError::WeightOverflow)?;
        assert_eq!(state, decoded);
        let q = quantize_global(&decoded, 7)?;
        assert_eq!((q.weight(&0), q.weight(&1), q.weight(&2)), (2, 3, 2));

        // Macroscopic drift within 1e-9 (e.g. 2^-31) is renormalized so M = 2^33 quantization
        // never exceeds scale and always survives serde round-trip.
        let drift = f64::from(1u32) / f64::from(1u32 << 31);
        for delta in [drift, -drift] {
            let mut m = BTreeMap::new();
            m.insert(0u8, 0.5);
            m.insert(1u8, 0.5 + delta);
            let st = TrustState::new(m)?;
            let scale = 1u64 << 33;
            let qd = quantize_global(&st, scale)?;
            assert!(qd.total() <= scale);
            let q_json = serde_json::to_string(&qd).map_err(|_| DrankingError::WeightOverflow)?;
            let q_back: QuantizedWeights<u8> =
                serde_json::from_str(&q_json).map_err(|_| DrankingError::WeightOverflow)?;
            assert_eq!(qd, q_back);
        }

        // Lossless float_roundtrip JSON preserves [1/13, 12/13] normalized matrix strictly <= 1.0.
        let m1 = ServiceMetering::new(1.0, 1.0)?;
        let mat13 = aggregate_receipts(
            &[
                mk_receipt(0, 1, 1, 1, 1.0, 1),
                mk_receipt(0, 2, 1, 2, 12.0, 2),
            ],
            m1,
            1.0,
        )?;
        let j13 = serde_json::to_string(&mat13).map_err(|_| DrankingError::WeightOverflow)?;
        let mat13_back: NormalizedMatrix<u8> =
            serde_json::from_str(&j13).map_err(|_| DrankingError::WeightOverflow)?;
        assert_eq!(mat13, mat13_back);
        Ok(())
    }
}
