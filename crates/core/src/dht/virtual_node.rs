#![deny(missing_docs)]
//! Chord-style virtual positions for storage ownership.
//!
//! These positions are not independent signing identities. They are derived
//! ring locations owned by an authenticated physical DID and are used only by
//! storage owner selection.

use std::collections::BTreeSet;

use ethereum_types::H160;
use sha2::Digest;
use sha2::Sha256;

use crate::dht::Did;
use crate::dht::DEFAULT_FINGER_TABLE_SIZE;

/// Domain separation prefix mixed into 160-bit truncated SHA-256 virtual-node derivation.
const VIRTUAL_NODE_DOMAIN: &[u8] = b"rings:vnode";

/// Maximum virtual storage positions derived per physical owner.
pub const MAX_STORAGE_VIRTUAL_POSITIONS_PER_OWNER: u16 = 256;

/// Default virtual storage positions derived per physical owner.
///
/// The Chord paper recommends mapping each real node to O(log N) virtual nodes.
/// A joining node does not know the stable network size N before it enters the
/// DHT, so Rings uses the Chord finger-table width as the network-wide default
/// O(log N) operating point. Operators can still set this to zero to disable
/// virtual storage ownership for a network.
pub const DEFAULT_STORAGE_VIRTUAL_POSITIONS_PER_OWNER: u16 = DEFAULT_FINGER_TABLE_SIZE as u16;

/// Return the default virtual storage positions derived per physical owner.
pub const fn default_storage_virtual_positions_per_owner() -> u16 {
    DEFAULT_STORAGE_VIRTUAL_POSITIONS_PER_OWNER
}

/// Configuration for storage virtual nodes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VirtualNodeConfig {
    /// Network namespace mixed into derived virtual positions.
    network_id: u32,
    /// Number of virtual positions derived for each physical owner.
    positions_per_owner: u16,
}

impl VirtualNodeConfig {
    /// Disable virtual-node storage ownership.
    pub const fn disabled() -> Self {
        Self {
            network_id: 0,
            positions_per_owner: 0,
        }
    }

    /// Build a virtual-node configuration.
    ///
    /// Post: `positions_per_owner <= MAX_STORAGE_VIRTUAL_POSITIONS_PER_OWNER`.
    pub const fn new(network_id: u32, positions_per_owner: u16) -> Self {
        Self {
            network_id,
            positions_per_owner: Self::bounded_positions_per_owner(positions_per_owner),
        }
    }

    /// Returns whether this configuration enables virtual storage ownership.
    pub const fn is_enabled(self) -> bool {
        self.positions_per_owner > 0
    }

    /// Return the network namespace mixed into derived virtual positions.
    pub const fn network_id(self) -> u32 {
        self.network_id
    }

    /// Return the bounded number of positions derived for each physical owner.
    pub const fn positions_per_owner(self) -> u16 {
        self.positions_per_owner
    }

    /// Returns whether `positions_per_owner` is inside the configured cost bound.
    pub const fn positions_per_owner_within_limit(positions_per_owner: u16) -> bool {
        positions_per_owner <= MAX_STORAGE_VIRTUAL_POSITIONS_PER_OWNER
    }

    /// Clamp `positions_per_owner` to [`MAX_STORAGE_VIRTUAL_POSITIONS_PER_OWNER`].
    const fn bounded_positions_per_owner(positions_per_owner: u16) -> u16 {
        if positions_per_owner > MAX_STORAGE_VIRTUAL_POSITIONS_PER_OWNER {
            MAX_STORAGE_VIRTUAL_POSITIONS_PER_OWNER
        } else {
            positions_per_owner
        }
    }
}

/// One derived Chord ring position owned by a physical peer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VirtualNode {
    /// Physical peer DID that signs messages and owns the transport.
    pub owner_did: Did,
    /// Derived Chord ring position used for storage ownership.
    pub vnode_did: Did,
    /// Owner-local virtual-node index.
    pub index: u16,
}

impl VirtualNode {
    /// Derive one virtual position via domain-separated 160-bit truncated SHA-256 (#1410).
    pub fn derive(network_id: u32, owner_did: Did, index: u16) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(VIRTUAL_NODE_DOMAIN);
        hasher.update(network_id.to_be_bytes());
        hasher.update(owner_did.as_bytes());
        hasher.update(index.to_be_bytes());
        let [bytes @ .., _, _, _, _, _, _, _, _, _, _, _, _]: [u8; 32] = hasher.finalize().into();
        Self {
            owner_did,
            vnode_did: Did::from(H160::from(bytes)),
            index,
        }
    }
}

/// Storage-owner registry for derived virtual positions.
///
/// Invariant: `sorted_positions` stores the exact derived [`VirtualNode`] set of `owners` under
/// `config`, ordered strictly ascending by `(vnode_did, owner_did, index)` so every
/// [`Self::owner_for_key`] lookup resolves in $O(\log V)$ binary-search steps with zero hashing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StorageVirtualNodes {
    /// Virtual-node derivation parameters for this registry.
    config: VirtualNodeConfig,
    /// Set of physical peer DIDs currently registered as storage owners.
    owners: BTreeSet<Did>,
    /// Precomputed virtual positions ordered ascending by `(vnode_did, owner_did, index)`.
    sorted_positions: Vec<VirtualNode>,
}

impl StorageVirtualNodes {
    /// The registry of the physical owners currently visible to storage routing.
    ///
    /// Post: with virtual nodes disabled the registry is empty, so every key
    /// falls back to plain Chord placement.
    pub fn from_owners(config: VirtualNodeConfig, owners: impl IntoIterator<Item = Did>) -> Self {
        let owners: BTreeSet<Did> = if config.is_enabled() {
            owners.into_iter().collect()
        } else {
            BTreeSet::new()
        };
        let sorted_positions = Self::build_sorted_positions(config, &owners);
        Self {
            config,
            owners,
            sorted_positions,
        }
    }

    /// Return whether `owner_did` is registered in this virtual-node ring in $O(\log |\text{owners}|)$.
    pub fn contains_owner(&self, owner_did: Did) -> bool {
        self.owners.contains(&owner_did)
    }

    /// Return all virtual positions for `owner_did`.
    pub fn positions_for_owner(&self, owner_did: Did) -> Vec<VirtualNode> {
        if !self.owners.contains(&owner_did) {
            return Vec::new();
        }
        Self::derive_owner_positions_with(self.config, owner_did)
    }

    /// Return a cloned registry additionally including `owner_did` when virtual nodes are enabled.
    pub fn with_extra_owner(&self, owner_did: Did) -> Self {
        if !self.config.is_enabled() || self.owners.contains(&owner_did) {
            return self.clone();
        }
        let mut owners = self.owners.clone();
        owners.insert(owner_did);
        let mut sorted_positions = Vec::with_capacity(
            self.sorted_positions
                .len()
                .saturating_add(usize::from(self.config.positions_per_owner())),
        );
        sorted_positions.extend_from_slice(&self.sorted_positions);
        sorted_positions.extend(Self::derive_owner_positions_with(self.config, owner_did));
        sorted_positions
            .sort_by_key(|position| (position.vnode_did, position.owner_did, position.index));
        Self {
            config: self.config,
            owners,
            sorted_positions,
        }
    }

    /// Return all registered virtual positions ordered by `(vnode_did, owner_did, index)`.
    pub fn positions(&self) -> Vec<VirtualNode> {
        self.sorted_positions.clone()
    }

    /// Resolve the physical owner responsible for `key` in $O(\log V)$ binary-search time.
    ///
    /// Law (Clockwise Successor Equivalence):
    /// Over $\mathbb{Z}/2^{160}\mathbb{Z}$, every position with `vnode_did >= key` has strictly
    /// smaller clockwise distance `(vnode_did - key) mod 2^160` than every position with
    /// `vnode_did < key`, and within each half the clockwise distance increases strictly with
    /// `vnode_did`. Because `sorted_positions` is ordered ascending by
    /// `(vnode_did, owner_did, index)`, the first slot with `vnode_did >= key` (wrapping to slot
    /// `0` when all `vnode_did < key`) equals the unique minimum under
    /// `(dist(key, vnode_did), owner_did, index)`.
    pub fn owner_for_key(&self, key: Did) -> Option<Did> {
        self.owner_and_predecessor_for_key(key)
            .map(|(owner, _)| owner)
    }

    /// Return `(owner_did, predecessor_owner_did)` for `key` on the sorted virtual-node ring.
    pub fn owner_and_predecessor_for_key(&self, key: Did) -> Option<(Did, Did)> {
        let len = self.sorted_positions.len();
        if len == 0 {
            return None;
        }
        let idx = self
            .sorted_positions
            .partition_point(|position| position.vnode_did < key);
        let succ_idx = if idx < len { idx } else { 0 };
        let pred_idx = if succ_idx == 0 { len - 1 } else { succ_idx - 1 };
        let succ = self.sorted_positions.get(succ_idx)?;
        let pred = self.sorted_positions.get(pred_idx)?;
        Some((succ.owner_did, pred.owner_did))
    }

    /// Build and sort all derived positions for `owners` under `config`.
    fn build_sorted_positions(
        config: VirtualNodeConfig,
        owners: &BTreeSet<Did>,
    ) -> Vec<VirtualNode> {
        let mut positions = Vec::with_capacity(
            owners
                .len()
                .saturating_mul(usize::from(config.positions_per_owner())),
        );
        for &owner in owners {
            positions.extend(Self::derive_owner_positions_with(config, owner));
        }
        positions.sort_by_key(|position| (position.vnode_did, position.owner_did, position.index));
        positions
    }

    /// Derive all configured virtual positions for a single physical `owner_did`.
    fn derive_owner_positions_with(config: VirtualNodeConfig, owner_did: Did) -> Vec<VirtualNode> {
        (0..config.positions_per_owner())
            .map(|index| VirtualNode::derive(config.network_id(), owner_did, index))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_virtual_node_derivation_is_domain_separated_by_network() {
        let owner = Did::from(42u32);
        let first = VirtualNode::derive(7, owner, 0);
        let repeated = VirtualNode::derive(7, owner, 0);
        let other_network = VirtualNode::derive(8, owner, 0);

        assert_eq!(first, repeated);
        assert_ne!(first.vnode_did, owner);
        assert_ne!(first.vnode_did, other_network.vnode_did);
    }

    #[test]
    fn test_virtual_node_config_caps_positions_at_cost_bound() {
        let config =
            VirtualNodeConfig::new(1, MAX_STORAGE_VIRTUAL_POSITIONS_PER_OWNER.saturating_add(1));

        assert_eq!(
            config.positions_per_owner(),
            MAX_STORAGE_VIRTUAL_POSITIONS_PER_OWNER
        );
    }

    #[test]
    fn test_storage_virtual_nodes_resolve_owner_from_virtual_position() -> crate::error::Result<()>
    {
        let owner_a = Did::from(10u32);
        let owner_b = Did::from(20u32);
        let registry =
            StorageVirtualNodes::from_owners(VirtualNodeConfig::new(1, 2), [owner_a, owner_b]);

        let owner_b_position = registry
            .positions_for_owner(owner_b)
            .into_iter()
            .next()
            .map(|position| position.vnode_did)
            .ok_or_else(|| {
                crate::error::Error::InvalidMessage(
                    "owner should have virtual positions".to_string(),
                )
            })?;

        assert_eq!(registry.owner_for_key(owner_b_position), Some(owner_b));
        Ok(())
    }

    #[test]
    fn test_storage_virtual_nodes_resolve_successor_owner_for_interval_key(
    ) -> crate::error::Result<()> {
        let owners = [Did::from(10u32), Did::from(20u32), Did::from(30u32)];
        let registry = StorageVirtualNodes::from_owners(VirtualNodeConfig::new(1, 2), owners);
        let positions = registry.positions();

        let Some((left, successor)) =
            positions
                .iter()
                .zip(positions.iter().cycle().skip(1))
                .find(|(left, successor)| {
                    let key = left.vnode_did + Did::from(1u32);
                    key != successor.vnode_did
                })
        else {
            return Err(crate::error::Error::InvalidMessage(
                "expected a non-empty virtual interval".to_string(),
            ));
        };

        let key = left.vnode_did + Did::from(1u32);
        assert_eq!(registry.owner_for_key(key), Some(successor.owner_did));
        Ok(())
    }

    /// Law: binary-search `owner_for_key` matches the linear `min_by(topology::dist)` specification
    /// across wrap-around boundaries (`0`, `MAX`), exact virtual positions, adjacent keys, and
    /// `with_extra_owner` extensions.
    #[test]
    fn law_binary_search_owner_for_key_matches_clockwise_min_spec() {
        let base_owners = [Did::from(10u32), Did::from(20u32), Did::from(30u32)];
        let registry = StorageVirtualNodes::from_owners(VirtualNodeConfig::new(3, 8), base_owners)
            .with_extra_owner(Did::from(40u32));
        let positions = registry.positions();
        let mut probe_keys = vec![Did::from(0u32), Did::from(H160::repeat_byte(0xff))];
        for pos in &positions {
            probe_keys.push(pos.vnode_did - Did::from(1u32));
            probe_keys.push(pos.vnode_did);
            probe_keys.push(pos.vnode_did + Did::from(1u32));
        }
        for key in probe_keys {
            let expected = positions
                .iter()
                .min_by(|left, right| {
                    crate::dht::topology::dist(key, left.vnode_did)
                        .cmp(&crate::dht::topology::dist(key, right.vnode_did))
                        .then_with(|| left.owner_did.cmp(&right.owner_did))
                        .then_with(|| left.index.cmp(&right.index))
                })
                .map(|pos| pos.owner_did);
            assert_eq!(registry.owner_for_key(key), expected, "mismatch at {key}");
        }
    }
}
