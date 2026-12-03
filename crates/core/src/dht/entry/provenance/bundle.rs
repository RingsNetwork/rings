//! Merkle tree construction and bounded wire serialization for [`SignedDataMutation`] bundles.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::Deserialize;
use serde::Serialize;

use super::DataMutationClaim;
use super::DataProofKey;
use super::SignedDataMutation;
use crate::consts::ENTRY_DATA_MAX_LEN;
use crate::consts::ENTRY_PROOF_MAX_LEN;
use crate::consts::MAX_MERKLE_PROOF_DEPTH;
use crate::dht::entry::ElementDigest;
use crate::dht::entry::EntryDot;
use crate::dht::Did;
use crate::ecc::keccak256;
use crate::error::Error;
use crate::error::Result;
use crate::message::MessageVerification;

/// Maximum leaf count admitted in a single Merkle mutation batch.
pub(super) const MAX_MERKLE_LEAVES: u32 = 1024;

const _: () = assert!(
    MAX_MERKLE_LEAVES as usize == ENTRY_DATA_MAX_LEN,
    "MAX_MERKLE_LEAVES must match ENTRY_DATA_MAX_LEN"
);

/// Domain-separated Merkle leaf hash for a 32-byte element digest (`0x01 || digest`).
pub(super) fn merkle_leaf_element(digest: [u8; 32]) -> [u8; 32] {
    let mut buf = [0u8; 33];
    buf[0] = 0x01;
    buf[1..33].copy_from_slice(&digest);
    keccak256(&buf)
}

/// Domain-separated Merkle leaf hash for a retracted `(ElementDigest, EntryDot)` pair
/// (`0x02 || digest || dot`), cryptographically binding both the element content digest and the
/// retracted dot inside the batch Merkle root.
pub(super) fn merkle_leaf_element_dot(digest: [u8; 32], dot: EntryDot) -> [u8; 32] {
    let mut buf = [0u8; 97];
    buf[0] = 0x02;
    buf[1..33].copy_from_slice(&digest);
    buf[33..49].copy_from_slice(&dot.version.logical_time_ms.to_be_bytes());
    buf[49..53].copy_from_slice(&dot.version.counter.to_be_bytes());
    buf[53..73].copy_from_slice(dot.version.actor.as_bytes());
    buf[73..93].copy_from_slice(dot.version.operation.as_bytes());
    buf[93..97].copy_from_slice(&dot.index.to_be_bytes());
    keccak256(&buf)
}

/// Domain-separated Merkle interior node hash (`0x03 || left || right`).
fn merkle_parent_hash(left: [u8; 32], right: [u8; 32]) -> [u8; 32] {
    let mut buf = [0u8; 65];
    buf[0] = 0x03;
    buf[1..33].copy_from_slice(&left);
    buf[33..65].copy_from_slice(&right);
    keccak256(&buf)
}

/// Compute the binary Merkle root and per-leaf sibling inclusion paths over `leaves`.
pub(super) fn compute_merkle_tree(leaves: &[[u8; 32]]) -> ([u8; 32], Vec<Vec<[u8; 32]>>) {
    if leaves.is_empty() {
        return ([0u8; 32], Vec::new());
    }
    let mut layers = vec![leaves.to_vec()];
    while let Some(curr) = layers.last() {
        if curr.len() <= 1 {
            break;
        }
        let next = curr
            .chunks(2)
            .filter_map(|pair| match pair {
                [left, right] => Some(merkle_parent_hash(*left, *right)),
                [only] => Some(*only),
                _ => None,
            })
            .collect::<Vec<_>>();
        layers.push(next);
    }
    let root = layers
        .last()
        .and_then(|top| top.first().copied())
        .unwrap_or([0u8; 32]);
    let non_root_layers = layers.len().saturating_sub(1);
    let mut branches = Vec::with_capacity(leaves.len());
    for leaf_idx in 0..leaves.len() {
        let mut idx = leaf_idx;
        let mut siblings = Vec::with_capacity(non_root_layers);
        for layer in layers.iter().take(non_root_layers) {
            if let Some(&sibling) = layer.get(idx ^ 1) {
                siblings.push(sibling);
            }
            idx /= 2;
        }
        branches.push(siblings);
    }
    (root, branches)
}

/// Verify that `leaf_hash` at `leaf_index` in a tree of `leaf_count` leaves hashes to
/// `expected_root` along `siblings`, bounded by [`MAX_MERKLE_LEAVES`] and [`MAX_MERKLE_PROOF_DEPTH`].
pub(super) fn verify_merkle_inclusion(
    leaf_hash: [u8; 32],
    leaf_index: u32,
    leaf_count: u32,
    siblings: &[[u8; 32]],
    expected_root: [u8; 32],
) -> bool {
    if leaf_count == 0
        || leaf_count > MAX_MERKLE_LEAVES
        || leaf_index >= leaf_count
        || siblings.len() > MAX_MERKLE_PROOF_DEPTH
    {
        return false;
    }
    let mut idx = leaf_index as usize;
    let mut len = leaf_count as usize;
    let mut current = leaf_hash;
    let mut sib_iter = siblings.iter().copied();
    while len > 1 {
        let sibling_idx = idx ^ 1;
        if sibling_idx < len {
            let Some(sibling) = sib_iter.next() else {
                return false;
            };
            current = if idx & 1 == 0 {
                merkle_parent_hash(current, sibling)
            } else {
                merkle_parent_hash(sibling, current)
            };
        }
        idx /= 2;
        len = len.div_ceil(2);
    }
    sib_iter.next().is_none() && current == expected_root
}

/// Canonical deduplication identity of a proof item inside a bundle or operation.
///
/// Every slot in a carrier or operation is uniquely keyed by [`DataProofKey`] with a non-default
/// actor and non-zero element digest on removals; `Register` and `Add` additionally forbid
/// `witness_dot`.
pub(super) fn canonical_proof_slot(
    key: DataProofKey,
    witness_dot: Option<EntryDot>,
) -> Result<DataProofKey> {
    if key.actor().is_default() {
        return Err(Error::DataEntryWriteUnauthorized);
    }
    match key {
        DataProofKey::Register(_) | DataProofKey::Add(_, _) => {
            if witness_dot.is_some() {
                return Err(Error::DataEntryWriteUnauthorized);
            }
            Ok(key)
        }
        DataProofKey::Remove(digest, _) if digest == ElementDigest([0u8; 32]) => {
            Err(Error::DataEntryWriteUnauthorized)
        }
        DataProofKey::Remove(_, _) => Ok(key),
    }
}

/// Deduplicated wire bundle factoring shared `(DataMutationClaim, MessageVerification)` batches
/// across per-slot Merkle inclusion items.
#[derive(Serialize, Deserialize)]
struct WireProofBundle {
    /// Shared signed batch claims referenced by `items`.
    batches: Vec<(DataMutationClaim, MessageVerification)>,
    /// Per-slot Merkle inclusion proofs referencing `batches` by index.
    items: Vec<WireProofItem>,
}

/// Compact wire item binding one [`DataProofKey`] to a batch signature in [`WireProofBundle`].
#[derive(Serialize, Deserialize)]
struct WireProofItem {
    /// Target CRDT slot attested by this item.
    key: DataProofKey,
    /// Index into `WireProofBundle::batches`.
    batch_index: u32,
    /// Zero-based leaf position inside the batch Merkle tree.
    leaf_index: u32,
    /// Optional dot witness for dot-targeted retractions.
    witness_dot: Option<EntryDot>,
    /// Merkle sibling hashes from leaf to root.
    merkle_siblings: Vec<[u8; 32]>,
}

/// Serialize `proofs` into a deduplicated [`WireProofBundle`].
pub(super) fn encode_proof_bundle(proofs: &[SignedDataMutation]) -> Result<Vec<u8>> {
    let mut batches: Vec<(DataMutationClaim, MessageVerification)> = Vec::new();
    let mut batch_indices: BTreeMap<(DataMutationClaim, [u8; 32]), usize> = BTreeMap::new();
    let mut items = Vec::with_capacity(proofs.len());
    for mutation in proofs {
        let proof_digest = rings_codec::serialize(&mutation.proof)
            .ok()
            .map(|bytes| keccak256(&bytes))
            .unwrap_or([0u8; 32]);
        let key = (mutation.claim, proof_digest);
        let batch_pos = match batch_indices.get(&key).copied() {
            Some(existing)
                if batches
                    .get(existing)
                    .is_some_and(|(c, p)| *c == mutation.claim && *p == mutation.proof) =>
            {
                existing
            }
            _ => {
                let idx = batches.len();
                batches.push((mutation.claim, mutation.proof.clone()));
                batch_indices.insert(key, idx);
                idx
            }
        };
        let batch_index = u32::try_from(batch_pos).unwrap_or(u32::MAX);
        items.push(WireProofItem {
            key: mutation.key,
            batch_index,
            leaf_index: mutation.leaf_index,
            witness_dot: mutation.witness_dot,
            merkle_siblings: mutation.merkle_siblings.clone(),
        });
    }
    rings_codec::serialize(&WireProofBundle { batches, items }).map_err(Error::CodecSerialize)
}

/// Encode the longest actor-consistent subset of `proofs` whose serialized bundle does not exceed
/// `max_bytes`.
pub(in crate::dht::entry) fn encode_proof_bundle_bounded(
    proofs: &[SignedDataMutation],
    max_bytes: usize,
) -> Option<Vec<u8>> {
    if proofs.is_empty() {
        return None;
    }
    if let Ok(encoded) = encode_proof_bundle(proofs) {
        if encoded.len() <= max_bytes {
            return Some(encoded);
        }
    }

    let mut actor_groups: Vec<Vec<SignedDataMutation>> = Vec::new();
    let mut actor_index: BTreeMap<Did, usize> = BTreeMap::new();
    for mutation in proofs {
        let actor = mutation.key.actor();
        if let Some(&idx) = actor_index.get(&actor) {
            if let Some(group) = actor_groups.get_mut(idx) {
                group.push(mutation.clone());
            }
        } else {
            let idx = actor_groups.len();
            actor_index.insert(actor, idx);
            actor_groups.push(vec![mutation.clone()]);
        }
    }

    let mut retained: Vec<SignedDataMutation> = Vec::new();
    let mut best: Option<Vec<u8>> = None;
    for group in actor_groups {
        let prev_len = retained.len();
        retained.extend(group);
        match encode_proof_bundle(&retained) {
            Ok(encoded) if encoded.len() <= max_bytes => {
                best = Some(encoded);
            }
            _ => {
                retained.truncate(prev_len);
            }
        }
    }
    best
}

/// Deserialize and structurally bound a [`WireProofBundle`], rejecting empty/oversized bundles,
/// oversized Merkle sibling paths, and duplicate proof slots before signature verification.
pub(in crate::dht::entry) fn decode_proof_bundle(raw: &[u8]) -> Result<Vec<SignedDataMutation>> {
    let bundle =
        rings_codec::deserialize::<WireProofBundle>(raw).map_err(Error::CodecDeserialize)?;
    if bundle.batches.is_empty()
        || bundle.batches.len() > ENTRY_PROOF_MAX_LEN
        || bundle.items.is_empty()
        || bundle.items.len() > ENTRY_PROOF_MAX_LEN
    {
        return Err(Error::DataEntryWriteUnauthorized);
    }
    let mut seen_slots = BTreeSet::new();
    let mut out = Vec::with_capacity(bundle.items.len());
    for item in bundle.items {
        if item.merkle_siblings.len() > MAX_MERKLE_PROOF_DEPTH {
            return Err(Error::DataEntryWriteUnauthorized);
        }
        let slot = canonical_proof_slot(item.key, item.witness_dot)?;
        if !seen_slots.insert(slot) {
            return Err(Error::DataEntryWriteUnauthorized);
        }
        let Some((claim, proof)) = bundle.batches.get(item.batch_index as usize) else {
            return Err(Error::DataEntryWriteUnauthorized);
        };
        if claim.leaf_count > MAX_MERKLE_LEAVES {
            return Err(Error::DataEntryWriteUnauthorized);
        }
        out.push(SignedDataMutation {
            key: item.key,
            claim: *claim,
            leaf_index: item.leaf_index,
            witness_dot: item.witness_dot,
            merkle_siblings: item.merkle_siblings,
            proof: proof.clone(),
        });
    }
    Ok(out)
}
