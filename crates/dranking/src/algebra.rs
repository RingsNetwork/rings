//! Self-retaining damped trust algebra and local blocklist revocation.
//!
//! Mirrors the Lean 4 formalization in `RingsNetwork/rings-dranking`:
//! - `self_retaining_step`: `DRanking/SelfRetaining.lean` (`selfRetainingStep`)
//! - `blocklisted_self_retaining_step`: `DRanking/SelfRetaining.lean` (`blocklistedSelfRetainingStep`)

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::Deserialize;
use serde::Serialize;

use crate::error::DrankingError;
use crate::receipt::NormalizedMatrix;

/// Tolerance for accepting an external unit-mass vector before exact renormalization.
const MASS_TOLERANCE: f64 = 1e-9;

#[derive(Deserialize)]
struct RawTrustParams {
    alpha: f64,
    gamma: f64,
}

/// Parameters for the self-retaining damped trust operator.
///
/// Invariant: `0 < alpha < 1` and `0 < gamma < 1`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawTrustParams")]
pub struct TrustParams {
    alpha: f64,
    gamma: f64,
}

impl TryFrom<RawTrustParams> for TrustParams {
    type Error = DrankingError;

    fn try_from(raw: RawTrustParams) -> Result<Self, Self::Error> {
        Self::new(raw.alpha, raw.gamma)
    }
}

impl TrustParams {
    /// Creates validated trust parameters with `alpha in (0, 1)` and `gamma in (0, 1)`.
    pub fn new(alpha: f64, gamma: f64) -> Result<Self, DrankingError> {
        if !alpha.is_finite() || alpha <= 0.0 || alpha >= 1.0 {
            return Err(DrankingError::InvalidAlpha(alpha));
        }
        if !gamma.is_finite() || gamma <= 0.0 || gamma >= 1.0 {
            return Err(DrankingError::InvalidGamma(gamma));
        }
        Ok(Self { alpha, gamma })
    }

    /// Returns the propagation damping factor `alpha`.
    pub fn alpha(self) -> f64 {
        self.alpha
    }

    /// Returns the inertia retention factor `gamma`.
    pub fn gamma(self) -> f64 {
        self.gamma
    }

    /// Returns the combined contraction / empty-epoch retention rate `rho = gamma + (1 - gamma) * alpha`.
    pub fn contraction_rate(self) -> f64 {
        self.gamma + (1.0 - self.gamma) * self.alpha
    }
}

#[derive(Deserialize)]
struct RawSimplex<Id: Ord> {
    weights: BTreeMap<Id, f64>,
}

/// Validated non-negative, unit-mass anchor distribution `s` (`sum s = 1`).
///
/// Invariant: contains only strictly positive (`> 0.0`) entries summing to `1.0`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    try_from = "RawSimplex<Id>",
    bound(deserialize = "Id: Ord + Clone + Deserialize<'de>")
)]
pub struct Anchor<Id: Ord> {
    weights: BTreeMap<Id, f64>,
}

impl<Id: Ord + Clone> TryFrom<RawSimplex<Id>> for Anchor<Id> {
    type Error = DrankingError;

    fn try_from(raw: RawSimplex<Id>) -> Result<Self, Self::Error> {
        Self::new(raw.weights)
    }
}

impl<Id: Ord + Clone> Anchor<Id> {
    /// Creates an anchor from explicit non-negative weights summing to `1.0`.
    ///
    /// Explicit zero entries are stripped so carrier representation is canonical.
    pub fn new(weights: BTreeMap<Id, f64>) -> Result<Self, DrankingError> {
        let canonical = canonicalize_simplex(weights, true)?;
        Ok(Self { weights: canonical })
    }

    /// Creates a single-peer subjective anchor `s = e_u`.
    pub fn subjective(self_id: Id) -> Self {
        let mut weights = BTreeMap::new();
        weights.insert(self_id, 1.0);
        Self { weights }
    }

    /// Creates a uniform anchor across a non-empty list of peers.
    pub fn uniform(peers: impl IntoIterator<Item = Id>) -> Result<Self, DrankingError> {
        let unique: BTreeSet<Id> = peers.into_iter().collect();
        if unique.is_empty() {
            return Err(DrankingError::EmptyAnchor);
        }
        let share = 1.0 / (unique.len() as f64);
        let weights = unique.into_iter().map(|id| (id, share)).collect();
        Ok(Self { weights })
    }

    /// Returns the anchor weight `s(id)` (`0.0` if absent).
    pub fn weight(&self, id: &Id) -> f64 {
        self.weights.get(id).copied().unwrap_or(0.0)
    }

    /// Iterates over `(id, s(id))` pairs in the anchor support.
    pub fn iter(&self) -> impl Iterator<Item = (&Id, f64)> {
        self.weights.iter().map(|(k, &v)| (k, v))
    }

    /// Builds the cold-start trust state `t_0 = s`.
    pub fn to_initial_state(&self) -> TrustState<Id> {
        TrustState {
            weights: self.weights.clone(),
        }
    }
}

/// Validated non-negative, unit-mass trust distribution `t_k` (`sum t_k = 1`).
///
/// Invariant: contains only strictly positive (`> 0.0`) entries summing to `1.0`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    try_from = "RawSimplex<Id>",
    bound(deserialize = "Id: Ord + Clone + Deserialize<'de>")
)]
pub struct TrustState<Id: Ord> {
    weights: BTreeMap<Id, f64>,
}

impl<Id: Ord + Clone> TryFrom<RawSimplex<Id>> for TrustState<Id> {
    type Error = DrankingError;

    fn try_from(raw: RawSimplex<Id>) -> Result<Self, Self::Error> {
        Self::new(raw.weights)
    }
}

impl<Id: Ord + Clone> TrustState<Id> {
    /// Constructs a validated trust state from a simplex map (`w >= 0`, `sum w == 1`).
    ///
    /// Explicit zero entries are stripped and weights are renormalized to exact unit mass.
    pub fn new(weights: BTreeMap<Id, f64>) -> Result<Self, DrankingError> {
        let canonical = canonicalize_simplex(weights, false)?;
        Ok(Self { weights: canonical })
    }

    /// Returns the trust weight `t_k(id)` (`0.0` if absent).
    pub fn weight(&self, id: &Id) -> f64 {
        self.weights.get(id).copied().unwrap_or(0.0)
    }

    /// Returns the total mass `sum_v t_k(v)`.
    pub fn total_mass(&self) -> f64 {
        self.weights.values().sum()
    }

    /// Returns the total trust mass held by `subset`.
    pub fn subset_mass(&self, subset: &BTreeSet<Id>) -> f64 {
        subset.iter().map(|id| self.weight(id)).sum()
    }

    /// Returns the number of strictly positive peers in the state carrier.
    pub fn carrier_len(&self) -> usize {
        self.weights.len()
    }

    /// Iterates over `(id, t_k(id))` pairs in canonical key order.
    pub fn iter(&self) -> impl Iterator<Item = (&Id, f64)> {
        self.weights.iter().map(|(k, &v)| (k, v))
    }

    /// Computes the `l1` distance `sum_v |self(v) - other(v)|`.
    pub fn l1_distance(&self, other: &Self) -> f64 {
        let mut keys: BTreeSet<&Id> = self.weights.keys().collect();
        keys.extend(other.weights.keys());
        keys.into_iter()
            .map(|id| (self.weight(id) - other.weight(id)).abs())
            .sum()
    }
}

/// Validates a simplex map, strips explicit `0.0` entries, and renormalizes to unit mass.
fn canonicalize_simplex<Id: Ord>(
    weights: BTreeMap<Id, f64>,
    is_anchor: bool,
) -> Result<BTreeMap<Id, f64>, DrankingError> {
    let mut clean = BTreeMap::new();
    let mut sum = 0.0;
    for (id, w) in weights {
        if !w.is_finite() || w < 0.0 {
            return Err(DrankingError::InvalidWeight(w));
        }
        if w > 0.0 {
            sum += w;
            if !sum.is_finite() {
                return Err(DrankingError::WeightOverflow);
            }
            clean.insert(id, w);
        }
    }
    if is_anchor && clean.is_empty() {
        return Err(DrankingError::EmptyAnchor);
    }
    if (sum - 1.0).abs() > MASS_TOLERANCE {
        return Err(DrankingError::NonUnitMass(sum));
    }
    // Renormalize macroscopic drift (e.g., 2^-31) back to exact unit mass while leaving
    // ULP-level summation noise untouched so serde round-trips remain bit-for-bit idempotent.
    let ulp_band = 4.0 * (clean.len() as f64) * f64::EPSILON;
    if (sum - 1.0).abs() > ulp_band {
        for w in clean.values_mut() {
            *w /= sum;
        }
    }
    Ok(clean)
}

/// Collects the union of all peer IDs present in `state`, `anchor`, and `matrix`.
fn collect_universe<Id: Ord + Clone>(
    state: &TrustState<Id>,
    anchor: &Anchor<Id>,
    matrix: &NormalizedMatrix<Id>,
) -> BTreeSet<Id> {
    let mut universe: BTreeSet<Id> = state.weights.keys().cloned().collect();
    universe.extend(anchor.weights.keys().cloned());
    universe.extend(matrix.support().into_iter().cloned());
    universe
}

/// Computes `C_eff^T * t` where `C_eff[b, a] = C[b, a] + (1 - sum_a' C[b, a']) * 1_{a = b}`.
///
/// Unspent row budget stays on signer `b` rather than evaporating or collapsing into seeds.
pub(crate) fn self_retain_flux<Id: Ord + Clone>(
    matrix: &NormalizedMatrix<Id>,
    state: &TrustState<Id>,
) -> BTreeMap<Id, f64> {
    let mut flux: BTreeMap<Id, f64> = BTreeMap::new();
    for (b, &tb) in &state.weights {
        if tb <= 0.0 {
            continue;
        }
        let mut row_sum = 0.0;
        if let Some(row) = matrix.row(b) {
            for (a, &edge_weight) in row {
                row_sum += edge_weight;
                if edge_weight > 0.0 {
                    *flux.entry(a.clone()).or_insert(0.0) += edge_weight * tb;
                }
            }
        }
        // Clamp defect at 0.0 to guard against floating-point rounding above 1.0.
        let defect = (1.0 - row_sum).max(0.0);
        if defect > 0.0 {
            *flux.entry(b.clone()).or_insert(0.0) += defect * tb;
        }
    }
    flux
}

/// Applies one epoch of the self-retaining damped trust operator (`selfRetainingStep`):
///
/// `t_{k+1}(a) = gamma * t_k(a) + (1 - gamma) * [alpha * (C_eff^T t_k)(a) + (1 - alpha) * s(a)]`.
pub fn self_retaining_step<Id: Ord + Clone>(
    params: TrustParams,
    matrix: &NormalizedMatrix<Id>,
    anchor: &Anchor<Id>,
    state: &TrustState<Id>,
) -> Result<TrustState<Id>, DrankingError> {
    let universe = collect_universe(state, anchor, matrix);
    let flux = self_retain_flux(matrix, state);
    let alpha = params.alpha();
    let gamma = params.gamma();

    let mut next = BTreeMap::new();
    for a in universe {
        let ta = state.weight(&a);
        let fa = flux.get(&a).copied().unwrap_or(0.0);
        let sa = anchor.weight(&a);
        let val = gamma * ta + (1.0 - gamma) * (alpha * fa + (1.0 - alpha) * sa);
        if val > 0.0 {
            next.insert(a, val);
        }
    }
    TrustState::new(next)
}

/// Computes the renormalized surviving anchor `s_act = s|_U / S_surv` over `U = V \ blocklist`.
///
/// Returns `Err(DrankingError::AllAnchorsRevoked)` if `blocklist` exhausts the entire anchor.
fn renormalize_surviving_anchor<Id: Ord + Clone>(
    anchor: &Anchor<Id>,
    blocklist: &BTreeSet<Id>,
) -> Result<BTreeMap<Id, f64>, DrankingError> {
    let surviving_mass: f64 = anchor
        .iter()
        .filter(|(id, _)| !blocklist.contains(*id))
        .map(|(_, w)| w)
        .sum();
    if surviving_mass <= 0.0 {
        return Err(DrankingError::AllAnchorsRevoked);
    }
    let s_act = anchor
        .iter()
        .filter(|(id, _)| !blocklist.contains(*id))
        .map(|(id, w)| (id.clone(), w / surviving_mass))
        .collect();
    Ok(s_act)
}

/// Applies one epoch of local blocklist revocation (`blocklistedSelfRetainingStep`):
///
/// 1. Restricts `t_k` and `C_k` (both rows and columns) to `U = V \ blocklist` (zero-extended).
/// 2. Applies diagonal self-retention to the restricted matrix `C'` to form `K = C'_eff`.
/// 3. Renormalizes surviving anchors to `s_act` (failing closed if all anchors are revoked).
/// 4. Redirects forfeited blocklisted mass `M_sl` and unpropagated mass `1 - F_tot` to `s_act`.
///
/// When `blocklist` is empty, this coincides identically with `self_retaining_step`.
pub fn blocklisted_self_retaining_step<Id: Ord + Clone>(
    params: TrustParams,
    matrix: &NormalizedMatrix<Id>,
    anchor: &Anchor<Id>,
    blocklist: &BTreeSet<Id>,
    state: &TrustState<Id>,
) -> Result<TrustState<Id>, DrankingError> {
    if blocklist.is_empty() {
        return self_retaining_step(params, matrix, anchor, state);
    }

    let s_act = renormalize_surviving_anchor(anchor, blocklist)?;
    let alpha = params.alpha();
    let gamma = params.gamma();

    // Forfeited mass from revoked peers is redirected to `s_act` to preserve unit mass.
    let slashed_mass: f64 = state
        .iter()
        .filter(|(id, _)| blocklist.contains(*id))
        .map(|(_, w)| w)
        .sum();

    // Compute `K^T * t'` where `K = selfRetainMat(C|_{U x U})`.
    let mut flux: BTreeMap<Id, f64> = BTreeMap::new();
    let mut flow_total = 0.0;
    for (b, &tb) in &state.weights {
        if tb <= 0.0 || blocklist.contains(b) {
            continue;
        }
        let mut restricted_row_sum = 0.0;
        if let Some(row) = matrix.row(b) {
            for (a, &edge_weight) in row {
                if blocklist.contains(a) || edge_weight <= 0.0 {
                    continue;
                }
                restricted_row_sum += edge_weight;
                let contrib = edge_weight * tb;
                *flux.entry(a.clone()).or_insert(0.0) += contrib;
                flow_total += contrib;
            }
        }
        // Self-retention applies on unslashed `b` using the restricted row defect.
        let defect = (1.0 - restricted_row_sum).max(0.0);
        if defect > 0.0 {
            let contrib = defect * tb;
            *flux.entry(b.clone()).or_insert(0.0) += contrib;
            flow_total += contrib;
        }
    }

    let unpropagated = (1.0 - flow_total).max(0.0);
    let universe = collect_universe(state, anchor, matrix);
    let mut next = BTreeMap::new();
    for a in universe {
        if blocklist.contains(&a) {
            continue;
        }
        let t_a = state.weight(&a);
        let f_a = flux.get(&a).copied().unwrap_or(0.0);
        let s_a = s_act.get(&a).copied().unwrap_or(0.0);
        let val = gamma * (t_a + slashed_mass * s_a)
            + (1.0 - gamma) * (alpha * (f_a + unpropagated * s_a) + (1.0 - alpha) * s_a);
        if val > 0.0 {
            next.insert(a, val);
        }
    }
    TrustState::new(next)
}
