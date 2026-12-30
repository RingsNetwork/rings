#![deny(missing_docs)]
//! Implementation of Ring's DHT
//! which is based on CHORD, ref: <https://pdos.csail.mit.edu/papers/ton:chord/paper-ton.pdf>
//! With high probability, the number of nodes that must be contacted to find a successor in an N-node network is O(log N).

mod chord;
/// Delivery toward a node DID: greedy progress and at most one handoff past the destination.
pub mod delivery;
pub use rings_identity::did;
/// Storage entry model used by Chord-backed DHT storage.
pub mod entry;
/// Finger table for Rings
pub mod finger;
pub mod reconcile;
/// The holder of a relay inbox key: the first node from the key's owner on that holds relay mail.
pub mod relay_holder;
mod storage;
pub mod successor;
/// Pure Chord topology transition model.
pub mod topology;
pub mod types;
/// Chord-style virtual positions for storage ownership.
pub mod virtual_node;

pub(crate) use chord::build_initial_reconcile_sketch;
pub use chord::ChargedRegister;
pub use chord::ChargedRemove;
pub(crate) use chord::DeltaJoinOutcome;
pub(crate) use chord::DetachedSendWatchGuard;
pub use chord::EntryStorage;
pub(crate) use chord::ForceFullDirection;
pub(crate) use chord::LookupSettlement;
pub(crate) use chord::OperateRoute;
pub(crate) use chord::PeerEpochFence;
pub use chord::PeerRing;
pub use chord::PeerRingAction;
pub(crate) use chord::PeerTransitionGuard;
pub(crate) use chord::PlacementLookup;
pub use chord::RemoteAction as PeerRingRemoteAction;
pub use chord::RemovalRecord;
pub use chord::RemovalStorage;
pub(crate) use chord::ReplicaAcknowledgement;
pub(crate) use chord::ReplicationStep;
pub(crate) use chord::ReverseFallbackTarget;
pub(crate) use chord::SendAdmissionToken;
pub(crate) use chord::StorageKey;
pub use chord::TopoInfo;
pub(crate) use chord::REMOVAL_PROOF_CHUNK_SHARES;
pub(crate) use chord::REMOVAL_SHARES;
pub use did::Did;
/// Correlation token used by asynchronous finger lookup reports.
pub use finger::FingerFixRequest;
pub use finger::FingerTable;
pub use finger::DEFAULT_FINGER_TABLE_SIZE;
pub use relay_holder::PreviousHolder;
pub use relay_holder::RelayCustody;
pub use relay_holder::RelayReplication;
pub(crate) use storage::StorageSyncDelivery;
pub(crate) use storage::StorageSyncDeliveryCursor;
pub use storage::StorageSyncDestination;
pub use storage::StorageSyncPurpose;
pub use storage::StorageSyncRoute;
pub(crate) use storage::StorageSyncTarget;
pub(crate) use storage::StorageTargetSnapshot;
pub use types::Chord;
pub use types::ChordStorageCache;
pub use types::ChordStorageRepair;
pub use types::ChordStorageSync;
pub use virtual_node::default_storage_virtual_positions_per_owner;
pub use virtual_node::StorageVirtualNodes;
pub use virtual_node::VirtualNode;
pub use virtual_node::VirtualNodeConfig;
pub use virtual_node::DEFAULT_STORAGE_VIRTUAL_POSITIONS_PER_OWNER;
pub use virtual_node::MAX_STORAGE_VIRTUAL_POSITIONS_PER_OWNER;

pub use crate::swarm::stabilization::Stabilizer;
pub use crate::swarm::stabilization::StorageRepairOutcome;

#[cfg(test)]
pub mod tests {
    //! test
    use super::*;
    use crate::ecc::tests::gen_ordered_key_vec;

    /// Test get ordered did list
    pub fn gen_ordered_dids(n: usize) -> Vec<Did> {
        gen_ordered_key_vec(n)
            .iter()
            .map(|x| x.address().into())
            .collect()
    }
}
