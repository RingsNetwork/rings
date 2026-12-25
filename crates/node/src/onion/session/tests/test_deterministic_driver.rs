//! Deterministic replay and zero-sleep driver tests for [`OnionClientSession`], [`OnionLoopClient`],
//! [`dial::open_with_capabilities`], and the cross-crate [`ManualClock`] / [`SharedRng`] seams.

use std::sync::Arc;
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
use std::time::Duration;

use bytes::Bytes;
use futures::channel::mpsc;
use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
use rings_core::ecc::SecretKey;
use rings_core::utils::Clock;
use rings_core::utils::ManualClock;
use rings_core::utils::SharedRng;

use super::CLASS;
use super::NOW_MS;
use super::TARGET;
use crate::mail::descriptor::MailRecipient;
use crate::mail::envelope::seal as seal_mail;
use crate::onion::circuit::OnionClientTags;
use crate::onion::circuit::OnionIdleFloor;
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
use crate::onion::circuit::OnionLink;
use crate::onion::circuit::OnionLinkSender;
use crate::onion::circuit::OnionLoopClient;
use crate::onion::circuit::OnionReply;
use crate::onion::session::client::OnionClientFailure;
use crate::onion::session::client::OnionClientSession;
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
use crate::onion::session::client::OnionCreditWindow;
use crate::onion::session::client::ONION_SESSION_DEADLINE_MS;
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
use crate::onion::session::dial;
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
use crate::onion::session::dial::OnionSessionRequest;
use crate::onion::session::OnionSessionId;
use crate::onion::tests::fixture::fixture_route_hop;
use crate::onion::tests::fixture::fixture_secret;
use crate::onion::tests::fixture::session_loop;
use crate::onion::OnionProcessEpoch;
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
use crate::onion::OnionProxyTarget;
use crate::onion::OnionRoute;
use crate::onion::OnionServiceName;
use crate::tests::exit_descriptor::ExitDescriptorFixture;

const EPOCH: OnionProcessEpoch = OnionProcessEpoch::new([0x5a; 16]);

fn fixture_route(now_ms: u128) -> OnionRoute {
    let keys = [1_u8, 2, 3, 4].map(|seed| {
        DelegateeKey::new_with_seckey(&fixture_secret(seed)).expect("fixture delegation")
    });
    let hops = session_loop([
        fixture_route_hop(&keys[0], EPOCH),
        fixture_route_hop(&keys[1], EPOCH),
        fixture_route_hop(&keys[2], EPOCH),
        fixture_route_hop(&keys[3], EPOCH),
    ]);
    let exit = ExitDescriptorFixture::offline(&keys[2], EPOCH, now_ms, now_ms + 300_000)
        .expect("fixture exit")
        .sign()
        .expect("signed fixture exit");
    OnionRoute::new(OnionServiceName::tcp(), hops, exit)
}

#[test]
fn test_seeded_rng_and_manual_clock_replay_session_ids_surbs_and_mail_seals() {
    let route = fixture_route(NOW_MS);
    let recipient_key = DelegateeKey::new_with_seckey(&fixture_secret(9)).expect("recipient key");
    let recipient = MailRecipient {
        did: recipient_key.delegator_did(),
        encryption_key: recipient_key.kem_public_key().expect("recipient kem key"),
    };

    let run_trace = |seed: u64| {
        let clock = ManualClock::new(NOW_MS);
        let shared_clock = Arc::new(clock.clone());
        let rng = SharedRng::seed_from_u64(seed);

        let session_id = OnionSessionId::from_rng(&mut rng.lock_rng());
        let mut session = OnionClientSession::with_clock(Bytes::from_static(TARGET), &clock);
        let open_frame = session
            .data(Bytes::from_static(b"GET / HTTP/1.1\r\n\r\n"))
            .expect("open data frame")
            .encode(CLASS)
            .expect("encodes")
            .to_vec();

        let tags = OnionClientTags::default();
        let link_sender = OnionLinkSender::new_with_rng(OnionIdleFloor::DEFAULT, rng.clone());
        let loops = OnionLoopClient::new_with_capabilities(
            Did::from(99_u32),
            tags,
            link_sender,
            shared_clock,
            rng.clone(),
        );
        let (sink, _replies) = mpsc::channel::<OnionReply>(8);
        let (surbs, _tags, expiry) = loops
            .surbs(&route, CLASS, 4, &sink)
            .expect("deterministic surbs");
        let credit_frame = session
            .credit(surbs)
            .expect("credit frame")
            .encode(CLASS)
            .expect("encodes")
            .to_vec();

        // Advance ManualClock without any wall-clock sleep: session stays live before 2V and
        // fails closed at 2V.
        clock.advance(ONION_SESSION_DEADLINE_MS - 1);
        assert_eq!(session.expire(clock.now_ms()), Ok(()));
        clock.advance(1);
        assert_eq!(
            session.expire(clock.now_ms()),
            Err(OnionClientFailure::Silent)
        );

        // Mail seal determinism under the same SharedRng capability used by MailGateway::deliver.
        let sealed = seal_mail(
            b"Subject: Replay\r\n\r\nDeterministic body",
            &recipient,
            &mut rng.lock_rng(),
        )
        .expect("mail seals");

        (
            session_id,
            open_frame,
            expiry,
            credit_frame,
            sealed.mail_id,
            sealed.elements,
        )
    };

    let first = run_trace(1230);
    let second = run_trace(1230);
    let different = run_trace(1231);

    assert_eq!(
        first, second,
        "identical seed + ManualClock must replay byte-for-byte"
    );
    assert_ne!(
        first, different,
        "different seeds must produce distinct protocol artifacts"
    );
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
#[tokio::test(start_paused = true)]
async fn test_session_driver_and_cross_crate_dummy_clock_advance_without_wall_clock_sleeps() {
    use rings_core::dht::delivery::NextHop;
    use rings_core::dummy_simulation::DummySimulationGuard;
    use rings_core::message::HandlerCtx;
    use rings_core::message::Message;
    use rings_core::message::MessagePayload;
    use rings_core::message::MessageSigner;
    use rings_core::message::Principal;
    use rings_core::utils::get_epoch_ms;

    use crate::extension::ext::Scope;
    use crate::onion::circuit::ONION_CIRCUIT_NAMESPACE;
    use crate::provider::Provider;
    use crate::tests::test_processor_builder;
    use crate::tests::test_processor_config;
    use crate::tests::TEST_NETWORK_ID;

    let initial_ms = 1_700_000_000_000_u128;
    let guard = DummySimulationGuard::enter(1230, initial_ms).expect("guard installs");
    assert_eq!(
        get_epoch_ms(),
        initial_ms,
        "cross-crate dummy clock override must apply"
    );

    let clock = guard.shared_clock();
    let rng = guard.shared_rng();

    // Verify HandlerCtx in rings-node reads the shared ManualClock without wall-clock sleeps.
    let node_sk = SecretKey::random_with_rng(&mut rng.lock_rng());
    let sender_del = DelegateeKey::new_with_seckey(&node_sk).expect("delegation at initial_ms");
    let self_did = sender_del.delegator_did();
    let payload = MessagePayload::new_send_with_sequence(
        Message::custom(b"node-ctx-check").expect("custom msg"),
        MessageSigner::new(&sender_del, TEST_NETWORK_ID),
        NextHop::toward(self_did),
        self_did,
        0,
        None,
    )
    .expect("signed payload");
    let ctx = HandlerCtx::new_with_clock(&payload, Principal::Unbound, clock.as_ref());
    assert_eq!(ctx.now_ms(), initial_ms);

    // Build a client processor + scope wired with the deterministic clock and RNG.
    let config = test_processor_config(&node_sk, 0);
    let processor = Arc::new(
        test_processor_builder(&config)
            .clock(clock.clone())
            .rng(rng.clone())
            .build()
            .expect("processor builds"),
    );
    let provider = Provider::from_processor(Arc::clone(&processor));
    let scope = Scope::new(
        provider.extensions().core().clone(),
        ONION_CIRCUIT_NAMESPACE.to_string(),
    );

    let hop_keys = [1_u8, 2, 3, 4].map(|seed| {
        DelegateeKey::new_with_seckey(&fixture_secret(seed)).expect("fixture delegation")
    });
    let guard_did = hop_keys[0].delegator_did();
    let hops = session_loop([
        fixture_route_hop(&hop_keys[0], EPOCH),
        fixture_route_hop(&hop_keys[1], EPOCH),
        fixture_route_hop(&hop_keys[2], EPOCH),
        fixture_route_hop(&hop_keys[3], EPOCH),
    ]);
    let exit_desc =
        ExitDescriptorFixture::offline(&hop_keys[2], EPOCH, initial_ms, initial_ms + 600_000)
            .expect("exit fixture")
            .sign()
            .expect("signed exit");
    let route = OnionRoute::new(OnionServiceName::tcp(), hops, exit_desc);

    let tags = OnionClientTags::default();
    let link_sender = OnionLinkSender::new_with_rng(OnionIdleFloor::DEFAULT, rng.clone());
    link_sender
        .open(scope.clone(), OnionLink::new(guard_did))
        .expect("guard lane opens");
    let loops = OnionLoopClient::new_with_capabilities(
        processor.did(),
        tags,
        link_sender,
        clock.clone(),
        rng.clone(),
    );

    let request = OnionSessionRequest {
        route,
        symbol: OnionServiceName::tcp(),
        target: OnionProxyTarget::parse_authority("example.com:443").expect("valid target"),
        class: CLASS,
        window: OnionCreditWindow::new(16),
    };

    let driver_clock = clock.clone();
    #[allow(clippy::disallowed_methods)]
    let open_fut = tokio::spawn(async move {
        dial::open_with_capabilities(loops, scope, request, driver_clock, &rng).await
    });
    tokio::task::yield_now().await;

    // Advance 50 seconds of simulated protocol + Tokio timer time in 0 ms wall-clock time.
    guard
        .advance(Duration::from_secs(50))
        .await
        .expect("advance succeeds");
    let open_res = open_fut.await.expect("task joins");
    assert!(
        open_res.is_err(),
        "unanswered session open must fail deterministically without wall-clock sleeps"
    );
    assert_eq!(ctx.now_ms(), initial_ms + 50_000);
}

/// Regression test (#1404, #1410): `Scope::refresh_onion_route` reads updated `ONLINE_NODES_TOPIC`
/// and `ONION_EXITS_TOPIC` descriptors from the node's DHT storage and updates a live route's hop
/// KEM keys in place.
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
#[tokio::test(start_paused = true)]
async fn test_scope_refresh_onion_route_updates_rotated_relay_and_exit_kem_keys() {
    use rings_core::dummy_simulation::DummySimulationGuard;

    use crate::descriptor::SignedDescriptor;
    use crate::extension::ext::Scope;
    use crate::onion::circuit::ONION_CIRCUIT_NAMESPACE;
    use crate::onion::ONION_EXITS_TOPIC;
    use crate::online::OnlineNodeCapabilities;
    use crate::online::OnlineNodeDescriptor;
    use crate::online::OnlineNodeDescriptorBody;
    use crate::online::OnlineNodeType;
    use crate::online::ONLINE_NODES_TOPIC;
    use crate::processor::Processor;
    use crate::provider::Provider;
    use crate::tests::test_processor_builder;
    use crate::tests::test_processor_config;
    use crate::tests::TEST_NETWORK_ID;

    let now_ms = 1_700_000_000_000_u128;
    let guard = DummySimulationGuard::enter(1410, now_ms).expect("guard installs");
    let clock = guard.shared_clock();
    let client_sk = SecretKey::random();
    let config = test_processor_config(&client_sk, 0);
    let processor = Arc::new(
        test_processor_builder(&config)
            .clock(clock)
            .build()
            .expect("client processor"),
    );
    let provider = Provider::from_processor(Arc::clone(&processor));
    let scope = Scope::new(
        provider.extensions().core().clone(),
        ONION_CIRCUIT_NAMESPACE.to_string(),
    );

    let accounts: [SecretKey; 4] = std::array::from_fn(|_| SecretKey::random());
    let keys_v1: [DelegateeKey; 4] = std::array::from_fn(|i| {
        DelegateeKey::new_with_seckey_at(&accounts[i], 3_600_000, now_ms).expect("v1 key")
    });
    let hops_v1 = session_loop([
        fixture_route_hop(&keys_v1[0], EPOCH),
        fixture_route_hop(&keys_v1[1], EPOCH),
        fixture_route_hop(&keys_v1[2], EPOCH),
        fixture_route_hop(&keys_v1[3], EPOCH),
    ]);
    let exit_v1 = ExitDescriptorFixture {
        network_id: TEST_NETWORK_ID,
        ..ExitDescriptorFixture::offline(&keys_v1[2], EPOCH, now_ms, now_ms + 300_000)
            .expect("exit v1")
    }
    .sign()
    .expect("sign exit v1");
    let route_v1 = OnionRoute::new(OnionServiceName::tcp(), hops_v1, exit_v1);

    // Rotate guard (`0`) and exit (`2`) at the same `EPOCH` and store refreshed descriptors.
    let rotated_guard =
        DelegateeKey::new_with_seckey_at(&accounts[0], 3_600_000, now_ms + 60_000).expect("g v2");
    let rotated_exit =
        DelegateeKey::new_with_seckey_at(&accounts[2], 3_600_000, now_ms + 60_000).expect("h v2");
    let dht_mode = processor.swarm.dht_protocol_mode();
    let sign_online = |key: &DelegateeKey| {
        let kem_pk = crate::onion::tests::fixture::fixture_kem_for_delegatee(key)
            .public_key()
            .expect("kem pk");
        OnlineNodeDescriptor::new_signed(
            OnlineNodeDescriptorBody {
                did: key.delegator_did(),
                public_key: key.delegation().delegator_verification_pubkey().unwrap(),
                delegatee_public_key: key.delegatee_public_key(),
                kem_public_key: kem_pk,
                node_type: OnlineNodeType::Native,
                network_id: dht_mode.network_id,
                storage_redundancy: dht_mode.storage_redundancy,
                dht_virtual_nodes: dht_mode.dht_virtual_nodes,
                capabilities: OnlineNodeCapabilities {
                    onion_relay: Some(EPOCH),
                    ..OnlineNodeCapabilities::default()
                },
                started_at_ms: 1,
                fresh_for_ms: 90_000,
                expires_at_ms: u64::try_from(now_ms + 300_000).unwrap(),
                endpoint_hint: None,
                version: "test".to_string(),
            },
            rings_core::message::MessageSigner::new(key, dht_mode.network_id),
        )
        .unwrap()
        .heard_at(now_ms + 60_000)
    };
    let online_descs = vec![
        sign_online(&rotated_guard),
        sign_online(&keys_v1[1]),
        sign_online(&rotated_exit),
        sign_online(&keys_v1[3]),
    ];
    let exit_v2 = ExitDescriptorFixture {
        network_id: dht_mode.network_id,
        ..ExitDescriptorFixture::offline(&rotated_exit, EPOCH, now_ms + 60_000, now_ms + 360_000)
            .expect("exit v2")
    }
    .sign()
    .expect("sign exit v2");

    guard
        .advance(Duration::from_secs(60))
        .await
        .expect("advance to rotation instant");

    processor
        .storage_store(Processor::registry_entry(ONLINE_NODES_TOPIC, online_descs).unwrap())
        .await
        .expect("store online_nodes");
    processor
        .storage_store(Processor::registry_entry(ONION_EXITS_TOPIC, vec![exit_v2.clone()]).unwrap())
        .await
        .expect("store onion_exits");

    let refreshed = crate::onion::directory::refresh_onion_route_from_scope(&scope, &route_v1)
        .await
        .expect("route refresh succeeds");
    assert_eq!(
        refreshed.hops().guard().delegatee_public_key,
        rotated_guard.delegatee_public_key()
    );
    assert_eq!(
        refreshed.hops().terminal().delegatee_public_key,
        rotated_exit.delegatee_public_key()
    );
    assert_eq!(refreshed.exit(), &exit_v2);
}
