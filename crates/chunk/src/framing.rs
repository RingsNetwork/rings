use bytes::Bytes;
use rings_identity::utils::get_epoch_ms;
use rings_transport::core::frame::encode_frame_bytes;
use rings_transport::core::frame::split_protocol_frame;
use rings_transport::core::frame::FrameKind;
use serde::Deserialize;
use serde::Serialize;

use crate::consts::DEFAULT_TTL_MS;
use crate::consts::LINK_AEAD_OVERHEAD;
use crate::consts::MAX_CHUNK_ENVELOPE_OVERHEAD;
use crate::consts::MIN_CHUNK_DATA;
use crate::error::Error;
use crate::error::Result;

/// One chunk of a chunked message, as it travels on the wire as [`FrameKind::Fragment`].
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Chunk {
    /// `[position, total]` - this chunk's index and the number of chunks in the message.
    pub chunk: [u32; 2],
    /// chunk payload bytes
    pub data: Bytes,
    /// meta data of chunk
    pub meta: ChunkMeta,
}

impl Chunk {
    /// The chunks of one message, sender side: `bytes` cut into pieces of at most `chunk_size`
    /// data bytes, tagged `[i, total]` and sharing one [`ChunkMeta`].
    ///
    /// ```text
    ///   stream(bytes, k) = [Chunk{ chunk=[i, n], data=bytes[ik .. min((i+1)k, |bytes|)] } | i in 0..n]
    ///   where n = ceil(|bytes| / k)
    /// ```
    ///
    /// The chunks are yielded lazily and each `data` is a zero-copy [`Bytes::slice`] of the
    /// input, so a sender frames and flushes one chunk at a time with bounded memory. `chunk_size`
    /// comes from the connection's negotiated `max_message_size` minus the envelope reserve
    /// ([`WireReserves::plan`] never yields an unusable size); it is clamped to at least 1 only so
    /// a degenerate value still terminates. Empty input yields no chunks. Reassembly is the
    /// receiver's job: see [`super::MessageReassembler`].
    pub fn stream(bytes: Bytes, chunk_size: usize) -> impl Iterator<Item = Chunk> {
        Self::stream_at(bytes, chunk_size, get_epoch_ms())
    }

    /// [`Self::stream`] stamped with the caller's epoch timestamp `now_ms`.
    pub fn stream_at(bytes: Bytes, chunk_size: usize, now_ms: u128) -> impl Iterator<Item = Chunk> {
        Self::stream_with_id_at(
            bytes,
            chunk_size,
            rings_identity::utils::SharedRng::system().next_uuid(),
            now_ms,
        )
    }

    /// [`Self::stream_at`] stamped with a caller-supplied correlation `id` (e.g. `tx_id`).
    pub fn stream_with_id_at(
        bytes: Bytes,
        chunk_size: usize,
        id: uuid::Uuid,
        now_ms: u128,
    ) -> impl Iterator<Item = Chunk> {
        let chunk_size = chunk_size.max(1);
        let total = u32::try_from(bytes.len().div_ceil(chunk_size)).unwrap_or(u32::MAX);
        let meta = ChunkMeta::with_id_at(id, now_ms);
        (0..total).map(move |i| {
            let start = usize::try_from(i)
                .unwrap_or(usize::MAX)
                .saturating_mul(chunk_size);
            let end = start.saturating_add(chunk_size).min(bytes.len());
            Chunk {
                meta,
                chunk: [i, total],
                data: bytes.slice(start..end),
            }
        })
    }

    /// Serialize chunk to its canonical [`FrameKind::Fragment`] wire frame.
    pub fn to_wire(&self) -> Result<Bytes> {
        let body = rings_codec::serialize(self).map_err(Error::CodecSerialize)?;
        encode_frame_bytes(FrameKind::Fragment, &body).ok_or(Error::MessageSizeOverflow)
    }

    /// Deserialize chunk from its canonical [`FrameKind::Fragment`] wire frame.
    pub fn from_wire(data: &[u8]) -> Result<Self> {
        let (kind, body) = split_protocol_frame(data).map_err(Error::from)?;
        if kind != FrameKind::Fragment {
            return Err(Error::InvalidChunkMessage);
        }
        rings_codec::deserialize(body).map_err(Error::CodecDeserialize)
    }
}

/// Meta data of a chunk
#[derive(Debug, Copy, Clone, Deserialize, Serialize)]
pub struct ChunkMeta {
    /// uuid of msg
    pub id: uuid::Uuid,
    /// Created time in Unix epoch milliseconds.
    pub ts_ms: u64,
    /// Time to live
    pub ttl_ms: u64,
}

impl ChunkMeta {
    /// Construct chunk metadata stamped at `ts_ms`.
    pub fn new_at(ts_ms: u128) -> Self {
        Self::with_id_at(
            rings_identity::utils::SharedRng::system().next_uuid(),
            ts_ms,
        )
    }

    /// Construct chunk metadata with an explicit `id` stamped at `ts_ms`.
    pub fn with_id_at(id: uuid::Uuid, ts_ms: u128) -> Self {
        Self {
            id,
            ts_ms: u64::try_from(ts_ms).unwrap_or(u64::MAX),
            ttl_ms: DEFAULT_TTL_MS,
        }
    }
}

impl Default for ChunkMeta {
    fn default() -> Self {
        Self::new_at(get_epoch_ms())
    }
}

/// How one payload should be framed for a size-limited connection: sent whole, or split.
///
/// This is the *decision* only - a value, with no I/O - so the sender's effectful path
/// (`do_send_payload`) is a thin shell that matches on it. Separating the rule from the act keeps
/// the rule exhaustively testable in isolation (functional core / imperative shell).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    /// The payload is within the connection's limit; send it as a single message, unchanged.
    Whole,
    /// The payload exceeds the limit; split it into [`Chunk`]s of at most `chunk_size` data bytes
    /// each (via [`Chunk::stream`]), each then re-wrapped in its own envelope.
    Chunked {
        /// Maximum data bytes per chunk.
        chunk_size: usize,
    },
}

/// The bytes the transport adds around a payload on the wire, per framing path. Bundled as a named
/// value so the framing rule reads `reserves.plan(len, limit)` instead of a row of positional
/// `usize`s, and so the production reserves live in exactly one place ([`WireReserves::PRODUCTION`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireReserves {
    /// Bytes added around a *whole* payload - the outer custom frame (`custom_frame_wire`).
    pub whole: usize,
    /// Bytes added around *each chunk's* data - its `MessagePayload` envelope **and** the outer
    /// custom frame (`custom_frame_wire`).
    pub chunk: usize,
    /// Smallest per-chunk data payload worth producing; a limit that cannot fit `chunk +
    /// min_chunk_data` is rejected rather than fragmented into near-empty chunks.
    pub min_chunk_data: usize,
}

impl WireReserves {
    /// The reserves used in production on keyed (`FrameKind::Encrypted`) links, accounting for the
    /// `26`-byte `LINK_AEAD_OVERHEAD` added around every sealed link frame.
    pub const PRODUCTION: Self = Self {
        whole: LINK_AEAD_OVERHEAD,
        chunk: MAX_CHUNK_ENVELOPE_OVERHEAD + LINK_AEAD_OVERHEAD,
        min_chunk_data: MIN_CHUNK_DATA,
    };

    /// Reserves for unkeyed 0/1-step or synthetic unit-test links (`0` outer transport overhead).
    pub const UNKEYED: Self = Self {
        whole: 0,
        chunk: MAX_CHUNK_ENVELOPE_OVERHEAD,
        min_chunk_data: MIN_CHUNK_DATA,
    };

    /// Frame a `payload_len`-byte payload for a connection whose negotiated per-message limit is
    /// `max_message_size`. The decision is taken against the *wire* bytes (payload + reserves), not
    /// the bare payload, and is a pure total function:
    ///
    /// ```text
    ///   plan : (len, limit) -> Whole                   if len + whole <= limit
    ///                       -> Chunked(limit - chunk)  if limit >= chunk + min_chunk_data
    ///                       -> None                    otherwise
    /// ```
    ///
    /// `None` means the peer's limit is too small for even one useful chunk - a failure the caller
    /// surfaces, never a flood of 1-byte chunks. When `Chunked { chunk_size }` is returned,
    /// `min_chunk_data <= chunk_size` and `chunk_size + chunk <= limit`, so every wrapped chunk fits
    /// and a payload yields at most `ceil(len / min_chunk_data)` chunks. Every sum is `checked`, so
    /// the function is total over all `usize` inputs (no overflow/underflow).
    pub fn plan(&self, payload_len: usize, max_message_size: usize) -> Option<Framing> {
        let whole_fits = payload_len
            .checked_add(self.whole)
            .is_some_and(|wire| wire <= max_message_size);
        if whole_fits {
            return Some(Framing::Whole);
        }
        let min_viable = self.chunk.checked_add(self.min_chunk_data)?;
        (max_message_size >= min_viable).then(|| Framing::Chunked {
            chunk_size: max_message_size - self.chunk,
        })
    }
}
