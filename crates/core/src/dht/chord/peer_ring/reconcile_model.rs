#![deny(missing_docs)]

//! Pure, side-effect-free state transitions and planners for Rateless IBLT (`RIBLT`)
//! reconciliation (#1381).
//!
//! Contains **zero** `async` functions, **zero** locks, and **zero** storage or network I/O.
//! Every function here maps immutable snapshots `(State, Input) -> Result<(NextState, Decision)>`;
//! [`super::relay_repair`] acts strictly as the thin effect shell reading storage snapshots and
//! applying the returned decisions.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;

use crate::algebra::riblt::MAX_RIBLT_TOTAL_SYMBOLS;
use crate::algebra::CodedSymbol;
use crate::algebra::DecodeOutcome;
use crate::algebra::ReconcileItem;
use crate::algebra::RibltDecoder;
use crate::algebra::RibltEncoder;
use crate::algebra::SetFingerprint;
use crate::dht::entry::Entry;
use crate::dht::entry::PlacedEntry;
use crate::dht::reconcile::EntryReconcileRequest;
use crate::dht::reconcile::EntryReconcileSketch;
use crate::dht::reconcile::FallbackPage;
use crate::dht::reconcile::NonEmptyAscItems;
use crate::dht::reconcile::ReconcileContinuation;
use crate::dht::reconcile::ReconcilePayload;
use crate::dht::reconcile::ReconcileScope;
use crate::dht::reconcile::SymbolWindow;
use crate::dht::reconcile::WantedKeys;
use crate::dht::reconcile::WindowCount;
use crate::dht::reconcile::INITIAL_RECONCILE_SYMBOLS;
use crate::dht::reconcile::MAX_RECONCILE_FALLBACK_ITEMS;
use crate::dht::reconcile::MAX_RECONCILE_WINDOW_SYMBOLS;
use crate::dht::storage::StorageSyncTarget;
use crate::dht::storage::StorageTargetSnapshot;
use crate::dht::Did;
use crate::dht::PeerRingAction;
use crate::dht::StorageSyncDestination;
use crate::error::Error;
use crate::error::Result;

/// Maximum concurrent multi-round reconciliation sessions retained per [`super::PeerRing`].
const MAX_RECONCILE_SESSIONS: usize = 64;

/// Maximum concurrent sessions retained for unreferenced inbound connections (`!pinned`),
/// guaranteeing that at least `56` slots remain strictly reserved for authenticated topology and
/// relay-chain neighbors.
const MAX_UNREFERENCED_RECONCILE_SESSIONS: usize = 8;

/// Maximum cursor-paged fallback pages accepted in one reconciliation session (`64 * 512 = 32,768` items).
const MAX_RECONCILE_FALLBACK_PAGES: u16 = 64;

/// Maximum witnessed `(peer, key) -> (remote_digest, local_digest)` semilattice-dominance entries
/// cached per [`super::PeerRing`] so `local_entry >= remote_entry` never triggers repeated pulls.
const MAX_DOMINATED_DIGEST_ENTRIES: usize = 1024;

/// Idle time-to-live (milliseconds) after which a stalled cached session refreshes from live
/// local storage on the next round-0 offer.
const RECONCILE_SESSION_IDLE_TTL_MS: u128 = 60_000;

/// Phase-specific state of an active multi-round reconciliation session (`|Rep| == |Spec|`).
#[derive(Clone, Debug)]
pub(super) enum SessionPhase {
    /// Rateless symbol-peeling phase accumulating contiguous windows `[0 .. frontier)`.
    Peeling(Box<RibltDecoder>),
    /// Monotonic cursor-paged fallback phase entered only after symbol budget exhaustion,
    /// decode mismatch, or concurrent snapshot mutation.
    Fallback {
        /// Exclusive lower-bound key cursor (`None` before page 0; `Some(last_key)` thereafter).
        expected_after: Option<Did>,
        /// Remaining fallback pages permitted before terminating the session.
        pages_remaining: u16,
    },
}

/// Active multi-round reconciliation session pinned to a specific remote [`SetFingerprint`].
#[derive(Clone, Debug)]
struct ActiveSession {
    /// Remote set fingerprint announced when this phase was stored.
    remote_fingerprint: SetFingerprint,
    /// Active peeling or cursor-paged fallback phase.
    phase: SessionPhase,
    /// Whether `(peer, scope)` is an authenticated topology / chain neighbor (`true`) rather than
    /// an unreferenced inbound connection (`false`).
    pinned: bool,
    /// Monotonic read-epoch timestamp (milliseconds) when this frontier was last stored.
    updated_at_ms: u128,
}

/// Witnessed `(remote_digest, local_digest)` pair where `local_entry.join(remote_entry) == local_entry`
/// (`local_entry >= remote_entry` in the [`Entry`] join-semilattice).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DominatedDigestPair {
    /// Canonical [`ReconcileItem::digest`] of the dominated remote copy.
    remote_digest: [u8; 32],
    /// Canonical [`ReconcileItem::digest`] of the dominating local copy after `Entry::join`.
    local_digest: [u8; 32],
}

/// Saved fallback pagination cursor across bounded `MAX_RECONCILE_FALLBACK_PAGES` sessions.
#[derive(Clone, Copy, Debug)]
struct SavedFallbackCursor {
    /// Last key inspected in the previous bounded fallback session.
    after: Did,
    /// Whether `(peer, scope)` is an authenticated topology / chain neighbor.
    pinned: bool,
}

/// Bounded cache of multi-round RIBLT session states and witnessed semilattice-dominance digests.
#[derive(Debug, Default)]
pub(super) struct ReconcileSessions {
    /// Active session map keyed by `(peer, scope)`.
    entries: BTreeMap<(Did, ReconcileScope), ActiveSession>,
    /// Insertion-order queue used to evict the oldest session within each priority tier.
    order: VecDeque<(Did, ReconcileScope)>,
    /// Resume cursors for offers exceeding `MAX_RECONCILE_FALLBACK_PAGES * MAX_RECONCILE_FALLBACK_ITEMS`.
    fallback_cursors: BTreeMap<(Did, ReconcileScope), SavedFallbackCursor>,
    /// Insertion-order queue bounding `fallback_cursors` with the same pinned/unpinned isolation.
    fallback_cursor_order: VecDeque<(Did, ReconcileScope)>,
    /// Witnessed semilattice dominance pairs keyed by `(peer, placement_key)`.
    dominated: BTreeMap<(Did, Did), DominatedDigestPair>,
    /// Insertion-order queue bounding `dominated` at [`MAX_DOMINATED_DIGEST_ENTRIES`].
    dominated_order: VecDeque<(Did, Did)>,
    /// Last divergent `AffineStorage` pull timestamp (ms) keyed by `(peer, placement_key)`.
    ///
    /// Suppresses repeated full-entry pulls of hot, already-held keys on every stabilization tick
    /// while leaving missing-key recovery (`held == None`) completely unthrottled.
    divergent_pull_cooldowns: BTreeMap<(Did, Did), u128>,
    /// Insertion-order queue bounding `divergent_pull_cooldowns` at [`MAX_DOMINATED_DIGEST_ENTRIES`].
    divergent_pull_cooldown_order: VecDeque<(Did, Did)>,
}

/// Cooldown before re-pulling an already-held divergent `AffineStorage` key from the same peer.
///
/// Matches `STORAGE_REPAIR_REBROADCAST_COOLDOWN_MS` (180 s): normal writes already replicate
/// directly to all affine owners, so anti-entropy only needs to re-reconcile hot keys periodically.
pub(super) const AFFINE_DIVERGENT_PULL_COOLDOWN_MS: u128 = 180_000;

/// Insert `(key, value)` into `(map, order)` with Sybil-isolated `!pinned` quota (`<= 8`) and
/// total cap [`MAX_RECONCILE_SESSIONS`], ensuring `!pinned` peers never evict `pinned` entries.
fn insert_prioritized<V>(
    map: &mut BTreeMap<(Did, ReconcileScope), V>,
    order: &mut VecDeque<(Did, ReconcileScope)>,
    key: (Did, ReconcileScope),
    value: V,
    pinned: bool,
    is_pinned: impl Fn(&V) -> bool,
) {
    if map.remove(&key).is_some() {
        order.retain(|existing| existing != &key);
    }
    let evict_unpinned = |map: &mut BTreeMap<(Did, ReconcileScope), V>,
                          order: &mut VecDeque<(Did, ReconcileScope)>| {
        let pos = order
            .iter()
            .position(|k| map.get(k).is_some_and(|v| !is_pinned(v)))?;
        let victim = order.remove(pos)?;
        map.remove(&victim);
        Some(())
    };
    if !pinned {
        if map.values().filter(|v| !is_pinned(v)).count() >= MAX_UNREFERENCED_RECONCILE_SESSIONS {
            let _ = evict_unpinned(map, order);
        }
        if map.len() >= MAX_RECONCILE_SESSIONS && evict_unpinned(map, order).is_none() {
            return;
        }
    } else {
        while map.len() >= MAX_RECONCILE_SESSIONS {
            if evict_unpinned(map, order).is_none() {
                let Some(oldest) = order.pop_front() else {
                    break;
                };
                map.remove(&oldest);
            }
        }
    }
    order.push_back(key);
    map.insert(key, value);
}

impl ReconcileSessions {
    /// Drop all active reconciliation sessions, resume cursors, and cached dominance witnesses for `peer`.
    pub(super) fn remove_peer(&mut self, peer: Did) {
        for scope in [ReconcileScope::AffineStorage, ReconcileScope::RelayChain] {
            self.remove(&(peer, scope));
            self.remove_fallback_cursor(&(peer, scope));
        }
        let had_dominated = self.dominated.keys().any(|&(p, _)| p == peer);
        if had_dominated {
            self.dominated.retain(|&(p, _), _| p != peer);
            self.dominated_order.retain(|&(p, _)| p != peer);
        }
        let had_cooldown = self
            .divergent_pull_cooldowns
            .keys()
            .any(|&(p, _)| p == peer);
        if had_cooldown {
            self.divergent_pull_cooldowns.retain(|&(p, _), _| p != peer);
            self.divergent_pull_cooldown_order
                .retain(|&(p, _)| p != peer);
        }
    }

    /// Saved fallback resume cursor for `key`, if a prior bounded fallback session had `FallbackPage::More`.
    pub(super) fn fallback_cursor(&self, key: &(Did, ReconcileScope)) -> Option<Did> {
        self.fallback_cursors.get(key).map(|saved| saved.after)
    }

    /// Remove any saved fallback resume cursor for `key`.
    fn remove_fallback_cursor(&mut self, key: &(Did, ReconcileScope)) {
        if self.fallback_cursors.remove(key).is_some() {
            self.fallback_cursor_order
                .retain(|existing| existing != key);
        }
    }

    /// Save `after` as the next bounded fallback session's starting cursor for `key`.
    fn put_fallback_cursor(&mut self, key: (Did, ReconcileScope), after: Did, pinned: bool) {
        insert_prioritized(
            &mut self.fallback_cursors,
            &mut self.fallback_cursor_order,
            key,
            SavedFallbackCursor { after, pinned },
            pinned,
            |c| c.pinned,
        );
    }

    /// Record that `local_digest` absorbed `remote_digest` from `peer` at `key` via `Entry::join`
    /// without advancing local state (`local_entry >= remote_entry`).
    pub(super) fn record_dominated_digest(
        &mut self,
        peer: Did,
        key: Did,
        remote_digest: [u8; 32],
        local_digest: [u8; 32],
    ) {
        let map_key = (peer, key);
        if self.dominated.remove(&map_key).is_some() {
            self.dominated_order.retain(|existing| existing != &map_key);
        }
        while self.dominated.len() >= MAX_DOMINATED_DIGEST_ENTRIES {
            let Some(oldest) = self.dominated_order.pop_front() else {
                break;
            };
            self.dominated.remove(&oldest);
        }
        self.dominated_order.push_back(map_key);
        self.dominated.insert(map_key, DominatedDigestPair {
            remote_digest,
            local_digest,
        });
    }

    /// Return whether `(peer, key, remote_digest)` was already proven dominated by `local_digest`.
    pub(super) fn is_dominated_digest(
        &self,
        peer: Did,
        key: Did,
        remote_digest: [u8; 32],
        local_digest: [u8; 32],
    ) -> bool {
        self.dominated.get(&(peer, key)).is_some_and(|pair| {
            pair.remote_digest == remote_digest && pair.local_digest == local_digest
        })
    }

    /// Return whether a divergent pull of already-held `(peer, key)` is still in cooldown at `now_ms`.
    pub(super) fn is_divergent_pull_cooled_down(&self, peer: Did, key: Did, now_ms: u128) -> bool {
        self.divergent_pull_cooldowns
            .get(&(peer, key))
            .is_some_and(|&pulled_at| {
                now_ms >= pulled_at
                    && now_ms.saturating_sub(pulled_at) < AFFINE_DIVERGENT_PULL_COOLDOWN_MS
            })
    }

    /// Record that a divergent pull for already-held `(peer, key)` was requested at `now_ms`.
    pub(super) fn record_divergent_pull(&mut self, peer: Did, key: Did, now_ms: u128) {
        let map_key = (peer, key);
        if self.divergent_pull_cooldowns.remove(&map_key).is_some() {
            self.divergent_pull_cooldown_order
                .retain(|existing| existing != &map_key);
        }
        while self.divergent_pull_cooldowns.len() >= MAX_DOMINATED_DIGEST_ENTRIES {
            let Some(oldest) = self.divergent_pull_cooldown_order.pop_front() else {
                break;
            };
            self.divergent_pull_cooldowns.remove(&oldest);
        }
        self.divergent_pull_cooldown_order.push_back(map_key);
        self.divergent_pull_cooldowns.insert(map_key, now_ms);
    }

    /// Remove the active session for `key`, if present.
    fn remove(&mut self, key: &(Did, ReconcileScope)) {
        if self.entries.remove(key).is_some() {
            self.order.retain(|existing| existing != key);
        }
    }

    /// Apply a pure [`SessionEffect`] produced by [`evaluate_symbol_round`], [`evaluate_fallback_page`],
    /// or [`precheck_sketch`].
    pub(super) fn apply(
        &mut self,
        key: (Did, ReconcileScope),
        pinned: bool,
        effect: SessionEffect,
    ) {
        match effect {
            SessionEffect::Unchanged => {}
            SessionEffect::Remove => {
                self.remove(&key);
                self.remove_fallback_cursor(&key);
            }
            SessionEffect::ExhaustedFallback { next_after } => {
                self.remove(&key);
                self.put_fallback_cursor(key, next_after, pinned);
            }
            SessionEffect::Store {
                remote_fingerprint,
                phase,
                updated_at_ms,
            } => {
                if let SessionPhase::Fallback {
                    expected_after: Some(cursor),
                    pages_remaining,
                } = phase
                {
                    if pages_remaining < MAX_RECONCILE_FALLBACK_PAGES {
                        self.put_fallback_cursor(key, cursor, pinned);
                    }
                }
                self.put(key, remote_fingerprint, phase, pinned, updated_at_ms);
            }
        }
    }

    /// Borrow the active session for `key`, if present.
    fn get_active(&self, key: &(Did, ReconcileScope)) -> Option<&ActiveSession> {
        self.entries.get(key)
    }

    /// Store `phase` under `key`, enforcing [`MAX_UNREFERENCED_RECONCILE_SESSIONS`] and ensuring
    /// unreferenced peers (`!pinned`) can never evict an authenticated (`pinned`) neighbor session.
    fn put(
        &mut self,
        key: (Did, ReconcileScope),
        remote_fingerprint: SetFingerprint,
        phase: SessionPhase,
        pinned: bool,
        updated_at_ms: u128,
    ) {
        insert_prioritized(
            &mut self.entries,
            &mut self.order,
            key,
            ActiveSession {
                remote_fingerprint,
                phase,
                pinned,
                updated_at_ms,
            },
            pinned,
            |s| s.pinned,
        );
    }
}

/// Pure session-table mutation returned by pure model functions for the shell to commit.
pub(super) enum SessionEffect {
    /// Leave the cached session entry untouched (e.g. duplicate earlier window or cursor).
    Unchanged,
    /// Remove any cached session and saved fallback cursor for `(peer, scope)`.
    Remove,
    /// Terminate the current bounded fallback session and persist `next_after` so the next round
    /// resumes past the 64-page prefix rather than restarting at `None`.
    ExhaustedFallback {
        /// Last key inspected in the 64th `FallbackPage::More` page.
        next_after: Did,
    },
    /// Save or replace the cached session phase for `(peer, scope)`.
    Store {
        /// Remote snapshot fingerprint bound to `phase`.
        remote_fingerprint: SetFingerprint,
        /// Updated peeling or cursor-paged fallback phase.
        phase: SessionPhase,
        /// Monotonic timestamp (milliseconds) of this frontier advance.
        updated_at_ms: u128,
    },
}

/// Result of [`precheck_sketch`]: settles empty, unsolicited, duplicate, evicted, and continuation
/// cases purely before the shell touches storage I/O.
pub(super) enum SketchPrecheck {
    /// Settle immediately without reading local storage: apply `session` and return `reply`.
    Settled {
        /// Session cache update to apply.
        session: SessionEffect,
        /// Immediate wire reply (`None` when converged, unsolicited, or duplicate).
        reply: Option<EntryReconcileRequest>,
    },
    /// Continuation window (`start_index > 0`) matched the cached decoder; peel directly without
    /// rescanning the full local entry set.
    ResumeCachedSymbols {
        /// Cloned active decoder at frontier `start_index`.
        decoder: Box<RibltDecoder>,
        /// Window start index (`== decoder.symbols_ingested()`).
        start_index: u8,
    },
    /// Round-0 symbol sketch (`start_index == 0`) or session-authorized `FallbackItems` page
    /// requires reading the local `(key, digest)` set from storage before pure evaluation.
    NeedsLocalItems {
        /// Remaining fallback page budget when evaluating an authorized `FallbackPage`.
        fallback_pages_remaining: Option<u16>,
    },
}

/// Pure output of evaluating one symbol window or fallback page.
pub(super) struct ReconcileRoundPlan {
    /// Session cache mutation to commit.
    pub(super) session: SessionEffect,
    /// Candidate remote items (`remote \ local` or fallback page slice) whose keys the shell
    /// checks against live local storage slots.
    pub(super) candidates: Vec<ReconcileItem>,
    /// Next protocol continuation state once wanted keys are filtered.
    pub(super) continuation: ReconcileContinuation,
}

/// Pure plan produced by [`plan_affine_republish`] from an immutable storage + topology snapshot.
pub(super) struct AffineRepublishPlan {
    /// Locally-owned `(placement_key, coalesced_entry)` slots that need a local CRDT join.
    pub(super) local_joins: Vec<(Did, Entry)>,
    /// Direct `EntrySync::Push` actions for non-connected or handoff targets.
    pub(super) remote_actions: PeerRingAction,
    /// Canonical `(placement_key, digest)` sets to reconcile via RIBLT per connected VNode peer.
    pub(super) sketches: BTreeMap<Did, Vec<ReconcileItem>>,
}

/// Construct a [`SessionEffect::Store`] initializing cursor-paged `Fallback` from `expected_after`.
const fn store_initial_fallback(
    remote_fingerprint: SetFingerprint,
    expected_after: Option<Did>,
    updated_at_ms: u128,
) -> SessionEffect {
    SessionEffect::Store {
        remote_fingerprint,
        phase: SessionPhase::Fallback {
            expected_after,
            pages_remaining: MAX_RECONCILE_FALLBACK_PAGES,
        },
        updated_at_ms,
    }
}

/// Return whether `candidate` outranks `incumbent` for canonical ownership of `candidate.key`
/// (`Law (Canonical slot witness)`):
/// 1. Smaller clockwise affine offset `(key - entry_did)` wins, so the primary home carrier
///    (`entry_did == key`, distance `0`) always beats rotated replicas (`i >= 1`), and distinct
///    coset carriers (`d_1 != d_2`) never flip slot priority when their payloads mutate.
/// 2. Equal `entry_did` breaks ties deterministically by lexicographically greater `digest`.
fn prefers_slot_item(candidate: &ReconcileItem, incumbent: &ReconcileItem) -> bool {
    match (candidate.key - candidate.entry_did).cmp(&(incumbent.key - incumbent.entry_did)) {
        std::cmp::Ordering::Less => true,
        std::cmp::Ordering::Greater => false,
        std::cmp::Ordering::Equal => candidate.digest > incumbent.digest,
    }
}

/// Insert `item` into `by_key`, breaking rare affine-coset key collisions deterministically via
/// [`prefers_slot_item`] (`Law (Canonical slot witness)`).
pub(super) fn insert_canonical_item(
    by_key: &mut BTreeMap<Did, ReconcileItem>,
    item: ReconcileItem,
) {
    by_key
        .entry(item.key)
        .and_modify(|cur| {
            if prefers_slot_item(&item, cur) {
                *cur = item;
            }
        })
        .or_insert(item);
}

/// Canonicalize items to at most one [`ReconcileItem`] per placement `key: Did`, ordered strictly
/// ascending by `key` (protecting `SetFingerprint` and `FallbackItems` against coset collisions).
pub(super) fn unique_items_by_key(
    items: impl IntoIterator<Item = ReconcileItem>,
) -> Vec<ReconcileItem> {
    let mut by_key = BTreeMap::<Did, ReconcileItem>::new();
    for item in items {
        insert_canonical_item(&mut by_key, item);
    }
    by_key.into_values().collect()
}

/// Build the initial round-0 [`EntryReconcileSketch`] for `scope` over `items` (`None` when empty).
pub(crate) fn build_initial_reconcile_sketch(
    scope: ReconcileScope,
    items: impl IntoIterator<Item = ReconcileItem>,
) -> Option<EntryReconcileSketch> {
    let mut encoder = RibltEncoder::from_items(unique_items_by_key(items));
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

/// Build an [`EntryReconcileRequest`] switching monotonically to `FallbackItems` at `after` (pure).
fn fallback_from_cursor_request(
    scope: ReconcileScope,
    target_fingerprint: SetFingerprint,
    after: Option<Did>,
) -> Result<EntryReconcileRequest> {
    Ok(EntryReconcileRequest {
        scope,
        target_fingerprint,
        wanted_keys: WantedKeys::try_from_vec(Vec::new())?,
        continuation: ReconcileContinuation::FallbackItems { after },
    })
}

/// Build an [`EntryReconcileRequest`] iff there are wanted keys to fetch or further rounds to run.
pub(super) fn build_request_if_needed(
    scope: ReconcileScope,
    target_fingerprint: SetFingerprint,
    wanted_keys: WantedKeys,
    continuation: ReconcileContinuation,
) -> Option<EntryReconcileRequest> {
    let needs_message =
        !wanted_keys.is_empty() || !matches!(continuation, ReconcileContinuation::Complete);
    needs_message.then_some(EntryReconcileRequest {
        scope,
        target_fingerprint,
        wanted_keys,
        continuation,
    })
}

/// Choose the next [`ReconcileContinuation`] window size after stalling at `symbols_ingested`.
fn next_continuation(symbols_ingested: u32) -> ReconcileContinuation {
    /// Minimum symbol batch requested after round 0 stalls.
    const MIN_GROWTH_WINDOW: usize = 16;
    const _: () = assert!(MIN_GROWTH_WINDOW <= MAX_RECONCILE_WINDOW_SYMBOLS);
    // Once `symbols_ingested` reaches 256, `u8::try_from` fails by type construction (`0..=255`),
    // transitioning monotonically to cursor-paged `FallbackItems`.
    let Ok(next_index) = u8::try_from(symbols_ingested) else {
        return ReconcileContinuation::FallbackItems { after: None };
    };
    let ingested = usize::from(next_index);
    let remaining = MAX_RIBLT_TOTAL_SYMBOLS - ingested;
    let grown = ingested
        .saturating_mul(3)
        .clamp(MIN_GROWTH_WINDOW, MAX_RECONCILE_WINDOW_SYMBOLS)
        .min(remaining);
    match u8::try_from(grown).ok().and_then(WindowCount::new) {
        Some(count) => ReconcileContinuation::MoreSymbols { next_index, count },
        None => ReconcileContinuation::FallbackItems { after: None },
    }
}

/// Purely classify an inbound `FallbackPage` against `sessions` before reading local storage.
///
/// Law (Stateful Monotonic Fallback):
/// - Unsolicited `Fallback` frames without an active session are settled immediately with `None`
///   (zero storage reads, zero wire replies).
/// - In `SessionPhase::Fallback`, `page.items()[0].key` must strictly advance past `expected_after`
///   and `pages_remaining > 0`; duplicate or non-advancing pages settle silently with `None`.
fn precheck_fallback(
    sessions: &ReconcileSessions,
    session_key: &(Did, ReconcileScope),
    page: &FallbackPage,
) -> SketchPrecheck {
    let Some(active) = sessions.get_active(session_key) else {
        return SketchPrecheck::Settled {
            session: SessionEffect::Unchanged,
            reply: None,
        };
    };
    match &active.phase {
        SessionPhase::Peeling(_) => SketchPrecheck::NeedsLocalItems {
            fallback_pages_remaining: Some(MAX_RECONCILE_FALLBACK_PAGES),
        },
        SessionPhase::Fallback {
            expected_after,
            pages_remaining,
        } => {
            if *pages_remaining == 0 {
                return SketchPrecheck::Settled {
                    session: SessionEffect::Remove,
                    reply: None,
                };
            }
            let first_key = page.items().first().map(|item| item.key);
            let is_initial_resumed_page = *pages_remaining == MAX_RECONCILE_FALLBACK_PAGES;
            if !is_initial_resumed_page
                && expected_after.is_some_and(|cursor| first_key.is_none_or(|k| k <= cursor))
            {
                return SketchPrecheck::Settled {
                    session: SessionEffect::Unchanged,
                    reply: None,
                };
            }
            SketchPrecheck::NeedsLocalItems {
                fallback_pages_remaining: Some(*pages_remaining),
            }
        }
    }
}

/// Purely classify an inbound sketch against `sessions` before performing any storage reads.
///
/// Law (No Non-Terminal Absorbing Stutter): when `start_index == 0` repeats for an unexpired
/// active session (`now_ms - updated_at_ms < RECONCILE_SESSION_IDLE_TTL_MS`), `precheck_sketch`
/// preserves the cached frontier (`SessionEffect::Unchanged`) **and** re-emits the pending
/// continuation request (`MoreSymbols` or `FallbackItems`), ensuring both in-flight continuation
/// safety (`0, 4, 0, 20`) and single-loss recovery under periodic offers.
pub(super) fn precheck_sketch(
    sessions: &ReconcileSessions,
    session_key: &(Did, ReconcileScope),
    sketch: &EntryReconcileSketch,
    now_ms: u128,
) -> Result<SketchPrecheck> {
    if sketch.fingerprint.is_empty_set() {
        return Ok(SketchPrecheck::Settled {
            session: SessionEffect::Remove,
            reply: None,
        });
    }
    match &sketch.payload {
        ReconcilePayload::Fallback(page) => Ok(precheck_fallback(sessions, session_key, page)),
        ReconcilePayload::Symbols { start_index, .. } => {
            if *start_index == 0 {
                if let Some(active) = sessions.get_active(session_key) {
                    let is_fresh =
                        now_ms.saturating_sub(active.updated_at_ms) < RECONCILE_SESSION_IDLE_TTL_MS;
                    if is_fresh && active.remote_fingerprint == sketch.fingerprint {
                        let pending = match &active.phase {
                            SessionPhase::Peeling(decoder) if decoder.symbols_ingested() > 0 => {
                                Some(next_continuation(decoder.symbols_ingested()))
                            }
                            SessionPhase::Fallback {
                                expected_after,
                                pages_remaining,
                            } if *pages_remaining > 0 => {
                                Some(ReconcileContinuation::FallbackItems {
                                    after: *expected_after,
                                })
                            }
                            _ => None,
                        };
                        if let Some(continuation) = pending {
                            let reply = build_request_if_needed(
                                sketch.scope,
                                sketch.fingerprint,
                                WantedKeys::try_from_vec(Vec::new())?,
                                continuation,
                            );
                            return Ok(SketchPrecheck::Settled {
                                session: SessionEffect::Unchanged,
                                reply,
                            });
                        }
                    }
                }
                return Ok(SketchPrecheck::NeedsLocalItems {
                    fallback_pages_remaining: None,
                });
            }
            let resume_after = sessions.fallback_cursor(session_key);
            let Some(active) = sessions.get_active(session_key) else {
                return Ok(SketchPrecheck::Settled {
                    session: store_initial_fallback(sketch.fingerprint, resume_after, now_ms),
                    reply: Some(fallback_from_cursor_request(
                        sketch.scope,
                        sketch.fingerprint,
                        resume_after,
                    )?),
                });
            };
            if active.remote_fingerprint != sketch.fingerprint {
                return Ok(SketchPrecheck::Settled {
                    session: store_initial_fallback(sketch.fingerprint, resume_after, now_ms),
                    reply: Some(fallback_from_cursor_request(
                        sketch.scope,
                        sketch.fingerprint,
                        resume_after,
                    )?),
                });
            }
            let SessionPhase::Peeling(decoder) = &active.phase else {
                return Ok(SketchPrecheck::Settled {
                    session: SessionEffect::Unchanged,
                    reply: None,
                });
            };
            if decoder.local_fingerprint() == sketch.fingerprint {
                return Ok(SketchPrecheck::Settled {
                    session: SessionEffect::Remove,
                    reply: None,
                });
            }
            let ingested = decoder.symbols_ingested();
            let start_u32 = u32::from(*start_index);
            if start_u32 < ingested {
                return Ok(SketchPrecheck::Settled {
                    session: SessionEffect::Unchanged,
                    reply: None,
                });
            }
            if start_u32 > ingested {
                return Err(Error::InvalidMessage(format!(
                    "RIBLT symbol window start_index {start_index} jumps ahead of {ingested}"
                )));
            }
            Ok(SketchPrecheck::ResumeCachedSymbols {
                decoder: decoder.clone(),
                start_index: *start_index,
            })
        }
    }
}

/// Purely evaluate one symbol window (`start_index == 0` or resumed `start_index > 0`) on `decoder`.
pub(super) fn evaluate_symbol_round(
    mut decoder: Box<RibltDecoder>,
    start_index: u8,
    symbols: &[CodedSymbol],
    remote_fingerprint: SetFingerprint,
    resume_after: Option<Did>,
    now_ms: u128,
) -> ReconcileRoundPlan {
    match decoder.ingest_window(u32::from(start_index), symbols, remote_fingerprint) {
        Ok(DecodeOutcome::Converged) => ReconcileRoundPlan {
            session: SessionEffect::Remove,
            candidates: decoder.remote_only().iter().copied().collect(),
            continuation: ReconcileContinuation::Complete,
        },
        Ok(DecodeOutcome::Incomplete { symbols_ingested }) => {
            let continuation = match next_continuation(symbols_ingested) {
                ReconcileContinuation::FallbackItems { .. } => {
                    ReconcileContinuation::FallbackItems {
                        after: resume_after,
                    }
                }
                other => other,
            };
            let session = match continuation {
                ReconcileContinuation::MoreSymbols { .. } => SessionEffect::Store {
                    remote_fingerprint,
                    phase: SessionPhase::Peeling(decoder),
                    updated_at_ms: now_ms,
                },
                ReconcileContinuation::FallbackItems { after } => {
                    store_initial_fallback(remote_fingerprint, after, now_ms)
                }
                ReconcileContinuation::Complete => SessionEffect::Remove,
            };
            ReconcileRoundPlan {
                session,
                candidates: Vec::new(),
                continuation,
            }
        }
        // Corrupted stream or 64-bit checksum false-peel collision: switch monotonically to paged
        // `FallbackItems` so reconciliation terminates accurately.
        Err(_) => ReconcileRoundPlan {
            session: store_initial_fallback(remote_fingerprint, resume_after, now_ms),
            candidates: Vec::new(),
            continuation: ReconcileContinuation::FallbackItems {
                after: resume_after,
            },
        },
    }
}

/// Purely evaluate an authorized [`FallbackPage`] once `local_items` have been read (`None` when
/// fingerprints match), advancing the monotonic cursor and decrementing `pages_remaining`.
pub(super) fn evaluate_fallback_page(
    local_items: Vec<ReconcileItem>,
    remote_fingerprint: SetFingerprint,
    page: &FallbackPage,
    pages_remaining: u16,
    now_ms: u128,
) -> Option<ReconcileRoundPlan> {
    if SetFingerprint::of_items(local_items) == remote_fingerprint {
        return None;
    }
    let candidates = page.items().to_vec();
    match page {
        FallbackPage::Last(_) => Some(ReconcileRoundPlan {
            session: SessionEffect::Remove,
            candidates,
            continuation: ReconcileContinuation::Complete,
        }),
        FallbackPage::More(items) => {
            if pages_remaining <= 1 {
                Some(ReconcileRoundPlan {
                    session: SessionEffect::ExhaustedFallback {
                        next_after: items.last_key(),
                    },
                    candidates,
                    continuation: ReconcileContinuation::Complete,
                })
            } else {
                let cursor = Some(items.last_key());
                Some(ReconcileRoundPlan {
                    session: SessionEffect::Store {
                        remote_fingerprint,
                        phase: SessionPhase::Fallback {
                            expected_after: cursor,
                            pages_remaining: pages_remaining - 1,
                        },
                        updated_at_ms: now_ms,
                    },
                    candidates,
                    continuation: ReconcileContinuation::FallbackItems { after: cursor },
                })
            }
        }
    }
}

/// Insert `placed` into `by_slot`, retaining the canonical carrier with smaller clockwise affine
/// offset `(key - entry.did)` so at most one [`PlacedEntry`] is emitted per slot.
fn insert_canonical_placed<K: Ord>(
    by_slot: &mut BTreeMap<K, PlacedEntry>,
    slot: K,
    placed: PlacedEntry,
) {
    by_slot
        .entry(slot)
        .and_modify(|cur| {
            if (placed.key - placed.entry.did) < (cur.key - cur.entry.did) {
                *cur = placed.clone();
            }
        })
        .or_insert(placed);
}

/// Purely partition `Data` republication into local slot joins, direct `Push` actions, and RIBLT
/// sketches under one atomic [`StorageTargetSnapshot`].
pub(super) fn plan_affine_republish(
    snapshot: &StorageTargetSnapshot,
    by_placement: &BTreeMap<Did, Entry>,
    coalesced: &[Entry],
    connected_peers: &BTreeSet<Did>,
    redundancy: u16,
) -> Result<AffineRepublishPlan> {
    let mut local_joins = Vec::new();
    let mut remote_pushes: BTreeMap<(StorageSyncDestination, Did), PlacedEntry> = BTreeMap::new();
    let mut sketches: BTreeMap<Did, BTreeMap<Did, ReconcileItem>> = BTreeMap::new();

    for entry in coalesced {
        if entry.kind.replication(redundancy) <= 1 {
            continue;
        }
        let placements = entry.did.rotate_affine(redundancy)?;
        let targets: Vec<(Did, StorageSyncTarget)> = placements
            .into_iter()
            .map(|key| (key, snapshot.target_for(key)))
            .collect();
        let owns_local = targets
            .iter()
            .any(|(_, target)| matches!(target, StorageSyncTarget::Local));

        for (placement_key, target) in targets {
            match target {
                StorageSyncTarget::Local => {
                    // Skip slots already occupied by a distinct coset-colliding `Entry::did` or
                    // already holding the exact coalesced state.
                    let should_join = match by_placement.get(&placement_key) {
                        None => true,
                        Some(existing) => existing.did == entry.did && existing != entry,
                    };
                    if should_join {
                        local_joins.push((placement_key, entry.clone()));
                    }
                }
                StorageSyncTarget::Remote(StorageSyncDestination::PhysicalOwner(peer))
                    if owns_local && connected_peers.contains(&peer) =>
                {
                    let item = ReconcileItem::of_entry(placement_key, entry)?;
                    insert_canonical_item(sketches.entry(peer).or_default(), item);
                }
                StorageSyncTarget::Remote(destination) => {
                    insert_canonical_placed(
                        &mut remote_pushes,
                        (destination, placement_key),
                        PlacedEntry::new(placement_key, entry.clone()),
                    );
                }
            }
        }
    }
    let actions: Vec<PeerRingAction> = remote_pushes
        .into_iter()
        .map(|((destination, _), placed)| {
            PeerRingAction::sync_entries_for_repair(destination, vec![placed])
        })
        .collect();
    let flat_sketches = sketches
        .into_iter()
        .map(|(peer, map)| (peer, map.into_values().collect()))
        .collect();
    Ok(AffineRepublishPlan {
        local_joins,
        remote_actions: PeerRingAction::from(actions),
        sketches: flat_sketches,
    })
}

/// Purely compute the receiver's local `AffineStorage` item set shared with `peer`
/// (`Law (Symmetric scope agreement)`).
pub(super) fn compute_local_affine_items(
    snapshot: &StorageTargetSnapshot,
    by_placement: &BTreeMap<Did, Entry>,
    coalesced: &[Entry],
    peer: Did,
    redundancy: u16,
) -> Result<Vec<ReconcileItem>> {
    let peer_target = StorageSyncTarget::Remote(StorageSyncDestination::PhysicalOwner(peer));
    let mut items = Vec::new();
    for entry in coalesced {
        if entry.kind.replication(redundancy) <= 1 {
            continue;
        }
        let placements = entry.did.rotate_affine(redundancy)?;
        if !placements
            .iter()
            .any(|&k| snapshot.target_for(k) == peer_target)
        {
            continue;
        }
        for placement_key in placements {
            if snapshot.target_for(placement_key) == StorageSyncTarget::Local {
                if let Some(held) = by_placement.get(&placement_key) {
                    items.push(ReconcileItem::of_entry(placement_key, held)?);
                }
            }
        }
    }
    Ok(unique_items_by_key(items))
}

/// Purely compute `(copies, next_items)` answering an `AffineStorage` request from `requester`.
pub(super) fn compute_affine_answer(
    snapshot: &StorageTargetSnapshot,
    coalesced: &[Entry],
    requester: Did,
    redundancy: u16,
    wanted_keys: &[Did],
    need_items: bool,
) -> Result<(Vec<PlacedEntry>, Vec<ReconcileItem>)> {
    let wanted_set: BTreeSet<Did> = wanted_keys.iter().copied().collect();
    let requester_target =
        StorageSyncTarget::Remote(StorageSyncDestination::PhysicalOwner(requester));
    let mut copies = BTreeMap::<Did, PlacedEntry>::new();
    let mut items = BTreeMap::<Did, ReconcileItem>::new();

    for entry in coalesced {
        if entry.kind.replication(redundancy) <= 1 {
            continue;
        }
        let placements = entry.did.rotate_affine(redundancy)?;
        let owns_local = placements
            .iter()
            .any(|&k| matches!(snapshot.target_for(k), StorageSyncTarget::Local));
        for placement_key in placements {
            if snapshot.target_for(placement_key) != requester_target {
                continue;
            }
            if wanted_set.contains(&placement_key) {
                insert_canonical_placed(
                    &mut copies,
                    placement_key,
                    PlacedEntry::new(placement_key, entry.clone()),
                );
            }
            if need_items && owns_local {
                let item = ReconcileItem::of_entry(placement_key, entry)?;
                insert_canonical_item(&mut items, item);
            }
        }
    }
    Ok((
        copies.into_values().collect(),
        items.into_values().collect(),
    ))
}

/// Purely build one strictly key-ascending [`FallbackPage`] after `after` (wrapping once to `None`
/// when `after = Some(cursor)` lies at or past the last live item after set shrinkage).
fn build_fallback_page_sketch(
    scope: ReconcileScope,
    after: Option<Did>,
    items: Vec<ReconcileItem>,
) -> Option<EntryReconcileSketch> {
    let distinct = unique_items_by_key(items);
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

/// Purely build the next [`EntryReconcileSketch`] answering `continuation`.
pub(super) fn build_continuation_sketch(
    scope: ReconcileScope,
    target_fingerprint: SetFingerprint,
    continuation: ReconcileContinuation,
    items: Vec<ReconcileItem>,
) -> Option<EntryReconcileSketch> {
    if items.is_empty() {
        return None;
    }
    match continuation {
        ReconcileContinuation::Complete => None,
        ReconcileContinuation::FallbackItems { after } => {
            build_fallback_page_sketch(scope, after, items)
        }
        ReconcileContinuation::MoreSymbols { next_index, count } => {
            let distinct = unique_items_by_key(items);
            let mut encoder = RibltEncoder::from_items(distinct.iter().copied());
            let fingerprint = encoder.fingerprint();
            if fingerprint != target_fingerprint {
                // Concurrent local mutation invalidated the rateless snapshot; switch monotonically
                // to cursor-paged `FallbackItems` instead of restarting `(0, 4)` so two mutating
                // peers can never ping-pong.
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

#[cfg(test)]
#[path = "reconcile_model_tests.rs"]
mod tests;
