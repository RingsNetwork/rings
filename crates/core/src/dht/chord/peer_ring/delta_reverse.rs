#![deny(missing_docs)]

//! Bounded, epoch-correlated delta-request authorization, exact baseline-digest delta join,
//! and forced full-retry tracking for `AffineStorage` element-level delta sync (#1467).

#[path = "delta_reverse_state.rs"]
mod state;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

pub(crate) use state::DeltaJoinOutcome;
pub(super) use state::DeltaReverseAuth;
pub(crate) use state::ForceFullDirection;
pub(crate) use state::ReverseFallbackTarget;

use super::cooldown_table::TwoTierCooldownTable;
use super::PeerRing;
use super::PeerTransitionGuard;
use super::SendAdmissionToken;
use crate::algebra::ReconcileItem;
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

    /// Return whether at least the first frame was irrevocably transmitted (`FIRST_FRAME_CLAIMED`
    /// or `ADMITTED`), so a remote peer may already have received and answered this request (#1467).
    pub(super) fn is_transmitted(&self) -> bool {
        matches!(
            self.state.load(std::sync::atomic::Ordering::Acquire),
            Self::ADMITTED | Self::FIRST_FRAME_CLAIMED
        )
    }
}

impl<
        const PRIMARY_CAP: usize,
        const OVERFLOW_CAP: usize,
        const COOLDOWN_MS: u128,
        const MAX_PROVISIONAL_MS: u128,
    > TwoTierCooldownTable<PRIMARY_CAP, OVERFLOW_CAP, COOLDOWN_MS, MAX_PROVISIONAL_MS>
{
    /// Remove only the confirmed or provisional cooldown entry for `(peer, key)` tagged with the
    /// exact originating `send_id`, leaving newer requests and replacement routes untouched (#1467).
    pub(super) fn clear_key_for_send(&mut self, peer: Did, key: Did, send_id: u64) {
        self.primary
            .retain(|&(p, k, _), e| !((p, k) == (peer, key) && e.send_id == Some(send_id)));
        let prev_overflow = self.overflow.len();
        self.overflow
            .retain(|&(p, k, _), e| !((p, k) == (peer, key) && e.send_id == Some(send_id)));
        if self.overflow.len() != prev_overflow {
            self.overflow_order
                .retain(|&(gen, k)| self.overflow.get(&k).is_some_and(|e| e.overflow_gen == gen));
        }
        if let Some(indexed) = self.pending_index.get_mut(&send_id) {
            let sort_ts = indexed.suppress_until_ms::<COOLDOWN_MS, MAX_PROVISIONAL_MS>();
            let mut removed = Vec::new();
            indexed.keys.retain(|&k| {
                if (k.0, k.1) == (peer, key) {
                    removed.push(k);
                    false
                } else {
                    true
                }
            });
            for k in removed {
                if let Some(entries) = self.pending_by_key.get_mut(&k) {
                    entries.remove(&(sort_ts, send_id));
                    if entries.is_empty() {
                        self.pending_by_key.remove(&k);
                    }
                }
            }
            if indexed.keys.is_empty() {
                self.pending_index.remove(&send_id);
            }
        }
    }
}

impl PeerRing {
    /// Purge all delta authorizations, retry markers, and pending reverse fallbacks for
    /// transitioned `peers` during topology epoch bumps (#1467).
    pub(super) fn clear_delta_reverse_peers(&self, peers: &BTreeSet<Did>) -> Result<()> {
        self.delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .clear_peers(peers);
        Ok(())
    }

    /// Build bounded, clock-fenced [`DeltaSummaries`] for at most
    /// [`MAX_DELTA_SUMMARIES_PER_REQUEST`] candidate `EntryKind::Data` placements in `keys` (#1467).
    ///
    /// Returns `(summaries, forced_full_carriers)`. Carriers marked `force_full_next` (keyed by
    /// `(peer, carrier_did)` so retries correlate across distinct affine placements) are omitted
    /// from `summaries` without clearing their marker; callers bind the outbound
    /// [`SendAdmissionToken`] via [`Self::bind_force_full_token`] once dispatched.
    pub(crate) async fn delta_summaries_for_keys(
        &self,
        peer: Did,
        keys: &[Did],
        request_id: u64,
        now_ms: u128,
    ) -> Result<(DeltaSummaries, Vec<(Did, Did, [u8; 32])>, Vec<Did>)> {
        if keys.is_empty() {
            return Ok((DeltaSummaries::default(), Vec::new(), Vec::new()));
        }
        let read_now_ms = self.read_epoch_ms_for(now_ms);
        let mut sorted_keys: Vec<Did> = keys.to_vec();
        sorted_keys.sort_unstable();
        sorted_keys.dedup();
        sorted_keys.truncate(MAX_DELTA_SUMMARIES_PER_REQUEST);
        let mut out: Vec<EntryDeltaSummary> = Vec::with_capacity(sorted_keys.len());
        let mut baselines: Vec<(Did, Did, [u8; 32])> = Vec::with_capacity(sorted_keys.len());
        let mut forced_full_carriers: Vec<Did> = Vec::new();
        for key in sorted_keys {
            let slot = StorageKey::new(EntryKind::Data, key);
            let slot_key = slot.to_string();
            let Some(elem) = self.storage.get(&slot_key).await? else {
                continue;
            };
            if !elem.is_live_at(read_now_ms) {
                continue;
            }
            if self.is_force_full(peer, elem.did, ForceFullDirection::ForwardPull)? {
                forced_full_carriers.push(elem.did);
                continue;
            }
            let had_elements = !elem.data.is_empty();
            if had_elements && elem.retired_at(read_now_ms).data.is_empty() {
                continue;
            }
            let Some(complete) = self.live_storage_entry(slot, read_now_ms).await? else {
                continue;
            };
            if let Some(mut summary) = complete.delta_summary(key)? {
                summary.request_id = request_id;
                baselines.push((key, complete.did, summary.baseline_digest));
                out.push(summary);
            }
            yield_core_actor_step().await;
        }
        forced_full_carriers.sort_unstable();
        forced_full_carriers.dedup();
        let summaries = DeltaSummaries::try_from_sorted(out).unwrap_or_default();
        if summaries.is_empty() {
            baselines.clear();
        }
        Ok((summaries, baselines, forced_full_carriers))
    }

    /// Return whether `(peer, carrier_did, direction)` must force a full `AdditiveRepair`.
    pub(crate) fn is_force_full(
        &self,
        peer: Did,
        carrier_did: Did,
        direction: ForceFullDirection,
    ) -> Result<bool> {
        Ok(self
            .delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .is_force_full(peer, carrier_did, direction))
    }

    /// Bind an outbound full-request or full-answer `token` to pending `force_full_next` markers
    /// for `(peer, carriers, direction)` so they clear automatically once `token` is wire-admitted.
    pub(crate) fn bind_force_full_token(
        &self,
        peer: Did,
        carriers: &[Did],
        direction: ForceFullDirection,
        token: &Arc<SendAdmissionToken>,
    ) -> Result<()> {
        if carriers.is_empty() || token.is_cancelled() {
            return Ok(());
        }
        self.delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .bind_force_full_token(peer, carriers, direction, token);
        Ok(())
    }

    /// Bind an outbound fallback-offer `token` to `(peer, carrier_did, request_id)` so the
    /// recovery target stays retryable on backpressure/cancellation until transmitted.
    pub(crate) fn bind_reverse_fallback_token(
        &self,
        peer: Did,
        carrier_did: Did,
        request_id: u64,
        token: &Arc<SendAdmissionToken>,
        now_ms: u128,
    ) -> Result<()> {
        let mono_ms = self.read_epoch_ms_for(now_ms);
        self.delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .bind_reverse_fallback_token(peer, carrier_did, request_id, token, mono_ms);
        Ok(())
    }

    /// Bind an outbound full-fallback push `token` on the responder side so fallback eligibility
    /// is consumed only once `token` settles as `ADMITTED`.
    pub(crate) fn bind_reverse_offer_fallback_token(
        &self,
        peer: Did,
        keys: &[Did],
        token: &Arc<SendAdmissionToken>,
    ) -> Result<()> {
        if keys.is_empty() || token.is_cancelled() {
            return Ok(());
        }
        self.delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .bind_offer_fallback_token(peer, keys, token);
        Ok(())
    }

    /// Return pending rejected reverse-fallback targets whose earlier send failed or was
    /// cancelled and whose peer topology epoch is still active, for retry on stabilization.
    pub(crate) fn pending_reverse_fallbacks_to_retry(
        &self,
        now_ms: u128,
    ) -> Result<Vec<(Did, ReverseFallbackTarget)>> {
        let mono_ms = self.read_epoch_ms_for(now_ms);
        let candidates = self
            .delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .retryable_reverse_fallbacks(mono_ms);
        let mut active = Vec::with_capacity(candidates.len());
        for (peer, target) in candidates {
            if target
                .owner_epoch
                .is_none_or(|ep| self.active_peer_topology_epoch(peer).ok().flatten() == Some(ep))
            {
                active.push((peer, target));
            }
        }
        Ok(active)
    }

    /// Clear any pending `force_full_next` marker for `(peer, carrier_did)` once a full repair
    /// persists, keeping outstanding correlated reverse-fallback targets intact.
    pub(crate) fn clear_force_full(&self, peer: Did, carrier_did: Did) -> Result<()> {
        self.delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .clear_force_full(peer, carrier_did);
        Ok(())
    }

    /// Record one-shot reverse-fallback coordinates grouped by `carrier_did` for all
    /// `(carrier_did, peer_key, request_id, baseline_digest)` items emitted in a
    /// `DeltaReverseOffer` to `peer`, preserving every contributing placement key (#1467).
    pub(crate) fn record_reverse_fallback_targets(
        &self,
        peer: Did,
        owner_epoch: Option<u64>,
        targets: &[(Did, Did, u64, [u8; 32])],
        now_ms: u128,
    ) -> Result<()> {
        if targets.is_empty() {
            return Ok(());
        }
        let mut grouped = BTreeMap::<Did, _>::new();
        for &(carrier_did, peer_key, request_id, baseline_digest) in targets {
            if request_id == 0 {
                continue;
            }
            let entry = grouped
                .entry(carrier_did)
                .or_insert_with(|| (request_id, Vec::new(), Vec::new()));
            if entry.0 != request_id {
                *entry = (request_id, vec![peer_key], vec![baseline_digest]);
            } else {
                entry.1.push(peer_key);
                if !entry.2.contains(&baseline_digest) {
                    entry.2.push(baseline_digest);
                }
            }
        }
        let mono_ms = self.read_epoch_ms_for(now_ms);
        let mut auth = self
            .delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        for (carrier_did, (request_id, mut peer_keys, baseline_digests)) in grouped {
            peer_keys.sort_unstable();
            peer_keys.dedup();
            peer_keys.truncate(MAX_DELTA_SUMMARIES_PER_REQUEST);
            auth.record_reverse_fallback(
                peer,
                carrier_did,
                ReverseFallbackTarget {
                    carrier_did,
                    peer_keys,
                    request_id,
                    baseline_digests,
                    owner_epoch,
                },
                mono_ms,
            );
        }
        Ok(())
    }

    /// Record that an outbound [`EntrySyncReport::ReconcileDeltaRequest`] carrying
    /// `(key, carrier_did, baseline_digest)` summaries was queued under `token` for `peer` at
    /// `owner_epoch`; reverse eligibility takes effect once `token.is_transmitted()` holds.
    pub(crate) fn authorize_delta_reverse_keys(
        &self,
        peer: Did,
        keys: &[(Did, Did, [u8; 32])],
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

    /// Atomically verify under ONE `storage_transition` lock that the local complete carrier at
    /// `key` still has an intact live element side AND matches the exact 32-byte `baseline_digest`
    /// echoed by `StorageSyncPurpose::DeltaRepair(baseline_digest)`, then join `admitted` under
    /// that same lock (#1467).
    ///
    /// If the baseline changed, expired, or was evicted in flight, rejects without persisting,
    /// clears both confirmed and provisional `(sender, key)` divergent-pull cooldowns, and marks
    /// `(sender, key)` for an immediate full `AdditiveRepair` on the next reconcile sketch.
    pub(crate) async fn join_admitted_delta_entry(
        &self,
        now_ms: u128,
        sender: Did,
        key: Did,
        baseline: ([u8; 32], u64, bool),
        admitted: AdmittedEntry,
        introducer: Principal,
    ) -> Result<DeltaJoinOutcome> {
        let (baseline_digest, _, _) = baseline;
        if admitted.kind() != EntryKind::Data {
            return self
                .join_admitted_storage_entry(now_ms, key, admitted, introducer)
                .await
                .map(|entry| DeltaJoinOutcome::Persisted(Box::new(entry)));
        }
        let carrier_did = admitted.as_entry().did;
        let store = self.carrier_store_for_write(EntryKind::Data)?;
        let slot = StorageKey::new(EntryKind::Data, key);
        let slot_key = slot.to_string();
        let _transition = crate::utils::SlowLockGuard::acquire(
            "PeerRing::storage_transition",
            self.storage_transition.lock(),
        )
        .await;
        let existing_elem = self.storage.get(&slot_key).await?;
        let complete = store.get(&slot_key).await?;
        // Resample the live epoch clock (`self.clock.now_ms()`) inside `storage_transition` AFTER
        // baseline reads so a baseline that expired while waiting for the lock (including under
        // `ManualClock`) cannot be revived by a longer-retention delta.
        let read_now_ms = self.read_epoch_ms_for(now_ms.max(self.clock.now_ms()));
        let baseline_matches = match (existing_elem, complete) {
            (Some(elem), Some(full)) if elem.is_live_at(read_now_ms) && elem.did == carrier_did => {
                let retired_complete = full.retired_at(read_now_ms);
                ReconcileItem::of_entry(key, &retired_complete)?.digest == baseline_digest
            }
            _ => false,
        };
        if !baseline_matches {
            return self.handle_delta_baseline_mismatch(
                sender,
                key,
                carrier_did,
                baseline,
                read_now_ms,
            );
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
        Ok(DeltaJoinOutcome::Persisted(Box::new(stored)))
    }

    /// Record correlated retry/fallback state when an incoming `DeltaRepair` misses its baseline.
    fn handle_delta_baseline_mismatch(
        &self,
        sender: Did,
        key: Did,
        carrier_did: Did,
        baseline: ([u8; 32], u64, bool),
        read_now_ms: u128,
    ) -> Result<DeltaJoinOutcome> {
        let (baseline_digest, request_id, is_reverse) = baseline;
        let active_epoch = self.active_peer_topology_epoch(sender)?;
        if is_reverse {
            let fallback = {
                let mut auth = self
                    .delta_reverse_auth
                    .lock()
                    .map_err(|_| Error::LockPoisoned)?;
                let matched = auth.matching_reverse_fallback(
                    sender,
                    carrier_did,
                    request_id,
                    baseline_digest,
                    active_epoch,
                    read_now_ms,
                );
                if matched.is_some() {
                    auth.mark_force_full(sender, carrier_did, ForceFullDirection::ReverseAnswer);
                }
                matched
            };
            return Ok(match fallback {
                Some(target) => DeltaJoinOutcome::RejectedReverseFallback(target),
                None => DeltaJoinOutcome::Rejected,
            });
        }
        let matching_send_id = {
            let mut auth = self
                .delta_reverse_auth
                .lock()
                .map_err(|_| Error::LockPoisoned)?;
            let send_id = auth.take_matching_cooldown_send_id(
                sender,
                key,
                request_id,
                baseline_digest,
                active_epoch,
                read_now_ms,
            );
            if send_id.is_some() {
                auth.mark_force_full(sender, carrier_did, ForceFullDirection::ForwardPull);
            }
            send_id
        };
        if let Some(send_id) = matching_send_id {
            self.reconcile_cooldowns
                .lock()
                .map_err(|_| Error::LockPoisoned)?
                .divergent_pulls
                .clear_key_for_send(sender, key, send_id);
        }
        Ok(DeltaJoinOutcome::Rejected)
    }

    /// Snapshot only the authorized, clock-fenced `EntryKind::Data` placements matching their
    /// original summarized `carrier_did` for answering an inbound `DeltaReverseOffer` (#1467).
    pub(crate) async fn snapshot_for_delta_reverse_offer(
        &self,
        peer: Did,
        requested: &[(Did, u64, bool)],
        redundancy: u16,
        pre_connection_guard: &PeerTransitionGuard,
        now_ms: u128,
    ) -> Result<Option<(BTreeMap<Did, Entry>, StorageTargetSnapshot, u64, Vec<Did>)>> {
        if peer == self.did
            || redundancy <= 1
            || requested.is_empty()
            || pre_connection_guard.is_invalidated()
        {
            return Ok(None);
        }
        let Some(owner_epoch) = self.active_peer_topology_epoch(peer)? else {
            return Ok(None);
        };
        let read_now_ms = self.read_epoch_ms_for(now_ms);
        let (authorized_keys, authorized_fallbacks): (Vec<(Did, Did)>, Vec<Did>) = {
            let mut auth = self
                .delta_reverse_auth
                .lock()
                .map_err(|_| Error::LockPoisoned)?;
            let mut keys = Vec::new();
            let mut fallbacks = Vec::new();
            for &(key, req_id, is_full_fallback) in requested {
                if let Some(carrier_did) = auth.authorize_offer(
                    peer,
                    key,
                    req_id,
                    is_full_fallback,
                    owner_epoch,
                    read_now_ms,
                ) {
                    keys.push((key, carrier_did));
                    if is_full_fallback {
                        fallbacks.push(key);
                    }
                }
            }
            (keys, fallbacks)
        };
        if authorized_keys.is_empty() || pre_connection_guard.is_invalidated() {
            return Ok(None);
        }
        let mut by_placement = BTreeMap::new();
        for (key, expected_carrier_did) in authorized_keys {
            if pre_connection_guard.is_invalidated() {
                return Ok(None);
            }
            if let Some(entry) = self
                .live_storage_entry(StorageKey::new(EntryKind::Data, key), read_now_ms)
                .await?
            {
                if entry.did == expected_carrier_did && entry.is_syncable_data_carrier() {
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
        Ok(Some((
            by_placement,
            effective,
            owner_epoch,
            authorized_fallbacks,
        )))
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
        let entry = signed_data_entry("delta-reverse-auth", b"live-item", BASE_MS, 10_000)?;
        let key = entry.did;
        let expires_at_ms = entry.expires_at_ms.expect("stamped entry has expiry");
        let admitted = entry.validate_admissible_at(BASE_MS, TEST_NET)?;
        ring.join_admitted_storage_entry(BASE_MS, key, admitted, Principal::Local)
            .await?;

        // 1. Unsolicited offer from unknown peer must be rejected with zero epoch allocation.
        let guard = ring.watch_peer_transitions(peer_did)?;
        assert!(ring
            .snapshot_for_delta_reverse_offer(
                peer_did,
                &[(key, 1, false)],
                3,
                &guard,
                BASE_MS + 1_000,
            )
            .await?
            .is_none());
        assert_eq!(ring.active_peer_topology_epoch(peer_did)?, None);

        // 2. Unadmitted token (queued but never sent) must NOT authorize reverse offers.
        let owner_epoch = ring.peer_topology_epoch(peer_did)?;
        let token = Arc::new(SendAdmissionToken::for_peer_epoch(peer_did, owner_epoch));
        let (summaries, baselines, forced) = ring
            .delta_summaries_for_keys(peer_did, &[key], token.id, BASE_MS + 1_000)
            .await?;
        assert_eq!(summaries.len(), 1);
        assert!(forced.is_empty());
        ring.authorize_delta_reverse_keys(
            peer_did,
            &baselines,
            owner_epoch,
            &token,
            BASE_MS + 1_000,
        )?;
        let guard_unadmitted = ring.watch_peer_transitions(peer_did)?;
        assert!(ring
            .snapshot_for_delta_reverse_offer(
                peer_did,
                &[(key, token.id, false)],
                3,
                &guard_unadmitted,
                BASE_MS + 1_500,
            )
            .await?
            .is_none());

        // 3. Once `FIRST_FRAME_CLAIMED` (even before terminal `ADMITTED`), wrong request_id is
        //    rejected; matching request_id is snapshotted, and one-shot fallback succeeds once.
        assert_eq!(token.try_claim_first_frame(), Some(true));
        let guard2 = ring.watch_peer_transitions(peer_did)?;
        assert!(ring
            .snapshot_for_delta_reverse_offer(
                peer_did,
                &[(key, token.id + 1, false)],
                3,
                &guard2,
                BASE_MS + 2_000,
            )
            .await?
            .is_none());
        let snap = ring
            .snapshot_for_delta_reverse_offer(
                peer_did,
                &[
                    (key, token.id, true),
                    (Did::from(0x99_u32), token.id, false),
                ],
                3,
                &guard2,
                BASE_MS + 2_000,
            )
            .await?
            .expect("admitted delta request must authorize matching key and request_id");
        assert_eq!(snap.0.len(), 1);
        assert!(snap.0.contains_key(&key));
        assert_eq!(snap.2, owner_epoch);
        assert_eq!(snap.3, vec![key]);
        // Fallback eligibility is preserved across cancelled/failed pushes and consumed ONLY once
        // the bound fallback push token settles as `ADMITTED`.
        let cancelled_fb = Arc::new(SendAdmissionToken::for_direct_reverse_push(
            peer_did,
            owner_epoch,
        ));
        ring.bind_reverse_offer_fallback_token(peer_did, &snap.3, &cancelled_fb)?;
        cancelled_fb.mark_cancelled();
        assert!(ring
            .snapshot_for_delta_reverse_offer(
                peer_did,
                &[(key, token.id, true)],
                3,
                &guard2,
                BASE_MS + 2_000,
            )
            .await?
            .is_some());
        let admitted_fb = Arc::new(SendAdmissionToken::for_direct_reverse_push(
            peer_did,
            owner_epoch,
        ));
        ring.bind_reverse_offer_fallback_token(peer_did, &snap.3, &admitted_fb)?;
        admitted_fb.mark_admitted();
        assert!(ring
            .snapshot_for_delta_reverse_offer(
                peer_did,
                &[(key, token.id, true)],
                3,
                &guard2,
                BASE_MS + 2_000,
            )
            .await?
            .is_none());

        // 4. Advance monotonic read floor past expiry; auth stays active, storage read returns None.
        let past_expiry = expires_at_ms + 1_000;
        let _ = ring.read_epoch_ms_for(past_expiry);
        assert_eq!(
            ring.delta_reverse_auth
                .lock()
                .map_err(|_| Error::LockPoisoned)?
                .authorize_offer(peer_did, key, token.id, false, owner_epoch, past_expiry),
            Some(key)
        );
        let guard3 = ring.watch_peer_transitions(peer_did)?;
        assert!(ring
            .snapshot_for_delta_reverse_offer(
                peer_did,
                &[(key, token.id, false)],
                3,
                &guard3,
                BASE_MS + 2_000,
            )
            .await?
            .is_none());

        // 5. Cancelling the token immediately revokes authorization.
        token.mark_cancelled();
        assert!(ring
            .delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .authorize_offer(peer_did, key, token.id, false, owner_epoch, BASE_MS + 2_000)
            .is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_join_admitted_delta_entry_enforces_exact_baseline_clears_provisional_cooldown_and_forces_full_retry(
    ) -> Result<()> {
        let sender = Did::from(0x22_u32);
        let clock = Arc::new(crate::utils::ManualClock::new(BASE_MS));
        let ring = PeerRing::new_with_storage(
            Did::from(0x11_u32),
            3,
            Box::new(crate::storage::MemStorage::new()),
        )
        .with_clock(clock.clone());
        let topic = "delta-exact-baseline";
        let base_a = signed_data_entry(topic, b"elem-a", BASE_MS, 60_000)?;
        let key = base_a.did;
        let other_key = Did::from(0x99_u32);
        let third_key = Did::from(0xAA_u32);

        ring.join_admitted_storage_entry(
            BASE_MS,
            key,
            base_a.validate_admissible_at(BASE_MS, TEST_NET)?,
            Principal::Local,
        )
        .await?;
        let (summaries, _baselines, forced) = ring
            .delta_summaries_for_keys(sender, &[key], 1, BASE_MS + 500)
            .await?;
        assert!(forced.is_empty());
        let exact_digest = summaries.get(key).expect("summary present").baseline_digest;

        let advertised_digest = [0xAA; 32];
        let owner_epoch = ring.peer_topology_epoch(sender)?;
        let pending_tok = Arc::new(SendAdmissionToken::for_peer_epoch(sender, owner_epoch));
        let sample = ring.cooldown_clock_reading(BASE_MS + 500);
        ring.reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .record_divergent_pulls(
                sender,
                &[key, other_key],
                sample,
                owner_epoch,
                Some(&pending_tok),
            );
        pending_tok.mark_admitted();
        ring.authorize_delta_reverse_keys(
            sender,
            &[(key, key, advertised_digest)],
            owner_epoch,
            &pending_tok,
            BASE_MS + 500,
        )?;
        let newer_tok = Arc::new(SendAdmissionToken::for_peer_epoch(sender, owner_epoch));
        newer_tok.mark_admitted();
        ring.authorize_delta_reverse_keys(
            sender,
            &[(other_key, other_key, [0xCC; 32])],
            owner_epoch,
            &newer_tok,
            BASE_MS + 2_000,
        )?;

        // 1. Stale forward response (`pending_tok.id + 999`) must NOT clear cooldown, NOT mark
        //    `force_full`, and NOT prune `newer_tok`.
        let delta_c = signed_data_entry(topic, b"elem-c", BASE_MS + 1_000, 60_000)?;
        assert!(matches!(
            ring.join_admitted_delta_entry(
                BASE_MS + 1_000,
                sender,
                key,
                (advertised_digest, pending_tok.id + 999, false),
                delta_c
                    .clone()
                    .validate_admissible_at(BASE_MS + 1_000, TEST_NET)?,
                Principal::Local,
            )
            .await?,
            DeltaJoinOutcome::Rejected
        ));
        assert!(ring.is_divergent_reconcile_pull_cooled_down(
            sender,
            key,
            None,
            BASE_MS + 1_000
        )?);
        assert!(!ring.is_force_full(sender, delta_c.did, ForceFullDirection::ForwardPull)?);
        assert_eq!(
            ring.delta_reverse_auth
                .lock()
                .map_err(|_| Error::LockPoisoned)?
                .authorize_offer(
                    sender,
                    other_key,
                    newer_tok.id,
                    false,
                    owner_epoch,
                    BASE_MS + 1_000
                ),
            Some(other_key)
        );

        // 2. Matching forward mismatch clears ONLY `pending_tok`'s cooldown and marks `force_full`.
        assert!(matches!(
            ring.join_admitted_delta_entry(
                BASE_MS + 1_000,
                sender,
                key,
                (advertised_digest, pending_tok.id, false),
                delta_c
                    .clone()
                    .validate_admissible_at(BASE_MS + 1_000, TEST_NET)?,
                Principal::Local,
            )
            .await?,
            DeltaJoinOutcome::Rejected
        ));
        assert!(!ring.is_divergent_reconcile_pull_cooled_down(
            sender,
            key,
            None,
            BASE_MS + 1_000
        )?);
        assert!(ring.is_divergent_reconcile_pull_cooled_down(
            sender,
            other_key,
            None,
            BASE_MS + 1_000
        )?);

        // 3. `force_full` is directional (`ReverseAnswer` cannot clear `ForwardPull`), survives
        //    cancelled dispatches, and clears only after wire admission.
        let (empty_summaries, _baselines, forced_carriers) = ring
            .delta_summaries_for_keys(sender, &[key], 2, BASE_MS + 1_100)
            .await?;
        assert!(empty_summaries.is_empty());
        assert_eq!(forced_carriers, vec![delta_c.did]);
        let answer_tok = Arc::new(SendAdmissionToken::for_peer_epoch(sender, owner_epoch));
        ring.bind_force_full_token(
            sender,
            &forced_carriers,
            ForceFullDirection::ReverseAnswer,
            &answer_tok,
        )?;
        answer_tok.mark_admitted();
        assert!(ring.is_force_full(sender, delta_c.did, ForceFullDirection::ForwardPull)?);
        let cancelled_tok = Arc::new(SendAdmissionToken::for_peer_epoch(sender, owner_epoch));
        ring.bind_force_full_token(
            sender,
            &forced_carriers,
            ForceFullDirection::ForwardPull,
            &cancelled_tok,
        )?;
        cancelled_tok.mark_cancelled();
        assert!(ring.is_force_full(sender, delta_c.did, ForceFullDirection::ForwardPull)?);
        let admitted_tok = Arc::new(SendAdmissionToken::for_peer_epoch(sender, owner_epoch));
        ring.bind_force_full_token(
            sender,
            &forced_carriers,
            ForceFullDirection::ForwardPull,
            &admitted_tok,
        )?;
        admitted_tok.mark_admitted();
        assert!(!ring.is_force_full(sender, delta_c.did, ForceFullDirection::ForwardPull)?);

        // 4. Reverse mismatch preserves overlapping requests & ALL contributing placements, and
        //    retains the target across backpressure until the fallback token is transmitted.
        ring.record_reverse_fallback_targets(
            sender,
            Some(owner_epoch),
            &[
                (delta_c.did, other_key, 77, [0xDD; 32]),
                (delta_c.did, third_key, 77, [0xDD; 32]),
            ],
            BASE_MS + 1_100,
        )?;
        ring.record_reverse_fallback_targets(
            sender,
            Some(owner_epoch),
            &[(delta_c.did, key, 78, [0xEE; 32])],
            BASE_MS + 1_100,
        )?;
        assert!(matches!(
            ring.join_admitted_delta_entry(
                BASE_MS + 1_150,
                sender,
                key,
                ([0xDD; 32], 76, true),
                delta_c
                    .clone()
                    .validate_admissible_at(BASE_MS + 1_150, TEST_NET)?,
                Principal::Local,
            )
            .await?,
            DeltaJoinOutcome::Rejected
        ));
        assert!(!ring.is_force_full(sender, delta_c.did, ForceFullDirection::ReverseAnswer)?);
        assert!(matches!(
            ring.join_admitted_delta_entry(
                BASE_MS + 1_150,
                sender,
                key,
                ([0xDD; 32], 77, true),
                delta_c
                    .clone()
                    .validate_admissible_at(BASE_MS + 1_150, TEST_NET)?,
                Principal::Local,
            )
            .await?,
            DeltaJoinOutcome::RejectedReverseFallback(ReverseFallbackTarget {
                peer_keys,
                request_id: 77,
                ..
            }) if peer_keys == vec![other_key, third_key]
        ));
        // Before fallback transmission, `pending_reverse_fallbacks_to_retry` surfaces request 77.
        assert_eq!(
            ring.pending_reverse_fallbacks_to_retry(BASE_MS + 1_150)?
                .len(),
            1
        );
        let fb_tok = Arc::new(SendAdmissionToken::for_peer_epoch(sender, owner_epoch));
        ring.bind_reverse_fallback_token(sender, delta_c.did, 77, &fb_tok, BASE_MS + 1_150)?;
        assert_eq!(fb_tok.try_claim_first_frame(), Some(true));
        assert!(ring
            .pending_reverse_fallbacks_to_retry(BASE_MS + 1_150)?
            .is_empty());
        assert!(matches!(
            ring.join_admitted_delta_entry(
                BASE_MS + 1_150,
                sender,
                key,
                ([0xDD; 32], 77, true),
                delta_c
                    .clone()
                    .validate_admissible_at(BASE_MS + 1_150, TEST_NET)?,
                Principal::Local,
            )
            .await?,
            DeltaJoinOutcome::Rejected
        ));

        // 5. Exact baseline digest succeeds and joins `elem-c` into `elem-a`.
        let DeltaJoinOutcome::Persisted(joined) = ring
            .join_admitted_delta_entry(
                BASE_MS + 1_200,
                sender,
                key,
                (exact_digest, pending_tok.id, false),
                delta_c
                    .clone()
                    .validate_admissible_at(BASE_MS + 1_200, TEST_NET)?,
                Principal::Local,
            )
            .await?
        else {
            panic!("exact baseline digest must persist delta");
        };
        assert_eq!(joined.data.len(), 2);

        // 6. ManualClock regression: recompute the exact post-join baseline digest, then advance
        //    `ManualClock` past `joined`'s 60 s expiry while passing a pre-expiry `now_ms`.
        //    `join_admitted_delta_entry` must resample `self.clock.now_ms()` and reject the delta
        //    solely due to expiry (not digest mismatch).
        let post_join_digest = ReconcileItem::of_entry(key, &joined)?.digest;
        clock.set(BASE_MS + 70_000);
        let delta_d = signed_data_entry(topic, b"elem-d", BASE_MS + 1_300, 120_000)?;
        assert!(matches!(
            ring.join_admitted_delta_entry(
                BASE_MS + 1_300,
                sender,
                key,
                (post_join_digest, pending_tok.id, false),
                delta_d.validate_admissible_at(BASE_MS + 1_300, TEST_NET)?,
                Principal::Local,
            )
            .await?,
            DeltaJoinOutcome::Rejected
        ));
        Ok(())
    }
}
