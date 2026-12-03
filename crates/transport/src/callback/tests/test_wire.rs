use bytes::Bytes;

use crate::core::credit::LaneSignal;
use crate::core::frame::decode_transport_frame;
use crate::core::frame::encode_credit_frame;
use crate::core::frame::encode_custom_frame;
use crate::core::frame::encode_frame_bytes;
use crate::core::frame::DecodedTransportFrame;
use crate::core::frame::FrameKind;
use crate::core::frame::InboundFrameError;
use crate::core::frame::PeerWireVersion;
use crate::core::frame::WireVersionMismatch;
use crate::core::frame::WIRE_VERSION;

#[test]
fn test_unified_link_frame_round_trips_custom_protocol_and_credit_variants() {
    let raw_payload = Bytes::from_static(b"payload");
    let raw_wire = encode_custom_frame(raw_payload.clone()).expect("raw custom must encode");
    assert_eq!(
        decode_transport_frame(raw_wire).expect("raw custom must decode"),
        DecodedTransportFrame::Custom(raw_payload)
    );

    for kind in [
        FrameKind::Payload,
        FrameKind::LinkControl,
        FrameKind::CompressedPayload,
    ] {
        let canonical = encode_frame_bytes(kind, b"body").expect("protocol frame must encode");
        let ptr_before = canonical.as_ptr();
        let sent = encode_custom_frame(canonical.clone()).expect("canonical must pass through");
        assert_eq!(
            sent.as_ptr(),
            ptr_before,
            "canonical frame must be zero-copy"
        );
        assert_eq!(
            decode_transport_frame(sent).expect("canonical frame must decode"),
            DecodedTransportFrame::Custom(canonical)
        );
    }

    for signal in [
        LaneSignal::Credit {
            limit: u64::MAX,
            generation: u64::MAX,
        },
        LaneSignal::Shrink {
            limit: 1,
            generation: 2,
        },
        LaneSignal::Returned {
            bound: 3,
            generation: 4,
        },
    ] {
        let wire = encode_credit_frame(&signal).expect("credit signal must encode");
        assert_eq!(
            decode_transport_frame(wire).expect("credit signal must decode"),
            DecodedTransportFrame::Credit(signal)
        );
    }
}

#[test]
fn test_decode_transport_frame_rejects_wrong_wire_version_and_legacy_headers() {
    let mut wrong_version = encode_frame_bytes(FrameKind::Payload, b"body")
        .expect("encode")
        .to_vec();
    let theirs = WIRE_VERSION + 1;
    wrong_version[6..8].copy_from_slice(&theirs.to_be_bytes());
    assert_eq!(
        decode_transport_frame(Bytes::from(wrong_version)),
        Err(InboundFrameError::IncompatibleWireVersion(
            WireVersionMismatch {
                ours: WIRE_VERSION,
                theirs: PeerWireVersion::Versioned(theirs),
            }
        ))
    );

    assert_eq!(
        decode_transport_frame(Bytes::from_static(b"RINGS-PAYLOAD\0legacy")),
        Err(InboundFrameError::IncompatibleWireVersion(
            WireVersionMismatch {
                ours: WIRE_VERSION,
                theirs: PeerWireVersion::BeforeVersioning,
            }
        ))
    );
}
