#![deny(missing_docs)]

//! Generic two-tier cooldown table, elapsed-time clock, and per-send admission lifecycle token
//! shared by [`super::reconcile_cooldowns`].

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::PeerRing;
use crate::dht::Did;

/// Global monotonic allocator for per-send cooldown admission tokens (never reused across pages).
static NEXT_SEND_ADMISSION_ID: AtomicU64 = AtomicU64::new(1);

/// Compact stack-allocated fence of 1 or 2 `(peer, topology_epoch)` pairs (e.g., physical owner
/// plus forwarding bridge hop for bridged tracked repairs, or a single peer for direct/reconcile
/// sends).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PeerEpochFence {
    /// Primary fenced `(peer, epoch)` (owner, sender, or requester).
    pub(crate) primary: (Did, u64),
    /// Optional secondary fenced `(peer, epoch)` (distinct forwarding bridge hop).
    pub(crate) secondary: Option<(Did, u64)>,
}

impl PeerEpochFence {
    /// Fence a single `(peer, epoch)`.
    pub(crate) const fn single(peer: Did, epoch: u64) -> Self {
        Self {
            primary: (peer, epoch),
            secondary: None,
        }
    }

    /// Fence both a primary `(peer, epoch)` and a secondary `(other_peer, other_epoch)`.
    pub(crate) const fn pair(peer: Did, epoch: u64, other_peer: Did, other_epoch: u64) -> Self {
        Self {
            primary: (peer, epoch),
            secondary: Some((other_peer, other_epoch)),
        }
    }
}

/// Outcome of atomically attempting to cancel a pending [`SendAdmissionToken`] on TTL expiry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CancelPendingOutcome {
    /// Transitioned `PENDING -> CANCELLED` (or already `CANCELLED`).
    Cancelled,
    /// Already `FIRST_FRAME_CLAIMED` (irrevocable on the wire; retain until terminal settlement).
    FirstFrameClaimed,
    /// Already `ADMITTED` (delivered on the wire; treat as confirmed rather than rolling back).
    Admitted,
}

/// Atomic lifecycle state of a single detached cooldown-tracked outbound send.
#[derive(Debug)]
pub(crate) struct SendAdmissionToken {
    /// Globally unique per-send identity (non-zero, never reused).
    pub(super) id: u64,
    /// Optional peer-epoch fence enforced through async send preparation and frame admission.
    expected_peer_epoch: Option<PeerEpochFence>,
    /// `0` = pending, `1` = admitted (succeeded), `2` = cancelled/failed.
    pub(super) state: AtomicU8,
    /// When set, use direct `ChunkSendPermit::PeerEpoch` instead of `StorageSyncRoute` (#1467).
    pub(super) direct_peer_epoch_only: bool,
}

impl SendAdmissionToken {
    /// Pending admission state.
    const PENDING: u8 = 0;
    /// Admitted (succeeded) state.
    pub(super) const ADMITTED: u8 = 1;
    /// Cancelled or failed state.
    const CANCELLED: u8 = 2;
    /// First frame irrevocably claimed for wire admission (mutually exclusive with cancellation).
    pub(super) const FIRST_FRAME_CLAIMED: u8 = 3;

    /// Allocate a fresh pending admission token for one outbound detached send.
    pub(crate) fn new() -> Self {
        Self::with_expected_peer_epoch(None)
    }

    /// Allocate a fresh pending admission token fenced to `peer`'s captured topology `epoch`.
    pub(crate) fn for_peer_epoch(peer: Did, epoch: u64) -> Self {
        Self::with_expected_peer_epoch(Some(PeerEpochFence::single(peer, epoch)))
    }

    /// Allocate a fresh pending admission token fenced to both `(peer, epoch)` and its forwarding
    /// `(hop, hop_epoch)`.
    pub(crate) fn for_peer_epoch_pair(peer: Did, epoch: u64, hop: Did, hop_epoch: u64) -> Self {
        Self::with_expected_peer_epoch(Some(PeerEpochFence::pair(peer, epoch, hop, hop_epoch)))
    }

    /// Construct a pending admission token with an optional peer-epoch fence.
    fn with_expected_peer_epoch(expected_peer_epoch: Option<PeerEpochFence>) -> Self {
        Self {
            id: NEXT_SEND_ADMISSION_ID.fetch_add(1, Ordering::Relaxed),
            expected_peer_epoch,
            state: AtomicU8::new(Self::PENDING),
            direct_peer_epoch_only: false,
        }
    }

    /// Return this send's unique identity.
    pub(crate) const fn id(&self) -> u64 {
        self.id
    }

    /// Return the optional peer-epoch fence bound to this send.
    pub(crate) const fn expected_peer_epoch(&self) -> Option<PeerEpochFence> {
        self.expected_peer_epoch
    }

    /// Mark this send as admitted (first frame accepted by transport).
    pub(super) fn mark_admitted(&self) {
        self.state.store(Self::ADMITTED, Ordering::Release);
    }

    /// Mark this send as cancelled or dropped before admission.
    pub(super) fn mark_cancelled(&self) {
        self.state.store(Self::CANCELLED, Ordering::Release);
    }

    /// Atomically cancel this send only if it is still `PENDING`, returning the single observed
    /// state on CAS failure so callers distinguish `FirstFrameClaimed`, `Admitted`, and `Cancelled`
    /// without racy follow-up loads.
    pub(super) fn cancel_if_pending(&self) -> CancelPendingOutcome {
        match self.state.compare_exchange(
            Self::PENDING,
            Self::CANCELLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) | Err(Self::CANCELLED) => CancelPendingOutcome::Cancelled,
            Err(Self::FIRST_FRAME_CLAIMED) => CancelPendingOutcome::FirstFrameClaimed,
            Err(_) => CancelPendingOutcome::Admitted,
        }
    }

    /// Atomically claim first-frame admission (`PENDING -> FIRST_FRAME_CLAIMED`) mutually
    /// exclusively with [`Self::cancel_if_pending`]. Returns `Some(true)` if newly claimed,
    /// `Some(false)` if already claimed/admitted, or `None` if already cancelled/expired.
    pub(crate) fn try_claim_first_frame(&self) -> Option<bool> {
        match self.state.compare_exchange(
            Self::PENDING,
            Self::FIRST_FRAME_CLAIMED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Some(true),
            Err(Self::CANCELLED) => None,
            Err(_) => Some(false),
        }
    }

    /// Roll back a `FIRST_FRAME_CLAIMED` transition when transport claim did not succeed.
    pub(crate) fn rollback_first_frame_claim(&self) {
        let _ = self.state.compare_exchange(
            Self::FIRST_FRAME_CLAIMED,
            Self::PENDING,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// Return whether this send has already been admitted.
    pub(super) fn is_admitted(&self) -> bool {
        self.state.load(Ordering::Acquire) == Self::ADMITTED
    }

    /// Return whether this send has already been cancelled or dropped.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == Self::CANCELLED
    }
}

/// Drop-safe settlement guard for a detached cooldown-tracked outbound send.
///
/// Guarantees that if the detached send task is dropped/aborted (e.g., runtime shutdown or peer
/// worker termination) before `finish_admitted` or `finish_cancelled` is called explicitly, its
/// provisional cooldowns and relay-custody declaration are still revoked on `Drop`.
pub(crate) struct DetachedSendWatchGuard {
    /// Owning `PeerRing` holding cooldown and relay-custody state.
    ring: Arc<PeerRing>,
    /// Target peer for relay-custody cleanup.
    peer: Did,
    /// Transaction ID for relay-custody cleanup.
    tx_id: uuid::Uuid,
    /// Per-send admission lifecycle token.
    token: Option<Arc<SendAdmissionToken>>,
    /// False once `finish_admitted` or `finish_cancelled` has already settled this send.
    armed: bool,
}

impl DetachedSendWatchGuard {
    /// Arm a new drop-safe settlement guard for a detached send.
    pub(super) const fn new(
        ring: Arc<PeerRing>,
        peer: Did,
        tx_id: uuid::Uuid,
        token: Option<Arc<SendAdmissionToken>>,
    ) -> Self {
        Self {
            ring,
            peer,
            tx_id,
            token,
            armed: true,
        }
    }

    /// Return the optional admission token tracked by this guard.
    pub(crate) fn admission_token(&self) -> Option<Arc<SendAdmissionToken>> {
        self.token.clone()
    }

    /// Return the optional peer-epoch fence bound to this send's admission token.
    pub(crate) fn expected_peer_epoch(&self) -> Option<PeerEpochFence> {
        self.token
            .as_deref()
            .and_then(SendAdmissionToken::expected_peer_epoch)
    }

    /// Refresh provisional push cooldown timestamps when the final frame of a multi-frame
    /// transfer is admitted to the wire, keeping slow pushes (>30 s) suppressed through delivery.
    pub(crate) fn refresh_final_frame_admitted(&self) {
        if self.armed {
            drop(
                self.ring
                    .on_detached_send_final_frame_admitted(self.token.as_deref()),
            );
        }
    }

    /// Disarm drop-time cancellation without settling (used when transferring ownership of `token`
    /// to the outbound worker's own watch guard after pre-queue arming succeeds).
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    /// Mark this detached send as admitted and disarm drop-time cancellation.
    pub(crate) fn finish_admitted(&mut self) {
        if self.armed {
            self.armed = false;
            drop(self.ring.on_detached_send_admitted(self.token.as_deref()));
        }
    }

    /// Mark this detached send as cancelled and disarm drop-time cancellation.
    pub(crate) fn finish_cancelled(&mut self) {
        if self.armed {
            self.armed = false;
            drop(self.ring.on_detached_send_cancelled(
                self.peer,
                self.tx_id,
                self.token.as_deref(),
            ));
        }
    }
}

impl Drop for DetachedSendWatchGuard {
    fn drop(&mut self) {
        self.finish_cancelled();
    }
}

/// Clock sample passed from [`super::PeerRing`] into [`super::reconcile_cooldowns::ReconcileCooldowns`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct CooldownSample {
    /// Fenced read-epoch timestamp in milliseconds.
    pub(crate) now_ms: u128,
    /// Whether backward steps may rebase `ElapsedClock` (true only for non-monotonic test clocks).
    pub(crate) allow_rollback_rebase: bool,
}

/// Monotonic elapsed-time projection over caller-supplied millisecond readings (`u128`).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ElapsedClock {
    /// Most recent raw reading observed.
    last_raw_ms: Option<u128>,
    /// Monotonically non-decreasing elapsed projection in milliseconds.
    pub(super) monotonic_ms: u128,
}

impl ElapsedClock {
    /// Advance the projected clock using `sample` and return the current monotonic reading.
    pub(super) fn advance(&mut self, sample: CooldownSample) -> u128 {
        match self.last_raw_ms {
            None => {
                self.last_raw_ms = Some(sample.now_ms);
                self.monotonic_ms = sample.now_ms;
            }
            Some(prev) => {
                if sample.now_ms > prev {
                    self.monotonic_ms = self.monotonic_ms.saturating_add(sample.now_ms - prev);
                    self.last_raw_ms = Some(sample.now_ms);
                } else if sample.allow_rollback_rebase {
                    self.last_raw_ms = Some(sample.now_ms);
                }
            }
        }
        self.monotonic_ms
    }
}

/// Return whether `sent_at_ms` is within `cooldown_ms` at `now_ms`.
const fn is_within_cooldown(sent_at_ms: u128, now_ms: u128, cooldown_ms: u128) -> bool {
    now_ms >= sent_at_ms && now_ms.saturating_sub(sent_at_ms) < cooldown_ms
}

/// Return whether `sent_at_ms` should survive pruning at `now_ms` (never evicts newer stamps).
const fn survives_prune(sent_at_ms: u128, now_ms: u128, cooldown_ms: u128) -> bool {
    sent_at_ms > now_ms || now_ms.saturating_sub(sent_at_ms) < cooldown_ms
}

/// Confirmed cooldown state for one `(peer, placement_key, forwarding_hop)` under a single peer
/// topology epoch (and optional forwarding hop epoch when routed through a distinct finger or
/// bridge). Pending-only detached reservations live exclusively in `pending_index` /
/// `pending_by_key` until `confirm_send` so unconfirmed sends never occupy or evict confirmed slots.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct CooldownEntry {
    /// Globally unique peer topology epoch for this confirmed cooldown.
    owner_epoch: u64,
    /// Optional forwarding hop `(hop_did, hop_epoch)` that carried this confirmed stamp.
    hop_epoch: Option<(Did, u64)>,
    /// Latest confirmed (non-revocable) send timestamp (ms).
    confirmed_at_ms: u128,
    /// Monotonic LRU generation for entries in `overflow` (ignored for `primary` entries).
    pub(super) overflow_gen: u64,
    /// Outbound `send_id` that promoted this confirmed stamp, if any (#1467).
    pub(super) send_id: Option<u64>,
}

impl CooldownEntry {
    /// Create a new confirmed cooldown entry at `confirmed_at_ms`.
    const fn new(
        confirmed_at_ms: u128,
        owner_epoch: u64,
        hop_epoch: Option<(Did, u64)>,
        send_id: Option<u64>,
    ) -> Self {
        Self {
            owner_epoch,
            hop_epoch,
            confirmed_at_ms,
            overflow_gen: 0,
            send_id,
        }
    }

    /// Return whether this confirmed stamp is active at `now_ms`, matching `current_owner_epoch`
    /// and (when `check_hop` is `Some(expected)`) the currently selected forwarding hop.
    fn is_active(
        &self,
        now_ms: u128,
        current_owner_epoch: u64,
        cooldown_ms: u128,
        check_hop: Option<Option<Did>>,
        active_epoch: &impl Fn(Did) -> Option<u64>,
    ) -> bool {
        self.owner_epoch == current_owner_epoch
            && check_hop.is_none_or(|expected| self.hop_epoch.map(|(h, _)| h) == expected)
            && self
                .hop_epoch
                .is_none_or(|(hop, epoch)| active_epoch(hop) == Some(epoch))
            && is_within_cooldown(self.confirmed_at_ms, now_ms, cooldown_ms)
    }

    /// Return the earliest `now_ms` at which this entry expires and can be pruned.
    const fn expiry_ms(&self, cooldown_ms: u128) -> u128 {
        self.confirmed_at_ms.saturating_add(cooldown_ms)
    }

    /// Return `true` if this confirmed stamp survives pruning at `now_ms`.
    const fn prune(&self, now_ms: u128, cooldown_ms: u128) -> bool {
        survives_prune(self.confirmed_at_ms, now_ms, cooldown_ms)
    }

    /// Update this entry with a confirmed send at `stamp_ms` for `(owner_epoch, hop_epoch)`.
    fn record_confirmed(
        &mut self,
        stamp_ms: u128,
        owner_epoch: u64,
        hop_epoch: Option<(Did, u64)>,
        send_id: Option<u64>,
    ) {
        if self.owner_epoch != owner_epoch || self.hop_epoch != hop_epoch {
            self.owner_epoch = owner_epoch;
            self.hop_epoch = hop_epoch;
            self.confirmed_at_ms = stamp_ms;
            self.send_id = send_id;
        } else if stamp_ms >= self.confirmed_at_ms {
            self.confirmed_at_ms = stamp_ms;
            // Preserve the newer `send_id` when an older overlapping send confirms later.
            self.send_id = self.send_id.max(send_id);
        }
    }
}

/// Composite key `(peer, placement_key, forwarding_hop)` isolating cooldowns by route so
/// overlapping sends across different forwarding hops never displace each other's witnesses.
type CooldownKey = (Did, Did, Option<Did>);

/// Indexed metadata for one pending detached send so `confirm_send` can promote its cooldown
/// timestamp even if >4 overlapping sends evicted its provisional slot.
#[derive(Clone, Debug)]
pub(super) struct IndexedProvisionalSend {
    /// Immutable monotonic elapsed-clock timestamp (ms) when this send was first recorded.
    started_at_ms: u128,
    /// Monotonic elapsed-clock timestamp (ms) when the send was recorded or refreshed.
    sent_at_ms: u128,
    /// True once the final frame of a multi-frame transfer is in flight (`refresh_pending_send`).
    final_frame_in_flight: bool,
    /// Globally unique peer topology epoch captured before dispatch.
    owner_epoch: u64,
    /// Optional forwarding hop `(hop_did, hop_epoch)` captured before dispatch.
    hop_epoch: Option<(Did, u64)>,
    /// All `(peer, placement_key, hop)` entries armed by this send.
    pub(super) keys: Vec<CooldownKey>,
}

impl IndexedProvisionalSend {
    /// Exact suppression deadline used as the sort key in `pending_by_key` so `next_back` always
    /// selects the active reservation with the furthest deadline. After final-frame admission,
    /// suppression is strictly capped at `started_at_ms + MAX_PROVISIONAL_MS` independent of
    /// traffic on other lanes, while `pending_index` is retained until terminal settlement.
    pub(super) const fn suppress_until_ms<
        const COOLDOWN_MS: u128,
        const MAX_PROVISIONAL_MS: u128,
    >(
        &self,
    ) -> u128 {
        if self.final_frame_in_flight {
            self.started_at_ms.saturating_add(MAX_PROVISIONAL_MS)
        } else {
            self.sent_at_ms.saturating_add(COOLDOWN_MS)
        }
    }
}

/// Two-tier bounded cooldown table keyed by `(peer, placement_key, forwarding_hop)`.
///
/// Primary tier is scan-resistant; overflow tier is generational-LRU FIFO; non-zero
/// `MAX_PROVISIONAL_MS` caps provisional suppression while retaining `pending_index` until
/// terminal settlement.
#[derive(Debug)]
pub(super) struct TwoTierCooldownTable<
    const PRIMARY_CAP: usize,
    const OVERFLOW_CAP: usize,
    const COOLDOWN_MS: u128,
    const MAX_PROVISIONAL_MS: u128,
> {
    /// Scan-resistant primary cooldown map.
    pub(super) primary: BTreeMap<CooldownKey, CooldownEntry>,
    /// Lower bound on the earliest `now_ms` at which any `primary` entry can expire (`None` = unknown).
    primary_next_expiry_ms: Option<u128>,
    /// Key-specific FIFO overflow cooldown map used when `primary` is saturated.
    pub(super) overflow: BTreeMap<CooldownKey, CooldownEntry>,
    /// Lower bound on the earliest `now_ms` at which any `overflow` entry can expire (`None` = unknown).
    overflow_next_expiry_ms: Option<u128>,
    /// Generational LRU queue bounding `overflow` in amortized O(1) while moving refreshed hot
    /// keys to the back so a 512-key batch never evicts its own newly confirmed cooldowns.
    pub(super) overflow_order: VecDeque<(u64, CooldownKey)>,
    /// Monotonic generation counter stamped on overflow inserts and refreshes.
    overflow_gen: u64,
    /// Index from pending detached `send_id` to its recorded cooldown keys and timestamp.
    ///
    /// Preserved until terminal settlement (`confirm_send`, `revoke_send`, or `clear_peers`),
    /// guaranteed drop-safe by `DetachedSendWatchGuard` so slow multi-frame transfers (>30 s) are
    /// never prematurely evicted before completion.
    pub(super) pending_index: BTreeMap<u64, IndexedProvisionalSend>,
    /// Per-key timestamp-ordered set of still-pending `(sent_at_ms, send_id)` tuples so
    /// `is_active` checks only the newest pending witness in O(log P) without linear scans.
    pub(super) pending_by_key: BTreeMap<CooldownKey, BTreeSet<(u128, u64)>>,
}

impl<
        const PRIMARY_CAP: usize,
        const OVERFLOW_CAP: usize,
        const COOLDOWN_MS: u128,
        const MAX_PROVISIONAL_MS: u128,
    > Default for TwoTierCooldownTable<PRIMARY_CAP, OVERFLOW_CAP, COOLDOWN_MS, MAX_PROVISIONAL_MS>
{
    fn default() -> Self {
        Self {
            primary: BTreeMap::new(),
            primary_next_expiry_ms: None,
            overflow: BTreeMap::new(),
            overflow_next_expiry_ms: None,
            overflow_order: VecDeque::new(),
            overflow_gen: 0,
            pending_index: BTreeMap::new(),
            pending_by_key: BTreeMap::new(),
        }
    }
}

impl<
        const PRIMARY_CAP: usize,
        const OVERFLOW_CAP: usize,
        const COOLDOWN_MS: u128,
        const MAX_PROVISIONAL_MS: u128,
    > TwoTierCooldownTable<PRIMARY_CAP, OVERFLOW_CAP, COOLDOWN_MS, MAX_PROVISIONAL_MS>
{
    /// Tighten the cached lower bound on the earliest `primary` expiry after an insert or mutation.
    fn note_primary_expiry(&mut self, entry: &CooldownEntry) {
        let exp = entry.expiry_ms(COOLDOWN_MS);
        self.primary_next_expiry_ms = self.primary_next_expiry_ms.map(|prev| prev.min(exp));
    }

    /// Tighten the cached lower bound on the earliest `overflow` expiry after an insert or mutation.
    fn note_overflow_expiry(&mut self, entry: &CooldownEntry) {
        let exp = entry.expiry_ms(COOLDOWN_MS);
        self.overflow_next_expiry_ms = self.overflow_next_expiry_ms.map(|prev| prev.min(exp));
    }

    /// Prune expired entries from `primary` only when saturated AND at least one entry can expire,
    /// caching the exact minimum surviving expiry so subsequent saturated batches skip scanning in O(1).
    fn maybe_prune_primary(&mut self, now_ms: u128) {
        if self.primary.len() < PRIMARY_CAP
            || self
                .primary_next_expiry_ms
                .is_some_and(|earliest| now_ms < earliest)
        {
            return;
        }
        let mut earliest: Option<u128> = None;
        self.primary.retain(|_, entry| {
            if entry.prune(now_ms, COOLDOWN_MS) {
                let exp = entry.expiry_ms(COOLDOWN_MS);
                earliest = Some(earliest.map_or(exp, |prev| prev.min(exp)));
                true
            } else {
                false
            }
        });
        self.primary_next_expiry_ms = earliest;
    }

    /// Remove all entries belonging to or routed via any peer in `peers` in a single pass per tier.
    pub(super) fn clear_peers(&mut self, peers: &BTreeSet<Did>) {
        if !self.primary.is_empty() {
            self.primary.retain(|&(p, _, hop), _| {
                !peers.contains(&p) && hop.is_none_or(|h| !peers.contains(&h))
            });
            if self.primary.is_empty() {
                self.primary_next_expiry_ms = None;
            }
        }
        if !self.overflow.is_empty() {
            let before = self.overflow.len();
            self.overflow.retain(|&(p, _, hop), _| {
                !peers.contains(&p) && hop.is_none_or(|h| !peers.contains(&h))
            });
            if self.overflow.len() != before {
                self.overflow_order.retain(|&(gen, k)| {
                    self.overflow.get(&k).is_some_and(|e| e.overflow_gen == gen)
                });
            }
            if self.overflow.is_empty() {
                self.overflow_next_expiry_ms = None;
            }
        }
        if !self.pending_index.is_empty() {
            let mut removed_keys = Vec::new();
            self.pending_index.retain(|_, indexed| {
                let keep = indexed
                    .keys
                    .first()
                    .is_none_or(|&(p, _, _)| !peers.contains(&p))
                    && indexed.hop_epoch.is_none_or(|(h, _)| !peers.contains(&h));
                if !keep {
                    removed_keys.extend(indexed.keys.iter().copied());
                }
                keep
            });
            // Each `CooldownKey = (owner, placement_key, hop)` in `removed_keys` belongs to an
            // invalidated owner or hop, so removing its bucket directly avoids scanning unrelated
            // peers' pending workloads.
            for key in removed_keys {
                self.pending_by_key.remove(&key);
            }
        }
    }

    /// Insert into the overflow tier, reclaiming expired overflow entries only when at least one
    /// entry can expire before evicting any active entry in FIFO order at `OVERFLOW_CAP`.
    fn insert_overflow(&mut self, key: CooldownKey, entry: CooldownEntry, now_ms: u128) {
        if self.overflow.len() >= OVERFLOW_CAP
            && self
                .overflow_next_expiry_ms
                .is_none_or(|earliest| now_ms >= earliest)
        {
            let before = self.overflow.len();
            let mut earliest: Option<u128> = None;
            self.overflow.retain(|_, existing| {
                if existing.prune(now_ms, COOLDOWN_MS) {
                    let exp = existing.expiry_ms(COOLDOWN_MS);
                    earliest = Some(earliest.map_or(exp, |prev| prev.min(exp)));
                    true
                } else {
                    false
                }
            });
            self.overflow_next_expiry_ms = earliest;
            if self.overflow.len() != before {
                self.overflow_order.retain(|&(gen, k)| {
                    self.overflow.get(&k).is_some_and(|e| e.overflow_gen == gen)
                });
            }
        }
        while self.overflow.len() >= OVERFLOW_CAP {
            let Some((gen, oldest)) = self.overflow_order.pop_front() else {
                break;
            };
            if self
                .overflow
                .get(&oldest)
                .is_some_and(|existing| existing.overflow_gen == gen)
            {
                self.overflow.remove(&oldest);
            }
        }
        self.overflow_gen = self.overflow_gen.wrapping_add(1);
        let mut entry = entry;
        entry.overflow_gen = self.overflow_gen;
        self.note_overflow_expiry(&entry);
        self.overflow_order.push_back((entry.overflow_gen, key));
        self.overflow.insert(key, entry);
        if self.overflow_order.len() > OVERFLOW_CAP.saturating_mul(4) {
            self.overflow_order
                .retain(|&(gen, k)| self.overflow.get(&k).is_some_and(|e| e.overflow_gen == gen));
        }
    }

    /// Return whether `(peer, key, expected_hop)` has an active cooldown at `now_ms` for `current_epoch`.
    pub(super) fn is_active(
        &self,
        peer: Did,
        key: Did,
        now_ms: u128,
        current_epoch: u64,
        expected_hop: Option<Did>,
        active_epoch: impl Fn(Did) -> Option<u64>,
    ) -> bool {
        let map_key = (peer, key, expected_hop);
        if self.primary.get(&map_key).is_some_and(|entry| {
            entry.is_active(
                now_ms,
                current_epoch,
                COOLDOWN_MS,
                Some(expected_hop),
                &active_epoch,
            )
        }) || self.overflow.get(&map_key).is_some_and(|entry| {
            entry.is_active(
                now_ms,
                current_epoch,
                COOLDOWN_MS,
                Some(expected_hop),
                &active_epoch,
            )
        }) {
            return true;
        }
        // Consult only the latest timestamp-ordered pending detached send for `map_key` in
        // O(log P): all live entries under `map_key = (peer, key, expected_hop)` share the active
        // peer/hop epochs (cleared on epoch transition), so the newest `sent_at_ms` dominates.
        self.pending_by_key.get(&map_key).is_some_and(|entries| {
            entries.iter().next_back().is_some_and(|&(_, id)| {
                self.pending_index.get(&id).is_some_and(|indexed| {
                    let suppress_until =
                        indexed.suppress_until_ms::<COOLDOWN_MS, MAX_PROVISIONAL_MS>();
                    indexed.owner_epoch == current_epoch
                        && indexed.hop_epoch.map(|(h, _)| h) == expected_hop
                        && indexed
                            .hop_epoch
                            .is_none_or(|(h, ep)| active_epoch(h) == Some(ep))
                        && now_ms >= indexed.started_at_ms
                        && now_ms < suppress_until
                })
            })
        })
    }

    /// Insert or update a single confirmed cooldown entry in `primary` (or `overflow` when
    /// `primary` is full of active confirmed entries).
    fn record_confirmed_key(
        &mut self,
        key: CooldownKey,
        stamp_ms: u128,
        owner_epoch: u64,
        hop_epoch: Option<(Did, u64)>,
        send_id: Option<u64>,
        now_ms: u128,
    ) {
        if let Some(existing) = self.primary.get_mut(&key) {
            existing.record_confirmed(stamp_ms, owner_epoch, hop_epoch, send_id);
            let exp = existing.expiry_ms(COOLDOWN_MS);
            self.primary_next_expiry_ms = self.primary_next_expiry_ms.map(|p| p.min(exp));
        } else if let Some(existing) = self.overflow.get_mut(&key) {
            existing.record_confirmed(stamp_ms, owner_epoch, hop_epoch, send_id);
            self.overflow_gen = self.overflow_gen.wrapping_add(1);
            existing.overflow_gen = self.overflow_gen;
            let exp = existing.expiry_ms(COOLDOWN_MS);
            self.overflow_next_expiry_ms = self.overflow_next_expiry_ms.map(|p| p.min(exp));
            self.overflow_order.push_back((self.overflow_gen, key));
            if self.overflow_order.len() > OVERFLOW_CAP.saturating_mul(4) {
                self.overflow_order.retain(|&(gen, k)| {
                    self.overflow.get(&k).is_some_and(|e| e.overflow_gen == gen)
                });
            }
        } else {
            self.maybe_prune_primary(now_ms);
            let entry = CooldownEntry::new(stamp_ms, owner_epoch, hop_epoch, send_id);
            if self.primary.len() < PRIMARY_CAP {
                self.note_primary_expiry(&entry);
                self.primary.insert(key, entry);
            } else {
                self.insert_overflow(key, entry, now_ms);
            }
        }
    }

    /// Record a batch of keys for `(peer, hop)` at `now_ms`.
    ///
    /// Confirmed sends (`send_id: None`) write directly to `primary` / `overflow`; pending-only
    /// reservations (`send_id: Some(id)`) stay exclusively in `pending_index` / `pending_by_key`
    /// until `confirm_send` so unconfirmed sends never occupy or evict confirmed slots.
    pub(super) fn record_batch(
        &mut self,
        peer: Did,
        keys: &[Did],
        now_ms: u128,
        owner_epoch: u64,
        hop_epoch: Option<(Did, u64)>,
        send_id: Option<u64>,
    ) {
        let hop = hop_epoch.map(|(h, _)| h);
        if let Some(id) = send_id {
            if keys.is_empty() {
                return;
            }
            let list: Vec<CooldownKey> = keys.iter().map(|&k| (peer, k, hop)).collect();
            let effective_sort_ts = self.pending_index.get(&id).map_or(
                now_ms.saturating_add(COOLDOWN_MS),
                IndexedProvisionalSend::suppress_until_ms::<COOLDOWN_MS, MAX_PROVISIONAL_MS>,
            );
            for &key in &list {
                self.pending_by_key
                    .entry(key)
                    .or_default()
                    .insert((effective_sort_ts, id));
            }
            self.pending_index
                .entry(id)
                .and_modify(|existing| existing.keys.extend(list.iter().copied()))
                .or_insert_with(|| IndexedProvisionalSend {
                    started_at_ms: now_ms,
                    sent_at_ms: now_ms,
                    final_frame_in_flight: false,
                    owner_epoch,
                    hop_epoch,
                    keys: list,
                });
            return;
        }
        for &placement_key in keys {
            let k = (peer, placement_key, hop);
            self.record_confirmed_key(k, now_ms, owner_epoch, hop_epoch, None, now_ms);
        }
    }

    /// Remove `(sent_at_ms, send_id)` from `pending_by_key[key]` in O(log P).
    fn detach_pending_key(
        pending_by_key: &mut BTreeMap<CooldownKey, BTreeSet<(u128, u64)>>,
        key: CooldownKey,
        sent_at_ms: u128,
        send_id: u64,
    ) {
        let mut remove_key = false;
        if let Some(entries) = pending_by_key.get_mut(&key) {
            entries.remove(&(sent_at_ms, send_id));
            remove_key = entries.is_empty();
        }
        if remove_key {
            pending_by_key.remove(&key);
        }
    }

    /// Revoke all provisional stamps tagged with `send_id` in O(batch_size * log P) without
    /// touching any confirmed entry in `primary` or `overflow`.
    pub(super) fn revoke_send(&mut self, send_id: u64, _now_ms: u128) {
        let Some(indexed) = self.pending_index.remove(&send_id) else {
            return;
        };
        let sort_ts = indexed.suppress_until_ms::<COOLDOWN_MS, MAX_PROVISIONAL_MS>();
        for key in indexed.keys {
            Self::detach_pending_key(&mut self.pending_by_key, key, sort_ts, send_id);
        }
    }

    /// Mark pending `send_id` as final-frame-in-flight and refresh its timestamp to `now_ms`,
    /// extending suppression up to `MAX_PROVISIONAL_MS` (or indefinitely when `MAX_PROVISIONAL_MS == 0`).
    pub(super) fn refresh_pending_send(&mut self, send_id: u64, now_ms: u128) {
        let Some(indexed) = self.pending_index.get_mut(&send_id) else {
            return;
        };
        let old_sort_ts = indexed.suppress_until_ms::<COOLDOWN_MS, MAX_PROVISIONAL_MS>();
        indexed.sent_at_ms = indexed.sent_at_ms.max(now_ms);
        indexed.final_frame_in_flight = true;
        let new_sort_ts = indexed.suppress_until_ms::<COOLDOWN_MS, MAX_PROVISIONAL_MS>();
        if new_sort_ts != old_sort_ts {
            for &key in &indexed.keys {
                if let Some(entries) = self.pending_by_key.get_mut(&key) {
                    entries.remove(&(old_sort_ts, send_id));
                    entries.insert((new_sort_ts, send_id));
                }
            }
        }
    }

    /// Promote all provisional stamps tagged with `send_id` to confirmed entries in `primary` /
    /// `overflow`. When `refresh_to_completion` is `true`, starts the confirmed cooldown window
    /// from `completed_at_ms` so slow multi-frame pushes still throttle bounce-backs upon terminal
    /// completion.
    pub(super) fn confirm_send(
        &mut self,
        send_id: u64,
        completed_at_ms: u128,
        refresh_to_completion: bool,
        active_epoch: impl Fn(Did) -> Option<u64>,
    ) {
        let Some(indexed) = self.pending_index.remove(&send_id) else {
            return;
        };
        let sort_ts = indexed.suppress_until_ms::<COOLDOWN_MS, MAX_PROVISIONAL_MS>();
        for &key in &indexed.keys {
            Self::detach_pending_key(&mut self.pending_by_key, key, sort_ts, send_id);
        }
        if indexed
            .hop_epoch
            .is_some_and(|(hop, epoch)| active_epoch(hop) != Some(epoch))
        {
            return;
        }
        let stamp_ms = if refresh_to_completion {
            completed_at_ms.max(indexed.sent_at_ms)
        } else {
            indexed.sent_at_ms
        };
        if !survives_prune(stamp_ms, completed_at_ms, COOLDOWN_MS) {
            return;
        }
        for key in indexed.keys {
            if active_epoch(key.0) != Some(indexed.owner_epoch) {
                continue;
            }
            let (ep, hop) = (indexed.owner_epoch, indexed.hop_epoch);
            self.record_confirmed_key(key, stamp_ms, ep, hop, Some(send_id), completed_at_ms);
        }
    }
}

/// Inner state for [`PeerTransitionGuard`], unregistered from `ReconcileCooldowns` when the last
/// clone drops.
struct PeerTransitionGuardInner {
    /// Owning ring whose `reconcile_cooldowns` holds this watcher registration.
    ring: std::sync::Arc<super::PeerRing>,
    /// Observed peer identity.
    peer: Did,
    /// Unique watcher registration ID for O(1)-per-peer removal on drop.
    id: u64,
    /// Set to `true` atomically under `reconcile_cooldowns` if `peer` transitions.
    invalidated: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for PeerTransitionGuardInner {
    fn drop(&mut self) {
        if let Ok(mut cooldowns) = self.ring.reconcile_cooldowns.lock() {
            cooldowns.unwatch_peer_transitions(self.peer, self.id);
        }
    }
}

/// Cloneable RAII guard tracking whether `peer` underwent a topology transition while an
/// operation or detached transfer was in flight, pinning `peer`'s epoch against FIFO eviction.
#[derive(Clone)]
pub(crate) struct PeerTransitionGuard {
    /// Shared inner registration dropped once every holder finishes.
    inner: std::sync::Arc<PeerTransitionGuardInner>,
}

impl PeerTransitionGuard {
    /// Construct a new cloneable [`PeerTransitionGuard`] backed by `rings_runtime::shared`.
    pub(super) fn new(
        ring: std::sync::Arc<super::PeerRing>,
        peer: Did,
        id: u64,
        invalidated: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        Self {
            inner: rings_runtime::shared(PeerTransitionGuardInner {
                ring,
                peer,
                id,
                invalidated,
            }),
        }
    }

    /// Return whether `peer` transitioned since this guard was created.
    pub(crate) fn is_invalidated(&self) -> bool {
        self.inner.invalidated.load(Ordering::Acquire)
    }
}

/// Deferred `ReconcileSessions` update produced by `PeerRing::ingest_reconcile_sketch_with_connection`
/// and committed only after the outbound `ReconcileRequest` is successfully dispatched, so a
/// cancelled or unreachable report send never advances fallback pagination cursors.
pub(crate) struct DeferredReconcileSession {
    /// Session key `(origin, scope)`.
    pub(super) session_key: (Did, crate::dht::reconcile::ReconcileScope),
    /// Priority tier in `ReconcileSessions`.
    pub(super) pinned: bool,
    /// Committed origin peer topology epoch.
    pub(super) origin_epoch: u64,
    /// Committed forwarding hop `(hop_did, hop_epoch)` when relayed.
    pub(super) report_hop_epoch: Option<(Did, u64)>,
    /// Per-session mutation revision observed during precheck; rejects stale overlapping rounds.
    pub(super) expected_session_revision: u64,
    /// Pure session transition to apply once dispatch succeeds.
    pub(super) effect: super::reconcile_model::SessionEffect,
}

/// Snapshot of a confirmed active fallback session captured before a pending transition so
/// rollback can restore it even when `fallback_cursors` refuses unreferenced writes under
/// saturation (including after a terminal `SessionEffect::Remove`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ActiveFallbackSnapshot {
    /// Remote set fingerprint pinned to the active fallback session.
    pub(super) remote_fingerprint: crate::algebra::SetFingerprint,
    /// Confirmed exclusive lower-bound cursor `expected_after` (`None` for an initial fallback page).
    pub(super) expected_after: Option<Did>,
    /// Remaining fallback page budget before the pending transition ran.
    pub(super) pages_remaining: u16,
    /// Last-updated monotonic read-epoch timestamp (ms).
    pub(super) updated_at_ms: u128,
}

/// One ordered pending fallback-cursor transition for `(peer, scope)`.
#[derive(Clone, Debug)]
pub(super) struct PendingCursorTransition {
    /// Detached send identity that produced this transition.
    pub(super) send_id: u64,
    /// Send admission token fenced on expiration.
    pub(super) token: std::sync::Arc<SendAdmissionToken>,
    /// Priority tier for `put_fallback_cursor`.
    pub(super) pinned: bool,
    /// Fallback cursor present immediately before this transition was applied.
    pub(super) previous_cursor: Option<Did>,
    /// Confirmed active fallback session present immediately before this transition, if any.
    pub(super) previous_active_fallback: Option<ActiveFallbackSnapshot>,
    /// Fallback cursor after this transition was applied (`None` when removed).
    pub(super) applied_cursor: Option<Did>,
    /// Active fallback session stored by this transition for late confirmation or rollback.
    pub(super) applied_active_fallback: Option<ActiveFallbackSnapshot>,
    /// Monotonic elapsed-clock timestamp (ms) when this pending transition was recorded.
    pub(super) recorded_at_ms: u128,
}

/// Outcome of confirming one pending cursor transition and draining any superseded predecessors.
pub(super) struct ConfirmCursorOutcome {
    /// Session key `(peer, scope)` of the confirmed transition.
    pub(super) key: (Did, crate::dht::reconcile::ReconcileScope),
    /// Confirmed transition drained from the chain.
    pub(super) confirmed: PendingCursorTransition,
    /// Whether draining emptied `key`'s pending chain.
    pub(super) chain_emptied: bool,
    /// Still-`PENDING` predecessor `send_id`s cancelled during prefix drain.
    pub(super) cancelled_send_ids: Vec<u64>,
}

/// Outcome of expiring stale/invalidated pending cursor transitions for one session key.
pub(super) struct ExpireCursorOutcome {
    /// Cancelled tail transition to roll back in `ReconcileSessions`, if any.
    pub(super) expired_tail: Option<PendingCursorTransition>,
    /// Newest `ADMITTED` transition drained as confirmed plus whether the chain is now empty.
    pub(super) last_confirmed: Option<(PendingCursorTransition, bool)>,
    /// Every cancelled `send_id` whose provisional divergent-pull cooldowns must be revoked.
    pub(super) cancelled_send_ids: Vec<u64>,
}
