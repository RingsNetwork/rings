//! Deterministic witnesses for ticket horizons, bounded rotation, and shared key lifetimes.

use rand::rngs::mock::StepRng;
use rand::CryptoRng;
use rand::RngCore;
use rings_identity::did::Did;

use super::*;

struct TestCryptoRng(StepRng);

impl TestCryptoRng {
    fn new(initial: u64, increment: u64) -> Self {
        Self(StepRng::new(initial, increment))
    }
}

impl RngCore for TestCryptoRng {
    fn next_u32(&mut self) -> u32 {
        self.0.next_u32()
    }

    fn next_u64(&mut self) -> u64 {
        self.0.next_u64()
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.0.fill_bytes(dest);
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> std::result::Result<(), rand::Error> {
        self.0.try_fill_bytes(dest)
    }
}

impl CryptoRng for TestCryptoRng {}

fn claims(expires_at_ms: u64) -> TurnTicketClaims {
    TurnTicketClaims {
        session_id: [0x11; 16],
        subject: TurnTicketSubject::PrincipalLease(Did::from(1_u32)),
        credential_secret: Zeroizing::new([0x99; 16]),
        expires_at_ms,
    }
}

#[test]
fn generated_keys_retain_the_latest_ticket_expiry_through_repeated_rotations() {
    let mut rng = TestCryptoRng::new(11, 1);
    let mut ring = TurnTicketKeyring::random_with_rng(&mut rng);
    let long_ticket = ring.seal_with_rng(&claims(86_400_000), &mut rng).unwrap();
    // A later seal with a shorter TTL must never shorten the existing horizon.
    ring.seal_with_rng(&claims(100), &mut rng).unwrap();
    for now_ms in [3_600_000, 7_200_000, 86_400_000] {
        ring.rotate_generated_at(now_ms, &mut rng).unwrap();
        assert_eq!(ring.open(&long_ticket).unwrap(), claims(86_400_000));
    }
    ring.rotate_generated_at(86_400_001, &mut rng).unwrap();
    assert!(ring.open(&long_ticket).is_err());
}

#[test]
fn unbounded_leases_survive_rotation_without_an_artificial_ttl() {
    let mut rng = TestCryptoRng::new(22, 1);
    let mut ring = TurnTicketKeyring::random_with_rng(&mut rng);
    let ticket = ring.seal_with_rng(&claims(u64::MAX), &mut rng).unwrap();
    for now_ms in [1, 86_400_000, u128::from(u64::MAX)] {
        ring.rotate_generated_at(now_ms, &mut rng).unwrap();
        assert_eq!(ring.open(&ticket).unwrap(), claims(u64::MAX));
    }
}

#[test]
fn operator_keys_preserve_unobserved_tickets_from_independent_issuers() {
    let mut rng = TestCryptoRng::new(33, 1);
    let mut server = TurnTicketKeyring::from_active_key(7, [0x42; 32]);
    let bootstrap_issuer = TurnTicketKeyring::from_active_key(7, [0x42; 32]);
    server.rotate_at(8, [0x55; 32], 1).unwrap();
    let manual_rotation_issuer = TurnTicketKeyring::from_active_key(8, [0x55; 32]);
    for now_ms in [100, 200, 300] {
        server.rotate_generated_at(now_ms, &mut rng).unwrap();
    }
    // Neither server-side key has ever sealed a ticket. Independent issuance may happen later.
    for issuer in [bootstrap_issuer, manual_rotation_issuer] {
        let ticket = issuer.seal_with_rng(&claims(u64::MAX), &mut rng).unwrap();
        assert_eq!(server.open(&ticket).unwrap(), claims(u64::MAX));
        assert_eq!(
            server.rotate_at(ticket.key_id(), [0x66; 32], 301),
            Err(TurnTicketKeyRotationError::KeyIdInUse(ticket.key_id()))
        );
    }
}

#[test]
fn full_key_space_defers_rotation_and_reuses_ids_only_after_expiry() {
    let mut rng = TestCryptoRng::new(44, 1);
    let mut ring = TurnTicketKeyring::random_with_rng(&mut rng);
    let mut tickets = Vec::new();
    for id in 0..=u8::MAX {
        assert_eq!(ring.active_key_id(), id);
        tickets.push(ring.seal_with_rng(&claims(10), &mut rng).unwrap());
        assert_eq!(ring.retained_keys.len() + 1, usize::from(id) + 1);
        if id < u8::MAX {
            ring.rotate_generated_at(1, &mut rng).unwrap();
        }
    }
    assert_eq!(
        ring.rotate_generated_at(10, &mut rng),
        Err(TurnTicketKeyRotationError::CapacityReached)
    );
    assert_eq!(ring.active_key_id(), u8::MAX);
    assert_eq!(ring.retained_keys.len() + 1, 256);
    for ticket in &tickets {
        assert_eq!(ring.open(ticket).unwrap(), claims(10));
    }
    assert_eq!(
        ring.rotate_at(0, [0x66; 32], 10),
        Err(TurnTicketKeyRotationError::KeyIdInUse(0))
    );
    // Strict expiry permits reclamation one millisecond after the advertised deadline.
    assert_eq!(ring.rotate_generated_at(11, &mut rng).unwrap(), 0);
    assert_eq!(ring.retained_keys.len() + 1, 2);
    assert!(ring.open(&tickets[0]).is_err());
}

#[test]
fn rotation_skips_a_pinned_id_at_wraparound() {
    let mut rng = TestCryptoRng::new(55, 1);
    let mut ring = TurnTicketKeyring::from_active_key(0, [0x42; 32]);
    for _ in 0..u8::MAX {
        ring.rotate_generated_at(1, &mut rng).unwrap();
    }
    assert_eq!(ring.active_key_id(), u8::MAX);
    assert_eq!(ring.rotate_generated_at(1, &mut rng).unwrap(), 1);
    assert!(ring.retained_keys.contains_key(&0));
    assert!(ring.retained_keys.len() < 3);
}

#[test]
fn expired_key_is_retained_until_the_last_authentication_lease_drops() {
    let mut rng = TestCryptoRng::new(66, 1);
    let mut ring = TurnTicketKeyring::random_with_rng(&mut rng);
    let ticket = ring.seal_with_rng(&claims(1), &mut rng).unwrap();
    let (_, lease) = ring.open_with_lease(&ticket).unwrap();
    let allocation_lease = lease.clone();
    ring.rotate_generated_at(2, &mut rng).unwrap();
    drop(lease);
    ring.rotate_generated_at(3, &mut rng).unwrap();
    assert_eq!(ring.open(&ticket).unwrap(), claims(1));
    drop(allocation_lease);
    ring.rotate_generated_at(4, &mut rng).unwrap();
    assert!(ring.open(&ticket).is_err());
    assert!(ring.retained_keys.len() < 2);
}

#[test]
fn cloned_issuer_can_extend_expiry_before_releasing_the_retired_key() {
    let mut rng = TestCryptoRng::new(77, 1);
    let mut ring = TurnTicketKeyring::random_with_rng(&mut rng);
    let issuer = ring.clone();
    let ticket = ring.seal_with_rng(&claims(1), &mut rng).unwrap();
    ring.rotate_generated_at(2, &mut rng).unwrap();
    ring.rotate_generated_at(3, &mut rng).unwrap();
    assert!(ring.open(&ticket).is_ok());
    // A clone can still issue after this ring retired its active slot. Retirement must acquire
    // unique ownership before reading the final horizon written by that last issuer.
    let later_ticket = issuer.seal_with_rng(&claims(100), &mut rng).unwrap();
    drop(issuer);
    ring.rotate_generated_at(4, &mut rng).unwrap();
    assert_eq!(ring.open(&later_ticket).unwrap(), claims(100));
    ring.rotate_generated_at(101, &mut rng).unwrap();
    assert!(ring.open(&later_ticket).is_err());
}

#[test]
fn cloned_keyrings_share_the_nonce_counter() {
    let mut rng = TestCryptoRng::new(88, 1);
    let ring = TurnTicketKeyring::random_with_rng(&mut rng);
    let clone = ring.clone();
    let first = ring
        .seal_with_rng(&claims(100), &mut TestCryptoRng::new(0, 0))
        .unwrap();
    let second = clone
        .seal_with_rng(&claims(100), &mut TestCryptoRng::new(0, 0))
        .unwrap();
    assert_ne!(first, second);
    assert_eq!(ring.open(&second).unwrap(), claims(100));
}
