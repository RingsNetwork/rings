use std::future::Future;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;
use futures::future::FutureExt;
use futures::pin_mut;
use futures::select;
use rings_transport::core::pool::ChannelLane;
use rings_transport::core::pool::CHANNEL_POOL_SIZE;
use rings_transport::core::transport::ConnectionInterface;
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
use rings_transport::core::transport::TransportConnectionState;

use super::pending::ActiveConnectionSet;
use super::pending::ConnectionLifecycleBoundary;
use super::pending::RetirementOutcome;
use super::pending::SharedConnectionLifecycles;
use super::PendingConnectionAttempt;
use super::SwarmConnection;
use super::SwarmTransport;
use super::TRANSPORT_TIMEOUT_PROFILE;
use crate::dht::topology::TopologyRemoval;
use crate::dht::Did;
use crate::dht::PeerRingAction;
use crate::dht::TopoInfo;
use crate::error::Error;
use crate::error::Result;
use crate::message::EntrySyncPush;
use crate::message::Leave;
use crate::message::Message;
use crate::message::PayloadSender;
use crate::swarm::link_crypto::LinkSessionKeys;
use crate::utils::sleep;

/// Maximum wait for the data channel to open after the peer connection is usable.
const CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(8);
/// Poll cadence while waiting for the combined WebRTC/data-channel readiness snapshot.
const TRANSPORT_READINESS_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Maximum wait for a close operation before lifecycle cleanup continues.
pub(super) const CHANNEL_CLOSE_TIMEOUT: Duration = TRANSPORT_TIMEOUT_PROFILE.close;

/// Await a transport close future without letting a slow backend block lifecycle cleanup forever.
pub(super) async fn await_bounded_connection_close(
    close: impl Future<Output = Result<()>>,
) -> Result<bool> {
    let close = close.fuse();
    let timeout = sleep(CHANNEL_CLOSE_TIMEOUT).fuse();
    pin_mut!(close, timeout);
    select! {
        result = close => result.map(|()| true),
        _ = timeout => Ok(false),
    }
}

/// Which topology removal a retirement performs: an ordinary leave keeps the
/// surviving successor tail, an unavailable head is replaced by the routable
/// admitted successors. Visible to the transport module so the rejoin model
/// composes the same two removals.
#[cfg_attr(test, derive(Clone, Copy, Debug, Eq, PartialEq))]
pub(in crate::swarm::transport) enum DhtPeerRemoval {
    /// Remove the peer without selecting a replacement successor.
    Ordinary,
    /// Remove the peer as unreachable and allow the DHT to promote live replacements.
    Unavailable,
}

/// Proof that one physical connection belongs to the current admitted
/// generation for its peer.
///
/// Clone law: clones identify the same physical connection generation. They do
/// not authorize sends by possession; every asynchronous progression
/// revalidates the generation through [`Self::ensure_current`] or
/// [`Self::with_current_connection`].
#[derive(Clone)]
pub(crate) struct AdmittedConnection {
    /// Generation token that must still own the active slot before sends proceed.
    attempt: PendingConnectionAttempt,
    /// Overlay network identifier for hop-MAC domain separation.
    network_id: u32,
    /// Whether `attempt` entered a keyed KEM handshake and must fail closed if `link_keys` is absent.
    keyed: bool,
    /// Directional AEAD and hop-MAC session keys established for `attempt` (`None` only on
    /// synthetic unkeyed test connections or 0/1-step transports).
    link_keys: Option<Arc<LinkSessionKeys>>,
    /// Physical transport connection associated with `attempt`.
    connection: SwarmConnection,
    /// Shared gate preventing send admission from crossing retirement.
    lifecycle_boundary: ConnectionLifecycleBoundary,
    /// Registry used to revalidate that `attempt` is still sendable.
    lifecycles: SharedConnectionLifecycles,
}

impl AdmittedConnection {
    /// Wrap an active connection generation with its lifecycle boundary and registry handle.
    fn new(
        attempt: PendingConnectionAttempt,
        network_id: u32,
        keyed: bool,
        link_keys: Option<Arc<LinkSessionKeys>>,
        connection: SwarmConnection,
        lifecycle_boundary: ConnectionLifecycleBoundary,
        lifecycles: SharedConnectionLifecycles,
    ) -> Self {
        Self {
            attempt,
            network_id,
            keyed,
            link_keys,
            connection,
            lifecycle_boundary,
            lifecycles,
        }
    }

    /// Return the connection attempt token bound to this handle.
    pub(crate) const fn attempt(&self) -> PendingConnectionAttempt {
        self.attempt
    }

    /// Return the overlay `network_id` of this connection.
    pub(crate) const fn network_id(&self) -> u32 {
        self.network_id
    }

    /// Return whether this connection generation negotiated a keyed KEM handshake and therefore
    /// must fail closed rather than emit plaintext if its session keys are absent.
    pub(crate) const fn is_keyed(&self) -> bool {
        self.keyed
    }

    /// Return the established [`LinkSessionKeys`] for this connection generation, if keyed.
    pub(crate) const fn link_keys(&self) -> Option<&Arc<LinkSessionKeys>> {
        self.link_keys.as_ref()
    }

    /// Return the underlying raw transport connection.
    pub(crate) const fn connection(&self) -> &SwarmConnection {
        &self.connection
    }

    /// Verify that this generation is still the peer's current sendable attempt.
    pub(crate) fn ensure_current(&self) -> Result<()> {
        let _lifecycle = self.lifecycle_boundary.lock()?;
        let lifecycles = self
            .lifecycles
            .lock()
            .map_err(|_| Error::SwarmConnectionLifecycleLock)?;
        if lifecycles.sendable_attempt(self.attempt.peer) == Some(self.attempt) {
            return Ok(());
        }
        Err(Error::ConnectionAttemptSuperseded {
            peer: self.attempt.peer,
            generation: self.attempt.generation,
        })
    }

    /// Run `operation` while this connection generation cannot be retired.
    ///
    /// `Ok(Some(value))` proves that `attempt` was active throughout
    /// `operation`. `Ok(None)` means the generation had already been revoked.
    pub(crate) fn with_current_connection<T>(
        &self,
        operation: impl FnOnce(&SwarmConnection) -> T,
    ) -> Result<Option<T>> {
        let _lifecycle = self.lifecycle_boundary.lock()?;
        let is_current = self
            .lifecycles
            .lock()
            .map_err(|_| Error::SwarmConnectionLifecycleLock)?
            .sendable_attempt(self.attempt.peer)
            == Some(self.attempt);
        if !is_current {
            return Ok(None);
        }
        Ok(Some(operation(&self.connection)))
    }

    /// Revoke new sends for this exact generation before transport cleanup.
    pub(crate) fn mark_send_terminal(&self) -> Result<bool> {
        let _lifecycle = self.lifecycle_boundary.lock()?;
        let mut lifecycles = self
            .lifecycles
            .lock()
            .map_err(|_| Error::SwarmConnectionLifecycleLock)?;
        Ok(lifecycles.mark_send_terminal(self.attempt))
    }
}

/// Result of removing a peer from the local topology during disconnect or failure handling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PeerRemovalOutcome {
    /// First live successor replacement selected while the peer was removed.
    fallback: Option<Did>,
    /// Whether the topology referenced the peer when it was removed.
    removal: TopologyRemoval,
}

impl PeerRemovalOutcome {
    /// Return the first live successor replacement selected during removal, if any.
    pub(crate) const fn fallback(self) -> Option<Did> {
        self.fallback
    }

    /// Return whether the peer was referenced in the topology when removed.
    pub(crate) const fn removal(self) -> TopologyRemoval {
        self.removal
    }
}

/// The credit a peer holds unused on each channel lane of one connection, indexed by lane.
pub(crate) type LaneCredit = [u64; CHANNEL_POOL_SIZE as usize];

impl SwarmTransport {
    /// The credit the peer of `attempt` holds unused on each channel lane of its connection, as
    /// the transport counts it (load-bounds paper, Def. 7): advertised by this end and not yet
    /// used. A generation that is not the peer's active one reads none on every lane, since
    /// its sender can send nothing more on it.
    pub(crate) fn peer_unused_credit(&self, attempt: PendingConnectionAttempt) -> LaneCredit {
        let connection = self
            .is_active_connection_attempt(attempt)
            .then(|| self.get_raw_connection(attempt.peer()))
            .flatten();
        std::array::from_fn(|index| {
            let lane = ChannelLane::new(u8::try_from(index).unwrap_or(u8::MAX));
            connection
                .as_ref()
                .and_then(|connection| connection.send_credit_view(lane).peer_unused())
                .unwrap_or(0)
        })
    }

    /// Get an active, routable connection by DID.
    ///
    /// Pending and non-ready physical transports are intentionally invisible here.
    pub fn get_connection(&self, peer: Did) -> Option<SwarmConnection> {
        self.with_connection_lifecycle(|| {
            if self.peer_lifecycles()?.sendable_attempt(peer).is_none() {
                return Ok(None);
            }
            let Some(connection) = self.get_raw_connection(peer) else {
                return Ok(None);
            };
            Ok(connection
                .readiness()
                .can_make_progress()
                .then_some(connection))
        })
        .ok()
        .flatten()
    }

    /// Return `peer`'s current sendable attempt paired with its raw transport connection, if any.
    pub(crate) fn admitted_connection_with_attempt(
        &self,
        peer: Did,
    ) -> Result<Option<(PendingConnectionAttempt, SwarmConnection)>> {
        self.with_connection_lifecycle(|| {
            let Some(attempt) = self.peer_lifecycles()?.sendable_attempt(peer) else {
                return Ok(None);
            };
            let Some(connection) = self.get_raw_connection(peer) else {
                return Ok(None);
            };
            Ok(Some((attempt, connection)))
        })
    }

    /// Return `peer`'s current sendable raw transport connection, if any.
    pub(crate) fn admitted_connection(&self, peer: Did) -> Result<Option<SwarmConnection>> {
        Ok(self
            .admitted_connection_with_attempt(peer)?
            .map(|(_, connection)| connection))
    }

    /// Return a lifecycle-guarded [`AdmittedConnection`] for `peer`'s sendable generation, if any.
    pub(crate) fn admitted_send_connection(&self, peer: Did) -> Result<Option<AdmittedConnection>> {
        self.with_connection_lifecycle(|| {
            let Some(attempt) = self.peer_lifecycles()?.sendable_attempt(peer) else {
                return Ok(None);
            };
            let Some(connection) = self.get_raw_connection(peer) else {
                return Ok(None);
            };
            Ok(Some(AdmittedConnection::new(
                attempt,
                self.network_id,
                self.link_keys.is_keyed(attempt),
                self.link_keys.session(attempt),
                connection,
                self.connection_lifecycle.clone(),
                Arc::clone(&self.peer_lifecycles),
            )))
        })
    }

    /// Snapshot all admitted peer generations together with their raw transport connections.
    pub(crate) fn admitted_connection_snapshots(
        &self,
    ) -> Result<Vec<(PendingConnectionAttempt, Option<SwarmConnection>)>> {
        self.with_connection_lifecycle(|| {
            let admitted = self.peer_lifecycles()?.admitted_connections();
            Ok(admitted
                .iter()
                .map(|attempt| (attempt, self.get_raw_connection(attempt.peer)))
                .collect())
        })
    }

    /// Return whether `attempt` has been marked send-terminal in the lifecycle registry.
    pub(crate) fn is_send_terminal_attempt(
        &self,
        attempt: PendingConnectionAttempt,
    ) -> Result<bool> {
        Ok(self.peer_lifecycles()?.is_send_terminal(attempt))
    }

    /// Get all active, ready transport connections.
    pub fn get_connections(&self) -> Vec<(Did, SwarmConnection)> {
        self.active_peer_ids()
            .into_iter()
            .filter_map(|peer| {
                self.get_connection(peer)
                    .map(|connection| (peer, connection))
            })
            .collect()
    }

    /// Return the DIDs of all currently active peer generations.
    fn active_peer_ids(&self) -> Vec<Did> {
        self.active_connections()
            .map(|active| active.iter().map(|attempt| attempt.peer).collect())
            .unwrap_or_default()
    }

    /// Return admitted transports, including a terminal connection that still
    /// needs lifecycle cleanup. Pending and admitting transports are excluded.
    /// This is deliberately internal: callers outside the swarm only observe
    /// routable connections through [`Self::get_connections`].
    pub(crate) fn admitted_connections(&self) -> Vec<(PendingConnectionAttempt, SwarmConnection)> {
        self.admitted_connection_snapshots()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(attempt, connection)| connection.map(|connection| (attempt, connection)))
            .collect()
    }

    /// Return admitted DIDs, even if their raw transport object has already gone away.
    pub(crate) fn admitted_connection_ids(&self) -> Vec<Did> {
        self.admitted_connection_snapshots()
            .unwrap_or_default()
            .into_iter()
            .map(|(attempt, _)| attempt.peer)
            .collect()
    }

    /// Admit one currently routable peer into the local topology.
    ///
    /// The active generation and readiness proof remain protected until the
    /// topology transition commits.
    pub(crate) fn join_routable_peer(&self, peer: Did) -> Result<Option<PeerRingAction>> {
        self.join_routable_peer_with_observer(peer, || {})
    }

    /// Admit a routable active `peer` into the DHT, invoking `observe_admission` before committing.
    fn join_routable_peer_with_observer(
        &self,
        peer: Did,
        observe_admission: impl FnOnce(),
    ) -> Result<Option<PeerRingAction>> {
        self.with_connection_lifecycle(|| {
            let active = self.active_connections()?;
            if !self.is_routable_active_candidate(peer, &active) {
                return Ok(None);
            }
            observe_admission();
            self.dht.admit_connected(peer, None).map(Some)
        })
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn join_routable_peer_with_observer_for_test(
        &self,
        peer: Did,
        observe_admission: impl FnOnce(),
    ) -> Result<Option<PeerRingAction>> {
        self.join_routable_peer_with_observer(peer, observe_admission)
    }

    /// Apply a predecessor notification only while its origin remains admitted.
    ///
    /// Connection retirement and the topology transition share the lifecycle
    /// boundary, preventing a retired origin from being reintroduced after
    /// disconnect cleanup.
    pub(crate) fn notify_admitted_predecessor(&self, peer: Did) -> Result<Option<Did>> {
        self.notify_admitted_predecessor_with_observer(peer, || {})
    }

    /// Apply a voluntary `Leave` from `sender` iff this node holds `sender` as its predecessor
    /// or successor (#1057).
    pub(crate) fn handle_peer_leave(
        &self,
        sender: Did,
        successor_list: &[Did],
    ) -> Result<Option<TopologyRemoval>> {
        self.with_connection_lifecycle(|| {
            let active = self.active_connections()?;
            self.dht.handle_leave(sender, successor_list, |peer| {
                self.is_routable_active_candidate(peer, &active)
            })
        })
    }

    /// Best-effort voluntary departure (#1057): hand off live relay carriers to remaining
    /// members through the ack-gated hand-off and send `Leave { successor_list }` to this node's
    /// predecessor and successor head before transports close.
    pub(crate) async fn leave(&self) -> Result<()> {
        if let Ok(deliveries) = self
            .dht
            .hand_off_relay_carriers_for_leave()
            .await
            .and_then(|action| action.coalesced_storage_sync_deliveries())
        {
            join_all(deliveries.into_iter().map(|delivery| async move {
                let msg = EntrySyncPush::from_delivery(delivery);
                let _ = self.send_storage_sync_tracked(msg).await;
            }))
            .await;
        }

        let state = self.dht.topology_state()?;
        let targets = state.leave_targets();
        let leave_msg = Message::Leave(Leave {
            successor_list: state.successors,
        });
        join_all(
            targets
                .into_iter()
                .filter(|&target| self.get_connection(target).is_some())
                .map(|target| {
                    let leave_msg = leave_msg.clone();
                    async move {
                        if let Ok(payload) = self
                            .protocol_egress()
                            .originate(leave_msg, target, Some(target))
                            .await
                        {
                            let _ = self.send_payload_tracked(payload).await;
                        }
                    }
                }),
        )
        .await;
        Ok(())
    }

    /// Notify the DHT of a routable active predecessor `peer`, invoking `observe_admission` before committing.
    fn notify_admitted_predecessor_with_observer(
        &self,
        peer: Did,
        observe_admission: impl FnOnce(),
    ) -> Result<Option<Did>> {
        self.with_connection_lifecycle(|| {
            let active = self.active_connections()?;
            if !self.is_routable_active_candidate(peer, &active) {
                return Ok(None);
            }
            observe_admission();
            self.dht
                .notify_within_topology(peer)
                .map(|predecessor| Some(predecessor.unwrap_or(peer)))
        })
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn notify_admitted_predecessor_with_observer_for_test(
        &self,
        peer: Did,
        observe_admission: impl FnOnce(),
    ) -> Result<Option<Did>> {
        self.notify_admitted_predecessor_with_observer(peer, observe_admission)
    }

    /// Apply one correlated topology report using only peers that are still routable.
    ///
    /// Filtering and the DHT transition share the connection lifecycle
    /// boundary, so retirement cannot invalidate the evidence between them.
    /// `reporter` and `request_id` must match the stabilization slot already
    /// claimed by the message handler.
    pub(crate) fn stabilize_routable_topology(
        &self,
        reporter: Did,
        request_id: uuid::Uuid,
        reported: &TopoInfo,
    ) -> Result<Option<PeerRingAction>> {
        self.stabilize_routable_topology_with_observer(reporter, request_id, reported, || {})
    }

    /// Commit a correlated topology report while its transport evidence remains valid.
    ///
    /// The lifecycle gate prevents reporter retirement between readiness
    /// validation and DHT mutation. The observer is a test synchronization hook
    /// called after all reported peers are filtered but before the correlated
    /// stabilization transition consumes `request_id`.
    fn stabilize_routable_topology_with_observer(
        &self,
        reporter: Did,
        request_id: uuid::Uuid,
        reported: &TopoInfo,
        observe_confirmation: impl FnOnce(),
    ) -> Result<Option<PeerRingAction>> {
        self.with_connection_lifecycle(|| {
            let active = self.active_connections()?;
            // A report from a retired or terminal peer cannot validate any
            // successor/predecessor evidence, even if its request id is correct.
            if !self.is_routable_active_candidate(reporter, &active) {
                return Ok(None);
            }
            // Keep only peers that are either local or still have a routable
            // active transport generation at the instant of commit.
            let confirmed = reported.confirmed_by(|peer| {
                peer == self.dht.did || self.is_routable_active_candidate(peer, &active)
            });
            let capacity = self.dht.successors().capacity();
            let unconfirmed = reported.unconfirmed_peers(self.dht.did, capacity, |peer| {
                self.is_routable_active_candidate(peer, &active)
            });
            observe_confirmation();
            self.dht
                .observe_relay_custody(reporter, reported.relay_custody)?;
            let action = self
                .dht
                .stabilize_reported_by(reporter, request_id, confirmed)?;
            self.dht.record_bridged_peers(reporter, unconfirmed)?;
            Ok(Some(action))
        })
    }

    /// Record passive 1-hop bridge reachability hints and relay custody from a correlated
    /// topology report while `reporter` remains a routable active connection.
    pub(crate) fn sync_routable_topology_bridges(
        &self,
        reporter: Did,
        reported: &TopoInfo,
    ) -> Result<()> {
        self.with_connection_lifecycle(|| {
            let active = self.active_connections()?;
            if !self.is_routable_active_candidate(reporter, &active) {
                return Ok(());
            }
            self.dht
                .observe_relay_custody(reporter, reported.relay_custody)?;
            let capacity = self.dht.successors().capacity();
            let unconfirmed = reported.unconfirmed_peers(self.dht.did, capacity, |peer| {
                self.is_routable_active_candidate(peer, &active)
            });
            self.dht.record_bridged_peers(reporter, unconfirmed)
        })
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn stabilize_routable_topology_with_observer_for_test(
        &self,
        reporter: Did,
        request_id: uuid::Uuid,
        reported: &TopoInfo,
        observe_confirmation: impl FnOnce(),
    ) -> Result<Option<PeerRingAction>> {
        self.stabilize_routable_topology_with_observer(
            reporter,
            request_id,
            reported,
            observe_confirmation,
        )
    }

    /// Get DIDs of active, routable connections.
    pub fn get_connection_ids(&self) -> Vec<Did> {
        self.get_connections()
            .into_iter()
            .map(|(peer, _)| peer)
            .collect()
    }

    /// Disconnect a connection.
    ///
    /// Pending connections are never represented in the DHT, so cancelling one
    /// only closes its transport object. Active connections leave the DHT before
    /// the underlying WebRTC object is released.
    pub async fn disconnect(&self, peer: Did) -> Result<()> {
        if let Some(attempt) = self.unadmitted_attempt(peer)? {
            if self.cancel_unadmitted_connection(attempt).await? {
                return Ok(());
            }
            return self
                .disconnect_with_removal(attempt, DhtPeerRemoval::Ordinary)
                .await
                .map(|_| ());
        }
        if let Some(attempt) = self.active_attempt(peer)? {
            return self
                .disconnect_with_removal(attempt, DhtPeerRemoval::Ordinary)
                .await
                .map(|_| ());
        }
        if let Some(connection) = self.get_raw_connection(peer) {
            self.close_if_current(&connection).await?;
        }
        Ok(())
    }

    /// Close this transport: it opens no connection from now on, and every peer it holds a
    /// lifecycle record or a raw connection of is disconnected, each physical close awaited as
    /// a disconnect awaits it.
    ///
    /// ```text
    ///   close = let P = registry.close() ∪ dom pool
    ///           in ∀ p ∈ P, concurrently: await p's creation in flight ; disconnect(p)
    /// ```
    ///
    /// Close law (#1098): once `close` returns, no connection of this transport is open, and
    /// none will be. A reservation either committed before the registry closed, and its peer is
    /// in `P`, or is refused with [`Error::SwarmClosed`]. A creation in flight for a peer of `P`
    /// holds that peer's creation lease, so the disconnect waits for it: either the creation
    /// installed its transport, which the disconnect then closes, or the disconnect retired its
    /// generation first, and the creation finds it superseded and installs nothing.
    ///
    /// Every peer is disconnected even if another's disconnect fails; the first failure is
    /// returned.
    pub(crate) async fn close(&self) -> Result<()> {
        self.app_originator.clear();
        let mut peers = self.with_connection_lifecycle(|| Ok(self.peer_lifecycles()?.close()))?;
        peers.extend(
            self.transport
                .connection_ids()
                .into_iter()
                .filter_map(|cid| Did::from_str(&cid).ok()),
        );
        join_all(peers.into_iter().map(|peer| self.close_peer(peer)))
            .await
            .into_iter()
            .collect()
    }

    /// Disconnect `peer` for [`Self::close`], once a creation in flight for it has ended.
    async fn close_peer(&self, peer: Did) -> Result<()> {
        let creation = self.connection_creation.lease(peer);
        let _creation = creation.acquire().await;
        self.disconnect(peer).await
    }

    /// Disconnect an active peer while promoting a validated successor.
    pub(crate) async fn disconnect_unavailable(
        &self,
        attempt: PendingConnectionAttempt,
    ) -> Result<Option<PeerRemovalOutcome>> {
        self.disconnect_with_removal(attempt, DhtPeerRemoval::Unavailable)
            .await
    }

    /// Disconnect an admitted peer, reporting whether the topology referenced
    /// it; `None` when `attempt` is no longer the admitted generation.
    pub(crate) async fn disconnect_attempt(
        &self,
        attempt: PendingConnectionAttempt,
    ) -> Result<Option<TopologyRemoval>> {
        Ok(self
            .disconnect_with_removal(attempt, DhtPeerRemoval::Ordinary)
            .await?
            .map(PeerRemovalOutcome::removal))
    }

    /// Remove an unavailable `peer` from topology if its active generation matches `expected`.
    pub(crate) fn remove_unavailable_topology(
        &self,
        peer: Did,
        expected: Option<PendingConnectionAttempt>,
    ) -> Result<Option<PeerRemovalOutcome>> {
        self.with_connection_lifecycle(|| {
            let active_attempt = self.active_attempt(peer)?;
            match expected {
                Some(attempt) if active_attempt != Some(attempt) => return Ok(None),
                None if active_attempt.is_some() => return Ok(None),
                _ => {}
            }
            let replacements = self.live_successor_replacements(peer)?;
            let fallback = replacements.first().copied();
            let removal = self.dht.remove_unavailable(peer, replacements)?;
            Ok(Some(PeerRemovalOutcome { fallback, removal }))
        })
    }

    /// Remove the topology references of a peer whose generation is already
    /// retired; `None` when a newer generation of the peer is admitted.
    pub(crate) fn remove_retired_attempt_topology(
        &self,
        attempt: PendingConnectionAttempt,
    ) -> Result<Option<TopologyRemoval>> {
        self.with_connection_lifecycle(|| {
            if self.active_attempt(attempt.peer)?.is_some() {
                return Ok(None);
            }
            Ok(Some(self.dht.remove(attempt.peer)?))
        })
    }

    /// Return the closest live routable successor replacement for `removed`, if any.
    pub(crate) fn live_successor_fallback(&self, removed: Did) -> Result<Option<Did>> {
        Ok(self.live_successor_replacements(removed)?.first().copied())
    }

    /// Collect live routable successor replacements for `removed` using the current active set.
    fn live_successor_replacements(&self, removed: Did) -> Result<Vec<Did>> {
        let active = self.active_connections()?;
        self.live_successor_replacements_from_active(removed, &active)
    }

    /// Collect live routable successor replacements for `removed` from a snapshot of `active` peers.
    fn live_successor_replacements_from_active(
        &self,
        removed: Did,
        active: &ActiveConnectionSet,
    ) -> Result<Vec<Did>> {
        let topology = self.dht.topology_state()?;
        if topology.successors.first().copied() != Some(removed) {
            return Ok(Vec::new());
        }

        let mut candidates = active
            .iter()
            .map(PendingConnectionAttempt::peer)
            .filter(|candidate| *candidate != self.dht.did && *candidate != removed)
            .collect::<Vec<_>>();
        let observer = self.dht.did;
        candidates.sort_by(|left, right| Did::cmp_from_observer(observer, *left, *right));
        candidates.dedup();

        let capacity = self.dht.successors().capacity();
        if capacity == 0 {
            return Ok(Vec::new());
        }
        let mut replacements = Vec::with_capacity(capacity);
        for candidate in candidates {
            if self.is_routable_active_candidate(candidate, active) {
                replacements.push(candidate);
                if replacements.len() == capacity {
                    break;
                }
            }
        }
        Ok(replacements)
    }

    /// Return whether `candidate` is in `active` and has a raw transport ready to make progress.
    pub(super) fn is_routable_active_candidate(
        &self,
        candidate: Did,
        active: &ActiveConnectionSet,
    ) -> bool {
        if active.attempt(candidate).is_none() {
            return false;
        }
        let Some(connection) = self.get_raw_connection(candidate) else {
            return false;
        };
        connection.readiness().can_make_progress()
    }

    /// Retire active `attempt` using `removal` semantics and close its underlying transport.
    async fn disconnect_with_removal(
        &self,
        attempt: PendingConnectionAttempt,
        removal: DhtPeerRemoval,
    ) -> Result<Option<PeerRemovalOutcome>> {
        let connection = self.get_raw_connection(attempt.peer);
        // Removal never declines: the action always commits.
        let Some(outcome) = self
            .retire_active_connection_if(attempt, |active| match removal {
                DhtPeerRemoval::Ordinary => Ok(Some(PeerRemovalOutcome {
                    fallback: None,
                    removal: self.dht.remove(attempt.peer)?,
                })),
                DhtPeerRemoval::Unavailable => {
                    let replacements =
                        self.live_successor_replacements_from_active(attempt.peer, active)?;
                    let fallback = replacements.first().copied();
                    let removal = self.dht.remove_unavailable(attempt.peer, replacements)?;
                    Ok(Some(PeerRemovalOutcome { fallback, removal }))
                }
            })?
            .retired()
        else {
            return Ok(None);
        };

        tracing::info!(
            peer = %attempt.peer,
            generation = attempt.generation,
            fallback = ?outcome.fallback(),
            removal = ?outcome.removal(),
            "removed peer from DHT"
        );
        if let Some(connection) = connection {
            self.close_connection_for_disconnect(&connection).await?;
        }
        Ok(Some(outcome))
    }

    /// Retire `attempt` unless the local topology references its peer.
    ///
    /// The reference check and the retirement run inside one lifecycle
    /// critical section; every transition that writes a topology slot also
    /// holds that boundary, so no reference can appear between the check and
    /// `dht.remove`. The physical close runs afterwards and its failure is
    /// logged rather than returned: the record slot is already free, which is
    /// what the caller asked for.
    pub(super) async fn retire_unless_referenced(
        &self,
        attempt: PendingConnectionAttempt,
    ) -> Result<RetirementOutcome<()>> {
        let connection = self.get_raw_connection(attempt.peer);
        let outcome = self.retire_active_connection_if(attempt, |_| {
            match self.dht.retains_active_connection(attempt.peer)? {
                true => Ok(None),
                false => {
                    self.dht.remove(attempt.peer)?;
                    Ok(Some(()))
                }
            }
        })?;
        if let (true, Some(connection)) = (outcome.is_retired(), connection) {
            if let Err(error) = self.close_connection_for_disconnect(&connection).await {
                tracing::warn!(
                    peer = %attempt.peer,
                    generation = attempt.generation,
                    error = ?error,
                    "evicted connection failed to close after retirement"
                );
            }
        }
        Ok(outcome)
    }

    /// Close `connection` within the bounded disconnect timeout, logging a warning on expiry.
    async fn close_connection_for_disconnect(&self, connection: &SwarmConnection) -> Result<()> {
        let close = async { self.close_if_current(connection).await.map(|_| ()) };
        if !await_bounded_connection_close(close).await? {
            tracing::warn!(
                peer = %connection.peer,
                timeout_ms = CHANNEL_CLOSE_TIMEOUT.as_millis(),
                "timed out cleaning up retired transport connection"
            );
        }
        Ok(())
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn force_connection_state_without_callback(
        &self,
        peer: Did,
        state: TransportConnectionState,
    ) -> Result<()> {
        let Some(conn) = self.get_raw_connection(peer) else {
            return Err(Error::SwarmMissTransport(peer));
        };
        rings_transport::connections::force_dummy_connection_state_without_callback(
            &conn.connection,
            state,
        )
        .map_err(Error::Transport)
    }

    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn force_peer_channel_open_without_callback(
        &self,
        peer: Did,
        open: Option<bool>,
    ) -> Result<()> {
        let Some(conn) = self.get_raw_connection(peer) else {
            return Err(Error::SwarmMissTransport(peer));
        };
        rings_transport::connections::force_dummy_channel_open_without_callback(
            &conn.connection,
            open,
        )
        .map_err(Error::Transport)
    }

    /// Test builds: the payload frames this node's transport has dispatched, over every
    /// connection; see [`crate::tests::DispatchedFrames`].
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn dispatched_payload_frames_for_test(&self) -> usize {
        rings_transport::connections::dispatched_payload_frames(&self.transport)
    }

    /// Wait up to the default channel-open timeout for `peer`'s sendable connection to become ready.
    pub(crate) async fn get_and_check_send_connection(
        &self,
        peer: Did,
    ) -> Option<AdmittedConnection> {
        self.get_and_check_send_connection_with_timeout(peer, CHANNEL_OPEN_TIMEOUT)
            .await
    }

    /// Wait up to `wait_timeout` for `peer`'s sendable connection to become ready for sending.
    pub(crate) async fn get_and_check_send_connection_with_timeout(
        &self,
        peer: Did,
        wait_timeout: Duration,
    ) -> Option<AdmittedConnection> {
        let admitted = self.admitted_send_connection(peer).ok().flatten()?;
        let attempt = admitted.attempt();
        let conn = admitted.connection();
        let initial_readiness = conn.readiness();
        if initial_readiness.is_terminal() {
            return None;
        }

        tracing::debug!(
            target: "rings_core::transport::channel",
            local = %self.dht.did,
            peer = %peer,
            state = ?initial_readiness.state(),
            readiness = initial_readiness.as_str(),
            channel_open = initial_readiness.channel_open(),
            timeout_ms = wait_timeout.as_millis(),
            "waiting for active connection data channel"
        );

        let failure = {
            let wait_for_ready = wait_for_transport_readiness(conn).fuse();
            let timeout = sleep(wait_timeout).fuse();
            pin_mut!(wait_for_ready, timeout);

            select! {
                result = wait_for_ready => result.err().map(|e| format!("transport_wait_failed: {e:?}")),
                _ = timeout => Some("channel_open_wait_timeout".to_string()),
            }
        };

        if let Some(reason) = failure {
            // The send fails; the connection is not retired here. An admitted
            // connection whose channel is not ready is a transiently
            // disconnected transport, and stabilization owns its retirement
            // (the disconnected grace, then the liveness probe), so one
            // impatient sender cannot tear down a link WebRTC may still heal.
            let final_readiness = conn.readiness();
            tracing::warn!(
                target: "rings_core::transport::channel",
                local = %self.dht.did,
                peer = %peer,
                generation = attempt.generation(),
                initial_state = ?initial_readiness.state(),
                initial_readiness = initial_readiness.as_str(),
                final_state = ?final_readiness.state(),
                final_readiness = final_readiness.as_str(),
                final_channel_open = final_readiness.channel_open(),
                timeout_ms = wait_timeout.as_millis(),
                reason = %reason,
                "send connection data channel not open, send deferred to stabilization"
            );
            return None;
        };

        tracing::debug!(
            target: "rings_core::transport::channel",
            local = %self.dht.did,
            peer = %peer,
            readiness = conn.readiness().as_str(),
            "active connection data channel is open"
        );

        admitted.ensure_current().ok()?;
        Some(admitted)
    }
}

/// Wait until `connection` opens its data channel and reaches a ready (or terminal) state.
async fn wait_for_transport_readiness(connection: &SwarmConnection) -> Result<()> {
    connection
        .connection
        .wait_for_channel_open()
        .await
        .map_err(Error::Transport)?;
    loop {
        let readiness = connection.readiness();
        if readiness.can_make_progress() {
            return Ok(());
        }
        if readiness.is_terminal() {
            return readiness.ensure_can_make_progress();
        }
        sleep(TRANSPORT_READINESS_POLL_INTERVAL).await;
    }
}
