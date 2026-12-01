#![deny(missing_docs)]
//! This module defines various message structures in the Rings network.
//! Most of the messages follow the Ping/Pong pattern, where there is a one-to-one correspondence between them,
//! such as xxxSend and xxxReport messages.

use bytes::Bytes;
use rings_transport::core::pool::ChannelLane;
use serde::Deserialize;
use serde::Serialize;

use crate::consts::MAX_HANDSHAKE_BYTES;
use crate::dht::entry::Entry;
use crate::dht::entry::PlacedEntry;
use crate::dht::entry::PlacedEntryOperation;
use crate::dht::entry::PlacementMiss;
use crate::dht::entry::SyncedEntryAck;
use crate::dht::Did;
use crate::dht::RelayCustody;
use crate::dht::StorageSyncDelivery;
use crate::dht::StorageSyncDestination;
use crate::dht::StorageSyncPurpose;
use crate::dht::TopoInfo;
use crate::error::Error;
use crate::error::Result;

mod relay_holder;
mod store_report;

pub use relay_holder::AnnounceRelayHolder;
pub use relay_holder::DeclareRelayCustody;
pub use relay_holder::FetchRelayInbox;
pub use relay_holder::FindRelayHolder;
pub use relay_holder::PreviousRelayHolder;
pub use relay_holder::RelayCarrierDigest;
pub use relay_holder::RelayCarrierDigests;
pub use relay_holder::RelayCarrierHeld;
pub use relay_holder::RelayCarrierRefused;
pub use relay_holder::RelayCarriersWanted;
pub use relay_holder::RelayHoldDigest;
pub use relay_holder::RelayHolderFound;
pub use relay_holder::RelayInboxReport;
pub use relay_holder::ReplicateRelayHold;
pub use store_report::EntryStoreReport;
pub use store_report::OperationDigest;
pub use store_report::StoreOutcome;

/// DHT protocol mode that must match before two peers join the same DHT.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, Eq, PartialEq)]
pub struct DhtProtocolMode {
    /// The network_id is used to distinguish different networks.
    /// Use 1 for main network.
    pub network_id: u32,
    /// Storage redundancy required by this DHT protocol mode.
    pub storage_redundancy: u16,
    /// Storage virtual-node positions required by this DHT protocol mode.
    pub dht_virtual_nodes: u16,
}

impl DhtProtocolMode {
    /// Build a DHT protocol mode descriptor.
    pub const fn new(network_id: u32, storage_redundancy: u16, dht_virtual_nodes: u16) -> Self {
        Self {
            network_id,
            storage_redundancy,
            dht_virtual_nodes,
        }
    }

    /// Return whether both descriptors name the same DHT protocol.
    pub fn matches(self, expected: Self) -> bool {
        self == expected
    }
}

/// Decode a connect-signaling binary handshake payload, refusing one above
/// [`MAX_HANDSHAKE_BYTES`] (#1130, #1291).
fn deserialize_connect_handshake<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Bytes, D::Error> {
    let handshake = Bytes::deserialize(deserializer)?;
    if handshake.len() > MAX_HANDSHAKE_BYTES {
        return Err(serde::de::Error::custom(Error::HandshakeAboveMax(
            handshake.len(),
        )));
    }
    Ok(handshake)
}

/// Initiator connect-signaling step message (`step_index == 0` for the initial offer, even
/// `step_index >= 2` for multi-round continuation steps).
///
/// Wire law: the codec writes a struct as its fields in declaration order with no framing, so
/// `{step_index, final_step, session_id, handshake, dht_protocol_mode, relay_custody}` encodes
/// byte-for-byte as `{step_index, final_step, session_id, handshake, network_id,
/// storage_redundancy, dht_virtual_nodes, relay_custody}`.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct ConnectNodeSend {
    /// Zero-based handshake step index (`0` for the initial offer, even `2, 4, ...` for initiator
    /// continuation steps).
    pub step_index: u8,
    /// Whether this step concludes outbound signaling for the initiator (`SendFinal`).
    pub final_step: bool,
    /// Optional 128-bit handshake session correlation identifier for multi-round (`>= 3`-step)
    /// handshakes.
    pub session_id: Option<[u8; 16]>,
    /// Opaque binary transport handshake payload (at most [`MAX_HANDSHAKE_BYTES`] bytes).
    #[serde(deserialize_with = "deserialize_connect_handshake")]
    pub handshake: Bytes,
    /// The DHT protocol the offering node runs; the receiver answers only a matching one.
    pub dht_protocol_mode: DhtProtocolMode,
    /// Whether the offering node holds relay mail; relay custody moves past one that does not.
    pub relay_custody: RelayCustody,
}

impl ConnectNodeSend {
    /// Construct an initial (`step_index == 0`, non-final) offer step.
    pub fn initial_offer(
        handshake: impl Into<Bytes>,
        dht_protocol_mode: DhtProtocolMode,
        relay_custody: RelayCustody,
    ) -> Self {
        Self {
            step_index: 0,
            final_step: false,
            session_id: None,
            handshake: handshake.into(),
            dht_protocol_mode,
            relay_custody,
        }
    }
}

/// Responder connect-signaling reply message (odd `step_index`: `1` for the initial answer,
/// `3, 5, ...` for multi-round responder continuation replies).
///
/// Same wire law as [`ConnectNodeSend`].
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct ConnectNodeReport {
    /// Zero-based handshake step index (odd `1, 3, ...` for responder replies).
    pub step_index: u8,
    /// Whether this step concludes outbound signaling for the responder (`SendFinal`).
    pub final_step: bool,
    /// Optional 128-bit handshake session correlation identifier for multi-round (`>= 3`-step)
    /// handshakes.
    pub session_id: Option<[u8; 16]>,
    /// Opaque binary transport handshake payload (at most [`MAX_HANDSHAKE_BYTES`] bytes).
    #[serde(deserialize_with = "deserialize_connect_handshake")]
    pub handshake: Bytes,
    /// The DHT protocol the answering node runs; the initiator admits only a matching one.
    pub dht_protocol_mode: DhtProtocolMode,
    /// Whether the answering node holds relay mail; relay custody moves past one that does not.
    pub relay_custody: RelayCustody,
}

impl ConnectNodeReport {
    /// Construct a final 2-step answer (`step_index == 1`, `final_step == true`).
    pub fn final_answer(
        handshake: impl Into<Bytes>,
        dht_protocol_mode: DhtProtocolMode,
        relay_custody: RelayCustody,
    ) -> Self {
        Self {
            step_index: 1,
            final_step: true,
            session_id: None,
            handshake: handshake.into(),
            dht_protocol_mode,
            relay_custody,
        }
    }
}

/// MessageType use to find successor in a chord ring.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct FindSuccessorSend {
    /// did of target
    pub did: Did,
    /// if strict is true, it will try to find the exactly did,
    /// else it will try to find the closest did.
    pub strict: bool,
    /// events should be triggered after found successor
    pub then: FindSuccessorThen,
}

/// MessageType use to report origin node with report message.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct FindSuccessorReport {
    /// did of target
    pub did: Did,
    /// handler event after processed `then` of FindSuccessorSend.
    /// Usually it will contains `then` from FindSuccessorSend,
    /// And when sender received report, it should call related handler for the event
    pub handler: FindSuccessorReportHandler,
}

impl FindSuccessorSend {
    /// Returns whether this query allows `local` to report its local successor.
    pub(crate) fn accepts_local_successor(&self, local: Did) -> bool {
        !self.strict || self.did == local
    }
}

impl FindSuccessorReport {
    /// Returns whether the reported successor is remote from `local`.
    pub(crate) fn reports_remote_successor(&self, local: Did) -> bool {
        self.did != local
    }
}

/// MessageType use notify the successor about the predecessor inferred by current node.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct NotifyPredecessorSend {
    /// The did of predecessor.
    pub did: Did,
}

/// A leaving node's best-effort departure announcement to its predecessor and successor head
/// (#1057).
///
/// Carries the sender's current `successor_list` so a predecessor whose successor head is
/// leaving can promote a connected replacement immediately. The receiver acts on it only for
/// the authenticated sender (`ctx.transaction.origin()`) and only when it holds the sender
/// as its predecessor or successor.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct Leave {
    /// The leaving node's current successor list.
    pub successor_list: Vec<Did>,
}

/// Reason a peer requested another node's topology view.
#[derive(Debug, Deserialize, Serialize, Copy, Clone)]
pub enum QueryFor {
    /// Synchronize the current successor list from an already-known successor.
    SyncSuccessor,
    /// Validate and apply a periodic stabilization report.
    Stabilization,
}

/// Request one topology snapshot from a specific node.
///
/// Reports are accepted only when `request_id` matches an in-flight DHT request
/// for the peer that produced the report.
#[derive(Debug, Deserialize, Serialize, Copy, Clone)]
pub struct QueryForTopoInfoSend {
    /// Peer whose topology state is being queried.
    pub did: Did,
    /// Handler path that will consume the response.
    pub then: QueryFor,
    /// One-shot identity that binds the response to this exact query attempt.
    ///
    /// The report must echo it unchanged. The receiver also checks the
    /// authenticated reporter, so knowing this UUID alone does not authorize a
    /// topology mutation or connection effect.
    pub request_id: uuid::Uuid,
}

/// Topology snapshot returned for [`QueryForTopoInfoSend`].
///
/// The sender copies the request id from the query. The receiver spends that id
/// before opening any advertised connection or mutating its local ring state.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct QueryForTopoInfoReport {
    /// Reported successor and predecessor view.
    pub info: TopoInfo,
    /// Handler path copied from the query.
    pub then: QueryFor,
    /// One-shot identity copied unchanged from the triggering query.
    ///
    /// The receiver spends it at most once against the expected authenticated
    /// reporter. Replayed or replaced values, and values from a reporter that
    /// has left the successor list, are ignored before advertised peers can
    /// create transport work.
    pub request_id: uuid::Uuid,
}

impl QueryForTopoInfoSend {
    /// Create a successor-sync query with a fresh correlation id.
    pub fn new_for_sync(did: Did) -> Self {
        Self::new_for_sync_with_id(did, crate::utils::new_uuid())
    }

    /// Create a successor-sync query with a caller-supplied correlation id.
    pub fn new_for_sync_with_id(did: Did, request_id: uuid::Uuid) -> Self {
        Self {
            did,
            then: QueryFor::SyncSuccessor,
            request_id,
        }
    }

    /// Create a stabilization query for an already-registered request id.
    ///
    /// The caller supplies `request_id` because the DHT must register the
    /// stabilization before the query is sent. The constructor preserves that
    /// token verbatim and labels the response for the stabilization handler; it
    /// performs no registration or transport effect itself.
    pub fn new_for_stab(did: Did, request_id: uuid::Uuid) -> Self {
        Self {
            did,
            then: QueryFor::Stabilization,
            request_id,
        }
    }

    /// Build the report that answers this query and preserves its correlation id.
    pub fn resp(&self, info: TopoInfo) -> QueryForTopoInfoReport {
        QueryForTopoInfoReport {
            info,
            then: self.then,
            request_id: self.request_id,
        }
    }

    /// Returns whether this query targets `local`.
    pub(crate) fn targets(&self, local: Did) -> bool {
        self.did == local
    }
}

/// MessageType used to search a DHT storage entry.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct SearchEntry {
    /// Entry identity being searched.
    pub resource: Did,
    /// Placement key being interrogated.
    pub placement: Did,
    /// Redundancy used by the requester for read-repair after a hit.
    pub redundancy: u16,
}

/// MessageType used to report found DHT storage entries to the origin.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct FoundEntry {
    /// Response of [SearchEntry], containing response data
    pub data: Vec<Entry>,
    /// Placement misses observed while answering [SearchEntry].
    pub misses: Vec<PlacementMiss>,
    /// Entry identity searched by the requester.
    pub resource: Did,
    /// Redundancy used by the requester for read-repair after this hit.
    pub redundancy: u16,
}

impl FoundEntry {
    /// Returns the single found entry carried by this response.
    ///
    /// Post: `Ok(None)` iff this is a miss-only response.
    /// Post: `Ok(Some(_))` iff this response carries exactly one entry whose DID
    /// equals [`Self::resource`].
    /// Error: more than one entry violates the `SearchEntry -> FoundEntry`
    /// single-resource response model.
    pub(crate) fn single_entry(&self) -> Result<Option<&Entry>> {
        match self.data.as_slice() {
            [] => Ok(None),
            [entry] if entry.did == self.resource => Ok(Some(entry)),
            [_] => Err(Error::InvalidMessage(
                "FoundEntry entry DID does not match searched resource".to_string(),
            )),
            _ => Err(Error::InvalidMessage(
                "FoundEntry carries more than one entry".to_string(),
            )),
        }
    }
}

/// MessageType after `FindSuccessorSend` and syncing data.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct SyncEntriesWithSuccessor {
    /// Transition kind controlling whether reports may clean up sender storage.
    pub purpose: StorageSyncPurpose,
    /// Destination semantics used by relay nodes for this sync payload.
    pub destination: StorageSyncDestination,
    /// Entries to sync to the new successor, paired with their placement keys.
    pub data: Vec<PlacedEntry>,
}

impl SyncEntriesWithSuccessor {
    /// Convert a lowered storage-sync delivery into the wire message.
    pub(crate) fn from_delivery(delivery: StorageSyncDelivery) -> Self {
        let (purpose, destination, data) = delivery.into_message_parts();
        Self {
            purpose,
            destination,
            data,
        }
    }
}

/// MessageType used to acknowledge durable storage of synced entries.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct SyncEntriesWithSuccessorReport {
    /// Transition kind of the original sync payload.
    pub purpose: StorageSyncPurpose,
    /// Original storage-sync destination semantics.
    pub destination: StorageSyncDestination,
    /// Physical receiver that produced this report.
    pub receiver: Did,
    /// Placement keys and exact values durably persisted by the sync receiver.
    pub acks: Vec<SyncedEntryAck>,
}

impl SyncEntriesWithSuccessorReport {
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

/// Maximum UTF-8 byte length of a custom named extension protocol identifier.
pub const MAX_PROTOCOL_NAMESPACE_LEN: usize = 128;

/// Builtin extension protocol identifiers with compact single-varint wire tags.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub enum BuiltinProtocol {
    /// Onion circuit cell transport (`"onion-circuit"`).
    OnionCircuit,
    /// TCP stream relay (`"tcp"`).
    Tcp,
    /// UDP datagram relay (`"udp"`).
    Udp,
    /// Session-keyed ECIES end-to-end encrypted stream (`"e2e"`).
    E2e,
    /// Echo diagnostic protocol (`"echo"`).
    Echo,
}

impl BuiltinProtocol {
    /// Canonical namespace string of this builtin protocol.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnionCircuit => "onion-circuit",
            Self::Tcp => "tcp",
            Self::Udp => "udp",
            Self::E2e => "e2e",
            Self::Echo => "echo",
        }
    }

    /// Resolve `namespace` to its builtin protocol identifier, if `namespace` names a builtin.
    pub fn from_namespace(namespace: &str) -> Option<Self> {
        match namespace {
            "onion-circuit" => Some(Self::OnionCircuit),
            "tcp" => Some(Self::Tcp),
            "udp" => Some(Self::Udp),
            "e2e" => Some(Self::E2e),
            "echo" => Some(Self::Echo),
            _ => None,
        }
    }
}

/// Protocol discriminator of an application-plane message ([`AppMessage`]).
///
/// Canonical wire law (`|Rep| == |Spec|`):
/// - un-namespaced raw bytes travel as [`Self::Raw`],
/// - builtin namespaces (`"onion-circuit"`, `"tcp"`, `"udp"`, `"e2e"`, `"echo"`) travel as
///   [`Self::Builtin`], and
/// - custom extension namespaces (`1..=128` UTF-8 bytes disjoint from every builtin name) travel
///   as [`Self::Named`].
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub enum ProtocolId {
    /// Raw caller payload bytes without an extension namespace.
    Raw,
    /// Builtin extension protocol identifier.
    Builtin(BuiltinProtocol),
    /// Custom named extension protocol (`1..=128` UTF-8 bytes, never shadowing a builtin name).
    Named(String),
}

/// Serde wire mirror of [`ProtocolId`] validated on deserialization.
#[derive(Deserialize)]
#[serde(rename = "ProtocolId")]
enum ProtocolIdWire {
    /// Raw caller payload bytes without an extension namespace.
    Raw,
    /// Builtin extension protocol identifier.
    Builtin(BuiltinProtocol),
    /// Custom named extension protocol.
    Named(String),
}

impl<'de> Deserialize<'de> for ProtocolId {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        match ProtocolIdWire::deserialize(deserializer)? {
            ProtocolIdWire::Raw => Ok(Self::Raw),
            ProtocolIdWire::Builtin(builtin) => Ok(Self::Builtin(builtin)),
            ProtocolIdWire::Named(name) => {
                if name.is_empty() || name.len() > MAX_PROTOCOL_NAMESPACE_LEN {
                    return Err(serde::de::Error::custom("invalid ProtocolId::Named length"));
                }
                if BuiltinProtocol::from_namespace(name.as_str()).is_some() {
                    return Err(serde::de::Error::custom(
                        "non-canonical ProtocolId::Named shadows builtin protocol",
                    ));
                }
                Ok(Self::Named(name))
            }
        }
    }
}

impl ProtocolId {
    /// Onion circuit cell transport (`"onion-circuit"`).
    pub const ONION_CIRCUIT: Self = Self::Builtin(BuiltinProtocol::OnionCircuit);
    /// TCP stream relay (`"tcp"`).
    pub const TCP: Self = Self::Builtin(BuiltinProtocol::Tcp);
    /// UDP datagram relay (`"udp"`).
    pub const UDP: Self = Self::Builtin(BuiltinProtocol::Udp);
    /// Session-keyed ECIES end-to-end encrypted stream (`"e2e"`).
    pub const E2E: Self = Self::Builtin(BuiltinProtocol::E2e);
    /// Echo diagnostic protocol (`"echo"`).
    pub const ECHO: Self = Self::Builtin(BuiltinProtocol::Echo);

    /// Map a non-empty extension `namespace` (`<= 128` bytes) to its canonical [`ProtocolId`].
    pub fn from_namespace(namespace: &str) -> Result<Self> {
        if namespace.is_empty() || namespace.len() > MAX_PROTOCOL_NAMESPACE_LEN {
            return Err(Error::InvalidMessage(format!(
                "invalid protocol namespace length {}",
                namespace.len()
            )));
        }
        if let Some(builtin) = BuiltinProtocol::from_namespace(namespace) {
            return Ok(Self::Builtin(builtin));
        }
        Ok(Self::Named(namespace.to_owned()))
    }

    /// Return the extension namespace string of this protocol, or `None` for [`Self::Raw`].
    pub fn namespace(&self) -> Option<&str> {
        match self {
            Self::Raw => None,
            Self::Builtin(builtin) => Some(builtin.as_str()),
            Self::Named(name) => Some(name.as_str()),
        }
    }

    /// Retained heap bytes beyond `size_of::<Self>()`.
    pub(crate) fn extra_weight(&self) -> usize {
        match self {
            Self::Raw | Self::Builtin(_) => 0,
            Self::Named(name) => name.len(),
        }
    }
}

/// An application-plane message routed by Chord and handed to the destination's application inbox
/// as [`ApplicationData::App`](crate::swarm::application::ApplicationData::App).
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct AppMessage {
    /// Protocol discriminator selecting raw delivery or a named extension protocol.
    pub proto: ProtocolId,
    /// Protocol-owned payload bytes.
    pub payload: Bytes,
}

impl AppMessage {
    /// Construct an [`AppMessage`] for `proto` and `payload`.
    pub fn new(proto: ProtocolId, payload: impl Into<Bytes>) -> Self {
        Self {
            proto,
            payload: payload.into(),
        }
    }

    /// Construct an un-namespaced raw [`AppMessage`].
    pub fn raw(payload: impl Into<Bytes>) -> Self {
        Self::new(ProtocolId::Raw, payload)
    }

    /// Construct a namespaced [`AppMessage`] using the canonical [`ProtocolId`] of `namespace`.
    pub fn for_namespace(namespace: &str, payload: impl Into<Bytes>) -> Result<Self> {
        Ok(Self::new(ProtocolId::from_namespace(namespace)?, payload))
    }
}

/// MessageType enum Report contain FindSuccessorSend.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[non_exhaustive]
pub enum FindSuccessorThen {
    /// Just Report
    Report(FindSuccessorReportHandler),
}

/// MessageType enum handle when meet the last node.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[non_exhaustive]
pub enum FindSuccessorReportHandler {
    /// None: do nothing but return.
    None,
    /// - Connect: connect origin node.
    Connect {
        /// One-shot identity that binds the report to the lookup that asked for it.
        request_id: uuid::Uuid,
    },
    /// - FixFingerTable: update one proved finger-table range.
    FixFingerTable {
        /// Slot/range request that identifies the lookup this report may satisfy.
        ///
        /// The slot is the lower end of the potentially proved range and the
        /// UUID names one attempt. Both values must match current convergence
        /// ownership before the reported successor can update or defer a slot.
        request: crate::dht::FingerFixRequest,
    },
}

/// Invoke `$macro` with the canonical table of [`Message`] variants, wire indices, categories, and storage-route flags.
macro_rules! with_message_variants {
    ($macro:ident) => {
        $macro! {
            /// Remote message of try connecting a node.
            0 => ConnectNodeSend(ConnectNodeSend): DhtControl, NoStorageRoute,
            /// Response of ConnectNodeSend.
            1 => ConnectNodeReport(ConnectNodeReport): DhtControl, NoStorageRoute,
            /// Remote message of find successor.
            2 => FindSuccessorSend(FindSuccessorSend): DhtControl, NoStorageRoute,
            /// Response of FindSuccessorSend.
            3 => FindSuccessorReport(FindSuccessorReport): DhtControl, NoStorageRoute,
            /// Remote message of notify a predecessor.
            4 => NotifyPredecessorSend(NotifyPredecessorSend): DhtControl, NoStorageRoute,
            /// Remote message for searching an entry.
            5 => SearchEntry(SearchEntry): Storage, NoStorageRoute,
            /// Response when entries are found.
            6 => FoundEntry(FoundEntry): Storage, NoStorageRoute,
            /// Remote message for entry operations.
            7 => OperateEntry(PlacedEntryOperation): Storage, NoStorageRoute,
            /// Remote message for entry syncing.
            8 => SyncEntriesWithSuccessor(SyncEntriesWithSuccessor): Storage, StorageRoute,
            /// Response after synced entries are durably persisted.
            9 => SyncEntriesWithSuccessorReport(SyncEntriesWithSuccessorReport): Storage, NoStorageRoute,
            /// Application-plane message tagged by protocol discriminator.
            10 => App(AppMessage): Application, NoStorageRoute,
            /// Remote message of query topological info of a node.
            11 => QueryForTopoInfoSend(QueryForTopoInfoSend): DhtControl, NoStorageRoute,
            /// Response of QueryForTopoInfoSend.
            12 => QueryForTopoInfoReport(QueryForTopoInfoReport): DhtControl, NoStorageRoute,
            /// A node passing the previous relay holder it knows to its successor head.
            13 => AnnounceRelayHolder(AnnounceRelayHolder): Storage, NoStorageRoute,
            /// A recipient fetching its relay inbox from its holder.
            14 => FetchRelayInbox(FetchRelayInbox): Storage, NoStorageRoute,
            /// The holder's answer to FetchRelayInbox.
            15 => RelayInboxReport(RelayInboxReport): Storage, NoStorageRoute,
            /// A relay hold refused by its target, reported to its writer.
            16 => RelayCarrierRefused(RelayCarrierRefused): Storage, NoStorageRoute,
            /// A relay hold taken by its holder, acknowledged to its writer.
            17 => RelayCarrierHeld(RelayCarrierHeld): Storage, NoStorageRoute,
            /// A keeper asking a relay key's owner for its holder.
            18 => FindRelayHolder(FindRelayHolder): Storage, NoStorageRoute,
            /// The owner's answer to FindRelayHolder.
            19 => RelayHolderFound(RelayHolderFound): Storage, NoStorageRoute,
            /// A holder forwarding a hold it took to another member of the hold's key.
            20 => ReplicateRelayHold(ReplicateRelayHold): Storage, NoStorageRoute,
            /// A node's declaration of relay custody once it changes after the handshake.
            21 => DeclareRelayCustody(DeclareRelayCustody): Storage, NoStorageRoute,
            /// A member's coalesced repair offer to one chain neighbour.
            22 => RelayCarrierDigests(RelayCarrierDigests): Storage, NoStorageRoute,
            /// A chain neighbour asking for the carriers it lacks.
            23 => RelayCarriersWanted(RelayCarriersWanted): Storage, NoStorageRoute,
            /// The owner's report of a reported entry operation, to its origin (#866).
            24 => EntryStoreReport(EntryStoreReport): Storage, NoStorageRoute,
            /// A leaving node's best-effort departure announcement to its predecessor and successor head (#1057).
            25 => Leave(Leave): DhtControl, NoStorageRoute,
        }
    };
}
pub(crate) use with_message_variants;

/// Expand a storage-route marker token to a boolean literal.
macro_rules! message_requires_storage_route {
    (StorageRoute) => {
        true
    };
    (NoStorageRoute) => {
        false
    };
}

/// Extract an optional [`StorageSyncDestination`] from a message variant body according to its storage-route marker.
macro_rules! message_storage_destination {
    (StorageRoute, $body:expr) => {
        Some($body.destination)
    };
    (NoStorageRoute, $body:expr) => {{
        let _ = $body;
        None
    }};
}

/// Generate the [`Message`] enum, `MessageKind`, and wire classification helpers from the variant table.
macro_rules! define_message_model {
    ($( $(#[$docs:meta])* $index:literal => $variant:ident($body:ty): $class:ident, $storage_route:ident ),+ $(,)?) => {
        /// A collection MessageType use for unified management.
        #[derive(Debug, Deserialize, Serialize, Clone)]
        #[non_exhaustive]
        pub enum Message {
            $($(#[$docs])* $variant($body)),+
        }

        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub(crate) enum MessageKind {
            $($variant),+
        }

        impl MessageKind {
            #[cfg(test)]
            pub(crate) const WIRE_ORDER: &'static [(u32, Self)] = &[$(($index, Self::$variant)),+];

            const fn from_wire_variant(variant: u32) -> Option<Self> {
                match variant {
                    $($index => Some(Self::$variant),)+
                    _ => None,
                }
            }

            pub(crate) fn from_wire(data: &[u8]) -> Result<Self> {
                let variant = rings_codec::deserialize_enum_variant(data)
                    .map_err(Error::CodecDeserialize)?;
                Self::from_wire_variant(variant).ok_or_else(|| {
                    Error::InvalidMessage(format!("unknown message variant {variant}"))
                })
            }

            pub(crate) const fn from_message(message: &Message) -> Self {
                message.kind()
            }

            pub(crate) const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => stringify!($variant)),+
                }
            }

            pub(crate) const fn class(self) -> MessageCategory {
                match self {
                    $(Self::$variant => MessageCategory::$class),+
                }
            }

            /// Whether this is connect signaling, the one family whose carrier records its
            /// path (#947): the offer, and the answer or counter-offer that retraces it.
            pub(crate) const fn carries_signaling_path(self) -> bool {
                matches!(self, Self::ConnectNodeSend | Self::ConnectNodeReport)
            }

            /// Whether a hop along the route may re-aim the relay carrier with
            /// [`MessageRelay::reset_destination`](crate::message::MessageRelay::reset_destination).
            ///
            /// Only owner-lookup and storage-lookup/write requests whose origin may not know the
            /// authoritative owner may have their carrier destination reset in flight; every other
            /// message's `relay.destination` is bound to its signed `transaction.destination`.
            pub(crate) const fn permits_destination_reset(self) -> bool {
                matches!(
                    self,
                    Self::FindSuccessorSend
                        | Self::FindRelayHolder
                        | Self::OperateEntry
                        | Self::SearchEntry
                )
            }

            pub(crate) const fn requires_storage_route(self) -> bool {
                match self {
                    $(Self::$variant => message_requires_storage_route!($storage_route)),+
                }
            }

            pub(crate) const fn records_missing_connection_failure(self) -> bool {
                !self.requires_storage_route()
            }
        }

        impl Message {
            pub(crate) const fn storage_sync_destination(&self) -> Option<StorageSyncDestination> {
                match self {
                    $(Self::$variant(body) => message_storage_destination!($storage_route, body)),+
                }
            }

            pub(crate) const fn kind(&self) -> MessageKind {
                match self {
                    $(Self::$variant(_) => MessageKind::$variant),+
                }
            }

            #[cfg(test)]
            pub(crate) fn test_variants() -> Result<Vec<Self>> {
                let fixture = tests::MessageFixture::new()?;
                Ok(vec![$(Self::$variant(tests::sample_body::<$body>(&fixture)?)),+])
            }
        }
    };
}

with_message_variants!(define_message_model);

/// Traffic category shared by inbound scheduling, outbound scheduling,
/// final-destination quotas and transaction sequence streams. Each category groups
/// multiple concrete message kinds. It never appears in a message: a transaction's
/// category is implied by its signed data (see
/// [`Transaction::class`](crate::message::Transaction::class)), and it is persisted only as
/// part of a replay stream key.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub enum MessageCategory {
    /// Chord maintenance, connection negotiation, and topology queries.
    DhtControl,
    /// DHT entry lookup, mutation, and synchronization.
    Storage,
    /// Application-owned messages and extension protocols.
    Application,
}

const _: () =
    assert!(MessageCategory::DhtControl.channel_lane().index() == ChannelLane::PRIORITY.index());

impl MessageCategory {
    /// Number of disjoint traffic categories used to size lane tables.
    pub(crate) const COUNT: usize = 3;

    /// The connection lane a category travels on: one lane per category (#906), chosen by the
    /// sender and enforced by the receiver, so the priority lane carries DHT
    /// control alone.
    ///
    /// Law: a category's frames reach the peer's handler in the order its lane admitted them,
    /// whatever the other categories' channels do. With at most `OUTBOUND_LANE_WINDOW` of them
    /// in flight, fewer than the replay window, a category stream never arrives reordered beyond
    /// it.
    /// The lane is the category's [`Self::index`], so DHT control, index 0, rides
    /// [`ChannelLane::PRIORITY`].
    pub(crate) const fn channel_lane(self) -> ChannelLane {
        ChannelLane::new(self.index() as u8)
    }

    /// Stable local lane index shared by scheduling and quota tables.
    pub(crate) const fn index(self) -> usize {
        match self {
            Self::DhtControl => 0,
            Self::Storage => 1,
            Self::Application => 2,
        }
    }
}

impl std::fmt::Display for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl Message {
    /// Wrap raw un-namespaced bytes into [`Message::App`] with [`ProtocolId::Raw`].
    pub fn custom(msg: &[u8]) -> Result<Message> {
        Ok(Message::App(AppMessage::raw(Bytes::copy_from_slice(msg))))
    }

    /// Construct a [`Message::App`] for `proto` and `payload`.
    pub fn app(proto: ProtocolId, payload: impl Into<Bytes>) -> Message {
        Message::App(AppMessage::new(proto, payload))
    }

    /// Whether this report honours its request's signed `reply_via`: exactly the report a node
    /// needs while no node is known to route to it, the successor answer of its join and
    /// finger lookups. The answer to its connection offer retraces the offer's recorded path
    /// instead (#947).
    ///
    /// Law (reflection bound): a request names one peer and can make a responder route at most
    /// one of these bounded reports toward it; every other report, such as `FoundEntry` with
    /// its entry data, routes straight toward the origin, so `reply_via` cannot turn a small
    /// request into a large report aimed at a third party.
    pub(crate) const fn returns_through_reply_via(&self) -> bool {
        matches!(self, Self::FindSuccessorReport(_))
    }

    /// Whether a hop along the route may re-aim the relay carrier of this message with
    /// [`MessageRelay::reset_destination`](crate::message::MessageRelay::reset_destination).
    ///
    /// Relay-inbox entry operations (`EntryKind::RelayMessage`) are addressed directly to the
    /// holder the writer's view names and are never redirected in flight.
    pub(crate) fn permits_destination_reset(&self) -> bool {
        match self {
            Self::FindSuccessorSend(_) | Self::FindRelayHolder(_) | Self::SearchEntry(_) => true,
            Self::OperateEntry(msg) => !msg.op.kind().is_relay_inbox(),
            _ => false,
        }
    }
}

impl std::fmt::Debug for AppMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppMessage")
            .field("proto", &self.proto)
            .field("size", &self.payload.len())
            .finish()
    }
}

#[cfg(test)]
mod tests;
