//! Sovereign anchor specification and node-level DRanking configuration (`#1457`).

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use rings_core::dht::Did;
use rings_core::dranking::EpochWindowPolicy;
use rings_core::dranking::ReceiptBudgetPolicy;
use rings_dranking::Anchor;
use rings_dranking::ServiceMetering;
use rings_dranking::TrustParams;
use serde::Deserialize;
use serde::Serialize;

use crate::dranking::error::DrankingNodeError;

/// Default propagation damping factor `alpha` from the DRanking 2.0 specification.
pub const DEFAULT_DRANKING_ALPHA: f64 = 0.85;
/// Default inertia retention factor `gamma` from the DRanking 2.0 specification.
pub const DEFAULT_DRANKING_GAMMA: f64 = 0.70;
/// Default Relay service metering weight `mu_relay`.
pub const DEFAULT_RELAY_WEIGHT: f64 = 1.0;
/// Default Store service metering weight `mu_store`.
pub const DEFAULT_STORE_WEIGHT: f64 = 1.0;
/// Default Law 1 per-row normalization cap `w_max`.
pub const DEFAULT_ROW_CAP_W_MAX: f64 = 100.0;

/// Declarative sovereign anchor choice for a node or application.
///
/// Supports both personal subjective anchoring (`s = e_u`) and community-maintained seed lists
/// (uniform or custom weighted) without any global coordination.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum AnchorSpec {
    /// Personal subjective anchor placing full unit mass on the local node (`s = e_self`).
    #[default]
    Subjective,
    /// Uniform anchor across a non-empty list of community or personal seed DIDs (`s(u) = 1/|S|`).
    UniformSeeds {
        /// Seed peer DIDs sharing equal anchor weight.
        peers: Vec<Did>,
    },
    /// Explicit weighted anchor map (`w > 0`, `sum w == 1.0`).
    WeightedSeeds {
        /// Map from seed peer DID to positive anchor weight.
        weights: BTreeMap<Did, f64>,
    },
}

impl AnchorSpec {
    /// Resolves this specification against `self_did` into a validated [`Anchor<Did>`].
    pub fn resolve(&self, self_did: Did) -> Result<Anchor<Did>, DrankingNodeError> {
        match self {
            Self::Subjective => Ok(Anchor::subjective(self_did)),
            Self::UniformSeeds { peers } => Ok(Anchor::uniform(peers.iter().copied())?),
            Self::WeightedSeeds { weights } => Ok(Anchor::new(weights.clone())?),
        }
    }
}

/// Checks whether at least one peer in `anchor` survives `blocklist` (`S_surv > 0`).
pub(crate) fn has_surviving_anchor(anchor: &Anchor<Did>, blocklist: &BTreeSet<Did>) -> bool {
    anchor
        .iter()
        .any(|(id, w)| w > 0.0 && !blocklist.contains(id))
}

/// Computes the renormalized surviving anchor `s_act = s|_{V \ blocklist} / S_surv`.
///
/// Fails closed with [`DrankingNodeError::AllAnchorsRevoked`] if `blocklist` revokes every
/// peer in `anchor`.
pub(crate) fn surviving_anchor(
    anchor: &Anchor<Did>,
    blocklist: &BTreeSet<Did>,
) -> Result<Anchor<Did>, DrankingNodeError> {
    if !has_surviving_anchor(anchor, blocklist) {
        return Err(DrankingNodeError::AllAnchorsRevoked);
    }
    let surviving_sum: f64 = anchor
        .iter()
        .filter(|(id, _)| !blocklist.contains(*id))
        .map(|(_, w)| w)
        .sum();
    if surviving_sum <= 0.0 || !surviving_sum.is_finite() {
        return Err(DrankingNodeError::AllAnchorsRevoked);
    }
    let weights: BTreeMap<Did, f64> = anchor
        .iter()
        .filter(|(id, _)| !blocklist.contains(*id))
        .map(|(&id, w)| (id, w / surviving_sum))
        .collect();
    Ok(Anchor::new(weights)?)
}

/// Default `alpha` helper for serde.
const fn default_alpha() -> f64 {
    DEFAULT_DRANKING_ALPHA
}

/// Default `gamma` helper for serde.
const fn default_gamma() -> f64 {
    DEFAULT_DRANKING_GAMMA
}

/// Default `relay_weight` helper for serde.
const fn default_relay_weight() -> f64 {
    DEFAULT_RELAY_WEIGHT
}

/// Default `store_weight` helper for serde.
const fn default_store_weight() -> f64 {
    DEFAULT_STORE_WEIGHT
}

/// Default `row_cap_w_max` helper for serde.
const fn default_row_cap_w_max() -> f64 {
    DEFAULT_ROW_CAP_W_MAX
}

/// Serializable node-level DRanking configuration (usable in native YAML and WASM JSON).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DrankingNodeConfig {
    /// Sovereign anchor policy (`subjective`, `uniform_seeds`, or `weighted_seeds`).
    #[serde(default)]
    pub anchor: AnchorSpec,
    /// Propagation damping factor `alpha in (0, 1)`.
    #[serde(default = "default_alpha")]
    pub alpha: f64,
    /// Inertia retention factor `gamma in (0, 1)`.
    #[serde(default = "default_gamma")]
    pub gamma: f64,
    /// Metering weight `mu_relay >= 0`.
    #[serde(default = "default_relay_weight")]
    pub relay_weight: f64,
    /// Metering weight `mu_store >= 0`.
    #[serde(default = "default_store_weight")]
    pub store_weight: f64,
    /// Law 1 per-row normalization cap `w_max > 0`.
    #[serde(default = "default_row_cap_w_max")]
    pub row_cap_w_max: f64,
    /// Initial persistent local blocklist `sl`.
    #[serde(default)]
    pub blocklist: BTreeSet<Did>,
    /// Local epoch windowing, grace-period, and retention policy.
    #[serde(default)]
    pub window_policy: EpochWindowPolicy,
    /// Per-epoch DoS verification and storage budgets.
    #[serde(default)]
    pub budget_policy: ReceiptBudgetPolicy,
}

impl Default for DrankingNodeConfig {
    fn default() -> Self {
        Self {
            anchor: AnchorSpec::Subjective,
            alpha: DEFAULT_DRANKING_ALPHA,
            gamma: DEFAULT_DRANKING_GAMMA,
            relay_weight: DEFAULT_RELAY_WEIGHT,
            store_weight: DEFAULT_STORE_WEIGHT,
            row_cap_w_max: DEFAULT_ROW_CAP_W_MAX,
            blocklist: BTreeSet::new(),
            window_policy: EpochWindowPolicy::default(),
            budget_policy: ReceiptBudgetPolicy::default(),
        }
    }
}

impl DrankingNodeConfig {
    /// Validates every parameter and resolves the anchor against `self_did`.
    pub fn validate(&self, self_did: Did) -> Result<ValidatedDrankingConfig, DrankingNodeError> {
        let params = TrustParams::new(self.alpha, self.gamma)?;
        let metering = ServiceMetering::new(self.relay_weight, self.store_weight)?;
        if !self.row_cap_w_max.is_finite() || self.row_cap_w_max <= 0.0 {
            return Err(DrankingNodeError::InvalidRowCap(self.row_cap_w_max));
        }
        let anchor = self.anchor.resolve(self_did)?;
        if !has_surviving_anchor(&anchor, &self.blocklist) {
            return Err(DrankingNodeError::AllAnchorsRevoked);
        }
        Ok(ValidatedDrankingConfig {
            anchor_spec: self.anchor.clone(),
            anchor,
            params,
            metering,
            row_cap_w_max: self.row_cap_w_max,
            blocklist: self.blocklist.clone(),
            window_policy: self.window_policy,
            budget_policy: self.budget_policy,
        })
    }
}

/// Validated, invariant-checked DRanking node configuration ready to construct an engine.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedDrankingConfig {
    /// Original declarative anchor specification.
    pub(crate) anchor_spec: AnchorSpec,
    /// Resolved unit-mass anchor distribution `s`.
    pub(crate) anchor: Anchor<Did>,
    /// Validated `(alpha, gamma)` parameters.
    pub(crate) params: TrustParams,
    /// Validated `(mu_relay, mu_store)` metering weights.
    pub(crate) metering: ServiceMetering,
    /// Validated Law 1 row cap `w_max > 0`.
    pub(crate) row_cap_w_max: f64,
    /// Initial local blocklist (guaranteed to leave at least one anchor peer unrevoked).
    pub(crate) blocklist: BTreeSet<Did>,
    /// Validated epoch windowing policy.
    pub(crate) window_policy: EpochWindowPolicy,
    /// Validated per-epoch DoS budget policy.
    pub(crate) budget_policy: ReceiptBudgetPolicy,
}
