//! Local epoch windowing, fail-closed conflict dedup, DoS budgets, and RIBLT sync (`#1456`).
//!
//! Receipts are admitted into per-epoch buckets bounded by local wall-clock epoch windows,
//! late-arrival grace periods, and per-signer/global verification and storage caps. Two distinct
//! cryptographically valid receipts sharing the same freshness key `(beneficiary, epoch, nonce)`
//! permanently poison that key to `Conflicted` while retaining both signed witnesses so RIBLT
//! reconciliation propagates conflict proofs across peers.
//!
//! # Order-Independence Scope
//!
//! For any receipt multiset processed within the configured per-epoch verification and storage
//! budgets, surviving receipts, conflict sets, RIBLT fingerprints, and aggregated matrices are
//! strictly independent of arrival order. Once a DoS budget saturates, admission fails closed at
//! the cap boundary.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use rings_dranking::aggregate_receipts;
use rings_dranking::FreshnessKey;
use rings_dranking::NormalizedMatrix;
use rings_dranking::ServiceMetering;
use rings_dranking::ValidatedReceipt;
use serde::Deserialize;
use serde::Serialize;

use crate::algebra::riblt::ReconcileItem;
use crate::algebra::riblt::SetFingerprint;
use crate::dht::Did;
use crate::dranking::error::DrankingReceiptError;
use crate::dranking::profile::ServiceReceiptClaimV2;
use crate::dranking::profile::SignedServiceReceiptV2;

/// Unvalidated deserialization helper for [`EpochWindowPolicy`].
#[derive(Deserialize)]
struct RawEpochWindowPolicy {
    /// Duration of one local DRanking epoch in milliseconds.
    epoch_duration_ms: u64,
    /// Grace period after an epoch ends during which late receipts are still admitted.
    grace_window_ms: u64,
    /// Allowed attestation timestamp skew relative to epoch boundaries in milliseconds.
    clock_skew_ms: u64,
    /// Maximum number of recent epochs retained in memory.
    max_retained_epochs: usize,
}

/// Validated local epoch windowing and clock-skew policy for DRanking receipt admission.
///
/// Invariants: `epoch_duration_ms > 0` and `max_retained_epochs >= 1` (enforced on construction
/// and `serde::Deserialize`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawEpochWindowPolicy")]
pub struct EpochWindowPolicy {
    /// Duration of one local DRanking epoch in milliseconds (always `> 0`).
    epoch_duration_ms: u64,
    /// Grace period after an epoch ends during which late receipts are still admitted.
    grace_window_ms: u64,
    /// Allowed attestation timestamp skew relative to epoch boundaries in milliseconds.
    clock_skew_ms: u64,
    /// Maximum number of recent epochs retained in memory (always `>= 1`).
    max_retained_epochs: usize,
}

impl TryFrom<RawEpochWindowPolicy> for EpochWindowPolicy {
    type Error = DrankingReceiptError;

    fn try_from(raw: RawEpochWindowPolicy) -> Result<Self, Self::Error> {
        Self::new(
            raw.epoch_duration_ms,
            raw.grace_window_ms,
            raw.clock_skew_ms,
            raw.max_retained_epochs,
        )
    }
}

impl EpochWindowPolicy {
    /// Constructs a validated epoch window policy.
    pub const fn new(
        epoch_duration_ms: u64,
        grace_window_ms: u64,
        clock_skew_ms: u64,
        max_retained_epochs: usize,
    ) -> Result<Self, DrankingReceiptError> {
        if epoch_duration_ms == 0 {
            return Err(DrankingReceiptError::InvalidPolicy(
                "epoch_duration_ms must be greater than zero",
            ));
        }
        if max_retained_epochs == 0 {
            return Err(DrankingReceiptError::InvalidPolicy(
                "max_retained_epochs must be at least 1",
            ));
        }
        Ok(Self {
            epoch_duration_ms,
            grace_window_ms,
            clock_skew_ms,
            max_retained_epochs,
        })
    }

    /// Returns the duration of one epoch in milliseconds (`> 0`).
    pub const fn epoch_duration_ms(self) -> u64 {
        self.epoch_duration_ms
    }

    /// Returns the late-arrival grace window in milliseconds.
    pub const fn grace_window_ms(self) -> u64 {
        self.grace_window_ms
    }

    /// Returns the allowed attestation clock skew in milliseconds.
    pub const fn clock_skew_ms(self) -> u64 {
        self.clock_skew_ms
    }

    /// Returns the maximum number of retained epochs (`>= 1`).
    pub const fn max_retained_epochs(self) -> usize {
        self.max_retained_epochs
    }

    /// Returns the local epoch index containing `ts_ms`.
    pub const fn epoch_for_ms(self, ts_ms: u64) -> u64 {
        ts_ms / self.epoch_duration_ms
    }

    /// Returns the inclusive `(start_ms, end_ms)` boundaries of `epoch`, or `None` if `epoch`
    /// starts past `u64::MAX`.
    ///
    /// Uses `u128` intermediate arithmetic so the final representable epoch near `u64::MAX`
    /// never saturates incorrectly.
    pub const fn epoch_bounds_ms(self, epoch: u64) -> Option<(u64, u64)> {
        let start = (epoch as u128) * (self.epoch_duration_ms as u128);
        if start > u64::MAX as u128 {
            return None;
        }
        let end_excl = start + (self.epoch_duration_ms as u128);
        let end_incl = end_excl - 1;
        let clamped_end = if end_incl > u64::MAX as u128 {
            u64::MAX
        } else {
            end_incl as u64
        };
        Some((start as u64, clamped_end))
    }

    /// Returns the inclusive attestation timestamp window `(min_ts_ms, max_ts_ms)` for `epoch`.
    pub const fn allowed_attestation_window_ms(self, epoch: u64) -> Option<(u64, u64)> {
        let start = (epoch as u128) * (self.epoch_duration_ms as u128);
        if start > u64::MAX as u128 {
            return None;
        }
        let end_incl = start + (self.epoch_duration_ms as u128) - 1;
        let min_ts = start.saturating_sub(self.clock_skew_ms as u128);
        let max_ts = end_incl + (self.clock_skew_ms as u128);
        let clamped_max = if max_ts > u64::MAX as u128 {
            u64::MAX
        } else {
            max_ts as u64
        };
        Some((min_ts as u64, clamped_max))
    }

    /// Returns whether `epoch` has passed its late-arrival grace window at `now_ms`.
    ///
    /// Uses `u128` arithmetic so the final epoch near `u64::MAX` never expires prematurely.
    pub const fn is_epoch_expired(self, epoch: u64, now_ms: u64) -> bool {
        let start = (epoch as u128) * (self.epoch_duration_ms as u128);
        if start > u64::MAX as u128 {
            return false;
        }
        let freeze_at = start + (self.epoch_duration_ms as u128) + (self.grace_window_ms as u128);
        (now_ms as u128) >= freeze_at
    }
}

impl Default for EpochWindowPolicy {
    fn default() -> Self {
        Self {
            // 1 hour epoch, 5 minute grace window, 1 minute clock skew, 24 retained epochs.
            epoch_duration_ms: 3_600_000,
            grace_window_ms: 300_000,
            clock_skew_ms: 60_000,
            max_retained_epochs: 24,
        }
    }
}

/// Unvalidated deserialization helper for [`ReceiptBudgetPolicy`].
#[derive(Deserialize)]
struct RawReceiptBudgetPolicy {
    /// Maximum dual-signed receipt verifications permitted per epoch (each checks up to 2 signatures).
    max_verifications_per_epoch: usize,
    /// Maximum distinct freshness keys retained per beneficiary signer per epoch.
    max_receipts_per_signer_per_epoch: usize,
    /// Maximum total freshness keys retained across all signers per epoch.
    max_total_receipts_per_epoch: usize,
}

/// Validated per-epoch DoS resource budgets for receipt verification and storage.
///
/// Invariants: all three limits are strictly greater than zero (enforced on construction and
/// `serde::Deserialize`). Each receipt verification performs up to two delegated signature
/// checks (provider and beneficiary).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawReceiptBudgetPolicy")]
pub struct ReceiptBudgetPolicy {
    /// Maximum dual-signed receipt verifications permitted per epoch (`> 0`, up to 2 signatures each).
    max_verifications_per_epoch: usize,
    /// Maximum distinct freshness keys retained per beneficiary signer per epoch (`> 0`).
    max_receipts_per_signer_per_epoch: usize,
    /// Maximum total freshness keys retained across all signers per epoch (`> 0`).
    max_total_receipts_per_epoch: usize,
}

impl TryFrom<RawReceiptBudgetPolicy> for ReceiptBudgetPolicy {
    type Error = DrankingReceiptError;

    fn try_from(raw: RawReceiptBudgetPolicy) -> Result<Self, Self::Error> {
        Self::new(
            raw.max_verifications_per_epoch,
            raw.max_receipts_per_signer_per_epoch,
            raw.max_total_receipts_per_epoch,
        )
    }
}

impl ReceiptBudgetPolicy {
    /// Constructs a validated budget policy.
    pub const fn new(
        max_verifications_per_epoch: usize,
        max_receipts_per_signer_per_epoch: usize,
        max_total_receipts_per_epoch: usize,
    ) -> Result<Self, DrankingReceiptError> {
        if max_verifications_per_epoch == 0 {
            return Err(DrankingReceiptError::InvalidPolicy(
                "max_verifications_per_epoch must be greater than zero",
            ));
        }
        if max_receipts_per_signer_per_epoch == 0 {
            return Err(DrankingReceiptError::InvalidPolicy(
                "max_receipts_per_signer_per_epoch must be greater than zero",
            ));
        }
        if max_total_receipts_per_epoch == 0 {
            return Err(DrankingReceiptError::InvalidPolicy(
                "max_total_receipts_per_epoch must be greater than zero",
            ));
        }
        Ok(Self {
            max_verifications_per_epoch,
            max_receipts_per_signer_per_epoch,
            max_total_receipts_per_epoch,
        })
    }

    /// Returns the maximum cryptographic verifications per epoch.
    pub const fn max_verifications_per_epoch(self) -> usize {
        self.max_verifications_per_epoch
    }

    /// Returns the maximum freshness keys per signer per epoch.
    pub const fn max_receipts_per_signer_per_epoch(self) -> usize {
        self.max_receipts_per_signer_per_epoch
    }

    /// Returns the maximum total freshness keys per epoch.
    pub const fn max_total_receipts_per_epoch(self) -> usize {
        self.max_total_receipts_per_epoch
    }
}

impl Default for ReceiptBudgetPolicy {
    fn default() -> Self {
        Self {
            max_verifications_per_epoch: 8_192,
            max_receipts_per_signer_per_epoch: 256,
            max_total_receipts_per_epoch: 4_096,
        }
    }
}

/// Outcome of admitting a signed service receipt into a [`ReceiptWindowPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmitOutcome {
    /// New cryptographically valid receipt admitted under its freshness key.
    Admitted,
    /// Exact duplicate of an already-admitted receipt (idempotent, no extra budget used).
    Duplicate,
    /// Two distinct valid receipts shared `(beneficiary, epoch, nonce)`; key is permanently poisoned.
    Conflicted,
}

/// Internal per-key deduplication state inside one epoch bucket.
#[derive(Debug, Clone, PartialEq)]
enum BucketEntry {
    /// Single verified receipt with its precomputed canonical digest and pure DRanking form.
    Unique {
        /// Original dual-signed wire receipt (for gossip/RIBLT serving and replay).
        signed: Box<SignedServiceReceiptV2>,
        /// Pure `rings-dranking` validated receipt ready for aggregation.
        validated: ValidatedReceipt<Did>,
    },
    /// Permanently poisoned key retaining the two lexicographically smallest verified claim
    /// digests (`first_digest < second_digest`) across all arrivals so even 3+-way conflicts
    /// converge to identical canonical RIBLT witnesses regardless of arrival order.
    Conflicted {
        /// Lexicographically smallest verified receipt for this freshness key.
        first: Box<SignedServiceReceiptV2>,
        /// Precomputed canonical digest of `first`.
        first_digest: [u8; 32],
        /// Second-smallest verified receipt for this freshness key.
        second: Box<SignedServiceReceiptV2>,
        /// Precomputed canonical digest of `second` (`first_digest < second_digest`).
        second_digest: [u8; 32],
    },
}

/// Per-epoch receipt storage, conflict index, and budget accounting.
#[derive(Debug, Default, Clone)]
struct EpochBucket {
    /// Whether this epoch has frozen and refuses any further admissions.
    frozen: bool,
    /// Number of tracked freshness keys (both unique and conflicted) per beneficiary.
    per_signer_keys: BTreeMap<Did, usize>,
    /// Deduplication map keyed by `(beneficiary, epoch, nonce)`.
    entries: BTreeMap<FreshnessKey<Did>, BucketEntry>,
    /// Secondary index mapping canonical claim digest -> freshness key for `O(log N)` RIBLT fetch.
    /// Indexes both unique receipts and both witnesses of every `Conflicted` key.
    by_digest: BTreeMap<[u8; 32], FreshnessKey<Did>>,
}

impl EpochBucket {
    /// Counts surviving non-conflicted receipts in this bucket.
    fn unique_len(&self) -> usize {
        self.entries
            .values()
            .filter(|e| matches!(e, BucketEntry::Unique { .. }))
            .count()
    }

    /// Counts permanently poisoned conflict keys in this bucket.
    fn conflicted_len(&self) -> usize {
        self.entries
            .values()
            .filter(|e| matches!(e, BucketEntry::Conflicted { .. }))
            .count()
    }
}

/// Maps a verified claim to its deterministic [`ReconcileItem`] for RIBLT set reconciliation.
///
/// Reuses `rings-core`'s 160-bit `key` / `entry_did` / 256-bit `digest` carrier by binding
/// `key = beneficiary`, `entry_did = provider`, and `digest = claim.canonical_digest()`.
pub fn receipt_reconcile_item(claim: &ServiceReceiptClaimV2) -> ReconcileItem {
    ReconcileItem::new(claim.beneficiary, claim.provider, claim.canonical_digest())
}

/// Pure, zero-IO receipt admission pool with local epoch windowing, fail-closed conflict dedup,
/// DoS resource budgets, and RIBLT set reconciliation support.
#[derive(Debug, Clone)]
pub struct ReceiptWindowPool {
    /// Overlay network identifier enforced on every admitted receipt.
    network_id: u32,
    /// Local epoch boundary, grace window, and clock-skew policy.
    window_policy: EpochWindowPolicy,
    /// Per-epoch verification and storage budget policy.
    budget_policy: ReceiptBudgetPolicy,
    /// Monotonic high-water mark of observed local wall-clock time so clock rollback never reopens
    /// an already-expired epoch.
    max_observed_now_ms: u64,
    /// Monotonic lower bound of admissible epochs; any epoch `< min_open_epoch` has been pruned
    /// and is permanently closed so pruning never reopens poisoned or frozen epochs.
    min_open_epoch: u64,
    /// Retained epoch buckets keyed by epoch index `k`.
    buckets: BTreeMap<u64, EpochBucket>,
    /// Per-epoch receipt verification counters kept separate from `buckets` so failed
    /// verifications consume CPU budget without allocating buckets or evicting valid epochs.
    verifications_used: BTreeMap<u64, usize>,
}

impl ReceiptWindowPool {
    /// Creates an empty receipt pool for `network_id` under validated policies.
    pub fn new(
        network_id: u32,
        window_policy: EpochWindowPolicy,
        budget_policy: ReceiptBudgetPolicy,
    ) -> Result<Self, DrankingReceiptError> {
        Ok(Self {
            network_id,
            window_policy,
            budget_policy,
            max_observed_now_ms: 0,
            min_open_epoch: 0,
            buckets: BTreeMap::new(),
            verifications_used: BTreeMap::new(),
        })
    }

    /// Returns the configured overlay `network_id`.
    pub const fn network_id(&self) -> u32 {
        self.network_id
    }

    /// Returns the configured epoch window policy.
    pub const fn window_policy(&self) -> EpochWindowPolicy {
        self.window_policy
    }

    /// Returns the configured resource budget policy.
    pub const fn budget_policy(&self) -> ReceiptBudgetPolicy {
        self.budget_policy
    }

    /// Advances the monotonic high-water clock and returns the effective timestamp.
    fn advance_clock(&mut self, now_ms: u64) -> u64 {
        if now_ms > self.max_observed_now_ms {
            self.max_observed_now_ms = now_ms;
        }
        self.max_observed_now_ms
    }

    /// Freezes all retained epochs whose grace window has elapsed by `now_ms`, returning their IDs.
    pub fn freeze_expired_epochs(&mut self, now_ms: u64) -> Vec<u64> {
        let effective_now = self.advance_clock(now_ms);
        let mut newly_frozen = Vec::new();
        for (&epoch, bucket) in &mut self.buckets {
            if !bucket.frozen && self.window_policy.is_epoch_expired(epoch, effective_now) {
                bucket.frozen = true;
                newly_frozen.push(epoch);
            }
        }
        newly_frozen
    }

    /// Prunes epoch buckets older than `max_retained_epochs` relative to `anchor_epoch` and
    /// advances `min_open_epoch` so pruned epochs can never be reopened.
    fn prune_with_anchor(&mut self, anchor_epoch: u64) -> usize {
        let retain_span = (self.window_policy.max_retained_epochs as u64).saturating_sub(1);
        let min_retained = anchor_epoch.saturating_sub(retain_span);
        if min_retained > self.min_open_epoch {
            self.min_open_epoch = min_retained;
        }
        let before = self.buckets.len();
        let min_open = self.min_open_epoch;
        self.buckets.retain(|&epoch, _| epoch >= min_open);
        self.verifications_used
            .retain(|&epoch, _| epoch >= min_open);
        before.saturating_sub(self.buckets.len())
    }

    /// Explicitly freezes an active or retained `epoch` so no further late arrivals can mutate it.
    ///
    /// Ignores epochs already permanently closed (`< min_open_epoch`) and avoids allocating
    /// unbounded empty buckets for arbitrary out-of-window future epochs.
    pub fn freeze_epoch(&mut self, epoch: u64, now_ms: u64) {
        let effective_now = self.advance_clock(now_ms);
        if epoch < self.min_open_epoch {
            return;
        }
        // Always freeze an already-retained bucket even if the caller's clock rolled back.
        if let Some(bucket) = self.buckets.get_mut(&epoch) {
            bucket.frozen = true;
            return;
        }
        // Apply the live `now_ms + clock_skew_ms` future-epoch gate only before allocating a new
        // bucket so clock rollback cannot allocate a future bucket and evict a retained epoch.
        let max_future_epoch = self
            .window_policy
            .epoch_for_ms(now_ms.saturating_add(self.window_policy.clock_skew_ms));
        if epoch > max_future_epoch {
            return;
        }
        let anchor = self.window_policy.epoch_for_ms(effective_now).max(epoch);
        self.prune_with_anchor(anchor);
        if epoch >= self.min_open_epoch {
            self.buckets.entry(epoch).or_default().frozen = true;
        }
    }

    /// Returns whether `epoch` is frozen locally (pruned, explicitly frozen, or grace-expired).
    pub fn is_epoch_frozen(&self, epoch: u64, now_ms: u64) -> bool {
        let effective_now = self.max_observed_now_ms.max(now_ms);
        epoch < self.min_open_epoch
            || self.buckets.get(&epoch).is_some_and(|b| b.frozen)
            || self.window_policy.is_epoch_expired(epoch, effective_now)
    }

    /// Prunes epoch buckets older than `max_retained_epochs` and advances `min_open_epoch` so
    /// pruned epochs can never be reopened (even if their grace window had not yet elapsed).
    pub fn prune_old_epochs(&mut self, now_ms: u64) -> usize {
        let effective_now = self.advance_clock(now_ms);
        let current_epoch = self.window_policy.epoch_for_ms(effective_now);
        let highest_bucket = self.buckets.keys().next_back().copied().unwrap_or(0);
        self.prune_with_anchor(current_epoch.max(highest_bucket))
    }

    /// Verifies and admits a signed receipt at local wall-clock time `now_ms`.
    /// Validates epoch window, future skew, freeze state, overlay ID, and attestation timestamps.
    ///
    /// Returns `(effective_now, current_epoch, win_start, win_end)` on success.
    fn validate_admit_bounds(
        &mut self,
        receipt: &SignedServiceReceiptV2,
        now_ms: u64,
    ) -> Result<(u64, u64, u64, u64), DrankingReceiptError> {
        let effective_now = self.advance_clock(now_ms);
        let epoch = receipt.claim.epoch;
        let current_epoch = self.window_policy.epoch_for_ms(effective_now);
        // Use caller-supplied live `now_ms` for the future-epoch gate so a clock rollback cannot
        // admit epochs beyond `now_ms + clock_skew_ms`.
        let max_future_epoch = self
            .window_policy
            .epoch_for_ms(now_ms.saturating_add(self.window_policy.clock_skew_ms));

        if epoch > max_future_epoch {
            return Err(DrankingReceiptError::EpochTooFarInFuture {
                epoch,
                current_epoch,
            });
        }
        let Some((win_start, raw_win_end)) =
            self.window_policy.allowed_attestation_window_ms(epoch)
        else {
            return Err(DrankingReceiptError::EpochTooFarInFuture {
                epoch,
                current_epoch,
            });
        };
        if self.is_epoch_frozen(epoch, effective_now) {
            if let Some(bucket) = self.buckets.get_mut(&epoch) {
                bucket.frozen = true;
            }
            return Err(DrankingReceiptError::EpochClosed {
                epoch,
                current_epoch,
            });
        }

        // Enforce both epoch-boundary skew and caller-supplied live future-clock skew.
        let win_end = raw_win_end.min(now_ms.saturating_add(self.window_policy.clock_skew_ms));
        if receipt.claim.network_id != self.network_id {
            return Err(DrankingReceiptError::NetworkMismatch {
                expected: self.network_id,
                actual: receipt.claim.network_id,
            });
        }
        receipt.claim.validate_invariants()?;
        for ts_ms in [
            receipt.provider_attestation.ts_ms,
            receipt.beneficiary_attestation.ts_ms,
        ] {
            if ts_ms < win_start || ts_ms > win_end {
                return Err(DrankingReceiptError::AttestationTimestampOutOfWindow {
                    ts_ms,
                    window_start_ms: win_start,
                    window_end_ms: win_end,
                });
            }
        }
        Ok((effective_now, current_epoch, win_start, win_end))
    }

    /// Checks fast-path conflict/duplicate hits and per-signer/global storage caps without
    /// allocating a new bucket or pruning older epochs prior to signature verification.
    fn check_fast_path_and_storage_caps(
        &self,
        epoch: u64,
        key: &FreshnessKey<Did>,
        signer: Did,
        receipt: &SignedServiceReceiptV2,
        incoming_digest: [u8; 32],
    ) -> Result<Option<AdmitOutcome>, DrankingReceiptError> {
        let Some(bucket) = self.buckets.get(&epoch) else {
            return Ok(None);
        };
        let is_existing_key = match bucket.entries.get(key) {
            Some(BucketEntry::Conflicted {
                first_digest,
                second_digest,
                ..
            }) if incoming_digest == *first_digest
                || incoming_digest == *second_digest
                || incoming_digest > *second_digest =>
            {
                return Ok(Some(AdmitOutcome::Conflicted));
            }
            Some(BucketEntry::Conflicted { .. }) => true,
            Some(BucketEntry::Unique { signed, .. }) if **signed == *receipt => {
                return Ok(Some(AdmitOutcome::Duplicate));
            }
            Some(BucketEntry::Unique { .. }) => true,
            None => false,
        };

        // Storage caps apply only to brand-new keys; conflict proofs against an existing key
        // remain admissible so an equivocating signer cannot fill its quota to hide conflicts.
        if !is_existing_key {
            let signer_count = bucket.per_signer_keys.get(&signer).copied().unwrap_or(0);
            if signer_count >= self.budget_policy.max_receipts_per_signer_per_epoch {
                return Err(DrankingReceiptError::PerSignerBudgetExceeded {
                    signer,
                    limit: self.budget_policy.max_receipts_per_signer_per_epoch,
                });
            }
            if bucket.entries.len() >= self.budget_policy.max_total_receipts_per_epoch {
                return Err(DrankingReceiptError::GlobalBudgetExceeded {
                    limit: self.budget_policy.max_total_receipts_per_epoch,
                });
            }
        }
        Ok(None)
    }

    /// Expires stale verification counters and charges one dual-signed receipt verification unit.
    fn charge_verification_budget(
        &mut self,
        epoch: u64,
        effective_now: u64,
    ) -> Result<(), DrankingReceiptError> {
        let min_open = self.min_open_epoch;
        let window_policy = self.window_policy;
        self.verifications_used
            .retain(|&ep, _| ep >= min_open && !window_policy.is_epoch_expired(ep, effective_now));

        let used = self.verifications_used.entry(epoch).or_insert(0);
        if *used >= self.budget_policy.max_verifications_per_epoch {
            return Err(DrankingReceiptError::VerificationBudgetExceeded {
                limit: self.budget_policy.max_verifications_per_epoch,
            });
        }
        *used += 1;
        Ok(())
    }

    /// Inserts an already-verified receipt into `bucket`, transitioning `Unique` -> `Conflicted`
    /// and canonicalizing 3+-way conflicts to the two lexicographically smallest verified digests.
    fn insert_verified_into_bucket(
        bucket: &mut EpochBucket,
        key: FreshnessKey<Did>,
        signer: Did,
        receipt: SignedServiceReceiptV2,
        validated: ValidatedReceipt<Did>,
        digest: [u8; 32],
    ) -> AdmitOutcome {
        match bucket.entries.remove(&key) {
            None => {
                bucket.by_digest.insert(digest, key.clone());
                *bucket.per_signer_keys.entry(signer).or_insert(0) += 1;
                bucket.entries.insert(key, BucketEntry::Unique {
                    signed: Box::new(receipt),
                    validated,
                });
                AdmitOutcome::Admitted
            }
            Some(BucketEntry::Unique {
                signed: existing_signed,
                validated: existing_validated,
            }) if existing_validated.digest == digest => {
                bucket.entries.insert(key, BucketEntry::Unique {
                    signed: existing_signed,
                    validated: existing_validated,
                });
                AdmitOutcome::Duplicate
            }
            Some(BucketEntry::Unique {
                signed: existing_signed,
                validated: existing_validated,
            }) => {
                bucket.by_digest.insert(digest, key.clone());
                let incoming_signed = Box::new(receipt);
                let (first, first_digest, second, second_digest) =
                    if existing_validated.digest < digest {
                        (
                            existing_signed,
                            existing_validated.digest,
                            incoming_signed,
                            digest,
                        )
                    } else {
                        (
                            incoming_signed,
                            digest,
                            existing_signed,
                            existing_validated.digest,
                        )
                    };
                bucket.entries.insert(key, BucketEntry::Conflicted {
                    first,
                    first_digest,
                    second,
                    second_digest,
                });
                AdmitOutcome::Conflicted
            }
            Some(BucketEntry::Conflicted {
                first,
                first_digest,
                second,
                second_digest,
            }) => {
                if digest < second_digest && digest != first_digest {
                    bucket.by_digest.remove(&second_digest);
                    bucket.by_digest.insert(digest, key.clone());
                    let incoming_signed = Box::new(receipt);
                    let (new_first, new_first_digest, new_second, new_second_digest) =
                        if digest < first_digest {
                            (incoming_signed, digest, first, first_digest)
                        } else {
                            (first, first_digest, incoming_signed, digest)
                        };
                    bucket.entries.insert(key, BucketEntry::Conflicted {
                        first: new_first,
                        first_digest: new_first_digest,
                        second: new_second,
                        second_digest: new_second_digest,
                    });
                } else {
                    bucket.entries.insert(key, BucketEntry::Conflicted {
                        first,
                        first_digest,
                        second,
                        second_digest,
                    });
                }
                AdmitOutcome::Conflicted
            }
        }
    }

    /// Verifies and admits a signed receipt at local wall-clock time `now_ms`.
    ///
    /// Order of checks is designed for DoS resistance:
    /// 1. Advance monotonic clock and enforce epoch-window, future-skew, and freeze bounds.
    /// 2. Cheap structural, overlay, and attestation timestamp checks (including `<= now + skew`).
    /// 3. Fast-path for already-poisoned keys and exact wire-identical duplicates.
    /// 4. Per-signer and global storage caps (allowing conflict proofs against existing keys).
    /// 5. Per-epoch receipt verification CPU budget check and dual-signature verification.
    /// 6. Post-verification retention pruning and deterministic fail-closed dedup transition.
    pub fn admit(
        &mut self,
        receipt: SignedServiceReceiptV2,
        now_ms: u64,
    ) -> Result<AdmitOutcome, DrankingReceiptError> {
        let (effective_now, current_epoch, win_start, win_end) =
            self.validate_admit_bounds(&receipt, now_ms)?;
        let epoch = receipt.claim.epoch;
        let key = receipt.claim.freshness_key();
        let signer = key.beneficiary;
        let incoming_digest = receipt.claim.canonical_digest();

        if let Some(outcome) =
            self.check_fast_path_and_storage_caps(epoch, &key, signer, &receipt, incoming_digest)?
        {
            return Ok(outcome);
        }

        self.charge_verification_budget(epoch, effective_now)?;
        let verified = receipt.verify_in_window(self.network_id, win_start, win_end)?;
        let validated = verified.to_dranking_receipt();
        let digest = verified.digest();

        // Only after verification succeeds, enforce `max_retained_epochs` before allocating a new
        // epoch bucket so forged future-epoch receipts can never evict valid retained epochs.
        if !self.buckets.contains_key(&epoch) {
            let highest_bucket = self.buckets.keys().next_back().copied().unwrap_or(0);
            self.prune_with_anchor(current_epoch.max(highest_bucket).max(epoch));
            if epoch < self.min_open_epoch {
                return Err(DrankingReceiptError::EpochClosed {
                    epoch,
                    current_epoch,
                });
            }
        }

        let bucket = self.buckets.entry(epoch).or_default();
        Ok(Self::insert_verified_into_bucket(
            bucket, key, signer, receipt, validated, digest,
        ))
    }

    /// Returns the number of surviving (non-conflicted) receipts in `epoch`.
    pub fn unique_count(&self, epoch: u64) -> usize {
        self.buckets.get(&epoch).map_or(0, EpochBucket::unique_len)
    }

    /// Returns the number of permanently poisoned conflict keys in `epoch`.
    pub fn conflicted_count(&self, epoch: u64) -> usize {
        self.buckets
            .get(&epoch)
            .map_or(0, EpochBucket::conflicted_len)
    }

    /// Returns the number of retained epoch buckets currently held in memory.
    pub fn retained_epoch_count(&self) -> usize {
        self.buckets.len()
    }

    /// Returns the canonical RIBLT [`ReconcileItem`] set for `epoch`, including both surviving
    /// receipts and both signed witnesses of every conflicted key so conflicts converge across peers.
    pub fn epoch_reconcile_items(&self, epoch: u64) -> BTreeSet<ReconcileItem> {
        let Some(bucket) = self.buckets.get(&epoch) else {
            return BTreeSet::new();
        };
        let mut items = BTreeSet::new();
        for entry in bucket.entries.values() {
            match entry {
                BucketEntry::Unique { signed, .. } => {
                    items.insert(receipt_reconcile_item(&signed.claim));
                }
                BucketEntry::Conflicted { first, second, .. } => {
                    items.insert(receipt_reconcile_item(&first.claim));
                    items.insert(receipt_reconcile_item(&second.claim));
                }
            }
        }
        items
    }

    /// Computes the collision-resistant 256-bit RIBLT [`SetFingerprint`] for `epoch`.
    pub fn epoch_fingerprint(&self, epoch: u64) -> SetFingerprint {
        let items = self.epoch_reconcile_items(epoch);
        SetFingerprint::of_items(items.iter().copied())
    }

    /// Looks up a signed receipt (surviving or conflict witness) in `epoch` by canonical claim
    /// `digest` in `O(log N)` time.
    pub fn receipt_by_digest(
        &self,
        epoch: u64,
        digest: &[u8; 32],
    ) -> Option<&SignedServiceReceiptV2> {
        let bucket = self.buckets.get(&epoch)?;
        let key = bucket.by_digest.get(digest)?;
        match bucket.entries.get(key) {
            Some(BucketEntry::Unique { signed, .. }) => Some(signed.as_ref()),
            Some(BucketEntry::Conflicted {
                first,
                first_digest,
                second,
                second_digest,
            }) => {
                if *first_digest == *digest {
                    Some(first.as_ref())
                } else if *second_digest == *digest {
                    Some(second.as_ref())
                } else {
                    None
                }
            }
            None => None,
        }
    }

    /// Exports all signed receipts for `epoch` (including conflict witness pairs so local replay
    /// and persistence preserve every conflict proof).
    pub fn export_epoch_receipts(&self, epoch: u64) -> Vec<SignedServiceReceiptV2> {
        let Some(bucket) = self.buckets.get(&epoch) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in bucket.entries.values() {
            match entry {
                BucketEntry::Unique { signed, .. } => out.push((**signed).clone()),
                BucketEntry::Conflicted { first, second, .. } => {
                    out.push((**first).clone());
                    out.push((**second).clone());
                }
            }
        }
        out
    }

    /// Deterministically aggregates all surviving (non-conflicted) receipts in `epoch` into a
    /// Law 1 [`NormalizedMatrix`] via `rings_dranking::aggregate_receipts`.
    ///
    /// Always validates `w_max` even when `epoch` has no retained bucket.
    pub fn aggregate_epoch(
        &self,
        epoch: u64,
        metering: ServiceMetering,
        w_max: f64,
    ) -> Result<NormalizedMatrix<Did>, DrankingReceiptError> {
        let validated: Vec<ValidatedReceipt<Did>> = match self.buckets.get(&epoch) {
            None => Vec::new(),
            Some(bucket) => bucket
                .entries
                .values()
                .filter_map(|entry| match entry {
                    BucketEntry::Unique { validated, .. } => Some(validated.clone()),
                    BucketEntry::Conflicted { .. } => None,
                })
                .collect(),
        };
        Ok(aggregate_receipts(&validated, metering, w_max)?)
    }
}
