#![deny(missing_docs)]
//! Implementation of Ring's DHT
//! which is based on CHORD, ref: <https://pdos.csail.mit.edu/papers/ton:chord/paper-ton.pdf>
//! With high probability, the number of nodes that must be contacted to find a successor in an N-node network is O(log N).

mod chord;
/// Delivery toward a node DID: greedy progress and at most one handoff past the destination.
pub mod delivery;
pub mod did;
/// Storage entry model used by Chord-backed DHT storage.
pub mod entry;
/// Finger table for Rings
pub mod finger;
/// The holder of a relay inbox key: the first node from the key's owner on that holds relay mail.
pub mod relay_holder;
/// Periodic DHT topology, storage, and finger maintenance runner.
///
/// ```text
/// Maintenance wake
///       |
///       v
/// Clean unavailable transports and stale topology
///       |
///       v
/// Stabilize successor/predecessor relationships
///       |
///       +--------------------+
///       |                    |
///       v                    v
/// Reserve storage       Begin or resume one
/// repair work           finger-range proof
///       |                    |
///       v                    v
/// Deliver bounded       Send one correlated
/// repair chunk          successor lookup
///       |                    |
///       +----------+---------+
///                  |
///                  v
///       Recompute absolute deadlines
///                  |
///                  v
///           Sleep or observe stop
/// ```
mod stabilization;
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
pub use chord::EntryStorage;
pub(crate) use chord::LookupSettlement;
pub(crate) use chord::OperateRoute;
pub use chord::PeerRing;
pub use chord::PeerRingAction;
pub(crate) use chord::PlacementLookup;
pub use chord::RemoteAction as PeerRingRemoteAction;
pub use chord::RemovalRecord;
pub use chord::RemovalStorage;
pub(crate) use chord::ReplicaAcknowledgement;
pub(crate) use chord::ReplicationStep;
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
/// Test helper exposing the scheduler deadline for an in-flight finger lookup.
#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) use stabilization::finger_awaiting_report_deadline_for_test;
/// Test helper exposing deterministic first finger convergence deadlines.
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(crate) use stabilization::finger_schedule_deadline_for_test;
/// Test helper exposing the deadline after stale browser-resume rephasing.
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(crate) use stabilization::finger_schedule_resumed_deadline_for_test;
#[cfg(all(test, target_family = "wasm"))]
pub(crate) use stabilization::maintenance_phase_trace_for_test;
#[cfg(all(test, target_family = "wasm"))]
pub(crate) use stabilization::reset_maintenance_phase_trace_for_test;
pub(crate) use stabilization::InboxDelivery;
#[cfg(all(test, target_family = "wasm"))]
pub(crate) use stabilization::MaintenancePhaseEvent;
#[cfg(all(test, target_family = "wasm"))]
pub(crate) use stabilization::MaintenancePhaseKind;
pub use stabilization::Stabilizer;
pub use stabilization::StorageRepairOutcome;
pub(crate) use stabilization::DISCONNECTED_CONNECTION_GRACE_MS;
pub(crate) use storage::StorageSyncDelivery;
pub(crate) use storage::StorageSyncDeliveryCursor;
pub use storage::StorageSyncDestination;
pub use storage::StorageSyncPurpose;
pub use storage::StorageSyncRoute;
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(crate) use storage::StorageSyncTarget;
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
