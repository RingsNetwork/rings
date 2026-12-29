#![deny(missing_docs)]

//! Deferred reconciliation session commit, per-session revision fencing, and fallback-cursor
//! rollback bookkeeping shared between [`super::relay_repair`] and [`super::reconcile_cooldowns`].

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::cooldown_table::CancelPendingOutcome;
use super::cooldown_table::CooldownSample;
use super::cooldown_table::SendAdmissionToken;
use super::reconcile_cooldowns::ReconcileCooldowns;
use super::reconcile_model;
use super::reconcile_model::ReconcileSessions;
use super::reconcile_model::SessionEffect;
use super::reconcile_model::SessionPhase;
use super::reconcile_model::SketchPrecheck;
use super::reconcile_model::MAX_RECONCILE_FALLBACK_PAGES;
use super::reconcile_model::RECONCILE_SESSION_IDLE_TTL_MS;
use super::PeerRing;
use crate::algebra::SetFingerprint;
use crate::dht::reconcile::EntryReconcileSketch;
use crate::dht::reconcile::ReconcilePayload;
use crate::dht::reconcile::ReconcileScope;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;

/// Inner state for [`PeerTransitionGuard`], unregistered from `ReconcileCooldowns` when the last
/// clone drops.
struct PeerTransitionGuardInner {
    /// Owning ring whose `reconcile_cooldowns` holds this watcher registration.
    ring: Arc<PeerRing>,
    /// Observed peer identity.
    peer: Did,
    /// Unique watcher registration ID for O(1)-per-peer removal on drop.
    id: u64,
    /// Set to `true` atomically under `reconcile_cooldowns` if `peer` transitions.
    invalidated: Arc<AtomicBool>,
}

impl Drop for PeerTransitionGuardInner {
    fn drop(&mut self) {
        if let Ok(mut cooldowns) = self.ring.reconcile_cooldowns.lock() {
            cooldowns.unwatch_peer_transitions(self.peer, self.id);
        }
    }
}

/// Cloneable RAII guard tracking whether `peer` underwent a topology transition while an
/// operation or detached transfer was in flight, pinning `peer`'s epoch against FIFO eviction.
#[derive(Clone)]
pub(crate) struct PeerTransitionGuard {
    /// Shared inner registration dropped once every holder finishes.
    inner: Arc<PeerTransitionGuardInner>,
}

impl PeerTransitionGuard {
    /// Construct a new cloneable [`PeerTransitionGuard`] backed by `rings_runtime::shared`.
    pub(super) fn new(
        ring: Arc<PeerRing>,
        peer: Did,
        id: u64,
        invalidated: Arc<AtomicBool>,
    ) -> Self {
        Self {
            inner: rings_runtime::shared(PeerTransitionGuardInner {
                ring,
                peer,
                id,
                invalidated,
            }),
        }
    }

    /// Return whether `peer` transitioned since this guard was created.
    pub(crate) fn is_invalidated(&self) -> bool {
        self.inner.invalidated.load(Ordering::Acquire)
    }
}

/// Outcome of expiring stale/invalidated pending cursor transitions for one session key.
pub(super) struct ExpireCursorOutcome {
    /// Cancelled tail transition to roll back in `ReconcileSessions`, if any.
    pub(super) expired_tail: Option<PendingCursorTransition>,
    /// Newest `ADMITTED` transition drained as confirmed plus whether the chain is now empty.
    pub(super) last_confirmed: Option<(PendingCursorTransition, bool)>,
    /// Every cancelled `send_id` whose provisional divergent-pull cooldowns must be revoked.
    pub(super) cancelled_send_ids: Vec<u64>,
}

/// Preserve `fallback_pages` when `confirmed` shares `target_fingerprint`; otherwise reset to
/// [`MAX_RECONCILE_FALLBACK_PAGES`] so shrunk-snapshot wraparound stays eligible.
fn confirmed_budget_for_fingerprint(
    confirmed: Option<ActiveFallbackSnapshot>,
    target_fingerprint: SetFingerprint,
    fallback_pages: u16,
) -> u16 {
    if confirmed.is_some_and(|s| s.remote_fingerprint == target_fingerprint) {
        fallback_pages
    } else {
        MAX_RECONCILE_FALLBACK_PAGES
    }
}

/// Rebase the surviving head of `chain` onto `confirmed.applied_cursor` after draining a confirmed
/// predecessor prefix so cancelling a subsequent overlapping transition restores the newly
/// confirmed frontier rather than an older pre-confirmation cursor.
fn rebase_next_after_confirm(
    confirmed: &PendingCursorTransition,
    chain: &mut [PendingCursorTransition],
) {
    let Some(next) = chain.first_mut() else {
        return;
    };
    next.previous_cursor = confirmed.applied_cursor;
    if let Some(applied) = confirmed.applied_cursor {
        let confirmed_pages = confirmed
            .applied_active_fallback
            .map_or(MAX_RECONCILE_FALLBACK_PAGES, |s| s.pages_remaining);
        if let Some(ref mut snapshot) = next.previous_active_fallback {
            snapshot.expected_after = Some(applied);
            snapshot.pages_remaining = confirmed_budget_for_fingerprint(
                confirmed.applied_active_fallback,
                snapshot.remote_fingerprint,
                confirmed_pages,
            );
        } else {
            next.previous_active_fallback = confirmed.applied_active_fallback;
        }
    } else {
        next.previous_active_fallback = None;
    }
}

/// Ordered per-session chains of pending fallback-cursor transitions paired with a reverse
/// `send_id -> (peer, scope)` lookup index.
#[derive(Debug, Default)]
pub(super) struct PendingCursorChains {
    /// Ordered pending fallback-cursor transitions per `(peer, scope)` (oldest -> newest).
    chains: BTreeMap<(Did, ReconcileScope), Vec<PendingCursorTransition>>,
    /// Reverse index from detached `send_id` to its `(peer, scope)` key for O(log N) confirm/cancel.
    send_keys: BTreeMap<u64, (Did, ReconcileScope)>,
}

impl PendingCursorChains {
    /// Drop all pending chains belonging to any peer in `peers`.
    pub(super) fn clear_peers(&mut self, peers: &BTreeSet<Did>) {
        self.chains.retain(|&(p, _), _| !peers.contains(&p));
        self.send_keys.retain(|_, (p, _)| !peers.contains(p));
    }

    /// Drop all pending chains belonging to `peer`.
    pub(super) fn clear_peer(&mut self, peer: Did) {
        self.chains.retain(|&(p, _), _| p != peer);
        self.send_keys.retain(|_, (p, _)| *p != peer);
    }

    /// Invalidate any pending transition chain for `key` after a confirmed superseding effect.
    pub(super) fn invalidate_key(&mut self, key: (Did, ReconcileScope)) {
        if let Some(chain) = self.chains.remove(&key) {
            for t in chain {
                self.send_keys.remove(&t.send_id);
            }
        }
    }

    /// Return whether `key` currently has an unconfirmed pending cursor transition in flight.
    pub(super) fn has_pending(&self, key: &(Did, ReconcileScope)) -> bool {
        self.chains.get(key).is_some_and(|chain| !chain.is_empty())
    }

    /// Return whether `key` has any non-expired (`age < ttl_ms`) pending cursor transition whose
    /// forwarding hop (if relayed) is still at its captured epoch.
    pub(super) fn has_unexpired_pending(
        &self,
        key: &(Did, ReconcileScope),
        now_ms: u128,
        ttl_ms: u128,
        is_hop_invalidated: impl Fn(Option<(Did, u64)>) -> bool,
    ) -> bool {
        self.chains.get(key).is_some_and(|chain| {
            chain.iter().any(|t| {
                now_ms.saturating_sub(t.recorded_at_ms) < ttl_ms
                    && !is_hop_invalidated(
                        t.token
                            .expected_peer_epoch()
                            .and_then(|fence| fence.secondary),
                    )
            })
        })
    }

    /// Return the last confirmed fallback `(cursor, pages_remaining)` before any currently pending
    /// transition for `key`, or `None` if no pending transition exists for `key`.
    ///
    /// Preserves an initial `expected_after: None` fallback session's budget (`Some((None, Some(64)))`)
    /// distinctly from the absence of an active fallback session (`Some((None, None))`).
    pub(super) fn confirmed_resume_entry(
        &self,
        key: &(Did, ReconcileScope),
    ) -> Option<(Option<Did>, Option<u16>)> {
        self.chains.get(key).and_then(|chain| {
            chain.first().map(|t| {
                let pages = t
                    .previous_active_fallback
                    .filter(|s| s.expected_after == t.previous_cursor)
                    .map(|s| s.pages_remaining)
                    .or_else(|| t.previous_cursor.map(|_| MAX_RECONCILE_FALLBACK_PAGES));
                (t.previous_cursor, pages)
            })
        })
    }

    /// Append a pending transition to `key`'s ordered chain.
    pub(super) fn record(&mut self, key: (Did, ReconcileScope), t: PendingCursorTransition) {
        self.send_keys.insert(t.send_id, key);
        self.chains.entry(key).or_default().push(t);
    }

    /// Confirm `send_id` and invalidate every older pending transition in the same chain,
    /// returning `(key, confirmed_transition, chain_emptied)` so the caller can propagate the
    /// confirmed frontier into `sessions` and `peeling_resume_cursors`.
    pub(super) fn confirm(
        &mut self,
        send_id: u64,
    ) -> Option<((Did, ReconcileScope), PendingCursorTransition, bool)> {
        let key = self.send_keys.remove(&send_id)?;
        let mut last_confirmed: Option<PendingCursorTransition> = None;
        let mut remove_key = false;
        if let Some(chain) = self.chains.get_mut(&key) {
            if let Some(pos) = chain.iter().position(|t| t.send_id == send_id) {
                for older in chain.drain(..=pos) {
                    self.send_keys.remove(&older.send_id);
                    last_confirmed = Some(older);
                }
                if let Some(confirmed) = last_confirmed.as_ref() {
                    rebase_next_after_confirm(confirmed, chain);
                }
            }
            remove_key = chain.is_empty();
        }
        if remove_key {
            self.chains.remove(&key);
        }
        last_confirmed.map(|confirmed| (key, confirmed, remove_key))
    }

    /// Cancel `send_id`: splice `previous_cursor` into its successor if a newer pending transition
    /// follows, or return `(key, removed)` if it is the tail transition.
    pub(super) fn cancel(
        &mut self,
        send_id: u64,
    ) -> Option<((Did, ReconcileScope), PendingCursorTransition)> {
        let key = self.send_keys.remove(&send_id)?;
        let mut result = None;
        let mut remove_key = false;
        if let Some(chain) = self.chains.get_mut(&key) {
            if let Some(pos) = chain.iter().position(|t| t.send_id == send_id) {
                let removed = chain.remove(pos);
                if let Some(next) = chain.get_mut(pos) {
                    next.previous_cursor = removed.previous_cursor;
                    next.previous_active_fallback = removed.previous_active_fallback;
                } else {
                    result = Some((key, removed));
                }
            }
            remove_key = chain.is_empty();
        }
        if remove_key {
            self.chains.remove(&key);
        }
        result
    }

    /// Expire pending transitions for `key` whose age `>= ttl_ms` OR whose forwarding report route
    /// is invalidated (`is_route_invalidated`).
    ///
    /// Cancels each expired/stale-route send's admission token while still `PENDING` so a request
    /// stalled before first-frame admission cannot dispatch after rollback, confirms already
    /// `ADMITTED` sends (returning the newest confirmed `applied_cursor`), and retains already
    /// `FIRST_FRAME_CLAIMED` sends for terminal settlement.
    pub(super) fn expire_for_key(
        &mut self,
        key: (Did, ReconcileScope),
        now_ms: u128,
        ttl_ms: u128,
        is_route_invalidated: impl Fn(Option<(Did, u64)>) -> bool,
    ) -> ExpireCursorOutcome {
        let mut expired_tail = None;
        let mut last_confirmed: Option<PendingCursorTransition> = None;
        let mut cancelled_send_ids = Vec::new();
        let mut remove_key = false;
        if let Some(chain) = self.chains.get_mut(&key) {
            // Any transition whose token is already `ADMITTED` has succeeded on the wire (even if
            // `on_detached_send_admitted` has not yet acquired `reconcile_cooldowns`): treat it
            // and all older entries as confirmed rather than rolling them back.
            if let Some(admitted_pos) = chain.iter().rposition(|t| t.token.is_admitted()) {
                for confirmed in chain.drain(..=admitted_pos) {
                    self.send_keys.remove(&confirmed.send_id);
                    last_confirmed = Some(confirmed);
                }
                if let Some(confirmed) = last_confirmed.as_ref() {
                    rebase_next_after_confirm(confirmed, chain);
                }
            }
            let mut i = 0;
            while let Some(entry) = chain.get(i) {
                let stale = now_ms.saturating_sub(entry.recorded_at_ms) >= ttl_ms
                    || is_route_invalidated(
                        entry
                            .token
                            .expected_peer_epoch()
                            .and_then(|fence| fence.secondary),
                    );
                if stale {
                    match entry.token.cancel_if_pending() {
                        CancelPendingOutcome::Admitted => {
                            for confirmed in chain.drain(..=i) {
                                self.send_keys.remove(&confirmed.send_id);
                                last_confirmed = Some(confirmed);
                            }
                            if let Some(confirmed) = last_confirmed.as_ref() {
                                rebase_next_after_confirm(confirmed, chain);
                            }
                            i = 0;
                            continue;
                        }
                        CancelPendingOutcome::FirstFrameClaimed => {
                            // Irrevocable on the wire: retain in `chain`/`send_keys` until
                            // terminal settlement rather than discarding its cursor progress.
                            i += 1;
                            continue;
                        }
                        CancelPendingOutcome::Cancelled => {
                            let removed = chain.remove(i);
                            self.send_keys.remove(&removed.send_id);
                            cancelled_send_ids.push(removed.send_id);
                            if let Some(next) = chain.get_mut(i) {
                                next.previous_cursor = removed.previous_cursor;
                                next.previous_active_fallback = removed.previous_active_fallback;
                            } else {
                                expired_tail = Some(removed);
                            }
                        }
                    }
                } else {
                    i += 1;
                }
            }
            remove_key = chain.is_empty();
        }
        if remove_key {
            self.chains.remove(&key);
        }
        ExpireCursorOutcome {
            expired_tail,
            last_confirmed: last_confirmed.map(|confirmed| (confirmed, remove_key)),
            cancelled_send_ids,
        }
    }
}

/// Snapshot of a confirmed active fallback session captured before a pending transition so
/// rollback can restore it even when `fallback_cursors` refuses unreferenced writes under
/// saturation (including after a terminal `SessionEffect::Remove`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ActiveFallbackSnapshot {
    /// Remote set fingerprint pinned to the active fallback session.
    pub(super) remote_fingerprint: SetFingerprint,
    /// Confirmed exclusive lower-bound cursor `expected_after` (`None` for an initial fallback page).
    pub(super) expected_after: Option<Did>,
    /// Remaining fallback page budget before the pending transition ran.
    pub(super) pages_remaining: u16,
    /// Last-updated monotonic read-epoch timestamp (ms).
    pub(super) updated_at_ms: u128,
}

/// One ordered pending fallback-cursor transition for `(peer, scope)`.
///
/// Maintained as an explicit per-session chain (oldest -> newest) so overlapping pending sends,
/// cursor removals (`Some(prev) -> None`), and wraparounds (`prev > applied`) confirm and roll
/// back in exact causal order without relying on DID ordering.
#[derive(Clone, Debug)]
pub(super) struct PendingCursorTransition {
    /// Detached send identity that produced this transition.
    pub(super) send_id: u64,
    /// Send admission token fenced on expiration so stalled pre-admission requests cannot dispatch
    /// after their cursor transition has been rolled back.
    pub(super) token: Arc<SendAdmissionToken>,
    /// Priority tier for `put_fallback_cursor`.
    pub(super) pinned: bool,
    /// Fallback cursor present immediately before this transition was applied.
    pub(super) previous_cursor: Option<Did>,
    /// Confirmed active fallback session present immediately before this transition, if any.
    pub(super) previous_active_fallback: Option<ActiveFallbackSnapshot>,
    /// Fallback cursor after this transition was applied (`None` when removed).
    pub(super) applied_cursor: Option<Did>,
    /// Active fallback session stored by this transition, allowing late confirmation to populate
    /// a missing rollback snapshot on a subsequent transition or restore under saturation.
    pub(super) applied_active_fallback: Option<ActiveFallbackSnapshot>,
    /// Monotonic elapsed-clock timestamp (ms) when this pending transition was recorded, bounding
    /// how long a stalled multi-frame transfer can defer round-0 restarts.
    pub(super) recorded_at_ms: u128,
}

/// Deferred `ReconcileSessions` update produced by [`PeerRing::ingest_reconcile_sketch_with_connection`]
/// and committed only after the outbound `ReconcileRequest` is successfully dispatched, so a
/// cancelled or unreachable report send never advances fallback pagination cursors.
pub(crate) struct DeferredReconcileSession {
    /// Session key `(origin, scope)`.
    pub(super) session_key: (Did, ReconcileScope),
    /// Priority tier in `ReconcileSessions`.
    pub(super) pinned: bool,
    /// Committed origin peer topology epoch.
    pub(super) origin_epoch: u64,
    /// Committed forwarding hop `(hop_did, hop_epoch)` when relayed.
    pub(super) report_hop_epoch: Option<(Did, u64)>,
    /// Per-session mutation revision observed during precheck; rejects stale overlapping rounds.
    pub(super) expected_session_revision: u64,
    /// Pure session transition to apply once dispatch succeeds.
    pub(super) effect: SessionEffect,
}

/// Return whether `effect` supersedes saved fallback pagination state for its session key.
///
/// Mirrors `ReconcileSessions::apply`: both `SessionPhase::Peeling` restarts and initial
/// `SessionPhase::Fallback` restarts with `pages_remaining == MAX_RECONCILE_FALLBACK_PAGES` leave
/// `fallback_cursors` untouched, so any pending rollback from an earlier in-flight fallback request
/// stays armed until that request settles.
pub(super) const fn effect_supersedes_fallback_cursor(effect: &SessionEffect) -> bool {
    match effect {
        SessionEffect::Remove | SessionEffect::ExhaustedFallback { .. } => true,
        SessionEffect::Store {
            phase:
                SessionPhase::Fallback {
                    expected_after: Some(_),
                    pages_remaining,
                },
            ..
        } => *pages_remaining < MAX_RECONCILE_FALLBACK_PAGES,
        _ => false,
    }
}

/// Restore the pre-send fallback cursor for a cancelled tail transition (the latest pending
/// transition on `key`), returning `true` if `sessions` was mutated so the caller advances
/// `session_revision` atomically under the same locks.
pub(super) fn restore_tail_cursor_transition(
    sessions: &mut ReconcileSessions,
    key: (Did, ReconcileScope),
    transition: PendingCursorTransition,
) -> bool {
    let mut mutated = false;
    if sessions.fallback_cursor(&key) != transition.previous_cursor {
        match transition.previous_cursor {
            Some(prev) => sessions.put_fallback_cursor(key, prev, transition.pinned),
            None => sessions.remove_fallback_cursor(&key),
        }
        mutated = true;
    }
    if let Some(applied) = transition.applied_cursor {
        if matches!(
            sessions.entries.get(&key).map(|s| &s.phase),
            Some(SessionPhase::Fallback {
                expected_after: Some(after),
                ..
            }) if *after == applied
        ) {
            sessions.remove(&key);
            mutated = true;
        }
    }
    // Whenever no active session remains (either removed above or deleted by a terminal
    // `Remove`/`ExhaustedFallback`), restore the previous active fallback session so both
    // confirmed pagination progress AND its remaining page budget survive send cancellation
    // (whether or not `fallback_cursors` accepted `prev`).
    if !sessions.entries.contains_key(&key) {
        if let Some(snapshot) = transition.previous_active_fallback {
            sessions.apply(key, transition.pinned, SessionEffect::Store {
                remote_fingerprint: snapshot.remote_fingerprint,
                phase: SessionPhase::Fallback {
                    expected_after: snapshot.expected_after,
                    pages_remaining: snapshot.pages_remaining,
                },
                updated_at_ms: snapshot.updated_at_ms,
            });
            mutated = true;
        }
    }
    mutated
}

/// Return a snapshot of the active fallback frontier for `key` (including initial `expected_after:
/// None` fallback sessions), honoring any explicit saturation-only `peeling_resume` override.
fn active_fallback_snapshot(
    sessions: &ReconcileSessions,
    key: &(Did, ReconcileScope),
    peeling_resume: Option<Option<(Did, u16)>>,
) -> Option<ActiveFallbackSnapshot> {
    let session = sessions.entries.get(key)?;
    if let Some(override_entry) = peeling_resume {
        return override_entry.map(|(expected_after, override_pages)| {
            // Preserve the active fallback session's own budget when its cursor already matches
            // `expected_after` (e.g. a changed-fingerprint restart installed `(A, 64)` over an
            // older snapshot's `(A, 63)` override) so shrunk-snapshot wraparound stays eligible.
            let pages_remaining = match session.phase {
                SessionPhase::Fallback {
                    expected_after: Some(active_after),
                    pages_remaining,
                } if active_after == expected_after => pages_remaining,
                _ => override_pages,
            };
            ActiveFallbackSnapshot {
                remote_fingerprint: session.remote_fingerprint,
                expected_after: Some(expected_after),
                pages_remaining,
                updated_at_ms: session.updated_at_ms,
            }
        });
    }
    match session.phase {
        SessionPhase::Fallback {
            expected_after,
            pages_remaining,
        } => Some(ActiveFallbackSnapshot {
            remote_fingerprint: session.remote_fingerprint,
            expected_after,
            pages_remaining,
            updated_at_ms: session.updated_at_ms,
        }),
        _ => None,
    }
}

impl ReconcileCooldowns {
    /// Invalidate any pending fallback-cursor transition chain for `key`.
    pub(super) fn invalidate_pending_cursor_rollbacks(&mut self, key: (Did, ReconcileScope)) {
        self.pending_cursor_chains.invalidate_key(key);
    }

    /// Return whether `key` currently has an unconfirmed pending cursor transition in flight.
    pub(super) fn has_pending_cursor_transition(&self, key: &(Did, ReconcileScope)) -> bool {
        self.pending_cursor_chains.has_pending(key)
    }

    /// Return whether `key` has a non-expired (`< RECONCILE_SESSION_IDLE_TTL_MS`) pending cursor
    /// transition in flight at `sample` on `current_report_hop` whose forwarding hop is still valid.
    pub(super) fn has_unexpired_pending_cursor_transition(
        &mut self,
        key: &(Did, ReconcileScope),
        current_report_hop: Option<Did>,
        sample: CooldownSample,
    ) -> bool {
        let now_ms = self.elapsed_clock.advance(sample);
        let peer_epochs = &self.peer_epochs;
        self.pending_cursor_chains.has_unexpired_pending(
            key,
            now_ms,
            RECONCILE_SESSION_IDLE_TTL_MS,
            |hop_epoch| {
                hop_epoch.map(|(hop, _)| hop) != current_report_hop
                    || hop_epoch
                        .is_some_and(|(hop, epoch)| peer_epochs.get(&hop).copied() != Some(epoch))
            },
        )
    }

    /// Return the last confirmed fallback cursor before any pending transition for `key`.
    #[cfg(test)]
    pub(super) fn confirmed_resume_cursor(
        &self,
        key: &(Did, ReconcileScope),
    ) -> Option<Option<Did>> {
        self.pending_cursor_chains
            .confirmed_resume_entry(key)
            .map(|(cursor, _)| cursor)
    }

    /// Return the last confirmed fallback `(cursor, pages_remaining)` before any pending
    /// transition for `key`.
    fn confirmed_resume_entry(
        &self,
        key: &(Did, ReconcileScope),
    ) -> Option<(Option<Did>, Option<u16>)> {
        self.pending_cursor_chains.confirmed_resume_entry(key)
    }

    /// Append a pending fallback-cursor transition to `key`'s ordered chain.
    pub(super) fn record_pending_cursor_transition(
        &mut self,
        key: (Did, ReconcileScope),
        transition: PendingCursorTransition,
    ) {
        self.pending_cursor_chains.record(key, transition);
    }

    /// Propagate a confirmed transition into `sessions` and `peeling_resume_cursors`.
    ///
    /// When `chain_emptied` is `true` (including after a later retry was cancelled before this
    /// predecessor confirmed), reconciles `sessions` directly so a confirmed terminal `Remove`
    /// never resurrects a rolled-back cursor and a confirmed advance `B` is never lost.
    fn apply_confirmed_cursor_transition(
        &mut self,
        key: (Did, ReconcileScope),
        confirmed: PendingCursorTransition,
        chain_emptied: bool,
        sessions: &mut ReconcileSessions,
    ) {
        let confirmed_entry = confirmed.applied_cursor.map(|after| {
            let pages = confirmed
                .applied_active_fallback
                .filter(|s| s.expected_after == Some(after))
                .map_or(MAX_RECONCILE_FALLBACK_PAGES, |s| s.pages_remaining);
            (after, pages)
        });
        if let std::collections::btree_map::Entry::Occupied(mut entry) =
            self.peeling_resume_cursors.entry(key)
        {
            entry.insert(confirmed_entry);
        }
        if chain_emptied {
            match confirmed_entry {
                Some((after, pages)) => {
                    if sessions.fallback_cursor(&key) != Some(after) {
                        sessions.put_fallback_cursor(key, after, confirmed.pinned);
                    }
                    let mut reconciled_active = false;
                    if let Some(session) = sessions.entries.get_mut(&key) {
                        if let SessionPhase::Fallback {
                            expected_after,
                            pages_remaining,
                        } = &mut session.phase
                        {
                            if *expected_after != Some(after) {
                                *expected_after = Some(after);
                                *pages_remaining = confirmed_budget_for_fingerprint(
                                    confirmed.applied_active_fallback,
                                    session.remote_fingerprint,
                                    pages,
                                );
                            }
                            self.peeling_resume_cursors.remove(&key);
                            reconciled_active = true;
                        }
                    }
                    if !reconciled_active && sessions.fallback_cursor(&key) != Some(after) {
                        if sessions.entries.contains_key(&key) {
                            self.peeling_resume_cursors
                                .insert(key, Some((after, pages)));
                        } else if let Some(snapshot) = confirmed.applied_active_fallback {
                            sessions.apply(key, confirmed.pinned, SessionEffect::Store {
                                remote_fingerprint: snapshot.remote_fingerprint,
                                phase: SessionPhase::Fallback {
                                    expected_after: snapshot.expected_after,
                                    pages_remaining: snapshot.pages_remaining,
                                },
                                updated_at_ms: snapshot.updated_at_ms,
                            });
                        }
                    }
                }
                None => {
                    sessions.remove_fallback_cursor(&key);
                    if sessions.entries.contains_key(&key) {
                        self.peeling_resume_cursors.insert(key, None);
                    } else {
                        self.peeling_resume_cursors.remove(&key);
                    }
                }
            }
        }
        self.bump_confirm_revision(key);
    }

    /// Confirm `send_id` and invalidate every older pending transition in the same session chain,
    /// propagating the confirmed frontier into `sessions` and `peeling_resume_cursors`.
    pub(super) fn confirm_pending_cursor_rollback(
        &mut self,
        send_id: u64,
        sessions: &mut ReconcileSessions,
    ) {
        if let Some((key, confirmed, chain_emptied)) = self.pending_cursor_chains.confirm(send_id) {
            self.apply_confirmed_cursor_transition(key, confirmed, chain_emptied, sessions);
        }
    }

    /// Advance and return the monotonic elapsed clock reading (ms) for `sample`.
    pub(super) fn advance_elapsed_clock(&mut self, sample: CooldownSample) -> u128 {
        self.elapsed_clock.advance(sample)
    }

    /// Expire any pending fallback-cursor transitions for `key` older than
    /// [`RECONCILE_SESSION_IDLE_TTL_MS`] or whose forwarding report hop has transitioned, revoking
    /// their provisional pull cooldowns and rolling back the stalled/stale tail transition in
    /// `sessions`. Does NOT cancel a still-live send on an alternate hop (route switches unblock
    /// via `has_unexpired_pending_cursor_transition` without mutating live sibling sends).
    pub(super) fn expire_pending_cursor_transitions(
        &mut self,
        key: (Did, ReconcileScope),
        sessions: &mut ReconcileSessions,
        sample: CooldownSample,
    ) -> bool {
        let now_ms = self.elapsed_clock.advance(sample);
        let peer_epochs = &self.peer_epochs;
        let outcome = self.pending_cursor_chains.expire_for_key(
            key,
            now_ms,
            RECONCILE_SESSION_IDLE_TTL_MS,
            |hop_epoch| {
                hop_epoch.is_some_and(|(hop, epoch)| peer_epochs.get(&hop).copied() != Some(epoch))
            },
        );
        for send_id in outcome.cancelled_send_ids {
            self.divergent_pulls.revoke_send(send_id, now_ms);
        }
        if let Some((confirmed, chain_emptied)) = outcome.last_confirmed {
            self.apply_confirmed_cursor_transition(key, confirmed, chain_emptied, sessions);
        }
        let Some(expired_tail) = outcome.expired_tail else {
            return false;
        };
        restore_tail_cursor_transition(sessions, key, expired_tail)
    }

    /// Return the preserved `(cursor, pages_remaining)` override for an active retry session.
    fn peeling_resume_entry(&self, key: &(Did, ReconcileScope)) -> Option<Option<(Did, u16)>> {
        self.peeling_resume_cursors.get(key).copied()
    }

    /// Preserve a saturation-only confirmed fallback frontier across any non-superseding retry
    /// `Store` (`Peeling` or initial `Fallback` retry, including `None` when a first-page
    /// `None -> B` advance is still pending so late confirmation populates `B`), and clear it on
    /// confirmed superseding transitions.
    fn sync_peeling_resume_cursor(
        &mut self,
        key: (Did, ReconcileScope),
        is_non_superseding_store: bool,
        prev_cursor: Option<Did>,
        prev_active_fallback: Option<ActiveFallbackSnapshot>,
        sessions: &ReconcileSessions,
    ) {
        if is_non_superseding_store {
            if prev_cursor.is_none() {
                let confirmed_entry = self
                    .confirmed_resume_entry(&key)
                    .map(|(cursor, pages)| {
                        cursor.map(|c| (c, pages.unwrap_or(MAX_RECONCILE_FALLBACK_PAGES)))
                    })
                    .unwrap_or_else(|| {
                        prev_active_fallback
                            .and_then(|s| s.expected_after.map(|c| (c, s.pages_remaining)))
                    });
                if confirmed_entry.is_some() || self.has_pending_cursor_transition(&key) {
                    self.peeling_resume_cursors
                        .retain(|k, _| sessions.entries.contains_key(k));
                    self.peeling_resume_cursors.insert(key, confirmed_entry);
                } else {
                    self.peeling_resume_cursors.remove(&key);
                }
            }
        } else {
            self.peeling_resume_cursors.remove(&key);
        }
    }

    /// Record a pending cursor rollback entry after `sessions.apply` when a superseding effect
    /// advances/changes the effective frontier or extends an existing pending chain.
    fn record_pending_transition_after_apply(
        &mut self,
        sessions: &ReconcileSessions,
        target: ((Did, ReconcileScope), bool),
        previous: (Option<Did>, Option<ActiveFallbackSnapshot>),
        tok: &Arc<SendAdmissionToken>,
        clock_sample: Option<CooldownSample>,
    ) {
        let (key, pinned) = target;
        let (prev_effective_cursor, prev_active_fallback) = previous;
        let applied_active_fallback = active_fallback_snapshot(sessions, &key, None);
        let applied_cursor = sessions
            .fallback_cursor(&key)
            .or_else(|| applied_active_fallback.and_then(|s| s.expected_after));
        let removed_active_fallback =
            prev_active_fallback.is_some() && applied_active_fallback.is_none();
        if applied_cursor != prev_effective_cursor
            || removed_active_fallback
            || self.has_pending_cursor_transition(&key)
        {
            let recorded_at_ms = clock_sample
                .map(|sample| self.advance_elapsed_clock(sample))
                .unwrap_or(0);
            self.record_pending_cursor_transition(key, PendingCursorTransition {
                send_id: tok.id(),
                token: Arc::clone(tok),
                pinned,
                previous_cursor: prev_effective_cursor,
                previous_active_fallback: prev_active_fallback,
                applied_cursor,
                applied_active_fallback,
                recorded_at_ms,
            });
        }
    }

    /// Cancel `send_id` in its session chain, returning `(key, transition)` if it is the tail.
    pub(super) fn cancel_pending_cursor_transition(
        &mut self,
        send_id: u64,
    ) -> Option<((Did, ReconcileScope), PendingCursorTransition)> {
        self.pending_cursor_chains.cancel(send_id)
    }
}

impl PeerRing {
    /// Evaluate the pure session precheck, confirmed fallback resume cursor, and per-session
    /// revision atomically under `reconcile_cooldowns -> reconcile_sessions`, validating
    /// `origin_epoch` and `report_hop_epoch` before expiring any stale pending transitions.
    pub(super) fn precheck_reconcile_sketch(
        &self,
        session_key: &(Did, ReconcileScope),
        sketch: &EntryReconcileSketch,
        origin_epoch: u64,
        report_hop_epoch: Option<(Did, u64)>,
        now_ms: u128,
    ) -> Result<Option<(SketchPrecheck, Option<Did>, u64)>> {
        let sample = self.cooldown_clock_reading(now_ms);
        let mut cooldowns = self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        // Validate the sketch's captured origin and forwarding-hop epochs BEFORE expiring or
        // rolling back any pending transitions so a stale paused handler can never cancel a
        // replacement route established after reconnect.
        if cooldowns.active_peer_epoch(session_key.0) != Some(origin_epoch)
            || report_hop_epoch
                .is_some_and(|(hop, epoch)| cooldowns.active_peer_epoch(hop) != Some(epoch))
        {
            return Ok(None);
        }
        let current_report_hop = report_hop_epoch.map(|(hop, _)| hop);
        let mut sessions = self
            .reconcile_sessions
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        if cooldowns.expire_pending_cursor_transitions(*session_key, &mut sessions, sample) {
            cooldowns.bump_session_revision(*session_key);
        }
        // Resolve the confirmed resume frontier AND its remaining page budget BEFORE
        // `precheck_sketch` so route-switch retries, changed-fingerprint fallback restarts, and
        // post-TTL retries never lose confirmed cursor progress or replenish the page budget.
        let (resume_after, resume_pages) = match cooldowns.confirmed_resume_entry(session_key) {
            Some(entry) => entry,
            None => match sessions.fallback_cursor(session_key) {
                Some(cursor) => {
                    let pages = active_fallback_snapshot(&sessions, session_key, None)
                        .filter(|s| s.expected_after == Some(cursor))
                        .map(|s| s.pages_remaining);
                    (Some(cursor), pages)
                }
                None => match sessions
                    .entries
                    .contains_key(session_key)
                    .then(|| cooldowns.peeling_resume_entry(session_key))
                    .flatten()
                {
                    Some(Some((cursor, pages))) => (Some(cursor), Some(pages)),
                    Some(None) => (None, None),
                    None => match active_fallback_snapshot(&sessions, session_key, None) {
                        Some(snap) => (snap.expected_after, Some(snap.pages_remaining)),
                        None => (None, None),
                    },
                },
            },
        };
        let precheck = reconcile_model::precheck_sketch(
            &sessions,
            session_key,
            sketch,
            (resume_after, resume_pages),
            now_ms,
        )?;
        let is_round_zero_offer = matches!(sketch.payload, ReconcilePayload::Symbols {
            start_index: 0,
            ..
        });
        // While a non-expired cursor-changing request is pending admission/delivery on the same
        // route, defer ANY round-0 restart (same or changed fingerprint) and any settled retry
        // until that pending request settles, while still allowing `Fallback(_)` and `start_index > 0`.
        if cooldowns.has_unexpired_pending_cursor_transition(
            session_key,
            current_report_hop,
            sample,
        ) && (is_round_zero_offer
            || matches!(precheck, SketchPrecheck::Settled { reply: Some(_), .. }))
        {
            return Ok(None);
        }
        Ok(Some((
            precheck,
            resume_after,
            cooldowns.session_revision(session_key),
        )))
    }

    /// Commit a deferred [`DeferredReconcileSession`] and (optionally) arm divergent pull
    /// cooldowns atomically under `reconcile_cooldowns -> reconcile_sessions`, validating
    /// `origin_epoch`, `report_hop_epoch`, `expected_session_revision`, and `token`.
    pub(crate) fn commit_ingested_reconcile_session(
        &self,
        deferred: Option<DeferredReconcileSession>,
        divergent_pulls: (&[Did], u128),
        token: Option<&Arc<SendAdmissionToken>>,
    ) -> Result<bool> {
        let Some(deferred) = deferred else {
            return Ok(true);
        };
        let (divergent_keys, pull_now_ms) = divergent_pulls;
        let clock_sample = (!divergent_keys.is_empty() || token.is_some())
            .then(|| self.cooldown_clock_reading(pull_now_ms));
        let mut cooldowns = self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        // Check `token.is_cancelled()` AFTER acquiring `reconcile_cooldowns` so cancellation
        // (`mark_cancelled` -> lock `reconcile_cooldowns`) and session commit + rollback
        // registration are totally ordered under the same mutex.
        let supersedes = effect_supersedes_fallback_cursor(&deferred.effect);
        let current_rev = cooldowns.session_revision(&deferred.session_key);
        // Superseding continuations tolerate predecessor confirmation (low 32 bits); retries fence both.
        let revision_mismatch = if supersedes {
            (current_rev >> 32) != (deferred.expected_session_revision >> 32)
        } else {
            current_rev != deferred.expected_session_revision
        };
        if token.is_some_and(|t| t.is_cancelled())
            || cooldowns.active_peer_epoch(deferred.session_key.0) != Some(deferred.origin_epoch)
            || deferred
                .report_hop_epoch
                .is_some_and(|(hop, epoch)| cooldowns.active_peer_epoch(hop) != Some(epoch))
            || revision_mismatch
        {
            return Ok(false);
        }
        let mut sessions = self
            .reconcile_sessions
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        let is_unchanged = matches!(deferred.effect, SessionEffect::Unchanged);
        let is_non_superseding_store =
            !supersedes && !matches!(deferred.effect, SessionEffect::Unchanged);
        let prev_cursor = sessions.fallback_cursor(&deferred.session_key);
        let prev_peeling_resume = cooldowns.peeling_resume_entry(&deferred.session_key);
        let prev_active_fallback =
            active_fallback_snapshot(&sessions, &deferred.session_key, prev_peeling_resume);
        let prev_effective_cursor =
            prev_cursor.or_else(|| prev_active_fallback.and_then(|s| s.expected_after));
        if !is_unchanged {
            cooldowns.bump_session_revision(deferred.session_key);
        }
        let pending_token = token.filter(|t| !t.is_admitted());
        if pending_token.is_none() && supersedes {
            cooldowns.invalidate_pending_cursor_rollbacks(deferred.session_key);
        }
        sessions.apply(deferred.session_key, deferred.pinned, deferred.effect);
        if !is_unchanged {
            cooldowns.sync_peeling_resume_cursor(
                deferred.session_key,
                is_non_superseding_store,
                prev_cursor,
                prev_active_fallback,
                &sessions,
            );
        }
        // Do NOT re-filter `!t.is_cancelled()` here: if `on_detached_send_cancelled` set
        // `CANCELLED` after our locked check above, it is currently waiting on `reconcile_cooldowns`
        // and MUST find this transition as soon as we drop the lock.
        if supersedes {
            if let Some(tok) = pending_token {
                cooldowns.record_pending_transition_after_apply(
                    &sessions,
                    (deferred.session_key, deferred.pinned),
                    (prev_effective_cursor, prev_active_fallback),
                    tok,
                    clock_sample,
                );
            }
        }
        drop(sessions);
        // Reserve provisional divergent-pull cooldowns under the SAME `reconcile_cooldowns` lock
        // as the session commit so no concurrent sketch can observe the new revision without the
        // cooldown active; pre-queue drop or send cancellation revokes both together.
        if !divergent_keys.is_empty() {
            if let Some(sample) = clock_sample {
                cooldowns.record_divergent_pulls(
                    deferred.session_key.0,
                    divergent_keys,
                    sample,
                    deferred.origin_epoch,
                    token.map(Arc::as_ref),
                );
            }
        }
        Ok(true)
    }
}
