//! Tests of the connection handlers: relayed connects, crossing topologies and successor hints.
use rings_transport::core::transport::TransportConnectionState;
use tokio::time::timeout;
use tracing_test::traced_test;

use super::connect_successor_hint;
use crate::dht::TopoInfo;
use crate::ecc::tests::gen_ordered_keys;
use crate::ecc::SecretKey;
use crate::error::Error;
use crate::error::Result;
use crate::message::handlers::HandlerContext;
use crate::message::types::ConnectNode;
use crate::message::types::FindSuccessorReport;
use crate::message::types::Message;
use crate::message::types::QueryFor;
use crate::message::types::QueryForTopoInfoReport;
use crate::message::FindSuccessorReportHandler;
use crate::message::HandleMsg;
use crate::message::MessageHandler;
use crate::message::PayloadSender;
use crate::message::Principal;
use crate::message::SignalingPath;
use crate::tests::activity::activity_after;
use crate::tests::activity::activity_mark;
use crate::tests::default::assert_no_more_msg;
use crate::tests::default::gen_pure_dht;
use crate::tests::default::prepare_node;
use crate::tests::default::wait_for_connection_state;
use crate::tests::default::wait_for_msgs;
use crate::tests::default::wait_for_successor;
use crate::tests::default::Node;
use crate::tests::default::TEST_HANG_GUARD;
use crate::tests::manually_establish_connection;

/// A four-node real-WebRTC ring node: host-only, one successor, no fingers, so a node links
/// only to its successor and predecessor on its own.
#[cfg(not(feature = "dummy"))]
fn prepare_ring_node(key: SecretKey) -> Result<Node> {
    let session = crate::delegation::DelegateeKey::new_with_seckey(&key)?;
    Ok(Node::build(
        crate::swarm::SwarmBuilder::new(
            crate::tests::TEST_NETWORK_ID,
            crate::tests::test_transport(crate::tests::default::TEST_TRAVERSAL_SERVERS),
            Box::new(crate::storage::MemStorage::new()),
            session,
        )
        .replay_storage(crate::tests::volatile_replay_storage())
        .dht_succ_max(1)
        .dht_finger_table_size(0)
        .dht_virtual_nodes(0),
    ))
}

/// Hop signers of the messages `node` received from `origin` that satisfy `matches`.
#[cfg(not(feature = "dummy"))]
async fn received_hops(
    node: &Node,
    origin: crate::dht::Did,
    matches: fn(&Message) -> bool,
) -> Vec<crate::dht::Did> {
    use crate::message::MessageVerificationExt;
    let mut hops = Vec::new();
    while let Some(payload) = node.try_listen_once().await {
        let is_match = payload
            .transaction
            .data::<Message>()
            .is_ok_and(|message| matches(&message));
        if is_match && payload.transaction.signer() == origin {
            hops.push(payload.last_hop_signer());
        }
    }
    hops
}

/// Real-transport smoke test: an unconditional connect relayed through the DHT (#882).
///
/// ```text
/// ring  n1 → n2 → n3 → n4 → n1      (d(n1) < d(n2) < d(n3) < d(n4); links = ring edges)
/// P₀ ≡ quiescent ∧ n1 has no link to n3, neither admitted nor pending
/// connect(n1, n3)  ⊢  ◇(C(n1, n3) ∧ C(n3, n1))
/// W  ≡ n3 received n1's ConnectNodeSend from hop n2
///      ∧ n1 received n3's ConnectNodeReport from hop n2
/// ```
///
/// With one successor and no fingers, n1 routes the send through its only successor, and
/// the report returns through the hop the send arrived by (its `reply_via`), so both paths
/// are fixed: n1 → n2 → n3 and n3 → n2 → n1. The joins are
/// serialized, each settling before the next, so every join-time successor hint names a
/// node no closer than the joiner's current successor and none links n1 and n3: `P₀` is
/// asserted on both sides, not established by a branch. Unlike `test_triple_nodes_*`, the
/// connect is therefore always issued and can only travel over the DHT. It runs over real
/// webrtc-rs with host-only ICE, which is what this test adds over the controlled
/// `test_handle_connect_node`: the relayed SDP drives a real ICE, DTLS and SCTP handshake.
/// Every wait is an activity-woken probe; the hang guard only bounds a hang. CI runs it
/// serialized against the rest of the suite, as its own invocation (`qaci.yml`).
#[cfg(not(feature = "dummy"))]
#[tokio::test]
async fn test_relayed_connect_over_real_webrtc() -> Result<()> {
    let [key1, key2, key3, key4] = crate::tests::fixed_secret_keys::<4>()?;
    let [node1, node2, node3, node4] = [key1, key2, key3, key4]
        .map(|key| prepare_ring_node(key).expect("ring node configuration is valid"));
    let nodes = [&node1, &node2, &node3, &node4];
    for (left, right) in [
        (&node1, &node2),
        (&node2, &node3),
        (&node3, &node4),
        (&node4, &node1),
    ] {
        manually_establish_connection(&left.swarm, &right.swarm).await;
        wait_for_msgs(nodes).await;
    }
    for (local, remote) in [(&node1, &node3), (&node3, &node1)] {
        assert!(
            local.swarm.transport.get_connection(remote.did()).is_none()
                && !local.swarm.has_unadmitted_connection(remote.did())?,
            "P₀: no link between n1 and n3 on either side before the relayed connect"
        );
    }

    node1.swarm.connect(node3.did()).await?;
    wait_for_connection_state(&node1, node3.did(), TransportConnectionState::Connected).await?;
    wait_for_connection_state(&node3, node1.did(), TransportConnectionState::Connected).await?;
    // The witness is read from the inboxes before any quiescence wait, which drains them.

    let is_send = |message: &Message| matches!(message, Message::Connect(msg) if msg.step.is_initiator_step());
    let is_report = |message: &Message| matches!(message, Message::Connect(msg) if msg.step.is_responder_step());
    assert_eq!(
        received_hops(&node3, node1.did(), is_send).await,
        vec![node2.did()],
        "n3 received n1's Connect offer relayed by n2"
    );
    assert_eq!(
        received_hops(&node1, node3.did(), is_report).await,
        vec![node2.did()],
        "n1 received n3's Connect answer returned through n2"
    );
    wait_for_msgs(nodes).await;
    Ok(())
}

#[test]
fn test_connect_successor_hint_skips_requester_self_report() -> Result<()> {
    let keys = gen_ordered_keys::<4>();
    let local = keys[0].address().into();
    let requester = keys[1].address().into();
    let next = keys[2].address().into();
    let tail = keys[3].address().into();
    let dht = gen_pure_dht(local);

    dht.admit_connected(next, None)?;
    dht.admit_connected(tail, None)?;
    dht.admit_connected(requester, None)?;

    assert_eq!(dht.successors().list()?, vec![requester, next, tail]);
    assert_eq!(connect_successor_hint(&dht, requester, requester)?, next);
    Ok(())
}

#[test]
fn test_connect_lookup_tokens_evict_oldest_fifo_at_capacity() -> Result<()> {
    let dht = gen_pure_dht(SecretKey::random().address().into());
    let limit = crate::dht::topology::edge_slots(dht.successors().capacity());

    // Insert the oldest entry with a large DID so numerical ordering would keep it, whereas
    // FIFO eviction must evict it first when capacity is exceeded.
    let oldest_peer = crate::dht::Did::from(u32::MAX);
    let oldest_token = uuid::Uuid::from_u128(1);
    dht.begin_connect_lookup(oldest_peer, oldest_token)?;

    let mut later_tokens = Vec::with_capacity(limit);
    for idx in 1..=limit {
        let peer = crate::dht::Did::from(idx as u32);
        let token = uuid::Uuid::from_u128((idx + 1) as u128);
        dht.begin_connect_lookup(peer, token)?;
        later_tokens.push(token);
    }

    assert!(!dht.claim_connect_lookup(oldest_token)?);
    for token in later_tokens {
        assert!(dht.claim_connect_lookup(token)?);
    }
    Ok(())
}

/// A refused offer is the slot's answer, not a failure (#1152): an offer from a peer this node
/// is already admitted to is refused with `AlreadyConnected` before its description is read,
/// and the handler logs it once, at debug, and returns `Ok`, so no WARN reports it and no
/// caller logs it at ERROR.
#[traced_test]
#[tokio::test]
async fn test_a_refused_offer_is_logged_once_at_debug_and_answered() -> Result<()> {
    let node1 = prepare_node(SecretKey::random()).await;
    let node2 = prepare_node(SecretKey::random()).await;
    manually_establish_connection(&node1.swarm, &node2.swarm).await;
    wait_for_msgs([&node1, &node2]).await;
    let offer = ConnectNode::initial_offer(
        bytes::Bytes::from_static(b"never read: the slot refuses first"),
        node2.swarm.dht_protocol_mode(),
        node2.swarm.transport.dht.relay_custody(),
        ConnectNode::test_kem_offer(),
    );
    let mut request = node2
        .swarm
        .transport
        .protocol_egress()
        .originate(
            Message::Connect(offer.clone()),
            node1.did(),
            Some(node1.did()),
        )
        .await?;
    request.relay = request.relay.with_signaling_path(SignalingPath::outbound());

    MessageHandler::new(node1.swarm.transport.clone())
        .handle(&HandlerContext::new(&request, Principal::Local), &offer)
        .await?;

    assert!(!logs_contain("CONNECT_NODE offer answer failed"));
    logs_assert(|lines: &[&str]| {
        let refusals = lines
            .iter()
            .filter(|line| line.contains("a handshake with the peer holds the slot"))
            .collect::<Vec<_>>();
        match refusals.as_slice() {
            [refusal] if refusal.contains("DEBUG") => Ok(()),
            _ => Err(format!("expected one debug refusal, logged {refusals:?}")),
        }
    });
    Ok(())
}

/// Proves that an advertised successor is connected only after the report
/// spends a registered token owned by its authenticated sender.
///
/// The stale report is delivered first and must have no effect. The second
/// report uses an exact in-flight token and must connect and admit the
/// advertised successor.
#[tokio::test]
async fn test_sync_successor_report_requires_token_before_connecting_successor() -> Result<()> {
    let [key1, key2, key3]: [SecretKey; 3] = gen_ordered_keys::<3>();
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;
    let node3 = prepare_node(key3).await;

    manually_establish_connection(&node1.swarm, &node2.swarm).await;
    wait_for_msgs([&node1, &node2, &node3]).await;
    manually_establish_connection(&node2.swarm, &node3.swarm).await;
    wait_for_msgs([&node1, &node2, &node3]).await;

    if node1.swarm.transport.get_connection(node3.did()).is_some() {
        node1.swarm.disconnect(node3.did()).await?;
        wait_for_msgs([&node1, &node2, &node3]).await;
    }
    assert!(node1.swarm.transport.get_connection(node3.did()).is_none());
    assert!(!node1.dht().successors().contains(&node3.did())?);

    node2
        .swarm
        .send_direct_core_message_for_test(
            Message::QueryForTopoInfoReport(QueryForTopoInfoReport {
                info: TopoInfo {
                    successors: vec![node3.did()],
                    predecessor: None,
                    predecessors: Vec::new(),
                    relay_custody: crate::dht::RelayCustody::HoldsNone,
                },
                then: QueryFor::SyncSuccessor,
                request_id: uuid::Uuid::from_u128(404),
            }),
            node1.did(),
        )
        .await?;
    wait_for_msgs([&node1, &node2, &node3]).await;
    assert!(node1.swarm.transport.get_connection(node3.did()).is_none());
    assert!(
        !node1
            .dht()
            .relay_storage_less_peers()?
            .contains(&node2.did()),
        "stale SyncSuccessor TopoInfo report must not mutate relay_custody"
    );

    let request_id = uuid::Uuid::from_u128(405);
    assert!(node1.dht().begin_successor_sync(node2.did(), request_id)?);
    node2
        .swarm
        .send_direct_core_message_for_test(
            Message::QueryForTopoInfoReport(QueryForTopoInfoReport {
                info: TopoInfo {
                    successors: vec![node3.did()],
                    predecessor: None,
                    predecessors: Vec::new(),
                    relay_custody: crate::dht::RelayCustody::HoldsNone,
                },
                then: QueryFor::SyncSuccessor,
                request_id,
            }),
            node1.did(),
        )
        .await?;

    wait_for_connection_state(&node1, node3.did(), TransportConnectionState::Connected).await?;
    wait_for_successor(&node1, node3.did()).await?;
    wait_for_msgs([&node1, &node2, &node3]).await;
    assert!(
        node1
            .dht()
            .relay_storage_less_peers()?
            .contains(&node2.did()),
        "authorized TopoInfo report must record reporter relay_custody"
    );
    assert_no_more_msg([&node1, &node2, &node3]).await;
    Ok(())
}

/// Proves that an uncorrelated stabilization report cannot trigger
/// transport admission or alter the local successor list.
///
/// Node 2 advertises Node 3 with a token Node 1 never issued. After message
/// processing, Node 3 must remain disconnected and absent from Node 1's DHT.
#[tokio::test]
async fn test_stale_stabilization_report_does_not_start_advertised_connections() -> Result<()> {
    let [key1, key2, key3]: [SecretKey; 3] = gen_ordered_keys::<3>();
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;
    let node3 = prepare_node(key3).await;

    manually_establish_connection(&node1.swarm, &node2.swarm).await;
    wait_for_msgs([&node1, &node2, &node3]).await;
    manually_establish_connection(&node2.swarm, &node3.swarm).await;
    wait_for_msgs([&node1, &node2, &node3]).await;
    if node1.swarm.transport.get_connection(node3.did()).is_some() {
        node1.swarm.disconnect(node3.did()).await?;
        wait_for_msgs([&node1, &node2, &node3]).await;
    }

    node2
        .swarm
        .send_direct_core_message_for_test(
            Message::QueryForTopoInfoReport(QueryForTopoInfoReport {
                info: TopoInfo {
                    successors: vec![node3.did()],
                    predecessor: Some(node1.did()),
                    predecessors: vec![node1.did()],
                    relay_custody: crate::dht::RelayCustody::Holds,
                },
                then: QueryFor::Stabilization,
                request_id: uuid::Uuid::from_u128(404),
            }),
            node1.did(),
        )
        .await?;

    wait_for_msgs([&node1, &node2, &node3]).await;
    assert!(node1.swarm.transport.get_connection(node3.did()).is_none());
    assert!(!node1.dht().successors().contains(&node3.did())?);
    assert_no_more_msg([&node1, &node2, &node3]).await;
    Ok(())
}

/// Proves that `FindSuccessorReportHandler::Connect` requires an exact single-use
/// correlation token before initiating a DHT connection (#1181).
///
/// Unsolicited and mismatched tokens leave the target disconnected without
/// retiring an outstanding lookup token; the matching token connects once and
/// cannot be replayed.
#[tokio::test]
async fn test_connect_successor_report_requires_single_use_token_before_connecting() -> Result<()> {
    let [key1, key2, key3]: [SecretKey; 3] = gen_ordered_keys::<3>();
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;
    let node3 = prepare_node(key3).await;

    manually_establish_connection(&node1.swarm, &node2.swarm).await;
    wait_for_msgs([&node1, &node2, &node3]).await;
    manually_establish_connection(&node2.swarm, &node3.swarm).await;
    wait_for_msgs([&node1, &node2, &node3]).await;

    if node1.swarm.transport.get_connection(node3.did()).is_some() {
        node1.swarm.disconnect(node3.did()).await?;
        wait_for_msgs([&node1, &node2, &node3]).await;
    }
    assert!(node1.swarm.transport.get_connection(node3.did()).is_none());

    // 1. Unsolicited report with no outstanding connect lookup.
    node2
        .swarm
        .send_direct_core_message_for_test(
            Message::FindSuccessorReport(FindSuccessorReport {
                did: node3.did(),
                handler: FindSuccessorReportHandler::Connect {
                    request_id: uuid::Uuid::from_u128(504),
                },
            }),
            node1.did(),
        )
        .await?;
    wait_for_msgs([&node1, &node2, &node3]).await;
    assert!(node1.swarm.transport.get_connection(node3.did()).is_none());

    // 2. Mismatched token while a legitimate token is outstanding.
    let request_id = uuid::Uuid::from_u128(506);
    node1.dht().begin_connect_lookup(node2.did(), request_id)?;
    node2
        .swarm
        .send_direct_core_message_for_test(
            Message::FindSuccessorReport(FindSuccessorReport {
                did: node3.did(),
                handler: FindSuccessorReportHandler::Connect {
                    request_id: uuid::Uuid::from_u128(505),
                },
            }),
            node1.did(),
        )
        .await?;
    wait_for_msgs([&node1, &node2, &node3]).await;
    assert!(node1.swarm.transport.get_connection(node3.did()).is_none());

    // 3. Matching token is consumed once and connects to the reported successor.
    node2
        .swarm
        .send_direct_core_message_for_test(
            Message::FindSuccessorReport(FindSuccessorReport {
                did: node3.did(),
                handler: FindSuccessorReportHandler::Connect { request_id },
            }),
            node1.did(),
        )
        .await?;
    wait_for_connection_state(&node1, node3.did(), TransportConnectionState::Connected).await?;
    wait_for_msgs([&node1, &node2, &node3]).await;
    assert!(!node1.dht().claim_connect_lookup(request_id)?);
    assert_no_more_msg([&node1, &node2, &node3]).await;
    Ok(())
}

// node1.key < node2.key < node3.key
//
// Firstly, we connect node1 to node2, node2 to node3.
// Then, we connect node1 to node3 via DHT.
//
// After full connected, the topological structure should be:
//
// Node1 ------------ Node2 ------------ Node3
//   |-------------------------------------|
//
// --------- Connect node1 and node2
// 0. Node1 and node2 will set each other as their successor in DHTJoin handler.
//
// 1. Node1 send FindSuccessorSend(node1) to node2.
//    Meanwhile, node2 send FindSuccessorSend(node2) to node1.
//
// 2. Node1 respond by sending FindSuccessorReport(node2) to node2.
//    Meanwhile, node2 respond by sending FindSuccessorReport(node1) to node1.
//    But no node should update local successor by those reports.
//
// --------- Join node3 to node2
// 0. Node2 and node3 will set each other as their successor in DHTJoin handler.
//
// 1. Node3 send FindSuccessorSend(node3) to node2.
//    Meanwhile, node2 send FindSuccessorSend(node2) to node3.
//
// 2. Node3 respond by sending FindSuccessorReport(node2) to node2.
//    Meanwhile, node2 respond by sending FindSuccessorReport(node3) to node3.
//    But no node should update local successor by those reports.
//
// --------- Connect node1 to node3 via DHT
// 0. After checking finger table locally, node1 pick node2 to send ConnectNodeSend(node3).
//
// 1. Node2 relay ConnectNodeSend(node3) to node3.
//
// 2. Node3 respond by sending ConnectNodeReport(node1) to node2.
//
// 3. Node2 relay ConnectNodeReport(node1) to node1.
//
// --------- Communications after successful connection
//
#[tokio::test]
async fn test_triple_nodes_connection_1_2_3() -> Result<()> {
    let [key1, key2, key3]: [SecretKey; 3] = gen_ordered_keys::<3>();
    test_triple_ordered_nodes_connection(key1, key2, key3).await?;
    Ok(())
}

// The 2_3_1 should have same behavior as 1_2_3 since they are all clockwise.
#[tokio::test]
async fn test_triple_nodes_connection_2_3_1() -> Result<()> {
    let [key1, key2, key3]: [SecretKey; 3] = gen_ordered_keys::<3>();
    test_triple_ordered_nodes_connection(key2, key3, key1).await?;
    Ok(())
}

// The 3_1_2 should have same behavior as 1_2_3 since they are all clockwise.
#[tokio::test]
async fn test_triple_nodes_connection_3_1_2() -> Result<()> {
    let [key1, key2, key3]: [SecretKey; 3] = gen_ordered_keys::<3>();
    test_triple_ordered_nodes_connection(key3, key1, key2).await?;
    Ok(())
}

// node1.key > node2.key > node3.key
//
// All the processes are the same as test_triple_nodes_1_2_3. Except the following:
//
// --------- Join node3 to node2
// 0. Node3 will set node2 as successor in DHTJoin handler.
//
//    Node2 will not set node3 as successor in DHTJoin handler.
//    Because node2.processor.max() is node1, and node1.bias(node1) < node1.bias(node3).
//    That means node1 is closer to node2 than node3 on the clock circle.
//
// 1. Node3 send FindSuccessorSend(node3) to node2. Node2 relay it to Node1.
//    Meanwhile, node2 send FindSuccessorSend(node2) to node3.
//
// 2. Node3 respond by sending FindSuccessorReport(node2) to node2.
//    Meanwhile, node1 respond by sending FindSuccessorReport(node2) to node3 through node2.
//
// --------- Communications after successful connection
//
#[tokio::test]
async fn test_triple_nodes_connection_3_2_1() -> Result<()> {
    let [key1, key2, key3]: [SecretKey; 3] = gen_ordered_keys::<3>();
    test_triple_desc_ordered_nodes_connection(key3, key2, key1).await?;
    Ok(())
}

// The 2_1_3 should have same behavior as 3_2_1 since they are all anti-clockwise.
#[tokio::test]
async fn test_triple_nodes_connection_2_1_3() -> Result<()> {
    let [key1, key2, key3]: [SecretKey; 3] = gen_ordered_keys::<3>();
    test_triple_desc_ordered_nodes_connection(key2, key1, key3).await?;
    Ok(())
}

// The 1_3_2 should have same behavior as 3_2_1 since they are all anti-clockwise.
#[tokio::test]
async fn test_triple_nodes_connection_1_3_2() -> Result<()> {
    let [key1, key2, key3]: [SecretKey; 3] = gen_ordered_keys::<3>();
    test_triple_desc_ordered_nodes_connection(key1, key3, key2).await?;
    Ok(())
}

async fn test_triple_ordered_nodes_connection(
    key1: SecretKey,
    key2: SecretKey,
    key3: SecretKey,
) -> Result<(Node, Node, Node)> {
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;
    let node3 = prepare_node(key3).await;

    println!("========================================");
    println!("||  now we connect node1 and node2    ||");
    println!("========================================");

    manually_establish_connection(&node1.swarm, &node2.swarm).await;
    wait_for_msgs([&node1, &node2, &node3]).await;
    assert_no_more_msg([&node1, &node2, &node3]).await;

    node1.assert_transports(vec![node2.did()]);
    node2.assert_transports(vec![node1.did()]);
    node3.assert_transports(vec![]);
    assert_eq!(node1.dht().successors().list()?, vec![node2.did()]);
    assert_eq!(node2.dht().successors().list()?, vec![node1.did()]);
    assert_eq!(node3.dht().successors().list()?, vec![]);

    println!("========================================");
    println!("||  now we start join node3 to node2  ||");
    println!("========================================");

    manually_establish_connection(&node3.swarm, &node2.swarm).await;
    wait_for_msgs([&node1, &node2, &node3]).await;
    assert_no_more_msg([&node1, &node2, &node3]).await;

    println!("=== Check state before connect via DHT ===");
    if node1.swarm.transport.get_connection(node3.did()).is_some() {
        node1.assert_transports(vec![node2.did(), node3.did()]);
        node2.assert_transports(vec![node1.did(), node3.did()]);
        node3.assert_transports(vec![node1.did(), node2.did()]);
        assert_eq!(node1.dht().successors().list()?, vec![
            node2.did(),
            node3.did()
        ]);
        assert_eq!(node2.dht().successors().list()?, vec![
            node3.did(),
            node1.did()
        ]);
        assert_eq!(node3.dht().successors().list()?, vec![
            node1.did(),
            node2.did()
        ]);
    } else {
        node1.assert_transports(vec![node2.did()]);
        node2.assert_transports(vec![node1.did(), node3.did()]);
        node3.assert_transports(vec![node2.did()]);
        assert_eq!(node1.dht().successors().list()?, vec![node2.did(),]);
        assert_eq!(node2.dht().successors().list()?, vec![
            node3.did(),
            node1.did()
        ]);
        assert_eq!(node3.dht().successors().list()?, vec![node2.did()]);
    }

    println!("=============================================");
    println!("||  now we connect node1 to node3 via DHT  ||");
    println!("=============================================");

    if node1.swarm.transport.get_connection(node3.did()).is_some() {
        assert!(matches!(
            node1.swarm.connect(node3.did()).await,
            Err(Error::AlreadyConnected)
        ));
    } else {
        node1.swarm.connect(node3.did()).await?;
    }
    wait_for_msgs([&node1, &node2, &node3]).await;
    assert_no_more_msg([&node1, &node2, &node3]).await;

    println!("=== Check state after connect via DHT ===");
    node1.assert_transports(vec![node2.did(), node3.did()]);
    node2.assert_transports(vec![node1.did(), node3.did()]);
    node3.assert_transports(vec![node1.did(), node2.did()]);
    assert_eq!(node1.dht().successors().list()?, vec![
        node2.did(),
        node3.did()
    ]);
    assert_eq!(node2.dht().successors().list()?, vec![
        node3.did(),
        node1.did()
    ]);
    assert_eq!(node3.dht().successors().list()?, vec![
        node1.did(),
        node2.did()
    ]);

    Ok((node1, node2, node3))
}

async fn test_triple_desc_ordered_nodes_connection(
    key1: SecretKey,
    key2: SecretKey,
    key3: SecretKey,
) -> Result<(Node, Node, Node)> {
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;
    let node3 = prepare_node(key3).await;

    println!("========================================");
    println!("||  now we connect node1 and node2    ||");
    println!("========================================");

    manually_establish_connection(&node1.swarm, &node2.swarm).await;
    wait_for_msgs([&node1, &node2, &node3]).await;
    assert_no_more_msg([&node1, &node2, &node3]).await;

    assert_eq!(node1.dht().successors().list()?, vec![node2.did()]);
    assert_eq!(node2.dht().successors().list()?, vec![node1.did()]);
    assert_eq!(node3.dht().successors().list()?, vec![]);

    println!("========================================");
    println!("||  now we start join node3 to node2  ||");
    println!("========================================");

    manually_establish_connection(&node3.swarm, &node2.swarm).await;
    wait_for_msgs([&node1, &node2, &node3]).await;
    assert_no_more_msg([&node1, &node2, &node3]).await;

    println!("=== Check state before connect via DHT ===");
    if node1.swarm.transport.get_connection(node3.did()).is_some() {
        node1.assert_transports(vec![node2.did(), node3.did()]);
        node2.assert_transports(vec![node1.did(), node3.did()]);
        node3.assert_transports(vec![node1.did(), node2.did()]);
        assert_eq!(node1.dht().successors().list()?, vec![
            node3.did(),
            node2.did()
        ]);
        assert_eq!(node2.dht().successors().list()?, vec![
            node1.did(),
            node3.did()
        ]);
        assert_eq!(node3.dht().successors().list()?, vec![
            node2.did(),
            node1.did()
        ]);
    } else {
        node1.assert_transports(vec![node2.did()]);
        node2.assert_transports(vec![node1.did(), node3.did()]);
        node3.assert_transports(vec![node2.did()]);
        assert_eq!(node1.dht().successors().list()?, vec![node2.did()]);
        assert_eq!(node2.dht().successors().list()?, vec![
            node1.did(),
            node3.did()
        ]);
        assert_eq!(node3.dht().successors().list()?, vec![node2.did()]);
    }

    println!("=============================================");
    println!("||  now we connect node1 to node3 via DHT  ||");
    println!("=============================================");

    if node1.swarm.transport.get_connection(node3.did()).is_some() {
        assert!(matches!(
            node1.swarm.connect(node3.did()).await,
            Err(Error::AlreadyConnected)
        ));
    } else {
        node1.swarm.connect(node3.did()).await?;
    }
    wait_for_msgs([&node1, &node2, &node3]).await;
    assert_no_more_msg([&node1, &node2, &node3]).await;

    println!("=== Check state after connect via DHT ===");
    node1.assert_transports(vec![node2.did(), node3.did()]);
    node2.assert_transports(vec![node1.did(), node3.did()]);
    node3.assert_transports(vec![node1.did(), node2.did()]);
    assert_eq!(node1.dht().successors().list()?, vec![
        node3.did(),
        node2.did()
    ]);
    assert_eq!(node2.dht().successors().list()?, vec![
        node1.did(),
        node3.did()
    ]);
    assert_eq!(node3.dht().successors().list()?, vec![
        node2.did(),
        node1.did()
    ]);

    Ok((node1, node2, node3))
}

#[tokio::test]
async fn test_fourth_node_connection() -> Result<()> {
    let [key1, key2, key3, key4]: [SecretKey; 4] = gen_ordered_keys::<4>();
    let (node1, node2, node3) = test_triple_ordered_nodes_connection(key1, key2, key3).await?;
    // we now have three connected nodes
    // node1 -> node2 -> node3
    //  |-<-----<---------<--|

    let node4 = prepare_node(key4).await;

    // Unless we use a fixed did value, we cannot fully predict the communication order
    // between node4 and the nodes, because we do not know the distance between node4 and
    // each node.
    //
    // Therefore, here we only guarantee that messages can be processed correctly without
    // checking the specific message order.
    //
    // In addition, we check the final state to ensure the entire process meets expectations.

    // connect node4 to node2
    manually_establish_connection(&node4.swarm, &node2.swarm).await;
    // Poll for convergence rather than sleeping a fixed amount: under the
    // release-LTO CI run with native WebRTC, 6s is not always enough and the
    // assertions below would flake. The expected final state is unchanged.
    wait_until_with_state(
        "node4 joined: DHT successors converged",
        || {
            Ok(
                node1.dht().successors().list()? == vec![node2.did(), node3.did(), node4.did()]
                    && node2.dht().successors().list()?
                        == vec![node3.did(), node4.did(), node1.did()]
                    && node3.dht().successors().list()?
                        == vec![node4.did(), node1.did(), node2.did()]
                    && node4.dht().successors().list()?
                        == vec![node1.did(), node2.did(), node3.did()],
            )
        },
        || describe_nodes([&node1, &node2, &node3, &node4]),
    )
    .await?;

    println!("=== Check state before connect via DHT ===");
    node1.assert_transports(vec![node2.did(), node3.did(), node4.did()]);
    node2.assert_transports(vec![node3.did(), node4.did(), node1.did()]);
    node3.assert_transports(vec![node4.did(), node1.did(), node2.did()]);
    node4.assert_transports(vec![node1.did(), node2.did(), node3.did()]);
    assert_eq!(node1.dht().successors().list()?, vec![
        node2.did(),
        node3.did(),
        node4.did(),
    ]);
    assert_eq!(node2.dht().successors().list()?, vec![
        node3.did(),
        node4.did(),
        node1.did(),
    ]);
    assert_eq!(node3.dht().successors().list()?, vec![
        node4.did(),
        node1.did(),
        node2.did(),
    ]);
    assert_eq!(node4.dht().successors().list()?, vec![
        node1.did(),
        node2.did(),
        node3.did(),
    ]);

    println!("========================================");
    println!("| test node4 connect node3 via dht     |");
    println!("========================================");

    if node4.swarm.transport.get_connection(node3.did()).is_some() {
        assert!(matches!(
            node4.swarm.connect(node3.did()).await,
            Err(Error::AlreadyConnected)
        ));
    } else {
        node4.swarm.connect(node3.did()).await?;
    }
    // Same as above: poll for the post-connect converged state instead of a
    // fixed 6s sleep so the test is robust under CI contention.
    wait_until_with_state(
        "node4 connected node3: DHT successors converged",
        || {
            Ok(
                node1.dht().successors().list()? == vec![node2.did(), node3.did(), node4.did()]
                    && node2.dht().successors().list()?
                        == vec![node3.did(), node4.did(), node1.did()]
                    && node3.dht().successors().list()?
                        == vec![node4.did(), node1.did(), node2.did()]
                    && node4.dht().successors().list()?
                        == vec![node1.did(), node2.did(), node3.did()],
            )
        },
        || describe_nodes([&node1, &node2, &node3, &node4]),
    )
    .await?;

    println!("=== Check state after connect via DHT ===");
    node1.assert_transports(vec![node2.did(), node3.did(), node4.did()]);
    node2.assert_transports(vec![node3.did(), node4.did(), node1.did()]);
    node3.assert_transports(vec![node4.did(), node1.did(), node2.did()]);
    node4.assert_transports(vec![node1.did(), node2.did(), node3.did()]);
    assert_eq!(node1.dht().successors().list()?, vec![
        node2.did(),
        node3.did(),
        node4.did()
    ]);
    assert_eq!(node2.dht().successors().list()?, vec![
        node3.did(),
        node4.did(),
        node1.did(),
    ]);
    assert_eq!(node3.dht().successors().list()?, vec![
        node4.did(),
        node1.did(),
        node2.did(),
    ]);
    assert_eq!(node4.dht().successors().list()?, vec![
        node1.did(),
        node2.did(),
        node3.did(),
    ]);

    Ok(())
}

#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_joining_between_bootstrap_and_successor_connects_successor_hint() -> Result<()> {
    let [key1, joining_key, key3, key4]: [SecretKey; 4] = gen_ordered_keys::<4>();
    let (node1, node2, node3) = test_triple_ordered_nodes_connection(key1, key3, key4).await?;
    let joining = prepare_node(joining_key).await;

    manually_establish_connection(&joining.swarm, &node1.swarm).await;
    wait_until(
        "joining peer connects past bootstrap successor self-report",
        || {
            Ok(joining
                .swarm
                .transport
                .get_connection(node2.did())
                .is_some())
        },
    )
    .await?;

    wait_for_msgs([&node1, &node2, &node3, &joining]).await;
    assert_no_more_msg([&node1, &node2, &node3, &joining]).await;

    joining.assert_transports(vec![node1.did(), node2.did(), node3.did()]);
    assert_eq!(node1.dht().successors().list()?, vec![
        joining.did(),
        node2.did(),
        node3.did(),
    ]);
    assert_eq!(joining.dht().successors().list()?, vec![
        node2.did(),
        node3.did(),
        node1.did(),
    ]);

    Ok(())
}

/// Wait until `cond` holds, re-probing it on every observed activity.
///
/// No probe is paced by a timer; `TEST_HANG_GUARD` only bounds a hang.
async fn wait_until(msg: &str, mut cond: impl FnMut() -> Result<bool>) -> Result<()> {
    wait_until_with_state(msg, &mut cond, String::new).await
}

/// Like [`wait_until`], but a hang reports `state()` for diagnosis.
async fn wait_until_with_state(
    msg: &str,
    mut cond: impl FnMut() -> Result<bool>,
    state: impl Fn() -> String,
) -> Result<()> {
    let probing = async {
        loop {
            let mark = activity_mark();
            if cond()? {
                return Ok(());
            }
            activity_after(mark).await;
        }
    };
    match timeout(TEST_HANG_GUARD, probing).await {
        Ok(reached) => reached,
        Err(_) => {
            let state = state();
            Err(Error::InvalidMessage(if state.is_empty() {
                format!("not reached within the hang guard: {msg}")
            } else {
                format!("not reached within the hang guard: {msg}\n{state}")
            }))
        }
    }
}

fn describe_nodes<'a>(nodes: impl IntoIterator<Item = &'a Node>) -> String {
    nodes
        .into_iter()
        .map(|node| {
            format!(
                "{:?}: successors={:?}, transports={:?}",
                node.did(),
                node.dht().successors().list().unwrap_or_default(),
                node.swarm.transport.get_connection_ids(),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn test_finger_when_disconnect() -> Result<()> {
    let key1 = SecretKey::random();
    let key2 = SecretKey::random();

    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;

    {
        assert!(node1.dht().lock_finger()?.is_empty());
        assert!(node1.dht().lock_finger()?.is_empty());
    }

    manually_establish_connection(&node1.swarm, &node2.swarm).await;

    // The data channels open and `on_channel_open -> join_dht` runs
    // asynchronously, so poll until both sides have joined each other rather
    // than asserting after a fixed wait.
    wait_until("node1 and node2 to join each other's DHT", || {
        let finger1 = node1.dht().lock_finger()?.clone().clone_finger();
        let finger2 = node2.dht().lock_finger()?.clone().clone_finger();
        Ok(finger1.into_iter().any(|x| x == Some(node2.did()))
            && finger2.into_iter().any(|x| x == Some(node1.did())))
    })
    .await?;

    node1.assert_transports(vec![node2.did()]);
    node2.assert_transports(vec![node1.did()]);

    println!("===================================");
    println!("| test disconnect node1 and node2 |");
    println!("===================================");
    node1.swarm.disconnect(node2.did()).await?;

    // node1 closes locally; node2 learns via the data channel closing and
    // tears its side down promptly (without waiting for the ICE `Failed`
    // timeout). Poll until both sides have removed the connection.
    wait_until("both sides to drop the connection", || {
        Ok(node1.swarm.transport.get_connection(node2.did()).is_none()
            && node2.swarm.transport.get_connection(node1.did()).is_none())
    })
    .await?;

    node1.assert_transports(vec![]);
    node2.assert_transports(vec![]);

    wait_until("both sides to remove each other from DHT fingers", || {
        let finger1 = node1.dht().lock_finger()?.clone().clone_finger();
        let finger2 = node2.dht().lock_finger()?.clone().clone_finger();
        Ok(finger1.into_iter().all(|x| x.is_none()) && finger2.into_iter().all(|x| x.is_none()))
    })
    .await?;

    Ok(())
}

/// Regression (`#1221` Item 2): `MessageHandler::find_successor_for_query` consults
/// `TopologyState::bridged` only for query-level resolution:
/// - `FindSuccessorReportHandler::None` (`strict: false`) reports `bridged_peer`.
/// - `FindSuccessorReportHandler::Connect` (`strict: false`) reports the connected `head`.
/// - `strict: true` routes via the connected `via` successor (`RemoteAction(via, ..)`).
#[tokio::test]
async fn test_find_successor_for_query_isolates_connect_and_routes_strict_via_bridge() -> Result<()>
{
    use crate::dht::PeerRingAction;
    use crate::message::FindSuccessorSend;

    let [key1, key2, key3]: [SecretKey; 3] = gen_ordered_keys::<3>();
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;
    let node3 = prepare_node(key3).await;

    manually_establish_connection(&node1.swarm, &node3.swarm).await;
    wait_for_msgs([&node1, &node3]).await;

    // `node1` has connected head `node3`, and records `node2` in `(node1, node3)` bridged via `node3`.
    node1
        .dht()
        .record_bridged_peers(node3.did(), vec![node2.did()])?;

    let handler = MessageHandler::new(node1.swarm.transport.clone());

    // 1. Application lookup (`None`, `strict: false`) reports `node2`.
    let app_query = FindSuccessorSend {
        did: node2.did(),
        strict: false,
        then: FindSuccessorReportHandler::None,
    };
    assert_eq!(
        handler.find_successor_for_query(&app_query)?,
        PeerRingAction::Some(node2.did())
    );

    // 2. Bootstrap `Connect` (`strict: false`) reports connected `head` (`node3`), not unconnected `node2`.
    let connect_query = FindSuccessorSend {
        did: node2.did(),
        strict: false,
        then: FindSuccessorReportHandler::Connect {
            request_id: crate::utils::new_uuid(),
        },
    };
    assert_eq!(
        handler.find_successor_for_query(&connect_query)?,
        PeerRingAction::Some(node3.did())
    );

    // 3. Strict lookup (`strict: true`) routes via `node3` (`via`) instead of unconnected `node2`.
    let strict_query = FindSuccessorSend {
        did: node2.did(),
        strict: true,
        then: FindSuccessorReportHandler::Connect {
            request_id: crate::utils::new_uuid(),
        },
    };
    assert_eq!(
        handler.find_successor_for_query(&strict_query)?,
        PeerRingAction::RemoteAction(
            node3.did(),
            crate::dht::PeerRingRemoteAction::FindSuccessor(node2.did()),
        )
    );

    Ok(())
}

/// In a 4-node ring `A < B < C < D` where `A` has successors `[C, D]` and passive bridge hint
/// `B via D`, and `D` has successors `[A, B]`, a strict lookup `FindSuccessorSend { did: B,
/// strict: true }` at `A` routes to `D`, and `D` forwards directly to `B` rather than cycling
/// back to `A` via `D`'s successor head `A`.
#[tokio::test]
async fn test_strict_bridge_lookup_must_not_return_to_the_same_query_node() -> Result<()> {
    use crate::dht::types::Chord;
    use crate::dht::PeerRingAction;
    use crate::message::FindSuccessorSend;
    use crate::message::HandleMsg;
    use crate::message::HandlerContext;
    use crate::message::PayloadSender;

    let [key_a, key_b, key_c, key_d]: [SecretKey; 4] = gen_ordered_keys::<4>();
    let node_a = prepare_node(key_a).await;
    let node_b = prepare_node(key_b).await;
    let node_c = prepare_node(key_c).await;
    let node_d = prepare_node(key_d).await;

    manually_establish_connection(&node_a.swarm, &node_c.swarm).await;
    manually_establish_connection(&node_a.swarm, &node_d.swarm).await;
    wait_for_msgs([&node_a, &node_c, &node_d]).await;

    manually_establish_connection(&node_d.swarm, &node_b.swarm).await;
    // Drain the initial topology query emitted on opening `D <-> B` so the background
    // mesh discovery does not connect `A <-> B` before we test the bridged lookup.
    let _ = node_d.listen_once().await;
    let _ = node_b.listen_once().await;

    // `A` knows `[C, D]` and has passive bridge hint `B via D`.
    node_a
        .dht()
        .record_bridged_peers(node_d.did(), vec![node_b.did()])?;
    assert_eq!(node_a.dht().successors().list()?, vec![
        node_c.did(),
        node_d.did()
    ]);
    assert!(node_d
        .dht()
        .successors()
        .list()?
        .starts_with(&[node_a.did(), node_b.did()]));

    let strict_query = FindSuccessorSend {
        did: node_b.did(),
        strict: true,
        then: FindSuccessorReportHandler::Connect {
            request_id: crate::utils::new_uuid(),
        },
    };

    let handler_a = MessageHandler::new(node_a.swarm.transport.clone());
    let handler_d = MessageHandler::new(node_d.swarm.transport.clone());

    // `A` routes the strict lookup for `B` to `D` (`via`).
    assert_eq!(
        handler_a.find_successor_for_query(&strict_query)?,
        PeerRingAction::RemoteAction(
            node_d.did(),
            crate::dht::PeerRingRemoteAction::FindSuccessor(node_b.did()),
        )
    );

    // Even though ordinary `D.dht().find_successor(B)` points back to `A` (`head = A`),
    // `D.find_successor_for_query` resolves directly to `B` because `D` is connected to /
    // references `B`.
    assert_eq!(
        node_d.dht().find_successor(node_b.did())?,
        PeerRingAction::RemoteAction(
            node_a.did(),
            crate::dht::PeerRingRemoteAction::FindSuccessor(node_b.did()),
        )
    );
    assert_eq!(
        handler_d.find_successor_for_query(&strict_query)?,
        PeerRingAction::Some(node_b.did())
    );

    // Execute the full handler hop `A -> D -> B` and verify `B` receives the strict query.
    let initial_payload = node_a
        .swarm
        .transport
        .protocol_egress()
        .originate(
            Message::FindSuccessorSend(strict_query.clone()),
            node_a.did(),
            Some(node_a.did()),
        )
        .await?;
    handler_a
        .handle(
            &HandlerContext::unbound_for_test(&initial_payload),
            &strict_query,
        )
        .await?;

    let saw_at_d = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match node_d.listen_once().await {
                Some(pkt) => {
                    if matches!(
                        pkt.transaction.data::<Message>(),
                        Ok(Message::FindSuccessorSend(ref q)) if q.strict && q.did == node_b.did()
                    ) {
                        assert_eq!(pkt.relay.destination, node_d.did());
                        assert_eq!(pkt.relay.next_hop, node_d.did());
                        return true;
                    }
                }
                None => {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(saw_at_d, "expected strict query to arrive at node_d");

    let saw_at_b = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match node_b.listen_once().await {
                Some(pkt) => {
                    if matches!(
                        pkt.transaction.data::<Message>(),
                        Ok(Message::FindSuccessorSend(ref q)) if q.strict && q.did == node_b.did()
                    ) {
                        assert_eq!(pkt.relay.destination, node_b.did());
                        assert_eq!(pkt.relay.next_hop, node_b.did());
                        return true;
                    }
                }
                None => {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(saw_at_b, "expected strict query to arrive at node_b");

    Ok(())
}
