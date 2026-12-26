//! Finite-instance Stateright model verifying DRanking safety invariants
//! across bounded epoch transitions, receipt patterns, and local blocklists.

use std::collections::BTreeSet;
use std::hash::{Hash, Hasher};

use stateright::{Checker, Model, Property};

use crate::{
    aggregate_receipts, blocklisted_self_retaining_step, self_retaining_step, Anchor, FreshnessKey,
    NormalizedMatrix, ServiceKind, ServiceMetering, TrustParams, TrustState, ValidatedReceipt,
};

/// Discrete 3-node model state: peer 0 = honest anchor, peer 1 = honest peer, peer 2 = adversary.
#[derive(Clone, Debug)]
struct DrankingModelState {
    epoch: u8,
    /// Quantized bit representation of weights for exact hashing/equality in Stateright.
    weights_bits: (u64, u64, u64),
    blocklist: BTreeSet<u8>,
    max_attack_flow_bits: u64,
}

impl PartialEq for DrankingModelState {
    fn eq(&self, other: &Self) -> bool {
        self.epoch == other.epoch
            && self.weights_bits == other.weights_bits
            && self.blocklist == other.blocklist
            && self.max_attack_flow_bits == other.max_attack_flow_bits
    }
}

impl Eq for DrankingModelState {}

impl Hash for DrankingModelState {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.epoch.hash(state);
        self.weights_bits.hash(state);
        self.blocklist.hash(state);
        self.max_attack_flow_bits.hash(state);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Action {
    /// Empty epoch (C_k = 0).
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
    fn to_trust_state(&self) -> Option<TrustState<u8>> {
        let mut map = std::collections::BTreeMap::new();
        for (idx, bits) in [self.weights_bits.0, self.weights_bits.1, self.weights_bits.2]
            .into_iter()
            .enumerate()
        {
            let w = f64::from_bits(bits);
            if w > 0.0 {
                map.insert(idx as u8, w);
            }
        }
        TrustState::new(map).ok()
    }

    fn from_trust_state(
        epoch: u8,
        ts: &TrustState<u8>,
        blocklist: BTreeSet<u8>,
        max_attack_flow: f64,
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
        }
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
        )]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.epoch >= self.max_epochs {
            return;
        }
        actions.push(Action::EmptyEpoch);
        actions.push(Action::HonestTrafficWithLeakage);
        if !state.blocklist.contains(&2) {
            actions.push(Action::BlocklistAdversary);
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let current = state.to_trust_state()?;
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

        let next = if bl.is_empty() {
            self_retaining_step(self.params, &mat, &self.anchor, &current).ok()?
        } else {
            blocklisted_self_retaining_step(self.params, &mat, &self.anchor, &bl, &current).ok()?
        };

        Some(DrankingModelState::from_trust_state(
            state.epoch + 1,
            &next,
            bl,
            max_g,
        ))
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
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
