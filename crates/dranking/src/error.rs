//! Error types for the pure `rings-dranking` trust-algebra crate.

use thiserror::Error;

/// Validation and arithmetic precondition errors for DRanking operations.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum DrankingError {
    /// Damping parameter `alpha` must lie strictly inside `(0, 1)`.
    #[error("invalid damping parameter alpha={0}: must satisfy 0 < alpha < 1")]
    InvalidAlpha(f64),

    /// Inertia parameter `gamma` must lie strictly inside `(0, 1)`.
    #[error("invalid inertia parameter gamma={0}: must satisfy 0 < gamma < 1")]
    InvalidGamma(f64),

    /// Row normalization cap `w_max` must be finite and strictly positive.
    #[error("invalid row cap w_max={0}: must be finite and > 0")]
    InvalidRowCap(f64),

    /// Service metering weight must be finite and non-negative.
    #[error("invalid service metering weight={0}: must be finite and >= 0")]
    InvalidMeteringWeight(f64),

    /// Receipt units must be finite and non-negative.
    #[error("invalid receipt units={0}: must be finite and >= 0")]
    InvalidReceiptUnits(f64),

    /// Anchor vector must contain at least one entry.
    #[error("anchor vector cannot be empty")]
    EmptyAnchor,

    /// Anchor or trust weight must be finite and non-negative.
    #[error("invalid weight={0}: must be finite and >= 0")]
    InvalidWeight(f64),

    /// Anchor or trust vector total mass must equal `1.0` within tolerance.
    #[error("vector mass={0} deviates from unit mass 1.0")]
    NonUnitMass(f64),

    /// Local blocklist revoked every peer in the anchor support (`S_surv == 0`).
    #[error("all anchor peers are blocklisted; configure a replacement anchor")]
    AllAnchorsRevoked,

    /// Global quantization scale `M` must exceed carrier cardinality `N`.
    #[error("quantization scale {scale} must strictly exceed carrier size {carrier_len}")]
    ScaleTooSmall {
        /// Requested fixed-point scale `M`.
        scale: u64,
        /// Number of peers `N` in the carrier.
        carrier_len: usize,
    },

    /// Candidate-set quantization requires `M * T(E) > |E|` to guarantee positive mass.
    #[error("candidate-set mass {mass} too small for scale {scale} and |E|={candidate_len}")]
    CandidateMassTooSmall {
        /// Requested fixed-point scale `M`.
        scale: u64,
        /// Number of peers `|E|` in the candidate subset.
        candidate_len: usize,
        /// Real-valued total mass `T(E)` on the candidate subset.
        mass: f64,
    },
}
