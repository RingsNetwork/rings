#![deny(missing_docs)]
//! This module defines various message structures in the Rings network.
//! Most of the messages follow the Ping/Pong pattern, where there is a one-to-one correspondence between them,
//! such as xxxSend and xxxReport messages.

use bytes::Bytes;
use rings_transport::core::pool::ChannelLane;
use serde::Deserialize;
use serde::Serialize;

use crate::dht::Did;
use crate::dht::StorageSyncDestination;
use crate::dht::TopoInfo;
use crate::error::Error;
use crate::error::Result;

mod connect;
mod storage;
pub use connect::ConnectLinkKem;
pub use connect::ConnectNode;
pub use connect::ConnectStep;
pub use connect::ContinuationStep;
pub use connect::DhtProtocolMode;
pub use connect::LinkKemAnswer;
pub use reconcile::BoundedVec;
pub use reconcile::DeltaSummaries;
pub use reconcile::EntryReconcileDeltaRequest;
pub use reconcile::EntryReconcileRequest;
pub use reconcile::EntryReconcileSketch;
pub use reconcile::FallbackPage;
pub use reconcile::NonEmptyAscItems;
pub use reconcile::ReconcileContinuation;
pub use reconcile::ReconcilePayload;
pub use reconcile::ReconcileScope;
pub use reconcile::SymbolWindow;
pub use reconcile::WantedKeys;
pub use reconcile::WindowCount;
pub use reconcile::INITIAL_RECONCILE_SYMBOLS;
pub use reconcile::MAX_DELTA_SUMMARIES_PER_REQUEST;
pub use reconcile::MAX_RECONCILE_FALLBACK_ITEMS;
pub use reconcile::MAX_RECONCILE_WANTED_KEYS;
pub use reconcile::MAX_RECONCILE_WINDOW_SYMBOLS;
pub use storage::EntryMutate;
pub use storage::EntryMutateReport;
pub use storage::EntryQuery;
pub use storage::EntryQueryReport;
pub use storage::EntrySync;
pub use storage::EntrySyncAck;
pub use storage::EntrySyncPush;
pub use storage::EntrySyncReport;
pub use storage::FoundEntry;
pub use storage::OperationDigest;
pub use storage::RelayCustodyRoute;
pub use storage::StoreOutcome;

use crate::dht::reconcile;

/// MessageType use to find successor in a chord ring.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct FindSuccessorSend {
    /// did of target
    pub did: Did,
    /// if strict is true, it will try to find the exactly did,
    /// else it will try to find the closest did.
    pub strict: bool,
    /// Report continuation handler echoed in [`FindSuccessorReport`].
    pub then: FindSuccessorReportHandler,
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

/// Validated custom extension namespace (`1..=MAX_PROTOCOL_NAMESPACE_LEN` UTF-8 bytes, disjoint
/// from every [`BuiltinProtocol`] name so `|Rep| == |Spec|` holds at the Rust type level).
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct CustomProtocolName(String);

impl CustomProtocolName {
    /// Construct a validated custom extension namespace, rejecting empty, oversized, or builtin names.
    pub fn new(namespace: impl Into<String>) -> Result<Self> {
        let name = namespace.into();
        if name.is_empty() || name.len() > MAX_PROTOCOL_NAMESPACE_LEN {
            return Err(Error::InvalidMessage(format!(
                "invalid protocol namespace length {}",
                name.len()
            )));
        }
        if BuiltinProtocol::from_namespace(name.as_str()).is_some() {
            return Err(Error::InvalidMessage(format!(
                "custom protocol namespace {name:?} shadows builtin protocol"
            )));
        }
        Ok(Self(name))
    }

    /// Borrow the validated custom namespace string.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl std::ops::Deref for CustomProtocolName {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl AsRef<str> for CustomProtocolName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Display for CustomProtocolName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CustomProtocolName {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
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
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub enum ProtocolId {
    /// Raw caller payload bytes without an extension namespace.
    Raw,
    /// Builtin extension protocol identifier.
    Builtin(BuiltinProtocol),
    /// Custom named extension protocol (`1..=128` UTF-8 bytes, never shadowing a builtin name).
    Named(CustomProtocolName),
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
        if let Some(builtin) = BuiltinProtocol::from_namespace(namespace) {
            return Ok(Self::Builtin(builtin));
        }
        CustomProtocolName::new(namespace).map(Self::Named)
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
            /// Connect signaling step (initiator offer/continuation or responder answer/continuation).
            0 => Connect(ConnectNode): DhtControl, NoStorageRoute,
            /// Remote message of find successor.
            1 => FindSuccessorSend(FindSuccessorSend): DhtControl, NoStorageRoute,
            /// Response of FindSuccessorSend.
            2 => FindSuccessorReport(FindSuccessorReport): DhtControl, NoStorageRoute,
            /// Remote message of notify a predecessor.
            3 => NotifyPredecessorSend(NotifyPredecessorSend): DhtControl, NoStorageRoute,
            /// Remote query for an affine DHT entry or a recipient's relay inbox.
            4 => EntryQuery(EntryQuery): Storage, NoStorageRoute,
            /// Response to an [`EntryQuery`].
            5 => EntryQueryReport(EntryQueryReport): Storage, NoStorageRoute,
            /// Remote entry mutation (placed CRDT operation or relay-chain hold replication).
            6 => EntryMutate(EntryMutate): Storage, NoStorageRoute,
            /// Outcome report for an [`EntryMutate`] (affine store report or relay custody ack/refusal).
            7 => EntryMutateReport(EntryMutateReport): Storage, NoStorageRoute,
            /// Anti-entropy or ownership-handoff entry synchronization (entry batch push or relay digest offer).
            8 => EntrySync(EntrySync): Storage, StorageRoute,
            /// Response to an [`EntrySync`] (persisted entry acks or wanted relay carrier keys).
            9 => EntrySyncReport(EntrySyncReport): Storage, NoStorageRoute,
            /// Relay custody declaration, previous-holder propagation, or owner-routed holder resolution.
            10 => RelayCustodyRoute(RelayCustodyRoute): Storage, NoStorageRoute,
            /// Application-plane message tagged by protocol discriminator.
            11 => App(AppMessage): Application, NoStorageRoute,
            /// Remote message of query topological info of a node.
            12 => QueryForTopoInfoSend(QueryForTopoInfoSend): DhtControl, NoStorageRoute,
            /// Response of QueryForTopoInfoSend.
            13 => QueryForTopoInfoReport(QueryForTopoInfoReport): DhtControl, NoStorageRoute,
            /// A leaving node's best-effort departure announcement to its predecessor and successor head (#1057).
            14 => Leave(Leave): DhtControl, NoStorageRoute,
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
        $body.storage_sync_destination()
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
                matches!(self, Self::Connect)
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
                        | Self::EntryQuery
                        | Self::EntryMutate
                        | Self::RelayCustodyRoute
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
            Self::FindSuccessorSend(_)
            | Self::EntryQuery(EntryQuery::Affine { .. })
            | Self::RelayCustodyRoute(RelayCustodyRoute::FindHolder { .. }) => true,
            Self::EntryMutate(EntryMutate::Placed(msg)) => !msg.op.kind().is_relay_inbox(),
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
