#![deny(missing_docs)]

//! Pure bounded state table for delta-request authorization, directional forced full retries,
//! and per-request reverse fallback targets (#1467).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::Arc;

use super::super::SendAdmissionToken;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryDeltaSummary;
use crate::dht::reconcile::DeltaSummaries;
use crate::dht::Did;

/// Maximum `(peer, placement_key)` reverse-delta authorizations retained simultaneously.
const MAX_DELTA_REVERSE_AUTH: usize = 512;
/// Maximum `(peer, carrier_did)` forced full-retry or reverse-fallback entries retained simultaneously.
const MAX_FORCE_FULL_KEYS: usize = 256;
/// Lifetime (60 s) of one reverse-delta authorization or pending reverse-fallback target.
const DELTA_REVERSE_AUTH_TTL_MS: u128 = 60_000;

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
    /// Reverse delta missed its baseline; caller should send a full-fallback `DeltaReverseOffer`
    /// for `ReverseFallbackTarget` to recover a full carrier even if the last local copy vanished.
    RejectedReverseFallback(ReverseFallbackTarget),
}

/// Single authorized `(peer, placement_key)` reverse-delta slot bound to `owner_epoch`, its
/// summarized `carrier_did` and `baseline_digest`, and its outbound [`SendAdmissionToken`].
#[derive(Clone, Debug)]
struct DeltaReverseAuthEntry {
    owner_epoch: u64,
    recorded_at_ms: u128,
    carrier_did: Did,
    baseline_digest: [u8; 32],
    cooldown_cleared: bool,
    fallback_token: Option<Arc<SendAdmissionToken>>,
    token: Arc<SendAdmissionToken>,
}

/// Bounded reverse-fallback entry stored by a responder after emitting a `DeltaReverseOffer`.
#[derive(Clone, Debug)]
struct ReverseFallbackEntry {
    generation: u64,
    recorded_at_ms: u128,
    needs_retry: bool,
    target: ReverseFallbackTarget,
    fulfilling_token: Option<Arc<SendAdmissionToken>>,
}

/// Bounded forced full-retry marker for one `(peer, carrier_did, direction)`.
#[derive(Clone, Debug)]
struct ForceFullEntry {
    generation: u64,
    fulfilling_token: Option<Arc<SendAdmissionToken>>,
}

/// Bounded FIFO table correlating inbound [`EntrySync::DeltaReverseOffer`]s strictly with
/// transmitted [`EntrySyncReport::ReconcileDeltaRequest`]s and tracking per-carrier forced full
/// retries and retryable reverse-fallback targets (#1467).
#[derive(Debug, Default)]
pub(in crate::dht::chord::peer_ring) struct DeltaReverseAuth {
    entries: BTreeMap<(Did, Did), DeltaReverseAuthEntry>,
    order: VecDeque<(Did, Did)>,
    force_full_next: BTreeMap<(Did, Did, ForceFullDirection), ForceFullEntry>,
    next_force_full_gen: u64,
    pending_reverse_fallbacks: BTreeMap<(Did, Did, u64), ReverseFallbackEntry>,
}

impl DeltaReverseAuth {
    /// Evict expired or cancelled authorizations lazily at `now_ms`.
    fn prune_expired(&mut self, now_ms: u128) {
        self.entries.retain(|_, entry| {
            !entry.token.is_cancelled()
                && now_ms.saturating_sub(entry.recorded_at_ms) < DELTA_REVERSE_AUTH_TTL_MS
        });
        self.order.retain(|k| self.entries.contains_key(k));
    }

    /// Purge all delta authorizations, retry markers, and pending reverse fallbacks for
    /// transitioned `peers` so stale-epoch responses never affect replacement connections (#1467).
    pub(super) fn clear_peers(&mut self, peers: &BTreeSet<Did>) {
        if peers.is_empty() {
            return;
        }
        self.entries.retain(|&(peer, _), _| !peers.contains(&peer));
        self.order.retain(|&(peer, _)| !peers.contains(&peer));
        self.force_full_next
            .retain(|&(peer, _, _), _| !peers.contains(&peer));
        self.pending_reverse_fallbacks
            .retain(|&(peer, _, _), _| !peers.contains(&peer));
    }

    /// Authorize `(peer, key)` at `owner_epoch` bound to `(carrier_did, baseline_digest)` and `token`.
    pub(super) fn authorize(
        &mut self,
        peer: Did,
        keys: &[(Did, Did, [u8; 32])],
        owner_epoch: u64,
        token: &Arc<SendAdmissionToken>,
        now_ms: u128,
    ) {
        self.prune_expired(now_ms);
        if token.is_cancelled() {
            return;
        }
        for &(key, carrier_did, baseline_digest) in keys {
            let slot = (peer, key);
            let existed = self
                .entries
                .insert(slot, DeltaReverseAuthEntry {
                    owner_epoch,
                    recorded_at_ms: now_ms,
                    carrier_did,
                    baseline_digest,
                    cooldown_cleared: false,
                    fallback_token: None,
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

    /// Return the originating `send_id` for `(peer, key)` iff the active transmitted request
    /// matches `active_epoch`, `request_id` (`token.id`), and `baseline_digest` and has not yet
    /// invalidated its cooldown.
    pub(super) fn take_matching_cooldown_send_id(
        &mut self,
        peer: Did,
        key: Did,
        request_id: u64,
        baseline_digest: [u8; 32],
        active_epoch: Option<u64>,
        now_ms: u128,
    ) -> Option<u64> {
        let active_epoch = active_epoch?;
        if request_id == 0 {
            return None;
        }
        self.prune_expired(now_ms);
        let entry = self.entries.get_mut(&(peer, key))?;
        if entry.owner_epoch == active_epoch
            && entry.token.id == request_id
            && entry.baseline_digest == baseline_digest
            && !entry.cooldown_cleared
            && entry.token.is_transmitted()
        {
            entry.cooldown_cleared = true;
            return Some(entry.token.id);
        }
        None
    }

    /// Return the authorized `carrier_did` for `(peer, key)` iff an unexpired, transmitted
    /// authorization matches `owner_epoch` and `request_id` (`token.id`).
    pub(super) fn authorize_offer(
        &mut self,
        peer: Did,
        key: Did,
        request_id: u64,
        is_full_fallback: bool,
        owner_epoch: u64,
        now_ms: u128,
    ) -> Option<Did> {
        if request_id == 0 {
            return None;
        }
        self.prune_expired(now_ms);
        let entry = self.entries.get(&(peer, key))?;
        if entry.owner_epoch != owner_epoch
            || entry.token.id != request_id
            || !entry.token.is_transmitted()
        {
            return None;
        }
        if is_full_fallback
            && entry
                .fallback_token
                .as_ref()
                .is_some_and(|t| t.is_admitted() && !t.is_cancelled())
        {
            return None;
        }
        Some(entry.carrier_did)
    }

    /// Bind an outbound full-fallback push `token` to `(peer, key)` so fallback eligibility is
    /// consumed only once `token` settles as `ADMITTED`.
    pub(super) fn bind_offer_fallback_token(
        &mut self,
        peer: Did,
        keys: &[Did],
        token: &Arc<SendAdmissionToken>,
    ) {
        if token.is_cancelled() {
            return;
        }
        for &key in keys {
            if let Some(entry) = self.entries.get_mut(&(peer, key)) {
                entry.fallback_token = Some(Arc::clone(token));
            }
        }
    }

    /// Record a bounded reverse-fallback target for `(peer, carrier_did, target.request_id)`.
    pub(super) fn record_reverse_fallback(
        &mut self,
        peer: Did,
        carrier_did: Did,
        target: ReverseFallbackTarget,
        now_ms: u128,
    ) {
        if target.request_id == 0 {
            return;
        }
        self.prune_reverse_fallbacks(now_ms);
        self.next_force_full_gen = self.next_force_full_gen.wrapping_add(1);
        let generation = self.next_force_full_gen;
        let key = (peer, carrier_did, target.request_id);
        self.pending_reverse_fallbacks
            .insert(key, ReverseFallbackEntry {
                generation,
                recorded_at_ms: now_ms,
                needs_retry: false,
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

    /// Lazily remove reverse-fallback entries whose fallback offer was transmitted or expired.
    fn prune_reverse_fallbacks(&mut self, now_ms: u128) {
        self.pending_reverse_fallbacks.retain(|_, entry| {
            !entry
                .fulfilling_token
                .as_ref()
                .is_some_and(|t| t.is_transmitted())
                && now_ms.saturating_sub(entry.recorded_at_ms) < DELTA_REVERSE_AUTH_TTL_MS
        });
    }

    /// Mark and return the reverse-fallback target for `(peer, carrier_did, request_id)` iff its
    /// `owner_epoch` is still current, `baseline_digest` matches, and no fallback offer has been
    /// transmitted yet.
    pub(super) fn matching_reverse_fallback(
        &mut self,
        peer: Did,
        carrier_did: Did,
        request_id: u64,
        baseline_digest: [u8; 32],
        active_epoch: Option<u64>,
        now_ms: u128,
    ) -> Option<ReverseFallbackTarget> {
        if request_id == 0 {
            return None;
        }
        self.prune_reverse_fallbacks(now_ms);
        let entry = self
            .pending_reverse_fallbacks
            .get_mut(&(peer, carrier_did, request_id))?;
        if entry
            .target
            .owner_epoch
            .is_some_and(|ep| active_epoch != Some(ep))
        {
            return None;
        }
        if entry.target.baseline_digests.contains(&baseline_digest) {
            entry.needs_retry = true;
            Some(entry.target.clone())
        } else {
            None
        }
    }

    /// Return all pending rejected reverse-fallback targets whose outbound offer has not been
    /// queued/transmitted (or was cancelled), ready for retry on the next stabilization pass.
    pub(super) fn retryable_reverse_fallbacks(
        &mut self,
        now_ms: u128,
    ) -> Vec<(Did, ReverseFallbackTarget)> {
        self.prune_reverse_fallbacks(now_ms);
        self.pending_reverse_fallbacks
            .iter()
            .filter_map(|(&(peer, _, _), entry)| {
                let not_in_flight = entry
                    .fulfilling_token
                    .as_ref()
                    .is_none_or(|t| t.is_cancelled());
                (entry.needs_retry && not_in_flight).then(|| (peer, entry.target.clone()))
            })
            .collect()
    }

    /// Bind an outbound fallback-offer `token` to `(peer, carrier_did, request_id)` so it clears
    /// automatically once transmitted while remaining retryable on cancellation/backpressure.
    pub(super) fn bind_reverse_fallback_token(
        &mut self,
        peer: Did,
        carrier_did: Did,
        request_id: u64,
        token: &Arc<SendAdmissionToken>,
        now_ms: u128,
    ) {
        if token.is_cancelled() {
            return;
        }
        self.prune_reverse_fallbacks(now_ms);
        if let Some(entry) =
            self.pending_reverse_fallbacks
                .get_mut(&(peer, carrier_did, request_id))
        {
            entry.fulfilling_token = Some(Arc::clone(token));
        }
    }

    /// Mark `(peer, carrier_did, direction)` to force a full `AdditiveRepair` on the next
    /// reconcile exchange in `direction`, bounded strictly to [`MAX_FORCE_FULL_KEYS`].
    pub(super) fn mark_force_full(
        &mut self,
        peer: Did,
        carrier_did: Did,
        direction: ForceFullDirection,
    ) {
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
    pub(super) fn is_force_full(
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
    pub(super) fn bind_force_full_token(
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
    pub(super) fn clear_force_full(&mut self, peer: Did, carrier_did: Did) {
        self.force_full_next
            .remove(&(peer, carrier_did, ForceFullDirection::ForwardPull));
        self.force_full_next
            .remove(&(peer, carrier_did, ForceFullDirection::ReverseAnswer));
    }
}
