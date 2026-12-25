#![deny(missing_docs)]
#![deny(clippy::missing_docs_in_private_items)]
#![cfg_attr(
    test,
    allow(
        clippy::allow_attributes,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::missing_docs_in_private_items,
        clippy::panic,
        clippy::unwrap_used
    )
)]
//! Message framing / chunking. A message larger than the connection's negotiated
//! `max_message_size` is split into MTU-sized [`Chunk`]s on the sender and reassembled on the
//! receiver.
//!
//! NOTE: this is **whole-message** buffering, not MSRP-style (RFC 4975) streaming. There is no
//! incremental delivery: the receiver yields a payload only once *every* chunk has arrived (or
//! drops it on TTL). The outbound scheduler keeps each message class FIFO, so two chunked messages
//! in the same class do not interleave; a higher-priority class may run between chunks while a
//! delivery is pending. The "split into ordered, id-tagged pieces and reassemble" idea is borrowed
//! from MSRP chunking; MSRP interruption semantics are not implemented.
//!
//! Two halves, deliberately separated:
//!
//! - **Send** - [`Chunk::stream`] turns a [`bytes::Bytes`] into ordered [`Chunk`]s, where
//!   `chunk_size` comes from the connection's negotiated `max_message_size`. The chunks are
//!   yielded lazily as zero-copy slices so one chunk is held in flight at a time.
//! - **Receive** - [`MessageReassembler`] collects incoming [`Chunk`]s keyed by message id and
//!   yields the original payload once every position has arrived.
//!
//! The receiver is robust to the realities of a multi-hop / DHT overlay: out-of-order positions
//! after the first chunk,
//! **duplicates / retransmits** (first write per position wins), and partial messages (evicted
//! by TTL, or once they fall below the rate floor over the credit-time their sender held unused
//! credit for). It is also bounded against a hostile peer: a message is opened only by its first
//! chunk, which the receiver charges once for the whole message on its mailbox ledger, and no
//! later chunk may outgrow that charge (load-bounds paper, Law 4, #932); per-chunk and per-message
//! byte caps, a slot cap, an id-count cap, and up-front rejection of already-expired chunks are
//! validity bounds. No single id and no peer-supplied `total` can drive memory past the charge.
//! See [`MessageReassembler`].
//!
//! ```text
//!   send    : Bytes -> [Chunk{ chunk=[i, n], data=data_i, meta } | i in 0..n]
//!   receive : a message id is complete iff received positions = 0..total (all n of them);
//!             then payload = concat(data_i for i in 0..total)
//! ```

pub mod consts;
pub mod error;
/// Chunk framing, splitting, and wire reserve definitions.
mod framing;
/// Reassembly byte, slot, and message-id limits.
mod limits;
mod progress;
/// Bounded message reassembler and reassembly outcomes.
mod reassembly;

pub use error::Error;
pub use error::Result;
pub use framing::Chunk;
pub use framing::ChunkMeta;
pub use framing::Framing;
pub use framing::WireReserves;
pub use limits::ReassemblyLimits;
pub use reassembly::MessageReassembler;
pub use reassembly::ReassemblyOutcome;
pub use reassembly::ReassemblyRejection;

#[cfg(test)]
mod tests;
