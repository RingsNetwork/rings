//! Read-only views of a [`PeerRing`].
//!
//! Every view observes one committed state and mutates nothing. A pure view runs under the
//! transition lock ([`PeerRing::with_topology_state`]); a delivery decision, which consults the
//! transport's link predicate, runs on an owned snapshot after the lock is released:
//!
//! ```text
//! Law (Lock order) : lifecycle ≺ topology_transition
//! ```
//!
//! Admission and retirement hold the transport's connection lifecycle boundary while they
//! commit a topology transition, and the link predicate takes that boundary. Evaluating the
//! predicate under the transition lock would acquire the two locks in the opposite order, and
//! a routed send would deadlock against a concurrent admission (#946).

use std::sync::Arc;

use super::PeerRing;
use crate::dht::delivery;
use crate::dht::delivery::NextHop;
use crate::dht::delivery::Origination;
use crate::dht::delivery::RouteStage;
use crate::dht::successor::SuccessorSeq;
use crate::dht::topology;
use crate::dht::topology::TopologyState;
use crate::dht::virtual_node::VirtualNodeConfig;
use crate::dht::Did;
use crate::error::Result;
use crate::lifecycle::epoch::Epoch;

/// Read-only views.
impl PeerRing {
    /// Return the successor sequence view backed by this ring's canonical topology state.
    pub fn successors(&self) -> SuccessorSeq {
        SuccessorSeq::from_ring(
            self.did,
            self.successor_capacity,
            Arc::clone(&self.topology),
        )
    }

    /// The overlay this ring belongs to; every stored value is admitted inside it.
    pub const fn network_id(&self) -> u32 {
        self.storage_virtual_node_config.network_id()
    }

    /// Storage virtual-node configuration used by the DHT storage layer.
    pub(in crate::dht) const fn storage_virtual_node_config(&self) -> VirtualNodeConfig {
        self.storage_virtual_node_config
    }

    /// The epoch of committed route changes (`Law (Epoch)` in the module documentation): a
    /// waiter that listens before routing is notified by every later route change.
    pub(crate) const fn topology_epoch(&self) -> &Epoch {
        &self.topology_epoch
    }

    /// An owned copy of the current topology state, cloned under the topology lock and returned
    /// after the lock is released.
    pub(crate) fn topology_state(&self) -> Result<TopologyState> {
        Ok(self.lock_topology()?.state.clone())
    }

    /// Run a pure observation `TopologyState → T` in place against the canonical [`TopologyState`]
    /// without cloning.
    ///
    /// The topology lock is held while `observe` runs, so `observe` sees the exact committed state
    /// the next transition starts from. `observe` must not block or acquire any lock ordered
    /// before `topology` (`Law (Lock order)` in the module documentation). An observation that
    /// needs the transport's link predicate runs on [`Self::topology_state`] instead.
    ///
    /// # Errors
    ///
    /// Returns an error when the topology lock is poisoned.
    pub(crate) fn with_topology_state<T>(
        &self,
        observe: impl FnOnce(&TopologyState) -> T,
    ) -> Result<T> {
        let topology = self.lock_topology()?;
        Ok(observe(&topology.state))
    }

    /// Whether this node is the Chord successor of the position `did`, i.e.
    /// `did ∈ (predecessor, self]`. With no known predecessor the node is responsible only when
    /// it stands alone: a node that has successors but has not yet learned its predecessor is
    /// merely uninformed, not responsible for the whole ring. A message addressed to an
    /// unreachable `did` in this interval has reached the node that must hold it.
    pub(crate) fn is_responsible_for(&self, did: Did) -> Result<bool> {
        self.with_topology_state(|state| topology::is_responsible_for(state, did))
    }

    /// The delivery decision for a payload addressed to the node `destination` whose carrier
    /// is in `stage`, against one coherent snapshot; see [`delivery::delivery_step`] for the
    /// step and its laws. `linked` is the transport's direct-link predicate, evaluated after
    /// the transition lock is released (`Law (Lock order)`).
    ///
    /// # Errors
    ///
    /// Returns an error when a backing lock is poisoned.
    pub(crate) fn delivery_step(
        &self,
        destination: Did,
        stage: RouteStage,
        linked: impl Fn(Did) -> bool,
    ) -> Result<Option<NextHop>> {
        let view = self.topology_state()?;
        Ok(delivery::delivery_step(&view, destination, stage, linked))
    }

    /// The peer this node names for its answers while no node is known to route to it, among
    /// the peers `linked` holds; see [`delivery::reply_via`]. `linked` is evaluated after the
    /// transition lock is released (`Law (Lock order)`).
    ///
    /// # Errors
    ///
    /// Returns an error when a backing lock is poisoned.
    pub(crate) fn reply_via(&self, linked: impl Fn(Did) -> bool) -> Result<Option<Did>> {
        let view = self.topology_state()?;
        Ok(delivery::reply_via(&view, linked))
    }

    /// The first hop and the `reply_via` of a request this node originates toward
    /// `destination`, from one coherent snapshot; see [`delivery::origination`]. `linked` is
    /// evaluated after the transition lock is released (`Law (Lock order)`).
    ///
    /// # Errors
    ///
    /// Returns an error when a backing lock is poisoned.
    pub(crate) fn origination(
        &self,
        destination: Did,
        linked: impl Fn(Did) -> bool,
    ) -> Result<Origination> {
        let view = self.topology_state()?;
        Ok(delivery::origination(&view, destination, linked))
    }

    /// Return whether ANY direct additive data-entry push to `peer` in `placement_keys` is
    /// currently suppressed by an active push cooldown under the monotonic cooldown clock.
    pub(crate) fn any_direct_peer_entry_push_cooled_down(
        &self,
        peer: Did,
        placement_keys: &[Did],
        now_ms: u128,
    ) -> Result<bool> {
        if placement_keys.is_empty() {
            return Ok(false);
        }
        let sample = self.cooldown_clock_reading(now_ms);
        let mut cooldowns = self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| crate::error::Error::LockPoisoned)?;
        let elapsed = cooldowns.elapsed_clock.advance(sample);
        let Some(current_epoch) = cooldowns.active_peer_epoch(peer) else {
            return Ok(false);
        };
        let peer_epochs = &cooldowns.peer_epochs;
        Ok(placement_keys.iter().any(|&placement_key| {
            cooldowns.peer_entry_pushes.is_active(
                peer,
                placement_key,
                elapsed,
                current_epoch,
                None,
                |hop| peer_epochs.get(&hop).copied(),
            )
        }))
    }

    /// Return whether `coalesced` projects more than `max_items` distinct `peer`-owned affine
    /// placement keys, stopping at `max_items + 1` BEFORE serializing or hashing any carrier.
    pub(super) fn exceeds_peer_affine_item_cap(
        &self,
        snapshot: &crate::dht::StorageTargetSnapshot,
        coalesced: &[crate::dht::entry::Entry],
        peer: Did,
        redundancy: u16,
        max_items: usize,
    ) -> Result<bool> {
        let peer_target = crate::dht::StorageSyncTarget::Remote(
            crate::dht::StorageSyncDestination::PhysicalOwner(peer),
        );
        let mut distinct_peer_keys = std::collections::BTreeSet::new();
        for entry in coalesced {
            if !entry.is_syncable_data_carrier() {
                continue;
            }
            for placement_key in entry.did.rotate_affine(redundancy)? {
                if snapshot.target_for(placement_key) == peer_target {
                    distinct_peer_keys.insert(placement_key);
                    if distinct_peer_keys.len() > max_items {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    /// Build a round-0 `AffineStorage` [`crate::message::EntryReconcileSketch`] for a directly
    /// known vnode peer so symmetric reverse convergence pulls `DeltaRepair`s instead of pushing
    /// full `AdditiveRepair` carriers (#1467).
    pub(crate) async fn affine_reconcile_sketch_for_known_peer(
        &self,
        peer: Did,
        snapshot: &crate::dht::StorageTargetSnapshot,
        redundancy: u16,
        hinted_digests: &std::collections::BTreeMap<Did, [u8; 32]>,
        now_ms: u128,
    ) -> Result<(
        Option<crate::message::EntryReconcileSketch>,
        Vec<(Did, Did)>,
    )> {
        /// Cheap pre-scan storage key cap across both element and removal stores so huge stores
        /// decline before reading entry payloads under `storage_transition`.
        const MAX_REVERSE_SKETCH_STORAGE_KEYS: u32 = 4_096;
        /// Maximum projected affine items per peer-wide reverse sketch to bound follow-up rounds.
        const MAX_REVERSE_SKETCH_ITEMS: usize = 64;
        if peer == self.did
            || redundancy <= 1
            || hinted_digests.is_empty()
            || !snapshot.knows_vnode_owner(peer)
            || self
                .storage
                .count()
                .await?
                .saturating_add(self.removal_storage.count().await?)
                > MAX_REVERSE_SKETCH_STORAGE_KEYS
        {
            return Ok((None, Vec::new()));
        }
        let (_, coalesced) = self
            .live_data_by_placement_and_coalesced(self.read_epoch_ms_for(now_ms))
            .await?;
        if self.exceeds_peer_affine_item_cap(
            snapshot,
            &coalesced,
            peer,
            redundancy,
            MAX_REVERSE_SKETCH_ITEMS,
        )? {
            return Ok((None, Vec::new()));
        }
        let (_, items) = super::reconcile_model::compute_affine_answer(
            snapshot,
            &coalesced,
            peer,
            redundancy,
            &[],
            true,
        )?;
        if items.is_empty() {
            return Ok((None, Vec::new()));
        }
        // Preserve per-placement push cooldowns across the entire projected sketch.
        let projected_keys: Vec<Did> = items
            .iter()
            .map(|i| crate::swarm::transport::carrier_push_cooldown_key(i.key, i.entry_did))
            .collect();
        if self.any_direct_peer_entry_push_cooled_down(peer, &projected_keys, now_ms)? {
            return Ok((None, Vec::new()));
        }
        let matching_covered: Vec<(Did, Did)> = items
            .iter()
            .filter(|i| hinted_digests.get(&i.entry_did) == Some(&i.digest))
            .map(|i| (i.key, i.entry_did))
            .collect();
        if matching_covered.is_empty() {
            return Ok((None, Vec::new()));
        }
        Ok((
            crate::dht::build_initial_reconcile_sketch(
                crate::dht::reconcile::ReconcileScope::AffineStorage,
                items,
            ),
            matching_covered,
        ))
    }
}

#[cfg(test)]
mod test_views;
