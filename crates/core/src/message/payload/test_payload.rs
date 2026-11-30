use rand::Rng;

use super::*;
use crate::delegation::DelegateeKey;
use crate::ecc::SecretKey;
use crate::message::Message;
use crate::tests::TEST_NETWORK_ID;

#[derive(Deserialize, Serialize, PartialEq, Debug, Clone)]
pub struct TestData {
    a: String,
    b: i64,
    c: f64,
    d: bool,
}

pub fn new_test_payload(next_hop: Did) -> MessagePayload {
    let test_data = TestData {
        a: "hello".to_string(),
        b: 111,
        c: 2.33,
        d: true,
    };
    new_payload(test_data, next_hop)
}

pub fn new_payload<T>(data: T, next_hop: Did) -> MessagePayload
where T: Serialize + DeserializeOwned {
    let key = SecretKey::random();
    let destination = SecretKey::random().address().into();
    let delegatee_key = DelegateeKey::new_with_seckey(&key).unwrap();
    MessagePayload::new_send(
        data,
        MessageSigner::new(&delegatee_key, TEST_NETWORK_ID),
        next_hop,
        destination,
    )
    .unwrap()
}

pub fn new_relayed_payload<T>(data: T, next_hop: Did) -> MessagePayload
where T: Serialize + DeserializeOwned {
    let origin_key = DelegateeKey::new_with_seckey(&SecretKey::random()).unwrap();
    let hop_key = DelegateeKey::new_with_seckey(&SecretKey::random()).unwrap();
    let destination: Did = SecretKey::random().address().into();
    let originated = MessagePayload::new_send(
        data,
        MessageSigner::new(&origin_key, TEST_NETWORK_ID),
        next_hop,
        destination,
    )
    .unwrap();
    MessagePayload::new(
        originated.transaction,
        MessageSigner::new(&hop_key, TEST_NETWORK_ID),
        originated.relay,
    )
    .unwrap()
}

#[test]
fn test_new_then_verify() {
    let key2 = SecretKey::random();
    let did2 = key2.address().into();

    let payload = new_test_payload(did2);
    assert!(payload.verify_hop(TEST_NETWORK_ID));
}

#[test]
fn test_transaction_debug_reports_size_without_data_bytes() -> Result<()> {
    let next_hop = SecretKey::random().address().into();
    let payload = new_payload(Message::custom(&[171; 32])?, next_hop);
    let debug = format!("{:?}", payload.transaction);

    assert!(debug.contains("data_bytes"));
    assert!(!debug.contains("171, 171"));
    Ok(())
}

#[test]
fn test_relay_destination_predicates_name_forwarding_state() -> Result<()> {
    let local_key = SecretKey::random();
    let delegatee_key = DelegateeKey::new_with_seckey(&local_key)?;
    let local: Did = local_key.address().into();
    let remote: Did = SecretKey::random().address().into();

    let local_payload = MessagePayload::new_send(
        Message::custom(b"local")?,
        MessageSigner::new(&delegatee_key, TEST_NETWORK_ID),
        local,
        local,
    )?;
    assert!(local_payload.is_relay_destination_for(local));
    assert!(!local_payload.should_forward_from(local));

    let remote_payload = MessagePayload::new_send(
        Message::custom(b"remote")?,
        MessageSigner::new(&delegatee_key, TEST_NETWORK_ID),
        remote,
        remote,
    )?;
    assert!(!remote_payload.is_relay_destination_for(local));
    assert!(remote_payload.should_forward_from(local));

    Ok(())
}

/// The origin of a transaction is the account behind its signing session, not the session id.
#[test]
fn test_origin_is_the_account_behind_the_signing_session() -> Result<()> {
    let account_key = SecretKey::random();
    let delegatee_key = DelegateeKey::new_with_seckey(&account_key)?;
    let account: Did = account_key.address().into();
    let destination: Did = SecretKey::random().address().into();

    let transaction = Transaction::new(
        destination,
        uuid::Uuid::new_v4(),
        0,
        None,
        Message::custom(b"origin")?,
        MessageSigner::new(&delegatee_key, TEST_NETWORK_ID),
    )?;

    assert_eq!(transaction.origin(), account);
    assert_ne!(
        transaction.origin(),
        delegatee_key.delegation().delegatee_did()
    );
    Ok(())
}

/// Witness of [`MAX_PAYLOAD_ENVELOPE_OVERHEAD`], with equality: a whole payload with every
/// envelope field at its widest (both delegation slots with [`Delegation::widest_for_test`],
/// `reply_via` and the relay aim present and handed off, the hop budget full, the widest
/// recorded signaling path, every sequence,
/// timestamp and lifetime at its type's maximum) encodes to exactly its message's own encoding
/// plus the reserve, for a message whose length prefix is the widest a data-channel frame has.
///
/// [`MAX_PAYLOAD_ENVELOPE_OVERHEAD`]: crate::consts::MAX_PAYLOAD_ENVELOPE_OVERHEAD
/// [`Delegation::widest_for_test`]: crate::delegation::Delegation::widest_for_test
#[test]
fn test_payload_envelope_reserve_is_the_widest_envelope() -> Result<()> {
    use rings_transport::core::transport::MAX_CHANNEL_MESSAGE_SIZE;

    use crate::consts::MAX_PAYLOAD_ENVELOPE_OVERHEAD;
    use crate::consts::MAX_RELAY_HOPS;
    use crate::delegation::Delegation;
    use crate::dht::delivery::RouteStage;
    use crate::message::protocols::HopBudget;
    use crate::message::SignalingPath;

    let peer: Did = SecretKey::random().address().into();
    let other_peer: Did = SecretKey::random().address().into();
    let message = Message::custom(&vec![u8::MAX; MAX_CHANNEL_MESSAGE_SIZE / 2])?;
    let message_bytes =
        usize::try_from(rings_codec::serialized_size(&message).map_err(Error::CodecSerialize)?)
            .map_err(|_| Error::MessageSizeOverflow)?;
    let mut payload = new_relayed_payload(message, peer);
    payload.transaction.sequence = u64::MAX;
    payload.transaction.reply_via = Some(peer);
    payload.relay.destination = other_peer;
    payload.relay.hop_budget = HopBudget::MAX;
    payload.relay.stage = RouteStage::replying_via(Some(peer)).handed_off();
    // The widest recorded path an honest carrier holds (`Law (Bound)` of the signaling path):
    // a return retracing a full hop budget of distinct relays, none of them crossed yet.
    let mut recorded = SignalingPath::outbound();
    for hop in 0..u32::from(MAX_RELAY_HOPS) {
        recorded = recorded.forwarded(Did::from(hop))?;
    }
    payload.relay = payload
        .relay
        .with_signaling_path(SignalingPath::Return(recorded.reply()));
    payload.transaction.verification.delegation = Delegation::widest_for_test();
    payload.transaction.verification.ttl_ms = u64::MAX;
    payload.transaction.verification.ts_ms = u64::MAX;
    let forwarder = payload
        .forwarder
        .as_mut()
        .expect("relayed payload has forwarder");
    forwarder.delegation = Delegation::widest_distinct_for_test();
    forwarder.ttl_ms = u64::MAX;
    forwarder.ts_ms = u64::MAX;

    assert_eq!(
        payload.to_wire()?.len(),
        message_bytes + MAX_PAYLOAD_ENVELOPE_OVERHEAD
    );
    Ok(())
}

/// The control-frame floor [`MIN_MAX_MESSAGE_SIZE`] (#1130, #1367): the widest `ConnectNodeSend`
/// and `ConnectNodeReport` messages (at [`MAX_HANDSHAKE_BYTES`]) encode to [`CONNECT_NODE_WIRE_MAX`]
/// bytes, and when wrapped in the widest `MessagePayload` `LinkFrame` envelope reach
/// [`MIN_MAX_MESSAGE_SIZE`] with equality, so `WireReserves::PRODUCTION.plan` keeps
/// `ConnectNodeSend`, `ConnectNodeReport`, and `ProbeOffer` `Framing::Whole` at the floor and
/// switches the widest connect frame to `Framing::Chunked` one byte below it.
#[test]
fn test_min_max_message_size_fits_widest_control_payloads_whole() -> Result<()> {
    use std::num::NonZeroU64;

    use rings_transport::core::transport::custom_frame_wire;

    use crate::chunk::Framing;
    use crate::chunk::WireReserves;
    use crate::consts::CONNECT_NODE_WIRE_MAX;
    use crate::consts::MAX_HANDSHAKE_BYTES;
    use crate::consts::MAX_RELAY_HOPS;
    use crate::consts::MIN_MAX_MESSAGE_SIZE;
    use crate::delegation::Delegation;
    use crate::dht::delivery::RouteStage;
    use crate::dht::RelayCustody;
    use crate::message::ConnectNodeReport;
    use crate::message::ConnectNodeSend;
    use crate::message::DhtProtocolMode;
    use crate::message::HopBudget;
    use crate::message::ProbeCompletion;
    use crate::message::ProbeOffer;
    use crate::message::ProbeRequest;
    use crate::message::ProvisionalEpoch;
    use crate::message::ProvisionalServiceClaim;
    use crate::message::ServiceKind;
    use crate::message::SignalingPath;

    let peer: Did = SecretKey::random().address().into();
    let other_peer: Did = SecretKey::random().address().into();
    let widest_envelope = |message: Message| -> Result<MessagePayload> {
        let mut payload = new_relayed_payload(message, peer);
        payload.transaction.sequence = u64::MAX;
        payload.transaction.reply_via = Some(peer);
        payload.relay.destination = other_peer;
        payload.relay.hop_budget = HopBudget::MAX;
        payload.relay.stage = RouteStage::replying_via(Some(peer)).handed_off();
        let mut recorded = SignalingPath::outbound();
        for hop in 0..u32::from(MAX_RELAY_HOPS) {
            recorded = recorded.forwarded(Did::from(hop))?;
        }
        payload.relay = payload
            .relay
            .with_signaling_path(SignalingPath::Return(recorded.reply()));
        payload.transaction.verification.delegation = Delegation::widest_for_test();
        payload.transaction.verification.ttl_ms = u64::MAX;
        payload.transaction.verification.ts_ms = u64::MAX;
        let forwarder = payload
            .forwarder
            .as_mut()
            .expect("relayed payload has forwarder");
        forwarder.delegation = Delegation::widest_distinct_for_test();
        forwarder.ttl_ms = u64::MAX;
        forwarder.ts_ms = u64::MAX;
        Ok(payload)
    };

    let mode = DhtProtocolMode::new(u32::MAX, u16::MAX, u16::MAX);
    let max_handshake = Bytes::from(vec![b'x'; MAX_HANDSHAKE_BYTES]);
    let send = Message::ConnectNodeSend(ConnectNodeSend {
        step_index: u8::MAX,
        final_step: true,
        session_id: Some([u8::MAX; 16]),
        handshake: max_handshake.clone(),
        dht_protocol_mode: mode,
        relay_custody: RelayCustody::HoldsNone,
    });
    let report = Message::ConnectNodeReport(ConnectNodeReport {
        step_index: u8::MAX,
        final_step: true,
        session_id: Some([u8::MAX; 16]),
        handshake: max_handshake,
        dht_protocol_mode: mode,
        relay_custody: RelayCustody::HoldsNone,
    });

    for connect_msg in [send, report] {
        let msg_wire = rings_codec::serialize(&connect_msg).map_err(Error::CodecSerialize)?;
        assert_eq!(msg_wire.len(), CONNECT_NODE_WIRE_MAX);
        let decoded: Message =
            rings_codec::deserialize(&msg_wire).map_err(Error::CodecDeserialize)?;
        assert_eq!(decoded.kind(), connect_msg.kind());

        let payload = widest_envelope(connect_msg)?;
        let wire_size = payload.wire_size()?;
        assert_eq!(
            wire_size, MIN_MAX_MESSAGE_SIZE,
            "MIN_MAX_MESSAGE_SIZE is the exact supremum of the widest connect control frame"
        );
        assert_eq!(
            WireReserves::PRODUCTION.plan(wire_size, MIN_MAX_MESSAGE_SIZE),
            Some(Framing::Whole)
        );
        assert!(matches!(
            WireReserves::PRODUCTION.plan(wire_size, MIN_MAX_MESSAGE_SIZE - 1),
            Some(Framing::Chunked { .. })
        ));
        let framed = custom_frame_wire(payload.to_wire()?)
            .map_err(|err| Error::InvalidMessage(err.to_string()))?;
        assert!(framed.len() <= MIN_MAX_MESSAGE_SIZE);
    }

    // Widest ProbeOffer (three embedded MessageVerifications with widest BLS12-381 delegations)
    // also fits comfortably inside MIN_MAX_MESSAGE_SIZE as Framing::Whole.
    let probe_req = Message::ProbeRequest(ProbeRequest {
        epoch: ProvisionalEpoch { slot: u64::MAX },
        nonce: [u8::MAX; 32],
    });
    let mut request_tx = new_payload(probe_req, peer).transaction;
    request_tx.sequence = u64::MAX;
    request_tx.reply_via = Some(peer);
    request_tx.verification.delegation = Delegation::widest_for_test();
    request_tx.verification.ttl_ms = u64::MAX;
    request_tx.verification.ts_ms = u64::MAX;

    let mut completion_tx = request_tx.clone();
    completion_tx.data = Bytes::from(
        rings_codec::serialize(&ProbeCompletion {
            request_digest: [u8::MAX; 32],
            nonce: [u8::MAX; 32],
        })
        .map_err(Error::CodecSerialize)?,
    );

    let mut provider_attestation = request_tx.verification.clone();
    provider_attestation.delegation = Delegation::widest_for_test();
    let probe_offer = Message::ProbeOffer(Box::new(ProbeOffer {
        request: request_tx,
        completion: completion_tx,
        claim: ProvisionalServiceClaim {
            network_id: u32::MAX,
            service: ServiceKind::Probe,
            provider_account: peer,
            beneficiary_account: peer,
            epoch: ProvisionalEpoch { slot: u64::MAX },
            nonce: [u8::MAX; 32],
            units: NonZeroU64::MAX,
            request_digest: [u8::MAX; 32],
            completion_digest: [u8::MAX; 32],
        },
        provider_attestation,
    }));
    let probe_payload = widest_envelope(probe_offer)?;
    let probe_wire_size = probe_payload.wire_size()?;
    assert!(probe_wire_size < MIN_MAX_MESSAGE_SIZE);
    assert_eq!(
        WireReserves::PRODUCTION.plan(probe_wire_size, MIN_MAX_MESSAGE_SIZE),
        Some(Framing::Whole)
    );

    // ConnectNodeSend / ConnectNodeReport with a handshake exceeding MAX_HANDSHAKE_BYTES do not decode.
    for oversized in [
        Message::ConnectNodeSend(ConnectNodeSend::initial_offer(
            Bytes::from(vec![b'x'; MAX_HANDSHAKE_BYTES + 1]),
            mode,
            RelayCustody::Holds,
        )),
        Message::ConnectNodeReport(ConnectNodeReport::final_answer(
            Bytes::from(vec![b'x'; MAX_HANDSHAKE_BYTES + 1]),
            mode,
            RelayCustody::Holds,
        )),
    ] {
        let encoded = rings_codec::serialize(&oversized).map_err(Error::CodecSerialize)?;
        assert!(rings_codec::deserialize::<Message>(&encoded).is_err());
    }
    Ok(())
}

/// The other framing boundary: a payload [`WireReserves::plan`] keeps `Whole`, once wrapped in
/// the outer custom frame (`custom_frame_wire`), stays within the limit — pinning that
/// `WireReserves::PRODUCTION.whole` is enough for the whole-message path (not just the chunk
/// path), and that one byte past the boundary switches to chunked.
#[test]
fn test_whole_message_boundary_fits_custom_wrapper() {
    use rings_transport::core::transport::custom_frame_wire;
    use rings_transport::core::transport::MAX_CHANNEL_MESSAGE_SIZE;

    use crate::chunk::Framing;
    use crate::chunk::WireReserves;

    let reserves = WireReserves::PRODUCTION;
    let limit = MAX_CHANNEL_MESSAGE_SIZE;
    // Largest canonical LinkFrame payload that should still be sent whole.
    let payload_len = limit - reserves.whole;
    assert_eq!(reserves.plan(payload_len, limit), Some(Framing::Whole));

    let body = vec![0u8; payload_len - super::frame::FRAME_HEADER_LEN];
    let canonical = super::frame::frame_bytes(super::frame::FrameKind::Payload, &body).unwrap();
    assert_eq!(canonical.len(), payload_len);
    let wire = custom_frame_wire(canonical).unwrap();
    assert!(
        wire.len() <= limit,
        "whole wire {} exceeds limit {}",
        wire.len(),
        limit
    );
    // One byte past the boundary must switch to chunked.
    assert!(matches!(
        reserves.plan(payload_len + 1, limit),
        Some(Framing::Chunked { .. })
    ));
}

#[test]
fn test_message_payload_from_auto() {
    let next_hop = SecretKey::random().address().into();

    let payload = new_test_payload(next_hop);
    let gzipped_encoded_payload = payload.encode().unwrap();
    let payload2: MessagePayload = gzipped_encoded_payload.decode().unwrap();
    assert_eq!(payload, payload2);

    let gunzip_encoded_payload = payload.to_wire().unwrap().encode().unwrap();
    let payload2: MessagePayload = gunzip_encoded_payload.decode().unwrap();
    assert_eq!(payload, payload2);
}

#[test]
fn test_message_payload_encode_len() {
    let next_hop = SecretKey::random().address().into();
    let data = rand::thread_rng().gen::<[u8; 32]>();

    let data1 = data;
    let msg1 = Message::custom(&data1).unwrap();
    let payload1 = new_payload(msg1, next_hop);
    let bytes1 = payload1.to_wire().unwrap();
    let encoded1 = payload1.encode().unwrap();
    let encoded_bytes1: Vec<u8> = encoded1.into();

    let data2 = data.repeat(2);
    let msg2 = Message::custom(&data2).unwrap();
    let payload2 = new_payload(msg2, next_hop);
    let bytes2 = payload2.to_wire().unwrap();
    let encoded2 = payload2.encode().unwrap();
    let encoded_bytes2: Vec<u8> = encoded2.into();

    assert_eq!(bytes1.len() - data1.len(), bytes2.len() - data2.len());
    assert_ne!(
        encoded_bytes1.len() - data1.len(),
        encoded_bytes2.len() - data2.len()
    );
}

#[test]
fn test_wire_size_counts_large_verification_fields_without_allocating_wire() -> Result<()> {
    let next_hop = SecretKey::random().address().into();
    let mut payload = new_relayed_payload(Message::custom(b"body")?, next_hop);
    payload
        .forwarder
        .as_mut()
        .expect("relayed payload has forwarder")
        .sig = vec![9; 64 * 1024];
    payload.transaction.verification.sig = vec![7; 32 * 1024];

    assert_eq!(payload.wire_size()?, payload.to_wire()?.len());
    Ok(())
}

#[test]
fn test_wire_size_matches_every_message_discriminant_and_signature_width() -> Result<()> {
    let next_hop = SecretKey::random().address().into();
    for signature_len in [
        0, 1, 63, 64, 65, 127, 128, 255, 256, 16_383, 16_384, 65_535, 65_536,
    ] {
        for message in Message::test_variants()? {
            let kind = message.kind();
            let message_kind = kind.as_str();
            let mut payload = new_relayed_payload(message, next_hop);
            payload
                .forwarder
                .as_mut()
                .expect("relayed payload has forwarder")
                .sig = vec![9; signature_len];
            payload.transaction.verification.sig = vec![7; signature_len / 2];

            let wire_size = payload.wire_size()?;
            let wire = payload.to_wire()?;
            let (decoded, uncompressed_len) =
                MessagePayload::from_wire_with_uncompressed_len(&wire)?;
            assert_eq!(decoded, payload, "message kind {message_kind}");
            assert_eq!(
                uncompressed_len, wire_size,
                "message kind {message_kind}, signature length {signature_len}"
            );
            let eligible_for_compression = matches!(
                kind.class(),
                MessageCategory::DhtControl | MessageCategory::Storage
            ) && (wire_size - super::frame::FRAME_HEADER_LEN)
                <= MAX_COMPRESSED_PAYLOAD_BYTES;
            if eligible_for_compression {
                if wire[8] == 2 {
                    assert!(
                        wire.len() < wire_size,
                        "message kind {message_kind}, signature length {signature_len}"
                    );
                } else {
                    assert_eq!(wire[8], 0);
                    assert_eq!(
                        wire.len(),
                        wire_size,
                        "message kind {message_kind}, signature length {signature_len}"
                    );
                }
            } else {
                assert_eq!(
                    wire[8], 0,
                    "message kind {message_kind} must stay uncompressed"
                );
                assert_eq!(
                    wire.len(),
                    wire_size,
                    "message kind {message_kind}, signature length {signature_len}"
                );
            }
        }
    }
    Ok(())
}

/// Domain separation: the transaction and forwarding-hop signatures cover the same hash under
/// distinct tags, so one can never stand in for the other, and a self-relay `forwarder` repeating
/// the origin delegation is rejected.
#[test]
fn test_transaction_and_payload_signatures_are_not_interchangeable() {
    let next_hop = SecretKey::random().address().into();
    let mut payload = new_relayed_payload(
        TestData {
            a: "hello".to_string(),
            b: 111,
            c: 2.33,
            d: true,
        },
        next_hop,
    );
    assert!(payload.verify_hop(TEST_NETWORK_ID));
    assert!(payload.transaction.verify(TEST_NETWORK_ID));

    // Self-relay repeating the origin proof is rejected.
    payload.forwarder = Some(payload.transaction.verification.clone());
    assert!(!payload.verify_hop(TEST_NETWORK_ID));

    // Distinct relay delegation carrying the origin's TRANSACTION_DOMAIN_TAG signature bytes is
    // also rejected.
    let hop_key = DelegateeKey::new_with_seckey(&SecretKey::random()).unwrap();
    let mut forged = payload.transaction.verification.clone();
    forged.delegation = hop_key.delegation();
    payload.forwarder = Some(forged);
    assert!(!payload.verify_hop(TEST_NETWORK_ID));
}

/// Overlay binding: both signatures verify only under the overlay they were issued for.
#[test]
fn test_payload_signed_for_another_overlay_is_rejected() {
    let next_hop = SecretKey::random().address().into();
    let payload = new_test_payload(next_hop);

    assert!(!payload.verify_hop(TEST_NETWORK_ID + 1));
    assert!(!payload.transaction.verify(TEST_NETWORK_ID + 1));
}

#[test]
fn test_transaction_sequence_is_inside_both_signature_transcripts() {
    let next_hop = SecretKey::random().address().into();
    let mut payload = new_test_payload(next_hop);
    assert!(payload.verify_hop(TEST_NETWORK_ID));
    assert!(payload.transaction.verify(TEST_NETWORK_ID));

    payload.transaction.sequence = payload.transaction.sequence.saturating_add(1);
    assert!(!payload.transaction.verify(TEST_NETWORK_ID));
    assert!(!payload.verify_hop(TEST_NETWORK_ID));
}

/// `reply_via` is inside both signature transcripts: only the origin chooses where its reports
/// return through, and no hop can add, change, or strip the hint.
#[test]
fn test_reply_via_is_inside_both_signature_transcripts() -> Result<()> {
    let key = DelegateeKey::new_with_seckey(&SecretKey::random())?;
    let signer = MessageSigner::new(&key, TEST_NETWORK_ID);
    let bootstrap: Did = SecretKey::random().address().into();
    let next_hop: Did = SecretKey::random().address().into();
    let mut payload = MessagePayload::new_send_with_sequence(
        Message::custom(b"join")?,
        signer,
        NextHop::new(next_hop, RouteStage::TOWARD),
        SecretKey::random().address().into(),
        0,
        Some(bootstrap),
    )?;
    assert_eq!(payload.transaction.reply_via, Some(bootstrap));
    assert!(payload.verify_hop(TEST_NETWORK_ID));
    assert!(payload.transaction.verify(TEST_NETWORK_ID));

    for forged in [None, Some(next_hop)] {
        payload.transaction.reply_via = forged;
        assert!(!payload.transaction.verify(TEST_NETWORK_ID));
        assert!(!payload.verify_hop(TEST_NETWORK_ID));
    }
    Ok(())
}

/// The wire round trip keeps `reply_via` and the carrier stage.
#[test]
fn test_wire_round_trip_keeps_reply_via_and_stage() -> Result<()> {
    let key = DelegateeKey::new_with_seckey(&SecretKey::random())?;
    let bootstrap: Did = SecretKey::random().address().into();
    let stage = RouteStage::replying_via(Some(bootstrap)).handed_off();
    let payload = MessagePayload::new_send_with_sequence(
        Message::custom(b"round trip")?,
        MessageSigner::new(&key, TEST_NETWORK_ID),
        NextHop::new(SecretKey::random().address().into(), stage),
        SecretKey::random().address().into(),
        0,
        Some(bootstrap),
    )?;

    let decoded = MessagePayload::from_wire(payload.to_wire()?.as_ref())?;
    assert_eq!(decoded, payload);
    assert_eq!(decoded.transaction.reply_via, Some(bootstrap));
    assert_eq!(decoded.relay.stage, stage);
    assert!(decoded.verify_hop(TEST_NETWORK_ID));
    Ok(())
}

/// Law: outside a link a payload is self-contained; a frame that references a session, or a
/// link-control frame, is refused with its own error before any verification.
#[test]
fn test_self_contained_decoding_refuses_link_only_frames() -> Result<()> {
    let next_hop = SecretKey::random().address().into();
    let payload = new_test_payload(next_hop);
    let sessions = payload.delegations();
    let referenced = super::WirePayload::encoded(
        &payload,
        super::PacketSlots::OriginOnly(super::SlotEncoding::Referenced),
    )?
    .to_wire()?;
    assert!(matches!(
        MessagePayload::from_wire(&referenced),
        Err(Error::DelegationReferenceUnresolved(digest)) if digest == sessions.origin().digest()?
    ));

    let control = super::LinkControl::Known {
        digest: sessions.hop().digest()?,
        remaining_ms: 0,
    }
    .to_wire()?;
    assert!(matches!(
        MessagePayload::from_wire(&control),
        Err(Error::LinkControlOutsideLink)
    ));
    Ok(())
}

/// The frame-header law (#1104).
///
/// - A frame opens with `RINGS\0` and this build's wire version, big-endian, at the bytes no
///   version may move, and it round-trips.
/// - A frame of another version is refused before its body is decoded, naming both versions,
///   whether it travels raw (a link) or base58-check encoded (the HTTP handshake).
/// - A frame from before wire versioning (opened by `RINGS-PAYLOAD\0`, `RINGS-LINK\0`, or, in
///   0.27, `RINGS-TX-V2\0`) is named as such.
/// - Bytes with no header, a header cut short, or this version's header with an unknown kind
///   carry no frame.
#[test]
fn test_the_frame_header_names_the_wire_version_before_any_decoding() -> Result<()> {
    let payload = new_test_payload(SecretKey::random().address().into());
    let wire = payload.to_wire()?;
    assert_eq!(&wire[..6], b"RINGS\0");
    assert_eq!(u16::from_be_bytes([wire[6], wire[7]]), WIRE_VERSION);
    let (decoded, uncompressed_len) = MessagePayload::from_wire_with_uncompressed_len(&wire)?;
    assert_eq!(uncompressed_len, payload.wire_size()?);
    assert_eq!(decoded, payload);

    let theirs = WIRE_VERSION + 1;
    let mut other = wire.to_vec();
    other[6..8].copy_from_slice(&theirs.to_be_bytes());
    let undecodable = [&other[..9], b"no body any version decodes".as_slice()].concat();
    for frame in [other.clone(), undecodable] {
        assert!(matches!(
            MessagePayload::from_wire(&frame),
            Err(Error::IncompatibleWireVersion(WireVersionMismatch {
                ours: WIRE_VERSION,
                theirs: PeerWireVersion::Versioned(version),
            })) if version == theirs
        ));
    }
    assert!(matches!(
        MessagePayload::from_encoded(&other.encode()?),
        Err(Error::IncompatibleWireVersion(WireVersionMismatch {
            theirs: PeerWireVersion::Versioned(version),
            ..
        })) if version == theirs
    ));

    let legacy_body = rings_codec::serialize(&payload).map_err(Error::CodecSerialize)?;
    for marker in [
        b"RINGS-PAYLOAD\0".as_slice(),
        b"RINGS-LINK\0",
        b"RINGS-TX-V2\0",
    ] {
        assert!(matches!(
            MessagePayload::from_wire(&[marker, legacy_body.as_slice()].concat()),
            Err(Error::IncompatibleWireVersion(WireVersionMismatch {
                ours: WIRE_VERSION,
                theirs: PeerWireVersion::BeforeVersioning,
            }))
        ));
    }

    let mut unknown_kind = wire.to_vec();
    unknown_kind[8] = 4;
    for bytes in [legacy_body.as_slice(), &wire[..7], unknown_kind.as_slice()] {
        assert!(matches!(
            MessagePayload::from_wire(bytes),
            Err(Error::UnmarkedFrame)
        ));
    }
    Ok(())
}

/// Only messages that may legitimately undergo `CoreEffect::reset_destination`
/// (`FindSuccessorSend`, `FindRelayHolder`, `SearchEntry`, and non-relay-inbox `OperateEntry`)
/// may verify when `relay.destination != transaction.destination`; every other message variant
/// (and relay-inbox `OperateEntry`) must keep `relay.destination == transaction.destination`.
#[test]
fn test_relay_destination_is_bound_to_transaction_destination_except_for_redirectable_requests(
) -> Result<()> {
    use crate::dht::entry::Entry;
    use crate::dht::entry::EntryKind;
    use crate::dht::entry::EntryOperation;
    use crate::dht::entry::PlacedEntryOperation;

    let origin = DelegateeKey::new_with_seckey(&SecretKey::random())?;
    let hop = DelegateeKey::new_with_seckey(&SecretKey::random())?;
    let origin_signer = MessageSigner::new(&origin, TEST_NETWORK_ID);
    let hop_signer = MessageSigner::new(&hop, TEST_NETWORK_ID);
    let tx_destination: Did = SecretKey::random().address().into();
    let redirected_destination: Did = SecretKey::random().address().into();

    for message in Message::test_variants()? {
        let kind = message.kind();
        let expected_redirectable = message.permits_destination_reset();
        let transaction = Transaction::new(
            tx_destination,
            uuid::Uuid::new_v4(),
            1,
            None,
            message,
            origin_signer,
        )?;
        let matching_relay = MessageRelay::new(
            NextHop::toward(tx_destination),
            tx_destination,
            HopBudget::MAX,
        );
        let matching_payload =
            MessagePayload::new(transaction.clone(), hop_signer, matching_relay)?;
        assert!(
            matching_payload.verify_transaction_and_payload(TEST_NETWORK_ID),
            "matching relay.destination must verify for {kind:?}"
        );

        let redirected_relay = MessageRelay::new(
            NextHop::toward(redirected_destination),
            redirected_destination,
            HopBudget::MAX,
        );
        let redirected_payload = MessagePayload::new(transaction, hop_signer, redirected_relay)?;
        assert_eq!(
            redirected_payload.verify_transaction_and_payload(TEST_NETWORK_ID),
            expected_redirectable,
            "unexpected redirect verification outcome for {kind:?}"
        );
    }

    // Relay-inbox OperateEntry (`EntryKind::RelayMessage`) must also reject destination reset.
    let relay_inbox_entry = crate::tests::live_entry(
        tx_destination,
        vec![Bytes::from_static(b"inbox-element")],
        EntryKind::RelayMessage,
    );
    let relay_inbox_op = Message::OperateEntry(PlacedEntryOperation {
        placement: tx_destination,
        op: EntryOperation::Extend(Entry {
            kind: EntryKind::RelayMessage,
            ..relay_inbox_entry
        }),
        report: false,
    });
    assert!(!relay_inbox_op.permits_destination_reset());
    let relay_inbox_tx = Transaction::new(
        tx_destination,
        uuid::Uuid::new_v4(),
        1,
        None,
        relay_inbox_op,
        origin_signer,
    )?;
    let redirected_inbox_payload = MessagePayload::new(
        relay_inbox_tx,
        hop_signer,
        MessageRelay::new(
            NextHop::toward(redirected_destination),
            redirected_destination,
            HopBudget::MAX,
        ),
    )?;
    assert!(
        !redirected_inbox_payload.verify_transaction_and_payload(TEST_NETWORK_ID),
        "relay-inbox OperateEntry must not permit relay.destination != transaction.destination"
    );
    Ok(())
}

#[test]
fn test_transaction_verify_rejects_origin_swap_with_shared_delegatee_session() -> Result<()> {
    let alice_account = SecretKey::random();
    let mallory_account = SecretKey::random();
    let shared_delegatee_secret = SecretKey::random();
    let ts_ms: u128 = get_epoch_ms();
    let ttl_ms: u64 = 600_000;

    let alice_session = DelegateeKey::from_test_keys(
        &alice_account,
        shared_delegatee_secret.clone(),
        ts_ms,
        ttl_ms,
    )?;
    let mallory_session =
        DelegateeKey::from_test_keys(&mallory_account, shared_delegatee_secret, ts_ms, ttl_ms)?;
    let destination: Did = SecretKey::random().address().into();

    let mut tx = Transaction::new(
        destination,
        uuid::Uuid::new_v4(),
        0,
        None,
        Message::custom(b"alice-bound-tx")?,
        MessageSigner::new(&alice_session, TEST_NETWORK_ID),
    )?;
    assert!(tx.verify(TEST_NETWORK_ID));

    // Mallory swaps in her own valid delegation over the exact same delegatee key to spoof origin.
    tx.verification.delegation = mallory_session.delegation();
    assert!(tx
        .verification
        .delegation
        .verify_delegator_authorization_at(ts_ms)
        .is_ok());
    assert!(
        !tx.verify(TEST_NETWORK_ID),
        "swapping delegator on a signed transaction must invalidate hash_transaction"
    );
    Ok(())
}

/// Law (category boundary, #1280): `MessageCategory::E2e` and `MessageCategory::Application`
/// frames never emit `FrameKind::CompressedPayload` on the wire and are rejected if forged as
/// `FrameKind::CompressedPayload`.
#[test]
fn test_compressed_payload_is_restricted_to_dht_control_and_storage() -> Result<()> {
    let next_hop: Did = SecretKey::random().address().into();
    for message in Message::test_variants()? {
        let class = message.kind().class();
        let mut payload = new_relayed_payload(message, next_hop);
        // Ensure redundant bytes so LZ4 always shrinks the serialized WirePayload body.
        payload
            .forwarder
            .as_mut()
            .expect("relayed payload has forwarder")
            .sig = vec![0x42; 512];
        let uncompressed_body = rings_codec::serialize(&WirePayload::inline(&payload))
            .map_err(Error::CodecSerialize)?;
        let compressed_body =
            lz4_flex::block::compress_with_dict(&uncompressed_body, super::WIRE_COMPRESSION_DICT);
        assert!(compressed_body.len() < uncompressed_body.len());

        let forged = super::frame::frame_bytes(
            super::frame::FrameKind::CompressedPayload,
            &compressed_body,
        )?;
        match class {
            MessageCategory::DhtControl | MessageCategory::Storage => {
                assert_eq!(payload.to_wire()?.as_ref(), forged.as_ref());
                assert_eq!(MessagePayload::from_wire(&forged)?, payload);
            }
            MessageCategory::E2e | MessageCategory::Application => {
                let emitted = payload.to_wire()?;
                assert_eq!(emitted[8], 0);
                assert!(matches!(
                    MessagePayload::from_wire(&forged),
                    Err(Error::InvalidMessage(reason))
                        if reason.contains("forbids compression")
                ));
            }
        }
    }
    Ok(())
}

/// Law (non-shrinking fallback and bomb rejection, #1280):
/// - If compressing a `DhtControl` or `Storage` body does not strictly shrink it, `to_wire`
///   falls back to `FrameKind::Payload`, and a `FrameKind::CompressedPayload` whose body does
///   not strictly shrink is rejected by `from_wire`.
/// - Decompression bombs expanding past `MAX_COMPRESSED_PAYLOAD_BYTES`, empty bodies, and
///   corrupted LZ4 blocks are rejected with `Error::InvalidMessage`.
#[test]
fn test_compressed_payload_rejects_bombs_corrupted_blocks_and_non_shrinking_frames() -> Result<()> {
    use rand::RngCore;
    use rand::SeedableRng;

    let mut rng = rand_hc::Hc128Rng::seed_from_u64(1280);
    fn random_did(rng: &mut impl rand::RngCore) -> Did {
        let mut bytes = [0u8; 20];
        rng.fill_bytes(&mut bytes);
        Did::from(ethereum_types::H160::from(bytes))
    }
    fn random_sig(rng: &mut impl rand::RngCore) -> Vec<u8> {
        let mut bytes = vec![0u8; 65];
        rng.fill_bytes(&mut bytes);
        bytes
    }

    let mut payload = new_relayed_payload(
        Message::Leave(crate::message::Leave {
            successor_list: vec![random_did(&mut rng)],
        }),
        random_did(&mut rng),
    );
    let mut tx_uuid_bytes = [0u8; 16];
    rng.fill_bytes(&mut tx_uuid_bytes);
    payload.transaction.tx_id = uuid::Uuid::from_bytes(tx_uuid_bytes);
    payload.transaction.sequence = rng.next_u64();
    payload.transaction.destination = random_did(&mut rng);
    payload.relay.destination = random_did(&mut rng);
    payload.relay.next_hop = random_did(&mut rng);
    payload.transaction.verification.ttl_ms = rng.next_u64();
    payload.transaction.verification.ts_ms = rng.next_u64();
    payload.transaction.verification.sig = random_sig(&mut rng);
    let forwarder = payload
        .forwarder
        .as_mut()
        .expect("relayed payload has forwarder");
    forwarder.ttl_ms = rng.next_u64();
    forwarder.ts_ms = rng.next_u64();
    forwarder.sig = random_sig(&mut rng);
    let origin_session =
        DelegateeKey::new_with_seckey(&SecretKey::from_bytes([0x33; 32]).unwrap())?;
    let hop_session = DelegateeKey::new_with_seckey(&SecretKey::from_bytes([0x77; 32]).unwrap())?;
    let sessions = PacketSlots::Forwarded {
        origin: DelegationRef::Digest(origin_session.delegation().digest()?),
        hop: DelegationRef::Digest(hop_session.delegation().digest()?),
    };
    let wire_view = WirePayload::view(&payload, sessions);
    let raw_body = rings_codec::serialize(&wire_view).map_err(Error::CodecSerialize)?;
    let compressed_body =
        lz4_flex::block::compress_with_dict(&raw_body, super::WIRE_COMPRESSION_DICT);
    assert!(
        compressed_body.len() >= raw_body.len(),
        "high-entropy referenced frame must not shrink under LZ4"
    );

    let emitted = wire_view.to_wire()?;
    assert_eq!(
        emitted[8], 0,
        "non-shrinking DhtControl frame must fall back to FrameKind::Payload"
    );

    let forged_non_shrinking =
        super::frame::frame_bytes(super::frame::FrameKind::CompressedPayload, &compressed_body)?;
    assert!(matches!(
        LinkFrame::from_wire(&forged_non_shrinking),
        Err(Error::InvalidMessage(reason)) if reason.contains("did not shrink")
    ));

    // Empty CompressedPayload body is rejected.
    let empty_compressed =
        super::frame::frame_bytes(super::frame::FrameKind::CompressedPayload, &[])?;
    assert!(matches!(
        LinkFrame::from_wire(&empty_compressed),
        Err(Error::InvalidMessage(reason)) if reason.contains("out of bounds")
    ));

    // Oversized CompressedPayload body (>= MAX_COMPRESSED_PAYLOAD_BYTES) is rejected up front.
    let oversized_compressed = super::frame::frame_bytes(
        super::frame::FrameKind::CompressedPayload,
        &vec![0u8; MAX_COMPRESSED_PAYLOAD_BYTES],
    )?;
    assert!(matches!(
        LinkFrame::from_wire(&oversized_compressed),
        Err(Error::InvalidMessage(reason)) if reason.contains("out of bounds")
    ));

    // Decompression bomb (small compressed block that expands past MAX_COMPRESSED_PAYLOAD_BYTES)
    // is rejected before allocating beyond the frame ceiling, including the exact +1 byte boundary.
    for excess in [1usize, MAX_COMPRESSED_PAYLOAD_BYTES * 7] {
        let bomb_uncompressed = vec![0u8; MAX_COMPRESSED_PAYLOAD_BYTES + excess];
        let bomb_compressed =
            lz4_flex::block::compress_with_dict(&bomb_uncompressed, super::WIRE_COMPRESSION_DICT);
        assert!(bomb_compressed.len() < 4096);
        let bomb_frame = super::frame::frame_bytes(
            super::frame::FrameKind::CompressedPayload,
            &bomb_compressed,
        )?;
        assert!(matches!(
            LinkFrame::from_wire(&bomb_frame),
            Err(Error::InvalidMessage(reason)) if reason.contains("failed LZ4 decompression")
        ));
    }

    // Corrupted LZ4 block is rejected.
    let corrupted_frame =
        super::frame::frame_bytes(super::frame::FrameKind::CompressedPayload, &[
            0xff, 0x00, 0x00, 0xff, 0xff,
        ])?;
    assert!(matches!(
        LinkFrame::from_wire(&corrupted_frame),
        Err(Error::InvalidMessage(reason)) if reason.contains("failed LZ4 decompression")
    ));

    Ok(())
}

/// Law (Sign-then-Compress, #1280): hop-by-hop delegation slot re-encoding (`Inline` <-> `Referenced`)
/// on compressed `DhtControl` and `Storage` frames preserves canonical `Transaction` and
/// `MessagePayload` signatures.
#[test]
fn test_compressed_payload_preserves_canonical_signatures_across_slot_encodings() -> Result<()> {
    let origin_session = DelegateeKey::new_with_seckey(&SecretKey::random())?;
    let hop_session = DelegateeKey::new_with_seckey(&SecretKey::random())?;
    let destination: Did = SecretKey::random().address().into();
    let tx = Transaction::new(
        destination,
        uuid::Uuid::new_v4(),
        42,
        None,
        Message::ConnectNodeSend(crate::message::ConnectNodeSend::initial_offer(
            Bytes::from("v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n".repeat(8)),
            crate::message::DhtProtocolMode::new(TEST_NETWORK_ID, 3, 4),
            crate::dht::RelayCustody::Holds,
        )),
        MessageSigner::new(&origin_session, TEST_NETWORK_ID),
    )?;
    let relay = MessageRelay::new(NextHop::toward(destination), destination, HopBudget::MAX);
    let payload =
        MessagePayload::new(tx, MessageSigner::new(&hop_session, TEST_NETWORK_ID), relay)?;

    for origin_enc in [SlotEncoding::Inline, SlotEncoding::Referenced] {
        for hop_enc in [SlotEncoding::Inline, SlotEncoding::Referenced] {
            let encoding = PacketSlots::Forwarded {
                origin: origin_enc,
                hop: hop_enc,
            };
            let wire = WirePayload::encoded(&payload, encoding)?.to_wire()?;
            assert_eq!(
                wire[8], 2,
                "ConnectNodeSend with repeated SDP lines must compress"
            );
            assert!(wire.len() < payload.wire_size()?);
            let (LinkFrame::Payload(decoded), uncompressed_len) =
                LinkFrame::from_wire_with_uncompressed_len(&wire)?
            else {
                panic!("expected payload frame");
            };
            assert_eq!(
                uncompressed_len,
                WirePayload::encoded(&payload, encoding)?.wire_size()?
            );
            let resolved = decoded.resolve(|slot| match slot {
                DelegationRef::Inline(d) => Ok::<_, Error>(d.into_owned()),
                DelegationRef::Digest(digest) => {
                    if digest == origin_session.delegation().digest()? {
                        Ok(origin_session.delegation())
                    } else {
                        Ok(hop_session.delegation())
                    }
                }
            })?;
            assert_eq!(resolved, payload);
            assert!(resolved.verify_transaction_and_payload(TEST_NETWORK_ID));
        }
    }
    Ok(())
}

/// Witness for #1282 & #1291:
/// - `PublicKey<33>` and `PublicKey<48>` encode to exact 33 and 48 raw bytes in `rings_codec`
///   (`postcard`) while preserving Base58-check strings in `serde_json`.
/// - Transport-agnostic `WIRE_COMPRESSION_DICT` shrinks a single-message `ConnectNodeSend` frame
///   carrying Rings protocol / endpoint tokens further than dictionary-free LZ4.
#[test]
fn test_wire_compression_dict_and_binary_pubkey_encoding_shrink_control_frames() -> Result<()> {
    use crate::ecc::PublicKey;

    let pk33 = SecretKey::random().pubkey();
    let pk33_wire = rings_codec::serialize(&pk33).map_err(Error::CodecSerialize)?;
    assert_eq!(pk33_wire.len(), 33);
    assert_eq!(
        rings_codec::deserialize::<PublicKey<33>>(&pk33_wire).map_err(Error::CodecDeserialize)?,
        pk33
    );
    let pk33_json = serde_json::to_string(&pk33).map_err(Error::Serialize)?;
    assert!(pk33_json.len() > 40);
    assert_eq!(
        serde_json::from_str::<PublicKey<33>>(&pk33_json).map_err(Error::Deserialize)?,
        pk33
    );

    let pk48 = PublicKey([0x5a; 48]);
    let pk48_wire = rings_codec::serialize(&pk48).map_err(Error::CodecSerialize)?;
    assert_eq!(pk48_wire.len(), 48);
    assert_eq!(
        rings_codec::deserialize::<PublicKey<48>>(&pk48_wire).map_err(Error::CodecDeserialize)?,
        pk48
    );

    let sdp = Bytes::from_static(
        concat!(
            "v=0\r\no=- 8473928174 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n",
            "a=group:BUNDLE 0\r\na=msid-semantic: WMS\r\n",
            "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\n",
            "a=ice-ufrag:abcd\r\na=ice-pwd:abcdefghijklmnopqrstuvwx\r\n",
            "a=ice-options:trickle\r\n",
            "a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n",
            "a=setup:actpass\r\na=mid:0\r\na=sctp-port:5000\r\na=max-message-size:65536\r\n",
            "a=candidate:1 1 udp 2130706431 192.0.2.10 54321 typ host generation 0\r\n",
        )
        .as_bytes(),
    );
    let next_hop: Did = SecretKey::random().address().into();
    let payload = new_payload(
        Message::ConnectNodeSend(crate::message::ConnectNodeSend::initial_offer(
            sdp,
            crate::message::DhtProtocolMode::new(TEST_NETWORK_ID, 3, 4),
            crate::dht::RelayCustody::Holds,
        )),
        next_hop,
    );
    let raw_body =
        rings_codec::serialize(&WirePayload::inline(&payload)).map_err(Error::CodecSerialize)?;
    let without_dict = lz4_flex::block::compress(&raw_body);
    let with_dict = lz4_flex::block::compress_with_dict(&raw_body, super::WIRE_COMPRESSION_DICT);
    assert!(
        with_dict.len() < without_dict.len(),
        "static protocol dictionary must compress a single SDP frame more than dictionary-free LZ4 ({} >= {})",
        with_dict.len(),
        without_dict.len()
    );
    let wire = payload.to_wire()?;
    assert_eq!(MessagePayload::from_wire(&wire)?, payload);
    Ok(())
}

/// Regression test for #1343: forwarding a `StorageRoute` payload (`SyncEntriesWithSuccessor`)
/// with an explicit topology-proved `next_hop` must keep `next_hop` even when `destination` is
/// directly connected, whereas non-`StorageRoute` payloads still take the direct shortcut.
#[cfg_attr(
    all(feature = "wasm", target_family = "wasm"),
    wasm_bindgen_test::wasm_bindgen_test
)]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), tokio::test)]
async fn test_forward_payload_preserves_storage_route_next_hop_when_destination_connected(
) -> Result<()> {
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    use async_trait::async_trait;

    use crate::dht::Did;
    use crate::dht::PeerRing;
    use crate::dht::StorageSyncDestination;
    use crate::dht::StorageSyncPurpose;
    use crate::message::FindSuccessorReportHandler;
    use crate::message::FindSuccessorSend;
    use crate::message::FindSuccessorThen;
    use crate::message::SyncEntriesWithSuccessor;
    use crate::storage::MemStorage;

    struct RecordingForwardSender {
        dht: Arc<PeerRing>,
        signer_key: DelegateeKey,
        connected: Vec<Did>,
        next_seq: AtomicU64,
        sent: std::sync::Mutex<Vec<(Did, MessagePayload)>>,
    }

    #[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
    #[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
    impl PayloadSender for RecordingForwardSender {
        fn message_signer(&self) -> MessageSigner<DelegateeKey> {
            MessageSigner::new(self.signer_key.clone(), TEST_NETWORK_ID)
        }

        fn dht(&self) -> Arc<PeerRing> {
            Arc::clone(&self.dht)
        }

        fn is_connected(&self, did: Did) -> bool {
            self.connected.contains(&did)
        }

        async fn reserve_transaction_sequences(
            &self,
            _destination: Did,
            _class: MessageCategory,
            count: NonZeroU64,
        ) -> Result<std::ops::RangeInclusive<u64>> {
            let start = self.next_seq.fetch_add(count.get(), Ordering::Relaxed);
            Ok(start..=(start + count.get() - 1))
        }

        async fn do_send_payload(&self, did: Did, payload: MessagePayload) -> Result<()> {
            self.sent
                .lock()
                .map_err(|_| Error::LockPoisoned)?
                .push((did, payload));
            Ok(())
        }
    }

    let origin_key = DelegateeKey::new_with_seckey(&SecretKey::random())?;
    let forwarder_key = DelegateeKey::new_with_seckey(&SecretKey::random())?;
    let forwarder_did = forwarder_key.delegator_did();
    let explicit_hop: Did = SecretKey::random().address().into();
    let destination: Did = SecretKey::random().address().into();

    let dht = Arc::new(PeerRing::new_with_storage(
        forwarder_did,
        3,
        Box::new(MemStorage::new()),
    ));
    let sender = RecordingForwardSender {
        dht,
        signer_key: forwarder_key,
        connected: vec![explicit_hop, destination],
        next_seq: AtomicU64::new(1),
        sent: std::sync::Mutex::new(Vec::new()),
    };

    let sync_payload = MessagePayload::new_send(
        Message::SyncEntriesWithSuccessor(SyncEntriesWithSuccessor {
            purpose: StorageSyncPurpose::AdditiveRepair,
            destination: StorageSyncDestination::PhysicalOwner(destination),
            data: Vec::new(),
        }),
        MessageSigner::new(&origin_key, TEST_NETWORK_ID),
        forwarder_did,
        destination,
    )?;
    sender
        .forward_payload(&sync_payload, Some(explicit_hop))
        .await?;

    let lookup_payload = MessagePayload::new_send(
        Message::FindSuccessorSend(FindSuccessorSend {
            did: destination,
            strict: false,
            then: FindSuccessorThen::Report(FindSuccessorReportHandler::None),
        }),
        MessageSigner::new(&origin_key, TEST_NETWORK_ID),
        forwarder_did,
        destination,
    )?;
    sender
        .forward_payload(&lookup_payload, Some(explicit_hop))
        .await?;

    let sent = sender.sent.lock().map_err(|_| Error::LockPoisoned)?;
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent[0].0, explicit_hop,
        "StorageRoute payload must keep topology-proved next_hop even if destination is connected"
    );
    assert_eq!(sent[0].1.relay.next_hop, explicit_hop);
    assert_eq!(
        sent[1].0, destination,
        "non-StorageRoute payload may still take the direct link shortcut to destination"
    );
    assert_eq!(sent[1].1.relay.next_hop, destination);
    Ok(())
}

/// Witness for #1369 (`PacketRoute` canonical factoring and zero self-relay signatures):
/// 1. 1-hop direct message (`next_hop == destination`, `forwarder == None`) encodes as
///    `PacketRoute::Direct` (0 carrier fields, 0 hop signature) and round-trips identically.
/// 2. Multi-hop Hop 0 message (`next_hop != destination`, `forwarder == None`) encodes as
///    `PacketRoute::OriginRouted` (0 hop signature) and round-trips identically.
/// 3. Non-canonical `OriginRouted` with `Direct`-default carrier and non-canonical `Forwarded`
///    repeating the origin delegation (both inline and mixed digest/inline) are rejected.
#[test]
fn test_packet_route_direct_origin_routed_and_canonical_rejection() -> Result<()> {
    let origin_key = DelegateeKey::new_with_seckey(&SecretKey::random())?;
    let relay_key = DelegateeKey::new_with_seckey(&SecretKey::random())?;
    let relay_did = relay_key.delegator_did();
    let destination: Did = SecretKey::random().address().into();
    let body = Message::custom(&[0xa5; 64])?;

    let direct = MessagePayload::new_send_with_sequence(
        body.clone(),
        MessageSigner::new(&origin_key, TEST_NETWORK_ID),
        NextHop::toward(destination),
        destination,
        1,
        None,
    )?;
    assert!(direct.forwarder.is_none());
    let direct_wire = direct.to_wire()?;
    assert_eq!(MessagePayload::from_wire(&direct_wire)?, direct);
    assert!(direct.verify_transaction_and_payload(TEST_NETWORK_ID));

    let hop0 = MessagePayload::new_send_with_sequence(
        body,
        MessageSigner::new(&origin_key, TEST_NETWORK_ID),
        NextHop::toward(relay_did),
        destination,
        2,
        None,
    )?;
    assert!(hop0.forwarder.is_none());
    let hop0_wire = hop0.to_wire()?;
    assert_eq!(MessagePayload::from_wire(&hop0_wire)?, hop0);
    assert!(
        direct_wire.len() + 20 < hop0_wire.len(),
        "Direct route must omit intermediate_next_hop + hop_budget + stage + path ({} vs {})",
        direct_wire.len(),
        hop0_wire.len()
    );

    let forwarded_carrier = hop0
        .relay
        .forward(relay_did, NextHop::toward(destination))?;
    let forwarded = MessagePayload::new(
        hop0.transaction.clone(),
        MessageSigner::new(&relay_key, TEST_NETWORK_ID),
        forwarded_carrier,
    )?;
    assert!(forwarded.forwarder.is_some());
    let forwarded_wire = forwarded.to_wire()?;
    assert!(
        direct_wire.len() + 180 < forwarded_wire.len(),
        "Direct inline frame must omit second delegation and hop signature ({} vs {})",
        direct_wire.len(),
        forwarded_wire.len()
    );

    // Non-canonical Forwarded repeating origin delegation inline is rejected at decode.
    let mut self_relayed = forwarded.clone();
    self_relayed.forwarder = Some(direct.transaction.verification.clone());
    let forged_inline_self_relay = WirePayload::inline(&self_relayed).to_wire()?;
    assert!(matches!(
        MessagePayload::from_wire(&forged_inline_self_relay),
        Err(Error::InvalidMessage(reason)) if reason.contains("non-canonical Forwarded")
    ));

    // Non-canonical OriginRouted carrying Direct-default carrier: flip `Direct` tag (0) -> `OriginRouted` (1)
    // with `(None, None, HopBudget::MAX, RouteStage::TOWARD, None)` appended.
    let mut direct_body =
        rings_codec::serialize(&WirePayload::inline(&direct)).map_err(Error::CodecSerialize)?;
    // Last byte of `WirePayload` for `PacketRoute::Direct` is variant index `0`.
    assert_eq!(direct_body.pop(), Some(0));
    direct_body.extend_from_slice(&[
        1, // PacketRoute::OriginRouted
        0, // redirected_destination: None
        0, // intermediate_next_hop: None
        crate::consts::MAX_RELAY_HOPS,
    ]);
    direct_body.extend_from_slice(
        &rings_codec::serialize(&RouteStage::TOWARD).map_err(Error::CodecSerialize)?,
    );
    direct_body.push(0); // path: None
    let forged_origin_routed =
        super::frame::frame_bytes(super::frame::FrameKind::Payload, &direct_body)?;
    assert!(matches!(
        MessagePayload::from_wire(&forged_origin_routed),
        Err(Error::InvalidMessage(reason)) if reason.contains("non-canonical OriginRouted")
    ));

    Ok(())
}
