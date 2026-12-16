//! The application outlet: either claimed as a single [`ApplicationInbox`] or attached directly
//! to a protocol-keyed [`ApplicationRouter`].
//!
//! ```text
//!   ApplicationOutlet (core)
//!     ├── Mode A (standalone): SharedPeerFactQueue ──next()──▶ ApplicationInbox
//!     └── Mode B (routed):     ApplicationRouter   ──direct──▶ per-protocol PeerFactQueues
//! ```
//!
//! Laws:
//! - **Never waits on the application.** Every operation of [`ApplicationOutlet`] returns at once.
//!   Core inbound lanes never block on application or protocol backpressure (`#935`).
//! - **Single claim.** An outlet starts `Unclaimed` (discarding live messages, refusing stored
//!   mail reservations, and retaining coalesced [`SwarmEvent`] facts) and transitions at most once
//!   to either [`ApplicationInbox`] (`Swarm::application_inbox`) or [`ApplicationRouter`]
//!   (`Swarm::attach_application_router`), replaying pre-claim facts in arrival order; once its
//!   handle drops, it enters `Released` permanently.
//! - **Consumption (`#936`).** Stored relay mail is offered only through [`ApplicationOutlet::try_reserve`];
//!   its consumption signal fires only when the consumer dequeues the message, and is cancelled
//!   unfired if the inbox or target protocol queue releases first.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use event_listener::Event;
use futures::channel::oneshot;

use super::queue::Dequeued;
use super::queue::MessageReservation;
use super::queue::QueueLimits;
use super::queue::QueueRefusal;
use super::queue::SharedPeerFactQueue;
use super::ApplicationDelivery;
use super::ApplicationMessage;
use super::SwarmEvent;
use crate::error::Error;
use crate::error::Result;

/// The bytes of application data a standalone [`ApplicationInbox`] retains; a live message beyond
/// it is dropped.
pub const APPLICATION_INBOX_WEIGHT: usize = 64 * 1024 * 1024;

/// Default queue limits of a standalone [`ApplicationInbox`].
const APPLICATION_INBOX_LIMITS: QueueLimits = QueueLimits {
    max_messages: None,
    max_weight: APPLICATION_INBOX_WEIGHT,
};

/// Commit closure returned by [`ApplicationRouter::try_reserve`] to enqueue a reserved stored
/// message and bind its consumption signal.
pub type RouterReservationCommit = Box<
    rings_runtime::maybe_send_sync!(dyn FnOnce(ApplicationMessage, oneshot::Sender<()>) + 'static),
>;

/// Outcome returned by [`ApplicationRouter::deliver`] for a live inbound message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApplicationRouteOutcome {
    /// Accepted (or dropped within an isolated per-protocol queue that handled its own drop fact).
    Handled,
    /// Discarded because the router has been released.
    Unserved,
    /// Dropped globally across the router, asking core to emit [`SwarmEvent::MessageDropped`].
    Dropped,
}

/// Direct protocol-keyed consumer attached to core's application outlet
/// ([`Swarm::attach_application_router`](crate::swarm::Swarm::attach_application_router)) without an
/// intermediate [`ApplicationInbox`] staging queue or reader pump task.
pub trait ApplicationRouter: rings_runtime::MaybeSendSync {
    /// Route a live inbound [`ApplicationMessage`] without blocking.
    fn deliver(&self, message: ApplicationMessage) -> ApplicationRouteOutcome;

    /// Reserve room in the target protocol queue for stored relay `message`, returning `None` when
    /// unserved or full so stored mail stays in relay custody for a later pass.
    fn try_reserve(&self, message: &ApplicationMessage) -> Option<RouterReservationCommit>;

    /// Record a peer lifecycle or global drop fact ([`SwarmEvent`]).
    ///
    /// Invoked under the connection lifecycle boundary; implementations must only acquire leaf
    /// locks and never re-enter `Swarm` lifecycle methods.
    fn announce(&self, event: SwarmEvent);

    /// Mark producer side closed when the owning swarm drops so protocol workers drain and exit.
    fn close(&self);

    /// Release all underlying protocol queues when [`ApplicationRouterGuard`] drops.
    fn release(&self);
}

/// Type-erased [`ApplicationRouter`] matching the target's `Send + Sync` bounds.
pub type DynApplicationRouter = rings_runtime::maybe_send_sync!(dyn ApplicationRouter);

/// What [`ApplicationOutlet::deliver`] did with a live message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Delivered {
    /// Queued (or handled by an attached [`ApplicationRouter`]).
    Queued,
    /// Discarded: no consumer claims the outlet.
    Discarded,
    /// Dropped globally: the inbox was full.
    Dropped,
}

/// Active attachment mode of [`ApplicationOutlet`].
enum OutletMode {
    /// No consumer yet: live messages are discarded and peer facts accumulate in `facts`.
    Unclaimed {
        /// Pre-claim coalesced peer facts awaiting a claimer.
        facts: Arc<SharedPeerFactQueue<ApplicationMessage, SwarmEvent>>,
    },
    /// Claimed by a standalone [`ApplicationInbox`].
    Inbox {
        /// Shared queue backing the [`ApplicationInbox`].
        shared: Arc<SharedPeerFactQueue<ApplicationMessage, SwarmEvent>>,
        /// Cumulative live messages dropped because `shared` was full.
        dropped: Arc<AtomicU64>,
    },
    /// Claimed by a direct [`ApplicationRouter`].
    Router(Arc<DynApplicationRouter>),
    /// Consumer dropped; cannot be claimed again.
    Released,
}

/// Shared state between [`ApplicationOutlet`] and its active consumer handle.
struct OutletInner {
    /// Current claim mode protected by a leaf mutex.
    mode: Mutex<OutletMode>,
    /// Set once [`ApplicationOutlet`] drops (`Swarm` teardown).
    outlet_closed: AtomicBool,
    /// Notified once [`ApplicationOutlet`] drops.
    closed_event: Event,
}

impl OutletInner {
    /// Locks `mode`, recovering across poison because every transition preserves invariants.
    fn lock_mode(&self) -> MutexGuard<'_, OutletMode> {
        self.mode.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Core's end of the application boundary. Held by the transport; never waits on the application.
pub(crate) struct ApplicationOutlet {
    /// Shared mode state and close notification.
    inner: Arc<OutletInner>,
}

impl ApplicationOutlet {
    /// Creates an unclaimed, empty outlet.
    pub(crate) fn new() -> Self {
        Self {
            inner: rings_runtime::shared(OutletInner {
                mode: Mutex::new(OutletMode::Unclaimed {
                    facts: SharedPeerFactQueue::new(APPLICATION_INBOX_LIMITS),
                }),
                outlet_closed: AtomicBool::new(false),
                closed_event: Event::new(),
            }),
        }
    }

    /// Claims the outlet as a standalone [`ApplicationInbox`], once.
    pub(crate) fn claim(&self) -> Result<ApplicationInbox> {
        let mut mode = self.inner.lock_mode();
        let OutletMode::Unclaimed { facts } = &*mode else {
            return Err(Error::ApplicationInboxClaimed);
        };
        let shared = Arc::clone(facts);
        let dropped = Arc::new(AtomicU64::new(0));
        *mode = OutletMode::Inbox {
            shared: Arc::clone(&shared),
            dropped: Arc::clone(&dropped),
        };
        Ok(ApplicationInbox {
            inner: Arc::clone(&self.inner),
            shared,
            dropped,
        })
    }

    /// Attaches a direct [`ApplicationRouter`] to the outlet, replaying any pre-claim peer facts
    /// in arrival order before later announcements can observe the router.
    pub(crate) fn attach_router(
        &self,
        router: Arc<DynApplicationRouter>,
    ) -> Result<ApplicationRouterGuard> {
        let mut mode = self.inner.lock_mode();
        let OutletMode::Unclaimed { facts } = &*mode else {
            return Err(Error::ApplicationInboxClaimed);
        };
        while let Some(item) = facts.try_take() {
            if let Dequeued::Fact(event) = item {
                router.announce(event);
            }
        }
        if self.inner.outlet_closed.load(Ordering::Acquire) {
            router.close();
        }
        *mode = OutletMode::Router(router);
        Ok(ApplicationRouterGuard {
            inner: Arc::clone(&self.inner),
        })
    }

    /// Records a peer lifecycle or drop fact.
    pub(crate) fn announce(&self, event: SwarmEvent) {
        let mode = self.inner.lock_mode();
        match &*mode {
            OutletMode::Unclaimed { facts } => {
                let _ = facts.record_fact(event, event);
            }
            OutletMode::Inbox { shared, .. } => {
                let shared = Arc::clone(shared);
                drop(mode);
                let _ = shared.record_fact(event, event);
            }
            OutletMode::Router(router) => {
                let router = Arc::clone(router);
                drop(mode);
                router.announce(event);
            }
            OutletMode::Released => {}
        }
    }

    /// Delivers a live `message` without waiting.
    pub(crate) fn deliver(&self, message: ApplicationMessage) -> Delivered {
        enum Target {
            Discarded,
            Inbox {
                shared: Arc<SharedPeerFactQueue<ApplicationMessage, SwarmEvent>>,
                dropped: Arc<AtomicU64>,
            },
            Router(Arc<DynApplicationRouter>),
        }

        let target = {
            let mode = self.inner.lock_mode();
            match &*mode {
                OutletMode::Unclaimed { .. } | OutletMode::Released => Target::Discarded,
                OutletMode::Inbox { shared, dropped } => Target::Inbox {
                    shared: Arc::clone(shared),
                    dropped: Arc::clone(dropped),
                },
                OutletMode::Router(router) => Target::Router(Arc::clone(router)),
            }
        };

        match target {
            Target::Discarded => Delivered::Discarded,
            Target::Inbox { shared, dropped } => {
                let weight = message.weight();
                let tx_id = message.tx_id;
                let from = message.from;
                match shared.push_message(message, weight) {
                    Ok(()) => Delivered::Queued,
                    Err(QueueRefusal::Closed) => Delivered::Discarded,
                    Err(QueueRefusal::Full) => {
                        let total = dropped.fetch_add(1, Ordering::Relaxed).saturating_add(1);
                        tracing::warn!(
                            tx_id = %tx_id,
                            from = %from,
                            dropped = total,
                            "application inbox full: live message dropped"
                        );
                        Delivered::Dropped
                    }
                }
            }
            Target::Router(router) => match router.deliver(message) {
                ApplicationRouteOutcome::Handled => Delivered::Queued,
                ApplicationRouteOutcome::Unserved => Delivered::Discarded,
                ApplicationRouteOutcome::Dropped => Delivered::Dropped,
            },
        }
    }

    /// Reserves room for stored relay `message` if a consumer is attached and has room now.
    pub(crate) fn try_reserve(&self, message: ApplicationMessage) -> Option<InboxRoom> {
        enum Target {
            Inbox(Arc<SharedPeerFactQueue<ApplicationMessage, SwarmEvent>>),
            Router(Arc<DynApplicationRouter>),
        }

        let target = {
            let mode = self.inner.lock_mode();
            match &*mode {
                OutletMode::Unclaimed { .. } | OutletMode::Released => return None,
                OutletMode::Inbox { shared, .. } => Target::Inbox(Arc::clone(shared)),
                OutletMode::Router(router) => Target::Router(Arc::clone(router)),
            }
        };

        let held = match target {
            Target::Inbox(shared) => {
                let reservation = shared.try_reserve(message.weight()).ok()?;
                HeldRoom::Inbox(reservation)
            }
            Target::Router(router) => {
                let commit = router.try_reserve(&message)?;
                HeldRoom::Router(commit)
            }
        };

        Some(InboxRoom { held, message })
    }
}

impl Drop for ApplicationOutlet {
    fn drop(&mut self) {
        self.inner.outlet_closed.store(true, Ordering::Release);
        self.inner.closed_event.notify(usize::MAX);
        let mode = self.inner.lock_mode();
        match &*mode {
            OutletMode::Unclaimed { facts } => facts.close_sender(),
            OutletMode::Inbox { shared, .. } => shared.close_sender(),
            OutletMode::Router(router) => {
                let router = Arc::clone(router);
                drop(mode);
                router.close();
            }
            OutletMode::Released => {}
        }
    }
}

/// Reserved capacity backing an [`InboxRoom`].
enum HeldRoom {
    /// Reservation inside a standalone [`ApplicationInbox`].
    Inbox(MessageReservation<ApplicationMessage, SwarmEvent>),
    /// Reservation commit callback into a direct [`ApplicationRouter`].
    Router(RouterReservationCommit),
}

/// Room for one stored relay message, reserved in the consumer together with the message it holds.
pub(crate) struct InboxRoom {
    /// Backing capacity reservation.
    held: HeldRoom,
    /// Held message value.
    message: ApplicationMessage,
}

impl InboxRoom {
    /// Borrows the message this room holds.
    pub(crate) fn message(&self) -> &ApplicationMessage {
        &self.message
    }

    /// Enqueues the held message and returns a receiver that resolves once the consumer takes it.
    pub(crate) fn fill(self) -> oneshot::Receiver<()> {
        let Self { held, message } = self;
        let (consumed, taken) = oneshot::channel();
        match held {
            HeldRoom::Inbox(reservation) => reservation.commit(message, Some(consumed)),
            HeldRoom::Router(commit) => commit(message, consumed),
        }
        taken
    }
}

/// Lifecycle guard for an attached [`ApplicationRouter`]; dropping it releases the outlet and all
/// underlying protocol queues.
pub struct ApplicationRouterGuard {
    /// Shared outlet state.
    inner: Arc<OutletInner>,
}

impl ApplicationRouterGuard {
    /// Waits until the owning [`Swarm`](crate::swarm::Swarm)'s outlet drops. Cancel-safe.
    pub async fn outlet_closed(&self) {
        loop {
            if self.inner.outlet_closed.load(Ordering::Acquire) {
                return;
            }
            let listener = self.inner.closed_event.listen();
            if self.inner.outlet_closed.load(Ordering::Acquire) {
                return;
            }
            listener.await;
        }
    }
}

impl Drop for ApplicationRouterGuard {
    fn drop(&mut self) {
        let prev = std::mem::replace(&mut *self.inner.lock_mode(), OutletMode::Released);
        if let OutletMode::Router(router) = prev {
            router.release();
        }
    }
}

/// Standalone consumer end of the application boundary (`Swarm::application_inbox`).
///
/// Backed directly by [`SharedPeerFactQueue`]; dropping it releases the inbox so core discards
/// subsequent live application data and leaves stored mail in storage.
pub struct ApplicationInbox {
    /// Shared outlet state transitioned to `Released` on drop.
    inner: Arc<OutletInner>,
    /// Canonical ordered message-and-fact queue.
    shared: Arc<SharedPeerFactQueue<ApplicationMessage, SwarmEvent>>,
    /// Counter of live messages dropped due to queue saturation.
    dropped: Arc<AtomicU64>,
}

impl ApplicationInbox {
    /// Waits for the next item; returns `None` once the swarm is gone and the queue is drained.
    /// Cancel-safe.
    pub async fn next(&self) -> Option<ApplicationDelivery> {
        match self.shared.next().await? {
            Dequeued::Message { message, permit } => {
                drop(permit);
                Some(ApplicationDelivery::Message(message))
            }
            Dequeued::Fact(event) => Some(ApplicationDelivery::Event(event)),
        }
    }

    /// Pops the next item if one is immediately queued. Never waits.
    pub fn try_next(&self) -> Option<ApplicationDelivery> {
        match self.shared.try_take()? {
            Dequeued::Message { message, permit } => {
                drop(permit);
                Some(ApplicationDelivery::Message(message))
            }
            Dequeued::Fact(event) => Some(ApplicationDelivery::Event(event)),
        }
    }

    /// Cumulative count of live messages dropped because this inbox was full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl Drop for ApplicationInbox {
    fn drop(&mut self) {
        *self.inner.lock_mode() = OutletMode::Released;
        self.shared.close_receiver();
    }
}

#[cfg(test)]
mod tests;
