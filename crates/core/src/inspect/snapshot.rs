use serde::Deserialize;
use serde::Serialize;

use super::compress_iter;
use crate::dht::entry::Entry;
use crate::dht::EntryStorage;
use crate::dht::PeerRing;
use crate::swarm::Swarm;
use crate::utils::get_epoch_ms;

/// Full runtime inspection snapshot for a swarm.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmInspect {
    /// Active peer connections known by the swarm.
    pub peers: Vec<ConnectionInspect>,
    /// DHT routing state for the local peer.
    pub dht: DHTInspect,
    /// Persistent DHT storage contents: the data namespace, then the relay-inbox namespace.
    pub persistence_storage: StorageInspect,
    /// Cache DHT storage contents.
    pub cache_storage: StorageInspect,
}

/// Inspection snapshot for a single peer connection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionInspect {
    /// Remote DID as a display string.
    pub did: String,
    /// Connection state as a display string.
    pub state: String,
}

/// Inspection snapshot for local DHT routing state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DHTInspect {
    /// Local node DID.
    pub did: String,
    /// Current successor list.
    pub successors: Vec<String>,
    #[serde(default)]
    /// Current predecessor, when known.
    pub predecessor: Option<String>,
    /// Compressed finger table ranges with optional DID values.
    pub finger_table: Vec<(Option<String>, u64, u64)>,
}

/// Inspection snapshot for key value storage contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageInspect {
    /// Stored entries as `(key, entry)` pairs.
    pub items: Vec<(String, Entry)>,
}

/// Aggregate live relay-inbox storage state without mailbox identifiers or payloads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxStorageInspect {
    /// Number of live relay-inbox carriers retained by this node.
    pub registered: u64,
    /// Number of live held messages across the retained carriers.
    pub held_messages: u64,
}

impl MailboxStorageInspect {
    /// Build privacy-safe aggregate mailbox state from the ring's live storage view.
    ///
    /// Post: read only, as every snapshot is: values are projected and filtered as a storage
    /// read would, but no projection is written back and no expired value is retired.
    pub async fn inspect(dht: &PeerRing) -> crate::error::Result<Self> {
        let now_ms = dht.read_epoch_ms();
        let mut snapshot = Self::default();
        let Some(relay_storage) = dht.relay_storage.as_ref() else {
            return Ok(Self::default());
        };
        let stored = relay_storage.get_all().await?;
        for entry in stored
            .into_iter()
            .filter_map(|(_, entry)| entry.live_at(now_ms))
        {
            if entry.kind == crate::dht::entry::EntryKind::RelayMessage {
                snapshot.registered = snapshot.registered.saturating_add(1);
                snapshot.held_messages = snapshot
                    .held_messages
                    .saturating_add(u64::try_from(entry.data.len()).unwrap_or(u64::MAX));
            }
        }
        Ok(snapshot)
    }
}

impl SwarmInspect {
    /// Build a full inspection snapshot from `swarm`.
    pub async fn inspect(swarm: &Swarm) -> Self {
        let now_ms = swarm.clock().now_ms();
        let dht = DHTInspect::inspect(&swarm.dht());
        let peers = swarm.peers();
        let mut persistence_storage =
            StorageInspect::inspect_kv_storage_at(&swarm.dht().storage, now_ms).await;
        if let Some(relay_storage) = swarm.dht().relay_storage.as_ref() {
            persistence_storage.items.extend(
                StorageInspect::inspect_kv_storage_at(relay_storage, now_ms)
                    .await
                    .items,
            );
        }
        let cache_storage = StorageInspect::inspect_kv_storage_at(&swarm.dht().cache, now_ms).await;

        Self {
            peers,
            dht,
            persistence_storage,
            cache_storage,
        }
    }
}

impl DHTInspect {
    /// Build a DHT inspection snapshot from a peer ring.
    pub fn inspect(dht: &PeerRing) -> Self {
        let did = dht.did.to_string();
        let topology = dht.topology_state().ok();
        let successors = topology
            .as_ref()
            .map(|state| {
                state
                    .successors
                    .iter()
                    .copied()
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default();
        let predecessor = topology
            .as_ref()
            .and_then(|state| state.predecessor())
            .map(|predecessor| predecessor.to_string());
        let finger_table = topology
            .map(|state| {
                compress_iter(
                    state
                        .fingers
                        .into_iter()
                        .map(|finger| finger.map(|did| did.to_string())),
                )
            })
            .unwrap_or_default();

        Self {
            did,
            successors,
            predecessor,
            finger_table,
        }
    }
}

impl StorageInspect {
    /// Build a storage inspection snapshot from an entry storage handle.
    ///
    /// Post: every item is live and projected by [`Entry::retired_at`] at the current clock, as
    /// a storage read holds it: a carrier past its retention bound that an uncollected remove
    /// or register keeps live is listed, with no element, although lookups serve it as absent.
    /// The snapshot retires no expired value and writes back no
    /// projection, leaving both to the next storage read; the store's own scan may still retire
    /// a record it cannot decode, under a disposable store's decode law.
    pub async fn inspect_kv_storage(storage: &EntryStorage) -> Self {
        Self::inspect_kv_storage_at(storage, get_epoch_ms()).await
    }

    /// [`Self::inspect_kv_storage`] judged at the caller's epoch timestamp `now_ms`.
    pub async fn inspect_kv_storage_at(storage: &EntryStorage, now_ms: u128) -> Self {
        Self {
            items: storage
                .get_all()
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(key, entry)| Some((key, entry.live_at(now_ms)?)))
                .collect(),
        }
    }
}
