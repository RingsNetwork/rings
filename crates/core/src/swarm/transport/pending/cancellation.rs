//! Cancellation and expiry of unadmitted generations: the transitions that release a pending
//! or admitting record, with its signaling state, and close its transport object.

use super::Handshake;
use super::PendingConnectionAttempt;
use super::SwarmConnection;
use super::SwarmTransport;
use super::PENDING_CONNECTION_TIMEOUT_MS;
use crate::error::Result;

/// Which unadmitted phases a cancellation may release, in the registry's vocabulary.
enum CancellationScope {
    /// `Pending` only: no data channel has opened, so only the record and its transport object
    /// are released.
    Pending,
    /// `Pending` or `Admitting`.
    Unadmitted,
}

/// State captured when retiring an unadmitted connection prior to closing its transport.
struct RetiredPendingConnection {
    /// Whether the retired record owned a pending slot in [`Handshake::Offering`].
    was_offering: bool,
    /// Raw transport released by retirement, if it still exists in the backend.
    connection: Option<SwarmConnection>,
}

impl SwarmTransport {
    /// Release the record of `attempt` iff it is still pending, leaving its transport object,
    /// if any, in place: the `Pending` arm of the one cancellation transition without the close.
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(in crate::swarm::transport) fn retire_pending_connection(
        &self,
        attempt: PendingConnectionAttempt,
    ) -> Result<bool> {
        self.retire_pending_connection_for_close(attempt, CancellationScope::Pending)
            .map(|retired| retired.is_some())
    }

    /// Release the record of `attempt` on a local transport creation failure iff it is still
    /// pending, recording candidate dial backoff when it owned an outbound offering slot.
    pub(in crate::swarm::transport) fn fail_pending_connection_without_close(
        &self,
        attempt: PendingConnectionAttempt,
    ) -> Result<bool> {
        let Some(retired) =
            self.retire_pending_connection_for_close(attempt, CancellationScope::Pending)?
        else {
            return Ok(false);
        };
        if retired.was_offering {
            self.record_candidate_dial_failure(attempt.peer);
        }
        Ok(true)
    }

    /// Cancel a current pending or admitting handshake and release its transport object.
    pub(crate) async fn cancel_unadmitted_connection(
        &self,
        attempt: PendingConnectionAttempt,
    ) -> Result<bool> {
        self.cancel_connection(attempt, CancellationScope::Unadmitted)
            .await
    }

    /// Cancel a current pending or admitting handshake on failure, recording candidate dial
    /// backoff when `attempt` still owned an outbound offering slot, and release its transport
    /// object.
    pub(crate) async fn fail_unadmitted_connection(
        &self,
        attempt: PendingConnectionAttempt,
    ) -> Result<bool> {
        let Some(retired) =
            self.retire_pending_connection_for_close(attempt, CancellationScope::Unadmitted)?
        else {
            return Ok(false);
        };
        if retired.was_offering {
            self.record_candidate_dial_failure(attempt.peer);
        }
        self.finish_cancelled_connection(attempt, retired).await?;
        Ok(true)
    }

    /// Yield `attempt` to a crossing offer iff its signaling state is still `observed`, the
    /// state the verdict was decided on: its record is replaced by the peer's answering
    /// generation in one lifecycle transition (`Law (Atomic yield)`), then its transport object
    /// is closed. Returns the answering generation, or `None` when the attempt moved on (or was
    /// released) meanwhile.
    pub(in crate::swarm::transport) async fn yield_pending_in(
        &self,
        attempt: PendingConnectionAttempt,
        observed: Handshake,
    ) -> Result<Option<PendingConnectionAttempt>> {
        let (answering, connection) = {
            let _lifecycle = self.connection_lifecycle()?;
            let answering = self.peer_lifecycles()?.replace_pending_in(
                attempt,
                &observed,
                self.now_ms_i64(),
            )?;
            let Some(answering) = answering else {
                return Ok(None);
            };
            self.rebind_pending_finger_updates(attempt, answering)?;
            self.link_keys.remove_attempt(attempt);
            (answering, self.get_raw_connection(attempt.peer))
        };
        tracing::debug!(
            target: "rings_core::swarm::transport::handshake",
            local = %self.dht.did,
            peer = %attempt.peer,
            generation = attempt.generation,
            answering = answering.generation,
            "pending connection yielded to a crossing offer"
        );
        // The answering generation has no transport yet, so the raw connection is the yielded one.
        if let Some(connection) = connection {
            self.close_if_current(&connection).await?;
        }
        Ok(Some(answering))
    }

    /// Cancel `attempt` iff it is still pending, that is, no data channel has opened on it, and
    /// release its transport object. An admitting generation has a data channel open and its
    /// DHT admission in flight; it is left to complete, or to fail on its own path.
    pub(crate) async fn cancel_pending_connection(
        &self,
        attempt: PendingConnectionAttempt,
    ) -> Result<bool> {
        self.cancel_connection(attempt, CancellationScope::Pending)
            .await
    }

    /// Release the unadmitted record of `attempt` within `scope` and close its transport
    /// object; `false` when `attempt` owns no record in that scope.
    async fn cancel_connection(
        &self,
        attempt: PendingConnectionAttempt,
        scope: CancellationScope,
    ) -> Result<bool> {
        let Some(retired) = self.retire_pending_connection_for_close(attempt, scope)? else {
            return Ok(false);
        };
        self.finish_cancelled_connection(attempt, retired).await?;
        Ok(true)
    }

    /// Log cancellation and close the raw transport released by `retired`, if it is still current.
    async fn finish_cancelled_connection(
        &self,
        attempt: PendingConnectionAttempt,
        retired: RetiredPendingConnection,
    ) -> Result<()> {
        tracing::debug!(
            target: "rings_core::swarm::transport::handshake",
            local = %self.dht.did,
            peer = %attempt.peer,
            generation = attempt.generation,
            "pending connection cancelled"
        );
        if let Some(connection) = retired.connection {
            self.close_if_current(&connection).await?;
        }
        Ok(())
    }

    /// Remove `attempt` from the lifecycle registry under `scope` and capture its transport for closing.
    fn retire_pending_connection_for_close(
        &self,
        attempt: PendingConnectionAttempt,
        scope: CancellationScope,
    ) -> Result<Option<RetiredPendingConnection>> {
        let _lifecycle = self.connection_lifecycle()?;
        let (removed, was_offering) = {
            let mut lifecycles = self.peer_lifecycles()?;
            let was_offering = matches!(
                lifecycles.handshake(attempt),
                Some(Handshake::Offering { .. })
            );
            let removed = match scope {
                CancellationScope::Pending => lifecycles.remove_pending(attempt),
                CancellationScope::Unadmitted => lifecycles.remove_unadmitted(attempt),
            };
            (removed, was_offering)
        };
        if !removed {
            return Ok(None);
        }
        self.cancel_pending_finger_updates(attempt)?;
        self.link_keys.remove_attempt(attempt);
        Ok(Some(RetiredPendingConnection {
            was_offering,
            connection: self.get_raw_connection(attempt.peer),
        }))
    }

    /// Abandon handshake generation `attempt` after `operation` failed.
    ///
    /// If `attempt` is still `Pending` or `Admitting`, cancels it as unadmitted; if a `SendFinal`
    /// backend already opened its channels and promoted `attempt` to `Active` before the final
    /// signaling message could be wrapped or sent, retires that exact `Active` generation so no
    /// half-open admitted edge remains when the peer never receives its final handshake step.
    pub(crate) async fn abandon_pending_connection(
        &self,
        attempt: PendingConnectionAttempt,
        operation: &str,
    ) {
        match self.fail_unadmitted_connection(attempt).await {
            Ok(true) => {}
            Ok(false) => match self.disconnect_attempt(attempt).await {
                Ok(Some(removal)) => {
                    self.record_candidate_dial_failure(attempt.peer);
                    if removal.storage_repair_due() {
                        self.request_storage_repair();
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        "failed to retire prematurely admitted connection to {} after {operation}: {error}",
                        attempt.peer
                    );
                }
            },
            Err(error) => {
                tracing::warn!(
                    "failed to cancel pending connection to {} after {operation}: {error}",
                    attempt.peer
                );
            }
        }
    }

    /// Close pending handshakes whose data channel did not open before the deadline.
    ///
    /// These peers have never entered the DHT, so expiry only releases the
    /// transport object; it deliberately performs no topology mutation.
    pub(crate) async fn expire_pending_connections(&self) -> Result<()> {
        let expired = {
            let _lifecycle = self.connection_lifecycle()?;
            let expired = self.peer_lifecycles()?.expire(self.now_ms_i64());
            expired
                .into_iter()
                .map(|expired| {
                    self.cancel_pending_finger_updates(expired.attempt)?;
                    self.link_keys.remove_attempt(expired.attempt);
                    let connection = self.get_raw_connection(expired.attempt.peer);
                    Ok((expired, connection))
                })
                .collect::<Result<Vec<_>>>()?
        };
        for (expired, connection) in expired {
            let attempt = expired.attempt;
            if expired.was_offering {
                self.record_candidate_dial_failure(attempt.peer);
            }
            let state = connection
                .as_ref()
                .map(|connection| connection.connection_state());
            tracing::warn!(
                target: "rings_core::swarm::transport::handshake",
                local = %self.dht.did,
                peer = %attempt.peer,
                generation = attempt.generation,
                age_ms = expired.age_ms,
                timeout_ms = PENDING_CONNECTION_TIMEOUT_MS,
                phase = expired.phase.as_str(),
                state = ?state,
                "connection attempt timed out before admission commit"
            );
            if let Some(connection) = connection {
                self.close_if_current(&connection).await?;
            }
        }
        Ok(())
    }
}
