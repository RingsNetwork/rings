//! Deterministic receipt aggregation and Law 1 row sub-stochastic normalization.
//!
//! Only resource-backed `Relay` and `Store` service kinds are representable here,
//! enforcing `mu_probe = 0` at the type level. Two distinct valid receipts sharing
//! the same `(beneficiary, epoch, nonce)` freshness key trigger deterministic
//! fail-closed rejection of that key so aggregation over a fixed window is
//! independent of arrival order.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::DrankingError;

/// Resource-backed service kinds admitted into the propagated DRanking receipt graph.
///
/// Liveness probes (`rings-service-receipt-v1`) are intentionally absent so they
/// remain strictly local (`mu_probe = 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ServiceKind {
    /// Bandwidth-backed message or stream relay service.
    Relay,
    /// Persistence-backed DHT or chunk storage service.
    Store,
}

/// Published per-service metering weights (`mu_relay`, `mu_store`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ServiceMetering {
    relay_weight: f64,
    store_weight: f64,
}

impl ServiceMetering {
    /// Creates validated metering weights; both weights must be finite and non-negative.
    pub fn new(relay_weight: f64, store_weight: f64) -> Result<Self, DrankingError> {
        if !relay_weight.is_finite() || relay_weight < 0.0 {
            return Err(DrankingError::InvalidMeteringWeight(relay_weight));
        }
        if !store_weight.is_finite() || store_weight < 0.0 {
            return Err(DrankingError::InvalidMeteringWeight(store_weight));
        }
        Ok(Self {
            relay_weight,
            store_weight,
        })
    }

    /// Returns the weight `mu_srv` for a given service kind.
    pub fn weight(self, kind: ServiceKind) -> f64 {
        match kind {
            ServiceKind::Relay => self.relay_weight,
            ServiceKind::Store => self.store_weight,
        }
    }
}

/// Freshness key `(beneficiary, epoch, nonce)` scoping replay and conflict checks.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FreshnessKey<Id> {
    /// Signer / served beneficiary account identifier.
    pub beneficiary: Id,
    /// Epoch index to which the receipt is bound.
    pub epoch: u64,
    /// Per-`(beneficiary, epoch)` nonce.
    pub nonce: u64,
}

/// An upstream-verified service receipt ready for deterministic aggregation.
///
/// Cryptographic signature verification occurs upstream before constructing this type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValidatedReceipt<Id> {
    /// Freshness key `(beneficiary, epoch, nonce)`.
    pub key: FreshnessKey<Id>,
    /// Service provider account identifier (`a`).
    pub provider: Id,
    /// Resource-backed service kind (`Relay` or `Store`).
    pub kind: ServiceKind,
    /// Verified service units performed.
    pub units: f64,
    /// Canonical cryptographic digest of the receipt payload for duplicate/conflict detection.
    pub digest: [u8; 32],
}

/// Row sub-stochastic normalized receipt matrix `C_k` (Law 1).
///
/// Invariant: for every row `b`, all entries `C[b, a]` are finite and `>= 0.0`,
/// and `sum_a C[b, a] <= 1.0`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormalizedMatrix<Id: Ord> {
    rows: BTreeMap<Id, BTreeMap<Id, f64>>,
}

impl<Id: Ord> Default for NormalizedMatrix<Id> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<Id: Ord> NormalizedMatrix<Id> {
    /// Returns the empty all-zero receipt matrix (`C_k = 0`).
    pub fn empty() -> Self {
        Self {
            rows: BTreeMap::new(),
        }
    }

    /// Returns an iterator over `(beneficiary, row_map)` pairs.
    pub fn rows(&self) -> impl Iterator<Item = (&Id, &BTreeMap<Id, f64>)> {
        self.rows.iter()
    }

    /// Looks up normalized weight `C_k[beneficiary, provider]` (0.0 if absent).
    pub fn get(&self, beneficiary: &Id, provider: &Id) -> f64 {
        self.rows
            .get(beneficiary)
            .and_then(|row| row.get(provider))
            .copied()
            .unwrap_or(0.0)
    }

    /// Returns the row sum `sum_a C_k[beneficiary, a]` (guaranteed in `[0.0, 1.0]`).
    pub fn row_sum(&self, beneficiary: &Id) -> f64 {
        self.rows
            .get(beneficiary)
            .map(|row| row.values().sum())
            .unwrap_or(0.0)
    }

    /// Collects all distinct node identifiers appearing as row or column indices.
    pub fn support(&self) -> impl Iterator<Item = &Id> {
        self.rows
            .keys()
            .chain(self.rows.values().flat_map(|row| row.keys()))
    }
}

/// Outcome of deduplicating receipts by freshness key `(beneficiary, epoch, nonce)`.
enum KeyEntry<'a, Id> {
    Unique(&'a ValidatedReceipt<Id>),
    Conflicted,
}

/// Resolves exact duplicates and fail-closed conflicts for every freshness key.
///
/// Invariant: because any key with two distinct digests transitions permanently to
/// `Conflicted`, the surviving set of unique receipts is invariant to input ordering.
fn deduplicate_fail_closed<'a, Id: Ord + Clone>(
    receipts: &'a [ValidatedReceipt<Id>],
) -> Result<Vec<&'a ValidatedReceipt<Id>>, DrankingError> {
    let mut by_key: BTreeMap<&FreshnessKey<Id>, KeyEntry<'a, Id>> = BTreeMap::new();
    for receipt in receipts {
        if !receipt.units.is_finite() || receipt.units < 0.0 {
            return Err(DrankingError::InvalidReceiptUnits(receipt.units));
        }
        match by_key.get_mut(&receipt.key) {
            None => {
                by_key.insert(&receipt.key, KeyEntry::Unique(receipt));
            }
            Some(entry) => match entry {
                // Exact duplicate digest is idempotent; any differing digest poisons the key.
                KeyEntry::Unique(existing) if existing.digest == receipt.digest => {}
                KeyEntry::Unique(_) => {
                    *entry = KeyEntry::Conflicted;
                }
                KeyEntry::Conflicted => {}
            },
        }
    }
    let surviving = by_key
        .into_values()
        .filter_map(|entry| match entry {
            KeyEntry::Unique(r) => Some(r),
            KeyEntry::Conflicted => None,
        })
        .collect();
    Ok(surviving)
}

/// Deterministically aggregates validated receipts into a Law 1 row sub-stochastic matrix `C_k`.
///
/// Applies `C_k[b, a] = W_k[b, a] / max(w_max, sum_{a'} W_k[b, a'])`.
/// Conflicting receipts sharing `(beneficiary, epoch, nonce)` with distinct digests are
/// rejected fail-closed so output is independent of arrival order.
pub fn aggregate_receipts<Id: Ord + Clone>(
    receipts: &[ValidatedReceipt<Id>],
    metering: ServiceMetering,
    w_max: f64,
) -> Result<NormalizedMatrix<Id>, DrankingError> {
    if !w_max.is_finite() || w_max <= 0.0 {
        return Err(DrankingError::InvalidRowCap(w_max));
    }

    let unique = deduplicate_fail_closed(receipts)?;
    let mut raw: BTreeMap<Id, BTreeMap<Id, f64>> = BTreeMap::new();
    for receipt in unique {
        let val = metering.weight(receipt.kind) * receipt.units;
        if val > 0.0 {
            let row = raw.entry(receipt.key.beneficiary.clone()).or_default();
            let cell = row.entry(receipt.provider.clone()).or_insert(0.0);
            *cell += val;
        }
    }

    let mut normalized: BTreeMap<Id, BTreeMap<Id, f64>> = BTreeMap::new();
    for (beneficiary, row) in raw {
        let row_sum: f64 = row.values().sum();
        let denom = w_max.max(row_sum);
        if denom > 0.0 {
            let norm_row: BTreeMap<Id, f64> = row
                .into_iter()
                .map(|(provider, w)| (provider, w / denom))
                .collect();
            normalized.insert(beneficiary, norm_row);
        }
    }

    Ok(NormalizedMatrix { rows: normalized })
}
