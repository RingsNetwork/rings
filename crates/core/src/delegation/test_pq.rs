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
        SigningSecretKey::try_secp256r1(k256).expect("p256 key"),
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
        // Key-separation law: signing and KEM `secp256k1` curve points MUST differ.
        let kem_pk = key.kem_public_key().expect("kem pk");
        assert_ne!(key.signing_public_key().secp256k1(), kem_pk.secp256k1());
        key.verify_at(FIXED_EPOCH_MS).expect("key verifies");

        let msg = b"hybrid session signed payload";
        let sig = key.sign_with_rng(msg, &mut rng).expect("hybrid sign");
        key.delegation_ref()
            .verify_at(msg, sig.as_slice(), FIXED_EPOCH_MS)
            .expect("delegation verifies hybrid session signature");

        // KEM encapsulation to `kem_pk` decapsulates via `HybridDelegateeKey`.
        let domain = b"rings-session-kem";
        let (ct, ss_enc) = kem_pk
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
        assert!(proof.starts_with("rings-delegation-v2\n"));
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

    // Tightness laws:
    // 1. Wrong-length `delegator_signature` MUST fail `HybridDelegation::new` and deserialization.
    assert!(matches!(
        HybridDelegation::new(
            del.delegatee_signing_pubkey().clone(),
            del.delegatee_kem_digest(),
            del.delegator().clone(),
            del.ttl_ms(),
            1_700_000_000_000,
            vec![0u8; 64],
        ),
        Err(Error::Crypto(
            rings_crypto::error::CryptoError::VerifySignatureFailed
        ))
    ));

    // 3. Malformed delegator strings MUST fail `unsigned_proof()` closed rather than emitting `Did::default()`.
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
            .expect("kem pk")
            .encapsulate(b"sim-kem")
            .expect("deterministic encapsulate");
        (delegatee.dump().expect("dump"), sig, ct.to_bytes(), *ss)
    };

    assert_eq!(run_once(), run_once());
}

#[test]
fn delegatee_key_binds_independent_kem_seed_to_delegation_and_round_trips() {
    use super::DelegateeKey;
    use crate::crypto::hybrid::kem::Secp256k1MlKem768Ciphertext;
    use crate::crypto::hybrid::kem::Secp256k1MlKem768PublicKey;

    let mut rng = Hc128Rng::seed_from_u64(1402);
    let root = SecretKey::random_with_rng(&mut rng);
    let first = DelegateeKey::new_with_seckey_at(&root, 600_000, FIXED_EPOCH_MS).expect("first");
    let mut bad_seed = *first.to_seed();
    bad_seed[80] ^= 0x01;

    // Swapping the ML-KEM-768 portion of the 128 B seed under an existing Delegation MUST fail `DelegateeKemDigestMismatch` (#1402).
    assert!(matches!(
        DelegateeKey::try_from_seed_and_delegation(bad_seed, first.delegation()),
        Err(crate::error::Error::DelegateeKemDigestMismatch)
    ));

    let pk1 = first.kem_public_key().expect("pk1");
    assert_eq!(
        pk1.commitment_digest(),
        first.delegation().delegatee_kem_digest()
    );

    // Base58Check and hex round-trip on `Secp256k1MlKem768PublicKey` and `Ciphertext`.
    let b58_pk = pk1.to_base58_check().expect("b58 pk");
    assert_eq!(
        Secp256k1MlKem768PublicKey::from_encoded_str(&b58_pk).expect("decode b58 pk"),
        pk1
    );
    let hex_pk = format!("0x{}", hex::encode(pk1.to_bytes()));
    assert_eq!(
        Secp256k1MlKem768PublicKey::from_encoded_str(&hex_pk).expect("decode hex pk"),
        pk1
    );

    let (ct, ss) = pk1
        .encapsulate_with_rng(b"e2e-kem-domain", &mut rng)
        .expect("encapsulate");
    let b58_ct = ct.to_base58_check().expect("b58 ct");
    assert_eq!(
        Secp256k1MlKem768Ciphertext::from_encoded_str(&b58_ct).expect("decode b58 ct"),
        ct
    );

    // `dump()` / `FromStr` preserves the exact ML-KEM-768 seed so historical ciphertexts open.
    let dumped = first.dump().expect("dump");
    let restored = DelegateeKey::from_str(&dumped).expect("restore");
    assert_eq!(restored, first);
    let ss_dec = restored
        .decapsulate_kem(b"e2e-kem-domain", &ct)
        .expect("decapsulate");
    assert_eq!(*ss, *ss_dec);
}

#[test]
fn compute_delegatee_did_commits_to_full_hybrid_signing_and_kem_keys() {
    use super::pq::compute_delegatee_did;
    use crate::crypto::hybrid::sig::Secp256k1MlDsa44PublicKey;
    use crate::crypto::lattice::ml_dsa::MlDsa44SecretKey;
    use crate::dht::Did;

    let mut rng = Hc128Rng::seed_from_u64(1411);
    let shared_k256_pk = SecretKey::random_with_rng(&mut rng).pubkey();
    let mldsa_pk_a = MlDsa44SecretKey::random_with_rng(&mut rng)
        .public_key()
        .expect("mldsa_pk_a");
    let mldsa_pk_b = MlDsa44SecretKey::random_with_rng(&mut rng)
        .public_key()
        .expect("mldsa_pk_b");

    let hybrid_pk_a =
        Secp256k1MlDsa44PublicKey::new(shared_k256_pk, mldsa_pk_a).expect("hybrid_pk_a");
    let hybrid_pk_b =
        Secp256k1MlDsa44PublicKey::new(shared_k256_pk, mldsa_pk_b).expect("hybrid_pk_b");

    let kem_digest_a = [0xAAu8; 32];
    let kem_digest_b = [0xBBu8; 32];

    let did_a_a = compute_delegatee_did(&hybrid_pk_a, &kem_digest_a);
    let did_b_a = compute_delegatee_did(&hybrid_pk_b, &kem_digest_a);
    let did_a_b = compute_delegatee_did(&hybrid_pk_a, &kem_digest_b);

    // Must not collapse to the classical secp256k1 address alone.
    assert_ne!(did_a_a, Did::from(shared_k256_pk.address()));
    // Same secp256k1 key + different ML-DSA-44 key => different delegatee DID.
    assert_ne!(did_a_a, did_b_a);
    // Same secp256k1 + ML-DSA-44 key + different KEM digest => different delegatee DID.
    assert_ne!(did_a_a, did_a_b);
    // Deterministic for identical inputs.
    assert_eq!(did_a_a, compute_delegatee_did(&hybrid_pk_a, &kem_digest_a));
}
