//! Unit and persistence tests for sovereign DRanking anchor config, anchor switching/replay,
//! and local blocklist revocation (`#1457`).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use rings_core::delegation::DelegateeKey;
use rings_core::delegation::DelegationBuilder;
use rings_core::dht::Did;
use rings_core::dranking::RelayEvidenceV2;
use rings_core::dranking::RelayHopRole;
use rings_core::dranking::ServiceEvidenceV2;
use rings_core::dranking::ServiceReceiptClaimV2;
use rings_core::dranking::SignedServiceReceiptV2;
use rings_core::ecc::SecretKey;
use rings_core::identity::signing::MessageSigner;
use rings_core::storage::KvStorageInterface;

use super::config::AnchorSpec;
use super::config::DrankingNodeConfig;
use super::engine::DrankingSnapshot;
use super::engine::SovereignDrankingEngine;
use super::error::DrankingNodeError;
use super::store::DrankingSnapshotStore;

const TEST_NETWORK_ID: u32 = 9;
const DELEGATION_TTL_MS: u64 = 3_600_000;

fn new_delegatee() -> DelegateeKey {
    let account = SecretKey::random();
    let delegator_did: Did = account.address().into();
    let builder = DelegationBuilder::new(delegator_did.to_string(), "secp256k1".to_string())
        .set_ttl(DELEGATION_TTL_MS);
    let sig = account
        .sign(&builder.unsigned_proof().expect("unsigned proof"))
        .expect("sign")
        .to_vec();
    builder
        .set_delegator_signature(sig)
        .build()
        .expect("delegatee")
}

fn sign_relay(
    provider: &DelegateeKey,
    beneficiary: &DelegateeKey,
    epoch: u64,
    nonce: u64,
    payload_bytes: u64,
    ts_ms: u64,
    salt: u8,
) -> SignedServiceReceiptV2 {
    let claim = ServiceReceiptClaimV2 {
        network_id: TEST_NETWORK_ID,
        provider: provider.delegator_did(),
        beneficiary: beneficiary.delegator_did(),
        epoch,
        nonce,
        evidence: ServiceEvidenceV2::Relay(RelayEvidenceV2 {
            hop_role: RelayHopRole::DirectHop,
            payload_bytes: NonZeroU64::new(payload_bytes).expect("non-zero"),
            request_digest: [salt; 32],
            completion_digest: [salt.wrapping_add(1); 32],
        }),
    };
    let provider_attestation = claim
        .sign_as_provider(
            MessageSigner::new(provider, TEST_NETWORK_ID),
            u128::from(ts_ms),
        )
        .expect("provider sign");
    let beneficiary_attestation = claim
        .sign_as_beneficiary(
            MessageSigner::new(beneficiary, TEST_NETWORK_ID),
            u128::from(ts_ms),
        )
        .expect("beneficiary sign");
    SignedServiceReceiptV2 {
        claim,
        provider_attestation,
        beneficiary_attestation,
    }
}

/// Minimal in-memory `KvStorageInterface<DrankingSnapshot>` for persistence round-trip tests.
#[derive(Default)]
struct MemorySnapshotStorage {
    data: Mutex<BTreeMap<String, DrankingSnapshot>>,
}

#[cfg_attr(target_family = "wasm", async_trait(?Send))]
#[cfg_attr(not(target_family = "wasm"), async_trait)]
impl KvStorageInterface<DrankingSnapshot> for MemorySnapshotStorage {
    async fn get(&self, key: &str) -> rings_core::storage::Result<Option<DrankingSnapshot>> {
        let guard = self.data.lock().expect("lock");
        Ok(guard.get(key).cloned())
    }

    async fn put(&self, key: &str, value: &DrankingSnapshot) -> rings_core::storage::Result<()> {
        let mut guard = self.data.lock().expect("lock");
        guard.insert(key.to_owned(), value.clone());
        Ok(())
    }

    async fn remove(&self, key: &str) -> rings_core::storage::Result<()> {
        let mut guard = self.data.lock().expect("lock");
        guard.remove(key);
        Ok(())
    }

    async fn clear(&self) -> rings_core::storage::Result<()> {
        let mut guard = self.data.lock().expect("lock");
        guard.clear();
        Ok(())
    }

    async fn count(&self) -> rings_core::storage::Result<u32> {
        let guard = self.data.lock().expect("lock");
        Ok(u32::try_from(guard.len()).unwrap_or(u32::MAX))
    }

    async fn get_all(&self) -> rings_core::storage::Result<Vec<(String, DrankingSnapshot)>> {
        let guard = self.data.lock().expect("lock");
        Ok(guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }
}

#[test]
fn anchor_specs_yaml_roundtrip_and_fail_closed_validation() {
    let self_did: Did = SecretKey::random().address().into();
    let seed_a: Did = SecretKey::random().address().into();
    let seed_b: Did = SecretKey::random().address().into();

    // Subjective default config validates and puts 1.0 on self_did.
    let cfg = DrankingNodeConfig::default();
    let validated = cfg.validate(self_did).expect("default config valid");
    assert_eq!(validated.policy.anchor().weight(&self_did), 1.0);

    // Uniform community seed list YAML round-trip.
    let uniform_cfg = DrankingNodeConfig {
        anchor: AnchorSpec::UniformSeeds {
            peers: vec![seed_a, seed_b],
        },
        ..DrankingNodeConfig::default()
    };
    let yaml = serde_saphyr::to_string(&uniform_cfg).expect("yaml serialize");
    let decoded: DrankingNodeConfig = serde_saphyr::from_str(&yaml).expect("yaml parse");
    let v_uniform = decoded.validate(self_did).expect("uniform valid");
    assert!((v_uniform.policy.anchor().weight(&seed_a) - 0.5).abs() < 1e-12);
    assert!((v_uniform.policy.anchor().weight(&seed_b) - 0.5).abs() < 1e-12);

    // Weighted seed list validation.
    let mut weights = BTreeMap::new();
    weights.insert(seed_a, 0.75);
    weights.insert(seed_b, 0.25);
    let weighted_cfg = DrankingNodeConfig {
        anchor: AnchorSpec::WeightedSeeds { weights },
        ..DrankingNodeConfig::default()
    };
    let v_weighted = weighted_cfg.validate(self_did).expect("weighted valid");
    assert!((v_weighted.policy.anchor().weight(&seed_a) - 0.75).abs() < 1e-12);

    // Blocklisting every anchor peer fails closed at config validation.
    let mut all_blocked = BTreeSet::new();
    all_blocked.insert(seed_a);
    all_blocked.insert(seed_b);
    let revoked_cfg = DrankingNodeConfig {
        anchor: AnchorSpec::UniformSeeds {
            peers: vec![seed_a, seed_b],
        },
        blocklist: all_blocked,
        ..DrankingNodeConfig::default()
    };
    assert!(matches!(
        revoked_cfg.validate(self_did),
        Err(DrankingNodeError::AllAnchorsRevoked)
    ));
}

#[test]
fn anchor_switching_replays_portable_receipts_and_blocklist_revokes_fail_closed() {
    let self_key = new_delegatee();
    let community_seed = new_delegatee();
    let provider_x = new_delegatee();
    let provider_y = new_delegatee();

    let self_did = self_key.delegator_did();
    let seed_did = community_seed.delegator_did();
    let px_did = provider_x.delegator_did();
    let py_did = provider_y.delegator_did();

    let cfg = DrankingNodeConfig {
        anchor: AnchorSpec::UniformSeeds {
            peers: vec![self_did, seed_did],
        },
        row_cap_w_max: 10.0,
        ..DrankingNodeConfig::default()
    }
    .validate(self_did)
    .expect("valid config");

    let mut engine = SovereignDrankingEngine::new(self_did, TEST_NETWORK_ID, cfg).expect("engine");
    let now_ms = rings_core::identity::utils::get_epoch_ms() as u64;
    let epoch = engine.pool().window_policy().epoch_for_ms(now_ms);

    // Self credits provider_x; community_seed credits provider_y.
    let r_self_to_x = sign_relay(&provider_x, &self_key, epoch, 1, 10_240, now_ms, 0x01);
    let r_seed_to_y = sign_relay(&provider_y, &community_seed, epoch, 1, 10_240, now_ms, 0x02);
    engine.admit_receipt(r_self_to_x, now_ms).expect("admit x");
    engine.admit_receipt(r_seed_to_y, now_ms).expect("admit y");
    engine.advance_epoch(epoch, now_ms).expect("advance epoch");

    // Under uniform {self, seed}, both provider_x and provider_y earn equal positive trust.
    assert!(engine.trust_state().weight(&px_did) > 0.05);
    assert!(
        (engine.trust_state().weight(&px_did) - engine.trust_state().weight(&py_did)).abs() < 1e-12
    );

    // Switch locally to subjective anchor (s = e_self) with replay = true over the same receipts:
    // now provider_x receives trust while provider_y (only credited by community_seed) drops to 0.
    engine
        .switch_anchor(AnchorSpec::Subjective, true)
        .expect("switch to subjective with replay");
    assert!(engine.trust_state().weight(&px_did) > 0.1);
    assert_eq!(engine.trust_state().weight(&py_did), 0.0);

    // Switch back to community_seed-only anchor with replay = true: now provider_y earns trust.
    engine
        .switch_anchor(
            AnchorSpec::UniformSeeds {
                peers: vec![seed_did],
            },
            true,
        )
        .expect("switch to community seed");
    assert!(engine.trust_state().weight(&py_did) > 0.1);
    assert_eq!(engine.trust_state().weight(&px_did), 0.0);

    // Switch back to {self, seed} and test local blocklist revocation.
    engine
        .switch_anchor(
            AnchorSpec::UniformSeeds {
                peers: vec![self_did, seed_did],
            },
            true,
        )
        .expect("switch back to pair");

    // Blocking seed_did immediately zeroes seed_did, renormalizes s_act to self_did = 1.0,
    // preserves unit mass, and is idempotent on repeat calls.
    engine.block_peer(seed_did).expect("block seed_did");
    let after_first_block = engine.trust_state().clone();
    engine
        .block_peer(seed_did)
        .expect("idempotent repeat block");
    assert_eq!(engine.trust_state(), &after_first_block);
    assert_eq!(engine.trust_state().weight(&seed_did), 0.0);
    assert!((engine.trust_state().total_mass() - 1.0).abs() < 1e-12);
    let s_act = engine.surviving_anchor().expect("surviving anchor");
    assert!((s_act.weight(&self_did) - 1.0).abs() < 1e-12);

    // Attempting to block the last surviving anchor peer (self_did) MUST fail closed atomically.
    assert!(matches!(
        engine.block_peer(self_did),
        Err(DrankingNodeError::AllAnchorsRevoked)
    ));
    assert!(!engine.blocklist().contains(&self_did));
    assert!((engine.trust_state().total_mass() - 1.0).abs() < 1e-12);
}

#[tokio::test]
async fn snapshot_store_persists_anchor_blocklist_and_portable_receipt_archive() {
    let self_key = new_delegatee();
    let provider_x = new_delegatee();
    let peer_bad = new_delegatee();
    let self_did = self_key.delegator_did();
    let bad_did = peer_bad.delegator_did();

    let cfg = DrankingNodeConfig {
        row_cap_w_max: 10.0,
        ..DrankingNodeConfig::default()
    }
    .validate(self_did)
    .expect("valid config");

    let storage = Arc::new(MemorySnapshotStorage::default());
    let store = DrankingSnapshotStore::new(storage);

    let mut engine = store
        .load_or_init(self_did, TEST_NETWORK_ID, cfg.clone())
        .await
        .expect("fresh init");
    let now_ms = rings_core::identity::utils::get_epoch_ms() as u64;
    let epoch = engine.pool().window_policy().epoch_for_ms(now_ms);

    let r = sign_relay(&provider_x, &self_key, epoch, 1, 5_120, now_ms, 0x77);
    engine.admit_receipt(r, now_ms).expect("admit");
    engine.advance_epoch(epoch, now_ms).expect("advance");
    engine.block_peer(bad_did).expect("block bad_did");
    store.save(&engine).await.expect("save snapshot");

    // Reload from persistent store and verify anchor, blocklist, trust state, and archive match.
    let mut reloaded = store
        .load_or_init(self_did, TEST_NETWORK_ID, cfg.clone())
        .await
        .expect("reload snapshot");
    assert_eq!(reloaded.anchor_spec(), engine.anchor_spec());
    assert_eq!(reloaded.blocklist(), engine.blocklist());
    assert_eq!(reloaded.last_applied_epoch(), Some(epoch));
    assert_eq!(reloaded.trust_state(), engine.trust_state());

    // After reload, admitting a receipt for an already-applied epoch fails closed.
    let late_r = sign_relay(&provider_x, &self_key, epoch, 2, 1_024, now_ms, 0x78);
    assert!(matches!(
        reloaded.admit_receipt(late_r, now_ms),
        Err(DrankingNodeError::NonMonotonicEpoch { .. })
    ));

    // Advancing a far-future epoch beyond `now_ms + clock_skew_ms` fails closed.
    assert!(matches!(
        reloaded.advance_epoch(epoch + 10, now_ms),
        Err(DrankingNodeError::Receipt(
            rings_core::dranking::DrankingReceiptError::EpochTooFarInFuture { .. }
        ))
    ));
    assert_eq!(reloaded.last_applied_epoch(), Some(epoch));

    // Tampered snapshot JSON (bad version) is rejected at serde deserialization time.
    let mut snap_json: serde_json::Value =
        serde_json::to_value(engine.snapshot()).expect("serialize snapshot");
    snap_json["version"] = serde_json::json!(999);
    assert!(serde_json::from_value::<DrankingSnapshot>(snap_json).is_err());
}
