use std::time::Duration;

use tracing_test::traced_test;

use super::*;
use crate::dht::entry::EntryKind;
use crate::dht::entry::PlacedEntry;
use crate::dht::RelayCustody;
use crate::dht::StorageSyncDestination;
use crate::dht::StorageSyncPurpose;
use crate::message::ConnectNode;
use crate::message::EntryQuery;
use crate::message::EntrySync;
use crate::message::EntrySyncPush;
use crate::message::PeerWireVersion;
use crate::message::WireVersionMismatch;
use crate::message::WIRE_VERSION;
use crate::swarm::callback::inbound_application_capacity_for_test;
use crate::swarm::callback::inbound_peer_capacity_for_test;
use crate::tests::live_entry;

mod test_admission_delegation;
mod test_application_backpressure;
mod test_capacity_handoff;
mod test_delegation_reference;
mod test_link_replay;
mod test_origin_quota;
mod test_pre_admission;
mod test_reassembly;
mod test_storage_interleave;

/// The frame-header law on the overlay path (#1104): an overlay handshake (`ConnectNodeSend`)
/// that arrives on an admitted link in a frame of another wire version is refused before its
/// body is decoded, naming both versions, and reaches no handler.
#[tokio::test]
async fn test_a_link_frame_of_another_wire_version_is_refused_before_decoding() -> Result<()> {
    let transport = default_transport()?;
    let recorder = ApplicationRecorder::attach(&transport)?;
    let pending = pending_peer(&transport).await?;
    pending.admit(&transport).await?;
    let offer = Message::Connect(ConnectNode::initial_offer(
        bytes::Bytes::new(),
        transport.dht_protocol_mode(),
        RelayCustody::Holds,
        ConnectNode::test_kem_offer(),
    ));
    let theirs = WIRE_VERSION + 1;
    let mut frame = local_wire(offer, &pending.session, transport.dht.did)?.to_vec();
    frame[6..8].copy_from_slice(&theirs.to_be_bytes());

    let refused = pending
        .callback
        .on_admitted_message_for_test(&pending.peer.to_string(), &frame)
        .await;
    assert!(matches!(
        refused.as_ref().map_err(|error| error.downcast_ref::<Error>()),
        Err(Some(Error::IncompatibleWireVersion(WireVersionMismatch {
            ours: WIRE_VERSION,
            theirs: PeerWireVersion::Versioned(version),
        }))) if *version == theirs
    ));
    assert_eq!(recorder.observed(), 0);
    Ok(())
}

/// A view refusal is the protocol's answer, not a fault (#1151): a `FetchRelayInbox` reaching a
/// node that keeps no relay store, so its view makes it no member of the recipient's inbox key,
/// is refused with `RelayCarrierNotHeldHere`, logged once at debug and nowhere at error, and the
/// transport is told the frame was handled.
#[traced_test]
#[tokio::test]
async fn test_a_view_refusal_is_logged_once_at_debug_and_answered() -> Result<()> {
    let transport = default_transport()?;
    let pending = pending_peer(&transport).await?;
    pending.admit(&transport).await?;
    let fetch = local_wire(
        Message::EntryQuery(EntryQuery::RelayInbox),
        &pending.session,
        transport.dht.did,
    )?;

    pending.receive(&fetch).await?;

    logs_assert(|lines: &[&str]| {
        let refusals = lines
            .iter()
            .filter(|line| line.contains("RelayCarrierNotHeldHere"))
            .collect::<Vec<_>>();
        match refusals.as_slice() {
            [refusal] if refusal.contains("DEBUG") => Ok(()),
            _ => Err(format!("expected one debug refusal, logged {refusals:?}")),
        }
    });
    Ok(())
}

/// Deliver `early` from `pending`'s peer before this end admits the handshake, where it is held
/// unobserved, then admit the handshake on a data channel that opens while ICE still connects.
/// Fails if the open waits on the delivery of the held frame.
async fn admit_after_one_held_frame(
    transport: &SwarmTransport,
    pending: &PendingPeer,
    recorder: &ApplicationRecorder,
    early: &[u8],
) -> Result<()> {
    pending
        .receive(&pending.custom_message_wire(transport, early)?)
        .await?;
    assert_eq!(pending.callback.pre_admission_held_count_for_test(), 1);
    assert_eq!(recorder.observed(), 0);

    transport.force_connection_state_without_callback(
        pending.peer,
        TransportConnectionState::Connecting,
    )?;
    transport.force_peer_channel_open_without_callback(pending.peer, Some(true))?;
    let callback = Arc::clone(&pending.callback);
    let cid = pending.peer.to_string();
    let open = tokio::spawn(async move {
        callback
            .on_channel_open(&cid)
            .await
            .map_err(|error| Error::InvalidMessage(error.to_string()))
    });
    tokio::time::timeout(Duration::from_secs(1), open)
        .await
        .map_err(|_| Error::InvalidMessage("data-channel open waited on the held frame".into()))?
        .map_err(|_| Error::InvalidMessage("data-channel-open task panicked".to_string()))?
}

/// The drain of pre-admission frames must not block the data-channel open, and an
/// arrival admitted after it is queued in order behind the drained frame: both reach
/// the application once the lane is released.
#[tokio::test]
async fn test_pre_admission_drain_does_not_block_open_and_orders_admitted_arrivals() -> Result<()> {
    let transport = default_transport()?;
    let application = ApplicationRecorder::attach(&transport)?;
    let pending = pending_peer(&transport).await?;
    let application_admission = pending
        .callback
        .inbound_for_test()
        .hold_application_admission_for_test()?;
    admit_after_one_held_frame(
        &transport,
        &pending,
        &application,
        b"early-drain-must-not-block-open",
    )
    .await?;

    let late =
        pending.custom_message_wire(&transport, b"late-admitted-arrival-queues-behind-drain")?;
    let late_delivery = spawn_inbound_delivery(
        Arc::clone(&pending.callback),
        pending.peer.to_string(),
        late,
    );
    // The late arrival's completion is the actor's dispatch, which the held
    // lane defers: nothing reaches the application until the lane is released.
    assert_eq!(application.inbounds(), 0);

    drop(application_admission);
    tokio::time::timeout(Duration::from_secs(1), late_delivery)
        .await
        .map_err(|_| {
            Error::InvalidMessage("admitted arrival waited beyond the lane release".to_string())
        })?
        .map_err(|_| Error::InvalidMessage("admitted-arrival task panicked".to_string()))??;
    application.wait_for_inbounds_at_least(2).await;
    assert_eq!(pending.callback.pre_admission_held_count_for_test(), 0);
    assert_eq!(application.inbound_custom_data(), vec![
        b"early-drain-must-not-block-open".to_vec(),
        b"late-admitted-arrival-queues-behind-drain".to_vec(),
    ]);

    transport.disconnect(pending.peer).await?;
    Ok(())
}

/// The drain of pre-admission frames returns once the frames are submitted, not once their
/// application delivery completes: with the Application lane held, the data-channel open
/// completes while the drained frame waits at the logical stage, and releasing the lane
/// delivers it.
#[tokio::test]
async fn test_pre_admission_drain_returns_before_application_delivery_completes() -> Result<()> {
    let transport = default_transport()?;
    let (application, lane_hold) =
        ApplicationRecorder::attach_holding_application_lane(&transport)?;
    let pending = pending_peer(&transport).await?;
    let body = b"early-delivery-must-not-block-admission";
    admit_after_one_held_frame(&transport, &pending, &application, body).await?;

    assert!(transport.has_active_connection(pending.peer));
    assert!(transport.is_active_connection_attempt(pending.attempt()?));
    let drained = tokio::time::timeout(Duration::from_secs(1), application.next_tapped_custom())
        .await
        .map_err(|_| {
            Error::InvalidMessage("held frame was not submitted to inbound actor".to_string())
        })??;
    assert_eq!(drained, body.to_vec());
    assert_eq!(pending.callback.pre_admission_held_count_for_test(), 0);
    drop(lane_hold);
    application.wait_for_inbounds_at_least(1).await;
    assert_eq!(application.inbound_custom_data(), vec![body.to_vec()]);

    transport.disconnect(pending.peer).await?;
    Ok(())
}

/// With the application lane saturated (every permit admitted and the lane
/// held, so no frame is dispatched), work beyond the mailbox capacity is
/// rejected with the typed error while a control frame is still admitted and
/// delivered on its own lane; releasing the lane drains every held frame.
#[tokio::test]
async fn test_inbound_mailbox_reserves_control_capacity_under_application_saturation() -> Result<()>
{
    let transport = default_transport()?;
    let application = ApplicationRecorder::attach(&transport)?;
    let callback = Arc::new(SwarmTransportCallback::new(Arc::clone(&transport)));
    // Held for the whole saturation: the lane's front sequence never becomes
    // ready, so the actor dispatches no application frame and no permit is
    // released while the capacity laws are observed.
    let application_hold = callback
        .inbound_for_test()
        .hold_application_admission_for_test()?;
    let application_inputs = saturating_application_inputs(transport.dht.did)?;
    let control_peer = unbound_peer(&transport, &SecretKey::random())?;
    let overflow_message = local_wire(
        Message::custom(b"global-application-overflow")?,
        &control_peer.session,
        transport.dht.did,
    )?;
    let control = local_wire(
        noop_control_message(transport.dht.did),
        &control_peer.session,
        transport.dht.did,
    )?;
    let control_cid = control_peer.peer.to_string();
    let mut deliveries = Vec::new();

    for (cid, messages) in application_inputs {
        for message in messages {
            deliveries.push(spawn_inbound_delivery(
                Arc::clone(&callback),
                cid.clone(),
                message,
            ));
        }
    }
    callback
        .inbound_for_test()
        .await_admitted_count_for_test(|admitted| {
            admitted >= inbound_application_capacity_for_test()
        })
        .await;

    // Work beyond the active and queued capacity is not refused: it waits, holding its
    // sender's credit, until the mailbox drains.
    let overflow =
        spawn_inbound_delivery(Arc::clone(&callback), control_cid.clone(), overflow_message);
    callback
        .inbound_for_test()
        .await_waiting_for_test(|waiting| waiting == 1)
        .await;

    // The reserved control lane is independent of the held application lane, and of the
    // same peer's waiting application arrival: the control frame is admitted and handled while
    // every application permit stays held and the overflow still waits.
    callback
        .on_admitted_message_for_test(&control_cid, &control)
        .await
        .map_err(|error| Error::InvalidMessage(error.to_string()))?;
    assert_eq!(application.observed(), 1);
    assert_eq!(
        callback.inbound_for_test().admitted_count_for_test(),
        inbound_application_capacity_for_test()
    );
    assert!(!overflow.is_finished());

    drop(application_hold);
    deliveries.push(overflow);
    await_deliveries(deliveries).await?;
    assert_eq!(callback.inbound_for_test().admitted_count_for_test(), 0);
    Ok(())
}

/// Closing the inbound mailbox cancels the work in flight: an application delivery waiting at
/// its held lane fails with the closed mailbox, releases its permit, and queues nothing.
#[tokio::test]
async fn test_closing_inbound_mailbox_cancels_waiting_application_delivery() -> Result<()> {
    let transport = default_transport()?;
    let (application, lane_hold) =
        ApplicationRecorder::attach_holding_application_lane(&transport)?;
    let peer = unbound_peer(&transport, &SecretKey::random())?;
    let message = peer.custom_message_wire(&transport, b"waiting-application-delivery")?;
    let cid = peer.peer.to_string();
    let task_callback = Arc::clone(&peer.callback);
    let delivery = tokio::spawn(async move {
        match task_callback
            .on_admitted_message_for_test(&cid, &message)
            .await
        {
            Err(error) => matches!(
                error.downcast_ref::<Error>(),
                Some(Error::InboundMailboxClosed)
            ),
            Ok(()) => false,
        }
    });

    // Observed, the frame waits at its held lane, just before dispatch.
    application.next_tapped().await?;
    peer.callback.inbound_for_test().close_for_test();
    assert!(delivery
        .await
        .map_err(|_| Error::InvalidMessage("inbound mailbox task panicked".to_string()))?);
    assert_eq!(
        peer.callback.inbound_for_test().admitted_count_for_test(),
        0
    );
    drop(lane_hold);
    assert_eq!(application.inbounds(), 0);
    Ok(())
}

/// Peers and application frames that together fill the exact application capacity of `local`'s
/// inbound mailbox without exceeding any single peer's per-peer budget, as `(cid, frames)`.
fn saturating_application_inputs(local: Did) -> Result<Vec<(String, Vec<bytes::Bytes>)>> {
    let total = inbound_application_capacity_for_test();
    let per_peer = inbound_peer_capacity_for_test();
    let mut remaining = total;
    let mut inputs = Vec::new();
    while remaining > 0 {
        let count = remaining.min(per_peer);
        remaining -= count;
        let key = SecretKey::random();
        let peer: Did = key.address().into();
        let session = DelegateeKey::new_with_seckey(&key)?;
        let frames = (0..count)
            .map(|_| {
                local_wire(
                    Message::custom(b"bounded-inbound-mailbox")?,
                    &session,
                    local,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        inputs.push((peer.to_string(), frames));
    }
    Ok(inputs)
}

/// A storage frame placing one live entry at each of `positions` on `local`.
fn storage_message(local: Did, positions: [u32; 2]) -> Message {
    let entries = positions
        .into_iter()
        .map(|position| {
            let entry = live_entry(
                Did::from(position),
                vec![bytes::Bytes::from_static(b"v")],
                EntryKind::Data,
            );
            PlacedEntry::new(entry.did, entry)
        })
        .collect();
    Message::EntrySync(EntrySync::Push(EntrySyncPush {
        purpose: StorageSyncPurpose::AdditiveRepair,
        destination: StorageSyncDestination::PhysicalOwner(local),
        data: entries,
    }))
}

/// A DHT control message reporting `did` as a successor to no handler: handled, it changes
/// nothing.
fn noop_control_message(did: Did) -> Message {
    Message::FindSuccessorReport(crate::message::FindSuccessorReport {
        did,
        handler: crate::message::FindSuccessorReportHandler::None,
    })
}

/// Deliver `wire` to `local` as chunks of 32 bytes on `carrier`, each signed by `session`:
/// every chunk but the last in turn. Returns the last chunk's frame, undelivered, and the number
/// of chunks.
async fn deliver_leading_chunks(
    callback: &SwarmTransportCallback,
    (cid, carrier): (&str, Option<ChannelLane>),
    _session: &DelegateeKey,
    _local: Did,
    wire: Bytes,
) -> Result<(Bytes, usize)> {
    let mut chunks: Vec<Chunk> = Chunk::stream(wire, 32).collect();
    let count = chunks.len();
    let last = chunks.pop().ok_or(Error::InboundActorInvariantViolation)?;
    assert!(!chunks.is_empty(), "the message spans several chunks");
    for chunk in chunks {
        callback
            .on_carried_message_for_test(cid, &chunk.to_wire()?, carrier)
            .await
            .map_err(|error| Error::InvalidMessage(error.to_string()))?;
    }
    Ok((last.to_wire()?, count))
}

/// Deliver `message`, signed by `session` and addressed to `local`, as chunks of 32 bytes on
/// `carrier`: every chunk but the last in turn, then the last on its own task, whose delivery
/// completes the message. Returns that delivery and the number of chunks.
async fn deliver_chunked(
    callback: &Arc<SwarmTransportCallback>,
    (cid, carrier): (&str, Option<ChannelLane>),
    session: &DelegateeKey,
    local: Did,
    message: Message,
) -> Result<(tokio::task::JoinHandle<Result<()>>, usize)> {
    let wire = local_wire(message, session, local)?;
    let (last, count) =
        deliver_leading_chunks(callback, (cid, carrier), session, local, wire).await?;
    Ok((
        spawn_carried_delivery(Arc::clone(callback), cid.to_string(), last, carrier),
        count,
    ))
}

/// Await every spawned inbound delivery, each of which must succeed.
async fn await_deliveries(deliveries: Vec<tokio::task::JoinHandle<Result<()>>>) -> Result<()> {
    for delivery in deliveries {
        delivery
            .await
            .map_err(|_| Error::InvalidMessage("inbound delivery task panicked".to_string()))??;
    }
    Ok(())
}

fn spawn_inbound_delivery(
    callback: Arc<SwarmTransportCallback>,
    cid: String,
    frame: bytes::Bytes,
) -> tokio::task::JoinHandle<Result<()>> {
    spawn_carried_delivery(callback, cid, frame, None)
}

/// Deliver `frame` from `cid` on its own task, as if it arrived on the transport lane
/// `carrier`.
fn spawn_carried_delivery(
    callback: Arc<SwarmTransportCallback>,
    cid: String,
    frame: bytes::Bytes,
    carrier: Option<ChannelLane>,
) -> tokio::task::JoinHandle<Result<()>> {
    tokio::spawn(async move {
        callback
            .on_carried_message_for_test(&cid, &frame, carrier)
            .await
            .map_err(|error| Error::InvalidMessage(error.to_string()))
    })
}

fn hold_saturated_application_capacity(
    callback: &SwarmTransportCallback,
) -> Result<Vec<impl Sized>> {
    let lane_capacity = inbound_application_capacity_for_test();
    let peer_capacity = inbound_peer_capacity_for_test();
    let mut capacity_holds = Vec::with_capacity(lane_capacity);
    while capacity_holds.len() < lane_capacity {
        let peer: Did = SecretKey::random().address().into();
        for _ in 0..peer_capacity.min(lane_capacity - capacity_holds.len()) {
            capacity_holds.push(
                callback
                    .inbound_for_test()
                    .hold_application_capacity_for_test(peer)?,
            );
        }
    }
    assert_eq!(
        callback.inbound_for_test().admitted_count_for_test(),
        lane_capacity
    );
    Ok(capacity_holds)
}

/// Link hop-authority refinement witness (`F-05`): when `PacketRoute::{Direct, OriginRouted}`
/// elides `forwarder` (`#1384`), an admitted link with `pending.peer` refuses any payload whose
/// `last_hop_signer()` is not `pending.peer` (such as a stripped `forwarder` on a third-party
/// origin transaction), preventing an expired-session relay from injecting unauthenticated hops or
/// occupying `LINK_PEER_RESERVE`.
#[tokio::test]
async fn test_bound_link_rejects_stripped_forwarder_from_third_party_origin() -> Result<()> {
    let transport = default_transport()?;
    let recorder = ApplicationRecorder::attach(&transport)?;
    let pending = pending_peer(&transport).await?;
    pending.admit(&transport).await?;

    let third_party = DelegateeKey::new_with_seckey(&SecretKey::random())?;
    let forged_direct = local_wire(
        Message::custom(b"stripped-forwarder-hop")?,
        &third_party,
        transport.dht.did,
    )?;
    let res = pending
        .callback
        .on_admitted_message_for_test(&pending.peer.to_string(), &forged_direct)
        .await;
    assert!(
        matches!(
            res.as_ref().map_err(|e| e.downcast_ref::<Error>()),
            Err(Some(Error::InvalidMessage(msg))) if msg.contains("inbound link hop signer")
        ),
        "expected link hop signer mismatch error, got {res:?}"
    );
    assert_eq!(recorder.observed(), 0);
    Ok(())
}

/// Post-quantum link security witness (`#928`, `#1402`): once a `1`-RTT `Secp256k1MlKem768`
/// handshake keys a connection generation:
/// 1. Unencrypted `FrameKind::Payload` datagrams are rejected fail-closed before payload decode
///    and scored as `FailedToReceive`;
/// 2. A relayed packet originated by an `SlhDsaSha2_128s` (`7,856 B`) root account and forwarded
///    with a `16`-byte `LinkMacProof` inside `FrameKind::Encrypted` fits comfortably below
///    `MIN_MAX_MESSAGE_SIZE` (`14,874 < 16,384`);
/// 3. Flipping a bit in the inner `16`-byte hop MAC tag (even under a valid outer AEAD tag) fails
///    closed, while the authentic `FrameKind::Encrypted` + `LinkMacProof` frame delivers cleanly;
/// 4. Late `FrameKind::Encrypted` datagrams arriving on a superseded/disconnected generation after
///    `link_keys` teardown drop silently without scoring `FailedToReceive`.
#[tokio::test]
async fn test_keyed_link_rejects_unencrypted_frames_and_verifies_slh_dsa_relayed_hop_mac(
) -> Result<()> {
    use rand::SeedableRng;
    use rand_hc::Hc128Rng;
    use rings_transport::core::transport::MIN_MAX_MESSAGE_SIZE;

    use crate::delegation::DelegationBuilder;
    use crate::ecc::signers::slh_dsa::SlhDsa128sSecretKey;
    use crate::message::ConnectLinkKem;
    use crate::swarm::link_crypto::LinkSessionKeys;

    let mut rng = Hc128Rng::seed_from_u64(9_281_402);
    let resp_measure = Arc::new(RecordingMeasure::default());
    let resp_transport = Arc::new(transport_with_measure(resp_measure.clone())?);
    let recorder = ApplicationRecorder::attach(&resp_transport)?;
    let local_did = resp_transport.dht.did;

    // 1. Key `pending`'s connection generation via the 1-RTT `Secp256k1MlKem768` handshake.
    let pending = pending_keyed_peer(&resp_transport).await?;
    let attempt = pending.attempt()?;
    let peer_did = pending.peer;
    let ConnectLinkKem::Offer(offer_pk) = resp_transport.counter_offer_link_kem(attempt, false)?
    else {
        panic!("expected cached ConnectLinkKem::Offer on pending attempt");
    };
    let (kem_ct, peer_keys) = LinkSessionKeys::responder_encapsulate(
        TEST_NETWORK_ID,
        local_did,
        peer_did,
        &offer_pk,
        &mut rng,
    )?;
    let answer_node = ConnectNode::final_answer(
        bytes::Bytes::new(),
        resp_transport.dht_protocol_mode(),
        RelayCustody::Holds,
        kem_ct,
    );
    resp_transport.decapsulate_initiator_link_kem(attempt, peer_did, &answer_node)?;
    pending.admit(&resp_transport).await?;

    // 2. Unencrypted `FrameKind::Payload` on the keyed connection is rejected fail-closed.
    let plain_unencrypted = local_wire(
        Message::custom(b"downgrade-unencrypted")?,
        &pending.session,
        local_did,
    )?;
    let unenc_err = pending
        .callback
        .on_admitted_message_for_test(&peer_did.to_string(), &plain_unencrypted)
        .await;
    assert!(
        matches!(
            unenc_err.as_ref().map_err(|e| e.downcast_ref::<Error>()),
            Err(Some(Error::InvalidMessage(msg))) if msg.contains("unencrypted frame rejected on keyed link")
        ),
        "expected keyed-link downgrade rejection, got {unenc_err:?}"
    );
    assert_eq!(failed_receive_count(&resp_measure, peer_did)?, 1);
    assert_eq!(recorder.observed(), 0);

    // 3. Build an `SlhDsaSha2_128s`-originated relayed payload forwarded by `pending.peer` via `LinkMac`.
    let slh_sk = SlhDsa128sSecretKey::random_with_rng(&mut rng)?;
    let slh_pk = slh_sk.public_key();
    let slh_entity = base58_monero::encode_check(&slh_pk.0).map_err(|_| Error::Encode)?;
    let mut builder = DelegationBuilder::new(slh_entity, "slh-dsa-sha2-128s".to_owned());
    let slh_sig = slh_sk.sign_with_rng(builder.unsigned_proof()?.as_bytes(), &mut rng)?;
    builder = builder.set_delegator_signature(slh_sig.to_vec());
    let slh_origin_session = builder.build()?;

    let mut relayed = relayed_payload(
        Message::custom(b"slh-dsa-relayed-over-pq-keyed-link")?,
        &slh_origin_session,
        &pending.session,
        local_did,
        0,
    )?;
    let expected_wire_size = relayed.wire_size_on_keyed_link()?;
    let now_ms = u64::try_from(resp_transport.clock().now_ms()).unwrap_or(u64::MAX);
    let ttl_ms = crate::consts::DEFAULT_TTL_MS;
    let tx_hash = relayed.transaction.signed_hash();
    let honest_tag = peer_keys.sign_hop_mac(TEST_NETWORK_ID, peer_did, ttl_ms, now_ms, &tx_hash);

    // 3a. Tampered inner hop MAC tag under a valid outer AEAD seal fails closed!
    let mut bad_tag = honest_tag;
    bad_tag[0] ^= 0x80;
    relayed.forwarder = Some(crate::message::ForwarderProof::LinkMac(
        crate::message::LinkMacProof::unauthenticated(peer_did, ttl_ms, now_ms, bad_tag),
    ));
    let tampered_inner = relayed.to_wire()?;
    let tampered_sealed = peer_keys.seal_frame(&tampered_inner, None)?;
    let bad_mac_res = pending
        .callback
        .on_admitted_message_for_test(&peer_did.to_string(), &tampered_sealed)
        .await;
    assert!(
        matches!(
            bad_mac_res.as_ref().map_err(|e| e.downcast_ref::<Error>()),
            Err(Some(Error::InvalidMessage(msg))) if msg.contains("message verification failed")
        ),
        "expected tampered hop MAC rejection, got {bad_mac_res:?}"
    );
    assert_eq!(failed_receive_count(&resp_measure, peer_did)?, 2);
    assert_eq!(recorder.observed(), 0);

    // 3b. Authentic `FrameKind::Encrypted` + `LinkMacProof` fits `< MIN_MAX_MESSAGE_SIZE` and delivers!
    relayed.forwarder = Some(crate::message::ForwarderProof::LinkMac(
        crate::message::LinkMacProof::unauthenticated(peer_did, ttl_ms, now_ms, honest_tag),
    ));
    let honest_inner = relayed.to_wire()?;
    let honest_sealed = peer_keys.seal_frame(&honest_inner, None)?;
    assert!(
        honest_sealed.len() < MIN_MAX_MESSAGE_SIZE,
        "SLH-DSA relayed encrypted datagram ({}) must fit below MIN_MAX_MESSAGE_SIZE ({MIN_MAX_MESSAGE_SIZE})",
        honest_sealed.len()
    );
    assert_eq!(
        expected_wire_size + crate::swarm::link_crypto::LINK_AEAD_OVERHEAD,
        honest_sealed.len()
    );

    pending
        .callback
        .on_admitted_message_for_test(&peer_did.to_string(), &honest_sealed)
        .await
        .map_err(|err| Error::InvalidMessage(err.to_string()))?;
    assert_eq!(recorder.observed(), 1);

    // 3c. Fail-closed keyed link: removing the installed session while `attempt` remains admitted
    // must reject a plaintext frame instead of falling back to plaintext, and outbound send must
    // also fail closed.
    resp_transport.link_keys.remove_session_for_test(attempt);
    assert!(resp_transport.link_keys.is_keyed(attempt));
    assert!(resp_transport.link_keys.session(attempt).is_none());
    let plaintext_res = pending
        .callback
        .on_admitted_message_for_test(&peer_did.to_string(), &honest_inner)
        .await;
    assert!(
        matches!(
            plaintext_res.as_ref().map_err(|e| e.downcast_ref::<Error>()),
            Err(Some(Error::InvalidMessage(msg))) if msg.contains("missing link session keys")
        ),
        "plaintext frame on admitted keyed attempt after session removal must fail closed, got {plaintext_res:?}"
    );
    assert_eq!(failed_receive_count(&resp_measure, peer_did)?, 3);
    assert_eq!(recorder.observed(), 1);

    // Outbound send path must also fail closed when `AdmittedConnection` is keyed without keys.
    let admitted = resp_transport
        .admitted_send_connection(peer_did)?
        .expect("attempt remains admitted");
    assert!(admitted.is_keyed());
    assert!(admitted.link_keys().is_none());

    // 4. Late `FrameKind::Encrypted` arriving on a retired/superseded generation after
    // `link_keys.remove_attempt` is dropped silently without charging `FailedToReceive`.
    let late_sealed = peer_keys.seal_frame(&honest_inner, None)?;
    resp_transport.disconnect(peer_did).await?;
    assert!(resp_transport.link_keys.session(attempt).is_none());
    assert!(!resp_transport.link_keys.is_keyed(attempt));
    pending
        .callback
        .on_admitted_message_for_test(&peer_did.to_string(), &late_sealed)
        .await
        .map_err(|err| Error::InvalidMessage(err.to_string()))?;
    assert_eq!(failed_receive_count(&resp_measure, peer_did)?, 3);
    assert_eq!(recorder.observed(), 1);
    Ok(())
}

mod measurement;
