//! Data-topic write provenance and fair per-writer element retention (#1179, #1220).
//!
//! Write operations and replicated sync states on [`EntryKind::Data`](super::EntryKind::Data)
//! carriers enforce mandatory per-actor [`SignedDataMutation`] cryptographic provenance across all
//! attributed dots, co-dots, reset floors, and tombstones, verified in `O(N + P)` with single-pass
//! payload pre-hashing.

mod bundle;
mod fair;
mod sign;

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use bundle::canonical_proof_slot;
pub(in crate::dht::entry) use bundle::check_proof_bundle_bound;
pub(in crate::dht::entry) use bundle::decode_proof_bundle;
pub(in crate::dht::entry) use bundle::encode_proof_bundle_bounded;
#[cfg(test)]
pub(in crate::dht::entry) use bundle::encoded_proof_bundle_len;
use bundle::merkle_leaf_element;
use bundle::merkle_leaf_element_dot;
use bundle::verify_merkle_inclusion;
use bundle::MAX_MERKLE_LEAVES;
use bytes::Bytes;
pub(in crate::dht::entry) use fair::collect_surviving_add_dots;
pub(in crate::dht::entry) use fair::index_surviving_floors_and_removes;
pub(in crate::dht::entry) use fair::matches_surviving_carrier_slot;
pub(in crate::dht::entry) use fair::materialize_data_elements;
use serde::Deserialize;
use serde::Serialize;

use super::crdt::insert_max;
use super::ElementDigest;
use super::Entry;
use super::EntryDot;
use super::EntryOperation;
use super::EntryVersion;
use crate::consts::ENTRY_CO_DOTS_MAX_LEN;
use crate::consts::ENTRY_CO_REGISTERS_MAX_LEN;
use crate::consts::ENTRY_DATA_MAX_LEN;
use crate::consts::MAX_ADMITTED_HLC_COUNTER;
use crate::consts::MAX_MERKLE_PROOF_DEPTH;
use crate::consts::TS_OFFSET_TOLERANCE_MS;
use crate::dht::Did;
use crate::ecc::keccak256;
use crate::error::Error;
use crate::error::Result;
use crate::message::DomainTag;
use crate::message::MessageVerification;
use crate::message::Principal;
use crate::message::SigningDomain;

/// Domain separation tag for per-author Swarm data mutation signatures (#1220).
pub(crate) const DATA_MUTATION_DOMAIN_TAG: DomainTag =
    crate::domain_tag!("rings-core:data-entry:mutation");

#[cfg(test)]
thread_local! {
    /// Test instrumentation counting payload `keccak256` evaluations inside provenance validation.
    static PROVENANCE_HASHES_COMPUTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Reset the per-thread provenance payload-hash counter.
#[cfg(test)]
pub(crate) fn reset_provenance_hashes() {
    PROVENANCE_HASHES_COMPUTED.with(|count| count.set(0));
}

/// Read the number of payload `keccak256` hashes computed by provenance validation since reset.
#[cfg(test)]
pub(crate) fn provenance_hashes_computed() -> usize {
    PROVENANCE_HASHES_COMPUTED.with(|count| count.get())
}

/// Compute the `keccak256` digest of one payload `value` during provenance verification.
fn hash_payload_for_provenance(value: &Bytes) -> ElementDigest {
    #[cfg(test)]
    PROVENANCE_HASHES_COMPUTED.with(|count| count.set(count.get().saturating_add(1)));
    ElementDigest(keccak256(value.as_ref()))
}

/// Key identifying which per-actor CRDT slot a [`SignedDataMutation`] attests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) enum DataProofKey {
    /// Attests the reset floor `co_registers[actor]`.
    Register(Did),
    /// Attests the element add `co_values[value][actor]` where `digest = keccak256(value)`.
    Add(ElementDigest, Did),
    /// Attests the element removal `co_removes[digest][actor]`.
    Remove(ElementDigest, Did),
}

impl DataProofKey {
    /// Return the attributed actor DID attested by this key.
    pub(crate) const fn actor(self) -> Did {
        match self {
            Self::Register(actor) | Self::Add(_, actor) | Self::Remove(_, actor) => actor,
        }
    }

    /// Return whether this key attests an element addition (`Add`).
    pub(crate) const fn is_element_add(self) -> bool {
        matches!(self, Self::Add(_, _))
    }
}

/// Operation kind attested by a [`DataMutationClaim`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) enum DataMutationOpKind {
    /// Full-carrier overwrite reset.
    Reset,
    /// Delta element append.
    Append,
    /// Element retraction by dot or value.
    Retract,
}

/// Fixed-size Merkle batch claim signed inside a [`SignedDataMutation`] (#1220).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) struct DataMutationClaim {
    /// Carrier DID targeted by the signed mutation.
    pub(crate) did: Did,
    /// Mutation operation kind.
    pub(crate) kind: DataMutationOpKind,
    /// Version stamped on the mutation batch.
    pub(crate) version: EntryVersion,
    /// Number of leaves in the batch Merkle tree.
    pub(crate) leaf_count: u32,
    /// Root of the batch Merkle tree (`[0u8; 32]` only when `leaf_count == 0` on an empty `Reset`).
    pub(crate) merkle_root: [u8; 32],
}

/// Validated 4-case sum type eliminating the 14 illegal
/// `(DataProofKey, DataMutationOpKind, Option<EntryDot>)` cross-terms in [`SignedDataMutation`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum SignedMutationTarget {
    /// Reset floor attestation (`DataProofKey::Register`, `DataMutationOpKind::Reset`, no dot).
    RegisterReset {
        /// Author DID.
        actor: Did,
    },
    /// Element addition attestation (`DataProofKey::Add`, `Reset | Append`, no dot).
    ElementAdd {
        /// Element digest.
        digest: ElementDigest,
        /// Author DID.
        actor: Did,
        /// Whether this add belongs to a `Reset` (`true`) or `Append` (`false`) batch.
        is_reset: bool,
    },
    /// Dot-targeted retraction (`DataProofKey::Remove`, `DataMutationOpKind::Retract`, `Some(dot)`).
    RemoveByDot {
        /// Element digest.
        digest: ElementDigest,
        /// Author DID.
        actor: Did,
        /// Retracted dot witness.
        witness_dot: EntryDot,
    },
    /// Value-targeted retraction (`DataProofKey::Remove`, `DataMutationOpKind::Retract`, `None`).
    RemoveByValue {
        /// Element digest.
        digest: ElementDigest,
        /// Author DID.
        actor: Did,
    },
}

impl SignedMutationTarget {
    /// Construct a validated target from flat wire fields, rejecting the 14 illegal cross-terms.
    pub(crate) fn try_from_wire(
        key: DataProofKey,
        op_kind: DataMutationOpKind,
        witness_dot: Option<EntryDot>,
    ) -> Result<Self> {
        // A `Reset` batch attests both the `RegisterReset` floor and its initial `ElementAdd`
        // items; `Retract` requires `DataProofKey::Remove` with an optional dot witness. All
        // remaining 14 `(key, op_kind, witness_dot)` cross-terms are illegal and rejected here.
        match (key, op_kind, witness_dot) {
            (DataProofKey::Register(actor), DataMutationOpKind::Reset, None) => {
                Ok(Self::RegisterReset { actor })
            }
            (DataProofKey::Add(digest, actor), DataMutationOpKind::Reset, None) => {
                Ok(Self::ElementAdd {
                    digest,
                    actor,
                    is_reset: true,
                })
            }
            (DataProofKey::Add(digest, actor), DataMutationOpKind::Append, None) => {
                Ok(Self::ElementAdd {
                    digest,
                    actor,
                    is_reset: false,
                })
            }
            (
                DataProofKey::Remove(digest, actor),
                DataMutationOpKind::Retract,
                Some(witness_dot),
            ) => Ok(Self::RemoveByDot {
                digest,
                actor,
                witness_dot,
            }),
            (DataProofKey::Remove(digest, actor), DataMutationOpKind::Retract, None) => {
                Ok(Self::RemoveByValue { digest, actor })
            }
            _ => Err(Error::DataEntryWriteUnauthorized),
        }
    }

    /// Project the flat [`DataProofKey`] for wire encoding and map indexing.
    pub(crate) const fn key(self) -> DataProofKey {
        match self {
            Self::RegisterReset { actor } => DataProofKey::Register(actor),
            Self::ElementAdd { digest, actor, .. } => DataProofKey::Add(digest, actor),
            Self::RemoveByDot { digest, actor, .. } | Self::RemoveByValue { digest, actor } => {
                DataProofKey::Remove(digest, actor)
            }
        }
    }

    /// Project the optional retracted dot witness for wire encoding.
    pub(crate) const fn witness_dot(self) -> Option<EntryDot> {
        match self {
            Self::RemoveByDot { witness_dot, .. } => Some(witness_dot),
            Self::RegisterReset { .. } | Self::ElementAdd { .. } | Self::RemoveByValue { .. } => {
                None
            }
        }
    }

    /// Project the attributed author DID.
    pub(crate) const fn actor(self) -> Did {
        self.key().actor()
    }
}

/// Wire-compatible serde representation of [`SignedDataMutation`] (`WIRE_VERSION = 8`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct WireSignedDataMutation {
    /// Per-actor CRDT slot attested by this mutation proof.
    key: DataProofKey,
    /// Batch claim signed by `proof`.
    claim: DataMutationClaim,
    /// Leaf index of this item inside `claim`'s Merkle tree.
    leaf_index: u32,
    /// Optional retracted dot witness for dot-targeted retractions.
    witness_dot: Option<EntryDot>,
    /// Merkle inclusion sibling hashes from leaf to `claim.merkle_root`.
    merkle_siblings: Vec<[u8; 32]>,
    /// Delegated session signature over `claim` under [`DATA_MUTATION_DOMAIN_TAG`].
    proof: MessageVerification,
}

impl TryFrom<WireSignedDataMutation> for SignedDataMutation {
    type Error = Error;

    fn try_from(wire: WireSignedDataMutation) -> Result<Self> {
        Self::try_from_parts(
            wire.key,
            wire.claim,
            wire.leaf_index,
            wire.witness_dot,
            wire.merkle_siblings,
            wire.proof,
        )
    }
}

impl From<SignedDataMutation> for WireSignedDataMutation {
    fn from(value: SignedDataMutation) -> Self {
        Self {
            key: value.target.key(),
            claim: value.claim,
            leaf_index: value.leaf_index,
            witness_dot: value.target.witness_dot(),
            merkle_siblings: value.merkle_siblings,
            proof: value.proof,
        }
    }
}

/// Cryptographic author attestation over a Swarm-originated [`EntryKind::Data`](super::EntryKind::Data) mutation (#1220).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "WireSignedDataMutation", into = "WireSignedDataMutation")]
pub struct SignedDataMutation {
    /// Validated 4-case mutation target eliminating illegal `(key, claim.kind, witness_dot)` cross-terms.
    pub(crate) target: SignedMutationTarget,
    /// Batch claim signed by `proof`.
    pub(crate) claim: DataMutationClaim,
    /// Leaf index of this item inside `claim`'s Merkle tree.
    pub(crate) leaf_index: u32,
    /// Merkle inclusion sibling hashes from leaf to `claim.merkle_root`.
    pub(crate) merkle_siblings: Vec<[u8; 32]>,
    /// Delegated session signature over `claim` under [`DATA_MUTATION_DOMAIN_TAG`].
    pub(crate) proof: MessageVerification,
}

impl PartialOrd for SignedDataMutation {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SignedDataMutation {
    fn cmp(&self, other: &Self) -> Ordering {
        if self == other {
            return Ordering::Equal;
        }
        self.key()
            .cmp(&other.key())
            .then_with(|| self.effective_version().cmp(&other.effective_version()))
            .then_with(|| self.witness_dot().cmp(&other.witness_dot()))
            .then_with(|| self.claim.cmp(&other.claim))
            .then_with(|| self.proof.ts_ms.cmp(&other.proof.ts_ms))
            .then_with(|| self.proof.ttl_ms.cmp(&other.proof.ttl_ms))
            .then_with(|| self.proof.sig.cmp(&other.proof.sig))
            .then_with(|| {
                let left = rings_codec::serialize(&self.proof.delegation).unwrap_or_default();
                let right = rings_codec::serialize(&other.proof.delegation).unwrap_or_default();
                left.cmp(&right)
            })
            .then_with(|| self.leaf_index.cmp(&other.leaf_index))
            .then_with(|| self.merkle_siblings.cmp(&other.merkle_siblings))
    }
}

impl SignedDataMutation {
    /// Construct a validated [`SignedDataMutation`] from flat wire components.
    pub(crate) fn try_from_parts(
        key: DataProofKey,
        claim: DataMutationClaim,
        leaf_index: u32,
        witness_dot: Option<EntryDot>,
        merkle_siblings: Vec<[u8; 32]>,
        proof: MessageVerification,
    ) -> Result<Self> {
        let target = SignedMutationTarget::try_from_wire(key, claim.kind, witness_dot)?;
        Ok(Self {
            target,
            claim,
            leaf_index,
            merkle_siblings,
            proof,
        })
    }

    /// Return the per-actor CRDT slot attested by this mutation proof.
    pub(crate) const fn key(&self) -> DataProofKey {
        self.target.key()
    }

    /// Return the optional retracted dot witness for dot-targeted retractions.
    pub(crate) const fn witness_dot(&self) -> Option<EntryDot> {
        self.target.witness_dot()
    }

    /// Effective version ordered during CRDT proof tie-breaking.
    fn effective_version(&self) -> EntryVersion {
        self.witness_dot().map_or(self.claim.version, |d| d.version)
    }

    /// Return whether this proof structurally attests the reset floor `floor`.
    pub(crate) fn matches_register(&self, floor: EntryVersion) -> bool {
        !floor.actor.is_default()
            && self.target == SignedMutationTarget::RegisterReset { actor: floor.actor }
            && self.claim.version == floor
            && self.merkle_siblings.is_empty()
            && self.claim.leaf_count <= MAX_MERKLE_LEAVES
            && (self.claim.leaf_count > 0 || self.claim.merkle_root == [0u8; 32])
    }

    /// Return whether this proof structurally attests the element addition `(digest, dot)`.
    pub(crate) fn matches_add(&self, digest: ElementDigest, dot: EntryDot) -> bool {
        !dot.version.actor.is_default()
            && matches!(
                self.target,
                SignedMutationTarget::ElementAdd {
                    digest: target_digest,
                    actor,
                    ..
                } if target_digest == digest && actor == dot.version.actor
            )
            && self.claim.version == dot.version
            && self.leaf_index == dot.index
            && verify_merkle_inclusion(
                merkle_leaf_element(digest.0),
                self.leaf_index,
                self.claim.leaf_count,
                &self.merkle_siblings,
                self.claim.merkle_root,
            )
    }

    /// Return whether this proof structurally attests the tombstone `(digest, remove_dot)`.
    pub(crate) fn matches_remove(&self, digest: ElementDigest, remove_dot: EntryDot) -> bool {
        let actor = remove_dot.version.actor;
        if actor.is_default()
            || digest == ElementDigest([0u8; 32])
            || !self.claim.version.is_authored_by(actor)
        {
            return false;
        }
        match self.target {
            SignedMutationTarget::RemoveByDot {
                digest: target_digest,
                actor: target_actor,
                witness_dot: dot,
            } if target_digest == digest && target_actor == actor => {
                dot == remove_dot
                    && verify_merkle_inclusion(
                        merkle_leaf_element_dot(digest.0, dot),
                        self.leaf_index,
                        self.claim.leaf_count,
                        &self.merkle_siblings,
                        self.claim.merkle_root,
                    )
            }
            SignedMutationTarget::RemoveByValue {
                digest: target_digest,
                actor: target_actor,
            } if target_digest == digest && target_actor == actor => {
                usize::try_from(remove_dot.index).is_ok_and(|idx| idx < ENTRY_DATA_MAX_LEN)
                    && remove_dot.version <= self.claim.version
                    && verify_merkle_inclusion(
                        merkle_leaf_element(digest.0),
                        self.leaf_index,
                        self.claim.leaf_count,
                        &self.merkle_siblings,
                        self.claim.merkle_root,
                    )
            }
            _ => false,
        }
    }
}

/// Check proof timestamps and HLC counters against `now_ms + TS_OFFSET_TOLERANCE_MS` and
/// [`MAX_ADMITTED_HLC_COUNTER`], and bind `claim.version` to `proof.ts_ms + TS_OFFSET_TOLERANCE_MS`
/// before hashing or ECDSA.
fn verify_proof_timestamps(proofs: &[SignedDataMutation], now_ms: u128) -> Result<()> {
    let max_ts = now_ms.saturating_add(TS_OFFSET_TOLERANCE_MS);
    for item in proofs {
        let proof_ts = u128::from(item.proof.ts_ms);
        if proof_ts > max_ts
            || item.claim.version.logical_time_ms > max_ts
            || item.claim.version.counter > MAX_ADMITTED_HLC_COUNTER
            || item
                .witness_dot()
                .is_some_and(|dot| dot.version.counter > MAX_ADMITTED_HLC_COUNTER)
        {
            return Err(Error::EntryVersionAheadOfClock);
        }
        if item.claim.version.logical_time_ms > proof_ts.saturating_add(TS_OFFSET_TOLERANCE_MS) {
            return Err(Error::DataEntryWriteUnauthorized);
        }
    }
    Ok(())
}

/// Verify cryptographic batch signatures across `proofs`, deduplicating shared Merkle claims.
fn verify_proof_batch_signatures(
    carrier_did: Did,
    proofs: &[SignedDataMutation],
    network_id: u32,
) -> Result<()> {
    let domain = SigningDomain::new(DATA_MUTATION_DOMAIN_TAG, network_id);
    let mut verified_batches: BTreeMap<(Did, DataMutationClaim), Vec<&MessageVerification>> =
        BTreeMap::new();
    for item in proofs {
        let actor = item.target.actor();
        if actor.is_default()
            || !item.claim.version.is_authored_by(actor)
            || item
                .witness_dot()
                .is_some_and(|dot| !dot.version.is_authored_by(actor))
            || item.claim.did != carrier_did
            || item.claim.leaf_count > MAX_MERKLE_LEAVES
            || item.merkle_siblings.len() > MAX_MERKLE_PROOF_DEPTH
            || item.proof.delegation.delegator_did() != actor
        {
            return Err(Error::DataEntryWriteUnauthorized);
        }
        let seen = verified_batches.entry((actor, item.claim)).or_default();
        if !seen.contains(&&item.proof) {
            let bytes = rings_codec::serialize(&item.claim).map_err(Error::CodecSerialize)?;
            let proof_ts = u128::from(item.proof.ts_ms);
            if !item.proof.verify_live_at(domain, &bytes, proof_ts) {
                return Err(Error::DataEntryWriteUnauthorized);
            }
            seen.push(&item.proof);
        }
    }
    Ok(())
}

/// Precomputed per-slot obligations of a replicated [`EntryKind::Data`] carrier (`O(N)` single-pass
/// payload hashing).
struct RequiredCarrierProofs {
    /// Required reset-floor proofs keyed by `actor`.
    registers: BTreeMap<Did, EntryVersion>,
    /// Required element-add proofs keyed by `(ElementDigest, actor)`.
    adds: BTreeMap<(ElementDigest, Did), EntryDot>,
    /// Required tombstone proofs keyed by `(ElementDigest, actor)`.
    removes: BTreeMap<(ElementDigest, Did), EntryDot>,
}

impl RequiredCarrierProofs {
    /// Build the exact set of required [`DataProofKey`] obligations for `carrier`, hashing each
    /// element in `carrier.data` once.
    fn of(carrier: &Entry) -> Result<Self> {
        let mut registers = BTreeMap::new();
        for floor in carrier.register_floors() {
            if floor.actor.is_default() || registers.insert(floor.actor, floor).is_some() {
                return Err(Error::DataEntryWriteUnauthorized);
            }
        }
        let digests: Vec<ElementDigest> = carrier
            .data
            .iter()
            .map(hash_payload_for_provenance)
            .collect();
        let mut adds = BTreeMap::new();
        for (digest, &dot) in digests.iter().copied().zip(&carrier.crdt.dots) {
            if dot.version.actor.is_default() {
                return Err(Error::DataEntryWriteUnauthorized);
            }
            insert_max(&mut adds, (digest, dot.version.actor), dot);
        }
        for &(co_idx, dot) in &carrier.crdt.co_dots {
            let Some(&digest) = digests.get(co_idx as usize) else {
                return Err(Error::DataEntryWriteUnauthorized);
            };
            if dot.version.actor.is_default() {
                return Err(Error::DataEntryWriteUnauthorized);
            }
            insert_max(&mut adds, (digest, dot.version.actor), dot);
        }
        let mut removes = BTreeMap::new();
        for tombstone in &carrier.crdt.tombstones {
            let actor = tombstone.dot.version.actor;
            if actor.is_default() {
                return Err(Error::DataEntryWriteUnauthorized);
            }
            insert_max(&mut removes, (tombstone.element, actor), tombstone.dot);
        }
        Ok(Self {
            registers,
            adds,
            removes,
        })
    }

    /// Total number of distinct [`DataProofKey`]s required to authenticate this carrier.
    fn expected_len(&self) -> usize {
        self.registers
            .len()
            .saturating_add(self.adds.len())
            .saturating_add(self.removes.len())
    }

    /// Verify a 1-to-1 bijection between `proofs` and this carrier's required proof obligations.
    fn verify_bijection(&self, carrier_did: Did, proofs: &[SignedDataMutation]) -> Result<()> {
        let expected = self.expected_len();
        if expected == 0 || proofs.len() != expected {
            return Err(Error::DataEntryWriteUnauthorized);
        }
        let mut seen_keys = BTreeSet::new();
        for item in proofs {
            let key = item.key();
            let actor = key.actor();
            if actor.is_default()
                || item.claim.did != carrier_did
                || item.proof.delegation.delegator_did() != actor
                || !seen_keys.insert(key)
            {
                return Err(Error::DataEntryWriteUnauthorized);
            }
            let _ = canonical_proof_slot(key, item.witness_dot())?;
            let matched = match key {
                DataProofKey::Register(reg_actor) => self
                    .registers
                    .get(&reg_actor)
                    .is_some_and(|&floor| item.matches_register(floor)),
                DataProofKey::Add(digest, add_actor) => self
                    .adds
                    .get(&(digest, add_actor))
                    .is_some_and(|&dot| item.matches_add(digest, dot)),
                DataProofKey::Remove(digest, rem_actor) => self
                    .removes
                    .get(&(digest, rem_actor))
                    .is_some_and(|&dot| item.matches_remove(digest, dot)),
            };
            if !matched {
                return Err(Error::DataEntryWriteUnauthorized);
            }
        }
        Ok(())
    }
}

/// The selector by which a [`EntryOperation::Tombstone`] names the elements to retract from a
/// carrier: bound `(value, dot)` pairs for dot-targeted data retractions, bare `Dots` for relay
/// inbox removals, version-bounded `BoundedValues` for signed value-targeted retractions, or raw
/// payload `Values` for unattributed retractions.
pub(super) enum RetractionWitness<'a> {
    /// Retract only elements matching both the specified payload bytes and add dot.
    ElementDots(BTreeSet<(&'a Bytes, EntryDot)>),
    /// Retract only elements held at one of the specified add dots (relay inbox removals).
    Dots(BTreeSet<EntryDot>),
    /// Retract elements in `values` only when `dot.version` is at or below the signed retraction
    /// ceiling in `bounds`, preventing out-of-order retractions from erasing newer re-adds.
    BoundedValues {
        /// Candidate payload values carried on the retraction operation.
        values: BTreeSet<&'a Bytes>,
        /// Greatest signed retraction claim version per element digest.
        bounds: BTreeMap<ElementDigest, EntryVersion>,
    },
    /// Retract elements whose payload bytes match one of the specified values.
    Values(BTreeSet<&'a Bytes>),
}

impl<'a> RetractionWitness<'a> {
    /// Construct the retraction witness carried by `entry`.
    pub(super) fn of(entry: &'a Entry) -> Self {
        if entry.crdt.has_write_witness() && !entry.crdt.dots.is_empty() {
            if !entry.data.is_empty() && entry.data.len() == entry.crdt.dots.len() {
                return Self::ElementDots(
                    entry
                        .data
                        .iter()
                        .zip(entry.crdt.dots.iter().copied())
                        .collect(),
                );
            }
            if entry.data.is_empty() {
                return Self::Dots(entry.crdt.dots.iter().copied().collect());
            }
        }
        if !entry.crdt.proofs.is_empty() {
            let mut bounds = BTreeMap::new();
            for item in &entry.crdt.proofs {
                if let SignedMutationTarget::RemoveByValue { digest, .. } = item.target {
                    insert_max(&mut bounds, digest, item.claim.version);
                }
            }
            return Self::BoundedValues {
                values: entry.data.iter().collect(),
                bounds,
            };
        }
        Self::Values(entry.data.iter().collect())
    }

    /// Whether the held element `(value, dot)` is selected by this witness.
    pub(super) fn matches(&self, value: &Bytes, dot: &EntryDot) -> bool {
        match self {
            Self::ElementDots(pairs) => pairs.contains(&(value, *dot)),
            Self::Dots(dots) => dots.contains(dot),
            Self::BoundedValues { values, bounds } => {
                values.contains(value)
                    && bounds
                        .get(&ElementDigest(keccak256(value.as_ref())))
                        .is_some_and(|&max_version| dot.version <= max_version)
            }
            Self::Values(values) => values.contains(value),
        }
    }
}

/// Algebraic classification of a verified data-topic write claim issued by `writer`.
enum DataProvenance<'a> {
    /// Full-carrier reset (`Overwrite`) authored by `writer`.
    Reset {
        /// Carried overwrite entry.
        entry: &'a Entry,
        /// Authenticated writer DID.
        writer: Did,
    },
    /// Element-set append (`Extend`) authored by `writer`.
    Append {
        /// Carried append entry.
        entry: &'a Entry,
        /// Authenticated writer DID.
        writer: Did,
    },
    /// Element retraction (`Tombstone`) authored by `writer` under `witness`.
    Retract {
        /// Selector naming the retracted dots or values.
        witness: RetractionWitness<'a>,
        /// Authenticated writer DID.
        writer: Did,
    },
}

impl<'a> DataProvenance<'a> {
    /// Construct a provenance envelope check for `(op, writer, introducer)`, or reject with
    /// [`Error::DataEntryWriteUnauthorized`] before any hashing or signature verification.
    fn try_new(op: &'a EntryOperation, writer: Did, introducer: Principal) -> Result<Self> {
        (!writer.is_default()
            && op.entry().is_exclusively_authored_by(writer)
            && op.entry().crdt.co_dots.is_empty()
            && op.entry().crdt.co_registers.is_empty())
        .then_some(())
        .ok_or(Error::DataEntryWriteUnauthorized)
        .and_then(|()| match op {
            EntryOperation::Overwrite(entry) => (entry.crdt.has_write_witness()
                && entry.crdt.register.is_some()
                && entry.crdt.dots.len() == entry.data.len()
                && entry.permits_reset_envelope_from(introducer))
            .then_some(Self::Reset { entry, writer })
            .ok_or(Error::DataEntryWriteUnauthorized),
            EntryOperation::Extend(entry) => (entry.crdt.has_write_witness()
                && !entry.data.is_empty()
                && entry.crdt.dots.len() == entry.data.len()
                && entry.has_delta_envelope())
            .then_some(Self::Append { entry, writer })
            .ok_or(Error::DataEntryWriteUnauthorized),
            EntryOperation::Tombstone(entry) => (entry.has_delta_envelope()
                && !entry.data.is_empty()
                && (entry.crdt.dots.is_empty()
                    || (entry.crdt.has_write_witness()
                        && entry.crdt.dots.len() == entry.data.len())))
            .then(|| Self::Retract {
                witness: RetractionWitness::of(entry),
                writer,
            })
            .ok_or(Error::DataEntryWriteUnauthorized),
        })
    }

    /// Construct a provenance claim for validating `op` against a live local carrier.
    fn for_local(op: &'a EntryOperation, writer: Did) -> Self {
        match op {
            EntryOperation::Overwrite(entry) => Self::Reset { entry, writer },
            EntryOperation::Extend(entry) => Self::Append { entry, writer },
            EntryOperation::Tombstone(entry) => Self::Retract {
                witness: RetractionWitness::of(entry),
                writer,
            },
        }
    }

    /// Verify that this write claim may be applied to `live`.
    fn verify_on_live(&self, live: &Entry) -> Result<()> {
        match self {
            Self::Reset { entry, writer } => live.permits_reset_by(entry, *writer),
            Self::Append { entry, writer } => live.permits_append_by(entry, *writer),
            Self::Retract { witness, writer } => live.permits_retraction_by(witness, *writer),
        }
    }
}

impl EntryVersion {
    /// Whether this version is explicitly attributed to `writer` (`!actor.is_default() && actor == writer`).
    pub(super) fn is_authored_by(self, writer: Did) -> bool {
        !self.actor.is_default() && self.actor == writer
    }
}

impl EntryDot {
    /// Whether this dot carries a non-default author identity (`!version.actor.is_default()`).
    pub(super) fn is_attributed(self) -> bool {
        !self.version.actor.is_default()
    }

    /// Return the attributed author of this dot, or `None` when unattributed.
    pub(super) fn attributed_actor(self) -> Option<Did> {
        self.is_attributed().then_some(self.version.actor)
    }
}

/// Verify per-element `(ElementDigest, EntryDot)` Merkle inclusion proofs on a dot-targeted
/// `Tombstone` operation authored by `writer`.
fn verify_dot_tombstone_proofs(entry: &Entry, writer: Did) -> Result<()> {
    if entry.data.len() != entry.crdt.dots.len() {
        return Err(Error::DataEntryWriteUnauthorized);
    }
    let mut required_by_digest: BTreeMap<ElementDigest, EntryDot> = BTreeMap::new();
    for (value, &dot) in entry.data.iter().zip(&entry.crdt.dots) {
        let digest = hash_payload_for_provenance(value);
        if let Some(&prev_dot) = required_by_digest.get(&digest) {
            if prev_dot != dot {
                return Err(Error::DataEntryWriteUnauthorized);
            }
        } else {
            required_by_digest.insert(digest, dot);
        }
    }
    if required_by_digest.is_empty() || entry.crdt.proofs.len() != required_by_digest.len() {
        return Err(Error::DataEntryWriteUnauthorized);
    }
    let mut seen_digests = BTreeSet::new();
    for item in &entry.crdt.proofs {
        let SignedMutationTarget::RemoveByDot {
            digest,
            actor: key_actor,
            witness_dot: dot,
        } = item.target
        else {
            return Err(Error::DataEntryWriteUnauthorized);
        };
        if key_actor != writer
            || digest == ElementDigest([0u8; 32])
            || !item.claim.version.is_authored_by(writer)
            || required_by_digest.get(&digest).copied() != Some(dot)
            || !seen_digests.insert(digest)
            || !verify_merkle_inclusion(
                merkle_leaf_element_dot(digest.0, dot),
                item.leaf_index,
                item.claim.leaf_count,
                &item.merkle_siblings,
                item.claim.merkle_root,
            )
        {
            return Err(Error::DataEntryWriteUnauthorized);
        }
    }
    Ok(())
}

/// Verify per-element `ElementDigest` Merkle inclusion proofs on a value-targeted `Tombstone`
/// operation authored by `writer`.
fn verify_value_tombstone_proofs(entry: &Entry, writer: Did) -> Result<()> {
    let unique_digests: BTreeSet<ElementDigest> =
        entry.data.iter().map(hash_payload_for_provenance).collect();
    if unique_digests.is_empty() || entry.crdt.proofs.len() != unique_digests.len() {
        return Err(Error::DataEntryWriteUnauthorized);
    }
    let mut seen_digests = BTreeSet::new();
    for item in &entry.crdt.proofs {
        let SignedMutationTarget::RemoveByValue {
            digest,
            actor: key_actor,
        } = item.target
        else {
            return Err(Error::DataEntryWriteUnauthorized);
        };
        if key_actor != writer
            || digest == ElementDigest([0u8; 32])
            || !item.claim.version.is_authored_by(writer)
            || !unique_digests.contains(&digest)
            || !seen_digests.insert(digest)
            || !verify_merkle_inclusion(
                merkle_leaf_element(digest.0),
                item.leaf_index,
                item.claim.leaf_count,
                &item.merkle_siblings,
                item.claim.merkle_root,
            )
        {
            return Err(Error::DataEntryWriteUnauthorized);
        }
    }
    Ok(())
}

impl EntryOperation {
    /// Infer the sole author DID carried on a data operation for standalone admission checks.
    pub(super) fn inferred_data_writer(&self) -> Result<Did> {
        let entry = self.entry();
        let candidate = entry
            .crdt
            .register
            .map(|r| r.actor)
            .or_else(|| entry.crdt.dots.first().map(|d| d.version.actor))
            .or_else(|| entry.crdt.proofs.first().map(|p| p.target.actor()))
            .unwrap_or_default();
        (!candidate.is_default())
            .then_some(candidate)
            .ok_or(Error::DataEntryWriteUnauthorized)
    }

    /// Verify mandatory [`SignedDataMutation`] proofs for a direct data-topic operation authored by
    /// `writer`, running `O(N)` pre-hashed Merkle checks before ECDSA batch verification.
    fn validate_data_operation_proofs(
        &self,
        now_ms: u128,
        network_id: u32,
        writer: Did,
    ) -> Result<()> {
        match self {
            EntryOperation::Overwrite(entry) | EntryOperation::Extend(entry) => {
                entry.validate_data_carrier_proofs(now_ms, network_id)
            }
            EntryOperation::Tombstone(entry) => {
                verify_proof_timestamps(&entry.crdt.proofs, now_ms)?;
                if !entry.crdt.dots.is_empty() {
                    verify_dot_tombstone_proofs(entry, writer)?;
                } else {
                    verify_value_tombstone_proofs(entry, writer)?;
                }
                verify_proof_batch_signatures(entry.did, &entry.crdt.proofs, network_id)
            }
        }
    }

    /// Validate a data-topic write operation `self` issued by `writer` and introduced by
    /// `introducer` at `now_ms` inside `network_id` (#1179, #1220).
    ///
    /// Runs cheap `O(N)` bounds and [`DataProvenance::try_new`] envelope checks before payload
    /// hashing and signature verification.
    pub(crate) fn validate_data_write(
        &self,
        now_ms: u128,
        network_id: u32,
        writer: Did,
        introducer: Principal,
    ) -> Result<()> {
        self.entry().validate_bounds_at(now_ms)?;
        DataProvenance::try_new(self, writer, introducer)?;
        self.validate_data_operation_proofs(now_ms, network_id, writer)
    }

    /// Validate a data-topic operation `self` issued by `writer` against the live carrier
    /// `local` currently held at the storage slot (#1179, #1220).
    ///
    /// Fails closed when `local` holds unmigrated pre-cutover removals or reset floors without
    /// current [`SignedDataMutation`] proofs, preventing durable tombstones from being discarded
    /// before their stability horizon.
    pub(crate) fn validate_data_write_on_local(
        &self,
        local: Option<&Entry>,
        writer: Did,
    ) -> Result<()> {
        if writer.is_default() {
            return Err(Error::DataEntryWriteUnauthorized);
        }
        Entry::with_live_and_then(local, |live| {
            if live.has_unproven_data_removals() {
                return Err(Error::DataEntryWriteUnauthorized);
            }
            DataProvenance::for_local(self, writer).verify_on_live(live)
        })
    }
}

impl Entry {
    /// Evaluate `then` on `local` when a live carrier is present, or succeed with `Ok(())` when the
    /// slot is empty.
    pub(crate) fn with_live_and_then(
        local: Option<&Self>,
        then: impl FnOnce(&Self) -> Result<()>,
    ) -> Result<()> {
        local.map_or(Ok(()), then)
    }

    /// Iterate over all reset floors carried by `self` (`register` and `co_registers`).
    pub(super) fn register_floors(&self) -> impl Iterator<Item = EntryVersion> + '_ {
        self.crdt
            .register
            .into_iter()
            .chain(self.crdt.co_registers.iter().copied())
    }

    /// Verify mandatory cryptographic [`SignedDataMutation`] proofs across every attributed dot,
    /// co-dot, reset floor, and tombstone of this data carrier in `O(N + P)` (#1220).
    pub(super) fn validate_data_carrier_proofs(&self, now_ms: u128, network_id: u32) -> Result<()> {
        self.validate_data_sync_structure()?;
        verify_proof_timestamps(&self.crdt.proofs, now_ms)?;
        let required = RequiredCarrierProofs::of(self)?;
        required.verify_bijection(self.did, &self.crdt.proofs)?;
        verify_proof_batch_signatures(self.did, &self.crdt.proofs, network_id)
    }

    /// Whether every version and proof carried by `self` is explicitly authored by `writer`.
    pub(super) fn is_exclusively_authored_by(&self, writer: Did) -> bool {
        !writer.is_default()
            && self
                .hlc_versions()
                .all(|version| version.is_authored_by(writer))
            && self
                .crdt
                .proofs
                .iter()
                .all(|proof| proof.target.actor() == writer)
    }

    /// Whether an `Overwrite` carrier satisfies the reset envelope invariant for `introducer`:
    /// carries no raw tombstones and, when introduced by a remote peer, is non-empty.
    fn permits_reset_envelope_from(&self, introducer: Principal) -> bool {
        self.crdt.tombstones.is_empty() && (!self.data.is_empty() || introducer == Principal::Local)
    }

    /// Whether an `Extend` or `Tombstone` carrier satisfies the delta envelope invariant: carries
    /// neither a reset register nor raw tombstones.
    fn has_delta_envelope(&self) -> bool {
        self.crdt.register.is_none()
            && self.crdt.co_registers.is_empty()
            && self.crdt.tombstones.is_empty()
    }

    /// Verify that `incoming` may reset this live carrier on behalf of `writer`.
    fn permits_reset_by(&self, incoming: &Self, writer: Did) -> Result<()> {
        (!incoming.data.is_empty() && self.is_exclusively_authored_by(writer))
            .then_some(())
            .ok_or(Error::DataEntryWriteUnauthorized)
    }

    /// Verify that `incoming` may append elements on behalf of `writer`, checking authorship
    /// against `writer`'s own actor slot in `co_values[value]` so co-authors are never locked out
    /// (#1220).
    fn permits_append_by(&self, incoming: &Self, writer: Did) -> Result<()> {
        self.topic_buffer().and_then(|buffer| {
            incoming
                .data
                .iter()
                .all(|value| {
                    let unattributed_only = buffer
                        .values
                        .get(value)
                        .is_some_and(|dot| !dot.is_attributed())
                        && !buffer.co_values.contains_key(value);
                    !unattributed_only
                        && buffer
                            .co_values
                            .get(value)
                            .and_then(|actors| actors.get(&writer))
                            .is_none_or(|held_dot| held_dot.version.is_authored_by(writer))
                })
                .then_some(())
                .ok_or(Error::DataEntryWriteUnauthorized)
        })
    }

    /// Verify that `witness` retracts only `writer`'s own actor slot in `co_values[value]`
    /// (#1220).
    fn permits_retraction_by(&self, witness: &RetractionWitness<'_>, writer: Did) -> Result<()> {
        self.topic_buffer().and_then(|buffer| {
            let permitted = match witness {
                RetractionWitness::Values(values)
                | RetractionWitness::BoundedValues { values, .. } => values.iter().all(|value| {
                    !buffer.values.contains_key(*value)
                        || buffer
                            .co_values
                            .get(*value)
                            .and_then(|actors| actors.get(&writer))
                            .is_some_and(|held_dot| held_dot.version.is_authored_by(writer))
                }),
                RetractionWitness::ElementDots(pairs) => pairs.iter().all(|(value, dot)| {
                    dot.version.is_authored_by(writer)
                        && (!buffer.values.contains_key(*value)
                            || buffer
                                .co_values
                                .get(*value)
                                .and_then(|actors| actors.get(&writer))
                                .is_some_and(|held_dot| held_dot.version.is_authored_by(writer)))
                }),
                RetractionWitness::Dots(dots) => {
                    dots.iter().all(|dot| dot.version.is_authored_by(writer))
                        && buffer.values.keys().all(|value| {
                            buffer
                                .dots_for(value)
                                .filter(|held_dot| dots.contains(held_dot))
                                .all(|held_dot| held_dot.version.is_authored_by(writer))
                        })
                }
            };
            permitted
                .then_some(())
                .ok_or(Error::DataEntryWriteUnauthorized)
        })
    }

    /// Whether this [`EntryKind::Data`](super::EntryKind::Data) carrier holds any reset floor or
    /// tombstone without a matching [`SignedDataMutation`] proof under the current schema (such as
    /// a durable `RemovalRecord` persisted before an upgrade cutover).
    ///
    /// Computed purely over CRDT metadata without hashing payload bytes.
    pub(crate) fn has_unproven_data_removals(&self) -> bool {
        if self.kind != super::EntryKind::Data
            || (self.crdt.register.is_none()
                && self.crdt.co_registers.is_empty()
                && self.crdt.tombstones.is_empty())
        {
            return false;
        }
        let mut proofs_by_key = BTreeMap::new();
        for item in &self.crdt.proofs {
            let key = item.key();
            let actor = key.actor();
            if !actor.is_default()
                && item.claim.did == self.did
                && item.proof.delegation.delegator_did() == actor
            {
                proofs_by_key.insert(key, item);
            }
        }
        for floor in self.register_floors() {
            if floor.actor.is_default()
                || !proofs_by_key
                    .get(&DataProofKey::Register(floor.actor))
                    .is_some_and(|p| p.matches_register(floor))
            {
                return true;
            }
        }
        for tombstone in &self.crdt.tombstones {
            let actor = tombstone.dot.version.actor;
            if actor.is_default()
                || !proofs_by_key
                    .get(&DataProofKey::Remove(tombstone.element, actor))
                    .is_some_and(|p| p.matches_remove(tombstone.element, tombstone.dot))
            {
                return true;
            }
        }
        false
    }

    /// Check only the live-local half of [`Self::validate_data_sync_on_local`] when the incoming
    /// carrier has already passed [`Self::check_admissible_at`] (which already ran
    /// `validate_data_sync_structure`, `RequiredCarrierProofs::of`, and `verify_bijection`).
    pub(crate) fn validate_local_for_data_sync(local: Option<&Self>) -> Result<()> {
        if local.is_some_and(Self::has_unproven_data_removals) {
            return Err(Error::DataEntryWriteUnauthorized);
        }
        Ok(())
    }

    /// Validate a synced or fetched data carrier `self` against the live carrier `local` currently
    /// held at the slot (#1179, #1220).
    ///
    /// Enforces structural well-formedness and complete [`SignedDataMutation`] coverage over every
    /// attributed dot, co-dot, reset floor, and tombstone without any non-cryptographic fallback,
    /// and fails closed if `local` still holds an unmigrated pre-cutover removal or reset floor
    /// before its stability horizon.
    pub(crate) fn validate_data_sync_on_local(&self, local: Option<&Self>) -> Result<()> {
        Self::validate_local_for_data_sync(local)?;
        self.validate_data_sync_structure()?;
        let required = RequiredCarrierProofs::of(self)?;
        required.verify_bijection(self.did, &self.crdt.proofs)
    }

    /// Verify the structural invariants of a replicated [`EntryKind::Data`] carrier before hashing
    /// payloads or verifying signatures.
    fn validate_data_sync_structure(&self) -> Result<()> {
        if self.data.len() > ENTRY_DATA_MAX_LEN
            || self.crdt.dots.len() != self.data.len()
            || self.crdt.co_dots.len() > ENTRY_CO_DOTS_MAX_LEN
            || (self.data.is_empty() && !self.crdt.co_dots.is_empty())
            || self.crdt.co_registers.len() > ENTRY_CO_REGISTERS_MAX_LEN
            || (self.data.is_empty()
                && self.crdt.register.is_none()
                && self.crdt.tombstones.is_empty())
            || self.crdt.proofs.is_empty()
        {
            return Err(Error::DataEntryWriteUnauthorized);
        }
        if self.versions().any(|version| version.actor.is_default()) {
            return Err(Error::DataEntryWriteUnauthorized);
        }
        if self.crdt.register.is_none() && !self.crdt.co_registers.is_empty() {
            return Err(Error::DataEntryWriteUnauthorized);
        }
        if let Some(max_reg) = self.crdt.register {
            if self.crdt.co_registers.iter().any(|&reg| reg >= max_reg) {
                return Err(Error::DataEntryWriteUnauthorized);
            }
        }
        let mut floors_by_actor = BTreeMap::new();
        for floor in self.register_floors() {
            if floors_by_actor.insert(floor.actor, floor).is_some() {
                return Err(Error::DataEntryWriteUnauthorized);
            }
        }
        for version in self.versions() {
            if let Some(&floor) = floors_by_actor.get(&version.actor) {
                if version < floor {
                    return Err(Error::DataEntryWriteUnauthorized);
                }
            }
        }
        let mut seen_co_actors = BTreeSet::new();
        for &(index, co_dot) in &self.crdt.co_dots {
            let idx = index as usize;
            let Some(primary_dot) = self.crdt.dots.get(idx) else {
                return Err(Error::DataEntryWriteUnauthorized);
            };
            if co_dot.version.actor == primary_dot.version.actor
                || !seen_co_actors.insert((index, co_dot.version.actor))
            {
                return Err(Error::DataEntryWriteUnauthorized);
            }
        }
        let mut seen_tombstone_slots = BTreeSet::new();
        for tombstone in &self.crdt.tombstones {
            if !seen_tombstone_slots.insert((tombstone.element, tombstone.dot.version.actor)) {
                return Err(Error::DataEntryWriteUnauthorized);
            }
        }
        Ok(())
    }
}
