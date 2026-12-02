//! Wire sentinel framing for [`EntryCrdt`] metadata and packed author-proof chunks.
//!
//! `co_dots`, `co_registers`, and `proofs` are packed into the `dots` sequence on the wire and on
//! disk so the 3-field `EntryCrdt` layout remains compatible with persisted `FileStorage` records,
//! while enforcing hard structural cardinality bounds during decoding.

use serde::Deserialize;
use serde::Serialize;

use super::super::provenance::decode_proof_bundle;
use super::super::provenance::encode_proof_bundle_bounded;
use super::super::provenance::SignedDataMutation;
use super::EntryCrdt;
use super::EntryDot;
use super::EntryTombstone;
use super::EntryVersion;
use crate::consts::ENTRY_CO_DOTS_MAX_LEN;
use crate::consts::ENTRY_CO_REGISTERS_MAX_LEN;
use crate::consts::ENTRY_DATA_MAX_LEN;
use crate::consts::MAX_PROOF_BUNDLE_BYTES;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;

/// Sentinel logical timestamp marking packed wire metadata dots.
const SENTINEL_TIME_MS: u128 = u64::MAX as u128;
/// Sentinel counter identifying a packed co-author add-dot marker.
const CO_DOT_SENTINEL_COUNTER: u32 = u32::MAX;
/// Sentinel counter identifying a packed co-author reset-floor marker.
const CO_REGISTER_SENTINEL_COUNTER: u32 = u32::MAX - 1;
/// Sentinel counter identifying the start of a packed author-proof bundle.
pub(in crate::dht::entry) const PROOF_CHUNK_SENTINEL_COUNTER: u32 = u32::MAX - 2;
/// Number of raw proof-bundle bytes packed into one [`EntryDot`] chunk.
const DOT_CHUNK_BYTES: usize = 52;

/// Return whether `version` is a reserved wire sentinel with counter `sentinel_counter`.
fn is_sentinel_version(version: EntryVersion, sentinel_counter: u32) -> bool {
    (version.logical_time_ms == SENTINEL_TIME_MS || version.logical_time_ms == u128::MAX)
        && version.counter == sentinel_counter
        && version.actor.is_default()
        && version.operation.is_default()
}

/// Construct the wire sentinel version preceding a packed co-author dot.
fn co_dot_sentinel_version() -> EntryVersion {
    EntryVersion {
        logical_time_ms: SENTINEL_TIME_MS,
        counter: CO_DOT_SENTINEL_COUNTER,
        actor: Did::default(),
        operation: Did::default(),
    }
}

/// Construct the wire sentinel version preceding a packed co-author reset floor.
fn co_register_sentinel_version() -> EntryVersion {
    EntryVersion {
        logical_time_ms: SENTINEL_TIME_MS,
        counter: CO_REGISTER_SENTINEL_COUNTER,
        actor: Did::default(),
        operation: Did::default(),
    }
}

/// Construct the wire sentinel version introducing a packed author-proof bundle.
fn data_proof_sentinel_version() -> EntryVersion {
    EntryVersion {
        logical_time_ms: SENTINEL_TIME_MS,
        counter: PROOF_CHUNK_SENTINEL_COUNTER,
        actor: Did::default(),
        operation: Did::default(),
    }
}

/// Pack up to [`DOT_CHUNK_BYTES`] bytes of an encoded proof bundle into a deterministic [`EntryDot`].
fn pack_proof_chunk(chunk: &[u8], chunk_index: usize) -> EntryDot {
    let mut buf = [0u8; DOT_CHUNK_BYTES];
    if let Some(prefix) = buf.get_mut(..chunk.len()) {
        prefix.copy_from_slice(chunk);
    }
    let logical_time_ms = u128::from(u64::from_be_bytes(
        buf.get(0..8)
            .and_then(|s| s.try_into().ok())
            .unwrap_or_default(),
    ));
    let counter = u32::from_be_bytes(
        buf.get(8..12)
            .and_then(|s| s.try_into().ok())
            .unwrap_or_default(),
    );
    let actor_bytes: [u8; 20] = buf
        .get(12..32)
        .and_then(|s| s.try_into().ok())
        .unwrap_or_default();
    let op_bytes: [u8; 20] = buf
        .get(32..52)
        .and_then(|s| s.try_into().ok())
        .unwrap_or_default();
    EntryDot {
        version: EntryVersion {
            logical_time_ms,
            counter,
            actor: ethereum_types::H160::from(actor_bytes).into(),
            operation: ethereum_types::H160::from(op_bytes).into(),
        },
        index: u32::try_from(chunk_index).unwrap_or(u32::MAX),
    }
}

/// Unpack one [`DOT_CHUNK_BYTES`]-byte slice from `dot` at `expected_chunk_idx`.
fn unpack_proof_chunk(dot: EntryDot, expected_chunk_idx: usize) -> Result<[u8; DOT_CHUNK_BYTES]> {
    if u32::try_from(expected_chunk_idx).ok() != Some(dot.index) {
        return Err(Error::DataEntryWriteUnauthorized);
    }
    let low_time = u64::try_from(dot.version.logical_time_ms)
        .map_err(|_| Error::DataEntryWriteUnauthorized)?;
    let mut buf = [0u8; DOT_CHUNK_BYTES];
    if let Some(slice) = buf.get_mut(0..8) {
        slice.copy_from_slice(&low_time.to_be_bytes());
    }
    if let Some(slice) = buf.get_mut(8..12) {
        slice.copy_from_slice(&dot.version.counter.to_be_bytes());
    }
    if let Some(slice) = buf.get_mut(12..32) {
        slice.copy_from_slice(dot.version.actor.as_bytes());
    }
    if let Some(slice) = buf.get_mut(32..52) {
        slice.copy_from_slice(dot.version.operation.as_bytes());
    }
    Ok(buf)
}

/// Three-field on-wire and on-disk representation of [`EntryCrdt`].
#[derive(Serialize, Deserialize)]
#[serde(rename = "EntryCrdt")]
pub(super) struct WireEntryCrdt {
    /// Optional greatest LWW reset floor.
    register: Option<EntryVersion>,
    /// Packed primary dots, co-dot sentinels, co-register sentinels, and proof-bundle chunks.
    dots: Vec<EntryDot>,
    /// Covering removes.
    tombstones: Vec<EntryTombstone>,
}

impl From<EntryCrdt> for WireEntryCrdt {
    fn from(crdt: EntryCrdt) -> Self {
        let co_dot_sentinel = co_dot_sentinel_version();
        let co_reg_sentinel = co_register_sentinel_version();
        let proof_sentinel = data_proof_sentinel_version();
        let mut dots = Vec::with_capacity(
            crdt.dots
                .len()
                .saturating_add(crdt.co_dots.len().saturating_mul(2))
                .saturating_add(crdt.co_registers.len().saturating_mul(2)),
        );
        dots.extend(crdt.dots);
        dots.extend(crdt.co_dots.into_iter().flat_map(|(elem_idx, dot)| {
            [
                EntryDot {
                    version: co_dot_sentinel,
                    index: elem_idx,
                },
                dot,
            ]
        }));
        dots.extend(crdt.co_registers.into_iter().flat_map(|version| {
            [
                EntryDot {
                    version: co_reg_sentinel,
                    index: 0,
                },
                EntryDot { version, index: 0 },
            ]
        }));
        if !crdt.proofs.is_empty() {
            if let Some(encoded) = encode_proof_bundle_bounded(&crdt.proofs, MAX_PROOF_BUNDLE_BYTES)
            {
                if let Ok(byte_len) = u32::try_from(encoded.len()) {
                    dots.push(EntryDot {
                        version: proof_sentinel,
                        index: byte_len,
                    });
                    for (chunk_idx, chunk) in encoded.chunks(DOT_CHUNK_BYTES).enumerate() {
                        dots.push(pack_proof_chunk(chunk, chunk_idx));
                    }
                }
            }
        }
        Self {
            register: crdt.register,
            dots,
            tombstones: crdt.tombstones,
        }
    }
}

impl TryFrom<WireEntryCrdt> for EntryCrdt {
    type Error = Error;

    fn try_from(wire: WireEntryCrdt) -> Result<Self> {
        let mut dots = Vec::with_capacity(wire.dots.len().min(ENTRY_DATA_MAX_LEN));
        let mut co_dots = Vec::new();
        let mut co_registers = Vec::new();
        let mut proofs = Vec::new();
        let mut saw_proof_sentinel = false;
        let mut iter = wire.dots.into_iter();
        while let Some(dot) = iter.next() {
            if is_sentinel_version(dot.version, CO_DOT_SENTINEL_COUNTER) {
                if co_dots.len() >= ENTRY_CO_DOTS_MAX_LEN {
                    return Err(Error::DataEntryWriteUnauthorized);
                }
                let co_dot = iter.next().ok_or(Error::DataEntryWriteUnauthorized)?;
                if is_any_sentinel_version(co_dot.version) {
                    return Err(Error::DataEntryWriteUnauthorized);
                }
                co_dots.push((dot.index, co_dot));
            } else if is_sentinel_version(dot.version, CO_REGISTER_SENTINEL_COUNTER) {
                if co_registers.len() >= ENTRY_CO_REGISTERS_MAX_LEN {
                    return Err(Error::DataEntryWriteUnauthorized);
                }
                let reg_dot = iter.next().ok_or(Error::DataEntryWriteUnauthorized)?;
                if is_any_sentinel_version(reg_dot.version) {
                    return Err(Error::DataEntryWriteUnauthorized);
                }
                co_registers.push(reg_dot.version);
            } else if is_sentinel_version(dot.version, PROOF_CHUNK_SENTINEL_COUNTER) {
                if saw_proof_sentinel {
                    return Err(Error::DataEntryWriteUnauthorized);
                }
                saw_proof_sentinel = true;
                let byte_len = dot.index as usize;
                if byte_len == 0 || byte_len > MAX_PROOF_BUNDLE_BYTES {
                    return Err(Error::DataEntryWriteUnauthorized);
                }
                let chunk_count = byte_len.div_ceil(DOT_CHUNK_BYTES);
                if chunk_count > iter.len() {
                    return Err(Error::DataEntryWriteUnauthorized);
                }
                let mut raw = Vec::with_capacity(chunk_count.saturating_mul(DOT_CHUNK_BYTES));
                for chunk_idx in 0..chunk_count {
                    let chunk_dot = iter.next().ok_or(Error::DataEntryWriteUnauthorized)?;
                    raw.extend_from_slice(&unpack_proof_chunk(chunk_dot, chunk_idx)?);
                }
                if raw
                    .get(byte_len..)
                    .is_none_or(|padding| padding.iter().any(|&b| b != 0))
                {
                    return Err(Error::DataEntryWriteUnauthorized);
                }
                raw.truncate(byte_len);
                proofs = decode_proof_bundle(&raw)?;
            } else {
                if dots.len() >= ENTRY_DATA_MAX_LEN {
                    return Err(Error::DataEntryWriteUnauthorized);
                }
                dots.push(dot);
            }
        }
        Ok(Self {
            register: wire.register,
            dots,
            tombstones: wire.tombstones,
            co_dots,
            co_registers,
            proofs,
        })
    }
}

/// Return whether `version` matches any reserved CRDT wire sentinel counter.
fn is_any_sentinel_version(version: EntryVersion) -> bool {
    is_sentinel_version(version, CO_DOT_SENTINEL_COUNTER)
        || is_sentinel_version(version, CO_REGISTER_SENTINEL_COUNTER)
        || is_sentinel_version(version, PROOF_CHUNK_SENTINEL_COUNTER)
}

impl EntryCrdt {
    /// Pack `proofs` into sentinel-prefixed [`EntryDot`] chunks for `RemovalRecord` persistence.
    pub(crate) fn encode_proof_dots(proofs: &[SignedDataMutation]) -> Vec<EntryDot> {
        let mut dots = Vec::new();
        if let Some(encoded) = encode_proof_bundle_bounded(proofs, MAX_PROOF_BUNDLE_BYTES) {
            if let Ok(byte_len) = u32::try_from(encoded.len()) {
                dots.push(EntryDot {
                    version: data_proof_sentinel_version(),
                    index: byte_len,
                });
                for (chunk_idx, chunk) in encoded.chunks(DOT_CHUNK_BYTES).enumerate() {
                    dots.push(pack_proof_chunk(chunk, chunk_idx));
                }
            }
        }
        dots
    }

    /// Unpack sentinel-prefixed [`EntryDot`] chunks stored inside a `RemovalRecord`.
    pub(crate) fn decode_proof_dots(dots: Vec<EntryDot>) -> Vec<SignedDataMutation> {
        if dots.is_empty() {
            return Vec::new();
        }
        let wire = WireEntryCrdt {
            register: None,
            dots,
            tombstones: Vec::new(),
        };
        Self::try_from(wire)
            .map(|crdt| crdt.proofs)
            .unwrap_or_default()
    }
}
