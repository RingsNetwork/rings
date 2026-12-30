#![deny(missing_docs)]

//! Bounded, epoch-correlated delta-request authorization, exact baseline-digest delta join,
//! and forced full-pull retry tracking for `AffineStorage` element-level delta sync (#1467).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::Arc;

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
use crate::dht::storage::StorageSyncDestination;
use crate::dht::storage::StorageSyncTarget;
use crate::dht::storage::StorageTargetSnapshot;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::fair_admission::Principal;
use crate::message::yield_core_actor_step;
use crate::swarm::transport::carrier_push_cooldown_key;

/// Maximum `(peer, placement_key)` reverse-offer authorizations retained simultaneously.
const MAX_DELTA_REVERSE_AUTH: usize = 512;
/// Maximum `(peer, carrier_did)` forced full-pull retry markers retained simultaneously.
const MAX_FORCE_FULL_KEYS: usize = 256;
/// Lifetime (60 s) of one delta-request authorization.
const DELTA_REVERSE_AUTH_TTL_MS: u128 = 60_000;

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

/// Single authorized `(peer, placement_key)` slot bound to `owner_epoch`, its summarized
/// `carrier_did` and `baseline_digest`, and its outbound [`SendAdmissionToken`].
#[derive(Clone, Debug)]
struct DeltaReverseAuthEntry {
    /// Topology epoch of `peer` when the originating `ReconcileDeltaRequest` was dispatched.
    owner_epoch: u64,
    /// Monotonic clock reading (ms) when this authorization was recorded or renewed.
    recorded_at_ms: u128,
    /// Monotonic insertion/renewal generation matching the active entry in `order`.
    generation: u64,
    /// Original carrier DID (`entry.did`) summarized at this placement key; prevents an
    /// affine-coset sibling occupying the slot later from matching this authorization.
    carrier_did: Did,
    /// Exact 32-byte baseline digest advertised in the originating `ReconcileDeltaRequest`.
    baseline_digest: [u8; 32],
    /// Whether this request's pull cooldown has already been invalidated on baseline mismatch
    /// (distinct from reverse-offer eligibility, which remains valid until TTL/cancellation).
    cooldown_cleared: bool,
    /// Whether this transmitted request was answered (via persisted delta or accepted reverse
    /// offer); unanswered transmitted requests that expire or are FIFO-evicted schedule a bounded
    /// `force_full_next` retry so slow links converge via full `AdditiveRepair` (#1467).
    answered: bool,
    /// Outbound send admission token: authorization requires `is_transmitted()`.
    token: Arc<SendAdmissionToken>,
}

/// Bounded forced full-pull retry marker for one `(peer, carrier_did)` whose last forward
/// `DeltaRepair` missed its exact baseline digest.
#[derive(Clone, Debug)]
struct ForceFullEntry {
    /// Placement key where the baseline mismatch occurred; allows settling this marker when a
    /// subsequent full `wanted_keys` pull requests `placement_key` without a delta summary
    /// (e.g. beyond the 32-summary cap or after local eviction).
    placement_key: Did,
    /// Monotonic insertion generation for bounded FIFO eviction.
    generation: u64,
    /// Outbound full-request admission token fulfilling this retry once `is_admitted() &&
    /// !is_cancelled()`, keeping the marker active across failed or cancelled dispatches.
    fulfilling_token: Option<Arc<SendAdmissionToken>>,
}

/// Bounded FIFO table correlating inbound [`EntrySync::DeltaReverseOffer`]s and forward
/// `DeltaRepair` baseline rejections with transmitted [`EntrySyncReport::ReconcileDeltaRequest`]s,
/// and tracking per-carrier forced full-pull retries (#1467).
#[derive(Debug, Default)]
pub(super) struct DeltaReverseAuth {
    /// Active `(peer, placement_key, request_id)` delta-request authorizations, keyed by
    /// `request_id` so overlapping retries or cancelled replacement sends never revoke a still-live
    /// transmitted request's reverse-offer eligibility (#1467).
    entries: BTreeMap<(Did, Did, u64), DeltaReverseAuthEntry>,
    /// Generation-tagged FIFO eviction queue for `entries`; renewing a slot appends a fresh
    /// `(generation, slot)` so renewed entries are never evicted ahead of older ones.
    order: VecDeque<(u64, (Did, Did, u64))>,
    /// `(peer, carrier_did)` pairs whose next outbound reconcile request must omit delta
    /// summaries and pull a full `AdditiveRepair`.
    force_full_next: BTreeMap<(Did, Did), ForceFullEntry>,
    /// Monotonic generation counter shared by `entries` and `force_full_next` eviction.
    next_gen: u64,
}

impl DeltaReverseAuth {
    /// Evict expired or cancelled authorizations lazily at `now_ms`, scheduling a bounded
    /// `force_full_next` retry for any unanswered transmitted request that timed out (#1467).
    fn prune_expired(&mut self, now_ms: u128) {
        let mut expired_unanswered: Vec<(Did, Did, Did)> = Vec::new();
        self.entries.retain(|&(peer, key, _), entry| {
            if entry.token.is_cancelled() {
                return false;
            }
            let expired = now_ms.saturating_sub(entry.recorded_at_ms) >= DELTA_REVERSE_AUTH_TTL_MS;
            if expired {
                // Schedule a bounded full-pull retry for any uncancelled, unanswered request
                // (including queued requests under heavy backpressure that may still reach the
                // peer after losing their authorization).
                if !entry.answered && !entry.cooldown_cleared {
                    expired_unanswered.push((peer, entry.carrier_did, key));
                }
                return false;
            }
            true
        });
        self.order
            .retain(|&(gen, k)| self.entries.get(&k).is_some_and(|e| e.generation == gen));
        for (peer, carrier_did, key) in expired_unanswered {
            self.mark_force_full(peer, carrier_did, key);
        }
    }

    /// Purge all delta authorizations and forced full-pull markers for transitioned `peers` so
    /// stale-epoch responses never affect replacement connections (#1467).
    pub(super) fn clear_peers(&mut self, peers: &BTreeSet<Did>) {
        if peers.is_empty() {
            return;
        }
        self.entries
            .retain(|&(peer, _, _), _| !peers.contains(&peer));
        self.order
            .retain(|&(_, (peer, _, _))| !peers.contains(&peer));
        self.force_full_next
            .retain(|&(peer, _), _| !peers.contains(&peer));
    }

    /// Authorize `(peer, key, token.id)` at `owner_epoch` bound to `(carrier_did, baseline_digest)`.
    fn authorize(
        &mut self,
        peer: Did,
        keys: &[(Did, Did, [u8; 32])],
        owner_epoch: u64,
        token: &Arc<SendAdmissionToken>,
        now_ms: u128,
    ) {
        self.prune_expired(now_ms);
        if token.is_cancelled() || token.id == 0 {
            return;
        }
        for &(key, carrier_did, baseline_digest) in keys {
            let slot = (peer, key, token.id);
            self.next_gen = self.next_gen.wrapping_add(1);
            let generation = self.next_gen;
            self.entries.insert(slot, DeltaReverseAuthEntry {
                owner_epoch,
                recorded_at_ms: now_ms,
                generation,
                carrier_did,
                baseline_digest,
                cooldown_cleared: false,
                answered: false,
                token: Arc::clone(token),
            });
            self.order.push_back((generation, slot));
            while self.entries.len() > MAX_DELTA_REVERSE_AUTH {
                let Some((oldest_gen, oldest)) = self.order.pop_front() else {
                    break;
                };
                if self
                    .entries
                    .get(&oldest)
                    .is_some_and(|e| e.generation == oldest_gen)
                {
                    if let Some(evicted) = self.entries.remove(&oldest) {
                        if !evicted.answered
                            && !evicted.cooldown_cleared
                            && !evicted.token.is_cancelled()
                        {
                            self.mark_force_full(oldest.0, evicted.carrier_did, oldest.1);
                        }
                    }
                }
            }
        }
        if self.order.len() > MAX_DELTA_REVERSE_AUTH.saturating_mul(4) {
            self.order
                .retain(|&(gen, k)| self.entries.get(&k).is_some_and(|e| e.generation == gen));
        }
    }

    /// Return whether an unexpired, transmitted request matches `(peer, key, request_id)`,
    /// `active_epoch`, `carrier_did`, and `baseline_digest` before taking the storage lock.
    fn has_matching_transmitted_request(
        &mut self,
        peer: Did,
        key: Did,
        carrier_did: Did,
        baseline: ([u8; 32], u64),
        active_epoch: Option<u64>,
        now_ms: u128,
    ) -> bool {
        let (baseline_digest, request_id) = baseline;
        let Some(active_epoch) = active_epoch else {
            return false;
        };
        if request_id == 0 {
            return false;
        }
        self.prune_expired(now_ms);
        self.entries
            .get(&(peer, key, request_id))
            .is_some_and(|entry| {
                entry.owner_epoch == active_epoch
                    && entry.carrier_did == carrier_did
                    && entry.baseline_digest == baseline_digest
                    && entry.token.is_transmitted()
            })
    }

    /// Mark `(peer, key, request_id)` as `answered` ONLY after its delta storage write succeeds,
    /// so failed or cancelled writes still fall back to full repair on expiry or eviction (#1467).
    fn mark_request_answered(&mut self, peer: Did, key: Did, request_id: u64) {
        if let Some(entry) = self.entries.get_mut(&(peer, key, request_id)) {
            entry.answered = true;
        }
    }

    /// Settle transmitted delta authorizations for `(peer, key)` matching `carrier_did` ONLY when
    /// the persisted full `AdditiveRepair` advanced local state past `entry.baseline_digest`, so
    /// a stale older full push that contributed nothing leaves timeout recovery armed (#1467).
    fn mark_answered_for_carrier(
        &mut self,
        peer: Did,
        key: Did,
        carrier_did: Did,
        stored_digest: [u8; 32],
    ) {
        for (&(entry_peer, entry_key, _), entry) in &mut self.entries {
            if entry_peer == peer
                && entry_key == key
                && entry.carrier_did == carrier_did
                && entry.token.is_transmitted()
                && entry.baseline_digest != stored_digest
            {
                entry.answered = true;
            }
        }
    }

    /// Return the originating `send_id` for `(peer, key, request_id)` iff the active transmitted
    /// request matches `active_epoch`, `carrier_did`, and `baseline = (baseline_digest, request_id)`
    /// and has not yet invalidated its cooldown.
    fn take_matching_cooldown_send_id(
        &mut self,
        peer: Did,
        key: Did,
        carrier_did: Did,
        baseline: ([u8; 32], u64),
        active_epoch: Option<u64>,
        now_ms: u128,
    ) -> Option<u64> {
        let (baseline_digest, request_id) = baseline;
        let active_epoch = active_epoch?;
        if request_id == 0 {
            return None;
        }
        self.prune_expired(now_ms);
        let entry = self.entries.get_mut(&(peer, key, request_id))?;
        if entry.owner_epoch == active_epoch
            && entry.carrier_did == carrier_did
            && entry.baseline_digest == baseline_digest
            && !entry.cooldown_cleared
            && entry.token.is_transmitted()
        {
            entry.cooldown_cleared = true;
            return Some(entry.token.id);
        }
        None
    }

    /// Return the authorized `carrier_did` for `(peer, key, request_id)` iff an unexpired,
    /// transmitted authorization matches `owner_epoch`, marking it `answered` and assuming
    /// [`Self::prune_expired`] was already called for the current batch.
    fn authorize_offer_pruned(
        &mut self,
        peer: Did,
        key: Did,
        request_id: u64,
        owner_epoch: u64,
    ) -> Option<Did> {
        if request_id == 0 {
            return None;
        }
        let entry = self.entries.get_mut(&(peer, key, request_id))?;
        if entry.owner_epoch == owner_epoch && entry.token.is_transmitted() {
            entry.answered = true;
            return Some(entry.carrier_did);
        }
        None
    }

    /// Return the authorized `carrier_did` for `(peer, key)` after pruning expired entries.
    #[cfg(all(test, not(target_family = "wasm")))]
    fn authorize_offer(
        &mut self,
        peer: Did,
        key: Did,
        request_id: u64,
        owner_epoch: u64,
        now_ms: u128,
    ) -> Option<Did> {
        self.prune_expired(now_ms);
        self.authorize_offer_pruned(peer, key, request_id, owner_epoch)
    }

    /// Mark `(peer, carrier_did)` (at `placement_key`) to omit its delta summary on the next
    /// outbound reconcile request (forcing a full `AdditiveRepair` pull), bounded strictly to
    /// [`MAX_FORCE_FULL_KEYS`].
    fn mark_force_full(&mut self, peer: Did, carrier_did: Did, placement_key: Did) {
        self.prune_fulfilled_force_full();
        self.next_gen = self.next_gen.wrapping_add(1);
        let generation = self.next_gen;
        self.force_full_next
            .insert((peer, carrier_did), ForceFullEntry {
                placement_key,
                generation,
                fulfilling_token: None,
            });
        while self.force_full_next.len() > MAX_FORCE_FULL_KEYS {
            let Some(oldest) = self
                .force_full_next
                .iter()
                .min_by_key(|(_, entry)| entry.generation)
                .map(|(&slot, _)| slot)
            else {
                break;
            };
            self.force_full_next.remove(&oldest);
        }
    }

    /// Remove any `force_full_next` entries whose fulfilling outbound full request was admitted.
    fn prune_fulfilled_force_full(&mut self) {
        self.force_full_next.retain(|_, entry| {
            !entry
                .fulfilling_token
                .as_ref()
                .is_some_and(|t| t.is_admitted() && !t.is_cancelled())
        });
    }

    /// Return whether `(peer, carrier_did)` must force a full `AdditiveRepair` pull.
    fn is_force_full(&mut self, peer: Did, carrier_did: Did) -> bool {
        self.prune_fulfilled_force_full();
        self.force_full_next.contains_key(&(peer, carrier_did))
    }

    /// Attach a fulfilling outbound full-request `token` to active `force_full_next` markers
    /// whose carrier was skipped from summaries OR whose `placement_key` was requested in full
    /// via `wanted_keys` without a delta summary (e.g. beyond the 32-summary cap or evicted).
    fn bind_force_full_for_wanted_keys(
        &mut self,
        peer: Did,
        forced_carriers: &[Did],
        wanted_keys: &[Did],
        summarized_keys: &BTreeSet<Did>,
        token: &Arc<SendAdmissionToken>,
    ) {
        if token.is_cancelled() || self.force_full_next.is_empty() {
            return;
        }
        self.prune_fulfilled_force_full();
        for &carrier_did in forced_carriers {
            if let Some(entry) = self.force_full_next.get_mut(&(peer, carrier_did)) {
                entry.fulfilling_token = Some(Arc::clone(token));
            }
        }
        if wanted_keys.is_empty() || self.force_full_next.is_empty() {
            return;
        }
        let unsummarized_wanted: BTreeSet<Did> = wanted_keys
            .iter()
            .copied()
            .filter(|k| !summarized_keys.contains(k))
            .collect();
        if unsummarized_wanted.is_empty() {
            return;
        }
        for (&(entry_peer, _), entry) in &mut self.force_full_next {
            if entry_peer == peer && unsummarized_wanted.contains(&entry.placement_key) {
                entry.fulfilling_token = Some(Arc::clone(token));
            }
        }
    }
}

impl PeerRing {
    /// Lock the bounded delta-request authorization table.
    fn lock_delta_auth(&self) -> Result<std::sync::MutexGuard<'_, DeltaReverseAuth>> {
        self.delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)
    }

    /// Purge all delta authorizations and forced full-pull markers for transitioned `peers`
    /// during topology epoch bumps (#1467).
    pub(super) fn clear_delta_reverse_peers(&self, peers: &BTreeSet<Did>) -> Result<()> {
        self.lock_delta_auth()?.clear_peers(peers);
        Ok(())
    }

    /// Build bounded, clock-fenced [`DeltaSummaries`] for at most
    /// [`MAX_DELTA_SUMMARIES_PER_REQUEST`] candidate `EntryKind::Data` placements in `keys` (#1467).
    ///
    /// Returns `(summaries, baselines, forced_full_carriers)`. Carriers marked `force_full_next`
    /// are omitted from `summaries` without clearing their marker; callers bind the outbound
    /// [`SendAdmissionToken`] via [`Self::bind_force_full_for_wanted_keys`] once dispatched.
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
        // Prune expired authorizations once on the elapsed clock before checking `is_force_full`
        // so unanswered slow-link requests immediately fall back to full repair on this round.
        let auth_now_ms = self.delta_auth_elapsed_ms(now_ms)?;
        self.lock_delta_auth()?.prune_expired(auth_now_ms);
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
            if self.is_force_full(peer, elem.did)? {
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

    /// Return whether `(peer, carrier_did)` must force a full `AdditiveRepair` pull.
    pub(crate) fn is_force_full(&self, peer: Did, carrier_did: Did) -> Result<bool> {
        Ok(self.lock_delta_auth()?.is_force_full(peer, carrier_did))
    }

    /// Bind an outbound full-request `token` to pending `force_full_next` markers for
    /// `(peer, forced_carriers)` and any marker whose `placement_key` was requested in full via
    /// `wanted_keys` without a delta summary, so they clear once `token` is wire-admitted (#1467).
    pub(crate) fn bind_force_full_for_wanted_keys(
        &self,
        peer: Did,
        forced_carriers: &[Did],
        wanted_keys: &[Did],
        summarized_keys: &BTreeSet<Did>,
        token: &Arc<SendAdmissionToken>,
    ) -> Result<()> {
        if (forced_carriers.is_empty() && wanted_keys.is_empty()) || token.is_cancelled() {
            return Ok(());
        }
        self.lock_delta_auth()?.bind_force_full_for_wanted_keys(
            peer,
            forced_carriers,
            wanted_keys,
            summarized_keys,
            token,
        );
        Ok(())
    }

    /// Advance and read the monotonic elapsed cooldown clock (ms) for delta authorization TTL
    /// recording and pruning, immune to forward wall-clock jumps that affect retention epochs.
    fn delta_auth_elapsed_ms(&self, now_ms: u128) -> Result<u128> {
        let sample = self.cooldown_clock_reading(now_ms);
        Ok(self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .elapsed_clock
            .advance(sample))
    }

    /// Record that an outbound [`EntrySyncReport::ReconcileDeltaRequest`] carrying
    /// `(key, carrier_did, baseline_digest)` summaries was queued under `token` for `peer` at
    /// `owner_epoch`; eligibility takes effect once `token.is_transmitted()` holds.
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
        let auth_now_ms = self.delta_auth_elapsed_ms(now_ms)?;
        self.lock_delta_auth()?
            .authorize(peer, keys, owner_epoch, token, auth_now_ms);
        Ok(())
    }

    /// Atomically verify under ONE `storage_transition` lock that the local complete carrier at
    /// `key` still has an intact live element side AND matches the exact 32-byte `baseline_digest`
    /// echoed by `StorageSyncPurpose::DeltaRepair(baseline_digest, request_id)`, then join
    /// `admitted` under that same lock (#1467).
    ///
    /// On mismatch for a correlated active request, rejects without persisting, clears only the
    /// originating request's cooldown, and marks `(sender, carrier_did)` for a full pull on the
    /// next reconcile sketch.
    pub(crate) async fn join_admitted_delta_entry(
        &self,
        now_ms: u128,
        sender: Did,
        key: Did,
        baseline: ([u8; 32], u64),
        admitted: AdmittedEntry,
        introducer: Principal,
    ) -> Result<Option<Entry>> {
        let (baseline_digest, request_id) = baseline;
        // `DeltaRepair` is strictly defined for `EntryKind::Data` carriers; reject malformed
        // non-Data carriers (e.g. `RelayInbox`) so unchecked `responder_digest` values can never
        // persist or poison dominance bookkeeping.
        if admitted.kind() != EntryKind::Data {
            return Ok(None);
        }
        let carrier_did = admitted.as_entry().did;
        // Reject unsolicited, stale-epoch, or expired delta replies BEFORE acquiring the global
        // `storage_transition` lock or reading and hashing large local carriers.
        let pre_epoch = self.active_peer_topology_epoch(sender)?;
        let pre_auth_now_ms = self.delta_auth_elapsed_ms(now_ms)?;
        if !self.is_delta_request_authorized(
            sender,
            key,
            carrier_did,
            (baseline_digest, request_id),
            pre_epoch,
            pre_auth_now_ms,
        )? {
            return Ok(None);
        }
        let store = self.carrier_store_for_write(EntryKind::Data)?;
        let slot = StorageKey::new(EntryKind::Data, key);
        let slot_key = slot.to_string();
        let _transition = crate::utils::SlowLockGuard::acquire(
            "PeerRing::storage_transition",
            self.storage_transition.lock(),
        )
        .await;
        let (verified_baseline, read_now_ms) = self
            .verify_local_delta_baseline(
                &store,
                &slot_key,
                key,
                carrier_did,
                baseline_digest,
                now_ms,
            )
            .await?;
        let active_epoch = self.active_peer_topology_epoch(sender)?;
        let auth_now_ms = self.delta_auth_elapsed_ms(now_ms)?;
        let Some(verified_baseline) = verified_baseline else {
            self.record_delta_baseline_mismatch(
                sender,
                key,
                carrier_did,
                (baseline_digest, request_id),
                active_epoch,
                auth_now_ms,
            )?;
            return Ok(None);
        };
        // Revalidate authorization AFTER waiting on `storage_transition` and backend reads so a
        // peer transition during the wait never persists a revoked reply. Mark `answered` only
        // AFTER `store.put` succeeds so failed writes still trigger full-pull fallback on expiry.
        if !self.is_delta_request_authorized(
            sender,
            key,
            carrier_did,
            (baseline_digest, request_id),
            active_epoch,
            auth_now_ms,
        )? {
            return Ok(None);
        }
        let stored = Self::persist_verified_delta_join(
            &store,
            &slot_key,
            verified_baseline,
            admitted,
            introducer,
            read_now_ms,
        )
        .await?;
        self.lock_delta_auth()?
            .mark_request_answered(sender, key, request_id);
        self.observe_admitted_entry_hlc(&stored);
        self.note_storage_custody_write(slot)?;
        Ok(Some(stored))
    }

    /// Pre-check whether an inbound `DeltaRepair` for `(sender, key, carrier_did, baseline)` has
    /// an active transmitted authorization BEFORE cloning or verifying cryptographic proofs (#1467).
    pub(crate) fn is_delta_reply_authorized(
        &self,
        sender: Did,
        key: Did,
        carrier_did: Did,
        baseline: ([u8; 32], u64),
        now_ms: u128,
    ) -> Result<bool> {
        let active_epoch = self.active_peer_topology_epoch(sender)?;
        let auth_now_ms = self.delta_auth_elapsed_ms(now_ms)?;
        self.is_delta_request_authorized(
            sender,
            key,
            carrier_did,
            baseline,
            active_epoch,
            auth_now_ms,
        )
    }

    /// Settle transmitted delta requests for `(peer, key, carrier_did)` whose `baseline_digest`
    /// was superseded by `stored_digest` after persisting a full `AdditiveRepair` from `peer`.
    pub(crate) fn mark_delta_requests_answered_for_carrier(
        &self,
        peer: Did,
        key: Did,
        carrier_did: Did,
        stored_digest: [u8; 32],
    ) -> Result<()> {
        self.lock_delta_auth()?
            .mark_answered_for_carrier(peer, key, carrier_did, stored_digest);
        Ok(())
    }

    /// Check whether `(sender, key, baseline)` matches an active, unexpired, transmitted request.
    fn is_delta_request_authorized(
        &self,
        sender: Did,
        key: Did,
        carrier_did: Did,
        baseline: ([u8; 32], u64),
        active_epoch: Option<u64>,
        auth_now_ms: u128,
    ) -> Result<bool> {
        Ok(self.lock_delta_auth()?.has_matching_transmitted_request(
            sender,
            key,
            carrier_did,
            baseline,
            active_epoch,
            auth_now_ms,
        ))
    }

    /// Read and verify the local baseline carrier under the caller's `storage_transition` lock,
    /// resampling the live epoch clock AFTER backend reads so expiry during lock wait is caught.
    async fn verify_local_delta_baseline(
        &self,
        store: &super::super::carrier_store::CarrierStore<'_>,
        slot_key: &str,
        key: Did,
        carrier_did: Did,
        baseline_digest: [u8; 32],
        now_ms: u128,
    ) -> Result<(Option<Entry>, u128)> {
        let existing_elem = self.storage.get(slot_key).await?;
        let complete = match &existing_elem {
            Some(elem) if elem.did == carrier_did => store.get(slot_key).await?,
            _ => None,
        };
        let read_now_ms = self.read_epoch_ms_for(now_ms.max(self.clock.now_ms()));
        let verified = match (existing_elem, complete) {
            (Some(elem), Some(full)) if elem.is_live_at(read_now_ms) && elem.did == carrier_did => {
                // Check the O(1) summary element/proof budget BEFORE calling `retired_at()` or
                // hashing under the global `storage_transition` lock: an over-budget carrier
                // cannot match the bounded summary baseline and falls back to full pull.
                if full.exceeds_delta_summary_budget() {
                    None
                } else {
                    let retired_complete = full.retired_at(read_now_ms);
                    (ReconcileItem::of_entry(key, &retired_complete)?.digest == baseline_digest)
                        .then_some(retired_complete)
                }
            }
            _ => None,
        };
        Ok((verified, read_now_ms))
    }

    /// On a correlated baseline mismatch, clear only the originating request's pull cooldown and
    /// schedule a bounded `force_full_next` retry (#1467).
    fn record_delta_baseline_mismatch(
        &self,
        sender: Did,
        key: Did,
        carrier_did: Did,
        baseline: ([u8; 32], u64),
        active_epoch: Option<u64>,
        auth_now_ms: u128,
    ) -> Result<()> {
        let matching_send_id = {
            let mut auth = self
                .delta_reverse_auth
                .lock()
                .map_err(|_| Error::LockPoisoned)?;
            let send_id = auth.take_matching_cooldown_send_id(
                sender,
                key,
                carrier_did,
                baseline,
                active_epoch,
                auth_now_ms,
            );
            if send_id.is_some() {
                auth.mark_force_full(sender, carrier_did, key);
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
        Ok(())
    }

    /// Join `admitted` onto the already-verified, projected `baseline` under the caller's
    /// `storage_transition` lock and persist without re-reading `store` (#1467).
    async fn persist_verified_delta_join(
        store: &super::super::carrier_store::CarrierStore<'_>,
        slot_key: &str,
        baseline: Entry,
        admitted: AdmittedEntry,
        introducer: Principal,
        read_now_ms: u128,
    ) -> Result<Entry> {
        let admitted = admitted.into_entry();
        if store.enforces_data_provenance(admitted.kind) {
            admitted.validate_data_sync_on_local(Some(&baseline))?;
        }
        let joined = baseline.join(admitted)?.retired_at(read_now_ms);
        if store.enforces_data_provenance(joined.kind) && joined.has_unproven_data_removals() {
            return Err(Error::DataEntryWriteUnauthorized);
        }
        joined.check_tombstone_bound()?;
        store
            .put(slot_key, &joined, introducer, read_now_ms)
            .await?;
        Ok(joined)
    }

    /// Snapshot only the authorized, clock-fenced `EntryKind::Data` placements matching their
    /// original summarized `carrier_did` for answering an inbound `DeltaReverseOffer` (#1467).
    pub(crate) async fn snapshot_for_delta_reverse_offer(
        &self,
        peer: Did,
        requested: &[(Did, u64)],
        redundancy: u16,
        pre_connection_guard: &PeerTransitionGuard,
        now_ms: u128,
    ) -> Result<Option<(BTreeMap<Did, Entry>, StorageTargetSnapshot, u64)>> {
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
        let auth_now_ms = self.delta_auth_elapsed_ms(now_ms)?;
        let authorized_keys: Vec<(Did, Did)> = {
            let mut auth = self
                .delta_reverse_auth
                .lock()
                .map_err(|_| Error::LockPoisoned)?;
            auth.prune_expired(auth_now_ms);
            requested
                .iter()
                .filter_map(|&(key, req_id)| {
                    auth.authorize_offer_pruned(peer, key, req_id, owner_epoch)
                        .map(|carrier_did| (key, carrier_did))
                })
                .collect()
        };
        if authorized_keys.is_empty() || pre_connection_guard.is_invalidated() {
            return Ok(None);
        }
        let snapshot = self.storage_target_snapshot()?;
        let effective = if !snapshot.knows_vnode_owner(peer) {
            snapshot.with_vnode_peer(peer)
        } else {
            snapshot
        };
        // Pre-filter cooled-down carriers under one cooldown lock before reading/cloning large
        // full carriers from storage; dispatch still reserves push cooldowns atomically.
        let authorized_keys = self.filter_uncooled_reverse_carriers(
            peer,
            authorized_keys,
            redundancy,
            &effective,
            now_ms,
        )?;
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
        Ok(Some((by_placement, effective, owner_epoch)))
    }

    /// Filter `authorized_keys` to carriers that have at least one direct remote placement on
    /// `peer` not currently suppressed by `PEER_ENTRY_PUSH_COOLDOWN_MS` (#1467).
    ///
    /// Computes peer-owned placement candidates from the immutable `effective` snapshot OUTSIDE
    /// the shared `reconcile_cooldowns` mutex so `rotate_affine` and key hashing never block
    /// unrelated peer-epoch checks or send completions.
    fn filter_uncooled_reverse_carriers(
        &self,
        peer: Did,
        authorized_keys: Vec<(Did, Did)>,
        redundancy: u16,
        effective: &StorageTargetSnapshot,
        now_ms: u128,
    ) -> Result<Vec<(Did, Did)>> {
        let peer_target = StorageSyncTarget::Remote(StorageSyncDestination::PhysicalOwner(peer));
        let mut carrier_cooldown_keys: BTreeMap<Did, Vec<Did>> = BTreeMap::new();
        for &(_, expected_carrier_did) in &authorized_keys {
            if carrier_cooldown_keys.contains_key(&expected_carrier_did) {
                continue;
            }
            let keys: Vec<Did> = expected_carrier_did
                .rotate_affine(redundancy)?
                .into_iter()
                .filter(|&remote_key| effective.target_for(remote_key) == peer_target)
                .map(|remote_key| carrier_push_cooldown_key(remote_key, expected_carrier_did))
                .collect();
            carrier_cooldown_keys.insert(expected_carrier_did, keys);
        }
        let sample = self.cooldown_clock_reading(now_ms);
        let mut cooldowns = self
            .reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        let elapsed_now_ms = cooldowns.elapsed_clock.advance(sample);
        let current_epoch = cooldowns.active_peer_epoch(peer);
        let mut carrier_has_uncooled: BTreeMap<Did, bool> = BTreeMap::new();
        for (carrier_did, cooldown_keys) in &carrier_cooldown_keys {
            let uncooled = cooldown_keys.iter().any(|&cooldown_key| {
                !current_epoch.is_some_and(|epoch| {
                    let peer_epochs = &cooldowns.peer_epochs;
                    cooldowns.peer_entry_pushes.is_active(
                        peer,
                        cooldown_key,
                        elapsed_now_ms,
                        epoch,
                        None,
                        |p| peer_epochs.get(&p).copied(),
                    )
                })
            });
            carrier_has_uncooled.insert(*carrier_did, uncooled);
        }
        drop(cooldowns);
        Ok(authorized_keys
            .into_iter()
            .filter(|(_, carrier_did)| {
                carrier_has_uncooled
                    .get(carrier_did)
                    .copied()
                    .unwrap_or(false)
            })
            .collect())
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

    fn signed_data_entry(topic: &str, payload: &[u8], now_ms: u128, ttl_ms: u64) -> Result<Entry> {
        let key = SecretKey::random();
        let actor: Did = key.address().into();
        let session = DelegateeKey::new_with_seckey_at(&key, u64::MAX / 2, 0)?;
        let op = EntryOperation::Extend(Entry::new(
            Entry::gen_did(topic)?,
            vec![Bytes::copy_from_slice(payload)],
            EntryKind::Data,
        ))
        .stamped(now_ms, actor)?
        .with_author_proofs(actor, MessageSigner::new(&session, TEST_NET), now_ms)?;
        match op {
            EntryOperation::Extend(mut entry) => {
                entry.expires_at_ms = Some(now_ms.saturating_add(u128::from(ttl_ms)));
                Ok(entry)
            }
            _ => unreachable!("extend stays extend"),
        }
    }

    #[tokio::test]
    async fn test_snapshot_for_delta_reverse_offer_requires_transmitted_token_and_fences_clock(
    ) -> Result<()> {
        let local_did = Did::from(0x10_u32);
        let peer_did = Did::from(0x20_u32);
        let ring = Arc::new(
            PeerRing::new_with_storage_finger_table_size_and_virtual_nodes(
                local_did,
                3,
                Box::new(crate::storage::MemStorage::new()),
                crate::dht::DEFAULT_FINGER_TABLE_SIZE,
                crate::dht::VirtualNodeConfig::new(TEST_NET, 16),
            ),
        );
        let entry = signed_data_entry("delta-reverse-auth", b"live-item", BASE_MS, 10_000)?;
        let key = entry.did;
        let expires_at_ms = entry.expires_at_ms.expect("stamped entry has expiry");
        let admitted = entry.validate_admissible_at(BASE_MS, TEST_NET)?;
        ring.join_admitted_storage_entry(BASE_MS, key, admitted, Principal::Local)
            .await?;

        // 1. Unsolicited offer from unknown peer is rejected with zero epoch allocation.
        let guard = ring.watch_peer_transitions(peer_did)?;
        assert!(ring
            .snapshot_for_delta_reverse_offer(peer_did, &[(key, 1)], 3, &guard, BASE_MS + 1_000)
            .await?
            .is_none());
        assert_eq!(ring.active_peer_topology_epoch(peer_did)?, None);

        // 2. Untransmitted token (queued but not claimed) must NOT authorize reverse offers.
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
                &[(key, token.id)],
                3,
                &guard_unadmitted,
                BASE_MS + 1_500,
            )
            .await?
            .is_none());

        // 3. Once `FIRST_FRAME_CLAIMED`, wrong request_id is rejected; matching request_id works
        //    even after an overlapping retry (untransmitted or cancelled) is authorized for the
        //    same `(peer, key)`.
        assert_eq!(token.try_claim_first_frame(), Some(true));
        let retry_tok = Arc::new(SendAdmissionToken::for_peer_epoch(peer_did, owner_epoch));
        ring.authorize_delta_reverse_keys(
            peer_did,
            &baselines,
            owner_epoch,
            &retry_tok,
            BASE_MS + 1_900,
        )?;
        retry_tok.mark_cancelled();
        let guard2 = ring.watch_peer_transitions(peer_did)?;
        assert!(ring
            .snapshot_for_delta_reverse_offer(
                peer_did,
                &[(key, token.id + 1)],
                3,
                &guard2,
                BASE_MS + 2_000,
            )
            .await?
            .is_none());
        let snap = ring
            .snapshot_for_delta_reverse_offer(
                peer_did,
                &[(key, token.id), (Did::from(0x99_u32), token.id)],
                3,
                &guard2,
                BASE_MS + 2_000,
            )
            .await?
            .expect("transmitted delta request must authorize matching key and request_id");
        assert_eq!(snap.0.len(), 1);
        assert!(snap.0.contains_key(&key));
        assert_eq!(snap.2, owner_epoch);

        // 3b. When every remote target placement for `key` is already in push cooldown,
        //     `snapshot_for_delta_reverse_offer` short-circuits before reading/cloning storage.
        let peer_target =
            StorageSyncTarget::Remote(StorageSyncDestination::PhysicalOwner(peer_did));
        let cooled_keys: Vec<Did> = key
            .rotate_affine(3)?
            .into_iter()
            .filter(|&k| snap.1.target_for(k) == peer_target)
            .map(|k| carrier_push_cooldown_key(k, key))
            .collect();
        assert!(!cooled_keys.is_empty());
        let push_tok = Arc::new(SendAdmissionToken::for_direct_reverse_push(
            peer_did,
            owner_epoch,
        ));
        {
            let _rollback = ring.detached_send_watch_guard(
                peer_did,
                uuid::Uuid::nil(),
                Some(Arc::clone(&push_tok)),
            );
            let reserved = ring.filter_and_reserve_peer_entry_pushes(
                peer_did,
                &cooled_keys,
                BASE_MS + 2_000,
                owner_epoch,
                &push_tok,
            )?;
            assert_eq!(reserved.len(), cooled_keys.len());
            assert!(ring
                .snapshot_for_delta_reverse_offer(
                    peer_did,
                    &[(key, token.id)],
                    3,
                    &guard2,
                    BASE_MS + 2_100,
                )
                .await?
                .is_none());
        }
        assert!(ring
            .snapshot_for_delta_reverse_offer(
                peer_did,
                &[(key, token.id)],
                3,
                &guard2,
                BASE_MS + 2_200,
            )
            .await?
            .is_some());

        // 4. Advance monotonic read floor past expiry; auth stays active on elapsed clock while
        //    storage read returns None.
        let past_expiry = expires_at_ms + 1_000;
        let _ = ring.read_epoch_ms_for(past_expiry);
        let auth_now_ms = ring.delta_auth_elapsed_ms(BASE_MS + 2_500)?;
        assert_eq!(
            ring.delta_reverse_auth
                .lock()
                .map_err(|_| Error::LockPoisoned)?
                .authorize_offer(peer_did, key, token.id, owner_epoch, auth_now_ms),
            Some(key)
        );
        let guard3 = ring.watch_peer_transitions(peer_did)?;
        assert!(ring
            .snapshot_for_delta_reverse_offer(
                peer_did,
                &[(key, token.id)],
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
            .authorize_offer(peer_did, key, token.id, owner_epoch, auth_now_ms)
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

        // 1. Stale forward response (`pending_tok.id + 999`) or wrong carrier DID must NOT clear
        //    cooldown, NOT mark `force_full`, and NOT prune `newer_tok`.
        let delta_c = signed_data_entry(topic, b"elem-c", BASE_MS + 1_000, 60_000)?;
        let wrong_carrier = signed_data_entry("other-topic", b"elem-x", BASE_MS + 1_000, 60_000)?;
        assert!(ring
            .join_admitted_delta_entry(
                BASE_MS + 1_000,
                sender,
                key,
                (advertised_digest, pending_tok.id + 999),
                delta_c
                    .clone()
                    .validate_admissible_at(BASE_MS + 1_000, TEST_NET)?,
                Principal::Local,
            )
            .await?
            .is_none());
        assert!(ring
            .join_admitted_delta_entry(
                BASE_MS + 1_000,
                sender,
                key,
                (advertised_digest, pending_tok.id),
                wrong_carrier.validate_admissible_at(BASE_MS + 1_000, TEST_NET)?,
                Principal::Local,
            )
            .await?
            .is_none());
        assert!(ring.is_divergent_reconcile_pull_cooled_down(
            sender,
            key,
            None,
            BASE_MS + 1_000
        )?);
        assert!(!ring.is_force_full(sender, delta_c.did)?);
        let auth_now_ms = ring.delta_auth_elapsed_ms(BASE_MS + 1_000)?;
        assert_eq!(
            ring.delta_reverse_auth
                .lock()
                .map_err(|_| Error::LockPoisoned)?
                .authorize_offer(sender, other_key, newer_tok.id, owner_epoch, auth_now_ms),
            Some(other_key)
        );

        // 2. Matching forward mismatch clears ONLY `pending_tok`'s cooldown and marks `force_full`.
        assert!(ring
            .join_admitted_delta_entry(
                BASE_MS + 1_000,
                sender,
                key,
                (advertised_digest, pending_tok.id),
                delta_c
                    .clone()
                    .validate_admissible_at(BASE_MS + 1_000, TEST_NET)?,
                Principal::Local,
            )
            .await?
            .is_none());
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

        // 3. `force_full` survives cancelled dispatches and clears only after wire admission,
        //    including when fulfilled via unsummarized `wanted_keys` (e.g. beyond the 32-key cap).
        let (empty_summaries, _baselines, forced_carriers) = ring
            .delta_summaries_for_keys(sender, &[key], 2, BASE_MS + 1_100)
            .await?;
        assert!(empty_summaries.is_empty());
        assert_eq!(forced_carriers, vec![delta_c.did]);
        let cancelled_tok = Arc::new(SendAdmissionToken::for_peer_epoch(sender, owner_epoch));
        ring.bind_force_full_for_wanted_keys(
            sender,
            &forced_carriers,
            &[key],
            &BTreeSet::new(),
            &cancelled_tok,
        )?;
        cancelled_tok.mark_cancelled();
        assert!(ring.is_force_full(sender, delta_c.did)?);
        let admitted_tok = Arc::new(SendAdmissionToken::for_peer_epoch(sender, owner_epoch));
        // Even with empty `forced_carriers` (simulating eviction or >32-key summary cap),
        // requesting `key` unsummarized in `wanted_keys` binds and settles the marker.
        ring.bind_force_full_for_wanted_keys(sender, &[], &[key], &BTreeSet::new(), &admitted_tok)?;
        admitted_tok.mark_admitted();
        assert!(!ring.is_force_full(sender, delta_c.did)?);

        // 4. Exact baseline digest with a matching transmitted authorization succeeds and joins
        //    `elem-c` into `elem-a`.
        let exact_tok = Arc::new(SendAdmissionToken::for_peer_epoch(sender, owner_epoch));
        exact_tok.mark_admitted();
        ring.authorize_delta_reverse_keys(
            sender,
            &[(key, key, exact_digest)],
            owner_epoch,
            &exact_tok,
            BASE_MS + 1_150,
        )?;
        let joined = ring
            .join_admitted_delta_entry(
                BASE_MS + 1_200,
                sender,
                key,
                (exact_digest, exact_tok.id),
                delta_c
                    .clone()
                    .validate_admissible_at(BASE_MS + 1_200, TEST_NET)?,
                Principal::Local,
            )
            .await?
            .expect("exact baseline digest must persist delta");
        assert_eq!(joined.data.len(), 2);

        // 5. ManualClock regression: authorize the exact post-join digest at `BASE_MS + 50_000`
        //    (so the 60 s authorization stays live until `BASE_MS + 110_000`), then advance
        //    `ManualClock` to `BASE_MS + 65_000` (past `joined`'s 60 s expiry at `BASE_MS + 60_000`)
        //    while passing a pre-expiry `now_ms`; live clock resample must reject solely due to
        //    baseline expiry while authorization remains live.
        let post_join_digest = ReconcileItem::of_entry(key, &joined)?.digest;
        clock.set(BASE_MS + 50_000);
        let post_tok = Arc::new(SendAdmissionToken::for_peer_epoch(sender, owner_epoch));
        post_tok.mark_admitted();
        ring.authorize_delta_reverse_keys(
            sender,
            &[(key, key, post_join_digest)],
            owner_epoch,
            &post_tok,
            BASE_MS + 50_000,
        )?;
        clock.set(BASE_MS + 65_000);
        let delta_d = signed_data_entry(topic, b"elem-d", BASE_MS + 50_000, 120_000)?;
        assert!(ring
            .join_admitted_delta_entry(
                BASE_MS + 50_000,
                sender,
                key,
                (post_join_digest, post_tok.id),
                delta_d.validate_admissible_at(BASE_MS + 50_000, TEST_NET)?,
                Principal::Local,
            )
            .await?
            .is_none());
        let post_auth_ms = ring.delta_auth_elapsed_ms(BASE_MS + 65_000)?;
        assert!(ring
            .delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .has_matching_transmitted_request(
                sender,
                key,
                key,
                (post_join_digest, post_tok.id),
                Some(owner_epoch),
                post_auth_ms,
            ));

        // 6. Unanswered transmitted request expiry automatically schedules `force_full_next` on
        //    the next `delta_summaries_for_keys` call (without calling `prune_expired` directly).
        let slow_entry = signed_data_entry("slow-link-topic", b"slow", BASE_MS + 65_000, 180_000)?;
        let slow_carrier = slow_entry.did;
        ring.join_admitted_storage_entry(
            BASE_MS + 65_000,
            slow_carrier,
            slow_entry.validate_admissible_at(BASE_MS + 65_000, TEST_NET)?,
            Principal::Local,
        )
        .await?;
        let slow_tok = Arc::new(SendAdmissionToken::for_peer_epoch(sender, owner_epoch));
        slow_tok.mark_admitted();
        ring.authorize_delta_reverse_keys(
            sender,
            &[(slow_carrier, slow_carrier, [0x55; 32])],
            owner_epoch,
            &slow_tok,
            BASE_MS + 65_000,
        )?;
        assert!(!ring.is_force_full(sender, slow_carrier)?);
        let after_ttl_wall = BASE_MS + 65_000 + DELTA_REVERSE_AUTH_TTL_MS;
        clock.set(after_ttl_wall);
        let (slow_summaries, _, slow_forced) = ring
            .delta_summaries_for_keys(sender, &[slow_carrier], 9, after_ttl_wall)
            .await?;
        assert!(slow_summaries.is_empty());
        assert_eq!(slow_forced, vec![slow_carrier]);
        assert!(ring.is_force_full(sender, slow_carrier)?);

        // 7. Peer transition while another writer holds `storage_transition` must reject a
        //    matching-baseline delta reply on post-lock revalidation (with ManualClock kept
        //    well within the baseline's 60 s lifetime).
        let lock_clock = Arc::new(crate::utils::ManualClock::new(BASE_MS + 200));
        let lock_ring = Arc::new(
            PeerRing::new_with_storage(
                Did::from(0x33_u32),
                3,
                Box::new(crate::storage::MemStorage::new()),
            )
            .with_clock(lock_clock),
        );
        let lock_base = signed_data_entry("delta-lock-race", b"v1", BASE_MS, 60_000)?;
        let lock_key = lock_base.did;
        lock_ring
            .join_admitted_storage_entry(
                BASE_MS,
                lock_key,
                lock_base.validate_admissible_at(BASE_MS, TEST_NET)?,
                Principal::Local,
            )
            .await?;
        let (lock_summaries, _, _) = lock_ring
            .delta_summaries_for_keys(sender, &[lock_key], 1, BASE_MS + 100)
            .await?;
        let lock_digest = lock_summaries
            .get(lock_key)
            .expect("summary")
            .baseline_digest;
        let lock_epoch = lock_ring.peer_topology_epoch(sender)?;
        let lock_tok = Arc::new(SendAdmissionToken::for_peer_epoch(sender, lock_epoch));
        lock_tok.mark_admitted();
        lock_ring.authorize_delta_reverse_keys(
            sender,
            &[(lock_key, lock_key, lock_digest)],
            lock_epoch,
            &lock_tok,
            BASE_MS + 100,
        )?;
        let lock_delta = signed_data_entry("delta-lock-race", b"v2", BASE_MS + 200, 60_000)?
            .validate_admissible_at(BASE_MS + 200, TEST_NET)?;
        let held_guard = lock_ring.storage_transition.lock().await;
        let join_task = {
            let r = Arc::clone(&lock_ring);
            tokio::spawn(async move {
                r.join_admitted_delta_entry(
                    BASE_MS + 200,
                    sender,
                    lock_key,
                    (lock_digest, lock_tok.id),
                    lock_delta,
                    Principal::Local,
                )
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        lock_ring.clear_delta_reverse_peers(&BTreeSet::from([sender]))?;
        drop(held_guard);
        assert!(join_task.await.expect("join task")?.is_none());
        Ok(())
    }
}
