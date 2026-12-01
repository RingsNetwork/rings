use std::collections::BTreeSet;
use std::str::FromStr;

use bytes::Bytes;
#[cfg(feature = "dummy")]
use rings_transport::connections::dummy_controlled;
use rings_transport::core::transport::TransportConnectionState;
#[cfg(feature = "dummy")]
use tokio::time::timeout;
#[cfg(feature = "dummy")]
use tokio::time::Duration;

use crate::dht::entry::Entry;
use crate::dht::entry::EntryKind;
use crate::dht::entry::EntryOperation;
use crate::dht::entry::PlacedEntryOperation;
#[cfg(feature = "dummy")]
use crate::dht::Did;
#[cfg(feature = "dummy")]
use crate::dht::PeerRingAction;
#[cfg(feature = "dummy")]
use crate::dht::PeerRingRemoteAction;
use crate::dht::StorageKey;
#[cfg(feature = "dummy")]
use crate::ecc::tests::gen_ordered_keys;
use crate::ecc::SecretKey;
use crate::error::Error;
use crate::error::Result;
use crate::message;
use crate::message::FindSuccessorReportHandler;
use crate::message::Message;
#[cfg(feature = "dummy")]
use crate::message::MessageHandler;
#[cfg(feature = "dummy")]
use crate::message::MessageVerificationExt;
use crate::message::OperationDigest;
use crate::message::StoreOutcome;
use crate::swarm::storage_api::StoreQuorum;
#[cfg(feature = "dummy")]
use crate::tests::default::dummy_hooks::ControlledDeliveryGuard;
#[cfg(feature = "dummy")]
use crate::tests::default::has_connection_in_state;
use crate::tests::default::prepare_node;
use crate::tests::default::wait_for_connection_state;
use crate::tests::default::wait_for_finger;
use crate::tests::default::wait_for_msgs;
use crate::tests::default::wait_for_predecessor;
use crate::tests::default::wait_for_storage_entry;
use crate::tests::default::wait_for_successor;
use crate::tests::default::Node;
use crate::tests::default::TEST_HANG_GUARD;
#[cfg(feature = "dummy")]
use crate::tests::fixed_secret_keys;
use crate::tests::manually_establish_connection;

/// Deliver every queued controlled event, each to a live connection; see [`deliver_until`].
#[cfg(feature = "dummy")]
async fn drain_controlled_dummy_events() {
    deliver_until("controlled queue drained", RetiredTarget::Forbidden, || {
        Ok(dummy_controlled::pending() == 0)
    })
    .await
    .expect("the controlled queue drains within the step bound");
}

#[cfg(feature = "dummy")]
async fn drain_node_messages(nodes: &[&Node]) {
    loop {
        let mut drained = false;
        for node in nodes {
            while node.try_listen_once().await.is_some() {
                drained = true;
            }
        }
        if !drained {
            return;
        }
        tokio::task::yield_now().await;
    }
}

#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_wait_for_msgs_does_not_ignore_controlled_transport_events() {
    let _controlled = ControlledDeliveryGuard::new();
    let node1 = prepare_node(SecretKey::random()).await;
    let node2 = prepare_node(SecretKey::random()).await;
    manually_establish_connection(&node1.swarm, &node2.swarm).await;

    assert!(dummy_controlled::pending() > 0);
    let wait = timeout(Duration::from_millis(20), wait_for_msgs([&node1, &node2])).await;

    assert!(wait.is_err(), "transport-queued events are not quiescent");
}

#[tokio::test]
async fn test_handle_join() -> Result<()> {
    let key1 = SecretKey::random();
    let key2 = SecretKey::random();
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;
    manually_establish_connection(&node1.swarm, &node2.swarm).await;
    assert!(node1.listen_once().await.is_some());
    assert!(node1.dht().successors().list()?.contains(&node2.did()));
    Ok(())
}

#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_join_dht_keeps_local_join_when_convergence_send_fails() -> Result<()> {
    dummy_controlled::enable(true);

    let key1 = SecretKey::random();
    let key2 = SecretKey::random();
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;
    manually_establish_connection(&node1.swarm, &node2.swarm).await;

    assert!(
        node1.dht().successors().list()?.is_empty(),
        "controlled delivery should prevent automatic DataChannelOpen join"
    );

    // Saturate all of node1's outbound transfer capacity classes toward node2 (and drop inbound
    // frames from node2 so node2's own convergence queries do not trigger sender-bounded answers)
    // before delivering ChannelOpen: the real callback admission path (`on_channel_open` ->
    // `admit_pending_connection`) commits local admission while every follow-up convergence send
    // from node1 fails with backpressure.
    dummy_controlled::set_drop_messages(true);
    let held_capacity = node1
        .swarm
        .transport
        .hold_all_outbound_capacity_for_test(node2.did())?;
    let node1_dispatched = crate::tests::DispatchedFrames::from_now(&node1.swarm.transport);

    drain_controlled_dummy_events().await;

    assert_eq!(
        node1_dispatched.count(),
        0,
        "follow-up convergence send from node1 must fail under saturated outbound capacity"
    );
    drop(held_capacity);
    dummy_controlled::set_drop_messages(false);
    dummy_controlled::enable(false);

    assert!(node1.swarm.is_peer_admitted(node2.did())?);
    assert!(
        node1.dht().successors().list()?.contains(&node2.did()),
        "local join must survive failed follow-up convergence sends"
    );

    Ok(())
}

#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_handle_dht_notify_remote_action_sends_predecessor_to_target() -> Result<()> {
    dummy_controlled::enable(true);

    let [key1, key2, key3]: [SecretKey; 3] = gen_ordered_keys::<3>();
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;
    let node3 = prepare_node(key3).await;
    manually_establish_connection(&node1.swarm, &node2.swarm).await;

    drain_controlled_dummy_events().await;
    drain_node_messages(&[&node1, &node2, &node3]).await;

    // Clear any empty controlled queue so this test exercises only the
    // explicit handler action below.
    dummy_controlled::enable(false);

    let handler = MessageHandler::new(node1.swarm.transport.clone());
    handler
        .handle_dht_events(&PeerRingAction::RemoteAction(
            node2.did(),
            PeerRingRemoteAction::Notify(node3.did()),
        ))
        .await?;

    let payload = timeout(Duration::from_secs(1), node2.listen_once())
        .await
        .expect("notify target should receive a message")
        .expect("notify target message stream should stay open");

    assert_eq!(payload.transaction.destination, node2.did());
    match payload.transaction.data::<Message>()? {
        Message::NotifyPredecessorSend(message::NotifyPredecessorSend { did }) => {
            assert_eq!(did, node3.did());
        }
        other => panic!("expected NotifyPredecessorSend, got {other:?}"),
    }

    Ok(())
}

/// Upper bound on scheduler steps [`deliver_until`] takes before it declares the
/// awaited state unreachable. A step is one observation, at most one FIFO delivery,
/// and one cooperative yield, so the bound counts events, never wall-clock time.
#[cfg(feature = "dummy")]
const CONTROLLED_STEP_BOUND: usize = 4_096;

/// Cooperative yields [`deliver_to_quiescence`] grants runnable tasks before it re-checks the
/// quiescence predicates; the predicates, not this count, decide quiescence.
#[cfg(feature = "dummy")]
const QUIESCENCE_YIELDS: usize = 64;

/// Seed of the dummy connection identifiers in [`test_handle_connect_node`].
#[cfg(feature = "dummy")]
const CONNECT_NODE_DUMMY_SEED: u64 = 850;

/// What [`deliver_until`] concludes from a delivery whose target connection is gone.
#[cfg(feature = "dummy")]
#[derive(Clone, Copy)]
enum RetiredTarget {
    /// The schedule under test never retires a target: such a delivery is a failure.
    Forbidden,
    /// A retired target is a legal protocol outcome (e.g. a glare close); the event is consumed.
    Consumed,
}

/// Drive the controlled dummy queue in FIFO order until `reached` holds.
///
/// Each step first observes `reached`, then delivers the oldest queued event (if
/// any) and yields once so that tasks spawned by the delivered handler run. A
/// delivery whose target connection was already retired is judged by `retired`.
///
/// Pre: controlled delivery is enabled on this thread.
/// Post: returns only after `reached` was observed true. Failing to reach it
/// within [`CONTROLLED_STEP_BOUND`] steps panics with `label`. The schedule is a
/// function of the queue alone; no step reads a clock.
#[cfg(feature = "dummy")]
async fn deliver_until(
    label: &str,
    retired: RetiredTarget,
    mut reached: impl FnMut() -> Result<bool>,
) -> Result<()> {
    for _ in 0..CONTROLLED_STEP_BOUND {
        if reached()? {
            return Ok(());
        }
        if dummy_controlled::pending() > 0 {
            let delivered = dummy_controlled::deliver(0).await;
            if let RetiredTarget::Forbidden = retired {
                assert!(
                    delivered,
                    "{label}: controlled event targets a live connection"
                );
            }
        }
        tokio::task::yield_now().await;
    }
    panic!("{label} not reached within {CONTROLLED_STEP_BOUND} controlled steps");
}

/// Whether no node has work in flight that could emit a controlled event.
///
/// A task parked on a timer is not woken by yields, but every such task in this flow holds
/// observable state while it waits: a send waiting for readiness holds an admitted transfer,
/// and a handshake holds a pending connection. So these predicates, not a count of scheduler
/// turns, decide quiescence.
///
/// Exception: a link-control send runs as a detached task holding a `LinkControlPermit`, which
/// none of these predicates count. It is assumed immediate here, because the dummy `send`
/// resolves on its first poll unless a test gate is set, and this test sets none.
#[cfg(feature = "dummy")]
fn controlled_run_quiescent(nodes: &[&Node]) -> bool {
    dummy_controlled::pending() == 0 && nodes.iter().all(|node| !node.in_flight())
}

/// Deliver until the controlled run is quiescent over `nodes`.
///
/// ```text
/// quiescent ≡ pending() = 0 ∧ ∀ n. ¬handshaking(n) ∧ ¬inbound(n) ∧ ¬outbound(n)
/// ```
///
/// The state is re-checked after [`QUIESCENCE_YIELDS`] cooperative yields, so a runnable task
/// that was about to start new work has had its turn to make it observable first.
#[cfg(feature = "dummy")]
async fn deliver_to_quiescence(nodes: &[&Node]) -> Result<()> {
    for _ in 0..CONTROLLED_STEP_BOUND {
        deliver_until("controlled run quiescent", RetiredTarget::Consumed, || {
            Ok(controlled_run_quiescent(nodes))
        })
        .await?;
        for _ in 0..QUIESCENCE_YIELDS {
            tokio::task::yield_now().await;
        }
        if controlled_run_quiescent(nodes) {
            return Ok(());
        }
    }
    panic!("controlled run not quiescent within {CONTROLLED_STEP_BOUND} drains");
}

/// Hop signers of the messages `node` received from `origin` that satisfy `matches`: for each
/// such message, the signer of the hop that delivered it.
#[cfg(feature = "dummy")]
async fn received_hops(node: &Node, origin: Did, matches: fn(&Message) -> bool) -> Vec<Did> {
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

/// Reachability of a connection signalled through the DHT.
///
/// Let `d(n1) < d(n2) < d(n3)`, `C(a, b)` mean that `a` holds a `Connected`
/// connection to `b`, and `S(a)` be the successor list of `a`. Let `σ` be the
/// FIFO schedule of the controlled dummy queue. `σ` depends on no clock, so the
/// run does not depend on wall-clock time or on suite load. The identities and
/// the dummy identifiers are fixed; other randomness (transaction ids, nonces)
/// has not been audited for an effect on queue order.
///
/// ```text
/// E₀ = { n3–n2, n1–n2 }                              (out-of-band bootstrap)
/// P₀ ≡ C(n1,n2) ∧ C(n2,n3) ∧ n2 ∈ S(n1) ∧ n3 ∈ S(n2) ∧ n2 ∈ S(n3)
/// P₁ ≡ C(n1,n3) ∧ C(n3,n1)
///      ∧ S(n1) = [n2, n3] ∧ S(n2) = [n3, n1] ∧ S(n3) = [n1, n2]
/// W  ≡ n3 received ConnectNodeSend from n1 via n2
///      ∧ n1 received ConnectNodeReport from n3 via n2
///
/// (1)  E₀ ⊢_σ ◇P₀,  and in the first state with P₀, n1 has no link to n3,
///      neither admitted nor pending
/// (2)  P₀ ; connect(n1, n3) ⊢_σ ◇P₁
/// (3)  P₁ ∧ quiescent ⟹ □P₁      (see deliver_to_quiescence: no event queued, and no
///                                   handshake, inbound message or outbound transfer in flight)
/// (4)  W                           (the link in P₁ came from n1's relayed connect)
/// ```
///
/// In (2), n2 is n1's only neighbour when `connect` runs, so its `ConnectNodeSend`
/// can reach n3 only through n2. (4) makes that observable instead of inferring it
/// from `C(n1, n3)`, which a connect started by n3 could also produce. (3) is
/// checked by driving to quiescence and re-asserting `P₁`. The claim is liveness
/// along one fair schedule, not along every interleaving; the all-orders question
/// belongs to `test_dht_schedule` and the Stateright model.
///
/// No real-WebRTC form of this relayed connect is kept here:
/// `message::handlers::connection::test_connection::test_triple_nodes_*` issue the relayed
/// `connect` only when the join has not already linked n1 and n3, and they wait on
/// wall-clock helpers. A dedicated real-transport smoke test is tracked in #882.
#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_handle_connect_node() -> Result<()> {
    let [key1, key2, key3] = fixed_secret_keys::<3>()?;
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;
    let node3 = prepare_node(key3).await;
    let _controlled = ControlledDeliveryGuard::new();
    dummy_controlled::set_seed(CONNECT_NODE_DUMMY_SEED);
    let connected = TransportConnectionState::Connected;

    manually_establish_connection(&node3.swarm, &node2.swarm).await;
    manually_establish_connection(&node1.swarm, &node2.swarm).await;

    deliver_until("P0: n1-n2-n3 path joined", RetiredTarget::Forbidden, || {
        Ok(has_connection_in_state(&node1, node2.did(), connected)
            && has_connection_in_state(&node2, node3.did(), connected)
            && node1.dht().successors().contains(&node2.did())?
            && node2.dht().successors().contains(&node3.did())?
            && node3.dht().successors().contains(&node2.did())?)
    })
    .await?;
    assert!(
        node1.swarm.transport.get_connection(node3.did()).is_none()
            && !node1.swarm.has_unadmitted_connection(node3.did())?,
        "n1 has neither an admitted nor a pending link to n3 before the DHT-signalled connect"
    );

    node1.swarm.connect(node3.did()).await?;

    let p1 = || {
        Ok(has_connection_in_state(&node1, node3.did(), connected)
            && has_connection_in_state(&node3, node1.did(), connected)
            && node1.dht().successors().list()? == vec![node2.did(), node3.did()]
            && node2.dht().successors().list()? == vec![node3.did(), node1.did()]
            && node3.dht().successors().list()? == vec![node1.did(), node2.did()])
    };
    deliver_until(
        "P1: n1-n3 connected via n2, successors converged",
        RetiredTarget::Consumed,
        p1,
    )
    .await?;
    deliver_to_quiescence(&[&node1, &node2, &node3]).await?;
    assert!(p1()?, "P1 is stable once the controlled run is quiescent");

    let is_send = |message: &Message| matches!(message, Message::Connect(msg) if msg.step.is_initiator_step());
    let is_report = |message: &Message| matches!(message, Message::Connect(msg) if msg.step.is_responder_step());
    assert!(
        received_hops(&node3, node1.did(), is_send)
            .await
            .contains(&node2.did()),
        "n3 received n1's Connect offer relayed by n2"
    );
    assert!(
        received_hops(&node1, node3.did(), is_report)
            .await
            .contains(&node2.did()),
        "n1 received n3's Connect answer relayed by n2"
    );
    Ok(())
}

#[tokio::test]
async fn test_handle_notify_predecessor() -> Result<()> {
    let key1 = SecretKey::random();
    let key2 = SecretKey::random();
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;
    manually_establish_connection(&node1.swarm, &node2.swarm).await;

    wait_for_connection_state(&node1, node2.did(), TransportConnectionState::Connected).await?;
    wait_for_successor(&node1, node2.did()).await?;
    wait_for_successor(&node2, node1.did()).await?;
    node1
        .swarm
        .send_core_message_for_test(
            Message::NotifyPredecessorSend(message::NotifyPredecessorSend { did: node1.did() }),
            node2.did(),
        )
        .await
        .unwrap();
    wait_for_predecessor(&node2, node1.did()).await?;
    assert!(node1.dht().successors().list()?.contains(&node2.did()));

    Ok(())
}

#[tokio::test]
async fn test_handle_find_successor_increase() -> Result<()> {
    let mut key1 = SecretKey::random();
    let mut key2 = SecretKey::random();
    if key1.address() > key2.address() {
        (key1, key2) = (key2, key1)
    }
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;
    manually_establish_connection(&node1.swarm, &node2.swarm).await;

    wait_for_connection_state(&node1, node2.did(), TransportConnectionState::Connected).await?;
    wait_for_successor(&node1, node2.did()).await?;
    wait_for_successor(&node2, node1.did()).await?;
    node1
        .swarm
        .send_core_message_for_test(
            Message::NotifyPredecessorSend(message::NotifyPredecessorSend { did: node1.did() }),
            node2.did(),
        )
        .await
        .unwrap();
    wait_for_predecessor(&node2, node1.did()).await?;
    assert!(node1.dht().successors().list()?.contains(&node2.did()));

    println!("node1: {:?}, node2: {:?}", node1.did(), node2.did());
    let connect_token = crate::utils::new_uuid();
    node2
        .dht()
        .begin_connect_lookup(node1.did(), connect_token)?;
    node2
        .swarm
        .send_core_message_for_test(
            Message::FindSuccessorSend(message::FindSuccessorSend {
                did: node2.did(),
                then: FindSuccessorReportHandler::Connect {
                    request_id: connect_token,
                },
                strict: true,
            }),
            node1.did(),
        )
        .await
        .unwrap();
    wait_for_msgs([&node1, &node2]).await;
    assert!(node2.dht().successors().list()?.contains(&node1.did()));
    assert!(node1.dht().successors().list()?.contains(&node2.did()));

    Ok(())
}

#[tokio::test]
async fn test_handle_find_successor_decrease() -> Result<()> {
    let mut key1 = SecretKey::random();
    let mut key2 = SecretKey::random();
    // key 2 > key 1 here
    if key1.address() < key2.address() {
        (key1, key2) = (key2, key1)
    }
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;
    manually_establish_connection(&node1.swarm, &node2.swarm).await;

    wait_for_connection_state(&node1, node2.did(), TransportConnectionState::Connected).await?;
    wait_for_successor(&node1, node2.did()).await?;
    wait_for_successor(&node2, node1.did()).await?;
    wait_for_finger(&node1, node2.did()).await?;
    wait_for_finger(&node2, node1.did()).await?;
    node1
        .swarm
        .send_core_message_for_test(
            Message::NotifyPredecessorSend(message::NotifyPredecessorSend { did: node1.did() }),
            node2.did(),
        )
        .await
        .unwrap();
    wait_for_predecessor(&node2, node1.did()).await?;
    assert!(node1.dht().successors().list()?.contains(&node2.did()));
    println!("node1: {:?}, node2: {:?}", node1.did(), node2.did());
    let connect_token = crate::utils::new_uuid();
    node2
        .dht()
        .begin_connect_lookup(node1.did(), connect_token)?;
    node2
        .swarm
        .send_core_message_for_test(
            Message::FindSuccessorSend(message::FindSuccessorSend {
                did: node2.did(),
                then: FindSuccessorReportHandler::Connect {
                    request_id: connect_token,
                },
                strict: true,
            }),
            node1.did(),
        )
        .await
        .unwrap();
    wait_for_msgs([&node1, &node2]).await;
    let dht1_successor = node1.dht().successors();
    let dht2_successor = node2.dht().successors();
    assert!(dht2_successor.list()?.contains(&node1.did()));
    assert!(dht1_successor.list()?.contains(&node2.did()));

    Ok(())
}

/// Two nodes, each the other's successor, `node2` knowing `node1` as its predecessor: the
/// owner of a placement a fixed key pair puts at `node2`.
async fn connected_storage_pair() -> Result<(Node, Node)> {
    // random key may failed here, because if key1 is more close to virtual_peer
    // key2 will try send msg back to key1
    let key1 =
        SecretKey::from_str("ff3e0ea83de6909db79f3452764a24efb25c86c1e85c7c453d903c0cf462df07")
            .unwrap();
    let key2 =
        SecretKey::from_str("f782f6b07ae0151b5f83ff49f46087a7a45eb5c97d210c907a2b52ffece4be69")
            .unwrap();
    println!(
        "test with key1: {:?}, key2: {:?}",
        key1.address(),
        key2.address()
    );
    let node1 = prepare_node(key1).await;
    let node2 = prepare_node(key2).await;
    manually_establish_connection(&node1.swarm, &node2.swarm).await;

    // node1's successor is node2
    // node2's successor is node1
    wait_for_connection_state(&node1, node2.did(), TransportConnectionState::Connected).await?;
    wait_for_successor(&node1, node2.did()).await?;
    wait_for_successor(&node2, node1.did()).await?;
    node1
        .swarm
        .send_core_message_for_test(
            Message::NotifyPredecessorSend(message::NotifyPredecessorSend { did: node1.did() }),
            node2.did(),
        )
        .await
        .unwrap();
    wait_for_predecessor(&node2, node1.did()).await?;
    assert!(node1.dht().successors().list()?.contains(&node2.did()));

    Ok((node1, node2))
}

#[tokio::test]
async fn test_handle_storage() -> Result<()> {
    let (node1, node2) = connected_storage_pair().await?;
    assert!(node2.dht().storage.count().await.unwrap() == 0);
    let message = String::from("this is a test string");
    // the entry_key is hash of string
    let entry: Entry = (message.clone(), message.clone()).try_into().unwrap();
    let now_ms = node1.swarm.transport.now_ms();
    let op = node1
        .dht()
        .stamp_operation(EntryOperation::Overwrite(entry.clone()), now_ms, None)
        .await?
        .with_author_proofs(node1.did(), node1.swarm.transport.message_signer(), now_ms)?;
    node1
        .swarm
        .send_core_message_for_test(
            Message::EntryMutate(crate::message::EntryMutate::Placed(PlacedEntryOperation {
                placement: entry.did,
                op,
                report: false,
            })),
            node2.did(),
        )
        .await
        .unwrap();
    let data = wait_for_storage_entry(&node2, StorageKey::new(EntryKind::Data, entry.did)).await?;
    assert!(node1.dht().storage.count().await.unwrap() == 0);
    assert!(node2.dht().storage.count().await.unwrap() > 0);
    assert_eq!(data.data[0], Bytes::from(message));
    Ok(())
}

/// The one-report law of a store report (#866): the owner of an operation's placement reports a
/// reported operation to its origin once, and an unreported one never. The origin's receipt,
/// awaited before the operation leaves, resolves on the report.
#[tokio::test]
async fn test_an_owner_reports_a_reported_operation_once_and_an_unreported_one_never() -> Result<()>
{
    let (node1, node2) = connected_storage_pair().await?;
    let unreported: Entry = ("unreported".to_string(), "a".to_string()).try_into()?;
    let reported: Entry = ("reported".to_string(), "b".to_string()).try_into()?;
    let now_ms = node1.swarm.transport.now_ms();
    let unreported_op = node1
        .dht()
        .stamp_operation(EntryOperation::Overwrite(unreported.clone()), now_ms, None)
        .await?
        .with_author_proofs(node1.did(), node1.swarm.transport.message_signer(), now_ms)?;
    let reported_op = node1
        .dht()
        .stamp_operation(EntryOperation::Overwrite(reported.clone()), now_ms, None)
        .await?
        .with_author_proofs(node1.did(), node1.swarm.transport.message_signer(), now_ms)?;
    let digest = OperationDigest::of(&reported_op)?;
    let receipt = node1.swarm.transport.store_reports.expect(
        digest,
        BTreeSet::from([reported.did]),
        StoreQuorum::Every,
    );

    for (placement, op, report) in [
        (unreported.did, unreported_op, false),
        (reported.did, reported_op, true),
    ] {
        node1
            .swarm
            .send_core_message_for_test(
                Message::EntryMutate(crate::message::EntryMutate::Placed(PlacedEntryOperation {
                    placement,
                    op,
                    report,
                })),
                node2.did(),
            )
            .await?;
    }
    let stored = tokio::time::timeout(TEST_HANG_GUARD, receipt)
        .await
        .map_err(|_| Error::InvalidMessage("no store report within the hang guard".to_string()))?;

    assert_eq!(stored, Ok(()));
    let mut reports = Vec::new();
    while let Some(payload) = node1.try_listen_once().await {
        if let Ok(Message::EntryMutateReport(crate::message::EntryMutateReport::Affine {
            operation,
            placement,
            outcome,
        })) = payload.transaction.data::<Message>()
        {
            reports.push((operation, placement, outcome));
        }
    }
    assert_eq!(
        reports.len(),
        1,
        "one report, for the reported operation only"
    );
    assert!(reports.iter().all(|(operation, placement, outcome)| {
        *operation == digest && *placement == reported.did && *outcome == StoreOutcome::Stored
    }));
    Ok(())
}
