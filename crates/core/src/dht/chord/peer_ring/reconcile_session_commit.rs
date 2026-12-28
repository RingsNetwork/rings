#![deny(missing_docs)]

//! Deferred reconciliation session commit, per-session revision fencing, and fallback-cursor
//! rollback bookkeeping shared between [`super::relay_repair`] and [`super::reconcile_cooldowns`].

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use super::cooldown_table::SendAdmissionToken;
use super::reconcile_model::ReconcileSessions;
use super::reconcile_model::SessionEffect;
use super::reconcile_model::SessionPhase;
use super::reconcile_model::MAX_RECONCILE_FALLBACK_PAGES;
use super::PeerRing;
use crate::dht::reconcile::ReconcileScope;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;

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

    /// Return the last confirmed fallback cursor before any currently pending transition for `key`,
    /// or `None` if no pending transition exists for `key`.
    pub(super) fn confirmed_resume_cursor(
        &self,
        key: &(Did, ReconcileScope),
    ) -> Option<Option<Did>> {
        self.chains
            .get(key)
            .and_then(|chain| chain.first().map(|t| t.previous_cursor))
    }

    /// Append a pending transition to `key`'s ordered chain.
    pub(super) fn record(&mut self, key: (Did, ReconcileScope), t: PendingCursorTransition) {
        self.send_keys.insert(t.send_id, key);
        self.chains.entry(key).or_default().push(t);
    }

    /// Confirm `send_id` and invalidate every older pending transition in the same chain.
    pub(super) fn confirm(&mut self, send_id: u64) {
        let Some(key) = self.send_keys.remove(&send_id) else {
            return;
        };
        let mut remove_key = false;
        if let Some(chain) = self.chains.get_mut(&key) {
            if let Some(pos) = chain.iter().position(|t| t.send_id == send_id) {
                for older in chain.drain(..=pos) {
                    self.send_keys.remove(&older.send_id);
                }
            }
            remove_key = chain.is_empty();
        }
        if remove_key {
            self.chains.remove(&key);
        }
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
}

/// One ordered pending fallback-cursor transition for `(peer, scope)`.
///
/// Maintained as an explicit per-session chain (oldest -> newest) so overlapping pending sends,
/// cursor removals (`Some(prev) -> None`), and wraparounds (`prev > applied`) confirm and roll
/// back in exact causal order without relying on DID ordering.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PendingCursorTransition {
    /// Detached send identity that produced this transition.
    pub(super) send_id: u64,
    /// Priority tier for `put_fallback_cursor`.
    pub(super) pinned: bool,
    /// Fallback cursor present immediately before this transition was applied.
    pub(super) previous_cursor: Option<Did>,
    /// Fallback cursor after this transition was applied (`None` when removed).
    pub(super) applied_cursor: Option<Did>,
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
    mutated
}

impl PeerRing {
    /// Commit a deferred [`DeferredReconcileSession`] and (optionally) arm divergent pull
    /// cooldowns atomically under `reconcile_cooldowns -> reconcile_sessions`, validating
    /// `origin_epoch`, `report_hop_epoch`, `expected_session_revision`, and `token`.
    pub(crate) fn commit_ingested_reconcile_session(
        &self,
        deferred: Option<DeferredReconcileSession>,
        divergent_pulls: (&[Did], u128),
        token: Option<&SendAdmissionToken>,
    ) -> Result<bool> {
        let Some(deferred) = deferred else {
            return Ok(true);
        };
        let (divergent_keys, pull_now_ms) = divergent_pulls;
        let pull_sample =
            (!divergent_keys.is_empty()).then(|| self.cooldown_clock_reading(pull_now_ms));
        let mut cooldowns = self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        // Check `token.is_cancelled()` AFTER acquiring `reconcile_cooldowns` so cancellation
        // (`mark_cancelled` -> lock `reconcile_cooldowns`) and session commit + rollback
        // registration are totally ordered under the same mutex.
        if token.is_some_and(SendAdmissionToken::is_cancelled)
            || cooldowns.active_peer_epoch(deferred.session_key.0) != Some(deferred.origin_epoch)
            || deferred
                .report_hop_epoch
                .is_some_and(|(hop, epoch)| cooldowns.active_peer_epoch(hop) != Some(epoch))
            || cooldowns.session_revision(&deferred.session_key)
                != deferred.expected_session_revision
        {
            return Ok(false);
        }
        let mut sessions = self
            .reconcile_sessions
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        let prev_cursor = sessions.fallback_cursor(&deferred.session_key);
        if !matches!(deferred.effect, SessionEffect::Unchanged) {
            cooldowns.bump_session_revision(deferred.session_key);
        }
        let pending_token = token.filter(|t| !t.is_admitted());
        let supersedes = effect_supersedes_fallback_cursor(&deferred.effect);
        // Only invalidate earlier pending rollbacks when a CONFIRMED (non-pending) effect
        // supersedes fallback pagination state; overlapping pending fallback sends append to the
        // explicit chain back to the last confirmed cursor.
        if pending_token.is_none() && supersedes {
            cooldowns.invalidate_pending_cursor_rollbacks(deferred.session_key);
        }
        sessions.apply(deferred.session_key, deferred.pinned, deferred.effect);
        // Do NOT re-filter `!t.is_cancelled()` here: if `on_detached_send_cancelled` set
        // `CANCELLED` after our locked check above, it is currently waiting on `reconcile_cooldowns`
        // and MUST find this transition as soon as we drop the lock.
        if let Some(tok) = pending_token {
            // Track both the saved cursor AND the active fallback session frontier so an
            // unreferenced peer whose `put_fallback_cursor` was refused under cursor-table
            // saturation still registers a rollback clearing its active `expected_after` on cancel.
            let active_fallback_after = match sessions
                .entries
                .get(&deferred.session_key)
                .map(|s| &s.phase)
            {
                Some(SessionPhase::Fallback { expected_after, .. }) => *expected_after,
                _ => None,
            };
            let applied_cursor = sessions
                .fallback_cursor(&deferred.session_key)
                .or(active_fallback_after);
            if applied_cursor != prev_cursor
                || (supersedes && cooldowns.has_pending_cursor_transition(&deferred.session_key))
            {
                cooldowns.record_pending_cursor_transition(
                    deferred.session_key,
                    PendingCursorTransition {
                        send_id: tok.id(),
                        pinned: deferred.pinned,
                        previous_cursor: prev_cursor,
                        applied_cursor,
                    },
                );
            }
        }
        drop(sessions);
        // Reserve provisional divergent-pull cooldowns under the SAME `reconcile_cooldowns` lock
        // as the session commit so no concurrent sketch can observe the new revision without the
        // cooldown active; pre-queue drop or send cancellation revokes both together.
        if let Some(sample) = pull_sample {
            cooldowns.record_divergent_pulls(
                deferred.session_key.0,
                divergent_keys,
                sample,
                deferred.origin_epoch,
                token,
            );
        }
        Ok(true)
    }
}
