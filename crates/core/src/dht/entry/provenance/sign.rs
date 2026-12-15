//! Cryptographic [`SignedDataMutation`] batch signing for Swarm-originated [`EntryOperation`]s.

use std::borrow::Borrow;
use std::collections::BTreeMap;

use bytes::Bytes;

use super::bundle::canonical_proof_slot;
use super::bundle::compute_merkle_tree;
use super::bundle::merkle_leaf_element;
use super::bundle::merkle_leaf_element_dot;
use super::DataMutationClaim;
use super::DataMutationOpKind;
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
        let slot = canonical_proof_slot(item.key(), item.witness_dot())?;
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
            target: super::SignedMutationTarget::RegisterReset { actor },
            claim,
            leaf_index: 0,
            merkle_siblings: Vec::new(),
            proof: sig.clone(),
        });
        for (idx, (elem, merkle_siblings)) in elements.into_iter().zip(branches).enumerate() {
            proofs.push(SignedDataMutation {
                target: super::SignedMutationTarget::ElementAdd {
                    digest: ElementDigest(elem),
                    actor,
                    is_reset: true,
                },
                claim,
                leaf_index: u32::try_from(idx).unwrap_or(u32::MAX),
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
                target: super::SignedMutationTarget::ElementAdd {
                    digest: ElementDigest(elem),
                    actor,
                    is_reset: false,
                },
                claim,
                leaf_index: u32::try_from(idx).unwrap_or(u32::MAX),
                merkle_siblings,
                proof: sig.clone(),
            })
            .collect();
        entry.crdt.proofs = dedup_proofs_by_slot(proofs)?;
    }
    Ok(entry)
}

/// Sign a dot-targeted `Tombstone` batch (`Retract` claim over `(entry.data, entry.crdt.dots)`).
fn sign_dot_tombstone_proofs(
    mut entry: Entry,
    actor: Did,
    signer: MessageSigner<impl Borrow<DelegateeKey>>,
    now_ms: u128,
) -> Result<Entry> {
    if entry.data.len() != entry.crdt.dots.len() {
        return Err(Error::DataEntryWriteUnauthorized);
    }
    let pairs = entry
        .data
        .iter()
        .zip(entry.crdt.dots.iter().copied())
        .map(|(value, dot)| (keccak256(value.as_ref()), dot))
        .collect::<Vec<_>>();
    let leaves = pairs
        .iter()
        .map(|&(elem, dot)| merkle_leaf_element_dot(elem, dot))
        .collect::<Vec<_>>();
    let (merkle_root, branches) = compute_merkle_tree(&leaves);
    let leaf_count = u32::try_from(pairs.len())
        .map_err(|_| Error::EntryDotIndexOutOfBounds { index: pairs.len() })?;
    let version = pairs
        .iter()
        .map(|(_, dot)| dot.version)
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
    let proofs = pairs
        .into_iter()
        .zip(branches)
        .enumerate()
        .map(|(idx, ((elem, dot), merkle_siblings))| SignedDataMutation {
            target: super::SignedMutationTarget::RemoveByDot {
                digest: ElementDigest(elem),
                actor,
                witness_dot: dot,
            },
            claim,
            leaf_index: u32::try_from(idx).unwrap_or(u32::MAX),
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
    retract_version: Option<EntryVersion>,
) -> Result<Entry> {
    let ElementMerkleBatch {
        elements,
        merkle_root,
        branches,
        leaf_count,
    } = build_element_merkle_batch(&entry.data)?;
    let version = match retract_version {
        Some(version) => version,
        None => EntryVersion::new(
            now_ms,
            actor,
            entry.operation_digest_for(actor, &entry.data)?,
        ),
    };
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
            target: super::SignedMutationTarget::RemoveByValue {
                digest: ElementDigest(elem),
                actor,
            },
            claim,
            leaf_index: u32::try_from(idx).unwrap_or(u32::MAX),
            merkle_siblings,
            proof: sig.clone(),
        })
        .collect();
    entry.crdt.proofs = dedup_proofs_by_slot(proofs)?;
    Ok(entry)
}

impl EntryOperation {
    /// Attach cryptographic author proofs signed by `signer` (`actor`) to a stamped `Data`
    /// operation in tests where no external HLC retract version is required.
    #[cfg(test)]
    pub(crate) fn with_author_proofs(
        self,
        actor: Did,
        signer: MessageSigner<impl Borrow<DelegateeKey>>,
        now_ms: u128,
    ) -> Result<Self> {
        self.with_author_proofs_versioned(actor, signer, now_ms, None)
    }

    /// [`Self::with_author_proofs`] supplying an HLC-issued `retract_version` for value-witness
    /// `Tombstone` operations so same-millisecond retractions advance cleanly without counter slack.
    pub(crate) fn with_author_proofs_versioned(
        self,
        actor: Did,
        signer: MessageSigner<impl Borrow<DelegateeKey>>,
        now_ms: u128,
        retract_version: Option<EntryVersion>,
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
            EntryOperation::Tombstone(entry) if !entry.crdt.dots.is_empty() => Ok(
                EntryOperation::Tombstone(sign_dot_tombstone_proofs(entry, actor, signer, now_ms)?),
            ),
            EntryOperation::Tombstone(entry) => Ok(EntryOperation::Tombstone(
                sign_value_tombstone_proofs(entry, actor, signer, now_ms, retract_version)?,
            )),
        }
    }
}
