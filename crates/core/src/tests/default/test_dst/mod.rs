//! Seed-driven Deterministic Simulation Testing (DST) with network partitions, packet loss, and
//! `RecordAuthority` (`C × M`) power-loss crash/restart fault injection (#1380).

mod harness;

use std::collections::BTreeSet;
use std::time::Duration;

use bytes::Bytes;
use sha2::Digest as _;

use self::harness::check_ring_lookup_convergence;
use self::harness::crash_node_with_power_loss;
use self::harness::drain_bootstrap_lifecycle;
use self::harness::drain_dst_network;
use self::harness::run_dst_stabilize_tick;
use self::harness::teardown_dst_slots;
use self::harness::virtual_ms_of;
use self::harness::DstExecutionContext;
use self::harness::DstNodeSlot;
use self::harness::PersistentNodeDisk;
use self::harness::DST_INITIAL_EPOCH_MS;
use self::harness::DST_STABILIZE_INTERVAL_MS;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryKind;
use crate::dht::Did;
use crate::dht::PeerRingAction;
use crate::dht::StorageKey;
use crate::message::Message;
use crate::message::MessagePayload;
use crate::message::PayloadSender;
use crate::simulation::model::SimNodeId;
use crate::simulation::DropRatePpm;
use crate::simulation::NetworkFaultPolicy;
use crate::simulation::ProtectionProfile;
use crate::simulation::SimulationRuntimeGuard;
use crate::simulation::TimeWindow;
use crate::storage::KvStorageInterface;
use crate::storage::KvStorageScan;
use crate::storage::ScannedRecord;
use crate::swarm::application::ApplicationData;
use crate::swarm::application::ApplicationDelivery;
use crate::tests::live_entry;
use crate::tests::manually_establish_connection;

/// Deterministic summary and trace digest of one DST execution.
#[derive(Clone, Debug, Eq, PartialEq)]
struct DstRunSummary {
    seed: u64,
    delivered_frames: u64,
    dropped_partition_frames: u64,
    dropped_loss_frames: u64,
    crashes_injected: u64,
    torn_disposable_records: usize,
    lookup_checks: u64,
    lookup_successes: u64,
    trace_digest_hex: String,
}

impl DstRunSummary {
    fn replay_cmd(&self, scenario: &str) -> String {
        format!(
            "DST_SEED=0x{:016x} DST_SCENARIO={scenario} cargo test -p rings-core --features dummy \
             --no-default-features test_replay_dst_from_env -- --ignored --nocapture",
            self.seed
        )
    }
}

async fn bootstrap_dst_ring(
    runtime: &SimulationRuntimeGuard,
    node_count: usize,
    redundancy: u16,
) -> (Vec<DstNodeSlot>, Vec<usize>) {
    rings_transport::connections::dummy_controlled::set_fault_wire_mode(true);
    let mut slots: Vec<DstNodeSlot> = (0..node_count)
        .map(|idx| {
            let disk = PersistentNodeDisk::new(idx);
            let running = Some(disk.boot(redundancy));
            DstNodeSlot {
                disk,
                running,
                all_generations: BTreeSet::new(),
            }
        })
        .collect();
    let mut sorted: Vec<usize> = (0..node_count).collect();
    sorted.sort_by_key(|&idx| slots[idx].disk.did);
    for pos in 0..sorted.len() {
        let left = sorted[pos];
        let right = sorted[(pos + 1) % sorted.len()];
        if let (Some((left_node, _)), Some((right_node, _))) =
            (&slots[left].running, &slots[right].running)
        {
            if left_node
                .swarm
                .transport
                .get_raw_connection(slots[right].disk.did)
                .is_none()
                && right_node
                    .swarm
                    .transport
                    .get_raw_connection(slots[left].disk.did)
                    .is_none()
            {
                manually_establish_connection(&left_node.swarm, &right_node.swarm).await;
            }
        }
        drain_bootstrap_lifecycle(runtime, &mut slots).await;
    }
    (slots, sorted)
}

/// Seed pre-fault traffic, unflushed disposable writes on `target_idx`, and a 3-way affine entry
/// stored ONLY on a non-crashing survivor (`sorted[0]`) so `target_idx`'s placement is genuinely
/// absent on disk and must be replicated over the network by Chord `repair_storage()`.
async fn seed_pre_fault_workload(
    runtime: &SimulationRuntimeGuard,
    slots: &mut [DstNodeSlot],
    sorted: &[usize],
    policy: &NetworkFaultPolicy,
    ctx: &mut DstExecutionContext,
    seed: u64,
    redundancy: u16,
) -> (MessagePayload, Vec<Did>) {
    let sender_idx = sorted[0];
    let target_idx = sorted[1];
    let target_did = slots[target_idx].disk.did;

    if let Some((sender_node, _)) = &slots[sender_idx].running {
        sender_node
            .swarm
            .send_message(ApplicationData::custom(b"dst-pre-crash-tx"), target_did)
            .await
            .expect("initial custom message send must succeed");
    }
    drain_dst_network(runtime, slots, policy, ctx).await;

    let mut captured_custom_payload = None;
    if let Some((target_node, target_inbox)) = &slots[target_idx].running {
        while let Some(obs) = target_node.try_listen_once().await {
            if matches!(obs.transaction.data(), Ok(Message::App(_))) {
                captured_custom_payload = Some(obs);
            }
        }
        let mut received_pre_crash = false;
        while let Some(Some(delivery)) = futures::FutureExt::now_or_never(target_inbox.next()) {
            if matches!(delivery, ApplicationDelivery::Message(_)) {
                received_pre_crash = true;
            }
        }
        assert!(
            received_pre_crash,
            "target must deliver initial custom message before crash"
        );
    }
    for k in 0..8_u32 {
        let topic = format!("dst-disposable-{seed}-{k}");
        let key_did = Entry::gen_did(&topic).expect("topic did valid");
        let entry = live_entry(
            key_did,
            vec![Bytes::from(format!("val-{k}"))],
            EntryKind::Data,
        );
        slots[target_idx]
            .disk
            .data_store
            .put(
                &StorageKey::new(EntryKind::Data, key_did).to_string(),
                &entry,
            )
            .await
            .expect("disposable put must succeed");
    }

    let replicated_key = (0..512_u32)
        .filter_map(|i| Entry::gen_did(&format!("dst-replicated-survivor-{i}")).ok())
        .find(|&did| {
            slots[sender_idx].running.as_ref().is_some_and(|(n, _)| {
                matches!(n.dht().find_storage_owner(did), Ok(PeerRingAction::Some(_)))
            })
        })
        .expect("must find a topic whose primary placement is accepted by non-crashing anchor");
    let replicated_entry = live_entry(
        replicated_key,
        vec![Bytes::from_static(b"replicated-across-ring")],
        EntryKind::Data,
    );
    let placements = replicated_key
        .rotate_affine(redundancy)
        .expect("valid affine redundancy");
    // Seed ONLY `placements[0]` on its non-crashing owner `sender_idx` (`sorted[0]`), leaving
    // `placements[1]` and `placements[2]` absent so real network `repair_storage()` must populate
    // all 3 affine owners after crashes and partition healing!
    slots[sender_idx]
        .disk
        .data_store
        .put(
            &StorageKey::new(EntryKind::Data, placements[0]).to_string(),
            &replicated_entry,
        )
        .await
        .expect("seed survivor write must succeed");
    slots[sender_idx]
        .disk
        .data_store
        .sync()
        .expect("seed sync must succeed");

    (
        captured_custom_payload.expect("inbound tap must capture pre-crash CustomMessage"),
        placements,
    )
}

async fn verify_replay_blocked_and_fresh_accepted(
    runtime: &SimulationRuntimeGuard,
    slots: &mut [DstNodeSlot],
    sender_idx: usize,
    target_idx: usize,
    mut captured_payload: MessagePayload,
    policy: &NetworkFaultPolicy,
    ctx: &mut DstExecutionContext,
) {
    let target_did = slots[target_idx].disk.did;
    captured_payload.relay.next_hop = target_did;
    let needs_direct_link = match (&slots[sender_idx].running, &slots[target_idx].running) {
        (Some((s_node, _)), Some(_)) => s_node.swarm.transport.get_connection(target_did).is_none(),
        _ => false,
    };
    if needs_direct_link {
        if let (Some((s_node, _)), Some((t_node, _))) =
            (&slots[sender_idx].running, &slots[target_idx].running)
        {
            manually_establish_connection(&s_node.swarm, &t_node.swarm).await;
        }
        drain_dst_network(runtime, slots, policy, ctx).await;
    }

    let replay_before = slots[target_idx]
        .running
        .as_ref()
        .expect("target node must be running")
        .0
        .swarm
        .transaction_replay_counters()
        .replay;
    if let Some((_, target_inbox)) = &mut slots[target_idx].running {
        while futures::FutureExt::now_or_never(target_inbox.next())
            .flatten()
            .is_some()
        {}
    }
    if let Some((sender_node, _)) = &slots[sender_idx].running {
        sender_node
            .swarm
            .transport
            .protocol_egress()
            .send_payload(captured_payload)
            .await
            .expect("replayed payload submission over live link must succeed");
    }
    drain_dst_network(runtime, slots, policy, ctx).await;

    let replay_after = slots[target_idx]
        .running
        .as_ref()
        .expect("target node must be running")
        .0
        .swarm
        .transaction_replay_counters()
        .replay;
    assert_eq!(
        replay_after,
        replay_before + 1,
        "Authoritative ReplayStorage on restarted target must observe and reject the replayed tx"
    );
    if let Some((_, target_inbox)) = &mut slots[target_idx].running {
        while let Some(Some(delivery)) = futures::FutureExt::now_or_never(target_inbox.next()) {
            assert!(
                !matches!(delivery, ApplicationDelivery::Message(_)),
                "Authoritative ReplayStorage failed to block pre-crash replayed transaction!"
            );
        }
    }

    if let Some((sender_node, _)) = &slots[sender_idx].running {
        sender_node
            .swarm
            .send_message(
                ApplicationData::custom(b"dst-post-heal-fresh-tx"),
                target_did,
            )
            .await
            .expect("fresh post-heal message send must succeed");
    }
    drain_dst_network(runtime, slots, policy, ctx).await;

    let mut fresh_delivered = false;
    if let Some((_, target_inbox)) = &mut slots[target_idx].running {
        while let Some(Some(delivery)) = futures::FutureExt::now_or_never(target_inbox.next()) {
            if matches!(delivery, ApplicationDelivery::Message(_)) {
                fresh_delivered = true;
            }
        }
    }
    assert!(
        fresh_delivered,
        "fresh post-heal CustomMessage must deliver after sender/receiver crash recovery"
    );
}

async fn verify_replicated_survivors(slots: &[DstNodeSlot], placements: &[Did]) {
    for &placement in placements {
        let key_str = StorageKey::new(EntryKind::Data, placement).to_string();
        let mut held_by_accepting_owner = false;
        for slot in slots {
            let Some((node, _)) = &slot.running else {
                continue;
            };
            if matches!(
                node.dht().find_storage_owner(placement),
                Ok(PeerRingAction::Some(_))
            ) && slot
                .disk
                .data_store
                .get(&key_str)
                .await
                .expect("post-heal replica read must succeed")
                .is_some()
            {
                held_by_accepting_owner = true;
            }
        }
        assert!(
            held_by_accepting_owner,
            "affine placement {placement} was not repaired onto its accepting owner after heal"
        );
    }
}

async fn execute_fault_schedule_steps(
    runtime: &SimulationRuntimeGuard,
    slots: &mut [DstNodeSlot],
    sorted: &[usize],
    redundancy: u16,
    policy: &NetworkFaultPolicy,
    ctx: &mut DstExecutionContext,
    seed: u64,
) -> (u64, usize) {
    let target_idx = sorted[1];
    let mut crashes_injected = 0_u64;
    let mut torn_disposable_records = 0_usize;

    // Faults end at 105s; run through 28 * 15s = 420s (> 105s + CANDIDATE_DIAL_BACKOFF_MAX_MS
    // = 405s) so bounded exponential dial backoff after silent `kill -9` + packet loss expires
    // naturally without any test-only backoff reset.
    for step_idx in 1..=28_u64 {
        let target_tick_ms = step_idx * DST_STABILIZE_INTERVAL_MS;
        let current_ms = virtual_ms_of(runtime);
        if target_tick_ms > current_ms {
            runtime
                .advance(Duration::from_millis(target_tick_ms - current_ms))
                .await
                .expect("clock advance must succeed");
        }
        if step_idx == 3 {
            let crashed_did = slots[target_idx].disk.did;
            let summary =
                crash_node_with_power_loss(runtime, slots, ctx, target_idx, seed ^ 0x4500).await;
            // Law (`kill -9` Silent Death): surviving neighbor `sorted[0]` receives ZERO instant
            // `Closed` callbacks and still views its socket to `crashed_did` as `Connected` until
            // unanswered liveness probes time out.
            if let Some((survivor, _)) = &slots[sorted[0]].running {
                assert!(
                    survivor
                        .swarm
                        .transport
                        .get_connection(crashed_did)
                        .is_some(),
                    "abrupt power loss must not notify remote peers of socket closure at 0ms"
                );
            }
            crashes_injected += 1;
            torn_disposable_records += summary.torn_records;
        }
        if step_idx == 4 {
            let pre_boot_scan = slots[target_idx]
                .disk
                .data_store
                .scan()
                .await
                .expect("scan must succeed");
            let undecodable = pre_boot_scan
                .iter()
                .filter(|r| matches!(r, ScannedRecord::Undecodable(_)))
                .count();
            assert_eq!(undecodable, torn_disposable_records);
            // Boot directly WITHOUT pre-cleaning torn records so production `Swarm` retires them!
            slots[target_idx].running = Some(slots[target_idx].disk.boot(redundancy));
        }
        if step_idx == 6 {
            let victim = sorted[4];
            let summary =
                crash_node_with_power_loss(runtime, slots, ctx, victim, seed ^ 0x9000).await;
            crashes_injected += 1;
            torn_disposable_records += summary.torn_records;
            slots[victim].running = Some(slots[victim].disk.boot(redundancy));
        }
        run_dst_stabilize_tick(runtime, slots, policy, ctx).await;
    }
    (crashes_injected, torn_disposable_records)
}

async fn run_combined_dst_scenario(seed: u64) -> DstRunSummary {
    let runtime =
        SimulationRuntimeGuard::enter(seed, DST_INITIAL_EPOCH_MS, ProtectionProfile::ALL_ENABLED)
            .expect("DST simulation runtime must install");

    let redundancy = 3_u16;
    let (mut slots, sorted) = bootstrap_dst_ring(&runtime, 6, redundancy).await;
    let policy = NetworkFaultPolicy::new()
        .with_symmetric_partition(
            [SimNodeId(0), SimNodeId(1), SimNodeId(2)],
            [SimNodeId(3), SimNodeId(4), SimNodeId(5)],
            TimeWindow::new(15_000, 75_000).expect("valid partition window"),
        )
        .with_directed_cut(
            SimNodeId(sorted[1] as u16),
            SimNodeId(sorted[2] as u16),
            TimeWindow::new(75_000, 105_000).expect("valid directed-cut window"),
        )
        .with_loss_window(
            DropRatePpm::new(150_000).expect("valid loss rate"),
            TimeWindow::new(75_000, 105_000).expect("valid loss window"),
        );

    let mut ctx = DstExecutionContext::new(seed);
    run_dst_stabilize_tick(&runtime, &mut slots, &policy, &mut ctx).await;
    let (captured_payload, survivor_placements) = seed_pre_fault_workload(
        &runtime, &mut slots, &sorted, &policy, &mut ctx, seed, redundancy,
    )
    .await;

    let (crashes_injected, torn_disposable_records) = execute_fault_schedule_steps(
        &runtime, &mut slots, &sorted, redundancy, &policy, &mut ctx, seed,
    )
    .await;

    // Verify production `Swarm` retired every torn `Disposable` record during normal maintenance.
    let post_heal_scan = slots[sorted[1]]
        .disk
        .data_store
        .scan()
        .await
        .expect("post-heal scan must succeed");
    assert!(
        post_heal_scan
            .iter()
            .all(|r| !matches!(r, ScannedRecord::Undecodable(_))),
        "production Swarm must retire all torn Disposable records"
    );

    verify_replay_blocked_and_fresh_accepted(
        &runtime,
        &mut slots,
        sorted[0],
        sorted[1],
        captured_payload,
        &policy,
        &mut ctx,
    )
    .await;
    verify_replicated_survivors(&slots, &survivor_placements).await;

    let (lookup_checks, lookup_successes) = check_ring_lookup_convergence(&slots);
    ctx.hasher.update(lookup_checks.to_le_bytes());
    ctx.hasher.update(lookup_successes.to_le_bytes());
    let trace_digest_hex = hex::encode(ctx.hasher.finalize());

    teardown_dst_slots(&runtime, &mut slots).await;
    drop(slots);
    drop(runtime);

    DstRunSummary {
        seed,
        delivered_frames: ctx.delivered_frames,
        dropped_partition_frames: ctx.dropped_partition_frames,
        dropped_loss_frames: ctx.dropped_loss_frames,
        crashes_injected,
        torn_disposable_records,
        lookup_checks,
        lookup_successes,
        trace_digest_hex,
    }
}

/// Law (DST Safety, Partition Healing Convergence & Bit-Exact Seed Replay):
/// Across multiple seeds, the 6-node ring survives a 60s symmetric partition, a 30s asymmetric
/// cut + 15% packet loss window, and mid-run power-loss crashes over `SimCrashStorage`, preserving
/// `Authoritative` at-most-once replay protection, repairing all 3 affine storage replicas over
/// the network, and recovering 100% `find_successor` routing without any neighbor oracle.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_dst_partition_crash_and_heal_converges_deterministically() {
    let seeds = [0x1380_0001_cafe_babe_u64, 0x1380_0002_dead_beef_u64];
    for seed in seeds {
        let first = run_combined_dst_scenario(seed).await;
        assert!(
            first.dropped_partition_frames > 0,
            "partition/cut must intercept frames: {}",
            first.replay_cmd("combined")
        );
        assert!(
            first.dropped_loss_frames > 0,
            "loss window must drop frames: {}",
            first.replay_cmd("combined")
        );
        assert_eq!(first.crashes_injected, 2);
        assert_eq!(
            first.lookup_successes,
            first.lookup_checks,
            "ring failed to converge after partition heal: {}/{} ({})",
            first.lookup_successes,
            first.lookup_checks,
            first.replay_cmd("combined")
        );

        let second = run_combined_dst_scenario(seed).await;
        assert_eq!(
            first,
            second,
            "non-deterministic execution detected across identical seed! ({})",
            first.replay_cmd("combined")
        );
    }
}

/// Simultaneous total-blackout power loss of **all 3** online custody holders proves with 100%
/// discrimination that `Retained` disk persistence (not in-memory replication) preserves offline
/// `RelayMessage` mail and delivers it when the recipient rejoins.
async fn run_relay_blackout_scenario(seed: u64) {
    let runtime =
        SimulationRuntimeGuard::enter(seed, DST_INITIAL_EPOCH_MS, ProtectionProfile::ALL_ENABLED)
            .expect("DST runtime must install");

    let mut slots: Vec<DstNodeSlot> = (0..4)
        .map(|idx| {
            let disk = PersistentNodeDisk::new(idx);
            let running = Some(disk.boot(2));
            DstNodeSlot {
                disk,
                running,
                all_generations: BTreeSet::new(),
            }
        })
        .collect();

    let mut sorted: Vec<usize> = (0..4).collect();
    sorted.sort_by_key(|&idx| slots[idx].disk.did);
    if let Some((offline_node, offline_inbox)) = slots[sorted[3]].running.take() {
        let _ = offline_node.swarm.close().await;
        drop(offline_inbox);
        drop(offline_node);
    }

    for pos in 0..3 {
        let left = sorted[pos];
        let right = sorted[(pos + 1) % 3];
        if let (Some((left_node, _)), Some((right_node, _))) =
            (&slots[left].running, &slots[right].running)
        {
            if left_node
                .swarm
                .transport
                .get_raw_connection(slots[right].disk.did)
                .is_none()
                && right_node
                    .swarm
                    .transport
                    .get_raw_connection(slots[left].disk.did)
                    .is_none()
            {
                manually_establish_connection(&left_node.swarm, &right_node.swarm).await;
            }
        }
        drain_bootstrap_lifecycle(&runtime, &mut slots).await;
    }

    let policy = NetworkFaultPolicy::new();
    let mut ctx = DstExecutionContext::new(seed);
    for _ in 0..3 {
        run_dst_stabilize_tick(&runtime, &mut slots, &policy, &mut ctx).await;
    }

    let offline_did = slots[sorted[3]].disk.did;
    if let Some((sender_node, _)) = &slots[sorted[1]].running {
        let _ = sender_node
            .swarm
            .send_message(
                ApplicationData::custom(b"held-across-total-blackout"),
                offline_did,
            )
            .await;
    }
    drain_dst_network(&runtime, &mut slots, &policy, &mut ctx).await;

    let total_held_before: u32 =
        futures::future::join_all((0..3).map(|pos| slots[sorted[pos]].disk.relay_store.count()))
            .await
            .into_iter()
            .map(|r| r.unwrap_or(0))
            .sum();
    assert!(
        total_held_before >= 1,
        "at least one live custody holder must persist the offline relay carrier"
    );

    // Total blackout: crash ALL 3 online holders simultaneously so 0 copies remain in RAM!
    for (pos, &idx) in sorted.iter().enumerate().take(3) {
        let summary = crash_node_with_power_loss(
            &runtime,
            &mut slots,
            &mut ctx,
            idx,
            seed ^ (pos as u64 + 1),
        )
        .await;
        assert_eq!(summary.torn_records, 0);
    }
    for &idx in &sorted {
        slots[idx].running = Some(slots[idx].disk.boot(2));
    }

    for _ in 0..5 {
        runtime
            .advance(Duration::from_millis(DST_STABILIZE_INTERVAL_MS))
            .await
            .expect("advance must succeed");
        run_dst_stabilize_tick(&runtime, &mut slots, &policy, &mut ctx).await;
    }

    let mut held_delivered = false;
    if let Some((_, returning_inbox)) = &mut slots[sorted[3]].running {
        while let Some(Some(item)) = futures::FutureExt::now_or_never(returning_inbox.next()) {
            if matches!(item, ApplicationDelivery::Message(_)) {
                held_delivered = true;
            }
        }
    }
    assert!(
        held_delivered,
        "held RelayMessage in Retained storage must survive simultaneous power loss of all holders"
    );

    teardown_dst_slots(&runtime, &mut slots).await;
    drop(slots);
    drop(runtime);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_dst_retained_relay_inbox_survives_total_holder_power_loss() {
    run_relay_blackout_scenario(0x1380_7777_0000_0001_u64).await;
}

async fn run_two_node_digest_probe(seed: u64, body: &'static [u8]) -> [u8; 32] {
    let runtime =
        SimulationRuntimeGuard::enter(seed, DST_INITIAL_EPOCH_MS, ProtectionProfile::ALL_ENABLED)
            .expect("simulation runtime must install");
    let (mut slots, sorted) = bootstrap_dst_ring(&runtime, 2, 2).await;
    let policy = NetworkFaultPolicy::new();
    let mut ctx = DstExecutionContext::new(seed);
    let target_did = slots[sorted[1]].disk.did;
    if let Some((sender_node, _)) = &slots[sorted[0]].running {
        sender_node
            .swarm
            .send_message(ApplicationData::custom(body), target_did)
            .await
            .expect("probe message send must succeed");
    }
    drain_dst_network(&runtime, &mut slots, &policy, &mut ctx).await;
    let digest: [u8; 32] = ctx.hasher.clone().finalize().into();
    teardown_dst_slots(&runtime, &mut slots).await;
    drop(slots);
    drop(runtime);
    digest
}

async fn assert_partition_exhausts_send_credit(
    runtime: &SimulationRuntimeGuard,
    slots: &mut [DstNodeSlot],
    sender_idx: usize,
    target_did: Did,
    policy: &NetworkFaultPolicy,
    ctx: &mut DstExecutionContext,
) {
    let mut hit_credit_exhaustion = false;
    for i in 0..24_u8 {
        let Some((sender_node, _)) = &slots[sender_idx].running else {
            break;
        };
        let send_res = tokio::time::timeout(
            Duration::from_millis(5),
            sender_node
                .swarm
                .send_message(ApplicationData::custom(&[i; 32]), target_did),
        )
        .await;
        if send_res.is_err() || send_res.is_ok_and(|r| r.is_err()) {
            hit_credit_exhaustion = true;
            break;
        }
        drain_dst_network(runtime, slots, policy, ctx).await;
    }
    assert!(
        hit_credit_exhaustion,
        "partitioned peers must NOT replenish send credit across an active partition!"
    );
}

/// Law (Partition Remote-Close & Credit Isolation, Silent-Kill Credit Release & Trace Digest):
/// 1. Sending frames across an active symmetric partition `[A] | [B]` drains send credit without
///    replenishing receiver credit across the severed link.
/// 2. Closing `Node A` inside the partition drops `RemotePeerClose`, keeping `Node B` `Connected`.
/// 3. Silent connection retirement (`kill -9`) closes local `link_credit` (`Law (no orphaned wait)`).
/// 4. Distinct wire payloads under identical sequences produce distinct `execution_digest`s.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_dst_partition_isolates_remote_close_and_trace_digest_commits_content() {
    let seed = 0x1380_face_0000_0002_u64;
    let runtime =
        SimulationRuntimeGuard::enter(seed, DST_INITIAL_EPOCH_MS, ProtectionProfile::ALL_ENABLED)
            .expect("simulation runtime must install");
    let (mut slots, sorted) = bootstrap_dst_ring(&runtime, 2, 2).await;
    let (idx_a, idx_b) = (sorted[0], sorted[1]);
    let (did_a, did_b) = (slots[idx_a].disk.did, slots[idx_b].disk.did);

    let policy = NetworkFaultPolicy::new().with_symmetric_partition(
        [SimNodeId(idx_a as u16)],
        [SimNodeId(idx_b as u16)],
        TimeWindow::new(5_000, 60_000).expect("valid partition window"),
    );
    let mut ctx = DstExecutionContext::new(seed);
    drain_dst_network(&runtime, &mut slots, &policy, &mut ctx).await;

    runtime
        .advance(Duration::from_millis(10_000))
        .await
        .expect("advance into partition window");
    assert_eq!(virtual_ms_of(&runtime), 10_000);

    assert_partition_exhausts_send_credit(&runtime, &mut slots, idx_b, did_a, &policy, &mut ctx)
        .await;

    // 2. Node A closes its link to Node B inside the active partition `[5_000, 60_000)`.
    if let Some((node_a, _)) = &slots[idx_a].running {
        node_a
            .swarm
            .disconnect(did_b)
            .await
            .expect("local disconnect on Node A must succeed");
    }
    drain_dst_network(&runtime, &mut slots, &policy, &mut ctx).await;

    assert!(
        ctx.dropped_partition_frames >= 1,
        "RemotePeerClose across active partition must be intercepted and dropped"
    );
    let conn_b_to_a = slots[idx_b]
        .running
        .as_ref()
        .and_then(|(node_b, _)| node_b.swarm.transport.get_raw_connection(did_a))
        .expect("Node B must still hold its connection to Node A across partition");
    assert_eq!(
        conn_b_to_a.connection_state(),
        rings_transport::core::transport::TransportConnectionState::Connected,
        "Node B must NOT observe remote close across an active partition before its own timeout!"
    );
    assert!(
        slots[idx_b]
            .running
            .as_ref()
            .is_some_and(|(node_b, _)| node_b.swarm.transport.get_connection(did_a).is_some()),
        "Node B's logical link to Node A must remain open across the partition!"
    );

    // 3. Law (Silent Kill Releases Local Credit Waiters): killing Node B's exhausted connection
    // silently closes its local `link_credit` so subsequent credit reservations fail fast instead
    // of parking indefinitely (`Law (no orphaned wait)`).
    let gen_b_to_a = conn_b_to_a
        .dummy_generation_id()
        .expect("dummy generation id");
    assert!(rings_transport::connections::dummy_controlled::kill_connection_silently(&gen_b_to_a));
    if let Some((node_b, _)) = &slots[idx_b].running {
        let post_kill = tokio::time::timeout(
            Duration::from_millis(5),
            node_b
                .swarm
                .send_message(ApplicationData::custom(b"after-silent-kill"), did_a),
        )
        .await;
        assert!(
            matches!(post_kill, Ok(Err(_))),
            "silent retirement must close local link_credit and fail parked sends immediately"
        );
    }

    teardown_dst_slots(&runtime, &mut slots).await;
    drop(slots);
    drop(runtime);

    let digest_alpha = run_two_node_digest_probe(seed, b"payload-alpha-1111").await;
    let digest_bravo = run_two_node_digest_probe(seed, b"payload-bravo-2222").await;
    assert_ne!(
        digest_alpha, digest_bravo,
        "execution_digest must commit to wire payload contents, not only (sequence, verdict)"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
#[ignore = "manual single-seed DST replay via DST_SEED / DST_SCENARIO env vars"]
async fn test_replay_dst_from_env() {
    let raw = std::env::var("DST_SEED").unwrap_or_else(|_| "0x13800001cafebabe".to_owned());
    let scenario = std::env::var("DST_SCENARIO").unwrap_or_else(|_| "combined".to_owned());
    let seed = if let Some(hex_str) = raw.strip_prefix("0x") {
        u64::from_str_radix(hex_str, 16).expect("valid hex DST_SEED")
    } else {
        raw.parse::<u64>().expect("valid u64 DST_SEED")
    };
    match scenario.as_str() {
        "relay_blackout" => run_relay_blackout_scenario(seed).await,
        _ => {
            let summary = run_combined_dst_scenario(seed).await;
            println!("DST replay summary: {summary:?}");
            assert_eq!(summary.lookup_successes, summary.lookup_checks);
        }
    }
}
