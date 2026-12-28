//! Sovereign DRanking trust engine supporting local anchor switching/forking, portable receipt
//! replay, and persistent local blocklist revocation (`#1457`).

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use rings_core::dht::Did;
use rings_core::dranking::AdmitOutcome;
use rings_core::dranking::ReceiptWindowPool;
use rings_core::dranking::SignedServiceReceiptV2;
use rings_dranking::aggregate_receipts;
use rings_dranking::blocklisted_self_retaining_step;
use rings_dranking::Anchor;
use rings_dranking::NormalizedMatrix;
use rings_dranking::ServiceMetering;
use rings_dranking::TrustParams;
use rings_dranking::TrustState;
use rings_dranking::ValidatedReceipt;
use serde::Deserialize;
use serde::Serialize;

use crate::dranking::config::has_surviving_anchor;
use crate::dranking::config::surviving_anchor;
use crate::dranking::config::AnchorSpec;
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

/// Versioned portable snapshot of a node's sovereign DRanking state and receipt archive.
///
/// Persisting the raw dual-signed `retained_epochs` receipts alongside `anchor_spec` and
/// `blocklist` allows a node to switch or fork anchors locally and deterministically replay
/// trust without any global coordination.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DrankingSnapshot {
    /// Schema version (`DRANKING_SNAPSHOT_VERSION`).
    pub version: u32,
    /// Local node DID this snapshot belongs to.
    pub self_did: Did,
    /// Active sovereign anchor specification.
    pub anchor_spec: AnchorSpec,
    /// Persistent local blocklist `sl`.
    pub blocklist: BTreeSet<Did>,
    /// Most recent epoch applied to `trust_state`, if any.
    pub last_applied_epoch: Option<u64>,
    /// Current validated unit-mass trust distribution `t_k`.
    pub trust_state: TrustState<Did>,
    /// Portable archive of verified signed receipts per epoch in strictly ascending epoch order.
    pub retained_epochs: Vec<ArchivedEpochReceipts>,
}

/// Stateful sovereign DRanking engine bridging `ReceiptWindowPool` (`rings-core`) with
/// `blocklisted_self_retaining_step` (`rings-dranking`).
#[derive(Debug, Clone)]
pub struct SovereignDrankingEngine {
    /// Local node account DID.
    self_did: Did,
    /// Overlay network identifier enforced on every receipt.
    network_id: u32,
    /// Active validated parameters (`alpha`, `gamma`, metering, `w_max`, policies).
    config: ValidatedDrankingConfig,
    /// Active declarative anchor specification.
    anchor_spec: AnchorSpec,
    /// Resolved active anchor distribution `s`.
    anchor: Anchor<Did>,
    /// Persistent local blocklist `sl`.
    blocklist: BTreeSet<Did>,
    /// Current unit-mass trust distribution `t_k`.
    trust_state: TrustState<Did>,
    /// Last applied epoch index `k`, enforcing monotonic epoch progression.
    last_applied_epoch: Option<u64>,
    /// Live P2P receipt admission, conflict dedup, and RIBLT reconciliation pool.
    pool: ReceiptWindowPool,
    /// Bounded archive of applied epoch receipts for local anchor switching / replay.
    archived_epochs: BTreeMap<u64, Vec<SignedServiceReceiptV2>>,
}

impl SovereignDrankingEngine {
    /// Constructs a fresh sovereign DRanking engine initialized at `t_0 = s_act`.
    pub fn new(
        self_did: Did,
        network_id: u32,
        config: ValidatedDrankingConfig,
    ) -> Result<Self, DrankingNodeError> {
        let initial_anchor = surviving_anchor(&config.anchor, &config.blocklist)?;
        let pool = ReceiptWindowPool::new(network_id, config.window_policy, config.budget_policy)?;
        let anchor_spec = config.anchor_spec.clone();
        let anchor = config.anchor.clone();
        let blocklist = config.blocklist.clone();
        Ok(Self {
            self_did,
            network_id,
            config,
            anchor_spec,
            anchor,
            blocklist,
            trust_state: initial_anchor.to_initial_state(),
            last_applied_epoch: None,
            pool,
            archived_epochs: BTreeMap::new(),
        })
    }

    /// Rehydrates an engine from a persisted [`DrankingSnapshot`], re-verifying every archived
    /// receipt and anchor/blocklist invariant before accepting the snapshot.
    pub fn from_snapshot(
        self_did: Did,
        network_id: u32,
        config: ValidatedDrankingConfig,
        snapshot: DrankingSnapshot,
    ) -> Result<Self, DrankingNodeError> {
        if snapshot.version != DRANKING_SNAPSHOT_VERSION {
            return Err(DrankingNodeError::UnsupportedSnapshotVersion {
                expected: DRANKING_SNAPSHOT_VERSION,
                actual: snapshot.version,
            });
        }
        if snapshot.self_did != self_did {
            return Err(DrankingNodeError::SnapshotIdentityMismatch);
        }
        let anchor = snapshot.anchor_spec.resolve(self_did)?;
        if !has_surviving_anchor(&anchor, &snapshot.blocklist) {
            return Err(DrankingNodeError::AllAnchorsRevoked);
        }

        // Verify that no blocklisted peer carries nonzero trust mass in the persisted state.
        if snapshot
            .blocklist
            .iter()
            .any(|peer| snapshot.trust_state.weight(peer) > 0.0)
        {
            return Err(DrankingNodeError::InvalidSnapshot(
                "blocklisted peer has nonzero trust weight in snapshot",
            ));
        }

        // Re-verify archived receipts, strictly ascending epoch order, and epoch-key binding so a
        // tampered snapshot cannot inject forged, duplicate, or misfiled receipts.
        let mut verified_archive = BTreeMap::new();
        let mut prev_epoch: Option<u64> = None;
        for ArchivedEpochReceipts { epoch, receipts } in snapshot.retained_epochs {
            if let Some(prev) = prev_epoch {
                if epoch <= prev {
                    return Err(DrankingNodeError::InvalidSnapshot(
                        "retained_epochs must be strictly sorted with unique epoch keys",
                    ));
                }
            }
            prev_epoch = Some(epoch);
            if let Some(last) = snapshot.last_applied_epoch {
                if epoch > last {
                    return Err(DrankingNodeError::InvalidSnapshot(
                        "archived epoch exceeds last_applied_epoch",
                    ));
                }
            } else {
                return Err(DrankingNodeError::InvalidSnapshot(
                    "archived epochs present with last_applied_epoch = None",
                ));
            }
            for receipt in &receipts {
                if receipt.claim.epoch != epoch {
                    return Err(DrankingNodeError::InvalidSnapshot(
                        "archived receipt claim.epoch does not match bucket key",
                    ));
                }
                let _ = receipt.verify(network_id)?;
            }
            verified_archive.insert(epoch, receipts);
        }
        prune_archive(
            &mut verified_archive,
            config.window_policy.max_retained_epochs(),
        );

        let pool = ReceiptWindowPool::new(network_id, config.window_policy, config.budget_policy)?;
        Ok(Self {
            self_did,
            network_id,
            config,
            anchor_spec: snapshot.anchor_spec,
            anchor,
            blocklist: snapshot.blocklist,
            trust_state: snapshot.trust_state,
            last_applied_epoch: snapshot.last_applied_epoch,
            pool,
            archived_epochs: verified_archive,
        })
    }

    /// Returns the local node's DID.
    pub const fn self_did(&self) -> Did {
        self.self_did
    }

    /// Returns the active declarative anchor specification.
    pub const fn anchor_spec(&self) -> &AnchorSpec {
        &self.anchor_spec
    }

    /// Returns the resolved active anchor `s`.
    pub const fn anchor(&self) -> &Anchor<Did> {
        &self.anchor
    }

    /// Returns the current renormalized surviving anchor `s_act`.
    pub fn surviving_anchor(&self) -> Result<Anchor<Did>, DrankingNodeError> {
        surviving_anchor(&self.anchor, &self.blocklist)
    }

    /// Returns the persistent local blocklist `sl`.
    pub const fn blocklist(&self) -> &BTreeSet<Did> {
        &self.blocklist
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
    /// Fails closed if `epoch` is non-monotonic or if `blocklist` revokes every anchor peer.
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
        if !has_surviving_anchor(&self.anchor, &self.blocklist) {
            return Err(DrankingNodeError::AllAnchorsRevoked);
        }

        let matrix =
            self.pool
                .aggregate_epoch(epoch, self.config.metering, self.config.row_cap_w_max)?;
        let next_state = blocklisted_self_retaining_step(
            self.config.params,
            &matrix,
            &self.anchor,
            &self.blocklist,
            &self.trust_state,
        )?;

        self.pool.freeze_epoch(epoch, now_ms);
        let exported = self.pool.export_epoch_receipts(epoch);
        self.archived_epochs.insert(epoch, exported);
        prune_archive(
            &mut self.archived_epochs,
            self.config.window_policy.max_retained_epochs(),
        );
        self.trust_state = next_state;
        self.last_applied_epoch = Some(epoch);
        Ok(&self.trust_state)
    }

    /// Swaps the local sovereign anchor `s` without global coordination.
    ///
    /// - Fails closed atomically if `new_spec` is invalid or fully revoked by `blocklist`.
    /// - When `replay == true`, deterministically replays all archived epochs under `new_spec`.
    /// - When `replay == false`, resets trust to the surviving anchor `s_act`.
    pub fn switch_anchor(
        &mut self,
        new_spec: AnchorSpec,
        replay: bool,
    ) -> Result<&TrustState<Did>, DrankingNodeError> {
        let new_anchor = new_spec.resolve(self.self_did)?;
        let new_initial = surviving_anchor(&new_anchor, &self.blocklist)?;

        let next_state = if replay {
            replay_trust_state(
                self.network_id,
                self.config.params,
                self.config.metering,
                self.config.row_cap_w_max,
                &new_anchor,
                &self.blocklist,
                &self.archived_epochs,
            )?
        } else {
            new_initial.to_initial_state()
        };

        self.anchor_spec = new_spec;
        self.anchor = new_anchor;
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
        if self.blocklist.contains(&peer) {
            return Ok(&self.trust_state);
        }
        let mut candidate_blocklist = self.blocklist.clone();
        candidate_blocklist.insert(peer);
        if !has_surviving_anchor(&self.anchor, &candidate_blocklist) {
            return Err(DrankingNodeError::AllAnchorsRevoked);
        }

        // Immediately enforce revocation on the current trust state via an empty-matrix step so
        // `trust_state.weight(&peer) == 0.0` holds right away while preserving unit mass.
        let revoked_state = blocklisted_self_retaining_step(
            self.config.params,
            &NormalizedMatrix::empty(),
            &self.anchor,
            &candidate_blocklist,
            &self.trust_state,
        )?;
        self.blocklist = candidate_blocklist;
        self.trust_state = revoked_state;
        Ok(&self.trust_state)
    }

    /// Removes `peer` from the local blocklist `sl`, returning whether it was previously blocked.
    pub fn unblock_peer(&mut self, peer: &Did) -> bool {
        self.blocklist.remove(peer)
    }

    /// Exports a portable [`DrankingSnapshot`] for persistence across native and WASM backends.
    pub fn snapshot(&self) -> DrankingSnapshot {
        DrankingSnapshot {
            version: DRANKING_SNAPSHOT_VERSION,
            self_did: self.self_did,
            anchor_spec: self.anchor_spec.clone(),
            blocklist: self.blocklist.clone(),
            last_applied_epoch: self.last_applied_epoch,
            trust_state: self.trust_state.clone(),
            retained_epochs: self
                .archived_epochs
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

/// Deterministically replays `archived_epochs` in ascending order under `(anchor, blocklist)`.
fn replay_trust_state(
    network_id: u32,
    params: TrustParams,
    metering: ServiceMetering,
    w_max: f64,
    anchor: &Anchor<Did>,
    blocklist: &BTreeSet<Did>,
    archived_epochs: &BTreeMap<u64, Vec<SignedServiceReceiptV2>>,
) -> Result<TrustState<Did>, DrankingNodeError> {
    let init_anchor = surviving_anchor(anchor, blocklist)?;
    let mut state = init_anchor.to_initial_state();
    for receipts in archived_epochs.values() {
        let mut validated: Vec<ValidatedReceipt<Did>> = Vec::with_capacity(receipts.len());
        for receipt in receipts {
            validated.push(receipt.verify(network_id)?.to_dranking_receipt());
        }
        let matrix = aggregate_receipts(&validated, metering, w_max)?;
        state = blocklisted_self_retaining_step(params, &matrix, anchor, blocklist, &state)?;
    }
    Ok(state)
}
