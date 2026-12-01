//! Cryptographic [`SignedDataMutation`] batch signing for Swarm-originated [`EntryOperation`]s.

use std::borrow::Borrow;
use std::collections::BTreeMap;

use bytes::Bytes;

use super::bundle::canonical_proof_slot;
use super::bundle::compute_merkle_tree;
use super::bundle::merkle_leaf_dot;
use super::bundle::merkle_leaf_element;
use super::DataMutationClaim;
use super::DataMutationOpKind;
use super::DataProofKey;
use super::SignedDataMutation;
use super::DATA_MUTATION_DOMAIN_TAG;
use crate::delegation::DelegateeKey;
use crate::dht::entry::crdt::insert_max;
use crate::dht::entry::ElementDigest;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryKind;
use crate::dht::entry::EntryOperation;
use crate::dht::entry::EntryVersion;
use crate::dht::Did;
use crate::ecc::keccak256;
use crate::error::Error;
use crate::error::Result;
use crate::message::MessageSigner;

/// Deduplicate `proofs` by canonical proof slot, keeping the greatest [`SignedDataMutation`] per slot.
fn dedup_proofs_by_slot(proofs: Vec<SignedDataMutation>) -> Result<Vec<SignedDataMutation>> {
    let mut by_slot = BTreeMap::new();
    for item in proofs {
        let slot = canonical_proof_slot(item.key, item.witness_dot)?;
        insert_max(&mut by_slot, slot, item);
    }
    Ok(by_slot.into_values().collect())
}

/// Precomputed element digests and Merkle tree components for signing an element batch.
struct ElementMerkleBatch {
    /// Per-element `keccak256` payload digests.
    elements: Vec<[u8; 32]>,
    /// Root of the Merkle tree over element leaves.
    merkle_root: [u8; 32],
    /// Per-leaf sibling proof paths.
    branches: Vec<Vec<[u8; 32]>>,
    /// Number of leaves in the batch.
    leaf_count: u32,
}

/// Precompute element digests, Merkle tree root, sibling paths, and `u32` leaf count for `data`.
fn build_element_merkle_batch(data: &[Bytes]) -> Result<ElementMerkleBatch> {
    let elements = data
        .iter()
        .map(|value| keccak256(value.as_ref()))
        .collect::<Vec<_>>();
    let leaves = elements
        .iter()
        .map(|&elem| merkle_leaf_element(elem))
        .collect::<Vec<_>>();
    let (merkle_root, branches) = compute_merkle_tree(&leaves);
    let leaf_count =
        u32::try_from(elements.len()).map_err(|_| Error::EntryDotIndexOutOfBounds {
            index: elements.len(),
        })?;
    Ok(ElementMerkleBatch {
        elements,
        merkle_root,
        branches,
        leaf_count,
    })
}

/// Sign an `Overwrite` batch (`Reset` claim covering the register floor and all elements).
fn sign_overwrite_proofs(
    mut entry: Entry,
    actor: Did,
    signer: MessageSigner<impl Borrow<DelegateeKey>>,
    now_ms: u128,
) -> Result<Entry> {
    if let Some(version) = entry.crdt.register {
        let ElementMerkleBatch {
            elements,
            merkle_root,
            branches,
            leaf_count,
        } = build_element_merkle_batch(&entry.data)?;
        let claim = DataMutationClaim {
            did: entry.did,
            kind: DataMutationOpKind::Reset,
            version,
            leaf_count,
            merkle_root,
        };
        let bytes = rings_codec::serialize(&claim).map_err(Error::CodecSerialize)?;
        let sig = signer.sign_at(DATA_MUTATION_DOMAIN_TAG, &bytes, now_ms)?;
        let mut proofs = Vec::with_capacity(elements.len().saturating_add(1));
        proofs.push(SignedDataMutation {
            key: DataProofKey::Register(actor),
            claim,
            leaf_index: 0,
            witness_dot: None,
            merkle_siblings: Vec::new(),
            proof: sig.clone(),
        });
        for (idx, (elem, merkle_siblings)) in elements.into_iter().zip(branches).enumerate() {
            proofs.push(SignedDataMutation {
                key: DataProofKey::Add(ElementDigest(elem), actor),
                claim,
                leaf_index: u32::try_from(idx).unwrap_or(u32::MAX),
                witness_dot: None,
                merkle_siblings,
                proof: sig.clone(),
            });
        }
        entry.crdt.proofs = dedup_proofs_by_slot(proofs)?;
    }
    Ok(entry)
}

/// Sign an `Extend` batch (`Append` claim covering all appended elements).
fn sign_extend_proofs(
    mut entry: Entry,
    actor: Did,
    signer: MessageSigner<impl Borrow<DelegateeKey>>,
    now_ms: u128,
) -> Result<Entry> {
    if let Some(first_dot) = entry.crdt.dots.first().copied() {
        let ElementMerkleBatch {
            elements,
            merkle_root,
            branches,
            leaf_count,
        } = build_element_merkle_batch(&entry.data)?;
        let claim = DataMutationClaim {
            did: entry.did,
            kind: DataMutationOpKind::Append,
            version: first_dot.version,
            leaf_count,
            merkle_root,
        };
        let bytes = rings_codec::serialize(&claim).map_err(Error::CodecSerialize)?;
        let sig = signer.sign_at(DATA_MUTATION_DOMAIN_TAG, &bytes, now_ms)?;
        let proofs = elements
            .into_iter()
            .zip(branches)
            .enumerate()
            .map(|(idx, (elem, merkle_siblings))| SignedDataMutation {
                key: DataProofKey::Add(ElementDigest(elem), actor),
                claim,
                leaf_index: u32::try_from(idx).unwrap_or(u32::MAX),
                witness_dot: None,
                merkle_siblings,
                proof: sig.clone(),
            })
            .collect();
        entry.crdt.proofs = dedup_proofs_by_slot(proofs)?;
    }
    Ok(entry)
}

/// Sign a dot-witness `Tombstone` batch (`Retract` claim over `entry.crdt.dots`).
fn sign_dot_tombstone_proofs(
    mut entry: Entry,
    actor: Did,
    signer: MessageSigner<impl Borrow<DelegateeKey>>,
    now_ms: u128,
) -> Result<Entry> {
    let dots = entry.crdt.dots.clone();
    let leaves = dots
        .iter()
        .map(|&dot| merkle_leaf_dot(dot))
        .collect::<Vec<_>>();
    let (merkle_root, branches) = compute_merkle_tree(&leaves);
    let leaf_count = u32::try_from(dots.len())
        .map_err(|_| Error::EntryDotIndexOutOfBounds { index: dots.len() })?;
    let version = dots
        .iter()
        .map(|dot| dot.version)
        .max()
        .unwrap_or_else(|| EntryVersion::new(now_ms, actor, Did::default()));
    let claim = DataMutationClaim {
        did: entry.did,
        kind: DataMutationOpKind::Retract,
        version,
        leaf_count,
        merkle_root,
    };
    let bytes = rings_codec::serialize(&claim).map_err(Error::CodecSerialize)?;
    let sig = signer.sign_at(DATA_MUTATION_DOMAIN_TAG, &bytes, now_ms)?;
    let proofs = dots
        .into_iter()
        .zip(branches)
        .enumerate()
        .map(|(idx, (dot, merkle_siblings))| SignedDataMutation {
            key: DataProofKey::Remove(ElementDigest([0u8; 32]), actor),
            claim,
            leaf_index: u32::try_from(idx).unwrap_or(u32::MAX),
            witness_dot: Some(dot),
            merkle_siblings,
            proof: sig.clone(),
        })
        .collect();
    entry.crdt.proofs = dedup_proofs_by_slot(proofs)?;
    Ok(entry)
}

/// Sign a value-witness `Tombstone` batch (`Retract` claim over `entry.data`).
fn sign_value_tombstone_proofs(
    mut entry: Entry,
    actor: Did,
    signer: MessageSigner<impl Borrow<DelegateeKey>>,
    now_ms: u128,
) -> Result<Entry> {
    let ElementMerkleBatch {
        elements,
        merkle_root,
        branches,
        leaf_count,
    } = build_element_merkle_batch(&entry.data)?;
    let op_digest = entry.operation_digest_for(actor, &entry.data)?;
    let version = EntryVersion::new(now_ms, actor, op_digest);
    let claim = DataMutationClaim {
        did: entry.did,
        kind: DataMutationOpKind::Retract,
        version,
        leaf_count,
        merkle_root,
    };
    let bytes = rings_codec::serialize(&claim).map_err(Error::CodecSerialize)?;
    let sig = signer.sign_at(DATA_MUTATION_DOMAIN_TAG, &bytes, now_ms)?;
    let proofs = elements
        .into_iter()
        .zip(branches)
        .enumerate()
        .map(|(idx, (elem, merkle_siblings))| SignedDataMutation {
            key: DataProofKey::Remove(ElementDigest(elem), actor),
            claim,
            leaf_index: u32::try_from(idx).unwrap_or(u32::MAX),
            witness_dot: None,
            merkle_siblings,
            proof: sig.clone(),
        })
        .collect();
    entry.crdt.proofs = dedup_proofs_by_slot(proofs)?;
    Ok(entry)
}

impl EntryOperation {
    /// Attach cryptographic author proofs signed by `signer` (`actor`) to a stamped `Data`
    /// operation before it is sent or applied by `Swarm` (#1220).
    pub(crate) fn with_author_proofs(
        self,
        actor: Did,
        signer: MessageSigner<impl Borrow<DelegateeKey>>,
        now_ms: u128,
    ) -> Result<Self> {
        if self.kind() != EntryKind::Data || actor.is_default() {
            return Ok(self);
        }
        match self {
            EntryOperation::Overwrite(entry) => Ok(EntryOperation::Overwrite(
                sign_overwrite_proofs(entry, actor, signer, now_ms)?,
            )),
            EntryOperation::Extend(entry) => Ok(EntryOperation::Extend(sign_extend_proofs(
                entry, actor, signer, now_ms,
            )?)),
            EntryOperation::Tombstone(entry) if entry.data.is_empty() => Ok(
                EntryOperation::Tombstone(sign_dot_tombstone_proofs(entry, actor, signer, now_ms)?),
            ),
            EntryOperation::Tombstone(entry) => Ok(EntryOperation::Tombstone(
                sign_value_tombstone_proofs(entry, actor, signer, now_ms)?,
            )),
        }
    }
}
