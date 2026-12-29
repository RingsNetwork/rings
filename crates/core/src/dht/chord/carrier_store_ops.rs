//! Cancellation-safe in-flight storage operation runner for [`super::carrier_store`].

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::task::Poll;

use futures::channel::oneshot;
use futures::future::poll_fn;
use futures::lock::Mutex as FuturesMutex;

use super::EntryStorage;
use crate::dht::entry::Entry;
use crate::error::Error;
use crate::error::Result;

/// In-flight storage op held inside a lock slot across caller cancellation.
pub(super) type InFlightStorageOp =
    Pin<Box<rings_runtime::maybe_send!(dyn Future<Output = ()> + 'static)>>;

/// Poll `op_fut` inside `writes` so that if the caller is cancelled while `op_fut` is pending,
/// `op_fut` remains stored in `writes` for the next lock holder to await to completion.
pub(super) async fn run_in_flight_storage_op(
    writes: &mut Option<InFlightStorageOp>,
    op_fut: InFlightStorageOp,
) {
    *writes = Some(op_fut);
    poll_in_flight_slot(writes).await;
}

/// Poll an already-stored in-flight op in place, clearing `writes` only once it completes so
/// repeated cancellations never drop the underlying future.
pub(super) async fn poll_in_flight_slot(writes: &mut Option<InFlightStorageOp>) {
    poll_fn(|cx| match writes.as_mut() {
        Some(fut) => {
            let poll = fut.as_mut().poll(cx);
            if poll.is_ready() {
                *writes = None;
            }
            poll
        }
        None => Poll::Ready(()),
    })
    .await;
}

/// Drain any caller-cancelled op sitting in `slot` in place (preserving it across re-cancellation).
pub(super) async fn drain_in_flight_op(slot: &FuturesMutex<Option<InFlightStorageOp>>) {
    let mut writes = slot.lock().await;
    poll_in_flight_slot(&mut writes).await;
}

/// Drop guard that records completion of a detached element-side write (`write_rev` +1,
/// `pending_ops` -1) even if the op errors or finishes after caller cancellation.
struct ElementOpFinishGuard {
    /// Monotonic storage write revision shared with `RemovalIndexInner`.
    write_rev: Arc<AtomicU64>,
    /// Count of detached element-side ops currently running in the background.
    pending_ops: Arc<AtomicUsize>,
}

impl Drop for ElementOpFinishGuard {
    fn drop(&mut self) {
        self.write_rev.fetch_add(1, Ordering::Release);
        self.pending_ops.fetch_sub(1, Ordering::Release);
    }
}

/// Run one element-side put or remove detached from caller cancellation (when an executor is
/// current) so `write_rev` advances on completion without blocking subsequent writes on a parked
/// cancelled operation.
pub(super) async fn run_element_storage_op(
    write_rev: &Arc<AtomicU64>,
    pending_ops: &Arc<AtomicUsize>,
    elements: &Arc<EntryStorage>,
    key: &str,
    value: Option<Entry>,
) -> Result<()> {
    let elements_cloned = Arc::clone(elements);
    let key_owned = key.to_owned();
    pending_ops.fetch_add(1, Ordering::AcqRel);
    let guard = ElementOpFinishGuard {
        write_rev: Arc::clone(write_rev),
        pending_ops: Arc::clone(pending_ops),
    };
    let (tx, rx) = oneshot::channel();
    let op_fut = async move {
        let _guard = guard;
        let res = match value {
            Some(entry) => elements_cloned.put(&key_owned, &entry).await,
            None => elements_cloned.remove(&key_owned).await,
        };
        let _ = tx.send(res);
    };
    match rings_runtime::spawn_detached(op_fut) {
        Ok(()) => match rx.await {
            Ok(res) => Ok(res?),
            Err(_) => Err(Error::InvalidMessage(
                "detached element storage task terminated before reporting outcome".to_string(),
            )),
        },
        Err(unscheduled) => {
            unscheduled.into_inner().await;
            match rx.await {
                Ok(res) => Ok(res?),
                Err(_) => Err(Error::InvalidMessage(
                    "inline element storage task did not report outcome".to_string(),
                )),
            }
        }
    }
}
