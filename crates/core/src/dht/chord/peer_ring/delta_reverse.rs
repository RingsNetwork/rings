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
use crate::dht::entry::ElementDigest;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryDeltaSummary;
use crate::dht::entry::EntryDot;
use crate::dht::entry::EntryKind;
use crate::dht::reconcile::DeltaSummaries;
use crate::dht::reconcile::MAX_DELTA_SUMMARIES_PER_REQUEST;
use crate::dht::storage::StorageTargetSnapshot;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::fair_admission::Principal;
use crate::message::yield_core_actor_step;

/// Maximum `(peer, placement_key)` delta baseline records retained simultaneously (supports 16
/// concurrent 32-key requests without premature eviction).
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

/// Lifetime (60 s) of one delta baseline / reverse-delta authorization entry.
const DELTA_REVERSE_AUTH_TTL_MS: u128 = 60_000;

/// One per-actor element attribution `(ElementDigest, actor, EntryDot)` from a summarized baseline.
pub(crate) type BaselineAttribution = (ElementDigest, Did, EntryDot);

/// Summarized placement key paired with its carrier DID and per-actor baseline attributions.
pub(crate) type SummarizedBaseline = (Did, Did, Vec<BaselineAttribution>);

/// Single authorized `(peer, placement_key)` delta baseline record bound to `owner_epoch` and its
/// outbound [`SendAdmissionToken`].
#[derive(Clone, Debug)]
struct DeltaReverseAuthEntry {
    /// Topology epoch of `peer` when the `ReconcileDeltaRequest` was dispatched.
    owner_epoch: u64,
    /// Monotonic clock reading (ms) when the record was created.
    recorded_at_ms: u128,
    /// Outbound send admission token: reverse-offer authorization requires `is_admitted() && !is_cancelled()`.
    token: Arc<SendAdmissionToken>,
}

/// Per-`(peer, carrier_did)` baseline attributions recorded when sending a delta summary.
#[derive(Clone, Debug)]
struct DeltaBaselineEntry {
    /// Monotonic clock reading (ms) when the baseline was recorded.
    recorded_at_ms: u128,
    /// Outbound send admission token (revoked if cancelled).
    token: Arc<SendAdmissionToken>,
    /// Per-actor `(ElementDigest, actor, EntryDot)` attributions present when summarized.
    attributions: Vec<BaselineAttribution>,
}

/// Bounded FIFO table correlating both:
/// 1. Inbound [`EntrySync::DeltaReverseOffer`]s strictly with wire-admitted
///    [`EntrySyncReport::ReconcileDeltaRequest`]s (keyed by `(peer, placement_key)`), and
/// 2. Inbound `DeltaRepair` pushes (both forward and reverse) strictly with their summarized
///    per-actor baseline attributions (keyed by `(peer, carrier_did)`) (#1467).
#[derive(Debug, Default)]
pub(super) struct DeltaReverseAuth {
    /// Active `(peer, placement_key)` reverse-offer authorizations.
    entries: BTreeMap<(Did, Did), DeltaReverseAuthEntry>,
    /// FIFO insertion order for `entries`.
    order: VecDeque<(Did, Did)>,
    /// Active `(peer, carrier_did)` baseline attributions for forward & reverse `DeltaRepair`.
    baselines: BTreeMap<(Did, Did), DeltaBaselineEntry>,
    /// FIFO insertion order for `baselines`.
    baseline_order: VecDeque<(Did, Did)>,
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
        self.baselines.retain(|_, entry| {
            !entry.token.is_cancelled()
                && now_ms >= entry.recorded_at_ms
                && now_ms.saturating_sub(entry.recorded_at_ms) < DELTA_REVERSE_AUTH_TTL_MS
        });
        self.baseline_order
            .retain(|k| self.baselines.contains_key(k));
    }

    /// Record `(peer, placement_key, carrier_did)` baselines at `owner_epoch` bound to `token`.
    fn record(
        &mut self,
        peer: Did,
        baselines: Vec<SummarizedBaseline>,
        owner_epoch: u64,
        token: &Arc<SendAdmissionToken>,
        authorizes_reverse_offer: bool,
        now_ms: u128,
    ) {
        self.prune_expired(now_ms);
        if token.is_cancelled() {
            return;
        }
        for (placement_key, carrier_did, attributions) in baselines {
            if authorizes_reverse_offer {
                let slot = (peer, placement_key);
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
            let base_slot = (peer, carrier_did);
            let existed = self
                .baselines
                .insert(base_slot, DeltaBaselineEntry {
                    recorded_at_ms: now_ms,
                    token: Arc::clone(token),
                    attributions,
                })
                .is_some();
            if !existed {
                if self.baselines.len() > MAX_DELTA_REVERSE_AUTH {
                    while let Some(oldest) = self.baseline_order.pop_front() {
                        if self.baselines.remove(&oldest).is_some()
                            && self.baselines.len() <= MAX_DELTA_REVERSE_AUTH
                        {
                            break;
                        }
                    }
                }
                self.baseline_order.push_back(base_slot);
            }
        }
    }

    /// Return whether `(peer, key)` has an unexpired, wire-admitted, non-cancelled authorization
    /// for an inbound `DeltaReverseOffer` matching `owner_epoch`.
    fn is_authorized(&mut self, peer: Did, key: Did, owner_epoch: u64, now_ms: u128) -> bool {
        self.prune_expired(now_ms);
        self.entries.get(&(peer, key)).is_some_and(|entry| {
            entry.owner_epoch == owner_epoch
                && entry.token.is_admitted()
                && !entry.token.is_cancelled()
        })
    }

    /// Look up the summarized per-actor baseline attributions for `(peer, carrier_did)` if active.
    fn baseline_for(
        &mut self,
        peer: Did,
        carrier_did: Did,
        now_ms: u128,
    ) -> Option<Vec<BaselineAttribution>> {
        self.prune_expired(now_ms);
        self.baselines
            .get(&(peer, carrier_did))
            .map(|entry| entry.attributions.clone())
    }
}

impl PeerRing {
    /// Build bounded, clock-fenced [`DeltaSummaries`] and per-actor baseline attributions for at
    /// most [`MAX_DELTA_SUMMARIES_PER_REQUEST`] candidate `EntryKind::Data` placements in `keys` (#1467).
    ///
    /// Verifies that the raw element side (`self.storage`) is live (so removal-only baselines omit
    /// their summary and fall back to full `AdditiveRepair`), then summarizes the **complete** live
    /// carrier (including removal-side registers, tombstones, and their proofs) so asymmetric edges
    /// also propagate removal metadata.
    pub(crate) async fn delta_summaries_for_keys(
        &self,
        keys: &[Did],
        now_ms: u128,
    ) -> Result<(DeltaSummaries, Vec<SummarizedBaseline>)> {
        if keys.is_empty() {
            return Ok((DeltaSummaries::default(), Vec::new()));
        }
        let read_now_ms = self.read_epoch_ms_for(now_ms);
        let mut sorted_keys: Vec<Did> = keys.to_vec();
        sorted_keys.sort_unstable();
        sorted_keys.dedup();
        sorted_keys.truncate(MAX_DELTA_SUMMARIES_PER_REQUEST);
        let mut out: Vec<EntryDeltaSummary> = Vec::with_capacity(sorted_keys.len());
        let mut baselines: Vec<SummarizedBaseline> = Vec::with_capacity(sorted_keys.len());
        for key in sorted_keys {
            let slot = StorageKey::new(EntryKind::Data, key);
            let slot_key = slot.to_string();
            let Some(elem) = self.storage.get(&slot_key).await? else {
                continue;
            };
            if !elem.is_live_at(read_now_ms) {
                continue;
            }
            let had_elements = !elem.data.is_empty();
            if had_elements && elem.retired_at(read_now_ms).data.is_empty() {
                continue;
            }
            // Summarize the complete carrier (element side + removal side) so registers and
            // tombstones are reflected in `meta_digest`.
            let Some(complete) = self.live_storage_entry(slot, read_now_ms).await? else {
                continue;
            };
            if let Some(summary) = complete.delta_summary(key)? {
                let attributions = complete.baseline_attributions()?;
                out.push(summary);
                baselines.push((key, complete.did, attributions));
            }
            yield_core_actor_step().await;
        }
        Ok((
            DeltaSummaries::try_from_sorted(out).unwrap_or_default(),
            baselines,
        ))
    }

    /// Record that an outbound [`EntrySyncReport::ReconcileDeltaRequest`] carrying `baselines` was
    /// queued under `token` for `peer` at `owner_epoch`; authorizes both matching reverse delta
    /// offers (once `token.is_admitted()`) and baseline verification on inbound forward `DeltaRepair`.
    pub(crate) fn authorize_delta_reverse_keys(
        &self,
        peer: Did,
        baselines: Vec<SummarizedBaseline>,
        owner_epoch: u64,
        token: &Arc<SendAdmissionToken>,
        now_ms: u128,
    ) -> Result<()> {
        self.record_delta_baselines(peer, baselines, owner_epoch, token, true, now_ms)
    }

    /// Record responder-side baseline attributions for an outbound [`EntrySync::DeltaReverseOffer`]
    /// so inbound reverse `DeltaRepair` pushes verify semantic dominance against the exact baseline
    /// offered (without authorizing chained reverse offers).
    pub(crate) fn record_reverse_offer_baselines(
        &self,
        peer: Did,
        baselines: Vec<SummarizedBaseline>,
        owner_epoch: Option<u64>,
        token: &Arc<SendAdmissionToken>,
        now_ms: u128,
    ) -> Result<()> {
        let Some(epoch) = owner_epoch else {
            return Ok(());
        };
        self.record_delta_baselines(peer, baselines, epoch, token, false, now_ms)
    }

    /// Shared helper recording delta baselines into [`DeltaReverseAuth`].
    fn record_delta_baselines(
        &self,
        peer: Did,
        baselines: Vec<SummarizedBaseline>,
        owner_epoch: u64,
        token: &Arc<SendAdmissionToken>,
        authorizes_reverse_offer: bool,
        now_ms: u128,
    ) -> Result<()> {
        if baselines.is_empty() || token.is_cancelled() {
            return Ok(());
        }
        if self.active_peer_topology_epoch(peer)? != Some(owner_epoch) {
            return Ok(());
        }
        let mono_ms = self.read_epoch_ms_for(now_ms);
        self.delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .record(
                peer,
                baselines,
                owner_epoch,
                token,
                authorizes_reverse_offer,
                mono_ms,
            );
        Ok(())
    }

    /// Atomically verify under ONE `storage_transition` lock that:
    /// 1. An active baseline record exists for `(sender, key)`,
    /// 2. The raw element side (`self.storage`) is still live at `read_now_ms`, and
    /// 3. The complete local carrier semantically dominates every summarized `(ElementDigest, actor, dot)`
    ///    attribution.
    ///
    /// Joins `admitted` under that same lock (#1467).
    ///
    /// On failure, clears any confirmed or provisional `(sender, key)` divergent-pull cooldown so
    /// the next sketch immediately requests a full `AdditiveRepair` without disturbing other keys.
    pub(crate) async fn join_admitted_delta_entry(
        &self,
        now_ms: u128,
        sender: Did,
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
        let carrier_did = admitted.as_entry().did;
        let expected = self
            .delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .baseline_for(sender, carrier_did, read_now_ms);
        let _transition = crate::utils::SlowLockGuard::acquire(
            "PeerRing::storage_transition",
            self.storage_transition.lock(),
        )
        .await;
        let baseline_ok = match (expected, self.storage.get(&slot_key).await?) {
            (Some(attributions), Some(existing_elem))
                if existing_elem.is_live_at(read_now_ms)
                    && existing_elem.did == admitted.as_entry().did =>
            {
                let had_elements = !existing_elem.data.is_empty();
                let elem_non_empty =
                    !had_elements || !existing_elem.retired_at(read_now_ms).data.is_empty();
                if !elem_non_empty {
                    false
                } else if let Some(complete) = store.get(&slot_key).await? {
                    let retired_complete = complete.retired_at(read_now_ms);
                    retired_complete.dominates_baseline(&attributions)?
                } else {
                    false
                }
            }
            _ => false,
        };
        if !baseline_ok {
            self.reconcile_cooldowns
                .lock()
                .map_err(|_| Error::LockPoisoned)?
                .divergent_pulls
                .clear_key(sender, key);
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

    fn signed_data_entry_with_key(
        topic: &str,
        payload: &[u8],
        seckey: &SecretKey,
        now_ms: u128,
        lifetime_ms: u128,
    ) -> Result<Entry> {
        let actor: Did = seckey.address().into();
        let delegatee = DelegateeKey::new_with_seckey_at(seckey, u64::MAX / 2, 0)?;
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

    fn signed_data_entry(
        topic: &str,
        payload: &[u8],
        now_ms: u128,
        lifetime_ms: u128,
    ) -> Result<Entry> {
        signed_data_entry_with_key(topic, payload, &SecretKey::random(), now_ms, lifetime_ms)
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
            .snapshot_for_delta_reverse_offer(peer_did, &[key], 3, &guard, BASE_MS + 1_000)
            .await?
            .is_none());
        assert_eq!(ring.active_peer_topology_epoch(peer_did)?, None);

        // 2. Unadmitted token (queued but never sent) must NOT authorize reverse offers.
        let owner_epoch = ring.peer_topology_epoch(peer_did)?;
        let token = Arc::new(SendAdmissionToken::for_peer_epoch(peer_did, owner_epoch));
        let (summaries, baselines) = ring
            .delta_summaries_for_keys(&[key], BASE_MS + 1_000)
            .await?;
        assert_eq!(summaries.len(), 1);
        ring.authorize_delta_reverse_keys(
            peer_did,
            baselines,
            owner_epoch,
            &token,
            BASE_MS + 1_000,
        )?;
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
    async fn test_join_admitted_delta_entry_rejects_lost_attribution_and_clears_confirmed_cooldown(
    ) -> Result<()> {
        let sender = Did::from(0x22_u32);
        let ring = PeerRing::new_with_storage(
            Did::from(0x11_u32),
            3,
            Box::new(crate::storage::MemStorage::new()),
        );
        let topic = "delta-lost-attr";
        let key_a = SecretKey::random();
        let key_b = SecretKey::random();
        let elem_a = signed_data_entry_with_key(topic, b"shared-val", &key_a, BASE_MS, 60_000)?;
        let elem_b =
            signed_data_entry_with_key(topic, b"shared-val", &key_b, BASE_MS + 100, 60_000)?;
        let both = elem_a.join(elem_b)?;
        let key = both.did;
        let slot_key = StorageKey::new(EntryKind::Data, key).to_string();

        // Store multi-author `{A, B}` on `shared-val`, summarize it, and record a confirmed cooldown.
        ring.join_admitted_storage_entry(
            BASE_MS + 200,
            key,
            both.validate_admissible_at(BASE_MS + 200, TEST_NET)?,
            Principal::Local,
        )
        .await?;
        let owner_epoch = ring.peer_topology_epoch(sender)?;
        let token = Arc::new(SendAdmissionToken::for_peer_epoch(sender, owner_epoch));
        token.mark_admitted();
        let (_, baselines) = ring.delta_summaries_for_keys(&[key], BASE_MS + 500).await?;
        ring.authorize_delta_reverse_keys(sender, baselines, owner_epoch, &token, BASE_MS + 500)?;
        let sample = ring.cooldown_clock_reading(BASE_MS + 500);
        ring.reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .record_divergent_pulls(sender, &[key], sample, owner_epoch, None);
        assert!(ring.is_divergent_reconcile_pull_cooled_down(sender, key, None, BASE_MS + 600)?);

        // Evict and recreate with ONLY actor A's attribution (actor B's attribution was lost!).
        ring.storage.remove(&slot_key).await?;
        ring.join_admitted_storage_entry(
            BASE_MS + 800,
            key,
            elem_a.validate_admissible_at(BASE_MS + 800, TEST_NET)?,
            Principal::Local,
        )
        .await?;

        let delta_c = signed_data_entry(topic, b"elem-c", BASE_MS + 1_000, 60_000)?;
        assert!(ring
            .join_admitted_delta_entry(
                BASE_MS + 1_000,
                sender,
                key,
                delta_c.validate_admissible_at(BASE_MS + 1_000, TEST_NET)?,
                Principal::Local,
            )
            .await?
            .is_none());
        // Confirmed cooldown for `(sender, key)` must be cleared immediately for full retry.
        assert!(!ring.is_divergent_reconcile_pull_cooled_down(
            sender,
            key,
            None,
            BASE_MS + 1_000
        )?);
        Ok(())
    }
}
