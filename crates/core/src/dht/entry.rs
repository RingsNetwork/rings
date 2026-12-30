#![deny(missing_docs)]
use std::collections::BTreeMap;
use std::str::FromStr;

use bytes::Bytes;
use serde::Deserialize;
use serde::Serialize;

use crate::algebra::JoinSemilattice;
use crate::consts::DATA_TOMBSTONE_MAX_LEN;
use crate::consts::ENTRY_DATA_MAX_LEN;
use crate::consts::RELAY_INBOX_MAX_LEN;
use crate::dht::Did;
use crate::ecc::HashStr;
use crate::error::Error;
use crate::error::Result;

mod crdt;
mod delta;
pub(crate) mod inbox;
mod placed;
mod provenance;
mod retention;

#[cfg(test)]
pub(crate) use crdt::digests_computed;
use crdt::insert_max;
#[cfg(test)]
pub(crate) use crdt::reset_digests;
pub use crdt::DataTopicBuffer;
pub use crdt::ElementDigest;
pub use crdt::EntryCrdt;
pub use crdt::EntryDot;
pub use crdt::EntryTombstone;
pub use crdt::EntryVersion;
pub(crate) use delta::partition_delta_copies;
pub use delta::EntryDeltaSummary;
pub use delta::SlotDigestList;
pub use delta::MAX_DELTA_SUMMARY_ELEMENTS;
pub use placed::EntryLookupEvidence;
pub use placed::EntryLookupKey;
pub use placed::PlacedEntry;
pub use placed::PlacedEntryOperation;
pub use placed::PlacementMiss;
pub use placed::SyncedEntryAck;
use provenance::materialize_data_elements;
#[cfg(test)]
pub(crate) use provenance::provenance_hashes_computed;
#[cfg(test)]
pub(crate) use provenance::reset_provenance_hashes;
pub(crate) use provenance::DataProofKey;
use provenance::RetractionWitness;
pub use provenance::SignedDataMutation;
#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) use provenance::SignedMutationTarget;
pub(crate) use retention::AdmittedEntry;

/// DHT storage entry categories.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum EntryKind {
    /// Application elements stored in the DHT, each as its bytes.
    Data,
    /// A relay inbox: messages held for an offline peer (see the `inbox` module).
    RelayMessage,
}

impl EntryKind {
    /// The greatest number of visible elements a carrier of this kind keeps; when the cap binds,
    /// the oldest elements are the ones dropped.
    pub const fn max_data_len(self) -> usize {
        match self {
            EntryKind::Data => ENTRY_DATA_MAX_LEN,
            EntryKind::RelayMessage => RELAY_INBOX_MAX_LEN,
        }
    }

    /// Whether this kind is a relay inbox.
    pub const fn is_relay_inbox(self) -> bool {
        matches!(self, EntryKind::RelayMessage)
    }

    /// The affine placements a carrier of this kind gets when `requested` is configured: a relay
    /// inbox has one placement, its key, and is replicated to the members of that key instead
    /// (`dht::relay_holder`, #777), never to affine rotations.
    pub const fn replication(self, requested: u16) -> u16 {
        match self {
            EntryKind::Data => requested,
            EntryKind::RelayMessage => 1,
        }
    }

    /// How a carrier of this kind bounds its removes (removal-stability paper, Law 5 and
    /// Prop. 3).
    ///
    /// A data topic refuses past [`DATA_TOMBSTONE_MAX_LEN`] and never truncates: a dropped
    /// tombstone could be one whose add is still inside its element horizon at another replica,
    /// which would then resurrect it; a refused write drops nothing. A relay inbox keeps the
    /// newest [`RELAY_INBOX_MAX_LEN`] removals: a lagging member (#777) may still resurrect an
    /// element whose removal fell off the cap, and its redelivery is refused by the recipient's
    /// receiver window and retired again, so the cap costs a redelivery, never a duplicate
    /// dispatch.
    pub const fn tombstone_bound(self) -> TombstoneBound {
        match self {
            EntryKind::Data => TombstoneBound::Refuse(DATA_TOMBSTONE_MAX_LEN),
            EntryKind::RelayMessage => TombstoneBound::Truncate(RELAY_INBOX_MAX_LEN),
        }
    }
}

/// How a carrier bounds its removes: by refusing a write past the bound, or by keeping the newest
/// removes up to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TombstoneBound {
    /// A write whose result would hold more removes is refused, changing nothing.
    Refuse(usize),
    /// Only the newest removes, by dot, up to the bound are kept.
    Truncate(usize),
}

impl TombstoneBound {
    /// How many of `count` removes, oldest first, materialization drops: the excess over a
    /// truncating bound, and none under a refusing one, which [`Entry::check_tombstone_bound`]
    /// enforces instead.
    const fn truncated(self, count: usize) -> usize {
        match self {
            Self::Refuse(_) => 0,
            Self::Truncate(cap) => count.saturating_sub(cap),
        }
    }
}

/// Kind of CRDT stamp applied to an unstamped entry write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryStampKind {
    /// Overwrite write that sets the register reset floor and element dots.
    Overwrite,
    /// Delta write that sets element dots without overwriting the register floor.
    Delta,
}

/// Canonical stamp input for [`EntryVersion::operation`].
///
/// This digest is an unreleased CRDT tie-break witness between nodes running the
/// same code, not a stable storage key or cross-version protocol identifier.
#[derive(Serialize)]
struct OperationDigest<'a> {
    /// Entry kind being written.
    kind: EntryKind,
    /// Storage key DID of the entry.
    did: Did,
    /// Actor DID performing the operation.
    actor: Did,
    /// Payload elements included in the operation.
    data: &'a [Bytes],
}

/// Operations supported by a DHT storage entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryOperation {
    /// Create or update an [`Entry`].
    Overwrite(Entry),
    /// Add payloads to a data topic or a relay inbox.
    /// This operation will create an [`Entry`] if it does not exist.
    Extend(Entry),
    /// Remove observed data or relay-message payloads.
    ///
    /// The payload identifies the entry carrier and the values to
    /// remove. If CRDT dots are present, the payloads the receiver holds at those
    /// dots are removed; otherwise the receiver removes the payloads it holds
    /// with matching bytes. Each removal is a covering remove at the dot the
    /// receiver holds (see [`EntryTombstone`]).
    Tombstone(Entry),
}

/// A DHT storage entry with an [`EntryKind`] and a ring key represented as [`Did`].
///
/// An [`Entry`] is data stored by Chord storage on a [`PeerRing`](super::PeerRing). It is not a
/// Chord node and does not participate in successor, predecessor, or finger-table
/// membership.
///
/// The [`Did`] of an [`Entry`] is in the following format:
/// * If kind value is [EntryKind::Data], it's the 160-bit truncated SHA-256 of data topic.
/// * If kind value is [EntryKind::RelayMessage], it's the destination Did of the held
///   messages plus 1, the position just after the destination, which lies in the
///   destination's own storage interval once it is online (see the `inbox` module).
///
/// The kind is part of the carrier's storage identity: a data topic and a relay inbox at the
/// same position are distinct slots, so neither can shadow the other.
///
/// Retention: every entry accepted into storage carries a retention bound `expires_at_ms`,
/// stamped by the origin at the operation boundary and bounded by the receiver at admission
/// (see the `retention` module and `Entry::validate_admissible_at`). The bound joins by
/// `max`, so every accepted write extends the carrier's life to at least its own bound, and an
/// entry whose bound has elapsed (and that holds no remove still inside its horizon) is dropped
/// on the next read instead of being served or replicated. Inside a live data carrier, every
/// element expires individually at its dot's issue time plus the element horizon
/// ([`EntryKind::element_horizon_ms`], see [`Entry::retired_at`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The ring key of this entry. It has the same representation as a node DID, but a
    /// different domain meaning.
    pub did: Did,
    /// The elements of this carrier, each as its bytes: the application's own encoding of the
    /// value, carried and digested as is, never re-encoded as text.
    pub data: Vec<Bytes>,
    /// The type indicates how the data is encoded and how the Did is generated.
    pub kind: EntryKind,
    /// CRDT metadata that makes replicated merge a join-semilattice operation.
    #[serde(default)]
    pub crdt: EntryCrdt,
    /// Retention bound in milliseconds since the Unix epoch. `None` only before the operation
    /// boundary stamps it; a stored value without a bound is treated as not live.
    #[serde(default)]
    pub expires_at_ms: Option<u128>,
}

impl Entry {
    /// Construct an entry with empty CRDT metadata.
    pub fn new(did: Did, data: Vec<Bytes>, kind: EntryKind) -> Self {
        Self {
            did,
            data,
            kind,
            crdt: EntryCrdt::default(),
            expires_at_ms: None,
        }
    }

    /// Generate did from topic.
    pub fn gen_did(topic: &str) -> Result<Did> {
        let hash: HashStr = topic.into();
        let did = Did::from_str(&hash.inner()).map_err(Error::from);
        tracing::debug!("gen_did: topic: {}, did: {:?}", topic, did);
        did
    }
}

impl EntryOperation {
    /// Return this operation with CRDT versions and the retention bound assigned at the
    /// operation boundary `now_ms`.
    ///
    /// Existing CRDT witnesses and an existing retention bound are preserved so forwarded
    /// operations keep the origin's dot/version and lifetime instead of being reissued by every
    /// routing hop.
    ///
    /// Post: every carried entry has `expires_at_ms = Some(_)`; an absent bound becomes
    /// `now_ms + kind.default_lifetime_ms()`.
    pub fn stamped(self, now_ms: u128, actor: Did) -> Result<Self> {
        self.stamped_after(now_ms, actor, None)
    }

    /// [`Self::stamped`], issuing any version it stamps strictly after `floor`: the issue law of
    /// a node that stamps its operations in order (#1075), `logical_time = max(now, floor + 1)`
    /// when `now` alone would not exceed `floor` (`EntryVersion::after`).
    ///
    /// Post: a version this call issues is greater than `floor`; an operation that already
    /// carries its witnesses is returned with them unchanged.
    pub fn stamped_after(
        self,
        now_ms: u128,
        actor: Did,
        floor: Option<EntryVersion>,
    ) -> Result<Self> {
        let stamp = self.stamp_kind();
        self.try_map_entry(|entry| {
            let entry = entry.ensure_lifetime_from(now_ms);
            match stamp {
                Some(kind) => entry.ensure_stamp_after(now_ms, actor, floor, kind),
                None => {
                    let mut entry = entry;
                    if !entry.crdt.has_write_witness() {
                        entry.crdt.dots.clear();
                    }
                    Ok(entry)
                }
            }
        })
    }

    /// The write witness each operation kind must carry: per-element dots of `kind` (plus a
    /// reset register for an overwrite), or `None` for a reference operation, which names
    /// existing dots or values and issues none.
    const fn stamp_kind(&self) -> Option<EntryStampKind> {
        match self {
            EntryOperation::Overwrite(_) => Some(EntryStampKind::Overwrite),
            EntryOperation::Extend(_) => Some(EntryStampKind::Delta),
            EntryOperation::Tombstone(_) => None,
        }
    }

    /// The entry this operation carries.
    pub fn entry(&self) -> &Entry {
        match self {
            EntryOperation::Overwrite(entry)
            | EntryOperation::Extend(entry)
            | EntryOperation::Tombstone(entry) => entry,
        }
    }

    /// Apply `f` to the carried entry, keeping the operation kind.
    fn try_map_entry(self, f: impl FnOnce(Entry) -> Result<Entry>) -> Result<Self> {
        Ok(match self {
            EntryOperation::Overwrite(entry) => EntryOperation::Overwrite(f(entry)?),
            EntryOperation::Extend(entry) => EntryOperation::Extend(f(entry)?),
            EntryOperation::Tombstone(entry) => EntryOperation::Tombstone(f(entry)?),
        })
    }

    /// Extract the did of target Entry.
    pub fn did(&self) -> Result<Did> {
        Ok(self.entry().did)
    }

    /// Extract the kind of target Entry.
    pub fn kind(&self) -> EntryKind {
        self.entry().kind
    }

    /// Generate a target Entry when it is not existed.
    pub fn gen_default_entry(&self) -> Result<Entry> {
        Ok(Entry::new(self.did()?, vec![], self.kind()))
    }
}

impl TryFrom<(String, Bytes)> for Entry {
    type Error = Error;
    /// The data-topic delta holding the one element `element` of `topic`.
    fn try_from((topic, element): (String, Bytes)) -> Result<Self> {
        Ok(Self::new(
            Self::gen_did(&topic)?,
            vec![element],
            EntryKind::Data,
        ))
    }
}

impl TryFrom<(String, String)> for Entry {
    type Error = Error;
    /// The data-topic delta holding the text `text` of `topic` as its UTF-8 bytes.
    fn try_from((topic, text): (String, String)) -> Result<Self> {
        (topic, Bytes::from(text)).try_into()
    }
}

impl Entry {
    /// Assign sequential element dots stamped with `version` and clear auxiliary co-author metadata.
    fn with_element_dots(mut self, version: EntryVersion) -> Result<Self> {
        self.crdt.dots = self
            .data
            .iter()
            .enumerate()
            .map(|(index, _)| EntryDot::for_index(version, index))
            .collect::<Result<Vec<_>>>()?;
        self.crdt.co_dots.clear();
        self.crdt.co_registers.clear();
        self.crdt.proofs.clear();
        Ok(self)
    }

    /// Stamp an overwrite entry with both a register reset floor and element dots at `version`.
    fn stamp_overwrite(mut self, version: EntryVersion) -> Result<Self> {
        self.crdt.register = Some(version);
        self.with_element_dots(version)
    }

    /// Stamp a delta entry with element dots at `version`.
    fn stamp_delta(self, version: EntryVersion) -> Result<Self> {
        self.with_element_dots(version)
    }

    /// Stamp this entry at `version` according to `kind`.
    fn stamp(self, version: EntryVersion, kind: EntryStampKind) -> Result<Self> {
        match kind {
            EntryStampKind::Overwrite => self.stamp_overwrite(version),
            EntryStampKind::Delta => self.stamp_delta(version),
        }
    }

    /// Compute the deterministic operation digest for `actor` writing `data` into this carrier.
    pub(super) fn operation_digest_for(&self, actor: Did, data: &[Bytes]) -> Result<Did> {
        let digest = OperationDigest {
            kind: self.kind,
            did: self.did,
            actor,
            data,
        };
        let bytes = rings_codec::serialize(&digest).map_err(Error::CodecSerialize)?;
        Ok(Did::try_from(HashStr::from_bytes(&bytes))?)
    }

    /// Compute the deterministic operation digest for `actor` writing `self.data`.
    fn operation_digest(&self, actor: Did) -> Result<Did> {
        self.operation_digest_for(actor, &self.data)
    }

    /// Issue a fresh [`EntryVersion`] for `actor` strictly after `floor` at `now_ms`.
    pub(crate) fn issue_version_after(
        &self,
        now_ms: u128,
        actor: Did,
        floor: Option<EntryVersion>,
    ) -> Result<EntryVersion> {
        EntryVersion::new(now_ms, actor, self.operation_digest(actor)?).after(floor)
    }

    /// Fill in any default/unattributed actor fields across CRDT metadata with `actor`.
    fn attribute_unattributed_versions(&mut self, actor: Did) {
        if actor.is_default() {
            return;
        }
        if let Some(reg) = &mut self.crdt.register {
            if reg.actor.is_default() {
                reg.actor = actor;
            }
        }
        for reg in &mut self.crdt.co_registers {
            if reg.actor.is_default() {
                reg.actor = actor;
            }
        }
        for dot in &mut self.crdt.dots {
            if dot.version.actor.is_default() {
                dot.version.actor = actor;
            }
        }
        for (_, dot) in &mut self.crdt.co_dots {
            if dot.version.actor.is_default() {
                dot.version.actor = actor;
            }
        }
    }

    /// Ensure this entry carries a write witness, stamping it after `floor` if unstamped.
    fn ensure_stamp_after(
        mut self,
        now_ms: u128,
        actor: Did,
        floor: Option<EntryVersion>,
        kind: EntryStampKind,
    ) -> Result<Self> {
        match self.crdt.has_write_witness() {
            true => {
                self.attribute_unattributed_versions(actor);
                Ok(self)
            }
            false => {
                let stray_register = (kind == EntryStampKind::Delta)
                    .then_some(self.crdt.register)
                    .flatten();
                let version = self.issue_version_after(now_ms, actor, floor)?;
                let mut stamped = self.stamp(version, kind)?;
                if let Some(mut reg) = stray_register {
                    if !actor.is_default() && reg.actor.is_default() {
                        reg.actor = actor;
                    }
                    stamped.crdt.register = Some(reg);
                }
                Ok(stamped)
            }
        }
    }

    /// Every version this entry carries: element dots, co-author dots, tombstones, and reset
    /// floors.
    pub(crate) fn versions(&self) -> impl Iterator<Item = EntryVersion> + '_ {
        self.crdt
            .dots
            .iter()
            .map(|dot| dot.version)
            .chain(self.crdt.co_dots.iter().map(|(_, dot)| dot.version))
            .chain(
                self.crdt
                    .tombstones
                    .iter()
                    .map(|tombstone| tombstone.dot.version),
            )
            .chain(self.crdt.register)
            .chain(self.crdt.co_registers.iter().copied())
    }

    /// Every HLC version carried on this entry's CRDT state or retained cryptographic proofs,
    /// including value-retraction claim ceilings whose tombstones retain the older removed add dot.
    pub(crate) fn hlc_versions(&self) -> impl Iterator<Item = EntryVersion> + '_ {
        self.versions()
            .chain(self.crdt.proofs.iter().map(|proof| proof.claim.version))
    }

    /// The greatest version this carrier holds: of a dot, a remove, or a register floor.
    #[cfg(test)]
    pub(crate) fn max_observed_version(&self) -> Option<EntryVersion> {
        self.versions().max()
    }

    /// Verify that `other` targets the same entry kind and key DID as `self`.
    fn validate_same_carrier(&self, other: &Self) -> Result<()> {
        if !self.same_kind_as(other) {
            return Err(Error::EntryKindNotEqual);
        }
        if !self.same_key_as(other) {
            return Err(Error::EntryDidNotEqual);
        }
        Ok(())
    }

    /// Return the add dot for the element at `index`, falling back to the legacy floor.
    fn dot_for_element(&self, index: usize) -> Result<EntryDot> {
        if let Some(dot) = self.crdt.dots.get(index).copied() {
            return Ok(dot);
        }
        EntryDot::for_index(self.crdt.legacy_floor(), index)
    }

    /// This entry's carrier state before normalization: every element with its dot and every
    /// remove, each keyed by its greatest dot, and the reset floors.
    fn raw_buffer(&self) -> Result<DataTopicBuffer> {
        let mut proofs = BTreeMap::new();
        for proof in &self.crdt.proofs {
            insert_max(&mut proofs, proof.key(), proof.clone());
        }
        let mut register = None;
        let mut co_registers = BTreeMap::new();
        if let Some(floor) = self.crdt.register {
            DataTopicBuffer::insert_register_with_proofs(
                &mut register,
                &mut co_registers,
                &proofs,
                floor,
            );
        }
        for &floor in &self.crdt.co_registers {
            DataTopicBuffer::insert_register_with_proofs(
                &mut register,
                &mut co_registers,
                &proofs,
                floor,
            );
        }
        let mut values = BTreeMap::new();
        let mut co_values = BTreeMap::new();
        for (index, value) in self.data.iter().cloned().enumerate() {
            DataTopicBuffer::insert_value_with_proofs(
                &mut values,
                &mut co_values,
                &proofs,
                value,
                self.dot_for_element(index)?,
            );
        }
        for &(index, dot) in &self.crdt.co_dots {
            if let Some(value) = self.data.get(index as usize).cloned() {
                DataTopicBuffer::insert_value_with_proofs(
                    &mut values,
                    &mut co_values,
                    &proofs,
                    value,
                    dot,
                );
            }
        }
        let mut removes = BTreeMap::new();
        let mut co_removes = BTreeMap::new();
        for tombstone in self.crdt.tombstones.iter() {
            DataTopicBuffer::insert_remove_with_proofs(
                &mut removes,
                &mut co_removes,
                &proofs,
                tombstone.element,
                tombstone.dot,
            );
        }
        Ok(DataTopicBuffer {
            register,
            co_registers,
            values,
            co_values,
            removes,
            co_removes,
            proofs,
        })
    }

    /// This entry's normalized carrier state (see [`DataTopicBuffer::normalize`]).
    pub(super) fn topic_buffer(&self) -> Result<DataTopicBuffer> {
        let raw = self.raw_buffer()?;
        Ok(DataTopicBuffer::normalize(
            raw.register,
            raw.co_registers,
            raw.values,
            raw.co_values,
            raw.removes,
            raw.co_removes,
            raw.proofs,
        ))
    }

    /// Materialize a normalized buffer as an entry: elements in dot order under the count cap,
    /// removes in dot order, truncated only under a truncating tombstone bound.
    ///
    /// Pre: `buffer` is normalized, so no element is below its actor's register floor or covered
    /// by a matching remove, and no digest is computed here unless `proofs` is non-empty.
    fn materialize_topic_buffer(
        &self,
        buffer: DataTopicBuffer,
        expires_at_ms: Option<u128>,
    ) -> Self {
        let kind = self.kind;
        let DataTopicBuffer {
            register,
            co_registers,
            values,
            co_values,
            removes,
            co_removes,
            mut proofs,
        } = buffer;
        let mut co_registers = co_registers
            .into_values()
            .filter(|&version| Some(version) != register)
            .collect::<Vec<_>>();
        co_registers.sort();
        let (data, dots, co_dots) = match kind {
            EntryKind::Data => {
                materialize_data_elements(values, co_values, &proofs, kind.max_data_len())
            }
            EntryKind::RelayMessage => {
                let mut visible = values.into_iter().collect::<Vec<_>>();
                visible.sort_by(|(left_value, left_dot), (right_value, right_dot)| {
                    left_dot
                        .cmp(right_dot)
                        .then_with(|| left_value.cmp(right_value))
                });
                let skip_count = visible.len().saturating_sub(kind.max_data_len());
                let (data, dots) = visible.into_iter().skip(skip_count).unzip();
                (data, dots, Vec::new())
            }
        };
        let mut tombstones = match kind {
            EntryKind::Data => co_removes
                .into_iter()
                .flat_map(|(element, actors)| {
                    actors
                        .into_values()
                        .map(move |dot| EntryTombstone { element, dot })
                })
                .collect::<Vec<_>>(),
            EntryKind::RelayMessage => removes
                .into_iter()
                .map(|(element, dot)| EntryTombstone { element, dot })
                .collect::<Vec<_>>(),
        };
        tombstones.sort_by(|left, right| {
            left.dot
                .cmp(&right.dot)
                .then_with(|| left.element.cmp(&right.element))
        });
        let tombstone_skip = kind.tombstone_bound().truncated(tombstones.len());
        let tombstones: Vec<EntryTombstone> = tombstones.into_iter().skip(tombstone_skip).collect();

        if !proofs.is_empty() {
            let surviving_adds = provenance::collect_surviving_add_dots(&data, &dots, &co_dots);
            let (surviving_registers, surviving_removes) =
                provenance::index_surviving_floors_and_removes(
                    register,
                    &co_registers,
                    &tombstones,
                );
            proofs.retain(|_, proof| {
                provenance::matches_surviving_carrier_slot(
                    proof,
                    &surviving_adds,
                    &surviving_registers,
                    &surviving_removes,
                )
            });
        }

        Self {
            did: self.did,
            data,
            kind,
            crdt: EntryCrdt {
                register,
                dots,
                tombstones,
                co_dots,
                co_registers,
                proofs: proofs.into_values().collect(),
            },
            expires_at_ms,
        }
    }

    /// Merge two entries from the same replicated carrier.
    pub fn join(&self, other: Self) -> Result<Self> {
        self.validate_same_carrier(&other)?;
        let expires_at_ms = self.joined_lifetime(&other);
        Ok(self
            .materialize_topic_buffer(self.raw_buffer()?.join(other.raw_buffer()?), expires_at_ms))
    }
}

impl crate::algebra::PartialJoinSemilattice for Entry {
    type Error = Error;

    fn try_join(self, other: Self) -> Result<Self> {
        Entry::join(&self, other)
    }
}

impl Entry {
    /// Merge this local element carrier with `remove_side` loaded from durable `RemovalStorage`:
    /// uses normal [`Self::join`] when `remove_side` carries full post-cutover proofs, and
    /// otherwise suppresses covered adds while preserving both uncovered live elements and
    /// pre-cutover durable removals until lazy retirement projects expired removals away.
    pub(crate) fn join_trusted_local_removals(&self, remove_side: Self) -> Result<Self> {
        if !remove_side.has_unproven_data_removals() {
            return self.join(remove_side);
        }
        self.validate_same_carrier(&remove_side)?;
        let expires_at_ms = self.joined_lifetime(&remove_side);
        let merged = self
            .topic_buffer()?
            .apply_trusted_local_removals(&remove_side);
        Ok(self.materialize_topic_buffer(merged, expires_at_ms))
    }

    /// Return whether this entry holds data-topic payloads rather than a relay inbox.
    fn is_data_entry(&self) -> bool {
        !self.kind.is_relay_inbox()
    }

    /// Return whether `other` has the same [`EntryKind`] as `self`.
    fn same_kind_as(&self, other: &Self) -> bool {
        self.kind == other.kind
    }

    /// Return whether `other` has the same key [`Did`] as `self`.
    fn same_key_as(&self, other: &Self) -> bool {
        self.did == other.did
    }

    /// Normalize an entry immediately before it is persisted.
    pub fn try_into_storage_entry(self) -> Result<Self> {
        let buffer = self.topic_buffer()?;
        Ok(self.materialize_topic_buffer(buffer, self.expires_at_ms))
    }

    /// The entry point of [EntryOperation] at the operation-boundary time `now_ms`, which
    /// stamps any unstamped witness. Will dispatch to different operation handlers according to
    /// the variant.
    pub fn operate(&self, now_ms: u128, op: EntryOperation, actor: Did) -> Result<Self> {
        match op {
            EntryOperation::Overwrite(entry) => self.overwrite(now_ms, entry, actor),
            EntryOperation::Extend(entry) => self.extend(now_ms, entry, actor),
            EntryOperation::Tombstone(entry) => match self.kind {
                EntryKind::Data if !actor.is_default() => self.tombstone_by(entry, actor),
                EntryKind::Data | EntryKind::RelayMessage => self.tombstone(entry),
            },
        }
    }

    /// Overwrite current data with new data.
    pub fn overwrite(&self, now_ms: u128, other: Self, actor: Did) -> Result<Self> {
        if !self.is_data_entry() {
            return Err(Error::EntryNotOverwritable);
        }
        self.join(other.ensure_stamp_after(
            now_ms,
            actor,
            self.hlc_versions().max(),
            EntryStampKind::Overwrite,
        )?)
    }

    /// Add `other`'s payloads to this carrier.
    pub fn extend(&self, now_ms: u128, other: Self, actor: Did) -> Result<Self> {
        self.join(other.ensure_stamp_after(
            now_ms,
            actor,
            self.hlc_versions().max(),
            EntryStampKind::Delta,
        )?)
    }

    /// Remove observed data payloads authored by `actor`, leaving other co-authors' attributions
    /// intact (#1220, R2-04).
    ///
    /// Law (Out-of-Order Retraction Commutativity):
    /// When `other` carries cryptographic `DataProofKey::Remove(digest, actor)` proofs, each
    /// verified retraction folds its exact causal ceiling dot (`witness_dot` for dot-targeted
    /// retractions; `(claim.version, ENTRY_DATA_MAX_LEN - 1)` for value-witness retractions) into
    /// `self`'s normalized semilattice buffer even if `self` is currently `⊥` or holds an older
    /// add dot (`d1 < d2 < claim.version`), so `Extend` and `Tombstone` commute across arbitrary
    /// network delivery permutations without resurrecting retracted elements.
    pub fn tombstone_by(&self, other: Self, actor: Did) -> Result<Self> {
        if actor.is_default() || !self.is_data_entry() {
            return self.tombstone(other);
        }
        self.validate_same_carrier(&other)?;
        let mut buffer = self.topic_buffer()?;
        if !other.crdt.proofs.is_empty() {
            let max_leaf_idx = u32::try_from(ENTRY_DATA_MAX_LEN.saturating_sub(1)).unwrap_or(0);
            for value in &other.data {
                if buffer.values.contains_key(value)
                    && buffer
                        .co_values
                        .get(value)
                        .is_none_or(|actors| !actors.contains_key(&actor))
                {
                    continue;
                }
                let digest = ElementDigest(crate::ecc::keccak256(value.as_ref()));
                let key = DataProofKey::Remove(digest, actor);
                let Some(exact) = other.crdt.proofs.iter().find(|p| {
                    p.key() == key
                        && p.claim.did == self.did
                        && p.claim.version.is_authored_by(actor)
                }) else {
                    continue;
                };
                let auth_dot = match exact.witness_dot() {
                    Some(dot) => dot,
                    None => EntryDot {
                        version: exact.claim.version,
                        index: max_leaf_idx,
                    },
                };
                if !exact.matches_remove(digest, auth_dot) {
                    continue;
                }
                insert_max(&mut buffer.proofs, key, exact.clone());
                DataTopicBuffer::insert_remove_with_proofs(
                    &mut buffer.removes,
                    &mut buffer.co_removes,
                    &buffer.proofs,
                    digest,
                    auth_dot,
                );
            }
            buffer = DataTopicBuffer::normalize(
                buffer.register,
                buffer.co_registers,
                buffer.values,
                buffer.co_values,
                buffer.removes,
                buffer.co_removes,
                buffer.proofs,
            );
            return Ok(self.materialize_topic_buffer(buffer, self.expires_at_ms));
        }

        let expires_at_ms = self.expires_at_ms;
        let witness = RetractionWitness::of(&other);
        let removed = buffer
            .values
            .iter()
            .filter_map(|(value, primary_dot)| match buffer.co_values.get(value) {
                Some(actors) => actors
                    .get(&actor)
                    .copied()
                    .filter(|actor_dot| witness.matches(value, actor_dot))
                    .map(|_| value.clone()),
                None => (primary_dot.version.actor.is_default()
                    && witness.matches(value, primary_dot))
                .then(|| value.clone()),
            })
            .collect::<Vec<_>>();
        for value in removed {
            buffer.remove_by(&value, actor);
        }
        Ok(self.materialize_topic_buffer(buffer, expires_at_ms))
    }

    /// Remove observed data or relay-message payloads.
    pub fn tombstone(&self, other: Self) -> Result<Self> {
        self.validate_same_carrier(&other)?;

        let expires_at_ms = self.expires_at_ms;
        let witness = RetractionWitness::of(&other);

        let mut buffer = self.topic_buffer()?;
        let removed = buffer
            .values
            .iter()
            .filter(|(value, dot)| {
                witness.matches(value, dot)
                    || buffer
                        .co_values
                        .get(*value)
                        .is_some_and(|actors| actors.values().any(|d| witness.matches(value, d)))
            })
            .map(|(value, _)| value.clone())
            .collect::<Vec<_>>();
        removed.iter().for_each(|value| {
            buffer.remove(value);
        });
        Ok(self.materialize_topic_buffer(buffer, expires_at_ms))
    }
}

#[cfg(test)]
mod test_entry;
#[cfg(test)]
mod test_horizon_model;
#[cfg(test)]
mod test_inbox;
