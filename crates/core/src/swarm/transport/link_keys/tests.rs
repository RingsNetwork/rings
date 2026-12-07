//! Deterministic schedules at the cryptographic preparation/lifecycle commit boundary.

use rand::rngs::StdRng;
use rand::CryptoRng;
use rand::RngCore;
use rand::SeedableRng;

use super::*;
use crate::message::ConnectStep;
use crate::swarm::transport::pending::Handshake;
use crate::swarm::transport::pending::OfferOwner;
use crate::swarm::SwarmBuilder;
use crate::tests::default::Node;
use crate::tests::default::TEST_TRAVERSAL_SERVERS;
use crate::tests::fixed_secret_keys;
use crate::tests::TEST_NETWORK_ID;
use crate::utils::SharedRng;

/// A deterministic entropy source that can retire a generation during KEM preparation.
#[derive(Clone)]
struct RetiringEntropy {
    state: Arc<Mutex<EntropyState>>,
}

struct EntropyState {
    rng: StdRng,
    retirement: Option<(std::sync::Weak<SwarmTransport>, PendingConnectionAttempt)>,
}

impl RetiringEntropy {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(EntropyState {
                rng: StdRng::seed_from_u64(1411),
                retirement: None,
            })),
        }
    }

    fn retire_on_next_draw(
        &self,
        transport: &Arc<SwarmTransport>,
        attempt: PendingConnectionAttempt,
    ) {
        self.state.lock().unwrap().retirement = Some((Arc::downgrade(transport), attempt));
    }
}

impl RngCore for RetiringEntropy {
    fn next_u32(&mut self) -> u32 {
        let mut bytes = [0; 4];
        self.fill_bytes(&mut bytes);
        u32::from_le_bytes(bytes)
    }

    fn next_u64(&mut self) -> u64 {
        let mut bytes = [0; 8];
        self.fill_bytes(&mut bytes);
        u64::from_le_bytes(bytes)
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        let retirement = {
            let mut state = self.state.lock().unwrap();
            state.rng.fill_bytes(dest);
            state.retirement.take()
        };
        if let Some((transport, attempt)) = retirement {
            let transport = transport.upgrade().expect("test transport remains alive");
            assert!(transport.retire_pending_connection(attempt).unwrap());
        }
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> std::result::Result<(), rand::Error> {
        self.fill_bytes(dest);
        Ok(())
    }
}

impl CryptoRng for RetiringEntropy {}

fn node_with_entropy(entropy: RetiringEntropy) -> Result<(Node, Did)> {
    let [local_key, peer_key] = fixed_secret_keys::<2>()?;
    let session = crate::delegation::DelegateeKey::new_with_seckey(&local_key)?;
    let node = Node::build(
        SwarmBuilder::new(
            TEST_NETWORK_ID,
            crate::tests::test_transport(TEST_TRAVERSAL_SERVERS),
            Box::new(crate::storage::MemStorage::new()),
            session,
        )
        .replay_storage(crate::tests::volatile_replay_storage())
        .rng(SharedRng::from_rng(entropy))
        .dht_succ_max(1)
        .dht_finger_table_size(0)
        .dht_virtual_nodes(0),
    );
    Ok((node, peer_key.address().into()))
}

fn assert_key_counts(transport: &SwarmTransport, offers: usize, sessions: usize) {
    assert_eq!(transport.link_keys.offers.lock().unwrap().len(), offers);
    assert_eq!(transport.link_keys.sessions.read().unwrap().len(), sessions);
}

fn assert_cancelled<T>(result: Result<T>, attempt: PendingConnectionAttempt) {
    assert!(matches!(
        result,
        Err(Error::ConnectionAttemptCancelled { peer, generation })
            if peer == attempt.peer() && generation == attempt.generation()
    ));
}

fn initial_offer(transport: &SwarmTransport, public: Secp256k1MlKem768PublicKey) -> ConnectNode {
    ConnectNode::initial_offer(
        bytes::Bytes::from_static(b"offer"),
        transport.dht_protocol_mode(),
        transport.dht.relay_custody(),
        public,
    )
}

/// Retirement during cryptographic work must win before either offer or responder insertion.
/// Repeating both schedules also witnesses that retired generations cannot accumulate in the maps.
#[tokio::test]
async fn retirement_during_kem_preparation_cannot_repopulate_key_tables() -> Result<()> {
    let entropy = RetiringEntropy::new();
    let (node, peer) = node_with_entropy(entropy.clone())?;
    let transport = &node.swarm.transport;
    let mut peer_rng = StdRng::seed_from_u64(1412);
    let peer_secret = Secp256k1MlKem768SecretKey::random_with_rng(&mut peer_rng)?;
    let offer = initial_offer(transport, peer_secret.public_key()?);

    for _ in 0..8 {
        let attempt = transport
            .reserve_pending_connection_for(peer, Handshake::offering(OfferOwner::External))
            .await?;
        entropy.retire_on_next_draw(transport, attempt);
        assert_cancelled(transport.prepare_initial_link_kem_offer(attempt), attempt);
        assert_key_counts(transport, 0, 0);
        assert_eq!(transport.pending_connection_count()?, 0);

        let attempt = transport
            .reserve_pending_connection_for(peer, Handshake::answering())
            .await?;
        entropy.retire_on_next_draw(transport, attempt);
        assert_cancelled(
            transport.encapsulate_responder_link_kem(attempt, peer, &offer),
            attempt,
        );
        assert_key_counts(transport, 0, 0);
        assert_eq!(transport.pending_connection_count()?, 0);
    }
    Ok(())
}

/// Insertion before retirement is valid, but retirement must erase both kinds of key material.
#[tokio::test]
async fn retirement_scrubs_previously_committed_offer_and_session_keys() -> Result<()> {
    let (node, peer) = node_with_entropy(RetiringEntropy::new())?;
    let transport = &node.swarm.transport;
    let mut peer_rng = StdRng::seed_from_u64(1413);

    let attempt = transport
        .reserve_pending_connection_for(peer, Handshake::offering(OfferOwner::External))
        .await?;
    transport.prepare_initial_link_kem_offer(attempt)?;
    assert_key_counts(transport, 1, 0);
    assert!(transport.retire_pending_connection(attempt)?);
    assert_key_counts(transport, 0, 0);

    let attempt = transport
        .reserve_pending_connection_for(peer, Handshake::offering(OfferOwner::External))
        .await?;
    let public = transport.prepare_initial_link_kem_offer(attempt)?;
    let (ciphertext, _) = LinkSessionKeys::responder_encapsulate(
        TEST_NETWORK_ID,
        node.did(),
        peer,
        &public,
        &mut peer_rng,
    )?;
    let answer = ConnectNode::try_new(
        ConnectStep::FinalAnswer,
        bytes::Bytes::from_static(b"answer"),
        transport.dht_protocol_mode(),
        transport.dht.relay_custody(),
        ConnectLinkKem::Answer(ciphertext),
    )?;
    transport.decapsulate_initiator_link_kem(attempt, peer, &answer)?;
    assert_key_counts(transport, 0, 1);
    assert!(transport.retire_pending_connection(attempt)?);
    assert_key_counts(transport, 0, 0);

    let attempt = transport
        .reserve_pending_connection_for(peer, Handshake::answering())
        .await?;
    let secret = Secp256k1MlKem768SecretKey::random_with_rng(&mut peer_rng)?;
    let offer = initial_offer(transport, secret.public_key()?);
    transport.encapsulate_responder_link_kem(attempt, peer, &offer)?;
    assert_key_counts(transport, 0, 1);
    assert!(transport.retire_pending_connection(attempt)?);
    assert_key_counts(transport, 0, 0);
    Ok(())
}

/// A decapsulator can own the old secret across retirement; its late commit must leave the
/// replacement generation's keys untouched and drop the now-unowned session material.
#[tokio::test]
async fn late_decapsulation_commit_preserves_replacement_generation() -> Result<()> {
    let (node, peer) = node_with_entropy(RetiringEntropy::new())?;
    let transport = &node.swarm.transport;
    let mut peer_rng = StdRng::seed_from_u64(1414);
    let old = transport
        .reserve_pending_connection_for(peer, Handshake::offering(OfferOwner::External))
        .await?;
    let public = transport.prepare_initial_link_kem_offer(old)?;
    let (ciphertext, _) = LinkSessionKeys::responder_encapsulate(
        TEST_NETWORK_ID,
        node.did(),
        peer,
        &public,
        &mut peer_rng,
    )?;
    let offer = transport
        .link_keys
        .take_offer(old)
        .expect("initiator owns its offer");
    assert!(transport.retire_pending_connection(old)?);
    let current = transport
        .reserve_pending_connection_for(peer, Handshake::offering(OfferOwner::External))
        .await?;
    let current_public = transport.prepare_initial_link_kem_offer(current)?;
    let keys = Arc::new(LinkSessionKeys::initiator_decapsulate(
        TEST_NETWORK_ID,
        node.did(),
        peer,
        &offer.secret,
        &ciphertext,
    )?);
    let released = Arc::downgrade(&keys);
    assert_cancelled(
        transport.install_link_keys(old, |store| store.insert_session(old, keys)),
        old,
    );
    assert!(
        released.upgrade().is_none(),
        "rejected session material must drop"
    );
    assert_eq!(
        transport.link_keys.offer_public_key(current),
        Some(current_public)
    );
    assert!(transport.link_keys.offer_public_key(old).is_none());
    assert_key_counts(transport, 1, 0);
    assert!(transport.retire_pending_connection(current)?);
    assert_key_counts(transport, 0, 0);
    Ok(())
}
