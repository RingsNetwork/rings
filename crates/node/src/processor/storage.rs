//! Replicated DHT entry reads, writes, and tombstones on [`Node`].

use std::time::Duration;

use bytes::Bytes;
use rings_core::dht::Did;
use rings_core::lifecycle::StopToken;
use rings_core::swarm::storage_api::StoreQuorum;
use rings_core::swarm::storage_api::StoreReceipt;

use super::sleep_unless_stopped;
use super::Node;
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

impl Node {
    /// Fetches `entry_key` from the DHT and returns the updated cache view without a caller stop token.
    pub(crate) async fn fetch_storage_entry(&self, entry_key: Did) -> Result<Option<entry::Entry>> {
        let stop = StopToken::never();
        self.fetch_storage_entry_with_stop(entry_key, &stop).await
    }

    /// Fetch `entry_key` and read the cache once the fetch is answered, stopping early on
    /// `stop`; the cache holds the join of every reply observed (#864), with this node's own
    /// writes applied (#982).
    ///
    /// A reply is recognised by the fetch's reply marker
    /// ([`Swarm::storage_fetch_answered_since`](rings_core::swarm::Swarm::storage_fetch_answered_since)
    /// the mark read before the fetch), not by the cache holding a value: the cache may hold a
    /// value from before this fetch, and a cached value is projected at the clock of each read, so
    /// it changes with no reply when an element crosses its horizon.
    ///
    /// A failed fetch is the empty read ([`Self::answer_failed_fetch`]). This serves the
    /// directory lookups and the registration publisher alike: a publisher whose fetch fails
    /// chooses what to tombstone from its cached observation instead of abandoning the attempt,
    /// and its own replaced values are still caught by its record of what it published.
    ///
    /// Post: the cache read after the reply, or, if none arrives within the fetch-poll budget,
    /// the cache read at its end.
    pub(crate) async fn fetch_storage_entry_with_stop(
        &self,
        entry_key: Did,
        stop: &StopToken,
    ) -> Result<Option<entry::Entry>> {
        if stop.should_stop() {
            return Err(Error::RegistrationStopped);
        }
        let mark = self.swarm.storage_fetch_mark();
        match self
            .swarm
            .scoped_storage(stop.clone())
            .storage_fetch(entry_key)
            .await
            .map_err(stoppable_storage_error)
        {
            Ok(()) => {}
            // A stop is the caller's cooperative stop, not a failed read.
            Err(Error::RegistrationStopped) => return Err(Error::RegistrationStopped),
            Err(error) => return self.answer_failed_fetch(entry_key, error).await,
        }
        for attempt in 0..DHT_LOOKUP_CACHE_POLL_ATTEMPTS {
            if stop.should_stop() {
                return Err(Error::RegistrationStopped);
            }
            let answered = self
                .swarm
                .storage_fetch_answered_since(entry_key, mark)
                .map_err(Error::EntryError)?;
            if answered || is_final_lookup_poll(attempt) {
                break;
            }
            if !sleep_unless_stopped(DHT_LOOKUP_CACHE_POLL_INTERVAL, stop, &StopToken::never())
                .await?
            {
                return Err(Error::RegistrationStopped);
            }
        }
        Ok(self.storage_check_cache(entry_key).await)
    }

    /// Answer a fetch of `entry_key` that failed with `error` as the empty read,
    /// `cache ⊔ ∅ = cache`: from the live cached carrier, and with `error` only when there is none.
    async fn answer_failed_fetch(
        &self,
        entry_key: Did,
        error: Error,
    ) -> Result<Option<entry::Entry>> {
        let cached = self.storage_check_cache(entry_key).await;
        if cached.is_some() {
            tracing::debug!(%entry_key, %error, "storage fetch failed; answering from the cache");
        }
        cached.map(Some).ok_or(error)
    }

    /// Check the local DHT fetch cache for `entry_key`.
    pub async fn storage_check_cache(&self, entry_key: Did) -> Option<entry::Entry> {
        self.swarm.storage_check_cache(entry_key).await
    }

    /// Fetch an entry from DHT storage.
    ///
    /// # Rerouting
    ///
    /// Every DHT operation of this node (fetch, store, append, tombstone, and the registry lookups
    /// and writes built on them) is rerouted as core's [`ChordStorageInterface`] documents (#859):
    /// refusals before acceptance are retried on events within a budget, and no placement is
    /// applied twice. A caller that must bound the wait drops the operation.
    pub async fn storage_fetch(&self, entry_key: Did) -> Result<()> {
        self.swarm
            .storage_fetch(entry_key)
            .await
            .map_err(Error::EntryError)
    }

    /// Store an entry on DHT storage, replacing its payloads.
    ///
    /// Each stored payload expires by the element lifetime rule of [`ChordStorageInterface`]
    /// unless it is written again. Its visibility is that interface's: once this returns `Ok`,
    /// this node reads the entry (read-your-writes, #982); another node reads it once an owner
    /// its lookup reaches holds it.
    ///
    /// Rerouted as [`Self::storage_fetch`] documents.
    pub async fn storage_store(&self, entry: entry::Entry) -> Result<()> {
        self.swarm
            .storage_store(entry)
            .await
            .map_err(Error::EntryError)
    }

    /// Append data to an entry on DHT storage.
    ///
    /// The appended element expires by the element lifetime rule of [`ChordStorageInterface`],
    /// even while other writes keep the topic alive, unless it is appended again.
    ///
    /// Rerouted as [`Self::storage_fetch`] documents.
    pub async fn storage_append_data(&self, topic: &str, data: Bytes) -> Result<()> {
        self.swarm
            .storage_append_data(topic, data)
            .await
            .map_err(Error::EntryError)
    }

    /// Append the elements `data` to the data topic `topic` as one delta, requesting the
    /// retention bound `now + lifetime_ms`, whose owners report it (core's
    /// [`storage_extend_reported`](rings_core::swarm::storage_api::ScopedStorage::storage_extend_reported)):
    /// the receipt resolves once their reports decide `quorum`.
    ///
    /// Rerouted as [`Self::storage_fetch`] documents, its rerouting waits ending at `stop`.
    pub async fn storage_extend_reported(
        &self,
        topic: &str,
        data: Vec<Bytes>,
        lifetime_ms: u64,
        quorum: StoreQuorum,
        stop: &StopToken,
    ) -> Result<StoreReceipt> {
        self.swarm
            .scoped_storage(stop.clone())
            .storage_extend_reported(topic, data, lifetime_ms, quorum)
            .await
            .map_err(Error::EntryError)
    }

    /// Append `text` to the data topic `topic` as one UTF-8 element: the encoding
    /// [`Self::fetch_text_elements`] decodes.
    pub(crate) async fn append_text_element(&self, topic: &str, text: String) -> Result<()> {
        self.storage_append_data(topic, Bytes::from(text)).await
    }

    /// The elements of the data topic `topic` past the first `skip`, decoded as UTF-8 text; an
    /// element that is not UTF-8 is omitted, and a topic not found has no elements.
    ///
    /// Law (read-your-writes, #982): on one node, `append_text_element(t, x)` returning `Ok`
    /// then `fetch_text_elements(t, 0)` contains `x` while the element is live and `t` cached.
    pub(crate) async fn fetch_text_elements(
        &self,
        topic: &str,
        skip: usize,
    ) -> Result<Vec<String>> {
        let Some(entry) = self
            .fetch_storage_entry(entry::Entry::gen_did(topic)?)
            .await?
        else {
            return Ok(vec![]);
        };
        Ok(entry
            .data
            .iter()
            .skip(skip)
            .filter_map(|element| String::from_utf8(element.to_vec()).ok())
            .collect())
    }

    /// Tombstone observed data in an entry on DHT storage.
    ///
    /// The removal covers every dot of `data` the storage owner holds, including earlier dots
    /// forgotten under a later one, and is collected once every add it covers has expired.
    ///
    /// Rerouted as [`Self::storage_fetch`] documents.
    pub async fn storage_tombstone_data(&self, topic: &str, data: Bytes) -> Result<()> {
        self.swarm
            .storage_tombstone_data(topic, data)
            .await
            .map_err(Error::EntryError)
    }
}
