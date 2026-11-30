//! Pure, seed-deterministic network fault topology for dummy-transport DST (#1380).
//!
//! Models symmetric network partitions, asymmetric directed cuts (non-transitive cliques), and
//! bounded probabilistic frame loss using strictly integer parts-per-million (`0..=1_000_000`)
//! thresholds so fault schedules replay identically across architectures without floating-point
//! rounding.

use std::collections::BTreeSet;

use rings_transport::connections::dummy_controlled;

use super::model::SimNodeId;
use super::ScheduledDeliveryClass;

/// Parts-per-million denominator (`1_000_000 == 100%` drop probability).
pub(crate) const PPM_DENOMINATOR: u32 = 1_000_000;

/// Temporal fault rule over directed or undirected node edges.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum FaultEdgeRule {
    /// Bidirectional partition cutting every edge `(u, v)` and `(v, u)` between disjoint `group_a`
    /// and `group_b` during `[start_ms, end_ms)`.
    SymmetricPartition {
        /// First isolated node set.
        group_a: BTreeSet<SimNodeId>,
        /// Second isolated node set.
        group_b: BTreeSet<SimNodeId>,
        /// Inclusive virtual start time in milliseconds.
        start_ms: u64,
        /// Exclusive virtual heal time in milliseconds.
        end_ms: u64,
    },
    /// Unidirectional cut dropping frames sent from `from` to `to` (`from != to`) during
    /// `[start_ms, end_ms)`.
    DirectedCut {
        /// Sender node whose outbound frames to `to` are dropped.
        from: SimNodeId,
        /// Receiver node that cannot hear directly from `from`.
        to: SimNodeId,
        /// Inclusive virtual start time in milliseconds.
        start_ms: u64,
        /// Exclusive virtual heal time in milliseconds.
        end_ms: u64,
    },
}

impl FaultEdgeRule {
    /// Whether `virtual_ms` lies inside `[start_ms, end_ms)`.
    const fn active_at(&self, virtual_ms: u64) -> bool {
        match self {
            Self::SymmetricPartition {
                start_ms, end_ms, ..
            }
            | Self::DirectedCut {
                start_ms, end_ms, ..
            } => virtual_ms >= *start_ms && virtual_ms < *end_ms,
        }
    }

    /// Semantic predicate: whether this rule blocks frames sent from `sender` to `receiver` at
    /// `virtual_ms`.
    pub(crate) fn blocks_edge(
        &self,
        sender: SimNodeId,
        receiver: SimNodeId,
        virtual_ms: u64,
    ) -> bool {
        if sender == receiver || !self.active_at(virtual_ms) {
            return false;
        }
        match self {
            Self::SymmetricPartition {
                group_a, group_b, ..
            } => {
                (group_a.contains(&sender) && group_b.contains(&receiver))
                    || (group_b.contains(&sender) && group_a.contains(&receiver))
            }
            Self::DirectedCut { from, to, .. } => sender == *from && receiver == *to,
        }
    }
}

/// Decision returned by [`NetworkFaultPolicy::evaluate`] for one queued transport delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FaultVerdict {
    /// Deliver the frame normally to the receiving connection.
    Deliver,
    /// Drop the frame because `(sender, receiver)` lies across an active partition or cut.
    DropPartition,
    /// Drop the frame under the active probabilistic loss window.
    DropLoss,
}

impl FaultVerdict {
    /// Whether this verdict drops the queued frame instead of delivering it.
    pub(crate) const fn is_drop(self) -> bool {
        !matches!(self, Self::Deliver)
    }
}

/// Bounded probabilistic frame-loss window active during `[start_ms, end_ms)`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FaultLossWindow {
    /// Drop probability in parts per million (`0..=1_000_000`).
    drop_ppm: u32,
    /// Inclusive virtual start time in milliseconds.
    start_ms: u64,
    /// Exclusive virtual end time in milliseconds.
    end_ms: u64,
}

/// Pure, seed-driven fault schedule governing inter-node message delivery in DST scenarios.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct NetworkFaultPolicy {
    /// Partition and directed-cut edge rules.
    rules: Vec<FaultEdgeRule>,
    /// Composable probabilistic packet-loss windows.
    loss_windows: Vec<FaultLossWindow>,
}

impl NetworkFaultPolicy {
    /// Construct a fault-free baseline policy.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Add a symmetric partition between disjoint `group_a` and `group_b` active on
    /// `[start_ms, end_ms)`.
    pub(crate) fn with_symmetric_partition(
        mut self,
        group_a: impl IntoIterator<Item = SimNodeId>,
        group_b: impl IntoIterator<Item = SimNodeId>,
        start_ms: u64,
        end_ms: u64,
    ) -> Self {
        let set_a: BTreeSet<SimNodeId> = group_a.into_iter().collect();
        let mut set_b: BTreeSet<SimNodeId> = group_b.into_iter().collect();
        for shared in &set_a {
            set_b.remove(shared);
        }
        if start_ms < end_ms && !set_a.is_empty() && !set_b.is_empty() {
            self.rules.push(FaultEdgeRule::SymmetricPartition {
                group_a: set_a,
                group_b: set_b,
                start_ms,
                end_ms,
            });
        }
        self
    }

    /// Add an asymmetric one-way cut from `from` to `to` (`from != to`) active on
    /// `[start_ms, end_ms)`.
    pub(crate) fn with_directed_cut(
        mut self,
        from: SimNodeId,
        to: SimNodeId,
        start_ms: u64,
        end_ms: u64,
    ) -> Self {
        if from != to && start_ms < end_ms {
            self.rules.push(FaultEdgeRule::DirectedCut {
                from,
                to,
                start_ms,
                end_ms,
            });
        }
        self
    }

    /// Add a composable deterministic message-loss window at `drop_ppm` parts per million
    /// (`0..=1_000_000`) during `[start_ms, end_ms)`. Overlapping windows apply their maximum
    /// active `drop_ppm`.
    pub(crate) fn with_loss_window(mut self, drop_ppm: u32, start_ms: u64, end_ms: u64) -> Self {
        if start_ms < end_ms && drop_ppm > 0 {
            self.loss_windows.push(FaultLossWindow {
                drop_ppm: drop_ppm.min(PPM_DENOMINATOR),
                start_ms,
                end_ms,
            });
        }
        self
    }

    /// Whether frames from `sender` to `receiver` are blocked by a partition or directed cut at
    /// `virtual_ms`.
    pub(crate) fn is_partitioned(
        &self,
        sender: SimNodeId,
        receiver: SimNodeId,
        virtual_ms: u64,
    ) -> bool {
        self.rules
            .iter()
            .any(|rule| rule.blocks_edge(sender, receiver, virtual_ms))
    }

    /// Maximum active `drop_ppm` across all loss windows covering `virtual_ms`.
    fn active_drop_ppm_at(&self, virtual_ms: u64) -> u32 {
        self.loss_windows
            .iter()
            .filter(|w| virtual_ms >= w.start_ms && virtual_ms < w.end_ms)
            .map(|w| w.drop_ppm)
            .max()
            .unwrap_or(0)
    }

    /// Evaluate whether a queued delivery of `class` sent from `sender` to `receiver` at
    /// `virtual_ms` should be delivered or dropped, advancing `rng_state` deterministically when
    /// sampling probabilistic loss.
    ///
    /// Law (Lifecycle Preservation): only local adapter `Lifecycle` callbacks (`ConnectionStateChange`,
    /// `ChannelOpen`, `ChannelClose`) bypass network faults; all wire frames—including `LinkControl`
    /// (`Known` / `Unknown` session-reference frames), `Control`, `Storage`, `Reassembly`, `E2e`,
    /// and `Application`—are subject to partitions, cuts, and packet loss.
    pub(crate) fn evaluate(
        &self,
        sender: SimNodeId,
        receiver: SimNodeId,
        class: ScheduledDeliveryClass,
        virtual_ms: u64,
        rng_state: &mut u64,
    ) -> FaultVerdict {
        if matches!(class, ScheduledDeliveryClass::Lifecycle) {
            return FaultVerdict::Deliver;
        }
        if self.is_partitioned(sender, receiver, virtual_ms) {
            return FaultVerdict::DropPartition;
        }
        let drop_ppm = self.active_drop_ppm_at(virtual_ms);
        if drop_ppm > 0 {
            *rng_state = dummy_controlled::mix_seed(*rng_state);
            let sample = u32::try_from(*rng_state % u64::from(PPM_DENOMINATOR)).unwrap_or(0);
            if sample < drop_ppm {
                return FaultVerdict::DropLoss;
            }
        }
        FaultVerdict::Deliver
    }
}

#[cfg(test)]
mod tests {
    use super::FaultVerdict;
    use super::NetworkFaultPolicy;
    use super::ScheduledDeliveryClass;
    use super::SimNodeId;
    use super::PPM_DENOMINATOR;

    #[test]
    fn test_symmetric_partition_blocks_wire_and_link_control_frames_and_heals() {
        let n0 = SimNodeId(0);
        let n1 = SimNodeId(1);
        let n2 = SimNodeId(2);
        let policy =
            NetworkFaultPolicy::new().with_symmetric_partition([n0, n1], [n2], 10_000, 25_000);
        let mut rng = 7_u64;

        assert_eq!(
            policy.evaluate(n0, n2, ScheduledDeliveryClass::Control, 9_999, &mut rng),
            FaultVerdict::Deliver
        );
        assert_eq!(
            policy.evaluate(n0, n2, ScheduledDeliveryClass::Control, 10_000, &mut rng),
            FaultVerdict::DropPartition
        );
        assert_eq!(
            policy.evaluate(
                n0,
                n2,
                ScheduledDeliveryClass::LinkControl,
                12_000,
                &mut rng
            ),
            FaultVerdict::DropPartition
        );
        assert_eq!(
            policy.evaluate(n2, n1, ScheduledDeliveryClass::Storage, 24_999, &mut rng),
            FaultVerdict::DropPartition
        );
        assert_eq!(
            policy.evaluate(n0, n1, ScheduledDeliveryClass::Control, 15_000, &mut rng),
            FaultVerdict::Deliver
        );
        assert_eq!(
            policy.evaluate(n0, n2, ScheduledDeliveryClass::Control, 25_000, &mut rng),
            FaultVerdict::Deliver
        );
    }

    #[test]
    fn test_directed_cut_is_strictly_unidirectional() {
        let n0 = SimNodeId(0);
        let n1 = SimNodeId(1);
        let policy = NetworkFaultPolicy::new().with_directed_cut(n0, n1, 1_000, 5_000);
        let mut rng = 42_u64;

        assert_eq!(
            policy.evaluate(n0, n1, ScheduledDeliveryClass::LinkControl, 2_000, &mut rng),
            FaultVerdict::DropPartition
        );
        assert_eq!(
            policy.evaluate(n1, n0, ScheduledDeliveryClass::LinkControl, 2_000, &mut rng),
            FaultVerdict::Deliver
        );
    }

    #[test]
    fn test_probabilistic_loss_is_seed_deterministic_and_composes_windows() {
        let n0 = SimNodeId(0);
        let n1 = SimNodeId(1);
        let policy = NetworkFaultPolicy::new().with_loss_window(250_000, 0, 10_000);

        let mut rng_a = 0x1380_cafe_u64;
        let mut rng_b = 0x1380_cafe_u64;
        let mut dropped = 0_usize;
        for step in 0..200_u64 {
            let v_a = policy.evaluate(n0, n1, ScheduledDeliveryClass::Control, step, &mut rng_a);
            let v_b = policy.evaluate(n0, n1, ScheduledDeliveryClass::Control, step, &mut rng_b);
            assert_eq!(v_a, v_b);
            if v_a.is_drop() {
                dropped += 1;
            }
            assert_eq!(
                policy.evaluate(n0, n1, ScheduledDeliveryClass::Lifecycle, step, &mut rng_a),
                FaultVerdict::Deliver
            );
            let _ = policy.evaluate(n0, n1, ScheduledDeliveryClass::Lifecycle, step, &mut rng_b);
        }
        assert!(
            (25..=80).contains(&dropped),
            "unexpected drop count: {dropped}"
        );
        assert_eq!(
            policy.evaluate(n0, n1, ScheduledDeliveryClass::Control, 10_000, &mut rng_a),
            FaultVerdict::Deliver
        );

        let composed = NetworkFaultPolicy::new()
            .with_loss_window(PPM_DENOMINATOR, 1_000, 2_000)
            .with_loss_window(PPM_DENOMINATOR, 5_000, 6_000);
        assert_eq!(
            composed.evaluate(
                n0,
                n1,
                ScheduledDeliveryClass::LinkControl,
                1_500,
                &mut rng_a
            ),
            FaultVerdict::DropLoss
        );
        assert_eq!(
            composed.evaluate(n0, n1, ScheduledDeliveryClass::Control, 3_000, &mut rng_a),
            FaultVerdict::Deliver
        );
        assert_eq!(
            composed.evaluate(n0, n1, ScheduledDeliveryClass::Control, 5_500, &mut rng_a),
            FaultVerdict::DropLoss
        );
    }
}
