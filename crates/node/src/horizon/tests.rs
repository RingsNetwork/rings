//! Unit and Stateright lockstep tests for [`super::DelegationHorizon`] and [`super::SessionKeyRing`].

use rings_core::delegation::DelegateeKey;
use rings_core::ecc::SecretKey;
use rings_core::swarm::signing_horizon_ms;

use super::DelegationHorizon;
use super::SessionKeyRing;
use super::SigningState;
use super::ONION_KEM_ROTATION_GRACE_MS;
use super::SIGNING_HORIZON_LEAD_MS;
use crate::error::Error;

/// The states follow the diagram: `Mute` exactly when not signing, `Expiring` only within the
/// lead, and no instant goes back to an earlier state, around the lead's start and the
/// horizon of an expiry well past both.
#[test]
fn test_states_follow_the_horizon_and_never_go_back() {
    let expires_at_ms = 10 * SIGNING_HORIZON_LEAD_MS;
    let horizon = DelegationHorizon::expiring_at(expires_at_ms);
    let h = horizon.horizon_ms();
    assert_eq!(h, signing_horizon_ms(expires_at_ms));
    let rank = |state| match state {
        SigningState::Signing { .. } => 0,
        SigningState::Expiring { .. } => 1,
        SigningState::Mute => 2,
    };
    let lead_start = h - SIGNING_HORIZON_LEAD_MS;
    let instants = [
        0,
        lead_start - 1,
        lead_start,
        lead_start + 1,
        h - 1,
        h,
        h + 1,
    ];
    let states = instants.map(|now| horizon.state_at(now));
    assert_eq!(states.map(rank), [0, 0, 1, 1, 1, 2, 2]);
    assert_eq!(states[4], SigningState::Expiring { remaining_ms: 1 });
    for (now, state) in instants.into_iter().zip(states) {
        assert_eq!(state == SigningState::Mute, !horizon.signs_at(now));
    }
}

/// A process starts only while it signs: one instant before the horizon it starts, and at
/// the horizon, which a delegation with exactly `Δ` left reaches at once, it is refused
/// with the horizon named.
#[test]
fn test_a_process_starts_only_before_its_horizon() {
    let horizon = DelegationHorizon::expiring_at(10 * SIGNING_HORIZON_LEAD_MS);
    let h = horizon.horizon_ms();
    assert!(horizon.admitted_at(h - 1).is_ok());
    for now_ms in [h, h + 1] {
        assert!(matches!(
            horizon.admitted_at(now_ms),
            Err(Error::DelegationHorizonReached { horizon_ms, .. }) if horizon_ms == h
        ));
    }
}

/// Laws (**Monotone horizon** and **No unsigned gap**, #1153): `SessionKeyRing::renew_with`
/// refuses any key that shortens or stalls `h`, or changes the delegator DID, while a valid
/// renewal advances `h' > h`, keeps a verifying delegation across `[renewal, e)`, and retains
/// the previous key for decryption until its expiry `e`.
#[test]
fn test_session_key_ring_enforces_monotone_horizon_and_no_unsigned_gap() {
    let delegator = SecretKey::random();
    let other_delegator = SecretKey::random();
    let t0: u128 = 1_800_000_000_000;
    let ttl_ms = u64::try_from(4 * SIGNING_HORIZON_LEAD_MS).unwrap_or(u64::MAX);
    let initial = match DelegateeKey::new_with_seckey_at(&delegator, ttl_ms, t0) {
        Ok(key) => key,
        Err(error) => panic!("initial key mint must succeed: {error}"),
    };
    let initial_pubkey = initial.delegatee_public_key();
    let initial_expires = initial.delegation().expires_at_ms();
    let ring = SessionKeyRing::new(initial);
    let initial_kem_pubkey = ring.onion_kem_public_key();
    let h0 = ring.horizon().horizon_ms();
    let renew_ms = h0 - SIGNING_HORIZON_LEAD_MS;

    // Same or earlier horizon (`h' <= h`) is rejected and leaves the active key untouched.
    let non_advancing = match DelegateeKey::new_with_seckey_at(&delegator, ttl_ms, t0) {
        Ok(key) => key,
        Err(error) => panic!("non-advancing key mint must succeed: {error}"),
    };
    assert!(matches!(
        ring.renew_with(renew_ms, |_| Ok(non_advancing), |_, _| Ok(())),
        Err(Error::DelegationHorizonReached { horizon_ms, .. }) if horizon_ms == h0
    ));
    assert_eq!(ring.rotation_counts(), (0, 1));
    assert_eq!(ring.current().delegatee_public_key(), initial_pubkey);
    assert_eq!(ring.onion_kem_public_key(), initial_kem_pubkey);

    // Wrong delegator DID is rejected.
    let wrong_did_key = match DelegateeKey::new_with_seckey_at(&other_delegator, ttl_ms, renew_ms) {
        Ok(key) => key,
        Err(error) => panic!("wrong-did key mint must succeed: {error}"),
    };
    assert!(matches!(
        ring.renew_with(renew_ms, |_| Ok(wrong_did_key), |_, _| Ok(())),
        Err(Error::VerifyError(_))
    ));
    assert_eq!(ring.rotation_counts(), (0, 2));
    assert_eq!(ring.onion_kem_public_key(), initial_kem_pubkey);

    // Valid renewal at `h0 - R` advances `h1 > h0` and retains the previous key until `e0`.
    let renewed = match DelegateeKey::new_with_seckey_at(&delegator, ttl_ms, renew_ms) {
        Ok(key) => key,
        Err(error) => panic!("renewed key mint must succeed: {error}"),
    };
    let renewed_pubkey = renewed.delegatee_public_key();
    let h1 = match ring.renew_with(renew_ms, |_| Ok(renewed), |_, _| Ok(())) {
        Ok((_, horizon)) => horizon.horizon_ms(),
        Err(error) => panic!("valid renewal must succeed: {error}"),
    };
    let renewed_kem_pubkey = ring.onion_kem_public_key();
    assert_ne!(renewed_kem_pubkey, initial_kem_pubkey);
    assert!(h1 > h0);
    assert_eq!(ring.rotation_counts(), (1, 2));

    for instant in [renew_ms, h0, initial_expires - 1, initial_expires] {
        assert!(ring
            .current()
            .delegation()
            .verify_delegator_authorization_at(instant)
            .is_ok());
        let keys: Vec<_> = ring
            .decryption_keys_at(instant)
            .into_iter()
            .map(|key| key.delegatee_public_key())
            .collect();
        assert_eq!(keys, vec![renewed_pubkey, initial_pubkey]);
    }

    // Within `ONION_KEM_ROTATION_GRACE_MS`, `onion_kem_keys_at` returns `[renewed, initial]`.
    for grace_instant in [renew_ms, renew_ms + ONION_KEM_ROTATION_GRACE_MS] {
        let kem_keys: Vec<_> = ring
            .onion_kem_keys_at(grace_instant)
            .into_iter()
            .map(|key| key.public_key_ref().clone())
            .collect();
        assert_eq!(kem_keys, vec![
            renewed_kem_pubkey.clone(),
            initial_kem_pubkey.clone()
        ]);
    }

    // Past `ONION_KEM_ROTATION_GRACE_MS`, the retired onion KEM secret is evicted and zeroized
    // while `decryption_keys_at` still retains `initial` until `initial_expires`.
    let post_grace_ms = renew_ms + ONION_KEM_ROTATION_GRACE_MS + 1;
    let kem_keys_post_grace: Vec<_> = ring
        .onion_kem_keys_at(post_grace_ms)
        .into_iter()
        .map(|key| key.public_key_ref().clone())
        .collect();
    assert_eq!(kem_keys_post_grace, vec![renewed_kem_pubkey.clone()]);
    assert!(
        ring.state.read().unwrap().retired_onion_kem.is_none(),
        "expired grace window must drop and zeroize retired onion_kem_secret in RAM"
    );
    let mail_keys_post_grace: Vec<_> = ring
        .decryption_keys_at(post_grace_ms)
        .into_iter()
        .map(|key| key.delegatee_public_key())
        .collect();
    assert_eq!(mail_keys_post_grace, vec![renewed_pubkey, initial_pubkey]);

    // Rapid consecutive renewals within the grace window cap `onion_kem_keys_at` at `<= 2`
    // while preserving the draining retired KEM key across its full `ONION_KEM_ROTATION_GRACE_MS`
    // window instead of overwriting it prematurely.
    let rapid_ms_1 = post_grace_ms + 1_000;
    let rapid_1 = match DelegateeKey::new_with_seckey_at(&delegator, ttl_ms, rapid_ms_1) {
        Ok(key) => key,
        Err(error) => panic!("rapid_1 key mint must succeed: {error}"),
    };
    let rapid_1_pubkey = rapid_1.delegatee_public_key();
    ring.renew_with(rapid_ms_1, |_| Ok(rapid_1), |_, _| Ok(()))
        .expect("rapid_1 renewal must succeed");
    let rapid_1_kem = ring.onion_kem_public_key();
    assert_ne!(rapid_1_kem, renewed_kem_pubkey);

    let rapid_ms_2 = rapid_ms_1 + 1_000;
    let rapid_2 = match DelegateeKey::new_with_seckey_at(&delegator, ttl_ms, rapid_ms_2) {
        Ok(key) => key,
        Err(error) => panic!("rapid_2 key mint must succeed: {error}"),
    };
    let rapid_2_pubkey = rapid_2.delegatee_public_key();
    ring.renew_with(rapid_ms_2, |_| Ok(rapid_2), |_, _| Ok(()))
        .expect("rapid_2 renewal must succeed");
    let rapid_2_kem = ring.onion_kem_public_key();
    assert_eq!(
        rapid_2_kem, rapid_1_kem,
        "consecutive renewal while a retired KEM is still draining must keep the active and draining KEM keys intact"
    );

    let capped_kem_keys: Vec<_> = ring
        .onion_kem_keys_at(rapid_ms_2)
        .into_iter()
        .map(|key| key.public_key_ref().clone())
        .collect();
    assert_eq!(capped_kem_keys, vec![
        rapid_1_kem.clone(),
        renewed_kem_pubkey
    ]);

    // Once the initial delegation expires (`t > e0`), `decryption_keys_at` keeps unexpired
    // generations while `onion_kem_keys_at` past grace holds only the active key.
    let keys_after_expiry: Vec<_> = ring
        .decryption_keys_at(initial_expires + 1)
        .into_iter()
        .map(|key| key.delegatee_public_key())
        .collect();
    assert_eq!(keys_after_expiry, vec![
        rapid_2_pubkey,
        rapid_1_pubkey,
        renewed_pubkey
    ]);
    let kem_keys_after_expiry: Vec<_> = ring
        .onion_kem_keys_at(initial_expires + 1)
        .into_iter()
        .map(|key| key.public_key_ref().clone())
        .collect();
    assert_eq!(kem_keys_after_expiry, vec![rapid_1_kem]);
}

/// Law (**Renewal instant**, #1153): `renew_at_ms(c) = max(h − lead, c + ⌊(h − c) / 2⌋)`,
/// which lies in `(c, h)` whenever `h − c ≥ 2`.
#[test]
fn test_renew_at_ms_respects_lead_and_half_life_law() {
    let c: u128 = 1_800_000_000_000;
    let long_horizon = DelegationHorizon::expiring_at(c + 4 * SIGNING_HORIZON_LEAD_MS);
    assert_eq!(
        long_horizon.renew_at_ms(c),
        long_horizon.horizon_ms() - SIGNING_HORIZON_LEAD_MS
    );

    let short_horizon = DelegationHorizon::expiring_at(c + SIGNING_HORIZON_LEAD_MS);
    let h_short = short_horizon.horizon_ms();
    let r_short = short_horizon.renew_at_ms(c);
    assert_eq!(r_short, c + (h_short - c) / 2);
    assert!(r_short > c && r_short < h_short);
}

/// Four-Component Two-Phase Lockstep Integration Test (Issue #1291 §4):
/// Exercises the concrete `Processor::renew_delegatee_key_with` two-phase commit pipeline
/// across all failure stages (`MintErr`, `RingValidateErr`, `SwarmValidateErr`,
/// `TransportPrepareErr`, `PersistErr`, `CommitOk`) and concurrent renewal contention,
/// asserting `\square (k_ring == k_disk == k_swarm == k_transport)` without compensating
/// rollbacks.
#[test]
fn test_processor_renew_delegatee_key_preserves_three_component_lockstep_invariant() {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::sync::Mutex;

    use rings_core::utils::ManualClock;
    use rings_transport::core::transport::SharedTransport;
    use rings_turn::format_turn_server_url;
    use rings_turn::StatelessTurnTicket;
    use rings_turn::TurnTicketAuthority;
    use rings_turn::TurnTicketMinter;
    use rings_turn::TurnTicketSubject;

    use crate::processor::NodeNetworkParameters;
    use crate::processor::ProcessorBuilder;
    use crate::processor::ProcessorConfig;
    use crate::processor::SessionRotationCommit;
    use crate::processor::TransportNetworkConfig;
    use crate::processor::TurnCredentialMode;
    use crate::processor::WebrtcNetworkParameters;

    /// Fault-injectable [`NodeNetworkParameters`] wrapper around [`WebrtcNetworkParameters`]
    /// that counts phase-1 `prepare_session_key_rotation` calls vs phase-2 commit executions
    /// and allows injecting phase-1 preparation failures.
    #[derive(Clone, Debug)]
    struct FaultInjectableNetworkParams {
        /// Underlying assisted-traversal WebRTC configuration.
        inner: WebrtcNetworkParameters,
        /// When `true`, `prepare_session_key_rotation` fails before mutating the transport.
        fail_rotation: Arc<AtomicBool>,
        /// Count of phase-1 preparation calls.
        prepare_calls: Arc<AtomicUsize>,
        /// Count of phase-2 commit closure executions.
        commit_calls: Arc<AtomicUsize>,
    }

    impl NodeNetworkParameters for FaultInjectableNetworkParams {
        /// Delegate initial transport construction to the inner [`WebrtcNetworkParameters`].
        fn build_transport(
            &self,
            delegatee_key: &DelegateeKey,
        ) -> crate::error::Result<SharedTransport> {
            NodeNetworkParameters::build_transport(&self.inner, delegatee_key)
        }

        /// Delegate endpoint hint inspection to the inner [`WebrtcNetworkParameters`].
        fn endpoint_hint(&self) -> Option<&str> {
            NodeNetworkParameters::endpoint_hint(&self.inner)
        }

        /// Fail in phase 1 when `fail_rotation` is armed; otherwise prepare the inner
        /// [`WebrtcNetworkParameters`] rotation without mutating `transport`.
        fn prepare_session_key_rotation(
            &self,
            transport: &SharedTransport,
            next_key: &DelegateeKey,
        ) -> crate::error::Result<SessionRotationCommit> {
            self.prepare_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_rotation.load(Ordering::SeqCst) {
                return Err(Error::InvalidConfig(
                    "injected transport session-key rotation prepare failure".to_string(),
                ));
            }
            let inner_commit = NodeNetworkParameters::prepare_session_key_rotation(
                &self.inner,
                transport,
                next_key,
            )?;
            let commits = Arc::clone(&self.commit_calls);
            Ok(Box::new(move || {
                commits.fetch_add(1, Ordering::SeqCst);
                inner_commit();
            }))
        }
    }

    let delegator = SecretKey::random();
    let other_delegator = SecretKey::random();
    let t0: u128 = 1_800_000_000_000;
    let clock = Arc::new(ManualClock::new(t0));
    let ttl_ms = u64::try_from(4 * SIGNING_HORIZON_LEAD_MS).unwrap_or(u64::MAX);
    let authority = Arc::new(
        TurnTicketAuthority::with_clock(clock.clone()).with_max_lease_ttl_ms(Some(ttl_ms)),
    );
    let turn_url =
        format_turn_server_url("turn://turn.rings.rs:3478", authority.server_kem_pubkey()).unwrap();
    let raw_ice = format!("stun://stun.l.google.com:19302;{turn_url}");

    let k0 = DelegateeKey::new_with_seckey_at(&delegator, ttl_ms, t0).unwrap();
    let fail_rotation = Arc::new(AtomicBool::new(false));
    let prepare_calls = Arc::new(AtomicUsize::new(0));
    let commit_calls = Arc::new(AtomicUsize::new(0));
    let persisted_disk_key = Arc::new(Mutex::new(k0.clone()));

    let webrtc_inner =
        WebrtcNetworkParameters::new(TransportNetworkConfig::new(raw_ice.clone(), None, None))
            .with_credential_mode(TurnCredentialMode::Delegatee(
                Arc::clone(&authority) as Arc<dyn TurnTicketMinter>
            ));
    let config = ProcessorConfig::new(1, String::new(), k0.clone(), 15)
        .with_clock(clock.clone())
        .with_network_parameters(FaultInjectableNetworkParams {
            inner: webrtc_inner,
            fail_rotation: Arc::clone(&fail_rotation),
            prepare_calls: Arc::clone(&prepare_calls),
            commit_calls: Arc::clone(&commit_calls),
        });
    let processor = ProcessorBuilder::from_config(&config)
        .unwrap()
        .build_at(t0)
        .unwrap();

    let assert_lockstep = |expected_key: &DelegateeKey| {
        let k_ring = processor.delegatee_key();
        let k_disk = persisted_disk_key.lock().unwrap().clone();
        let k_swarm = processor.swarm.delegatee_key();
        let k_transport = processor
            .session_transport_credentials()
            .expect("transport must report active session credentials");

        assert_eq!(
            k_ring.delegatee_public_key(),
            expected_key.delegatee_public_key(),
            "k_ring diverged from expected key"
        );
        assert_eq!(
            k_disk.delegatee_public_key(),
            expected_key.delegatee_public_key(),
            "k_disk diverged from k_ring"
        );
        assert_eq!(
            k_swarm.delegatee_public_key(),
            expected_key.delegatee_public_key(),
            "k_swarm diverged from k_ring"
        );
        let parsed = rings_transport::ice_server::parse_ice_servers_strict(&k_transport).unwrap();
        assert_eq!(parsed.len(), 2);
        let ticket = StatelessTurnTicket::from_stun_username(&parsed[1].username).unwrap();
        let opened = authority.open_ticket(&ticket).unwrap();
        assert_eq!(
            opened.subject,
            TurnTicketSubject::PrincipalLease(expected_key.delegator_did())
        );
        assert_eq!(
            u128::from(opened.expires_at_ms),
            expected_key.delegation().expires_at_ms(),
            "k_transport ticket expiry diverged from k_ring delegation expiry"
        );
    };

    assert_lockstep(&k0);

    let h0 = processor.signing_horizon().horizon_ms();
    let renew_ms = h0 - SIGNING_HORIZON_LEAD_MS;
    clock.set(renew_ms);
    let k1 = DelegateeKey::new_with_seckey_at(&delegator, ttl_ms, renew_ms).unwrap();

    // 1. MintErr: failure at Stage 1 preserves (k0, k0, k0, k0).
    let mint_err = processor.renew_delegatee_key_with(
        renew_ms,
        |_| Err(Error::VerifyError("injected mint failure".to_string())),
        |next| {
            *persisted_disk_key.lock().unwrap() = next.clone();
            Ok(())
        },
    );
    assert!(mint_err.is_err());
    assert_lockstep(&k0);

    // 2. RingValidateErr (non-advancing horizon): failure at Stage 2 preserves (k0, k0, k0, k0).
    let non_advancing = DelegateeKey::new_with_seckey_at(&delegator, ttl_ms, t0).unwrap();
    let val_err_horizon = processor.renew_delegatee_key_with(
        renew_ms,
        |_| Ok(non_advancing),
        |next| {
            *persisted_disk_key.lock().unwrap() = next.clone();
            Ok(())
        },
    );
    assert!(val_err_horizon.is_err());
    assert_lockstep(&k0);

    // 3. RingValidateErr (wrong delegator DID): failure at Stage 2 preserves (k0, k0, k0, k0).
    let wrong_did = DelegateeKey::new_with_seckey_at(&other_delegator, ttl_ms, renew_ms).unwrap();
    let val_err_did = processor.renew_delegatee_key_with(
        renew_ms,
        |_| Ok(wrong_did),
        |next| {
            *persisted_disk_key.lock().unwrap() = next.clone();
            Ok(())
        },
    );
    assert!(val_err_did.is_err());
    assert_lockstep(&k0);

    // 4. TransportPrepareErr: failure in phase 1 (`prepare_session_key_rotation`) aborts
    //    before touching disk, swarm, or key ring, with zero phase-2 commits.
    fail_rotation.store(true, Ordering::SeqCst);
    let rot_err = processor.renew_delegatee_key_with(
        renew_ms,
        |_| Ok(k1.clone()),
        |next| {
            *persisted_disk_key.lock().unwrap() = next.clone();
            Ok(())
        },
    );
    fail_rotation.store(false, Ordering::SeqCst);
    assert!(rot_err.is_err());
    assert_eq!(commit_calls.load(Ordering::SeqCst), 0);
    assert_lockstep(&k0);

    // 5. PersistErr: failure at the single commit point (`persist`) aborts BEFORE any
    //    in-memory state (`swarm`, `transport`, `ring`) is mutated; `commit_calls` stays 0!
    let persist_err = processor.renew_delegatee_key_with(
        renew_ms,
        |_| Ok(k1.clone()),
        |_| Err(Error::CreateFileError("injected disk failure".to_string())),
    );
    assert!(persist_err.is_err());
    assert_eq!(
        commit_calls.load(Ordering::SeqCst),
        0,
        "PersistErr must abort before executing phase-2 transport commit"
    );
    assert_lockstep(&k0);

    // 6. CommitOk: atomic transition advances all four components to (k1, k1, k1, k1).
    let h1 = processor
        .renew_delegatee_key_with(
            renew_ms,
            |_| Ok(k1.clone()),
            |next| {
                *persisted_disk_key.lock().unwrap() = next.clone();
                Ok(())
            },
        )
        .expect("valid renewal must commit");
    assert!(h1.horizon_ms() > h0);
    assert_eq!(commit_calls.load(Ordering::SeqCst), 1);
    assert_lockstep(&k1);

    // 7. Subsequent TransportPrepareErr from committed state `k1` preserves (k1, k1, k1, k1).
    let renew_ms_2 = h1.horizon_ms() - SIGNING_HORIZON_LEAD_MS;
    clock.set(renew_ms_2);
    let k2 = DelegateeKey::new_with_seckey_at(&delegator, ttl_ms, renew_ms_2).unwrap();
    fail_rotation.store(true, Ordering::SeqCst);
    let rot_err_2 = processor.renew_delegatee_key_with(
        renew_ms_2,
        |_| Ok(k2.clone()),
        |next| {
            *persisted_disk_key.lock().unwrap() = next.clone();
            Ok(())
        },
    );
    fail_rotation.store(false, Ordering::SeqCst);
    assert!(rot_err_2.is_err());
    assert_lockstep(&k1);

    // 8. SwarmValidateErr: on an isolated processor whose swarm horizon was synthetically
    //    advanced ahead of its ring (`k2` vs `k0`), attempting to renew the ring to `k1`
    //    fails at `Swarm::validate_next_delegatee_key` BEFORE `prepare_session_key_rotation`
    //    or `persist(next)` ever runs.
    {
        let skew_authority = Arc::new(TurnTicketAuthority::with_clock(Arc::new(ManualClock::new(
            t0,
        ))));
        let skew_url = format_turn_server_url(
            "turn://turn.rings.rs:3478",
            skew_authority.server_kem_pubkey(),
        )
        .unwrap();
        let skew_ice = format!("stun://stun.l.google.com:19302;{skew_url}");
        let skew_prepares = Arc::new(AtomicUsize::new(0));
        let skew_commits = Arc::new(AtomicUsize::new(0));
        let skew_disk = Arc::new(Mutex::new(k0.clone()));
        let skew_cfg = ProcessorConfig::new(1, String::new(), k0.clone(), 15)
            .with_network_parameters(FaultInjectableNetworkParams {
                inner: WebrtcNetworkParameters::new(TransportNetworkConfig::new(
                    skew_ice, None, None,
                ))
                .with_credential_mode(TurnCredentialMode::Delegatee(
                    skew_authority as Arc<dyn TurnTicketMinter>,
                )),
                fail_rotation: Arc::new(AtomicBool::new(false)),
                prepare_calls: Arc::clone(&skew_prepares),
                commit_calls: Arc::clone(&skew_commits),
            });
        let skew_proc = ProcessorBuilder::from_config(&skew_cfg)
            .unwrap()
            .build_at(t0)
            .unwrap();
        skew_proc
            .swarm
            .set_delegatee_key(k2.clone())
            .expect("advancing swarm key to k2 must succeed");
        let swarm_val_err = skew_proc.renew_delegatee_key_with(
            renew_ms,
            |_| Ok(k1.clone()),
            |next| {
                *skew_disk.lock().unwrap() = next.clone();
                Ok(())
            },
        );
        assert!(
            swarm_val_err.is_err(),
            "SwarmValidateErr must reject renewal when swarm rejects candidate key"
        );
        assert_eq!(
            skew_prepares.load(Ordering::SeqCst),
            0,
            "SwarmValidateErr must short-circuit before transport prepare"
        );
        assert_eq!(skew_commits.load(Ordering::SeqCst), 0);
        assert_eq!(
            skew_disk.lock().unwrap().delegatee_public_key(),
            k0.delegatee_public_key(),
            "SwarmValidateErr must never touch disk"
        );
        assert_eq!(
            skew_proc.delegatee_key().delegatee_public_key(),
            k0.delegatee_public_key(),
            "SwarmValidateErr must leave key ring untouched"
        );
    }

    // 9. Concurrent renewal race (native multi-threaded): Thread A blocks waiting for the
    //    key-ring write lock while Thread B commits `k1 -> k2`. Thread A then attempts
    //    `k2 -> k3` whose `persist` fails; because phase 1 never mutated `transport` or
    //    `swarm`, `(k2, k2, k2, k2)` stays intact without any rollback race.
    #[cfg(not(target_family = "wasm"))]
    {
        let renew_ms_3 =
            DelegationHorizon::of(&k2.delegation()).horizon_ms() - SIGNING_HORIZON_LEAD_MS;
        clock.set(renew_ms_3);
        let k3 = DelegateeKey::new_with_seckey_at(&delegator, ttl_ms, renew_ms_3).unwrap();
        let entered_b = Arc::new(std::sync::Barrier::new(2));
        let release_b = Arc::new(std::sync::Barrier::new(2));

        let proc_b = processor.clone();
        let disk_b = Arc::clone(&persisted_disk_key);
        let k2_for_b = k2.clone();
        let entered_b_tx = Arc::clone(&entered_b);
        let release_b_rx = Arc::clone(&release_b);
        let handle_b = std::thread::spawn(move || {
            use rand::RngCore;
            proc_b.renew_delegatee_key_with(
                renew_ms_2,
                |_| {
                    // Swarm RNG mutex must not be held across `mint`.
                    let _ = proc_b.rng().lock_rng().next_u64();
                    entered_b_tx.wait();
                    release_b_rx.wait();
                    Ok(k2_for_b)
                },
                |next| {
                    // Swarm RNG mutex must not be held across `persist` (disk I/O).
                    let _ = proc_b.rng().lock_rng().next_u64();
                    *disk_b.lock().unwrap() = next.clone();
                    Ok(())
                },
            )
        });

        entered_b.wait();
        let proc_a = processor.clone();
        let handle_a = std::thread::spawn(move || {
            proc_a.renew_delegatee_key_with(
                renew_ms_3,
                |_| Ok(k3),
                |_| {
                    Err(Error::CreateFileError(
                        "concurrent persist fail".to_string(),
                    ))
                },
            )
        });

        std::thread::sleep(std::time::Duration::from_millis(20));
        release_b.wait();

        assert!(handle_b.join().unwrap().is_ok());
        assert!(handle_a.join().unwrap().is_err());
        assert_lockstep(&k2);
    }
}

/// Exhaustive Stateright Model Check & Mutant Refutation for Two-Phase Session Rotation
/// (Issue #1291 F4 + Impl #1):
///
/// Explores every reachable state `(k_ring, k_disk, k_swarm, k_transport, step)` across
/// arbitrary sequences of `{MintErr, RingValidateErr, SwarmValidateErr, TransportPrepareErr,
/// PersistErr, PersistErrWithRollbackFault, CommitOk}` over up to 3 sequential rotations:
/// 1. Proves `ProtocolVariant::TwoPhase` satisfies `\square (k_ring == k_disk == k_swarm ==
///    k_transport)` across 100% of reachable states.
/// 2. Refutes `ProtocolVariant::MutantPersistBeforeSwarmValidate` (proving that running
///    `persist` before `Swarm::validate_next_delegatee_key` breaks `k_disk == k_swarm`).
/// 3. Refutes `ProtocolVariant::MutantMutateTransportWithFallibleRollback` (proving that
///    mutating `transport` before `persist` with best-effort `let _ = rollback` breaks
///    `k_transport == k_ring` when rollback fails).
#[cfg(not(target_family = "wasm"))]
#[test]
fn test_stateright_two_phase_rotation_lockstep_and_mutant_refutation() {
    use stateright::Checker;
    use stateright::Model;
    use stateright::Property;

    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    enum ProtocolVariant {
        TwoPhase,
        MutantPersistBeforeSwarmValidate,
        MutantMutateTransportWithFallibleRollback,
    }

    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    struct RotationState {
        k_ring: u8,
        k_disk: u8,
        k_swarm: u8,
        k_transport: u8,
        depth: u8,
    }

    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    enum RotationAction {
        MintErr,
        RingValidateErr,
        SwarmValidateErr,
        TransportPrepareErr,
        PersistErr,
        PersistErrWithRollbackFault,
        CommitOk,
    }

    struct RotationModel {
        variant: ProtocolVariant,
        max_depth: u8,
    }

    impl Model for RotationModel {
        type State = RotationState;
        type Action = RotationAction;

        fn init_states(&self) -> Vec<Self::State> {
            vec![RotationState {
                k_ring: 0,
                k_disk: 0,
                k_swarm: 0,
                k_transport: 0,
                depth: 0,
            }]
        }

        fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
            if state.depth >= self.max_depth {
                return;
            }
            actions.extend([
                RotationAction::MintErr,
                RotationAction::RingValidateErr,
                RotationAction::SwarmValidateErr,
                RotationAction::TransportPrepareErr,
                RotationAction::PersistErr,
                RotationAction::PersistErrWithRollbackFault,
                RotationAction::CommitOk,
            ]);
        }

        fn next_state(&self, last: &Self::State, action: Self::Action) -> Option<Self::State> {
            let mut next = *last;
            next.depth = last.depth + 1;
            let candidate = last.k_ring + 1;

            match self.variant {
                ProtocolVariant::TwoPhase => {
                    // Phase 1 (pure): mint -> ring_validate -> swarm_validate -> transport_prepare
                    // Single commit point: persist(candidate)
                    // Phase 2 (infallible): swarm_commit -> transport_commit -> ring_commit
                    match action {
                        RotationAction::MintErr
                        | RotationAction::RingValidateErr
                        | RotationAction::SwarmValidateErr
                        | RotationAction::TransportPrepareErr
                        | RotationAction::PersistErr
                        | RotationAction::PersistErrWithRollbackFault => Some(next),
                        RotationAction::CommitOk => {
                            next.k_disk = candidate;
                            next.k_swarm = candidate;
                            next.k_transport = candidate;
                            next.k_ring = candidate;
                            Some(next)
                        }
                    }
                }
                ProtocolVariant::MutantPersistBeforeSwarmValidate => match action {
                    RotationAction::MintErr
                    | RotationAction::RingValidateErr
                    | RotationAction::TransportPrepareErr
                    | RotationAction::PersistErr
                    | RotationAction::PersistErrWithRollbackFault => Some(next),
                    RotationAction::SwarmValidateErr => {
                        // Bug: persisted to disk BEFORE swarm validation rejected the key!
                        next.k_disk = candidate;
                        Some(next)
                    }
                    RotationAction::CommitOk => {
                        next.k_disk = candidate;
                        next.k_swarm = candidate;
                        next.k_transport = candidate;
                        next.k_ring = candidate;
                        Some(next)
                    }
                },
                ProtocolVariant::MutantMutateTransportWithFallibleRollback => match action {
                    RotationAction::MintErr
                    | RotationAction::RingValidateErr
                    | RotationAction::SwarmValidateErr
                    | RotationAction::TransportPrepareErr => Some(next),
                    RotationAction::PersistErr => {
                        // Mutated transport, then rolled back successfully.
                        next.k_transport = last.k_ring;
                        Some(next)
                    }
                    RotationAction::PersistErrWithRollbackFault => {
                        // Bug: mutated transport before persist, and `let _ = rollback` failed!
                        next.k_transport = candidate;
                        Some(next)
                    }
                    RotationAction::CommitOk => {
                        next.k_disk = candidate;
                        next.k_swarm = candidate;
                        next.k_transport = candidate;
                        next.k_ring = candidate;
                        Some(next)
                    }
                },
            }
        }

        fn properties(&self) -> Vec<Property<Self>> {
            vec![Property::<Self>::always(
                "four-component lockstep invariant",
                |_, s| s.k_ring == s.k_disk && s.k_ring == s.k_swarm && s.k_ring == s.k_transport,
            )]
        }
    }

    // 1. Two-phase protocol satisfies lockstep across every reachable interleaving.
    let checker_ok = RotationModel {
        variant: ProtocolVariant::TwoPhase,
        max_depth: 3,
    }
    .checker()
    .spawn_bfs()
    .join();
    checker_ok.assert_properties();
    assert!(
        checker_ok.unique_state_count() > 1,
        "BFS must explore multi-epoch transitions"
    );

    // 2. Mutant A (`persist` before `Swarm::validate_next_delegatee_key`) is refuted.
    let checker_mutant_a = RotationModel {
        variant: ProtocolVariant::MutantPersistBeforeSwarmValidate,
        max_depth: 2,
    }
    .checker()
    .spawn_bfs()
    .join();
    assert!(
        checker_mutant_a
            .discovery("four-component lockstep invariant")
            .is_some(),
        "Stateright must refute persist-before-swarm-validate mutant"
    );

    // 3. Mutant B (`mutate transport before persist` with fallible rollback) is refuted.
    let checker_mutant_b = RotationModel {
        variant: ProtocolVariant::MutantMutateTransportWithFallibleRollback,
        max_depth: 2,
    }
    .checker()
    .spawn_bfs()
    .join();
    assert!(
        checker_mutant_b
            .discovery("four-component lockstep invariant")
            .is_some(),
        "Stateright must refute fallible-rollback mutant"
    );
}

/// Renewing a delegation over the same `DelegateeKey` seed (`delegatee_public_key` unchanged)
/// still rotates the ephemeral onion KEM key, retains the displaced `onion_kem_secret` for the
/// full `ONION_KEM_ROTATION_GRACE_MS` window, keeps `decryption_keys_at` deduplicated, and evicts
/// the same-key retained entry once the grace window elapses (#1404, #1410).
#[test]
fn test_same_key_delegation_renewal_retains_onion_kem_grace_and_dedups_decryption_keys() {
    let delegator = SecretKey::random();
    let seed = [0x42u8; 128];
    let t0: u128 = 1_800_000_000_000;
    let ttl_ms = u64::try_from(4 * SIGNING_HORIZON_LEAD_MS).unwrap_or(u64::MAX);
    let initial =
        DelegateeKey::from_deterministic_seed(&delegator, seed, t0, ttl_ms).expect("initial key");
    let shared_pubkey = initial.delegatee_public_key();
    let ring = SessionKeyRing::new(initial);
    let initial_kem = ring.onion_kem_public_key();
    let renew_ms = ring.horizon().horizon_ms() - SIGNING_HORIZON_LEAD_MS;

    let extended = DelegateeKey::from_deterministic_seed(&delegator, seed, renew_ms, ttl_ms)
        .expect("extended same-seed key");
    assert_eq!(extended.delegatee_public_key(), shared_pubkey);

    ring.renew_with(renew_ms, |_| Ok(extended), |_, _| Ok(()))
        .expect("same-seed renewal must succeed");
    let next_kem = ring.onion_kem_public_key();
    assert_ne!(next_kem, initial_kem);

    for grace_ms in [renew_ms, renew_ms + ONION_KEM_ROTATION_GRACE_MS] {
        let kem_pks: Vec<_> = ring
            .onion_kem_keys_at(grace_ms)
            .into_iter()
            .map(|key| key.public_key_ref().clone())
            .collect();
        assert_eq!(kem_pks, vec![next_kem.clone(), initial_kem.clone()]);
        let mail_pks: Vec<_> = ring
            .decryption_keys_at(grace_ms)
            .into_iter()
            .map(|key| key.delegatee_public_key())
            .collect();
        assert_eq!(mail_pks, vec![shared_pubkey]);
    }

    let post_grace_ms = renew_ms + ONION_KEM_ROTATION_GRACE_MS + 1;
    let kem_pks_after: Vec<_> = ring
        .onion_kem_keys_at(post_grace_ms)
        .into_iter()
        .map(|key| key.public_key_ref().clone())
        .collect();
    assert_eq!(kem_pks_after, vec![next_kem]);
    assert!(
        ring.state.read().unwrap().retired_onion_kem.is_none(),
        "retired onion KEM entry must be cleared once its grace window expires"
    );
    assert!(
        ring.state.read().unwrap().retained_delegatees.is_empty(),
        "same-key renewal must not leave duplicate delegatee entries"
    );

    // Renewing with the SAME 64-byte signing prefix (`delegatee_public_key` unchanged) and a NEW
    // 64-byte ML-KEM-768 seed produces a distinct `kem_public_key` and MUST retain the previous
    // unexpired decryption key (#1410).
    let mut kem_rotated_seed = seed;
    kem_rotated_seed[64..].fill(0x99);
    let renew_ms_2 = ring.horizon().horizon_ms() - SIGNING_HORIZON_LEAD_MS;
    let kem_rotated =
        DelegateeKey::from_deterministic_seed(&delegator, kem_rotated_seed, renew_ms_2, ttl_ms)
            .expect("same signing key, distinct ML-KEM seed");
    assert_eq!(kem_rotated.delegatee_public_key(), shared_pubkey);
    assert_ne!(
        kem_rotated.kem_public_key_ref(),
        ring.current().kem_public_key_ref()
    );
    let prev_kem_pk = ring.current().kem_public_key_ref().clone();
    let new_kem_pk = kem_rotated.kem_public_key_ref().clone();
    ring.renew_with(renew_ms_2, |_| Ok(kem_rotated), |_, _| Ok(()))
        .expect("KEM-only seed rotation must succeed");
    let retained_kem_pks: Vec<_> = ring
        .decryption_keys_at(renew_ms_2)
        .into_iter()
        .map(|key| key.kem_public_key_ref().clone())
        .collect();
    assert_eq!(retained_kem_pks, vec![new_kem_pk, prev_kem_pk]);
}

/// Regression test (#1404, #1410): with a 300-second short-TTL delegation renewed at `137.5 s` and
/// `275 s`, the original `onion_kem_secret` (`k0`, retired at `137.5 s`) remains available at
/// `280 s` and `310 s` for SURBs issued before route refresh, then evicts cleanly after
/// `137.5 s + ONION_KEM_ROTATION_GRACE_MS` (`437.5 s`), after which subsequent renewals rotate
/// `k1 -> k2`.
#[test]
fn test_short_ttl_consecutive_renewals_preserve_retired_kem_drain_window() {
    let delegator = SecretKey::random();
    let t0: u128 = 1_800_000_000_000;
    let short_ttl_ms: u64 = 300_000;
    let d0 = DelegateeKey::new_with_seckey_at(&delegator, short_ttl_ms, t0).expect("d0");
    let ring = SessionKeyRing::new(d0);
    let k0 = ring.onion_kem_public_key();

    // 1st renewal at `t0 + 137_500`: rotates `k0 -> k1` and retains `k0` through `t0 + 437_500`.
    let r1_ms = t0 + 137_500;
    let d1 = DelegateeKey::new_with_seckey_at(&delegator, short_ttl_ms, r1_ms).expect("d1");
    ring.renew_with(r1_ms, |_| Ok(d1), |_, _| Ok(()))
        .expect("r1 renewal");
    let k1 = ring.onion_kem_public_key();
    assert_ne!(k1, k0);

    // 2nd renewal at `t0 + 275_000`: `k0` is still draining (`137.5 s < 300 s`), so `k1` stays
    // active and `k0` is preserved rather than overwritten.
    let r2_ms = t0 + 275_000;
    let d2 = DelegateeKey::new_with_seckey_at(&delegator, short_ttl_ms, r2_ms).expect("d2");
    ring.renew_with(r2_ms, |_| Ok(d2), |_, _| Ok(()))
        .expect("r2 renewal");
    assert_eq!(ring.onion_kem_public_key(), k1);

    for reply_ms in [
        t0 + 280_000,
        t0 + 310_000,
        r1_ms + ONION_KEM_ROTATION_GRACE_MS,
    ] {
        let live: Vec<_> = ring
            .onion_kem_keys_at(reply_ms)
            .into_iter()
            .map(|key| key.public_key_ref().clone())
            .collect();
        assert_eq!(live, vec![k1.clone(), k0.clone()]);
    }

    // Past `r1_ms + ONION_KEM_ROTATION_GRACE_MS` (`t0 + 437_501`), `k0` evicts and the next
    // renewal rotates `k1 -> k2`.
    let drained_ms = r1_ms + ONION_KEM_ROTATION_GRACE_MS + 1;
    let live_after_drain: Vec<_> = ring
        .onion_kem_keys_at(drained_ms)
        .into_iter()
        .map(|key| key.public_key_ref().clone())
        .collect();
    assert_eq!(live_after_drain, vec![k1.clone()]);

    let r4_ms = drained_ms + 10_000;
    let d4 = DelegateeKey::new_with_seckey_at(&delegator, short_ttl_ms, r4_ms).expect("d4");
    ring.renew_with(r4_ms, |_| Ok(d4), |_, _| Ok(()))
        .expect("r4 renewal");
    let k2 = ring.onion_kem_public_key();
    assert_ne!(k2, k1);
    let live_at_r4: Vec<_> = ring
        .onion_kem_keys_at(r4_ms)
        .into_iter()
        .map(|key| key.public_key_ref().clone())
        .collect();
    assert_eq!(live_at_r4, vec![k2, k1]);
}
