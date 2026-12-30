//! DHT storage ownership, repair, and sync transitions.
//!
//! The Chord ring decides physical successor topology. This module decides
//! storage-specific ownership on top of that topology: affine replica
//! placement, storage virtual-node ownership, read repair, and sync hand-off.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::Deserialize;
use serde::Serialize;

use super::chord::PeerRing;
use super::chord::PeerRingAction;
use super::chord::RemoteAction;
use super::entry::PlacedEntry;
use super::topology;
use super::topology::FindSuccessorStep;
use super::topology::TopologyState;
use super::types::Chord;
use super::virtual_node::StorageVirtualNodes;
use super::virtual_node::VirtualNode;
use super::Did;
use crate::error::Error;
use crate::error::Result;

mod repair;
/// Storage handoff and anti-entropy sync batching.
mod sync;

/// Storage-sync transition kind.
///
/// Cleanup law: only [`StorageSyncPurpose::OwnershipHandoff`] reports can prove
/// source-side deletion. [`StorageSyncPurpose::AdditiveRepair`] is copy-only and
/// must never create a delete-capable ack.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
pub enum StorageSyncPurpose {
    /// Ownership changed and the sender may delete after a durable matching ack.
    OwnershipHandoff,
    /// Additive read-repair or anti-entropy copy.
    AdditiveRepair,
    /// Element-level additive delta repair carrying `(baseline_digest, request_id, responder_digest)` (#1467).
    DeltaRepair([u8; 32], u64, [u8; 32]),
}

impl StorageSyncPurpose {
    /// Returns whether reports for this sync kind may drive source cleanup: exactly the syncs
    /// that move ownership.
    pub const fn permits_source_cleanup(self) -> bool {
        matches!(self, Self::OwnershipHandoff)
    }

    /// Returns `(baseline_digest, request_id, responder_digest)` if this sync carries a delta.
    pub const fn delta_meta(self) -> Option<([u8; 32], u64, [u8; 32])> {
        match self {
            Self::DeltaRepair(baseline, request_id, responder) => {
                Some((baseline, request_id, responder))
            }
            Self::OwnershipHandoff | Self::AdditiveRepair => None,
        }
    }

    /// Returns whether this sync kind carries an element-level delta rather than a full carrier.
    pub const fn is_delta(self) -> bool {
        matches!(self, Self::DeltaRepair(_, _, _))
    }
}

/// Destination semantics for a storage sync hand-off.
///
/// Routing law:
/// - [`StorageSyncDestination::PhysicalOwner`] is routed as a node DID through
///   physical Chord membership.
/// - [`StorageSyncDestination::PlacementKey`] is routed through storage
///   ownership for that placement key.
///
/// Safety: a physical-owner receiver still validates each placement before
/// acking, so a stale sender cannot trigger local cleanup for a key the receiver
/// does not own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
pub enum StorageSyncDestination {
    /// Route to a physical node DID, then let the receiver validate entry ownership.
    PhysicalOwner(Did),
    /// Route through storage ownership for this placement key.
    PlacementKey(Did),
}

impl StorageSyncDestination {
    /// Build a physical-owner sync destination.
    pub const fn physical_owner(did: Did) -> Self {
        Self::PhysicalOwner(did)
    }

    /// Build a placement-key sync destination.
    pub const fn placement_key(did: Did) -> Self {
        Self::PlacementKey(did)
    }

    /// Return the DID placed in the relay destination.
    pub fn did(self) -> Did {
        match self {
            Self::PhysicalOwner(did) | Self::PlacementKey(did) => did,
        }
    }

    /// Return the routing semantics for this destination.
    pub const fn route(self) -> StorageSyncRoute {
        match self {
            Self::PhysicalOwner(_) => StorageSyncRoute::PhysicalOwner,
            Self::PlacementKey(_) => StorageSyncRoute::PlacementKey,
        }
    }
}

/// Routing semantics for a storage sync hand-off.
///
/// The route is paired with the outer [`PeerRingAction::RemoteAction`] target,
/// so the action tree carries the destination DID exactly once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub enum StorageSyncRoute {
    /// Interpret the action target as a physical node DID.
    PhysicalOwner,
    /// Interpret the action target as a storage placement key.
    PlacementKey,
}

impl StorageSyncRoute {
    /// Combine this route with the action target DID to form a wire destination.
    pub const fn destination(self, target: Did) -> StorageSyncDestination {
        match self {
            Self::PhysicalOwner => StorageSyncDestination::physical_owner(target),
            Self::PlacementKey => StorageSyncDestination::placement_key(target),
        }
    }
}

/// Lowered storage-sync delivery ready for the message layer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StorageSyncDelivery {
    /// Sync transition kind (`OwnershipHandoff` vs `AdditiveRepair`).
    purpose: StorageSyncPurpose,
    /// Wire destination for this batch of entries.
    destination: StorageSyncDestination,
    /// Placed entries included in this delivery batch.
    data: Vec<PlacedEntry>,
}

/// Stable identity used to continue bounded storage repair across changing plans.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct StorageSyncDeliveryCursor {
    /// Sync transition kind of the delivery.
    purpose: StorageSyncPurpose,
    /// Wire destination of the delivery.
    destination: StorageSyncDestination,
    /// Sorted placement keys belonging to the delivery batch.
    placement_keys: Vec<Did>,
    /// Sorted carrier identities `(placement_key, kind, entry_did)` distinguishing colliding
    /// affine-coset carriers that share a placement key across separate singleton batches.
    carrier_keys: Vec<(Did, u8, Did)>,
}

impl StorageSyncDeliveryCursor {
    /// Return the storage-sync purpose represented by this cursor key.
    pub(crate) const fn purpose(&self) -> StorageSyncPurpose {
        self.purpose
    }

    /// Return the wire destination represented by this cursor key.
    pub(crate) const fn destination(&self) -> StorageSyncDestination {
        self.destination
    }

    /// Return the sorted placement keys belonging to this delivery batch.
    pub(crate) fn placement_keys(&self) -> &[Did] {
        &self.placement_keys
    }
}

impl StorageSyncDelivery {
    /// Construct a [`StorageSyncDelivery`] directly from its lowered wire parts.
    fn from_parts(
        purpose: StorageSyncPurpose,
        destination: StorageSyncDestination,
        data: Vec<PlacedEntry>,
    ) -> Self {
        Self {
            purpose,
            destination,
            data,
        }
    }

    /// Construct a [`StorageSyncDelivery`] from a `(target, route)` pair.
    fn from_route(
        purpose: StorageSyncPurpose,
        target: Did,
        route: StorageSyncRoute,
        data: Vec<PlacedEntry>,
    ) -> Self {
        // Invariant: `destination` is the unique wire interpretation of
        // `(target, route)`. Transport computes the physical next hop from the
        // destination at send time, so this lowered value does not pretend that
        // the action target is already a relay hop.
        Self {
            purpose,
            destination: route.destination(target),
            data,
        }
    }

    /// Borrow the placed entries included in this delivery batch.
    pub(crate) fn data(&self) -> &[PlacedEntry] {
        &self.data
    }

    /// Consume this delivery into the wire purpose, destination, and payload data.
    pub(crate) fn into_message_parts(
        self,
    ) -> (StorageSyncPurpose, StorageSyncDestination, Vec<PlacedEntry>) {
        (self.purpose, self.destination, self.data)
    }

    /// Return the stable repair cursor key for this delivery.
    ///
    /// Entry values are intentionally excluded. Replacing a value at the same
    /// placement preserves the delivery's scheduling identity while changes to
    /// batch membership produce a distinct key.
    pub(crate) fn cursor_key(&self) -> StorageSyncDeliveryCursor {
        let mut placement_keys = self
            .data
            .iter()
            .map(|placed| placed.key)
            .collect::<Vec<_>>();
        placement_keys.sort_unstable();
        let mut carrier_keys = self
            .data
            .iter()
            .map(|placed| (placed.key, placed.entry.kind as u8, placed.entry.did))
            .collect::<Vec<_>>();
        carrier_keys.sort_unstable();
        StorageSyncDeliveryCursor {
            purpose: self.purpose,
            destination: self.destination,
            placement_keys,
            carrier_keys,
        }
    }
}

/// Local vs remote ownership target for a storage placement key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StorageSyncTarget {
    /// This node owns the placement locally.
    Local,
    /// A remote node owns the placement at the given wire destination.
    Remote(StorageSyncDestination),
}

/// Atomic topology + virtual-node ownership snapshot for storage reconciliation (#1381).
pub(crate) struct StorageTargetSnapshot {
    /// Captured authenticated Chord topology state.
    state: TopologyState,
    /// Direct 1-hop referenced peers in `state` (excluding unauthenticated 2-hop `bridged` hints).
    referenced: BTreeSet<Did>,
    /// Precomputed virtual-node ring over `state`.
    vnodes: StorageVirtualNodes,
}

impl StorageTargetSnapshot {
    /// Return whether `peer` is a registered virtual-node owner in this snapshot.
    pub(crate) fn knows_vnode_owner(&self, peer: Did) -> bool {
        self.vnodes.contains_owner(peer)
    }

    /// Return whether `peer` is a direct 1-hop referenced neighbor in `state` (excluding 2-hop `bridged`).
    pub(crate) fn is_referenced_peer(&self, peer: Did) -> bool {
        self.referenced.contains(&peer)
    }

    /// Return a view of this snapshot whose virtual-node ring also includes `peer` (`owners ∪ {peer}`),
    /// enabling symmetric scope agreement across directed Chord edges when `peer` is connected.
    pub(crate) fn with_vnode_peer(&self, peer: Did) -> Self {
        Self {
            state: self.state.clone(),
            referenced: self.referenced.clone(),
            vnodes: self.vnodes.with_extra_owner(peer),
        }
    }

    /// Compute a 64-bit fingerprint of the ring ownership bracket `(owner, predecessor_owner)`
    /// for every placement key in `keys`, so `PhysicalOwner` repair cooldowns invalidate when any
    /// membership change alters ownership or boundary predecessors of those placements while
    /// surviving unrelated churn elsewhere on the ring.
    pub(crate) fn ownership_fingerprint(&self, keys: &[Did]) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mix_did = |h: &mut u64, did: Did| {
            for byte in did.as_bytes() {
                *h ^= u64::from(*byte);
                *h = h.wrapping_mul(0x0100_0000_01b3);
            }
        };
        let physical_ring: Option<Vec<Did>> = self
            .vnodes
            .owner_for_key(self.state.local)
            .is_none()
            .then(|| {
                let mut peers: Vec<Did> = self
                    .referenced
                    .iter()
                    .copied()
                    .chain(self.state.bridged.keys().copied())
                    .chain(std::iter::once(self.state.local))
                    .collect();
                peers.sort_unstable();
                peers.dedup();
                peers
            });
        for &key in keys {
            mix_did(&mut hash, key);
            if let Some((owner, pred)) = self.vnodes.owner_and_predecessor_for_key(key) {
                mix_did(&mut hash, owner);
                mix_did(&mut hash, pred);
            } else if let Some(peers) = physical_ring.as_ref().filter(|p| !p.is_empty()) {
                let idx = peers.partition_point(|peer| *peer < key);
                let succ_idx = if idx < peers.len() { idx } else { 0 };
                let pred_idx = if succ_idx == 0 {
                    peers.len() - 1
                } else {
                    succ_idx - 1
                };
                if let (Some(&succ), Some(&pred)) = (peers.get(succ_idx), peers.get(pred_idx)) {
                    mix_did(&mut hash, succ);
                    mix_did(&mut hash, pred);
                }
            }
        }
        hash
    }

    /// Classify whether `placement_key` is owned locally or by a remote [`StorageSyncDestination`]
    /// in this snapshot.
    pub(crate) fn target_for(&self, placement_key: Did) -> StorageSyncTarget {
        if let Some(owner) = self.vnodes.owner_for_key(placement_key) {
            if owner == self.state.local {
                StorageSyncTarget::Local
            } else {
                StorageSyncTarget::Remote(StorageSyncDestination::PhysicalOwner(owner))
            }
        } else {
            match topology::find_successor(&self.state, placement_key) {
                FindSuccessorStep::Local(_) => StorageSyncTarget::Local,
                FindSuccessorStep::Remote { .. } => {
                    StorageSyncTarget::Remote(StorageSyncDestination::PlacementKey(placement_key))
                }
            }
        }
    }
}

/// Quotient `items` by `key_of`, folding each fibre with the fallible semilattice `join` while
/// preserving the first-observation order of every distinct key.
///
/// Law (Order-Preserving Fibre Quotient):
/// - Uniqueness: all returned elements have pairwise distinct `key_of` projections.
/// - Order: keys appear in strictly increasing index of their first occurrence in `items`.
/// - Completeness: each returned element for key $k$ equals the left-to-right fold under `join`
///   of every input element in fibre $k^{-1}(k)$.
pub(crate) fn coalesce_by_key<T, K>(
    items: impl IntoIterator<Item = T>,
    mut key_of: impl FnMut(&T) -> K,
    mut join: impl FnMut(&T, T) -> Result<T>,
) -> Result<Vec<T>>
where
    K: Ord,
{
    let mut by_key = BTreeMap::<K, (usize, T)>::new();
    for (order, item) in items.into_iter().enumerate() {
        let key = key_of(&item);
        if let Some((_, existing)) = by_key.get_mut(&key) {
            *existing = join(existing, item)?;
        } else {
            by_key.insert(key, (order, item));
        }
    }
    let mut ordered: Vec<(usize, T)> = by_key.into_values().collect();
    ordered.sort_by_key(|(order, _)| *order);
    Ok(ordered.into_iter().map(|(_, item)| item).collect())
}

impl PeerRingAction {
    /// Build a remote ownership-handoff sync action for `data` toward `destination`.
    pub(crate) fn sync_entries_for_handoff(
        destination: StorageSyncDestination,
        data: Vec<PlacedEntry>,
    ) -> Self {
        Self::sync_entries(StorageSyncPurpose::OwnershipHandoff, destination, data)
    }

    /// Build a remote additive-repair sync action for `data` toward `destination`.
    pub(crate) fn sync_entries_for_repair(
        destination: StorageSyncDestination,
        data: Vec<PlacedEntry>,
    ) -> Self {
        Self::sync_entries(StorageSyncPurpose::AdditiveRepair, destination, data)
    }

    /// Build a remote element-level delta-repair sync action bound to
    /// `(baseline_digest, request_id, responder_digest)` (#1467).
    pub(crate) fn sync_entries_for_delta_repair(
        destination: StorageSyncDestination,
        baseline_digest: [u8; 32],
        request_id: u64,
        responder_digest: [u8; 32],
        data: Vec<PlacedEntry>,
    ) -> Self {
        Self::sync_entries(
            StorageSyncPurpose::DeltaRepair(baseline_digest, request_id, responder_digest),
            destination,
            data,
        )
    }

    /// Build a remote `SyncEntriesWithSuccessor` action with the given `purpose`, `destination`, and `data`.
    fn sync_entries(
        purpose: StorageSyncPurpose,
        destination: StorageSyncDestination,
        data: Vec<PlacedEntry>,
    ) -> Self {
        Self::RemoteAction(destination.did(), RemoteAction::SyncEntriesWithSuccessor {
            purpose,
            route: destination.route(),
            data,
        })
    }

    /// Lower this action tree into storage-sync deliveries.
    fn storage_sync_deliveries(self) -> Result<Vec<StorageSyncDelivery>> {
        let mut deliveries = Vec::new();
        self.collect_storage_sync_deliveries(&mut deliveries)?;
        Ok(deliveries)
    }

    /// Lower this action tree into storage-sync deliveries, merging delivery
    /// leaves that share the same wire purpose and destination.
    ///
    /// Safety law: coalescing is restricted to identical `(purpose,
    /// destination)` pairs. `PlacementKey` destinations therefore keep their
    /// placement identity, and physical-owner batches still let the receiver
    /// validate each placement independently before acking.
    pub(crate) fn coalesced_storage_sync_deliveries(self) -> Result<Vec<StorageSyncDelivery>> {
        let mut by_route =
            BTreeMap::<(StorageSyncPurpose, StorageSyncDestination), Vec<PlacedEntry>>::new();
        for delivery in self.storage_sync_deliveries()? {
            let (purpose, destination, data) = delivery.into_message_parts();
            by_route
                .entry((purpose, destination))
                .or_default()
                .extend(data);
        }

        let mut deliveries = Vec::new();
        for ((purpose, destination), data) in by_route {
            let coalesced = coalesce_by_key(
                data,
                |placed| (placed.key, placed.entry.kind, placed.entry.did),
                PlacedEntry::join,
            )?;
            for batch in sync::sync_entries_batches(purpose, coalesced, sync::SYNC_BATCH_MAX_BYTES)?
            {
                deliveries.push(StorageSyncDelivery::from_parts(purpose, destination, batch));
            }
        }
        Ok(deliveries)
    }

    /// Recursively flatten `SyncEntriesWithSuccessor` leaves from this action tree into `deliveries`.
    fn collect_storage_sync_deliveries(
        self,
        deliveries: &mut Vec<StorageSyncDelivery>,
    ) -> Result<()> {
        match self {
            Self::None => Ok(()),
            Self::RemoteAction(
                target,
                RemoteAction::SyncEntriesWithSuccessor {
                    purpose,
                    route,
                    data,
                },
            ) => {
                deliveries.push(StorageSyncDelivery::from_route(
                    purpose, target, route, data,
                ));
                Ok(())
            }
            Self::MultiActions(actions) => {
                for action in actions {
                    action.collect_storage_sync_deliveries(deliveries)?;
                }
                Ok(())
            }
            action => Err(Error::unexpected_peer_ring_action(action)),
        }
    }
}

impl PeerRing {
    /// Return whether the storage virtual-node registry is enabled.
    pub fn storage_virtual_nodes_enabled(&self) -> Result<bool> {
        Ok(self.storage_virtual_node_config().is_enabled())
    }

    /// Return virtual storage positions owned by `owner`.
    pub fn storage_virtual_positions(&self, owner: Did) -> Result<Vec<VirtualNode>> {
        Ok(self.storage_virtual_nodes()?.positions_for_owner(owner))
    }

    /// Return the observed virtual-node physical owner for `placement_key`, if virtual nodes are enabled.
    pub(super) fn observed_storage_virtual_owner(&self, placement_key: Did) -> Result<Option<Did>> {
        Ok(self.storage_virtual_nodes()?.owner_for_key(placement_key))
    }

    /// Build the [`StorageVirtualNodes`] registry for the current topology snapshot.
    fn storage_virtual_nodes(&self) -> Result<StorageVirtualNodes> {
        let state = self.topology_state()?;
        Ok(self.storage_virtual_nodes_for_topology(&state))
    }

    /// Build the [`StorageVirtualNodes`] registry from an authenticated `TopologyState` snapshot.
    fn storage_virtual_nodes_for_topology(&self, state: &TopologyState) -> StorageVirtualNodes {
        // Pre: `state` is this node's authenticated topology view.
        // Post: the virtual-owner set is `{local} ∪ { p | Referenced(n, p) } ∪ dom(bridged)`,
        // so non-transitive cliques compute the same VNode ring across bridges.
        let mut owners = state.referenced_peers();
        owners.extend(state.bridged.keys().copied());
        owners.insert(state.local);
        StorageVirtualNodes::from_owners(self.storage_virtual_node_config(), owners)
    }

    /// Resolve the routing action to reach the storage owner responsible for `placement_key`.
    pub(crate) fn find_storage_owner(&self, placement_key: Did) -> Result<PeerRingAction> {
        if let Some(owner) = self.observed_storage_virtual_owner(placement_key)? {
            if owner == self.did {
                Ok(PeerRingAction::Some(owner))
            } else {
                Ok(PeerRingAction::RemoteAction(
                    owner,
                    RemoteAction::FindSuccessor(placement_key),
                ))
            }
        } else {
            self.find_successor(placement_key)
        }
    }

    /// Capture a consistent `(topology_epoch, StorageTargetSnapshot)` pair under a single
    /// topology lock so repair cooldown synchronization never mixes a stale epoch with a newer
    /// ownership snapshot.
    pub(crate) fn storage_target_snapshot_with_epoch(
        &self,
    ) -> Result<(u64, StorageTargetSnapshot)> {
        let (epoch, state) =
            self.with_topology_state(|state| (self.topology_epoch().current(), state.clone()))?;
        let referenced = state.referenced_peers();
        let vnodes = self.storage_virtual_nodes_for_topology(&state);
        Ok((epoch, StorageTargetSnapshot {
            state,
            referenced,
            vnodes,
        }))
    }

    /// Capture an atomic [`StorageTargetSnapshot`] of local topology and virtual-node ownership.
    pub(crate) fn storage_target_snapshot(&self) -> Result<StorageTargetSnapshot> {
        Ok(self.storage_target_snapshot_with_epoch()?.1)
    }

    /// Classify whether `placement_key` is owned locally or by a remote [`StorageSyncDestination`].
    pub(crate) fn storage_sync_target(&self, placement_key: Did) -> Result<StorageSyncTarget> {
        if let Some(owner) = self.observed_storage_virtual_owner(placement_key)? {
            if owner == self.did {
                Ok(StorageSyncTarget::Local)
            } else {
                Ok(StorageSyncTarget::Remote(
                    StorageSyncDestination::PhysicalOwner(owner),
                ))
            }
        } else {
            match self.find_successor(placement_key)? {
                // In non-virtual storage, `Some(_)` means this node's local
                // Chord view has reached the terminal storage branch. The
                // witness DID may be the successor for lookup fallback, not a
                // remote owner that should receive this placement.
                PeerRingAction::Some(_) => Ok(StorageSyncTarget::Local),
                PeerRingAction::RemoteAction(_, RemoteAction::FindSuccessor(_)) => Ok(
                    StorageSyncTarget::Remote(StorageSyncDestination::PlacementKey(placement_key)),
                ),
                action => Err(Error::unexpected_peer_ring_action(action)),
            }
        }
    }

    /// Compute the next physical hop for sending a storage-sync batch to `destination`.
    pub(crate) fn next_hop_for_storage_sync(
        &self,
        destination: StorageSyncDestination,
    ) -> Result<Option<Did>> {
        match destination {
            StorageSyncDestination::PhysicalOwner(_) => self
                .with_topology_state(|state| self.next_hop_for_storage_sync_in(state, destination)),
            StorageSyncDestination::PlacementKey(_) => {
                // Take an owned topology snapshot before deriving/sorting virtual-node positions
                // so `PlacementKey` lookups never hold the topology lock during vnode construction.
                let state = self.topology_state()?;
                Ok(self.next_hop_for_storage_sync_in(&state, destination))
            }
        }
    }

    /// Whether one topology snapshot proves this route now: the check of
    /// [`Self::with_permitted_storage_sync_route`] with no operation.
    pub(crate) fn storage_sync_route_still_permits(
        &self,
        destination: StorageSyncDestination,
        next_hop: Did,
    ) -> Result<bool> {
        Ok(self
            .with_permitted_storage_sync_route(destination, next_hop, || ())?
            .is_some())
    }

    /// Execute `operation` only while one topology snapshot proves this route.
    ///
    /// The topology transition lock remains held through `operation`. This is
    /// the DHT half of final transport admission: the caller can synchronously
    /// check connection ownership and readiness without a route transition
    /// crossing that check.
    pub(crate) fn with_permitted_storage_sync_route<T>(
        &self,
        destination: StorageSyncDestination,
        next_hop: Did,
        operation: impl FnOnce() -> T,
    ) -> Result<Option<T>> {
        self.with_topology_state(|state| {
            self.storage_sync_route_permits_in(state, destination, next_hop)
                .then(operation)
        })
    }

    /// Return whether `state` registers `next_hop` and selects it as the next hop for `destination`.
    fn storage_sync_route_permits_in(
        &self,
        state: &TopologyState,
        destination: StorageSyncDestination,
        next_hop: Did,
    ) -> bool {
        Self::routing_peer_registered_in(state, next_hop)
            && self.next_hop_for_storage_sync_in(state, destination) == Some(next_hop)
    }

    /// `Referenced(n, p)`, extended to the local node: a route may terminate here.
    fn routing_peer_registered_in(state: &TopologyState, peer: Did) -> bool {
        peer == state.local || state.references(peer)
    }

    /// Resolve the next physical hop for `destination` using only the topology snapshot `state`.
    ///
    /// Pre: `state` is one authenticated topology snapshot.
    /// Post: both route registration and next-hop selection use only `state`.
    fn next_hop_for_storage_sync_in(
        &self,
        state: &TopologyState,
        destination: StorageSyncDestination,
    ) -> Option<Did> {
        match destination {
            StorageSyncDestination::PhysicalOwner(owner) => {
                Self::next_hop_to_physical_owner_in(state, owner)
            }
            StorageSyncDestination::PlacementKey(key) => {
                self.next_hop_to_storage_placement_in(state, key)
            }
        }
    }

    /// Resolve the next physical hop toward physical peer `owner` within `state`.
    fn next_hop_to_physical_owner_in(state: &TopologyState, owner: Did) -> Option<Did> {
        if owner == state.local {
            return None;
        }
        if state.predecessor() == Some(owner) || state.predecessors.contains(&owner) {
            return Some(owner);
        }
        if let Some(&via) = state
            .bridged
            .get(&owner)
            .filter(|&&via| via != state.local && state.references(via) && !state.references(owner))
        {
            return Some(via);
        }
        match topology::find_successor(state, owner) {
            // If this local view cannot prove a better physical next hop, try
            // the target owner directly rather than accepting the payload as
            // local work. Persisting happens only at relay destination.
            FindSuccessorStep::Local(next) if next == state.local => Some(owner),
            FindSuccessorStep::Local(next) | FindSuccessorStep::Remote { next, .. } => Some(next),
        }
    }

    /// Resolve the next physical hop toward storage placement `key` within `state`.
    fn next_hop_to_storage_placement_in(&self, state: &TopologyState, key: Did) -> Option<Did> {
        if let Some(owner) = self
            .storage_virtual_nodes_for_topology(state)
            .owner_for_key(key)
        {
            return Self::next_hop_to_physical_owner_in(state, owner);
        }
        match topology::find_successor(state, key) {
            FindSuccessorStep::Local(_) => None,
            FindSuccessorStep::Remote { next, .. } => Some(next),
        }
    }
}

#[cfg(all(not(all(feature = "wasm", target_family = "wasm")), test))]
mod tests;
