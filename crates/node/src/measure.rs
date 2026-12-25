//! Runtime adapter for the pure `rings-measure` state relation.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::num::NonZeroU64;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use futures::channel::mpsc;
use futures::channel::oneshot;
use futures::FutureExt;
use futures::StreamExt;
use rings_core::dht::Did;
use rings_core::measure;
use rings_core::measure::Measure;
use rings_core::measure::PeerMeasurement;
use rings_core::measure::PeerMeasurementPage;
use rings_core::measure::PeerQuality;
use rings_core::measure::PeerQualityThresholds;
use rings_core::storage::KvStorageInterface;
use rings_core::utils::SharedClock;
use rings_core::utils::SystemClock;
use rings_measure::ApplyOutcome;
use rings_measure::Authentication;
use rings_measure::CreditPolicy;
use rings_measure::MeasureError;
use rings_measure::MeasurementBatch;
use rings_measure::MeasurementEvent;
use rings_measure::MeasurementLedger;
use rings_measure::MeasurementSnapshot;
use rings_measure::ReliabilityPolicy;
use rings_measure::UnixTime;
use rings_runtime::sleep;
use rings_runtime::RuntimeUnavailable;
use rings_runtime::Spawner;
use rings_runtime::TaskSet;
use rings_runtime::TimerError;

// Legacy `PeriodicMeasure/counters/...` values intentionally remain unread:
// a bare count proves neither byte-credit direction nor a live epoch timestamp.
/// Storage key for the complete versioned measurement ledger snapshot.
const SNAPSHOT_KEY: &str = "MeasurementLedger";
/// Channel capacity for coalescing persistence worker wake signals.
const PERSISTENCE_WAKE_CAPACITY: usize = 1;
/// Number of back-to-back attempts to persist the final snapshot during shutdown.
const PERSISTENCE_SHUTDOWN_ATTEMPTS: usize = 3;
/// Fallback interval in seconds between retention pruning passes when no earlier boundary exists.
const PRUNE_INTERVAL_SECONDS: u64 = 60 * 60;
/// Minimum debounce interval between coalesced measurement ledger writes in tests.
#[cfg(test)]
const PERSISTENCE_MIN_INTERVAL: Duration = Duration::from_millis(50);
/// Minimum debounce interval between coalesced measurement ledger writes.
#[cfg(not(test))]
const PERSISTENCE_MIN_INTERVAL: Duration = Duration::from_secs(60);
// One window for tests and production. Controlled-clock unit tests advance the clock by
// `RELIABILITY_WINDOW` to drive epoch rollover deterministically, so they need no shorter
// window. A sub-second test window instead broke wall-clock integration tests: reliability
// evidence is windowed (reset when a fresh observation lands in a later epoch) while credit
// is cumulative, so under live keepalive traffic an epoch boundary between a send and a
// later read could reset `evidence.sent` to 0 even though credit had grown — a flaky
// `evidence.sent >= 1`. A production-sized window is never crossed within a test.
/// Reliability epoch window duration in seconds.
const RELIABILITY_WINDOW: NonZeroU64 = NonZeroU64::MIN.saturating_add(3_600 - 1);

/// Shared peer-quality thresholds used by measurement and route selection.
pub(crate) const fn peer_quality_thresholds() -> PeerQualityThresholds {
    PeerQualityThresholds::new(
        crate::consts::CONNECT_FAILED_LIMIT,
        crate::consts::MSG_SEND_FAILED_LIMIT,
        crate::consts::MSG_RECV_FAILED_LIMIT,
    )
}

/// Returns the reliability policy applied to peer measurement observations.
const fn reliability_policy() -> ReliabilityPolicy {
    ReliabilityPolicy::from_nonzero_window(RELIABILITY_WINDOW, 1, peer_quality_thresholds())
}

/// Storage used for one versioned complete measurement snapshot.
pub type MeasureStorage =
    Box<rings_runtime::maybe_send_sync!(dyn KvStorageInterface<MeasurementSnapshot<Did>>)>;

/// Shared handle to the measurement snapshot key-value store.
type SharedMeasureStorage =
    Arc<rings_runtime::maybe_send_sync!(dyn KvStorageInterface<MeasurementSnapshot<Did>>)>;

/// Failure while loading or explicitly flushing the runtime measurement adapter.
#[derive(Debug, thiserror::Error)]
pub enum MeasureRuntimeError {
    /// The configured key-value backend failed.
    #[error("measurement storage failed: {0}")]
    Storage(#[from] rings_core::error::Error),
    /// Persisted or live state violated the pure measurement model.
    #[error("measurement model failed: {0}")]
    Model(#[from] MeasureError),
    /// A bounded explicit flush did not complete before its deadline.
    #[error("measurement persistence flush timed out")]
    FlushTimeout,
    /// The runtime stopped the owned flush task before it returned a result.
    #[error("measurement persistence flush task stopped")]
    FlushTaskStopped,
    /// The browser could not schedule a measurement timer.
    #[error("measurement timer failed: {0}")]
    Timer(#[from] TimerError),
    /// Native construction was attempted without a live Tokio runtime.
    #[error("measurement persistence requires a live runtime: {0}")]
    RuntimeUnavailable(#[from] RuntimeUnavailable),
}

/// Pure-ledger runtime adapter with coalesced measurement snapshots.
///
/// Measurement callbacks update in-memory state and replace the pending full
/// snapshot. The algorithm, time projection, pruning, and snapshot schemas remain in `rings-measure`.
pub struct PeriodicMeasure {
    /// Shared measurement runtime state.
    state: Arc<MeasureState>,
    /// Bounded signal channel waking the background persistence worker.
    persistence_wake: mpsc::Sender<()>,
    /// Resolves once the state, with its store, is dropped (see `MeasureState::_released`).
    released: oneshot::Receiver<Infallible>,
}

/// Shared state coordinated between [`PeriodicMeasure`] callers and the persistence worker.
struct MeasureState {
    /// Backing store for complete measurement ledger snapshots.
    storage: SharedMeasureStorage,
    /// Synchronous in-memory ledger state (`runtime` is a leaf never held across `.await`).
    runtime: Mutex<RuntimeLedger>,
    /// Cancel-safe FIFO turn serializer for durable ledger snapshot writes (`storage`).
    ledger_turns: WriteTurnQueue,
    /// Waiters coalescing behind the active or next explicit [`PeriodicMeasure::flush`] pass.
    pending_flushes: Mutex<Vec<oneshot::Sender<Result<(), MeasureRuntimeError>>>>,
    /// Clock providing wall-clock seconds for ledger transitions.
    clock: Arc<dyn MeasureClock>,
    /// The executor captured at construction, which owns persistence and flush work.
    spawner: Spawner,
    /// The measurement's own tasks, its persistence worker and flushes, spawned on `spawner`.
    /// Not the node's tasks: they run until the measurement's owner drops it, after the node's
    /// tasks have drained, and a close awaits them through its store's release (#1085).
    tasks: TaskSet,
    /// Never sent on, only dropped: fields drop in declaration order, so this one drops after
    /// `storage`, and its receiver's `Canceled` is the event that the store is released.
    _released: oneshot::Sender<Infallible>,
}

/// Cancel-safe FIFO turn serializer for async storage writes without holding an async mutex lock
/// across I/O or triggering slow-async-lock warnings.
#[derive(Default)]
struct WriteTurnQueue {
    /// Synchronized queue state tracking active ownership and FIFO waiters.
    state: Mutex<WriteTurnState>,
}

/// Internal FIFO queue state for [`WriteTurnQueue`].
#[derive(Default)]
struct WriteTurnState {
    /// Whether a writer currently holds the turn.
    active: bool,
    /// Monotonic identifier assigned to queued waiters for cancel cleanup.
    next_id: u64,
    /// Queued waiters awaiting turn handoff in FIFO order.
    waiters: VecDeque<(u64, oneshot::Sender<()>)>,
}

/// RAII guard holding an exclusive write turn on a [`WriteTurnQueue`].
struct WriteTurnGuard<'a> {
    /// Queue to release when this guard is dropped.
    queue: &'a WriteTurnQueue,
}

impl Drop for WriteTurnGuard<'_> {
    fn drop(&mut self) {
        self.queue.release_turn();
    }
}

/// Cancel-safe waiter registration for acquiring a [`WriteTurnQueue`] turn.
struct PendingTurn<'a> {
    /// Queue being awaited.
    queue: &'a WriteTurnQueue,
    /// Unique identifier for removing this waiter if cancelled before handoff.
    id: u64,
    /// Oneshot receiver notified when the turn is handed off.
    rx: oneshot::Receiver<()>,
    /// Whether the turn has already been transferred to the caller.
    acquired: bool,
}

impl Drop for PendingTurn<'_> {
    fn drop(&mut self) {
        if self.acquired {
            return;
        }
        let removed = {
            let mut state = lock_or_recover(&self.queue.state);
            let before = state.waiters.len();
            state.waiters.retain(|(id, _)| *id != self.id);
            state.waiters.len() < before
        };
        if removed {
            return;
        }
        self.rx.close();
        if matches!(self.rx.try_recv(), Ok(Some(()))) {
            self.queue.release_turn();
        }
    }
}

impl WriteTurnQueue {
    /// Acquires the next exclusive write turn in FIFO order.
    async fn acquire(&self) -> WriteTurnGuard<'_> {
        loop {
            let mut pending = {
                let mut state = lock_or_recover(&self.state);
                if !state.active {
                    state.active = true;
                    return WriteTurnGuard { queue: self };
                }
                let id = state.next_id;
                state.next_id = state.next_id.wrapping_add(1);
                let (tx, rx) = oneshot::channel();
                state.waiters.push_back((id, tx));
                PendingTurn {
                    queue: self,
                    id,
                    rx,
                    acquired: false,
                }
            };
            if (&mut pending.rx).await.is_ok() {
                pending.acquired = true;
                return WriteTurnGuard { queue: self };
            }
            pending.acquired = true;
        }
    }

    /// Hands the turn to the next live waiter, or marks the queue idle if none remain.
    fn release_turn(&self) {
        loop {
            let waiter = {
                let mut state = lock_or_recover(&self.state);
                match state.waiters.pop_front() {
                    Some((_, waiter)) => waiter,
                    None => {
                        state.active = false;
                        return;
                    }
                }
            };
            if waiter.send(()).is_ok() {
                return;
            }
        }
    }
}

impl MeasureState {
    /// Serialize clock sampling with the ledger transition it timestamps.
    fn runtime_at_now(&self) -> (std::sync::MutexGuard<'_, RuntimeLedger>, UnixTime) {
        let runtime = lock_or_recover(&self.runtime);
        let now = self.clock.now();
        (runtime, now)
    }
}

/// In-memory measurement ledger and persistence tracking flags.
struct RuntimeLedger {
    /// Active peer measurement ledger.
    ledger: MeasurementLedger<Did>,
    /// Whether the measurement ledger has unpersisted mutations.
    dirty: bool,
    /// Whether a ledger snapshot write is currently in flight.
    persisting: bool,
    /// Whether the ledger was mutated while a snapshot write was in flight.
    mutated_while_persisting: bool,
    /// Most recent wall-clock timestamp observed by the ledger, used to detect clock regressions.
    last_clock: UnixTime,
    /// Earliest wall-clock timestamp at which the next retention pruning pass is due.
    next_prune_at: UnixTime,
}

// Boundary: the adapter supplies wall-clock seconds to the pure state relation.
/// Clock abstraction supplying Unix timestamps in seconds to [`PeriodicMeasure`].
trait MeasureClock: Send + Sync {
    /// Returns the current wall-clock time in seconds since the Unix epoch.
    fn now(&self) -> UnixTime;
}

/// Adapter exposing a [`SharedClock`] as a [`MeasureClock`].
struct SharedMeasureClock(SharedClock);

impl MeasureClock for SharedMeasureClock {
    fn now(&self) -> UnixTime {
        let seconds = u64::try_from(self.0.now_ms() / 1_000).unwrap_or(u64::MAX);
        UnixTime::from_secs(seconds)
    }
}

impl PeriodicMeasure {
    /// Load the complete ledger once and start the coalescing persistence task.
    ///
    /// On native targets this captures the active Tokio runtime handle. The
    /// constructor returns `MeasureRuntimeError::RuntimeUnavailable` instead
    /// of panicking when called outside a live runtime.
    pub async fn new(storage: MeasureStorage) -> Result<Self, MeasureRuntimeError> {
        Self::new_with_shared_clock(storage, Arc::new(SystemClock)).await
    }

    /// [`Self::new`] reading epoch timestamps from `clock`.
    pub async fn new_with_shared_clock(
        storage: MeasureStorage,
        clock: SharedClock,
    ) -> Result<Self, MeasureRuntimeError> {
        Self::new_with_clock_inner(storage, Arc::new(SharedMeasureClock(clock))).await
    }

    #[cfg(all(test, feature = "node"))]
    async fn new_with_clock(
        storage: MeasureStorage,
        clock: Arc<dyn MeasureClock>,
    ) -> Result<Self, MeasureRuntimeError> {
        Self::new_with_clock_inner(storage, clock).await
    }

    /// Load persisted state and start the coalescing persistence task using `clock`.
    async fn new_with_clock_inner(
        storage: MeasureStorage,
        clock: Arc<dyn MeasureClock>,
    ) -> Result<Self, MeasureRuntimeError> {
        let spawner = Spawner::current()?;
        let storage = SharedMeasureStorage::from(storage);
        let mut ledger = match storage
            .get(SNAPSHOT_KEY)
            .await
            .map_err(rings_core::error::Error::from)?
        {
            Some(snapshot) => MeasurementLedger::from_snapshot(snapshot)?,
            None => MeasurementLedger::new(),
        };
        let now = clock.now();
        let reconciliation = ledger.reconcile_runtime(now, reliability_policy());
        if reconciliation.is_adjusted() {
            tracing::warn!(
                clock_adjusted_records = reconciliation.clock_adjusted_records(),
                reliability_reset_records = reconciliation.reliability_reset_records(),
                "reconciled measurement state during startup"
            );
        }
        let pruning = ledger.prune(now, CreditPolicy::amule());
        log_prune_failures(&pruning);
        let dirty = reconciliation.is_adjusted() || pruning.removed_count() > 0;
        let next_prune_at = next_prune_time(&ledger, now);
        let (released_signal, released) = oneshot::channel();
        let state = rings_runtime::shared(MeasureState {
            storage,
            runtime: Mutex::new(RuntimeLedger {
                ledger,
                dirty,
                persisting: false,
                mutated_while_persisting: false,
                last_clock: now,
                next_prune_at,
            }),
            ledger_turns: WriteTurnQueue::default(),
            pending_flushes: Mutex::new(Vec::new()),
            clock,
            spawner,
            tasks: TaskSet::new(),
            _released: released_signal,
        });
        let (mut persistence_wake, receiver) = mpsc::channel(PERSISTENCE_WAKE_CAPACITY);
        drop(state.tasks.spawn_with(
            &state.spawner,
            run_persistence_worker(state.clone(), receiver),
        ));
        if dirty {
            let _ = persistence_wake.try_send(());
        }
        Ok(Self {
            state,
            persistence_wake,
            released,
        })
    }

    /// Stop this measurement and wait until it has released its stores.
    ///
    /// The persistence worker sees its wake channel close, persists the pending snapshot as on
    /// a drop, and exits; a flush still running ends first.
    ///
    /// Post: no task of this measurement holds either store, so their directories can be opened
    /// again in this process (one open store per directory, #1039). A plain drop releases them
    /// too, but only once a later poll of the worker has written the final snapshot, so an open
    /// right after a drop can find the directory still held (#1083). A storage operation whose
    /// wait was abandoned (a timed-out [`Self::flush_with_timeout`]) holds its store until it
    /// ends.
    pub async fn close(self) {
        let Self {
            state,
            persistence_wake,
            released,
        } = self;
        drop(persistence_wake);
        drop(state);
        // The sender is never sent on: `Canceled` is the release.
        let _ = released.await;
    }

    /// Persist a snapshot containing every update visible when this method starts.
    ///
    /// On native targets, the Tokio runtime captured by [`Self::new`] must
    /// remain alive until the returned future completes.
    pub async fn flush(&self) -> Result<(), MeasureRuntimeError> {
        self.start_flush().await
    }

    /// Persist all applied updates unless the supplied deadline expires first.
    ///
    /// On native targets, the Tokio runtime captured by [`Self::new`] must
    /// remain alive until the returned future completes or reaches `timeout`.
    pub async fn flush_with_timeout(&self, timeout: Duration) -> Result<(), MeasureRuntimeError> {
        let flush = self.start_flush().fuse();
        let deadline = measurement_delay(timeout).fuse();
        futures::pin_mut!(flush, deadline);
        futures::select! {
            result = flush => result,
            deadline = deadline => match deadline {
                Ok(()) => Err(MeasureRuntimeError::FlushTimeout),
                Err(error) => Err(error),
            },
        }
    }

    /// Start a flush on the captured executor now, coalescing behind any flush pass not yet
    /// started; the flush outlives a caller that stops waiting for it (a timed-out
    /// [`Self::flush_with_timeout`]).
    fn start_flush(&self) -> impl std::future::Future<Output = Result<(), MeasureRuntimeError>> {
        let (tx, rx) = oneshot::channel();
        let should_spawn = {
            let mut pending = lock_or_recover(&self.state.pending_flushes);
            let should_spawn = pending.is_empty();
            pending.push(tx);
            should_spawn
        };
        if should_spawn {
            let pending_guard = PendingFlushGuard::new(Arc::clone(&self.state));
            drop(
                self.state
                    .tasks
                    .spawn_with(&self.state.spawner, async move {
                        run_coalesced_flush(pending_guard).await;
                    }),
            );
        }
        async move {
            match rx.await {
                Ok(result) => result,
                Err(_) => Err(MeasureRuntimeError::FlushTaskStopped),
            }
        }
    }

    /// Signals the background persistence worker that dirty state is ready to flush.
    fn wake_persistence(&self) {
        let mut sender = self.persistence_wake.clone();
        match sender.try_send(()) {
            Ok(()) => {}
            Err(error) if error.is_full() => {}
            Err(error) => tracing::error!(%error, "measurement persistence worker stopped"),
        }
    }
}

/// Drop guard that clears in-flight ledger persistence flags if the write future is cancelled.
struct LedgerPersistGuard<'a> {
    /// Shared measurement state whose flags are cleared on drop.
    state: &'a MeasureState,
    /// Whether cancellation cleanup should run on drop.
    armed: bool,
}

impl Drop for LedgerPersistGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut runtime = lock_or_recover(&self.state.runtime);
            runtime.persisting = false;
            runtime.mutated_while_persisting = false;
        }
    }
}

/// Drop guard ensuring coalesced flush waiters are drained if the flush task is cancelled.
struct PendingFlushGuard {
    /// Shared measurement state holding queued flush waiters.
    state: Arc<MeasureState>,
    /// Whether remaining waiters should be drained on drop.
    armed: bool,
}

impl PendingFlushGuard {
    /// Creates an armed guard for the queued flush waiters in `state`.
    const fn new(state: Arc<MeasureState>) -> Self {
        Self { state, armed: true }
    }

    /// Takes all currently queued flush waiters and disarms the drop guard.
    fn take_waiters(&mut self) -> Vec<oneshot::Sender<Result<(), MeasureRuntimeError>>> {
        let waiters = std::mem::take(&mut *lock_or_recover(&self.state.pending_flushes));
        self.armed = false;
        waiters
    }
}

impl Drop for PendingFlushGuard {
    fn drop(&mut self) {
        if self.armed {
            let waiters = std::mem::take(&mut *lock_or_recover(&self.state.pending_flushes));
            drop(waiters);
        }
    }
}

/// Clones a `rings_core::error::Error` for fan-out to multiple coalesced flush waiters.
fn clone_core_error(error: &rings_core::error::Error) -> rings_core::error::Error {
    use rings_core::error::Error as CoreError;
    match error {
        CoreError::ServiceIOError(io) => {
            CoreError::ServiceIOError(std::io::Error::new(io.kind(), io.to_string()))
        }
        CoreError::StorageValueExceedsCapacity { required, capacity } => {
            CoreError::StorageValueExceedsCapacity {
                required: *required,
                capacity: *capacity,
            }
        }
        CoreError::StorageBudgetExhausted {
            used,
            required,
            capacity,
        } => CoreError::StorageBudgetExhausted {
            used: *used,
            required: *required,
            capacity: *capacity,
        },
        CoreError::StorageCountOverflow => CoreError::StorageCountOverflow,
        CoreError::StorageRecordUndecodable(record) => {
            CoreError::StorageRecordUndecodable(record.clone())
        }
        CoreError::StorageRecordMissing(record) => CoreError::StorageRecordMissing(record.clone()),
        CoreError::StorageDirectoryLocked(path) => CoreError::StorageDirectoryLocked(path.clone()),
        other => CoreError::ServiceIOError(std::io::Error::other(other.to_string())),
    }
}

/// Clones a [`MeasureRuntimeError`] so every coalesced flush waiter receives the failure.
fn clone_runtime_error(error: &MeasureRuntimeError) -> MeasureRuntimeError {
    match error {
        MeasureRuntimeError::Storage(core_err) => {
            MeasureRuntimeError::Storage(clone_core_error(core_err))
        }
        MeasureRuntimeError::Model(err) => MeasureRuntimeError::Model(*err),
        MeasureRuntimeError::FlushTimeout => MeasureRuntimeError::FlushTimeout,
        MeasureRuntimeError::FlushTaskStopped => MeasureRuntimeError::FlushTaskStopped,
        MeasureRuntimeError::Timer(err) => MeasureRuntimeError::Timer(err.clone()),
        MeasureRuntimeError::RuntimeUnavailable(err) => {
            MeasureRuntimeError::RuntimeUnavailable(*err)
        }
    }
}

/// Executes one coalesced flush pass and broadcasts its result to all queued waiters.
async fn run_coalesced_flush(mut pending_guard: PendingFlushGuard) {
    let state = Arc::clone(&pending_guard.state);
    let ledger_turn = state.ledger_turns.acquire().await;
    let waiters = pending_guard.take_waiters();
    if waiters.is_empty() {
        return;
    }
    let result = flush_state_with_ledger_turn(&state, ledger_turn).await;
    match result {
        Ok(()) => {
            for waiter in waiters {
                let _ = waiter.send(Ok(()));
            }
        }
        Err(error) => {
            let mut iter = waiters.into_iter().peekable();
            while let Some(waiter) = iter.next() {
                if iter.peek().is_none() {
                    let _ = waiter.send(Err(error));
                    break;
                }
                let _ = waiter.send(Err(clone_runtime_error(&error)));
            }
        }
    }
}

/// Persists a measurement ledger snapshot while the caller holds the ledger write turn.
async fn persist_ledger_with_turn(
    state: &MeasureState,
    only_if_dirty: bool,
) -> Result<(), MeasureRuntimeError> {
    let snapshot = {
        let mut runtime = lock_or_recover(&state.runtime);
        if only_if_dirty && !runtime.dirty {
            return Ok(());
        }
        prepare_ledger_snapshot(&mut runtime)
    };
    let mut guard = LedgerPersistGuard { state, armed: true };
    let result = state.storage.put(SNAPSHOT_KEY, &snapshot).await;
    guard.armed = false;
    finish_ledger_persist(&mut lock_or_recover(&state.runtime), result.is_ok());
    result.map_err(|e| MeasureRuntimeError::Storage(e.into()))
}

/// Flush the measurement ledger under `ledger_turn`.
async fn flush_state_with_ledger_turn(
    state: &MeasureState,
    ledger_turn: WriteTurnGuard<'_>,
) -> Result<(), MeasureRuntimeError> {
    let ledger_result = persist_ledger_with_turn(state, false).await;
    drop(ledger_turn);
    ledger_result
}

#[cfg(all(test, feature = "node"))]
async fn flush_state(state: &MeasureState) -> Result<(), MeasureRuntimeError> {
    let ledger_turn = state.ledger_turns.acquire().await;
    flush_state_with_ledger_turn(state, ledger_turn).await
}

/// Wait on the shared runtime timer, reporting failure as a measurement runtime error.
async fn measurement_delay(duration: Duration) -> Result<(), MeasureRuntimeError> {
    Ok(sleep(duration).await?)
}

/// Computes the next timestamp at which expired credit records should be pruned.
fn next_prune_time(ledger: &MeasurementLedger<Did>, now: UnixTime) -> UnixTime {
    ledger
        .next_retention_boundary(CreditPolicy::amule())
        .unwrap_or_else(|| {
            UnixTime::from_secs(now.as_secs().saturating_add(PRUNE_INTERVAL_SECONDS))
        })
}

/// Reconciles ledger timestamps when wall-clock time regresses below `runtime.last_clock`.
fn reconcile_runtime_clock(
    runtime: &mut RuntimeLedger,
    now: UnixTime,
) -> Result<bool, MeasureError> {
    if now >= runtime.last_clock {
        runtime.last_clock = now;
        return Ok(false);
    }
    runtime.last_clock = now;
    let reconciliation = runtime.ledger.reconcile_runtime(now, reliability_policy());
    runtime.next_prune_at = next_prune_time(&runtime.ledger, now);
    if !reconciliation.is_adjusted() {
        return Ok(false);
    }
    mark_runtime_dirty(runtime);
    tracing::warn!(
        clock_adjusted_records = reconciliation.clock_adjusted_records(),
        reliability_reset_records = reconciliation.reliability_reset_records(),
        "reconciled measurement state after wall-clock regression"
    );
    Ok(true)
}

/// Performs clock reconciliation and due retention pruning on `runtime`, returning whether state became dirty.
fn maintain_runtime(runtime: &mut RuntimeLedger, now: UnixTime) -> Result<bool, MeasureError> {
    let mut persistence_required = reconcile_runtime_clock(runtime, now)?;
    if now < runtime.next_prune_at {
        return Ok(persistence_required);
    }

    let pruning = runtime.ledger.prune(now, CreditPolicy::amule());
    log_prune_failures(&pruning);
    runtime.next_prune_at = next_prune_time(&runtime.ledger, now);
    if pruning.removed_count() > 0 {
        mark_runtime_dirty(runtime);
        persistence_required = true;
    }
    Ok(persistence_required)
}

/// Marks the measurement ledger dirty and notes concurrent mutation if a write is in flight.
fn mark_runtime_dirty(runtime: &mut RuntimeLedger) {
    runtime.dirty = true;
    if runtime.persisting {
        runtime.mutated_while_persisting = true;
    }
}

/// Capture an immutable measurement ledger snapshot and mark persistence in flight.
fn prepare_ledger_snapshot(runtime: &mut RuntimeLedger) -> MeasurementSnapshot<Did> {
    runtime.persisting = true;
    runtime.mutated_while_persisting = false;
    runtime.ledger.snapshot()
}

/// Clears ledger persistence tracking flags after a snapshot write completes.
fn finish_ledger_persist(runtime: &mut RuntimeLedger, succeeded: bool) {
    runtime.persisting = false;
    if succeeded && !runtime.mutated_while_persisting {
        runtime.dirty = false;
    }
    runtime.mutated_while_persisting = false;
}

/// Emits warnings for any peers whose measurements could not be pruned.
fn log_prune_failures(report: &rings_measure::PruneReport<Did>) {
    for failure in report.failures() {
        tracing::warn!(
            peer = %failure.peer(),
            error = %failure.error(),
            "retained peer measurement that could not be pruned"
        );
    }
}

/// Acquires `mutex`, recovering the inner value if a previous holder panicked.
fn lock_or_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Background loop coalescing dirty measurement writes and retrying failed persists until shutdown.
async fn run_persistence_worker(state: Arc<MeasureState>, mut receiver: mpsc::Receiver<()>) {
    let mut retrying = false;
    loop {
        let should_attempt = if retrying {
            wait_for_retry_or_close(&mut receiver).await
        } else {
            match receiver.next().await {
                Some(()) => wait_for_debounce_or_close(&mut receiver).await,
                None => false,
            }
        };
        if !should_attempt {
            break;
        }
        retrying = match persist_pending_once(&state).await {
            Ok(()) => false,
            Err(error) => {
                tracing::error!(%error, "failed to persist measurement snapshot; retrying");
                true
            }
        };
    }
    persist_final_with_retries(&state).await;
}

/// Waits out the default persistence debounce window or returns `false` if the wake channel closes.
async fn wait_for_debounce_or_close(receiver: &mut mpsc::Receiver<()>) -> bool {
    wait_for_debounce_or_close_with_delay(receiver, measurement_delay(PERSISTENCE_MIN_INTERVAL))
        .await
}

/// Waits for `delay` while draining extra wake signals, returning `false` if `receiver` closes first.
async fn wait_for_debounce_or_close_with_delay(
    receiver: &mut mpsc::Receiver<()>,
    delay: impl std::future::Future<Output = Result<(), MeasureRuntimeError>>,
) -> bool {
    let delay = delay.fuse();
    futures::pin_mut!(delay);
    loop {
        let signal = receiver.next().fuse();
        futures::pin_mut!(signal);
        futures::select! {
            result = delay => {
                log_persistence_delay_error(result);
                return true;
            }
            signal = signal => match signal {
                Some(()) => {}
                None => return false,
            }
        }
    }
}

/// Waits out the retry backoff window or returns `false` if the wake channel closes.
async fn wait_for_retry_or_close(receiver: &mut mpsc::Receiver<()>) -> bool {
    wait_for_retry_or_close_with_delay(receiver, measurement_delay(PERSISTENCE_MIN_INTERVAL)).await
}

/// Waits for `delay` before retrying a failed persist, falling back to the next wake signal on timer errors.
async fn wait_for_retry_or_close_with_delay(
    receiver: &mut mpsc::Receiver<()>,
    delay: impl std::future::Future<Output = Result<(), MeasureRuntimeError>>,
) -> bool {
    let delay = delay.fuse();
    futures::pin_mut!(delay);
    let mut wake_observed = false;
    loop {
        let signal = receiver.next().fuse();
        futures::pin_mut!(signal);
        futures::select! {
            result = delay => {
                match result {
                    Ok(()) => return true,
                    Err(error) => {
                        tracing::error!(%error, "failed to schedule measurement persistence retry");
                        if wake_observed {
                            return true;
                        }
                        // A broken browser timer cannot provide bounded autonomous retry. Wait for
                        // a later semantic mutation instead of spinning the JS microtask queue.
                        return receiver.next().await.is_some();
                    }
                }
            }
            signal = signal => match signal {
                Some(()) => wake_observed = true,
                None => return false,
            }
        }
    }
}

/// Performs bounded back-to-back final persistence attempts during worker shutdown.
async fn persist_final_with_retries(state: &MeasureState) {
    // Shutdown retries are deliberately back-to-back: this path must remain
    // bounded and can recover immediate backend races, but must not add another
    // timer dependency while the owning runtime is stopping.
    for attempt in 1..=PERSISTENCE_SHUTDOWN_ATTEMPTS {
        match persist_pending_once(state).await {
            Ok(()) => return,
            Err(error) => {
                tracing::error!(
                    %error,
                    attempt,
                    max_attempts = PERSISTENCE_SHUTDOWN_ATTEMPTS,
                    "failed to persist final measurement snapshot"
                );
            }
        }
    }
}

/// Logs an error if the persistence debounce timer failed to fire.
fn log_persistence_delay_error(result: Result<(), MeasureRuntimeError>) {
    if let Err(error) = result {
        tracing::error!(%error, "failed to debounce measurement persistence");
    }
}

/// Flush dirty ledger state once for the background worker.
async fn persist_pending_once(state: &MeasureState) -> Result<(), MeasureRuntimeError> {
    let ledger_dirty = lock_or_recover(&state.runtime).dirty;
    if ledger_dirty {
        let _turn = state.ledger_turns.acquire().await;
        persist_ledger_with_turn(state, true).await?;
    }
    Ok(())
}

#[cfg_attr(feature = "node", async_trait)]
#[cfg_attr(all(feature = "browser", target_family = "wasm"), async_trait(?Send))]
impl Measure for PeriodicMeasure {
    async fn record(
        &self,
        did: Did,
        authentication: Authentication,
        event: MeasurementEvent,
    ) -> Result<ApplyOutcome, MeasureError> {
        self.record_batch(did, authentication, MeasurementBatch::single(event))
            .await
    }

    async fn record_batch(
        &self,
        did: Did,
        authentication: Authentication,
        batch: MeasurementBatch,
    ) -> Result<ApplyOutcome, MeasureError> {
        let (outcome, persistence_required) = {
            let (mut runtime, now) = self.state.runtime_at_now();
            let persistence_required = maintain_runtime(&mut runtime, now)?;
            let outcome = runtime
                .ledger
                .apply_batch(did, authentication, batch, now, reliability_policy())
                .map(|report| {
                    if let Some(evicted_peer) = report.evicted_peer() {
                        tracing::warn!(
                            ?evicted_peer,
                            replacement_peer = ?did,
                            "measurement ledger evicted its stalest authenticated peer"
                        );
                    }
                    report.outcome()
                });
            let applied = matches!(outcome, Ok(ApplyOutcome::Applied));
            if applied {
                mark_runtime_dirty(&mut runtime);
            }
            (outcome, persistence_required || applied)
        };
        if persistence_required {
            self.wake_persistence();
        }
        outcome
    }

    async fn peer_measurement(&self, did: Did) -> Result<Option<PeerMeasurement>, MeasureError> {
        let (projected, reconciled) = {
            let (mut runtime, now) = self.state.runtime_at_now();
            let reconciled = maintain_runtime(&mut runtime, now)?;
            let projected =
                runtime
                    .ledger
                    .measurement(&did, now, CreditPolicy::amule(), reliability_policy());
            (projected, reconciled)
        };
        if reconciled {
            self.wake_persistence();
        }
        Ok(projected?.map(PeerMeasurement::from_projected))
    }

    async fn peer_measurements(&self) -> Result<Vec<PeerMeasurement>, MeasureError> {
        let (projection, reconciled) = {
            let (mut runtime, now) = self.state.runtime_at_now();
            let reconciled = maintain_runtime(&mut runtime, now)?;
            let projection =
                runtime
                    .ledger
                    .measurements(now, CreditPolicy::amule(), reliability_policy());
            (projection, reconciled)
        };
        if reconciled {
            self.wake_persistence();
        }
        let (measurements, failures) = projection.into_parts();
        for failure in failures {
            tracing::warn!(
                peer = %failure.peer(),
                error = %failure.error(),
                "omitted invalid peer from measurement projection"
            );
        }
        Ok(measurements
            .into_iter()
            .map(PeerMeasurement::from_projected)
            .collect())
    }

    async fn peer_measurements_page(
        &self,
        after: Option<Did>,
        limit: NonZeroUsize,
    ) -> Result<PeerMeasurementPage, MeasureError> {
        let (page, reconciled) = {
            let (mut runtime, now) = self.state.runtime_at_now();
            let reconciled = maintain_runtime(&mut runtime, now)?;
            let page = runtime.ledger.measurements_page(
                after.as_ref(),
                limit,
                now,
                CreditPolicy::amule(),
                reliability_policy(),
            );
            (page, reconciled)
        };
        if reconciled {
            self.wake_persistence();
        }
        let (measurements, failures, next_cursor) = page.into_parts();
        for failure in failures {
            tracing::warn!(
                peer = %failure.peer(),
                error = %failure.error(),
                "omitted invalid peer from bounded measurement projection"
            );
        }
        Ok(PeerMeasurementPage {
            measurements: measurements
                .into_iter()
                .map(PeerMeasurement::from_projected)
                .collect(),
            next_cursor,
        })
    }
}

#[cfg_attr(feature = "node", async_trait)]
#[cfg_attr(all(feature = "browser", target_family = "wasm"), async_trait(?Send))]
impl measure::BehaviourJudgement for PeriodicMeasure {
    async fn quality(&self, did: Did) -> PeerQuality {
        match self.peer_measurement(did).await {
            Ok(Some(measurement)) => measurement.quality,
            Ok(None) => PeerQuality::Unknown,
            Err(error) => {
                tracing::error!(peer = %did, %error, "failed to project peer reliability");
                PeerQuality::Unknown
            }
        }
    }
}

#[cfg(test)]
#[cfg(feature = "node")]
#[allow(clippy::panic)]
mod authentication_tests;
#[cfg(test)]
#[cfg(feature = "node")]
#[allow(clippy::panic)]
mod tests;
#[cfg(test)]
#[cfg(feature = "node")]
#[allow(clippy::panic)]
mod worker_tests;
