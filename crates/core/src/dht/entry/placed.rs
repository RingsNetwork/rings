//! Affine placement wrappers, lookup evidence, and sync acknowledgements for [`Entry`].

use serde::Deserialize;
use serde::Serialize;

use super::Entry;
use super::EntryKind;
use super::EntryOperation;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;

/// Enforce that `placement` lies in the affine replica set of a carrier of `kind` identified
/// by `entry_key`: the set has `kind.replication(redundancy)` keys, one for a relay inbox. The
/// error names the rejected carrier as `what`.
pub(super) fn validate_affine_placement(
    entry_key: Did,
    placement: Did,
    kind: EntryKind,
    redundancy: u16,
    what: &'static str,
) -> Result<()> {
    if entry_key
        .rotate_affine(kind.replication(redundancy))?
        .contains(&placement)
    {
        return Ok(());
    }

    Err(Error::InvalidMessage(format!(
        "{what} targets a placement outside the entry's affine replica set"
    )))
}

/// A storage operation targeted at one concrete affine placement key.
///
/// Invariant: `placement` must be one of the affine replica keys derived from
/// the operation's entry DID under the replication its kind gets from the
/// receiver's configured storage redundancy (a relay inbox has one placement,
/// its DID). The sender may choose a replica from that set, but cannot choose
/// where the replica set itself lives.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacedEntryOperation {
    /// Placement key that must receive the operation.
    pub placement: Did,
    /// Operation to apply at `placement`.
    pub op: EntryOperation,
    /// Whether the owner that applies or refuses the operation at `placement` reports it to the
    /// operation's origin (`message::types::store_report`, #866).
    pub report: bool,
}

impl PlacedEntryOperation {
    /// Return the entry identity carried by this operation.
    pub fn entry_key(&self) -> Result<Did> {
        self.op.did()
    }

    /// Enforce that `placement` belongs to the operation's entry.
    pub fn validate_placement(&self, redundancy: u16) -> Result<()> {
        validate_affine_placement(
            self.entry_key()?,
            self.placement,
            self.op.kind(),
            redundancy,
            "placed entry operation",
        )
    }
}

/// An [`Entry`] paired with its Chord placement key.
///
/// `key` is the DHT storage location. `entry.did` is the resource identity. These two
/// values may differ for redundant replicas.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlacedEntry {
    /// The key used to place this value in DHT storage.
    pub key: Did,
    /// The stored entry value.
    pub entry: Entry,
    /// Local custody incarnation observed when this entry was queued for hand-off.
    #[serde(skip)]
    custody_incarnation: Option<u64>,
}

impl PartialEq for PlacedEntry {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.entry == other.entry
    }
}

impl Eq for PlacedEntry {}

impl PlacedEntry {
    /// Pair an entry value with the key where it is stored.
    pub fn new(key: Did, entry: Entry) -> Self {
        Self {
            key,
            entry,
            custody_incarnation: None,
        }
    }

    /// Attach the local custody incarnation observed when this entry was queued for hand-off.
    pub(crate) fn with_custody_incarnation(mut self, incarnation: u64) -> Self {
        self.custody_incarnation = Some(incarnation);
        self
    }

    /// The local custody incarnation observed when this entry was queued for hand-off, if any.
    pub(crate) const fn custody_incarnation(&self) -> Option<u64> {
        self.custody_incarnation
    }

    /// Semilattice join of two [`PlacedEntry`] values targeting the same placement key `key` and
    /// carrier identity `(entry.kind, entry.did)`.
    ///
    /// Law: over a fixed placement fibre `(key, entry.kind, entry.did)`, [`PlacedEntry`] is the
    /// product join-semilattice `(Entry, Entry::join) × (Option<u64>, max)`.
    pub(crate) fn join(&self, other: Self) -> Result<Self> {
        if self.key != other.key {
            return Err(Error::EntryDidNotEqual);
        }
        Ok(Self {
            key: self.key,
            entry: self.entry.join(other.entry)?,
            custody_incarnation: self.custody_incarnation.max(other.custody_incarnation),
        })
    }

    /// Enforce that `key` belongs to `entry.did`'s affine replica set.
    pub fn validate_placement(&self, redundancy: u16) -> Result<()> {
        validate_affine_placement(
            self.entry.did,
            self.key,
            self.entry.kind,
            redundancy,
            "synced placed entry",
        )
    }
}

impl crate::algebra::PartialJoinSemilattice for PlacedEntry {
    type Error = Error;

    fn try_join(self, other: Self) -> Result<Self> {
        PlacedEntry::join(&self, other)
    }
}

/// Durable-storage acknowledgement for an entry hand-off delta.
///
/// `key` is the placement key updated by the receiver. `entry` is the copied
/// delta that the receiver joined into its local least upper bound. Before
/// deleting, the sender compares the copied value with its current local value,
/// both normalized and projected by [`Entry::retired_at`] at the sender's clock,
/// and verifies that the acknowledgement is bound to the current local custody
/// incarnation of that storage slot; if the sender has observed any newer durable
/// delta or custody re-acquisition meanwhile, deletion is skipped.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncedEntryAck {
    /// The placement key durably persisted by the sync receiver.
    pub key: Did,
    /// The copied value the sync receiver durably joined.
    pub entry: Entry,
    /// Local custody incarnation that emitted the hand-off this acknowledgement confirms.
    #[serde(skip)]
    custody_incarnation: u64,
}

impl PartialEq for SyncedEntryAck {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.entry == other.entry
    }
}

impl Eq for SyncedEntryAck {}

impl SyncedEntryAck {
    /// Witness that `entry` was durably joined at `key`.
    pub fn new(key: Did, entry: Entry) -> Self {
        Self {
            key,
            entry,
            custody_incarnation: 0,
        }
    }

    /// Bind this acknowledgement to the sender's local custody incarnation `incarnation`.
    pub(crate) fn with_custody_incarnation(mut self, incarnation: u64) -> Self {
        self.custody_incarnation = incarnation;
        self
    }

    /// The sender's local custody incarnation bound to this acknowledgement.
    pub(crate) const fn custody_incarnation(&self) -> u64 {
        self.custody_incarnation
    }

    /// Returns whether this ack proves that `local` equals the copied value at the clock
    /// `now_ms`.
    ///
    /// Pre: both the copied value and `local` are normalized, and `local` is already projected
    /// at `now_ms`: `local` is the live stored value a storage read returns, and the copy is
    /// admitted only equal to one the sender took from its own storage.
    /// Post: the comparison is on both values projected to the element horizon at `now_ms`
    /// ([`Entry::retired_at`]), so an element or remove that merely crossed its horizon between
    /// the copy and the ack is not mistaken for a newer write: the copy was projected at an
    /// earlier clock, and projecting it again at `now_ms` yields what `local` is when nothing
    /// was written meanwhile. It computes no digest.
    pub fn confirms_local_value(&self, local: &Entry, now_ms: u128) -> bool {
        self.entry.clone().retired_at(now_ms).eq(local)
    }
}

/// A lookup request for a concrete placement of an entry identity.
///
/// `resource` is `id(e)`. `placement` is one element of
/// `place(resource, REDUNDANT)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryLookupKey {
    /// Entry identity being searched.
    pub resource: Did,
    /// Placement key being interrogated.
    pub placement: Did,
}

impl EntryLookupKey {
    /// Pair an entry identity with one of its placement keys.
    pub fn new(resource: Did, placement: Did) -> Self {
        Self {
            resource,
            placement,
        }
    }
}

/// A placement key observed missing during lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PlacementMiss {
    /// Placement key whose responsible owner returned `None`.
    pub key: Did,
    /// Owner that was responsible for `key` when the miss was observed.
    pub owner: Did,
}

impl PlacementMiss {
    /// Witness that `owner` was queried for `key` and did not have the entry.
    pub fn new(key: Did, owner: Did) -> Self {
        Self { key, owner }
    }
}

/// A successful lookup result plus the missing placements observed before it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryLookupEvidence {
    /// Entry found by the lookup.
    pub entry: Entry,
    /// Placement misses observed as part of the same lookup.
    pub misses: Vec<PlacementMiss>,
}

impl EntryLookupEvidence {
    /// Construct lookup evidence.
    pub fn new(entry: Entry, misses: Vec<PlacementMiss>) -> Self {
        Self { entry, misses }
    }
}
