//! Consensus-free DRanking v2 signed service-receipt profiles and P2P epoch windowing.
//!
//! This module bridges Rings' cryptographic identity/transport primitives (`rings-identity`,
//! `rings-core::algebra::riblt`) with the pure mathematical core in `rings-dranking`:
//!
//! - [`profile`]: Canonical dual-signed `Relay` and `Store` service-receipt evidence profiles
//!   with finalized domain separators strictly separated from provisional probes (`mu_probe = 0`).
//! - [`pool`]: Local epoch windowing with clock-skew grace windows, order-independent fail-closed
//!   `(beneficiary, epoch, nonce)` conflict deduplication, DoS resource budgets, and RIBLT set
//!   reconciliation item mapping.
//!
//! # Explicit Security Claims and Non-Claims
//!
//! A [`VerifiedReceiptV2`] proves that:
//! - Both `provider` and `beneficiary` account identities are bound via valid delegated session
//!   attestations (`rings-identity::MessageVerification`).
//! - Both sessions signed the exact same canonical claim transcript under distinct service-kind
//!   and role domain separators bound to the receiver's `network_id`.
//! - Both `provider != beneficiary` and all byte/retention bounds hold.
//!
//! A [`VerifiedReceiptV2`] explicitly does **not** prove:
//! - **Relay**: durable delivery, end-to-end finality, honest route selection, or global uniqueness.
//! - **Store**: future availability, global replication, finality, or honest content retention
//!   beyond the acknowledged put/accept transcript.
//! - **Liveness probes**: probes are structurally unrepresentable here (`mu_probe = 0`) and remain
//!   strictly local in `rings-measure`.

pub mod error;
pub mod pool;
pub mod profile;
#[cfg(test)]
mod tests;

pub use error::DrankingReceiptError;
pub use pool::AdmitOutcome;
pub use pool::EpochWindowPolicy;
pub use pool::ReceiptBudgetPolicy;
pub use pool::ReceiptWindowPool;
pub use profile::RelayEvidenceV2;
pub use profile::RelayHopRole;
pub use profile::ServiceEvidenceV2;
pub use profile::ServiceReceiptClaimV2;
pub use profile::SignedServiceReceiptV2;
pub use profile::StoreEvidenceV2;
pub use profile::VerifiedReceiptV2;
pub use profile::MAX_RELAY_PAYLOAD_BYTES;
pub use profile::MAX_STORE_PAYLOAD_BYTES;
pub use profile::MAX_STORE_RETENTION_EPOCHS;
pub use profile::RELAY_BENEFICIARY_DOMAIN_TAG;
pub use profile::RELAY_PROVIDER_DOMAIN_TAG;
pub use profile::STORE_BENEFICIARY_DOMAIN_TAG;
pub use profile::STORE_PROVIDER_DOMAIN_TAG;
