//! Wall-clock, monotonic instant, sleep, and read-clock floor helpers.

#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
pub(crate) use std::time::Instant as OsInstant;

pub use rings_identity::utils::time::get_epoch_ms;
pub use rings_identity::utils::time::is_simulated_epoch_ms;
pub use rings_identity::utils::time::Clock;
pub use rings_identity::utils::time::ClockFloor;
pub use rings_identity::utils::time::ManualClock;
pub use rings_identity::utils::time::SharedClock;
pub use rings_identity::utils::time::SystemClock;
pub use rings_identity::utils::time::SYSTEM_CLOCK;
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
pub(crate) use tokio::time::Instant;
#[cfg(all(feature = "wasm", target_family = "wasm"))]
pub(crate) use web_time::Instant;
#[cfg(all(feature = "wasm", target_family = "wasm"))]
pub(crate) use web_time::Instant as OsInstant;

/// Return the current epoch timestamp in milliseconds saturated to `i64::MAX`.
#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) fn get_epoch_ms_i64() -> i64 {
    i64::try_from(get_epoch_ms()).unwrap_or(i64::MAX)
}

/// Sleep for `duration`; a timer the runtime cannot run ends the wait early.
///
/// One-shot timeout users fail closed on an early end. Repeating loops must call
/// [`try_sleep`] and stop explicitly, so a rejected timer cannot become a hot retry loop.
pub(crate) async fn sleep(duration: std::time::Duration) {
    let _ = try_sleep(duration).await;
}

/// Wait for `duration`. Post: `false` iff the runtime could not run the timer.
///
/// Deterministic dummy simulations follow Tokio's paused clock; every other caller waits on
/// the shared [`rings_runtime::sleep`] contract.
pub(crate) async fn try_sleep(duration: std::time::Duration) -> bool {
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    if crate::simulation::epoch_ms_override().is_some() {
        tokio::time::sleep(duration).await;
        return true;
    }
    #[cfg(all(feature = "dummy", not(target_family = "wasm")))]
    if crate::dummy_simulation::epoch_ms_override().is_some() {
        tokio::time::sleep(duration).await;
        return true;
    }
    match rings_runtime::sleep(duration).await {
        Ok(()) => true,
        Err(error) => {
            tracing::error!("failed to wait for timeout: {error}");
            false
        }
    }
}
