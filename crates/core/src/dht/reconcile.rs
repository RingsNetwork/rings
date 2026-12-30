//! Unified Rateless IBLT (`RIBLT`) anti-entropy wire messages (#1381).
//!
//! Enforces wire invariants by type construction (`|Rep| == |Spec|`, "parse, don't validate"):
//! - Rateless symbol indices use `u8` (`0..=255`), isomorphic to `0..MAX_RIBLT_TOTAL_SYMBOLS` (`256`).
//! - [`WindowCount`] refines `NonZeroU8` to `1..=MAX_RECONCILE_WINDOW_SYMBOLS` (`128`).
//! - [`SymbolWindow`] (`1..=128`), [`WantedKeys`] (`0..=512`), and [`FallbackPage`] (`1..=512`
//!   strictly key-ascending [`ReconcileItem`]s) validate bounds and key order streamingly inside
//!   `Visitor::visit_seq` before allocating beyond their caps, making empty symbol windows,
//!   empty `has_more` pages, duplicate/unsorted fallback keys, and oversized vectors unrepresentable.

use std::fmt;
use std::marker::PhantomData;
use std::num::NonZeroU8;
use std::ops::Deref;

use serde::de::SeqAccess;
use serde::de::Visitor;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;

use crate::algebra::riblt::MAX_RIBLT_TOTAL_SYMBOLS;
use crate::algebra::CodedSymbol;
use crate::algebra::ReconcileItem;
use crate::algebra::SetFingerprint;
use crate::dht::entry::EntryDeltaSummary;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;

/// Compile-time witness that `u8` (`0..=255`) is bijective with `0..MAX_RIBLT_TOTAL_SYMBOLS` (`256`).
const _: () = assert!(MAX_RIBLT_TOTAL_SYMBOLS == (u8::MAX as usize) + 1);

/// Initial coded symbols sent in round 0 when a peer's scoped set is non-empty (`4 × 74..=92 B`),
/// resolving `|Δ| = 0` with zero reply frames and `|Δ| ∈ {1, 2}` in one RTT.
pub const INITIAL_RECONCILE_SYMBOLS: usize = 4;

/// Maximum coded symbols permitted inside a single [`EntryReconcileSketch`] frame.
pub const MAX_RECONCILE_WINDOW_SYMBOLS: usize = 128;

/// Maximum fallback [`ReconcileItem`]s permitted inside a single [`FallbackPage`].
pub const MAX_RECONCILE_FALLBACK_ITEMS: usize = 512;

/// Maximum missing/divergent [`Did`] keys requested inside one [`EntryReconcileRequest`].
pub const MAX_RECONCILE_WANTED_KEYS: usize = 512;

/// Maximum per-key [`EntryDeltaSummary`] entries carried by one [`EntryReconcileDeltaRequest`].
///
/// Caps wire request size even under mass divergence; any wanted key beyond this cap omits its
/// summary and falls back cleanly to a full-entry transfer.
pub const MAX_DELTA_SUMMARIES_PER_REQUEST: usize = 32;

/// Domain over which two peers reconcile `(key, state_digest)` sets.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub enum ReconcileScope {
    /// Affine-replicated `EntryKind::Data` placements shared between sender and receiver under
    /// the local protocol mode's `storage_redundancy`.
    AffineStorage,
    /// `EntryKind::RelayMessage` custody carriers whose chain pairs sender and receiver as
    /// adjacent members.
    RelayChain,
}

/// Refinement type for requested rateless symbol counts in `1..=MAX_RECONCILE_WINDOW_SYMBOLS` (`1..=128`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowCount(NonZeroU8);

impl WindowCount {
    /// Construct a [`WindowCount`] iff `1 <= count <= MAX_RECONCILE_WINDOW_SYMBOLS`.
    pub const fn new(count: u8) -> Option<Self> {
        if count == 0 || (count as usize) > MAX_RECONCILE_WINDOW_SYMBOLS {
            return None;
        }
        match NonZeroU8::new(count) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    /// Return the validated count in `1..=MAX_RECONCILE_WINDOW_SYMBOLS`.
    pub const fn get(self) -> usize {
        self.0.get() as usize
    }
}

impl Serialize for WindowCount {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.0.get().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for WindowCount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = u8::deserialize(deserializer)?;
        Self::new(raw).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "reconcile window count {raw} outside 1..={MAX_RECONCILE_WINDOW_SYMBOLS}"
            ))
        })
    }
}

/// Streaming sequence visitor enforcing `MIN <= len <= MAX` before allocating beyond `MAX`.
struct BoundedSeqVisitor<T, const MIN: usize, const MAX: usize>(PhantomData<fn() -> T>);

impl<'de, T, const MIN: usize, const MAX: usize> Visitor<'de> for BoundedSeqVisitor<T, MIN, MAX>
where T: Deserialize<'de>
{
    type Value = Vec<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "a sequence of {MIN}..={MAX} elements")
    }

    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        if let Some(hint) = seq.size_hint() {
            if hint > MAX {
                return Err(serde::de::Error::custom(format!(
                    "sequence length hint {hint} exceeds max {MAX}"
                )));
            }
        }
        let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(MAX));
        while let Some(elem) = seq.next_element()? {
            if out.len() >= MAX {
                return Err(serde::de::Error::custom(format!(
                    "sequence length exceeds max {MAX}"
                )));
            }
            out.push(elem);
        }
        if out.len() < MIN {
            return Err(serde::de::Error::custom(format!(
                "sequence length {} below min {MIN}",
                out.len()
            )));
        }
        Ok(out)
    }
}

/// Length-refined vector guaranteeing `MIN <= self.len() <= MAX` by construction and streaming decode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BoundedVec<T, const MIN: usize, const MAX: usize>(Vec<T>);

impl<T, const MIN: usize, const MAX: usize> BoundedVec<T, MIN, MAX> {
    /// Construct a [`BoundedVec`] iff `MIN <= items.len() <= MAX`.
    pub fn try_from_vec(items: Vec<T>) -> Result<Self> {
        if items.len() < MIN || items.len() > MAX {
            return Err(Error::InvalidMessage(format!(
                "bounded vector length {} outside {MIN}..={MAX}",
                items.len()
            )));
        }
        Ok(Self(items))
    }

    /// Borrow the underlying validated slice.
    pub fn as_slice(&self) -> &[T] {
        &self.0
    }

    /// Unwrap the validated inner `Vec<T>`.
    pub fn into_vec(self) -> Vec<T> {
        self.0
    }
}

impl<T, const MIN: usize, const MAX: usize> Deref for BoundedVec<T, MIN, MAX> {
    type Target = [T];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<'a, T, const MIN: usize, const MAX: usize> IntoIterator for &'a BoundedVec<T, MIN, MAX> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<T: Serialize, const MIN: usize, const MAX: usize> Serialize for BoundedVec<T, MIN, MAX> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de>, const MIN: usize, const MAX: usize> Deserialize<'de>
    for BoundedVec<T, MIN, MAX>
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer
            .deserialize_seq(BoundedSeqVisitor::<T, MIN, MAX>(PhantomData))
            .map(Self)
    }
}

/// Non-empty window of `1..=128` [`CodedSymbol`]s carried by [`ReconcilePayload::Symbols`].
pub type SymbolWindow = BoundedVec<CodedSymbol, 1, MAX_RECONCILE_WINDOW_SYMBOLS>;

/// Bounded list of `0..=512` wanted [`Did`] keys carried by [`EntryReconcileRequest`].
pub type WantedKeys = BoundedVec<Did, 0, MAX_RECONCILE_WANTED_KEYS>;

/// Non-empty (`1..=512`), strictly key-ascending (`k_0 < k_1 < ... < k_{n-1}`) fallback item slice.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NonEmptyAscItems(Vec<ReconcileItem>);

impl NonEmptyAscItems {
    /// Construct a [`NonEmptyAscItems`] iff `items` has `1..=512` elements in strictly ascending
    /// `key` order.
    pub fn try_from_vec(items: Vec<ReconcileItem>) -> Option<Self> {
        if items.is_empty() || items.len() > MAX_RECONCILE_FALLBACK_ITEMS {
            return None;
        }
        if items
            .windows(2)
            .any(|pair| matches!(pair, [left, right] if left.key >= right.key))
        {
            return None;
        }
        Some(Self(items))
    }

    /// Borrow the underlying non-empty, strictly key-ascending slice.
    pub fn as_slice(&self) -> &[ReconcileItem] {
        &self.0
    }

    /// Return the greatest [`Did`] key in this page (total, infallible because `len >= 1`).
    pub fn last_key(&self) -> Did {
        self.0.last().map(|item| item.key).unwrap_or_default()
    }
}

impl Deref for NonEmptyAscItems {
    type Target = [ReconcileItem];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Serialize for NonEmptyAscItems {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

/// Streaming visitor enforcing `1..=512` elements AND strict `prev.key < item.key` order on the fly.
struct NonEmptyAscVisitor;

impl<'de> Visitor<'de> for NonEmptyAscVisitor {
    type Value = NonEmptyAscItems;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "1..={MAX_RECONCILE_FALLBACK_ITEMS} strictly key-ascending ReconcileItems"
        )
    }

    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        if let Some(hint) = seq.size_hint() {
            if hint > MAX_RECONCILE_FALLBACK_ITEMS {
                return Err(serde::de::Error::custom(format!(
                    "reconcile fallback item count {hint} exceeds max {MAX_RECONCILE_FALLBACK_ITEMS}"
                )));
            }
        }
        let mut out = Vec::with_capacity(
            seq.size_hint()
                .unwrap_or(0)
                .min(MAX_RECONCILE_FALLBACK_ITEMS),
        );
        let mut prev_key: Option<Did> = None;
        while let Some(item) = seq.next_element::<ReconcileItem>()? {
            if out.len() >= MAX_RECONCILE_FALLBACK_ITEMS {
                return Err(serde::de::Error::custom(format!(
                    "reconcile fallback item count exceeds max {MAX_RECONCILE_FALLBACK_ITEMS}"
                )));
            }
            if prev_key.is_some_and(|prev| prev >= item.key) {
                return Err(serde::de::Error::custom(
                    "reconcile fallback items must be strictly ascending by key",
                ));
            }
            prev_key = Some(item.key);
            out.push(item);
        }
        if out.is_empty() {
            return Err(serde::de::Error::custom(
                "reconcile fallback page must contain at least one item",
            ));
        }
        Ok(NonEmptyAscItems(out))
    }
}

impl<'de> Deserialize<'de> for NonEmptyAscItems {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_seq(NonEmptyAscVisitor)
    }
}

/// Sum type representing one cursor-paged fallback slice (`|Rep| == |Spec|`).
///
/// Eliminates the illegal `(items = [], has_more = true)` Cartesian-product state by construction:
/// every page carries `1..=512` strictly ascending items, and [`Self::More`] guarantees a valid
/// advancing cursor via [`NonEmptyAscItems::last_key`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FallbackPage {
    /// Final page of the remote set; pagination terminates with [`ReconcileContinuation::Complete`].
    Last(NonEmptyAscItems),
    /// Non-final page; more items exist strictly after `items.last_key()`.
    More(NonEmptyAscItems),
}

impl FallbackPage {
    /// Borrow the strictly key-ascending items carried by this page.
    pub fn items(&self) -> &[ReconcileItem] {
        match self {
            Self::Last(items) | Self::More(items) => items.as_slice(),
        }
    }

    /// Total continuation step implied by this page (`Complete` for [`Self::Last`], `after: Some(last)`
    /// for [`Self::More`]).
    pub fn next_continuation(&self) -> ReconcileContinuation {
        match self {
            Self::Last(_) => ReconcileContinuation::Complete,
            Self::More(items) => ReconcileContinuation::FallbackItems {
                after: Some(items.last_key()),
            },
        }
    }
}

/// Sum-type payload of an [`EntryReconcileSketch`]: either a contiguous rateless symbol window or
/// a cursor-paged bounded fallback slice when `|Δ|` exceeds [`MAX_RIBLT_TOTAL_SYMBOLS`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ReconcilePayload {
    /// Contiguous rateless coded symbols `[start_index .. start_index + symbols.len())`.
    Symbols {
        /// Index of the first coded symbol in `symbols` (`u8`: `0..=255`).
        start_index: u8,
        /// Non-empty bounded slice of `1..=128` coded symbols.
        symbols: SymbolWindow,
    },
    /// Strictly ascending `(key, digest)` page used as a terminal fallback for large differences.
    Fallback(FallbackPage),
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
        /// Next contiguous symbol index expected by the decoder (`u8`: `0..=255`).
        next_index: u8,
        /// Validated symbol window count (`1..=128`).
        count: WindowCount,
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
    /// Placement or carrier keys (`0..=512`) confirmed missing or divergent that the sender should copy.
    pub wanted_keys: WantedKeys,
    /// Next step of the rateless sketch or fallback stream.
    pub continuation: ReconcileContinuation,
}

/// Strictly key-ascending list of `0..=MAX_DELTA_SUMMARIES_PER_REQUEST` per-key delta summaries.
///
/// Eliminates duplicate summaries for the same placement key by construction (`|Rep| == |Spec|`)
/// and validates cardinality and ordering streamingly during deserialization.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DeltaSummaries(Vec<EntryDeltaSummary>);

impl DeltaSummaries {
    /// Construct a [`DeltaSummaries`] iff `items` has at most [`MAX_DELTA_SUMMARIES_PER_REQUEST`]
    /// entries in strictly ascending `key` order.
    pub fn try_from_sorted(items: Vec<EntryDeltaSummary>) -> Option<Self> {
        if items.len() > MAX_DELTA_SUMMARIES_PER_REQUEST {
            return None;
        }
        if items
            .windows(2)
            .any(|pair| matches!(pair, [left, right] if left.key >= right.key))
        {
            return None;
        }
        Some(Self(items))
    }

    /// Look up the delta summary for `key` (`O(log N)`).
    pub fn get(&self, key: Did) -> Option<&EntryDeltaSummary> {
        self.0
            .binary_search_by_key(&key, |summary| summary.key)
            .ok()
            .and_then(|idx| self.0.get(idx))
    }

    /// Borrow the underlying strictly key-ascending slice.
    pub fn as_slice(&self) -> &[EntryDeltaSummary] {
        &self.0
    }
}

impl Deref for DeltaSummaries {
    type Target = [EntryDeltaSummary];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Serialize for DeltaSummaries {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

/// Streaming visitor enforcing `0..=MAX_DELTA_SUMMARIES_PER_REQUEST` and strict ascending `key`.
struct DeltaSummariesVisitor;

impl<'de> Visitor<'de> for DeltaSummariesVisitor {
    type Value = DeltaSummaries;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "at most {MAX_DELTA_SUMMARIES_PER_REQUEST} strictly key-ascending EntryDeltaSummary items"
        )
    }

    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        if let Some(hint) = seq.size_hint() {
            if hint > MAX_DELTA_SUMMARIES_PER_REQUEST {
                return Err(serde::de::Error::custom(format!(
                    "delta summary count {hint} exceeds max {MAX_DELTA_SUMMARIES_PER_REQUEST}"
                )));
            }
        }
        let mut out = Vec::with_capacity(
            seq.size_hint()
                .unwrap_or(0)
                .min(MAX_DELTA_SUMMARIES_PER_REQUEST),
        );
        let mut prev_key: Option<Did> = None;
        while let Some(item) = seq.next_element::<EntryDeltaSummary>()? {
            if out.len() >= MAX_DELTA_SUMMARIES_PER_REQUEST {
                return Err(serde::de::Error::custom(format!(
                    "delta summary count exceeds max {MAX_DELTA_SUMMARIES_PER_REQUEST}"
                )));
            }
            if prev_key.is_some_and(|prev| prev >= item.key) {
                return Err(serde::de::Error::custom(
                    "delta summaries must be strictly ascending by key",
                ));
            }
            prev_key = Some(item.key);
            out.push(item);
        }
        Ok(DeltaSummaries(out))
    }
}

impl<'de> Deserialize<'de> for DeltaSummaries {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_seq(DeltaSummariesVisitor)
    }
}

/// Element-level delta reconciliation request extending [`EntryReconcileRequest`] with per-key
/// local element summaries so the responder sends only missing/updated elements (#1467).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EntryReconcileDeltaRequest {
    /// Base reconcile request (scope, target_fingerprint, wanted_keys, continuation).
    pub base: EntryReconcileRequest,
    /// Optional per-key local element summaries for divergent `AffineStorage` keys.
    pub summaries: DeltaSummaries,
}

/// Purely build the initial round-0 [`EntryReconcileSketch`] for `scope` from key-unique `distinct`
/// items (`None` when empty).
pub(crate) fn build_initial_reconcile_sketch_from_distinct(
    scope: ReconcileScope,
    distinct: Vec<ReconcileItem>,
) -> Option<EntryReconcileSketch> {
    let mut encoder = crate::algebra::RibltEncoder::from_items(distinct);
    if encoder.is_empty() {
        return None;
    }
    let fingerprint = encoder.fingerprint();
    let symbols =
        SymbolWindow::try_from_vec(encoder.produce_window(0, INITIAL_RECONCILE_SYMBOLS)).ok()?;
    Some(EntryReconcileSketch {
        scope,
        fingerprint,
        payload: ReconcilePayload::Symbols {
            start_index: 0,
            symbols,
        },
    })
}

/// Purely build one strictly key-ascending [`FallbackPage`] after `after` from key-unique `distinct`
/// items (wrapping once to `None` when `after = Some(cursor)` lies at or past the last live item).
pub(crate) fn build_fallback_page_sketch(
    scope: ReconcileScope,
    after: Option<Did>,
    distinct: Vec<ReconcileItem>,
) -> Option<EntryReconcileSketch> {
    let fingerprint = SetFingerprint::of_items(distinct.iter().copied());
    let mut page: Vec<ReconcileItem> = distinct
        .iter()
        .copied()
        .filter(|item| after.is_none_or(|cursor| item.key > cursor))
        .take(MAX_RECONCILE_FALLBACK_ITEMS + 1)
        .collect();
    if page.is_empty() && after.is_some() {
        page = distinct
            .into_iter()
            .take(MAX_RECONCILE_FALLBACK_ITEMS + 1)
            .collect();
    }
    let has_more = page.len() > MAX_RECONCILE_FALLBACK_ITEMS;
    page.truncate(MAX_RECONCILE_FALLBACK_ITEMS);
    let asc = NonEmptyAscItems::try_from_vec(page)?;
    let fallback = if has_more {
        FallbackPage::More(asc)
    } else {
        FallbackPage::Last(asc)
    };
    Some(EntryReconcileSketch {
        scope,
        fingerprint,
        payload: ReconcilePayload::Fallback(fallback),
    })
}

/// Purely build the next [`EntryReconcileSketch`] answering `continuation` from key-unique items.
pub(crate) fn build_continuation_sketch_from_distinct(
    scope: ReconcileScope,
    target_fingerprint: SetFingerprint,
    continuation: ReconcileContinuation,
    distinct: Vec<ReconcileItem>,
) -> Option<EntryReconcileSketch> {
    if distinct.is_empty() {
        return None;
    }
    match continuation {
        ReconcileContinuation::Complete => None,
        ReconcileContinuation::FallbackItems { after } => {
            build_fallback_page_sketch(scope, after, distinct)
        }
        ReconcileContinuation::MoreSymbols { next_index, count } => {
            let mut encoder = crate::algebra::RibltEncoder::from_items(distinct.iter().copied());
            let fingerprint = encoder.fingerprint();
            if fingerprint != target_fingerprint {
                // Concurrent local mutation invalidated the rateless snapshot; switch monotonically
                // to cursor-paged `FallbackItems` instead of restarting `(0, 4)`.
                return build_fallback_page_sketch(scope, None, distinct);
            }
            let remaining = MAX_RIBLT_TOTAL_SYMBOLS.saturating_sub(usize::from(next_index));
            let win_len = count.get().min(remaining);
            let symbols =
                SymbolWindow::try_from_vec(encoder.produce_window(u32::from(next_index), win_len))
                    .ok()?;
            Some(EntryReconcileSketch {
                scope,
                fingerprint,
                payload: ReconcilePayload::Symbols {
                    start_index: next_index,
                    symbols,
                },
            })
        }
    }
}
