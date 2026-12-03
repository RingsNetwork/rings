//! Reassembled messages through the inbound path: one logical receive each, order kept within
//! their category alone, and the lane shape verified before the lane transition.

use super::deliver_chunked;
use super::deliver_leading_chunks;
use super::hold_saturated_application_capacity;
use super::noop_control_message;
use super::spawn_carried_delivery;
use crate::chunk::Chunk;
use crate::ecc::SecretKey;
use crate::error::Error;
use crate::error::Result;
use crate::measure::MeasurementEvent;
use crate::message::FoundEntry;
use crate::message::Message;
use crate::message::MessageCategory;
use crate::swarm::callback::InboundLane;
use crate::swarm::transport::tests::default_transport;
use crate::swarm::transport::tests::failed_receive_count;
use crate::swarm::transport::tests::local_payload;
use crate::swarm::transport::tests::local_wire;
use crate::swarm::transport::tests::pending_peer;
use crate::swarm::transport::tests::successful_receive_count;
use crate::swarm::transport::tests::transport_with_measure;
use crate::swarm::transport::tests::unbound_peer;
use crate::swarm::transport::tests::ApplicationRecorder;
use crate::swarm::transport::tests::RecordingMeasure;
use crate::swarm::transport::DelegateeKey;
use crate::swarm::Arc;
use crate::swarm::Did;
use crate::swarm::SwarmTransportCallback;
use crate::tests::TEST_NETWORK_ID;

#[tokio::test]
async fn test_chunk_reassembly_records_one_exact_logical_receive() -> Result<()> {
    let measure = Arc::new(RecordingMeasure::default());
    let transport = Arc::new(transport_with_measure(measure.clone())?);
    let application = ApplicationRecorder::attach(&transport)?;
    let pending = pending_peer(&transport).await?;
    pending.admit(&transport).await?;
    let peer = pending.peer;
    let logical_payload = pending.custom_payload(&transport, &[41; 512])?;
    let expected_useful_bytes = u64::try_from(logical_payload.transaction.data.len())
        .map_err(|_| Error::MessageSizeOverflow)?;

    let (last, _chunks) = deliver_leading_chunks(
        &pending.callback,
        (&peer.to_string(), None),
        &pending.session,
        transport.dht.did,
        logical_payload.to_wire()?,
    )
    .await?;
    pending.receive(&last).await?;

    let received = measure
        .snapshot_measurements()?
        .into_iter()
        .filter_map(|(observed_peer, event)| match event {
            MeasurementEvent::Received { useful_bytes } if observed_peer == peer => {
                Some(useful_bytes)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(received, vec![expected_useful_bytes]);
    assert_eq!(failed_receive_count(&measure, peer)?, 0);
    assert_eq!(application.inbounds(), 1);
    Ok(())
}

#[tokio::test]
async fn test_reassembled_undecodable_message_records_one_failure_only() -> Result<()> {
    let measure = Arc::new(RecordingMeasure::default());
    let transport = Arc::new(transport_with_measure(measure.clone())?);
    let application = ApplicationRecorder::attach(&transport)?;
    let pending = pending_peer(&transport).await?;
    pending.admit(&transport).await?;
    let undecodable = local_payload(vec![0xff_u8; 512], &pending.session, transport.dht.did)?;

    let (last, _chunks) = deliver_leading_chunks(
        &pending.callback,
        (&pending.peer.to_string(), None),
        &pending.session,
        transport.dht.did,
        undecodable.to_wire()?,
    )
    .await?;
    assert!(pending.receive(&last).await.is_err());

    assert_eq!(failed_receive_count(&measure, pending.peer)?, 1);
    assert_eq!(successful_receive_count(&measure, pending.peer)?, 0);
    assert_eq!(application.inbounds(), 0);
    Ok(())
}

/// A reassembled message is handed to its category's lane in arrival order, and orders that
/// category alone (load-bounds paper, Prop. "Order per category", #927): while its hand-off
/// cannot start, because an earlier application delivery occupies the held application lane, a
/// later application frame waits behind it, and a later storage frame and a control frame,
/// each on its own carrier, do not.
#[tokio::test]
async fn test_a_reassembled_message_orders_its_own_category_only() -> Result<()> {
    let transport = default_transport()?;
    let (application, lane_hold) =
        ApplicationRecorder::attach_holding_application_lane(&transport)?;
    let peer = unbound_peer(&transport, &SecretKey::random())?;
    let local = transport.dht.did;
    let cid = peer.peer.to_string();
    let carrier = |class: MessageCategory| Some(class.channel_lane());
    let carried = |frame, class| {
        spawn_carried_delivery(
            Arc::clone(&peer.callback),
            cid.clone(),
            frame,
            carrier(class),
        )
    };

    let blocker = peer.custom_message_wire(&transport, b"holds-the-application-lane")?;
    let blocker_delivery = carried(blocker, MessageCategory::Application);
    assert_eq!(
        application.next_tapped_custom().await?,
        b"holds-the-application-lane".to_vec()
    );

    let (final_delivery, _chunks) = deliver_chunked(
        &peer.callback,
        (&cid, carrier(MessageCategory::Application)),
        &peer.session,
        local,
        Message::custom(b"reassembled-first")?,
    )
    .await?;

    let after = peer.custom_message_wire(&transport, b"after-the-reassembled")?;
    let after_delivery = carried(after, MessageCategory::Application);
    let storage = local_wire(
        Message::EntryQueryReport(crate::message::EntryQueryReport::Affine(FoundEntry {
            data: None,
            misses: Vec::new(),
            resource: Did::from(91_u32),
            redundancy: 1,
        })),
        &peer.session,
        local,
    )?;
    let storage_result = carried(storage, MessageCategory::Storage)
        .await
        .map_err(|_| Error::InvalidMessage("storage task panicked".to_string()))?;
    assert!(
        storage_result.is_err(),
        "unsolicited storage response must fail"
    );
    let control = local_wire(noop_control_message(local), &peer.session, local)?;
    carried(control, MessageCategory::DhtControl)
        .await
        .map_err(|_| Error::InvalidMessage("control lane task panicked".to_string()))??;
    // The storage and control frames entered the logical stage past the held hand-off; the
    // later application frame did not.
    assert!(matches!(
        application.next_tapped().await?,
        Message::EntryQueryReport(_)
    ));
    assert!(matches!(
        application.next_tapped().await?,
        Message::FindSuccessorReport(_)
    ));
    assert!(application.drain_tapped()?.is_empty());

    drop(lane_hold);
    for (delivery, task) in [
        (blocker_delivery, "blocker"),
        (final_delivery, "final chunk"),
        (after_delivery, "later application"),
    ] {
        delivery
            .await
            .map_err(|_| Error::InvalidMessage(format!("{task} task panicked")))??;
    }
    assert_eq!(
        application.next_tapped_custom().await?,
        b"reassembled-first".to_vec()
    );
    assert_eq!(
        application.next_tapped_custom().await?,
        b"after-the-reassembled".to_vec()
    );
    application.wait_for_inbounds_at_least(3).await;
    assert_eq!(application.inbound_custom_data(), vec![
        b"holds-the-application-lane".to_vec(),
        b"reassembled-first".to_vec(),
        b"after-the-reassembled".to_vec(),
    ]);
    Ok(())
}

#[tokio::test]
async fn test_transport_preparation_authenticates_every_reserved_lane() -> Result<()> {
    let transport = default_transport()?;
    let peer_key = SecretKey::random();
    let peer_session = DelegateeKey::new_with_seckey(&peer_key)?;
    let control = local_wire(
        noop_control_message(transport.dht.did),
        &peer_session,
        transport.dht.did,
    )?;
    let application = local_wire(
        Message::custom(b"application")?,
        &peer_session,
        transport.dht.did,
    )?;
    let storage = local_wire(
        Message::EntryQueryReport(crate::message::EntryQueryReport::Affine(FoundEntry {
            data: None,
            misses: Vec::new(),
            resource: Did::from(7_u32),
            redundancy: 1,
        })),
        &peer_session,
        transport.dht.did,
    )?;
    let chunks: Vec<Chunk> = Chunk::stream(application.clone(), 32).collect();
    let chunk = chunks
        .into_iter()
        .next()
        .ok_or(Error::InboundActorInvariantViolation)?;
    let fragment = chunk.to_wire()?;

    let control_lane =
        crate::swarm::callback::prepare_transport_frame_lane_for_test(TEST_NETWORK_ID, &control)?;
    assert_eq!(control_lane, InboundLane::DhtControl);
    let truncated = control
        .get(..control.len().saturating_sub(1))
        .ok_or(Error::InboundActorInvariantViolation)?;
    assert!(
        crate::swarm::callback::prepare_transport_frame_lane_for_test(TEST_NETWORK_ID, truncated)
            .is_err(),
        "a truncated control-shaped payload must not claim control capacity"
    );
    for (name, frame) in [
        ("control", &control),
        ("application", &application),
        ("storage", &storage),
    ] {
        let mut damaged = frame.to_vec();
        let final_byte = damaged
            .last_mut()
            .ok_or(Error::InboundActorInvariantViolation)?;
        *final_byte ^= 1;
        assert!(
            crate::swarm::callback::prepare_transport_frame_lane_for_test(
                TEST_NETWORK_ID,
                &damaged
            )
            .is_err(),
            "unauthenticated {name} shape must not claim reserved capacity"
        );
    }
    assert_eq!(
        crate::swarm::callback::prepare_transport_frame_lane_for_test(
            TEST_NETWORK_ID,
            &application
        )?,
        InboundLane::Application
    );
    assert_eq!(
        crate::swarm::callback::prepare_transport_frame_lane_for_test(TEST_NETWORK_ID, &storage)?,
        InboundLane::Storage
    );
    assert!(
        crate::swarm::callback::prepare_transport_frame_lane_for_test(TEST_NETWORK_ID, &fragment)
            .is_err(),
        "raw fragment frame must not decode as a signed MessagePayload"
    );
    assert!(
        crate::swarm::callback::prepare_transport_frame_lane_for_test(TEST_NETWORK_ID, &[0xff])
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn test_reassembled_control_shape_is_verified_before_lane_transition() -> Result<()> {
    let transport = default_transport()?;
    let saturated = Arc::new(SwarmTransportCallback::new(Arc::clone(&transport)));
    let capacity_holds = hold_saturated_application_capacity(&saturated)?;

    let peer = unbound_peer(&transport, &SecretKey::random())?;
    let mut tampered = local_payload(
        noop_control_message(transport.dht.did),
        &peer.session,
        transport.dht.did,
    )?;
    let mut tampered_data = tampered.transaction.data.to_vec();
    tampered_data.push(0);
    tampered.transaction.data = bytes::Bytes::from(tampered_data);
    assert_eq!(
        crate::message::MessageKind::from_wire(&tampered.transaction.data)?.class(),
        crate::message::MessageCategory::DhtControl
    );
    let control_carrier = Some(MessageCategory::DhtControl.channel_lane());
    let (final_frame, _chunks) = deliver_leading_chunks(
        &peer.callback,
        (&peer.peer.to_string(), control_carrier),
        &peer.session,
        transport.dht.did,
        tampered.to_wire()?,
    )
    .await?;
    let error = peer
        .callback
        .on_carried_message_for_test(&peer.peer.to_string(), &final_frame, control_carrier)
        .await
        .expect_err("tampered reassembled control frame must fail verification");
    assert!(matches!(
        error.downcast_ref::<Error>(),
        Some(Error::InvalidMessage(message))
            if message == "message verification failed or message expired"
    ));

    drop(capacity_holds);
    Ok(())
}
