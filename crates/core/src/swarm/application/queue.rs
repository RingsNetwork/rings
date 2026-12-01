//! Canonical bounded message-and-peer-fact queue shared by standalone [`ApplicationInbox`]
//! consumers and per-protocol dispatch workers.
//!
//! [`SharedPeerFactQueue`] maintains one arrival order across messages (`M`) and peer lifecycle
//! facts (`F`, indexed by [`SwarmEvent`]), bounding queued/in-flight messages by optional item
//! count (`max_messages`) and byte weight (`max_weight`) while coalescing per-peer churn in `O(1)`
//! via [`FactTransition`] (`#938`, `#966`, `#969`, `#1214`).
//!
//! [`ApplicationInbox`]: super::ApplicationInbox

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use event_listener::Event;
use futures::channel::oneshot;

use super::SwarmEvent;
use crate::dht::Did;

/// Maximum control facts one peer may retain when no message waits in the queue:
/// `[MessageDropped] [PeerRetired] [PeerAdmitted] [MessageDropped]`.
pub const PEER_RUN_FACT_BOUND: usize = 4;

/// Capacity bounds of a [`SharedPeerFactQueue`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueueLimits {
    /// Optional upper bound on messages queued or currently held by a [`MessagePermit`].
    pub max_messages: Option<usize>,
    /// Upper bound on message bytes queued or currently held by a [`MessagePermit`]; an empty
    /// queue holding zero bytes always admits one message of any weight.
    pub max_weight: usize,
}

impl QueueLimits {
    /// Whether a queue holding `held` bytes admits `weight` more: always when `held == 0`.
    pub const fn admits_weight(self, held: usize, weight: usize) -> bool {
        held == 0 || held.saturating_add(weight) <= self.max_weight
    }

    /// Whether a queue holding `messages` items and `held` bytes admits one more message of
    /// `weight` bytes.
    pub const fn admits(self, messages: usize, held: usize, weight: usize) -> bool {
        let within_count = match self.max_messages {
            Some(cap) => messages < cap,
            None => true,
        };
        within_count && self.admits_weight(held, weight)
    }
}

/// Why [`SharedPeerFactQueue::try_reserve`] refused a message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueueRefusal {
    /// The consumer side closed/released the queue (`close_receiver`).
    Closed,
    /// Admitting the message would exceed `max_messages` or `max_weight`.
    Full,
}

/// Named coalescing transition when recording a peer fact (`#1214`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FactTransition {
    /// The fact was appended to the queue in arrival order.
    Queued,
    /// `PeerRetired(peer)` withdrew its matching unread `PeerAdmitted(peer)` (and any
    /// `MessageDropped(peer)` queued after it) because no queued message followed that unobserved
    /// link generation.
    WithdrewAdmission,
    /// A duplicate `MessageDropped`, `PeerAdmitted`, or `PeerRetired` within the current link
    /// state was coalesced into the fact already waiting.
    Coalesced,
    /// The consumer side closed the queue, so facts are no longer retained.
    Closed,
}

/// Monotonic position of an item in one [`PeerFactQueue`].
type Position = u64;

/// Indexed positions of one peer's queued control facts, in ascending order.
#[derive(Default)]
struct PeerFacts {
    /// Queued admissions (`true`) and retirements (`false`), by position.
    lifecycle: VecDeque<(Position, bool)>,
    /// Queued `MessageDropped` facts, by position.
    drops: VecDeque<Position>,
}

impl PeerFacts {
    /// Position of the most recent queued admission or retirement fact.
    fn last_lifecycle(&self) -> Option<Position> {
        self.lifecycle.back().map(|(at, _)| *at)
    }

    /// Total number of queued control facts for this peer.
    fn len(&self) -> usize {
        self.lifecycle.len() + self.drops.len()
    }

    /// Whether no control facts are queued for this peer.
    fn is_empty(&self) -> bool {
        self.lifecycle.is_empty() && self.drops.is_empty()
    }
}

/// One queued entry inside [`PeerFactQueue`].
enum QueuedItem<M, F> {
    /// A message holding `weight` bytes until its [`MessagePermit`] drops.
    Message {
        /// Stored message value.
        message: M,
        /// Byte weight admitted for this message.
        weight: usize,
        /// Optional signal fired when the consumer dequeues this message.
        consumed: Option<oneshot::Sender<()>>,
    },
    /// A peer lifecycle or drop fact.
    Fact {
        /// Canonical swarm event used for per-peer indexing.
        event: SwarmEvent,
        /// Caller-supplied fact payload returned upon dequeue.
        payload: F,
    },
}

/// Raw item popped from [`PeerFactQueue::take`] before wrapping its permit.
enum RawDequeued<M, F> {
    /// Dequeued message and the byte weight still accounted as in-flight until permit drop.
    Message {
        /// Dequeued message value.
        message: M,
        /// Reserved byte weight transferred to [`MessagePermit`].
        weight: usize,
    },
    /// Dequeued fact payload.
    Fact(F),
}

/// Pure ordered queue state protected by [`SharedPeerFactQueue`]'s mutex.
struct PeerFactQueue<M, F> {
    /// Configured item-count and byte-weight bounds.
    limits: QueueLimits,
    /// Producer side closed: consumer drains remaining items and then observes `None`.
    sender_closed: bool,
    /// Consumer side closed/released: refuses all admissions and discards queued items.
    receiver_closed: bool,
    /// Queued items in arrival order, keyed by monotonic position so withdrawn admissions are
    /// removed in place without shifting other items.
    items: BTreeMap<Position, QueuedItem<M, F>>,
    /// Next monotonic position to assign.
    next: Position,
    /// Position of the latest `QueuedItem::Message` still waiting in `items`, if any.
    last_message: Option<Position>,
    /// Per-peer positions of queued control facts.
    facts: BTreeMap<Did, PeerFacts>,
    /// Messages currently reserved, queued in `items`, or held in flight via [`MessagePermit`].
    messages: usize,
    /// Message bytes currently reserved, queued in `items`, or held in flight via [`MessagePermit`].
    weight: usize,
}

impl<M, F> PeerFactQueue<M, F> {
    /// Creates an empty open queue with `limits`.
    fn new(limits: QueueLimits) -> Self {
        Self {
            limits,
            sender_closed: false,
            receiver_closed: false,
            items: BTreeMap::new(),
            next: 0,
            last_message: None,
            facts: BTreeMap::new(),
            messages: 0,
            weight: 0,
        }
    }

    /// Reserves one message slot and `weight` bytes if the consumer is open and `limits` admit it.
    fn reserve(&mut self, weight: usize) -> std::result::Result<(), QueueRefusal> {
        if self.receiver_closed {
            return Err(QueueRefusal::Closed);
        }
        if !self.limits.admits(self.messages, self.weight, weight) {
            return Err(QueueRefusal::Full);
        }
        self.messages = self.messages.saturating_add(1);
        self.weight = self.weight.saturating_add(weight);
        Ok(())
    }

    /// Releases one reserved or completed message's count and `weight` bytes.
    fn release_message(&mut self, weight: usize) {
        if !self.receiver_closed {
            self.messages = self.messages.saturating_sub(1);
            self.weight = self.weight.saturating_sub(weight);
        }
    }

    /// Appends `item` at the next monotonic position and returns that position.
    fn append(&mut self, item: QueuedItem<M, F>) -> Position {
        let at = self.next;
        self.next = at.saturating_add(1);
        self.items.insert(at, item);
        at
    }

    /// Commits a previously reserved message into `items`, returning `true` if queued or `false`
    /// if the consumer closed meanwhile (dropping `message` and `consumed` unfired).
    fn commit_reserved(
        &mut self,
        message: M,
        weight: usize,
        consumed: Option<oneshot::Sender<()>>,
    ) -> bool {
        if self.receiver_closed {
            return false;
        }
        let at = self.append(QueuedItem::Message {
            message,
            weight,
            consumed,
        });
        self.last_message = Some(at);
        true
    }

    /// Records `event` (carrying `payload`) with `O(1)` per-peer churn coalescing (`#1214`).
    fn record_fact(&mut self, event: SwarmEvent, payload: F) -> FactTransition {
        if self.receiver_closed {
            return FactTransition::Closed;
        }
        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
        rings_transport::hot_path::record(rings_transport::hot_path::HotPath::InboxRecord, 1);

        let peer = event.peer();
        let transition = match event {
            SwarmEvent::PeerAdmitted { .. } => {
                if self
                    .facts
                    .get(&peer)
                    .and_then(|facts| facts.lifecycle.back())
                    .is_some_and(|&(_, admitted)| admitted)
                {
                    FactTransition::Coalesced
                } else {
                    let at = self.append(QueuedItem::Fact { event, payload });
                    self.facts
                        .entry(peer)
                        .or_default()
                        .lifecycle
                        .push_back((at, true));
                    FactTransition::Queued
                }
            }
            SwarmEvent::PeerRetired { .. } => {
                let withdraw_at = self
                    .facts
                    .get(&peer)
                    .and_then(|facts| facts.lifecycle.back())
                    .and_then(|&(at, admitted)| {
                        (admitted && self.last_message.is_none_or(|msg_at| at > msg_at))
                            .then_some(at)
                    });
                if let Some(admitted_at) = withdraw_at {
                    let mut remove_peer = false;
                    let mut withdrawn_drops = Vec::new();
                    if let Some(facts) = self.facts.get_mut(&peer) {
                        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
                        rings_transport::hot_path::charge(
                            rings_transport::hot_path::HotPath::InboxRecord,
                            u64::try_from(facts.drops.len()).unwrap_or(u64::MAX),
                        );
                        facts.lifecycle.pop_back();
                        while facts.drops.back().is_some_and(|&at| at > admitted_at) {
                            if let Some(drop_at) = facts.drops.pop_back() {
                                withdrawn_drops.push(drop_at);
                            }
                        }
                        remove_peer = facts.is_empty();
                    }
                    if remove_peer {
                        self.facts.remove(&peer);
                    }
                    self.items.remove(&admitted_at);
                    for drop_at in withdrawn_drops {
                        self.items.remove(&drop_at);
                    }
                    FactTransition::WithdrewAdmission
                } else if self
                    .facts
                    .get(&peer)
                    .and_then(|facts| facts.lifecycle.back())
                    .is_some_and(|&(_, admitted)| !admitted)
                {
                    FactTransition::Coalesced
                } else {
                    let at = self.append(QueuedItem::Fact { event, payload });
                    self.facts
                        .entry(peer)
                        .or_default()
                        .lifecycle
                        .push_back((at, false));
                    FactTransition::Queued
                }
            }
            SwarmEvent::MessageDropped { .. } => {
                let coalesced = self.facts.get(&peer).is_some_and(|facts| {
                    let retired = facts
                        .lifecycle
                        .back()
                        .is_some_and(|&(_, admitted)| !admitted);
                    let since = facts.last_lifecycle();
                    let drop_waiting = facts
                        .drops
                        .back()
                        .is_some_and(|&at| since.is_none_or(|since| at > since));
                    retired || drop_waiting
                });
                if coalesced {
                    FactTransition::Coalesced
                } else {
                    let at = self.append(QueuedItem::Fact { event, payload });
                    self.facts.entry(peer).or_default().drops.push_back(at);
                    FactTransition::Queued
                }
            }
        };

        debug_assert!(self.facts.get(&peer).is_none_or(|facts| {
            if self.last_message.is_none() {
                facts.len() <= PEER_RUN_FACT_BOUND
            } else if let Some(cap) = self.limits.max_messages {
                facts.len()
                    <= 3usize
                        .saturating_mul(cap)
                        .saturating_add(PEER_RUN_FACT_BOUND)
            } else {
                true
            }
        }));

        transition
    }

    /// Pops the earliest queued item, firing any consumption signal and updating indices.
    fn take(&mut self) -> Option<RawDequeued<M, F>> {
        let (at, queued) = self.items.pop_first()?;
        match queued {
            QueuedItem::Message {
                message,
                weight,
                consumed,
            } => {
                if self.last_message == Some(at) {
                    self.last_message = None;
                }
                if let Some(consumed) = consumed {
                    let _ = consumed.send(());
                }
                Some(RawDequeued::Message { message, weight })
            }
            QueuedItem::Fact { event, payload } => {
                let peer = event.peer();
                let mut remove_peer = false;
                if let Some(facts) = self.facts.get_mut(&peer) {
                    match event {
                        SwarmEvent::PeerAdmitted { .. } | SwarmEvent::PeerRetired { .. } => {
                            if facts.lifecycle.front().is_some_and(|&(pos, _)| pos == at) {
                                facts.lifecycle.pop_front();
                            } else {
                                facts.lifecycle.retain(|&(pos, _)| pos != at);
                            }
                        }
                        SwarmEvent::MessageDropped { .. } => {
                            if facts.drops.front() == Some(&at) {
                                facts.drops.pop_front();
                            } else {
                                facts.drops.retain(|&pos| pos != at);
                            }
                        }
                    }
                    remove_peer = facts.is_empty();
                }
                if remove_peer {
                    self.facts.remove(&peer);
                }
                Some(RawDequeued::Fact(payload))
            }
        }
    }

    /// Closes the consumer side, clearing all queued items and cancelling unfired signals.
    fn close_receiver(&mut self) {
        self.receiver_closed = true;
        self.items.clear();
        self.facts.clear();
        self.last_message = None;
        self.messages = 0;
        self.weight = 0;
    }
}

/// Synchronized ordered message-and-peer-fact queue with cancel-safe async consumer wakeups.
pub struct SharedPeerFactQueue<M, F = SwarmEvent> {
    /// Mutex-protected queue state.
    queue: Mutex<PeerFactQueue<M, F>>,
    /// Signaled whenever an item is queued or either side closes.
    ready: Event,
}

/// Item dequeued from [`SharedPeerFactQueue`].
pub enum Dequeued<M, F = SwarmEvent> {
    /// A message paired with its capacity [`MessagePermit`].
    Message {
        /// Dequeued message value.
        message: M,
        /// RAII capacity permit; drop immediately to release on dequeue, or hold across async
        /// handler execution to bound in-flight dispatch concurrency and bytes.
        permit: MessagePermit<M, F>,
    },
    /// A peer lifecycle or drop fact.
    Fact(F),
}

/// RAII capacity guard holding `1` message and `weight` bytes in a [`SharedPeerFactQueue`].
pub struct MessagePermit<M, F = SwarmEvent> {
    /// Backing queue whose counters are decremented on drop when `active` is true.
    shared: Arc<SharedPeerFactQueue<M, F>>,
    /// Reserved byte weight of this message.
    weight: usize,
    /// Whether this permit still owns the reservation (cleared when transferred into `items`).
    active: bool,
}

impl<M, F> Drop for MessagePermit<M, F> {
    fn drop(&mut self) {
        if self.active {
            self.shared.lock().release_message(self.weight);
        }
    }
}

/// Reserved message capacity in a [`SharedPeerFactQueue`] awaiting [`Self::commit`].
///
/// Dropping a reservation without committing automatically releases its reserved count and bytes.
pub struct MessageReservation<M, F = SwarmEvent> {
    /// Underlying capacity permit transferred into the queue upon commit.
    permit: MessagePermit<M, F>,
}

impl<M, F> MessageReservation<M, F> {
    /// Commits `message` into the reserved slot and wakes one waiting reader.
    pub fn commit(mut self, message: M, consumed: Option<oneshot::Sender<()>>) {
        let weight = self.permit.weight;
        let queued = self
            .permit
            .shared
            .lock()
            .commit_reserved(message, weight, consumed);
        if queued {
            self.permit.active = false;
            self.permit.shared.ready.notify(1);
        }
    }
}

impl<M, F> SharedPeerFactQueue<M, F> {
    /// Creates a new synchronized queue with `limits`.
    pub fn new(limits: QueueLimits) -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(PeerFactQueue::new(limits)),
            ready: Event::new(),
        })
    }

    /// Locks the underlying queue; every critical section leaves invariants intact, so a poisoned
    /// mutex remains sound to recover.
    fn lock(&self) -> MutexGuard<'_, PeerFactQueue<M, F>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reserves capacity for one message of `weight` bytes without waiting.
    pub fn try_reserve(
        self: &Arc<Self>,
        weight: usize,
    ) -> std::result::Result<MessageReservation<M, F>, QueueRefusal> {
        self.lock().reserve(weight)?;
        Ok(MessageReservation {
            permit: MessagePermit {
                shared: Arc::clone(self),
                weight,
                active: true,
            },
        })
    }

    /// Admits and enqueues `message` of `weight` bytes in one step.
    pub fn push_message(
        self: &Arc<Self>,
        message: M,
        weight: usize,
    ) -> std::result::Result<(), QueueRefusal> {
        let reservation = self.try_reserve(weight)?;
        reservation.commit(message, None);
        Ok(())
    }

    /// Records `event` (carrying `payload`) under `O(1)` per-peer coalescing and wakes a reader
    /// when a new fact is appended.
    pub fn record_fact(&self, event: SwarmEvent, payload: F) -> FactTransition {
        let transition = self.lock().record_fact(event, payload);
        if transition == FactTransition::Queued {
            self.ready.notify(1);
        }
        transition
    }

    /// Pops the next item if one is immediately available.
    pub fn try_take(self: &Arc<Self>) -> Option<Dequeued<M, F>> {
        let raw = self.lock().take()?;
        Some(self.wrap_dequeued(raw))
    }

    /// Waits for and pops the next item, returning `None` once the producer closed and the queue
    /// drained (or the consumer closed). Cancel-safe.
    pub async fn next(self: &Arc<Self>) -> Option<Dequeued<M, F>> {
        loop {
            let listener = {
                let mut queue = self.lock();
                if let Some(raw) = queue.take() {
                    drop(queue);
                    return Some(self.wrap_dequeued(raw));
                }
                if queue.sender_closed || queue.receiver_closed {
                    return None;
                }
                self.ready.listen()
            };
            listener.await;
        }
    }

    /// Wraps a raw popped item with its RAII [`MessagePermit`].
    fn wrap_dequeued(self: &Arc<Self>, raw: RawDequeued<M, F>) -> Dequeued<M, F> {
        match raw {
            RawDequeued::Message { message, weight } => Dequeued::Message {
                message,
                permit: MessagePermit {
                    shared: Arc::clone(self),
                    weight,
                    active: true,
                },
            },
            RawDequeued::Fact(payload) => Dequeued::Fact(payload),
        }
    }

    /// Marks the producer side closed and wakes all waiting readers to drain and finish.
    pub fn close_sender(&self) {
        self.lock().sender_closed = true;
        self.ready.notify(usize::MAX);
    }

    /// Marks the consumer side closed, discarding queued items and waking any parked reader.
    pub fn close_receiver(&self) {
        self.lock().close_receiver();
        self.ready.notify(usize::MAX);
    }

    /// Total number of items (messages + facts) currently queued in `items`.
    pub fn len(&self) -> usize {
        self.lock().items.len()
    }

    /// Whether no items are currently queued in `items`.
    pub fn is_empty(&self) -> bool {
        self.lock().items.is_empty()
    }

    /// Number of messages currently reserved, queued, or in flight.
    pub fn message_count(&self) -> usize {
        self.lock().messages
    }

    /// Encoded message bytes currently reserved, queued, or in flight.
    pub fn weight(&self) -> usize {
        self.lock().weight
    }

    /// Whether any per-peer fact index entries remain.
    pub fn has_peer_facts(&self) -> bool {
        !self.lock().facts.is_empty()
    }
}
