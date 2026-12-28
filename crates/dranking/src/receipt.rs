//! Deterministic receipt aggregation and Law 1 row sub-stochastic normalization.
//!
//! Only resource-backed `Relay` and `Store` service kinds are representable here,
//! enforcing `mu_probe = 0` at the type level. Two distinct valid receipts sharing
//! the same `(beneficiary, epoch, nonce)` freshness key trigger deterministic
//! fail-closed rejection of that key so aggregation over a fixed window is
//! independent of arrival order.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::Deserialize;
use serde::Serialize;

use crate::algebra::neumaier_sum;
use crate::algebra::NeumaierAcc;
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

#[derive(Deserialize)]
struct RawServiceMetering {
    relay_weight: f64,
    store_weight: f64,
}

/// Published per-service metering weights (`mu_relay`, `mu_store`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawServiceMetering")]
pub struct ServiceMetering {
    relay_weight: f64,
    store_weight: f64,
}

impl TryFrom<RawServiceMetering> for ServiceMetering {
    type Error = DrankingError;

    fn try_from(raw: RawServiceMetering) -> Result<Self, Self::Error> {
        Self::new(raw.relay_weight, raw.store_weight)
    }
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
/// Cryptographic signature verification and canonical digest binding over all
/// payload fields (`key`, `provider`, `kind`, `units`) occur upstream before
/// constructing this type.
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

#[derive(Deserialize)]
struct RawNormalizedMatrix<Id: Ord> {
    rows: BTreeMap<Id, BTreeMap<Id, f64>>,
}

/// Row sub-stochastic normalized receipt matrix `C_k` (Law 1).
///
/// Invariant: for every row `b`, all entries `C[b, a]` are finite and `>= 0.0`,
/// and `sum_a C[b, a] <= 1.0`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    try_from = "RawNormalizedMatrix<Id>",
    bound(deserialize = "Id: Ord + Deserialize<'de>")
)]
pub struct NormalizedMatrix<Id: Ord> {
    rows: BTreeMap<Id, BTreeMap<Id, f64>>,
}

/// Maximum ULP-scale deserialization drift above `1.0` accepted for a normalized row
/// before defensive rescaling to strict `sum <= 1.0` (handles default `serde_json`
/// decimal parsing without `float_roundtrip`, e.g. `[1/13, 12/13]`).
const ROW_SUM_DESER_TOLERANCE: f64 = 1e-12;

/// Scales down and steps entries by 1 ULP if needed so the compensated row sum
/// satisfies `neumaier_sum(row) <= 1.0` strictly.
fn enforce_row_sum_at_most_one<Id: Ord>(row: &mut BTreeMap<Id, f64>) {
    let norm_sum = neumaier_sum(row.values().copied());
    if norm_sum > 1.0 {
        for v in row.values_mut() {
            *v /= norm_sum;
        }
        // Step each positive entry down by 1 ULP until strict `neumaier_sum <= 1.0` holds.
        while neumaier_sum(row.values().copied()) > 1.0 {
            for v in row.values_mut() {
                if *v > 0.0 {
                    *v = f64::from_bits(v.to_bits().saturating_sub(1));
                }
            }
        }
        row.retain(|_, v| *v > 0.0);
    }
}

impl<Id: Ord> TryFrom<RawNormalizedMatrix<Id>> for NormalizedMatrix<Id> {
    type Error = DrankingError;

    fn try_from(raw: RawNormalizedMatrix<Id>) -> Result<Self, Self::Error> {
        let mut validated = BTreeMap::new();
        for (beneficiary, row) in raw.rows {
            let mut clean_row = BTreeMap::new();
            let mut raw_sum = 0.0;
            for (provider, w) in row {
                if !w.is_finite() || w < 0.0 {
                    return Err(DrankingError::InvalidWeight(w));
                }
                if w > 0.0 {
                    raw_sum += w;
                    if !raw_sum.is_finite() {
                        return Err(DrankingError::WeightOverflow);
                    }
                    clean_row.insert(provider, w);
                }
            }
            let sum = neumaier_sum(clean_row.values().copied());
            if sum > 1.0 + ROW_SUM_DESER_TOLERANCE {
                return Err(DrankingError::InvalidMatrixRowSum(sum));
            }
            enforce_row_sum_at_most_one(&mut clean_row);
            if !clean_row.is_empty() {
                validated.insert(beneficiary, clean_row);
            }
        }
        Ok(Self { rows: validated })
    }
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

    /// Looks up the sparse row for `beneficiary` in `O(log N)` time.
    pub fn row(&self, beneficiary: &Id) -> Option<&BTreeMap<Id, f64>> {
        self.rows.get(beneficiary)
    }

    /// Looks up normalized weight `C_k[beneficiary, provider]` (`0.0` if absent).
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
            .map(|row| neumaier_sum(row.values().copied()))
            .unwrap_or(0.0)
    }

    /// Collects the deduplicated set of node identifiers appearing as row or column indices.
    pub fn support(&self) -> BTreeSet<&Id> {
        let mut set: BTreeSet<&Id> = self.rows.keys().collect();
        for row in self.rows.values() {
            set.extend(row.keys());
        }
        set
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

/// Normalizes a single raw row by `max(w_max, row_sum)` while guaranteeing `sum <= 1.0`.
///
/// If floating-point division rounds the row sum slightly above `1.0` (e.g., `[9, 18, 1]`),
/// every entry is scaled down defensively so Law 1 holds strictly in IEEE-754 arithmetic.
fn normalize_row<Id: Ord>(
    row: BTreeMap<Id, f64>,
    w_max: f64,
) -> Result<BTreeMap<Id, f64>, DrankingError> {
    let mut raw_sum = 0.0;
    for &w in row.values() {
        raw_sum += w;
        if !raw_sum.is_finite() {
            return Err(DrankingError::WeightOverflow);
        }
    }
    let row_sum = neumaier_sum(row.values().copied());
    let denom = w_max.max(row_sum);
    if !denom.is_finite() || denom <= 0.0 {
        return Err(DrankingError::WeightOverflow);
    }

    let mut norm_row: BTreeMap<Id, f64> = row
        .into_iter()
        .filter_map(|(provider, w)| {
            let v = w / denom;
            (v > 0.0).then_some((provider, v))
        })
        .collect();

    // Guard against IEEE-754 rounding pushing `sum(w / denom)` above `1.0`
    // (e.g., 25 equal weights where `25 * (1.0 / 25.0) = 1.0 + 2^-52`).
    enforce_row_sum_at_most_one(&mut norm_row);

    Ok(norm_row)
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
    let mut raw: BTreeMap<Id, BTreeMap<Id, NeumaierAcc>> = BTreeMap::new();
    for receipt in unique {
        let val = metering.weight(receipt.kind) * receipt.units;
        if !val.is_finite() {
            return Err(DrankingError::WeightOverflow);
        }
        if val > 0.0 {
            let row = raw.entry(receipt.key.beneficiary.clone()).or_default();
            let cell = row.entry(receipt.provider.clone()).or_default();
            cell.add(val);
            if !cell.finish().is_finite() {
                return Err(DrankingError::WeightOverflow);
            }
        }
    }

    let mut normalized: BTreeMap<Id, BTreeMap<Id, f64>> = BTreeMap::new();
    for (beneficiary, row_acc) in raw {
        let row: BTreeMap<Id, f64> = row_acc
            .into_iter()
            .map(|(provider, acc)| (provider, acc.finish()))
            .collect();
        let norm_row = normalize_row(row, w_max)?;
        if !norm_row.is_empty() {
            normalized.insert(beneficiary, norm_row);
        }
    }

    Ok(NormalizedMatrix { rows: normalized })
}
