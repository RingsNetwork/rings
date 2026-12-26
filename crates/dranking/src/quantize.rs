//! Single-step output quantization with global and local candidate-set bounds.
//!
//! Mirrors `DRanking/FixedPoint.lean`:
//! - `quantize_global`: enforces `M > N` (`floor_relative_share_bound`).
//! - `quantize_candidate_set`: enforces `M * T(E) > |E|` (`floor_candidate_set_bound`).
//!
//! Quantized outputs are for final scheduling/export only; never feed floored
//! integers back into multi-step iterations without a denominator floor.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::algebra::TrustState;
use crate::error::DrankingError;

/// Non-negative integer weights exported from a single-step floor quantization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuantizedWeights<Id: Ord> {
    scale: u64,
    weights: BTreeMap<Id, u64>,
    total: u64,
}

impl<Id: Ord> QuantizedWeights<Id> {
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
    pub fn subset_share(&self, subset: &BTreeSet<Id>) -> f64 {
        let num: u64 = subset.iter().map(|id| self.weight(id)).sum();
        (num as f64) / (self.total as f64)
    }

    /// Iterates over `(id, quantized_weight)` entries in canonical order.
    pub fn iter(&self) -> impl Iterator<Item = (&Id, u64)> {
        self.weights.iter().map(|(k, &v)| (k, v))
    }
}

/// Floors `scale * w` safely into `u64` (saturating at `u64::MAX` for defensive hygiene).
fn floor_scaled(scale: u64, w: f64) -> u64 {
    let prod = (scale as f64) * w;
    if !prod.is_finite() || prod <= 0.0 {
        0
    } else {
        prod.floor() as u64
    }
}

/// Quantizes the entire carrier `V` at fixed scale `M` (`floor_relative_share_bound`).
///
/// Precondition: `scale > state.carrier_len()`. Guarantees `total > 0` and
/// `T_hat(A) / T_hat(V) <= T(A) / (1 - N / M)`.
pub fn quantize_global<Id: Ord + Clone>(
    state: &TrustState<Id>,
    scale: u64,
) -> Result<QuantizedWeights<Id>, DrankingError> {
    let n = state.carrier_len();
    if (scale as u128) <= (n as u128) {
        return Err(DrankingError::ScaleTooSmall {
            scale,
            carrier_len: n,
        });
    }

    let mut weights = BTreeMap::new();
    let mut total: u64 = 0;
    for (id, w) in state.iter() {
        let q = floor_scaled(scale, w);
        total = total.saturating_add(q);
        weights.insert(id.clone(), q);
    }

    Ok(QuantizedWeights {
        scale,
        weights,
        total,
    })
}

/// Quantizes a local scheduling candidate subset `E` at scale `M` (`floor_candidate_set_bound`).
///
/// Precondition: `scale * T(E) > |E|` (and `scale > 0`). Guarantees `total > 0` and
/// `T_hat(A ∩ E) / T_hat(E) <= T(A ∩ E) / (T(E) - |E| / M)`.
pub fn quantize_candidate_set<Id: Ord + Clone>(
    state: &TrustState<Id>,
    candidates: &BTreeSet<Id>,
    scale: u64,
) -> Result<QuantizedWeights<Id>, DrankingError> {
    let candidate_len = candidates.len();
    let mass = state.subset_mass(candidates);
    if scale == 0 || (scale as f64) * mass <= (candidate_len as f64) {
        return Err(DrankingError::CandidateMassTooSmall {
            scale,
            candidate_len,
            mass,
        });
    }

    let mut weights = BTreeMap::new();
    let mut total: u64 = 0;
    for id in candidates {
        let q = floor_scaled(scale, state.weight(id));
        total = total.saturating_add(q);
        weights.insert(id.clone(), q);
    }

    Ok(QuantizedWeights {
        scale,
        weights,
        total,
    })
}
