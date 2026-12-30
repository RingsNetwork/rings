#![deny(missing_docs)]

//! Bounded, epoch-correlated delta-request authorization, exact baseline-digest delta join,
//! and forced full-retry tracking for `AffineStorage` element-level delta sync (#1467).

use std::collections::BTreeMap;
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
use crate::dht::storage::StorageTargetSnapshot;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::fair_admission::Principal;
use crate::message::yield_core_actor_step;

/// Maximum `(peer, placement_key)` reverse-delta authorizations retained simultaneously.
const MAX_DELTA_REVERSE_AUTH: usize = 512;
/// Maximum `(peer, placement_key)` forced full-retry markers retained simultaneously.
const MAX_FORCE_FULL_KEYS: usize = 256;
/// Lifetime (60 s) of one reverse-delta authorization after an admitted `ReconcileDeltaRequest`.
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

/// Direction of a forced full-carrier retry so outbound answers never satisfy an outstanding
/// forward pull requirement on concurrent bidirectional edges (#1467).
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum ForceFullDirection {
    /// Outbound `ReconcileDeltaRequest` must omit summary to pull a full `AdditiveRepair`.
    ForwardPull,
    /// Inbound `ReconcileDeltaRequest` answer must send a full `AdditiveRepair` to trigger a
    /// full reverse repair back to this node.
    ReverseAnswer,
}

/// One-shot full-recovery target for a rejected reverse `DeltaRepair` on an asymmetric edge (#1467).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ReverseFallbackTarget {
    /// Carrier DID (`entry.did`) being recovered.
    pub(crate) carrier_did: Did,
    /// All contributing peer placement keys for this carrier from the originating request.
    pub(crate) peer_keys: Vec<Did>,
    /// Peer's originating `request_id` authorizing a one-shot full-fallback `DeltaReverseOffer`.
    pub(crate) request_id: u64,
    /// Summarized baseline digests advertised by this offer, correlating reverse rejections.
    pub(crate) baseline_digests: Vec<[u8; 32]>,
    /// Peer topology epoch observed when the original reverse offer was sent, if any.
    pub(crate) owner_epoch: Option<u64>,
}

impl ReverseFallbackTarget {
    /// Build a one-shot full-fallback [`DeltaSummaries`] covering all contributing `peer_keys`.
    pub(crate) fn to_fallback_summaries(&self) -> Option<DeltaSummaries> {
        let items = self
            .peer_keys
            .iter()
            .map(|&k| EntryDeltaSummary::empty_fallback(k, self.request_id))
            .collect();
        DeltaSummaries::try_from_sorted(items)
    }
}

/// Outcome of attempting an exact-baseline `DeltaRepair` join (#1467).
#[derive(Debug)]
pub(crate) enum DeltaJoinOutcome {
    /// Baseline matched and the delta joined cleanly into `Entry`.
    Persisted(Box<Entry>),
    /// Baseline did not match; delta was dropped without persisting.
    Rejected,
    /// Reverse delta (`request_id == 0`) missed its baseline; caller should send a one-shot
    /// empty-slot `DeltaReverseOffer` for `ReverseFallbackTarget` to recover a full carrier even
    /// if the last local copy disappeared.
    RejectedReverseFallback(ReverseFallbackTarget),
}

/// Single authorized `(peer, placement_key)` reverse-delta slot bound to `owner_epoch`, its
/// advertised `baseline_digest`, and its outbound [`SendAdmissionToken`].
#[derive(Clone, Debug)]
struct DeltaReverseAuthEntry {
    /// Topology epoch of `peer` when the `ReconcileDeltaRequest` was dispatched.
    owner_epoch: u64,
    /// Monotonic clock reading (ms) when the record was created.
    recorded_at_ms: u128,
    /// Exact 32-byte baseline digest advertised in the originating `ReconcileDeltaRequest`.
    baseline_digest: [u8; 32],
    /// Whether this request's cooldown has already been invalidated on baseline mismatch.
    cooldown_cleared: bool,
    /// Whether this request's one-shot empty-slot full fallback has already been consumed.
    fallback_consumed: bool,
    /// Outbound send admission token: authorization requires `is_admitted() && !is_cancelled()`.
    token: Arc<SendAdmissionToken>,
}

/// Bounded reverse-fallback entry stored by a responder after emitting a `DeltaReverseOffer`.
#[derive(Clone, Debug)]
struct ReverseFallbackEntry {
    /// Monotonic insertion generation for exact bounded eviction.
    generation: u64,
    /// One-shot fallback coordinates echoed back on reverse-delta rejection.
    target: ReverseFallbackTarget,
    /// Outbound fallback-offer admission token; retained across backpressure/cancellation until
    /// `token.is_transmitted()` holds.
    fulfilling_token: Option<Arc<SendAdmissionToken>>,
}

/// Bounded forced full-retry marker for one `(peer, placement_key)` whose last `DeltaRepair`
/// missed its exact baseline digest.
///
/// Remains active across failed or cancelled dispatches until a fulfilling outbound full request
/// or full answer token is wire-admitted (`is_admitted() && !is_cancelled()`), or a full
/// `AdditiveRepair` is persisted for `(peer, placement_key)`.
#[derive(Clone, Debug)]
struct ForceFullEntry {
    /// Monotonic insertion generation for exact bounded eviction without stale deque entries.
    generation: u64,
    /// Outbound full-request or full-answer admission token fulfilling this retry, if queued.
    fulfilling_token: Option<Arc<SendAdmissionToken>>,
}

/// Bounded FIFO table correlating inbound [`EntrySync::DeltaReverseOffer`]s strictly with
/// wire-admitted [`EntrySyncReport::ReconcileDeltaRequest`]s and tracking per-key forced full
/// retries after rejected deltas (#1467).
#[derive(Debug, Default)]
pub(super) struct DeltaReverseAuth {
    /// Active `(peer, placement_key)` reverse-offer authorizations.
    entries: BTreeMap<(Did, Did), DeltaReverseAuthEntry>,
    /// FIFO insertion order for `entries`.
    order: VecDeque<(Did, Did)>,
    /// `(peer, carrier_did, direction)` triples whose last `DeltaRepair` was rejected due to
    /// baseline drift and whose next reconcile exchange in `direction` must force a full copy.
    force_full_next: BTreeMap<(Did, Did, ForceFullDirection), ForceFullEntry>,
    /// Monotonic generation counter for `force_full_next` and `pending_reverse_fallbacks` eviction.
    next_force_full_gen: u64,
    /// Bounded `(peer, carrier_did, request_id)` reverse-offer coordinates enabling immediate
    /// full recovery if a reverse `DeltaRepair` fails, preserved across overlapping requests and
    /// dispatch backpressure until the fallback offer is transmitted.
    pending_reverse_fallbacks: BTreeMap<(Did, Did, u64), ReverseFallbackEntry>,
}

impl DeltaReverseAuth {
    /// Evict expired or cancelled authorizations lazily at `now_ms`.
    ///
    /// Entries recorded strictly after `now_ms` (for example by a concurrent handler while an
    /// older join was awaiting storage I/O) have `now_ms.saturating_sub(recorded_at_ms) == 0`
    /// and are always preserved.
    fn prune_expired(&mut self, now_ms: u128) {
        self.entries.retain(|_, entry| {
            !entry.token.is_cancelled()
                && now_ms.saturating_sub(entry.recorded_at_ms) < DELTA_REVERSE_AUTH_TTL_MS
        });
        self.order.retain(|k| self.entries.contains_key(k));
    }

    /// Authorize `(peer, key)` at `owner_epoch` bound to `baseline_digest` and `token`.
    fn authorize(
        &mut self,
        peer: Did,
        keys: &[(Did, [u8; 32])],
        owner_epoch: u64,
        token: &Arc<SendAdmissionToken>,
        now_ms: u128,
    ) {
        self.prune_expired(now_ms);
        if token.is_cancelled() {
            return;
        }
        for &(key, baseline_digest) in keys {
            let slot = (peer, key);
            let existed = self
                .entries
                .insert(slot, DeltaReverseAuthEntry {
                    owner_epoch,
                    recorded_at_ms: now_ms,
                    baseline_digest,
                    cooldown_cleared: false,
                    fallback_consumed: false,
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

    /// Return the originating `send_id` for `(peer, key)` iff the active wire-admitted request
    /// matches both `request_id` (`token.id`) and `baseline_digest` and has not yet invalidated
    /// its cooldown, preventing stale delayed delta responses (even with an identical baseline)
    /// from clearing newer pull reservations.
    fn take_matching_cooldown_send_id(
        &mut self,
        peer: Did,
        key: Did,
        request_id: u64,
        baseline_digest: [u8; 32],
        now_ms: u128,
    ) -> Option<u64> {
        if request_id == 0 {
            return None;
        }
        self.prune_expired(now_ms);
        let entry = self.entries.get_mut(&(peer, key))?;
        if entry.token.id == request_id
            && entry.baseline_digest == baseline_digest
            && !entry.cooldown_cleared
            && entry.token.is_transmitted()
        {
            entry.cooldown_cleared = true;
            return Some(entry.token.id);
        }
        None
    }

    /// Return whether `(peer, key)` has an unexpired, wire-admitted, non-cancelled authorization
    /// matching both `owner_epoch` and `request_id` (`token.id`) for an inbound `DeltaReverseOffer`.
    ///
    /// When `is_empty_fallback` is `true`, atomically consumes the one-shot full-fallback slot so
    /// an empty-slot recovery offer can bypass push cooldown at most once per originating request.
    fn authorize_offer(
        &mut self,
        peer: Did,
        key: Did,
        request_id: u64,
        is_empty_fallback: bool,
        owner_epoch: u64,
        now_ms: u128,
    ) -> bool {
        if request_id == 0 {
            return false;
        }
        self.prune_expired(now_ms);
        let Some(entry) = self.entries.get_mut(&(peer, key)) else {
            return false;
        };
        if entry.owner_epoch != owner_epoch
            || entry.token.id != request_id
            || !entry.token.is_transmitted()
        {
            return false;
        }
        if is_empty_fallback {
            if entry.fallback_consumed {
                return false;
            }
            entry.fallback_consumed = true;
        }
        true
    }

    /// Record a bounded reverse-fallback target for `(peer, carrier_did, target.request_id)`.
    fn record_reverse_fallback(
        &mut self,
        peer: Did,
        carrier_did: Did,
        target: ReverseFallbackTarget,
    ) {
        if target.request_id == 0 {
            return;
        }
        self.prune_fulfilled_reverse_fallbacks();
        self.next_force_full_gen = self.next_force_full_gen.wrapping_add(1);
        let generation = self.next_force_full_gen;
        let key = (peer, carrier_did, target.request_id);
        self.pending_reverse_fallbacks
            .insert(key, ReverseFallbackEntry {
                generation,
                target,
                fulfilling_token: None,
            });
        while self.pending_reverse_fallbacks.len() > MAX_FORCE_FULL_KEYS {
            let Some(oldest) = self
                .pending_reverse_fallbacks
                .iter()
                .min_by_key(|(_, e)| e.generation)
                .map(|(&slot, _)| slot)
            else {
                break;
            };
            self.pending_reverse_fallbacks.remove(&oldest);
        }
    }

    /// Lazily remove reverse-fallback entries whose fallback offer has already been transmitted.
    fn prune_fulfilled_reverse_fallbacks(&mut self) {
        self.pending_reverse_fallbacks.retain(|_, entry| {
            !entry
                .fulfilling_token
                .as_ref()
                .is_some_and(|t| t.is_transmitted())
        });
    }

    /// Return the reverse-fallback target for `(peer, carrier_did, request_id)` iff its
    /// `baseline_digest` matches and no fallback offer has been transmitted yet (retaining the
    /// entry until [`Self::bind_reverse_fallback_token`] settles).
    fn matching_reverse_fallback(
        &mut self,
        peer: Did,
        carrier_did: Did,
        request_id: u64,
        baseline_digest: [u8; 32],
    ) -> Option<ReverseFallbackTarget> {
        if request_id == 0 {
            return None;
        }
        self.prune_fulfilled_reverse_fallbacks();
        let entry = self
            .pending_reverse_fallbacks
            .get(&(peer, carrier_did, request_id))?;
        if entry.target.baseline_digests.contains(&baseline_digest) {
            Some(entry.target.clone())
        } else {
            None
        }
    }

    /// Bind an outbound fallback-offer `token` to `(peer, carrier_did, request_id)` so it clears
    /// automatically once transmitted while remaining retryable on cancellation/backpressure.
    fn bind_reverse_fallback_token(
        &mut self,
        peer: Did,
        carrier_did: Did,
        request_id: u64,
        token: &Arc<SendAdmissionToken>,
    ) {
        if token.is_cancelled() {
            return;
        }
        self.prune_fulfilled_reverse_fallbacks();
        if let Some(entry) =
            self.pending_reverse_fallbacks
                .get_mut(&(peer, carrier_did, request_id))
        {
            entry.fulfilling_token = Some(Arc::clone(token));
        }
    }

    /// Mark `(peer, carrier_did, direction)` to force a full `AdditiveRepair` on the next
    /// reconcile exchange in `direction`, bounded strictly to [`MAX_FORCE_FULL_KEYS`].
    fn mark_force_full(&mut self, peer: Did, carrier_did: Did, direction: ForceFullDirection) {
        self.prune_fulfilled_force_full();
        self.next_force_full_gen = self.next_force_full_gen.wrapping_add(1);
        let generation = self.next_force_full_gen;
        self.force_full_next
            .insert((peer, carrier_did, direction), ForceFullEntry {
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

    /// Remove any `force_full_next` entries whose fulfilling outbound full send was wire-admitted.
    fn prune_fulfilled_force_full(&mut self) {
        self.force_full_next.retain(|_, entry| {
            !entry
                .fulfilling_token
                .as_ref()
                .is_some_and(|t| t.is_admitted() && !t.is_cancelled())
        });
    }

    /// Return whether `(peer, carrier_did, direction)` must force a full `AdditiveRepair`.
    fn is_force_full(
        &mut self,
        peer: Did,
        carrier_did: Did,
        direction: ForceFullDirection,
    ) -> bool {
        self.prune_fulfilled_force_full();
        self.force_full_next
            .contains_key(&(peer, carrier_did, direction))
    }

    /// Attach a fulfilling outbound full-request/full-answer `token` to active `force_full_next`
    /// markers for `(peer, carrier_did, direction)`.
    fn bind_force_full_token(
        &mut self,
        peer: Did,
        carriers: &[Did],
        direction: ForceFullDirection,
        token: &Arc<SendAdmissionToken>,
    ) {
        if token.is_cancelled() {
            return;
        }
        self.prune_fulfilled_force_full();
        for &carrier_did in carriers {
            if let Some(entry) = self
                .force_full_next
                .get_mut(&(peer, carrier_did, direction))
            {
                entry.fulfilling_token = Some(Arc::clone(token));
            }
        }
    }

    /// Clear any pending `force_full_next` markers (both directions) for `(peer, carrier_did)`.
    fn clear_force_full(&mut self, peer: Did, carrier_did: Did) {
        self.force_full_next
            .remove(&(peer, carrier_did, ForceFullDirection::ForwardPull));
        self.force_full_next
            .remove(&(peer, carrier_did, ForceFullDirection::ReverseAnswer));
    }
}

impl PeerRing {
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
    ) -> Result<(DeltaSummaries, Vec<Did>)> {
        if keys.is_empty() {
            return Ok((DeltaSummaries::default(), Vec::new()));
        }
        let read_now_ms = self.read_epoch_ms_for(now_ms);
        let mut sorted_keys: Vec<Did> = keys.to_vec();
        sorted_keys.sort_unstable();
        sorted_keys.dedup();
        sorted_keys.truncate(MAX_DELTA_SUMMARIES_PER_REQUEST);
        let mut out: Vec<EntryDeltaSummary> = Vec::with_capacity(sorted_keys.len());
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
                out.push(summary);
            }
            yield_core_actor_step().await;
        }
        forced_full_carriers.sort_unstable();
        forced_full_carriers.dedup();
        Ok((
            DeltaSummaries::try_from_sorted(out).unwrap_or_default(),
            forced_full_carriers,
        ))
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
    ) -> Result<()> {
        self.delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .bind_reverse_fallback_token(peer, carrier_did, request_id, token);
        Ok(())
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
        let mut auth = self
            .delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        for (carrier_did, (request_id, mut peer_keys, baseline_digests)) in grouped {
            peer_keys.sort_unstable();
            peer_keys.dedup();
            peer_keys.truncate(MAX_DELTA_SUMMARIES_PER_REQUEST);
            auth.record_reverse_fallback(peer, carrier_did, ReverseFallbackTarget {
                carrier_did,
                peer_keys,
                request_id,
                baseline_digests,
                owner_epoch,
            });
        }
        Ok(())
    }

    /// Record that an outbound [`EntrySyncReport::ReconcileDeltaRequest`] carrying `(key, baseline_digest)`
    /// summaries was queued under `token` for `peer` at `owner_epoch`; reverse eligibility takes
    /// effect only once `token.is_admitted()` holds and is revoked if `token` is cancelled.
    pub(crate) fn authorize_delta_reverse_keys(
        &self,
        peer: Did,
        keys: &[(Did, [u8; 32])],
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

    /// Snapshot only the authorized, clock-fenced `EntryKind::Data` placements for answering an
    /// inbound [`EntrySync::DeltaReverseOffer`](crate::message::types::EntrySync::DeltaReverseOffer)
    /// from connected `peer` (#1467).
    ///
    /// Each `requested` tuple is `(key, request_id, is_empty_fallback)`. Returns
    /// `(by_placement, effective_snapshot, owner_epoch, authorized_fallbacks)`.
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
        let (authorized_keys, authorized_fallbacks): (Vec<Did>, Vec<Did>) = {
            let mut auth = self
                .delta_reverse_auth
                .lock()
                .map_err(|_| Error::LockPoisoned)?;
            let mut keys = Vec::new();
            let mut fallbacks = Vec::new();
            for &(key, req_id, is_empty_fallback) in requested {
                if auth.authorize_offer(
                    peer,
                    key,
                    req_id,
                    is_empty_fallback,
                    owner_epoch,
                    read_now_ms,
                ) {
                    keys.push(key);
                    if is_empty_fallback {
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
        let (summaries, forced) = ring
            .delta_summaries_for_keys(peer_did, &[key], token.id, BASE_MS + 1_000)
            .await?;
        assert_eq!(summaries.len(), 1);
        assert!(forced.is_empty());
        let baseline = summaries.get(key).expect("summary present").baseline_digest;
        ring.authorize_delta_reverse_keys(
            peer_did,
            &[(key, baseline)],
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
        // Second empty-slot fallback for the same request_id is rejected (one-shot).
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
        assert!(ring
            .delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .authorize_offer(peer_did, key, token.id, false, owner_epoch, past_expiry));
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
        assert!(!ring
            .delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .authorize_offer(peer_did, key, token.id, false, owner_epoch, BASE_MS + 2_000));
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
        let (summaries, forced) = ring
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
            &[(key, advertised_digest)],
            owner_epoch,
            &pending_tok,
            BASE_MS + 500,
        )?;
        let newer_tok = Arc::new(SendAdmissionToken::for_peer_epoch(sender, owner_epoch));
        newer_tok.mark_admitted();
        ring.authorize_delta_reverse_keys(
            sender,
            &[(other_key, [0xCC; 32])],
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
        assert!(ring
            .delta_reverse_auth
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .authorize_offer(
                sender,
                other_key,
                newer_tok.id,
                false,
                owner_epoch,
                BASE_MS + 1_000
            ));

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
        let (empty_summaries, forced_carriers) = ring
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
        ring.record_reverse_fallback_targets(sender, Some(owner_epoch), &[
            (delta_c.did, other_key, 77, [0xDD; 32]),
            (delta_c.did, third_key, 77, [0xDD; 32]),
        ])?;
        ring.record_reverse_fallback_targets(sender, Some(owner_epoch), &[(
            delta_c.did,
            key,
            78,
            [0xEE; 32],
        )])?;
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
        let fb_tok = Arc::new(SendAdmissionToken::for_peer_epoch(sender, owner_epoch));
        ring.bind_reverse_fallback_token(sender, delta_c.did, 77, &fb_tok)?;
        assert_eq!(fb_tok.try_claim_first_frame(), Some(true));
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
