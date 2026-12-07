#[cfg(feature = "dummy")]
use rings_transport::connections::dummy_controlled;
use rings_transport::core::transport::TransportConnectionState;

use crate::ecc::tests::gen_ordered_keys;
use crate::ecc::SecretKey;
use crate::error::Error;
use crate::error::Result;
use crate::tests::default::assert_no_more_msg;
use crate::tests::default::prepare_node;
use crate::tests::default::wait_for_msgs;
use crate::tests::manually_establish_connection;

#[tokio::test]
async fn test_handshake_on_both_sides_ordered() {
    let [key1, key2, key3]: [SecretKey; 3] = gen_ordered_keys::<3>();
    test_handshake_on_both_sides(key1, key2, key3).await
}

#[tokio::test]
async fn test_handshake_on_both_sides_desc_ordered() {
    let [key3, key2, key1]: [SecretKey; 3] = gen_ordered_keys::<3>();
    test_handshake_on_both_sides(key1, key2, key3).await
}

#[tokio::test]
async fn test_http_handshake_transactions_are_replay_protected() -> Result<()> {
    let [key1, key2]: [SecretKey; 2] = gen_ordered_keys::<2>();
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;

    let offer = node1.swarm.create_offer(node2.did()).await?;
    let duplicate_offer = offer.clone();
    let answer = node2
        .swarm
        .answer_offer(offer)
        .await?
        .answer()
        .ok_or(Error::InvalidMessage("expected an answer".to_string()))?;
    assert!(matches!(
        node2.swarm.answer_offer(duplicate_offer).await,
        Err(Error::TransactionReplay { .. })
    ));

    assert_eq!(answer.transaction.destination, node1.did());
    let duplicate_answer = answer.clone();
    node1.swarm.accept_answer(answer).await?;
    assert!(matches!(
        node1.swarm.accept_answer(duplicate_answer).await,
        Err(Error::TransactionReplay { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn test_http_handshake_rejects_invalid_inner_signatures_before_replay_admission() -> Result<()>
{
    let [key1, key2]: [SecretKey; 2] = gen_ordered_keys::<2>();
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;

    let offer = node1.swarm.create_offer(node2.did()).await?;
    let mut forged_offer = offer.clone();
    forged_offer.transaction.verification.sig.clear();
    assert!(matches!(
        node2.swarm.answer_offer(forged_offer).await,
        Err(Error::Crypto(
            rings_crypto::error::CryptoError::VerifySignatureFailed
        ))
    ));

    let answer = node2
        .swarm
        .answer_offer(offer)
        .await?
        .answer()
        .ok_or(Error::InvalidMessage("expected an answer".to_string()))?;
    let mut forged_answer = answer.clone();
    forged_answer.transaction.verification.sig.clear();
    assert!(matches!(
        node1.swarm.accept_answer(forged_answer).await,
        Err(Error::Crypto(
            rings_crypto::error::CryptoError::VerifySignatureFailed
        ))
    ));
    node1.swarm.accept_answer(answer).await?;
    Ok(())
}

async fn test_handshake_on_both_sides(key1: SecretKey, key2: SecretKey, key3: SecretKey) {
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;
    let node3 = prepare_node(key3).await;

    assert!(node1.swarm.transport.get_connection(node2.did()).is_none());
    assert!(node2.swarm.transport.get_connection(node1.did()).is_none());

    // connect to middle peer
    manually_establish_connection(&node1.swarm, &node3.swarm).await;
    manually_establish_connection(&node2.swarm, &node3.swarm).await;
    wait_for_msgs([&node1, &node2, &node3]).await;
    assert_no_more_msg([&node1, &node2, &node3]).await;

    assert_eq!(
        node3
            .swarm
            .transport
            .get_connection(node1.did())
            .unwrap()
            .connection_state(),
        TransportConnectionState::Connected
    );
    assert_eq!(
        node3
            .swarm
            .transport
            .get_connection(node2.did())
            .unwrap()
            .connection_state(),
        TransportConnectionState::Connected
    );

    assert_eq!(
        node1
            .swarm
            .transport
            .get_connection(node3.did())
            .unwrap()
            .connection_state(),
        TransportConnectionState::Connected
    );
    assert_eq!(
        node2
            .swarm
            .transport
            .get_connection(node3.did())
            .unwrap()
            .connection_state(),
        TransportConnectionState::Connected
    );

    let direct_connection_already_synced =
        node1.swarm.transport.get_connection(node2.did()).is_some()
            && node2.swarm.transport.get_connection(node1.did()).is_some();

    // connect to each at same time
    // Node 1 -> Offer -> Node 2
    // Node 2 -> Offer -> Node 1
    _ = node1.swarm.connect(node2.did()).await;
    _ = node2.swarm.connect(node1.did()).await;

    if direct_connection_already_synced {
        assert_eq!(node1.swarm.transport.pending_connection_count().unwrap(), 0);
        assert_eq!(node2.swarm.transport.pending_connection_count().unwrap(), 0);
    } else {
        // Both offers exist but neither handshake has been admitted. Pending
        // peers must remain invisible to the public connection view.
        assert!(node1.swarm.transport.get_connection(node2.did()).is_none());
        assert!(node2.swarm.transport.get_connection(node1.did()).is_none());
        assert_eq!(node1.swarm.transport.pending_connection_count().unwrap(), 1);
        assert_eq!(node2.swarm.transport.pending_connection_count().unwrap(), 1);
    }

    wait_for_msgs([&node1, &node2, &node3]).await;
    assert_no_more_msg([&node1, &node2, &node3]).await;

    // When node 1 got offer, node 1 may accept offer if did 1 < did 2, drop local connection
    // and response answer
    // When node 2 got offer, node 2 reject offer if did 1 < did 2

    assert_eq!(
        node1
            .swarm
            .transport
            .get_connection(node2.did())
            .unwrap()
            .connection_state(),
        TransportConnectionState::Connected,
    );

    assert_eq!(
        node2
            .swarm
            .transport
            .get_connection(node1.did())
            .unwrap()
            .connection_state(),
        TransportConnectionState::Connected,
    )
}

#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_dummy_mismatched_channel_open_does_not_admit_peer() {
    dummy_controlled::enable(true);

    let [key1, key2]: [SecretKey; 2] = gen_ordered_keys::<2>();
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;

    let offer = node1.swarm.create_offer(node2.did()).await.unwrap();
    assert!(node1.swarm.transport.get_connection(node2.did()).is_none());
    assert_eq!(node1.swarm.transport.pending_connection_count().unwrap(), 1);

    let answer = node2
        .swarm
        .answer_offer(offer)
        .await
        .unwrap()
        .answer()
        .expect("node2 holds no offer of its own, so it answers");
    node1.swarm.accept_answer(answer).await.unwrap();

    assert!(dummy_controlled::deliver_next_channel_open_with_cid(node1.did().to_string()).await);

    assert_eq!(node1.swarm.transport.pending_connection_count().unwrap(), 0);
    assert!(node1.swarm.transport.get_connection(node2.did()).is_none());
    assert!(node1.swarm.transport.get_connection(node1.did()).is_none());
    assert!(!node1
        .dht()
        .successors()
        .list()
        .unwrap()
        .contains(&node2.did()));

    _ = node1.swarm.disconnect(node2.did()).await;
    _ = node2.swarm.disconnect(node1.did()).await;
    dummy_controlled::enable(false);
}
