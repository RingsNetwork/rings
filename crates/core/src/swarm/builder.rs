#![deny(missing_docs)]
//! This module provider [SwarmBuilder] and it's interface for
//! [Swarm]

use std::sync::Arc;

use rings_transport::core::transport::SharedTransport;

use crate::chunk::ReassemblyLimits;
use crate::delegation::DelegateeKey;
use crate::dht::EntryStorage;
use crate::dht::PeerRing;
use crate::dht::RelayReplication;
use crate::dht::RemovalStorage;
use crate::dht::VirtualNodeConfig;
use crate::dht::DEFAULT_FINGER_TABLE_SIZE;
use crate::dht::DEFAULT_STORAGE_VIRTUAL_POSITIONS_PER_OWNER;
use crate::fair_admission::TableAccounting;
use crate::measure::MeasureImpl;
use crate::message::OriginQuotaConfig;
use crate::message::ReplayStorage;
use crate::message::TransactionReplay;
use crate::message::RECEIVER_STREAM_SHARES;
use crate::swarm::observer::NoopSwarmObserver;
use crate::swarm::observer::SharedSwarmObserver;
use crate::swarm::transport::SwarmTransport;
use crate::swarm::transport::SwarmTransportParts;
use crate::swarm::transport::SwarmTransportSettings;
use crate::swarm::Swarm;
use crate::utils::SharedClock;
use crate::utils::SharedRng;
use crate::utils::SystemClock;

/// Creates a SwarmBuilder to configure a Swarm.
pub struct SwarmBuilder {
    /// Network identifier separating independent overlay rings.
    network_id: u32,
    /// Injected transport implementation used for peer connections.
    transport: SharedTransport,
    /// Maximum number of successors maintained in the Chord ring.
    dht_succ_max: u8,
    /// Size of the Chord finger table.
    dht_finger_table_size: usize,
    /// Replication factor for DHT storage entries.
    dht_storage_redundancy: u16,
    /// Number of virtual ring positions per storage owner.
    dht_virtual_nodes: u16,
    /// Memory and timeout limits for inbound chunk reassembly.
    reassembly_limits: ReassemblyLimits,
    /// Persistent storage backend for DHT entries.
    dht_storage: EntryStorage,
    /// Optional dedicated storage backend for offline relay inbox entries.
    relay_storage: Option<EntryStorage>,
    /// Optional persistent storage backend for entry removal tombstones.
    removal_storage: Option<RemovalStorage>,
    /// Replication policy for relay mailbox entries.
    relay_replication: RelayReplication,
    /// Optional persistent storage backend for transaction replay deduplication.
    replay_storage: Option<ReplayStorage>,
    /// Per-origin quota configuration for replay and admission control.
    origin_quota: OriginQuotaConfig,
    /// Active delegatee signing key for this node.
    delegatee_key: DelegateeKey,
    /// Optional session time-to-live in seconds.
    session_ttl: Option<usize>,
    /// Optional peer quality measurement backend.
    measure: Option<MeasureImpl>,
    /// Optional bounded sink for privacy-safe operational observations.
    observer: Option<SharedSwarmObserver>,
    /// Injectable epoch clock capability.
    clock: SharedClock,
    /// Injectable cryptographic RNG capability.
    rng: SharedRng,
}

impl SwarmBuilder {
    /// Creates a new instance of [`SwarmBuilder`] with an injected [`SharedTransport`].
    pub fn new(
        network_id: u32,
        transport: SharedTransport,
        dht_storage: EntryStorage,
        delegatee_key: DelegateeKey,
    ) -> Self {
        SwarmBuilder {
            network_id,
            transport,
            dht_succ_max: crate::dht::topology::DEFAULT_SUCCESSOR_CAPACITY as u8,
            dht_finger_table_size: DEFAULT_FINGER_TABLE_SIZE,
            dht_storage_redundancy: 1,
            dht_virtual_nodes: DEFAULT_STORAGE_VIRTUAL_POSITIONS_PER_OWNER,
            reassembly_limits: default_reassembly_limits(),
            dht_storage,
            relay_storage: None,
            removal_storage: None,
            relay_replication: RelayReplication::default(),
            replay_storage: None,
            origin_quota: OriginQuotaConfig::default(),
            delegatee_key,
            session_ttl: None,
            measure: None,
            observer: None,
            clock: Arc::new(SystemClock),
            rng: SharedRng::system(),
        }
    }

    /// Sets up the maximum length of successors in the DHT.
    pub fn dht_succ_max(mut self, succ_max: u8) -> Self {
        self.dht_succ_max = succ_max;
        self
    }

    /// Sets up the number of slots in the DHT finger table.
    ///
    /// `Did` is 160-bit, so values above `DEFAULT_FINGER_TABLE_SIZE` are clamped
    /// by `FingerTable::new`. A size of zero disables finger maintenance.
    pub fn dht_finger_table_size(mut self, size: usize) -> Self {
        self.dht_finger_table_size = size;
        self
    }

    /// Sets up the redundancy used by storage repair and anti-entropy.
    pub fn dht_storage_redundancy(mut self, redundancy: u16) -> Self {
        self.dht_storage_redundancy = redundancy;
        self
    }

    /// Sets storage-only Chord virtual positions derived per physical peer.
    ///
    /// By default, Rings follows the Chord paper's O(log N) virtual-node
    /// guidance through [`crate::dht::DEFAULT_STORAGE_VIRTUAL_POSITIONS_PER_OWNER`].
    /// A value of zero disables virtual-node storage ownership. Values above
    /// [`crate::dht::MAX_STORAGE_VIRTUAL_POSITIONS_PER_OWNER`] are normalized
    /// once during [`Self::build`]. The same bounded value is used for both
    /// storage ownership and advertised protocol mode.
    pub fn dht_virtual_nodes(mut self, positions_per_peer: u16) -> Self {
        self.dht_virtual_nodes = positions_per_peer;
        self
    }

    /// Sets inbound chunk reassembly limits.
    pub fn reassembly_limits(mut self, limits: ReassemblyLimits) -> Self {
        self.reassembly_limits = limits;
        self
    }

    /// Setup timeout for session.
    pub fn session_ttl(mut self, ttl: usize) -> Self {
        self.session_ttl = Some(ttl);
        self
    }

    /// Bind measurement function for Swarm.
    pub fn measure(mut self, implement: MeasureImpl) -> Self {
        self.measure = Some(implement);
        self
    }

    /// Bind a synchronous, non-blocking observer for operational telemetry.
    pub fn observer(mut self, observer: SharedSwarmObserver) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Set the storage of the relay-inbox namespace: the only copy of the mail this node holds
    /// or owns, so it is a `RecordAuthority::Retained` store (#1021). Without one, the node takes
    /// custody of no relay carrier and declares in its handshake that it holds no relay mail, so
    /// relay custody moves past it to the next node that does (`dht::relay_holder`), and it
    /// fetches its own inbox from that holder.
    pub fn relay_storage(mut self, storage: EntryStorage) -> Self {
        self.relay_storage = Some(storage);
        self
    }

    /// Set the storage of the data namespace's remove sides (#920): a
    /// `RecordAuthority::Retained` store, so a remove survives a crash and is never evicted
    /// before it is stable. Without one, the remove sides are kept in memory, and each restart
    /// makes this node a fresh replica.
    pub fn removal_storage(mut self, storage: RemovalStorage) -> Self {
        self.removal_storage = Some(storage);
        self
    }

    /// Set how relay custody is replicated (#777): the members `r` each carrier is replicated
    /// to, and how long this node is online before it declares that it holds relay mail. The
    /// default is `RelayReplication::default()`: 8 members, after 2 minutes.
    pub fn relay_replication(mut self, replication: RelayReplication) -> Self {
        self.relay_replication = replication;
        self
    }

    /// Set the durable sender-sequence and receiver replay-window storage: an authoritative
    /// store. Without one, the swarm refuses every reservation and admission
    /// (`Error::TransactionReplayStorageUnavailable`, #1022), so it neither sends nor accepts a
    /// transaction: an in-memory store would lose every stream's window at each restart.
    pub fn replay_storage(mut self, storage: ReplayStorage) -> Self {
        self.replay_storage = Some(storage);
        self
    }

    /// Set final-destination per-origin message and byte-rate quotas.
    pub fn origin_quota(mut self, config: OriginQuotaConfig) -> Self {
        self.origin_quota = config;
        self
    }

    /// Inject a custom [`SharedClock`] capability for deterministic protocol time.
    pub fn clock(mut self, clock: SharedClock) -> Self {
        self.clock = clock;
        self
    }

    /// Inject a custom [`SharedRng`] capability for deterministic protocol randomness.
    pub fn rng(mut self, rng: SharedRng) -> Self {
        self.rng = rng;
        self
    }

    /// Try build for `Swarm`.
    pub fn build(self) -> Swarm {
        let dht_did = self.delegatee_key.delegator_did();
        let storage_virtual_node_config =
            VirtualNodeConfig::new(self.network_id, self.dht_virtual_nodes);

        let ring = PeerRing::new_with_storage_finger_table_size_and_virtual_nodes(
            dht_did,
            self.dht_succ_max,
            self.dht_storage,
            self.dht_finger_table_size,
            storage_virtual_node_config,
        )
        .with_clock(self.clock.clone())
        .with_rng(self.rng.clone());
        let ring = match self.removal_storage {
            Some(storage) => ring.with_removal_storage(storage),
            None => ring,
        };
        let ring = ring.with_relay_replication(self.relay_replication);
        let dht = rings_runtime::shared(match self.relay_storage {
            Some(storage) => ring.with_relay_storage(storage),
            None => ring,
        });

        let observer = self.observer.unwrap_or_else(|| Arc::new(NoopSwarmObserver));
        let transport = rings_runtime::shared(SwarmTransport::new(SwarmTransportParts {
            network_id: self.network_id,
            transport: self.transport,
            delegatee_key: self.delegatee_key,
            dht: dht.clone(),
            measure: self.measure,
            transaction_replay: rings_runtime::shared(
                TransactionReplay::new_with_quota(
                    self.replay_storage,
                    self.origin_quota,
                    TableAccounting::new(RECEIVER_STREAM_SHARES),
                )
                .with_clock(self.clock.clone()),
            ),
            settings: SwarmTransportSettings::new(
                self.dht_storage_redundancy,
                storage_virtual_node_config,
                self.reassembly_limits,
            ),
            observer,
            clock: self.clock,
            rng: self.rng,
        }));

        Swarm { dht, transport }
    }
}

/// Return the default production reassembly limits for non-WASM targets.
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
fn default_reassembly_limits() -> ReassemblyLimits {
    ReassemblyLimits::production()
}

/// Return the constrained reassembly limits for WASM targets.
#[cfg(all(feature = "wasm", target_family = "wasm"))]
fn default_reassembly_limits() -> ReassemblyLimits {
    ReassemblyLimits::constrained()
}
