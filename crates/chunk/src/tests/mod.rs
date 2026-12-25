use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use bytes::Bytes;
use rings_identity::utils::get_epoch_ms;
use uuid::Uuid;

use super::*;
use crate::consts::DEFAULT_TTL_MS;
use crate::consts::MAX_TTL_MS;
use crate::consts::TS_OFFSET_TOLERANCE_MS;

fn chunks_of(data: &Bytes, mtu: usize) -> Vec<Chunk> {
    Chunk::stream(data.clone(), mtu).collect()
}

/// Tiny limits so the admission rule can be exercised without giant synthetic payloads.
fn small_limits() -> ReassemblyLimits {
    ReassemblyLimits {
        max_pending_messages: 4,
        max_chunk_data_len: 16,
        max_message_bytes: 100,
        max_chunks_per_message: 64,
        max_completed_ids: 8,
        ..ReassemblyLimits::production()
    }
}

mod adversarial;
mod basic;
mod rate_floor;
