//! Element-level delta summaries and extraction for `AffineStorage` anti-entropy (#1467).
//!
//! For `EntryKind::Data` carriers, each element slot, reset floor, and tombstone carries an
//! independent [`SignedDataMutation`](super::SignedDataMutation) proof. A peer that already holds
//! a divergent placement can send a compact [`EntryDeltaSummary`] (~32 B per held element) so the
//! responder replies with a self-contained delta [`Entry`] containing only missing/updated slots
//! instead of re-transmitting the entire carrier.
//!
//! Algebraic invariant:
//! ```text
//!   join(local, remote.delta_against(local.delta_summary())) == join(local, remote)
//! ```
//! whenever `remote` and `local` are syncable `EntryKind::Data` carriers with matching carrier
//! identity (including distinct session proofs, reset floors, tombstones, and retention bounds).

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Deref;

use bytes::Bytes;
use serde::de::SeqAccess;
use serde::de::Visitor;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use tiny_keccak::Hasher;
use tiny_keccak::Keccak;

use super::provenance::DataProofKey;
use super::provenance::SignedDataMutation;
use super::DataTopicBuffer;
use super::ElementDigest;
use super::Entry;
use super::EntryDot;
use super::EntryKind;
use super::EntryVersion;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;

/// Maximum number of element slot digests carried by one [`EntryDeltaSummary`].
///
/// Covers hot registry carriers (`online_nodes`, `onion_exits`) with ~10x headroom while bounding
/// each wire summary to at most `256 × 32 B = 8 KiB` and capping responder-side synchronous
/// extraction work per entry. Larger carriers omit their summary and fall back cleanly to
/// full-entry reconciliation.
pub const MAX_DELTA_SUMMARY_ELEMENTS: usize = 256;

/// Domain separation prefix for per-element slot state digests (including author proofs).
const SLOT_DIGEST_PREFIX: &[u8] = b"rings-core:entry:delta:slot:v2";
/// Domain separation prefix for carrier metadata (`register`, `co_registers`, `removes`, `co_removes`,
/// and their author proofs).
const META_DIGEST_PREFIX: &[u8] = b"rings-core:entry:delta:meta:v2";

/// Strictly ascending list of `0..=MAX_DELTA_SUMMARY_ELEMENTS` 32-byte element slot digests.
///
/// Enforces cardinality and strict ordering (`s_0 < s_1 < ...`) streamingly during deserialization
/// before allocating beyond [`MAX_DELTA_SUMMARY_ELEMENTS`], enabling `O(log N)` binary search.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SlotDigestList(Vec<[u8; 32]>);

impl SlotDigestList {
    /// Construct a [`SlotDigestList`] iff `slots` has at most [`MAX_DELTA_SUMMARY_ELEMENTS`]
    /// strictly ascending digests.
    pub fn try_from_sorted(slots: Vec<[u8; 32]>) -> Option<Self> {
        if slots.len() > MAX_DELTA_SUMMARY_ELEMENTS {
            return None;
        }
        if slots
            .windows(2)
            .any(|pair| matches!(pair, [left, right] if left >= right))
        {
            return None;
        }
        Some(Self(slots))
    }

    /// Return whether `digest` is present in this sorted list (`O(log N)`).
    pub fn contains(&self, digest: &[u8; 32]) -> bool {
        self.0.binary_search(digest).is_ok()
    }

    /// Borrow the underlying strictly ascending slice.
    pub fn as_slice(&self) -> &[[u8; 32]] {
        &self.0
    }
}

impl Deref for SlotDigestList {
    type Target = [[u8; 32]];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Serialize for SlotDigestList {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

/// Streaming visitor enforcing `len <= MAX_DELTA_SUMMARY_ELEMENTS` and strict ascending order.
struct SlotDigestListVisitor;

impl<'de> Visitor<'de> for SlotDigestListVisitor {
    type Value = SlotDigestList;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "at most {MAX_DELTA_SUMMARY_ELEMENTS} strictly ascending 32-byte slot digests"
        )
    }

    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        if let Some(hint) = seq.size_hint() {
            if hint > MAX_DELTA_SUMMARY_ELEMENTS {
                return Err(serde::de::Error::custom(format!(
                    "delta summary slot count {hint} exceeds max {MAX_DELTA_SUMMARY_ELEMENTS}"
                )));
            }
        }
        let mut out =
            Vec::with_capacity(seq.size_hint().unwrap_or(0).min(MAX_DELTA_SUMMARY_ELEMENTS));
        let mut prev: Option<[u8; 32]> = None;
        while let Some(slot) = seq.next_element::<[u8; 32]>()? {
            if out.len() >= MAX_DELTA_SUMMARY_ELEMENTS {
                return Err(serde::de::Error::custom(format!(
                    "delta summary slot count exceeds max {MAX_DELTA_SUMMARY_ELEMENTS}"
                )));
            }
            if prev.is_some_and(|p| p >= slot) {
                return Err(serde::de::Error::custom(
                    "delta summary slot digests must be strictly ascending",
                ));
            }
            prev = Some(slot);
            out.push(slot);
        }
        Ok(SlotDigestList(out))
    }
}

impl<'de> Deserialize<'de> for SlotDigestList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_seq(SlotDigestListVisitor)
    }
}

/// Compact per-key state summary sent by a requester holding a divergent `EntryKind::Data` carrier
/// so the responder can reply with only missing/updated elements (#1467).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EntryDeltaSummary {
    /// Placement key (`Did`) this summary describes.
    pub key: Did,
    /// Exact 32-byte `ReconcileItem::of_entry` digest of the summarized carrier baseline, echoed
    /// back in `StorageSyncPurpose::DeltaRepair(baseline_digest, request_id)` so the receiver
    /// verifies exact baseline preservation under one `storage_transition` lock (#1467).
    pub baseline_digest: [u8; 32],
    /// Requester-chosen correlation ID (monotonic `SendAdmissionToken::id`, or `0` for reverse
    /// offers) echoed back in `StorageSyncPurpose::DeltaRepair` so stale delayed delta responses
    /// never invalidate a newer pull's cooldown even with an identical `baseline_digest` (#1467).
    pub request_id: u64,
    /// Strictly ascending 32-byte per-element slot digests (`0..=256`).
    pub element_slots: SlotDigestList,
    /// 32-byte Keccak-256 digest of canonical `(register, co_registers, removes, co_removes)`
    /// and their corresponding author proofs.
    pub meta_digest: [u8; 32],
    /// Requester's local retention bound in Unix epoch milliseconds.
    pub expires_at_ms: u128,
    /// Explicitly marks a one-shot full-carrier recovery offer, distinguishing emergency recovery
    /// from a legitimate removal-only summary whose `element_slots` is also empty (#1467).
    pub is_full_fallback: bool,
}

impl EntryDeltaSummary {
    /// Build a one-shot empty-slot fallback summary requesting a full carrier for `(key, request_id)`.
    pub const fn empty_fallback(key: Did, request_id: u64) -> Self {
        Self {
            key,
            baseline_digest: [0_u8; 32],
            request_id,
            element_slots: SlotDigestList(Vec::new()),
            meta_digest: [0_u8; 32],
            expires_at_ms: 0,
            is_full_fallback: true,
        }
    }
}

/// Outcome of comparing a local `EntryKind::Data` carrier against a peer's [`EntryDeltaSummary`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeltaComparison {
    /// Local carrier exceeds [`MAX_DELTA_SUMMARY_ELEMENTS`] or is not a syncable `Data` carrier;
    /// caller should fall back to sending the full entry via `AdditiveRepair`.
    FallbackFull,
    /// Element-level delta extraction completed:
    /// - `delta`: `Some(entry)` when the peer is missing elements, metadata, or a longer retention
    ///   bound; `None` when the peer already dominates this carrier.
    /// - `reverse_summary`: `Some(local_summary)` when the peer's summary indicates state this
    ///   carrier lacks (unseen element slots, differing metadata, or longer retention bound),
    ///   enabling bounded 1-RTT reverse delta convergence even on asymmetric edges.
    Delta {
        /// Minimal proven delta entry for the peer (`None` if peer already dominates local).
        delta: Option<Box<Entry>>,
        /// Local summary to offer back if the peer holds state local lacks.
        reverse_summary: Option<EntryDeltaSummary>,
    },
}

/// Feed one [`EntryVersion`] into `hasher` in canonical big-endian byte order.
fn hash_version(hasher: &mut Keccak, version: EntryVersion) {
    hasher.update(&version.logical_time_ms.to_be_bytes());
    hasher.update(&version.counter.to_be_bytes());
    hasher.update(version.actor.as_bytes());
    hasher.update(version.operation.as_bytes());
}

/// Feed one [`EntryDot`] into `hasher` in canonical big-endian byte order.
fn hash_dot(hasher: &mut Keccak, dot: EntryDot) {
    hash_version(hasher, dot.version);
    hasher.update(&dot.index.to_be_bytes());
}

/// Feed an optional [`SignedDataMutation`] proof into `hasher` so distinct valid delegated session
/// proofs for the same `(slot, dot)` never collide into the same delta digest.
fn hash_optional_proof(hasher: &mut Keccak, proof: Option<&SignedDataMutation>) -> Result<()> {
    match proof {
        Some(mutation) => {
            let wire = rings_codec::serialize(mutation).map_err(Error::CodecSerialize)?;
            hasher.update(&[1]);
            hasher.update(&u32::try_from(wire.len()).unwrap_or(u32::MAX).to_be_bytes());
            hasher.update(&wire);
        }
        None => hasher.update(&[0]),
    }
    Ok(())
}

/// Compute the 32-byte state digest of one element slot `(value, primary_dot, co_dots, add_proofs)`.
///
/// Two replicas hold the exact same element slot iff their payload bytes, primary dot, per-actor
/// co-dots, and corresponding `DataProofKey::Add` proofs all match.
fn element_slot_digest(
    value: &Bytes,
    primary_dot: EntryDot,
    co_dots: Option<&BTreeMap<Did, EntryDot>>,
    proofs: &BTreeMap<DataProofKey, SignedDataMutation>,
) -> Result<[u8; 32]> {
    let value_digest = ElementDigest::of(value);
    let mut hasher = Keccak::v256();
    hasher.update(SLOT_DIGEST_PREFIX);
    hasher.update(&value_digest.0);
    hash_dot(&mut hasher, primary_dot);
    let co_len = co_dots.map_or(0_u32, |m| u32::try_from(m.len()).unwrap_or(u32::MAX));
    hasher.update(&co_len.to_be_bytes());
    if let Some(actors) = co_dots {
        for (actor, dot) in actors {
            hasher.update(actor.as_bytes());
            hash_dot(&mut hasher, *dot);
            hash_optional_proof(
                &mut hasher,
                proofs.get(&DataProofKey::Add(value_digest, *actor)),
            )?;
        }
    }
    let mut out = [0_u8; 32];
    hasher.finalize(&mut out);
    Ok(out)
}

/// Compute the 32-byte digest of a buffer's non-element CRDT metadata
/// (`register`, `co_registers`, `removes`, `co_removes`) and their author proofs.
fn buffer_meta_digest(buffer: &DataTopicBuffer) -> Result<[u8; 32]> {
    let mut hasher = Keccak::v256();
    hasher.update(META_DIGEST_PREFIX);
    match buffer.register {
        Some(ver) => {
            hasher.update(&[1]);
            hash_version(&mut hasher, ver);
        }
        None => hasher.update(&[0]),
    }
    hasher.update(
        &u32::try_from(buffer.co_registers.len())
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
    );
    for (actor, ver) in &buffer.co_registers {
        hasher.update(actor.as_bytes());
        hash_version(&mut hasher, *ver);
        hash_optional_proof(
            &mut hasher,
            buffer.proofs.get(&DataProofKey::Register(*actor)),
        )?;
    }
    hasher.update(
        &u32::try_from(buffer.removes.len())
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
    );
    for (digest, dot) in &buffer.removes {
        hasher.update(&digest.0);
        hash_dot(&mut hasher, *dot);
    }
    hasher.update(
        &u32::try_from(buffer.co_removes.len())
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
    );
    for (digest, actors) in &buffer.co_removes {
        hasher.update(&digest.0);
        hasher.update(
            &u32::try_from(actors.len())
                .unwrap_or(u32::MAX)
                .to_be_bytes(),
        );
        for (actor, dot) in actors {
            hasher.update(actor.as_bytes());
            hash_dot(&mut hasher, *dot);
            hash_optional_proof(
                &mut hasher,
                buffer.proofs.get(&DataProofKey::Remove(*digest, *actor)),
            )?;
        }
    }
    let mut out = [0_u8; 32];
    hasher.finalize(&mut out);
    Ok(out)
}

/// Build the smallest proven single-attribution carrier from `buffer` solely to carry a strictly
/// longer `expires_at_ms` retention bound when every element and metadata slot already matches.
///
/// Retains at most one `(value, actor, dot)` attribution (and its single `Add` proof) rather than
/// all co-authors of a shared value, keeping retention-only deltas bounded in size.
fn minimal_retention_carrier(
    source: &Entry,
    buffer: DataTopicBuffer,
    expires_at_ms: Option<u128>,
) -> Option<Entry> {
    let min_buffer = if let Some((min_value, min_actor, min_dot)) = buffer
        .co_values
        .iter()
        .filter_map(|(value, actors)| {
            actors
                .iter()
                .next()
                .map(|(&actor, &dot)| (value, actor, dot))
        })
        .min_by_key(|(v, _, _)| v.len())
    {
        let mut values = BTreeMap::new();
        values.insert(min_value.clone(), min_dot);
        let mut co_values = BTreeMap::new();
        let mut one_actor = BTreeMap::new();
        one_actor.insert(min_actor, min_dot);
        co_values.insert(min_value.clone(), one_actor);
        DataTopicBuffer::normalize(
            None,
            BTreeMap::new(),
            values,
            co_values,
            BTreeMap::new(),
            BTreeMap::new(),
            buffer.proofs,
        )
    } else if let Some((&actor, &floor)) = buffer.co_registers.iter().next() {
        let mut co_registers = BTreeMap::new();
        co_registers.insert(actor, floor);
        DataTopicBuffer::normalize(
            Some(floor),
            co_registers,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            buffer.proofs,
        )
    } else if let Some((&digest, &actor, &dot)) = buffer
        .co_removes
        .iter()
        .find_map(|(d, actors)| actors.iter().next().map(|(a, dot)| (d, a, dot)))
    {
        let mut removes = BTreeMap::new();
        removes.insert(digest, dot);
        let mut co_removes = BTreeMap::new();
        let mut one_actor = BTreeMap::new();
        one_actor.insert(actor, dot);
        co_removes.insert(digest, one_actor);
        DataTopicBuffer::normalize(
            None,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            removes,
            co_removes,
            buffer.proofs,
        )
    } else {
        return None;
    };
    let carrier = source.materialize_topic_buffer(min_buffer, expires_at_ms);
    carrier.is_syncable_data_carrier().then_some(carrier)
}

impl Entry {
    /// Build a compact [`EntryDeltaSummary`] for this carrier at `placement_key`, or `None` if
    /// this carrier is not a bounded syncable `EntryKind::Data` carrier (caller falls back to a
    /// full-entry pull).
    pub fn delta_summary(&self, placement_key: Did) -> Result<Option<EntryDeltaSummary>> {
        if self.kind != EntryKind::Data
            || !self.is_syncable_data_carrier()
            || self.data.len() > MAX_DELTA_SUMMARY_ELEMENTS
        {
            return Ok(None);
        }
        let buffer = self.topic_buffer()?;
        if buffer.values.len() > MAX_DELTA_SUMMARY_ELEMENTS {
            return Ok(None);
        }
        let mut slots = Vec::with_capacity(buffer.values.len());
        for (value, &dot) in &buffer.values {
            slots.push(element_slot_digest(
                value,
                dot,
                buffer.co_values.get(value),
                &buffer.proofs,
            )?);
        }
        slots.sort_unstable();
        slots.dedup();
        let Some(element_slots) = SlotDigestList::try_from_sorted(slots) else {
            return Ok(None);
        };
        let baseline_digest = crate::algebra::ReconcileItem::of_entry(placement_key, self)?.digest;
        Ok(Some(EntryDeltaSummary {
            key: placement_key,
            baseline_digest,
            request_id: 0,
            element_slots,
            meta_digest: buffer_meta_digest(&buffer)?,
            expires_at_ms: self.expires_at_ms.unwrap_or(0),
            is_full_fallback: false,
        }))
    }

    /// Compare this carrier against `summary` and extract the minimal self-contained delta
    /// [`Entry`] plus an optional reverse summary when the peer holds state this carrier lacks.
    ///
    /// Guards against oversized responders in `O(1)` (`self.data.len() > MAX_DELTA_SUMMARY_ELEMENTS`)
    /// before normalizing or hashing any payload bytes.
    pub fn delta_against(&self, summary: &EntryDeltaSummary) -> Result<DeltaComparison> {
        if self.kind != EntryKind::Data
            || !self.is_syncable_data_carrier()
            || self.data.len() > MAX_DELTA_SUMMARY_ELEMENTS
        {
            return Ok(DeltaComparison::FallbackFull);
        }
        let buffer = self.topic_buffer()?;
        if buffer.values.len() > MAX_DELTA_SUMMARY_ELEMENTS {
            return Ok(DeltaComparison::FallbackFull);
        }
        let local_meta_digest = buffer_meta_digest(&buffer)?;
        let meta_matches = local_meta_digest == summary.meta_digest;
        let local_expires = self.expires_at_ms.unwrap_or(0);

        let mut local_slots = Vec::with_capacity(buffer.values.len());
        let mut delta_values = BTreeMap::new();
        let mut delta_co_values = BTreeMap::new();
        for (value, &dot) in &buffer.values {
            let co_dots = buffer.co_values.get(value);
            let slot = element_slot_digest(value, dot, co_dots, &buffer.proofs)?;
            local_slots.push(slot);
            if !summary.element_slots.contains(&slot) {
                if let Some(actors) = co_dots {
                    delta_co_values.insert(value.clone(), actors.clone());
                }
                delta_values.insert(value.clone(), dot);
            }
        }
        local_slots.sort_unstable();
        local_slots.dedup();

        let reverse_summary =
            self.build_reverse_summary(summary, local_slots, local_meta_digest, local_expires)?;

        let (register, co_registers, removes, co_removes) = if meta_matches {
            (None, BTreeMap::new(), BTreeMap::new(), BTreeMap::new())
        } else {
            (
                buffer.register,
                buffer.co_registers.clone(),
                buffer.removes.clone(),
                buffer.co_removes.clone(),
            )
        };

        let delta_buffer = DataTopicBuffer::normalize(
            register,
            co_registers,
            delta_values,
            delta_co_values,
            removes,
            co_removes,
            buffer.proofs.clone(),
        );

        let is_empty = delta_buffer.values.is_empty()
            && delta_buffer.register.is_none()
            && delta_buffer.co_registers.is_empty()
            && delta_buffer.removes.is_empty()
            && delta_buffer.co_removes.is_empty();

        let delta = if is_empty {
            if local_expires > summary.expires_at_ms {
                match minimal_retention_carrier(self, buffer, self.expires_at_ms) {
                    Some(carrier) => Some(Box::new(carrier)),
                    None => return Ok(DeltaComparison::FallbackFull),
                }
            } else {
                None
            }
        } else {
            let candidate = self.materialize_topic_buffer(delta_buffer, self.expires_at_ms);
            if !candidate.is_syncable_data_carrier() {
                return Ok(DeltaComparison::FallbackFull);
            }
            Some(Box::new(candidate))
        };

        Ok(DeltaComparison::Delta {
            delta,
            reverse_summary,
        })
    }

    /// Build a reverse [`EntryDeltaSummary`] when the requester holds slots, metadata, or a
    /// retention bound that this local carrier does not yet have.
    fn build_reverse_summary(
        &self,
        summary: &EntryDeltaSummary,
        local_slots: Vec<[u8; 32]>,
        local_meta_digest: [u8; 32],
        local_expires: u128,
    ) -> Result<Option<EntryDeltaSummary>> {
        let requester_has_unseen = summary
            .element_slots
            .iter()
            .any(|slot| local_slots.binary_search(slot).is_err())
            || local_meta_digest != summary.meta_digest
            || summary.expires_at_ms > local_expires;
        if !requester_has_unseen {
            return Ok(None);
        }
        let baseline_digest = crate::algebra::ReconcileItem::of_entry(summary.key, self)?.digest;
        Ok(
            SlotDigestList::try_from_sorted(local_slots).map(|element_slots| EntryDeltaSummary {
                key: summary.key,
                baseline_digest,
                request_id: summary.request_id,
                element_slots,
                meta_digest: local_meta_digest,
                expires_at_ms: local_expires,
                is_full_fallback: false,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delegation::DelegateeKey;
    use crate::dht::entry::EntryOperation;
    use crate::dht::reconcile::DeltaSummaries;
    use crate::dht::reconcile::EntryReconcileDeltaRequest;
    use crate::dht::reconcile::EntryReconcileRequest;
    use crate::dht::reconcile::ReconcileContinuation;
    use crate::dht::reconcile::ReconcileScope;
    use crate::dht::reconcile::WantedKeys;
    use crate::dht::reconcile::MAX_DELTA_SUMMARIES_PER_REQUEST;
    use crate::dht::StorageSyncPurpose;
    use crate::ecc::SecretKey;
    use crate::message::types::EntrySync;
    use crate::message::types::EntrySyncReport;
    use crate::message::MessageSigner;

    const TEST_NET: u32 = 1;
    const BASE_MS: u128 = 1_700_000_000_000;

    fn signed_extend(
        topic: &str,
        payload: &[u8],
        seckey: &SecretKey,
        now_ms: u128,
    ) -> Result<Entry> {
        let actor: Did = seckey.address().into();
        let delegatee = DelegateeKey::new_with_seckey_at(seckey, u64::MAX / 2, 0)?;
        let raw = Entry::new(
            Entry::gen_did(topic)?,
            vec![Bytes::copy_from_slice(payload)],
            EntryKind::Data,
        );
        let op = EntryOperation::Extend(raw)
            .stamped(now_ms, actor)?
            .with_author_proofs(actor, MessageSigner::new(&delegatee, TEST_NET), now_ms)?;
        match op {
            EntryOperation::Extend(entry) => Ok(entry),
            _ => unreachable!("extend stays extend"),
        }
    }

    fn signed_overwrite(
        topic: &str,
        payload: &[u8],
        seckey: &SecretKey,
        now_ms: u128,
    ) -> Result<Entry> {
        let actor: Did = seckey.address().into();
        let delegatee = DelegateeKey::new_with_seckey_at(seckey, u64::MAX / 2, 0)?;
        let raw = Entry::new(
            Entry::gen_did(topic)?,
            vec![Bytes::copy_from_slice(payload)],
            EntryKind::Data,
        );
        let op = EntryOperation::Overwrite(raw)
            .stamped(now_ms, actor)?
            .with_author_proofs(actor, MessageSigner::new(&delegatee, TEST_NET), now_ms)?;
        match op {
            EntryOperation::Overwrite(entry) => Ok(entry),
            _ => unreachable!("overwrite stays overwrite"),
        }
    }

    fn apply_signed_tombstone(
        carrier: &Entry,
        payload: &[u8],
        seckey: &SecretKey,
        now_ms: u128,
    ) -> Result<Entry> {
        let actor: Did = seckey.address().into();
        let delegatee = DelegateeKey::new_with_seckey_at(seckey, u64::MAX / 2, 0)?;
        let raw = Entry::new(
            carrier.did,
            vec![Bytes::copy_from_slice(payload)],
            EntryKind::Data,
        );
        let op = EntryOperation::Tombstone(raw)
            .stamped(now_ms, actor)?
            .with_author_proofs(actor, MessageSigner::new(&delegatee, TEST_NET), now_ms)?;
        carrier.operate(now_ms, op, actor)
    }

    #[test]
    fn test_delta_against_extracts_only_missing_and_updated_elements_and_preserves_join(
    ) -> Result<()> {
        let key_a = SecretKey::random();
        let key_b = SecretKey::random();
        let key_c = SecretKey::random();
        let key_d = SecretKey::random();
        let topic = "delta-online-nodes";

        let elem_a = signed_extend(topic, b"node-a-v1", &key_a, BASE_MS)?;
        let elem_b1 = signed_extend(topic, b"node-b-v1", &key_b, BASE_MS + 1_000)?;
        let elem_b2 = signed_extend(topic, b"node-b-v1", &key_b, BASE_MS + 30_000)?;
        let elem_c = signed_extend(topic, b"node-c-v1", &key_c, BASE_MS + 2_000)?;
        let elem_d = signed_extend(topic, b"node-d-v1", &key_d, BASE_MS + 31_000)?;

        let local = elem_a.join(elem_b1)?.join(elem_c)?;
        let remote = elem_a.join(elem_b2)?.join(elem_d)?;

        let placement_key = local.did;
        let summary = local
            .delta_summary(placement_key)?
            .expect("proven data entry yields summary");
        assert_eq!(summary.element_slots.len(), 3);

        let DeltaComparison::Delta {
            delta: Some(delta),
            reverse_summary: Some(rev_summary),
        } = remote.delta_against(&summary)?
        else {
            panic!("expected both forward delta and reverse summary for concurrent writes");
        };
        // Unchanged element A must be omitted from the forward delta.
        assert_eq!(delta.data.len(), 2);
        assert!(!delta.data.contains(&Bytes::from_static(b"node-a-v1")));
        assert!(delta.data.contains(&Bytes::from_static(b"node-b-v1")));
        assert!(delta.data.contains(&Bytes::from_static(b"node-d-v1")));
        assert!(delta.is_syncable_data_carrier());
        let admitted = (*delta).validate_admissible_at(BASE_MS + 32_000, TEST_NET)?;

        let joined_via_delta = local.join(admitted.into_entry())?;
        let joined_via_full = local.join(remote.clone())?;
        assert_eq!(joined_via_delta, joined_via_full);

        // Reverse delta from local back to remote must carry only C (and stale B1 if distinct).
        let DeltaComparison::Delta {
            delta: Some(rev_delta),
            ..
        } = joined_via_delta.delta_against(&rev_summary)?
        else {
            panic!("expected reverse delta carrying C");
        };
        assert!(rev_delta.data.contains(&Bytes::from_static(b"node-c-v1")));
        assert!(!rev_delta.data.contains(&Bytes::from_static(b"node-a-v1")));
        let rev_admitted = (*rev_delta).validate_admissible_at(BASE_MS + 32_000, TEST_NET)?;
        let remote_converged = remote.join(rev_admitted.into_entry())?;
        assert_eq!(remote_converged, joined_via_full);
        Ok(())
    }

    #[test]
    fn test_delta_against_asymmetric_dominance_emits_reverse_summary_with_zero_forward_bytes(
    ) -> Result<()> {
        let key_a = SecretKey::random();
        let key_b = SecretKey::random();
        let topic = "delta-dominance";

        let elem_a = signed_extend(topic, b"node-a", &key_a, BASE_MS)?;
        let elem_b = signed_extend(topic, b"node-b", &key_b, BASE_MS + 5_000)?;

        let local = elem_a.join(elem_b)?;
        let summary = local
            .delta_summary(local.did)?
            .expect("proven data entry yields summary");

        // Identical carrier -> neither forward delta nor reverse summary.
        assert_eq!(local.delta_against(&summary)?, DeltaComparison::Delta {
            delta: None,
            reverse_summary: None,
        });

        // Strictly older subset on responder -> 0 forward bytes, but emits reverse_summary so
        // an asymmetric edge still converges.
        let DeltaComparison::Delta {
            delta: None,
            reverse_summary: Some(rev_summary),
        } = elem_a.delta_against(&summary)?
        else {
            panic!(
                "expected empty forward delta + reverse summary when requester strictly dominates"
            );
        };
        let DeltaComparison::Delta {
            delta: Some(rev_delta),
            reverse_summary: None,
        } = local.delta_against(&rev_summary)?
        else {
            panic!("expected reverse delta containing node-b");
        };
        assert_eq!(rev_delta.data, vec![Bytes::from_static(b"node-b")]);
        let rev_admitted = (*rev_delta).validate_admissible_at(BASE_MS + 6_000, TEST_NET)?;
        assert_eq!(elem_a.join(rev_admitted.into_entry())?, local);
        Ok(())
    }

    #[test]
    fn test_delta_against_propagates_register_reset_and_materialized_tombstone() -> Result<()> {
        let key_a = SecretKey::random();
        let key_b = SecretKey::random();
        let topic = "delta-meta";

        let elem_a = signed_extend(topic, b"a-old", &key_a, BASE_MS)?;
        let elem_b = signed_extend(topic, b"b-keep", &key_b, BASE_MS + 1_000)?;
        let local = elem_a.join(elem_b)?;

        // Remote has an overwrite reset from A AND a materialized tombstone removing b-keep.
        let reset_a = signed_overwrite(topic, b"a-new", &key_a, BASE_MS + 10_000)?;
        let remote_after_reset = local.join(reset_a)?;
        let remote =
            apply_signed_tombstone(&remote_after_reset, b"b-keep", &key_b, BASE_MS + 11_000)?;
        assert!(!remote.crdt.tombstones.is_empty());
        assert!(!remote.data.contains(&Bytes::from_static(b"b-keep")));

        let summary = local
            .delta_summary(local.did)?
            .expect("proven data entry yields summary");
        let DeltaComparison::Delta {
            delta: Some(delta), ..
        } = remote.delta_against(&summary)?
        else {
            panic!("meta_digest differs so reset + tombstone must be sent");
        };
        assert!(!delta.crdt.tombstones.is_empty());
        let admitted = (*delta).validate_admissible_at(BASE_MS + 12_000, TEST_NET)?;

        let joined_via_delta = local.join(admitted.into_entry())?;
        let joined_via_full = local.join(remote)?;
        assert!(!joined_via_delta
            .data
            .contains(&Bytes::from_static(b"b-keep")));
        assert!(joined_via_delta
            .data
            .contains(&Bytes::from_static(b"a-new")));
        assert_eq!(joined_via_delta, joined_via_full);
        Ok(())
    }

    #[test]
    fn test_delta_against_propagates_longer_retention_bound_on_matching_slots() -> Result<()> {
        let key_a = SecretKey::random();
        let key_b = SecretKey::random();
        let topic = "delta-retention";

        // Multi-author element: two writers attest the exact same payload bytes.
        let elem_a = signed_extend(topic, b"same-payload", &key_a, BASE_MS)?;
        let elem_b = signed_extend(topic, b"same-payload", &key_b, BASE_MS + 500)?;
        let local = elem_a.join(elem_b)?;
        assert_eq!(local.crdt.proofs.len(), 2);

        let mut remote = local.clone();
        remote.expires_at_ms = Some(local.expires_at_ms.unwrap_or(0) + 60_000);

        let summary = local
            .delta_summary(local.did)?
            .expect("proven data entry yields summary");
        let DeltaComparison::Delta {
            delta: Some(delta),
            reverse_summary: None,
        } = remote.delta_against(&summary)?
        else {
            panic!("longer retention bound must emit a minimal proven carrier");
        };
        assert_eq!(delta.expires_at_ms, remote.expires_at_ms);
        // Must retain only ONE proven attribution instead of copying all co-authors.
        assert_eq!(delta.crdt.proofs.len(), 1);
        let admitted = (*delta).validate_admissible_at(BASE_MS + 1_000, TEST_NET)?;
        let joined = local.join(admitted.into_entry())?;
        assert_eq!(joined, local.join(remote)?);
        Ok(())
    }

    #[test]
    fn test_delta_against_distinguishes_distinct_delegated_session_proofs_for_same_dot(
    ) -> Result<()> {
        let key_a = SecretKey::random();
        let actor: Did = key_a.address().into();
        let session_1 = DelegateeKey::new_with_seckey_at(&key_a, u64::MAX / 2, 0)?;
        let session_2 = DelegateeKey::new_with_seckey_at(&key_a, u64::MAX / 2, 0)?;
        let topic = "delta-distinct-proof";

        let stamped = EntryOperation::Extend(Entry::new(
            Entry::gen_did(topic)?,
            vec![Bytes::from_static(b"same-item")],
            EntryKind::Data,
        ))
        .stamped(BASE_MS, actor)?;

        let EntryOperation::Extend(local) = stamped.clone().with_author_proofs(
            actor,
            MessageSigner::new(&session_1, TEST_NET),
            BASE_MS,
        )?
        else {
            unreachable!();
        };
        let EntryOperation::Extend(remote) =
            stamped.with_author_proofs(actor, MessageSigner::new(&session_2, TEST_NET), BASE_MS)?
        else {
            unreachable!();
        };
        assert_ne!(local.crdt.proofs, remote.crdt.proofs);

        let summary = local
            .delta_summary(local.did)?
            .expect("proven data entry yields summary");
        let DeltaComparison::Delta {
            delta: Some(delta),
            reverse_summary: Some(_),
        } = remote.delta_against(&summary)?
        else {
            panic!("distinct proofs for same dot must not collide in slot digest");
        };
        let admitted = (*delta).validate_admissible_at(BASE_MS + 1_000, TEST_NET)?;
        assert_eq!(local.join(admitted.into_entry())?, local.join(remote)?);
        Ok(())
    }

    #[test]
    fn test_wire_bounds_and_postcard_backward_compat_tags() -> Result<()> {
        // SlotDigestList rejects duplicates, unsorted, and > MAX_DELTA_SUMMARY_ELEMENTS.
        let dup = vec![[1_u8; 32], [1_u8; 32]];
        let dup_wire = rings_codec::serialize(&dup).expect("serialize raw vec");
        assert!(rings_codec::deserialize::<SlotDigestList>(&dup_wire).is_err());

        let unsorted = vec![[2_u8; 32], [1_u8; 32]];
        let unsorted_wire = rings_codec::serialize(&unsorted).expect("serialize raw vec");
        assert!(rings_codec::deserialize::<SlotDigestList>(&unsorted_wire).is_err());

        let oversized: Vec<[u8; 32]> = (0..=MAX_DELTA_SUMMARY_ELEMENTS)
            .map(|i| {
                let mut b = [0_u8; 32];
                b[24..32].copy_from_slice(&(i as u64).to_be_bytes());
                b
            })
            .collect();
        let oversized_wire = rings_codec::serialize(&oversized).expect("serialize raw vec");
        assert!(rings_codec::deserialize::<SlotDigestList>(&oversized_wire).is_err());

        // DeltaSummaries rejects > MAX_DELTA_SUMMARIES_PER_REQUEST.
        let too_many: Vec<EntryDeltaSummary> = (1..=(MAX_DELTA_SUMMARIES_PER_REQUEST + 1))
            .map(|i| EntryDeltaSummary {
                key: Did::from(i as u32),
                baseline_digest: [0_u8; 32],
                request_id: 0,
                element_slots: SlotDigestList::default(),
                meta_digest: [0_u8; 32],
                expires_at_ms: 0,
                is_full_fallback: false,
            })
            .collect();
        let too_many_wire = rings_codec::serialize(&too_many).expect("serialize raw vec");
        assert!(rings_codec::deserialize::<DeltaSummaries>(&too_many_wire).is_err());

        // Existing postcard enum tags must remain 0 and 1; new variants append at tag 2.
        assert_eq!(
            rings_codec::serialize(&StorageSyncPurpose::OwnershipHandoff).expect("serialize"),
            vec![0]
        );
        assert_eq!(
            rings_codec::serialize(&StorageSyncPurpose::AdditiveRepair).expect("serialize"),
            vec![1]
        );
        let delta_tag_wire =
            rings_codec::serialize(&StorageSyncPurpose::DeltaRepair([7_u8; 32], 1, false))
                .expect("serialize");
        assert_eq!(delta_tag_wire.first().copied(), Some(2));

        let rev_offer_wire =
            rings_codec::serialize(&EntrySync::DeltaReverseOffer(DeltaSummaries::default()))
                .expect("serialize");
        assert_eq!(rev_offer_wire.first().copied(), Some(2));

        let req = EntryReconcileRequest {
            scope: ReconcileScope::AffineStorage,
            target_fingerprint: crate::algebra::SetFingerprint::EMPTY,
            wanted_keys: WantedKeys::try_from_vec(vec![Did::from(7_u32)])?,
            continuation: ReconcileContinuation::Complete,
        };
        let old_wire = rings_codec::serialize(&EntrySyncReport::ReconcileRequest(req.clone()))
            .expect("serialize");
        assert_eq!(old_wire.first().copied(), Some(1));

        let delta_req = EntryReconcileDeltaRequest {
            base: req,
            summaries: DeltaSummaries::default(),
        };
        let new_wire =
            rings_codec::serialize(&EntrySyncReport::ReconcileDeltaRequest(delta_req.clone()))
                .expect("serialize");
        assert_eq!(new_wire.first().copied(), Some(2));
        let decoded: EntrySyncReport = rings_codec::deserialize(&new_wire).expect("deserialize");
        match decoded {
            EntrySyncReport::ReconcileDeltaRequest(got) => assert_eq!(got, delta_req),
            _ => panic!("expected ReconcileDeltaRequest"),
        }
        Ok(())
    }
}
