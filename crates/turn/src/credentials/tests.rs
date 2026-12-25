//! Unit and algebraic law tests for `StatelessTurnTicket`, `TurnTicketKeyring`, and
//! `Secp256k1MlKem768` control-plane TURN credentials (#1403).

use rings_crypto::ecc::SecretKey;
use rings_crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use rings_identity::delegation::DelegateeKey;
use rings_identity::delegation::HybridDelegateeKey;
use rings_identity::did::Did;
use rings_identity::keys::SigningSecretKey;
use rings_identity::Error;
use zeroize::Zeroizing;

use super::*;

#[test]
fn stateless_turn_ticket_round_trips_fits_rfc5389_and_rejects_tampering() {
    let mut keyring = TurnTicketKeyring::from_active_key(7, [0x42; 32]);
    let did = Did::from(SecretKey::random().address());
    let claims = TurnTicketClaims {
        session_id: [0x11; 16],
        subject: TurnTicketSubject::PrincipalReservation(did),
        credential_secret: Zeroizing::new([0x99; 16]),
        expires_at_ms: 1_800_000_060_000,
    };

    let sealed = keyring.seal(&claims).unwrap();
    assert_eq!(sealed.as_bytes().len(), STATELESS_TURN_TICKET_BYTES);
    assert_eq!(sealed.key_id(), 7);

    let username = sealed.to_stun_username().unwrap();
    assert!(username.starts_with(TURN_TICKET_USERNAME_PREFIX));
    assert!(
        username.len() <= MAX_STUN_USERNAME_BYTES,
        "username len {} exceeded 512 B",
        username.len()
    );
    assert!(
        username.len() < 140,
        "expected ~127 B Base58 username, got {}",
        username.len()
    );

    let decoded_ticket = StatelessTurnTicket::from_stun_username(&username).unwrap();
    assert_eq!(decoded_ticket, sealed);
    let opened = keyring.open(&decoded_ticket).unwrap();
    assert_eq!(opened, claims);

    // Key rotation preserves opening of tickets sealed under the previous key_id.
    assert!(keyring.rotate(7, [0x55; 32]).is_err());
    keyring.rotate(8, [0x55; 32]).unwrap();
    assert_eq!(keyring.open(&decoded_ticket).unwrap(), claims);

    // Repeated rotation must preserve both operator-issued ticket keys.
    let sealed_v8 = keyring.seal(&claims).unwrap();
    keyring.rotate(9, [0x66; 32]).unwrap();
    assert_eq!(keyring.open(&decoded_ticket).unwrap(), claims);
    assert_eq!(keyring.open(&sealed_v8).unwrap(), claims);

    // Bit-flip anywhere in `key_id`, `nonce`, ciphertext, or Poly1305 tag must fail AEAD open.
    for idx in [0, 1, 13, 50, STATELESS_TURN_TICKET_BYTES - 1] {
        let mut raw = *sealed_v8.as_bytes();
        raw[idx] ^= 0x01;
        let mutated = StatelessTurnTicket::from_bytes(&raw).unwrap();
        assert!(
            keyring.open(&mutated).is_err(),
            "tampered byte at index {idx} must be rejected"
        );
    }

    // Tightness witness: non-zero DID bytes under `AnonymousReservation` tag (0x00) are rejected.
    let mut bad_plain = claims.encode_bytes();
    bad_plain[0] = 0x00;
    assert!(TurnTicketClaims::decode_bytes(bad_plain.as_slice()).is_err());
}

#[test]
fn turn_ticket_authority_supports_all_eight_account_schemes_including_ml_dsa_and_slh_dsa() {
    let authority = TurnTicketAuthority::random();
    let now_ms: u128 = 1_750_000_000_000;
    let secp = SecretKey::random();
    let keys = [
        SigningSecretKey::Secp256k1(secp.clone()),
        SigningSecretKey::Eip191(secp.clone()),
        SigningSecretKey::Bip137(secp.clone()),
        SigningSecretKey::random_secp256r1().unwrap(),
        SigningSecretKey::random_ed25519(),
        SigningSecretKey::random_bls12381().unwrap(),
        SigningSecretKey::random_ml_dsa_44(),
        SigningSecretKey::random_slh_dsa_128s().unwrap(),
    ];

    for key in &keys {
        let expected_did = key.public_key().unwrap().did();

        // 1. Direct root `Account` lease (including 2,420 B ML-DSA-44 and 7,856 B SLH-DSA-128s!).
        let creds = authority
            .issue_lease_credentials_at(key, None, now_ms)
            .unwrap();
        assert!(
            creds.username.len() <= MAX_STUN_USERNAME_BYTES,
            "STUN USERNAME exceeded 512 B for {:?}",
            key.public_key().unwrap()
        );
        assert!(!creds.username.contains(&creds.credential));
        assert!(!format!("{creds:?}").contains(&creds.credential));

        let ticket = StatelessTurnTicket::from_stun_username(&creds.username).unwrap();
        let opened = authority.open_ticket(&ticket).unwrap();
        assert_eq!(
            opened.subject,
            TurnTicketSubject::PrincipalLease(expected_did)
        );
        assert_eq!(
            opened.expires_at_ms,
            u64::try_from(now_ms).unwrap() + DEFAULT_MAX_LEASE_TTL_MS
        );
        assert_eq!(
            encode_turn_credential_secret(&opened.credential_secret).unwrap(),
            creds.credential
        );

        // 2. `HybridDelegateeKey` (`Secp256k1MlDsa44` 2,485 B session signature) authorized by `key`!
        let hybrid_delegatee = HybridDelegateeKey::new_with_signing_key_and_rng(
            key,
            60_000,
            now_ms,
            &mut rings_identity::utils::SystemEntropy,
        )
        .unwrap();
        let hybrid_creds = authority
            .issue_lease_credentials_at(&hybrid_delegatee, None, now_ms + 1_000)
            .unwrap();
        assert!(hybrid_creds.username.len() <= MAX_STUN_USERNAME_BYTES);
        let hybrid_opened = authority
            .open_ticket(&StatelessTurnTicket::from_stun_username(&hybrid_creds.username).unwrap())
            .unwrap();
        assert_eq!(
            hybrid_opened.subject,
            TurnTicketSubject::PrincipalLease(expected_did)
        );
        assert_eq!(
            u128::from(hybrid_opened.expires_at_ms),
            now_ms + 60_000,
            "delegation-backed lease must be capped at the delegation expiry"
        );
    }
}

#[test]
fn anonymous_and_delegatee_reservations_reject_expired_delegations_and_forged_proofs() {
    let authority = TurnTicketAuthority::random();
    let other_authority = TurnTicketAuthority::random();
    let ts_ms: u128 = 1_700_000_000_000;
    let ttl_ms: u64 = 60_000;

    // Anonymous reservation carries no DID and clamps to server `max_reservation_ttl_ms`.
    let (anon_pending, anon_req) = PendingTurnKemClient::prepare_anonymous_reservation(
        authority.server_kem_pubkey(),
        3_600_000,
    )
    .unwrap();
    let (anon_issued, anon_subject) = authority
        .issue_with_policy_at(&anon_req, |_| false, Some(60_000), ts_ms)
        .unwrap();
    assert_eq!(anon_subject, TurnTicketSubject::AnonymousReservation);
    assert_eq!(u128::from(anon_issued.expires_at_ms), ts_ms + 60_000);
    let anon_creds = anon_pending.into_turn_credentials(&anon_issued).unwrap();
    assert!(anon_creds.username.len() <= MAX_STUN_USERNAME_BYTES);
    let anon_opened = authority
        .open_ticket(&StatelessTurnTicket::from_stun_username(&anon_creds.username).unwrap())
        .unwrap();
    assert_eq!(
        encode_turn_credential_secret(&anon_opened.credential_secret).unwrap(),
        anon_creds.credential
    );

    // Delegatee reservation rejects expired and not-yet-valid windows and cross-delegatee forgery.
    let account_key = SecretKey::random();
    let delegatee_key = DelegateeKey::new_with_seckey_at(&account_key, ttl_ms, ts_ms).unwrap();
    let other_delegatee = DelegateeKey::new_with_seckey_at(&account_key, ttl_ms, ts_ms).unwrap();

    let (_p, valid_req) = delegatee_key
        .prepare_turn_reservation(authority.server_kem_pubkey(), 30_000)
        .unwrap();
    assert!(matches!(
        authority.issue_with_policy_at(
            &valid_req,
            |_| true,
            Some(60_000),
            ts_ms + u128::from(ttl_ms) + 1
        ),
        Err(Error::DelegationExpired)
    ));
    assert!(matches!(
        authority.issue_with_policy_at(
            &valid_req,
            |_| true,
            Some(60_000),
            ts_ms - rings_identity::consts::TS_OFFSET_TOLERANCE_MS - 1
        ),
        Err(Error::DelegationNotYetValid)
    ));

    // Splicing `other_delegatee`'s signature onto `delegatee_key`'s delegation fails verification.
    let (_p2, other_req) = other_delegatee
        .prepare_turn_reservation(authority.server_kem_pubkey(), 30_000)
        .unwrap();
    if let (
        TurnTicketIntent::AuthenticatedReservation {
            auth: TurnClientProof::Delegation { delegation, .. },
            ttl_ms,
        },
        TurnTicketIntent::AuthenticatedReservation {
            auth:
                TurnClientProof::Delegation {
                    signature: other_sig,
                    ..
                },
            ..
        },
    ) = (&valid_req.intent, &other_req.intent)
    {
        let forged_req = TurnTicketControlRequest {
            kem_capsule: valid_req.kem_capsule.clone(),
            intent: TurnTicketIntent::AuthenticatedReservation {
                ttl_ms: *ttl_ms,
                auth: TurnClientProof::Delegation {
                    delegation: delegation.clone(),
                    signature: other_sig.clone(),
                },
            },
        };
        assert!(matches!(
            authority.issue_with_policy_at(&forged_req, |_| true, Some(60_000), ts_ms + 1_000),
            Err(Error::Crypto(
                rings_crypto::error::CryptoError::VerifySignatureFailed
            ))
        ));
    }

    // Wrong server cannot open `authority`'s ticket, and `issue_with_policy_at` rejects wrong KEM target.
    assert!(other_authority.open_ticket(&anon_issued.ticket).is_err());
    assert!(other_authority
        .issue_with_policy_at(&valid_req, |_| true, Some(60_000), ts_ms + 1_000)
        .is_err());
}

#[test]
fn turn_kem_url_formatting_and_minter_ice_servers_round_trip() {
    let server_kem_sk = Secp256k1MlKem768SecretKey::random().unwrap();
    let keyring = TurnTicketKeyring::random();
    let authority = TurnTicketAuthority::new(server_kem_sk, keyring).unwrap();
    let server_kem_pk = authority.server_kem_pubkey();

    let account_key = SecretKey::random();
    let delegatee_key = DelegateeKey::new_with_seckey(&account_key).unwrap();

    let turn_with_kem =
        format_turn_server_url("turn://198.51.100.10:3478?transport=udp", server_kem_pk).unwrap();
    let rfc7065_turns =
        format_turn_server_url("turns:198.51.100.10:5349?transport=tcp", server_kem_pk).unwrap();

    assert!(has_turn_kem_query_param(&turn_with_kem));
    assert!(has_turn_kem_query_param(&rfc7065_turns));
    assert!(has_turn_kem_query_param(
        "turn:198.51.100.10:3478?kem=invalid"
    ));
    assert!(has_legacy_turn_pubkey_query_param(
        "turn://198.51.100.10:3478?pubkey=legacy"
    ));
    assert_eq!(
        extract_turn_server_kem_pubkey(&turn_with_kem).as_ref(),
        Some(server_kem_pk)
    );
    assert_eq!(
        extract_turn_server_kem_pubkey(&rfc7065_turns).as_ref(),
        Some(server_kem_pk)
    );
    assert!(extract_turn_server_kem_pubkey("turn:198.51.100.10:3478?kem=invalid").is_none());

    let raw = format!(
        "stun://stun.l.google.com:19302;{turn_with_kem};{rfc7065_turns};turn://bob:secret@198.51.100.11:3478"
    );
    let issued_spec = authority.issue_ice_servers(&delegatee_key, &raw).unwrap();
    let entries: Vec<&str> = issued_spec.split(';').collect();
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[0], "stun://stun.l.google.com:19302");
    assert!(entries[1].starts_with("turn://tkt-"));
    assert!(entries[1].ends_with("@198.51.100.10:3478?transport=udp"));
    assert!(!entries[1].contains("kem="));
    assert!(entries[2].starts_with("turns://tkt-"));
    assert!(entries[2].ends_with("@198.51.100.10:5349?transport=tcp"));
    assert!(!entries[2].contains("kem="));
    assert_eq!(entries[3], "turn://bob:secret@198.51.100.11:3478");

    // Malformed `?kem=` and removed `?pubkey=` fail closed.
    assert!(authority
        .issue_ice_servers(&delegatee_key, "turn://198.51.100.10:3478?kem=bad")
        .is_err());
    assert!(authority
        .issue_ice_servers(&delegatee_key, "turn://198.51.100.10:3478?pubkey=legacy")
        .is_err());
}

struct ZeroRng;

impl rand::RngCore for ZeroRng {
    fn next_u32(&mut self) -> u32 {
        0
    }

    fn next_u64(&mut self) -> u64 {
        0
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        dest.fill(0);
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> std::result::Result<(), rand::Error> {
        dest.fill(0);
        Ok(())
    }
}

impl rand::CryptoRng for ZeroRng {}

#[test]
fn keyring_monotonic_nonce_counter_max_lease_cap_and_minter_reservation_guard_hold() {
    let keyring = TurnTicketKeyring::from_active_key(3, [0x77; 32]);
    let cloned = keyring.clone();
    let claims = TurnTicketClaims {
        session_id: [0x22; 16],
        subject: TurnTicketSubject::AnonymousReservation,
        credential_secret: Zeroizing::new([0x33; 16]),
        expires_at_ms: 1_900_000_000_000,
    };

    // Even under a degenerate all-zero RNG across cloned handles, consecutive seals produce
    // strictly distinct AEAD nonces via the shared monotonic 64-bit counter.
    let t0 = keyring.seal_with_rng(&claims, &mut ZeroRng).unwrap();
    let t1 = cloned.seal_with_rng(&claims, &mut ZeroRng).unwrap();
    let t2 = keyring.seal_with_rng(&claims, &mut ZeroRng).unwrap();
    assert_ne!(t0.as_bytes()[1..13], t1.as_bytes()[1..13]);
    assert_ne!(t1.as_bytes()[1..13], t2.as_bytes()[1..13]);
    assert_eq!(keyring.open(&t0).unwrap(), claims);
    assert_eq!(keyring.open(&t1).unwrap(), claims);
    assert_eq!(keyring.open(&t2).unwrap(), claims);

    // Server `max_lease_ttl_ms` bounds root `Account` leases (`ttl_ms: None`), and zero server
    // reservation cap rejects both anonymous and authenticated reservations symmetrically.
    let ts_ms: u128 = 1_750_000_000_000;
    let authority = TurnTicketAuthority::random().with_max_lease_ttl_ms(Some(86_400_000));
    let account = SecretKey::random();
    let capped_creds = authority
        .issue_lease_credentials_at(&account, None, ts_ms)
        .unwrap();
    let capped_opened = authority
        .open_ticket(&StatelessTurnTicket::from_stun_username(&capped_creds.username).unwrap())
        .unwrap();
    assert_eq!(u128::from(capped_opened.expires_at_ms), ts_ms + 86_400_000);

    let delegatee = DelegateeKey::new_with_seckey_at(&account, 60_000, ts_ms).unwrap();
    let (_p_anon, anon_req) =
        PendingTurnKemClient::prepare_anonymous_reservation(authority.server_kem_pubkey(), 10_000)
            .unwrap();
    let (_p_auth, auth_res_req) = delegatee
        .prepare_turn_reservation(authority.server_kem_pubkey(), 10_000)
        .unwrap();
    assert!(authority
        .issue_with_policy_at(&anon_req, |_| true, Some(0), ts_ms)
        .is_err());
    assert!(authority
        .issue_with_policy_at(&auth_res_req, |_| true, Some(0), ts_ms)
        .is_err());

    // `TurnTicketMinter::mint_turn_ticket` refuses single-use reservation intents fail-closed.
    assert!(authority
        .mint_turn_ticket(authority.server_kem_pubkey(), &anon_req)
        .is_err());
    assert!(authority
        .mint_turn_ticket(authority.server_kem_pubkey(), &auth_res_req)
        .is_err());
}

#[test]
fn account_proof_lease_never_receives_unbounded_expiry_and_allows_key_retirement() {
    let ts_ms: u128 = 1_750_000_000_000;
    let account = SecretKey::random();

    // Default TurnTicketAuthority caps Account leases to DEFAULT_MAX_LEASE_TTL_MS (24h).
    let default_authority = TurnTicketAuthority::random();
    assert_eq!(
        default_authority.max_lease_ttl_ms(),
        Some(DEFAULT_MAX_LEASE_TTL_MS)
    );
    let default_creds = default_authority
        .issue_lease_credentials_at(&account, None, ts_ms)
        .unwrap();
    let default_ticket = StatelessTurnTicket::from_stun_username(&default_creds.username).unwrap();
    let default_opened = default_authority.open_ticket(&default_ticket).unwrap();
    assert_eq!(
        u128::from(default_opened.expires_at_ms),
        ts_ms + u128::from(DEFAULT_MAX_LEASE_TTL_MS)
    );
    assert_ne!(default_opened.expires_at_ms, u64::MAX);

    // Even when `max_lease_ttl_ms` is explicitly cleared (`None`), Account proofs with `ttl_ms: None`
    // must still be capped to `DEFAULT_MAX_LEASE_TTL_MS` rather than `u64::MAX`.
    let uncapped_authority = TurnTicketAuthority::random().with_max_lease_ttl_ms(None);
    let fallback_creds = uncapped_authority
        .issue_lease_credentials_at(&account, None, ts_ms)
        .unwrap();
    let fallback_ticket =
        StatelessTurnTicket::from_stun_username(&fallback_creds.username).unwrap();
    let fallback_opened = uncapped_authority.open_ticket(&fallback_ticket).unwrap();
    assert_eq!(
        u128::from(fallback_opened.expires_at_ms),
        ts_ms + u128::from(DEFAULT_MAX_LEASE_TTL_MS)
    );
}

#[test]
fn apply_to_ice_servers_only_injects_credentials_into_matching_kem_entries() {
    let server_a = TurnTicketAuthority::random();
    let server_b = TurnTicketAuthority::random();
    let url_a = format_turn_server_url(
        "turn://turn-a.example.org:3478?transport=udp",
        server_a.server_kem_pubkey(),
    )
    .unwrap();
    let url_b = format_turn_server_url(
        "turn://turn-b.example.org:3478",
        server_b.server_kem_pubkey(),
    )
    .unwrap();
    let third_party = "turn://third-party.example.org:3478";
    let stun = "stun://stun.l.google.com:19302";
    let spec = format!("{stun};{third_party};{url_a};{url_b}");

    let creds = TurnCredentials {
        username: "tkt-example".to_string(),
        credential: "secret-pass".to_string(),
    };

    // `apply_to_ice_servers` must NOT inject credentials into bare third-party `turn://` entries.
    let applied_all_kem = creds.apply_to_ice_servers(&spec);
    let parts: Vec<&str> = applied_all_kem.split(';').collect();
    assert_eq!(parts.len(), 4);
    assert_eq!(parts[0], stun);
    assert_eq!(parts[1], third_party);
    assert_eq!(
        parts[2],
        "turn://tkt-example:secret-pass@turn-a.example.org:3478?transport=udp"
    );
    assert_eq!(
        parts[3],
        "turn://tkt-example:secret-pass@turn-b.example.org:3478"
    );

    // `apply_to_ice_servers_for_server` restricts injection strictly to `server_a`.
    let applied_server_a =
        creds.apply_to_ice_servers_for_server(&spec, server_a.server_kem_pubkey());
    let parts_a: Vec<&str> = applied_server_a.split(';').collect();
    assert_eq!(parts_a.len(), 4);
    assert_eq!(parts_a[0], stun);
    assert_eq!(parts_a[1], third_party);
    assert_eq!(
        parts_a[2],
        "turn://tkt-example:secret-pass@turn-a.example.org:3478?transport=udp"
    );
    assert_eq!(parts_a[3], url_b);
}

#[test]
fn generate_kem_secret_key_returns_ok_with_crypto_rng_and_error_displays_attempts() {
    let key = generate_kem_secret_key(&mut rings_identity::utils::SystemEntropy)
        .expect("SystemEntropy must generate a valid Secp256k1MlKem768SecretKey");
    assert_eq!(key.public_key_ref().to_bytes().len(), 1217);
    let err = TurnKemKeygenError::AttemptsExhausted {
        attempts: MAX_KEM_KEYGEN_ATTEMPTS,
    };
    assert!(err
        .to_string()
        .contains(&MAX_KEM_KEYGEN_ATTEMPTS.to_string()));
}
