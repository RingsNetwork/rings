#![deny(missing_docs)]

//! This mod is the main entrance of swarm.

pub mod application;
mod builder;
/// The transport callback of a connection: its inbound pipeline and lifecycle handling.
pub(crate) mod callback;
mod detached;
/// The admitted edges of a node, read and awaited (#855).
pub mod edges;
pub(crate) mod inbox;
/// Post-quantum hybrid KEM link encryption and symmetric forwarding-hop MACs (#1402).
pub(crate) mod link_crypto;
/// Non-blocking observation hooks for operator telemetry.
pub mod observer;
pub(crate) mod session_link;
/// The Swarm's storage API, at the application boundary.
pub mod storage_api;
/// Swarm transport facade, connection management, and message sending.
pub(crate) mod transport;

use std::num::NonZeroUsize;
use std::sync::Arc;

pub use builder::SwarmBuilder;
/// The read-only view of one lane's send credit that [`Swarm::application_credit`] returns: the
/// transport's type, re-exported so an application reads it through core alone.
pub use rings_transport::core::transport::LaneCreditView;
/// The instant from which a node can sign no frame with its own delegation (#1063).
pub use session_link::signing_horizon_ms;

use self::callback::SwarmTransportCallback;
use crate::delegation::DelegateeKey;
use crate::dht::Chord;
use crate::dht::Did;
use crate::dht::PeerRing;
use crate::dht::PeerRingAction;
use crate::dht::Stabilizer;
use crate::ecc::VerificationPublicKey;
use crate::error::Error;
use crate::error::Result;
use crate::inspect::ConnectionInspect;
use crate::inspect::MailboxStorageInspect;
use crate::inspect::SwarmInspect;
use crate::measure::PeerMeasurement;
use crate::measure::PeerMeasurementPage;
use crate::message::AppMessage;
use crate::message::ConnectStep;
use crate::message::DhtProtocolMode;
use crate::message::FindSuccessorReportHandler;
use crate::message::FindSuccessorSend;
use crate::message::Message;
use crate::message::MessageCategory;
use crate::message::MessageLimit;
use crate::message::MessagePayload;
use crate::message::MessageVerificationExt;
use crate::message::OriginQuotaCounters;
use crate::message::PayloadSender;
use crate::message::Principal;
use crate::message::ProtocolId;
use crate::message::ReplayCounters;
use crate::message::ReplayWindow;
use crate::swarm::application::ApplicationData;
use crate::swarm::application::ApplicationInbox;
use crate::swarm::application::ApplicationRouterGuard;
use crate::swarm::application::DynApplicationRouter;
use crate::swarm::application::SuccessorReport;
use crate::swarm::edges::EdgesChanged;
use crate::swarm::inbox::SwarmInboxDelivery;
use crate::swarm::observer::LookupCorrelation;
use crate::swarm::observer::LookupKind;
use crate::swarm::observer::LookupOutcome;
use crate::swarm::transport::CounterOffer;
use crate::swarm::transport::CreatedAnswer;
use crate::swarm::transport::InitiatorReplyOutcome;
use crate::swarm::transport::OfferOwner;
pub use crate::swarm::transport::OfferReply;
use crate::swarm::transport::PendingConnectionAttempt;
use crate::swarm::transport::SwarmTransport;
use crate::utils::SharedClock;
use crate::utils::SharedRng;

/// How a successor lookup was decided: from the local topology, or routed, with the handle its
/// report resolves.
#[derive(Debug)]
pub enum SuccessorLookup {
    /// The successor of the key as the local topology knows it.
    Local(Did),
    /// The lookup was routed through the hop the local step chose; its report resolves this
    /// handle.
    Routed(SuccessorReport),
}

/// An opaque handle to one connection generation this node reserved by offering; accepted or
/// cancelled only through the swarm that issued it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConnectionAttempt(PendingConnectionAttempt);

impl ConnectionAttempt {
    /// The peer this generation was reserved for.
    pub fn peer(&self) -> Did {
        self.0.peer()
    }
}

/// The node's storage answer clock as a fetcher read it before its fetch
/// ([`Swarm::storage_fetch_mark`]). Marks are ordered by when they were read.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct StorageFetchMark(u64);

/// The transport and dht management.
pub struct Swarm {
    /// Reference of DHT.
    pub(crate) dht: Arc<PeerRing>,
    /// Swarm transport.
    pub(crate) transport: Arc<SwarmTransport>,
}

impl Swarm {
    /// Get did of self.
    pub fn did(&self) -> Did {
        self.dht.did
    }

    /// Get the typed account verification public key.
    pub fn delegator_verification_pubkey(&self) -> Result<VerificationPublicKey> {
        self.transport.delegation().delegator_verification_pubkey()
    }

    /// Return the session key this swarm currently signs with.
    pub fn delegatee_key(&self) -> DelegateeKey {
        self.transport.delegatee_key()
    }

    /// Replace the session key this swarm signs with, when it authorizes the same account DID.
    pub fn set_delegatee_key(&self, delegatee_key: DelegateeKey) -> Result<()> {
        self.transport.set_delegatee_key(delegatee_key)
    }

    /// Non-mutating validation phase of two-phase session-key rotation (#1291): verify that
    /// `delegatee_key` authorizes this node's account DID, carries a valid delegator signature,
    /// and strictly advances the signing horizon relative to the currently committed key while
    /// holding rotation exclusion until [`SwarmRotationCommit::commit`] (or drop) completes.
    pub fn prepare_delegatee_key_rotation(
        &self,
        delegatee_key: &DelegateeKey,
    ) -> Result<SwarmRotationCommit<'_>> {
        let rotation_guard = self.transport.lock_delegatee_rotation();
        self.transport.validate_next_delegatee_key(delegatee_key)?;
        Ok(SwarmRotationCommit {
            swarm: self,
            _rotation_guard: rotation_guard,
            next_key: delegatee_key.clone(),
        })
    }

    /// Get this swarm's network id.
    pub fn network_id(&self) -> u32 {
        self.transport.network_id
    }

    /// Return the [`SharedClock`] capability bound to this swarm.
    pub fn clock(&self) -> &SharedClock {
        self.transport.clock()
    }

    /// Return the [`SharedRng`] capability bound to this swarm.
    pub fn rng(&self) -> &SharedRng {
        self.transport.rng()
    }

    /// Get the storage redundancy for this swarm's DHT protocol mode.
    pub fn storage_redundancy(&self) -> u16 {
        self.transport.storage_redundancy()
    }

    /// The mark a fetcher reads before `storage_fetch`, to learn from
    /// [`Self::storage_fetch_answered_since`] when its fetch was answered.
    pub fn storage_fetch_mark(&self) -> StorageFetchMark {
        StorageFetchMark(self.transport.storage_lookup_mark())
    }

    /// Whether `storage_fetch` of `entry_key` cached a found entry the cache then serves,
    /// locally or from a reply, after `mark` was read. A fetch of the key that starts meanwhile does not reset it. A
    /// late reply to an earlier fetch also counts, and the entry it caches is still a reply
    /// received after the mark.
    ///
    /// This is the fetch's reply marker. A reader cannot tell a reply by comparing cached values,
    /// since a cached value is projected at the clock of each read and changes, with no reply,
    /// when one of its elements crosses its horizon.
    ///
    /// Post: `false` once no fetch of `entry_key` is retained.
    pub fn storage_fetch_answered_since(
        &self,
        entry_key: Did,
        mark: StorageFetchMark,
    ) -> Result<bool> {
        self.transport.storage_lookup_answered_since(
            entry_key,
            self.transport.storage_redundancy(),
            mark.0,
        )
    }

    /// Get the storage virtual-node positions for this swarm's DHT protocol mode.
    pub fn dht_virtual_nodes(&self) -> u16 {
        self.transport.dht_virtual_nodes()
    }

    /// Get this swarm's full DHT protocol mode descriptor.
    pub fn dht_protocol_mode(&self) -> DhtProtocolMode {
        self.transport.dht_protocol_mode()
    }

    /// Get DHT(Distributed Hash Table) of self.
    pub fn dht(&self) -> Arc<PeerRing> {
        self.dht.clone()
    }

    /// Return the injected trait-based [`SharedTransport`](rings_transport::core::transport::SharedTransport)
    /// backing this swarm.
    pub fn transport(&self) -> &rings_transport::core::transport::SharedTransport {
        self.transport.transport()
    }

    /// How many edges this node has admitted now: peers admitted and not retired
    /// ([`edges`]).
    pub fn admitted_edges(&self) -> usize {
        self.dht.edges().count()
    }

    /// Resolves at the next admission or retirement of an edge after this call ([`edges`]).
    pub fn edges_changed(&self) -> EdgesChanged {
        EdgesChanged(self.dht.edges().changed())
    }

    /// The transport callback of a connection this swarm starts: its inbound pipeline and
    /// lifecycle handling.
    fn transport_callback(&self) -> SwarmTransportCallback {
        SwarmTransportCallback::new(self.transport.clone())
    }

    /// Claim the application inbox: everything core hands the application, in order (#935).
    ///
    /// Claimed once; a second claim is refused as `ApplicationInboxClaimed`. Until it is
    /// claimed, application data addressed to this node is discarded and peer facts are kept;
    /// once it is dropped, everything is discarded. Core never waits on the reader except for
    /// room on the application data lanes.
    pub fn application_inbox(&self) -> Result<ApplicationInbox> {
        self.transport.application().outlet.claim()
    }

    /// Attach a direct protocol-keyed [`ApplicationRouter`](crate::swarm::application::ApplicationRouter)
    /// to core's application outlet without an intermediate [`ApplicationInbox`] staging queue or
    /// reader pump task.
    ///
    /// Mutually exclusive with [`Self::application_inbox`]; a second claim fails with
    /// `ApplicationInboxClaimed`. Pre-claim peer facts are replayed into `router` in order before
    /// subsequent events or messages arrive; dropping the returned [`ApplicationRouterGuard`]
    /// releases the outlet and underlying protocol queues.
    pub fn attach_application_router(
        &self,
        router: Arc<DynApplicationRouter>,
    ) -> Result<ApplicationRouterGuard> {
        self.transport.application().outlet.attach_router(router)
    }

    /// Record the message limit of application payloads tagged with `proto`:
    /// [`MessageLimit::Delegated`] to the protocol, or [`MessageLimit::Enforced`] by core.
    ///
    /// The application registers its protocols in advance and core matches `proto` on its
    /// admission path, without calling the application. Delegation is trusted local
    /// configuration: a delegating protocol must enforce its own per-neighbour admission.
    pub fn set_admission_delegation(&self, proto: ProtocolId, limit: MessageLimit) {
        self.transport
            .application()
            .delegations
            .set(proto, limit == MessageLimit::Delegated);
    }

    /// Record the replay window of application payloads tagged with `proto`, from
    /// the authenticated neighbour that originated them: [`ReplayWindow::Link`], a volatile
    /// window of the link they arrived on, or [`ReplayWindow::Durable`] (#1081).
    ///
    /// Registered in advance and matched by core on its admission path, as
    /// [`Self::set_admission_delegation`] is. Delegated replay is trusted local configuration: a
    /// declaring protocol must act on each of its payloads at most once by its own replay key
    /// (Obligation R of durable-records).
    pub fn set_replay_delegation(&self, proto: ProtocolId, window: ReplayWindow) {
        self.transport
            .application()
            .replay_delegations
            .set(proto, window == ReplayWindow::Link);
    }

    /// Whether an application protocol is registered as delegating through
    /// [`Swarm::set_admission_delegation`].
    pub fn delegates_admission(&self, proto: &ProtocolId) -> bool {
        self.transport.application().delegations.delegates(proto)
    }

    /// Whether an application protocol is registered as delegating its replay through
    /// [`Swarm::set_replay_delegation`].
    pub fn delegates_replay(&self, proto: &ProtocolId) -> bool {
        self.transport
            .application()
            .replay_delegations
            .delegates(proto)
    }

    /// Create [Stabilizer] for swarm; its inbox-delivery intent is interpreted here, toward
    /// the application inbox.
    pub fn stabilizer(&self) -> Stabilizer {
        Stabilizer::new(
            self.transport.clone(),
            rings_runtime::shared(SwarmInboxDelivery::new(self.transport.clone())),
        )
    }

    /// Disconnect a connection. There are three steps:
    /// 1) remove from DHT;
    /// 2) remove from Transport;
    /// 3) close the connection;
    pub async fn disconnect(&self, peer: Did) -> Result<()> {
        self.transport.disconnect(peer).await
    }

    /// Best-effort voluntary departure (#1057): hand off live relay carriers to remaining
    /// members through the ack-gated hand-off and send `Leave { successor_list }` to this node's
    /// predecessor and successor head before transports close.
    pub async fn leave(&self) -> Result<()> {
        self.transport.leave().await
    }

    /// Close this swarm: it opens no connection from now on, and every connection it has,
    /// admitted or still handshaking, is disconnected and physically closed before this returns
    /// (the close law of `SwarmTransport::close`, #1098).
    ///
    /// Each peer sees its connection close at once, as on [`Self::disconnect`], instead of
    /// waiting for an ICE timeout. Call it before dropping a swarm that stops in a process that
    /// goes on: dropping it frees the swarm (#1093), but a peer connection that was never closed
    /// keeps its sockets bound. A closed swarm refuses every new connection with
    /// [`Error::SwarmClosed`]; closing again is a no-op.
    pub async fn close(&self) -> Result<()> {
        self.transport.close().await
    }

    /// Start a non-routable handshake with a peer.
    ///
    /// The peer becomes visible through the connection inspection APIs only
    /// after its data channel opens and the swarm admits it to the DHT.
    pub async fn connect(&self, peer: Did) -> Result<()> {
        if peer == self.did() {
            return Err(Error::ShouldNotConnectSelf);
        }
        self.transport
            .connect(peer, self.transport_callback())
            .await
    }

    /// Send application `data` to `destination`, routed by Chord.
    ///
    /// Only [`ApplicationData`] crosses the boundary outbound, as inbound: an application cannot
    /// originate core's own protocol messages. `data` is sent as `Message::from(data)`, which
    /// the receiving core projects back to `data` (`project ∘ from = Some`).
    pub async fn send_message(
        &self,
        data: ApplicationData,
        destination: Did,
    ) -> Result<uuid::Uuid> {
        self.transport
            .application_egress()
            .send_message(Message::from(data), destination)
            .await
    }

    /// [`Self::send_message`] signing the transaction with a caller-pinned `delegatee` session key
    /// so multi-frame encrypted streams remain bound to a single `origin_delegatee` across
    /// concurrent session renewals.
    pub async fn send_message_with_delegatee(
        &self,
        data: ApplicationData,
        destination: Did,
        delegatee: &DelegateeKey,
    ) -> Result<uuid::Uuid> {
        self.transport
            .application_egress_with_delegatee(delegatee)
            .send_message(Message::from(data), destination)
            .await
    }

    /// Send application `data` directly to an already connected peer, without a Chord lookup.
    ///
    /// This preserves an application protocol's explicit next-hop selection. Callers must
    /// ensure the destination has an active direct transport connection.
    pub async fn send_direct_message(
        &self,
        data: ApplicationData,
        destination: Did,
    ) -> Result<uuid::Uuid> {
        self.transport
            .application_egress()
            .send_direct_message(Message::from(data), destination)
            .await
    }

    /// Synchronously admit an application `data` send toward `destination` (routed by Chord)
    /// without `.await`ing network I/O (`#1231`, `#1375`).
    ///
    /// Reserves capacity directly in the resolved next hop's outbound scheduler (`reserve_now`)
    /// and schedules FIFO durable sequence assignment off-gate. Fails immediately on missing
    /// route, unready connection, missing runtime, or per-peer/global outbound backpressure.
    pub fn try_send_message(&self, data: ApplicationData, destination: Did) -> Result<()> {
        self.transport.try_send_application(data, destination, None)
    }

    /// Synchronously admit an application `data` send directly to an already-connected peer
    /// `destination` without a Chord lookup (`#1231`, `#1375`).
    pub fn try_send_direct_message(&self, data: ApplicationData, destination: Did) -> Result<()> {
        self.transport
            .try_send_application(data, destination, Some(destination))
    }

    /// Synchronously admit an [`AppMessage`] send toward `destination` (routed by Chord).
    pub fn try_send_app(&self, app: AppMessage, destination: Did) -> Result<()> {
        self.try_send_message(ApplicationData::App(app), destination)
    }

    /// Synchronously admit an [`AppMessage`] send toward `destination` signed by a caller-pinned
    /// `delegatee` session key without `.await`ing network I/O (R2-05).
    pub fn try_send_app_with_delegatee(
        &self,
        app: AppMessage,
        destination: Did,
        delegatee: &DelegateeKey,
    ) -> Result<()> {
        self.transport.try_send_application_with_delegatee(
            ApplicationData::App(app),
            destination,
            None,
            Some(delegatee.clone()),
        )
    }

    /// Synchronously admit an [`AppMessage`] send directly to `destination` without Chord routing.
    pub fn try_send_direct_app(&self, app: AppMessage, destination: Did) -> Result<()> {
        self.try_send_direct_message(ApplicationData::App(app), destination)
    }

    /// Test builds: send core's own `message` under the application discipline, routed by
    /// Chord, as no application can. Witnesses that drive a protocol message end to end use it.
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(crate) async fn send_core_message_for_test(
        &self,
        message: Message,
        destination: Did,
    ) -> Result<uuid::Uuid> {
        self.transport
            .application_egress()
            .send_message(message, destination)
            .await
    }

    /// Test builds: [`Self::send_core_message_for_test`] directly to a connected peer.
    #[cfg(test)]
    pub(crate) async fn send_direct_core_message_for_test(
        &self,
        message: Message,
        destination: Did,
    ) -> Result<uuid::Uuid> {
        self.transport
            .application_egress()
            .send_direct_message(message, destination)
            .await
    }

    /// List active, routable peers and their connection status.
    ///
    /// The status is the connection's raw WebRTC state. A peer is routable once its data
    /// channel is open in `Connecting` or `Connected`, so a listed peer may still read
    /// `Connecting`: a browser can open the data channel before it reports `connected`.
    pub fn peers(&self) -> Vec<ConnectionInspect> {
        self.transport
            .get_connections()
            .iter()
            .map(|(did, c)| ConnectionInspect {
                did: did.to_string(),
                state: format!("{:?}", c.connection_state()),
            })
            .collect()
    }

    /// List DIDs with active, routable transport connections.
    pub fn peer_dids(&self) -> Vec<Did> {
        self.transport.get_connection_ids()
    }

    /// Whether the transport holds an unadmitted handshake to `peer` (pending or admitting),
    /// whichever side started it. A new offer to such a peer is refused as `AlreadyConnected`
    /// while the handshake is inside the pending timeout; a stale one is expired by the
    /// reservation instead.
    pub fn has_unadmitted_connection(&self, peer: Did) -> Result<bool> {
        Ok(self.transport.unadmitted_attempt(peer)?.is_some())
    }

    /// Whether `peer` is admitted: its connection record is active. Ready or recovering, its
    /// transport is the swarm's to heal or retire. Law: an admission is announced as
    /// [`SwarmEvent::PeerAdmitted`](application::SwarmEvent::PeerAdmitted) in the transition
    /// that activates the record, so `is_peer_admitted(p) ⟹` that admission was announced and
    /// the record's retirement will be, as
    /// [`SwarmEvent::PeerRetired`](application::SwarmEvent::PeerRetired).
    pub fn is_peer_admitted(&self, peer: Did) -> Result<bool> {
        Ok(self.transport.active_attempt(peer)?.is_some())
    }

    /// A read-only view of the send credit of the Application lane of `peer`'s sendable
    /// connection generation, or `None` without one (#913). Application data travels on that
    /// lane, so an application that shapes its own emission paces it on this view: the view
    /// reserves nothing and holds the connection weakly, so reading it never changes what core
    /// may send.
    pub fn application_credit(&self, peer: Did) -> Option<LaneCreditView> {
        self.transport.get_connection(peer).map(|connection| {
            connection.send_credit_view(MessageCategory::Application.channel_lane())
        })
    }

    /// `𝓡`, the capacity of the connection registry (#723): the most connection records, in
    /// any phase, the swarm holds at once, `2 × (finger slots + successors + 1)`. It bounds the
    /// admitted peers, so an application keying state by admitted link can size it by `𝓡`.
    pub fn connection_registry_capacity(&self) -> Result<usize> {
        self.transport.connection_registry_capacity()
    }

    /// Cancel the handshake `attempt` iff it is still pending, that is, no data channel has
    /// opened on it; one that is admitting, admitted or superseded meanwhile is left alone.
    /// Returns whether it was cancelled.
    pub async fn cancel_pending_connection_attempt(
        &self,
        attempt: ConnectionAttempt,
    ) -> Result<bool> {
        self.transport.cancel_pending_connection(attempt.0).await
    }

    /// Unconditionally abandon connection generation `attempt` when its outbound handshake step was
    /// never transmitted to the remote peer, retiring `Pending`, `Admitting`, and prematurely
    /// `Active` generations of `attempt` while leaving any peer-superseded generation untouched.
    pub async fn abandon_connection_attempt(&self, attempt: ConnectionAttempt) {
        self.transport
            .abandon_pending_connection(attempt.0, "abandoning unsent connection attempt")
            .await;
    }

    /// Take the local step of a successor lookup for `key`, and route the lookup when the
    /// local topology cannot decide it.
    ///
    /// Law: in a ring every present node is the successor of its own identifier, so a lookup
    /// for `key` answers `key` exactly when `key` is in the overlay, as far as the answering
    /// node's successor list is current. The local step decides `Local(head)` when `key` lies
    /// in the local successor interval `(n, head]`, and `Local(n)` when this node has no
    /// successor; otherwise the request `FindSuccessorSend { did: key, strict: false }` is sent
    /// to the hop that same step chose, never to `key` itself even when `key` is a direct peer
    /// (`key` would answer with its own successor), and the answer, a `FindSuccessorReport`
    /// under the request's transaction, resolves the returned [`SuccessorReport`]. The handle is
    /// registered before the request is sent, so its report always finds it; dropping it
    /// withdraws the lookup. The step and the hop come from one topology snapshot.
    pub async fn lookup_successor(&self, key: Did) -> Result<SuccessorLookup> {
        let next = match self.dht.find_successor(key)? {
            PeerRingAction::Some(successor) => {
                let bridged_via =
                    if successor != key && successor != self.dht.did && key != self.dht.did {
                        let state = self.dht.topology_state()?;
                        let target_dist = crate::dht::topology::dist(state.local, key);
                        let head_dist = crate::dht::topology::dist(state.local, successor);
                        state
                            .bridged
                            .iter()
                            .filter(|(&peer, &via)| {
                                peer != state.local
                                    && via != state.local
                                    && state.references(via)
                                    && !state.references(peer)
                                    && self.transport.get_connection(via).is_some()
                            })
                            .filter_map(|(&peer, &via)| {
                                let peer_dist = crate::dht::topology::dist(state.local, peer);
                                (target_dist <= peer_dist && peer_dist < head_dist)
                                    .then_some((peer_dist, via))
                            })
                            .min_by(|(dist_a, _), (dist_b, _)| dist_a.cmp(dist_b))
                            .map(|(_, via)| via)
                    } else {
                        None
                    };
                if let Some(via) = bridged_via {
                    via
                } else {
                    let correlation = LookupCorrelation::StorageResource(key);
                    self.transport
                        .observer()
                        .lookup_started(LookupKind::Successor, correlation);
                    self.transport.observer().lookup_finished(
                        LookupKind::Successor,
                        correlation,
                        LookupOutcome::Succeeded,
                    );
                    return Ok(SuccessorLookup::Local(successor));
                }
            }
            PeerRingAction::RemoteAction(next, _) => next,
            action => return Err(Error::PeerRingUnexpectedAction(Box::new(action))),
        };
        let request = Message::FindSuccessorSend(FindSuccessorSend {
            did: key,
            strict: false,
            then: FindSuccessorReportHandler::None,
        });
        let egress = self.transport.application_egress();
        let payload = egress.originate(request, key, Some(next)).await?;
        let report = self
            .transport
            .application()
            .lookups
            .register(payload.transaction.tx_id);
        egress.send_payload(payload).await?;
        Ok(SuccessorLookup::Routed(report))
    }

    /// Return local measurement counters for `peer`, if observed.
    pub async fn peer_measurement(&self, peer: Did) -> Option<PeerMeasurement> {
        self.transport.peer_measurement(peer).await
    }

    /// Return every retained local peer measurement.
    pub async fn peer_measurements(&self) -> Vec<PeerMeasurement> {
        self.transport.peer_measurements().await
    }

    /// Return one bounded page of retained local peer measurements.
    pub async fn peer_measurements_page(
        &self,
        after: Option<Did>,
        limit: NonZeroUsize,
    ) -> PeerMeasurementPage {
        self.transport.peer_measurements_page(after, limit).await
    }

    /// Check the status of swarm
    pub async fn inspect(&self) -> SwarmInspect {
        SwarmInspect::inspect(self).await
    }

    /// Return aggregate live relay-inbox state without identifiers or payloads.
    pub async fn mailbox_storage_inspect(&self) -> Result<MailboxStorageInspect> {
        MailboxStorageInspect::inspect(&self.dht).await
    }

    /// Return destination-scoped transaction replay counters.
    pub fn transaction_replay_counters(&self) -> ReplayCounters {
        self.transport.replay_counters()
    }

    /// Return aggregate final-destination origin-quota drop counters by logical lane and reason.
    pub fn origin_quota_counters(&self) -> OriginQuotaCounters {
        self.transport.origin_quota_counters()
    }
}

impl Swarm {
    /// Create an outbound transport connection offer for `peer`, wrapped in a signed
    /// [`MessagePayload`].
    pub async fn create_offer(&self, peer: Did) -> Result<MessagePayload> {
        self.offer_connection(peer)
            .await
            .map(|(_, payload)| payload)
    }

    /// Reserve an out-of-band connection generation for `peer` and execute step `0` of its
    /// handshake, returning `(attempt, None)` when a 0-step transport completes locally without
    /// emitting any signaling message, or `(attempt, Some(payload))` when an outbound step `0`
    /// `Message::Connect` payload is produced (#1291).
    pub async fn offer_connection_step(
        &self,
        peer: Did,
    ) -> Result<(ConnectionAttempt, Option<MessagePayload>)> {
        let (attempt, initial_step) = self
            .transport
            .prepare_connection_offer_owned_by(
                peer,
                self.transport_callback(),
                OfferOwner::External,
            )
            .await?;
        let offer_msg = match initial_step {
            transport::InitialOfferStep::Completed => {
                return Ok((ConnectionAttempt(attempt), None))
            }
            transport::InitialOfferStep::Send(offer_msg) => offer_msg,
        };

        // This payload has fake next_hop.
        // The invoker should fix it before sending.
        let payload = self
            .transport
            .settle_handshake_step(
                attempt,
                "wrapping connection offer",
                self.transport.application_egress().originate(
                    Message::Connect(offer_msg.clone()),
                    peer,
                    Some(self.did()),
                ),
            )
            .await?;
        if let Err(error) =
            self.transport
                .mark_offer_sent(attempt, &offer_msg, payload.transaction.tx_id)
        {
            return Err(self
                .transport
                .classify_step_failure(attempt, error, "marking connection offer sent")
                .await?);
        }

        Ok((ConnectionAttempt(attempt), Some(payload)))
    }

    /// Reserve a connection generation for `peer` and create its 2-step out-of-band offer,
    /// returning the attempt that names the generation so the caller can accept the answer for it
    /// or cancel it without touching a handshake the peer started meanwhile.
    ///
    /// The caller owns the offer and carries it out of band, so the attempt never sends it
    /// over the DHT as a counter-offer (#947). It prevails over a crossing overlay offer, which
    /// is refused; of a crossing out-of-band offer, one from a larger DID is refused and one from
    /// a smaller DID takes the slot (`Law (Tie-break)`). Transports that complete in 0 or 1 steps
    /// return [`rings_transport::error::Error::UnsupportedOperation`] here (use
    /// [`Self::offer_connection_step`] or [`Self::connect`]).
    pub async fn offer_connection(&self, peer: Did) -> Result<(ConnectionAttempt, MessagePayload)> {
        let (attempt, initial_step) = self
            .transport
            .prepare_connection_offer_owned_by(
                peer,
                self.transport_callback(),
                OfferOwner::External,
            )
            .await?;
        let offer_msg = match initial_step {
            transport::InitialOfferStep::Send(offer_msg) if !offer_msg.step.is_final() => offer_msg,
            transport::InitialOfferStep::Completed | transport::InitialOfferStep::Send(_) => {
                let err = Error::Transport(rings_transport::error::Error::UnsupportedOperation(
                    "out-of-band offer_connection requires a non-final initial offer; use offer_connection_step or Swarm::connect"
                        .to_string(),
                ));
                return Err(self
                    .transport
                    .classify_step_failure(attempt, err, "creating out-of-band connection offer")
                    .await?);
            }
        };

        // This payload has fake next_hop.
        // The invoker should fix it before sending.
        let payload = self
            .transport
            .settle_handshake_step(
                attempt,
                "wrapping connection offer",
                self.transport.application_egress().originate(
                    Message::Connect(offer_msg.clone()),
                    peer,
                    Some(self.did()),
                ),
            )
            .await?;
        if let Err(error) =
            self.transport
                .mark_offer_sent(attempt, &offer_msg, payload.transaction.tx_id)
        {
            return Err(self
                .transport
                .classify_step_failure(attempt, error, "marking connection offer sent")
                .await?);
        }

        Ok((ConnectionAttempt(attempt), payload))
    }

    /// Verify and apply an out-of-band initiator `Message::Connect` handshake step, returning
    /// `OfferReply::Answer(None)` when a final inbound step completes the handshake without an
    /// outbound reply, `OfferReply::Answer(Some(payload))` when a responder `Message::Connect`
    /// reply is produced, or `OfferReply::CounterOffer(payload)` when this node's prevailing offer
    /// wins.
    pub async fn answer_offer_step(
        &self,
        offer_payload: MessagePayload,
    ) -> Result<OfferReply<Option<MessagePayload>, MessagePayload>> {
        if !offer_payload
            .verify_transaction_and_payload_at(self.network_id(), self.transport.now_ms())
        {
            return Err(Error::Crypto(
                rings_crypto::error::CryptoError::VerifySignatureFailed,
            ));
        }

        let Message::Connect(msg) = offer_payload.transaction.data()? else {
            return Err(Error::InvalidMessage("Should be Connect".to_string()));
        };
        if !msg.step.is_initiator_step() {
            return Err(Error::InvalidMessage(
                "Connect step must be an initiator offer or continuation".to_string(),
            ));
        }
        if offer_payload.transaction.destination != self.did() {
            return Err(Error::InvalidMessage(
                "Connect destination does not match this node".to_string(),
            ));
        }
        self.transport
            .admit_final_transaction(
                &offer_payload.transaction,
                MessageCategory::DhtControl.into(),
                Principal::Local,
            )
            .await?;

        let peer = offer_payload.transaction.origin();
        match self
            .transport
            .answer_remote_connection(peer, self.transport_callback(), &msg)
            .await?
        {
            OfferReply::Answer(Some(CreatedAnswer { attempt, report })) => self
                .transport
                .settle_handshake_step(
                    attempt,
                    "wrapping connection answer",
                    self.transport.application_egress().originate(
                        Message::Connect(report),
                        peer,
                        Some(self.did()),
                    ),
                )
                .await
                .map(|payload| OfferReply::Answer(Some(payload))),
            OfferReply::Answer(None) => Ok(OfferReply::Answer(None)),
            OfferReply::CounterOffer(CounterOffer { offer, .. }) => self
                .transport
                .application_egress()
                .originate(Message::Connect(offer), peer, Some(self.did()))
                .await
                .map(OfferReply::CounterOffer),
        }
    }

    /// Answer the offer of remote connection. This function will verify the answer payload and
    /// will wrap the answer inside a payload with verification.
    ///
    /// The offer is carried out of band, so it prevails over this node's own sent overlay offer
    /// to the same peer, which is released (`Law (Tie-break)`), and the reply is
    /// [`OfferReply::Answer`], a final responder `Message::Connect` for the peer's
    /// `accept_answer`: a counter-offer would leave the peer to deliver its answer through this
    /// node's `accept_answer`, which a node's public HTTP API does not serve. Crossing no edge,
    /// the offer opens a replay stream on this node's local share.
    pub async fn answer_offer(
        &self,
        offer_payload: MessagePayload,
    ) -> Result<OfferReply<MessagePayload, MessagePayload>> {
        if !offer_payload
            .verify_transaction_and_payload_at(self.network_id(), self.transport.now_ms())
        {
            return Err(Error::Crypto(
                rings_crypto::error::CryptoError::VerifySignatureFailed,
            ));
        }

        let Message::Connect(msg) = offer_payload.transaction.data()? else {
            return Err(Error::InvalidMessage("Should be Connect".to_string()));
        };
        if !msg.step.is_initiator_step() {
            return Err(Error::InvalidMessage(
                "Connect step must be an initiator offer".to_string(),
            ));
        }
        if offer_payload.transaction.destination != self.did() {
            return Err(Error::InvalidMessage(
                "Connect destination does not match this node".to_string(),
            ));
        }
        if msg.step != ConnectStep::InitialOffer {
            return Err(Error::Transport(
                rings_transport::error::Error::UnsupportedOperation(
                    "out-of-band answer_offer requires ConnectStep::InitialOffer; use answer_offer_step"
                        .to_string(),
                ),
            ));
        }
        self.transport
            .admit_final_transaction(
                &offer_payload.transaction,
                MessageCategory::DhtControl.into(),
                Principal::Local,
            )
            .await?;

        let peer = offer_payload.transaction.origin();
        // The reply payload has a fake next_hop; the invoker fixes it before sending.
        match self
            .transport
            .answer_remote_connection(peer, self.transport_callback(), &msg)
            .await?
        {
            OfferReply::Answer(Some(CreatedAnswer { attempt, report }))
                if report.step.is_final() =>
            {
                self.transport
                    .settle_handshake_step(
                        attempt,
                        "wrapping connection answer",
                        self.transport.application_egress().originate(
                            Message::Connect(report),
                            peer,
                            Some(self.did()),
                        ),
                    )
                    .await
                    .map(OfferReply::Answer)
            }
            OfferReply::Answer(Some(CreatedAnswer { attempt, .. })) => {
                let err = Error::Transport(rings_transport::error::Error::UnsupportedOperation(
                    "out-of-band answer_offer requires a 2-step transport; use answer_offer_step or Swarm::connect"
                        .to_string(),
                ));
                Err(self
                    .transport
                    .classify_step_failure(attempt, err, "answering out-of-band offer")
                    .await?)
            }
            OfferReply::Answer(None) => {
                if let Some(attempt) = self.transport.unadmitted_attempt(peer)? {
                    self.transport
                        .abandon_pending_connection(attempt, "answering out-of-band offer")
                        .await;
                }
                Err(Error::Transport(
                    rings_transport::error::Error::UnsupportedOperation(
                        "out-of-band answer_offer completed without a reply payload; use answer_offer_step"
                            .to_string(),
                    ),
                ))
            }
            OfferReply::CounterOffer(CounterOffer { offer, .. }) => self
                .transport
                .application_egress()
                .originate(Message::Connect(offer), peer, Some(self.did()))
                .await
                .map(OfferReply::CounterOffer),
        }
    }

    /// Verify a remote responder `Message::Connect` handshake step and apply it to the pending
    /// initiator handshake (#1291), returning `Ok(None)` when a final report completes the
    /// handshake or `Ok(Some(payload))` containing the next signed even `Message::Connect`
    /// continuation step for `>= 3`-step out-of-band handshakes.
    pub async fn accept_answer_step(
        &self,
        answer_payload: MessagePayload,
    ) -> Result<Option<MessagePayload>> {
        self.accept_answer_step_with(None, answer_payload).await
    }

    /// Verify a remote responder `Message::Connect` handshake step and apply it to the exact
    /// initiator generation `attempt` reserved by [`Swarm::offer_connection_step`] (#1291),
    /// returning `Ok(None)` when a final report completes the handshake or `Ok(Some(payload))`
    /// containing the next signed even `Message::Connect` continuation step.
    pub async fn accept_answer_step_for(
        &self,
        attempt: ConnectionAttempt,
        answer_payload: MessagePayload,
    ) -> Result<Option<MessagePayload>> {
        self.accept_answer_step_with(Some(attempt.0), answer_payload)
            .await
    }

    /// Verify a remote responder `Message::Connect` handshake step and apply it to the pending
    /// generation, or to `expected` only, returning the next signed continuation offer if the
    /// handshake continues.
    async fn accept_answer_step_with(
        &self,
        expected: Option<PendingConnectionAttempt>,
        answer_payload: MessagePayload,
    ) -> Result<Option<MessagePayload>> {
        if !answer_payload
            .verify_transaction_and_payload_at(self.network_id(), self.transport.now_ms())
        {
            return Err(Error::Crypto(
                rings_crypto::error::CryptoError::VerifySignatureFailed,
            ));
        }

        let Message::Connect(ref msg) = answer_payload.transaction.data()? else {
            return Err(Error::InvalidMessage("Should be Connect".to_string()));
        };
        if !msg.step.is_responder_step() {
            return Err(Error::InvalidMessage(
                "Connect step must be a responder answer".to_string(),
            ));
        }
        if answer_payload.transaction.destination != self.did() {
            return Err(Error::InvalidMessage(
                "Connect destination does not match this node".to_string(),
            ));
        }
        self.transport
            .admit_final_transaction(
                &answer_payload.transaction,
                MessageCategory::DhtControl.into(),
                Principal::Local,
            )
            .await?;

        let peer = answer_payload.transaction.signer();
        match self
            .transport
            .accept_remote_connection(peer, msg, expected, None)
            .await?
        {
            InitiatorReplyOutcome::Completed => Ok(None),
            InitiatorReplyOutcome::Continue {
                attempt,
                offer: next_offer,
            } => {
                let payload = self
                    .transport
                    .settle_handshake_step(
                        attempt,
                        "wrapping continuation connection offer",
                        self.transport.application_egress().originate(
                            Message::Connect(next_offer.clone()),
                            peer,
                            Some(self.did()),
                        ),
                    )
                    .await?;
                if let Err(error) =
                    self.transport
                        .mark_offer_sent(attempt, &next_offer, payload.transaction.tx_id)
                {
                    return Err(self
                        .transport
                        .classify_step_failure(
                            attempt,
                            error,
                            "marking continuation connection offer sent",
                        )
                        .await?);
                }
                Ok(Some(payload))
            }
        }
    }

    /// Verify a remote connection answer payload and apply it to the pending handshake, returning
    /// `Ok(())` once the handshake completes.
    pub async fn accept_answer(&self, answer_payload: MessagePayload) -> Result<()> {
        self.accept_answer_with(None, answer_payload).await
    }

    /// Accept the answer of remote connection for the generation `attempt` reserved by
    /// [`Swarm::offer_connection`]; refused as `ConnectionAttemptSuperseded` when the peer's slot
    /// now holds another generation, so the answer is never applied to a handshake the peer
    /// started.
    pub async fn accept_answer_for(
        &self,
        attempt: ConnectionAttempt,
        answer_payload: MessagePayload,
    ) -> Result<()> {
        self.accept_answer_with(Some(attempt.0), answer_payload)
            .await
    }

    /// Verify the answer payload and apply it to the pending generation, or to `expected` only.
    /// Carried out of band, the answer opens a replay stream on this node's local share.
    async fn accept_answer_with(
        &self,
        expected: Option<PendingConnectionAttempt>,
        answer_payload: MessagePayload,
    ) -> Result<()> {
        if !answer_payload
            .verify_transaction_and_payload_at(self.network_id(), self.transport.now_ms())
        {
            return Err(Error::Crypto(
                rings_crypto::error::CryptoError::VerifySignatureFailed,
            ));
        }

        let Message::Connect(ref msg) = answer_payload.transaction.data()? else {
            return Err(Error::InvalidMessage("Should be Connect".to_string()));
        };
        if !msg.step.is_responder_step() {
            return Err(Error::InvalidMessage(
                "Connect step must be a responder answer".to_string(),
            ));
        }
        if answer_payload.transaction.destination != self.did() {
            return Err(Error::InvalidMessage(
                "Connect destination does not match this node".to_string(),
            ));
        }
        if !msg.step.is_final() {
            return Err(Error::InvalidMessage(
                "out-of-band accept_answer requires a final Connect answer; use accept_answer_step"
                    .to_string(),
            ));
        }
        self.transport
            .admit_final_transaction(
                &answer_payload.transaction,
                MessageCategory::DhtControl.into(),
                Principal::Local,
            )
            .await?;

        let peer = answer_payload.transaction.signer();
        match self
            .transport
            .accept_remote_connection(peer, msg, expected, None)
            .await?
        {
            InitiatorReplyOutcome::Completed => Ok(()),
            InitiatorReplyOutcome::Continue { .. } => Err(Error::InvalidMessage(
                "out-of-band accept_answer received non-final multi-step Connect answer"
                    .to_string(),
            )),
        }
    }
}

/// Proof token returned by [`Swarm::prepare_delegatee_key_rotation`] after validating account DID,
/// delegator signature, and strict signing-horizon monotonicity (#1291).
///
/// Holds rotation exclusion across Phase 1 -> durable persistence -> [`Self::commit`], so neither
/// [`Swarm::set_delegatee_key`] nor another [`Swarm::prepare_delegatee_key_rotation`] can interleave
/// and regress the signing horizon before Phase 2 commits.
#[must_use = "dropping SwarmRotationCommit without calling .commit() discards the prepared key rotation"]
pub struct SwarmRotationCommit<'a> {
    /// Bound swarm whose delegatee key will be updated on commit.
    swarm: &'a Swarm,
    /// Rotation exclusion guard held until the commit completes or is dropped.
    _rotation_guard: std::sync::MutexGuard<'a, ()>,
    /// Pre-validated delegatee key to install on commit.
    next_key: DelegateeKey,
}

impl SwarmRotationCommit<'_> {
    /// Infallibly install the pre-validated [`DelegateeKey`] into the bound [`Swarm`].
    pub fn commit(self) {
        self.swarm
            .transport
            .commit_delegatee_key_unchecked(self.next_key);
    }
}
