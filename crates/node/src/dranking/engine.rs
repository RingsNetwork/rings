//! Sovereign DRanking trust engine supporting local anchor switching/forking, portable receipt
//! replay, and persistent local blocklist revocation (`#1457`).

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use rings_core::dht::Did;
use rings_core::dranking::AdmitOutcome;
use rings_core::dranking::DrankingReceiptError;
use rings_core::dranking::ReceiptWindowPool;
use rings_core::dranking::SignedServiceReceiptV2;
use rings_dranking::aggregate_receipts;
use rings_dranking::blocklisted_self_retaining_step;
use rings_dranking::Anchor;
use rings_dranking::NormalizedMatrix;
use rings_dranking::TrustState;
use rings_dranking::ValidatedReceipt;
use serde::Deserialize;
use serde::Serialize;

use crate::dranking::config::AnchorSpec;
use crate::dranking::config::DrankingRuntimeParams;
use crate::dranking::config::SovereignPolicy;
use crate::dranking::config::ValidatedDrankingConfig;
use crate::dranking::error::DrankingNodeError;

/// Current schema version for [`DrankingSnapshot`] persisted to `KvStorageInterface`.
pub const DRANKING_SNAPSHOT_VERSION: u32 = 1;

/// Portable per-epoch receipt bundle stored in [`DrankingSnapshot`].
///
/// Using an explicit `Vec<ArchivedEpochReceipts>` instead of a `u64`-keyed map guarantees
/// uniform serialization across JSON, YAML, binary codecs, and WASM IndexedDB (`serde-wasm-bindgen`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedEpochReceipts {
    /// Epoch index `k`.
    pub epoch: u64,
    /// Verified signed receipts for `epoch` (including conflict witness pairs).
    pub receipts: Vec<SignedServiceReceiptV2>,
}

/// Unvalidated deserialization wire carrier for [`DrankingSnapshot`].
#[derive(Deserialize)]
struct RawDrankingSnapshot {
    /// Schema version.
    version: u32,
    /// Local node DID.
    self_did: Did,
    /// Active sovereign anchor specification.
    anchor_spec: AnchorSpec,
    /// Persistent local blocklist `sl`.
    blocklist: BTreeSet<Did>,
    /// Most recent applied epoch, if any.
    last_applied_epoch: Option<u64>,
    /// Current unit-mass trust distribution `t_k`.
    trust_state: TrustState<Did>,
    /// Portable archive of verified signed receipts per epoch.
    retained_epochs: Vec<ArchivedEpochReceipts>,
}

/// Versioned, invariant-checked portable snapshot of a node's sovereign DRanking state.
///
/// Invariants enforced on construction and `serde::Deserialize`:
/// - `version == DRANKING_SNAPSHOT_VERSION`.
/// - `retained_epochs` is strictly sorted by unique ascending `epoch`, every entry satisfies
///   `epoch <= last_applied_epoch` (and is empty when `last_applied_epoch == None`), and every
///   receipt has `receipt.claim.epoch == epoch`.
/// - No peer in `blocklist` holds nonzero weight in `trust_state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawDrankingSnapshot")]
pub struct DrankingSnapshot {
    /// Schema version (`DRANKING_SNAPSHOT_VERSION`).
    version: u32,
    /// Local node DID this snapshot belongs to.
    self_did: Did,
    /// Active sovereign anchor specification.
    anchor_spec: AnchorSpec,
    /// Persistent local blocklist `sl`.
    blocklist: BTreeSet<Did>,
    /// Most recent epoch applied to `trust_state`, if any.
    last_applied_epoch: Option<u64>,
    /// Current validated unit-mass trust distribution `t_k`.
    trust_state: TrustState<Did>,
    /// Portable archive of verified signed receipts per epoch in strictly ascending epoch order.
    retained_epochs: Vec<ArchivedEpochReceipts>,
}

impl TryFrom<RawDrankingSnapshot> for DrankingSnapshot {
    type Error = DrankingNodeError;

    fn try_from(raw: RawDrankingSnapshot) -> Result<Self, Self::Error> {
        if raw.version != DRANKING_SNAPSHOT_VERSION {
            return Err(DrankingNodeError::UnsupportedSnapshotVersion {
                expected: DRANKING_SNAPSHOT_VERSION,
                actual: raw.version,
            });
        }
        if raw
            .blocklist
            .iter()
            .any(|peer| raw.trust_state.weight(peer) > 0.0)
        {
            return Err(DrankingNodeError::InvalidSnapshot(
                "blocklisted peer has nonzero trust weight in snapshot",
            ));
        }
        let mut prev_epoch: Option<u64> = None;
        for entry in &raw.retained_epochs {
            if let Some(prev) = prev_epoch {
                if entry.epoch <= prev {
                    return Err(DrankingNodeError::InvalidSnapshot(
                        "retained_epochs must be strictly sorted with unique epoch keys",
                    ));
                }
            }
            prev_epoch = Some(entry.epoch);
            match raw.last_applied_epoch {
                Some(last) if entry.epoch <= last => {}
                Some(_) => {
                    return Err(DrankingNodeError::InvalidSnapshot(
                        "archived epoch exceeds last_applied_epoch",
                    ));
                }
                None => {
                    return Err(DrankingNodeError::InvalidSnapshot(
                        "archived epochs present with last_applied_epoch = None",
                    ));
                }
            }
            if entry.receipts.iter().any(|r| r.claim.epoch != entry.epoch) {
                return Err(DrankingNodeError::InvalidSnapshot(
                    "archived receipt claim.epoch does not match bucket key",
                ));
            }
        }
        Ok(Self {
            version: raw.version,
            self_did: raw.self_did,
            anchor_spec: raw.anchor_spec,
            blocklist: raw.blocklist,
            last_applied_epoch: raw.last_applied_epoch,
            trust_state: raw.trust_state,
            retained_epochs: raw.retained_epochs,
        })
    }
}

impl DrankingSnapshot {
    /// Returns the snapshot schema version.
    pub const fn version(&self) -> u32 {
        self.version
    }

    /// Returns the local node DID this snapshot belongs to.
    pub const fn self_did(&self) -> Did {
        self.self_did
    }

    /// Returns the active anchor specification recorded in this snapshot.
    pub const fn anchor_spec(&self) -> &AnchorSpec {
        &self.anchor_spec
    }

    /// Returns the persisted local blocklist.
    pub const fn blocklist(&self) -> &BTreeSet<Did> {
        &self.blocklist
    }

    /// Returns the last applied epoch index, if any.
    pub const fn last_applied_epoch(&self) -> Option<u64> {
        self.last_applied_epoch
    }

    /// Returns the persisted unit-mass trust state.
    pub const fn trust_state(&self) -> &TrustState<Did> {
        &self.trust_state
    }

    /// Returns the strictly ascending per-epoch receipt archive.
    pub fn retained_epochs(&self) -> &[ArchivedEpochReceipts] {
        &self.retained_epochs
    }
}

/// Stateful sovereign DRanking engine bridging `ReceiptWindowPool` (`rings-core`) with
/// `blocklisted_self_retaining_step` (`rings-dranking`).
///
/// Orthogonal state separation:
/// - `runtime`: immutable algorithm, metering, windowing, and DoS budget parameters.
/// - `policy`: sole mutable owner of the node's local anchor `s` and blocklist `sl`.
/// - `pool`: live P2P ingress, conflict-dedup, and RIBLT reconciliation buffer.
/// - `applied_epochs`: immutable applied epoch log in ascending order for local anchor replay.
#[derive(Debug, Clone)]
pub struct SovereignDrankingEngine {
    /// Local node account DID.
    self_did: Did,
    /// Overlay network identifier enforced on every receipt.
    network_id: u32,
    /// Immutable runtime algorithm, windowing, and DoS budget parameters.
    runtime: DrankingRuntimeParams,
    /// Sole canonical owner of active anchor `s` and persistent local blocklist `sl`.
    policy: SovereignPolicy,
    /// Current unit-mass trust distribution `t_k`.
    trust_state: TrustState<Did>,
    /// Last applied epoch index `k`, enforcing monotonic epoch progression.
    last_applied_epoch: Option<u64>,
    /// Live P2P receipt admission, conflict dedup, and RIBLT reconciliation pool.
    pool: ReceiptWindowPool,
    /// Bounded archive of applied epoch receipts for local anchor switching / replay.
    applied_epochs: BTreeMap<u64, Vec<SignedServiceReceiptV2>>,
}

impl SovereignDrankingEngine {
    /// Constructs a fresh sovereign DRanking engine initialized at `t_0 = s_act`.
    pub fn new(
        self_did: Did,
        network_id: u32,
        config: ValidatedDrankingConfig,
    ) -> Result<Self, DrankingNodeError> {
        let initial_anchor = config.policy.surviving_anchor()?;
        let pool = ReceiptWindowPool::new(
            network_id,
            config.runtime.window_policy,
            config.runtime.budget_policy,
        )?;
        Ok(Self {
            self_did,
            network_id,
            runtime: config.runtime,
            policy: config.policy,
            trust_state: initial_anchor.to_initial_state(),
            last_applied_epoch: None,
            pool,
            applied_epochs: BTreeMap::new(),
        })
    }

    /// Rehydrates an engine from a validated [`DrankingSnapshot`], re-verifying every archived
    /// receipt signature under `network_id` and checking `self_did` and surviving-anchor invariants.
    pub fn from_snapshot(
        self_did: Did,
        network_id: u32,
        runtime: DrankingRuntimeParams,
        snapshot: DrankingSnapshot,
    ) -> Result<Self, DrankingNodeError> {
        if snapshot.self_did != self_did {
            return Err(DrankingNodeError::SnapshotIdentityMismatch);
        }
        let policy = SovereignPolicy::new(self_did, snapshot.anchor_spec, snapshot.blocklist)?;

        let mut verified_archive = BTreeMap::new();
        for ArchivedEpochReceipts { epoch, receipts } in snapshot.retained_epochs {
            for receipt in &receipts {
                let _ = receipt.verify(network_id)?;
            }
            verified_archive.insert(epoch, receipts);
        }
        prune_archive(
            &mut verified_archive,
            runtime.window_policy.max_retained_epochs(),
        );

        let pool =
            ReceiptWindowPool::new(network_id, runtime.window_policy, runtime.budget_policy)?;
        Ok(Self {
            self_did,
            network_id,
            runtime,
            policy,
            trust_state: snapshot.trust_state,
            last_applied_epoch: snapshot.last_applied_epoch,
            pool,
            applied_epochs: verified_archive,
        })
    }

    /// Returns the local node's DID.
    pub const fn self_did(&self) -> Did {
        self.self_did
    }

    /// Returns the immutable runtime parameters.
    pub const fn runtime_params(&self) -> DrankingRuntimeParams {
        self.runtime
    }

    /// Returns the active sovereign policy (`anchor_spec`, `anchor`, `blocklist`).
    pub const fn policy(&self) -> &SovereignPolicy {
        &self.policy
    }

    /// Returns the active declarative anchor specification.
    pub const fn anchor_spec(&self) -> &AnchorSpec {
        self.policy.anchor_spec()
    }

    /// Returns the resolved active anchor `s`.
    pub const fn anchor(&self) -> &Anchor<Did> {
        self.policy.anchor()
    }

    /// Returns the current renormalized surviving anchor `s_act`.
    pub fn surviving_anchor(&self) -> Result<Anchor<Did>, DrankingNodeError> {
        self.policy.surviving_anchor()
    }

    /// Returns the persistent local blocklist `sl`.
    pub const fn blocklist(&self) -> &BTreeSet<Did> {
        self.policy.blocklist()
    }

    /// Returns the current validated unit-mass trust distribution `t_k`.
    pub const fn trust_state(&self) -> &TrustState<Did> {
        &self.trust_state
    }

    /// Returns the last applied epoch index, if any.
    pub const fn last_applied_epoch(&self) -> Option<u64> {
        self.last_applied_epoch
    }

    /// Borrows the underlying P2P receipt pool (for RIBLT reconciliation and queries).
    pub const fn pool(&self) -> &ReceiptWindowPool {
        &self.pool
    }

    /// Admits a signed Relay or Store receipt into the live epoch window pool.
    ///
    /// Rejects receipts targeting an epoch already applied (`<= last_applied_epoch`).
    pub fn admit_receipt(
        &mut self,
        receipt: SignedServiceReceiptV2,
        now_ms: u64,
    ) -> Result<AdmitOutcome, DrankingNodeError> {
        if let Some(last) = self.last_applied_epoch {
            if receipt.claim.epoch <= last {
                return Err(DrankingNodeError::NonMonotonicEpoch {
                    epoch: receipt.claim.epoch,
                    last_applied: last,
                });
            }
        }
        Ok(self.pool.admit(receipt, now_ms)?)
    }

    /// Freezes `epoch`, archives its receipts, and advances trust via
    /// `blocklisted_self_retaining_step`.
    ///
    /// Fails closed if `epoch` is non-monotonic or lies beyond `now_ms + clock_skew_ms`.
    pub fn advance_epoch(
        &mut self,
        epoch: u64,
        now_ms: u64,
    ) -> Result<&TrustState<Did>, DrankingNodeError> {
        if let Some(last) = self.last_applied_epoch {
            if epoch <= last {
                return Err(DrankingNodeError::NonMonotonicEpoch {
                    epoch,
                    last_applied: last,
                });
            }
        }
        let window_policy = self.runtime.window_policy;
        let current_epoch = window_policy.epoch_for_ms(now_ms);
        let max_future_epoch =
            window_policy.epoch_for_ms(now_ms.saturating_add(window_policy.clock_skew_ms()));
        if epoch > max_future_epoch {
            return Err(DrankingNodeError::Receipt(
                DrankingReceiptError::EpochTooFarInFuture {
                    epoch,
                    current_epoch,
                },
            ));
        }

        let matrix =
            self.pool
                .aggregate_epoch(epoch, self.runtime.metering, self.runtime.row_cap_w_max)?;
        let next_state = blocklisted_self_retaining_step(
            self.runtime.params,
            &matrix,
            self.policy.anchor(),
            self.policy.blocklist(),
            &self.trust_state,
        )?;

        self.pool.freeze_epoch(epoch, now_ms);
        let exported = self.pool.export_epoch_receipts(epoch);
        self.applied_epochs.insert(epoch, exported);
        prune_archive(
            &mut self.applied_epochs,
            window_policy.max_retained_epochs(),
        );
        self.trust_state = next_state;
        self.last_applied_epoch = Some(epoch);
        Ok(&self.trust_state)
    }

    /// Swaps the local sovereign anchor `s` without global coordination.
    ///
    /// - Fails closed atomically if `new_spec` is invalid or fully revoked by `blocklist`.
    /// - When `replay == true`, deterministically replays all applied epochs under `new_spec`.
    /// - When `replay == false`, resets trust to the surviving anchor `s_act`.
    pub fn switch_anchor(
        &mut self,
        new_spec: AnchorSpec,
        replay: bool,
    ) -> Result<&TrustState<Did>, DrankingNodeError> {
        let next_policy = self.policy.with_anchor(self.self_did, new_spec)?;
        let next_state = if replay {
            replay_trust_state(
                self.network_id,
                self.runtime,
                &next_policy,
                &self.applied_epochs,
            )?
        } else {
            next_policy.surviving_anchor()?.to_initial_state()
        };

        self.policy = next_policy;
        self.trust_state = next_state;
        Ok(&self.trust_state)
    }

    /// Adds `peer` to the local blocklist `sl` and immediately zeroes its trust mass while
    /// renormalizing surviving anchors `s_act`.
    ///
    /// Idempotent when `peer` is already blocklisted (does not apply an extra damping step).
    /// Fails closed atomically with [`DrankingNodeError::AllAnchorsRevoked`] if blocking `peer`
    /// would revoke the last surviving anchor peer.
    pub fn block_peer(&mut self, peer: Did) -> Result<&TrustState<Did>, DrankingNodeError> {
        if self.policy.blocklist().contains(&peer) {
            return Ok(&self.trust_state);
        }
        let next_policy = self.policy.with_blocked_peer(peer)?;
        let revoked_state = blocklisted_self_retaining_step(
            self.runtime.params,
            &NormalizedMatrix::empty(),
            next_policy.anchor(),
            next_policy.blocklist(),
            &self.trust_state,
        )?;
        self.policy = next_policy;
        self.trust_state = revoked_state;
        Ok(&self.trust_state)
    }

    /// Removes `peer` from the local blocklist `sl`, returning whether it was previously blocked.
    pub fn unblock_peer(&mut self, peer: &Did) -> bool {
        self.policy.unblock_peer(peer)
    }

    /// Exports a validated portable [`DrankingSnapshot`] for persistence across native and WASM.
    pub fn snapshot(&self) -> DrankingSnapshot {
        DrankingSnapshot {
            version: DRANKING_SNAPSHOT_VERSION,
            self_did: self.self_did,
            anchor_spec: self.policy.anchor_spec().clone(),
            blocklist: self.policy.blocklist().clone(),
            last_applied_epoch: self.last_applied_epoch,
            trust_state: self.trust_state.clone(),
            retained_epochs: self
                .applied_epochs
                .iter()
                .map(|(&epoch, receipts)| ArchivedEpochReceipts {
                    epoch,
                    receipts: receipts.clone(),
                })
                .collect(),
        }
    }
}

/// Retains at most `max_epochs` newest epoch entries in `archive`.
fn prune_archive(archive: &mut BTreeMap<u64, Vec<SignedServiceReceiptV2>>, max_epochs: usize) {
    while archive.len() > max_epochs {
        if let Some(&oldest) = archive.keys().next() {
            archive.remove(&oldest);
        } else {
            break;
        }
    }
}

/// Deterministically replays `applied_epochs` in ascending order under `policy`.
fn replay_trust_state(
    network_id: u32,
    runtime: DrankingRuntimeParams,
    policy: &SovereignPolicy,
    applied_epochs: &BTreeMap<u64, Vec<SignedServiceReceiptV2>>,
) -> Result<TrustState<Did>, DrankingNodeError> {
    let mut state = policy.surviving_anchor()?.to_initial_state();
    for receipts in applied_epochs.values() {
        let mut validated: Vec<ValidatedReceipt<Did>> = Vec::with_capacity(receipts.len());
        for receipt in receipts {
            validated.push(receipt.verify(network_id)?.to_dranking_receipt());
        }
        let matrix = aggregate_receipts(&validated, runtime.metering, runtime.row_cap_w_max)?;
        state = blocklisted_self_retaining_step(
            runtime.params,
            &matrix,
            policy.anchor(),
            policy.blocklist(),
            &state,
        )?;
    }
    Ok(state)
}
