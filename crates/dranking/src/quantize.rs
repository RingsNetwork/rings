//! Single-step output quantization with global and local candidate-set bounds.
//!
//! Mirrors `DRanking/FixedPoint.lean`:
//! - `quantize_global`: enforces `N < M <= 2^40` (`floor_relative_share_bound`).
//! - `quantize_candidate_set`: enforces `|E| < M * T(E)` and `M <= 2^40`
//!   (`floor_candidate_set_bound`).
//!
//! Restricting `M <= 2^40` leaves 13 bits of headroom below IEEE-754 `f64`'s 53-bit
//! significand so `M * |sum(w) - 1| << 1`, and exact dyadic flooring prevents upward
//! rounding before `floor`. Quantized outputs are for final scheduling/export only;
//! never feed floored integers back into multi-step iterations.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::Deserialize;
use serde::Serialize;

use crate::algebra::TrustState;
use crate::error::DrankingError;

/// Maximum quantization scale `M = 2^40` (`1_099_511_627_776`).
///
/// Leaving 13 bits of headroom below IEEE-754 `f64`'s 53-bit significand ensures
/// `M * |sum(w) - 1| << 1` for every canonicalized `TrustState`, so exact dyadic
/// flooring satisfies `M - |V| <= sum(floor(M * w)) <= M`.
pub const MAX_QUANTIZE_SCALE: u64 = 1u64 << 40;

#[derive(Deserialize)]
struct RawQuantizedWeights<Id: Ord> {
    scale: u64,
    weights: BTreeMap<Id, u64>,
    total: u64,
}

/// Non-negative integer weights exported from a single-step floor quantization.
///
/// Invariant: `0 < scale <= MAX_QUANTIZE_SCALE`, `total > 0`, and `total == sum(weights)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    try_from = "RawQuantizedWeights<Id>",
    bound(deserialize = "Id: Ord + Deserialize<'de>")
)]
pub struct QuantizedWeights<Id: Ord> {
    scale: u64,
    weights: BTreeMap<Id, u64>,
    total: u64,
}

impl<Id: Ord> TryFrom<RawQuantizedWeights<Id>> for QuantizedWeights<Id> {
    type Error = DrankingError;

    fn try_from(raw: RawQuantizedWeights<Id>) -> Result<Self, Self::Error> {
        let validated = Self::try_new(raw.scale, raw.weights)?;
        if validated.total != raw.total {
            return Err(DrankingError::InvalidQuantizedWeights);
        }
        Ok(validated)
    }
}

impl<Id: Ord> QuantizedWeights<Id> {
    /// Shared validated constructor enforcing `0 < scale <= MAX_QUANTIZE_SCALE`,
    /// every entry `w <= scale`, and `0 < sum(weights) <= scale`.
    fn try_new(scale: u64, weights: BTreeMap<Id, u64>) -> Result<Self, DrankingError> {
        validate_scale(scale)?;
        if weights.values().any(|&w| w > scale) {
            return Err(DrankingError::InvalidQuantizedWeights);
        }
        let sum: u128 = weights.values().map(|&w| u128::from(w)).sum();
        if sum == 0 {
            return Err(DrankingError::ZeroQuantizedTotal);
        }
        if sum > u128::from(scale) {
            return Err(DrankingError::InvalidQuantizedWeights);
        }
        let total = u64::try_from(sum).map_err(|_| DrankingError::InvalidQuantizedWeights)?;
        Ok(Self {
            scale,
            weights,
            total,
        })
    }

    /// Returns the quantization scale `M`.
    pub fn scale(&self) -> u64 {
        self.scale
    }

    /// Returns the sum of all quantized weights (`> 0` guaranteed by construction).
    pub fn total(&self) -> u64 {
        self.total
    }

    /// Returns the quantized integer weight for `id` (`0` if absent).
    pub fn weight(&self, id: &Id) -> u64 {
        self.weights.get(id).copied().unwrap_or(0)
    }

    /// Returns the quantized relative share of `subset` as `sum_{a in subset} w(a) / total`.
    ///
    /// Uses `u128` accumulation so summing over arbitrary subsets can never overflow.
    pub fn subset_share(&self, subset: &BTreeSet<Id>) -> f64 {
        let num: u128 = subset.iter().map(|id| u128::from(self.weight(id))).sum();
        (num as f64) / (self.total as f64)
    }

    /// Iterates over `(id, quantized_weight)` entries in canonical order.
    pub fn iter(&self) -> impl Iterator<Item = (&Id, u64)> {
        self.weights.iter().map(|(k, &v)| (k, v))
    }
}

/// Validates that `scale` lies in `1..=MAX_QUANTIZE_SCALE`.
fn validate_scale(scale: u64) -> Result<(), DrankingError> {
    if scale == 0 || scale > MAX_QUANTIZE_SCALE {
        return Err(DrankingError::ScaleOutOfRange {
            scale,
            max_scale: MAX_QUANTIZE_SCALE,
        });
    }
    Ok(())
}

/// Computes the exact mathematical `floor(scale * w)` for a non-negative `f64` weight
/// without intermediate floating-point multiplication rounding upward.
///
/// Precondition: `scale <= MAX_QUANTIZE_SCALE <= 2^53`, so `scale * mantissa < 2^106`
/// fits in `u128` without overflow.
fn floor_scaled(scale: u64, w: f64) -> u64 {
    if !w.is_finite() || w <= 0.0 || scale == 0 {
        return 0;
    }
    if w >= 1.0 {
        return scale;
    }
    let bits = w.to_bits();
    let exp_biased = ((bits >> 52) & 0x7ff) as i32;
    if exp_biased == 0 {
        // Subnormal `w < 2^-1022`: for `scale <= 2^53`, `scale * w < 2^-969 < 1`.
        return 0;
    }
    let mantissa = (1u64 << 52) | (bits & ((1u64 << 52) - 1));
    // Exact value is `mantissa * 2^(exp_biased - 1023 - 52)`.
    // Since `w < 1.0`, `exp_biased <= 1022`, so `shift = 1075 - exp_biased >= 53`.
    let shift = (1075 - exp_biased) as u32;
    if shift >= 128 {
        return 0;
    }
    let prod = u128::from(scale) * u128::from(mantissa);
    let floored = prod >> shift;
    u64::try_from(floored).unwrap_or(scale).min(scale)
}

/// Quantizes the entire carrier `V` at fixed scale `M` (`floor_relative_share_bound`).
///
/// Preconditions: `state.carrier_len() < scale <= MAX_QUANTIZE_SCALE`.
/// Guarantees `total > 0` (checked post-floor to guard against floating-point edge cases).
pub fn quantize_global<Id: Ord + Clone>(
    state: &TrustState<Id>,
    scale: u64,
) -> Result<QuantizedWeights<Id>, DrankingError> {
    validate_scale(scale)?;
    let n = state.carrier_len();
    if (scale as u128) <= (n as u128) {
        return Err(DrankingError::ScaleTooSmall {
            scale,
            carrier_len: n,
        });
    }

    let mut weights = BTreeMap::new();
    for (id, w) in state.iter() {
        weights.insert(id.clone(), floor_scaled(scale, w));
    }

    QuantizedWeights::try_new(scale, weights)
}

/// Adds `val << bit_pos` into an 1152-bit little-endian fixed-point accumulator
/// where bit `1074` represents `2^0 = 1`.
fn add_shifted_u128(acc: &mut [u64; 18], val: u128, bit_pos: usize) {
    let word = bit_pos / 64;
    let rem = bit_pos % 64;
    let lo = (val as u64) << rem;
    let mid = if rem == 0 {
        (val >> 64) as u64
    } else {
        (val >> (64 - rem)) as u64
    };
    let hi = if rem == 0 {
        0u64
    } else {
        (val >> (128 - rem)) as u64
    };
    let mut carry = 0u128;
    let mut limbs = [lo, mid, hi].into_iter();
    for slot in acc.iter_mut().skip(word) {
        let addend = match limbs.next() {
            Some(limb) => u128::from(limb),
            None if carry == 0 => break,
            None => 0,
        };
        let sum = u128::from(*slot) + addend + carry;
        *slot = sum as u64;
        carry = sum >> 64;
    }
}

/// Tests the exact dyadic inequality `scale * sum(weights) > threshold` without
/// intermediate floating-point rounding.
///
/// Every finite `w in (0, 1]` is an exact integer multiple of `2^-1074`, so summing
/// `scale * w` into `[u64; 18]` (with bit `1074` at `2^0`) is lossless for `scale <= 2^40`.
fn exact_scaled_sum_gt(
    scale: u64,
    weights: impl IntoIterator<Item = f64>,
    threshold: u128,
) -> bool {
    let mut acc = [0u64; 18];
    for w in weights {
        if !w.is_finite() || w <= 0.0 {
            continue;
        }
        if w >= 1.0 {
            add_shifted_u128(&mut acc, u128::from(scale), 1074);
            continue;
        }
        let bits = w.to_bits();
        let exp_biased = ((bits >> 52) & 0x7ff) as usize;
        let frac = bits & ((1u64 << 52) - 1);
        let (mantissa, bit_pos) = if exp_biased == 0 {
            // Subnormal: `frac * 2^-1074`.
            (frac, 0usize)
        } else {
            // Normal: `((1 << 52) | frac) * 2^(exp_biased - 1075)`.
            ((1u64 << 52) | frac, exp_biased - 1)
        };
        add_shifted_u128(&mut acc, u128::from(scale) * u128::from(mantissa), bit_pos);
    }
    let [ref low @ .., w16, w17] = acc;
    let frac_mask = (1u64 << 50) - 1;
    let int_part = u128::from(w16 >> 50) | (u128::from(w17) << 14);
    let has_frac = (w16 & frac_mask) != 0 || low.iter().any(|&w| w != 0);
    int_part > threshold || (int_part == threshold && has_frac)
}

/// Quantizes a local scheduling candidate subset `E` at scale `M` (`floor_candidate_set_bound`).
///
/// Preconditions: `0 < scale <= MAX_QUANTIZE_SCALE` and exact `scale * T(E) > |E|`.
/// Guarantees `total > 0` (explicitly verified post-floor so rounding cannot yield a zero denominator).
pub fn quantize_candidate_set<Id: Ord + Clone>(
    state: &TrustState<Id>,
    candidates: &BTreeSet<Id>,
    scale: u64,
) -> Result<QuantizedWeights<Id>, DrankingError> {
    validate_scale(scale)?;
    let candidate_len = candidates.len();
    if !exact_scaled_sum_gt(
        scale,
        candidates.iter().map(|id| state.weight(id)),
        candidate_len as u128,
    ) {
        return Err(DrankingError::CandidateMassTooSmall {
            scale,
            candidate_len,
            mass: state.subset_mass(candidates),
        });
    }

    let mut weights = BTreeMap::new();
    for id in candidates {
        weights.insert(id.clone(), floor_scaled(scale, state.weight(id)));
    }

    QuantizedWeights::try_new(scale, weights)
}
