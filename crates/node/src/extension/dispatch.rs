//! Direct per-namespace dispatch router attached to core's [`ApplicationOutlet`].
//!
//! ```text
//!   ApplicationOutlet (core) ──NamespaceRouter──▶ SharedPeerFactQueue[namespace] ──worker──▶ Route::dispatch
//!                             (zero staging queue,   (bounded by 256 items & 16 MiB,           └─▶ Route::observe_link
//!                              never blocks)          O(1) per-peer FactTransition)
//! ```
//!
//! Laws:
//! - Inbound [`AppMessage`] frames and [`SwarmEvent`] peer facts route directly into per-namespace
//!   [`SharedPeerFactQueue`] instances (`rings_core::swarm::application`), without an intermediate
//!   64 MiB staging inbox or reader pump task.
//! - Each registered namespace's messages are dispatched in arrival order, one at a time; a slow
//!   protocol holds back only its own namespace queue while holding its [`MessagePermit`] across
//!   `Route::dispatch`.
//! - Stored relay mail reserves capacity directly inside its target namespace's queue via
//!   [`ApplicationRouter::try_reserve`]: a full namespace defers only stored delivery (`None`),
//!   and the consumption signal fires once that namespace's worker dequeues the message (`#936`).
//! - Per-peer control facts share the canonical [`FactTransition`] state machine in `rings-core`
//!   (`#966`, `#969`, `#1214`).
//!
//! [`ApplicationOutlet`]: rings_core::swarm::Swarm::attach_application_router
//! [`MessagePermit`]: rings_core::swarm::application::MessagePermit

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use bytes::Bytes;
use futures::FutureExt;
use rings_core::dht::Did;
use rings_core::lifecycle::StopToken;
use rings_core::message::AppMessage;
use rings_core::swarm::application::ApplicationMessage;
use rings_core::swarm::application::ApplicationRouteOutcome;
use rings_core::swarm::application::ApplicationRouter;
use rings_core::swarm::application::Dequeued;
use rings_core::swarm::application::FactTransition;
use rings_core::swarm::application::MessageReservation;
use rings_core::swarm::application::QueueLimits;
use rings_core::swarm::application::QueueRefusal;
use rings_core::swarm::application::RouterReservationCommit;
use rings_core::swarm::application::SharedPeerFactQueue;
use rings_core::swarm::application::SwarmEvent;
use rings_core::swarm::application::APPLICATION_INBOX_WEIGHT;
#[cfg(all(test, rings_native))]
use rings_core::swarm::application::PEER_RUN_FACT_BOUND;
use serde::Serialize;

use crate::extension::ext::Core;
use crate::extension::ext::LinkFact;
use crate::extension::ext::Route;
use crate::extension::BackendObserver;
use crate::tasks::NodeTasks;

/// Envelopes one namespace may hold, queued or in dispatch, before further ones are dropped.
const NAMESPACE_QUEUE_CAPACITY: usize = 256;

/// Encoded bytes one namespace may hold, queued or in dispatch, before further envelopes are
/// dropped: a quarter of [`APPLICATION_INBOX_WEIGHT`].
const NAMESPACE_QUEUE_WEIGHT: usize = APPLICATION_INBOX_WEIGHT / 4;

/// Canonical [`QueueLimits`] of one namespace's [`SharedPeerFactQueue`].
const NAMESPACE_QUEUE_LIMITS: QueueLimits = QueueLimits {
    max_messages: Some(NAMESPACE_QUEUE_CAPACITY),
    max_weight: NAMESPACE_QUEUE_WEIGHT,
};

/// Maximum control facts one peer may retain across an entire namespace queue holding at most
/// [`NAMESPACE_QUEUE_CAPACITY`] envelopes (`3 * k + 4` for `k <= NAMESPACE_QUEUE_CAPACITY`).
#[cfg(all(test, rings_native))]
const NAMESPACE_PEER_FACT_BOUND: usize = 3 * NAMESPACE_QUEUE_CAPACITY + PEER_RUN_FACT_BOUND;

/// Why the router dropped a namespaced [`AppMessage`] instead of dispatching it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DispatchDrop {
    /// No protocol is registered under the message's namespace.
    Unregistered,
    /// The namespace's queue was full, by count or by bytes.
    QueueFull,
    /// No worker runs the namespace's queue: there was no runtime to start one.
    Unserved,
}

/// The namespaced messages the router dropped, by [`DispatchDrop`] reason.
#[derive(Debug, Default)]
pub(crate) struct DispatchDrops {
    /// Number of messages targeting an unregistered namespace.
    unregistered: AtomicU64,
    /// Number of messages refused because the namespace queue was full.
    queue_full: AtomicU64,
    /// Number of messages refused because no worker served the namespace queue.
    unserved: AtomicU64,
}

/// A reading of the namespaced messages the router dropped, by reason; each count is cumulative
/// since the provider was created.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchDropCounters {
    /// Messages of a namespace no protocol is registered under.
    pub unregistered: u64,
    /// Messages refused by their namespace's full queue.
    pub queue_full: u64,
    /// Messages of a namespace no worker could be started for.
    pub unserved: u64,
}

impl DispatchDrops {
    /// The counter of `reason`.
    fn counter(&self, reason: DispatchDrop) -> &AtomicU64 {
        match reason {
            DispatchDrop::Unregistered => &self.unregistered,
            DispatchDrop::QueueFull => &self.queue_full,
            DispatchDrop::Unserved => &self.unserved,
        }
    }

    /// Count one message from `from` in `namespace` dropped for `reason`, rate-limiting WARN log
    /// lines to power-of-two milestones.
    fn record(&self, reason: DispatchDrop, from: Did, namespace: &str) {
        let dropped = self
            .counter(reason)
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if dropped.is_power_of_two() {
            tracing::warn!(
                ?reason,
                %from,
                namespace,
                dropped,
                "application envelope dropped"
            );
        } else {
            tracing::debug!(
                ?reason,
                %from,
                namespace,
                dropped,
                "application envelope dropped"
            );
        }
    }

    /// The counts so far.
    pub(crate) fn counters(&self) -> DispatchDropCounters {
        DispatchDropCounters {
            unregistered: self.unregistered.load(Ordering::Relaxed),
            queue_full: self.queue_full.load(Ordering::Relaxed),
            unserved: self.unserved.load(Ordering::Relaxed),
        }
    }
}

/// Verified namespaced envelope queued for one protocol worker.
struct QueuedEnvelope {
    /// Resolved protocol route for the message's namespace.
    route: Route,
    /// Verified sender account DID of the message.
    from: Did,
    /// Verified session-key DID delegated by `from`.
    origin_delegatee: Did,
    /// Verified `32`-byte `ML-KEM-768` commitment digest from `from`'s `Delegation`.
    origin_kem_digest: [u8; 32],
    /// Payload bytes to dispatch.
    payload: Bytes,
}

/// Fact item paired with its resolved [`Route`] inside a namespace queue.
type QueuedFact = (Route, LinkFact);

/// Producer handle for one namespace's [`SharedPeerFactQueue`].
#[derive(Clone)]
struct NamespaceQueue {
    /// Canonical shared queue backing this namespace.
    shared: Arc<SharedPeerFactQueue<QueuedEnvelope, QueuedFact>>,
}

impl NamespaceQueue {
    /// Reserves capacity for one envelope of `weight` bytes.
    fn try_reserve(
        &self,
        weight: usize,
    ) -> Result<MessageReservation<QueuedEnvelope, QueuedFact>, DispatchDrop> {
        self.shared
            .try_reserve(weight)
            .map_err(|refusal| match refusal {
                QueueRefusal::Closed => DispatchDrop::Unserved,
                QueueRefusal::Full => DispatchDrop::QueueFull,
            })
    }

    /// Enqueues an envelope onto this namespace queue without waiting.
    fn submit_envelope(
        &self,
        route: Route,
        from: Did,
        origin_delegatee: Did,
        origin_kem_digest: [u8; 32],
        payload: Bytes,
        weight: usize,
    ) -> Result<(), DispatchDrop> {
        let reservation = self.try_reserve(weight)?;
        reservation.commit(
            QueuedEnvelope {
                route,
                from,
                origin_delegatee,
                origin_kem_digest,
                payload,
            },
            None,
        );
        Ok(())
    }

    /// Records `fact` for `route` under the canonical [`FactTransition`] coalescing policy.
    fn tell(&self, route: Route, fact: LinkFact) -> FactTransition {
        let transition = self
            .shared
            .record_fact(fact.into_swarm_event(), (route, fact));
        if transition == FactTransition::Closed {
            tracing::error!(?fact, "no worker to deliver a link fact");
        }
        transition
    }
}

/// Closes the producer side when the router drops its [`NamespaceQueue`] entry.
struct QueueProducerGuard {
    /// Queue whose sender side closes on drop.
    queue: NamespaceQueue,
}

impl Drop for QueueProducerGuard {
    fn drop(&mut self) {
        self.queue.shared.close_sender();
    }
}

/// Worker-side guard that closes the consumer side when the worker exits or fails to spawn.
struct WorkerReceiverGuard {
    /// Queue whose receiver side closes on drop.
    shared: Arc<SharedPeerFactQueue<QueuedEnvelope, QueuedFact>>,
}

impl Drop for WorkerReceiverGuard {
    fn drop(&mut self) {
        self.shared.close_receiver();
    }
}

/// Creates a paired producer and worker guard over one canonical [`SharedPeerFactQueue`].
fn channel() -> (NamespaceQueue, WorkerReceiverGuard) {
    let shared = SharedPeerFactQueue::new(NAMESPACE_QUEUE_LIMITS);
    (
        NamespaceQueue {
            shared: Arc::clone(&shared),
        },
        WorkerReceiverGuard { shared },
    )
}

/// Starts the worker of one namespace as a node task of `tasks`, ending once `stop` is requested
/// or its producer closes and drains.
fn spawn_worker(tasks: &NodeTasks, stop: StopToken) -> QueueProducerGuard {
    let (queue, receiver) = channel();
    let drain = drain(receiver);
    let worker = async move {
        let stopped = stop.stopped().fuse();
        let drain = drain.fuse();
        futures::pin_mut!(stopped, drain);
        futures::select_biased! {
            () = stopped => {},
            () = drain => {},
        }
    };
    if tasks.spawn(worker).is_err() {
        tracing::error!("no runtime to run a namespace dispatch worker");
    }
    QueueProducerGuard { queue }
}

/// Dispatches every item of `receiver` in arrival order, holding each envelope's
/// [`MessagePermit`](rings_core::swarm::application::MessagePermit) until `Route::dispatch`
/// completes or cancels.
async fn drain(receiver: WorkerReceiverGuard) {
    while let Some(item) = receiver.shared.next().await {
        let dispatched = match item {
            Dequeued::Message {
                message:
                    QueuedEnvelope {
                        route,
                        from,
                        origin_delegatee,
                        origin_kem_digest,
                        payload,
                    },
                permit,
            } => {
                let _permit = permit;
                route
                    .dispatch(from, origin_delegatee, origin_kem_digest, payload)
                    .await
            }
            Dequeued::Fact((route, fact)) => route.observe_link(fact).await,
        };
        if let Err(error) = dispatched {
            tracing::warn!(error = ?error, "protocol dispatch failed");
        }
    }
}

/// Direct [`ApplicationRouter`] routing core's inbound application frames and peer facts straight
/// into per-namespace [`SharedPeerFactQueue`] workers.
pub(crate) struct NamespaceRouter {
    /// Shared extension registry core holding weak `Processor` access and protocol routes.
    core: Core,
    /// Lazily spawned per-namespace queues protected by a leaf mutex.
    queues: Mutex<HashMap<String, QueueProducerGuard>>,
    /// Cumulative drop counters shared with [`Provider`](crate::provider::Provider).
    drops: Arc<DispatchDrops>,
    /// Optional observer notified of link facts and inbound [`AppMessage`] frames.
    observer: Option<Arc<dyn BackendObserver>>,
    /// Stop token bounding all spawned namespace workers.
    stop: StopToken,
    /// Set once [`ApplicationRouter::release`] has been invoked.
    released: AtomicBool,
}

impl NamespaceRouter {
    /// Creates a new router over `core`, recording drops in `drops` and notifying `observer`.
    pub(crate) fn new(
        core: Core,
        drops: Arc<DispatchDrops>,
        observer: Option<Arc<dyn BackendObserver>>,
        stop: StopToken,
    ) -> Self {
        Self {
            core,
            queues: Mutex::new(HashMap::new()),
            drops,
            observer,
            stop,
            released: AtomicBool::new(false),
        }
    }

    /// Locks the per-namespace queue map, recovering safely on poison.
    fn lock_queues(&self) -> MutexGuard<'_, HashMap<String, QueueProducerGuard>> {
        self.queues.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Resolves or lazily spawns the [`NamespaceQueue`] for `namespace`.
    fn queue_for(&self, namespace: &str) -> NamespaceQueue {
        let mut queues = self.lock_queues();
        if let Some(existing) = queues.get(namespace) {
            return existing.queue.clone();
        }
        let spawned = spawn_worker(self.core.tasks(), self.stop.clone());
        let handle = spawned.queue.clone();
        queues.insert(namespace.to_owned(), spawned);
        handle
    }

    /// Routes a live namespaced or raw [`AppMessage`] from `from` (signed by `origin_delegatee`).
    pub(crate) fn submit(
        &self,
        from: Did,
        origin_delegatee: Did,
        origin_kem_digest: [u8; 32],
        app: AppMessage,
    ) {
        let Some(namespace) = app.proto.namespace() else {
            return;
        };
        let Some(route) = self.core.route(namespace) else {
            self.drops
                .record(DispatchDrop::Unregistered, from, namespace);
            return;
        };
        let queue = self.queue_for(namespace);
        let weight = app.payload.len().saturating_add(namespace.len());
        match queue.submit_envelope(
            route.clone(),
            from,
            origin_delegatee,
            origin_kem_digest,
            app.payload,
            weight,
        ) {
            Ok(()) => {}
            Err(DispatchDrop::QueueFull) => {
                self.drops.record(DispatchDrop::QueueFull, from, namespace);
                if self.core.peer_admitted(from) {
                    queue.tell(route, LinkFact::Dropped(from));
                }
            }
            Err(reason) => self.drops.record(reason, from, namespace),
        }
    }

    /// Broadcasts `fact` to every registered namespace's queue under [`FactTransition`] coalescing.
    pub(crate) fn submit_link_fact(&self, fact: LinkFact) {
        for (namespace, route) in self.core.routes() {
            let queue = self.queue_for(&namespace);
            queue.tell(route, fact);
        }
    }
}

impl ApplicationRouter for NamespaceRouter {
    fn deliver(&self, message: ApplicationMessage) -> ApplicationRouteOutcome {
        if self.released.load(Ordering::Acquire) || self.stop.should_stop() {
            return ApplicationRouteOutcome::Unserved;
        }
        let from = message.from;
        let origin_delegatee = message.origin_delegatee;
        let origin_kem_digest = message.origin_kem_digest;
        let app = message.data.into_app();
        if let Some(observer) = self.observer.as_deref() {
            observer.app_message(from, &app);
        }
        self.submit(from, origin_delegatee, origin_kem_digest, app);
        ApplicationRouteOutcome::Handled
    }

    fn try_reserve(&self, message: &ApplicationMessage) -> Option<RouterReservationCommit> {
        if self.released.load(Ordering::Acquire) || self.stop.should_stop() {
            return None;
        }
        let app = message.data.as_app();
        let observer = self.observer.clone();
        let Some(namespace) = app.proto.namespace() else {
            return Some(Box::new(move |msg, consumed| {
                let app = msg.data.into_app();
                if let Some(obs) = observer.as_deref() {
                    obs.app_message(msg.from, &app);
                }
                let _ = consumed.send(());
            }));
        };
        let Some(route) = self.core.route(namespace) else {
            let drops = Arc::clone(&self.drops);
            let ns = namespace.to_owned();
            return Some(Box::new(move |msg, consumed| {
                let app = msg.data.into_app();
                if let Some(obs) = observer.as_deref() {
                    obs.app_message(msg.from, &app);
                }
                drops.record(DispatchDrop::Unregistered, msg.from, &ns);
                let _ = consumed.send(());
            }));
        };

        let queue = self.queue_for(namespace);
        let weight = app.payload.len().saturating_add(namespace.len());
        let reservation = queue.try_reserve(weight).ok()?;
        Some(Box::new(move |msg, consumed| {
            let from = msg.from;
            let origin_delegatee = msg.origin_delegatee;
            let origin_kem_digest = msg.origin_kem_digest;
            let app = msg.data.into_app();
            if let Some(obs) = observer.as_deref() {
                obs.app_message(from, &app);
            }
            reservation.commit(
                QueuedEnvelope {
                    route,
                    from,
                    origin_delegatee,
                    origin_kem_digest,
                    payload: app.payload,
                },
                Some(consumed),
            );
        }))
    }

    fn announce(&self, event: SwarmEvent) {
        if self.released.load(Ordering::Acquire) || self.stop.should_stop() {
            return;
        }
        if let Some(fact) = LinkFact::of(&event) {
            self.submit_link_fact(fact);
            if let Some(observer) = self.observer.as_deref() {
                observer.link_fact(fact);
            }
        }
    }

    fn close(&self) {
        for guard in self.lock_queues().values() {
            guard.queue.shared.close_sender();
        }
    }

    fn release(&self) {
        self.released.store(true, Ordering::Release);
        for (_, guard) in self.lock_queues().drain() {
            guard.queue.shared.close_receiver();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DispatchDrop;
    use super::DispatchDropCounters;
    use super::DispatchDrops;
    use super::NAMESPACE_QUEUE_CAPACITY;
    use super::NAMESPACE_QUEUE_LIMITS;
    use super::NAMESPACE_QUEUE_WEIGHT;

    #[test]
    fn test_each_drop_is_counted_under_its_own_reason() {
        use rings_core::dht::Did;

        let peer = Did::from(1_u32);
        let drops = DispatchDrops::default();
        drops.record(DispatchDrop::Unregistered, peer, "unknown");
        drops.record(DispatchDrop::QueueFull, peer, "ns");
        drops.record(DispatchDrop::QueueFull, peer, "ns");
        assert_eq!(drops.counters(), DispatchDropCounters {
            unregistered: 1,
            queue_full: 2,
            unserved: 0,
        });
    }

    /// Law: a queue admits an envelope iff it holds fewer than `NAMESPACE_QUEUE_CAPACITY`
    /// envelopes within its weight; dropping a permit makes room again.
    #[test]
    fn test_a_queue_admits_envelopes_up_to_its_capacity() {
        use rings_core::swarm::application::SharedPeerFactQueue;

        let queue = SharedPeerFactQueue::<(), ()>::new(NAMESPACE_QUEUE_LIMITS);
        let mut reservations = Vec::with_capacity(NAMESPACE_QUEUE_CAPACITY);
        for _ in 0..NAMESPACE_QUEUE_CAPACITY {
            reservations.push(queue.try_reserve(1).expect("within capacity"));
        }
        assert!(queue.try_reserve(1).is_err());
        reservations.pop();
        assert!(queue.try_reserve(1).is_ok());
    }

    #[test]
    fn test_an_empty_queue_admits_any_envelope() {
        assert!(NAMESPACE_QUEUE_LIMITS.admits_weight(0, NAMESPACE_QUEUE_WEIGHT.saturating_mul(4)));
    }

    #[test]
    fn test_a_holding_queue_admits_up_to_its_weight_only() {
        assert!(NAMESPACE_QUEUE_LIMITS.admits_weight(1, NAMESPACE_QUEUE_WEIGHT - 1));
        assert!(!NAMESPACE_QUEUE_LIMITS.admits_weight(1, NAMESPACE_QUEUE_WEIGHT));
    }

    #[cfg(rings_native)]
    mod native {
        use std::sync::Arc;
        use std::sync::Mutex;
        use std::time::Duration;

        use async_trait::async_trait;
        use bytes::Bytes;
        use rings_core::delegation::DelegateeKey;
        use rings_core::dht::Did;
        use rings_core::ecc::SecretKey;
        use rings_core::lifecycle::StopSource;
        use rings_core::message::AppMessage;
        use rings_core::message::ProtocolId;
        use rings_core::swarm::application::ApplicationData;
        use rings_core::swarm::application::ApplicationMessage;
        use rings_core::swarm::application::ApplicationRouter;
        use rings_core::swarm::application::Dequeued;
        use rings_core::swarm::application::FactTransition;
        use rings_core::swarm::application::PEER_RUN_FACT_BOUND;

        use super::super::channel;
        use super::super::DispatchDrops;
        use super::super::NamespaceRouter;
        use super::super::NAMESPACE_PEER_FACT_BOUND;
        use super::super::NAMESPACE_QUEUE_CAPACITY;
        use crate::extension::ext::Ctx;
        use crate::extension::ext::EffectScope;
        use crate::extension::ext::Extensions;
        use crate::extension::ext::Interpret;
        use crate::extension::ext::LinkFact;
        use crate::extension::ext::Protocol;
        use crate::extension::ext::Reject;
        use crate::extension::ext::Route;
        use crate::extension::ext::Transition;
        use crate::extension::ext::Wire;
        use crate::processor::ProcessorBuilder;
        use crate::processor::ProcessorConfig;

        #[derive(Clone, Debug, Eq, PartialEq)]
        enum ObservedItem {
            Payload(Did, Bytes),
            Fact(LinkFact),
        }

        struct TestProtocol {
            namespace: &'static str,
        }

        impl Protocol for TestProtocol {
            type State = ();
            type Event = ObservedItem;
            type Effect = ObservedItem;

            fn namespace(&self) -> &str {
                self.namespace
            }

            fn init(&self) -> Self::State {}

            fn decode(&self, wire: Wire<'_>) -> std::result::Result<Self::Event, Reject> {
                Ok(ObservedItem::Payload(
                    wire.from,
                    Bytes::copy_from_slice(wire.payload),
                ))
            }

            fn step(
                &self,
                _ctx: Ctx<'_, Self::State>,
                event: Self::Event,
            ) -> Transition<Self::State, Self::Effect> {
                Transition::with((), vec![event])
            }

            fn link_fact(&self, fact: LinkFact) -> Option<Self::Event> {
                Some(ObservedItem::Fact(fact))
            }
        }

        struct RecordingInterpreter {
            observed: Arc<Mutex<Vec<ObservedItem>>>,
        }

        #[async_trait]
        impl Interpret for RecordingInterpreter {
            type Effect = ObservedItem;

            async fn run(
                &self,
                _scope: &EffectScope,
                effect: Self::Effect,
            ) -> crate::error::Result<Vec<Bytes>> {
                self.observed.lock().expect("observed log").push(effect);
                Ok(Vec::new())
            }
        }

        fn test_extensions_and_route(namespace: &'static str) -> (Extensions, Route) {
            let key = DelegateeKey::new_with_seckey(&SecretKey::random()).expect("delegatee key");
            let config = ProcessorConfig::new(1, String::new(), key, 1);
            let processor = ProcessorBuilder::from_config(&config)
                .expect("builder")
                .advertise_presence(false)
                .build()
                .expect("processor");
            let extensions = Extensions::new(Arc::new(processor));
            extensions
                .register(TestProtocol { namespace }, RecordingInterpreter {
                    observed: Arc::new(Mutex::new(Vec::new())),
                })
                .expect("register test protocol");
            let route = extensions.core().route(namespace).expect("resolved route");
            (extensions, route)
        }

        /// Law (#966): at most one `Dropped` fact per peer generation waits in a queue; once the
        /// worker takes it, a later drop from that peer is told again.
        #[tokio::test]
        async fn test_a_drop_is_told_once_while_its_fact_waits() {
            let (_extensions, route) = test_extensions_and_route("drop-once");
            let (sender, _receiver) = channel();
            let peer = Did::from(7_u32);

            assert_eq!(
                sender.tell(route.clone(), LinkFact::Dropped(peer)),
                FactTransition::Queued
            );
            assert_eq!(
                sender.tell(route.clone(), LinkFact::Dropped(peer)),
                FactTransition::Coalesced
            );
            assert_eq!(
                sender.tell(route.clone(), LinkFact::Dropped(Did::from(8_u32))),
                FactTransition::Queued
            );

            let taken = sender.shared.try_take();
            assert!(matches!(
                taken,
                Some(Dequeued::Fact((_, LinkFact::Dropped(actual)))) if actual == peer
            ));
            assert_eq!(
                sender.tell(route, LinkFact::Dropped(peer)),
                FactTransition::Queued
            );
        }

        /// Regression (#1214): 10,000 alternating `Admitted` / `Retired` pairs on an unread
        /// namespace queue coalesce instead of retaining 20,000 items, while preserving an initial
        /// `Retired` needed to invalidate already-admitted protocol state.
        #[tokio::test]
        async fn test_unread_peer_churn_is_bounded_and_preserves_prior_retirement() {
            let (_extensions, route) = test_extensions_and_route("churn-bound");
            let (sender, _receiver) = channel();
            let peer = Did::from(42_u32);

            for _ in 0..10_000 {
                assert_eq!(
                    sender.tell(route.clone(), LinkFact::Admitted(peer)),
                    FactTransition::Queued
                );
                assert_eq!(
                    sender.tell(route.clone(), LinkFact::Dropped(peer)),
                    FactTransition::Queued
                );
                assert_eq!(
                    sender.tell(route.clone(), LinkFact::Retired(peer)),
                    FactTransition::WithdrewAdmission
                );
            }
            assert!(sender.shared.is_empty());
            assert!(!sender.shared.has_peer_facts());
            assert_eq!(sender.shared.message_count(), 0);
            assert_eq!(sender.shared.weight(), 0);

            assert_eq!(
                sender.tell(route.clone(), LinkFact::Dropped(peer)),
                FactTransition::Queued
            );
            assert_eq!(
                sender.tell(route.clone(), LinkFact::Retired(peer)),
                FactTransition::Queued
            );
            assert_eq!(
                sender.tell(route.clone(), LinkFact::Dropped(peer)),
                FactTransition::Coalesced
            );
            for _ in 0..10_000 {
                assert_eq!(
                    sender.tell(route.clone(), LinkFact::Admitted(peer)),
                    FactTransition::Queued
                );
                assert_eq!(
                    sender.tell(route.clone(), LinkFact::Retired(peer)),
                    FactTransition::WithdrewAdmission
                );
            }
            assert_eq!(
                sender.tell(route.clone(), LinkFact::Admitted(peer)),
                FactTransition::Queued
            );
            assert_eq!(
                sender.tell(route, LinkFact::Dropped(peer)),
                FactTransition::Queued
            );

            let drained: Vec<LinkFact> = std::iter::from_fn(|| sender.shared.try_take())
                .map(|item| match item {
                    Dequeued::Fact((_, fact)) => fact,
                    Dequeued::Message { .. } => panic!("expected only link facts"),
                })
                .collect();
            assert!(drained.len() <= PEER_RUN_FACT_BOUND);
            assert_eq!(drained, vec![
                LinkFact::Dropped(peer),
                LinkFact::Retired(peer),
                LinkFact::Admitted(peer),
                LinkFact::Dropped(peer),
            ]);
        }

        /// Regression (#1214): queued envelopes pin the `Admitted` / `Retired` facts of the link
        /// generation they arrived in (and per-generation `Dropped` visibility), while unobserved
        /// churn before, between, and after envelopes coalesces within `NAMESPACE_PEER_FACT_BOUND`.
        #[tokio::test]
        async fn test_interleaved_envelopes_preserve_needed_link_facts_and_coalesce_churn() {
            let (_extensions, route) = test_extensions_and_route("interleaved");
            let (sender, _receiver) = channel();
            let peer = Did::from(77_u32);

            for _ in 0..100 {
                sender.tell(route.clone(), LinkFact::Admitted(peer));
                sender.tell(route.clone(), LinkFact::Retired(peer));
            }

            sender.tell(route.clone(), LinkFact::Admitted(peer));
            sender
                .submit_envelope(
                    route.clone(),
                    peer,
                    peer,
                    [0u8; 32],
                    Bytes::from_static(b"e1"),
                    2,
                )
                .expect("admit e1");
            sender.tell(route.clone(), LinkFact::Dropped(peer));
            sender.tell(route.clone(), LinkFact::Dropped(peer));
            assert_eq!(
                sender.tell(route.clone(), LinkFact::Retired(peer)),
                FactTransition::Queued,
                "retirement after a queued envelope must be preserved"
            );

            for _ in 0..500 {
                sender.tell(route.clone(), LinkFact::Admitted(peer));
                sender.tell(route.clone(), LinkFact::Dropped(peer));
                assert_eq!(
                    sender.tell(route.clone(), LinkFact::Retired(peer)),
                    FactTransition::WithdrewAdmission
                );
            }

            sender.tell(route.clone(), LinkFact::Admitted(peer));
            sender
                .submit_envelope(
                    route.clone(),
                    peer,
                    peer,
                    [0u8; 32],
                    Bytes::from_static(b"e2"),
                    2,
                )
                .expect("admit e2");
            assert_eq!(
                sender.tell(route.clone(), LinkFact::Dropped(peer)),
                FactTransition::Queued
            );
            assert_eq!(
                sender.tell(route.clone(), LinkFact::Retired(peer)),
                FactTransition::Queued
            );

            assert!(sender.shared.len() <= NAMESPACE_PEER_FACT_BOUND);

            let drained: Vec<ObservedItem> = std::iter::from_fn(|| sender.shared.try_take())
                .map(|item| match item {
                    Dequeued::Message { message, .. } => {
                        ObservedItem::Payload(message.from, message.payload)
                    }
                    Dequeued::Fact((_, fact)) => ObservedItem::Fact(fact),
                })
                .collect();
            assert_eq!(drained, vec![
                ObservedItem::Fact(LinkFact::Admitted(peer)),
                ObservedItem::Payload(peer, Bytes::from_static(b"e1")),
                ObservedItem::Fact(LinkFact::Dropped(peer)),
                ObservedItem::Fact(LinkFact::Retired(peer)),
                ObservedItem::Fact(LinkFact::Admitted(peer)),
                ObservedItem::Payload(peer, Bytes::from_static(b"e2")),
                ObservedItem::Fact(LinkFact::Dropped(peer)),
                ObservedItem::Fact(LinkFact::Retired(peer)),
            ]);
        }

        struct BlockingInterpreter {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
            block_first: Mutex<bool>,
            observed: Arc<Mutex<Vec<ObservedItem>>>,
        }

        #[async_trait]
        impl Interpret for BlockingInterpreter {
            type Effect = ObservedItem;

            async fn run(
                &self,
                _scope: &EffectScope,
                effect: Self::Effect,
            ) -> crate::error::Result<Vec<Bytes>> {
                let should_block = {
                    let mut first = self.block_first.lock().expect("block_first");
                    let was_first = *first;
                    *first = false;
                    was_first
                };
                if should_block {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                self.observed.lock().expect("observed").push(effect);
                Ok(Vec::new())
            }
        }

        /// Regression (#1214): when one namespace worker blocks inside a callback under sustained
        /// single-peer churn and interleaved envelopes, a sibling namespace progresses
        /// independently and the stalled namespace remains bounded and delivers coherent state once
        /// unblocked.
        #[tokio::test]
        async fn test_stalled_namespace_bounds_churn_while_sibling_namespace_progresses() {
            let key = DelegateeKey::new_with_seckey(&SecretKey::random()).expect("delegatee key");
            let config = ProcessorConfig::new(1, String::new(), key, 1);
            let processor = ProcessorBuilder::from_config(&config)
                .expect("builder")
                .advertise_presence(false)
                .build()
                .expect("processor");
            let extensions = Extensions::new(Arc::new(processor));

            let stalled_entered = Arc::new(tokio::sync::Notify::new());
            let stalled_release = Arc::new(tokio::sync::Notify::new());
            let stalled_observed = Arc::<Mutex<Vec<ObservedItem>>>::default();
            let fast_observed = Arc::<Mutex<Vec<ObservedItem>>>::default();

            extensions
                .register(
                    TestProtocol {
                        namespace: "stalled",
                    },
                    BlockingInterpreter {
                        entered: Arc::clone(&stalled_entered),
                        release: Arc::clone(&stalled_release),
                        block_first: Mutex::new(true),
                        observed: Arc::clone(&stalled_observed),
                    },
                )
                .expect("register stalled");
            extensions
                .register(TestProtocol { namespace: "fast" }, RecordingInterpreter {
                    observed: Arc::clone(&fast_observed),
                })
                .expect("register fast");

            let drops = Arc::new(DispatchDrops::default());
            let stop = StopSource::new();
            let router =
                NamespaceRouter::new(extensions.core(), Arc::clone(&drops), None, stop.token());
            let peer = Did::from(55_u32);

            let make_app = |ns: &str, body: &'static [u8]| -> AppMessage {
                AppMessage::new(
                    ProtocolId::from_namespace(ns).expect("valid ns"),
                    Bytes::from_static(body),
                )
            };

            router.submit_link_fact(LinkFact::Admitted(peer));
            tokio::time::timeout(Duration::from_secs(2), stalled_entered.notified())
                .await
                .expect("stalled worker entered callback");

            router.submit(peer, peer, [0u8; 32], make_app("stalled", b"gen1-msg"));
            router.submit(peer, peer, [0u8; 32], make_app("fast", b"fast-1"));
            router.submit_link_fact(LinkFact::Retired(peer));
            for _ in 0..2_000 {
                router.submit_link_fact(LinkFact::Admitted(peer));
                router.submit_link_fact(LinkFact::Retired(peer));
            }
            router.submit_link_fact(LinkFact::Admitted(peer));
            router.submit(peer, peer, [0u8; 32], make_app("fast", b"fast-2"));

            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let len = fast_observed.lock().expect("fast_observed").len();
                    if fast_observed.lock().expect("fast_observed").last()
                        == Some(&ObservedItem::Payload(peer, Bytes::from_static(b"fast-2")))
                    {
                        assert!(len >= 4);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("fast namespace progressed independently");

            {
                let queues = router.lock_queues();
                let stalled_queue = queues.get("stalled").expect("stalled queue");
                assert_eq!(
                    stalled_queue.queue.shared.len(),
                    3,
                    "only [Envelope(gen1-msg), Retired(peer), Admitted(peer)] should remain queued"
                );
            }

            stalled_release.notify_waiters();
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if stalled_observed.lock().expect("stalled_observed").len() == 4 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("stalled namespace drained after release");

            assert_eq!(*stalled_observed.lock().expect("stalled_observed"), vec![
                ObservedItem::Fact(LinkFact::Admitted(peer)),
                ObservedItem::Payload(peer, Bytes::from_static(b"gen1-msg")),
                ObservedItem::Fact(LinkFact::Retired(peer)),
                ObservedItem::Fact(LinkFact::Admitted(peer)),
            ]);
            stop.request_stop();
        }

        /// Stored relay reservations check per-namespace capacity directly (`#936`): a full
        /// namespace defers stored mail (`None`), and a filled reservation fires its consumption
        /// signal when the namespace worker dequeues the message.
        #[tokio::test]
        async fn test_direct_router_try_reserve_bounds_per_namespace_and_fires_on_dequeue() {
            let key = DelegateeKey::new_with_seckey(&SecretKey::random()).expect("delegatee key");
            let config = ProcessorConfig::new(1, String::new(), key, 1);
            let processor = ProcessorBuilder::from_config(&config)
                .expect("builder")
                .advertise_presence(false)
                .build()
                .expect("processor");
            let extensions = Extensions::new(Arc::new(processor));

            let stalled_entered = Arc::new(tokio::sync::Notify::new());
            let stalled_release = Arc::new(tokio::sync::Notify::new());
            let observed = Arc::new(Mutex::new(Vec::new()));
            extensions
                .register(TestProtocol { namespace: "mail" }, BlockingInterpreter {
                    entered: Arc::clone(&stalled_entered),
                    release: Arc::clone(&stalled_release),
                    block_first: Mutex::new(true),
                    observed: Arc::clone(&observed),
                })
                .expect("register mail");

            let drops = Arc::new(DispatchDrops::default());
            let stop = StopSource::new();
            let router = NamespaceRouter::new(extensions.core(), drops, None, stop.token());
            let peer = Did::from(91_u32);

            let make_msg = |body: &'static [u8]| ApplicationMessage {
                tx_id: uuid::Uuid::new_v4(),
                from: peer,
                origin_delegatee: peer,
                origin_kem_digest: [0u8; 32],
                data: ApplicationData::App(AppMessage::new(
                    ProtocolId::from_namespace("mail").expect("ns"),
                    Bytes::from_static(body),
                )),
            };

            // Stall worker on item 1 (holds 1 in-flight MessagePermit).
            let commit_first = router.try_reserve(&make_msg(b"first")).expect("room 1");
            let (tx1, mut rx1) = futures::channel::oneshot::channel();
            commit_first(make_msg(b"first"), tx1);
            tokio::time::timeout(Duration::from_secs(2), stalled_entered.notified())
                .await
                .expect("entered first");
            assert_eq!(rx1.try_recv(), Ok(Some(())));

            // Reserve remaining NAMESPACE_QUEUE_CAPACITY - 1 slots; the next must return None!
            let mut held_commits = Vec::new();
            for _ in 1..NAMESPACE_QUEUE_CAPACITY {
                held_commits.push(router.try_reserve(&make_msg(b"queued")).expect("room"));
            }
            assert!(
                router.try_reserve(&make_msg(b"overflow")).is_none(),
                "full namespace queue must defer stored mail instead of dropping it"
            );

            // Dropping one uncommitted reservation restores room immediately.
            held_commits.pop();
            assert!(router.try_reserve(&make_msg(b"fits-again")).is_some());

            drop(held_commits);
            stalled_release.notify_waiters();
            stop.request_stop();
        }
    }
}
