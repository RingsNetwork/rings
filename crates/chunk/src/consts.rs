//! Framing and TTL constants for whole-message chunking and reassembly.

pub use rings_identity::consts::DEFAULT_TTL_MS;
pub use rings_identity::consts::MAX_TTL_MS;
pub use rings_identity::consts::TS_OFFSET_TOLERANCE_MS;

/// Ceiling on one logical message, 60 MB.
pub const TRANSPORT_MAX_SIZE: usize = 60_000_000;

/// Bytes reserved, per chunk, for the `FrameKind::Fragment` link frame header and Postcard
/// `Chunk` metadata around each fragment's payload slice (#1368).
pub const MAX_CHUNK_ENVELOPE_OVERHEAD: usize = 55;

/// Smallest per-chunk data payload produced by [`crate::WireReserves::plan`].
pub const MIN_CHUNK_DATA: usize = 1024;

/// AEAD overhead bytes added to each encrypted link frame (`10`-byte header + `16`-byte Poly1305 tag).
pub const LINK_AEAD_OVERHEAD: usize = 26;
