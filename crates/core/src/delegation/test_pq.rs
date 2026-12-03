//! Tests for post-quantum hybrid session delegation (`HybridDelegation`, `HybridDelegateeKey`,
//! `HybridDelegationBuilder`) across all 8 classical and post-quantum [`Account`] schemes.

use std::str::FromStr;

use rand::SeedableRng;
use rand_hc::Hc128Rng;

use super::pq::HYBRID_DELEGATEE_SEED_BYTES;
use super::Account;
use super::DelegatorAuthorization;
use super::HybridDelegateeKey;
use super::HybridDelegation;
use super::HybridDelegationBuilder;
use crate::consts::DEFAULT_DELEGATION_TTL_MS;
use crate::consts::TS_OFFSET_TOLERANCE_MS;
use crate::ecc::kem::Secp256k1MlKem768PublicKey;
use crate::ecc::SecretKey;
use crate::ecc::SigningSecretKey;
use crate::ecc::VerificationPublicKey;
use crate::error::Error;

/// Fixed epoch timestamp used across deterministic delegation tests.
const FIXED_EPOCH_MS: u128 = 1_700_000_000_000;

/// Format a [`SigningSecretKey`] into external `(entity, algorithm)` strings accepted by
/// [`HybridDelegationBuilder::new`].
fn encoded_account_parts(secret: &SigningSecretKey) -> (String, String) {
    let pk = secret.public_key().expect("public key");
    let alg = secret.algorithm().to_owned();
    let entity = match pk {
        VerificationPublicKey::Secp256k1(_)
        | VerificationPublicKey::Eip191(_)
        | VerificationPublicKey::Bip137(_) => pk.did().to_string(),
        VerificationPublicKey::Secp256r1(p) => hex::encode(p.0),
        VerificationPublicKey::Ed25519(p) => p.to_base58_string().expect("ed25519 b58"),
        VerificationPublicKey::Bls12381(p) => base58_monero::encode_check(&p.0).expect("bls b58m"),
        VerificationPublicKey::MlDsa44(p) => p.to_base58_check().expect("mldsa44 b58m"),
        VerificationPublicKey::SlhDsaSha2_128s(p) => {
            base58_monero::encode_check(&p.0).expect("slhdsa b58m")
        }
    };
    (entity, alg)
}

#[test]
fn hybrid_delegatee_supports_all_eight_classical_and_pq_account_delegators() {
    let mut rng = Hc128Rng::seed_from_u64(1401);
    let k256 = SecretKey::random_with_rng(&mut rng);
    let accounts = [
        SigningSecretKey::Secp256k1(k256.clone()),
        SigningSecretKey::Eip191(k256.clone()),
        SigningSecretKey::Bip137(k256.clone()),
        SigningSecretKey::Secp256r1(k256),
        SigningSecretKey::random_ed25519_with_rng(&mut rng),
        SigningSecretKey::random_bls12381().expect("bls keygen"),
        SigningSecretKey::random_ml_dsa_44_with_rng(&mut rng),
        SigningSecretKey::random_slh_dsa_128s_with_rng(&mut rng).expect("slhdsa keygen"),
    ];

    for account_secret in accounts {
        let expected_delegator_did = account_secret.public_key().expect("pk").did();

        // 1. Direct `new_with_signing_key_and_rng` path.
        let key = HybridDelegateeKey::new_with_signing_key_and_rng(
            &account_secret,
            DEFAULT_DELEGATION_TTL_MS,
            FIXED_EPOCH_MS,
            &mut rng,
        )
        .expect("mint hybrid delegatee key");
        assert_eq!(key.delegator_did(), expected_delegator_did);
        // Key-separation invariant (`F2`): signing and KEM `secp256k1` points MUST differ.
        assert_ne!(
            key.signing_public_key().secp256k1(),
            key.kem_public_key().secp256k1()
        );
        key.verify_at(FIXED_EPOCH_MS).expect("key verifies");

        let msg = b"hybrid session signed payload";
        let sig = key.sign_with_rng(msg, &mut rng).expect("hybrid sign");
        key.delegation_ref()
            .verify_at(msg, sig.as_slice(), FIXED_EPOCH_MS)
            .expect("delegation verifies hybrid session signature");

        // KEM encapsulation to `delegation.delegatee_kem_pubkey()` decapsulates via `HybridDelegateeKey`.
        let domain = b"rings-session-kem";
        let (ct, ss_enc) = key
            .kem_public_key()
            .encapsulate_with_rng(domain, &mut rng)
            .expect("kem encapsulate");
        let ss_dec = key.decapsulate_kem(domain, &ct).expect("kem decapsulate");
        assert_eq!(*ss_enc, *ss_dec);

        // 2. External wallet `HybridDelegationBuilder` `(entity, type)` flow.
        let (entity, alg_type) = encoded_account_parts(&account_secret);
        let builder = HybridDelegationBuilder::new_with_rng(entity, alg_type, &mut rng)
            .expect("builder new_with_rng")
            .set_ttl(DEFAULT_DELEGATION_TTL_MS)
            .set_ts(FIXED_EPOCH_MS);
        let proof = builder.unsigned_proof().expect("unsigned proof");
        assert!(proof.starts_with("rings-delegation-v1\n"));
        let ext_sig = account_secret
            .sign_raw(proof.as_bytes())
            .expect("external account sign");
        let built = builder
            .set_delegator_signature(ext_sig)
            .build_at(FIXED_EPOCH_MS)
            .expect("external builder build_at");
        assert_eq!(built.delegator_did(), expected_delegator_did);
        built.verify_at(FIXED_EPOCH_MS).expect("built verifies");
    }
}

#[test]
fn hybrid_delegatee_compact_128_byte_seed_persistence_and_tightness_rejection() {
    let mut rng = Hc128Rng::seed_from_u64(928);
    let mldsa_root = SigningSecretKey::random_ml_dsa_44_with_rng(&mut rng);
    let key = HybridDelegateeKey::new_with_signing_key_and_rng(
        &mldsa_root,
        600_000,
        FIXED_EPOCH_MS,
        &mut rng,
    )
    .expect("mint mldsa44-backed hybrid delegatee");

    // Stack size remains compact on WASM (`Account <= 64 B`, `HybridDelegateeKey <= 256 B`).
    assert!(std::mem::size_of::<Account>() <= 64);
    assert!(std::mem::size_of::<HybridDelegateeKey>() <= 256);

    // Base58Check `dump()` / `FromStr` round-trip.
    let dumped = key.dump().expect("dump");
    let from_dump = HybridDelegateeKey::from_str(&dumped).expect("from_str");
    assert_eq!(from_dump, key);

    // JSON round-trip stores only a 256-hex-char (`128 B`) compact seed, not expanded lattice matrices.
    let mut json_val = serde_json::to_value(&key).expect("to json value");
    let seed_hex = json_val["delegatee_seed"]
        .as_str()
        .expect("hex seed string")
        .to_owned();
    assert_eq!(seed_hex.len(), HYBRID_DELEGATEE_SEED_BYTES * 2);
    let from_json: HybridDelegateeKey =
        serde_json::from_value(json_val.clone()).expect("from json");
    assert_eq!(from_json, key);

    // Postcard binary round-trip on both `HybridDelegateeKey` and `HybridDelegation`.
    let key_bin = rings_codec::serialize(&key).expect("postcard key");
    assert_eq!(
        rings_codec::deserialize::<HybridDelegateeKey>(&key_bin).expect("postcard key decode"),
        key
    );
    let del = key.delegation();
    let del_bin = rings_codec::serialize(&del).expect("postcard delegation");
    assert_eq!(
        rings_codec::deserialize::<HybridDelegation>(&del_bin).expect("postcard delegation decode"),
        del
    );

    // Tampering with the ML-KEM portion of the 128 B seed (`byte 80`) MUST fail deserialization!
    let mut raw_seed = hex::decode(&seed_hex).expect("decode seed hex");
    raw_seed[80] ^= 0x01;
    json_val["delegatee_seed"] = serde_json::Value::String(hex::encode(raw_seed));
    assert!(serde_json::from_value::<HybridDelegateeKey>(json_val).is_err());

    // Tampering with `delegatee_did` inside serialized `HybridDelegation` MUST fail `TryFrom`!
    let mut del_json = serde_json::to_value(&del).expect("del json");
    del_json["delegatee_did"] = serde_json::Value::String(
        SecretKey::random_with_rng(&mut rng)
            .address()
            .into_did_string(),
    );
    assert!(serde_json::from_value::<HybridDelegation>(del_json).is_err());

    // Tightness (`F2` + `M2` + `M3`):
    // 1. Reusing the signing `secp256k1` curve point in `delegatee_kem_pubkey` MUST fail `HybridDelegation::new`.
    let reused_kem_pk = Secp256k1MlKem768PublicKey::new(
        del.delegatee_signing_pubkey().secp256k1(),
        del.delegatee_kem_pubkey().ml_kem_768().clone(),
    )
    .expect("valid kem pk components");
    assert!(matches!(
        HybridDelegation::new(
            del.delegatee_signing_pubkey().clone(),
            reused_kem_pk,
            del.delegator().clone(),
            del.ttl_ms(),
            1_700_000_000_000,
            vec![0u8; 2420],
        ),
        Err(Error::InvalidPublicKey)
    ));

    // 2. Wrong-length `delegator_signature` MUST fail `HybridDelegation::new` and deserialization (`M2`).
    assert!(matches!(
        HybridDelegation::new(
            del.delegatee_signing_pubkey().clone(),
            del.delegatee_kem_pubkey().clone(),
            del.delegator().clone(),
            del.ttl_ms(),
            1_700_000_000_000,
            vec![0u8; 64],
        ),
        Err(Error::VerifySignatureFailed)
    ));

    // 3. Malformed delegator strings MUST fail `unsigned_proof()` closed rather than emitting `Did::default()` (`M3`).
    let bad_builder = HybridDelegationBuilder::new_with_rng(
        "not-a-valid-key".into(),
        "unknown-alg".into(),
        &mut rng,
    )
    .expect("builder init");
    assert!(bad_builder.unsigned_proof().is_err());

    // Validity window & `DelegatorAuthorization::Established` vs `Verify`.
    let msg = b"window test";
    let sig = key.sign_with_rng(msg, &mut rng).expect("sign");
    let too_early = FIXED_EPOCH_MS - TS_OFFSET_TOLERANCE_MS - 1;
    assert!(matches!(
        del.verify_at(msg, sig.as_slice(), too_early),
        Err(Error::DelegationNotYetValid)
    ));
    let expired = del.expires_at_ms() + 1;
    assert!(matches!(
        del.verify_at(msg, sig.as_slice(), expired),
        Err(Error::DelegationExpired)
    ));
    assert!(del
        .verify_under(
            msg,
            sig.as_slice(),
            FIXED_EPOCH_MS,
            DelegatorAuthorization::Established
        )
        .is_ok());
}

/// Helper converting a [`crate::ecc::PublicKeyAddress`] into its canonical [`crate::dht::Did`] string.
trait AddressDidString {
    /// Convert this address into a `Did` string.
    fn into_did_string(self) -> String;
}

impl AddressDidString for crate::ecc::PublicKeyAddress {
    fn into_did_string(self) -> String {
        crate::dht::Did::from(self).to_string()
    }
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
#[test]
fn hybrid_delegatee_and_kem_are_bit_identical_under_simulation_runtime_replay() {
    use crate::simulation::ProtectionProfile;
    use crate::simulation::SimulationRuntimeGuard;

    let run_once = || {
        let _guard =
            SimulationRuntimeGuard::enter(2026, FIXED_EPOCH_MS, ProtectionProfile::ALL_ENABLED)
                .expect("enter simulation runtime");
        let root = SigningSecretKey::random_ml_dsa_44();
        let delegatee =
            HybridDelegateeKey::new_with_signing_key(&root).expect("deterministic mint");
        let sig = delegatee.sign(b"sim-replay").expect("deterministic sign");
        let (ct, ss) = delegatee
            .kem_public_key()
            .encapsulate(b"sim-kem")
            .expect("deterministic encapsulate");
        (delegatee.dump().expect("dump"), sig, ct.to_bytes(), *ss)
    };

    assert_eq!(run_once(), run_once());
}
