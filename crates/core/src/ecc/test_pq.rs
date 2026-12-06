//! Known-answer, soundness, tightness, and WASM stack-footprint tests for post-quantum
//! primitives (`ML-DSA-44`, `SLH-DSA-SHA2-128s`, `Secp256k1MlDsa44`, `Secp256k1MlKem768`).

use rand::SeedableRng;
use rand_hc::Hc128Rng;
use sha2::Digest;
use sha2::Sha256;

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
use super::kem::ML_KEM_768_SEED_BYTES;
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
use super::signers::slh_dsa::SLH_DSA_SHA2_128S_SEED_PART_BYTES;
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
fn ml_dsa_44_ietf_fips_204_kat_and_forgery_rejection() {
    // Official IETF LAMPS RFC 9881 / FIPS 204 ML-DSA-44 seed `0x00..=0x1f` (`ML-DSA-44-seed.priv`
    // -> `ML-DSA-44.pub`).
    let kat_seed: [u8; ML_DSA_44_SEED_BYTES] =
        core::array::from_fn(|idx| u8::try_from(idx).expect("0..32 fits in u8"));
    let sk = MlDsa44SecretKey::from_seed(&kat_seed);
    assert_eq!(*sk.to_seed(), kat_seed);
    assert_eq!(format!("{sk:?}"), "MlDsa44SecretKey(\"<redacted>\")");

    let pk = sk.public_key().expect("ml-dsa-44 pubkey");
    assert_eq!(pk.as_bytes().len(), ML_DSA_44_PUBLIC_KEY_BYTES);
    assert_eq!(
        hex::encode(&pk.as_bytes()[..32]),
        "d7b2b47254aae0db45e7930d4a98d2c97d8f1397d1789dafa17024b316e9bec9"
    );
    assert_eq!(
        hex::encode(&pk.as_bytes()[ML_DSA_44_PUBLIC_KEY_BYTES - 32..]),
        "2202766151f16a965f9f81ece76cc070b55869e4db9784cf05c830b3242c8312"
    );
    assert_eq!(
        hex::encode(Sha256::digest(pk.as_bytes())),
        "9f107644c1084526af3bc8098680b05499a2325a644e388fb4f970e058d19d46"
    );

    let msg = b"rings-fips-204-ml-dsa-44-kat";
    let det_sig_1 = sk.sign_deterministic(msg).expect("deterministic sign 1");
    let det_sig_2 = sk.sign_deterministic(msg).expect("deterministic sign 2");
    assert_eq!(det_sig_1.len(), ML_DSA_44_SIGNATURE_BYTES);
    assert_eq!(det_sig_1, det_sig_2);
    assert!(ml_dsa::verify(msg, det_sig_1.as_slice(), &pk));
    assert_eq!(
        hex::encode(Sha256::digest(det_sig_1.as_slice())),
        "3609af4743e3a2981fd3e160788f14b4f0450232b0f7764a8029efde6cb6b6bc"
    );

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
fn slh_dsa_sha2_128s_nist_fips_205_kat_and_forgery_rejection() {
    // Official NIST PQC `count = 0` / FIPS 205 SLH-DSA-SHA2-128s seed vector.
    let sk_seed: [u8; SLH_DSA_SHA2_128S_SEED_PART_BYTES] =
        hex::decode("7c9935a0b07694aa0c6d10e4db6b1add")
            .expect("sk_seed hex")
            .try_into()
            .expect("16 B");
    let sk_prf: [u8; SLH_DSA_SHA2_128S_SEED_PART_BYTES] =
        hex::decode("2fd81a25ccb148032dcd739936737f2d")
            .expect("sk_prf hex")
            .try_into()
            .expect("16 B");
    let pk_seed: [u8; SLH_DSA_SHA2_128S_SEED_PART_BYTES] =
        hex::decode("b505d7cfad1b497499323c8686325e47")
            .expect("pk_seed hex")
            .try_into()
            .expect("16 B");
    let sk = SlhDsa128sSecretKey::from_seeds(&sk_seed, &sk_prf, &pk_seed);
    assert_eq!(sk.to_bytes().len(), SLH_DSA_SHA2_128S_SECRET_KEY_BYTES);
    assert_eq!(format!("{sk:?}"), "SlhDsa128sSecretKey(\"<redacted>\")");

    let pk = sk.public_key();
    assert_eq!(pk.0.len(), SLH_DSA_SHA2_128S_PUBLIC_KEY_BYTES);
    assert_eq!(
        hex::encode(pk.0),
        "b505d7cfad1b497499323c8686325e476d2e5993d919b7f288cc823133046cf9"
    );

    // Corrupted `PK.root` in 64-byte secret key MUST fail `from_bytes`.
    let mut bad_sk_raw = *sk.to_bytes();
    bad_sk_raw[SLH_DSA_SHA2_128S_SECRET_KEY_BYTES - 1] ^= 0x01;
    assert!(SlhDsa128sSecretKey::from_bytes(&bad_sk_raw).is_err());

    let msg = hex::decode("d81c4d8d734fcbfbeade3d3f8a039faa2a2c9957e835ad55b22e75bf57bb556ac8")
        .expect("nist kat msg");
    let det_1 = sk.sign_deterministic(&msg).expect("slh deterministic 1");
    let det_2 = sk.sign_deterministic(&msg).expect("slh deterministic 2");
    assert_eq!(det_1.len(), SLH_DSA_SHA2_128S_SIGNATURE_BYTES);
    assert_eq!(det_1, det_2);
    assert!(slh_dsa::verify(&msg, det_1.as_slice(), &pk));
    assert_eq!(
        hex::encode(Sha256::digest(det_1.as_slice())),
        "b5f8b14cae1b5e7e9fe34b8b6302a954be92742cca9258966d334d0d98a42ecc"
    );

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
    assert!(!slh_dsa::verify(&msg, &bad_sig, &pk));
    let mut bad_pk = pk;
    bad_pk.0[0] ^= 0x01;
    assert!(!slh_dsa::verify(&msg, det_1.as_slice(), &bad_pk));
    assert!(!slh_dsa::verify(
        &msg,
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
    let restored_a = Secp256k1MlDsa44SecretKey::from_seed(&seed_a).expect("restore seed");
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
fn hybrid_secp256k1_ml_dsa_44_rejects_component_rewrapping_and_standalone_lifting() {
    let mut rng_victim = Hc128Rng::seed_from_u64(2001);
    let mut rng_attacker = Hc128Rng::seed_from_u64(2002);
    let victim_sk = Secp256k1MlDsa44SecretKey::random_with_rng(&mut rng_victim);
    let attacker_sk = Secp256k1MlDsa44SecretKey::random_with_rng(&mut rng_attacker);
    let victim_pk = victim_sk.public_key().expect("victim_pk");
    let attacker_pk = attacker_sk.public_key().expect("attacker_pk");

    let msg = b"bound-composite-hybrid-signature-test";
    let victim_sig = victim_sk.sign_deterministic(msg).expect("victim_sig");
    assert!(victim_pk.verify(msg, victim_sig.as_slice()));

    // 1. Re-wrapping victim's ECDSA half under `(victim_k256, attacker_mldsa)` MUST fail
    //    because the ECDSA half commits to `H(victim_k256 ‖ victim_mldsa)`, not `attacker_mldsa`.
    let rewrapped_pk_ecdsa =
        Secp256k1MlDsa44PublicKey::new(victim_pk.secp256k1(), attacker_pk.ml_dsa_44().clone())
            .expect("composite pk with victim k256 + attacker mldsa");
    let attacker_sig = attacker_sk.sign_deterministic(msg).expect("attacker_sig");
    let mut rewrapped_ecdsa_sig = Vec::with_capacity(HYBRID_SIGNATURE_BYTES);
    rewrapped_ecdsa_sig.extend_from_slice(&victim_sig[..65]);
    rewrapped_ecdsa_sig.extend_from_slice(&attacker_sig[65..]);
    assert!(!rewrapped_pk_ecdsa.verify(msg, &rewrapped_ecdsa_sig));

    // Even if the attacker signs with a key constructed from `(victim_k256_pk, attacker_mldsa_sk)`
    // by forging the ML-DSA half over the exact composite transcript, the victim's ECDSA half
    // still commits to `victim_mldsa`, so verification MUST fail.
    let mut attacker_rewrap_standalone = Vec::with_capacity(HYBRID_SIGNATURE_BYTES);
    attacker_rewrap_standalone.extend_from_slice(&victim_sig[..65]);
    let standalone_mldsa = attacker_sk
        .ml_dsa_44()
        .sign_deterministic(msg)
        .expect("standalone mldsa");
    attacker_rewrap_standalone.extend_from_slice(standalone_mldsa.as_slice());
    assert!(!rewrapped_pk_ecdsa.verify(msg, &attacker_rewrap_standalone));

    // 2. Symmetric case: re-wrapping victim's ML-DSA half under `(attacker_k256, victim_mldsa)`
    //    MUST fail because the ML-DSA half commits to `H(victim_k256 ‖ victim_mldsa)`.
    let rewrapped_pk_mldsa =
        Secp256k1MlDsa44PublicKey::new(attacker_pk.secp256k1(), victim_pk.ml_dsa_44().clone())
            .expect("composite pk with attacker k256 + victim mldsa");
    let mut rewrapped_mldsa_sig = Vec::with_capacity(HYBRID_SIGNATURE_BYTES);
    rewrapped_mldsa_sig.extend_from_slice(&attacker_sig[..65]);
    rewrapped_mldsa_sig.extend_from_slice(&victim_sig[65..]);
    assert!(!rewrapped_pk_mldsa.verify(msg, &rewrapped_mldsa_sig));

    // 3. Standalone component signatures over raw `msg` CANNOT be lifted into a hybrid signature
    //    because both halves require `HYBRID_SIG_DOMAIN ‖ H(pk_hybrid) ‖ msg` and ML-DSA requires
    //    the non-empty hybrid context string.
    let standalone_k256 =
        crate::ecc::signers::secp256k1::sign_raw(victim_sk.secp256k1(), msg).expect("k256 raw");
    let victim_standalone_mldsa = victim_sk
        .ml_dsa_44()
        .sign_deterministic(msg)
        .expect("victim standalone mldsa");
    let mut lifted = Vec::with_capacity(HYBRID_SIGNATURE_BYTES);
    lifted.extend_from_slice(&standalone_k256);
    lifted.extend_from_slice(victim_standalone_mldsa.as_slice());
    assert!(!victim_pk.verify(msg, &lifted));
}

#[test]
fn hybrid_secp256k1_ml_kem_768_ietf_fips_203_kat_and_modulus_tightness() {
    // Official IETF LAMPS / FIPS 203 ML-KEM-768 seed `0x00..=0x3f` (`ML-KEM-768-seed.priv`
    // -> `ML-KEM-768.pub`).
    let kat_kem_seed: [u8; ML_KEM_768_SEED_BYTES] =
        core::array::from_fn(|idx| u8::try_from(idx).expect("0..64 fits in u8"));
    let k256_kat = SecretKey::from_bytes([0x11u8; 32]).expect("valid k256 scalar");
    let kat_sk =
        Secp256k1MlKem768SecretKey::from_parts(k256_kat, &kat_kem_seed).expect("kat kem sk");
    let kat_ek_bytes = kat_sk.public_key_ref().ml_kem_768().as_bytes();
    assert_eq!(
        hex::encode(&kat_ek_bytes[..32]),
        "298aa10d423c8dda069d02bc59e6cdf03a096b8b3da4cab9b80ca4a14907672c"
    );
    assert_eq!(
        hex::encode(&kat_ek_bytes[ML_KEM_768_PUBLIC_KEY_BYTES - 32..]),
        "5e43481c3eeb397eb192505229b67a201ea893c3e2cb32da8bc342fa4dea0578"
    );
    assert_eq!(
        hex::encode(Sha256::digest(kat_ek_bytes)),
        "0b7934c83125c788995e2ba6bd761e33046b3e40571be53e023309a29f398cc9"
    );

    let mut rng = Hc128Rng::seed_from_u64(203);
    let sk = Secp256k1MlKem768SecretKey::random_with_rng(&mut rng).expect("random kem sk");
    let seed = sk.to_seed();
    assert_eq!(seed.len(), HYBRID_KEM_SEED_BYTES);
    assert_eq!(
        Secp256k1MlKem768SecretKey::from_seed(&seed).expect("kem seed restore"),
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
    assert_eq!(
        hex::encode(keccak256(ss_sender.as_slice())),
        "c8cb86f36e97fd223065d2df51c8665c7f9bbe6d40b23d6860d9dc0a8934dec0"
    );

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
}

#[test]
fn boxed_public_key_sequence_deserializer_enforces_exact_length() {
    use serde::de::value::Error as DeValueError;
    use serde::de::value::SeqDeserializer;
    use serde::Deserialize;

    use super::BoxedPublicKey;

    struct NonHumanSeq<'a>(&'a [u8]);

    impl<'de> serde::Deserializer<'de> for NonHumanSeq<'_> {
        type Error = DeValueError;

        fn is_human_readable(&self) -> bool {
            false
        }

        fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value, Self::Error>
        where V: serde::de::Visitor<'de> {
            visitor.visit_seq(SeqDeserializer::new(self.0.iter().copied()))
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map struct enum identifier ignored_any
        }

        fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
        where V: serde::de::Visitor<'de> {
            self.deserialize_bytes(visitor)
        }
    }

    let exact = [0x5Au8; 64];
    let decoded = BoxedPublicKey::<64>::deserialize(NonHumanSeq(&exact)).expect("exact seq");
    assert_eq!(decoded.as_bytes(), &exact);

    assert!(BoxedPublicKey::<64>::deserialize(NonHumanSeq(&exact[..63])).is_err());
    let oversized = [0x5Au8; 65];
    assert!(BoxedPublicKey::<64>::deserialize(NonHumanSeq(&oversized)).is_err());
}
