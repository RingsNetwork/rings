#![deny(missing_docs)]

//! Deferred reconciliation session commit, per-session revision fencing, and fallback-cursor
//! rollback bookkeeping shared between [`super::relay_repair`] and [`super::reconcile_cooldowns`].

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

/// Rollback record restoring a fallback resume cursor if a detached `ReconcileRequest` send is
/// cancelled before frame admission, without overwriting newer session progress.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PendingCursorRollback {
    /// Session key `(peer, scope)`.
    pub(super) key: (Did, ReconcileScope),
    /// Priority tier for `put_fallback_cursor`.
    pub(super) pinned: bool,
    /// Fallback cursor present before the detached send's `SessionEffect` was applied.
    pub(super) previous_cursor: Option<Did>,
    /// Fallback cursor after applying the detached send's `SessionEffect` (`None` when removed).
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

/// Restore the pre-send fallback cursor for a cancelled pending send that was never invalidated
/// by a confirmed superseding effect, returning `true` if `sessions` was mutated so the caller
/// advances `session_revision` atomically under the same locks.
pub(super) fn restore_fallback_cursor_if_matching(
    sessions: &mut ReconcileSessions,
    rollback: PendingCursorRollback,
) -> bool {
    let current = sessions.fallback_cursor(&rollback.key);
    let should_restore = match (rollback.previous_cursor, rollback.applied_cursor, current) {
        // Cancelled final-page cursor removal (`Some(prev) -> None`): restore if still `None`.
        (Some(_), None, None) => true,
        // Cancelled forward advance (`prev -> Some(applied)`): only rewind strictly backward
        // (`prev < current`) so out-of-order cancellation of overlapping sends never moves forward.
        (prev, Some(_), curr) => prev < curr,
        _ => false,
    };
    let mut mutated = false;
    if should_restore {
        match rollback.previous_cursor {
            Some(prev) => sessions.put_fallback_cursor(rollback.key, prev, rollback.pinned),
            None => sessions.remove_fallback_cursor(&rollback.key),
        }
        mutated = true;
    }
    if let Some(applied) = rollback.applied_cursor {
        if matches!(
            sessions.entries.get(&rollback.key).map(|s| &s.phase),
            Some(SessionPhase::Fallback {
                expected_after: Some(after),
                ..
            }) if *after >= applied
        ) {
            sessions.remove(&rollback.key);
            mutated = true;
        }
    }
    mutated
}

impl PeerRing {
    /// Commit a deferred [`DeferredReconcileSession`] after the outbound `ReconcileRequest` has
    /// been dispatched, validating `origin_epoch`, `report_hop_epoch`, `expected_session_revision`,
    /// and `token` atomically under `reconcile_cooldowns -> reconcile_sessions`. If `token` is not
    /// yet admitted, records a fallback-cursor rollback entry so cancellation before frame
    /// admission restores the prior cursor without overwriting newer confirmed progress.
    pub(crate) fn commit_ingested_reconcile_session(
        &self,
        deferred: Option<DeferredReconcileSession>,
        token: Option<&SendAdmissionToken>,
    ) -> Result<bool> {
        let Some(deferred) = deferred else {
            return Ok(true);
        };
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
        // Only invalidate earlier pending rollbacks when a CONFIRMED (non-pending) effect
        // supersedes fallback pagination state; overlapping pending fallback sends preserve the
        // full rollback chain back to the last confirmed cursor.
        if pending_token.is_none() && effect_supersedes_fallback_cursor(&deferred.effect) {
            cooldowns.invalidate_pending_cursor_rollbacks(deferred.session_key);
        }
        sessions.apply(deferred.session_key, deferred.pinned, deferred.effect);
        // Do NOT re-filter `!t.is_cancelled()` here: if `on_detached_send_cancelled` set
        // `CANCELLED` after our locked check above, it is currently waiting on `reconcile_cooldowns`
        // and MUST find this rollback record as soon as we drop the lock.
        if let Some(tok) = pending_token {
            let new_cursor = sessions.fallback_cursor(&deferred.session_key);
            if new_cursor != prev_cursor {
                cooldowns.record_pending_cursor_rollback(tok.id(), PendingCursorRollback {
                    key: deferred.session_key,
                    pinned: deferred.pinned,
                    previous_cursor: prev_cursor,
                    applied_cursor: new_cursor,
                });
            }
        }
        Ok(true)
    }
}
