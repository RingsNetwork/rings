//! Error types for DRanking v2 receipt verification, epoch windowing, and reconciliation.

use thiserror::Error;

use crate::dht::Did;

/// Failure while constructing, verifying, or admitting a DRanking v2 service receipt.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum DrankingReceiptError {
    /// Receipt claim targeted a different overlay `network_id` than the verifier.
    #[error("receipt network_id {actual} does not match expected network_id {expected}")]
    NetworkMismatch {
        /// Receiver's overlay network identifier.
        expected: u32,
        /// Network identifier carried in the receipt claim.
        actual: u32,
    },

    /// Provider and beneficiary DIDs must be distinct accounts.
    #[error("self-issued service receipt disallowed for account {0}")]
    SelfReceiptDisallowed(Did),

    /// Relay payload byte count exceeded `MAX_RELAY_PAYLOAD_BYTES`.
    #[error("relay payload_bytes {bytes} exceeds maximum {max_bytes}")]
    RelayPayloadTooLarge {
        /// Claimed payload byte count.
        bytes: u64,
        /// Maximum permitted payload bytes per relay receipt.
        max_bytes: u64,
    },

    /// Store payload byte count exceeded `MAX_STORE_PAYLOAD_BYTES`.
    #[error("store stored_bytes {bytes} exceeds maximum {max_bytes}")]
    StorePayloadTooLarge {
        /// Claimed stored byte count.
        bytes: u64,
        /// Maximum permitted stored bytes per store receipt.
        max_bytes: u64,
    },

    /// Store retention epoch count exceeded `MAX_STORE_RETENTION_EPOCHS`.
    #[error("store retention_epochs {epochs} exceeds maximum {max_epochs}")]
    StoreRetentionTooLong {
        /// Claimed retention epochs.
        epochs: u64,
        /// Maximum permitted retention epochs per store receipt.
        max_epochs: u64,
    },

    /// Provider attestation delegator DID did not match `claim.provider`.
    #[error("provider attestation delegator {actual} does not match claim provider {expected}")]
    ProviderIdentityMismatch {
        /// Expected provider DID from the claim.
        expected: Did,
        /// Actual delegator DID in the provider attestation.
        actual: Did,
    },

    /// Beneficiary attestation delegator DID did not match `claim.beneficiary`.
    #[error(
        "beneficiary attestation delegator {actual} does not match claim beneficiary {expected}"
    )]
    BeneficiaryIdentityMismatch {
        /// Expected beneficiary DID from the claim.
        expected: Did,
        /// Actual delegator DID in the beneficiary attestation.
        actual: Did,
    },

    /// Provider cryptographic delegation or signature verification failed.
    #[error("provider receipt attestation signature failed verification")]
    InvalidProviderSignature,

    /// Beneficiary cryptographic delegation or signature verification failed.
    #[error("beneficiary receipt attestation signature failed verification")]
    InvalidBeneficiarySignature,

    /// An attestation timestamp fell outside the allowed epoch + clock-skew window.
    #[error(
        "attestation timestamp {ts_ms} ms is outside allowed window [{window_start_ms}, {window_end_ms}] ms"
    )]
    AttestationTimestampOutOfWindow {
        /// Timestamp carried in the offending attestation.
        ts_ms: u64,
        /// Inclusive lower bound of the allowed timestamp window.
        window_start_ms: u64,
        /// Inclusive upper bound of the allowed timestamp window.
        window_end_ms: u64,
    },

    /// Target epoch has already closed / frozen and no longer accepts late arrivals.
    #[error("receipt epoch {epoch} is closed (current epoch {current_epoch})")]
    EpochClosed {
        /// Receipt's claimed epoch.
        epoch: u64,
        /// Verifier's current local epoch.
        current_epoch: u64,
    },

    /// Target epoch lies beyond the allowed future clock-skew boundary.
    #[error("receipt epoch {epoch} is too far in the future (current epoch {current_epoch})")]
    EpochTooFarInFuture {
        /// Receipt's claimed epoch.
        epoch: u64,
        /// Verifier's current local epoch.
        current_epoch: u64,
    },

    /// Per-epoch dual-signed receipt verification budget was exhausted.
    #[error("receipt verification budget exceeded for epoch (limit={limit})")]
    VerificationBudgetExceeded {
        /// Configured maximum dual-signed receipt verifications per epoch (each checks up to 2 signatures).
        limit: usize,
    },

    /// Per-signer receipt storage budget for the epoch was exhausted.
    #[error("per-signer receipt budget exceeded for {signer} (limit={limit})")]
    PerSignerBudgetExceeded {
        /// Beneficiary signer whose per-epoch cap was reached.
        signer: Did,
        /// Configured maximum receipts per signer per epoch.
        limit: usize,
    },

    /// Global receipt storage budget for the epoch was exhausted.
    #[error("global receipt budget exceeded for epoch (limit={limit})")]
    GlobalBudgetExceeded {
        /// Configured maximum total receipts per epoch.
        limit: usize,
    },

    /// Policy configuration violated a structural invariant (e.g., zero epoch duration).
    #[error("invalid dranking policy: {0}")]
    InvalidPolicy(&'static str),

    /// Signing a receipt attestation with the local delegatee key failed.
    #[error("failed to sign receipt attestation: {0}")]
    Signing(String),

    /// Error propagated from the pure `rings-dranking` algebra crate.
    #[error("dranking algebra error: {0}")]
    Dranking(#[from] rings_dranking::DrankingError),
}
