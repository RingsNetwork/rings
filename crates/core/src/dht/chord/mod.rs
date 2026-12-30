//! Chord peer-ring model and protocol implementations.

/// Chord routing actions and topology metadata.
mod action;
mod carrier_store;
mod peer_ring;
/// Chord storage placement, routing, and key namespace definitions.
mod storage;

pub use action::PeerRingAction;
pub use action::RemoteAction;
pub use action::TopoInfo;
pub use carrier_store::ChargedRegister;
pub use carrier_store::ChargedRemove;
pub use carrier_store::RemovalRecord;
pub use carrier_store::RemovalStorage;
pub(crate) use carrier_store::REMOVAL_PROOF_CHUNK_SHARES;
pub(crate) use carrier_store::REMOVAL_SHARES;
pub(crate) use peer_ring::build_initial_reconcile_sketch;
pub(crate) use peer_ring::delta_reverse::DeltaJoinOutcome;
pub(crate) use peer_ring::delta_reverse::ForceFullDirection;
pub(crate) use peer_ring::delta_reverse::ReverseFallbackTarget;
pub(crate) use peer_ring::is_skippable_local_republish_error;
pub(crate) use peer_ring::DetachedSendWatchGuard;
pub use peer_ring::EntryStorage;
pub(crate) use peer_ring::PeerEpochFence;
pub use peer_ring::PeerRing;
pub(crate) use peer_ring::PeerTransitionGuard;
pub(crate) use peer_ring::ReplicaAcknowledgement;
pub(crate) use peer_ring::ReplicationStep;
pub(crate) use peer_ring::RingTopology;
pub(crate) use peer_ring::SendAdmissionToken;
pub(crate) use storage::LookupSettlement;
pub(crate) use storage::OperateRoute;
pub(crate) use storage::PlacementLookup;
pub(crate) use storage::StorageKey;

#[cfg(all(not(all(feature = "wasm", target_family = "wasm")), test))]
mod tests;
