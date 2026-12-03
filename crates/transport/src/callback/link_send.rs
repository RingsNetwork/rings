//! The send half of credit flow control: the one place where a backend's sends meet credit.
//!
//! A backend provides only its raw send of a wire frame ([`FrameSink`]); every frame it sends
//! passes through here or through the credit pump, so no backend holds any of the credit law:
//!
//! ```text
//!   send_message_with_permit(payload) ─▶ send_custom ─open─▶ credit ─▶ send_frame(Custom)
//!   credit pump ─next_signal─────────────▶ send_signal ─open─────────▶ send_frame(Signal)
//! ```
//!
//! The public send API takes a custom payload, so a credit frame leaves this end only from its
//! own pump (see [`OutboundWireFrame`]).

use async_trait::async_trait;
use bytes::Bytes;

use super::InnerTransportCallback;
use crate::core::frame::custom_frame_wire_len;
use crate::core::frame::encode_custom_frame;
use crate::core::pool::ChannelLane;
use crate::core::transport::ConnectionInterface;
use crate::core::transport::OutboundWireFrame;
use crate::core::transport::SendPermit;
use crate::delivery::DeliveryFuture;
use crate::error::Error;
use crate::error::Result;

/// A connection backend's raw send: the half of a connection beneath credit.
///
/// Pre of [`send_frame`](Self::send_frame): the frame's credit, if it needs one, is already
/// held by the caller. The backend meets the contract of
/// [`ConnectionInterface::send_message_with_permit`] for `permit` and nothing more.
#[cfg_attr(target_family = "wasm", async_trait(?Send))]
#[cfg_attr(not(target_family = "wasm"), async_trait)]
pub(crate) trait FrameSink: ConnectionInterface<Error = Error> {
    /// Hand pre-encoded `frame` to the data channel `lane` is pinned to, under `permit`.
    async fn send_frame(
        &self,
        frame: OutboundWireFrame,
        lane: ChannelLane,
        permit: SendPermit,
    ) -> Result<DeliveryFuture>;
}

impl InnerTransportCallback {
    /// Send the custom `payload` through `sink` on `lane`, once the data channels are open,
    /// verifying `wire.len() <= sink.max_message_size()` before reserving one credit of `lane`
    /// (the one `permit` carries, or else one reserved now).
    ///
    /// Canonical protocol frames (`tag in 0..=3`) pass through verbatim with zero allocation or
    /// copy. The credit is held until the send is decided and then settled by its outcome (see
    /// [`LaneCreditReservation`](super::link_credit::LaneCreditReservation)).
    pub(crate) async fn send_custom<S>(
        &self,
        sink: &S,
        payload: Bytes,
        lane: ChannelLane,
        mut permit: SendPermit,
    ) -> Result<DeliveryFuture>
    where
        S: FrameSink + ?Sized,
    {
        sink.wait_for_channel_open().await?;
        let max = sink.max_message_size();
        let size = custom_frame_wire_len(&payload).ok_or(Error::SendByteCountOverflow)?;
        if size > max {
            return Err(Error::FrameTooLarge { size, max });
        }
        let wire = encode_custom_frame(payload).ok_or(Error::SendByteCountOverflow)?;
        let _credit = self.credit_for_custom_send(lane, &mut permit).await?;
        sink.send_frame(OutboundWireFrame::Custom(wire), lane, permit)
            .await
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use crate::core::frame::custom_frame_wire_len;
    use crate::core::frame::encode_custom_frame;
    use crate::core::frame::encode_frame_bytes;
    use crate::core::frame::FrameKind;

    #[test]
    fn test_custom_frame_wire_len_matches_encoded_wire_len() {
        for payload_len in [0_usize, 1, 127, 128, 255, 16_383, 16_384, 65_536] {
            let raw_payload = Bytes::from(vec![0xAB; payload_len]);
            let encoded_raw = encode_custom_frame(raw_payload.clone()).unwrap();
            assert_eq!(
                custom_frame_wire_len(&raw_payload),
                Some(encoded_raw.len()),
                "raw mismatch at payload_len={payload_len}"
            );

            let canonical = encode_frame_bytes(FrameKind::Payload, &raw_payload).unwrap();
            let ptr_before = canonical.as_ptr();
            let encoded_canonical = encode_custom_frame(canonical.clone()).unwrap();
            assert_eq!(
                custom_frame_wire_len(&canonical),
                Some(canonical.len()),
                "canonical frame must add zero overhead at payload_len={payload_len}"
            );
            assert_eq!(encoded_canonical.as_ptr(), ptr_before);
        }
    }
}
