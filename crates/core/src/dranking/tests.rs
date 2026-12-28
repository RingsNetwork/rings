//! Unit, golden-vector, adversarial, and RIBLT reconciliation tests for DRanking v2 receipts.

use std::num::NonZeroU64;

use rings_dranking::ServiceKind;
use rings_dranking::ServiceMetering;
use rings_identity::delegation::DelegateeKey;
use rings_identity::signing::MessageSigner;

use super::error::DrankingReceiptError;
use super::pool::AdmitOutcome;
use super::pool::EpochWindowPolicy;
use super::pool::ReceiptBudgetPolicy;
use super::pool::ReceiptWindowPool;
use super::profile::RelayEvidenceV2;
use super::profile::RelayHopRole;
use super::profile::ServiceEvidenceV2;
use super::profile::ServiceReceiptClaimV2;
use super::profile::SignedServiceReceiptV2;
use super::profile::StoreEvidenceV2;
use super::profile::MAX_RELAY_PAYLOAD_BYTES;
use super::profile::MAX_STORE_PAYLOAD_BYTES;
use super::profile::MAX_STORE_RETENTION_EPOCHS;
use super::profile::RELAY_BENEFICIARY_DOMAIN_TAG;
use super::profile::STORE_PROVIDER_DOMAIN_TAG;
use crate::algebra::riblt::RibltDecoder;
use crate::algebra::riblt::RibltEncoder;
use crate::algebra::riblt::MAX_RIBLT_TOTAL_SYMBOLS;
use crate::dht::Did;

fn peel_riblt(enc: &mut RibltEncoder, dec: &mut RibltDecoder) -> bool {
    let mut cursor = 0_u32;
    let mut batch = 8_usize;
    while usize::try_from(cursor).unwrap_or(usize::MAX) < MAX_RIBLT_TOTAL_SYMBOLS {
        let count = batch.min(MAX_RIBLT_TOTAL_SYMBOLS - usize::try_from(cursor).unwrap_or(0));
        let syms = enc.produce_window(cursor, count);
        let outcome = dec
            .ingest_window(cursor, &syms, enc.fingerprint())
            .expect("RIBLT decode");
        cursor = cursor.saturating_add(u32::try_from(count).unwrap_or(0));
        if outcome.is_converged() {
            return true;
        }
        batch = (batch * 2).min(64);
    }
    false
}

const TEST_NETWORK_ID: u32 = 42;
const DELEGATION_TTL_MS: u64 = 3_600_000;

fn new_delegatee() -> DelegateeKey {
    crate::tests::delegatee_key_with_ttl(DELEGATION_TTL_MS).expect("delegatee key")
}

fn did_from_byte(b: u8) -> Did {
    ethereum_types::H160::from([b; 20]).into()
}

fn sign_receipt(
    claim: ServiceReceiptClaimV2,
    provider: &DelegateeKey,
    beneficiary: &DelegateeKey,
    ts_ms: u64,
) -> SignedServiceReceiptV2 {
    let provider_signer = MessageSigner::new(provider, claim.network_id);
    let beneficiary_signer = MessageSigner::new(beneficiary, claim.network_id);
    let provider_attestation = claim
        .sign_as_provider(provider_signer, u128::from(ts_ms))
        .expect("provider sign");
    let beneficiary_attestation = claim
        .sign_as_beneficiary(beneficiary_signer, u128::from(ts_ms))
        .expect("beneficiary sign");
    SignedServiceReceiptV2 {
        claim,
        provider_attestation,
        beneficiary_attestation,
    }
}

fn relay_claim(
    provider: Did,
    beneficiary: Did,
    epoch: u64,
    nonce: u64,
    payload_bytes: u64,
    hop_role: RelayHopRole,
    salt: u8,
) -> ServiceReceiptClaimV2 {
    ServiceReceiptClaimV2 {
        network_id: TEST_NETWORK_ID,
        provider,
        beneficiary,
        epoch,
        nonce,
        evidence: ServiceEvidenceV2::Relay(RelayEvidenceV2 {
            hop_role,
            payload_bytes: NonZeroU64::new(payload_bytes).expect("non-zero bytes"),
            request_digest: [salt; 32],
            completion_digest: [salt.wrapping_add(1); 32],
        }),
    }
}

fn store_claim(
    provider: Did,
    beneficiary: Did,
    epoch: u64,
    nonce: u64,
    stored_bytes: u64,
    retention_epochs: u64,
    salt: u8,
) -> ServiceReceiptClaimV2 {
    ServiceReceiptClaimV2 {
        network_id: TEST_NETWORK_ID,
        provider,
        beneficiary,
        epoch,
        nonce,
        evidence: ServiceEvidenceV2::Store(StoreEvidenceV2 {
            stored_bytes: NonZeroU64::new(stored_bytes).expect("non-zero bytes"),
            retention_epochs: NonZeroU64::new(retention_epochs).expect("non-zero epochs"),
            content_digest: [salt; 32],
            put_request_digest: [salt.wrapping_add(1); 32],
            ack_digest: [salt.wrapping_add(2); 32],
        }),
    }
}

#[test]
fn canonical_digest_golden_vectors_and_field_sensitivity() {
    let provider = did_from_byte(0x11);
    let beneficiary = did_from_byte(0x22);

    let r_direct = relay_claim(
        provider,
        beneficiary,
        7,
        1,
        2049,
        RelayHopRole::DirectHop,
        0xaa,
    );
    let r_multi = relay_claim(
        provider,
        beneficiary,
        7,
        1,
        2049,
        RelayHopRole::MultiHopRelay,
        0xaa,
    );
    let r_hidden = relay_claim(
        provider,
        beneficiary,
        7,
        1,
        2049,
        RelayHopRole::HiddenPathRelay,
        0xaa,
    );
    let s_claim = store_claim(provider, beneficiary, 7, 1, 4097, 3, 0xaa);

    // Distinct hop roles and service kinds must never collide in canonical encoding or digest.
    assert_ne!(r_direct.canonical_digest(), r_multi.canonical_digest());
    assert_ne!(r_direct.canonical_digest(), r_hidden.canonical_digest());
    assert_ne!(r_multi.canonical_digest(), r_hidden.canonical_digest());
    assert_ne!(r_direct.canonical_digest(), s_claim.canonical_digest());

    // Deterministic unit rules: ceil(2049 / 1024) = 3; ceil(4097 / 1024) * 3 = 15.
    assert_eq!(r_direct.evidence.units(), 3);
    assert_eq!(s_claim.evidence.units(), 15);
    assert_eq!(r_direct.evidence.service_kind(), ServiceKind::Relay);
    assert_eq!(s_claim.evidence.service_kind(), ServiceKind::Store);

    // Golden canonical byte lengths:
    // prefix(24) + net(4) + prov(20) + bene(20) + epoch(8) + nonce(8) = 84 header bytes.
    // Relay adds kind(1) + role(1) + bytes(8) + req(32) + comp(32) = 74 -> 158 bytes.
    // Store adds kind(1) + bytes(8) + retention(8) + content(32) + put(32) + ack(32) = 113 -> 197 bytes.
    assert_eq!(r_direct.canonical_bytes().len(), 158);
    assert_eq!(s_claim.canonical_bytes().len(), 197);

    // Independent reference construction of the canonical byte layout and Keccak-256 digest
    // (never calling `canonical_bytes()` to derive the expected value).
    let mut ref_relay = Vec::new();
    ref_relay.extend_from_slice(b"rings-dranking:claim:v2\0");
    ref_relay.extend_from_slice(&TEST_NETWORK_ID.to_be_bytes());
    ref_relay.extend_from_slice(&[0x11_u8; 20]);
    ref_relay.extend_from_slice(&[0x22_u8; 20]);
    ref_relay.extend_from_slice(&7_u64.to_be_bytes());
    ref_relay.extend_from_slice(&1_u64.to_be_bytes());
    ref_relay.push(1); // Relay discriminant
    ref_relay.push(1); // DirectHop discriminant
    ref_relay.extend_from_slice(&2049_u64.to_be_bytes());
    ref_relay.extend_from_slice(&[0xaa_u8; 32]);
    ref_relay.extend_from_slice(&[0xab_u8; 32]);
    assert_eq!(r_direct.canonical_bytes(), ref_relay);
    assert_eq!(
        r_direct.canonical_digest(),
        crate::ecc::keccak256(&ref_relay)
    );

    let mut ref_store = Vec::new();
    ref_store.extend_from_slice(b"rings-dranking:claim:v2\0");
    ref_store.extend_from_slice(&TEST_NETWORK_ID.to_be_bytes());
    ref_store.extend_from_slice(&[0x11_u8; 20]);
    ref_store.extend_from_slice(&[0x22_u8; 20]);
    ref_store.extend_from_slice(&7_u64.to_be_bytes());
    ref_store.extend_from_slice(&1_u64.to_be_bytes());
    ref_store.push(2); // Store discriminant
    ref_store.extend_from_slice(&4097_u64.to_be_bytes());
    ref_store.extend_from_slice(&3_u64.to_be_bytes());
    ref_store.extend_from_slice(&[0xaa_u8; 32]);
    ref_store.extend_from_slice(&[0xab_u8; 32]);
    ref_store.extend_from_slice(&[0xac_u8; 32]);
    assert_eq!(s_claim.canonical_bytes(), ref_store);
    assert_eq!(
        s_claim.canonical_digest(),
        crate::ecc::keccak256(&ref_store)
    );
}

#[test]
fn signed_relay_and_store_receipts_verify_and_reject_adversarial_tampering() {
    let provider = new_delegatee();
    let beneficiary = new_delegatee();
    let other = new_delegatee();
    let now_ms = rings_identity::utils::get_epoch_ms() as u64;

    let r_claim = relay_claim(
        provider.delegator_did(),
        beneficiary.delegator_did(),
        1,
        10,
        3000,
        RelayHopRole::MultiHopRelay,
        0x10,
    );
    let r_signed = sign_receipt(r_claim, &provider, &beneficiary, now_ms);
    let r_verified = r_signed.verify(TEST_NETWORK_ID).expect("valid relay");
    let dranking_r = r_verified.to_dranking_receipt();
    assert_eq!(dranking_r.kind, ServiceKind::Relay);
    assert_eq!(dranking_r.units, 3.0);
    assert_eq!(dranking_r.digest, r_claim.canonical_digest());

    let s_claim = store_claim(
        provider.delegator_did(),
        beneficiary.delegator_did(),
        1,
        11,
        2048,
        4,
        0x20,
    );
    let s_signed = sign_receipt(s_claim, &provider, &beneficiary, now_ms);
    let s_verified = s_signed.verify(TEST_NETWORK_ID).expect("valid store");
    let dranking_s = s_verified.to_dranking_receipt();
    assert_eq!(dranking_s.kind, ServiceKind::Store);
    assert_eq!(dranking_s.units, 8.0);

    // 1. Cross-network replay rejected.
    assert!(matches!(
        r_signed.verify(TEST_NETWORK_ID + 1),
        Err(DrankingReceiptError::NetworkMismatch { .. })
    ));

    // 2. Role swap rejected (provider signs with beneficiary domain tag).
    let canonical = r_claim.canonical_bytes();
    let wrong_role_sig = MessageSigner::new(&provider, TEST_NETWORK_ID)
        .sign_at(RELAY_BENEFICIARY_DOMAIN_TAG, &canonical, u128::from(now_ms))
        .expect("sign");
    let mut swapped = r_signed.clone();
    swapped.provider_attestation = wrong_role_sig;
    assert_eq!(
        swapped.verify(TEST_NETWORK_ID),
        Err(DrankingReceiptError::InvalidProviderSignature)
    );

    // 3. Cross-service domain replay rejected (Relay claim signed under Store domain tag).
    let wrong_service_sig = MessageSigner::new(&provider, TEST_NETWORK_ID)
        .sign_at(STORE_PROVIDER_DOMAIN_TAG, &canonical, u128::from(now_ms))
        .expect("sign");
    let mut cross_srv = r_signed.clone();
    cross_srv.provider_attestation = wrong_service_sig;
    assert_eq!(
        cross_srv.verify(TEST_NETWORK_ID),
        Err(DrankingReceiptError::InvalidProviderSignature)
    );

    // 4. Identity mismatch rejected (third party attestation substituted).
    let mut wrong_id = r_signed.clone();
    wrong_id.beneficiary_attestation = MessageSigner::new(&other, TEST_NETWORK_ID)
        .sign_at(RELAY_BENEFICIARY_DOMAIN_TAG, &canonical, u128::from(now_ms))
        .expect("sign");
    assert!(matches!(
        wrong_id.verify(TEST_NETWORK_ID),
        Err(DrankingReceiptError::BeneficiaryIdentityMismatch { .. })
    ));

    // 5. Claim field tampering rejected.
    let mut tampered = r_signed.clone();
    tampered.claim.nonce += 1;
    assert_eq!(
        tampered.verify(TEST_NETWORK_ID),
        Err(DrankingReceiptError::InvalidProviderSignature)
    );

    // 6. Self-receipt disallowed.
    let self_claim = relay_claim(
        provider.delegator_did(),
        provider.delegator_did(),
        1,
        1,
        1024,
        RelayHopRole::DirectHop,
        0x30,
    );
    assert_eq!(
        self_claim.validate_invariants(),
        Err(DrankingReceiptError::SelfReceiptDisallowed(
            provider.delegator_did()
        ))
    );

    // 7. Static byte/retention bounds enforced.
    let over_relay = relay_claim(
        provider.delegator_did(),
        beneficiary.delegator_did(),
        1,
        1,
        MAX_RELAY_PAYLOAD_BYTES + 1,
        RelayHopRole::DirectHop,
        0x40,
    );
    assert!(matches!(
        over_relay.validate_invariants(),
        Err(DrankingReceiptError::RelayPayloadTooLarge { .. })
    ));
    let over_store_bytes = store_claim(
        provider.delegator_did(),
        beneficiary.delegator_did(),
        1,
        1,
        MAX_STORE_PAYLOAD_BYTES + 1,
        1,
        0x41,
    );
    assert!(matches!(
        over_store_bytes.validate_invariants(),
        Err(DrankingReceiptError::StorePayloadTooLarge { .. })
    ));
    let over_store_ret = store_claim(
        provider.delegator_did(),
        beneficiary.delegator_did(),
        1,
        1,
        1024,
        MAX_STORE_RETENTION_EPOCHS + 1,
        0x42,
    );
    assert!(matches!(
        over_store_ret.validate_invariants(),
        Err(DrankingReceiptError::StoreRetentionTooLong { .. })
    ));
}

#[test]
fn pool_enforces_windowing_fail_closed_conflicts_and_dos_budgets() {
    let provider_a = new_delegatee();
    let provider_b = new_delegatee();
    let beneficiary = new_delegatee();

    let now_ms = rings_identity::utils::get_epoch_ms() as u64;
    let epoch_duration_ms = 60_000_u64;
    let grace_window_ms = 10_000_u64;
    let clock_skew_ms = 5_000_u64;
    let policy = EpochWindowPolicy::new(epoch_duration_ms, grace_window_ms, clock_skew_ms, 4)
        .expect("window policy");
    let epoch = policy.epoch_for_ms(now_ms);
    let (epoch_start, epoch_end) = policy.epoch_bounds_ms(epoch).expect("bounds");
    let ts_in_epoch = now_ms.clamp(epoch_start, epoch_end);

    let r_ok = sign_receipt(
        relay_claim(
            provider_a.delegator_did(),
            beneficiary.delegator_did(),
            epoch,
            1,
            2048,
            RelayHopRole::DirectHop,
            0x01,
        ),
        &provider_a,
        &beneficiary,
        ts_in_epoch,
    );
    let r_conflict_1 = sign_receipt(
        relay_claim(
            provider_a.delegator_did(),
            beneficiary.delegator_did(),
            epoch,
            2,
            1024,
            RelayHopRole::DirectHop,
            0x02,
        ),
        &provider_a,
        &beneficiary,
        ts_in_epoch,
    );
    let r_conflict_2 = sign_receipt(
        relay_claim(
            provider_b.delegator_did(),
            beneficiary.delegator_did(),
            epoch,
            2,
            4096,
            RelayHopRole::DirectHop,
            0x03,
        ),
        &provider_b,
        &beneficiary,
        ts_in_epoch,
    );

    // Order-independent fail-closed conflict dedup across two pools with reversed arrival order.
    // Set per-signer cap to 2 so conflict proof against key (b, epoch, 2) MUST STILL be admitted
    // even though beneficiary already reached its 2-key cap.
    let budgets = ReceiptBudgetPolicy::new(16, 2, 16).expect("budgets");
    let mut pool_fwd = ReceiptWindowPool::new(TEST_NETWORK_ID, policy, budgets).expect("pool");
    let mut pool_rev = ReceiptWindowPool::new(TEST_NETWORK_ID, policy, budgets).expect("pool");

    assert_eq!(
        pool_fwd.admit(r_ok.clone(), ts_in_epoch),
        Ok(AdmitOutcome::Admitted)
    );
    assert_eq!(
        pool_fwd.admit(r_ok.clone(), ts_in_epoch),
        Ok(AdmitOutcome::Duplicate)
    );
    assert_eq!(
        pool_fwd.admit(r_conflict_1.clone(), ts_in_epoch),
        Ok(AdmitOutcome::Admitted)
    );
    // Forged invalid-signature conflict on nonce 2 must NOT poison the honest receipt.
    let mut forged = r_conflict_2.clone();
    forged.beneficiary_attestation.sig[0] ^= 0xff;
    assert_eq!(
        pool_fwd.admit(forged, ts_in_epoch),
        Err(DrankingReceiptError::InvalidBeneficiarySignature)
    );
    assert_eq!(pool_fwd.unique_count(epoch), 2);
    // Genuine valid conflict proof poisons nonce 2 even while per-signer quota (2/2) is full.
    assert_eq!(
        pool_fwd.admit(r_conflict_2.clone(), ts_in_epoch),
        Ok(AdmitOutcome::Conflicted)
    );

    // Reversed arrival order on pool_rev.
    assert_eq!(
        pool_rev.admit(r_conflict_2, ts_in_epoch),
        Ok(AdmitOutcome::Admitted)
    );
    assert_eq!(
        pool_rev.admit(r_conflict_1, ts_in_epoch),
        Ok(AdmitOutcome::Conflicted)
    );
    assert_eq!(
        pool_rev.admit(r_ok, ts_in_epoch),
        Ok(AdmitOutcome::Admitted)
    );

    assert_eq!(pool_fwd.unique_count(epoch), 1);
    assert_eq!(pool_fwd.conflicted_count(epoch), 1);
    assert_eq!(
        pool_fwd.epoch_fingerprint(epoch),
        pool_rev.epoch_fingerprint(epoch)
    );

    let metering = ServiceMetering::new(1.0, 1.0).expect("metering");
    assert_eq!(
        pool_fwd.aggregate_epoch(epoch, metering, 10.0),
        pool_rev.aggregate_epoch(epoch, metering, 10.0)
    );

    // Per-signer cap rejects a brand-new 3rd key (nonce 3).
    let r_over_cap = sign_receipt(
        relay_claim(
            provider_a.delegator_did(),
            beneficiary.delegator_did(),
            epoch,
            3,
            1024,
            RelayHopRole::DirectHop,
            0x04,
        ),
        &provider_a,
        &beneficiary,
        ts_in_epoch,
    );
    assert!(matches!(
        pool_fwd.admit(r_over_cap.clone(), ts_in_epoch),
        Err(DrankingReceiptError::PerSignerBudgetExceeded { .. })
    ));

    // Late arrival after grace window expires is rejected with EpochClosed.
    let after_grace = epoch_start + epoch_duration_ms + grace_window_ms;
    assert!(matches!(
        pool_fwd.admit(r_over_cap, after_grace),
        Err(DrankingReceiptError::EpochClosed { .. })
    ));
}

#[test]
fn riblt_reconciles_two_receipt_pools_to_identical_matrices() {
    let provider_a = new_delegatee();
    let provider_b = new_delegatee();
    let beneficiary = new_delegatee();

    let now_ms = rings_identity::utils::get_epoch_ms() as u64;
    let policy = EpochWindowPolicy::default();
    let budgets = ReceiptBudgetPolicy::default();
    let epoch = policy.epoch_for_ms(now_ms);

    let mut pool_a = ReceiptWindowPool::new(TEST_NETWORK_ID, policy, budgets).expect("pool a");
    let mut pool_b = ReceiptWindowPool::new(TEST_NETWORK_ID, policy, budgets).expect("pool b");

    // 4 shared receipts, 2 only on A, 2 only on B.
    for nonce in 1..=4_u64 {
        let r = sign_receipt(
            relay_claim(
                provider_a.delegator_did(),
                beneficiary.delegator_did(),
                epoch,
                nonce,
                1024 * nonce,
                RelayHopRole::DirectHop,
                nonce as u8,
            ),
            &provider_a,
            &beneficiary,
            now_ms,
        );
        pool_a.admit(r.clone(), now_ms).expect("admit shared a");
        pool_b.admit(r, now_ms).expect("admit shared b");
    }
    for nonce in 5..=6_u64 {
        let r = sign_receipt(
            store_claim(
                provider_b.delegator_did(),
                beneficiary.delegator_did(),
                epoch,
                nonce,
                2048,
                nonce,
                nonce as u8,
            ),
            &provider_b,
            &beneficiary,
            now_ms,
        );
        pool_a.admit(r, now_ms).expect("admit a-only");
    }
    for nonce in 7..=8_u64 {
        let r = sign_receipt(
            relay_claim(
                provider_b.delegator_did(),
                beneficiary.delegator_did(),
                epoch,
                nonce,
                4096,
                RelayHopRole::HiddenPathRelay,
                nonce as u8,
            ),
            &provider_b,
            &beneficiary,
            now_ms,
        );
        pool_b.admit(r, now_ms).expect("admit b-only");
    }

    assert_ne!(
        pool_a.epoch_fingerprint(epoch),
        pool_b.epoch_fingerprint(epoch)
    );

    // Run rateless RIBLT reconciliation from pool_a -> pool_b until convergence.
    let mut enc = RibltEncoder::from_items(pool_a.epoch_reconcile_items(epoch));
    let mut dec = RibltDecoder::from_local_items(pool_b.epoch_reconcile_items(epoch));
    assert!(peel_riblt(&mut enc, &mut dec));
    assert_eq!(dec.remote_only().len(), 2);
    assert_eq!(dec.local_only().len(), 2);

    // Pull missing receipts in both directions using O(log N) digest lookup.
    for item in dec.remote_only() {
        let missing = pool_a
            .receipt_by_digest(epoch, &item.digest)
            .expect("present in pool_a")
            .clone();
        assert_eq!(pool_b.admit(missing, now_ms), Ok(AdmitOutcome::Admitted));
    }
    for item in dec.local_only() {
        let missing = pool_b
            .receipt_by_digest(epoch, &item.digest)
            .expect("present in pool_b")
            .clone();
        assert_eq!(pool_a.admit(missing, now_ms), Ok(AdmitOutcome::Admitted));
    }

    assert_eq!(
        pool_a.epoch_fingerprint(epoch),
        pool_b.epoch_fingerprint(epoch)
    );
    let metering = ServiceMetering::new(1.0, 1.5).expect("metering");
    assert_eq!(
        pool_a.aggregate_epoch(epoch, metering, 100.0),
        pool_b.aggregate_epoch(epoch, metering, 100.0)
    );
}

#[test]
fn riblt_propagates_conflict_proofs_so_unique_holder_converges_to_conflicted() {
    let provider_a = new_delegatee();
    let provider_b = new_delegatee();
    let beneficiary = new_delegatee();

    let now_ms = rings_identity::utils::get_epoch_ms() as u64;
    let policy = EpochWindowPolicy::default();
    let budgets = ReceiptBudgetPolicy::default();
    let epoch = policy.epoch_for_ms(now_ms);

    let r1 = sign_receipt(
        relay_claim(
            provider_a.delegator_did(),
            beneficiary.delegator_did(),
            epoch,
            1,
            1024,
            RelayHopRole::DirectHop,
            0x11,
        ),
        &provider_a,
        &beneficiary,
        now_ms,
    );
    let r2 = sign_receipt(
        relay_claim(
            provider_b.delegator_did(),
            beneficiary.delegator_did(),
            epoch,
            1,
            2048,
            RelayHopRole::DirectHop,
            0x22,
        ),
        &provider_b,
        &beneficiary,
        now_ms,
    );

    // Peer A observed both r1 and r2 (key is Conflicted); Peer B only observed r1 (Unique).
    let mut pool_a = ReceiptWindowPool::new(TEST_NETWORK_ID, policy, budgets).expect("pool a");
    let mut pool_b = ReceiptWindowPool::new(TEST_NETWORK_ID, policy, budgets).expect("pool b");
    assert_eq!(pool_a.admit(r1.clone(), now_ms), Ok(AdmitOutcome::Admitted));
    assert_eq!(pool_a.admit(r2, now_ms), Ok(AdmitOutcome::Conflicted));
    assert_eq!(pool_b.admit(r1, now_ms), Ok(AdmitOutcome::Admitted));

    assert_eq!(pool_a.conflicted_count(epoch), 1);
    assert_eq!(pool_b.unique_count(epoch), 1);
    assert_ne!(
        pool_a.epoch_fingerprint(epoch),
        pool_b.epoch_fingerprint(epoch)
    );

    // RIBLT peels the missing conflict witness r2 from pool_a and delivers it to pool_b.
    let mut enc = RibltEncoder::from_items(pool_a.epoch_reconcile_items(epoch));
    let mut dec = RibltDecoder::from_local_items(pool_b.epoch_reconcile_items(epoch));
    assert!(peel_riblt(&mut enc, &mut dec));
    assert_eq!(dec.remote_only().len(), 1);
    assert!(dec.local_only().is_empty());

    for item in dec.remote_only() {
        let witness = pool_a
            .receipt_by_digest(epoch, &item.digest)
            .expect("conflict witness present in pool_a")
            .clone();
        assert_eq!(pool_b.admit(witness, now_ms), Ok(AdmitOutcome::Conflicted));
    }

    assert_eq!(pool_b.unique_count(epoch), 0);
    assert_eq!(pool_b.conflicted_count(epoch), 1);
    assert_eq!(
        pool_a.epoch_fingerprint(epoch),
        pool_b.epoch_fingerprint(epoch)
    );
    let metering = ServiceMetering::new(1.0, 1.0).expect("metering");
    assert_eq!(
        pool_a.aggregate_epoch(epoch, metering, 10.0),
        pool_b.aggregate_epoch(epoch, metering, 10.0)
    );
}

#[test]
fn pool_guards_pruning_clock_rollback_future_skew_u64_max_and_policy_serde() {
    // 1. Policy serde validation rejects invalid zero parameters.
    assert!(serde_json::from_str::<EpochWindowPolicy>(
        r#"{"epoch_duration_ms":0,"grace_window_ms":0,"clock_skew_ms":0,"max_retained_epochs":1}"#
    )
    .is_err());
    assert!(serde_json::from_str::<EpochWindowPolicy>(
        r#"{"epoch_duration_ms":1000,"grace_window_ms":0,"clock_skew_ms":0,"max_retained_epochs":0}"#
    )
    .is_err());
    assert!(serde_json::from_str::<ReceiptBudgetPolicy>(
        r#"{"max_verifications_per_epoch":0,"max_receipts_per_signer_per_epoch":1,"max_total_receipts_per_epoch":1}"#
    )
    .is_err());

    // 2. Final representable epoch near u64::MAX does not saturate/expire prematurely.
    let edge_policy = EpochWindowPolicy::new(1_000, 500, 100, 2).expect("edge policy");
    let last_epoch = u64::MAX / 1_000;
    let (start, end) = edge_policy
        .epoch_bounds_ms(last_epoch)
        .expect("last epoch bounds");
    assert_eq!(start, last_epoch * 1_000);
    assert_eq!(end, u64::MAX);
    assert!(!edge_policy.is_epoch_expired(last_epoch, u64::MAX));
    assert!(edge_policy.epoch_bounds_ms(last_epoch + 1).is_none());

    let provider = new_delegatee();
    let beneficiary = new_delegatee();
    let now_ms = rings_identity::utils::get_epoch_ms() as u64;
    // Use 1-hour epochs so `now_ms` and `now_ms + 10_000` lie comfortably inside the delegation's
    // live window (`[now_ms, now_ms + 1h]`).
    let policy = EpochWindowPolicy::new(3_600_000, 300_000, 5_000, 1).expect("policy");
    let budgets = ReceiptBudgetPolicy::default();
    let epoch = policy.epoch_for_ms(now_ms);
    let (epoch_start, _) = policy.epoch_bounds_ms(epoch).expect("bounds");
    let mut pool = ReceiptWindowPool::new(TEST_NETWORK_ID, policy, budgets).expect("pool");

    // 3. Future attestation timestamp > now_ms + clock_skew_ms rejected even within current epoch.
    let future_ts = now_ms + 10_000;
    let r_future = sign_receipt(
        relay_claim(
            provider.delegator_did(),
            beneficiary.delegator_did(),
            epoch,
            1,
            1024,
            RelayHopRole::DirectHop,
            0x51,
        ),
        &provider,
        &beneficiary,
        future_ts,
    );
    assert!(matches!(
        pool.admit(r_future, now_ms),
        Err(DrankingReceiptError::AttestationTimestampOutOfWindow { .. })
    ));

    // 4. Pruning during grace window permanently closes pruned epoch (never reopens).
    let r_prev = sign_receipt(
        relay_claim(
            provider.delegator_did(),
            beneficiary.delegator_did(),
            epoch,
            2,
            1024,
            RelayHopRole::DirectHop,
            0x52,
        ),
        &provider,
        &beneficiary,
        now_ms,
    );
    assert_eq!(
        pool.admit(r_prev.clone(), now_ms),
        Ok(AdmitOutcome::Admitted)
    );
    // Advance into epoch + 1 (still inside epoch's 300s grace window) and prune with max_retained=1.
    let in_next_epoch_grace = epoch_start + 3_600_000 + 10_000;
    assert_eq!(pool.prune_old_epochs(in_next_epoch_grace), 1);
    assert!(pool.is_epoch_frozen(epoch, in_next_epoch_grace));
    // Re-admitting to pruned epoch (even with a rolled-back clock!) MUST fail with EpochClosed.
    assert!(matches!(
        pool.admit(r_prev, now_ms),
        Err(DrankingReceiptError::EpochClosed { .. })
    ));

    // 5. Missing epoch still validates `w_max` consistently with empty retained epochs.
    let metering = ServiceMetering::new(1.0, 1.0).expect("metering");
    assert!(pool.aggregate_epoch(epoch + 99, metering, 0.0).is_err());
    assert!(pool
        .aggregate_epoch(epoch + 99, metering, f64::NAN)
        .is_err());
}

#[test]
fn three_way_conflict_converges_to_canonical_smallest_pair_and_retention_cap_is_strict() {
    let provider_a = new_delegatee();
    let provider_b = new_delegatee();
    let provider_c = new_delegatee();
    let beneficiary = new_delegatee();

    let now_ms = rings_identity::utils::get_epoch_ms() as u64;
    let policy = EpochWindowPolicy::new(3_600_000, 300_000, 10_000, 1).expect("policy");
    let budgets = ReceiptBudgetPolicy::default();
    let epoch = policy.epoch_for_ms(now_ms);

    let ra = sign_receipt(
        relay_claim(
            provider_a.delegator_did(),
            beneficiary.delegator_did(),
            epoch,
            9,
            1024,
            RelayHopRole::DirectHop,
            0xa1,
        ),
        &provider_a,
        &beneficiary,
        now_ms,
    );
    let rb = sign_receipt(
        relay_claim(
            provider_b.delegator_did(),
            beneficiary.delegator_did(),
            epoch,
            9,
            2048,
            RelayHopRole::DirectHop,
            0xb2,
        ),
        &provider_b,
        &beneficiary,
        now_ms,
    );
    let rc = sign_receipt(
        relay_claim(
            provider_c.delegator_did(),
            beneficiary.delegator_did(),
            epoch,
            9,
            4096,
            RelayHopRole::DirectHop,
            0xc3,
        ),
        &provider_c,
        &beneficiary,
        now_ms,
    );

    // Admit in two distinct permutations: (A, B, C) vs (B, C, A).
    let mut pool_abc = ReceiptWindowPool::new(TEST_NETWORK_ID, policy, budgets).expect("pool abc");
    let mut pool_bca = ReceiptWindowPool::new(TEST_NETWORK_ID, policy, budgets).expect("pool bca");

    assert_eq!(
        pool_abc.admit(ra.clone(), now_ms),
        Ok(AdmitOutcome::Admitted)
    );
    assert_eq!(
        pool_abc.admit(rb.clone(), now_ms),
        Ok(AdmitOutcome::Conflicted)
    );
    assert_eq!(
        pool_abc.admit(rc.clone(), now_ms),
        Ok(AdmitOutcome::Conflicted)
    );

    assert_eq!(pool_bca.admit(rb, now_ms), Ok(AdmitOutcome::Admitted));
    assert_eq!(pool_bca.admit(rc, now_ms), Ok(AdmitOutcome::Conflicted));
    assert_eq!(pool_bca.admit(ra, now_ms), Ok(AdmitOutcome::Conflicted));

    // Both pools must retain the exact same two smallest digests and identical fingerprint.
    assert_eq!(
        pool_abc.epoch_reconcile_items(epoch),
        pool_bca.epoch_reconcile_items(epoch)
    );
    assert_eq!(
        pool_abc.epoch_fingerprint(epoch),
        pool_bca.epoch_fingerprint(epoch)
    );
    assert_eq!(pool_abc.epoch_reconcile_items(epoch).len(), 2);

    // A forged future-epoch receipt must NOT evict the current retained epoch.
    let (epoch_start, _) = policy.epoch_bounds_ms(epoch).expect("bounds");
    let near_end_of_epoch = epoch_start + 3_600_000 - 2_000;
    let mut forged_future = sign_receipt(
        relay_claim(
            provider_a.delegator_did(),
            beneficiary.delegator_did(),
            epoch + 1,
            1,
            1024,
            RelayHopRole::DirectHop,
            0xd4,
        ),
        &provider_a,
        &beneficiary,
        near_end_of_epoch,
    );
    forged_future.provider_attestation.sig[0] ^= 0xff;
    assert_eq!(
        pool_abc.admit(forged_future, near_end_of_epoch),
        Err(DrankingReceiptError::InvalidProviderSignature)
    );
    assert_eq!(pool_abc.conflicted_count(epoch), 1);
    assert!(!pool_abc.is_epoch_frozen(epoch, near_end_of_epoch));

    // Freezing an already-retained bucket still takes effect even after a clock rollback.
    pool_abc.freeze_epoch(epoch, epoch_start.saturating_sub(3_600_000));
    assert!(pool_abc.is_epoch_frozen(epoch, near_end_of_epoch));

    // Strict retention cap: even with a skew-admissible future epoch (epoch + 1),
    // `retained_epoch_count()` must never exceed `max_retained_epochs == 1`.
    pool_abc.freeze_epoch(epoch + 1, near_end_of_epoch);
    assert!(pool_abc.retained_epoch_count() <= policy.max_retained_epochs());
}
