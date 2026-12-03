//! Wire golden vectors for `rings-turn-service` (`TurnServiceDescriptor` and `turn.ticket`
//! fixed-width frames), pinned against [`WIRE_VERSION`] outside `rings-core` and `rings-node`.

use rand::RngCore;
use rings_core::consts::DEFAULT_DELEGATION_TTL_MS;
use rings_core::delegation::Account;
use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
use rings_core::ecc::keccak256;
use rings_core::ecc::kem::Secp256k1MlKem768SecretKey;
use rings_core::ecc::SecretKey;
use rings_core::ecc::VerificationPublicKey;
use rings_core::message::MessageSigner;
use rings_core::message::WIRE_VERSION;
use rings_node::descriptor::RegistryElement;
use rings_node::descriptor::SignedDescriptor;
use rings_node::descriptor::SignedDescriptorBody;
use rings_node::onion::OnionProcessEpoch;
use rings_turn::IssuedTurnTicket;
use rings_turn::PendingTurnKemClient;
use rings_turn::TurnTicketClaims;
use rings_turn::TurnTicketKeyring;
use rings_turn::TurnTicketSubject;
use serde_reflection::Samples;
use serde_reflection::Tracer;
use serde_reflection::TracerConfig;
use zeroize::Zeroizing;

use crate::decode_turn_ticket_outcome;
use crate::decode_turn_ticket_request;
use crate::encode_turn_ticket_outcome;
use crate::encode_turn_ticket_request;
use crate::TurnServiceDescriptor;
use crate::TurnServiceDescriptorBody;
use crate::TurnTicketOutcome;
use crate::TurnTicketRejection;
use crate::TurnTicketRequest;
use crate::TURN_SERVICES_TOPIC;
use crate::TURN_TICKET_INVOKE_BACKEND;
use crate::TURN_TICKET_INVOKE_SHAPE;

const PINNED: (u16, &str) = (
    8,
    "bf3fce616d1eb6806ae31855a41e8228158dbdc9d01cecc0b88cd5e55abe8e90",
);

const GOLDEN_EPOCH_MS: u128 = 1_700_000_000_000;
const GOLDEN_NETWORK_ID: u32 = 7;
const ALICE_ACCOUNT_SEED: u8 = 0x11;
const ALICE_DELEGATEE_SEED: u8 = 0x12;
const BOB_SERVER_SEED: u8 = 0x21;

fn fixture_secret(seed: u8) -> SecretKey {
    SecretKey::try_from(format!("{seed:02x}").repeat(32).as_str()).unwrap()
}

fn to_hex(bytes: impl AsRef<[u8]>) -> String {
    bytes
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct GoldenActor {
    did: Did,
    public_key: VerificationPublicKey,
    delegatee_key: DelegateeKey,
}

impl GoldenActor {
    fn new(account_seed: u8, delegatee_seed: u8) -> Self {
        let account_key = fixture_secret(account_seed);
        let delegatee_secret_key = fixture_secret(delegatee_seed);
        let did = Did::from(account_key.address());
        let public_key = VerificationPublicKey::Secp256k1(account_key.pubkey());
        let delegatee_did = Did::from(delegatee_secret_key.address());
        let delegator = Account::Secp256k1(did);
        let ttl_ms = DEFAULT_DELEGATION_TTL_MS;
        let ts_ms = u64::try_from(GOLDEN_EPOCH_MS).unwrap();
        let kem_seed = [delegatee_seed; 64];
        let kem_digest = rings_core::ecc::kem::Secp256k1MlKem768SecretKey::from_parts(
            delegatee_secret_key.clone(),
            &kem_seed,
        )
        .unwrap()
        .commitment_digest();
        let kem_digest_hex: String = kem_digest.iter().map(|b| format!("{b:02x}")).collect();
        let kem_seed_hex: String = kem_seed.iter().map(|b| format!("{b:02x}")).collect();
        let proof = format!(
            "rings-delegation-v2\nsecp256k1\n{did}\n{delegatee_did}\n0x{kem_digest_hex}\n{ts_ms}\n{ttl_ms}"
        );
        let delegator_signature = account_key.sign(&proof).unwrap().to_vec();
        let delegatee_key: DelegateeKey = serde_json::from_value(serde_json::json!({
            "delegation": {
                "delegatee_did": delegatee_did,
                "delegatee_kem_digest": kem_digest.to_vec(),
                "delegator": delegator,
                "ttl_ms": ttl_ms,
                "ts_ms": ts_ms,
                "delegator_signature": delegator_signature,
            },
            "delegatee_secret_key": delegatee_secret_key,
            "delegatee_kem_seed": kem_seed_hex,
        }))
        .unwrap();
        delegatee_key
            .delegation()
            .verify_delegator_authorization_at(GOLDEN_EPOCH_MS)
            .unwrap();
        Self {
            did,
            public_key,
            delegatee_key,
        }
    }

    fn signer(&self) -> MessageSigner<&DelegateeKey> {
        MessageSigner::new(&self.delegatee_key, GOLDEN_NETWORK_ID)
    }
}

struct GoldenRng {
    seed: [u8; 32],
    counter: u64,
}

impl GoldenRng {
    const fn new(seed: [u8; 32]) -> Self {
        Self { seed, counter: 0 }
    }
}

impl RngCore for GoldenRng {
    fn next_u32(&mut self) -> u32 {
        let mut buf = [0u8; 4];
        self.fill_bytes(&mut buf);
        u32::from_le_bytes(buf)
    }

    fn next_u64(&mut self) -> u64 {
        let mut buf = [0u8; 8];
        self.fill_bytes(&mut buf);
        u64::from_le_bytes(buf)
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for chunk in dest.chunks_mut(32) {
            let mut input = [0u8; 40];
            input[..32].copy_from_slice(&self.seed);
            input[32..40].copy_from_slice(&self.counter.to_be_bytes());
            self.counter = self.counter.wrapping_add(1);
            let block = keccak256(&input);
            chunk.copy_from_slice(&block[..chunk.len()]);
        }
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand::Error> {
        self.fill_bytes(dest);
        Ok(())
    }
}

#[test]
fn turn_service_wire_goldens_match_pinned_version() {
    let alice = GoldenActor::new(ALICE_ACCOUNT_SEED, ALICE_DELEGATEE_SEED);
    let server_kem_key = Secp256k1MlKem768SecretKey::from_seed(&[BOB_SERVER_SEED; 96]).unwrap();
    let server_kem_pubkey = server_kem_key.public_key().unwrap();
    let server_kem_fingerprint = keccak256(&server_kem_pubkey.to_bytes());
    let ephemeral_pk = alice.delegatee_key.delegatee_public_key();
    let process_epoch = OnionProcessEpoch::new([0x33; 16]);
    let mut rng = GoldenRng::new([0x44; 32]);

    let mut tracer = Tracer::new(TracerConfig::default().record_samples_for_structs(true));
    let mut samples = Samples::new();

    let body = TurnServiceDescriptorBody {
        did: alice.did,
        public_key: alice.public_key.clone(),
        delegatee_public_key: ephemeral_pk,
        process_epoch,
        network_id: GOLDEN_NETWORK_ID,
        turn_url: "turn://turn.rings.rs:3478".to_string(),
        server_kem_pubkey: server_kem_pubkey.clone(),
        fresh_for_ms: 90_000,
        expires_at_ms: u64::try_from(GOLDEN_EPOCH_MS + 90_000).unwrap(),
    };
    let signing_data = body.body_signing_data().unwrap();
    let signature = alice
        .signer()
        .sign_at(
            <TurnServiceDescriptorBody as SignedDescriptorBody>::DOMAIN_TAG,
            &signing_data,
            GOLDEN_EPOCH_MS,
        )
        .unwrap();
    let descriptor = body.clone().into_signed_descriptor(signature);
    assert!(descriptor.descriptor_verify_signature_at(GOLDEN_NETWORK_ID, GOLDEN_EPOCH_MS));
    assert!(descriptor.has_valid_endpoint());
    let element = descriptor.to_element().unwrap();
    let decoded_desc = TurnServiceDescriptor::from_element(&element).unwrap();
    assert_eq!(decoded_desc, descriptor);

    tracer.trace_value(&mut samples, &body).unwrap();
    tracer.trace_value(&mut samples, &descriptor).unwrap();

    let (_pending_kem, kem_capsule) =
        PendingTurnKemClient::encapsulate_capsule_with_rng(&server_kem_pubkey, &mut rng).unwrap();
    let ticket_req = TurnTicketRequest {
        kem_capsule,
        ttl_ms: 60_000,
    };
    tracer.trace_value(&mut samples, &ticket_req).unwrap();

    let keyring = TurnTicketKeyring::from_active_key(0, [0x55; 32]);
    let expires_at_ms = u64::try_from(GOLDEN_EPOCH_MS + 60_000).unwrap();
    let claims = TurnTicketClaims {
        session_id: [0x77; 16],
        subject: TurnTicketSubject::AnonymousReservation,
        credential_secret: Zeroizing::new([0x88; 16]),
        expires_at_ms,
    };
    let stateless_ticket = keyring.seal_with_rng(&claims, &mut rng).unwrap();
    let grant = IssuedTurnTicket {
        ticket: stateless_ticket.clone(),
        session_id: [0x77; 16],
        credential_seed: [0x99; 16],
        expires_at_ms,
    };
    let issued = TurnTicketOutcome::Issued {
        grant: grant.clone(),
        server_kem_fingerprint,
    };
    tracer.trace_value(&mut samples, &stateless_ticket).unwrap();
    tracer.trace_value(&mut samples, &grant).unwrap();
    tracer.trace_value(&mut samples, &issued).unwrap();
    tracer.trace_type::<TurnTicketOutcome>(&samples).unwrap();
    tracer.trace_type::<TurnTicketRejection>(&samples).unwrap();

    let registry = tracer.registry().unwrap();
    let registry_json = serde_json::to_vec(&registry).unwrap();

    let req_frame = encode_turn_ticket_request(&ticket_req).unwrap();
    assert_eq!(decode_turn_ticket_request(&req_frame).unwrap(), ticket_req);
    let issued_frame = encode_turn_ticket_outcome(&issued).unwrap();
    assert_eq!(decode_turn_ticket_outcome(&issued_frame).unwrap(), issued);
    let rejected = TurnTicketOutcome::Rejected(TurnTicketRejection::CapacityReached);
    let rejected_frame = encode_turn_ticket_outcome(&rejected).unwrap();
    assert_eq!(
        decode_turn_ticket_outcome(&rejected_frame).unwrap(),
        rejected
    );

    let shape_str = TURN_TICKET_INVOKE_SHAPE.to_string();
    let entries: Vec<(&str, &[u8])> = vec![
        ("format/registry", &registry_json),
        ("descriptor/topic", TURN_SERVICES_TOPIC.as_bytes()),
        (
            "descriptor/domain_tag",
            <TurnServiceDescriptorBody as SignedDescriptorBody>::DOMAIN_TAG.as_bytes(),
        ),
        ("descriptor/signing_data", &signing_data),
        ("descriptor/element", &element),
        ("invoke/backend", TURN_TICKET_INVOKE_BACKEND.as_bytes()),
        ("invoke/shape", shape_str.as_bytes()),
        ("invoke/request_frame", &req_frame),
        ("invoke/issued_frame", &issued_frame),
        ("invoke/rejected_frame", &rejected_frame),
    ];

    let mut manifest = Vec::new();
    for (label, payload) in entries {
        manifest.extend_from_slice(label.as_bytes());
        manifest.push(0);
        manifest.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        manifest.extend_from_slice(payload);
    }
    let digest = to_hex(keccak256(&manifest));
    assert_eq!(
        (WIRE_VERSION, digest.as_str()),
        PINNED,
        "turn-service wire goldens changed; update PINNED = ({WIRE_VERSION}, \"{digest}\")"
    );
}
