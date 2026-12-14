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
use crate::consts::MAX_PROOF_BUNDLE_BYTES;
use crate::delegation::Delegation;
use crate::delegation::DelegationDigest;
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

/// Deduplicated wire bundle factoring distinct [`Delegation`]s and shared [`WireBatchProof`]s
/// across per-slot Merkle inclusion items (#1401, #1402).
///
/// Canonical normal-form invariants enforced on decode:
/// - `1 <= delegations.len() <= batches.len() <= items.len() <= ENTRY_PROOF_MAX_LEN`.
/// - `delegations` contains pairwise-distinct [`DelegationDigest`]s, `batches` contains
///   pairwise-distinct entries, and every delegation and batch index is referenced.
#[derive(Serialize, Deserialize)]
struct WireProofBundle {
    /// Duplicate-free table of distinct delegations referenced by `batches`.
    delegations: Vec<Delegation>,
    /// Shared signed batch claims referencing `delegations` by index.
    batches: Vec<WireBatchProof>,
    /// Per-slot Merkle inclusion proofs referencing `batches` by index.
    items: Vec<WireProofItem>,
}

/// Compact wire batch proof factoring [`Delegation`] out of [`MessageVerification`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WireBatchProof {
    /// Merkle batch claim signed by the delegatee.
    claim: DataMutationClaim,
    /// Zero-based index into `WireProofBundle::delegations`.
    delegation_index: u32,
    /// Proof time-to-live in milliseconds.
    ttl_ms: u64,
    /// Proof creation timestamp in Unix epoch milliseconds.
    ts_ms: u64,
    /// Delegatee signature bytes over `(DATA_MUTATION_DOMAIN_TAG, claim)`.
    sig: Vec<u8>,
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
    let mut delegations: Vec<Delegation> = Vec::new();
    let mut delegation_indices: BTreeMap<DelegationDigest, u32> = BTreeMap::new();
    let mut batches: Vec<WireBatchProof> = Vec::new();
    let mut batch_indices: BTreeMap<(DataMutationClaim, u32, u64, u64, [u8; 32]), usize> =
        BTreeMap::new();
    let mut items = Vec::with_capacity(proofs.len());
    for mutation in proofs {
        let del_digest = mutation.proof.delegation.digest()?;
        let delegation_index = match delegation_indices.get(&del_digest).copied() {
            Some(existing)
                if delegations
                    .get(existing as usize)
                    .is_some_and(|d| *d == mutation.proof.delegation) =>
            {
                existing
            }
            _ => {
                let idx = u32::try_from(delegations.len()).unwrap_or(u32::MAX);
                delegations.push(mutation.proof.delegation.clone());
                delegation_indices.insert(del_digest, idx);
                idx
            }
        };
        let sig_digest = keccak256(&mutation.proof.sig);
        let batch_candidate = WireBatchProof {
            claim: mutation.claim,
            delegation_index,
            ttl_ms: mutation.proof.ttl_ms,
            ts_ms: mutation.proof.ts_ms,
            sig: mutation.proof.sig.clone(),
        };
        let key = (
            mutation.claim,
            delegation_index,
            mutation.proof.ttl_ms,
            mutation.proof.ts_ms,
            sig_digest,
        );
        let batch_pos = match batch_indices.get(&key).copied() {
            Some(existing) if batches.get(existing) == Some(&batch_candidate) => existing,
            _ => {
                let idx = batches.len();
                batches.push(batch_candidate);
                batch_indices.insert(key, idx);
                idx
            }
        };
        let batch_index = u32::try_from(batch_pos).unwrap_or(u32::MAX);
        items.push(WireProofItem {
            key: mutation.key(),
            batch_index,
            leaf_index: mutation.leaf_index,
            witness_dot: mutation.witness_dot(),
            merkle_siblings: mutation.merkle_siblings.clone(),
        });
    }
    rings_codec::serialize(&WireProofBundle {
        delegations,
        batches,
        items,
    })
    .map_err(Error::CodecSerialize)
}

/// Return the exact serialized byte length of `proofs` encoded as a deduplicated [`WireProofBundle`].
pub(in crate::dht::entry) fn encoded_proof_bundle_len(
    proofs: &[SignedDataMutation],
) -> Result<usize> {
    if proofs.is_empty() {
        return Ok(0);
    }
    encode_proof_bundle(proofs).map(|encoded| encoded.len())
}

/// Allocation-free strict upper bound on [`encoded_proof_bundle_len`], valid even over unverified
/// proof items with arbitrary signature or Merkle-path lengths.
fn proof_bundle_upper_bound_bytes(proofs: &[SignedDataMutation]) -> usize {
    // Top-level 3 `Vec` length varints (`<= 30` bytes) plus per-item worst-case un-deduplicated
    // overhead (`WireBatchProof` fixed fields `<= 153` B + `WireProofItem` fixed fields `<= 140` B
    // `< 320` B).
    proofs.iter().fold(32usize, |acc, mutation| {
        let item_upper = 320usize
            .saturating_add(mutation.proof.delegation.encoded_upper_bound_bytes())
            .saturating_add(mutation.proof.sig.len())
            .saturating_add(mutation.merkle_siblings.len().saturating_mul(32));
        acc.saturating_add(item_upper)
    })
}

/// Enforce that the deduplicated [`WireProofBundle`] encoding of `proofs` does not exceed
/// [`MAX_PROOF_BUNDLE_BYTES`], short-circuiting in allocation-free `O(P)` arithmetic whenever the
/// unverified byte upper bound already fits.
pub(in crate::dht::entry) fn check_proof_bundle_bound(proofs: &[SignedDataMutation]) -> Result<()> {
    if proof_bundle_upper_bound_bytes(proofs) <= MAX_PROOF_BUNDLE_BYTES {
        return Ok(());
    }
    let encoded_bytes = encoded_proof_bundle_len(proofs)?;
    if encoded_bytes > MAX_PROOF_BUNDLE_BYTES {
        return Err(Error::EntryElementsExceedMax {
            count: encoded_bytes,
            bound: MAX_PROOF_BUNDLE_BYTES,
        });
    }
    Ok(())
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
        let actor = mutation.target.actor();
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

/// Validate `delegations` and `batches` uniqueness and signature bounds, resolving each
/// [`WireBatchProof`] back into `(DataMutationClaim, MessageVerification)`.
fn resolve_bundle_batches(
    delegations: &[Delegation],
    batches: Vec<WireBatchProof>,
) -> Result<Vec<(DataMutationClaim, MessageVerification)>> {
    let mut seen_delegations = BTreeSet::new();
    for delegation in delegations {
        let digest = delegation.digest()?;
        if !seen_delegations.insert(digest) {
            return Err(Error::DataEntryWriteUnauthorized);
        }
    }
    let mut delegation_used = vec![false; delegations.len()];
    let mut seen_batches = BTreeSet::new();
    let mut resolved = Vec::with_capacity(batches.len());
    for batch in batches {
        if batch.claim.leaf_count > MAX_MERKLE_LEAVES
            || batch.sig.is_empty()
            || batch.sig.len() > crate::crypto::slh_dsa::SLH_DSA_SHA2_128S_SIGNATURE_BYTES
        {
            return Err(Error::DataEntryWriteUnauthorized);
        }
        let batch_key = (
            batch.claim,
            batch.delegation_index,
            batch.ttl_ms,
            batch.ts_ms,
            keccak256(&batch.sig),
        );
        if !seen_batches.insert(batch_key) {
            return Err(Error::DataEntryWriteUnauthorized);
        }
        let del_idx = batch.delegation_index as usize;
        let Some(delegation) = delegations.get(del_idx) else {
            return Err(Error::DataEntryWriteUnauthorized);
        };
        if let Some(used) = delegation_used.get_mut(del_idx) {
            *used = true;
        }
        resolved.push((batch.claim, MessageVerification {
            delegation: delegation.clone(),
            ttl_ms: batch.ttl_ms,
            ts_ms: batch.ts_ms,
            sig: batch.sig,
        }));
    }
    if delegation_used.iter().any(|used| !*used) {
        return Err(Error::DataEntryWriteUnauthorized);
    }
    Ok(resolved)
}

/// Deserialize and structurally bound a [`WireProofBundle`], rejecting empty/oversized bundles,
/// duplicate or unreferenced delegations or batches, oversized signatures or Merkle sibling paths,
/// and duplicate proof slots before signature verification.
pub(in crate::dht::entry) fn decode_proof_bundle(raw: &[u8]) -> Result<Vec<SignedDataMutation>> {
    let bundle =
        rings_codec::deserialize::<WireProofBundle>(raw).map_err(Error::CodecDeserialize)?;
    if bundle.delegations.is_empty()
        || bundle.delegations.len() > bundle.batches.len()
        || bundle.batches.is_empty()
        || bundle.batches.len() > bundle.items.len()
        || bundle.batches.len() > ENTRY_PROOF_MAX_LEN
        || bundle.items.is_empty()
        || bundle.items.len() > ENTRY_PROOF_MAX_LEN
    {
        return Err(Error::DataEntryWriteUnauthorized);
    }
    let resolved_batches = resolve_bundle_batches(&bundle.delegations, bundle.batches)?;
    let mut batch_used = vec![false; resolved_batches.len()];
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
        let batch_idx = item.batch_index as usize;
        let Some((claim, proof)) = resolved_batches.get(batch_idx) else {
            return Err(Error::DataEntryWriteUnauthorized);
        };
        if let Some(used) = batch_used.get_mut(batch_idx) {
            *used = true;
        }
        out.push(SignedDataMutation::try_from_parts(
            item.key,
            *claim,
            item.leaf_index,
            item.witness_dot,
            item.merkle_siblings,
            proof.clone(),
        )?);
    }
    if batch_used.iter().any(|used| !*used) {
        return Err(Error::DataEntryWriteUnauthorized);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dht::entry::provenance::DataMutationOpKind;
    use crate::dht::entry::EntryVersion;
    use crate::ecc::SecretKey;

    /// Build a synthetic [`SignedDataMutation`] batch item for bundle structural tests.
    fn sample_mutation(delegation: Delegation, index: u32) -> SignedDataMutation {
        let actor = delegation.delegator_did();
        let version = EntryVersion {
            logical_time_ms: 1_700_000_000_000 + u128::from(index),
            counter: index,
            actor,
            operation: actor,
        };
        let digest_byte = u8::try_from((index % 250) + 1).unwrap_or(1);
        SignedDataMutation {
            target: super::super::SignedMutationTarget::ElementAdd {
                digest: ElementDigest([digest_byte; 32]),
                actor,
                is_reset: false,
            },
            claim: DataMutationClaim {
                did: Did::from(11_u32),
                kind: DataMutationOpKind::Append,
                version,
                leaf_count: 1,
                merkle_root: [digest_byte; 32],
            },
            leaf_index: 0,
            merkle_siblings: Vec::new(),
            proof: MessageVerification {
                delegation,
                ttl_ms: 600_000,
                ts_ms: 1_700_000_000_000 + u64::from(index),
                sig: vec![0x42; crate::crypto::hybrid::sig::HYBRID_SIGNATURE_BYTES],
            },
        }
    }

    #[test]
    fn proof_bundle_deduplicates_shared_slh_dsa_delegation_across_distinct_batches() {
        let slh_delegation = Delegation::widest_for_test();
        let single = vec![sample_mutation(slh_delegation.clone(), 0)];
        let single_wire = encode_proof_bundle(&single).expect("encode single");
        let many: Vec<_> = (0..32)
            .map(|idx| sample_mutation(slh_delegation.clone(), idx))
            .collect();
        let many_wire = encode_proof_bundle(&many).expect("encode 32 batches");

        assert!(
            many_wire.len() < single_wire.len() + 90_000,
            "expected shared delegation deduplication: single={} B, 32-batch={} B",
            single_wire.len(),
            many_wire.len()
        );
        assert!(single_wire.len() <= proof_bundle_upper_bound_bytes(&single));
        assert!(many_wire.len() <= proof_bundle_upper_bound_bytes(&many));
        let decoded = decode_proof_bundle(&many_wire).expect("decode bundle");
        assert_eq!(decoded, many);
    }

    #[test]
    fn decode_proof_bundle_rejects_duplicate_unreferenced_or_out_of_bounds_delegations() {
        let d1 = Delegation::widest_for_test();
        let d2 = Delegation::widest_distinct_for_test();
        let m1 = sample_mutation(d1.clone(), 0);
        let valid_raw = encode_proof_bundle(&[m1]).expect("encode valid");
        let valid_bundle: WireProofBundle =
            rings_codec::deserialize(&valid_raw).expect("deserialize valid");

        // 1. Duplicate delegation entry is rejected.
        let dup_raw = rings_codec::serialize(&WireProofBundle {
            delegations: vec![d1.clone(), d1],
            batches: valid_bundle.batches.clone(),
            items: valid_bundle
                .items
                .iter()
                .map(|it| WireProofItem {
                    key: it.key,
                    batch_index: it.batch_index,
                    leaf_index: it.leaf_index,
                    witness_dot: it.witness_dot,
                    merkle_siblings: it.merkle_siblings.clone(),
                })
                .collect(),
        })
        .expect("serialize dup");
        assert!(decode_proof_bundle(&dup_raw).is_err());

        // 2. Unreferenced extra delegation is rejected (`delegations.len() > batches.len()` or unused).
        let second_actor_key = SecretKey::random();
        let m2 = sample_mutation(
            crate::delegation::DelegateeKey::new_with_seckey(&second_actor_key)
                .expect("k2")
                .delegation(),
            1,
        );
        let two_raw = encode_proof_bundle(&[sample_mutation(d2, 0), m2]).expect("two");
        let mut two_bundle: WireProofBundle =
            rings_codec::deserialize(&two_raw).expect("deserialize two");
        two_bundle.batches[1].delegation_index = 0;
        let unused_raw = rings_codec::serialize(&two_bundle).expect("serialize unused");
        assert!(decode_proof_bundle(&unused_raw).is_err());

        // 3. Out-of-bounds `delegation_index` is rejected.
        let mut oob_bundle: WireProofBundle =
            rings_codec::deserialize(&valid_raw).expect("deserialize oob");
        oob_bundle.batches[0].delegation_index = 1;
        let oob_raw = rings_codec::serialize(&oob_bundle).expect("serialize oob");
        assert!(decode_proof_bundle(&oob_raw).is_err());

        // 4. Unreferenced or duplicate `WireBatchProof` entries are rejected.
        let mut unref_batch_bundle: WireProofBundle =
            rings_codec::deserialize(&two_raw).expect("deserialize unref batch");
        unref_batch_bundle.delegations.truncate(1);
        unref_batch_bundle.batches[1].delegation_index = 0;
        unref_batch_bundle.items.truncate(1);
        let unref_batch_raw =
            rings_codec::serialize(&unref_batch_bundle).expect("serialize unref batch");
        assert!(decode_proof_bundle(&unref_batch_raw).is_err());
    }
}
