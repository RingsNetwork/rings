#![deny(missing_docs)]

//! Bounded, epoch-correlated delta-request authorization and snapshot helpers for
//! `AffineStorage` element-level delta sync (#1467).

use std::collections::BTreeMap;
use std::collections::VecDeque;

use super::PeerRing;
use super::PeerTransitionGuard;
use crate::dht::chord::storage::StorageKey;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryDeltaSummary;
use crate::dht::entry::EntryKind;
use crate::dht::reconcile::DeltaSummaries;
use crate::dht::reconcile::MAX_DELTA_SUMMARIES_PER_REQUEST;
use crate::dht::storage::StorageTargetSnapshot;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;

/// Maximum `(peer, placement_key)` reverse-delta authorizations retained simultaneously.
const MAX_DELTA_REVERSE_AUTH: usize = 512;
/// Lifetime (60 s) of one reverse-delta authorization after an admitted `ReconcileDeltaRequest`.
const DELTA_REVERSE_AUTH_TTL_MS: u128 = 60_000;

/// Single authorized `(peer, placement_key)` reverse-delta slot bound to `owner_epoch`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DeltaReverseAuthEntry {
    /// Topology epoch of `peer` when the `ReconcileDeltaRequest` was admitted.
    owner_epoch: u64,
    /// Monotonic clock reading (ms) when the authorization was recorded.
    recorded_at_ms: u128,
}

/// Bounded FIFO table correlating inbound [`EntrySync::DeltaReverseOffer`]s strictly with
/// summarized keys actually sent in admitted [`EntrySyncReport::ReconcileDeltaRequest`]s (#1467).
#[derive(Debug, Default)]
pub(super) struct DeltaReverseAuth {
    /// Active `(peer, key) -> (owner_epoch, recorded_at_ms)` authorizations.
    entries: BTreeMap<(Did, Did), DeltaReverseAuthEntry>,
    /// FIFO insertion order for bounded eviction when capacity is reached.
    order: VecDeque<(Did, Did)>,
}

impl DeltaReverseAuth {
    /// Evict expired entries lazily at `now_ms`.
    fn prune_expired(&mut self, now_ms: u128) {
        self.entries.retain(|_, entry| {
            now_ms >= entry.recorded_at_ms
                && now_ms.saturating_sub(entry.recorded_at_ms) < DELTA_REVERSE_AUTH_TTL_MS
        });
        self.order.retain(|k| self.entries.contains_key(k));
    }

    /// Authorize `(peer, key)` at `owner_epoch` for up to [`DELTA_REVERSE_AUTH_TTL_MS`].
    fn authorize(&mut self, peer: Did, keys: &[Did], owner_epoch: u64, now_ms: u128) {
        self.prune_expired(now_ms);
        for &key in keys {
            let slot = (peer, key);
            let existed = self
                .entries
                .insert(slot, DeltaReverseAuthEntry {
                    owner_epoch,
                    recorded_at_ms: now_ms,
                })
                .is_some();
            if !existed {
                if self.entries.len() > MAX_DELTA_REVERSE_AUTH {
                    while let Some(oldest) = self.order.pop_front() {
                        if self.entries.remove(&oldest).is_some()
                            && self.entries.len() <= MAX_DELTA_REVERSE_AUTH
                        {
                            break;
                        }
                    }
                }
                self.order.push_back(slot);
            }
        }
    }

    /// Return whether `(peer, key)` has an unexpired authorization matching `owner_epoch`.
    fn is_authorized(&mut self, peer: Did, key: Did, owner_epoch: u64, now_ms: u128) -> bool {
        self.prune_expired(now_ms);
        self.entries
            .get(&(peer, key))
            .is_some_and(|entry| entry.owner_epoch == owner_epoch)
    }
}

impl PeerRing {
    /// Build bounded, clock-fenced [`DeltaSummaries`] for up to [`MAX_DELTA_SUMMARIES_PER_REQUEST`]
    /// locally held `EntryKind::Data` placements in `keys` (#1467).
    pub(crate) async fn delta_summaries_for_keys(
        &self,
        keys: &[Did],
        now_ms: u128,
    ) -> Result<DeltaSummaries> {
        if keys.is_empty() {
            return Ok(DeltaSummaries::default());
        }
        let read_now_ms = self.read_epoch_ms_for(now_ms);
        let mut sorted_keys: Vec<Did> = keys.to_vec();
        sorted_keys.sort_unstable();
        sorted_keys.dedup();
        let mut out: Vec<EntryDeltaSummary> = Vec::new();
        for key in sorted_keys {
            if out.len() >= MAX_DELTA_SUMMARIES_PER_REQUEST {
                break;
            }
            if let Some(entry) = self
                .live_storage_entry(StorageKey::new(EntryKind::Data, key), read_now_ms)
                .await?
            {
                if let Some(summary) = entry.delta_summary(key)? {
                    out.push(summary);
                }
            }
        }
        Ok(DeltaSummaries::try_from_sorted(out).unwrap_or_default())
    }

    /// Record that an outbound [`EntrySyncReport::ReconcileDeltaRequest`] carrying summaries for
    /// `keys` was admitted to `peer` at `owner_epoch`, authorizing matching reverse delta offers.
    pub(crate) fn authorize_delta_reverse_keys(
        &self,
        peer: Did,
        keys: &[Did],
        owner_epoch: u64,
        now_ms: u128,
    ) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        if self.active_peer_topology_epoch(peer)? != Some(owner_epoch) {
            return Ok(());
        }
        let mono_ms = self.read_epoch_ms_for(now_ms);
        self.delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .authorize(peer, keys, owner_epoch, mono_ms);
        Ok(())
    }

    /// Snapshot only the authorized, clock-fenced `EntryKind::Data` placements for answering an
    /// inbound [`EntrySync::DeltaReverseOffer`](crate::message::types::EntrySync::DeltaReverseOffer)
    /// from connected `peer` (#1467).
    ///
    /// Security & scaling invariants:
    /// - Correlates each requested key against [`DeltaReverseAuth`] populated strictly by admitted
    ///   `ReconcileDeltaRequest`s for `peer` at its current topology epoch, rejecting unsolicited
    ///   offers and ordinary full-entry pulls without allocating epochs, augmenting topology, or
    ///   reading storage.
    /// - Fences storage reads through [`Self::read_epoch_ms_for`] against wall-clock rollback.
    /// - Reads only the authorized `<= 32` requested placement keys instead of scanning the store.
    pub(crate) async fn snapshot_for_delta_reverse_offer(
        &self,
        peer: Did,
        requested_keys: &[Did],
        redundancy: u16,
        pre_connection_guard: &PeerTransitionGuard,
        now_ms: u128,
    ) -> Result<Option<(BTreeMap<Did, Entry>, StorageTargetSnapshot, u64)>> {
        if peer == self.did
            || redundancy <= 1
            || requested_keys.is_empty()
            || pre_connection_guard.is_invalidated()
        {
            return Ok(None);
        }
        let Some(owner_epoch) = self.active_peer_topology_epoch(peer)? else {
            return Ok(None);
        };
        let read_now_ms = self.read_epoch_ms_for(now_ms);
        let authorized_keys: Vec<Did> = {
            let mut auth = self
                .delta_reverse_auth
                .lock()
                .map_err(|_| Error::LockPoisoned)?;
            requested_keys
                .iter()
                .copied()
                .filter(|&key| auth.is_authorized(peer, key, owner_epoch, read_now_ms))
                .collect()
        };
        if authorized_keys.is_empty() || pre_connection_guard.is_invalidated() {
            return Ok(None);
        }
        let mut by_placement = BTreeMap::new();
        for key in authorized_keys {
            if pre_connection_guard.is_invalidated() {
                return Ok(None);
            }
            if let Some(entry) = self
                .live_storage_entry(StorageKey::new(EntryKind::Data, key), read_now_ms)
                .await?
            {
                if entry.is_syncable_data_carrier() {
                    by_placement.insert(key, entry);
                }
            }
        }
        if by_placement.is_empty() || pre_connection_guard.is_invalidated() {
            return Ok(None);
        }
        let snapshot = self.storage_target_snapshot()?;
        let effective = if !snapshot.knows_vnode_owner(peer) {
            snapshot.with_vnode_peer(peer)
        } else {
            snapshot
        };
        Ok(Some((by_placement, effective, owner_epoch)))
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use bytes::Bytes;

    use super::*;
    use crate::delegation::DelegateeKey;
    use crate::dht::entry::EntryOperation;
    use crate::ecc::SecretKey;
    use crate::message::MessageSigner;

    const TEST_NET: u32 = 1;
    const BASE_MS: u128 = 1_700_000_000_000;

    fn signed_data_entry(topic: &str, payload: &[u8], now_ms: u128) -> Result<Entry> {
        let seckey = SecretKey::random();
        let actor: Did = seckey.address().into();
        let delegatee = DelegateeKey::new_with_seckey_at(&seckey, u64::MAX / 2, 0)?;
        let raw = Entry::new(
            Entry::gen_did(topic)?,
            vec![Bytes::copy_from_slice(payload)],
            EntryKind::Data,
        );
        let op = EntryOperation::Extend(raw)
            .stamped(now_ms, actor)?
            .with_author_proofs(actor, MessageSigner::new(&delegatee, TEST_NET), now_ms)?;
        match op {
            EntryOperation::Extend(entry) => Ok(entry),
            _ => unreachable!("extend stays extend"),
        }
    }

    #[tokio::test]
    async fn test_snapshot_for_delta_reverse_offer_requires_admitted_delta_request_and_fences_clock(
    ) -> Result<()> {
        let local_did = Did::from(0x10_u32);
        let peer_did = Did::from(0x20_u32);
        let ring = std::sync::Arc::new(PeerRing::new_with_storage(
            local_did,
            3,
            Box::new(crate::storage::MemStorage::new()),
        ));
        let entry = signed_data_entry("delta-reverse-auth", b"live-item", BASE_MS)?;
        let key = entry.did;
        let expires_at_ms = entry.expires_at_ms.expect("stamped entry has expiry");
        let admitted = entry.validate_admissible_at(BASE_MS, TEST_NET)?;
        ring.join_admitted_storage_entry(
            BASE_MS,
            key,
            admitted,
            crate::fair_admission::Principal::Local,
        )
        .await?;

        // 1. Unsolicited offer from unknown peer must be rejected with zero epoch allocation.
        let guard = ring.watch_peer_transitions(peer_did)?;
        assert!(ring
            .snapshot_for_delta_reverse_offer(peer_did, &[key], 3, &guard, BASE_MS + 1_000)
            .await?
            .is_none());
        assert_eq!(ring.active_peer_topology_epoch(peer_did)?, None);

        // 2. An ordinary full-entry divergent pull cooldown must NOT authorize a reverse offer.
        let owner_epoch = ring.peer_topology_epoch(peer_did)?;
        let sample = ring.cooldown_clock_reading(BASE_MS + 1_000);
        ring.reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .record_divergent_pulls(peer_did, &[key], sample, owner_epoch, None);
        let guard_ordinary = ring.watch_peer_transitions(peer_did)?;
        assert!(
            ring.snapshot_for_delta_reverse_offer(
                peer_did,
                &[key],
                3,
                &guard_ordinary,
                BASE_MS + 1_500,
            )
            .await?
            .is_none()
        );

        // 3. Authorizing an admitted `ReconcileDeltaRequest` for `(peer_did, key)` permits only
        //    that exact key.
        ring.authorize_delta_reverse_keys(peer_did, &[key], owner_epoch, BASE_MS + 1_500)?;
        let guard2 = ring.watch_peer_transitions(peer_did)?;
        let snap = ring
            .snapshot_for_delta_reverse_offer(
                peer_did,
                &[key, Did::from(0x99_u32)],
                3,
                &guard2,
                BASE_MS + 2_000,
            )
            .await?
            .expect("authorized delta key must return live snapshot");
        assert_eq!(snap.0.len(), 1);
        assert!(snap.0.contains_key(&key));
        assert_eq!(snap.2, owner_epoch);

        // 4. Advance monotonic read floor past expiry, then simulate wall-clock rollback:
        //    the clock-fenced snapshot must treat the entry as expired and return None.
        let _ = ring.read_epoch_ms_for(expires_at_ms + 1_000);
        let guard3 = ring.watch_peer_transitions(peer_did)?;
        assert!(ring
            .snapshot_for_delta_reverse_offer(peer_did, &[key], 3, &guard3, BASE_MS + 2_000)
            .await?
            .is_none());
        Ok(())
    }
}
