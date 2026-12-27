//! Single-step output quantization with global and local candidate-set bounds.
//!
//! Mirrors `DRanking/FixedPoint.lean`:
//! - `quantize_global`: enforces `N < M <= 2^53` (`floor_relative_share_bound`).
//! - `quantize_candidate_set`: enforces `|E| < M * T(E)` and `M <= 2^53`
//!   (`floor_candidate_set_bound`).
//!
//! Restricting `M <= 2^53` guarantees `M` is exactly representable in IEEE-754 `f64`
//! and that quantized totals can never overflow `u64`. Quantized outputs are for final
//! scheduling/export only; never feed floored integers back into multi-step iterations.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::Deserialize;
use serde::Serialize;

use crate::algebra::TrustState;
use crate::error::DrankingError;

/// Maximum quantization scale `M = 2^53` representable without loss in IEEE-754 `f64`.
pub const MAX_QUANTIZE_SCALE: u64 = 1u64 << 53;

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

/// Floors `scale * w` safely into `u64` (bounded by `scale <= 2^53`).
fn floor_scaled(scale: u64, w: f64) -> u64 {
    let prod = (scale as f64) * w;
    if !prod.is_finite() || prod <= 0.0 {
        0
    } else {
        (prod.floor() as u64).min(scale)
    }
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

/// Quantizes a local scheduling candidate subset `E` at scale `M` (`floor_candidate_set_bound`).
///
/// Preconditions: `0 < scale <= MAX_QUANTIZE_SCALE` and `scale * T(E) > |E|`.
/// Guarantees `total > 0` (explicitly verified post-floor so rounding cannot yield a zero denominator).
pub fn quantize_candidate_set<Id: Ord + Clone>(
    state: &TrustState<Id>,
    candidates: &BTreeSet<Id>,
    scale: u64,
) -> Result<QuantizedWeights<Id>, DrankingError> {
    validate_scale(scale)?;
    let candidate_len = candidates.len();
    let mass = state.subset_mass(candidates);
    if (scale as f64) * mass <= (candidate_len as f64) {
        return Err(DrankingError::CandidateMassTooSmall {
            scale,
            candidate_len,
            mass,
        });
    }

    let mut weights = BTreeMap::new();
    for id in candidates {
        weights.insert(id.clone(), floor_scaled(scale, state.weight(id)));
    }

    QuantizedWeights::try_new(scale, weights)
}
