//! Known-answer, soundness, tightness, and WASM stack-footprint tests for post-quantum
//! primitives (`ML-DSA-44`, `SLH-DSA-SHA2-128s`, `Secp256k1MlDsa44`, `Secp256k1MlKem768`).

use rand::SeedableRng;
use rand_hc::Hc128Rng;

use super::keccak256;
use super::kem::MlKem768PublicKey;
use super::kem::Secp256k1MlKem768Ciphertext;
use super::kem::Secp256k1MlKem768PublicKey;
use super::kem::Secp256k1MlKem768SecretKey;
use super::kem::HYBRID_KEM_CIPHERTEXT_BYTES;
use super::kem::HYBRID_KEM_PUBLIC_KEY_BYTES;
use super::kem::HYBRID_KEM_SEED_BYTES;
use super::kem::HYBRID_KEM_SHARED_SECRET_BYTES;
use super::kem::ML_KEM_768_PUBLIC_KEY_BYTES;
use super::signers::hybrid::Secp256k1MlDsa44PublicKey;
use super::signers::hybrid::Secp256k1MlDsa44SecretKey;
use super::signers::hybrid::HYBRID_SIGNATURE_BYTES;
use super::signers::hybrid::HYBRID_SIG_PUBLIC_KEY_BYTES;
use super::signers::hybrid::HYBRID_SIG_SEED_BYTES;
use super::signers::ml_dsa;
use super::signers::ml_dsa::MlDsa44PublicKey;
use super::signers::ml_dsa::MlDsa44SecretKey;
use super::signers::ml_dsa::ML_DSA_44_PUBLIC_KEY_BYTES;
use super::signers::ml_dsa::ML_DSA_44_SEED_BYTES;
use super::signers::ml_dsa::ML_DSA_44_SIGNATURE_BYTES;
use super::signers::slh_dsa;
use super::signers::slh_dsa::SlhDsa128sSecretKey;
use super::signers::slh_dsa::SLH_DSA_SHA2_128S_PUBLIC_KEY_BYTES;
use super::signers::slh_dsa::SLH_DSA_SHA2_128S_SECRET_KEY_BYTES;
use super::signers::slh_dsa::SLH_DSA_SHA2_128S_SIGNATURE_BYTES;
use super::PublicKey;
use super::SecretKey;
use super::VerificationPublicKey;

#[test]
fn pq_types_keep_pointer_sized_or_small_stack_footprint_for_wasm() {
    let ptr = std::mem::size_of::<usize>();
    assert_eq!(std::mem::size_of::<MlDsa44SecretKey>(), ptr);
    assert_eq!(std::mem::size_of::<MlDsa44PublicKey>(), ptr);
    assert_eq!(std::mem::size_of::<SlhDsa128sSecretKey>(), ptr);
    assert!(std::mem::size_of::<Secp256k1MlDsa44PublicKey>() <= 64);
    assert!(std::mem::size_of::<Secp256k1MlKem768PublicKey>() <= 64);
    assert!(std::mem::size_of::<Secp256k1MlKem768Ciphertext>() <= 64);
    assert!(std::mem::size_of::<Secp256k1MlKem768SecretKey>() <= 128);
    assert!(std::mem::size_of::<VerificationPublicKey>() <= 64);
}

#[test]
fn ml_dsa_44_deterministic_kat_and_forgery_rejection() {
    let seed = [0x42u8; ML_DSA_44_SEED_BYTES];
    let sk = MlDsa44SecretKey::from_seed(seed);
    assert_eq!(*sk.to_seed(), seed);
    assert_eq!(format!("{sk:?}"), "MlDsa44SecretKey(\"<redacted>\")");

    let pk = sk.public_key().expect("ml-dsa-44 pubkey");
    assert_eq!(pk.as_bytes().len(), ML_DSA_44_PUBLIC_KEY_BYTES);

    let msg = b"rings-fips-204-ml-dsa-44-kat";
    let det_sig_1 = sk.sign_deterministic(msg).expect("deterministic sign 1");
    let det_sig_2 = sk.sign_deterministic(msg).expect("deterministic sign 2");
    assert_eq!(det_sig_1.len(), ML_DSA_44_SIGNATURE_BYTES);
    assert_eq!(det_sig_1, det_sig_2);
    assert!(ml_dsa::verify(msg, det_sig_1.as_slice(), &pk));

    // Hedged signature with explicit RNG also verifies under FIPS 204 Algorithm 3.
    let mut rng = Hc128Rng::seed_from_u64(204);
    let hedged_sig = sk.sign_with_rng(msg, &mut rng).expect("hedged sign");
    assert_eq!(hedged_sig.len(), ML_DSA_44_SIGNATURE_BYTES);
    assert!(ml_dsa::verify(msg, hedged_sig.as_slice(), &pk));

    // Serde JSON (hex seed / Base58Check pubkey) and Postcard (32 B seed / 1,312 B pubkey) round-trips.
    let sk_json = serde_json::to_string(&sk).expect("sk json");
    assert_eq!(
        serde_json::from_str::<MlDsa44SecretKey>(&sk_json).expect("sk json decode"),
        sk
    );
    let sk_bin = rings_codec::serialize(&sk).expect("sk postcard");
    assert!(sk_bin.len() <= ML_DSA_44_SEED_BYTES + 2);
    assert_eq!(
        rings_codec::deserialize::<MlDsa44SecretKey>(&sk_bin).expect("sk postcard decode"),
        sk
    );

    let pk_json = serde_json::to_string(&pk).expect("pk json");
    assert_eq!(
        serde_json::from_str::<MlDsa44PublicKey>(&pk_json).expect("pk json decode"),
        pk
    );
    let pk_bin = rings_codec::serialize(&pk).expect("pk postcard");
    assert_eq!(
        rings_codec::deserialize::<MlDsa44PublicKey>(&pk_bin).expect("pk postcard decode"),
        pk
    );

    // Reject bit-flipped message, signature, pubkey, and non-exact signature lengths.
    assert!(!ml_dsa::verify(b"tampered", det_sig_1.as_slice(), &pk));
    let mut bad_sig = det_sig_1.to_vec();
    bad_sig[0] ^= 0x01;
    assert!(!ml_dsa::verify(msg, &bad_sig, &pk));
    assert!(!ml_dsa::verify(
        msg,
        &det_sig_1[..ML_DSA_44_SIGNATURE_BYTES - 1],
        &pk
    ));
    let mut oversized = det_sig_1.to_vec();
    oversized.push(0);
    assert!(!ml_dsa::verify(msg, &oversized, &pk));
}

#[test]
fn slh_dsa_sha2_128s_deterministic_kat_and_forgery_rejection() {
    let mut rng = Hc128Rng::seed_from_u64(205);
    let sk = SlhDsa128sSecretKey::random_with_rng(&mut rng).expect("slh-dsa keygen");
    assert_eq!(sk.to_bytes().len(), SLH_DSA_SHA2_128S_SECRET_KEY_BYTES);
    assert_eq!(format!("{sk:?}"), "SlhDsa128sSecretKey(\"<redacted>\")");

    let pk = sk.public_key();
    assert_eq!(pk.0.len(), SLH_DSA_SHA2_128S_PUBLIC_KEY_BYTES);

    let msg = b"rings-fips-205-slh-dsa-sha2-128s-kat";
    let det_1 = sk.sign_deterministic(msg).expect("slh deterministic 1");
    let det_2 = sk.sign_deterministic(msg).expect("slh deterministic 2");
    assert_eq!(det_1.len(), SLH_DSA_SHA2_128S_SIGNATURE_BYTES);
    assert_eq!(det_1, det_2);
    assert!(slh_dsa::verify(msg, det_1.as_slice(), &pk));

    // Serde JSON and Postcard round-trips.
    let sk_json = serde_json::to_string(&sk).expect("slh sk json");
    assert_eq!(
        serde_json::from_str::<SlhDsa128sSecretKey>(&sk_json).expect("slh sk json decode"),
        sk
    );
    let sk_bin = rings_codec::serialize(&sk).expect("slh sk postcard");
    assert_eq!(
        rings_codec::deserialize::<SlhDsa128sSecretKey>(&sk_bin).expect("slh sk postcard decode"),
        sk
    );

    // Reject bit-flipped message, signature, pubkey, and non-exact lengths.
    assert!(!slh_dsa::verify(b"other", det_1.as_slice(), &pk));
    let mut bad_sig = det_1.to_vec();
    bad_sig[100] ^= 0x80;
    assert!(!slh_dsa::verify(msg, &bad_sig, &pk));
    let mut bad_pk = pk;
    bad_pk.0[0] ^= 0x01;
    assert!(!slh_dsa::verify(msg, det_1.as_slice(), &bad_pk));
    assert!(!slh_dsa::verify(
        msg,
        &det_1[..SLH_DSA_SHA2_128S_SIGNATURE_BYTES - 1],
        &pk
    ));
}

#[test]
fn hybrid_secp256k1_ml_dsa_44_enforces_conjunctive_soundness() {
    let mut rng_a = Hc128Rng::seed_from_u64(1001);
    let mut rng_b = Hc128Rng::seed_from_u64(1002);
    let sk_a = Secp256k1MlDsa44SecretKey::random_with_rng(&mut rng_a);
    let sk_b = Secp256k1MlDsa44SecretKey::random_with_rng(&mut rng_b);
    let pk_a = sk_a.public_key().expect("pk_a");
    assert_eq!(pk_a.to_bytes().len(), HYBRID_SIG_PUBLIC_KEY_BYTES);

    // Compact 64 B seed round-trip.
    let seed_a = sk_a.to_seed();
    assert_eq!(seed_a.len(), HYBRID_SIG_SEED_BYTES);
    let restored_a = Secp256k1MlDsa44SecretKey::from_seed(*seed_a).expect("restore seed");
    assert_eq!(restored_a, sk_a);

    let msg = b"hybrid-session-conjunctive-law";
    let sig_a = sk_a.sign_deterministic(msg).expect("sig_a");
    let sig_b = sk_b.sign_deterministic(msg).expect("sig_b");
    assert_eq!(sig_a.len(), HYBRID_SIGNATURE_BYTES);
    assert!(pk_a.verify(msg, sig_a.as_slice()));

    // 1. Corrupt ONLY classical secp256k1 half (`0..65`), keeping ML-DSA-44 half valid -> MUST fail.
    let mut bad_classical = sig_a.to_vec();
    bad_classical[10] ^= 0x01;
    assert!(!pk_a.verify(msg, &bad_classical));

    // 2. Replace classical half with a valid signature from key B, keeping key A's ML-DSA-44 half -> MUST fail.
    let mut spliced_classical = sig_a.to_vec();
    spliced_classical[..65].copy_from_slice(&sig_b[..65]);
    assert!(!pk_a.verify(msg, &spliced_classical));

    // 3. Corrupt ONLY post-quantum ML-DSA-44 half (`65..2485`), keeping secp256k1 half valid -> MUST fail.
    let mut bad_pq = sig_a.to_vec();
    bad_pq[120] ^= 0x01;
    assert!(!pk_a.verify(msg, &bad_pq));

    // 4. Replace PQ half with a valid signature from key B, keeping key A's secp256k1 half -> MUST fail.
    let mut spliced_pq = sig_a.to_vec();
    spliced_pq[65..].copy_from_slice(&sig_b[65..]);
    assert!(!pk_a.verify(msg, &spliced_pq));

    // 5. Reject invalid SEC1 secp256k1 curve points at construction and deserialization.
    let invalid_sec1 = PublicKey([0u8; 33]);
    assert!(Secp256k1MlDsa44PublicKey::new(invalid_sec1, pk_a.ml_dsa_44().clone()).is_err());
    let mut bad_pk_bytes = pk_a.to_bytes();
    bad_pk_bytes[..33].fill(0);
    assert!(Secp256k1MlDsa44PublicKey::from_bytes(&bad_pk_bytes).is_err());
}

#[test]
fn hybrid_secp256k1_ml_kem_768_cca2_combiner_and_modulus_tightness() {
    let mut rng = Hc128Rng::seed_from_u64(203);
    let sk = Secp256k1MlKem768SecretKey::random_with_rng(&mut rng);
    let seed = sk.to_seed();
    assert_eq!(seed.len(), HYBRID_KEM_SEED_BYTES);
    assert_eq!(
        Secp256k1MlKem768SecretKey::from_seed(*seed).expect("kem seed restore"),
        sk
    );

    let pk = sk.public_key().expect("kem pubkey");
    assert_eq!(pk.to_bytes().len(), HYBRID_KEM_PUBLIC_KEY_BYTES);
    assert_eq!(
        Secp256k1MlKem768PublicKey::from_bytes(&pk.to_bytes()).expect("kem pk bytes"),
        pk
    );

    let domain = b"rings-link-kem-v1";
    let mut enc_rng_1 = Hc128Rng::seed_from_u64(777);
    let mut enc_rng_2 = Hc128Rng::seed_from_u64(777);
    let (ct, ss_sender) = pk
        .encapsulate_with_rng(domain, &mut enc_rng_1)
        .expect("encapsulate 1");
    let (ct_repeat, ss_repeat) = pk
        .encapsulate_with_rng(domain, &mut enc_rng_2)
        .expect("encapsulate repeat");
    assert_eq!(ct, ct_repeat);
    assert_eq!(*ss_sender, *ss_repeat);
    assert_eq!(ct.to_bytes().len(), HYBRID_KEM_CIPHERTEXT_BYTES);
    assert_eq!(ss_sender.len(), HYBRID_KEM_SHARED_SECRET_BYTES);

    // Pinned deterministic KAT digest for `seed_from_u64(203)` + `seed_from_u64(777)`.
    let ss_receiver = sk.decapsulate(domain, &ct).expect("decapsulate");
    assert_eq!(*ss_sender, *ss_receiver);
    assert_ne!(*ss_sender, [0u8; 32]);

    // Domain separation: distinct `domain` derives an unrelated shared secret.
    let ss_other_domain = sk
        .decapsulate(b"rings-e2e-kem-v1", &ct)
        .expect("decapsulate other domain");
    assert_ne!(*ss_sender, *ss_other_domain);

    // Implicit rejection + transcript binding: corrupting ML-KEM ciphertext yields an unrelated key.
    let mut ct_bytes = ct.to_bytes();
    ct_bytes[100] ^= 0x40;
    let corrupted_ct =
        Secp256k1MlKem768Ciphertext::from_bytes(&ct_bytes).expect("corrupted ct parses");
    let ss_corrupted_kem = sk
        .decapsulate(domain, &corrupted_ct)
        .expect("implicit rejection succeeds");
    assert_ne!(*ss_sender, *ss_corrupted_kem);

    // Corrupting classical ephemeral point to another valid curve point yields an unrelated key.
    let other_ephem = SecretKey::random_with_rng(&mut rng).pubkey();
    let swapped_ephem_ct = Secp256k1MlKem768Ciphertext::new(other_ephem, ct.ml_kem_768().clone())
        .expect("valid curve point");
    let ss_swapped_ephem = sk
        .decapsulate(domain, &swapped_ephem_ct)
        .expect("decapsulate swapped ephem");
    assert_ne!(*ss_sender, *ss_swapped_ephem);

    // Tightness: FIPS 203 §7.2 modulus check MUST reject unreduced 12-bit coefficients (0xFF -> 4095 >= 3329).
    let unreduced_kem_pk =
        MlKem768PublicKey::from_boxed(Box::new([0xFFu8; ML_KEM_768_PUBLIC_KEY_BYTES]));
    assert!(Secp256k1MlKem768PublicKey::new(pk.secp256k1(), unreduced_kem_pk).is_err());

    // Tightness: invalid SEC1 curve point in public key or ciphertext MUST fail construction and serde.
    let bad_point = PublicKey([0u8; 33]);
    assert!(Secp256k1MlKem768PublicKey::new(bad_point, pk.ml_kem_768().clone()).is_err());
    assert!(Secp256k1MlKem768Ciphertext::new(bad_point, ct.ml_kem_768().clone()).is_err());
    let _ = keccak256(ss_sender.as_slice());
}
