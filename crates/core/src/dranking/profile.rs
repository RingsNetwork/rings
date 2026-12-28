//! Canonical Relay and Store service-receipt evidence profiles (`#765`).
//!
//! Finalized domain separators are strictly distinct from Rings 1.0 provisional probes
//! (`rings-service-receipt-v1`) and separate both service kind (`relay` vs `store`) and
//! signing role (`provider` vs `beneficiary`), preventing cross-service or role-swap replay.

use std::num::NonZeroU64;

use rings_dranking::FreshnessKey;
use rings_dranking::ServiceKind;
use rings_dranking::ValidatedReceipt;
use rings_identity::delegation::DelegateeKey;
use rings_identity::domain_tag;
use rings_identity::signing::DomainTag;
use rings_identity::signing::MessageSigner;
use rings_identity::signing::MessageVerification;
use rings_identity::signing::SigningDomain;
use serde::Deserialize;
use serde::Serialize;

use crate::dht::Did;
use crate::dranking::error::DrankingReceiptError;
use crate::ecc::keccak256;

/// Canonical binary prefix for `ServiceReceiptClaimV2` digests.
const CLAIM_CANONICAL_PREFIX: &[u8] = b"rings-dranking:claim:v2\0";

/// Billing quantum in bytes (1 KiB) for deterministic Relay and Store unit metering.
const UNIT_QUANTUM_BYTES: u64 = 1024;

/// Maximum payload bytes admitted per single Relay service receipt (16 MiB).
pub const MAX_RELAY_PAYLOAD_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum payload bytes admitted per single Store service receipt (64 MiB).
pub const MAX_STORE_PAYLOAD_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum retention epochs admitted per single Store service receipt.
pub const MAX_STORE_RETENTION_EPOCHS: u64 = 1024;

/// Finalized provider signing domain tag for Relay service receipts.
pub const RELAY_PROVIDER_DOMAIN_TAG: DomainTag =
    domain_tag!("rings-dranking:receipt:relay:provider:v2");

/// Finalized beneficiary signing domain tag for Relay service receipts.
pub const RELAY_BENEFICIARY_DOMAIN_TAG: DomainTag =
    domain_tag!("rings-dranking:receipt:relay:beneficiary:v2");

/// Finalized provider signing domain tag for Store service receipts.
pub const STORE_PROVIDER_DOMAIN_TAG: DomainTag =
    domain_tag!("rings-dranking:receipt:store:provider:v2");

/// Finalized beneficiary signing domain tag for Store service receipts.
pub const STORE_BENEFICIARY_DOMAIN_TAG: DomainTag =
    domain_tag!("rings-dranking:receipt:store:beneficiary:v2");

/// Explicit hop-role classification for relayed delivery transcripts.
///
/// Separates direct hop forwarding, multi-hop overlay routing, and hidden-path (onion)
/// forwarding so verifiers never conflate intermediate router execution with end-to-end
/// destination delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum RelayHopRole {
    /// Single-hop direct relay between beneficiary and destination/next peer.
    DirectHop,
    /// Intermediate Chord overlay hop forwarding on a multi-hop route.
    MultiHopRelay,
    /// Blinded intermediate hop on a hidden-path / Sphinx onion circuit.
    HiddenPathRelay,
}

impl RelayHopRole {
    /// Returns the canonical 1-byte wire discriminant for transcript hashing.
    const fn tag_byte(self) -> u8 {
        match self {
            Self::DirectHop => 1,
            Self::MultiHopRelay => 2,
            Self::HiddenPathRelay => 3,
        }
    }
}

/// Relay-specific evidence bound into a canonical v2 service receipt.
///
/// Proves an authenticated single-hop relay request/completion transcript between `provider`
/// and `beneficiary`; does **not** imply durable delivery, finality, honest route selection,
/// or global uniqueness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RelayEvidenceV2 {
    /// Explicit hop-role classification separating router execution from final delivery.
    pub hop_role: RelayHopRole,
    /// Verified relayed payload size in bytes (`1..=MAX_RELAY_PAYLOAD_BYTES`).
    pub payload_bytes: NonZeroU64,
    /// Canonical digest of the relayed hop request/envelope.
    pub request_digest: [u8; 32],
    /// Canonical digest of the hop delivery completion acknowledgement.
    pub completion_digest: [u8; 32],
}

impl RelayEvidenceV2 {
    /// Deterministic unit count: `ceil(payload_bytes / 1024)` (billed KiB).
    pub const fn units(self) -> u64 {
        self.payload_bytes.get().div_ceil(UNIT_QUANTUM_BYTES)
    }

    /// Validates static byte bounds on this relay evidence.
    pub const fn validate_bounds(self) -> Result<(), DrankingReceiptError> {
        let bytes = self.payload_bytes.get();
        if bytes > MAX_RELAY_PAYLOAD_BYTES {
            return Err(DrankingReceiptError::RelayPayloadTooLarge {
                bytes,
                max_bytes: MAX_RELAY_PAYLOAD_BYTES,
            });
        }
        Ok(())
    }
}

/// Store-specific evidence bound into a canonical v2 service receipt.
///
/// Proves an authenticated put/accept/acknowledgement transcript for a bounded content digest,
/// byte size, and committed retention duration; does **not** imply future availability,
/// global replication, finality, or honest content retention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StoreEvidenceV2 {
    /// Verified stored payload size in bytes (`1..=MAX_STORE_PAYLOAD_BYTES`).
    pub stored_bytes: NonZeroU64,
    /// Committed retention duration in epochs (`1..=MAX_STORE_RETENTION_EPOCHS`).
    pub retention_epochs: NonZeroU64,
    /// Canonical digest of the stored content chunk or DHT entry.
    pub content_digest: [u8; 32],
    /// Canonical digest of the signed put/store request.
    pub put_request_digest: [u8; 32],
    /// Canonical digest of the provider's storage acceptance acknowledgement.
    pub ack_digest: [u8; 32],
}

impl StoreEvidenceV2 {
    /// Deterministic unit count: `ceil(stored_bytes / 1024) * retention_epochs`.
    pub const fn units(self) -> u64 {
        self.stored_bytes
            .get()
            .div_ceil(UNIT_QUANTUM_BYTES)
            .saturating_mul(self.retention_epochs.get())
    }

    /// Validates static byte and retention bounds on this store evidence.
    pub const fn validate_bounds(self) -> Result<(), DrankingReceiptError> {
        let bytes = self.stored_bytes.get();
        if bytes > MAX_STORE_PAYLOAD_BYTES {
            return Err(DrankingReceiptError::StorePayloadTooLarge {
                bytes,
                max_bytes: MAX_STORE_PAYLOAD_BYTES,
            });
        }
        let epochs = self.retention_epochs.get();
        if epochs > MAX_STORE_RETENTION_EPOCHS {
            return Err(DrankingReceiptError::StoreRetentionTooLong {
                epochs,
                max_epochs: MAX_STORE_RETENTION_EPOCHS,
            });
        }
        Ok(())
    }
}

/// Resource-backed service evidence admitted into propagated DRanking v2 receipts.
///
/// Liveness probes are intentionally unrepresentable here (`mu_probe = 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ServiceEvidenceV2 {
    /// Bandwidth-backed relay delivery transcript.
    Relay(RelayEvidenceV2),
    /// Persistence-backed storage acceptance transcript.
    Store(StoreEvidenceV2),
}

impl ServiceEvidenceV2 {
    /// Maps this evidence profile to its pure `rings-dranking` [`ServiceKind`].
    pub const fn service_kind(self) -> ServiceKind {
        match self {
            Self::Relay(_) => ServiceKind::Relay,
            Self::Store(_) => ServiceKind::Store,
        }
    }

    /// Returns the deterministic integer unit count for this evidence.
    pub const fn units(self) -> u64 {
        match self {
            Self::Relay(ev) => ev.units(),
            Self::Store(ev) => ev.units(),
        }
    }

    /// Returns the provider signing domain tag for this service kind.
    pub const fn provider_domain_tag(self) -> DomainTag {
        match self {
            Self::Relay(_) => RELAY_PROVIDER_DOMAIN_TAG,
            Self::Store(_) => STORE_PROVIDER_DOMAIN_TAG,
        }
    }

    /// Returns the beneficiary signing domain tag for this service kind.
    pub const fn beneficiary_domain_tag(self) -> DomainTag {
        match self {
            Self::Relay(_) => RELAY_BENEFICIARY_DOMAIN_TAG,
            Self::Store(_) => STORE_BENEFICIARY_DOMAIN_TAG,
        }
    }

    /// Validates static size and retention bounds for this evidence.
    pub const fn validate_bounds(self) -> Result<(), DrankingReceiptError> {
        match self {
            Self::Relay(ev) => ev.validate_bounds(),
            Self::Store(ev) => ev.validate_bounds(),
        }
    }
}

/// Extracts the canonical 20-byte big-endian representation of a [`Did`].
fn did_bytes(did: Did) -> [u8; 20] {
    let h160: ethereum_types::H160 = did.into();
    h160.to_fixed_bytes()
}

/// Canonical unsigned DRanking v2 service-receipt claim shared by provider and beneficiary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ServiceReceiptClaimV2 {
    /// Overlay network identifier separating receipts across networks.
    pub network_id: u32,
    /// Service provider account DID (`a`).
    pub provider: Did,
    /// Served beneficiary account DID (`b`).
    pub beneficiary: Did,
    /// Local epoch index `k` to which this receipt is bound.
    pub epoch: u64,
    /// Per-`(beneficiary, epoch)` freshness nonce `n`.
    pub nonce: u64,
    /// Resource-backed Relay or Store evidence payload.
    pub evidence: ServiceEvidenceV2,
}

impl ServiceReceiptClaimV2 {
    /// Returns the `(beneficiary, epoch, nonce)` freshness key used for fail-closed dedup.
    pub const fn freshness_key(&self) -> FreshnessKey<Did> {
        FreshnessKey {
            beneficiary: self.beneficiary,
            epoch: self.epoch,
            nonce: self.nonce,
        }
    }

    /// Validates structural invariants (`provider != beneficiary` and evidence bounds).
    pub fn validate_invariants(&self) -> Result<(), DrankingReceiptError> {
        if self.provider == self.beneficiary {
            return Err(DrankingReceiptError::SelfReceiptDisallowed(self.provider));
        }
        self.evidence.validate_bounds()
    }

    /// Produces the injective, fixed-width big-endian canonical byte encoding of this claim.
    ///
    /// Every field is encoded at fixed width with an explicit version prefix and evidence
    /// discriminant so golden vectors are platform- and serde-independent.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(192);
        buf.extend_from_slice(CLAIM_CANONICAL_PREFIX);
        buf.extend_from_slice(&self.network_id.to_be_bytes());
        buf.extend_from_slice(&did_bytes(self.provider));
        buf.extend_from_slice(&did_bytes(self.beneficiary));
        buf.extend_from_slice(&self.epoch.to_be_bytes());
        buf.extend_from_slice(&self.nonce.to_be_bytes());
        match self.evidence {
            ServiceEvidenceV2::Relay(ev) => {
                buf.push(1);
                buf.push(ev.hop_role.tag_byte());
                buf.extend_from_slice(&ev.payload_bytes.get().to_be_bytes());
                buf.extend_from_slice(&ev.request_digest);
                buf.extend_from_slice(&ev.completion_digest);
            }
            ServiceEvidenceV2::Store(ev) => {
                buf.push(2);
                buf.extend_from_slice(&ev.stored_bytes.get().to_be_bytes());
                buf.extend_from_slice(&ev.retention_epochs.get().to_be_bytes());
                buf.extend_from_slice(&ev.content_digest);
                buf.extend_from_slice(&ev.put_request_digest);
                buf.extend_from_slice(&ev.ack_digest);
            }
        }
        buf
    }

    /// Computes the canonical Keccak-256 digest binding every field of this claim.
    pub fn canonical_digest(&self) -> [u8; 32] {
        keccak256(&self.canonical_bytes())
    }

    /// Signs this claim as the `provider` under the service-specific provider domain tag.
    pub fn sign_as_provider(
        &self,
        signer: MessageSigner<&DelegateeKey>,
        ts_ms: u128,
    ) -> Result<MessageVerification, DrankingReceiptError> {
        self.validate_invariants()?;
        if signer.network_id() != self.network_id {
            return Err(DrankingReceiptError::NetworkMismatch {
                expected: self.network_id,
                actual: signer.network_id(),
            });
        }
        if signer.delegator_did() != self.provider {
            return Err(DrankingReceiptError::ProviderIdentityMismatch {
                expected: self.provider,
                actual: signer.delegator_did(),
            });
        }
        let bytes = self.canonical_bytes();
        signer
            .sign_at(self.evidence.provider_domain_tag(), &bytes, ts_ms)
            .map_err(|e| DrankingReceiptError::Signing(e.to_string()))
    }

    /// Signs this claim as the `beneficiary` under the service-specific beneficiary domain tag.
    pub fn sign_as_beneficiary(
        &self,
        signer: MessageSigner<&DelegateeKey>,
        ts_ms: u128,
    ) -> Result<MessageVerification, DrankingReceiptError> {
        self.validate_invariants()?;
        if signer.network_id() != self.network_id {
            return Err(DrankingReceiptError::NetworkMismatch {
                expected: self.network_id,
                actual: signer.network_id(),
            });
        }
        if signer.delegator_did() != self.beneficiary {
            return Err(DrankingReceiptError::BeneficiaryIdentityMismatch {
                expected: self.beneficiary,
                actual: signer.delegator_did(),
            });
        }
        let bytes = self.canonical_bytes();
        signer
            .sign_at(self.evidence.beneficiary_domain_tag(), &bytes, ts_ms)
            .map_err(|e| DrankingReceiptError::Signing(e.to_string()))
    }
}

/// Dual-signed DRanking v2 service receipt carried over P2P gossip and RIBLT reconciliation.
///
/// Untrusted until validated via [`SignedServiceReceiptV2::verify`], which yields a
/// [`VerifiedReceiptV2`] witness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedServiceReceiptV2 {
    /// Canonical claim signed by both provider and beneficiary.
    pub claim: ServiceReceiptClaimV2,
    /// Provider's delegated session attestation under the provider domain tag.
    pub provider_attestation: MessageVerification,
    /// Beneficiary's delegated session attestation under the beneficiary domain tag.
    pub beneficiary_attestation: MessageVerification,
}

impl SignedServiceReceiptV2 {
    /// Verifies overlay binding, structural bounds, delegator identities, and both
    /// domain-separated cryptographic attestations.
    ///
    /// Each attestation is verified as of its own signing timestamp `ts_ms` so durable
    /// receipts remain verifiable across epoch replay; callers enforcing live epoch windows
    /// should use [`Self::verify_in_window`].
    pub fn verify(
        &self,
        expected_network_id: u32,
    ) -> Result<VerifiedReceiptV2, DrankingReceiptError> {
        if self.claim.network_id != expected_network_id {
            return Err(DrankingReceiptError::NetworkMismatch {
                expected: expected_network_id,
                actual: self.claim.network_id,
            });
        }
        self.claim.validate_invariants()?;

        let provider_did = self.provider_attestation.delegation.delegator_did();
        if provider_did != self.claim.provider {
            return Err(DrankingReceiptError::ProviderIdentityMismatch {
                expected: self.claim.provider,
                actual: provider_did,
            });
        }

        let beneficiary_did = self.beneficiary_attestation.delegation.delegator_did();
        if beneficiary_did != self.claim.beneficiary {
            return Err(DrankingReceiptError::BeneficiaryIdentityMismatch {
                expected: self.claim.beneficiary,
                actual: beneficiary_did,
            });
        }

        let canonical = self.claim.canonical_bytes();
        let provider_domain = SigningDomain::new(
            self.claim.evidence.provider_domain_tag(),
            expected_network_id,
        );
        if !self.provider_attestation.verify_at(
            provider_domain,
            &canonical,
            u128::from(self.provider_attestation.ts_ms),
        ) {
            return Err(DrankingReceiptError::InvalidProviderSignature);
        }

        let beneficiary_domain = SigningDomain::new(
            self.claim.evidence.beneficiary_domain_tag(),
            expected_network_id,
        );
        if !self.beneficiary_attestation.verify_at(
            beneficiary_domain,
            &canonical,
            u128::from(self.beneficiary_attestation.ts_ms),
        ) {
            return Err(DrankingReceiptError::InvalidBeneficiarySignature);
        }

        Ok(VerifiedReceiptV2 {
            claim: self.claim,
            digest: keccak256(&canonical),
        })
    }

    /// Checks that both attestation timestamps lie in `[window_start_ms, window_end_ms]`
    /// before performing full cryptographic verification.
    pub fn verify_in_window(
        &self,
        expected_network_id: u32,
        window_start_ms: u64,
        window_end_ms: u64,
    ) -> Result<VerifiedReceiptV2, DrankingReceiptError> {
        for ts_ms in [
            self.provider_attestation.ts_ms,
            self.beneficiary_attestation.ts_ms,
        ] {
            if ts_ms < window_start_ms || ts_ms > window_end_ms {
                return Err(DrankingReceiptError::AttestationTimestampOutOfWindow {
                    ts_ms,
                    window_start_ms,
                    window_end_ms,
                });
            }
        }
        self.verify(expected_network_id)
    }
}

/// Cryptographically verified DRanking v2 receipt witness ready for `rings-dranking` aggregation.
///
/// Invariant: constructible only through [`SignedServiceReceiptV2::verify`] or
/// [`SignedServiceReceiptV2::verify_in_window`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedReceiptV2 {
    /// Validated claim.
    claim: ServiceReceiptClaimV2,
    /// Precomputed canonical Keccak-256 digest of `claim`.
    digest: [u8; 32],
}

impl VerifiedReceiptV2 {
    /// Returns the verified claim.
    pub const fn claim(&self) -> &ServiceReceiptClaimV2 {
        &self.claim
    }

    /// Returns the canonical Keccak-256 claim digest.
    pub const fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// Converts this verified receipt into the pure `rings-dranking` [`ValidatedReceipt`].
    pub fn to_dranking_receipt(&self) -> ValidatedReceipt<Did> {
        ValidatedReceipt {
            key: self.claim.freshness_key(),
            provider: self.claim.provider,
            kind: self.claim.evidence.service_kind(),
            units: self.claim.evidence.units() as f64,
            digest: self.digest,
        }
    }
}
