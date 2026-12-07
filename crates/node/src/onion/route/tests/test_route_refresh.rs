//! Unit tests for [`OnionRoute::refresh_hop_keys`] across in-process session/KEM key rotations
//! (#1404, #1410).

use rings_core::crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use rings_core::delegation::DelegateeKey;
use rings_core::ecc::SecretKey;
use rings_core::message::DhtProtocolMode;
use rings_core::message::MessageSigner;

use super::super::*;
use crate::consts::DATA_REDUNDANT;
use crate::descriptor::SignedDescriptor;
use crate::error::Error;
use crate::error::Result;
use crate::onion::tests::fixture::session_loop;
use crate::onion::OnionExitDescriptor;
use crate::onion::OnionExitDescriptorBody;
use crate::onion::OnionExitPolicy;
use crate::onion::OnionProcessEpoch;
use crate::onion::OnionServiceName;
use crate::online::OnlineNodeCapabilities;
use crate::online::OnlineNodeDescriptor;
use crate::online::OnlineNodeDescriptorBody;
use crate::online::OnlineNodeType;

const NETWORK_ID: u32 = 1;
const EPOCH_A: OnionProcessEpoch = OnionProcessEpoch::new([0x11; 16]);
const EPOCH_RESTARTED: OnionProcessEpoch = OnionProcessEpoch::new([0x22; 16]);
const NOW_MS: u128 = 100_000;

fn dht_mode() -> DhtProtocolMode {
    DhtProtocolMode {
        network_id: NETWORK_ID,
        storage_redundancy: DATA_REDUNDANT,
        dht_virtual_nodes: 1,
    }
}

fn fresh_kem_pubkey(seed: u64) -> Secp256k1MlKem768PublicKey {
    use rand::SeedableRng;
    let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
    Secp256k1MlKem768SecretKey::random_with_rng(&mut rng)
        .expect("deterministic KEM secret")
        .public_key()
        .expect("deterministic KEM pubkey")
}

fn sign_online(
    key: &DelegateeKey,
    kem_public_key: Secp256k1MlKem768PublicKey,
    epoch: OnionProcessEpoch,
    expires_at_ms: u64,
) -> Result<OnlineNodeDescriptor> {
    OnlineNodeDescriptor::new_signed(
        OnlineNodeDescriptorBody {
            did: key.delegator_did(),
            public_key: key
                .delegation()
                .delegator_verification_pubkey()
                .map_err(Error::CoreError)?,
            delegatee_public_key: key.delegatee_public_key(),
            kem_public_key,
            node_type: OnlineNodeType::Native,
            network_id: NETWORK_ID,
            storage_redundancy: DATA_REDUNDANT,
            dht_virtual_nodes: 1,
            capabilities: OnlineNodeCapabilities {
                onion_relay: Some(epoch),
                ..OnlineNodeCapabilities::default()
            },
            started_at_ms: 1,
            fresh_for_ms: 90_000,
            expires_at_ms,
            endpoint_hint: None,
            version: "test".to_string(),
        },
        MessageSigner::new(key, NETWORK_ID),
    )
    .map(|desc| desc.heard_at(NOW_MS))
    .map_err(Error::CoreError)
}

fn sign_exit(
    key: &DelegateeKey,
    kem_public_key: Secp256k1MlKem768PublicKey,
    epoch: OnionProcessEpoch,
    expires_at_ms: u64,
) -> Result<OnionExitDescriptor> {
    let policy = OnionExitPolicy::from_target_strings(vec!["*".to_string()], Vec::new())?;
    OnionExitDescriptor::new_signed(
        OnionExitDescriptorBody {
            did: key.delegator_did(),
            public_key: key
                .delegation()
                .delegator_verification_pubkey()
                .map_err(Error::CoreError)?,
            delegatee_public_key: key.delegatee_public_key(),
            kem_public_key,
            process_epoch: epoch,
            node_type: OnlineNodeType::Native,
            network_id: NETWORK_ID,
            service: OnionServiceName::tcp(),
            policy,
            started_at_ms: 1,
            fresh_for_ms: 90_000,
            expires_at_ms,
            version: "test".to_string(),
        },
        MessageSigner::new(key, NETWORK_ID),
    )
    .map(|desc| desc.heard_at(NOW_MS))
    .map_err(Error::CoreError)
}

#[test]
fn test_refresh_hop_keys_updates_same_epoch_rotations_and_preserves_guard_and_d2_invariants(
) -> Result<()> {
    let local_sk = SecretKey::random();
    let local_did = local_sk.address().into();
    let accounts: [SecretKey; 4] = std::array::from_fn(|_| SecretKey::random());
    let initial_keys: [DelegateeKey; 4] = std::array::from_fn(|idx| {
        DelegateeKey::new_with_seckey_at(&accounts[idx], 600_000, 10_000).expect("initial key")
    });
    let initial_kems: [Secp256k1MlKem768PublicKey; 4] =
        std::array::from_fn(|idx| fresh_kem_pubkey(100 + idx as u64));

    let hops = session_loop(std::array::from_fn(|idx| {
        OnionRouteHop::new(
            initial_keys[idx].delegator_did(),
            initial_keys[idx].delegatee_public_key(),
            initial_kems[idx].clone(),
            EPOCH_A,
        )
    }));
    let initial_exit = sign_exit(&initial_keys[2], initial_kems[2].clone(), EPOCH_A, 200_000)?;
    let route = OnionRoute::new(OnionServiceName::tcp(), hops, initial_exit.clone());

    // Rotate guard (`idx = 0`), exit (`idx = 2`), and restart `idx = 3` (`EPOCH_RESTARTED`).
    let rotated_guard =
        DelegateeKey::new_with_seckey_at(&accounts[0], 600_000, 50_000).expect("rotated guard");
    let rotated_guard_kem = fresh_kem_pubkey(200);
    let rotated_exit =
        DelegateeKey::new_with_seckey_at(&accounts[2], 600_000, 50_000).expect("rotated exit");
    let rotated_exit_kem = fresh_kem_pubkey(202);
    let restarted_relay =
        DelegateeKey::new_with_seckey_at(&accounts[3], 600_000, 50_000).expect("restarted relay");
    let restarted_relay_kem = fresh_kem_pubkey(203);

    // 1. Partial exit publication (only OnlineNodeDescriptor updated for exit so far): guard
    //    updates at positions `1` and `H`, restarted relay (`EPOCH_RESTARTED`) is ignored, and
    //    terminal exit waits for matching OnionExitDescriptor (D2).
    let partial = route.refresh_hop_keys(
        local_did,
        dht_mode(),
        NOW_MS,
        [
            sign_online(&rotated_guard, rotated_guard_kem.clone(), EPOCH_A, 250_000)?,
            sign_online(&initial_keys[1], initial_kems[1].clone(), EPOCH_A, 200_000)?,
            sign_online(&rotated_exit, rotated_exit_kem.clone(), EPOCH_A, 250_000)?,
            sign_online(
                &restarted_relay,
                restarted_relay_kem.clone(),
                EPOCH_RESTARTED,
                250_000,
            )?,
        ],
        [initial_exit.clone()],
    );
    let partial_positions: Vec<_> = partial.hops().positions().collect();
    assert_eq!(partial_positions[0].kem_public_key, rotated_guard_kem);
    assert_eq!(partial_positions[4].kem_public_key, rotated_guard_kem);
    assert_eq!(
        partial_positions[0].delegatee_public_key,
        rotated_guard.delegatee_public_key()
    );
    assert_eq!(partial_positions[2].kem_public_key, initial_kems[2]);
    assert_eq!(partial.exit(), &initial_exit);
    assert_eq!(partial_positions[3].kem_public_key, initial_kems[3]);

    // 2. Once matching OnionExitDescriptor arrives, both terminal hop and `route.exit()` advance.
    let updated_exit_desc = sign_exit(&rotated_exit, rotated_exit_kem.clone(), EPOCH_A, 250_000)?;
    let converged = partial.refresh_hop_keys(
        local_did,
        dht_mode(),
        NOW_MS,
        [
            sign_online(&rotated_guard, rotated_guard_kem.clone(), EPOCH_A, 250_000)?,
            sign_online(&initial_keys[1], initial_kems[1].clone(), EPOCH_A, 200_000)?,
            sign_online(&rotated_exit, rotated_exit_kem.clone(), EPOCH_A, 250_000)?,
            sign_online(
                &restarted_relay,
                restarted_relay_kem,
                EPOCH_RESTARTED,
                250_000,
            )?,
        ],
        [updated_exit_desc.clone()],
    );
    let converged_positions: Vec<_> = converged.hops().positions().collect();
    assert_eq!(converged_positions[2].kem_public_key, rotated_exit_kem);
    assert_eq!(
        converged_positions[2].delegatee_public_key,
        rotated_exit.delegatee_public_key()
    );
    assert_eq!(converged.exit(), &updated_exit_desc);
    assert_eq!(converged_positions[3].kem_public_key, initial_kems[3]);
    Ok(())
}
