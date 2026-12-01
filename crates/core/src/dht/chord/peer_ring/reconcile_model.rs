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
use crate::dht::storage::StorageSyncTarget;
use crate::dht::storage::StorageTargetSnapshot;
use crate::dht::Did;
use crate::dht::PeerRingAction;
use crate::dht::StorageSyncDestination;
use crate::error::Error;
use crate::error::Result;
use crate::message::EntryReconcileRequest;
use crate::message::EntryReconcileSketch;
use crate::message::FallbackPage;
use crate::message::NonEmptyAscItems;
use crate::message::ReconcileContinuation;
use crate::message::ReconcilePayload;
use crate::message::ReconcileScope;
use crate::message::SymbolWindow;
use crate::message::WantedKeys;
use crate::message::WindowCount;
use crate::message::INITIAL_RECONCILE_SYMBOLS;
use crate::message::MAX_RECONCILE_FALLBACK_ITEMS;
use crate::message::MAX_RECONCILE_WINDOW_SYMBOLS;

/// Maximum concurrent multi-round reconciliation decoder sessions retained per [`super::PeerRing`].
const MAX_RECONCILE_SESSIONS: usize = 64;

/// Active multi-round rateless decoder pinned to a specific remote [`SetFingerprint`].
#[derive(Clone, Debug)]
struct ActiveDecoder {
    /// Remote set fingerprint announced in round 0.
    remote_fingerprint: SetFingerprint,
    /// Heap-boxed stateful peeling decoder accumulating contiguous symbol windows.
    decoder: Box<RibltDecoder>,
}

/// Bounded FIFO cache of multi-round RIBLT decoder states keyed by `(peer, scope)`.
#[derive(Debug, Default)]
pub(super) struct ReconcileSessions {
    /// Active decoder map keyed by `(peer, scope)`.
    entries: BTreeMap<(Did, ReconcileScope), ActiveDecoder>,
    /// Insertion-order queue used to evict the oldest session at [`MAX_RECONCILE_SESSIONS`].
    order: VecDeque<(Did, ReconcileScope)>,
}

impl ReconcileSessions {
    /// Drop all active reconciliation sessions associated with `peer`.
    pub(super) fn remove_peer(&mut self, peer: Did) {
        for scope in [ReconcileScope::AffineStorage, ReconcileScope::RelayChain] {
            self.remove(&(peer, scope));
        }
    }

    /// Remove the active decoder session for `key`, if present.
    fn remove(&mut self, key: &(Did, ReconcileScope)) {
        if self.entries.remove(key).is_some() {
            self.order.retain(|existing| existing != key);
        }
    }

    /// Apply a pure [`SessionEffect`] produced by [`evaluate_symbol_round`] or [`precheck_sketch`].
    pub(super) fn apply(&mut self, key: (Did, ReconcileScope), effect: SessionEffect) {
        match effect {
            SessionEffect::Unchanged => {}
            SessionEffect::Remove => self.remove(&key),
            SessionEffect::Store {
                remote_fingerprint,
                decoder,
            } => self.put(key, remote_fingerprint, decoder),
        }
    }

    /// Take a clone of the cached decoder when `start_index > 0` matches the expected frontier,
    /// leaving mutation to [`Self::apply`] after pure evaluation completes.
    fn get_active(&self, key: &(Did, ReconcileScope)) -> Option<&ActiveDecoder> {
        self.entries.get(key)
    }

    /// Store `decoder` under `key`, evicting the oldest session if at [`MAX_RECONCILE_SESSIONS`].
    fn put(
        &mut self,
        key: (Did, ReconcileScope),
        remote_fingerprint: SetFingerprint,
        decoder: Box<RibltDecoder>,
    ) {
        self.remove(&key);
        while self.entries.len() >= MAX_RECONCILE_SESSIONS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.order.push_back(key);
        self.entries.insert(key, ActiveDecoder {
            remote_fingerprint,
            decoder,
        });
    }
}

/// Pure session-table mutation returned by pure model functions for the shell to commit.
pub(super) enum SessionEffect {
    /// Leave the cached session entry untouched (e.g. duplicate earlier window).
    Unchanged,
    /// Remove any cached session for `(peer, scope)`.
    Remove,
    /// Save or replace the cached decoder for `(peer, scope)`.
    Store {
        /// Remote snapshot fingerprint bound to `decoder`.
        remote_fingerprint: SetFingerprint,
        /// Updated peeling decoder awaiting the next window.
        decoder: Box<RibltDecoder>,
    },
}

/// Result of [`precheck_sketch`]: settles empty, invalid, duplicate, evicted, and continuation
/// cases purely before the shell touches storage I/O.
pub(super) enum SketchPrecheck {
    /// Settle immediately without reading local storage: apply `session` and return `reply`.
    Settled {
        /// Session cache update to apply.
        session: SessionEffect,
        /// Immediate wire reply (`None` when converged or duplicate).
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
    /// Round-0 symbol sketch (`start_index == 0`) or `FallbackItems` page requires reading the
    /// local `(key, digest)` set from storage before pure evaluation.
    NeedsLocalItems,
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

/// Build an [`EntryReconcileRequest`] switching monotonically to page-0 `FallbackItems` (pure).
fn fallback_from_start_request(
    scope: ReconcileScope,
    target_fingerprint: SetFingerprint,
) -> Result<EntryReconcileRequest> {
    Ok(EntryReconcileRequest {
        scope,
        target_fingerprint,
        wanted_keys: WantedKeys::try_from_vec(Vec::new())?,
        continuation: ReconcileContinuation::FallbackItems { after: None },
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

/// Purely classify an inbound sketch against `sessions` before performing any storage reads.
///
/// Non-emptiness, length caps, `u8` index range, and strict ascending fallback key order are
/// already guaranteed by [`EntryReconcileSketch`]'s wire types (`|Rep| == |Spec|`).
pub(super) fn precheck_sketch(
    sessions: &ReconcileSessions,
    session_key: &(Did, ReconcileScope),
    sketch: &EntryReconcileSketch,
) -> Result<SketchPrecheck> {
    if sketch.fingerprint.is_empty_set() {
        return Ok(SketchPrecheck::Settled {
            session: SessionEffect::Remove,
            reply: None,
        });
    }
    match &sketch.payload {
        ReconcilePayload::Fallback(_) => Ok(SketchPrecheck::NeedsLocalItems),
        ReconcilePayload::Symbols { start_index, .. } => {
            if *start_index == 0 {
                if let Some(active) = sessions.get_active(session_key) {
                    if active.remote_fingerprint == sketch.fingerprint
                        && active.decoder.symbols_ingested() > 0
                    {
                        // Duplicate round-0 offer for the same active snapshot while multi-round
                        // peeling is already in flight: ignore without resetting the decoder so
                        // in-flight continuations (`4, 20, ...`) are not rejected.
                        return Ok(SketchPrecheck::Settled {
                            session: SessionEffect::Unchanged,
                            reply: None,
                        });
                    }
                }
                return Ok(SketchPrecheck::NeedsLocalItems);
            }
            let Some(active) = sessions.get_active(session_key) else {
                return Ok(SketchPrecheck::Settled {
                    session: SessionEffect::Unchanged,
                    reply: Some(fallback_from_start_request(
                        sketch.scope,
                        sketch.fingerprint,
                    )?),
                });
            };
            if active.remote_fingerprint != sketch.fingerprint {
                return Ok(SketchPrecheck::Settled {
                    session: SessionEffect::Remove,
                    reply: Some(fallback_from_start_request(
                        sketch.scope,
                        sketch.fingerprint,
                    )?),
                });
            }
            if active.decoder.local_fingerprint() == sketch.fingerprint {
                return Ok(SketchPrecheck::Settled {
                    session: SessionEffect::Remove,
                    reply: None,
                });
            }
            let ingested = active.decoder.symbols_ingested();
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
                decoder: active.decoder.clone(),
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
) -> ReconcileRoundPlan {
    match decoder.ingest_window(u32::from(start_index), symbols, remote_fingerprint) {
        Ok(DecodeOutcome::Converged) => ReconcileRoundPlan {
            session: SessionEffect::Remove,
            candidates: decoder.remote_only().iter().copied().collect(),
            continuation: ReconcileContinuation::Complete,
        },
        Ok(DecodeOutcome::Incomplete { symbols_ingested }) => {
            let continuation = next_continuation(symbols_ingested);
            let session = if matches!(continuation, ReconcileContinuation::MoreSymbols { .. }) {
                SessionEffect::Store {
                    remote_fingerprint,
                    decoder,
                }
            } else {
                SessionEffect::Remove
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
            session: SessionEffect::Remove,
            candidates: Vec::new(),
            continuation: ReconcileContinuation::FallbackItems { after: None },
        },
    }
}

/// Purely evaluate a [`FallbackPage`] once `local_items` have been read (`None` when fingerprints match).
pub(super) fn evaluate_fallback_page(
    local_items: Vec<ReconcileItem>,
    remote_fingerprint: SetFingerprint,
    page: &FallbackPage,
) -> Option<ReconcileRoundPlan> {
    if SetFingerprint::of_items(local_items) == remote_fingerprint {
        return None;
    }
    Some(ReconcileRoundPlan {
        session: SessionEffect::Remove,
        candidates: page.items().to_vec(),
        continuation: page.next_continuation(),
    })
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

/// Purely build one strictly key-ascending [`FallbackPage`] after `after`.
fn build_fallback_page_sketch(
    scope: ReconcileScope,
    after: Option<Did>,
    items: Vec<ReconcileItem>,
) -> Option<EntryReconcileSketch> {
    let distinct = unique_items_by_key(items);
    let fingerprint = SetFingerprint::of_items(distinct.iter().copied());
    let mut page: Vec<ReconcileItem> = distinct
        .into_iter()
        .filter(|item| after.is_none_or(|cursor| item.key > cursor))
        .take(MAX_RECONCILE_FALLBACK_ITEMS + 1)
        .collect();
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
