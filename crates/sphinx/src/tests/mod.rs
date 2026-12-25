//! Law tests of the hybrid KEM-Sphinx primitives (#840, #1404).

mod test_builder;
mod test_carry;
mod test_cell;
mod test_header;
mod test_layer;
mod test_peel_cost;
mod test_seed;

use rand::rngs::StdRng;
use rand::Rng;
use rand::RngCore;
use rand::SeedableRng;
use rings_crypto::ecc::SecretKey;
use rings_crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use rings_identity::delegation::DelegateeKey;
use rings_identity::did::Did;
use sha2::Digest;
use sha2::Sha256;

use super::cell::Charged;
use super::cell::OnionAdmittedCell;
use super::cell::OnionCell;
use super::header::OnionHeaderHop;
use super::header::OnionHeaderRoute;
use super::layer::OnionApplication;
use super::layer::OnionArguments;
use super::layer::OnionLayer;
use super::layer::OnionLayerApplication;
use super::layer::OnionLayerHead;
use super::layer::ONION_ARGUMENT_BYTES;
use super::seed::OnionCarrySeed;
use super::seed::OnionSegmentSeed;
use crate::error::Error;
use crate::expiry::OnionExpiry;
use crate::expiry::ONION_EXPIRY_QUANTUM_MS;
use crate::loop_shape::OnionLoop;
use crate::loop_shape::OnionLoopRelay;
use crate::signature::OnionServiceName;
use crate::types::OnionProcessEpoch;
use crate::types::OnionReplayNonce;
use crate::types::OnionRouteHop;

/// The process epoch every fixture hop runs and every fixture layer is sealed for.
const FIXTURE_EPOCH: OnionProcessEpoch = OnionProcessEpoch::new([1; 16]);

/// The arrival instant of every fixture cell: `2Q`.
const FIXTURE_ARRIVAL_MS: u128 = 60_000;

/// Deterministic secp256k1 secret key seeded by `byte`.
fn fixture_secret(byte: u8) -> SecretKey {
    SecretKey::try_from(format!("{byte:02x}").repeat(32).as_str()).expect("non-zero fixture scalar")
}

/// Deterministic hybrid KEM secret key seeded by `byte`.
fn fixture_kem_secret(byte: u8) -> Secp256k1MlKem768SecretKey {
    Secp256k1MlKem768SecretKey::from_parts(fixture_secret(byte), &[byte.wrapping_add(0x80); 64])
        .expect("deterministic fixture KEM key")
}

/// Deterministic hybrid KEM secret key derived from a delegatee key.
fn fixture_kem_for_delegatee(key: &DelegateeKey) -> Secp256k1MlKem768SecretKey {
    let digest = Sha256::digest(key.delegatee_public_key().0);
    let mut seed = [0_u8; 96];
    seed[..32].copy_from_slice(digest.as_slice());
    seed[32..64].copy_from_slice(digest.as_slice());
    seed[64..].copy_from_slice(digest.as_slice());
    Secp256k1MlKem768SecretKey::from_seed(&seed).expect("deterministic fixture KEM key")
}

/// The route hop of the session key `key`, registered at `epoch`.
fn fixture_route_hop(key: &DelegateeKey, epoch: OnionProcessEpoch) -> OnionRouteHop {
    let kem_public_key = fixture_kem_for_delegatee(key)
        .public_key()
        .expect("fixture KEM public key");
    OnionRouteHop::new(
        key.delegator_did(),
        key.delegatee_public_key(),
        kem_public_key,
        epoch,
    )
}

/// The session loop `g, r₀₂, h, r₁₁, g` over the hops `[g, r₀₂, h, r₁₁]`.
fn session_loop(hops: [OnionRouteHop; 4]) -> OnionLoop<OnionRouteHop> {
    let [g, r02, h, r11] = hops;
    let mut relays = [(g, true), (r02, false), (r11, false)].into_iter();
    OnionLoop::try_unfold(Vec::new(), h, |relay| {
        let (hop, guard) = relays.next().ok_or(Error::InvalidData)?;
        assert_eq!(relay == OnionLoopRelay::Guard, guard);
        Ok::<_, Error>(hop)
    })
    .expect("the session loop")
}

/// Grid expiry `q * Q`.
fn grid_expiry(quanta: u128) -> OnionExpiry {
    OnionExpiry::from_ms(quanta * ONION_EXPIRY_QUANTUM_MS).expect("multiple of quantum")
}

/// The expiry `x = (3 + offset)·Q` of a fixture layer, admissible at [`FIXTURE_ARRIVAL_MS`] for `offset < 5`.
fn fixture_expiry(offset: u32) -> OnionExpiry {
    grid_expiry(u128::from(3 + offset))
}

/// The bytes charged as a cell at a fresh fixture hop, as a hop receives them.
fn charged(bytes: Vec<u8>) -> Charged<OnionCell, ()> {
    Charged::new(OnionCell::parse(&bytes).expect("a cell"), ())
}

/// The whole paid path of one hop, charge ∘ peel ∘ admit, under `key`, at a fresh fixture hop.
fn admitted(bytes: Vec<u8>, key: &Secp256k1MlKem768SecretKey) -> OnionAdmittedCell {
    charged(bytes)
        .peel(std::slice::from_ref(key))
        .expect("peel")
        .admit_with(|(), head| {
            if head.epoch == FIXTURE_EPOCH && head.expiry.admissible_at(FIXTURE_ARRIVAL_MS) {
                Ok(())
            } else {
                Err("layer not admissible")
            }
        })
        .expect("a fixture layer is admissible")
}

/// The fixture RNG, seeded per test so that tests are independent of their order.
fn fixture_rng(seed: u64) -> StdRng {
    StdRng::seed_from_u64(seed)
}

/// The delegatee key of hop `index`: the fixed scalar `(index + 1)·0x0101…01`.
fn hop_delegatee_key(index: usize) -> DelegateeKey {
    let byte = u8::try_from(index).expect("fixture index fits a byte") + 1;
    DelegateeKey::new_with_seckey(&fixture_secret(byte)).expect("fixture delegation")
}

/// The hybrid KEM secret key of hop `index`.
fn hop_key(index: usize) -> Secp256k1MlKem768SecretKey {
    let byte = u8::try_from(index).expect("fixture index fits a byte") + 1;
    fixture_kem_secret(byte)
}

/// The layer of `position` in a loop of `hops` positions under fixture `seed`.
fn fixture_layer(seed: u64, position: usize, hops: usize) -> OnionLayer {
    let offset = u64::try_from(position).expect("fixture position fits u64");
    let mut rng = fixture_rng(seed.wrapping_mul(1 << 16).wrapping_add(offset));
    let application = if position + 1 == hops {
        let mut arguments = [0; ONION_ARGUMENT_BYTES];
        rng.fill_bytes(&mut arguments);
        OnionLayerApplication::Apply(OnionApplication {
            symbol: OnionServiceName::tcp().into(),
            arguments: OnionArguments::new(arguments),
        })
    } else {
        OnionLayerApplication::Relay
    };
    OnionLayer {
        head: OnionLayerHead {
            application,
            next: Did::from(u32::try_from(position).expect("fixture position fits u32")),
            epoch: FIXTURE_EPOCH,
            expiry: fixture_expiry(0),
            nonce: OnionReplayNonce::new(rng.gen()),
        },
        inbound: OnionCarrySeed::new(rng.gen()),
        outbound: OnionSegmentSeed::random(&mut rng),
    }
}

/// The route of a loop of `hops` positions whose hop at each position holds `keys[position]`.
fn fixture_route(seed: u64, keys: &[Secp256k1MlKem768SecretKey]) -> OnionHeaderRoute {
    OnionHeaderRoute::new(
        keys.iter()
            .enumerate()
            .map(|(position, key)| OnionHeaderHop {
                public_key: key.public_key_ref().clone(),
                layer: fixture_layer(seed, position, keys.len()),
            })
            .collect(),
    )
    .expect("fixture loop length")
}

/// The hybrid KEM keys of a loop of `hops` distinct hops.
fn fixture_keys(hops: usize) -> Vec<Secp256k1MlKem768SecretKey> {
    (0..hops).map(hop_key).collect()
}
