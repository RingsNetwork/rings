//! Low-level stoppable DHT storage fetch helpers over [`rings_core::swarm::Swarm`].
//!
//! Kept outside [`crate::processor`] so extension and directory layers can perform bounded swarm
//! storage lookups without introducing a reverse dependency on `processor`.

use std::time::Duration;

use futures::future::Either;
use rings_core::dht::Did;
use rings_core::lifecycle::StopToken;
use rings_core::swarm::Swarm;

use crate::error::Error;
use crate::error::Result;
use crate::prelude::entry;
use crate::prelude::ChordStorageInterface;
use crate::prelude::ChordStorageInterfaceCacheChecker;

/// The pause between two reads of the fetch cache while a DHT fetch waits for its reply.
const DHT_LOOKUP_CACHE_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// The number of fetch-cache reads a DHT fetch makes before it gives up on a reply.
const DHT_LOOKUP_CACHE_POLL_ATTEMPTS: u32 = 40;

/// Whether the fetch-cache read numbered `attempt` (from 0) is a DHT fetch's last one.
const fn is_final_lookup_poll(attempt: u32) -> bool {
    attempt.saturating_add(1) >= DHT_LOOKUP_CACHE_POLL_ATTEMPTS
}

/// The node error of a DHT operation run under a registration stop: a rerouting wait ended by
/// the stop is the registration's cooperative stop, anything else an entry error.
pub(crate) fn stoppable_storage_error(error: rings_core::error::Error) -> Error {
    match error {
        rings_core::error::Error::ReroutingStopped => Error::RegistrationStopped,
        error => Error::EntryError(error),
    }
}

/// Sleep for `interval` unless `stop` fires first, returning `false` when cancelled.
async fn poll_sleep_unless_stopped(interval: Duration, stop: &StopToken) -> Result<bool> {
    let stopped = std::pin::pin!(stop.stopped());
    let elapsed = std::pin::pin!(rings_runtime::sleep(interval));
    match futures::future::select(stopped, elapsed).await {
        Either::Left(_) => Ok(false),
        Either::Right((result, _)) => {
            result?;
            Ok(true)
        }
    }
}

/// Fetch `entry_key` on `swarm` and read the local cache once answered, stopping early on `stop`
/// and falling back to the cached carrier if the network fetch fails.
pub(crate) async fn fetch_storage_entry_from_swarm_with_stop(
    swarm: &Swarm,
    entry_key: Did,
    stop: &StopToken,
) -> Result<Option<entry::Entry>> {
    if stop.should_stop() {
        return Err(Error::RegistrationStopped);
    }
    let mark = swarm.storage_fetch_mark();
    match swarm
        .scoped_storage(stop.clone())
        .storage_fetch(entry_key)
        .await
        .map_err(stoppable_storage_error)
    {
        Ok(()) => {}
        // A stop is the caller's cooperative stop, not a failed read.
        Err(Error::RegistrationStopped) => return Err(Error::RegistrationStopped),
        Err(error) => {
            let cached = swarm.storage_check_cache(entry_key).await;
            if cached.is_some() {
                tracing::debug!(%entry_key, %error, "storage fetch failed; answering from the cache");
            }
            return cached.map(Some).ok_or(error);
        }
    }
    for attempt in 0..DHT_LOOKUP_CACHE_POLL_ATTEMPTS {
        if stop.should_stop() {
            return Err(Error::RegistrationStopped);
        }
        let answered = swarm
            .storage_fetch_answered_since(entry_key, mark)
            .map_err(Error::EntryError)?;
        if answered || is_final_lookup_poll(attempt) {
            break;
        }
        if !poll_sleep_unless_stopped(DHT_LOOKUP_CACHE_POLL_INTERVAL, stop).await? {
            return Err(Error::RegistrationStopped);
        }
    }
    Ok(swarm.storage_check_cache(entry_key).await)
}
