//! Sovereign anchor specification and node-level DRanking configuration (`#1457`).
//!
//! Factored into two orthogonal axes:
//! - [`DrankingRuntimeParams`]: immutable mathematical, windowing, and DoS budget parameters.
//! - [`SovereignPolicy`]: single source of truth for the node's local anchor `s` and blocklist `sl`.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use rings_core::dht::Did;
use rings_core::dranking::EpochWindowPolicy;
use rings_core::dranking::ReceiptBudgetPolicy;
use rings_dranking::Anchor;
use rings_dranking::DrankingError;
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

/// Maps `DrankingError::AllAnchorsRevoked` to the top-level [`DrankingNodeError::AllAnchorsRevoked`].
pub(crate) fn map_surviving_error(err: DrankingError) -> DrankingNodeError {
    match err {
        DrankingError::AllAnchorsRevoked => DrankingNodeError::AllAnchorsRevoked,
        other => DrankingNodeError::Algebra(other),
    }
}

/// Immutable mathematical, windowing, and DoS budget parameters for a DRanking engine.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DrankingRuntimeParams {
    /// Validated `(alpha, gamma)` parameters.
    pub(crate) params: TrustParams,
    /// Validated `(mu_relay, mu_store)` metering weights.
    pub(crate) metering: ServiceMetering,
    /// Validated Law 1 row cap `w_max > 0`.
    pub(crate) row_cap_w_max: f64,
    /// Validated epoch windowing policy.
    pub(crate) window_policy: EpochWindowPolicy,
    /// Validated per-epoch DoS budget policy.
    pub(crate) budget_policy: ReceiptBudgetPolicy,
}

/// Canonical mutable sovereign policy holding a node's active anchor `s` and local blocklist `sl`.
///
/// Invariant: `anchor.surviving(&blocklist)` is always `Ok(_)` (at least one anchor peer survives).
#[derive(Debug, Clone, PartialEq)]
pub struct SovereignPolicy {
    /// Active declarative anchor specification.
    anchor_spec: AnchorSpec,
    /// Resolved active anchor distribution `s`.
    anchor: Anchor<Did>,
    /// Persistent local blocklist `sl`.
    blocklist: BTreeSet<Did>,
}

impl SovereignPolicy {
    /// Constructs a validated sovereign policy, failing closed if `blocklist` revokes all anchors.
    pub fn new(
        self_did: Did,
        anchor_spec: AnchorSpec,
        blocklist: BTreeSet<Did>,
    ) -> Result<Self, DrankingNodeError> {
        let anchor = anchor_spec.resolve(self_did)?;
        let _ = anchor.surviving(&blocklist).map_err(map_surviving_error)?;
        Ok(Self {
            anchor_spec,
            anchor,
            blocklist,
        })
    }

    /// Returns the active declarative anchor specification.
    pub const fn anchor_spec(&self) -> &AnchorSpec {
        &self.anchor_spec
    }

    /// Returns the resolved active anchor `s`.
    pub const fn anchor(&self) -> &Anchor<Did> {
        &self.anchor
    }

    /// Returns the persistent local blocklist `sl`.
    pub const fn blocklist(&self) -> &BTreeSet<Did> {
        &self.blocklist
    }

    /// Computes the renormalized surviving anchor `s_act = s|_{V \ blocklist} / S_surv`.
    pub fn surviving_anchor(&self) -> Result<Anchor<Did>, DrankingNodeError> {
        self.anchor
            .surviving(&self.blocklist)
            .map_err(map_surviving_error)
    }

    /// Produces a candidate policy with `new_spec`, failing closed if fully revoked by `blocklist`.
    pub fn with_anchor(
        &self,
        self_did: Did,
        new_spec: AnchorSpec,
    ) -> Result<Self, DrankingNodeError> {
        Self::new(self_did, new_spec, self.blocklist.clone())
    }

    /// Produces a candidate policy with `peer` added to `blocklist`, failing closed if `S_surv == 0`.
    pub fn with_blocked_peer(&self, peer: Did) -> Result<Self, DrankingNodeError> {
        let mut next_blocklist = self.blocklist.clone();
        next_blocklist.insert(peer);
        let _ = self
            .anchor
            .surviving(&next_blocklist)
            .map_err(map_surviving_error)?;
        Ok(Self {
            anchor_spec: self.anchor_spec.clone(),
            anchor: self.anchor.clone(),
            blocklist: next_blocklist,
        })
    }

    /// Removes `peer` from `blocklist`, returning whether it was previously blocked.
    pub fn unblock_peer(&mut self, peer: &Did) -> bool {
        self.blocklist.remove(peer)
    }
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
    /// Validates every parameter and factors into `(DrankingRuntimeParams, SovereignPolicy)`.
    pub fn validate(&self, self_did: Did) -> Result<ValidatedDrankingConfig, DrankingNodeError> {
        let params = TrustParams::new(self.alpha, self.gamma)?;
        let metering = ServiceMetering::new(self.relay_weight, self.store_weight)?;
        if !self.row_cap_w_max.is_finite() || self.row_cap_w_max <= 0.0 {
            return Err(DrankingNodeError::InvalidRowCap(self.row_cap_w_max));
        }
        let policy = SovereignPolicy::new(self_did, self.anchor.clone(), self.blocklist.clone())?;
        Ok(ValidatedDrankingConfig {
            runtime: DrankingRuntimeParams {
                params,
                metering,
                row_cap_w_max: self.row_cap_w_max,
                window_policy: self.window_policy,
                budget_policy: self.budget_policy,
            },
            policy,
        })
    }
}

/// Validated, orthogonally factored DRanking configuration ready to construct an engine.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedDrankingConfig {
    /// Immutable runtime algorithm, window, and budget parameters.
    pub runtime: DrankingRuntimeParams,
    /// Initial sovereign anchor and blocklist policy.
    pub policy: SovereignPolicy,
}
