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
/// Deserialization is bit-for-bit idempotent under lossless IEEE-754 formats (e.g.,
/// binary encodings or `serde_json` with `float_roundtrip`); lossy decimal parsers may
/// perturb individual floats by a few ULPs while preserving unit mass.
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
        Self::new(weights)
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

    /// Computes the renormalized surviving anchor `s_act = s|_{V \ blocklist} / S_surv`.
    ///
    /// Returns `Err(DrankingError::AllAnchorsRevoked)` if `blocklist` exhausts every peer
    /// in the anchor support. Uses compensated Neumaier summation to match
    /// `blocklisted_self_retaining_step`.
    pub fn surviving(&self, blocklist: &BTreeSet<Id>) -> Result<Self, DrankingError> {
        let s_act = renormalize_surviving_anchor(self, blocklist)?;
        Self::new(s_act)
    }
}

/// Validated non-negative, unit-mass trust distribution `t_k` (`sum t_k = 1`).
///
/// Invariant: contains only strictly positive (`> 0.0`) entries summing to `1.0`.
/// Deserialization is bit-for-bit idempotent under lossless IEEE-754 formats (e.g.,
/// binary encodings or `serde_json` with `float_roundtrip`); lossy decimal parsers may
/// perturb individual floats by a few ULPs while preserving unit mass.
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
        neumaier_sum(self.weights.values().copied())
    }

    /// Returns the total trust mass held by `subset`.
    pub fn subset_mass(&self, subset: &BTreeSet<Id>) -> f64 {
        neumaier_sum(subset.iter().map(|id| self.weight(id)))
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
        neumaier_sum(
            keys.into_iter()
                .map(|id| (self.weight(id) - other.weight(id)).abs()),
        )
    }
}

/// Streaming Neumaier compensated-summation accumulator.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct NeumaierAcc {
    sum: f64,
    c: f64,
}

impl NeumaierAcc {
    /// Adds one finite value into the compensated sum.
    pub(crate) fn add(&mut self, x: f64) {
        let t = self.sum + x;
        if self.sum.abs() >= x.abs() {
            self.c += (self.sum - t) + x;
        } else {
            self.c += (x - t) + self.sum;
        }
        self.sum = t;
    }

    /// Returns the compensated total.
    pub(crate) fn finish(self) -> f64 {
        self.sum + self.c
    }
}

/// Computes a compensated (Neumaier) sum to avoid rounding drift on large carriers.
pub(crate) fn neumaier_sum(values: impl IntoIterator<Item = f64>) -> f64 {
    let mut acc = NeumaierAcc::default();
    for x in values {
        acc.add(x);
    }
    acc.finish()
}

/// Validates a simplex map, strips explicit `0.0` entries, and renormalizes to a unit-mass fixed point.
fn canonicalize_simplex<Id: Ord>(
    weights: BTreeMap<Id, f64>,
    is_anchor: bool,
) -> Result<BTreeMap<Id, f64>, DrankingError> {
    let mut clean = BTreeMap::new();
    let mut raw_sum = 0.0;
    for (id, w) in weights {
        if !w.is_finite() || w < 0.0 {
            return Err(DrankingError::InvalidWeight(w));
        }
        if w > 0.0 {
            raw_sum += w;
            if !raw_sum.is_finite() {
                return Err(DrankingError::WeightOverflow);
            }
            clean.insert(id, w);
        }
    }
    if is_anchor && clean.is_empty() {
        return Err(DrankingError::EmptyAnchor);
    }
    let mut sum = neumaier_sum(clean.values().copied());
    if (sum - 1.0).abs() > MASS_TOLERANCE {
        return Err(DrankingError::NonUnitMass(sum));
    }
    // Iteratively renormalize only while doing so strictly reduces `|sum - 1.0|`.
    // This eliminates macroscopic drift (including `2^-50`) while converging to a
    // fixed point so repeated construction and serde round-trips remain idempotent.
    let mut err = (sum - 1.0).abs();
    for _ in 0..4 {
        if err == 0.0 {
            break;
        }
        let candidate: Vec<f64> = clean.values().map(|&v| v / sum).collect();
        let next_sum = neumaier_sum(candidate.iter().copied());
        let next_err = (next_sum - 1.0).abs();
        if next_err < err {
            for (slot, val) in clean.values_mut().zip(candidate) {
                *slot = val;
            }
            clean.retain(|_, v| *v > 0.0);
            sum = next_sum;
            err = next_err;
        } else {
            break;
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
/// Uses compensated summation for both row sums and per-destination flux accumulation so
/// wide graphs do not incur artificial self-retention or fan-in precision loss.
pub(crate) fn self_retain_flux<Id: Ord + Clone>(
    matrix: &NormalizedMatrix<Id>,
    state: &TrustState<Id>,
) -> BTreeMap<Id, f64> {
    let mut flux: BTreeMap<Id, NeumaierAcc> = BTreeMap::new();
    for (b, &tb) in &state.weights {
        if tb <= 0.0 {
            continue;
        }
        let row_sum = if let Some(row) = matrix.row(b) {
            for (a, &edge_weight) in row {
                if edge_weight > 0.0 {
                    flux.entry(a.clone()).or_default().add(edge_weight * tb);
                }
            }
            neumaier_sum(row.values().copied())
        } else {
            0.0
        };
        // Clamp defect at 0.0 to guard against floating-point rounding above 1.0.
        let defect = (1.0 - row_sum).max(0.0);
        if defect > 0.0 {
            flux.entry(b.clone()).or_default().add(defect * tb);
        }
    }
    flux.into_iter()
        .map(|(id, acc)| (id, acc.finish()))
        .collect()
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
    let surviving_mass = neumaier_sum(
        anchor
            .iter()
            .filter(|(id, _)| !blocklist.contains(*id))
            .map(|(_, w)| w),
    );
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
    let slashed_mass = neumaier_sum(
        state
            .iter()
            .filter(|(id, _)| blocklist.contains(*id))
            .map(|(_, w)| w),
    );

    // Compute `K^T * t'` where `K = selfRetainMat(C|_{U x U})`.
    let mut flux_acc: BTreeMap<Id, NeumaierAcc> = BTreeMap::new();
    for (b, &tb) in &state.weights {
        if tb <= 0.0 || blocklist.contains(b) {
            continue;
        }
        let restricted_row_sum = if let Some(row) = matrix.row(b) {
            for (a, &edge_weight) in row {
                if blocklist.contains(a) || edge_weight <= 0.0 {
                    continue;
                }
                flux_acc.entry(a.clone()).or_default().add(edge_weight * tb);
            }
            neumaier_sum(
                row.iter()
                    .filter(|(a, &edge_weight)| !blocklist.contains(*a) && edge_weight > 0.0)
                    .map(|(_, &edge_weight)| edge_weight),
            )
        } else {
            0.0
        };
        // Self-retention applies on unslashed `b` using the restricted row defect.
        let defect = (1.0 - restricted_row_sum).max(0.0);
        if defect > 0.0 {
            flux_acc.entry(b.clone()).or_default().add(defect * tb);
        }
    }

    let flux: BTreeMap<Id, f64> = flux_acc
        .into_iter()
        .map(|(id, acc)| (id, acc.finish()))
        .collect();
    let flow_total = neumaier_sum(flux.values().copied());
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
