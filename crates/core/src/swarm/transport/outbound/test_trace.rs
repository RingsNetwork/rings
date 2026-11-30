#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
use std::cell::Cell;
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
use std::cell::RefCell;
use std::collections::BTreeMap;
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
use std::collections::BTreeSet;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Mutex;

use super::Did;
use super::TransferClass;
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
use crate::delegation::DelegationDigest;
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
use crate::message::DelegationRef;
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
use crate::message::LinkControl;
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
use crate::message::PacketSlots;

/// Recorded per-role delegation digests observed on an outbound link in tests.
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RecordedSlotDigests {
    /// Referenced digests carried in the origin slot (including `OriginOnly` frames).
    pub(crate) origin: Vec<DelegationDigest>,
    /// Referenced digests carried in the hop slot (including `OriginOnly` frames).
    pub(crate) hop: Vec<DelegationDigest>,
}

/// One direction of one link, as the sending end names it: `(this node, next hop)`.
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(crate) type LinkDirection = (Did, Did);

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
thread_local! {
    static OUTBOUND_SUBMIT_COUNT: Cell<usize> = const { Cell::new(0) };
    /// Per link direction, the digests this thread's nodes put in each slot of a payload frame,
    /// one entry per frame whose slot went by reference.
    static REFERENCED_SLOTS: RefCell<BTreeMap<LinkDirection, RecordedSlotDigests>> =
        const { RefCell::new(BTreeMap::new()) };
    /// Every link-control frame this thread's nodes dispatched, with the peer it went to.
    static DISPATCHED_LINK_CONTROL: RefCell<Vec<(Did, LinkControl)>> =
        const { RefCell::new(Vec::new()) };
    /// Every fragment frame emitted by an outbound worker on this thread: `(peer, id, [pos, total])`.
    static EMITTED_FRAGMENTS: RefCell<Vec<(Did, uuid::Uuid, [u32; 2])>> =
        const { RefCell::new(Vec::new()) };
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(crate) fn reset_outbound_submit_count_for_test() {
    OUTBOUND_SUBMIT_COUNT.with(|count| count.set(0));
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(crate) fn outbound_submit_count_for_test() -> usize {
    OUTBOUND_SUBMIT_COUNT.with(Cell::get)
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(super) fn record_outbound_submit() {
    OUTBOUND_SUBMIT_COUNT.with(|count| count.set(count.get().saturating_add(1)));
}

/// Per link direction, the digests that went by reference in each slot, one per frame, for
/// every link this test thread has seen: the observable that a link switched from inline to
/// references, slot by slot, and of which sessions. The entries only grow, so a scenario that
/// reads them before and after itself learns what happened during it, whatever earlier
/// scenarios on the same thread, with the same deterministic node keys, did.
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(crate) fn referenced_slots_for_test() -> BTreeMap<LinkDirection, RecordedSlotDigests> {
    REFERENCED_SLOTS.with(|slots| slots.borrow().clone())
}

/// Every link-control frame dispatched on this test thread so far, in dispatch order, with
/// the peer it was addressed to. Dispatched means judged current, within the peer's budget,
/// and handed to its send task; not that the data channel accepted it.
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(crate) fn dispatched_link_control_for_test() -> Vec<(Did, LinkControl)> {
    DISPATCHED_LINK_CONTROL.with(|dispatched| dispatched.borrow().clone())
}

/// The link-control frames dispatched on this test thread after its first `before`, in
/// dispatch order: what a scenario that read the count `before` dispatched since.
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(crate) fn dispatched_link_control_since(before: usize) -> Vec<(Did, LinkControl)> {
    DISPATCHED_LINK_CONTROL.with(|dispatched| {
        dispatched
            .borrow()
            .get(before..)
            .map(<[_]>::to_vec)
            .unwrap_or_default()
    })
}

/// The digest a slot was sent as, if it went by reference.
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
fn referenced_digest(slot: &DelegationRef<'_>) -> Option<DelegationDigest> {
    match slot {
        DelegationRef::Digest(digest) => Some(*digest),
        DelegationRef::Inline(_) => None,
    }
}

/// Count the referenced slots of a frame encoded as `sessions` on `link`.
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(super) fn record_encoded_frame(link: LinkDirection, sessions: &PacketSlots<DelegationRef<'_>>) {
    let (origin, hop) = (
        referenced_digest(sessions.origin()),
        referenced_digest(sessions.hop()),
    );
    if origin.is_none() && hop.is_none() {
        return;
    }
    REFERENCED_SLOTS.with(|slots| {
        let mut slots = slots.borrow_mut();
        let digests = slots.entry(link).or_default();
        digests.origin.extend(origin);
        digests.hop.extend(hop);
    });
}

/// Record `control` as dispatched to `peer` on this test thread.
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(crate) fn record_dispatched_link_control(peer: Did, control: &LinkControl) {
    DISPATCHED_LINK_CONTROL
        .with(|dispatched| dispatched.borrow_mut().push((peer, control.clone())));
}

/// Record `chunk` as emitted to `peer` by an outbound worker on this test thread.
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(super) fn record_emitted_fragment(peer: Did, chunk: &crate::chunk::Chunk) {
    EMITTED_FRAGMENTS.with(|emitted| {
        emitted
            .borrow_mut()
            .push((peer, chunk.meta.id, chunk.chunk));
    });
}

/// Return the number of fragments emitted on this test thread so far.
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(crate) fn emitted_fragments_len_for_test() -> usize {
    EMITTED_FRAGMENTS.with(|emitted| emitted.borrow().len())
}

/// Return every fragment emitted on this test thread since `before` in emission order.
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(crate) fn emitted_fragments_since_for_test(before: usize) -> Vec<(Did, uuid::Uuid, [u32; 2])> {
    EMITTED_FRAGMENTS.with(|emitted| {
        emitted
            .borrow()
            .get(before..)
            .map(<[_]>::to_vec)
            .unwrap_or_default()
    })
}

type FrameAdmission = (TransferClass, u64, usize);

static OUTBOUND_FRAME_TRACES: Mutex<BTreeMap<Did, Vec<FrameAdmission>>> =
    Mutex::new(BTreeMap::new());
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
static PAUSED_WORKERS: Mutex<BTreeSet<Did>> = Mutex::new(BTreeSet::new());
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
static ACTIVE_TRANSFERS: Mutex<BTreeMap<Did, usize>> = Mutex::new(BTreeMap::new());
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
static SUBMITTED_TRANSFERS: Mutex<BTreeMap<Did, usize>> = Mutex::new(BTreeMap::new());
static NEXT_WORKER_ID: AtomicU64 = AtomicU64::new(0);
const WORKER_ID_STRIDE: u64 = 1 << 32;

pub(super) fn worker_transfer_id_base() -> u64 {
    NEXT_WORKER_ID
        .fetch_add(1, Ordering::Relaxed)
        .saturating_mul(WORKER_ID_STRIDE)
}

fn lock_traces() -> std::sync::MutexGuard<'static, BTreeMap<Did, Vec<FrameAdmission>>> {
    OUTBOUND_FRAME_TRACES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
fn lock_paused_workers() -> std::sync::MutexGuard<'static, BTreeSet<Did>> {
    PAUSED_WORKERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
fn lock_active_transfers() -> std::sync::MutexGuard<'static, BTreeMap<Did, usize>> {
    ACTIVE_TRANSFERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(super) struct ActiveTransferGuard {
    peer: Did,
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
impl ActiveTransferGuard {
    pub(super) fn enter(peer: Did) -> Self {
        let mut active = lock_active_transfers();
        let count = active.entry(peer).or_default();
        *count = count.saturating_add(1);
        Self { peer }
    }
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
impl Drop for ActiveTransferGuard {
    fn drop(&mut self) {
        let mut active = lock_active_transfers();
        if let Some(count) = active.get_mut(&self.peer) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                active.remove(&self.peer);
            }
        }
    }
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
fn lock_counts(
    counts: &'static Mutex<BTreeMap<Did, usize>>,
) -> std::sync::MutexGuard<'static, BTreeMap<Did, usize>> {
    counts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(super) fn pause_worker(peer: Did) {
    lock_counts(&SUBMITTED_TRANSFERS).insert(peer, 0);
    lock_paused_workers().insert(peer);
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(super) fn resume_worker(peer: Did) {
    lock_paused_workers().remove(&peer);
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(super) fn worker_is_paused(peer: Did) -> bool {
    lock_paused_workers().contains(&peer)
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(super) fn record_submission(peer: Did) {
    let mut submitted = lock_counts(&SUBMITTED_TRANSFERS);
    let count = submitted.entry(peer).or_default();
    *count = count.saturating_add(1);
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
fn submitted_transfers(peer: Did) -> usize {
    lock_counts(&SUBMITTED_TRANSFERS)
        .get(&peer)
        .copied()
        .unwrap_or_default()
}

pub(super) fn record(peer: Did, class: TransferClass, transfer_id: u64) {
    if let Some(trace) = lock_traces().get_mut(&peer) {
        let frame_ordinal = trace
            .iter()
            .filter(|(_, observed_id, _)| *observed_id == transfer_id)
            .count();
        trace.push((class, transfer_id, frame_ordinal));
    }
}

impl super::super::SwarmTransport {
    #[cfg(all(feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn pause_outbound_worker_for_test(&self, peer: Did) {
        pause_worker(peer);
    }

    #[cfg(all(feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn resume_outbound_worker_for_test(&self, peer: Did) {
        resume_worker(peer);
    }

    #[cfg(all(feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn outbound_submitted_transfers_for_test(&self, peer: Did) -> usize {
        submitted_transfers(peer)
    }

    #[cfg(all(feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn outbound_worker_has_active_transfer_for_test(&self, peer: Did) -> bool {
        lock_active_transfers().contains_key(&peer)
    }

    pub(crate) fn start_outbound_frame_trace_for_test(&self, peer: Did) {
        lock_traces().insert(peer, Vec::new());
    }

    pub(crate) fn take_outbound_frame_trace_for_test(&self, peer: Did) -> Vec<FrameAdmission> {
        lock_traces().remove(&peer).unwrap_or_default()
    }

    pub(crate) fn outbound_frame_trace_for_test(&self, peer: Did) -> Vec<FrameAdmission> {
        lock_traces().get(&peer).cloned().unwrap_or_default()
    }
}

#[test]
fn test_replacement_workers_receive_disjoint_transfer_id_ranges() {
    let first = worker_transfer_id_base();
    let second = worker_transfer_id_base();

    assert_ne!(first, second);
    assert!(first.abs_diff(second) >= WORKER_ID_STRIDE);
}

/// The default test build has no `simulation_pressure` module, so this accessor lives with the
/// other test-only observables that every test build, native and browser, compiles.
impl crate::swarm::transport::SwarmTransport {
    pub(crate) fn outbound_admitted_transfer_total_for_test(&self) -> usize {
        self.outbound_schedulers.admitted_transfer_total_for_test()
    }

    /// Await the event "the capacity `peer` held at the call has been deallocated".
    ///
    /// ```text
    /// K₀         = capacity(peer) live at subscription     (None ⟹ nothing to await)
    /// Retired(K₀) ≡ K₀ deallocated
    /// Retired(K₀) ⟹ ∀ permit p of K₀. released(p)
    /// ```
    ///
    /// Every permit holds its capacity (`Arc`), and the registry holds only a `Weak`, so the
    /// capacity is deallocated only after every permit admitted to it has been dropped.
    /// Deallocation is terminal, so `Retired` is stable: unlike `admitted = 0`, which a later
    /// transient reservation can falsify and a watch can coalesce away, it cannot be observed
    /// and then lost.
    ///
    /// The receiver is subscribed while `K₀` is pinned, and a closed watch stays closed, so a
    /// deallocation that precedes the wait is still observed.
    ///
    /// Liveness premise: some instant holds no permit of `K₀`. A reservation for `peer` that
    /// starts while `K₀` is live joins `K₀` (the registry upgrades its `Weak`), so a caller
    /// must ensure that reservations toward `peer` stop overlapping, e.g. because `peer` was
    /// retired.
    #[cfg(all(test, not(feature = "dummy"), not(target_family = "wasm")))]
    pub(crate) async fn outbound_capacity_retired_for_test(&self, peer: Did) {
        let Some(mut retirement) = self
            .outbound_schedulers
            .subscribe_capacity_retirement_for_test(peer)
        else {
            return;
        };
        // Nothing is ever sent, so `changed` resolves only with the closing error.
        while retirement.changed().await.is_ok() {}
    }
}
