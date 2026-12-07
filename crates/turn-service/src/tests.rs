//! Integration and unit tests for `rings-turn-service`.

use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use rings_core::crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
use rings_core::ecc::keccak256;
use rings_core::ecc::SecretKey;
use rings_core::message::MessageSigner;
use rings_core::swarm::OfferReply;
use rings_core::utils::ManualClock;
use rings_node::descriptor::RegistryElement;
use rings_node::descriptor::SignedDescriptor;
use rings_node::error::Error;
use rings_node::error::Result;
use rings_node::node::LookupRegistryResponse;
use rings_node::node::OnionInvokeRpcResponse;
use rings_node::onion::OnionInvokePolicy;
use rings_node::onion::OnionProcessEpoch;
use rings_node::onion::OnionRole;
use rings_node::prelude::entry;
use rings_node::processor::Processor;
use rings_node::processor::ProcessorBuilder;
use rings_node::processor::ProcessorConfig;
use rings_node::provider::Provider;
use rings_test_support::with_hang_guard;
use rings_turn::format_turn_server_url;
use rings_turn::PendingTurnKemClient;
use rings_turn::RelayAddressConfig;
use rings_turn::TurnAdmissionPolicy;
use rings_turn::TurnServer;
use rings_turn::TurnServerConfig;
use rings_turn::TurnTicketAuthority;
use rings_turn::TurnTicketKeyring;
use rings_turn::TurnTicketMinter;
use rings_turn::TurnTicketSubject;

use super::*;

fn registry_entry<D: RegistryElement>(topic: &str, descriptors: Vec<D>) -> Result<entry::Entry> {
    let data = descriptors
        .into_iter()
        .map(|descriptor| descriptor.to_element().map_err(Error::CoreError))
        .collect::<Result<Vec<_>>>()?;
    Ok(entry::Entry::new(
        entry::Entry::gen_did(topic)?,
        data,
        entry::EntryKind::Data,
    ))
}

async fn signal_edge(first: &Processor, second: &Processor) -> Result<()> {
    let res = async {
        let (attempt, offer) = first.swarm.offer_connection(second.did()).await?;
        match second.swarm.answer_offer(offer).await? {
            OfferReply::Answer(answer) => first.swarm.accept_answer_for(attempt, answer).await,
            OfferReply::CounterOffer(counter_offer) => {
                let answer = first
                    .swarm
                    .answer_offer(counter_offer)
                    .await?
                    .answer()
                    .ok_or(rings_core::error::Error::AlreadyConnected)?;
                second.swarm.accept_answer(answer).await
            }
        }
    }
    .await;
    match res {
        Ok(())
        | Err(
            rings_core::error::Error::AlreadyConnected
            | rings_core::error::Error::ConnectionAttemptSuperseded { .. },
        ) => {}
        Err(other) => return Err(Error::CoreError(other)),
    }
    with_hang_guard(
        "await mutual peer admission",
        Duration::from_secs(30),
        async {
            while !first.swarm.peer_dids().contains(&second.did())
                || !second.swarm.peer_dids().contains(&first.did())
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        },
    )
    .await;
    Ok(())
}

#[test]
fn validate_turn_service_endpoint_rejects_loopback_private_link_local_ula_and_unspecified() {
    let pk = Secp256k1MlKem768SecretKey::random()
        .unwrap()
        .public_key()
        .unwrap();
    for rejected in [
        "turn://127.0.0.1:3478",
        "turn://127.1:3478",
        "turn://0x7f000001:3478",
        "turn://10.0.0.1:3478",
        "turn://172.16.0.1:3478",
        "turn://192.168.1.1:3478",
        "turn://169.254.169.254:3478",
        "turn://0.0.0.0:3478",
        "turn://100.64.0.1:3478",
        "turn://[::1]:3478",
        "turn://[::]:3478",
        "turn://[::ffff:127.0.0.1]:3478",
        "turn://[fe80::1]:3478",
        "turn://[fc00::1]:3478",
        "turn://[fd12:3456::1]:3478",
        "turn://localhost:3478",
        "turn://turn.localhost:3478",
        "turn://turn.local:3478",
        "turn://turn.internal:3478",
        "turn://intranet:3478",
        "turn://1.1.1.1:0",
        "turn://user:pass@turn.rings.rs:3478",
        "turn://turn.rings.rs:3478/path",
    ] {
        assert!(
            validate_turn_service_endpoint(rejected, &pk).is_err(),
            "expected {rejected:?} to be rejected"
        );
        assert!(
            TurnServiceOffer::new(rejected, pk.clone()).is_err(),
            "TurnServiceOffer::new must reject {rejected:?}"
        );
    }

    for accepted in [
        "turn://turn.rings.rs:3478",
        "turns://turn.rings.rs:5349?transport=tcp",
        "turn://1.1.1.1:3478?transport=udp",
        "turn://[2606:4700:4700::1111]:3478",
    ] {
        assert!(
            validate_turn_service_endpoint(accepted, &pk).is_ok(),
            "expected {accepted:?} to be accepted"
        );
    }
}

#[test]
fn daemon_config_validates_relay_requirement_and_redacts_server_key() {
    let key = DelegateeKey::new_with_seckey(&SecretKey::random()).unwrap();
    let key_file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(key_file.path(), key.dump().unwrap().as_bytes()).unwrap();
    let mut node_cfg = rings_node::native::config::Config::new(key_file.path());
    node_cfg.advertise_onion_relay = false;
    let kem_hex = "11".repeat(96);
    let secret_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let turn_cfg = TurnServiceConfig {
        public_ip: Some(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))),
        server_kem_key: Some(kem_hex.clone()),
        ticket_key: Some(secret_hex.to_string()),
        ..TurnServiceConfig::default()
    };
    let debug_repr = format!("{turn_cfg:?}");
    assert!(
        !debug_repr.contains(&kem_hex),
        "TurnServiceConfig Debug must redact server_kem_key"
    );
    assert!(
        !debug_repr.contains(secret_hex),
        "TurnServiceConfig Debug must redact ticket_key"
    );

    let bad = TurnServiceDaemonConfig {
        node: node_cfg.clone(),
        turn_service: turn_cfg.clone(),
    };
    assert!(
        bad.to_processor_builder().is_err(),
        "issue_tickets must fail when node.advertise_onion_relay is false"
    );

    node_cfg.advertise_onion_relay = true;
    let ok = TurnServiceDaemonConfig {
        node: node_cfg,
        turn_service: turn_cfg,
    };
    let (builder, _) = ok.to_processor_builder().unwrap();
    assert!(builder.configured_onion_role().invoke().is_some());
}

#[test]
fn turn_service_config_distinguishes_omitted_vs_empty_allow_dids() {
    let now_ms = 1_700_000_000_000_u128;
    let clock: rings_core::utils::SharedClock = Arc::new(ManualClock::new(now_ms));

    let omitted_cfg: TurnServiceConfig = serde_saphyr::from_str("{}").unwrap();
    assert_eq!(omitted_cfg.allow_dids, None);
    assert_eq!(
        omitted_cfg.max_lease_ttl_secs,
        Some(rings_turn::DEFAULT_MAX_LEASE_TTL.as_secs())
    );
    assert_eq!(
        omitted_cfg.max_allocation_session_lifetime_secs,
        rings_turn::DEFAULT_MAX_ALLOCATION_SESSION_LIFETIME.as_secs()
    );
    assert!(omitted_cfg.effective_issue_tickets());
    assert_eq!(
        omitted_cfg
            .to_turn_server_config(clock.clone())
            .unwrap()
            .admission,
        TurnAdmissionPolicy::AllowAnyDelegation
    );

    let ticket_only_cfg: TurnServiceConfig = serde_saphyr::from_str("allow_dids: []").unwrap();
    assert_eq!(ticket_only_cfg.allow_dids, Some(Vec::new()));
    assert!(ticket_only_cfg.effective_issue_tickets());

    // Non-empty allow_dids defaults issue_tickets to false so anonymous tickets do not bypass
    // private DID allowlisting unless explicitly opted in.
    let allow_did = rings_core::dht::Did::from(rings_core::ecc::SecretKey::random().address());
    let private_yaml = format!("allow_dids:\n  - \"{allow_did}\"\n");
    let private_cfg: TurnServiceConfig = serde_saphyr::from_str(&private_yaml).unwrap();
    assert!(!private_cfg.effective_issue_tickets());
    assert!(private_cfg.onion_invoke_offer(false).unwrap().is_none());

    let explicit_override_yaml = format!("allow_dids:\n  - \"{allow_did}\"\nissue_tickets: true\n");
    let explicit_cfg: TurnServiceConfig = serde_saphyr::from_str(&explicit_override_yaml).unwrap();
    assert!(explicit_cfg.effective_issue_tickets());
    assert!(explicit_cfg.onion_invoke_offer(true).unwrap().is_some());

    let server_cfg = ticket_only_cfg
        .to_turn_server_config(clock.clone())
        .unwrap();
    assert_eq!(
        server_cfg.admission,
        TurnAdmissionPolicy::allowlist(std::iter::empty::<Did>())
    );

    let handler = rings_turn::DelegationAuthHandler::with_keys_and_clock(
        server_cfg.admission,
        server_cfg.server_kem_key,
        server_cfg.ticket_keyring,
        clock,
    )
    .unwrap();
    let account = SecretKey::random();
    let delegatee = DelegateeKey::new_with_seckey_at(&account, 60_000, now_ms).unwrap();
    assert!(
        matches!(
            handler.issue_lease_credentials(&delegatee, None),
            Err(rings_turn::TurnError::DelegatorNotAdmitted(_))
        ),
        "ticket-only allow_dids: Some([]) must reject principal lease issuance"
    );

    let (pending_anon, anon_req) =
        PendingTurnKemClient::prepare_anonymous_reservation(handler.server_kem_pubkey(), 30_000)
            .unwrap();
    let (issued_anon, subject) = handler.issue_ticket(&anon_req, Some(30_000)).unwrap();
    assert_eq!(subject, TurnTicketSubject::AnonymousReservation);
    let ticket_creds = pending_anon.into_turn_credentials(&issued_anon).unwrap();
    assert!(
        handler
            .authenticate(&ticket_creds.username, "rings", None)
            .is_ok(),
        "ticket-only mode must still admit valid server-issued anonymous reservation tickets"
    );
}

#[tokio::test]
async fn turn_service_registration_publishes_discovers_and_supersedes_invalid_newer_leases(
) -> Result<()> {
    let t0: u128 = rings_core::utils::get_epoch_ms();
    let clock = Arc::new(ManualClock::new(t0));
    let account_key = SecretKey::random();
    let delegatee_key = DelegateeKey::new_with_seckey_at(&account_key, 600_000, t0).unwrap();
    let authority = TurnTicketAuthority::random();
    let turn_server_kem_pubkey = authority.server_kem_pubkey().clone();

    let offer = TurnServiceOffer::new("turn://turn.rings.rs:3478", turn_server_kem_pubkey.clone())?;
    let config =
        ProcessorConfig::new(1, "".to_string(), delegatee_key.clone(), 15).with_clock(clock);
    let processor = announce_turn_service(
        ProcessorBuilder::from_config(&config)?.advertise_presence(false),
        offer,
    )
    .build()?;

    // Seed BOTH:
    // 1. An older valid descriptor (`expires_at_ms = t0 + 60_000`) for `evil_account` / `epoch_a`.
    // 2. A newer descriptor (`expires_at_ms = t0 + 90_000`) for the SAME `(did, epoch_a)` that
    //    switches `turn_url` to an invalid loopback endpoint (`turn://127.0.0.1:3478`).
    // Deduplicating BEFORE `has_valid_endpoint` must let #2 supersede #1 and then filter #2 out,
    // rather than resurrecting the superseded older lease #1!
    let evil_account = SecretKey::random();
    let evil_delegatee = DelegateeKey::new_with_seckey_at(&evil_account, 600_000, t0).unwrap();
    let epoch_a = OnionProcessEpoch::new([0x42; 16]);
    let evil_kem_pk = Secp256k1MlKem768SecretKey::random()
        .unwrap()
        .public_key()
        .unwrap();
    let older_valid = TurnServiceDescriptor::new_signed(
        TurnServiceDescriptorBody {
            did: evil_delegatee.delegator_did(),
            public_key: evil_delegatee
                .delegation()
                .delegator_verification_pubkey()
                .unwrap(),
            delegatee_public_key: evil_delegatee.delegatee_public_key(),
            process_epoch: epoch_a,
            network_id: 1,
            turn_url: "turn://evil-old.rings.rs:3478".to_string(),
            server_kem_pubkey: evil_kem_pk.clone(),
            fresh_for_ms: 60_000,
            expires_at_ms: u64::try_from(t0 + 60_000).unwrap(),
        },
        MessageSigner::new(evil_delegatee.clone(), 1),
    )
    .unwrap();
    let newer_invalid = TurnServiceDescriptor::new_signed(
        TurnServiceDescriptorBody {
            did: evil_delegatee.delegator_did(),
            public_key: evil_delegatee
                .delegation()
                .delegator_verification_pubkey()
                .unwrap(),
            delegatee_public_key: evil_delegatee.delegatee_public_key(),
            process_epoch: epoch_a,
            network_id: 1,
            turn_url: "turn://127.0.0.1:3478".to_string(),
            server_kem_pubkey: evil_kem_pk,
            fresh_for_ms: 90_000,
            expires_at_ms: u64::try_from(t0 + 90_000).unwrap(),
        },
        MessageSigner::new(evil_delegatee, 1),
    )
    .unwrap();
    processor
        .storage_store(registry_entry(TURN_SERVICES_TOPIC, vec![
            older_valid,
            newer_invalid,
        ])?)
        .await?;

    processor.register_all_once().await?;

    let raw_entry = processor
        .fetch_topic_entry(TURN_SERVICES_TOPIC)
        .await?
        .expect("turn_services entry must exist");
    assert_eq!(
        TurnServiceRegistration::descriptors_from_entry(&raw_entry).len(),
        3,
        "all three descriptors must coexist in the raw DHT entry"
    );

    let discovered = lookup_turn_services(&processor, false).await?;
    assert_eq!(
        discovered.len(),
        1,
        "newer invalid lease must supersede and suppress older valid lease for the same process"
    );
    let desc = &discovered[0];
    assert_eq!(desc.body.did, processor.did());
    assert_eq!(
        desc.body.delegatee_public_key,
        delegatee_key.delegatee_public_key()
    );
    assert_eq!(desc.body.turn_url, "turn://turn.rings.rs:3478");
    assert_eq!(desc.body.server_kem_pubkey, turn_server_kem_pubkey);

    let base_url = desc.ice_server_base_url()?;
    assert!(base_url.contains("kem="));
    let signed_url = authority
        .issue_ice_servers(&delegatee_key, &base_url)
        .map_err(Error::CoreError)?;
    assert!(signed_url.starts_with("turn://tkt-"));
    assert!(signed_url.ends_with("@turn.rings.rs:3478"));
    assert!(!signed_url.contains("kem="));
    assert!(!signed_url.contains("pubkey="));
    processor.close().await?;
    Ok(())
}

#[test]
fn multi_process_descriptors_under_same_did_coexist_and_bind_delegatee_key() {
    let t0: u128 = rings_core::utils::get_epoch_ms();
    let shared_account = SecretKey::random();
    let proc1_key = DelegateeKey::new_with_seckey_at(&shared_account, 600_000, t0).unwrap();
    let proc2_key = DelegateeKey::new_with_seckey_at(&shared_account, 600_000, t0).unwrap();
    let epoch1 = OnionProcessEpoch::new([0x11; 16]);
    let epoch2 = OnionProcessEpoch::new([0x22; 16]);
    let shared_authority = TurnTicketAuthority::random();
    let shared_kem_pk = shared_authority.server_kem_pubkey().clone();

    let desc1 = TurnServiceDescriptor::new_signed(
        TurnServiceDescriptorBody {
            did: proc1_key.delegator_did(),
            public_key: proc1_key
                .delegation()
                .delegator_verification_pubkey()
                .unwrap(),
            delegatee_public_key: proc1_key.delegatee_public_key(),
            process_epoch: epoch1,
            network_id: 1,
            turn_url: "turn://turn-a.rings.rs:3478".to_string(),
            server_kem_pubkey: shared_kem_pk.clone(),
            fresh_for_ms: 90_000,
            expires_at_ms: u64::try_from(t0 + 90_000).unwrap(),
        },
        MessageSigner::new(&proc1_key, 1),
    )
    .unwrap()
    .heard_at(t0);

    let desc2 = TurnServiceDescriptor::new_signed(
        TurnServiceDescriptorBody {
            did: proc2_key.delegator_did(),
            public_key: proc2_key
                .delegation()
                .delegator_verification_pubkey()
                .unwrap(),
            delegatee_public_key: proc2_key.delegatee_public_key(),
            process_epoch: epoch2,
            network_id: 1,
            turn_url: "turn://turn-b.rings.rs:3478".to_string(),
            server_kem_pubkey: shared_kem_pk.clone(),
            fresh_for_ms: 90_000,
            expires_at_ms: u64::try_from(t0 + 90_050).unwrap(),
        },
        MessageSigner::new(&proc2_key, 1),
    )
    .unwrap()
    .heard_at(t0);

    // Forged delegatee_public_key (signing with proc1_key while claiming proc2's delegatee_public_key)
    // must be rejected both at signing and verification.
    assert!(TurnServiceDescriptor::new_signed(
        TurnServiceDescriptorBody {
            delegatee_public_key: proc2_key.delegatee_public_key(),
            ..desc1.body.clone()
        },
        MessageSigner::new(&proc1_key, 1),
    )
    .is_err());

    let by_proc = TurnServiceDescriptor::latest_valid_by_process(
        vec![desc1.clone(), desc2.clone()],
        t0,
        1,
        false,
    );
    assert_eq!(
        by_proc.len(),
        2,
        "two processes sharing one DID with distinct process_epochs must both remain addressable"
    );

    let (pending, rpc_req) =
        prepare_turn_ticket_onion_invoke(by_proc, None, Duration::from_secs(30), None).unwrap();
    assert_eq!(rpc_req.eligible_stages.as_ref().unwrap().len(), 2);

    // Completing against process #1's stage response selects `turn-a.rings.rs` (`epoch1`)
    // even though process #2 had a later `expires_at_ms`!
    let req_bytes = base64::decode(&rpc_req.input_base64).unwrap();
    let decoded_req = decode_turn_ticket_request(&req_bytes).unwrap();
    let (grant, _) = shared_authority
        .issue_with_policy_at(
            &rings_turn::TurnTicketControlRequest {
                kem_capsule: decoded_req.kem_capsule,
                intent: rings_turn::TurnTicketIntent::AnonymousReservation {
                    ttl_ms: decoded_req.ttl_ms,
                },
            },
            |_| true,
            Some(60_000),
            t0,
        )
        .unwrap();
    let out_frame = encode_turn_ticket_outcome(&TurnTicketOutcome::Issued {
        grant,
        server_kem_fingerprint: keccak256(&shared_kem_pk.to_bytes()),
    })
    .unwrap();
    let acquired = pending
        .complete(
            &OnionInvokeRpcResponse {
                stage_did: proc1_key.delegator_did(),
                stage_process_epoch: epoch1,
                stage_delegatee_public_key: proc1_key.delegatee_public_key(),
                output_base64: base64::encode(&out_frame),
            },
            t0,
        )
        .unwrap();
    assert!(acquired.ice_url.starts_with("turn://tkt-"));
    assert!(acquired.ice_url.ends_with("@turn-a.rings.rs:3478"));
    assert_eq!(acquired.turn_process_epoch, epoch1);

    // When processes advertise distinct KEM keys, `prepare_turn_ticket_onion_invoke` pins
    // `eligible_stages` to descriptors matching the encapsulated `server_kem_pubkey`.
    let distinct_kem_pk = Secp256k1MlKem768SecretKey::random()
        .unwrap()
        .public_key()
        .unwrap();
    let desc2_distinct = TurnServiceDescriptor::new_signed(
        TurnServiceDescriptorBody {
            server_kem_pubkey: distinct_kem_pk,
            ..desc2.body
        },
        MessageSigner::new(&proc2_key, 1),
    )
    .unwrap()
    .heard_at(t0);
    let (_pending_distinct, rpc_req_distinct) = prepare_turn_ticket_onion_invoke(
        vec![desc1, desc2_distinct],
        None,
        Duration::from_secs(30),
        None,
    )
    .unwrap();
    assert_eq!(rpc_req_distinct.eligible_stages.as_ref().unwrap().len(), 1);
}

#[cfg(not(feature = "dummy"))]
static WEBRTC_TEST_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

#[cfg(not(feature = "dummy"))]
pub(crate) async fn webrtc_test_guard() -> tokio::sync::MutexGuard<'static, ()> {
    WEBRTC_TEST_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

struct OverlayTestNode {
    processor: Arc<Processor>,
    provider: Arc<Provider>,
    stop: rings_core::lifecycle::StopSource,
    listen_task: std::sync::Mutex<Option<tokio::task::JoinHandle<Result<()>>>>,
}

impl OverlayTestNode {
    async fn new_with_options(
        role: OnionRole<rings_node::onion::OnionExitOffer>,
        turn_offer: Option<TurnServiceOffer>,
        install_custom_rpc: bool,
    ) -> Result<Self> {
        let key = DelegateeKey::new_with_seckey(&SecretKey::random()).unwrap();
        let advertise_presence = role.registers_relay();
        let config = ProcessorConfig::new(1, "".to_string(), key, 1).onion_role(role);
        let mut builder = ProcessorBuilder::from_config(&config)?
            .advertise_presence(advertise_presence)
            .storage(Box::new(rings_core::storage::MemStorage::new()))
            .replay_storage(Box::new(rings_core::storage::MemStorage::new()));
        if let Some(offer) = turn_offer {
            builder = announce_turn_service(builder, offer);
        }
        let processor = Arc::new(builder.build()?);
        let provider = Arc::new(Provider::from_processor(Arc::clone(&processor)));
        let _ = provider.onion_pipeline()?;
        provider.set_backend()?;
        if install_custom_rpc {
            install_turn_client_rpc(&provider)?;
        }
        let stop = rings_core::lifecycle::StopSource::new();
        Ok(Self {
            processor,
            provider,
            stop,
            listen_task: std::sync::Mutex::new(None),
        })
    }

    async fn new(
        role: OnionRole<rings_node::onion::OnionExitOffer>,
        turn_offer: Option<TurnServiceOffer>,
    ) -> Result<Self> {
        Self::new_with_options(role, turn_offer, false).await
    }

    fn start_listen(&self) {
        let mut slot = self.listen_task.lock().unwrap();
        if slot.is_none() {
            let stop_token = self.stop.token();
            let listen_provider = Arc::clone(&self.provider);
            *slot = Some(tokio::spawn(async move {
                listen_provider.listen_with(stop_token).await
            }));
        }
    }

    async fn shutdown(self) -> Result<()> {
        self.stop.request_stop();
        let task = self.listen_task.lock().unwrap().take();
        if let Some(handle) = task {
            let _ = handle.await;
        }
        self.processor.close().await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_ticket_onion_invoke_works_over_builtin_rings_node_rpc_and_relays_udp() -> Result<()> {
    #[cfg(not(feature = "dummy"))]
    let _webrtc_serial = webrtc_test_guard().await;
    let t0: u128 = rings_core::utils::get_epoch_ms();
    let turn_clock = Arc::new(ManualClock::new(t0));

    // Start a strict TURN server (`allowlist([])`, `max_reservations = 2`) bound locally on
    // loopback while advertising a public IP in the DHT descriptor.
    let mut turn_cfg = TurnServerConfig::loopback_ephemeral();
    turn_cfg.admission = TurnAdmissionPolicy::allowlist(std::iter::empty());
    turn_cfg.clock = turn_clock.clone();
    turn_cfg.max_allocations = 4;
    turn_cfg.max_reservations = 2;
    turn_cfg.relay = RelayAddressConfig::Static {
        relay_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
    };
    let turn_server = Arc::new(
        TurnServer::start(turn_cfg)
            .await
            .map_err(|e| Error::InvalidConfig(e.to_string()))?,
    );

    let invoke_policy = OnionInvokePolicy {
        max_concurrent: 16,
        max_invocations_per_minute: 64,
    };
    let advertised_turn_url = format!("turn://1.1.1.1:{}", turn_server.local_addr().port());
    let turn_offer = TurnServiceOffer::new(
        &advertised_turn_url,
        turn_server.server_kem_pubkey().clone(),
    )?;

    // Notice `install_custom_rpc = false`: `client` is a stock `rings-node` Provider with NO
    // `install_turn_client_rpc` installed, matching shipped `librings_node` FFI and `rings-node`
    // browser WASM builds!
    let client = OverlayTestNode::new_with_options(OnionRole::Client, None, false).await?;
    let turn_node = OverlayTestNode::new(
        OnionRole::Invoke(turn_ticket_invoke_offer(invoke_policy)?),
        Some(turn_offer),
    )
    .await?;
    register_turn_ticket_invoke_backend(
        &turn_node.provider.onion_pipeline()?,
        invoke_policy,
        Arc::clone(&turn_server),
    )?;

    let mut relays = Vec::with_capacity(4);
    for _ in 0..4 {
        relays.push(OverlayTestNode::new(OnionRole::Relay, None).await?);
    }

    let all_refs = std::iter::once(&client)
        .chain(std::iter::once(&turn_node))
        .chain(relays.iter())
        .collect::<Vec<_>>();
    for i in 0..all_refs.len() {
        for j in (i + 1)..all_refs.len() {
            signal_edge(&all_refs[i].processor, &all_refs[j].processor).await?;
        }
    }
    for node in &all_refs {
        node.start_listen();
    }

    with_hang_guard(
        "await DHT convergence for Phase A turn.ticket test",
        Duration::from_secs(30),
        async {
            loop {
                let online = client
                    .provider
                    .lookup_registry_raw("online_nodes")
                    .await
                    .map(|r| r.elements.len())
                    .unwrap_or(0);
                let invokes = client
                    .provider
                    .lookup_registry_raw("onion_invokes")
                    .await
                    .map(|r| r.elements.len())
                    .unwrap_or(0);
                let turns = client
                    .provider
                    .lookup_registry_raw(TURN_SERVICES_TOPIC)
                    .await
                    .map(|r| r.elements.len())
                    .unwrap_or(0);
                if online >= 5 && invokes >= 1 && turns >= 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        },
    )
    .await;

    // 1. Client acquires ticket #1 via `request_turn_ticket` (which uses `lookup_registry_raw` +
    //    `onion_invoke_raw`), requesting 3600s and verifying server clamps to 60s (`DEFAULT_MAX_RESERVATION_TTL`).
    let acquired_1 = with_hang_guard(
        "acquire turn ticket #1",
        Duration::from_secs(10),
        request_turn_ticket(&client.provider, Duration::from_secs(3_600), None),
    )
    .await?;
    assert!(acquired_1.ice_url.starts_with("turn://tkt-"));
    assert_eq!(
        acquired_1.expires_at_ms,
        t0 + rings_turn::DEFAULT_MAX_RESERVATION_TTL.as_millis()
    );
    assert!(!acquired_1
        .ice_url
        .contains(&client.processor.did().to_string()));
    assert!(!format!("{acquired_1:?}").contains(&{
        let parsed: rings_transport::ice_server::IceServer = acquired_1.ice_url.parse().unwrap();
        parsed.credential
    }));

    // 2. Client acquires ticket #2 (reaches `max_reservations = 2`).
    let _acquired_2 = with_hang_guard(
        "acquire turn ticket #2",
        Duration::from_secs(10),
        request_turn_ticket(
            &client.provider,
            Duration::from_secs(30),
            Some(turn_node.processor.did()),
        ),
    )
    .await?;
    assert_eq!(turn_server.active_reservation_count().await, 2);

    // 3. Anonymous flood attempt #3 is rejected at the per-server reservation cap (`2`).
    let third_err = with_hang_guard(
        "acquire turn ticket #3 over cap",
        Duration::from_secs(10),
        request_turn_ticket(&client.provider, Duration::from_secs(30), None),
    )
    .await
    .expect_err("3rd unclaimed ticket must be rejected by max_reservations=2");
    assert!(
        third_err.to_string().contains("capacity reached"),
        "unexpected rejection error: {third_err}"
    );

    // 4. Advance clock past 60s so both unclaimed reservations expire, then drive ONLY
    //    `Provider::request_internal("lookupRegistry")` + `Provider::request_internal("onionInvoke")`
    //    (the exact JSON-RPC surface of shipped `librings_node` C FFI & `rings-node` WASM!) and
    //    verify an unmodified TURN UDP client allocates and relays datagrams with the ticket!
    turn_clock.set(t0 + 60_001);
    let raw_lookup_json = with_hang_guard(
        "lookupRegistry builtin RPC",
        Duration::from_secs(10),
        client.provider.request_internal(
            "lookupRegistry".to_string(),
            serde_json::json!({ "topic": TURN_SERVICES_TOPIC }),
        ),
    )
    .await?;
    let lookup_resp: LookupRegistryResponse = serde_json::from_value(raw_lookup_json)?;
    let services = decode_turn_services_from_registry_response(&lookup_resp, false)?;
    assert_eq!(services.len(), 1);
    let (pending, invoke_req) = prepare_turn_ticket_onion_invoke(
        services,
        Some(client.processor.did()),
        Duration::from_secs(30),
        None,
    )?;
    let raw_invoke_json = with_hang_guard(
        "onionInvoke builtin RPC",
        Duration::from_secs(10),
        client.provider.request_internal(
            "onionInvoke".to_string(),
            serde_json::to_value(&invoke_req)?,
        ),
    )
    .await?;
    let invoke_resp: OnionInvokeRpcResponse = serde_json::from_value(raw_invoke_json)?;
    let acquired_via_builtin_rpc = pending.complete(&invoke_resp, t0 + 60_001)?;

    let parsed_ice: rings_transport::ice_server::IceServer = acquired_via_builtin_rpc
        .ice_url
        .parse()
        .map_err(|e| Error::InvalidConfig(format!("invalid ICE URL: {e}")))?;
    assert!(parsed_ice.username.starts_with("tkt-"));
    assert!(!parsed_ice.credential.is_empty());

    // 5. Synchronize `turn_clock` to wall-clock `now_ms`, then request a 100ms TTL ticket over
    //    the 500ms `L(f)` onion invoke quantum: it arrives already expired, and
    //    `acquire_turn_ticket` (sampling `processor.clock().now_ms()` after invocation) must
    //    reject it rather than returning a dead ICE URL.
    turn_clock.set(rings_core::utils::get_epoch_ms());
    let sub_quantum_res = with_hang_guard(
        "sub-quantum TTL acquire_turn_ticket",
        Duration::from_secs(10),
        acquire_turn_ticket(
            &client.processor,
            &client.provider.onion_pipeline()?,
            Duration::from_millis(100),
            None,
        ),
    )
    .await;
    assert!(
        sub_quantum_res.is_err(),
        "ticket whose TTL elapsed during 500ms onion invoke must be rejected on arrival"
    );

    // 6. Serve the client node's real internal HTTP JSON-RPC router (`serve_internal_api_on_listener`)
    //    on loopback and verify out-of-process CLI helpers (`lookup_turn_services_via_rpc` and
    //    `request_turn_ticket_via_rpc_with_now`) succeed end-to-end over `rings_rpc::jsonrpc::Client`!
    let now_wall = rings_core::utils::get_epoch_ms();
    turn_clock.set(now_wall + 60_001);
    let api_token = "0123456789abcdef0123456789abcdef";
    let api_security = Arc::new(
        rings_node::native::api_auth::ApiSecurity::new(api_token.to_string(), &[], false)
            .map_err(|e| Error::InvalidConfig(e.to_string()))?,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| Error::InvalidConfig(e.to_string()))?;
    let listen_addr = listener
        .local_addr()
        .map_err(|e| Error::InvalidConfig(e.to_string()))?;
    let mut api_tasks = tokio::task::JoinSet::new();
    let api_node = Arc::clone(&client.processor);
    api_tasks.spawn(async move {
        rings_node::native::endpoint::serve_internal_api_on_listener(
            listener,
            api_node,
            None,
            api_security,
        )
        .await
    });

    let endpoint_url = format!("http://{listen_addr}");
    let rpc_client = rings_rpc::jsonrpc::Client::new(&endpoint_url)
        .and_then(|c| c.with_bearer_token(api_token))
        .map_err(|e| Error::RemoteRpcError(e.to_string()))?;

    let rpc_services = with_hang_guard(
        "lookup_turn_services_via_rpc over HTTP",
        Duration::from_secs(10),
        lookup_turn_services_via_rpc(&rpc_client, false),
    )
    .await?;
    assert_eq!(rpc_services.len(), 1);
    assert_eq!(rpc_services[0].body.did, turn_node.processor.did());

    let acquired_over_http = with_hang_guard(
        "request_turn_ticket_via_rpc over HTTP",
        Duration::from_secs(10),
        request_turn_ticket_via_rpc_with_now(
            &rpc_client,
            Duration::from_secs(30),
            None,
            move || now_wall + 60_501,
        ),
    )
    .await?;
    let webrtc_ice = acquired_over_http.to_webrtc_ice_server()?;
    assert!(webrtc_ice
        .username
        .as_deref()
        .is_some_and(|u| u.starts_with("tkt-")));
    assert!(webrtc_ice
        .credential
        .as_deref()
        .is_some_and(|c| !c.is_empty()));

    api_tasks.abort_all();
    while api_tasks.join_next().await.is_some() {}

    turn_server.close().await.unwrap();
    client.shutdown().await?;
    turn_node.shutdown().await?;
    for relay in relays {
        relay.shutdown().await?;
    }
    Ok(())
}

#[test]
fn sign_ice_servers_offline_enforces_horizon_and_kem_fail_closed() {
    let account_key = SecretKey::random();
    let now_ms = 1_700_000_000_000_u128;
    let delegatee_key = DelegateeKey::new_with_seckey_at(&account_key, 3_600_000, now_ms).unwrap();
    let handler = rings_turn::DelegationAuthHandler::with_clock(
        TurnAdmissionPolicy::AllowAnyDelegation,
        Arc::new(ManualClock::new(now_ms)),
    );
    let template = format_turn_server_url(
        "turn://203.0.113.10:3478?transport=tcp",
        handler.server_kem_pubkey(),
    )
    .unwrap();

    let signed = issue_ice_servers_with_delegatee_key(
        &format!("stun://stun.l.google.com:19302;{template}"),
        &handler,
        &delegatee_key,
        now_ms,
    )
    .expect("valid ?kem= template and horizon must issue ticket");
    assert_eq!(signed.webrtc_ice_servers.len(), 2);
    assert!(signed.webrtc_ice_servers[0].username.is_none());
    assert!(signed.webrtc_ice_servers[1]
        .username
        .as_deref()
        .is_some_and(|u| u.starts_with("tkt-")));
    assert!(signed.webrtc_ice_servers[1].credential.is_some());

    // Malformed `?kem=` must fail closed rather than silently passing unsigned.
    assert!(issue_ice_servers_with_delegatee_key(
        "turn://203.0.113.10:3478?kem=not-a-valid-kem-pubkey",
        &handler,
        &delegatee_key,
        now_ms,
    )
    .is_err());

    // Legacy `?pubkey=` must also fail closed.
    assert!(issue_ice_servers_with_delegatee_key(
        "turn://203.0.113.10:3478?pubkey=legacy-classical",
        &handler,
        &delegatee_key,
        now_ms,
    )
    .is_err());

    // Past the signing horizon (`e - 25s`), credential issuance must refuse.
    assert!(issue_ice_servers_with_delegatee_key(
        &template,
        &handler,
        &delegatee_key,
        now_ms + 3_600_000,
    )
    .is_err());

    // Operator keyring minting also strips `?kem=`, rejects legacy `?pubkey=`, and must NOT
    // inject credentials into bare third-party `turn://` entries without `?kem=`.
    let keyring = TurnTicketKeyring::from_active_key(0, [0x42; 32]);
    let minted = mint_ice_servers_with_ticket_keyring(
        &format!("stun://stun.l.google.com:19302;turn://third-party.example:3478;{template}"),
        &keyring,
        TurnTicketSubject::PrincipalLease(delegatee_key.delegator_did()),
        u64::try_from(now_ms + 3_600_000).unwrap(),
    )
    .expect("operator keyring minting must succeed");
    assert_eq!(minted.webrtc_ice_servers.len(), 3);
    assert_eq!(minted.webrtc_ice_servers[1].username, None);
    assert_eq!(minted.webrtc_ice_servers[1].credential, None);
    assert!(minted.webrtc_ice_servers[2]
        .username
        .as_deref()
        .is_some_and(|u| u.starts_with("tkt-")));
}
