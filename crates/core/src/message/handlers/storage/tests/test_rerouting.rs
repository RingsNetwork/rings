//! Conformance of the rerouting automaton with the dummy transport (#859), on the path the
//! model checks: the writer's admitted generation toward the owner dies (`Die`, the send
//! terminal mark of `terminate_accepted_connection`) while the topology still routes to it
//! (`TopologyReferencesOnlyAdmitted`), so the operation's send is refused before acceptance
//! with `SwarmMissDidInTable` and the placement waits (`Waiting`, witnessed by its listener on
//! the link epoch). The dead generation then closes (`Close`) and a replacement is admitted
//! (`Dial`, `Admit`); the admission is the event that wakes the placement. No wall-clock wait
//! is involved: the test drives the events and awaits the operation's own completion.

use std::cmp::Ordering;
use std::fmt::Debug;
use std::future::poll_fn;
use std::future::Future;
use std::pin::Pin;
use std::task::Poll;

use bytes::Bytes;
use futures::pin_mut;

use super::super::operate_entry;
use super::test_support::assert_cached_data_values;
use super::test_support::next_generated_key;
use super::test_support::next_payload_matching;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryKind;
use crate::dht::entry::EntryOperation;
use crate::dht::Did;
use crate::dht::OperateRoute;
use crate::ecc::tests::gen_ordered_keys;
use crate::error::Error;
use crate::error::Result;
use crate::lifecycle::StopSource;
use crate::message::types::EntryMutate;
use crate::message::types::Message;
use crate::message::ChordStorageInterface;
use crate::swarm::transport::Attempts;
use crate::tests::activity::activity_after;
use crate::tests::activity::activity_mark;
use crate::tests::activity::swarms_quiescent;
use crate::tests::default::prepare_node;
use crate::tests::default::wait_for_msgs;
use crate::tests::default::wait_until_result;
use crate::tests::default::Node;
use crate::tests::default::TEST_HANG_GUARD;
use crate::tests::manually_establish_connection;

/// Two linked nodes, ordered so that `owner` holds `topic`'s placement: `(writer, owner)`.
async fn linked_route(topic: &str) -> Result<(Node, Node)> {
    let mut keys = gen_ordered_keys::<2>().into_iter();
    let first = prepare_node(next_generated_key(&mut keys)?).await;
    let second = prepare_node(next_generated_key(&mut keys)?).await;
    let placement = Entry::gen_did(topic)?;
    let (writer, owner) = if placement != second.did()
        && Did::cmp_from_observer(second.did(), placement, first.did()) == Ordering::Less
    {
        (first, second)
    } else {
        (second, first)
    };
    manually_establish_connection(&writer.swarm, &owner.swarm).await;
    wait_for_msgs([&writer, &owner]).await;
    assert_eq!(
        writer.dht().operate_route(placement, EntryKind::Data)?,
        OperateRoute::Remote(owner.did())
    );
    Ok((writer, owner))
}

/// `Die`: mark the writer's admitted generation toward `owner` send-terminal; the topology
/// keeps routing to it until the generation closes.
fn kill_generation(writer: &Node, owner: &Node) -> Result<()> {
    let admitted = writer
        .swarm
        .transport
        .admitted_send_connection(owner.did())?
        .ok_or(Error::SwarmMissDidInTable(owner.did()))?;
    assert!(
        admitted.mark_send_terminal()?,
        "the generation was sendable"
    );
    Ok(())
}

/// Drive `operation` until a placement of it registers its rerouting wait on `node`'s link
/// epoch, which it does once its refusal is classified.
///
/// Woken by the operation itself: each poll of the operation is followed by the check, and the
/// operation is polled again only when one of its own futures wakes it (its stream sequence is
/// reserved by a detached replay transition, so the refusal follows a few wake-ups, not the
/// first poll). The hang guard only bounds the wait.
async fn until_waiting<F>(node: &Node, mut operation: Pin<&mut F>)
where
    F: Future,
    F::Output: Debug,
{
    let waiting = poll_fn(|context| match operation.as_mut().poll(context) {
        Poll::Ready(output) => panic!("the operation ended before it waited: {output:?}"),
        Poll::Pending if node.swarm.transport.link_waiters_for_test() > 0 => Poll::Ready(()),
        Poll::Pending => Poll::Pending,
    });
    tokio::time::timeout(TEST_HANG_GUARD, waiting)
        .await
        .expect("the refused placement registers its rerouting wait");
}

/// Drain `node`'s inbox and count the `OperateEntry` payloads it received.
async fn operate_entries_received(node: &Node) -> Result<usize> {
    let mut count = 0;
    while let Some(payload) = node.try_listen_once().await {
        count += usize::from(matches!(
            payload.transaction.data()?,
            Message::EntryMutate(EntryMutate::Placed(_))
        ));
    }
    Ok(count)
}

/// Count the further `OperateEntry` payloads `owner` receives until `writer` and `owner` are
/// quiescent together ([`swarms_quiescent`]: no transfer, inbound message or frame in flight
/// between them), re-probing after every recorded activity (#889). The mark is taken before the
/// probe, so an activity during it wakes the next probe and none is missed.
async fn operate_entries_delivered(writer: &Node, owner: &Node) -> Result<usize> {
    let mut count = 0;
    loop {
        let mark = activity_mark();
        let settled = swarms_quiescent([writer.swarm.as_ref(), owner.swarm.as_ref()]);
        count += operate_entries_received(owner).await?;
        if settled {
            return Ok(count);
        }
        activity_after(mark).await;
    }
}

/// `Close`, `Dial`, `Admit`: retire the dead generation and admit a replacement.
async fn replace_generation(writer: &Node, owner: &Node) -> Result<()> {
    writer.swarm.disconnect(owner.did()).await?;
    // The owner learns of the close through the transport, not through a message, so message
    // quiescence alone does not witness it: wait for the owner's side to retire the link.
    wait_until_result("the owner retires the closed link", || {
        Ok(owner.swarm.transport.get_connection(writer.did()).is_none())
    })
    .await?;
    wait_for_msgs([writer, owner]).await;
    manually_establish_connection(&writer.swarm, &owner.swarm).await;
    wait_for_msgs([writer, owner]).await;
    Ok(())
}

/// Law (S1, L1 on the shell): an append refused by a dead generation waits for the
/// replacement's admission, then reaches the owner exactly once (one `OperateEntry` received)
/// and is applied.
#[tokio::test]
async fn test_append_refused_by_a_dead_generation_waits_and_applies_once() -> Result<()> {
    let topic = "rerouted append waits for the replacement generation";
    let (writer, owner) = linked_route(topic).await?;
    let placement = Entry::gen_did(topic)?;
    kill_generation(&writer, &owner)?;
    operate_entries_received(&owner).await?;

    let append = writer
        .swarm
        .storage_append_data(topic, Bytes::from_static(b"111"));
    pin_mut!(append);
    until_waiting(&writer, append.as_mut()).await;
    assert_eq!(
        writer.swarm.transport.link_waiters_for_test(),
        1,
        "the refused placement waits for a link event"
    );
    assert_eq!(owner.dht().storage.count().await?, 0);

    replace_generation(&writer, &owner).await?;
    append.await?;
    assert_eq!(writer.swarm.transport.link_waiters_for_test(), 0);
    next_payload_matching(&owner, "the append's delivery", |payload| {
        Ok(matches!(
            payload.transaction.data()?,
            Message::EntryMutate(EntryMutate::Placed(_))
        ))
    })
    .await?;
    assert_eq!(
        operate_entries_delivered(&writer, &owner).await?,
        0,
        "no second delivery of the append"
    );
    wait_for_msgs([&writer, &owner]).await;

    writer.swarm.storage_fetch(placement).await?;
    wait_for_msgs([&writer, &owner]).await;
    assert_cached_data_values(&writer, placement, &["111"]).await
}

/// Law (L1 on the shell): a lookup refused by a dead generation waits for the replacement's
/// admission, then finds the owner's value.
#[tokio::test]
async fn test_fetch_refused_by_a_dead_generation_waits_for_the_replacement() -> Result<()> {
    let topic = "rerouted fetch waits for the replacement generation";
    let (reader, owner) = linked_route(topic).await?;
    let placement = Entry::gen_did(topic)?;
    reader
        .swarm
        .storage_append_data(topic, Bytes::from_static(b"111"))
        .await?;
    wait_for_msgs([&reader, &owner]).await;
    kill_generation(&reader, &owner)?;

    let fetch = reader.swarm.storage_fetch(placement);
    pin_mut!(fetch);
    until_waiting(&reader, fetch.as_mut()).await;
    assert_eq!(
        reader.swarm.transport.link_waiters_for_test(),
        1,
        "the refused lookup waits for a link event"
    );

    replace_generation(&reader, &owner).await?;
    fetch.await?;
    wait_for_msgs([&reader, &owner]).await;
    assert_cached_data_values(&reader, placement, &["111"]).await
}

/// Law (cooperative stop): a placement waiting to be rerouted under `scoped_storage` ends with
/// `ReroutingStopped` once its stop is requested, and leaves no waiter behind.
///
/// The refused attempt's lack of effect is S1's, witnessed by the append conformance test: the
/// refusal here (`SwarmMissDidInTable`) precedes submission, so no payload could reach the
/// owner either way.
#[tokio::test]
async fn test_stop_ends_a_waiting_placement() -> Result<()> {
    let topic = "rerouted append stops while waiting";
    let (writer, owner) = linked_route(topic).await?;
    kill_generation(&writer, &owner)?;
    let stop = StopSource::new();

    let storage = writer.swarm.scoped_storage(stop.token());
    let append = storage.storage_append_data(topic, Bytes::from_static(b"111"));
    pin_mut!(append);
    until_waiting(&writer, append.as_mut()).await;
    assert_eq!(writer.swarm.transport.link_waiters_for_test(), 1);

    stop.request_stop();
    assert!(matches!(append.await, Err(Error::ReroutingStopped)));
    assert_eq!(writer.swarm.transport.link_waiters_for_test(), 0);
    Ok(())
}

/// Law (inbound writes never wait, #860 review M1): a write under `Attempts::Single`, as the
/// inbound path issues it (relay hold, inbox retirement), ends at its first refusal with
/// `SingleAttemptRefused` carrying it, and never registers a rerouting wait.
///
/// The single attempt ends with no external event: it waits only for its own detached replay
/// transition, so it completes within the hang guard, and a rerouting wait would leave it
/// pending with a link waiter instead.
#[tokio::test]
async fn test_single_attempt_write_ends_at_its_first_refusal() -> Result<()> {
    let topic = "inbound-path append makes one attempt";
    let (writer, owner) = linked_route(topic).await?;
    kill_generation(&writer, &owner)?;

    let entry: Entry = (topic.to_string(), Bytes::from_static(b"111")).try_into()?;
    let append = operate_entry(
        &writer.swarm.transport,
        EntryOperation::Extend(entry),
        Attempts::Single,
    );
    let result = tokio::time::timeout(TEST_HANG_GUARD, append)
        .await
        .expect("a single attempt must not wait");
    assert!(
        matches!(&result, Err(Error::SingleAttemptRefused { refusal }) if refusal.to_string()
            == Error::SwarmMissDidInTable(owner.did()).to_string()),
        "{result:?}"
    );
    assert_eq!(writer.swarm.transport.link_waiters_for_test(), 0);
    Ok(())
}

/// Law (join of placements): an operation whose placements failed reports an ambiguous error
/// whenever any placement's effect is unknown, else its first error; all succeeded ⇒ `Ok`.
#[test]
fn test_placement_errors_join_to_the_ambiguous_class() {
    let peer = Did::from(7_u32);
    let exhausted = || Error::ReroutingExhausted {
        last: crate::error::SendDeferral::cancelled(peer),
    };
    let ambiguous = || Error::DetachedSendAbandonedAfterClaim { peer };
    assert!(super::super::join_placements(vec![Ok(()), Ok(())]).is_ok());
    assert!(matches!(
        super::super::join_placements(vec![Ok(()), Err(exhausted()), Err(ambiguous())]),
        Err(Error::DetachedSendAbandonedAfterClaim { .. })
    ));
    assert!(matches!(
        super::super::join_placements(vec![
            Err(exhausted()),
            Err(Error::RelayDestinationUnreachable {
                destination: Did::from(1_u32),
            })
        ]),
        Err(Error::ReroutingExhausted { .. })
    ));
}
