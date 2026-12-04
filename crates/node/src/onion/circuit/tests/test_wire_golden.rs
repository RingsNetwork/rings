//! Golden wire bytes of the loop data plane (#843).
//!
//! Law (#834 L10): every encoding below is fixed byte for byte. Writing `enc : T → Bytes`, each
//! test fixes one value `v₀` built only from constants and seeded generators and asserts
//! `enc(v₀) = golden`, with `dec ∘ enc (v₀) = v₀` where a decoder exists. A cell is pinned by its
//! SHA-256 digest `H(enc(v₀))` and its width, since it is `b` bytes.
//!
//! The generator is ChaCha20 from a fixed seed, which is portable across `rand` releases. The
//! frames, `ā`, the uniform layers, a reply block's reply cell and the descriptor are pure
//! functions of constants, so they pin the wire alone; the digests of a built loop cell and of a
//! built reply block also pin the order in which the builder draws its secrets, which is part of
//! a reproducible build of a cell, not of the wire, so a change there that keeps every other
//! golden is a refactor of the builder and is re-pinned with it.
//!
//! A failing test here is a wire cutover, never a fixture to refresh: a change to any of these
//! bytes is a total cutover of the network and also moves `crate::tests::test_wire_goldens`
//! (#1141), requiring a `WIRE_VERSION` bump under the rule of `rings_core::message::payload::frame`.

use rand::SeedableRng;
use rand_chacha::ChaCha20Rng;
use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
use rings_core::ecc::PublicKey;
use rings_core::ecc::VerificationPublicKey;
use rings_core::message::MessageSigner;
use sha2::Digest;
use sha2::Sha256;

use super::super::OnionExpiry;
use super::super::OnionReplayNonce;
use super::super::ONION_CIRCUIT_NAMESPACE;
use crate::descriptor::SignedDescriptor;
use crate::descriptor::SignedDescriptorBody;
use crate::onion::session::frame::OnionFrame;
use crate::onion::session::frame::OnionSequence;
use crate::onion::session::OnionSessionArguments;
use crate::onion::session::OnionSessionId;
use crate::onion::session::OnionTargetDigest;
use crate::onion::sphinx::builder::build_loop;
use crate::onion::sphinx::builder::build_surb;
use crate::onion::sphinx::cell::OnionCreditSurb;
use crate::onion::sphinx::cell::OnionSurb;
use crate::onion::sphinx::class::OnionLoopClass;
use crate::onion::sphinx::header::OnionHeaderMac;
use crate::onion::sphinx::header::ONION_COMPACT_HEADER_BYTES;
use crate::onion::sphinx::layer::OnionApplication;
use crate::onion::sphinx::layer::OnionLayer;
use crate::onion::sphinx::layer::OnionLayerApplication;
use crate::onion::sphinx::layer::OnionLayerHead;
use crate::onion::sphinx::seed::OnionCarrySeed;
use crate::onion::sphinx::seed::OnionSegmentSeed;
use crate::onion::tests::fixture::fixture_kem_secret;
use crate::onion::tests::fixture::fixture_secret;
use crate::onion::tests::fixture::grid_expiry;
use crate::onion::tests::fixture::session_loop;
use crate::onion::OnionExitDescriptorBody;
use crate::onion::OnionExitPolicy;
use crate::onion::OnionExitTarget;
use crate::onion::OnionLoop;
use crate::onion::OnionProcessEpoch;
use crate::onion::OnionRouteHop;
use crate::onion::OnionServiceName;
use crate::onion::ONION_EXITS_TOPIC;
use crate::online::OnlineNodeType;
use crate::tests::TEST_NETWORK_ID;

/// Pinned `enc(data(5, T, t = example.com:443, w′ = "ab"))`.
const GOLDEN_DATA_WITH_TARGET: &str = "000000000501000f6578616d706c652e636f6d3a3434336162";
/// Pinned `enc(data(6, 0, "xyz"))`.
const GOLDEN_DATA: &str = "00000000060078797a";
/// Pinned `enc(fin(7, 0))`.
const GOLDEN_FIN: &str = "010000000700";
/// Pinned `enc(fin(8, T, t = example.com:443))`: a `fin` sent before the first reply.
const GOLDEN_FIN_WITH_TARGET: &str = "010000000801000f6578616d706c652e636f6d3a343433";
/// Pinned `enc(abort(9))`.
const GOLDEN_ABORT: &str = "0300000009";
/// Pinned `H(enc(credit(m, υ)))` of the fixture reply block, `m = 0x01020304`.
const GOLDEN_CREDIT_DIGEST: &str =
    "cfa17e7c9a2aa88f9006c6074011ac618915cda23efa2849ad683280923c498f";
/// Pinned `ā = ς ‖ SHA-256(t) ‖ 0^16` of the fixture session.
const GOLDEN_SESSION_ARGUMENTS: &str =
    "515151515151515151515151515151512d92752e69614799ea8467c10d252c76f79c85845cf23d54406ef49ab463ff0c00000000000000000000000000000000";
/// Pinned `H(χ₁ ‖ y₀)` of the fixture loop's first cell.
const GOLDEN_LOOP_CELL_DIGEST: &str =
    "490374f59b9c77a6e825a1d70f22a288879d97a36085695d8767a290ad788c73";
/// Pinned `t_⋄` of the fixture loop.
const GOLDEN_LOOP_REPLY_TAG: &str = "64542fdd8b597b71e4d95d989f31d1d0";
/// Pinned signing data of [`exit_descriptor_body`]: a lease, signing its freshness window and
/// end and no heartbeat (#918).
const GOLDEN_EXIT_DESCRIPTOR_SIGNING_DATA: &str =
    "000000000000000000000000000000000a0b0c0d0006060606060606060606060606060606060606060606060606060606060606060607070707070707070707070707070707070707070707070707070707070707070702989c0b76cb563971fdc9bef31ec06c3560f3249d6ee9e5d83c57625596e05f6fa009cd8740165a706128a56332a8cd9a0daeb4322dd11e3214cf9b255d470cb3d5773d4cc12a5474643446395060a9ca602fd1a2221869ab3e4ab5effc4fa9443de37b716647bde64b4e59313d8941a9364289bb611e4c727f7d2919ba78245e0bc14dab402f75cd2a2a892ba9b9f5cc5217b3cc0d831bbba2a6140c827da644dd472e60f81fb05b7f981cad89c8ca5a68a0bd12b196286c617286d99176981ca817232c09a452a5fa3e2a52389c14899dc56930675e22658e93509aaea52ca4ec586bb4833fc338a2e272b57951007483680a071027a53c3726782b2841a13d156441bc01b6c22254a640731a392e1d492d7c9a71e7e25e146b9e2d3a32c782b1dad3c5f14ab8e0a25a6f07bd31209bd1933a42c6cbb1d88338644bec736733d1a70e9a42447248aa2063b6a8c046334e290856acc4c33f30cd65d4a816c57787e2c2fbb0c336a3a0d691b5fc5002e21985f1140c22d380897967373a9dea37c3f74472e828334fa3a666742cadf319c9d8c0c2d4cae8f602a9a89c7922bfe3570c28a417d430c3ad3327322a3528f0706d15199e335ba856664ce5ceff56279105a5a642696616bd207ca354994d6e9a1795e034f6553ecb05268d4a657b55a277a93f4b55ba324462a71687b757aa61088454d51978a405c87c2e5a0b8bd7f007014c364cf915815b7c14539bca1321df14cc7c72ce76284f93f5641374255ec1bb2d8b6432e496ba1b24b149ce99607f9a044e290691b42667420a52e93878af2472dbc49fb0339cf64925622c44d7d35ec83ca4193894fa059b0b7c2f08344a3ddc41114bca939332adf8cdddb79171b55d8bc15a72448236f52ec52b89078a0fdf14127deb725afb7931677405d13e15790f16e111435783af5cb2c7e8a44c690594488c4891be8699507cba1116a74e00e199a0908ce7a72f2d3c0a9d5b9f01a46d211a2bf80b05031290c0d54abbc18d6239447ed36cfcb863cf415e3771002300761d42a8c9d63af6fa206a8a73b9505c81724d04187046923094138b6d5654bd8840500794f3d87c122653f7d5c7a05641d89001886b922513adc71378c385a4a2f73e3b0c71228a23fca688f45255ff77b75bc6b04825c208f832f28291c2b87318ab052da64780864278925924f0944e6c51bbf4bfe0f14d9538b756b58413040704f51892941a60cc9ae40680b8b0c31c1a9a9bc592f6709d604513ad61b4115901ff607daa980b4cfa6d534697d8cb0a99aa914bc6cc0dc7658cc93a5689bf3840803f605a45ab79f3c12fcfa85e3bd3be8aa43d7f31a706e71c98489253b10f4b58b54601bdf37a9453e30a947c28f8743220da8f7aeab646198f73a69b0342ab3737668614200dbca301650164e003afd023dc827adb205af2178fef293326e5c9b107cdd8faa8e2f983229240de2839f44a7b75d00575bb641ec05ee2e11663402a17170a4a6214127abc8d1a45cc9947997b8b7c147ec9b871ebc99987e62707ecb37388796740bc419aad85d035307bc305303333b34c3f85065b6b9a1d8608cb774eb01a118ac76c3ec79ea8aabe33097761e44c2de140fd61363d77475adc36e9c31c7a909e9bc499b0537dc5e37cc94c359f832552aa008581681c0444cdb5681739e735db538726a54c9fd91389cbcc2a06a98132902e313131313131313131313131313131310101056874747073020f6578616d706c652e636f6d3a343433052a3a343433010b31302e302e302e313a32321080804080d095ffbc3190bf05a0dd9bffbc310c302e302e302d676f6c64656e";

/// The generator seed of every seeded golden.
const GOLDEN_SEED: [u8; 32] = [0x43; 32];
/// Pinned `enc(λ)` of a relay layer, before the header's stream cipher.
const GOLDEN_RELAY_LAYER: &str =
    "000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000010203043131313131313131313131313131313100000000000249f0232323232323232323232323232323232424242424242424242424242424242424242424242424242424242424242424252525252525252525252525252525252525252525252525252525252525252526262626262626262626262626262626";
/// Pinned `enc(λ)` of a symbol layer applying `tcp` to the fixture session (`code(tcp) = 169 = 0xa9`).
const GOLDEN_SYMBOL_LAYER: &str =
    "a9515151515151515151515151515151512d92752e69614799ea8467c10d252c76f79c85845cf23d54406ef49ab463ff0c0000000000000000000000000000000000000000000000000000000000000000010203043131313131313131313131313131313100000000000249f0232323232323232323232323232323232424242424242424242424242424242424242424242424242424242424242424252525252525252525252525252525252525252525252525252525252525252526262626262626262626262626262626";
/// Pinned `H(reply cell)` of the fixture reply block producing `golden reply`.
const GOLDEN_SURB_REPLY_DIGEST: &str =
    "13be05eb7e74e9cae868f997001a52b960824a012d2fb5cc545091deecaac55a";

/// Frozen signing domain of onion-exit descriptors.
const EXIT_DESCRIPTOR_DOMAIN_TAG: &[u8] = b"rings-node:onion-exit-descriptor";
/// The fixture session's target.
const FIXTURE_TARGET: &[u8] = b"example.com:443";
/// The fixture loop's process epoch.
const FIXTURE_EPOCH: OnionProcessEpoch = OnionProcessEpoch::new([0x31; 16]);

/// Render bytes as lowercase hex so a golden mismatch prints a readable diff.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `H(bytes)` in hex.
fn digest(bytes: &[u8]) -> String {
    hex(Sha256::digest(bytes).as_slice())
}

/// The route hop `seed`: DID, session key, and hybrid KEM key all fixed by `seed`.
fn hop(seed: u8) -> OnionRouteHop {
    OnionRouteHop::new(
        Did::from(u32::from(seed)),
        fixture_secret(seed).pubkey(),
        fixture_kem_secret(seed)
            .public_key()
            .expect("fixture kem pk"),
        FIXTURE_EPOCH,
    )
}

/// The fixture loop `g = 1, r₀₂ = 2, h = 3, r₁₁ = 4, g = 1`.
fn fixture_loop() -> OnionLoop<OnionRouteHop> {
    session_loop([1, 2, 3, 4].map(hop))
}

/// The fixture expiry `x = 5Q`.
fn fixture_expiry() -> OnionExpiry {
    grid_expiry(5)
}

/// The fixture session's arguments.
fn session_arguments() -> OnionSessionArguments {
    OnionSessionArguments {
        session: OnionSessionId::new([0x51; 16]),
        digest: OnionTargetDigest::of(FIXTURE_TARGET),
    }
}

/// Assert `enc(frame) = golden` and that the encoding decodes to a frame encoding the same.
fn assert_frame(frame: &OnionFrame, golden: &str) {
    let encoded = frame
        .encode(OnionLoopClass::DEFAULT)
        .expect("the frame fits");
    assert_eq!(hex(encoded.as_slice()), golden);
    let decoded = OnionFrame::decode(OnionLoopClass::DEFAULT, encoded.as_slice()).expect("decode");
    assert_eq!(
        decoded.encode(OnionLoopClass::DEFAULT).expect("fits"),
        encoded
    );
}

#[test]
fn test_session_frames_are_pinned() {
    assert_frame(
        &OnionFrame::Data {
            sequence: OnionSequence::new(5),
            target: Some(bytes::Bytes::from_static(FIXTURE_TARGET)),
            payload: bytes::Bytes::from_static(b"ab"),
        },
        GOLDEN_DATA_WITH_TARGET,
    );
    assert_frame(
        &OnionFrame::Data {
            sequence: OnionSequence::new(6),
            target: None,
            payload: bytes::Bytes::from_static(b"xyz"),
        },
        GOLDEN_DATA,
    );
    assert_frame(
        &OnionFrame::Fin {
            sequence: OnionSequence::new(7),
            target: None,
        },
        GOLDEN_FIN,
    );
    assert_frame(
        &OnionFrame::Fin {
            sequence: OnionSequence::new(8),
            target: Some(bytes::Bytes::from_static(FIXTURE_TARGET)),
        },
        GOLDEN_FIN_WITH_TARGET,
    );
    assert_frame(
        &OnionFrame::Abort {
            sequence: OnionSequence::new(9),
        },
        GOLDEN_ABORT,
    );
}

/// The uniform layer of `next`, applying `application`, with every other field a constant.
fn layer(application: OnionLayerApplication) -> OnionLayer {
    OnionLayer {
        head: OnionLayerHead {
            application,
            next: Did::from(0x0102_0304_u32),
            epoch: FIXTURE_EPOCH,
            expiry: fixture_expiry(),
            nonce: OnionReplayNonce::new([0x23; 16]),
        },
        inbound: OnionCarrySeed::new([0x24; 32]),
        outbound: OnionSegmentSeed::new([0x25; 32]),
    }
}

/// The plaintext uniform layer `λ` (#834 D6″), field by field, for a relay and for a symbol:
/// the one encoding every hop decodes.
#[test]
fn test_uniform_layers_are_pinned() {
    let mac = OnionHeaderMac::new([0x26; 16]);
    let relay = layer(OnionLayerApplication::Relay).encode(&mac);
    let symbol = layer(OnionLayerApplication::Apply(OnionApplication {
        symbol: OnionServiceName::tcp().into(),
        arguments: session_arguments().encode(),
    }))
    .encode(&mac);

    assert_eq!(hex(relay.as_slice()), GOLDEN_RELAY_LAYER);
    assert_eq!(hex(symbol.as_slice()), GOLDEN_SYMBOL_LAYER);
    let (decoded, decoded_mac) = OnionLayer::decode(symbol.as_slice()).expect("decodes");
    assert_eq!(decoded.encode(&decoded_mac).as_slice(), symbol.as_slice());
}

/// The reply cell a reply block produces from a fixed value.
#[test]
fn test_surb_reply_cell_is_pinned() {
    // υ = next ‖ χ_compact ‖ σ_υ ‖ x_υ from constants: the reply cell is a function of wire inputs only.
    let block = [
        [0x11; 20].as_slice(),
        vec![0x22; ONION_COMPACT_HEADER_BYTES].as_slice(),
        [0x33; 32].as_slice(),
        fixture_expiry().to_wire_ms().to_be_bytes().as_slice(),
    ]
    .concat();
    let credit = OnionCreditSurb::decode(OnionLoopClass::DEFAULT, &block).expect("a reply block");
    let surb = OnionSurb::from(credit);
    let (next, cell) = surb.produce(b"golden reply").expect("produce");

    assert_eq!(next.to_string(), format!("0x{}", "11".repeat(20)));
    assert_eq!(
        digest(cell.into_bytes().as_slice()),
        GOLDEN_SURB_REPLY_DIGEST
    );
}

#[test]
fn test_credit_frame_is_pinned() {
    let (surb, _) = build_surb(
        fixture_loop().return_path(),
        Did::from(99_u32),
        OnionLoopClass::DEFAULT,
        fixture_expiry(),
        &mut ChaCha20Rng::from_seed(GOLDEN_SEED),
    )
    .expect("build the reply block");
    let encoded = OnionFrame::Credit {
        mark: OnionSequence::new(0x0102_0304),
        surbs: vec![surb],
    }
    .encode(OnionLoopClass::DEFAULT)
    .expect("one block fits");

    assert_eq!(hex(&encoded[..5]), "0201020304", "02 ‖ m:u32");
    assert_eq!(digest(encoded.as_slice()), GOLDEN_CREDIT_DIGEST);
    let decoded = OnionFrame::decode(OnionLoopClass::DEFAULT, encoded.as_slice()).expect("decodes");
    assert!(matches!(
        &decoded,
        OnionFrame::Credit { mark, surbs } if mark.value() == 0x0102_0304 && surbs.len() == 1
    ));
    assert_eq!(
        decoded
            .encode(OnionLoopClass::DEFAULT)
            .expect("re-encodes")
            .as_slice(),
        encoded.as_slice(),
        "dec ∘ enc = id"
    );
}

#[test]
fn test_session_arguments_are_pinned() {
    let arguments = session_arguments().encode();

    assert_eq!(hex(arguments.as_bytes()), GOLDEN_SESSION_ARGUMENTS);
    assert_eq!(
        OnionSessionArguments::decode(&arguments),
        Some(session_arguments())
    );
}

/// The whole first cell of a seeded loop: every header, carry and padding byte is a function
/// of the hops' keys, the applications, the value and the seed.
#[test]
fn test_loop_cell_is_pinned() {
    let built = build_loop(
        &fixture_loop(),
        &[OnionApplication {
            symbol: OnionServiceName::tcp().into(),
            arguments: session_arguments().encode(),
        }],
        Did::from(99_u32),
        OnionLoopClass::DEFAULT,
        fixture_expiry(),
        b"golden value",
        &mut ChaCha20Rng::from_seed(GOLDEN_SEED),
    )
    .expect("build the loop");

    assert_eq!(built.guard, Did::from(1_u32));
    let cell = built.cell.into_bytes();
    assert_eq!(cell.len(), OnionLoopClass::DEFAULT.cell_bytes());
    assert_eq!(digest(cell.as_slice()), GOLDEN_LOOP_CELL_DIGEST);
    assert_eq!(hex(built.reply.tag.as_bytes()), GOLDEN_LOOP_REPLY_TAG);
}

/// Exit-descriptor body whose every signed field is a distinct constant.
fn exit_descriptor_body() -> OnionExitDescriptorBody {
    OnionExitDescriptorBody {
        did: Did::from(0x0a0b_0c0d_u32),
        public_key: VerificationPublicKey::Secp256k1(PublicKey([0x06; 33])),
        delegatee_public_key: PublicKey([0x07; 33]),
        kem_public_key: fixture_kem_secret(7).public_key().expect("fixture kem pk"),
        process_epoch: FIXTURE_EPOCH,
        node_type: OnlineNodeType::Native,
        network_id: TEST_NETWORK_ID,
        service: OnionServiceName::https(),
        policy: OnionExitPolicy {
            allowed_targets: vec![
                OnionExitTarget::parse("example.com:443").expect("target"),
                OnionExitTarget::parse("*:443").expect("target"),
            ],
            denied_targets: vec![OnionExitTarget::parse("10.0.0.1:22").expect("target")],
            max_sessions: 16,
            max_bytes_per_minute: 1_048_576,
        },
        started_at_ms: 1_700_000_000_000,
        fresh_for_ms: 90_000,
        expires_at_ms: 1_700_000_100_000,
        version: "0.0.0-golden".to_string(),
    }
}

#[test]
fn test_exit_descriptor_signing_data_is_pinned() {
    let body = exit_descriptor_body();
    let signing_data = body.body_signing_data().expect("descriptor signing data");
    let session = DelegateeKey::new_with_seckey(&fixture_secret(9)).expect("fixture delegation");
    let signature = MessageSigner::new(&session, TEST_NETWORK_ID)
        .sign(OnionExitDescriptorBody::DOMAIN_TAG, signing_data.as_slice())
        .expect("sign descriptor");
    let descriptor = body.into_signed_descriptor(signature);

    assert_eq!(
        hex(signing_data.as_slice()),
        GOLDEN_EXIT_DESCRIPTOR_SIGNING_DATA
    );
    assert_eq!(
        descriptor
            .descriptor_signing_data()
            .expect("descriptor signing data"),
        signing_data
    );
}

#[test]
fn test_frozen_onion_labels() {
    assert_eq!(
        OnionExitDescriptorBody::DOMAIN_TAG.as_bytes(),
        EXIT_DESCRIPTOR_DOMAIN_TAG
    );
    assert_eq!(ONION_EXITS_TOPIC, "onion_exits");
    assert_eq!(ONION_CIRCUIT_NAMESPACE, "onion-circuit");
}
