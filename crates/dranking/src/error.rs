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

    /// Intermediate multiplication or summation overflowed finite `f64` range.
    #[error("receipt weight arithmetic overflowed finite f64 range")]
    WeightOverflow,

    /// Matrix row contains an invalid entry or row sum exceeding `1.0`.
    #[error("invalid normalized matrix row sum={0}: must be finite and in [0, 1]")]
    InvalidMatrixRowSum(f64),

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

    /// Quantization scale `M` must not exceed `MAX_QUANTIZE_SCALE` (`2^53`).
    #[error("quantization scale {scale} exceeds exact f64 integer bound {max_scale}")]
    ScaleOutOfRange {
        /// Requested fixed-point scale `M`.
        scale: u64,
        /// Maximum supported exact `f64` integer scale (`2^53`).
        max_scale: u64,
    },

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

    /// Post-floor quantized total summed to zero due to floating-point rounding.
    #[error("quantized integer total is zero")]
    ZeroQuantizedTotal,

    /// Deserialized quantized weights failed internal total/scale consistency checks.
    #[error("invalid quantized weights: scale/total mismatch")]
    InvalidQuantizedWeights,
}
