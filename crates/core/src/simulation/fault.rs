//! Pure, seed-deterministic network fault topology for dummy-transport DST (#1380).
//!
//! Models symmetric network partitions, asymmetric directed cuts (non-transitive cliques), and
//! bounded probabilistic frame loss using refinement types ([`TimeWindow`], [`DropRatePpm`]) and
//! pure value-state transitions ([`FaultRng`]) with strictly integer parts-per-million
//! (`1..=1_000_000`) thresholds so fault schedules replay identically across architectures.

use std::collections::BTreeSet;
use std::num::NonZeroU32;

use rings_transport::connections::dummy_controlled;

use super::model::SimNodeId;
use super::ScheduledDeliveryClass;

/// Parts-per-million denominator (`1_000_000 == 100%` drop probability).
pub(crate) const PPM_DENOMINATOR: u32 = 1_000_000;

/// Non-empty half-open virtual-time interval `[start_ms, end_ms)` guaranteeing `start_ms < end_ms`
/// (`|Rep| == |Spec|`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TimeWindow {
    /// Inclusive virtual start time in milliseconds.
    start_ms: u64,
    /// Exclusive virtual end time in milliseconds (`> start_ms`).
    end_ms: u64,
}

impl TimeWindow {
    /// Construct a [`TimeWindow`] iff `start_ms < end_ms`.
    pub(crate) const fn new(start_ms: u64, end_ms: u64) -> Option<Self> {
        if start_ms < end_ms {
            Some(Self { start_ms, end_ms })
        } else {
            None
        }
    }

    /// Semantic predicate: whether `virtual_ms` lies inside `[start_ms, end_ms)`.
    pub(crate) const fn contains(self, virtual_ms: u64) -> bool {
        virtual_ms >= self.start_ms && virtual_ms < self.end_ms
    }
}

/// Non-zero drop rate refined to `1..=PPM_DENOMINATOR` (`|Rep| == |Spec|`).
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct DropRatePpm(NonZeroU32);

impl DropRatePpm {
    /// Construct a [`DropRatePpm`] iff `1 <= ppm <= PPM_DENOMINATOR`.
    pub(crate) const fn new(ppm: u32) -> Option<Self> {
        if ppm == 0 || ppm > PPM_DENOMINATOR {
            return None;
        }
        match NonZeroU32::new(ppm) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    /// Return the validated integer threshold in `1..=1_000_000`.
    pub(crate) const fn get(self) -> u32 {
        self.0.get()
    }
}

/// Pure, `Copy` 64-bit deterministic PRNG value used for loss-window sampling without `&mut`
/// side effects.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FaultRng(u64);

impl FaultRng {
    /// Derive an initial [`FaultRng`] from `seed`.
    pub(crate) fn from_seed(seed: u64) -> Self {
        Self(dummy_controlled::mix_seed(seed))
    }

    /// Purely draw one unbiased integer in `0..PPM_DENOMINATOR` via 128-bit fixed-point scaling
    /// (Lemire's method) and return `(sample, next_rng)`.
    pub(crate) fn sample_ppm(self) -> (u32, Self) {
        let next = dummy_controlled::mix_seed(self.0);
        let scaled = (u128::from(next) * u128::from(PPM_DENOMINATOR)) >> 64;
        let sample = u32::try_from(scaled).unwrap_or(0);
        (sample, Self(next))
    }
}

/// Temporal fault rule over directed or undirected node edges.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum FaultEdgeRule {
    /// Bidirectional partition cutting every edge `(u, v)` and `(v, u)` between disjoint non-empty
    /// `group_a` and `group_b` during `window`.
    SymmetricPartition {
        /// First isolated node set.
        group_a: BTreeSet<SimNodeId>,
        /// Second isolated node set.
        group_b: BTreeSet<SimNodeId>,
        /// Active virtual-time interval.
        window: TimeWindow,
    },
    /// Unidirectional cut dropping frames sent from `from` to `to` (`from != to`) during `window`.
    DirectedCut {
        /// Sender node whose outbound frames to `to` are dropped.
        from: SimNodeId,
        /// Receiver node that cannot hear directly from `from`.
        to: SimNodeId,
        /// Active virtual-time interval.
        window: TimeWindow,
    },
}

impl FaultEdgeRule {
    /// Semantic predicate: whether this rule blocks frames sent from `sender` to `receiver` at
    /// `virtual_ms`.
    pub(crate) fn blocks_edge(
        &self,
        sender: SimNodeId,
        receiver: SimNodeId,
        virtual_ms: u64,
    ) -> bool {
        if sender == receiver {
            return false;
        }
        match self {
            Self::SymmetricPartition {
                group_a,
                group_b,
                window,
            } => {
                window.contains(virtual_ms)
                    && ((group_a.contains(&sender) && group_b.contains(&receiver))
                        || (group_b.contains(&sender) && group_a.contains(&receiver)))
            }
            Self::DirectedCut { from, to, window } => {
                window.contains(virtual_ms) && sender == *from && receiver == *to
            }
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

/// Validated probabilistic frame-loss window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FaultLossWindow {
    /// Validated drop probability (`1..=1_000_000`).
    rate: DropRatePpm,
    /// Active virtual-time interval (`start_ms < end_ms`).
    window: TimeWindow,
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

    /// Add a symmetric partition between disjoint non-empty `group_a` and `group_b` during `window`.
    pub(crate) fn with_symmetric_partition(
        mut self,
        group_a: impl IntoIterator<Item = SimNodeId>,
        group_b: impl IntoIterator<Item = SimNodeId>,
        window: TimeWindow,
    ) -> Self {
        let set_a: BTreeSet<SimNodeId> = group_a.into_iter().collect();
        let mut set_b: BTreeSet<SimNodeId> = group_b.into_iter().collect();
        for shared in &set_a {
            set_b.remove(shared);
        }
        if !set_a.is_empty() && !set_b.is_empty() {
            self.rules.push(FaultEdgeRule::SymmetricPartition {
                group_a: set_a,
                group_b: set_b,
                window,
            });
        }
        self
    }

    /// Add an asymmetric one-way cut from `from` to `to` (`from != to`) during `window`.
    pub(crate) fn with_directed_cut(
        mut self,
        from: SimNodeId,
        to: SimNodeId,
        window: TimeWindow,
    ) -> Self {
        if from != to {
            self.rules
                .push(FaultEdgeRule::DirectedCut { from, to, window });
        }
        self
    }

    /// Add a composable deterministic message-loss window at `rate` during `window`. Overlapping
    /// windows apply their maximum active [`DropRatePpm`].
    pub(crate) fn with_loss_window(mut self, rate: DropRatePpm, window: TimeWindow) -> Self {
        self.loss_windows.push(FaultLossWindow { rate, window });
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

    /// Maximum active [`DropRatePpm`] across all loss windows covering `virtual_ms`.
    fn active_drop_rate_at(&self, virtual_ms: u64) -> Option<DropRatePpm> {
        self.loss_windows
            .iter()
            .filter(|w| w.window.contains(virtual_ms))
            .map(|w| w.rate)
            .max()
    }

    /// Purely evaluate `(policy, frame_meta, rng) -> (FaultVerdict, FaultRng)`.
    ///
    /// Law (Lifecycle Preservation): only local adapter `Lifecycle` callbacks (`ConnectionStateChange`,
    /// `ChannelOpen`, `ChannelClose`) bypass network faults; all wire frames—including `LinkControl`
    /// (`Ping` / `Pong` / `Known` / `Unknown`), `Control`, `Storage`, `Reassembly`, `E2e`, and
    /// `Application`—are subject to partitions, cuts, and packet loss.
    pub(crate) fn evaluate(
        &self,
        sender: SimNodeId,
        receiver: SimNodeId,
        class: ScheduledDeliveryClass,
        virtual_ms: u64,
        rng: FaultRng,
    ) -> (FaultVerdict, FaultRng) {
        if matches!(class, ScheduledDeliveryClass::Lifecycle) {
            return (FaultVerdict::Deliver, rng);
        }
        if self.is_partitioned(sender, receiver, virtual_ms) {
            return (FaultVerdict::DropPartition, rng);
        }
        if let Some(rate) = self.active_drop_rate_at(virtual_ms) {
            let (sample, next_rng) = rng.sample_ppm();
            let verdict = if sample < rate.get() {
                FaultVerdict::DropLoss
            } else {
                FaultVerdict::Deliver
            };
            return (verdict, next_rng);
        }
        (FaultVerdict::Deliver, rng)
    }
}

#[cfg(test)]
mod tests {
    use super::DropRatePpm;
    use super::FaultRng;
    use super::FaultVerdict;
    use super::NetworkFaultPolicy;
    use super::ScheduledDeliveryClass;
    use super::SimNodeId;
    use super::TimeWindow;
    use super::PPM_DENOMINATOR;

    fn win(start_ms: u64, end_ms: u64) -> TimeWindow {
        TimeWindow::new(start_ms, end_ms).expect("valid window")
    }

    fn ppm(val: u32) -> DropRatePpm {
        DropRatePpm::new(val).expect("valid ppm")
    }

    #[test]
    fn test_refinement_constructors_reject_invalid_windows_and_rates() {
        assert!(TimeWindow::new(10, 10).is_none());
        assert!(TimeWindow::new(20, 10).is_none());
        assert!(DropRatePpm::new(0).is_none());
        assert!(DropRatePpm::new(PPM_DENOMINATOR + 1).is_none());
        assert!(DropRatePpm::new(PPM_DENOMINATOR).is_some());
    }

    #[test]
    fn test_symmetric_partition_blocks_wire_and_link_control_frames_and_heals() {
        let n0 = SimNodeId(0);
        let n1 = SimNodeId(1);
        let n2 = SimNodeId(2);
        let policy =
            NetworkFaultPolicy::new().with_symmetric_partition([n0, n1], [n2], win(10_000, 25_000));
        let rng = FaultRng::from_seed(7);

        assert_eq!(
            policy
                .evaluate(n0, n2, ScheduledDeliveryClass::Control, 9_999, rng)
                .0,
            FaultVerdict::Deliver
        );
        assert_eq!(
            policy
                .evaluate(n0, n2, ScheduledDeliveryClass::Control, 10_000, rng)
                .0,
            FaultVerdict::DropPartition
        );
        assert_eq!(
            policy
                .evaluate(n0, n2, ScheduledDeliveryClass::LinkControl, 12_000, rng)
                .0,
            FaultVerdict::DropPartition
        );
        assert_eq!(
            policy
                .evaluate(n2, n1, ScheduledDeliveryClass::Storage, 24_999, rng)
                .0,
            FaultVerdict::DropPartition
        );
        assert_eq!(
            policy
                .evaluate(n0, n1, ScheduledDeliveryClass::Control, 15_000, rng)
                .0,
            FaultVerdict::Deliver
        );
        assert_eq!(
            policy
                .evaluate(n0, n2, ScheduledDeliveryClass::Control, 25_000, rng)
                .0,
            FaultVerdict::Deliver
        );
    }

    #[test]
    fn test_directed_cut_is_strictly_unidirectional() {
        let n0 = SimNodeId(0);
        let n1 = SimNodeId(1);
        let policy = NetworkFaultPolicy::new().with_directed_cut(n0, n1, win(1_000, 5_000));
        let rng = FaultRng::from_seed(42);

        assert_eq!(
            policy
                .evaluate(n0, n1, ScheduledDeliveryClass::LinkControl, 2_000, rng)
                .0,
            FaultVerdict::DropPartition
        );
        assert_eq!(
            policy
                .evaluate(n1, n0, ScheduledDeliveryClass::LinkControl, 2_000, rng)
                .0,
            FaultVerdict::Deliver
        );
    }

    #[test]
    fn test_probabilistic_loss_is_seed_deterministic_and_composes_windows() {
        let n0 = SimNodeId(0);
        let n1 = SimNodeId(1);
        let policy = NetworkFaultPolicy::new().with_loss_window(ppm(250_000), win(0, 10_000));

        let mut rng_a = FaultRng::from_seed(0x1380_cafe);
        let mut rng_b = FaultRng::from_seed(0x1380_cafe);
        let mut dropped = 0_usize;
        for step in 0..200_u64 {
            let (v_a, next_a) =
                policy.evaluate(n0, n1, ScheduledDeliveryClass::Control, step, rng_a);
            let (v_b, next_b) =
                policy.evaluate(n0, n1, ScheduledDeliveryClass::Control, step, rng_b);
            rng_a = next_a;
            rng_b = next_b;
            assert_eq!(v_a, v_b);
            if v_a.is_drop() {
                dropped += 1;
            }
            let (v_life, unchanged) =
                policy.evaluate(n0, n1, ScheduledDeliveryClass::Lifecycle, step, rng_a);
            assert_eq!(v_life, FaultVerdict::Deliver);
            assert_eq!(unchanged, rng_a);
        }
        assert!(
            (25..=80).contains(&dropped),
            "unexpected drop count: {dropped}"
        );
        assert_eq!(
            policy
                .evaluate(n0, n1, ScheduledDeliveryClass::Control, 10_000, rng_a)
                .0,
            FaultVerdict::Deliver
        );

        let composed = NetworkFaultPolicy::new()
            .with_loss_window(ppm(PPM_DENOMINATOR), win(1_000, 2_000))
            .with_loss_window(ppm(PPM_DENOMINATOR), win(5_000, 6_000));
        assert_eq!(
            composed
                .evaluate(n0, n1, ScheduledDeliveryClass::LinkControl, 1_500, rng_a)
                .0,
            FaultVerdict::DropLoss
        );
        assert_eq!(
            composed
                .evaluate(n0, n1, ScheduledDeliveryClass::Control, 3_000, rng_a)
                .0,
            FaultVerdict::Deliver
        );
        assert_eq!(
            composed
                .evaluate(n0, n1, ScheduledDeliveryClass::Control, 5_500, rng_a)
                .0,
            FaultVerdict::DropLoss
        );
    }
}
