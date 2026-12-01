//! Unified Rateless IBLT (`RIBLT`) anti-entropy wire messages (#1381).
//!
//! Replaces `O(|S|)` full carrier digest lists and blind full-entry republication across
//! [`ReconcileScope::RelayChain`] and [`ReconcileScope::AffineStorage`] with bounded rateless
//! coded-symbol windows (`O(|A Δ B|)`).

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;

use crate::algebra::riblt::MAX_RIBLT_TOTAL_SYMBOLS;
use crate::algebra::CodedSymbol;
use crate::algebra::ReconcileItem;
use crate::algebra::SetFingerprint;
use crate::dht::Did;

/// Initial coded symbols sent in round 0 when a peer's scoped set is non-empty (`4 × 54..=72 B`),
/// resolving `|Δ| = 0` with zero reply frames and `|Δ| ∈ {1, 2}` in one RTT.
pub const INITIAL_RECONCILE_SYMBOLS: usize = 4;

/// Maximum coded symbols permitted inside a single [`EntryReconcileSketch`] frame.
pub const MAX_RECONCILE_WINDOW_SYMBOLS: usize = 128;

/// Maximum fallback [`ReconcileItem`]s permitted inside a single [`ReconcilePayload::FallbackItems`] page.
pub const MAX_RECONCILE_FALLBACK_ITEMS: usize = 512;

/// Maximum missing/divergent [`Did`] keys requested inside one [`EntryReconcileRequest`].
pub const MAX_RECONCILE_WANTED_KEYS: usize = 512;

/// Domain over which two peers reconcile `(key, state_digest)` sets.
///
/// Storage redundancy is already fixed by the overlay's handshake `DhtProtocolMode`, so
/// [`Self::AffineStorage`] carries zero redundant parameters on the wire.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub enum ReconcileScope {
    /// Affine-replicated `EntryKind::Data` placements shared between sender and receiver under
    /// the local protocol mode's `storage_redundancy`.
    AffineStorage,
    /// `EntryKind::RelayMessage` custody carriers whose chain pairs sender and receiver as
    /// adjacent members.
    RelayChain,
}

/// Deserialize a rateless symbol index strictly below [`MAX_RIBLT_TOTAL_SYMBOLS`].
fn deserialize_bounded_symbol_index<'de, D>(deserializer: D) -> std::result::Result<u32, D::Error>
where D: Deserializer<'de> {
    let idx = u32::deserialize(deserializer)?;
    if usize::try_from(idx).unwrap_or(usize::MAX) >= MAX_RIBLT_TOTAL_SYMBOLS {
        return Err(serde::de::Error::custom(format!(
            "reconcile symbol index {idx} must be < {MAX_RIBLT_TOTAL_SYMBOLS}"
        )));
    }
    Ok(idx)
}

/// Deserialize a [`CodedSymbol`] window bounded to [`MAX_RECONCILE_WINDOW_SYMBOLS`].
fn deserialize_bounded_symbols<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<CodedSymbol>, D::Error>
where D: Deserializer<'de> {
    let symbols = Vec::<CodedSymbol>::deserialize(deserializer)?;
    if symbols.len() > MAX_RECONCILE_WINDOW_SYMBOLS {
        return Err(serde::de::Error::custom(format!(
            "reconcile symbol window length {} exceeds max {MAX_RECONCILE_WINDOW_SYMBOLS}",
            symbols.len()
        )));
    }
    Ok(symbols)
}

/// Deserialize a strictly key-ascending fallback item page bounded to [`MAX_RECONCILE_FALLBACK_ITEMS`].
fn deserialize_bounded_fallback_items<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<ReconcileItem>, D::Error>
where D: Deserializer<'de> {
    let items = Vec::<ReconcileItem>::deserialize(deserializer)?;
    if items.len() > MAX_RECONCILE_FALLBACK_ITEMS {
        return Err(serde::de::Error::custom(format!(
            "reconcile fallback item count {} exceeds max {MAX_RECONCILE_FALLBACK_ITEMS}",
            items.len()
        )));
    }
    if items
        .windows(2)
        .any(|pair| matches!(pair, [left, right] if left.key >= right.key))
    {
        return Err(serde::de::Error::custom(
            "reconcile fallback items must be strictly ascending by key",
        ));
    }
    Ok(items)
}

/// Deserialize a wanted-key vector bounded to [`MAX_RECONCILE_WANTED_KEYS`].
fn deserialize_bounded_wanted_keys<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<Did>, D::Error>
where D: Deserializer<'de> {
    let keys = Vec::<Did>::deserialize(deserializer)?;
    if keys.len() > MAX_RECONCILE_WANTED_KEYS {
        return Err(serde::de::Error::custom(format!(
            "reconcile wanted key count {} exceeds max {MAX_RECONCILE_WANTED_KEYS}",
            keys.len()
        )));
    }
    Ok(keys)
}

/// Deserialize a requested symbol window count in `1..=MAX_RECONCILE_WINDOW_SYMBOLS`.
fn deserialize_window_count<'de, D>(deserializer: D) -> std::result::Result<u16, D::Error>
where D: Deserializer<'de> {
    let count = u16::deserialize(deserializer)?;
    if count == 0 || usize::from(count) > MAX_RECONCILE_WINDOW_SYMBOLS {
        return Err(serde::de::Error::custom(format!(
            "reconcile requested symbol count {count} outside 1..={MAX_RECONCILE_WINDOW_SYMBOLS}"
        )));
    }
    Ok(count)
}

/// Sum-type payload of an [`EntryReconcileSketch`]: either a contiguous rateless symbol window or
/// a cursor-paged bounded fallback slice when `|Δ|` exceeds [`MAX_RIBLT_TOTAL_SYMBOLS`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ReconcilePayload {
    /// Contiguous rateless coded symbols `[start_index .. start_index + symbols.len())`.
    Symbols {
        /// Index of the first coded symbol in `symbols` (`< MAX_RIBLT_TOTAL_SYMBOLS`).
        #[serde(deserialize_with = "deserialize_bounded_symbol_index")]
        start_index: u32,
        /// Bounded slice of coded symbols.
        #[serde(deserialize_with = "deserialize_bounded_symbols")]
        symbols: Vec<CodedSymbol>,
    },
    /// Strictly ascending `(key, digest)` page used as a terminal fallback for large differences.
    FallbackItems {
        /// Bounded strictly ascending items after the requester's cursor.
        #[serde(deserialize_with = "deserialize_bounded_fallback_items")]
        items: Vec<ReconcileItem>,
        /// Whether additional scoped items exist strictly after the last key in `items`.
        has_more: bool,
    },
}

/// Sender's anti-entropy sketch offer for `scope` (#1381).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EntryReconcileSketch {
    /// Reconciliation scope (`AffineStorage` or `RelayChain`).
    pub scope: ReconcileScope,
    /// Homomorphic 256-bit fingerprint of the sender's entire scoped `(key, digest)` set.
    pub fingerprint: SetFingerprint,
    /// Rateless symbol window or cursor-paged fallback items.
    pub payload: ReconcilePayload,
}

/// Continuation requested by the receiver in [`EntryReconcileRequest`].
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ReconcileContinuation {
    /// Peeling converged (or fallback paging completed); no further sketch frames are needed.
    Complete,
    /// Peeling stalled at `next_index`; send `count` additional rateless symbols.
    MoreSymbols {
        /// Next contiguous symbol index expected by the decoder (`< MAX_RIBLT_TOTAL_SYMBOLS`).
        #[serde(deserialize_with = "deserialize_bounded_symbol_index")]
        next_index: u32,
        /// Number of coded symbols requested (`1..=MAX_RECONCILE_WINDOW_SYMBOLS`).
        #[serde(deserialize_with = "deserialize_window_count")]
        count: u16,
    },
    /// Symmetric difference exceeded the rateless symbol cap; send the next fallback page strictly
    /// after `after` (`None` starts at the first key).
    FallbackItems {
        /// Exclusive lower-bound key cursor.
        after: Option<Did>,
    },
}

/// Receiver's response to [`EntryReconcileSketch`], naming decoded missing/divergent keys and/or
/// requesting the next rateless symbol window or fallback page (#1381).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EntryReconcileRequest {
    /// Reconciliation scope echoed from the sketch.
    pub scope: ReconcileScope,
    /// Remote [`SetFingerprint`] echoed so the sender continues the matching snapshot or switches
    /// monotonically to cursor-paged fallback if its local set changed.
    pub target_fingerprint: SetFingerprint,
    /// Placement or carrier keys confirmed missing or divergent that the sender should copy.
    #[serde(deserialize_with = "deserialize_bounded_wanted_keys")]
    pub wanted_keys: Vec<Did>,
    /// Next step of the rateless sketch or fallback stream.
    pub continuation: ReconcileContinuation,
}
