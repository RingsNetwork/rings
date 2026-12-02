//! Reusable harness, persistent disk bundle, and fault-injected network drainer for DST (#1380).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::time::Duration;

use rings_transport::connections::dummy_controlled;
use sha2::Digest as _;
use sha2::Sha256;

use crate::delegation::DelegateeKey;
use crate::dht::entry::Entry;
use crate::dht::topology;
use crate::dht::Chord;
use crate::dht::Did;
use crate::dht::PeerRingAction;
use crate::dht::RemovalRecord;
use crate::dht::StorageKey;
use crate::ecc::tests::deterministic_key;
use crate::ecc::SecretKey;
use crate::message::ReplayRecord;
use crate::simulation::model::SimNodeId;
use crate::simulation::DeliveryOrigin;
use crate::simulation::DeliveryStrategy;
use crate::simulation::FaultRng;
use crate::simulation::FaultVerdict;
use crate::simulation::NetworkFaultPolicy;
use crate::simulation::ScheduledDelivery;
use crate::simulation::ScheduledDeliveryClass;
use crate::simulation::SimulationRuntimeGuard;
use crate::storage::CrashSummary;
use crate::storage::RecordAuthority;
use crate::storage::SimCrashStorage;
use crate::swarm::application::ApplicationInbox;
use crate::swarm::SwarmBuilder;
use crate::tests::default::fixture_origin_quota;
use crate::tests::default::Node;
use crate::tests::default::TEST_DHT_FINGER_TABLE_SIZE;
use crate::tests::default::TEST_TRAVERSAL_SERVERS;
use crate::tests::manually_establish_connection;

pub(super) const DST_INITIAL_EPOCH_MS: u128 = 1_700_000_000_000;
pub(super) const DST_STABILIZE_INTERVAL_MS: u64 = 15_000;
const DST_MAX_DRAIN_STEPS: usize = 50_000;
const DST_QUIET_POLLS: usize = 6;
const DST_MAX_IN_FLIGHT_POLLS: usize = 32;

/// Persistent disk bundle for one simulated node across power-loss crashes and process restarts.
pub(super) struct PersistentNodeDisk {
    pub(super) key: SecretKey,
    pub(super) did: Did,
    pub(super) data_store: SimCrashStorage<Entry>,
    pub(super) relay_store: SimCrashStorage<Entry>,
    pub(super) removal_store: SimCrashStorage<RemovalRecord>,
    pub(super) replay_store: SimCrashStorage<ReplayRecord>,
}

impl PersistentNodeDisk {
    pub(super) fn new(index: usize) -> Self {
        let key = deterministic_key(index);
        let did = key.address().into();
        Self {
            key,
            did,
            data_store: SimCrashStorage::new(RecordAuthority::Disposable),
            relay_store: SimCrashStorage::new(RecordAuthority::Retained),
            removal_store: SimCrashStorage::new(RecordAuthority::Retained),
            replay_store: SimCrashStorage::new(RecordAuthority::Authoritative),
        }
    }

    pub(super) fn boot(&self, redundancy: u16) -> (Node, ApplicationInbox) {
        let delegatee_key =
            DelegateeKey::new_with_seckey(&self.key).expect("deterministic delegatee key valid");
        let builder = SwarmBuilder::new(
            crate::tests::TEST_NETWORK_ID,
            crate::tests::test_transport(TEST_TRAVERSAL_SERVERS),
            Box::new(self.data_store.clone()),
            delegatee_key,
        )
        .dht_finger_table_size(TEST_DHT_FINGER_TABLE_SIZE)
        .dht_virtual_nodes(4)
        .dht_storage_redundancy(redundancy)
        .relay_storage(Box::new(self.relay_store.clone()))
        .removal_storage(Box::new(self.removal_store.clone()))
        .replay_storage(Box::new(self.replay_store.clone()))
        .relay_replication(crate::tests::ungated_relay_replication())
        .origin_quota(fixture_origin_quota().expect("fixture quota valid"));

        let node = Node::build(builder);
        let inbox = node
            .swarm
            .application_inbox()
            .expect("application inbox claimable on fresh Swarm boot");
        (node, inbox)
    }

    /// Fork an isolated post-power-loss disk bundle before killing the doomed process.
    pub(super) fn fork_power_loss(&self, seed: u64) -> (Self, CrashSummary) {
        let (data_store, s0) = self
            .data_store
            .fork_crashed(dummy_controlled::mix_seed(seed ^ 0x01))
            .expect("data_store crash fork must succeed");
        let (relay_store, s1) = self
            .relay_store
            .fork_crashed(dummy_controlled::mix_seed(seed ^ 0x02))
            .expect("relay_store crash fork must succeed");
        let (removal_store, s2) = self
            .removal_store
            .fork_crashed(dummy_controlled::mix_seed(seed ^ 0x03))
            .expect("removal_store crash fork must succeed");
        let (replay_store, s3) = self
            .replay_store
            .fork_crashed(dummy_controlled::mix_seed(seed ^ 0x04))
            .expect("replay_store crash fork must succeed");

        assert_eq!(
            s1.torn_records + s2.torn_records + s3.torn_records,
            0,
            "durable authorities (Retained/Authoritative) must never tear on power loss"
        );
        let next_disk = Self {
            key: self.key.clone(),
            did: self.did,
            data_store,
            relay_store,
            removal_store,
            replay_store,
        };
        let summary = CrashSummary {
            survived_new: s0.survived_new + s1.survived_new + s2.survived_new + s3.survived_new,
            reverted_old: s0.reverted_old + s1.reverted_old + s2.reverted_old + s3.reverted_old,
            torn_records: s0.torn_records,
            survived_removals: s0.survived_removals
                + s1.survived_removals
                + s2.survived_removals
                + s3.survived_removals,
        };
        (next_disk, summary)
    }
}

/// Runtime slot of one DST node: `Some` while booted, `None` while powered off after a crash.
pub(super) struct DstNodeSlot {
    pub(super) disk: PersistentNodeDisk,
    pub(super) running: Option<(Node, ApplicationInbox)>,
    pub(super) all_generations: BTreeSet<String>,
}

/// Run-wide fault PRNG, persistent generation ownership map, and trace-digest accumulator.
pub(super) struct DstExecutionContext {
    pub(super) fault_rng: FaultRng,
    /// Monotone registry of every dummy connection generation ever created, retained across
    /// liveness evictions and crashes so lingering frames of closed generations never bypass
    /// [`NetworkFaultPolicy`].
    pub(super) gen_map: BTreeMap<String, (SimNodeId, SimNodeId)>,
    pub(super) hasher: Sha256,
    pub(super) delivered_frames: u64,
    pub(super) dropped_partition_frames: u64,
    pub(super) dropped_loss_frames: u64,
}

impl DstExecutionContext {
    pub(super) fn new(seed: u64) -> Self {
        dummy_controlled::set_fault_wire_mode(true);
        Self {
            fault_rng: FaultRng::from_seed(seed ^ 0x1380_d570),
            gen_map: BTreeMap::new(),
            hasher: Sha256::new(),
            delivered_frames: 0,
            dropped_partition_frames: 0,
            dropped_loss_frames: 0,
        }
    }
}

/// Synchronize per-generation link-cut flags in `dummy_controlled` so credit pumps cannot
/// transmit credit signals across active partitions or cuts, while flushing coalesced cumulative
/// credit once a brief cut heals on a still-open link.
pub(super) fn sync_partitioned_wire_links(
    gen_map: &BTreeMap<String, (SimNodeId, SimNodeId)>,
    policy: &NetworkFaultPolicy,
    now_ms: u64,
) {
    for (gen_id, &(remote_peer, local_owner)) in gen_map {
        let cut = policy.is_partitioned(local_owner, remote_peer, now_ms)
            || policy.is_partitioned(remote_peer, local_owner, now_ms);
        dummy_controlled::set_link_partitioned(gen_id, cut);
    }
}

pub(super) fn virtual_ms_of(runtime: &SimulationRuntimeGuard) -> u64 {
    u64::try_from(
        runtime
            .elapsed_ms()
            .expect("simulation runtime elapsed_ms must succeed"),
    )
    .unwrap_or(u64::MAX)
}

pub(super) async fn settle_polls() {
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
}

/// Record every raw connection generation on `slots` into `gen_map` and `all_generations`.
fn refresh_generation_map(
    slots: &mut [DstNodeSlot],
    map: &mut BTreeMap<String, (SimNodeId, SimNodeId)>,
) {
    for recv_idx in 0..slots.len() {
        let Some((recv_node, _)) = &slots[recv_idx].running else {
            continue;
        };
        let mut discovered = Vec::new();
        for (send_idx, send_slot) in slots.iter().enumerate() {
            if recv_idx == send_idx {
                continue;
            }
            if let Some(conn) = recv_node
                .swarm
                .transport
                .get_raw_connection(send_slot.disk.did)
            {
                if let Ok(gen_id) = conn.dummy_generation_id() {
                    discovered.push((gen_id, send_idx));
                }
            }
        }
        for (gen_id, send_idx) in discovered {
            slots[recv_idx].all_generations.insert(gen_id.clone());
            map.insert(
                gen_id,
                (SimNodeId(send_idx as u16), SimNodeId(recv_idx as u16)),
            );
        }
    }
}

fn record_trace_commitment(
    hasher: &mut Sha256,
    now_ms: u64,
    endpoints: Option<(SimNodeId, SimNodeId)>,
    delivery: &ScheduledDelivery,
    verdict: FaultVerdict,
) {
    let (sender_id, receiver_id) = endpoints.map_or((u16::MAX, u16::MAX), |(s, r)| (s.0, r.0));
    let origin_tag = match delivery.origin {
        DeliveryOrigin::Local => 1_u8,
        DeliveryOrigin::RemoteWire => 2_u8,
    };
    let class_tag = match delivery.class {
        ScheduledDeliveryClass::Lifecycle => 1_u8,
        ScheduledDeliveryClass::Control => 2_u8,
        ScheduledDeliveryClass::LinkControl => 3_u8,
        ScheduledDeliveryClass::Storage => 4_u8,
        ScheduledDeliveryClass::Reassembly => 5_u8,
        ScheduledDeliveryClass::Application => 6_u8,
    };
    let verdict_tag = match verdict {
        FaultVerdict::Deliver => 1_u8,
        FaultVerdict::DropPartition => 2_u8,
        FaultVerdict::DropLoss => 3_u8,
    };
    hasher.update(now_ms.to_le_bytes());
    hasher.update(delivery.enqueued_virtual_ms.to_le_bytes());
    hasher.update(delivery.sequence.to_le_bytes());
    hasher.update((delivery.connection_generation.len() as u64).to_le_bytes());
    hasher.update(delivery.connection_generation.as_bytes());
    hasher.update(sender_id.to_le_bytes());
    hasher.update(receiver_id.to_le_bytes());
    hasher.update([origin_tag, class_tag, verdict_tag]);
    hasher.update((delivery.bytes as u64).to_le_bytes());
    hasher.update(
        delivery
            .transaction_id
            .map_or([0_u8; 16], |tx_id| *tx_id.as_bytes()),
    );
    hasher.update(delivery.content_digest);
}

/// Evaluate, trace-hash, and execute one scheduled `delivery` against `policy` and `ctx`.
async fn step_one_dst_delivery(
    runtime: &SimulationRuntimeGuard,
    slots: &mut [DstNodeSlot],
    policy: &NetworkFaultPolicy,
    ctx: &mut DstExecutionContext,
    delivery: &ScheduledDelivery,
) {
    if !ctx.gen_map.contains_key(&delivery.connection_generation) {
        refresh_generation_map(slots, &mut ctx.gen_map);
    }
    let now_ms = virtual_ms_of(runtime);
    sync_partitioned_wire_links(&ctx.gen_map, policy, now_ms);
    let endpoints = ctx.gen_map.get(&delivery.connection_generation).copied();
    let verdict = match endpoints {
        Some((sender, receiver)) => {
            if matches!(delivery.origin, DeliveryOrigin::Local) {
                FaultVerdict::Deliver
            } else {
                let endpoints_alive = slots
                    .get(usize::from(sender.0))
                    .is_some_and(|s| s.running.is_some())
                    && slots
                        .get(usize::from(receiver.0))
                        .is_some_and(|s| s.running.is_some());
                if !endpoints_alive {
                    FaultVerdict::DropPartition
                } else {
                    let (v, next_rng) =
                        policy.evaluate(sender, receiver, delivery.origin, now_ms, ctx.fault_rng);
                    ctx.fault_rng = next_rng;
                    v
                }
            }
        }
        // Fail-closed for wire events (`Message` and `RemotePeerClose`) whose generation was
        // never registered to a live pair; only genuinely `Local` adapter callbacks may proceed.
        None if matches!(delivery.origin, DeliveryOrigin::Local) => FaultVerdict::Deliver,
        None => FaultVerdict::DropPartition,
    };

    record_trace_commitment(&mut ctx.hasher, now_ms, endpoints, delivery, verdict);

    match verdict {
        FaultVerdict::Deliver => {
            let applied = runtime
                .deliver(delivery)
                .await
                .expect("controlled delivery must succeed");
            if applied {
                ctx.delivered_frames = ctx.delivered_frames.saturating_add(1);
                runtime
                    .advance(Duration::from_millis(1))
                    .await
                    .expect("virtual clock step must succeed");
                refresh_generation_map(slots, &mut ctx.gen_map);
            }
        }
        FaultVerdict::DropPartition => {
            let _ = runtime
                .discard(delivery)
                .expect("partition discard must succeed");
            ctx.dropped_partition_frames = ctx.dropped_partition_frames.saturating_add(1);
        }
        FaultVerdict::DropLoss => {
            let _ = runtime
                .discard(delivery)
                .expect("loss discard must succeed");
            ctx.dropped_loss_frames = ctx.dropped_loss_frames.saturating_add(1);
        }
    }
}

pub(super) async fn drain_dst_network(
    runtime: &SimulationRuntimeGuard,
    slots: &mut [DstNodeSlot],
    policy: &NetworkFaultPolicy,
    ctx: &mut DstExecutionContext,
) {
    let mut quiet = 0_usize;
    let mut in_flight_polls = 0_usize;
    refresh_generation_map(slots, &mut ctx.gen_map);
    sync_partitioned_wire_links(&ctx.gen_map, policy, virtual_ms_of(runtime));

    for _ in 0..DST_MAX_DRAIN_STEPS {
        let _ = runtime
            .new_pending_deliveries()
            .expect("pending deliveries must decode");
        if let Some(delivery) = runtime
            .select_delivery(DeliveryStrategy::Seeded)
            .expect("seeded delivery selection must succeed")
        {
            step_one_dst_delivery(runtime, slots, policy, ctx, &delivery).await;
            quiet = 0;
            in_flight_polls = 0;
        } else if slots
            .iter()
            .filter_map(|s| s.running.as_ref())
            .any(|(node, _)| node.in_flight())
            && in_flight_polls < DST_MAX_IN_FLIGHT_POLLS
        {
            in_flight_polls += 1;
            quiet = 0;
        } else {
            quiet += 1;
            if quiet >= DST_QUIET_POLLS {
                return;
            }
        }
        settle_polls().await;
    }
    panic!("DST network failed to quiesce within {DST_MAX_DRAIN_STEPS} steps");
}

pub(super) async fn drain_bootstrap_lifecycle(
    runtime: &SimulationRuntimeGuard,
    slots: &mut [DstNodeSlot],
) {
    let mut scratch_map = BTreeMap::new();
    refresh_generation_map(slots, &mut scratch_map);
    let mut quiet = 0_usize;
    let mut in_flight_polls = 0_usize;
    for _ in 0..DST_MAX_DRAIN_STEPS {
        let pending = runtime
            .pending_deliveries()
            .expect("bootstrap deliveries must classify");
        if let Some(first) = pending.first() {
            let _ = runtime.deliver(first).await;
            refresh_generation_map(slots, &mut scratch_map);
            quiet = 0;
            in_flight_polls = 0;
        } else if slots
            .iter()
            .filter_map(|s| s.running.as_ref())
            .any(|(n, _)| n.in_flight())
            && in_flight_polls < DST_MAX_IN_FLIGHT_POLLS
        {
            in_flight_polls += 1;
            quiet = 0;
        } else {
            quiet += 1;
            if quiet >= DST_QUIET_POLLS {
                return;
            }
        }
        settle_polls().await;
    }
    panic!("DST bootstrap failed to quiesce within {DST_MAX_DRAIN_STEPS} steps");
}

/// Non-oracle seed reconnect: if live nodes split into multiple disconnected transport components,
/// dial **at most one** unpartitioned seed link per isolated component—without sorting by `Did`
/// or touching `PeerRing` directly—so real Chord stabilization discovers all ring neighbors.
async fn bridge_disconnected_components_via_seed(
    runtime: &SimulationRuntimeGuard,
    slots: &mut [DstNodeSlot],
    policy: &NetworkFaultPolicy,
    ctx: &mut DstExecutionContext,
) {
    let live: Vec<usize> = slots
        .iter()
        .enumerate()
        .filter_map(|(idx, s)| s.running.as_ref().map(|_| idx))
        .collect();
    if live.len() < 2 {
        return;
    }
    let mut visited = BTreeSet::new();
    let mut representatives = Vec::new();
    for &start in &live {
        if !visited.insert(start) {
            continue;
        }
        representatives.push(start);
        let mut queue = VecDeque::from([start]);
        while let Some(cur) = queue.pop_front() {
            let Some((cur_node, _)) = &slots[cur].running else {
                continue;
            };
            for &other in &live {
                if visited.contains(&other) {
                    continue;
                }
                let Some((other_node, _)) = &slots[other].running else {
                    continue;
                };
                let connected = cur_node
                    .swarm
                    .transport
                    .get_connection(slots[other].disk.did)
                    .is_some()
                    && other_node
                        .swarm
                        .transport
                        .get_connection(slots[cur].disk.did)
                        .is_some();
                if connected {
                    visited.insert(other);
                    queue.push_back(other);
                }
            }
        }
    }
    if representatives.len() <= 1 {
        return;
    }
    let now_ms = virtual_ms_of(runtime);
    let anchor = representatives[0];
    for &rep in representatives.iter().skip(1) {
        let a_id = SimNodeId(anchor as u16);
        let b_id = SimNodeId(rep as u16);
        if policy.is_partitioned(a_id, b_id, now_ms) || policy.is_partitioned(b_id, a_id, now_ms) {
            continue;
        }
        reconnect_seed_pair(runtime, slots, anchor, rep, policy, ctx).await;
    }
}

async fn reconnect_seed_pair(
    runtime: &SimulationRuntimeGuard,
    slots: &mut [DstNodeSlot],
    anchor: usize,
    rep: usize,
    policy: &NetworkFaultPolicy,
    ctx: &mut DstExecutionContext,
) {
    let had_stale = match (&slots[anchor].running, &slots[rep].running) {
        (Some((a_node, _)), Some((b_node, _))) => {
            let stale = a_node
                .swarm
                .transport
                .get_raw_connection(slots[rep].disk.did)
                .is_some()
                || b_node
                    .swarm
                    .transport
                    .get_raw_connection(slots[anchor].disk.did)
                    .is_some();
            if stale {
                let _ = a_node.swarm.disconnect(slots[rep].disk.did).await;
                let _ = b_node.swarm.disconnect(slots[anchor].disk.did).await;
            }
            stale
        }
        _ => false,
    };
    if had_stale {
        drain_dst_network(runtime, slots, policy, ctx).await;
    }
    if let (Some((a_node, _)), Some((b_node, _))) = (&slots[anchor].running, &slots[rep].running) {
        if a_node
            .swarm
            .transport
            .get_connection(slots[rep].disk.did)
            .is_none()
            && b_node
                .swarm
                .transport
                .get_connection(slots[anchor].disk.did)
                .is_none()
        {
            manually_establish_connection(&a_node.swarm, &b_node.swarm).await;
        }
    }
    drain_dst_network(runtime, slots, policy, ctx).await;
}

/// Drive an async protocol step concurrently with [`step_one_dst_delivery`].
async fn drive_with_dst_network<F: std::future::Future>(
    runtime: &SimulationRuntimeGuard,
    slots: &mut [DstNodeSlot],
    policy: &NetworkFaultPolicy,
    ctx: &mut DstExecutionContext,
    fut: F,
) -> F::Output {
    let mut pinned = std::pin::pin!(fut);
    refresh_generation_map(slots, &mut ctx.gen_map);
    sync_partitioned_wire_links(&ctx.gen_map, policy, virtual_ms_of(runtime));
    for _ in 0..DST_MAX_DRAIN_STEPS {
        if let std::task::Poll::Ready(out) = futures::poll!(pinned.as_mut()) {
            drain_dst_network(runtime, slots, policy, ctx).await;
            return out;
        }
        let _ = runtime
            .new_pending_deliveries()
            .expect("pending deliveries must decode");
        if let Some(delivery) = runtime
            .select_delivery(DeliveryStrategy::Seeded)
            .expect("seeded delivery selection must succeed")
        {
            step_one_dst_delivery(runtime, slots, policy, ctx, &delivery).await;
        } else {
            runtime
                .advance(Duration::from_millis(50))
                .await
                .expect("step clock advance must succeed");
            sync_partitioned_wire_links(&ctx.gen_map, policy, virtual_ms_of(runtime));
        }
        settle_polls().await;
    }
    panic!("DST concurrent protocol step failed to complete within {DST_MAX_DRAIN_STEPS} steps");
}

pub(super) async fn run_dst_stabilize_tick(
    runtime: &SimulationRuntimeGuard,
    slots: &mut [DstNodeSlot],
    policy: &NetworkFaultPolicy,
    ctx: &mut DstExecutionContext,
) {
    refresh_generation_map(slots, &mut ctx.gen_map);
    sync_partitioned_wire_links(&ctx.gen_map, policy, virtual_ms_of(runtime));
    let live_indices: Vec<usize> = slots
        .iter()
        .enumerate()
        .filter_map(|(idx, s)| s.running.as_ref().map(|_| idx))
        .collect();

    for &idx in &live_indices {
        if let Some((node, _)) = &slots[idx].running {
            let _ = node
                .swarm
                .stabilizer()
                .probe_peer_liveness_for_simulation()
                .await;
            let _ = node
                .swarm
                .stabilizer()
                .clean_unavailable_connections()
                .await;
        }
    }
    drain_dst_network(runtime, slots, policy, ctx).await;
    bridge_disconnected_components_via_seed(runtime, slots, policy, ctx).await;

    for &idx in &live_indices {
        if let Some((node, _)) = &slots[idx].running {
            let _ = node.swarm.stabilizer().correct_stabilize().await;
        }
    }
    drain_dst_network(runtime, slots, policy, ctx).await;

    for &idx in &live_indices {
        if let Some((node, _)) = &slots[idx].running {
            let _ = node.swarm.stabilizer().fix_fingers_for_simulation().await;
        }
    }
    drain_dst_network(runtime, slots, policy, ctx).await;

    for &idx in &live_indices {
        let swarm_opt = slots[idx].running.as_ref().map(|(n, _)| n.swarm.clone());
        if let Some(swarm) = swarm_opt {
            swarm.transport.request_storage_repair();
            let stab = swarm.stabilizer();
            let _ = drive_with_dst_network(
                runtime,
                slots,
                policy,
                ctx,
                stab.run_requested_storage_maintenance(),
            )
            .await;
        }
    }
}

/// Simulate an abrupt `kill -9` / power-cord cut:
/// 1. Fork the surviving disk image (`fork_power_loss`) immediately;
/// 2. Kill every dummy connection generation owned by `crash_idx` via
///    [`dummy_controlled::kill_connection_silently`]—**never** calling `crashed_node.swarm.close()`—
///    so zero graceful shutdown tasks run and remote peers receive **zero** `Disconnected`/`Closed`
///    notifications (`Connected` black hole until liveness timeout or crossing-offer replacement).
pub(super) async fn crash_node_with_power_loss(
    runtime: &SimulationRuntimeGuard,
    slots: &mut [DstNodeSlot],
    ctx: &mut DstExecutionContext,
    crash_idx: usize,
    crash_seed: u64,
) -> CrashSummary {
    refresh_generation_map(slots, &mut ctx.gen_map);

    let (surviving_disk, summary) = slots[crash_idx].disk.fork_power_loss(crash_seed);
    slots[crash_idx].disk = surviving_disk;

    if let Some((crashed_node, inbox)) = slots[crash_idx].running.take() {
        let extra_gens: Vec<String> = slots
            .iter()
            .enumerate()
            .filter(|&(other_idx, _)| other_idx != crash_idx)
            .filter_map(|(_, other_slot)| {
                crashed_node
                    .swarm
                    .transport
                    .get_raw_connection(other_slot.disk.did)
                    .and_then(|conn| conn.dummy_generation_id().ok())
            })
            .collect();
        slots[crash_idx].all_generations.extend(extra_gens);
        for gen_id in &slots[crash_idx].all_generations {
            let _ = dummy_controlled::kill_connection_silently(gen_id);
        }
        drop(inbox);
        drop(crashed_node);
    }

    let crash_id = SimNodeId(crash_idx as u16);
    for pending in runtime
        .pending_deliveries()
        .expect("pending deliveries must classify")
    {
        let involves_crashed = ctx
            .gen_map
            .get(&pending.connection_generation)
            .is_some_and(|&(s, r)| s == crash_id || r == crash_id)
            || slots[crash_idx]
                .all_generations
                .contains(&pending.connection_generation);
        if involves_crashed {
            let _ = runtime.discard(&pending);
        }
    }
    summary
}

pub(super) async fn teardown_dst_slots(
    runtime: &SimulationRuntimeGuard,
    slots: &mut [DstNodeSlot],
) {
    let mut scratch_map = BTreeMap::new();
    refresh_generation_map(slots, &mut scratch_map);
    for left in 0..slots.len() {
        for right in (left + 1)..slots.len() {
            let right_did = slots[right].disk.did;
            let left_did = slots[left].disk.did;
            if let Some((ln, _)) = &slots[left].running {
                if ln.swarm.transport.get_raw_connection(right_did).is_some() {
                    let _ = ln.swarm.disconnect(right_did).await;
                }
            }
            if let Some((rn, _)) = &slots[right].running {
                if rn.swarm.transport.get_raw_connection(left_did).is_some() {
                    let _ = rn.swarm.disconnect(left_did).await;
                }
            }
        }
    }
    for slot in slots.iter_mut() {
        if let Some((node, inbox)) = slot.running.take() {
            let _ = node.swarm.close().await;
            drop(inbox);
            drop(node);
        }
    }
    let mut completed = false;
    for _ in 0..DST_MAX_DRAIN_STEPS {
        let pending = runtime
            .pending_deliveries()
            .expect("teardown deliveries must classify");
        if let Some(first) = pending.first() {
            let _ = runtime.deliver(first).await;
        } else {
            completed = true;
            break;
        }
        settle_polls().await;
    }
    assert!(
        completed,
        "DST teardown failed to quiesce within {DST_MAX_DRAIN_STEPS} steps"
    );
    for slot in slots.iter() {
        for generation in &slot.all_generations {
            assert!(
                !dummy_controlled::is_connection_registered(generation),
                "leaked dummy connection generation after DST teardown: {generation}"
            );
        }
    }
}

pub(super) fn check_ring_lookup_convergence(slots: &[DstNodeSlot]) -> (u64, u64) {
    let mut live_dids: Vec<Did> = slots
        .iter()
        .filter_map(|s| s.running.as_ref().map(|_| s.disk.did))
        .collect();
    live_dids.sort();
    if live_dids.len() < 2 {
        return (0, 0);
    }
    let mut attempts = 0_u64;
    let mut successes = 0_u64;
    for start_slot in slots {
        if start_slot.running.is_none() {
            continue;
        };
        for &target in &live_dids {
            if target == start_slot.disk.did {
                continue;
            }
            let probe_key = StorageKey::inbox_of(target).placement();
            let Some(expected) = topology::successors(&live_dids, probe_key, 1)
                .first()
                .copied()
            else {
                continue;
            };
            attempts += 1;
            let mut cursor = start_slot.disk.did;
            let mut reached = None;
            for _ in 0..=live_dids.len() {
                let Some(cursor_slot) = slots.iter().find(|s| s.disk.did == cursor) else {
                    break;
                };
                let Some((cursor_node, _)) = &cursor_slot.running else {
                    break;
                };
                match cursor_node.dht().find_successor(probe_key) {
                    Ok(PeerRingAction::Some(succ)) => {
                        reached = Some(succ);
                        break;
                    }
                    Ok(PeerRingAction::RemoteAction(next, _)) if next != cursor => {
                        cursor = next;
                    }
                    _ => break,
                }
            }
            if reached == Some(expected) {
                successes += 1;
            }
        }
    }
    (attempts, successes)
}
