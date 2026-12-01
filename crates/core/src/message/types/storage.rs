//! Unified CRDT [`Entry`] storage and relay-custody wire messages.
//!
//! All replicated state in Rings (`EntryKind::Data` and `EntryKind::RelayMessage`) shares one
//! bounded CRDT [`Entry`] algebra. This module factors **placement mode** (`Affine` vs
//! `RelayCustody`) from **storage transition** (`Query`, `Mutate`, `Sync`, and `RelayCustodyRoute`):
//!
//! - [`EntryQuery`] / [`EntryQueryReport`]: affine placement lookup vs recipient relay-inbox fetch.
//! - [`EntryMutate`] / [`EntryMutateReport`]: placed CRDT write / relay-chain hold replication and
//!   unified [`OperationDigest`] + [`StoreOutcome`] acknowledgements (`#777`, `#866`).
//! - [`EntrySync`] / [`EntrySyncReport`]: ownership-handoff / additive-repair batch push and
//!   custody-chain digest anti-entropy.
//! - [`RelayCustodyRoute`]: age-gate custody declarations, previous-holder propagation across
//!   storage-less runs (`#777`), and owner-routed holder resolution (`#1045`, `#1182`).

use serde::Deserialize;
use serde::Serialize;

use crate::dht::entry::Entry;
use crate::dht::entry::EntryOperation;
use crate::dht::entry::PlacedEntry;
use crate::dht::entry::PlacedEntryOperation;
use crate::dht::entry::PlacementMiss;
use crate::dht::entry::SyncedEntryAck;
use crate::dht::Did;
use crate::dht::PreviousHolder;
use crate::dht::RelayCustody;
use crate::dht::StorageSyncDelivery;
use crate::dht::StorageSyncDestination;
use crate::dht::StorageSyncPurpose;
use crate::ecc::keccak256;
use crate::error::Error;
use crate::error::Result;

/// Digest of a stamped [`EntryOperation`] as its origin sent it: Keccak-256 of its wire encoding.
///
/// Shared across affine store reports ([`EntryMutateReport::Affine`]) and relay-custody hold
/// replication and acknowledgements ([`EntryMutate::RelayReplica`],
/// [`EntryMutateReport::RelayCustody`]): a resend is byte-identical, so every placement or chain
/// member names one stamped operation by a single digest.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct OperationDigest([u8; 32]);

impl OperationDigest {
    /// Compute the Keccak-256 digest of `operation`'s wire encoding.
    pub(crate) fn of(operation: &EntryOperation) -> Result<Self> {
        let wire = rings_codec::serialize(operation).map_err(Error::CodecSerialize)?;
        Ok(Self(keccak256(&wire)))
    }
}

/// Outcome of applying a reported [`EntryOperation`] at an affine owner or relay-custody member.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub enum StoreOutcome {
    /// The owner or custody chain applied and holds the operation.
    Stored,
    /// The target refused the operation under its local ownership or custody view.
    Refused,
}

/// Remote query for a replicated DHT [`Entry`].
#[derive(Debug, Deserialize, Serialize, Clone)]
pub enum EntryQuery {
    /// Interrogate one affine CRDT placement (`placement`) of `resource` at `redundancy`.
    Affine {
        /// Entry identity being searched.
        resource: Did,
        /// Placement key being interrogated.
        placement: Did,
        /// Redundancy used by the requester for read-repair after a hit.
        redundancy: u16,
    },
    /// Fetch the authenticated origin's live relay inbox from a custody member.
    RelayInbox,
}

impl EntryQuery {
    /// Construct an affine placement query.
    pub const fn affine(resource: Did, placement: Did, redundancy: u16) -> Self {
        Self::Affine {
            resource,
            placement,
            redundancy,
        }
    }
}

/// Affine lookup report payload carried by [`EntryQueryReport::Affine`].
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct FoundEntry {
    /// Single entry stored for [`Self::resource`], or `None` on a placement miss.
    pub data: Option<Entry>,
    /// Placement misses observed while answering [`EntryQuery::Affine`].
    pub misses: Vec<PlacementMiss>,
    /// Entry identity searched by the requester.
    pub resource: Did,
    /// Redundancy used by the requester for read-repair after this hit.
    pub redundancy: u16,
}

impl FoundEntry {
    /// Returns the validated single entry carried by this response.
    ///
    /// Post: `Ok(None)` iff this is a miss-only response.
    /// Post: `Ok(Some(_))` iff this response carries an entry whose DID equals [`Self::resource`].
    pub(crate) fn single_entry(&self) -> Result<Option<&Entry>> {
        match &self.data {
            None => Ok(None),
            Some(entry) if entry.did == self.resource => Ok(Some(entry)),
            Some(_) => Err(Error::InvalidMessage(
                "FoundEntry entry DID does not match searched resource".to_string(),
            )),
        }
    }
}

/// Response to an [`EntryQuery`].
#[derive(Debug, Deserialize, Serialize, Clone)]
pub enum EntryQueryReport {
    /// Affine storage lookup hit or miss evidence.
    Affine(FoundEntry),
    /// Relay custody member's live inbox carrier for the authenticated requester.
    RelayInbox {
        /// The live carrier, or `None` when the member holds no mail for the requester.
        inbox: Option<Entry>,
    },
}

/// Remote mutation of a replicated DHT [`Entry`].
#[derive(Debug, Deserialize, Serialize, Clone)]
pub enum EntryMutate {
    /// Placed CRDT operation (affine data write or initial relay-inbox hold/tombstone).
    Placed(PlacedEntryOperation),
    /// Relay-chain hold replication down the custody chain (`#777`, `Law (Chain replication)`).
    RelayReplica {
        /// Digest of the stamped hold operation.
        digest: OperationDigest,
        /// Stamped hold bytes on first forward or resend after refusal, or `None` on digest-only re-forward.
        hold: Option<EntryOperation>,
    },
}

/// Outcome report for an [`EntryMutate`].
///
/// Law (one report): an affine owner reports an operation received with `report = true` from
/// another node at most once per receipt ([`Self::Affine`]); a relay custody member acknowledges
/// (`StoreOutcome::Stored`) once the rest of the custody chain holds `hold` or refuses
/// (`StoreOutcome::Refused`) when its view does not admit `hold` or lacks its bytes
/// ([`Self::RelayCustody`]).
#[derive(Debug, Deserialize, Serialize, Clone)]
pub enum EntryMutateReport {
    /// Affine placement owner's store outcome report (`#866`).
    Affine {
        /// Digest of the reported operation.
        operation: OperationDigest,
        /// Placement key where the owner applied or refused the operation.
        placement: Did,
        /// Whether the owner stored or refused the operation.
        outcome: StoreOutcome,
    },
    /// Relay custody holder or chain member acknowledgement (`Stored`) or refusal (`Refused`).
    RelayCustody {
        /// Digest of the relay hold operation.
        hold: OperationDigest,
        /// Whether the custody target held (`Stored`) or refused (`Refused`) the hold.
        outcome: StoreOutcome,
    },
}

impl EntryMutateReport {
    /// Construct a relay-custody acknowledgement (`StoreOutcome::Stored`) for `hold`.
    pub const fn relay_held(hold: OperationDigest) -> Self {
        Self::RelayCustody {
            hold,
            outcome: StoreOutcome::Stored,
        }
    }

    /// Construct a relay-custody refusal (`StoreOutcome::Refused`) for `hold`.
    pub const fn relay_refused(hold: OperationDigest) -> Self {
        Self::RelayCustody {
            hold,
            outcome: StoreOutcome::Refused,
        }
    }
}

/// Batch push payload carried by [`EntrySync::Push`].
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct EntrySyncPush {
    /// Transition kind controlling whether reports may clean up sender storage.
    pub purpose: StorageSyncPurpose,
    /// Destination semantics used by relay nodes for this sync payload.
    pub destination: StorageSyncDestination,
    /// Entries to sync, paired with their placement keys.
    pub data: Vec<PlacedEntry>,
}

impl EntrySyncPush {
    /// Convert a lowered storage-sync delivery into the wire push payload.
    pub(crate) fn from_delivery(delivery: StorageSyncDelivery) -> Self {
        let (purpose, destination, data) = delivery.into_message_parts();
        Self {
            purpose,
            destination,
            data,
        }
    }
}

/// One relay carrier's stored-state digest in an [`EntrySync::OfferRelayDigests`] offer.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct RelayCarrierDigest {
    /// Carrier placement key.
    pub key: Did,
    /// Keccak-256 of the carrier's stored state.
    pub digest: [u8; 32],
}

impl RelayCarrierDigest {
    /// Compute the digest of `carrier` stored at `key`.
    pub(crate) fn of(key: Did, carrier: &Entry) -> Result<Self> {
        let wire = rings_codec::serialize(carrier).map_err(Error::CodecSerialize)?;
        Ok(Self {
            key,
            digest: keccak256(&wire),
        })
    }
}

/// Anti-entropy or ownership-handoff synchronization message for replicated [`Entry`] state.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub enum EntrySync {
    /// Push a batch of placed entries for ownership handoff or additive repair.
    Push(EntrySyncPush),
    /// Offer coalesced relay-carrier digests to a custody-chain neighbour (`#777`).
    OfferRelayDigests {
        /// Offered carrier digests.
        carriers: Vec<RelayCarrierDigest>,
    },
}

impl EntrySync {
    /// Return the [`StorageSyncDestination`] of [`Self::Push`], or `None` for digest offers.
    pub(crate) const fn storage_sync_destination(&self) -> Option<StorageSyncDestination> {
        match self {
            Self::Push(push) => Some(push.destination),
            Self::OfferRelayDigests { .. } => None,
        }
    }
}

/// Durable persistence acknowledgement carried by [`EntrySyncReport::Persisted`].
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct EntrySyncAck {
    /// Transition kind of the original sync payload.
    pub purpose: StorageSyncPurpose,
    /// Original storage-sync destination semantics.
    pub destination: StorageSyncDestination,
    /// Physical receiver that produced this report.
    pub receiver: Did,
    /// Placement keys and exact values durably persisted by the sync receiver.
    pub acks: Vec<SyncedEntryAck>,
}

impl EntrySyncAck {
    /// Build a durable-storage acknowledgement report.
    pub(crate) fn new(
        purpose: StorageSyncPurpose,
        destination: StorageSyncDestination,
        receiver: Did,
        acks: Vec<SyncedEntryAck>,
    ) -> Self {
        Self {
            purpose,
            destination,
            receiver,
            acks,
        }
    }
}

/// Response to an [`EntrySync`].
#[derive(Debug, Deserialize, Serialize, Clone)]
pub enum EntrySyncReport {
    /// Acknowledge durable persistence of entries pushed via [`EntrySync::Push`].
    Persisted(EntrySyncAck),
    /// Request relay carriers absent or divergent at a custody-chain neighbour.
    RelayCarriersWanted {
        /// Relay carrier placement keys wanted by the neighbour.
        keys: Vec<Did>,
    },
}

/// Relay custody routing and membership control across storage-less runs (`#777`, `#1045`, `#1182`).
#[derive(Debug, Deserialize, Serialize, Clone)]
pub enum RelayCustodyRoute {
    /// Post-handshake age-gate declaration of relay custody to connected peers (`Law (Age gate)`).
    Declare(RelayCustody),
    /// Pass nearest previous relay holders (`<= r`, nearest first) to successor head.
    AnnouncePrevious(Vec<PreviousHolder>),
    /// Query the owner of `key` for its current relay holder (`Law (Owner places)`).
    FindHolder {
        /// Relay carrier placement key (or stepped horizon key).
        key: Did,
        /// One-shot correlation token (`Law (Asked)`).
        request_id: uuid::Uuid,
        /// Candidate holders the asker already suspects or knows to hold no relay mail (`#1182`).
        excluded: Vec<Did>,
    },
    /// Owner's correlated answer to [`Self::FindHolder`].
    HolderFound {
        /// Queried key echoed from [`Self::FindHolder`].
        key: Did,
        /// Correlation token echoed unchanged from [`Self::FindHolder`].
        request_id: uuid::Uuid,
        /// Holder named by the owner's view, if any.
        holder: Option<Did>,
        /// Last node placed by the owner when no holder is named.
        horizon: Option<Did>,
    },
}
