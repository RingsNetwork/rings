//! Error types for chunk framing and decoding.

use rings_transport::core::frame::FrameHeaderError;
use thiserror::Error;

/// Result alias for `rings-chunk`.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors produced by chunk wire framing and decoding.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum Error {
    /// Postcard serialization failed.
    #[error("Codec serialize error: {0}")]
    CodecSerialize(rings_codec::Error),
    /// Postcard deserialization failed.
    #[error("Codec deserialize error: {0}")]
    CodecDeserialize(rings_codec::Error),
    /// Encoded frame exceeded maximum representable size.
    #[error("Message size overflow")]
    MessageSizeOverflow,
    /// Protocol frame kind was not `FrameKind::Fragment`.
    #[error("Invalid chunk message")]
    InvalidChunkMessage,
    /// Link frame header could not be parsed or had an incompatible wire version.
    #[error(transparent)]
    FrameHeader(#[from] FrameHeaderError),
}
