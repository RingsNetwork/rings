//! Cancellation-safe in-flight storage operation runner for [`super::carrier_store`].

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::task::Poll;

use futures::future::poll_fn;
use futures::lock::Mutex as FuturesMutex;

use super::EntryStorage;
use crate::dht::entry::Entry;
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

/// Drain any caller-cancelled op sitting in `slot` to completion.
pub(super) async fn drain_in_flight_op(slot: &FuturesMutex<Option<InFlightStorageOp>>) {
    if let Some(in_flight) = slot.lock().await.take() {
        in_flight.await;
    }
}

/// Run one element-side put or remove inside `slot`, advancing `write_rev` on completion even
/// after post-rename errors or caller cancellation.
pub(super) async fn run_element_storage_op(
    slot: &FuturesMutex<Option<InFlightStorageOp>>,
    write_rev: &Arc<AtomicU64>,
    elements: &Arc<EntryStorage>,
    key: &str,
    value: Option<Entry>,
) -> Result<()> {
    let mut writes = slot.lock().await;
    if let Some(in_flight) = writes.take() {
        in_flight.await;
    }
    let elements_cloned = Arc::clone(elements);
    let rev = Arc::clone(write_rev);
    let key_owned = key.to_owned();
    let outcome = Arc::new(Mutex::new(None::<rings_storage::Result<()>>));
    let outcome_out = Arc::clone(&outcome);
    let op_fut: InFlightStorageOp = Box::pin(async move {
        let res = match value {
            Some(entry) => elements_cloned.put(&key_owned, &entry).await,
            None => elements_cloned.remove(&key_owned).await,
        };
        rev.fetch_add(1, Ordering::Release);
        let _ = outcome_out
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(res);
    });
    run_in_flight_storage_op(&mut writes, op_fut).await;
    let res = outcome
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .unwrap_or(Ok(()));
    Ok(res?)
}
