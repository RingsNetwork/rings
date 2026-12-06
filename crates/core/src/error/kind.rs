use super::detached_work::DetachedWork;

/// Errors collections in ring-core.
#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum Error {
    /// The BLS aggregate verifier received different numbers of hashes and public keys.
    #[error("BLS hash and public key counts differ")]
    BlsInputLengthMismatch,
    /// Serialize affine failed
    #[error("Serialize affine failed")]
    EccSerializeFailed,
    /// desrialize affine failed
    #[error("desrialize affine failed")]
    EccDeserializeFailed,
    /// Failed to initialize Curve hasher
    #[error("Failed to initialize Curve hasher")]
    CurveHasherInitFailed,
    /// Failed to hash data into cruve
    #[error("Failed to hash data into cruve")]
    CurveHasherFailed,

    /// Ed25519/EdDSA pubkey bad format
    #[error("Ed25519/EdDSA pubkey bad format")]
    EdDSAPublicKeyBadFormat,

    /// Secp256k1/ECDSA pubkey bad format
    #[error("Secp256k1/ECDSA pubkey bad format")]
    ECDSAPublicKeyBadFormat,

    /// Failed to lift encoded plaintext into a secp256k1 point
    #[error("Failed to lift encoded plaintext into a secp256k1 point")]
    Secp256k1PointLiftFailed,

    /// A sender exhausted the sequence space for one destination-scoped transaction stream.
    #[error("Transaction sequence exhausted for {key:?}")]
    TransactionSequenceExhausted {
        /// Stream whose counter cannot advance without wrapping.
        key: crate::message::StreamKey,
    },

    /// An exact signed transaction was already admitted at the final destination.
    #[error("Transaction sequence {sequence} is a replay for {key:?}")]
    TransactionReplay {
        /// Destination-scoped stream.
        key: crate::message::StreamKey,
        /// Replayed sequence.
        sequence: u64,
    },

    /// Two different signed transactions claimed one stream sequence.
    #[error("Transaction sequence {sequence} forks {key:?}")]
    TransactionSequenceFork {
        /// Destination-scoped stream.
        key: crate::message::StreamKey,
        /// Conflicting sequence.
        sequence: u64,
        /// Previously retained and newly presented transaction digests.
        evidence: Box<crate::message::TransactionForkEvidence>,
    },

    /// A transaction sequence fell below the retained replay window.
    #[error(
        "Transaction sequence {sequence} is stale for {key:?}; retained window starts at {retained_min}"
    )]
    TransactionSequenceStale {
        /// Destination-scoped stream.
        key: crate::message::StreamKey,
        /// Rejected sequence.
        sequence: u64,
        /// Lowest sequence whose digest may still be retained.
        retained_min: u64,
    },

    /// A new replay stream would pass a bound of its table (load-bounds paper, Law 2): the
    /// share of the edge that introduced it, the pool, or the local share; nothing changed.
    #[error("Transaction replay stream of {introducer:?} refused: {refusal}")]
    TransactionReplayStreamCapacityExceeded {
        /// The principal that introduced the stream.
        introducer: crate::message::Principal,
        /// The bound it met.
        refusal: crate::message::ShareRefusal,
    },

    /// A replay stream whose stored record does not restore refuses every transition until an
    /// operator clears that record.
    #[error(
        "Transaction replay stream {key:?} is unavailable: its record {record} does not restore"
    )]
    TransactionReplayStreamUnavailable {
        /// The stream that fails closed.
        key: crate::message::StreamKey,
        /// Storage record name of the stream's unrestorable record, the one to clear.
        record: String,
    },

    /// Replay state violates an invariant of the replay runtime.
    #[error("Transaction replay state is invalid")]
    TransactionReplayStateInvalid,

    /// Durable replay state could not be loaded or committed.
    #[error("Transaction replay persistence failed during {operation}: {source}")]
    TransactionReplayPersistence {
        /// Persistence operation that failed.
        operation: &'static str,
        /// Storage failure retained as the source, shared by every transition of a failed
        /// batch (#916).
        #[source]
        source: std::sync::Arc<Error>,
    },

    /// Final-destination origin-quota admission failed.
    #[error(transparent)]
    OriginQuota(#[from] crate::message::OriginQuotaError),

    /// The bytes are no Rings frame: they open with no frame header, or with the header of this
    /// wire version and a kind it does not know.
    #[error("Bytes carry no rings frame header")]
    UnmarkedFrame,

    /// A frame of another wire version, refused before its body is decoded (the frame-header
    /// law, #1104).
    #[error("Incompatible wire version: {0}")]
    IncompatibleWireVersion(crate::message::WireVersionMismatch),

    /// A payload that travels outside any link referenced a session instead of carrying it.
    #[error(
        "Delegation reference {0:?} cannot be resolved outside the link that carried it inline"
    )]
    DelegationReferenceUnresolved(crate::delegation::DelegationDigest),

    /// A link-control frame was decoded where a payload was expected: outside any link.
    #[error("Link-control frame is meaningful only on the connection it arrived on")]
    LinkControlOutsideLink,

    /// No runtime is current to run the named work detached from its caller.
    #[error("{0} needs a runtime to run detached")]
    DetachedRuntimeUnavailable(DetachedWork),

    /// The peer already has the most link-control sends this end keeps in flight for it.
    #[error("Link-control sends in flight to {0} are at capacity")]
    LinkControlInFlightCapacity(crate::dht::Did),

    /// Secp256r1/ECDSA Error: {0}
    #[error("Secp256r1/ECDSA Error: {0}")]
    ECDSAError(#[from] ecdsa::Error),

    /// ECDSA or EdDSA pubkey bad format
    #[error("ECDSA or EdDSA pubkey bad format")]
    PublicKeyBadFormat,

    /// private bad format
    #[error("private bad format")]
    PrivateKeyBadFormat,

    /// InvalidPublicKey
    #[error("InvalidPublicKey")]
    InvalidPublicKey,

    /// Entry kind not equal when overwriting
    #[error("Entry kind not equal when overwriting")]
    EntryKindNotEqual,

    /// Did of Entry not equal
    #[error("Did of Entry not equal")]
    EntryDidNotEqual,

    /// The type of Entry is not allowed to be overwritten
    #[error("The type of Entry is not allowed to be overwritten")]
    EntryNotOverwritable,

    /// A data carrier write or sync violated per-writer authority: an overwrite or removal
    /// targeted another writer's state, or carried versions not authored by the transaction
    /// signer (#1179).
    #[error("Data carrier write or sync is not authorized for this writer")]
    DataEntryWriteUnauthorized,

    /// Entry dot index {index} is out of bounds
    #[error("Entry dot index {index} is out of bounds")]
    EntryDotIndexOutOfBounds {
        /// Dot index that could not be represented.
        index: usize,
    },

    /// Entry carries no retention bound or its retention bound has elapsed
    #[error("Entry carries no retention bound or its retention bound has elapsed")]
    EntryNotLive,

    /// Entry retention bound exceeds the maximum time-to-live
    #[error("Entry retention bound exceeds the maximum time-to-live")]
    EntryLifetimeExceedsMax,

    /// Entry version logical time is beyond the accepted clock skew
    #[error("Entry version logical time is beyond the accepted clock skew")]
    EntryVersionAheadOfClock,

    /// Entry payload exceeds the per-payload size bound
    #[error("Entry payload exceeds the per-payload size bound")]
    EntryPayloadExceedsMax,

    /// A data carrier or delta carries more elements than `ENTRY_DATA_MAX_LEN`.
    #[error("Data carrier carries {count} elements, past its bound of {bound}")]
    EntryElementsExceedMax {
        /// Elements the delta or carrier carries.
        count: usize,
        /// The carrier's bound, `ENTRY_DATA_MAX_LEN`.
        bound: usize,
    },

    /// A data carrier would hold more unstable removes than its bound (#921): a delta carrying
    /// more is inadmissible, and a join or operation whose result would hold more is refused,
    /// changing nothing.
    #[error("Data carrier would hold {count} removes, past its bound of {bound}")]
    EntryTombstonesExceedMax {
        /// Removes the delta carries, or the result would hold.
        count: usize,
        /// The carrier's bound, `DATA_TOMBSTONE_MAX_LEN`.
        bound: usize,
    },

    /// An owner's removal store would pass a bound for an unstable remove (#920, #907): the
    /// share of the edge that delivered it, the pool, or the local share. Nothing changed.
    #[error("Removal store refused a remove of {introducer:?}: {refusal}")]
    RemovalCapacityExhausted {
        /// The principal that delivered the transition raising it.
        introducer: crate::message::Principal,
        /// The bound it met.
        refusal: crate::message::ShareRefusal,
    },

    /// Relay inbox element is not addressed to the peer the inbox is kept for
    #[error("Relay inbox element is not addressed to the peer the inbox is kept for")]
    RelayMessageNotAddressedToInbox,

    /// Relay inbox element does not carry a custom message
    #[error("Relay inbox element does not carry a custom message")]
    RelayMessageNotCustom,

    /// Relay inbox element holder signature does not verify inside this overlay
    #[error("Relay inbox element holder signature does not verify inside this overlay")]
    RelayMessageUnverifiable,

    /// Relay inbox element was held ahead of the receiver's clock
    #[error("Relay inbox element was held ahead of the receiver's clock")]
    RelayMessageHeldAheadOfClock,

    /// Relay inbox element payload does not verify as of its hold instant
    #[error("Relay inbox element payload does not verify as of its hold instant")]
    RelayMessageHeldOutsideSenderProof,

    /// Relay inbox hold arrived after its message's sender proof expired
    #[error("Relay inbox hold arrived after its message's sender proof expired")]
    RelayMessageHoldStale,

    /// Relay inbox delta carries more elements than the inbox keeps
    #[error("Relay inbox delta carries more elements than the inbox keeps")]
    RelayInboxDeltaExceedsCapacity,

    /// Relay inbox element was not held by the node responsible for its destination
    #[error("Relay inbox element was not held by the node responsible for its destination")]
    RelayMessageHolderNotResponsible,

    /// Relay inbox carrier must not carry a reset floor
    #[error("Relay inbox carrier must not carry a reset floor")]
    RelayInboxRegisterNotAllowed,

    /// Relay inbox operation is not a hold or a removal
    #[error("Relay inbox operation is not a hold or a removal")]
    RelayInboxOperationNotAllowed,

    /// Relay inbox removal was not issued by the inbox's recipient
    #[error("Relay inbox removal was not issued by the inbox's recipient")]
    RelayInboxWriterNotRecipient,

    /// This node keeps no retained relay store, so it takes custody of no relay carrier: it
    /// neither holds mail nor accepts a carrier's hand-off, and the mail stays with its holder
    /// (durable-records, Law 1: a relay carrier is admissible only at a durable store)
    #[error("This node keeps no retained relay store and takes custody of no relay carrier")]
    RelayStorageUnavailable,

    /// No node from the relay inbox key's owner to the end of this node's successor list holds
    /// relay mail, so the carrier has no holder this view can name, and the hold is refused to
    /// its sender (`dht::relay_holder`, Law (Bound))
    #[error("No node from the relay inbox key's owner on this successor list holds relay mail")]
    RelayHolderUnavailable,

    /// A relay carrier operation reached a node that does not hold the carrier under its own
    /// view; it is refused there rather than routed on, so two views that disagree cannot pass
    /// it back and forth
    #[error("This node does not hold the relay carrier the operation was sent to")]
    RelayCarrierNotHeldHere,

    /// A relay inbox report came from a node this node's view makes no member of its own inbox
    /// key; the views disagree until they converge, and the next pass fetches again
    #[error("Relay inbox report from {0}, which this view makes no member of this inbox")]
    RelayInboxReportFromNonMember(crate::dht::Did),

    /// This node keeps as many unacknowledged relay holds as it may
    /// (`UNACKNOWLEDGED_RELAY_HOLDS_MAX`), so it refuses another to its local sender rather than
    /// forget an earlier one
    #[error("This node keeps as many unacknowledged relay holds as it may")]
    RelayHoldsUnacknowledgedFull,

    /// A storage count or record length does not fit its interface width
    #[error("A storage count or record length does not fit its interface width")]
    StorageCountOverflow,

    /// A lock was poisoned by a panicking holder
    #[error("A lock was poisoned by a panicking holder")]
    LockPoisoned,

    /// A group element is the identity where `G ∖ {O}` is required
    #[error("group element is the identity")]
    IdentityElement,

    /// A scalar is zero where `Z_n^*` is required
    #[error("scalar is zero")]
    ZeroScalar,
    /// The application inbox was already claimed
    #[error("The application inbox was already claimed")]
    ApplicationInboxClaimed,

    /// The swarm stopped before the awaited answer arrived
    #[error("The swarm stopped before the awaited answer arrived")]
    SwarmStopped,

    /// The swarm is closed: it opens no connection (see `Swarm::close`)
    #[error("The swarm is closed and opens no connection")]
    SwarmClosed,

    /// Affine rotation scalar must be greater than zero
    #[error("Affine rotation scalar must be greater than zero")]
    InvalidAffineScalar,

    /// Storage redundancy mismatch: transport configured {configured}, storage request uses {requested}
    #[error("Storage redundancy mismatch: transport configured {configured}, storage request uses {requested}")]
    StorageRedundancyMismatch {
        /// Redundancy configured on swarm transport for repair.
        configured: u16,
        /// Redundancy requested by the storage API const generic.
        requested: u16,
    },

    /// Encode a byte vector into a base58-check string, adds 4 bytes checksum
    #[error("Encode a byte vector into a base58-check string, adds 4 bytes checksum")]
    Encode,

    /// Decode base58-encoded with 4 bytes checksum string into a byte vector
    #[error("Decode base58-encoded with 4 bytes checksum string into a byte vector")]
    Decode,

    /// IOError
    #[error("IOError")]
    ServiceIOError(#[from] std::io::Error),

    /// Invalid hexadecimal id in directory cache
    #[error("Invalid hexadecimal id in directory cache")]
    BadHexInCache(#[from] hex::FromHexError),

    /// Invalid rustc hexadecimal id in directory cache
    #[error("Invalid rustc hexadecimal id in directory cache")]
    BadCHexInCache,

    /// Invalid hexadecimal id in directory cache
    #[error("Invalid hexadecimal id in directory cache")]
    BadArrayInCache(#[from] std::array::TryFromSliceError),

    /// JSON serialize toString error
    #[error("JSON serialize toString error")]
    SerializeToString,

    /// Serialization error
    #[error("Serialization error")]
    SerializeError,

    /// JSON serialization error
    #[error("JSON serialization error")]
    Serialize(#[source] serde_json::Error),

    /// JSON deserialization error
    #[error("JSON deserialization error")]
    Deserialize(#[source] serde_json::Error),

    /// Codec serialization error
    #[error("Codec serialization error")]
    CodecSerialize(#[source] rings_codec::Error),

    /// Codec deserialization error
    #[error("Codec deserialization error")]
    CodecDeserialize(#[source] rings_codec::Error),

    /// Unknown account
    #[error("Unknown account")]
    UnknownAccount,

    /// Failed on verify message signature
    #[error("Failed on verify message signature")]
    VerifySignatureFailed,

    /// ECDSA Invalid recover Id {0}
    #[error("ECDSA Invalid recover Id {0}")]
    InvalidRecoverId(u8),

    /// A signature is not the exact length its algorithm's signatures have.
    #[error("A {algorithm} signature has {expected} bytes, not {actual}")]
    InvalidSignatureLength {
        /// The signature algorithm.
        algorithm: &'static str,
        /// The length its signatures have.
        expected: usize,
        /// The length received.
        actual: usize,
    },

    /// Signature encoding is valid but not in its canonical form.
    #[error("Signature is not canonical")]
    NonCanonicalSignature,

    /// Found existing transport when answer offer from remote node
    #[error("Found existing transport when answer offer from remote node")]
    AlreadyConnected,

    /// Pending transport connection capacity {capacity} is exhausted
    #[error("Pending transport connection capacity {capacity} is exhausted")]
    PendingConnectionCapacityExceeded {
        /// Maximum number of concurrent pending peers.
        capacity: usize,
    },

    /// Logical peer connection capacity {capacity} is exhausted
    #[error("Logical peer connection capacity {capacity} is exhausted")]
    ConnectionCapacityExceeded {
        /// Maximum number of peers with a pending, admitting, or active connection.
        capacity: usize,
    },

    /// Pending transport connection generation id space is exhausted.
    #[error("Pending transport connection generation is exhausted")]
    PendingConnectionGenerationExhausted,

    /// Connection attempt {generation} for {peer} was released (expired, cancelled or
    /// disconnected) before setup completed, by anything but the peer's own handshake.
    #[error("Connection attempt {generation} for {peer} was cancelled")]
    ConnectionAttemptCancelled {
        /// Peer whose connection generation was released.
        peer: crate::dht::Did,
        /// Generation that was released.
        generation: u64,
    },

    /// Connection attempt {generation} for {peer} was replaced before setup completed.
    #[error("Connection attempt {generation} for {peer} was superseded")]
    ConnectionAttemptSuperseded {
        /// Peer whose connection generation changed.
        peer: crate::dht::Did,
        /// Generation that no longer owns the peer slot.
        generation: u64,
    },

    /// A predecessor notification claims a DID different from its signed origin.
    #[error("Notify predecessor DID {claimed} does not match relay origin {origin}")]
    NotifyPredecessorOriginMismatch {
        /// DID claimed by the notification body.
        claimed: crate::dht::Did,
        /// DID authenticated by the signed relay origin.
        origin: crate::dht::Did,
    },

    /// A predecessor notification originated from a peer without an admitted connection.
    #[error("Notify predecessor origin {origin} is not an admitted connection")]
    NotifyPredecessorOriginNotAdmitted {
        /// Authenticated origin that has no admitted connection generation.
        origin: crate::dht::Did,
    },

    /// Failed to access the swarm connection lifecycle state
    #[error("Failed to access the swarm connection lifecycle state")]
    SwarmConnectionLifecycleLock,

    /// You should not connect to yourself
    #[error("You should not connect to yourself")]
    ShouldNotConnectSelf,

    /// Send message through channel failed
    #[error("Send message through channel failed")]
    ChannelSendMessageFailed,

    /// The per-peer outbound scheduler has admitted its maximum transfer count.
    #[error("Outbound transfer capacity {capacity} exceeded for peer {peer}")]
    OutboundTransferCapacityExceeded {
        /// Peer whose scheduler is at capacity.
        peer: crate::dht::Did,
        /// Maximum transfers admitted across all scheduler states.
        capacity: usize,
    },

    /// The outbound scheduler cannot retain another payload within its byte budget.
    #[error(
        "Outbound transfer of {requested_bytes} bytes exceeds the remaining {capacity_bytes}-byte budget for peer {peer}"
    )]
    OutboundTransferMemoryCapacityExceeded {
        /// Peer whose scheduler would retain the payload.
        peer: crate::dht::Did,
        /// Bytes the transfer needs to retain.
        requested_bytes: usize,
        /// Total byte capacity of the exhausted budget.
        capacity_bytes: usize,
    },

    /// A detached send could not obtain bounded scheduler capacity in time.
    #[error(
        "Timed out after {timeout_ms}ms waiting for outbound transfer capacity for peer {peer}"
    )]
    OutboundTransferAdmissionTimeout {
        /// Peer whose scheduler capacity remained exhausted.
        peer: crate::dht::Did,
        /// Admission deadline in milliseconds.
        timeout_ms: u128,
    },

    /// A send under the application discipline was cancelled before any of its frames was
    /// claimed: its generation was superseded, or its readiness, route, or scheduler revoked it.
    #[error("Outbound transfer to {peer} was cancelled before its first frame was admitted")]
    OutboundTransferCancelled {
        /// Next hop the transfer was queued for.
        peer: crate::dht::Did,
    },

    /// A detached transfer did not admit its first frame before its deadline.
    #[error("Timed out after {timeout_ms}ms waiting to admit the first outbound frame for {peer}")]
    OutboundFirstFrameAdmissionTimeout {
        /// Peer whose scheduler lane did not admit the first frame.
        peer: crate::dht::Did,
        /// First-frame admission deadline in milliseconds.
        timeout_ms: u128,
    },

    /// A detached transfer did not stop within its post-deadline cleanup grace.
    #[error(
        "Detached payload cleanup for {peer} exceeded its {timeout_ms}ms grace after the first-frame deadline"
    )]
    DetachedPayloadCleanupTimeout {
        /// Peer whose exact connection generation was made send-terminal.
        peer: crate::dht::Did,
        /// Cleanup grace in milliseconds.
        timeout_ms: u128,
    },

    /// No Tokio runtime is available to host a native outbound scheduler.
    #[error("Outbound scheduler requires an active Tokio runtime")]
    OutboundSchedulerRuntimeUnavailable,

    /// A cancelled detached admission unexpectedly published send success.
    #[error("Cancelled detached outbound admission published success")]
    CancelledDetachedAdmissionPublishedSuccess,

    /// The inbound actor cannot retain another message within its byte budget.
    #[error(
        "Inbound message of {requested_bytes} bytes exceeds the {capacity_bytes}-byte mailbox budget"
    )]
    InboundMailboxMemoryCapacityExceeded {
        /// Bytes retained by the decoded message and its handler representation.
        requested_bytes: usize,
        /// Total mailbox byte capacity.
        capacity_bytes: usize,
    },

    /// One peer has exhausted its inbound retained-memory allowance.
    #[error(
        "Inbound peer {peer:?} message of {requested_bytes} bytes exceeds its {capacity_bytes}-byte budget"
    )]
    InboundPeerMemoryCapacityExceeded {
        /// Peer associated with the inbound connection, when its DID parsed successfully.
        peer: Option<crate::dht::Did>,
        /// Bytes requested by the inbound message.
        requested_bytes: usize,
        /// Retained byte capacity available to one peer.
        capacity_bytes: usize,
    },

    /// The connection's inbound mailbox actor is unavailable.
    #[error("Inbound mailbox is closed")]
    InboundMailboxClosed,

    /// No Tokio runtime is available to host a native inbound actor.
    #[error("Inbound mailbox requires an active Tokio runtime")]
    InboundMailboxRuntimeUnavailable,

    /// The inbound actor observed an impossible message/lane state.
    #[error("Inbound actor state invariant violated")]
    InboundActorInvariantViolation,

    /// A frame arrived on a transport lane its content does not belong to.
    #[error("Inbound frame arrived on a lane its content does not belong to")]
    InboundLaneMismatch,

    /// A chunk was rejected for an invalid remote wire shape or metadata.
    #[error("Invalid chunk message")]
    InvalidChunkMessage,

    /// Recv message through channel failed {0}
    #[error("Recv message through channel failed {0}")]
    ChannelRecvMessageFailed(String),

    /// Invalid PeerRingAction
    #[error("Invalid PeerRingAction")]
    PeerRingInvalidAction,

    /// Failed on read successors
    #[error("Failed on read successors")]
    FailedToReadSuccessors,

    /// Successor index {index} is out of bounds for length {len}
    #[error("Successor index {index} is out of bounds for length {len}")]
    SuccessorIndexOutOfBounds {
        /// Requested successor index.
        index: usize,
        /// Current successor sequence length.
        len: usize,
    },

    /// Failed on write successors
    #[error("Failed on write successors")]
    FailedToWriteSuccessors,

    /// Unexpected PeerRingAction, {0:?}
    #[error("Unexpected PeerRingAction, {0:?}")]
    PeerRingUnexpectedAction(Box<crate::dht::PeerRingAction>),

    /// Cannot seek did in swarm table, {0}
    #[error("Cannot seek did in swarm table, {0}")]
    SwarmMissDidInTable(crate::dht::Did),

    /// Cannot get transport from did: {0}
    #[error("Cannot get transport from did: {0}")]
    SwarmMissTransport(crate::dht::Did),

    /// The observed WebRTC/data-channel product state cannot make progress.
    #[error("Transport not ready: state {state:?}, data channel open: {channel_open}")]
    TransportNotReady {
        /// Observed WebRTC peer-connection state.
        state: rings_transport::core::transport::TransportConnectionState,
        /// Whether every transport data channel reported open.
        channel_open: bool,
    },

    /// Connection not Found
    #[error("Connection not Found")]
    ConnectionNotFound,

    /// Current node is not the next hop of message
    #[error("Current node is not the next hop of message")]
    InvalidNextHop,

    /// The payload has taken every forward its relay carrier was given
    #[error("Relay hop budget exhausted: the payload has taken every forward it was given")]
    RelayHopBudgetExhausted,

    /// A relay carrier claimed more forwards than any fresh carrier holds
    #[error("Relay hop budget {0} is above the maximum a carrier can hold")]
    RelayHopBudgetAboveMax(u8),

    /// A recorded connect-signaling path claimed more hops than any carrier can take (#947)
    #[error("Recorded relay path of {0} hops is above the maximum a carrier can take")]
    RelayPathAboveMax(usize),

    /// A connect-signaling reply cannot retrace its recorded path: this node has no link to the
    /// path's next hop, so the reply ends here and the initiator's pending timeout covers it
    /// (#947).
    #[error("Recorded relay path hop {hop} is not linked to this node")]
    RelayPathHopUnlinked {
        /// The hop the recorded path names next.
        hop: crate::dht::Did,
    },

    /// A recorded connect-signaling path names a node twice, or names the node holding it or
    /// its destination: no honest route revisits a node, so the path is forged (#947)
    #[error("Recorded relay path repeats hop {hop}")]
    RelayPathRepeatedHop {
        /// The repeated hop.
        hop: crate::dht::Did,
    },

    /// A carrier's recorded path does not match its message: a path is carried exactly by
    /// connect signaling (#947)
    #[error("Relay path present on a message that is not connect signaling, or absent on one")]
    RelaySignalingPathMismatch,

    /// Delivery toward a node cannot continue from this hop: no linked known peer makes
    /// progress toward its aim, and the route has already crossed that aim once, or this node
    /// has no linked known peer at all (see `dht::delivery`). The route ends here instead of
    /// spending its hop budget.
    #[error("Relay destination {destination} is not reachable from this hop")]
    RelayDestinationUnreachable {
        /// The node the payload was routed toward.
        destination: crate::dht::Did,
    },

    #[cfg(all(feature = "wasm", target_family = "wasm"))]
    /// An IndexedDB open, request or commit failed; the engine's error, as text
    #[error("IndexedDB error, {0}")]
    IDBError(String),

    #[cfg(all(feature = "wasm", target_family = "wasm"))]
    /// IndexedDB access clock record is missing from an opened store
    #[error("IndexedDB access clock record is missing from an opened store")]
    IdbAccessClockMissing,

    #[cfg(all(feature = "wasm", target_family = "wasm"))]
    /// IndexedDB access clock at {0} cannot advance without leaving the exact integer range
    #[error(
        "IndexedDB access clock at {0} cannot advance without leaving the exact integer range"
    )]
    IdbAccessClockExhausted(u64),

    /// Invalid capacity value
    #[error("Invalid capacity value")]
    InvalidCapacity,

    /// A value of {required} bytes cannot fit a storage budget of {capacity} bytes
    #[error("A value of {required} bytes cannot fit a storage budget of {capacity} bytes")]
    StorageValueExceedsCapacity {
        /// Bytes the value occupies on disk.
        required: u64,
        /// Total byte budget of the storage.
        capacity: u64,
    },

    /// An authoritative storage is full: it evicts nothing, so a write that does not fit, or an
    /// open over a lowered budget, fails and changes nothing. The three counts are in the unit
    /// of the storage's budget: bytes for `FileStorage`, rows for `IdbStorage`.
    #[error(
        "Authoritative storage holds {used} of {capacity} budget units; {required} more do not fit"
    )]
    StorageBudgetExhausted {
        /// Budget units the stored records occupy.
        used: u64,
        /// Budget units the write needs (zero at open).
        required: u64,
        /// Total budget of the storage.
        capacity: u64,
    },

    /// A storage could not run its blocking file work: no runtime was current, or the work
    /// ended without publishing its result.
    #[error("Storage file work did not run: {0}")]
    StorageWorkUnscheduled(rings_runtime::DetachedError),

    /// A replay transition could not run detached from its caller: no runtime was current, or
    /// the transition ended without publishing its result.
    #[error("Transaction replay transition did not run: {0}")]
    TransactionReplayUnscheduled(rings_runtime::DetachedError),

    /// The receiver holds as many relay deliveries in custody as a relay inbox holds elements:
    /// a new relay delivery waits for a later pass until one is taken or leaves the inbox.
    #[error("Relay custody holds its capacity of {capacity} deliveries")]
    RelayCustodyFull {
        /// The most relay deliveries in custody.
        capacity: usize,
    },

    /// This node was given no transaction replay store, so it refuses every reservation and
    /// admission: a volatile replay store would reopen every stream at each restart (#1022)
    #[error("This node keeps no transaction replay store and refuses every replay transition")]
    TransactionReplayStorageUnavailable,

    /// A storage holds a record it cannot read or decode; the record is kept, never deleted.
    #[error("Storage cannot decode {0}")]
    StorageRecordUndecodable(crate::storage::UndecodableRecord),

    /// An authoritative storage witnessed a record as written, and no longer holds it: it was
    /// removed or renamed outside the store, or lost by the file system. Its marker is kept.
    #[error("Storage is missing {0}")]
    StorageRecordMissing(crate::storage::UndecodableRecord),

    /// Another open store holds this store directory's exclusive lock (#1039): one store
    /// directory has one writer, so this open refuses instead of interleaving with it.
    #[error("Storage directory {} is held by another open store", .0.display())]
    StorageDirectoryLocked(std::path::PathBuf),

    /// Message invalid: {0}
    #[error("Message invalid: {0}")]
    InvalidMessage(String),

    /// Message encryption failed
    #[error("Message encryption failed")]
    MessageEncryptionFailed(String),

    /// Message decryption failed
    #[error("Message decryption failed")]
    MessageDecryptionFailed(String),

    /// An ElGamal AEAD envelope carries the wrong number of wrapped-key blocks.
    #[error("ElGamal AEAD wrapped-key block count mismatch: expected {expected}, actual {actual}")]
    AeadWrappedKeyBlockCount {
        /// Number of blocks required to encode the fixed-size AEAD key.
        expected: usize,
        /// Number of blocks supplied by the envelope.
        actual: usize,
    },

    /// Message has {0} bytes which is too large
    #[error("Message has {0} bytes which is too large")]
    MessageTooLarge(usize),

    /// A serialized message size cannot be represented by the local platform.
    #[error("Serialized message size exceeds the local platform limit")]
    MessageSizeOverflow,

    /// Peer's negotiated max_message_size {0} is too small to carry even one chunk
    #[error("Peer's negotiated max_message_size {0} is too small to carry even one chunk")]
    PeerMaxMessageSizeTooSmall(usize),

    /// A connect-signaling handshake payload has {0} bytes, above `MAX_HANDSHAKE_BYTES`.
    #[error("Connect signaling handshake has {0} bytes, above the maximum")]
    HandshakeAboveMax(usize),

    /// Timed out while waiting for the data-channel send queue to accept bytes
    #[error(
        "Timed out after {timeout_ms}ms waiting for data-channel send queue to accept {bytes} bytes for {peer} during {context}"
    )]
    ChannelSendQueueTimeout {
        /// Peer whose data-channel send queue did not accept the bytes.
        peer: crate::dht::Did,
        /// Timeout budget in milliseconds.
        timeout_ms: u128,
        /// Serialized bytes that were waiting to be accepted.
        bytes: usize,
        /// Send context used for diagnostics.
        context: &'static str,
    },
    /// Timed out after the backend crossed its final cancellable send boundary.
    #[error(
        "Timed out after {timeout_ms}ms completing an irrevocable {bytes}-byte data-channel send to {peer} during {context}"
    )]
    ChannelSendCompletionTimeout {
        /// Peer whose irrevocable backend send did not complete.
        peer: crate::dht::Did,
        /// Completion timeout budget in milliseconds.
        timeout_ms: u128,
        /// Number of bytes owned by the backend send.
        bytes: usize,
        /// Scheduler phase that issued the send.
        context: &'static str,
    },

    /// Timed out while waiting for accepted data-channel bytes to leave the local buffer.
    #[error(
        "Timed out after {timeout_ms}ms waiting for data-channel delivery to {peer} during {context}"
    )]
    ChannelDeliveryTimeout {
        /// Peer whose accepted bytes did not leave the local send buffer.
        peer: crate::dht::Did,
        /// Delivery timeout budget in milliseconds.
        timeout_ms: u128,
        /// Send context used for diagnostics.
        context: &'static str,
    },

    /// A detached transfer ended cancelled after its first frame was claimed by the backend
    /// (the worker stopped mid-send), so the frame may have been delivered.
    #[error("Detached send to {peer} was abandoned after the backend claimed its first frame")]
    DetachedSendAbandonedAfterClaim {
        /// Peer whose backend claimed the frame.
        peer: crate::dht::Did,
    },

    /// A tracked transfer did not stop within its post-deadline cleanup grace.
    #[error(
        "Tracked payload cleanup for {peer} exceeded its {timeout_ms}ms grace after the send deadline"
    )]
    TrackedPayloadCleanupTimeout {
        /// Peer whose exact connection generation was made send-terminal.
        peer: crate::dht::Did,
        /// Cleanup grace in milliseconds.
        timeout_ms: u128,
    },

    #[cfg(all(feature = "wasm", target_family = "wasm"))]
    /// Error on ser/der JsValue
    #[error("Error on ser/der JsValue")]
    SerdeWasmBindgenError(#[from] serde_wasm_bindgen::Error),

    /// A data-plane rerouting spent its budget: every attempt was refused before acceptance.
    #[error("Rerouting exhausted its budget of deferred sends; last cause: {last}")]
    ReroutingExhausted {
        /// The cause of the last deferral.
        last: super::SendDeferral,
    },

    /// A single-attempt DHT placement (a write the inbound path originates) was refused before
    /// acceptance; it had no effect and is not retried.
    #[error("Single-attempt send refused before acceptance: {refusal}")]
    SingleAttemptRefused {
        /// The refusal.
        refusal: super::SendDeferral,
    },

    /// A rerouted DHT placement was stopped while waiting to be retried; its refused attempt
    /// had no effect.
    #[error("Rerouting stopped while waiting to retry a placement")]
    ReroutingStopped,

    /// Delegation is not yet valid (`ts_ms` is beyond the receiver's clock plus skew tolerance).
    #[error("Delegation is not yet valid")]
    DelegationNotYetValid,

    /// Delegation is expired
    #[error("Delegation is expired")]
    DelegationExpired,

    /// Imported delegatee private key does not derive the delegatee DID authorized by its delegation.
    #[error(
        "Delegatee secret key DID {actual} does not match authorized delegatee DID {expected}"
    )]
    DelegateeKeyMismatch {
        /// Delegatee DID authorized by the delegation.
        expected: crate::dht::Did,
        /// Delegatee DID derived from the supplied private key.
        actual: crate::dht::Did,
    },

    /// Delegatee `Secp256k1MlKem768` encapsulation key digest does not match the `32`-byte
    /// commitment signed inside [`crate::delegation::Delegation`].
    #[error("Delegatee ML-KEM-768 commitment digest does not match authorized delegation")]
    DelegateeKemDigestMismatch,

    /// A frame was not sent: a delegation it carries expires within the lease margin, so it
    /// could expire in flight. Local: nothing reached the peer.
    #[error("Delegation expires within the lease margin; the frame is not sent")]
    DelegationExpiresWithinMargin,

    /// Transport error: {0}
    #[error("Transport error: {0}")]
    Transport(#[from] rings_transport::error::Error),

    /// External Javascript error: {0}
    #[error("External Javascript error: {0}")]
    JsError(String),
}

impl From<rings_crypto::error::CryptoError> for Error {
    fn from(err: rings_crypto::error::CryptoError) -> Self {
        use rings_crypto::error::CryptoError;
        match err {
            CryptoError::BlsInputLengthMismatch => Self::BlsInputLengthMismatch,
            CryptoError::EccSerializeFailed => Self::EccSerializeFailed,
            CryptoError::EccDeserializeFailed => Self::EccDeserializeFailed,
            CryptoError::CurveHasherInitFailed => Self::CurveHasherInitFailed,
            CryptoError::CurveHasherFailed => Self::CurveHasherFailed,
            CryptoError::EdDSAPublicKeyBadFormat => Self::EdDSAPublicKeyBadFormat,
            CryptoError::ECDSAPublicKeyBadFormat => Self::ECDSAPublicKeyBadFormat,
            CryptoError::Secp256k1PointLiftFailed => Self::Secp256k1PointLiftFailed,
            CryptoError::ECDSAError(e) => Self::ECDSAError(e),
            CryptoError::PublicKeyBadFormat => Self::PublicKeyBadFormat,
            CryptoError::PrivateKeyBadFormat => Self::PrivateKeyBadFormat,
            CryptoError::InvalidPublicKey => Self::InvalidPublicKey,
            CryptoError::IdentityElement => Self::IdentityElement,
            CryptoError::ZeroScalar => Self::ZeroScalar,
            CryptoError::Encode => Self::Encode,
            CryptoError::Decode => Self::Decode,
            CryptoError::BadHexInCache(e) => Self::BadHexInCache(e),
            CryptoError::BadArrayInCache(e) => Self::BadArrayInCache(e),
            CryptoError::CodecSerialize(e) => Self::CodecSerialize(e),
            CryptoError::CodecDeserialize(e) => Self::CodecDeserialize(e),
            CryptoError::VerifySignatureFailed => Self::VerifySignatureFailed,
            CryptoError::InvalidRecoverId(id) => Self::InvalidRecoverId(id),
            CryptoError::InvalidSignatureLength {
                algorithm,
                expected,
                actual,
            } => Self::InvalidSignatureLength {
                algorithm,
                expected,
                actual,
            },
            CryptoError::NonCanonicalSignature => Self::NonCanonicalSignature,
            CryptoError::MessageEncryptionFailed(msg) => Self::MessageEncryptionFailed(msg),
            CryptoError::MessageDecryptionFailed(msg) => Self::MessageDecryptionFailed(msg),
            CryptoError::AeadWrappedKeyBlockCount { expected, actual } => {
                Self::AeadWrappedKeyBlockCount { expected, actual }
            }
            other => Self::InvalidMessage(other.to_string()),
        }
    }
}
