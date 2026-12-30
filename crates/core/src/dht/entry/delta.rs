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
//! identity (up to retention-only differences when every element and metadata slot already matches).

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

use super::DataTopicBuffer;
use super::ElementDigest;
use super::Entry;
use super::EntryDot;
use super::EntryKind;
use super::EntryVersion;
use super::PlacedEntry;
use crate::dht::reconcile::DeltaSummaries;
use crate::dht::Did;
use crate::error::Result;

/// Maximum number of element slot digests carried by one [`EntryDeltaSummary`].
///
/// Covers hot registry carriers (`online_nodes`, `onion_exits`) with ~10x headroom while bounding
/// each wire summary to at most `256 × 32 B = 8 KiB`. Larger carriers omit their summary and fall
/// back cleanly to full-entry reconciliation.
pub const MAX_DELTA_SUMMARY_ELEMENTS: usize = 256;

/// Domain separation prefix for per-element slot state digests.
const SLOT_DIGEST_PREFIX: &[u8] = b"rings-core:entry:delta:slot:v1";
/// Domain separation prefix for carrier metadata (`register`, `co_registers`, `removes`, `co_removes`).
const META_DIGEST_PREFIX: &[u8] = b"rings-core:entry:delta:meta:v1";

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
    /// Strictly ascending 32-byte per-element slot digests (`0..=256`).
    pub element_slots: SlotDigestList,
    /// 32-byte Keccak-256 digest of canonical `(register, co_registers, removes, co_removes)`.
    pub meta_digest: [u8; 32],
    /// Requester's local retention bound in Unix epoch milliseconds.
    pub expires_at_ms: u128,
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

/// Compute the 32-byte state digest of one element slot `(value, primary_dot, actor_dots)`.
///
/// Two replicas hold the exact same element slot iff their payload bytes, primary dot, and
/// per-actor co-dots all match (up to Keccak-256 collision resistance).
fn element_slot_digest(
    value: &Bytes,
    primary_dot: EntryDot,
    co_dots: Option<&BTreeMap<Did, EntryDot>>,
) -> [u8; 32] {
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
        }
    }
    let mut out = [0_u8; 32];
    hasher.finalize(&mut out);
    out
}

/// Compute the 32-byte digest of a buffer's non-element CRDT metadata
/// (`register`, `co_registers`, `removes`, `co_removes`).
fn buffer_meta_digest(buffer: &DataTopicBuffer) -> [u8; 32] {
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
        }
    }
    let mut out = [0_u8; 32];
    hasher.finalize(&mut out);
    out
}

impl Entry {
    /// Build a compact [`EntryDeltaSummary`] for this carrier at `placement_key`, or `None` if
    /// this carrier is not a bounded syncable `EntryKind::Data` carrier (caller falls back to a
    /// full-entry pull).
    pub fn delta_summary(&self, placement_key: Did) -> Result<Option<EntryDeltaSummary>> {
        if self.kind != EntryKind::Data || !self.is_syncable_data_carrier() {
            return Ok(None);
        }
        let buffer = self.topic_buffer()?;
        if buffer.values.len() > MAX_DELTA_SUMMARY_ELEMENTS {
            return Ok(None);
        }
        let mut slots: Vec<[u8; 32]> = buffer
            .values
            .iter()
            .map(|(value, &dot)| element_slot_digest(value, dot, buffer.co_values.get(value)))
            .collect();
        slots.sort_unstable();
        slots.dedup();
        let Some(element_slots) = SlotDigestList::try_from_sorted(slots) else {
            return Ok(None);
        };
        Ok(Some(EntryDeltaSummary {
            key: placement_key,
            element_slots,
            meta_digest: buffer_meta_digest(&buffer),
            expires_at_ms: self.expires_at_ms.unwrap_or(0),
        }))
    }

    /// Extract the minimal self-contained delta [`Entry`] containing only elements and metadata
    /// that `summary` does not already hold.
    ///
    /// Returns:
    /// - `Ok(None)` when the requester already holds every element, reset floor, and tombstone of
    ///   `self` (0 bytes need to be transferred).
    /// - `Ok(Some(delta))` with a valid, cryptographically proven `Entry` satisfying
    ///   `join(local, delta) == join(local, self)`.
    /// - Falls back to `Ok(Some(self.clone()))` for non-`Data` or non-syncable carriers.
    pub fn delta_against(&self, summary: &EntryDeltaSummary) -> Result<Option<Entry>> {
        if self.kind != EntryKind::Data || !self.is_syncable_data_carrier() {
            return Ok(Some(self.clone()));
        }
        let buffer = self.topic_buffer()?;
        let meta_matches = buffer_meta_digest(&buffer) == summary.meta_digest;

        let mut delta_values = BTreeMap::new();
        let mut delta_co_values = BTreeMap::new();
        for (value, dot) in buffer.values {
            let co_dots = buffer.co_values.get(&value);
            let slot = element_slot_digest(&value, dot, co_dots);
            if !summary.element_slots.contains(&slot) {
                if let Some(actors) = co_dots {
                    delta_co_values.insert(value.clone(), actors.clone());
                }
                delta_values.insert(value, dot);
            }
        }

        let (register, co_registers, removes, co_removes) = if meta_matches {
            (None, BTreeMap::new(), BTreeMap::new(), BTreeMap::new())
        } else {
            (
                buffer.register,
                buffer.co_registers,
                buffer.removes,
                buffer.co_removes,
            )
        };

        let delta_buffer = DataTopicBuffer::normalize(
            register,
            co_registers,
            delta_values,
            delta_co_values,
            removes,
            co_removes,
            buffer.proofs,
        );

        let is_empty = delta_buffer.values.is_empty()
            && delta_buffer.register.is_none()
            && delta_buffer.co_registers.is_empty()
            && delta_buffer.removes.is_empty()
            && delta_buffer.co_removes.is_empty();
        if is_empty {
            return Ok(None);
        }

        let delta = self.materialize_topic_buffer(delta_buffer, self.expires_at_ms);
        if !delta.is_syncable_data_carrier() {
            return Ok(Some(self.clone()));
        }
        Ok(Some(delta))
    }
}

/// Partition `copies` into `(full_copies, delta_copies)` using optional requester `summaries`.
///
/// Only `EntryKind::Data` placements with a matching [`EntryDeltaSummary`] are reduced via
/// [`Entry::delta_against`] into `delta_copies` (or omitted when the requester already dominates
/// the responder); all other placements stay in `full_copies`.
pub(crate) fn partition_delta_copies(
    copies: Vec<PlacedEntry>,
    summaries: Option<&DeltaSummaries>,
) -> Result<(Vec<PlacedEntry>, Vec<PlacedEntry>)> {
    let Some(summaries) = summaries else {
        return Ok((copies, Vec::new()));
    };
    let mut full_copies = Vec::new();
    let mut delta_copies = Vec::new();
    for placed in copies {
        if placed.entry.kind == EntryKind::Data {
            if let Some(summary) = summaries.get(placed.key) {
                if let Some(delta) = placed.entry.delta_against(summary)? {
                    delta_copies.push(PlacedEntry::new(placed.key, delta));
                }
                continue;
            }
        }
        full_copies.push(placed);
    }
    Ok((full_copies, delta_copies))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delegation::DelegateeKey;
    use crate::dht::entry::EntryOperation;
    use crate::dht::reconcile::EntryReconcileDeltaRequest;
    use crate::dht::reconcile::EntryReconcileRequest;
    use crate::dht::reconcile::ReconcileContinuation;
    use crate::dht::reconcile::ReconcileScope;
    use crate::dht::reconcile::WantedKeys;
    use crate::dht::reconcile::MAX_DELTA_SUMMARIES_PER_REQUEST;
    use crate::dht::StorageSyncPurpose;
    use crate::ecc::SecretKey;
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

    fn signed_tombstone(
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
        let op = EntryOperation::Tombstone(raw)
            .stamped(now_ms, actor)?
            .with_author_proofs(actor, MessageSigner::new(&delegatee, TEST_NET), now_ms)?;
        match op {
            EntryOperation::Tombstone(entry) => Ok(entry),
            _ => unreachable!("tombstone stays tombstone"),
        }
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

        let delta = remote
            .delta_against(&summary)?
            .expect("remote has updated B and new D");
        // Unchanged element A must be omitted from the delta.
        assert_eq!(delta.data.len(), 2);
        assert!(!delta.data.contains(&Bytes::from_static(b"node-a-v1")));
        assert!(delta.data.contains(&Bytes::from_static(b"node-b-v1")));
        assert!(delta.data.contains(&Bytes::from_static(b"node-d-v1")));
        // Delta must be self-contained and pass full receiver admission.
        assert!(delta.is_syncable_data_carrier());
        let admitted = delta.validate_admissible_at(BASE_MS + 32_000, TEST_NET)?;

        let joined_via_delta = local.join(admitted.into_entry())?;
        let joined_via_full = local.join(remote)?;
        assert_eq!(joined_via_delta, joined_via_full);
        Ok(())
    }

    #[test]
    fn test_delta_against_returns_none_when_requester_dominates_or_matches() -> Result<()> {
        let key_a = SecretKey::random();
        let key_b = SecretKey::random();
        let topic = "delta-dominance";

        let elem_a = signed_extend(topic, b"node-a", &key_a, BASE_MS)?;
        let elem_b = signed_extend(topic, b"node-b", &key_b, BASE_MS + 5_000)?;

        let local = elem_a.join(elem_b)?;
        let summary = local
            .delta_summary(local.did)?
            .expect("proven data entry yields summary");

        // Identical carrier -> 0 bytes.
        assert!(local.delta_against(&summary)?.is_none());
        // Strictly older subset on responder -> 0 bytes.
        assert!(elem_a.delta_against(&summary)?.is_none());
        Ok(())
    }

    #[test]
    fn test_delta_against_propagates_register_reset_and_tombstone_metadata() -> Result<()> {
        let key_a = SecretKey::random();
        let key_b = SecretKey::random();
        let topic = "delta-meta";

        let elem_a = signed_extend(topic, b"a-old", &key_a, BASE_MS)?;
        let elem_b = signed_extend(topic, b"b-keep", &key_b, BASE_MS + 1_000)?;
        let local = elem_a.join(elem_b)?;

        // Remote has an overwrite reset from A plus a tombstone of b-keep from B.
        let reset_a = signed_overwrite(topic, b"a-new", &key_a, BASE_MS + 10_000)?;
        let tomb_b = signed_tombstone(topic, b"b-keep", &key_b, BASE_MS + 11_000)?;
        let remote = local.join(reset_a)?.join(tomb_b)?;

        let summary = local
            .delta_summary(local.did)?
            .expect("proven data entry yields summary");
        let delta = remote
            .delta_against(&summary)?
            .expect("meta_digest differs so reset + tombstone must be sent");
        let admitted = delta.validate_admissible_at(BASE_MS + 12_000, TEST_NET)?;

        let joined_via_delta = local.join(admitted.into_entry())?;
        let joined_via_full = local.join(remote)?;
        assert_eq!(joined_via_delta, joined_via_full);
        Ok(())
    }

    #[test]
    fn test_partition_delta_copies_never_treats_relay_message_as_delta() -> Result<()> {
        let relay_key = Did::from(0x42_u32);
        let relay_entry = Entry::new(
            relay_key,
            vec![Bytes::from_static(b"mail")],
            EntryKind::RelayMessage,
        );
        let summary = EntryDeltaSummary {
            key: relay_key,
            element_slots: SlotDigestList::default(),
            meta_digest: [0_u8; 32],
            expires_at_ms: 0,
        };
        let summaries = DeltaSummaries::try_from_sorted(vec![summary]).expect("valid summary");
        let (full, delta) = partition_delta_copies(
            vec![PlacedEntry::new(relay_key, relay_entry.clone())],
            Some(&summaries),
        )?;
        assert_eq!(full.len(), 1);
        assert!(delta.is_empty());
        assert_eq!(full[0].entry, relay_entry);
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
                element_slots: SlotDigestList::default(),
                meta_digest: [0_u8; 32],
                expires_at_ms: 0,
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
        assert_eq!(
            rings_codec::serialize(&StorageSyncPurpose::DeltaRepair).expect("serialize"),
            vec![2]
        );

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
