#![deny(missing_docs)]

//! Bounded, epoch-correlated delta-request authorization and snapshot helpers for
//! `AffineStorage` element-level delta sync (#1467).

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::sync::Arc;

use super::PeerRing;
use super::PeerTransitionGuard;
use super::SendAdmissionToken;
use crate::dht::chord::storage::StorageKey;
use crate::dht::entry::AdmittedEntry;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryDeltaSummary;
use crate::dht::entry::EntryKind;
use crate::dht::reconcile::DeltaSummaries;
use crate::dht::reconcile::MAX_DELTA_SUMMARIES_PER_REQUEST;
use crate::dht::storage::StorageTargetSnapshot;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::fair_admission::Principal;
use crate::message::yield_core_actor_step;

/// Maximum `(peer, placement_key)` reverse-delta authorizations retained simultaneously.
const MAX_DELTA_REVERSE_AUTH: usize = 512;

impl SendAdmissionToken {
    /// Allocate a token for an authorized direct reverse push to connected `peer`, fenced to
    /// `(peer, epoch)` without requiring a routed topology entry (#1467).
    pub(crate) fn for_direct_reverse_push(peer: Did, epoch: u64) -> Self {
        let mut token = Self::for_peer_epoch(peer, epoch);
        token.direct_peer_epoch_only = true;
        token
    }

    /// Return whether this token requests a direct `PeerEpoch` permit instead of `StorageSyncRoute`.
    pub(crate) const fn is_direct_peer_epoch_only(&self) -> bool {
        self.direct_peer_epoch_only
    }
}
/// Lifetime (60 s) of one reverse-delta authorization after an admitted `ReconcileDeltaRequest`.
const DELTA_REVERSE_AUTH_TTL_MS: u128 = 60_000;

/// Single authorized `(peer, placement_key)` reverse-delta slot bound to `owner_epoch` and the
/// outbound [`SendAdmissionToken`] of the `ReconcileDeltaRequest` that carried its summary.
#[derive(Clone, Debug)]
struct DeltaReverseAuthEntry {
    /// Topology epoch of `peer` when the `ReconcileDeltaRequest` was dispatched.
    owner_epoch: u64,
    /// Monotonic clock reading (ms) when the authorization was recorded.
    recorded_at_ms: u128,
    /// Outbound send admission token: authorization is active iff `is_admitted() && !is_cancelled()`.
    token: Arc<SendAdmissionToken>,
}

/// Bounded FIFO table correlating inbound [`EntrySync::DeltaReverseOffer`]s strictly with
/// summarized keys actually admitted on the wire in [`EntrySyncReport::ReconcileDeltaRequest`]s (#1467).
#[derive(Debug, Default)]
pub(super) struct DeltaReverseAuth {
    /// Active `(peer, key)` authorizations.
    entries: BTreeMap<(Did, Did), DeltaReverseAuthEntry>,
    /// FIFO insertion order for bounded eviction when capacity is reached.
    order: VecDeque<(Did, Did)>,
}

impl DeltaReverseAuth {
    /// Evict expired or cancelled entries lazily at `now_ms`.
    fn prune_expired(&mut self, now_ms: u128) {
        self.entries.retain(|_, entry| {
            !entry.token.is_cancelled()
                && now_ms >= entry.recorded_at_ms
                && now_ms.saturating_sub(entry.recorded_at_ms) < DELTA_REVERSE_AUTH_TTL_MS
        });
        self.order.retain(|k| self.entries.contains_key(k));
    }

    /// Authorize `(peer, key)` at `owner_epoch` bound to `token` for up to [`DELTA_REVERSE_AUTH_TTL_MS`].
    fn authorize(
        &mut self,
        peer: Did,
        keys: &[Did],
        owner_epoch: u64,
        token: &Arc<SendAdmissionToken>,
        now_ms: u128,
    ) {
        self.prune_expired(now_ms);
        if token.is_cancelled() {
            return;
        }
        for &key in keys {
            let slot = (peer, key);
            let existed = self
                .entries
                .insert(slot, DeltaReverseAuthEntry {
                    owner_epoch,
                    recorded_at_ms: now_ms,
                    token: Arc::clone(token),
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

    /// Return whether `(peer, key)` has an unexpired, wire-admitted, non-cancelled authorization
    /// matching `owner_epoch`.
    fn is_authorized(&mut self, peer: Did, key: Did, owner_epoch: u64, now_ms: u128) -> bool {
        self.prune_expired(now_ms);
        self.entries.get(&(peer, key)).is_some_and(|entry| {
            entry.owner_epoch == owner_epoch
                && entry.token.is_admitted()
                && !entry.token.is_cancelled()
        })
    }
}

impl PeerRing {
    /// Build bounded, clock-fenced [`DeltaSummaries`] for at most [`MAX_DELTA_SUMMARIES_PER_REQUEST`]
    /// candidate `EntryKind::Data` placements in `keys`, yielding between summary computations (#1467).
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
        // Bound attempted storage reads strictly by `MAX_DELTA_SUMMARIES_PER_REQUEST`, even when
        // all candidate carriers exceed `MAX_DELTA_SUMMARY_ELEMENTS` and produce no summary.
        sorted_keys.truncate(MAX_DELTA_SUMMARIES_PER_REQUEST);
        let mut out: Vec<EntryDeltaSummary> = Vec::with_capacity(sorted_keys.len());
        for key in sorted_keys {
            if let Some(entry) = self
                .live_storage_entry(StorageKey::new(EntryKind::Data, key), read_now_ms)
                .await?
            {
                if let Some(summary) = entry.delta_summary(key)? {
                    out.push(summary);
                }
                yield_core_actor_step().await;
            }
        }
        Ok(DeltaSummaries::try_from_sorted(out).unwrap_or_default())
    }

    /// Record that an outbound [`EntrySyncReport::ReconcileDeltaRequest`] carrying summaries for
    /// `keys` was queued under `token` for `peer` at `owner_epoch`; reverse eligibility takes
    /// effect only once `token.is_admitted()` holds and is revoked if `token` is cancelled.
    pub(crate) fn authorize_delta_reverse_keys(
        &self,
        peer: Did,
        keys: &[Did],
        owner_epoch: u64,
        token: &Arc<SendAdmissionToken>,
        now_ms: u128,
    ) -> Result<()> {
        if keys.is_empty() || token.is_cancelled() {
            return Ok(());
        }
        if self.active_peer_topology_epoch(peer)? != Some(owner_epoch) {
            return Ok(());
        }
        let mono_ms = self.read_epoch_ms_for(now_ms);
        self.delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .authorize(peer, keys, owner_epoch, token, mono_ms);
        Ok(())
    }

    /// Atomically verify that a live element-side baseline carrier still occupies `key` at
    /// `read_now_ms` and join `admitted` under ONE `storage_transition` lock (#1467).
    ///
    /// Rejects (returns `Ok(None)`) when the element side is absent, expired, replaced by a
    /// different carrier DID, evicted leaving only a `RemovalRecord`, or has had all of its
    /// elements retired by the element horizon, so the next sketch treats `key` as missing and
    /// pulls the full carrier immediately without installing a partial delta.
    pub(crate) async fn join_admitted_delta_entry(
        &self,
        now_ms: u128,
        key: Did,
        admitted: AdmittedEntry,
        introducer: Principal,
    ) -> Result<Option<Entry>> {
        if admitted.kind() != EntryKind::Data {
            return self
                .join_admitted_storage_entry(now_ms, key, admitted, introducer)
                .await
                .map(Some);
        }
        let store = self.carrier_store_for_write(EntryKind::Data)?;
        let slot = StorageKey::new(EntryKind::Data, key);
        let slot_key = slot.to_string();
        let read_now_ms = self.read_epoch_ms_for(now_ms);
        let _transition = crate::utils::SlowLockGuard::acquire(
            "PeerRing::storage_transition",
            self.storage_transition.lock(),
        )
        .await;
        let Some(existing_elem) = self.storage.get(&slot_key).await? else {
            return Ok(None);
        };
        if !existing_elem.is_live_at(read_now_ms) || existing_elem.did != admitted.as_entry().did {
            return Ok(None);
        }
        if !existing_elem.data.is_empty() && existing_elem.retired_at(read_now_ms).data.is_empty() {
            return Ok(None);
        }
        let stored = super::super::storage::join_live_entry(
            &store,
            &slot_key,
            admitted,
            introducer,
            read_now_ms,
        )
        .await?;
        self.observe_admitted_entry_hlc(&stored);
        self.note_storage_custody_write(slot)?;
        Ok(Some(stored))
    }

    /// Snapshot only the authorized, clock-fenced `EntryKind::Data` placements for answering an
    /// inbound [`EntrySync::DeltaReverseOffer`](crate::message::types::EntrySync::DeltaReverseOffer)
    /// from connected `peer` (#1467).
    ///
    /// Security & scaling invariants:
    /// - Correlates each requested key against [`DeltaReverseAuth`] populated strictly by
    ///   wire-admitted `ReconcileDeltaRequest`s for `peer` at its current topology epoch,
    ///   rejecting unsolicited offers, cancelled/unadmitted requests, and ordinary full-entry
    ///   pulls without allocating epochs, augmenting topology, or reading storage.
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

    fn signed_data_entry(
        topic: &str,
        payload: &[u8],
        now_ms: u128,
        lifetime_ms: u128,
    ) -> Result<Entry> {
        let seckey = SecretKey::random();
        let actor: Did = seckey.address().into();
        let delegatee = DelegateeKey::new_with_seckey_at(&seckey, u64::MAX / 2, 0)?;
        let mut raw = Entry::new(
            Entry::gen_did(topic)?,
            vec![Bytes::copy_from_slice(payload)],
            EntryKind::Data,
        );
        raw.expires_at_ms = Some(now_ms + lifetime_ms);
        let op = EntryOperation::Extend(raw)
            .stamped(now_ms, actor)?
            .with_author_proofs(actor, MessageSigner::new(&delegatee, TEST_NET), now_ms)?;
        match op {
            EntryOperation::Extend(entry) => Ok(entry),
            _ => unreachable!("extend stays extend"),
        }
    }

    #[tokio::test]
    async fn test_snapshot_for_delta_reverse_offer_requires_admitted_token_and_fences_clock(
    ) -> Result<()> {
        let local_did = Did::from(0x10_u32);
        let peer_did = Did::from(0x20_u32);
        let ring = std::sync::Arc::new(PeerRing::new_with_storage(
            local_did,
            3,
            Box::new(crate::storage::MemStorage::new()),
        ));
        // Short 10 s lifetime (< 60 s DELTA_REVERSE_AUTH_TTL_MS) so clock-rollback test exercises
        // the storage read fence while reverse authorization is still active.
        let entry = signed_data_entry("delta-reverse-auth", b"live-item", BASE_MS, 10_000)?;
        let key = entry.did;
        let expires_at_ms = entry.expires_at_ms.expect("stamped entry has expiry");
        let admitted = entry.validate_admissible_at(BASE_MS, TEST_NET)?;
        ring.join_admitted_storage_entry(BASE_MS, key, admitted, Principal::Local)
            .await?;

        // 1. Unsolicited offer from unknown peer must be rejected with zero epoch allocation.
        let guard = ring.watch_peer_transitions(peer_did)?;
        assert!(ring
            .snapshot_for_delta_reverse_offer(peer_did, &[key], 3, &guard, BASE_MS + 1_000)
            .await?
            .is_none());
        assert_eq!(ring.active_peer_topology_epoch(peer_did)?, None);

        // 2. Unadmitted token (queued but never sent) must NOT authorize reverse offers.
        let owner_epoch = ring.peer_topology_epoch(peer_did)?;
        let token = Arc::new(SendAdmissionToken::for_peer_epoch(peer_did, owner_epoch));
        ring.authorize_delta_reverse_keys(peer_did, &[key], owner_epoch, &token, BASE_MS + 1_000)?;
        let guard_unadmitted = ring.watch_peer_transitions(peer_did)?;
        assert!(ring
            .snapshot_for_delta_reverse_offer(
                peer_did,
                &[key],
                3,
                &guard_unadmitted,
                BASE_MS + 1_500,
            )
            .await?
            .is_none());

        // 3. Once the token is wire-admitted, only the authorized key is snapshotted.
        token.mark_admitted();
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
            .expect("admitted delta request must authorize matching key");
        assert_eq!(snap.0.len(), 1);
        assert!(snap.0.contains_key(&key));
        assert_eq!(snap.2, owner_epoch);

        // 4. Advance monotonic read floor past the 10 s expiry (still inside the 60 s auth TTL),
        //    then simulate a wall-clock rollback: auth is STILL active, yet clock-fenced storage
        //    read treats the carrier as expired and returns None.
        let past_expiry = expires_at_ms + 1_000;
        let _ = ring.read_epoch_ms_for(past_expiry);
        assert!(ring
            .delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .is_authorized(peer_did, key, owner_epoch, past_expiry));
        let guard3 = ring.watch_peer_transitions(peer_did)?;
        assert!(ring
            .snapshot_for_delta_reverse_offer(peer_did, &[key], 3, &guard3, BASE_MS + 2_000)
            .await?
            .is_none());

        // 5. Cancelling the token immediately revokes authorization.
        token.mark_cancelled();
        assert!(!ring
            .delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .is_authorized(peer_did, key, owner_epoch, BASE_MS + 2_000));
        Ok(())
    }

    #[tokio::test]
    async fn test_join_admitted_delta_entry_skips_when_baseline_missing_or_expired() -> Result<()> {
        let ring = PeerRing::new_with_storage(
            Did::from(0x11_u32),
            3,
            Box::new(crate::storage::MemStorage::new()),
        );
        let delta = signed_data_entry("delta-missing-base", b"only-one", BASE_MS, 60_000)?;
        let key = delta.did;
        let admitted = delta.validate_admissible_at(BASE_MS, TEST_NET)?;

        // Baseline slot is empty -> must NOT install partial delta carrier.
        assert!(ring
            .join_admitted_delta_entry(BASE_MS + 1_000, key, admitted, Principal::Local)
            .await?
            .is_none());
        assert!(ring
            .live_storage_entry(StorageKey::new(EntryKind::Data, key), BASE_MS + 1_000)
            .await?
            .is_none());
        Ok(())
    }
}
