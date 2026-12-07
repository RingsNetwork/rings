//! Laws of the client's tag table (`circuit::tags`): single use, expiry, and reply
//! authentication.

use bytes::Bytes;
use futures::channel::mpsc;
use rings_core::dht::Did;

use super::super::tags::OnionReplyDropped;
use super::super::OnionClientTags;
use super::super::OnionReply;
use super::expiry;
use super::Fixture;
use super::NOW_MS;
use crate::onion::circuit::hop::OnionHopOutcome;
use crate::onion::session::frame::OnionFrame;
use crate::onion::session::frame::OnionSequence;
use crate::onion::sphinx::builder::OnionReplyKey;
use crate::onion::sphinx::cell::OnionCell;
use crate::onion::sphinx::cell::OnionStep;
use crate::onion::sphinx::class::OnionLoopClass;

/// The reply frame `h` sends in the fixture.
fn reply_frame() -> OnionFrame {
    OnionFrame::Data {
        sequence: OnionSequence::FIRST,
        target: None,
        payload: Bytes::from_static(b"reply"),
    }
}

/// Run a fixture loop to `h`, reply with [`reply_frame`], and return the loop's reply key and
/// the cell the client receives from its guard, [`guard`].
fn returned(seed: u64) -> (OnionReplyKey, OnionCell) {
    let mut fixture = Fixture::new();
    let built = fixture.build(seed, b"value");
    let cell = fixture.run_forward_segment(built.cell);
    let from = fixture.hops[1].did();
    let OnionHopOutcome::Stepped(OnionStep::Consumed { surb, .. }) =
        fixture.hops[2].step(from, cell)
    else {
        panic!("h consumes");
    };
    let frame = reply_frame().encode(OnionLoopClass::DEFAULT).expect("fits");
    let (_, reply) = surb.produce(frame.as_slice()).expect("produce");
    (built.reply, fixture.run_return_segment(reply))
}

/// The fixture loop's guard, the peer every returning cell arrives from.
fn guard() -> Did {
    Fixture::new().hops[0].did()
}

/// A tag table with the reply key of `reply` registered at [`NOW_MS`], and its session's queue.
fn registered(reply: OnionReplyKey) -> (OnionClientTags, mpsc::Receiver<OnionReply>) {
    let tags = OnionClientTags::default();
    let (sink, replies) = mpsc::channel(4);
    tags.register(NOW_MS, guard(), reply, sink)
        .expect("register");
    (tags, replies)
}

/// Single use: the reply is delivered once, decoded, and its replay finds no entry.
#[test]
fn test_a_reply_is_delivered_once() {
    let (reply, cell) = returned(10);
    let tag = reply.tag;
    let bytes = cell.into_bytes();
    let cell = OnionCell::parse(&bytes).expect("width");
    let replay = OnionCell::parse(&bytes).expect("width");
    let (tags, mut replies) = registered(reply);

    assert!(tags.expects(guard(), &tag));
    assert_eq!(tags.deliver(NOW_MS, guard(), &tag, cell), Ok(()));
    let OnionReply {
        frame,
        received_at_ms,
    } = replies.try_recv().expect("a reply");
    assert_eq!(received_at_ms, NOW_MS);
    assert_eq!(
        frame.encode(OnionLoopClass::DEFAULT),
        reply_frame().encode(OnionLoopClass::DEFAULT)
    );
    assert!(!tags.expects(guard(), &tag));
    assert_eq!(
        tags.deliver(NOW_MS, guard(), &tag, replay),
        Err(OnionReplyDropped::UnknownTag)
    );
}

/// Reply authentication (#834 Prop. Reply authentication): flipping any one bit of the carry
/// makes the reply inauthentic, and the spent entry is gone either way.
#[test]
fn test_a_one_bit_flip_of_the_carry_is_inauthentic() {
    use crate::onion::sphinx::header::ONION_HEADER_BYTES;

    let width = OnionLoopClass::DEFAULT.cell_bytes();
    for position in [
        ONION_HEADER_BYTES,
        ONION_HEADER_BYTES + (width - ONION_HEADER_BYTES) / 3,
        width - 1,
    ] {
        let (reply, cell) = returned(11);
        let tag = reply.tag;
        let mut bytes = cell.into_bytes();
        bytes[position] ^= 1;
        let (tags, _replies) = registered(reply);

        assert_eq!(
            tags.deliver(
                NOW_MS,
                guard(),
                &tag,
                OnionCell::parse(&bytes).expect("width")
            ),
            Err(OnionReplyDropped::Inauthentic)
        );
        assert!(!tags.expects(guard(), &tag));
    }
}

/// Expiry: an entry whose `x` has passed delivers nothing, and `purge` leaves no such entry.
#[test]
fn test_expired_entries_deliver_nothing_and_are_purged() {
    let (reply, cell) = returned(12);
    let tag = reply.tag;
    let x = expiry().as_ms();
    let (tags, _replies) = registered(reply);

    tags.purge(x - 1);
    assert_eq!(tags.len(), 1);
    assert_eq!(
        tags.deliver(x, guard(), &tag, cell),
        Err(OnionReplyDropped::UnknownTag)
    );

    let (reply, _) = returned(13);
    let (tags, _replies) = registered(reply);
    tags.purge(x);
    assert_eq!(tags.len(), 0);
}

/// A reply for a session whose queue is gone is dropped, and its entry spent.
#[test]
fn test_a_reply_to_a_gone_session_is_dropped() {
    let (reply, cell) = returned(14);
    let tag = reply.tag;
    let (tags, replies) = registered(reply);
    drop(replies);

    assert_eq!(
        tags.deliver(NOW_MS, guard(), &tag, cell),
        Err(OnionReplyDropped::SessionGone)
    );
    assert!(!tags.expects(guard(), &tag));
}

/// Guard binding: a cell with a live tag from any peer but the loop's guard is not the client's,
/// and it leaves the entry for the real reply.
#[test]
fn test_a_tag_from_another_peer_is_not_the_clients() {
    let (reply, cell) = returned(15);
    let tag = reply.tag;
    let (tags, _replies) = registered(reply);
    let other = Did::from(7_u32);

    assert!(!tags.expects(other, &tag));
    let bytes = cell.into_bytes();
    assert_eq!(
        tags.deliver(
            NOW_MS,
            other,
            &tag,
            OnionCell::parse(&bytes).expect("width")
        ),
        Err(OnionReplyDropped::UnknownTag)
    );
    assert!(tags.expects(guard(), &tag));
    assert_eq!(
        tags.deliver(
            NOW_MS,
            guard(),
            &tag,
            OnionCell::parse(&bytes).expect("width")
        ),
        Ok(())
    );
}

/// Fate (#963, #966): losing the guard's link closes the session of every loop returning
/// through it and drops those entries, and leaves the loops of other guards alone.
#[test]
fn test_a_lost_guard_closes_the_sessions_through_it() {
    let (reply, _) = returned(16);
    let (lost, kept) = (reply.tag, returned(17).0);
    let kept_tag = kept.tag;
    let (tags, mut replies) = registered(reply);
    let other = Did::from(7_u32);
    let (sink, mut other_replies) = mpsc::channel(4);
    tags.register(NOW_MS, other, kept, sink).expect("register");

    tags.lose(guard());

    assert!(!tags.expects(guard(), &lost));
    assert!(replies.try_recv().is_err_and(|error| error.is_closed()));
    assert!(tags.expects(other, &kept_tag));
    assert!(other_replies
        .try_recv()
        .is_err_and(|error| !error.is_closed()));
}

/// Fate (#971): a reply that finds its session's queue full is not lost silently; the session
/// is closed, so its driver fails it once it has read what the queue holds.
#[test]
fn test_a_full_session_is_closed_not_left_with_a_gap() {
    let (reply, cell) = returned(18);
    let tag = reply.tag;
    let tags = OnionClientTags::default();
    let (mut sink, mut replies) = mpsc::channel(0);
    sink.try_send(OnionReply {
        frame: reply_frame(),
        received_at_ms: NOW_MS,
    })
    .expect("the sender's own slot");
    tags.register(NOW_MS, guard(), reply, sink)
        .expect("register");

    assert_eq!(
        tags.deliver(NOW_MS, guard(), &tag, cell),
        Err(OnionReplyDropped::SessionGone)
    );
    assert!(replies.try_recv().is_ok(), "what the queue held is read");
    assert!(replies.try_recv().is_err_and(|error| error.is_closed()));
}

/// Regression (#1224): when `OnionLoopClient::enqueue`, `send`, or a `surbs` credit loop fails to
/// depart on its guard link, every reply tag registered for that loop or credit batch is rolled
/// back from `OnionClientTags` instead of remaining orphaned until expiry.
#[tokio::test]
async fn test_failed_loop_enqueue_and_credit_rollback_leave_no_orphaned_tags() {
    use std::sync::Arc;

    use crate::extension::ext::Extensions;
    use crate::extension::ext::Scope;
    use crate::onion::circuit::OnionLinkSender;
    use crate::onion::circuit::OnionLoopClient;
    use crate::onion::circuit::ONION_CIRCUIT_NAMESPACE;
    use crate::onion::sphinx::layer::OnionApplication;
    use crate::onion::tests::fixture::session_loop;
    use crate::onion::OnionExitPolicy;
    use crate::onion::OnionRoute;
    use crate::onion::OnionServiceName;
    use crate::online::OnlineNodeType;
    use crate::tests::exit_descriptor::ExitDescriptorFixture;

    let processor = Arc::new(crate::tests::native::prepare_processor().await);
    let exit_proc = crate::tests::native::prepare_processor().await;
    let extensions = Extensions::new(Arc::clone(&processor));
    let policy = OnionExitPolicy::from_target_strings(vec!["example.com:443".to_string()], vec![])
        .expect("policy");
    let descriptor = ExitDescriptorFixture {
        node_type: OnlineNodeType::Native,
        ..ExitDescriptorFixture::live(&exit_proc, OnionServiceName::tcp(), policy, NOW_MS)
    }
    .sign()
    .expect("signed descriptor");
    let fixture = Fixture::new();
    let mut hops = fixture.hops.each_ref().map(super::Hop::route_hop);
    hops[2] = crate::onion::tests::fixture::fixture_route_hop(
        &exit_proc.delegatee_key(),
        exit_proc.onion_process_epoch().get(),
    );
    let route = OnionRoute::new(OnionServiceName::tcp(), session_loop(hops), descriptor);

    let tags = OnionClientTags::default();
    let link_sender = OnionLinkSender::default();
    let loops = OnionLoopClient::new(processor.did(), tags.clone(), link_sender);
    let scope = Scope::new(
        extensions.core().clone(),
        ONION_CIRCUIT_NAMESPACE.to_string(),
    );
    let application = OnionApplication {
        symbol: crate::onion::signature::OnionShape::WorldFacing(OnionServiceName::tcp()),
        arguments: super::arguments().encode(),
    };
    let (sink, _replies) = mpsc::channel(8);

    // Guard lane is not open (`LinkDown`): `enqueue` and `send` must roll back their loop tag.
    assert!(loops
        .enqueue(
            &scope,
            &route,
            &application,
            OnionLoopClass::DEFAULT,
            b"hi",
            &sink
        )
        .is_err());
    assert_eq!(tags.len(), 0);

    assert!(loops
        .send(
            &scope,
            &route,
            &application,
            OnionLoopClass::DEFAULT,
            b"hi",
            &sink
        )
        .await
        .is_err());
    assert_eq!(tags.len(), 0);

    // Minting SURBs registers their tags, and rolling back when the carrying credit loop fails to
    // enqueue clears all of them immediately.
    let (_surbs, surb_tags, _expiry) = loops
        .surbs(&route, OnionLoopClass::DEFAULT, 4, &sink)
        .expect("mint 4 surbs");
    assert_eq!(tags.len(), 4);
    loops.unregister_tags(surb_tags);
    assert_eq!(tags.len(), 0);
}
