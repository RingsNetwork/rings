//! Message and MessageHandler
/// Message serialization, compression, and decoding helpers.
mod encoder;
pub use encoder::Decoder;
pub use encoder::Encoded;
pub use encoder::Encoder;

mod effects;
#[cfg(all(test, feature = "wasm", target_family = "wasm"))]
pub(crate) use effects::browser_task_yield_guard_counts_for_test;
#[cfg(all(test, feature = "wasm", target_family = "wasm"))]
pub(crate) use effects::reset_browser_task_yield_guard_counts_for_test;
#[cfg(all(test, feature = "wasm", target_family = "wasm"))]
pub(crate) use effects::yield_browser_task;
pub(crate) use effects::yield_core_actor_step;
#[cfg(all(test, feature = "wasm", target_family = "wasm"))]
pub(crate) use effects::CORE_ACTOR_BROWSER_YIELD_INTERVAL;

/// Signed message payload envelopes, transactions, and wire framing.
mod payload;
pub(crate) use payload::may_start_compressed_payload;
pub(crate) use payload::DelegationRef;
pub use payload::ForwarderProof;
pub(crate) use payload::LinkControl;
pub(crate) use payload::LinkFrame;
pub use payload::LinkMacProof;
pub use payload::MessagePayload;
pub(crate) use payload::PacketSlots;
pub use payload::PayloadSender;
pub use payload::PeerWireVersion;
pub(crate) use payload::SlotEncoding;
pub use payload::Transaction;
pub(crate) use payload::WirePayload;
pub use payload::WireVersionMismatch;
pub(crate) use payload::MAX_COMPRESSED_FRAME_WIRE_BYTES;
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(crate) use payload::WIRE_COMPRESSION_DICT;
pub use payload::WIRE_VERSION;

mod admission_delegation;
pub(crate) use admission_delegation::EdgeRelation;
pub use admission_delegation::MessageLimit;
pub(crate) use admission_delegation::OriginQuotaCharge;
pub use admission_delegation::ReplayWindow;
mod quota;
pub use quota::OriginQuota;
pub use quota::OriginQuotaArithmeticError;
pub use quota::OriginQuotaConfig;
pub use quota::OriginQuotaConfigError;
pub use quota::OriginQuotaCounters;
pub use quota::OriginQuotaError;
pub use quota::OriginQuotaInstant;
pub use quota::OriginQuotaKey;
pub use quota::OriginQuotaLaneConfig;
pub use quota::OriginQuotaLaneCounters;
pub use quota::OriginQuotaVerdict;
pub use quota::DEFAULT_ORIGIN_QUOTA_BYTES_PER_SECOND;
pub use quota::DEFAULT_ORIGIN_QUOTA_BYTE_BURST;
pub use quota::DEFAULT_ORIGIN_QUOTA_MESSAGES_PER_SECOND;
pub use quota::DEFAULT_ORIGIN_QUOTA_MESSAGE_BURST;
pub use quota::DEFAULT_ORIGIN_QUOTA_RECORDS_PER_LANE;
pub use quota::DELEGATED_MIN_CHARGE;
pub use types::MessageCategory;

mod replay;
pub use replay::observe;
pub(crate) use replay::spent_at;
pub(crate) use replay::Admission;
pub(crate) use replay::LinkWindows;
pub(crate) use replay::RelayAdmission;
pub(crate) use replay::RelayDelivery;
pub use replay::ReplayCounters;
pub use replay::ReplayRecord;
pub use replay::ReplayStorage;
pub use replay::SequenceState;
pub use replay::SequenceVerdict;
pub use replay::StreamKey;
pub use replay::TransactionDigest;

/// Complete signed transaction identity used to track relay inbox consumption (#1208).
///
/// Keying consumption by `(stream, sequence, digest)` instead of the caller-chosen `tx_id: Uuid`
/// ensures that two distinct signed transactions sharing a UUID never alias in flight tracking.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct RelayTransactionId {
    /// Destination-scoped stream identity `(network_id, origin_account, destination, class)`.
    pub(crate) stream: StreamKey,
    /// Sequence number within `stream`.
    pub(crate) sequence: u64,
    /// Canonical digest of the exact signed [`Transaction`].
    pub(crate) digest: TransactionDigest,
}

impl RelayTransactionId {
    /// Derive the complete signed transaction identity of `transaction` in `network_id`.
    pub(crate) fn of(transaction: &Transaction, network_id: u32) -> crate::error::Result<Self> {
        Ok(Self {
            stream: transaction.stream_key(network_id)?,
            sequence: transaction.sequence,
            digest: transaction.digest()?,
        })
    }
}
pub use replay::TransactionForkEvidence;
pub(crate) use replay::TransactionReplay;
pub(crate) use replay::RECEIVER_STREAM_SHARES;
pub use replay::REORDER_DEADLINE;
pub use replay::REORDER_WINDOW;
pub use replay::TRANSACTION_REPLAY_RECORD_MAX_BYTES;
pub use replay::TRANSACTION_REPLAY_STORE_MAX_BYTES;
pub use replay::TRANSACTION_REPLAY_STORE_MAX_RECORDS;
pub use replay::TRANSACTION_REPLAY_STREAM_CAPACITY;
pub use replay::TRANSACTION_REPLAY_WINDOW;

pub use crate::fair_admission::FloorUse;
pub use crate::fair_admission::Principal;
pub use crate::fair_admission::ShareRefusal;
pub use crate::fair_admission::SlotFloorUse;
pub use crate::fair_admission::SlotRoster;

pub mod types;
pub use types::*;

pub mod handlers;
pub use handlers::HandleMsg;
pub use handlers::HandlerContext;
pub use handlers::HandlerCtx;
pub use handlers::MessageHandler;

pub use crate::swarm::storage_api::ChordStorageInterface;
pub use crate::swarm::storage_api::ChordStorageInterfaceCacheChecker;
pub use crate::swarm::storage_api::ScopedStorage;

/// Relay paths, hop budgets, and signature verification protocols.
mod protocols;
pub(crate) use protocols::verify_message_under;
pub use protocols::DomainTag;
pub use protocols::HopBudget;
pub use protocols::MessageRelay;
pub use protocols::MessageSigner;
pub use protocols::MessageVerification;
pub use protocols::MessageVerificationExt;
pub use protocols::OutboundPath;
pub use protocols::RelayPath;
pub use protocols::ReturnPath;
pub use protocols::SignalingPath;
pub use protocols::SigningDomain;
