//! Finite-instance Stateright model verifying DRanking safety invariants
//! across bounded epoch transitions, receipt patterns, and local blocklists.
//!
//! Errors during state transitions are recorded explicitly via `errored: true`
//! rather than returning `None` (which Stateright treats as a no-op), and
//! reachability of `max_epochs` is asserted via `Property::sometimes`.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::hash::Hash;
use std::hash::Hasher;

use stateright::Checker;
use stateright::Model;
use stateright::Property;

use crate::aggregate_receipts;
use crate::blocklisted_self_retaining_step;
use crate::self_retaining_step;
use crate::Anchor;
use crate::FreshnessKey;
use crate::NormalizedMatrix;
use crate::ServiceKind;
use crate::ServiceMetering;
use crate::TrustParams;
use crate::TrustState;
use crate::ValidatedReceipt;

/// Discrete 3-node model state: peer 0 = honest anchor, peer 1 = honest peer, peer 2 = adversary.
#[derive(Clone, Debug)]
struct DrankingModelState {
    epoch: u8,
    weights_bits: (u64, u64, u64),
    blocklist: BTreeSet<u8>,
    max_attack_flow_bits: u64,
    /// Tracks whether the most recent transition satisfied the per-step Sybil recursion.
    step_sybil_ok: bool,
    /// Set to `true` if any transition returned `Err(...)` (never silently swallowed).
    errored: bool,
}

impl PartialEq for DrankingModelState {
    fn eq(&self, other: &Self) -> bool {
        self.epoch == other.epoch
            && self.weights_bits == other.weights_bits
            && self.blocklist == other.blocklist
            && self.max_attack_flow_bits == other.max_attack_flow_bits
            && self.step_sybil_ok == other.step_sybil_ok
            && self.errored == other.errored
    }
}

impl Eq for DrankingModelState {}

impl Hash for DrankingModelState {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.epoch.hash(state);
        self.weights_bits.hash(state);
        self.blocklist.hash(state);
        self.max_attack_flow_bits.hash(state);
        self.step_sybil_ok.hash(state);
        self.errored.hash(state);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Action {
    /// Empty epoch (`C_k = 0`).
    EmptyEpoch,
    /// Honest service exchange with small leakage (0.05) to adversary 2.
    HonestTrafficWithLeakage,
    /// Revoke adversary 2 in the local blocklist.
    BlocklistAdversary,
}

struct DrankingModel {
    max_epochs: u8,
    params: TrustParams,
    anchor: Anchor<u8>,
    mat_leak: NormalizedMatrix<u8>,
}

impl DrankingModelState {
    fn to_trust_state(&self) -> Result<TrustState<u8>, crate::DrankingError> {
        let mut map = BTreeMap::new();
        for (idx, bits) in [
            self.weights_bits.0,
            self.weights_bits.1,
            self.weights_bits.2,
        ]
        .into_iter()
        .enumerate()
        {
            let w = f64::from_bits(bits);
            if w > 0.0 {
                map.insert(idx as u8, w);
            }
        }
        TrustState::new(map)
    }

    fn from_trust_state(
        epoch: u8,
        ts: &TrustState<u8>,
        blocklist: BTreeSet<u8>,
        max_attack_flow: f64,
        step_sybil_ok: bool,
    ) -> Self {
        Self {
            epoch,
            weights_bits: (
                ts.weight(&0).to_bits(),
                ts.weight(&1).to_bits(),
                ts.weight(&2).to_bits(),
            ),
            blocklist,
            max_attack_flow_bits: max_attack_flow.to_bits(),
            step_sybil_ok,
            errored: false,
        }
    }

    fn with_error(&self) -> Self {
        let mut s = self.clone();
        s.errored = true;
        s
    }
}

impl Model for DrankingModel {
    type State = DrankingModelState;
    type Action = Action;

    fn init_states(&self) -> Vec<Self::State> {
        let init = self.anchor.to_initial_state();
        vec![DrankingModelState::from_trust_state(
            0,
            &init,
            BTreeSet::new(),
            0.0,
            true,
        )]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.errored || state.epoch >= self.max_epochs {
            return;
        }
        actions.push(Action::EmptyEpoch);
        actions.push(Action::HonestTrafficWithLeakage);
        if !state.blocklist.contains(&2) {
            actions.push(Action::BlocklistAdversary);
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let Ok(current) = state.to_trust_state() else {
            return Some(state.with_error());
        };
        let mut bl = state.blocklist.clone();
        let mat = match action {
            Action::EmptyEpoch => NormalizedMatrix::empty(),
            Action::HonestTrafficWithLeakage => self.mat_leak.clone(),
            Action::BlocklistAdversary => {
                bl.insert(2);
                self.mat_leak.clone()
            }
        };

        let g_k = mat.get(&0, &2) * current.weight(&0) + mat.get(&1, &2) * current.weight(&1);
        let max_g = f64::from_bits(state.max_attack_flow_bits).max(g_k);

        let step_res = if bl.is_empty() {
            self_retaining_step(self.params, &mat, &self.anchor, &current)
        } else {
            blocklisted_self_retaining_step(self.params, &mat, &self.anchor, &bl, &current)
        };
        let Ok(next) = step_res else {
            return Some(state.with_error());
        };

        // Check per-step Sybil recursion: T_{k+1}(A) <= rho * T_k(A) + (1 - gamma) * alpha * g_k.
        let rho = self.params.contraction_rate();
        let rhs =
            rho * current.weight(&2) + (1.0 - self.params.gamma()) * self.params.alpha() * g_k;
        let step_sybil_ok = next.weight(&2) <= rhs + 1e-12;

        Some(DrankingModelState::from_trust_state(
            state.epoch + 1,
            &next,
            bl,
            max_g,
            step_sybil_ok,
        ))
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always(
                "no transition errors",
                |_model, state: &DrankingModelState| !state.errored,
            ),
            Property::sometimes(
                "reaches max epoch without halting",
                |model: &DrankingModel, state: &DrankingModelState| {
                    !state.errored && state.epoch == model.max_epochs
                },
            ),
            Property::always(
                "unit mass and non-negativity",
                |_model, state: &DrankingModelState| {
                    let w0 = f64::from_bits(state.weights_bits.0);
                    let w1 = f64::from_bits(state.weights_bits.1);
                    let w2 = f64::from_bits(state.weights_bits.2);
                    w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0 && ((w0 + w1 + w2) - 1.0).abs() < 1e-9
                },
            ),
            Property::always(
                "blocklisted peer has zero weight",
                |_model, state: &DrankingModelState| {
                    !state.blocklist.contains(&2) || f64::from_bits(state.weights_bits.2) == 0.0
                },
            ),
            Property::always(
                "per-step sybil recursion holds",
                |_model, state: &DrankingModelState| state.step_sybil_ok,
            ),
            Property::always(
                "conditional fractional sybil bound",
                |model: &DrankingModel, state: &DrankingModelState| {
                    let alpha = model.params.alpha();
                    let adv = f64::from_bits(state.weights_bits.2);
                    let max_g = f64::from_bits(state.max_attack_flow_bits);
                    adv <= (alpha * max_g / (1.0 - alpha)) + 1e-9
                },
            ),
        ]
    }
}

#[test]
fn stateright_finite_instance_invariants_hold() -> Result<(), crate::DrankingError> {
    let params = TrustParams::new(0.85, 0.70)?;
    let anchor = Anchor::subjective(0u8);
    let metering = ServiceMetering::new(1.0, 1.0)?;
    let mat_leak = aggregate_receipts(
        &[
            ValidatedReceipt {
                key: FreshnessKey {
                    beneficiary: 0,
                    epoch: 1,
                    nonce: 1,
                },
                provider: 1,
                kind: ServiceKind::Relay,
                units: 0.95,
                digest: [1; 32],
            },
            ValidatedReceipt {
                key: FreshnessKey {
                    beneficiary: 0,
                    epoch: 1,
                    nonce: 2,
                },
                provider: 2,
                kind: ServiceKind::Store,
                units: 0.05,
                digest: [2; 32],
            },
            ValidatedReceipt {
                key: FreshnessKey {
                    beneficiary: 1,
                    epoch: 1,
                    nonce: 1,
                },
                provider: 0,
                kind: ServiceKind::Relay,
                units: 1.0,
                digest: [3; 32],
            },
            ValidatedReceipt {
                key: FreshnessKey {
                    beneficiary: 2,
                    epoch: 1,
                    nonce: 1,
                },
                provider: 2,
                kind: ServiceKind::Relay,
                units: 1.0,
                digest: [4; 32],
            },
        ],
        metering,
        1.0,
    )?;

    let model = DrankingModel {
        max_epochs: 5,
        params,
        anchor,
        mat_leak,
    };
    model.checker().spawn_bfs().join().assert_properties();
    Ok(())
}
