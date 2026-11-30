//! The frame header: the one part of the wire every version decodes alike (#1104, #1367).
//!
//! Canonical header layout (`MAGIC ‖ wire_version ‖ tag ‖ body`) is shared with `rings-transport`
//! ([`rings_transport::core::frame`]) so protocol frames pass through transport send/receive
//! without outer wrapper serialization or buffer copies.

use bytes::Bytes;
use rings_transport::core::frame::encode_frame_bytes;
use rings_transport::core::frame::split_protocol_frame;
use rings_transport::core::frame::FrameHeaderError;
pub(crate) use rings_transport::core::frame::FrameKind;
pub use rings_transport::core::frame::PeerWireVersion;
pub use rings_transport::core::frame::WireVersionMismatch;
pub(crate) use rings_transport::core::frame::FRAME_HEADER_LEN;
use rings_transport::core::frame::FRAME_MAGIC;
pub use rings_transport::core::frame::WIRE_VERSION;

use crate::error::Error;
use crate::error::Result;

/// Length in bytes of [`WIRE_VERSION`] on the wire.
const WIRE_VERSION_LEN: usize = 2;

impl From<WireVersionMismatch> for Error {
    /// The core's refusal of a peer of another wire version.
    fn from(mismatch: WireVersionMismatch) -> Self {
        Self::IncompatibleWireVersion(mismatch)
    }
}

impl From<FrameHeaderError> for Error {
    /// Map a transport frame-header rejection to the corresponding `rings-core` [`Error`].
    fn from(error: FrameHeaderError) -> Self {
        match error {
            FrameHeaderError::UnmarkedFrame => Self::UnmarkedFrame,
            FrameHeaderError::IncompatibleWireVersion(mismatch) => {
                Self::IncompatibleWireVersion(mismatch)
            }
        }
    }
}

/// Build the canonical frame `MAGIC ‖ WIRE_VERSION ‖ kind ‖ body`, checking length overflow.
pub(crate) fn frame_bytes(kind: FrameKind, body: &[u8]) -> Result<Bytes> {
    encode_frame_bytes(kind, body).ok_or(Error::MessageSizeOverflow)
}

/// Read the header of `bytes` (the frame-header law): the kind and body of a protocol frame of
/// this wire version, and otherwise the refusal.
pub(crate) fn split_frame(bytes: &[u8]) -> Result<(FrameKind, &[u8])> {
    split_protocol_frame(bytes).map_err(Error::from)
}

/// Whether `bytes` (or a leading chunk prefix of `bytes`) can open a
/// [`FrameKind::CompressedPayload`] frame of this wire version.
pub(crate) fn may_start_compressed_payload(bytes: &[u8]) -> bool {
    if bytes.len() < FRAME_HEADER_LEN {
        let mut header_prefix = [0_u8; FRAME_MAGIC.len() + WIRE_VERSION_LEN];
        if let Some(magic) = header_prefix.get_mut(..FRAME_MAGIC.len()) {
            magic.copy_from_slice(FRAME_MAGIC);
        }
        if let Some(version) = header_prefix.get_mut(FRAME_MAGIC.len()..) {
            version.copy_from_slice(&WIRE_VERSION.to_be_bytes());
        }
        let prefix_len = bytes.len().min(header_prefix.len());
        return bytes.get(..prefix_len) == header_prefix.get(..prefix_len);
    }
    matches!(split_frame(bytes), Ok((FrameKind::CompressedPayload, _)))
}
