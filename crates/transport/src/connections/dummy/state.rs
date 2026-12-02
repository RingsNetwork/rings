//! Per-thread state for deterministic dummy-transport tests.
//!
//! Every cell is thread-local deliberately: a current-thread Tokio test owns
//! its queue, gates, counters, virtual clock, and seeded RNG without changing
//! dummy behavior in tests running concurrently on other OS threads.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Weak;
use std::thread::LocalKey;

use tokio::sync::watch;
use tokio::sync::Notify;

use super::controlled;
use super::DeliveryGate;
use super::Event;
use super::HeldDeliveries;
use crate::callback::link_credit::LinkCredit;
use crate::core::credit::LaneSignal;
use crate::core::pool::ChannelLane;

thread_local! {
    /// Per-(test-)thread controlled-delivery state. Thread-local on purpose: a
    /// current-thread Tokio test owns its queue without affecting parallel tests.
    pub(super) static CONTROLLED: Cell<bool> = const { Cell::new(false) };
    /// Ordered callbacks withheld for explicit delivery by the owning test.
    pub(super) static DELIVERY: RefCell<ControlledDeliveryState> = const {
        RefCell::new(ControlledDeliveryState::new())
    };
    /// Notified whenever an event joins [`DELIVERY`], so a test waits for the next event
    /// instead of polling the queue.
    pub(super) static DELIVERY_ENQUEUED: Arc<Notify> = Arc::new(Notify::new());
    /// Connection generations whose credit pumps grant nothing: a receiver that withholds
    /// credit, for tests of what its senders' ends do.
    pub(super) static WITHHELD_CREDIT: RefCell<BTreeSet<String>> = const {
        RefCell::new(BTreeSet::new())
    };
    /// Connection generations terminated via abrupt `kill -9` / power-loss simulation: sends
    /// targeting them succeed locally and vanish into a silent black hole without emitting
    /// remote `Disconnected` / `Closed` callbacks.
    pub(super) static SILENTLY_KILLED_CONNS: RefCell<BTreeSet<String>> = const {
        RefCell::new(BTreeSet::new())
    };
    /// Opt-in DST wire-fault fidelity mode (`false` in legacy controlled tests): defers remote
    /// close transitions (`Event::RemotePeerClose`) until delivery so partitions never leak
    /// teardown state across severed links.
    pub(super) static FAULT_WIRE_MODE: Cell<bool> = const { Cell::new(false) };
    /// Connection generations currently isolated by a DST partition or directed cut.
    pub(super) static PARTITIONED_CONNS: RefCell<BTreeSet<String>> = const {
        RefCell::new(BTreeSet::new())
    };
    /// Latest coalesced credit signals withheld while a connection generation is partitioned,
    /// flushed iff the link heals while both endpoints remain open (SCTP cumulative `a_rwnd` sync).
    pub(super) static HELD_PARTITION_SIGNALS: RefCell<Vec<(String, ChannelLane, LaneSignal)>> =
        const { RefCell::new(Vec::new()) };
    /// Messages accepted by this thread's dummy backend.
    pub(super) static SENT_COUNT: Cell<usize> = const { Cell::new(0) };
    /// Per-test negotiated message-size override; zero restores the default.
    pub(super) static MAX_MESSAGE_SIZE: Cell<usize> = const { Cell::new(0) };
    /// Connection generation assigned to the next callback construction.
    pub(super) static NEXT_CALLBACK_CID: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Force the next data-channel-open waiter to remain pending.
    pub(super) static WAIT_FOR_DATA_CHANNEL_OPEN_PENDING: Cell<bool> = const { Cell::new(false) };
    /// Force sends to remain pending before they enter the data channel.
    pub(super) static SEND_MESSAGE_PENDING: Cell<bool> = const { Cell::new(false) };
    /// Optional notification gate before data-channel admission.
    pub(super) static SEND_MESSAGE_GATE: RefCell<Option<Arc<Notify>>> = const { RefCell::new(None) };
    /// Whether a send is currently parked at [`SEND_MESSAGE_GATE`].
    pub(super) static SEND_MESSAGE_GATE_PARKED: watch::Sender<bool> = watch::Sender::new(false);
    /// Optional gate after acquiring a send permit but before publication.
    pub(super) static POST_PERMIT_SEND_GATE: RefCell<Option<Arc<Notify>>> = const { RefCell::new(None) };
    /// Whether a send is parked after acquiring its permit.
    pub(super) static POST_PERMIT_SEND_GATE_PARKED: watch::Sender<bool> =
        watch::Sender::new(false);
    /// Optional gate at the irrevocable data-channel publication boundary.
    pub(super) static IRREVOCABLE_SEND_GATE: RefCell<Option<Arc<Notify>>> = const { RefCell::new(None) };
    /// Whether a send is parked at the irrevocable publication boundary.
    pub(super) static IRREVOCABLE_SEND_GATE_PARKED: watch::Sender<bool> =
        watch::Sender::new(false);
    /// Park sends after this thread has published the configured message count.
    pub(super) static SEND_MESSAGE_PENDING_AFTER_SENT_COUNT: Cell<Option<usize>> = const { Cell::new(None) };
    /// Force the receiver-facing delivery completion future to stay pending.
    pub(super) static DELIVERY_FUTURE_PENDING: Cell<bool> = const { Cell::new(false) };
    /// Force connection close to remain pending for cancellation tests.
    pub(super) static CLOSE_PENDING: Cell<bool> = const { Cell::new(false) };
    /// One-shot completion gate installed on the next controlled delivery.
    pub(super) static NEXT_DELIVERY_GATE: RefCell<Option<Arc<DeliveryGate>>> = const { RefCell::new(None) };
    /// Completion gate retained by the delivery currently being executed.
    pub(super) static ACTIVE_DELIVERY_GATE: RefCell<Option<Arc<DeliveryGate>>> = const { RefCell::new(None) };
    /// Completion gate that every delivery accepted while it is installed waits on.
    pub(super) static HELD_DELIVERY_GATE: RefCell<Option<Arc<HeldDeliveries>>> =
        const { RefCell::new(None) };
    /// Accept sends while dropping their receiver-side message callbacks.
    pub(super) static DROP_MESSAGES: Cell<bool> = const { Cell::new(false) };
    /// Seeded dummy delay and identifier state for deterministic simulations.
    pub(super) static CONTROLLED_RNG_STATE: Cell<Option<u64>> = const { Cell::new(None) };
    /// Virtual enqueue timestamp attached to this thread's controlled events.
    pub(super) static CONTROLLED_VIRTUAL_MS: Cell<u64> = const { Cell::new(0) };
    /// The credit of every connection this thread's controlled scheduler created, in creation
    /// order, whose idle checks its virtual clock drives.
    pub(super) static CONTROLLED_LINKS: RefCell<Vec<Weak<LinkCredit>>> =
        const { RefCell::new(Vec::new()) };
}

/// Record whether a send is parked at the gate whose parked state is `gate`, waking the tests
/// that wait for that change (see `controlled::send_gate_parked`).
pub(super) fn set_parked(gate: &'static LocalKey<watch::Sender<bool>>, parked: bool) {
    gate.with(|gate| gate.send_replace(parked));
}

/// Return whether the paired remote connection was terminated via silent `kill -9` / power loss.
pub(super) fn is_silently_killed_remote(remote_rand_id: &std::sync::Mutex<Option<String>>) -> bool {
    let guard = crate::sync_utils::lock_recover(remote_rand_id);
    let Some(remote_id) = guard.as_deref() else {
        return false;
    };
    SILENTLY_KILLED_CONNS.with(|killed| killed.borrow().contains(remote_id))
}

/// If `rand_id` is currently partitioned, withhold `signal` instead of crossing the partition.
pub(super) fn hold_signal_if_partitioned(
    rand_id: &str,
    lane: ChannelLane,
    signal: LaneSignal,
) -> bool {
    let is_cut = PARTITIONED_CONNS.with(|gens| gens.borrow().contains(rand_id));
    if is_cut {
        HELD_PARTITION_SIGNALS.with(|held| {
            held.borrow_mut().push((rand_id.to_owned(), lane, signal));
        });
    }
    is_cut
}

/// Mutable controlled queue plus stable generation and sequence counters.
pub(super) struct ControlledDeliveryState {
    /// Pending delivery entries keyed by monotonic enqueue sequence.
    pub(super) queue: BTreeMap<u64, ControlledDeliveryEntry>,
    /// Queue generation counter incremented on every mutation.
    generation: u64,
    /// Next sequence number assigned to a newly enqueued event.
    next_sequence: u64,
}

/// One queued callback with stable identity and virtual enqueue metadata.
pub(super) struct ControlledDeliveryEntry {
    /// Monotonic enqueue sequence number.
    pub(super) sequence: u64,
    /// Target dummy connection identifier.
    pub(super) connection_id: String,
    /// Queued internal event awaiting delivery.
    pub(super) event: Event,
    /// Virtual clock timestamp in milliseconds when enqueued.
    pub(super) enqueued_virtual_ms: u64,
}

impl ControlledDeliveryState {
    /// Create an empty [`ControlledDeliveryState`].
    pub(super) const fn new() -> Self {
        Self {
            queue: BTreeMap::new(),
            generation: 0,
            next_sequence: 0,
        }
    }

    /// Append `(connection_id, event)` to the queue, advancing generation and notifying waiters.
    pub(super) fn push_back(&mut self, entry: (String, Event)) {
        let (connection_id, event) = entry;
        let sequence = self.next_sequence;
        let enqueued_virtual_ms = CONTROLLED_VIRTUAL_MS.with(Cell::get);
        self.next_sequence = self.next_sequence.wrapping_add(1);
        self.queue.insert(sequence, ControlledDeliveryEntry {
            sequence,
            connection_id,
            event,
            enqueued_virtual_ms,
        });
        self.advance_generation();
        DELIVERY_ENQUEUED.with(|signal| signal.notify_waiters());
    }

    /// Remove and return the `index`-th queued entry in sequence order.
    pub(super) fn remove(&mut self, index: usize) -> Option<ControlledDeliveryEntry> {
        let sequence = self.queue.keys().nth(index).copied()?;
        self.remove_sequence(sequence)
    }

    /// Remove and return the queued entry with exact `sequence`, advancing generation if present.
    pub(super) fn remove_sequence(&mut self, sequence: u64) -> Option<ControlledDeliveryEntry> {
        let entry = self.queue.remove(&sequence);
        if entry.is_some() {
            self.advance_generation();
        }
        entry
    }

    /// Drop all queued entries and advance generation if the queue was non-empty.
    pub(super) fn clear(&mut self) {
        if !self.queue.is_empty() {
            self.queue.clear();
            self.advance_generation();
        }
    }

    /// Clear all queued entries, reset the sequence counter, and advance generation.
    pub(super) fn reset(&mut self) {
        self.queue.clear();
        self.next_sequence = 0;
        self.advance_generation();
    }

    /// Take an atomic [`controlled::DeliverySnapshot`] of the queue length and generation.
    pub(super) fn snapshot(&self) -> controlled::DeliverySnapshot {
        controlled::DeliverySnapshot::new(self.queue.len(), self.generation)
    }

    /// Inspect all queued entries with sequence strictly greater than `sequence`.
    pub(super) fn inspect_after(&self, sequence: Option<u64>) -> Vec<controlled::QueuedDelivery> {
        let lower = sequence.map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded);
        self.queue
            .range((lower, std::ops::Bound::Unbounded))
            .map(|(_, entry)| entry.inspect())
            .collect()
    }

    /// Increment the queue generation counter with wrapping arithmetic.
    fn advance_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }
}

impl ControlledDeliveryEntry {
    /// Convert this queued entry into a public [`controlled::QueuedDelivery`] view.
    fn inspect(&self) -> controlled::QueuedDelivery {
        controlled::QueuedDelivery::new(
            self.sequence,
            self.connection_id.clone(),
            self.event.inspect(),
            self.enqueued_virtual_ms,
        )
    }
}
