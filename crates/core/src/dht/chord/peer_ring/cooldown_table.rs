#![deny(missing_docs)]

//! Generic two-tier cooldown table, elapsed-time clock, and per-send admission lifecycle token
//! shared by [`super::reconcile_cooldowns`].

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::PeerRing;
use crate::dht::Did;

/// Maximum concurrent provisional detached sends retained per `(peer, placement_key)`.
const MAX_PROVISIONAL_SENDS_PER_KEY: usize = 4;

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

/// Atomic lifecycle state of a single detached cooldown-tracked outbound send.
#[derive(Debug)]
pub(crate) struct SendAdmissionToken {
    /// Globally unique per-send identity (non-zero, never reused).
    id: u64,
    /// Optional peer-epoch fence enforced through async send preparation and frame admission.
    expected_peer_epoch: Option<PeerEpochFence>,
    /// `0` = pending, `1` = admitted (succeeded), `2` = cancelled/failed.
    state: AtomicU8,
}

impl SendAdmissionToken {
    /// Pending admission state.
    const PENDING: u8 = 0;
    /// Admitted (succeeded) state.
    const ADMITTED: u8 = 1;
    /// Cancelled or failed state.
    const CANCELLED: u8 = 2;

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
        }
    }

    /// Return this send's unique identity.
    pub(super) const fn id(&self) -> u64 {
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

    /// Cancel this send only if it is still `PENDING` (first frame not yet admitted), so expiring
    /// a stalled pending cursor transition fences late dispatch without tearing down an already
    /// admitted continuation transfer.
    pub(super) fn cancel_if_pending(&self) -> bool {
        self.state
            .compare_exchange(
                Self::PENDING,
                Self::CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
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

/// Inner state for [`PeerTransitionGuard`], unregistered from `ReconcileCooldowns` when the last
/// clone drops.
struct PeerTransitionGuardInner {
    /// Owning ring whose `reconcile_cooldowns` holds this watcher registration.
    ring: Arc<PeerRing>,
    /// Observed peer identity.
    peer: Did,
    /// Unique watcher registration ID for O(1)-per-peer removal on drop.
    id: u64,
    /// Set to `true` atomically under `reconcile_cooldowns` if `peer` transitions.
    invalidated: Arc<AtomicBool>,
}

impl Drop for PeerTransitionGuardInner {
    fn drop(&mut self) {
        if let Ok(mut cooldowns) = self.ring.reconcile_cooldowns.lock() {
            cooldowns.unwatch_peer_transitions(self.peer, self.id);
        }
    }
}

/// Cloneable RAII guard tracking whether a specific `peer` underwent a topology transition while
/// an operation or detached transfer was in flight, and pinning `peer`'s epoch against unrelated
/// FIFO eviction until the last clone drops.
///
/// Uses `rings_runtime::shared` so wasm32 builds avoid `clippy::arc_with_non_send_sync`.
#[derive(Clone)]
pub(crate) struct PeerTransitionGuard {
    /// Shared inner registration dropped once every holder (handler + detached permit) finishes.
    inner: Arc<PeerTransitionGuardInner>,
}

impl PeerTransitionGuard {
    /// Construct a new cloneable [`PeerTransitionGuard`] backed by `rings_runtime::shared`.
    pub(super) fn new(
        ring: Arc<PeerRing>,
        peer: Did,
        id: u64,
        invalidated: Arc<AtomicBool>,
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

/// Active cooldown state for one `(peer, placement_key)` under a single peer topology epoch
/// (and optional forwarding hop epoch when routed through a distinct finger or bridge).
#[derive(Clone, Debug, Eq, PartialEq)]
struct CooldownEntry {
    /// Globally unique peer topology epoch for all timestamps in this entry.
    owner_epoch: u64,
    /// Optional forwarding hop `(hop_did, hop_epoch)` that carried the latest stamp.
    hop_epoch: Option<(Did, u64)>,
    /// Latest confirmed (non-revocable) send timestamp (ms), if any.
    confirmed_at_ms: Option<u128>,
    /// Active provisional detached sends `(sent_at_ms, send_id)`.
    provisional: Vec<(u128, u64)>,
}

impl CooldownEntry {
    /// Create a new cooldown entry with a single confirmed or provisional stamp.
    fn new(
        now_ms: u128,
        owner_epoch: u64,
        hop_epoch: Option<(Did, u64)>,
        send_id: Option<u64>,
    ) -> Self {
        let mut entry = Self {
            owner_epoch,
            hop_epoch,
            confirmed_at_ms: None,
            provisional: Vec::new(),
        };
        entry.record(now_ms, owner_epoch, hop_epoch, send_id);
        entry
    }

    /// Return whether any confirmed or provisional stamp in this entry is active at `now_ms`,
    /// matching `current_owner_epoch` and (when `check_hop` is `Some(expected)`) the currently
    /// selected forwarding hop.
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
            && (self
                .confirmed_at_ms
                .is_some_and(|ts| is_within_cooldown(ts, now_ms, cooldown_ms))
                || self
                    .provisional
                    .iter()
                    .any(|&(ts, _)| is_within_cooldown(ts, now_ms, cooldown_ms)))
    }

    /// Return the earliest `now_ms` at which this entry has zero surviving stamps and can be pruned.
    fn expiry_ms(&self, cooldown_ms: u128) -> u128 {
        let latest_ts = self
            .provisional
            .iter()
            .map(|&(ts, _)| ts)
            .fold(self.confirmed_at_ms.unwrap_or(0), u128::max);
        latest_ts.saturating_add(cooldown_ms)
    }

    /// Drop expired timestamps and return `true` if any active stamp remains.
    fn prune(&mut self, now_ms: u128, cooldown_ms: u128) -> bool {
        if self
            .confirmed_at_ms
            .is_some_and(|ts| !survives_prune(ts, now_ms, cooldown_ms))
        {
            self.confirmed_at_ms = None;
        }
        self.provisional
            .retain(|&(ts, _)| survives_prune(ts, now_ms, cooldown_ms));
        self.confirmed_at_ms.is_some() || !self.provisional.is_empty()
    }

    /// Revoke only provisional stamps matching `send_id`, returning `true` if any stamp remains.
    fn revoke_send(&mut self, send_id: u64) -> bool {
        self.provisional.retain(|&(_, id)| id != send_id);
        self.confirmed_at_ms.is_some() || !self.provisional.is_empty()
    }

    /// Promote any provisional stamp matching `send_id` into the confirmed (non-revocable) stamp,
    /// using `fallback_sent_at_ms` when `send_id` had been evicted from `provisional`, only if
    /// both `owner_epoch` and `hop_epoch` still match this entry.
    fn confirm_send_at(
        &mut self,
        send_id: u64,
        fallback_sent_at_ms: u128,
        owner_epoch: u64,
        hop_epoch: Option<(Did, u64)>,
    ) {
        if self.owner_epoch != owner_epoch || self.hop_epoch != hop_epoch {
            return;
        }
        let mut promoted = Some(fallback_sent_at_ms);
        self.provisional.retain(|&(ts, id)| {
            if id == send_id {
                promoted = Some(promoted.map_or(ts, |prev: u128| prev.max(ts)));
                false
            } else {
                true
            }
        });
        if let Some(ts) = promoted {
            self.confirmed_at_ms = Some(self.confirmed_at_ms.map_or(ts, |prev| prev.max(ts)));
        }
    }

    /// Record a confirmed (`send_id: None`) or provisional (`send_id: Some(..)`) send at `now_ms`.
    fn record(
        &mut self,
        now_ms: u128,
        owner_epoch: u64,
        hop_epoch: Option<(Did, u64)>,
        send_id: Option<u64>,
    ) {
        if self.owner_epoch != owner_epoch || self.hop_epoch != hop_epoch {
            self.owner_epoch = owner_epoch;
            self.hop_epoch = hop_epoch;
            self.confirmed_at_ms = None;
            self.provisional.clear();
        }
        match send_id {
            None => {
                self.confirmed_at_ms =
                    Some(self.confirmed_at_ms.map_or(now_ms, |prev| prev.max(now_ms)));
            }
            Some(id) => {
                if let Some(existing) = self.provisional.iter_mut().find(|(_, eid)| *eid == id) {
                    existing.0 = existing.0.max(now_ms);
                    return;
                }
                if self.provisional.len() >= MAX_PROVISIONAL_SENDS_PER_KEY {
                    if let Some((oldest_idx, _)) = self
                        .provisional
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, (ts, _))| *ts)
                    {
                        self.provisional.remove(oldest_idx);
                    }
                }
                self.provisional.push((now_ms, id));
            }
        }
    }
}

/// Snapshot of an earlier still-pending detached send restored when newer overlapping sends cancel.
#[derive(Clone, Copy, Debug)]
struct PendingWitness {
    /// Detached send identity.
    send_id: u64,
    /// Monotonic elapsed-clock timestamp (ms) when the send was recorded.
    sent_at_ms: u128,
    /// Globally unique peer topology epoch captured before dispatch.
    owner_epoch: u64,
    /// Optional forwarding hop `(hop_did, hop_epoch)` captured before dispatch.
    hop_epoch: Option<(Did, u64)>,
}

/// Composite key `(peer, placement_key, forwarding_hop)` isolating cooldowns by route so
/// overlapping sends across different forwarding hops never displace each other's witnesses.
type CooldownKey = (Did, Did, Option<Did>);

/// Indexed metadata for one pending detached send so `confirm_send` can promote its cooldown
/// timestamp even if >4 overlapping sends evicted its provisional slot.
#[derive(Clone, Debug)]
struct IndexedProvisionalSend {
    /// Monotonic elapsed-clock timestamp (ms) when the send was recorded.
    sent_at_ms: u128,
    /// Globally unique peer topology epoch captured before dispatch.
    owner_epoch: u64,
    /// Optional forwarding hop `(hop_did, hop_epoch)` captured before dispatch.
    hop_epoch: Option<(Did, u64)>,
    /// All `(peer, placement_key, hop)` entries armed by this send.
    keys: Vec<CooldownKey>,
}

/// Two-tier bounded cooldown table keyed by `(peer, placement_key, forwarding_hop)`.
///
/// - Primary tier (`PRIMARY_CAP`): scan-resistant (prunes expired entries lazily only when an
///   absent key needs space; never evicts active entries so multi-page scans cannot thrash-evict).
/// - Overflow tier (`OVERFLOW_CAP`): key-specific FIFO fallback reclaiming expired entries at most
///   once per batch before evicting active entries, ensuring newly introduced overflow keys are
///   still throttled without ever suppressing unrelated unsent keys.
#[derive(Debug)]
pub(super) struct TwoTierCooldownTable<
    const PRIMARY_CAP: usize,
    const OVERFLOW_CAP: usize,
    const COOLDOWN_MS: u128,
> {
    /// Scan-resistant primary cooldown map.
    primary: BTreeMap<CooldownKey, CooldownEntry>,
    /// Lower bound on the earliest `now_ms` at which any `primary` entry can expire (`None` = unknown).
    primary_next_expiry_ms: Option<u128>,
    /// Key-specific FIFO overflow cooldown map used when `primary` is saturated.
    overflow: BTreeMap<CooldownKey, CooldownEntry>,
    /// Lower bound on the earliest `now_ms` at which any `overflow` entry can expire (`None` = unknown).
    overflow_next_expiry_ms: Option<u128>,
    /// Insertion-order queue bounding `overflow` in O(1).
    overflow_order: VecDeque<CooldownKey>,
    /// Index from pending detached `send_id` to its recorded cooldown keys and timestamp.
    ///
    /// Preserved until terminal settlement (`confirm_send`, `revoke_send`, or `clear_peers`),
    /// guaranteed drop-safe by `DetachedSendWatchGuard` so slow multi-frame transfers (>30 s) are
    /// never prematurely evicted before completion.
    pending_index: BTreeMap<u64, IndexedProvisionalSend>,
    /// Per-key ordered set of still-pending detached `send_id`s so confirm, cancel, and witness
    /// restoration stay O(log P) even under heavy hot-key overlap.
    pending_by_key: BTreeMap<CooldownKey, BTreeSet<u64>>,
}

impl<const PRIMARY_CAP: usize, const OVERFLOW_CAP: usize, const COOLDOWN_MS: u128> Default
    for TwoTierCooldownTable<PRIMARY_CAP, OVERFLOW_CAP, COOLDOWN_MS>
{
    fn default() -> Self {
        Self {
            primary: BTreeMap::new(),
            primary_next_expiry_ms: None,
            overflow: BTreeMap::new(),
            overflow_next_expiry_ms: None,
            overflow_order: VecDeque::new(),
            pending_index: BTreeMap::new(),
            pending_by_key: BTreeMap::new(),
        }
    }
}

impl<const PRIMARY_CAP: usize, const OVERFLOW_CAP: usize, const COOLDOWN_MS: u128>
    TwoTierCooldownTable<PRIMARY_CAP, OVERFLOW_CAP, COOLDOWN_MS>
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
                self.overflow_order
                    .retain(|key| self.overflow.contains_key(key));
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
                self.overflow_order
                    .retain(|k| self.overflow.contains_key(k));
            }
        }
        if self.overflow.len() >= OVERFLOW_CAP {
            // Pending-only reservations are already tracked in `pending_index`/`pending_by_key`
            // (consulted by `is_active` and promoted on `confirm_send`), so never evict an active
            // overflow entry for an unconfirmed reservation that might cancel before admission.
            if entry.confirmed_at_ms.is_none() {
                return;
            }
            while self.overflow.len() >= OVERFLOW_CAP {
                let Some(oldest) = self.overflow_order.pop_front() else {
                    break;
                };
                self.overflow.remove(&oldest);
            }
        }
        self.note_overflow_expiry(&entry);
        self.overflow_order.push_back(key);
        self.overflow.insert(key, entry);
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
        // Consult indexed pending detached sends whenever cached entries do not establish an
        // active cooldown (absent OR expired/recreated after overflow eviction).
        self.pending_by_key.get(&map_key).is_some_and(|ids| {
            ids.iter().rev().any(|id| {
                self.pending_index.get(id).is_some_and(|indexed| {
                    indexed.owner_epoch == current_epoch
                        && indexed.hop_epoch.map(|(h, _)| h) == expected_hop
                        && indexed
                            .hop_epoch
                            .is_none_or(|(h, ep)| active_epoch(h) == Some(ep))
                        && is_within_cooldown(indexed.sent_at_ms, now_ms, COOLDOWN_MS)
                })
            })
        })
    }

    /// Record a batch of keys for `(peer, hop)` at `now_ms`, updating existing keys in O(log N) and
    /// deferring global expiry pruning until an absent key actually needs capacity.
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
        let mut indexed_keys = send_id.map(|_| Vec::with_capacity(keys.len()));
        for &placement_key in keys {
            let key = (peer, placement_key, hop);
            if let Some(existing) = self.primary.get_mut(&key) {
                existing.prune(now_ms, COOLDOWN_MS);
                existing.record(now_ms, owner_epoch, hop_epoch, send_id);
                let exp = existing.expiry_ms(COOLDOWN_MS);
                self.primary_next_expiry_ms = self.primary_next_expiry_ms.map(|p| p.min(exp));
            } else if let Some(existing) = self.overflow.get_mut(&key) {
                existing.prune(now_ms, COOLDOWN_MS);
                existing.record(now_ms, owner_epoch, hop_epoch, send_id);
                let exp = existing.expiry_ms(COOLDOWN_MS);
                self.overflow_next_expiry_ms = self.overflow_next_expiry_ms.map(|p| p.min(exp));
            } else {
                self.maybe_prune_primary(now_ms);
                let entry = CooldownEntry::new(now_ms, owner_epoch, hop_epoch, send_id);
                if self.primary.len() < PRIMARY_CAP {
                    self.note_primary_expiry(&entry);
                    self.primary.insert(key, entry);
                } else {
                    self.insert_overflow(key, entry, now_ms);
                }
            }
            if let Some(ref mut list) = indexed_keys {
                list.push(key);
            }
        }
        if let (Some(id), Some(list)) = (send_id, indexed_keys) {
            if !list.is_empty() {
                for &key in &list {
                    self.pending_by_key.entry(key).or_default().insert(id);
                }
                self.pending_index
                    .entry(id)
                    .and_modify(|existing| existing.keys.extend(list.iter().copied()))
                    .or_insert_with(|| IndexedProvisionalSend {
                        sent_at_ms: now_ms,
                        owner_epoch,
                        hop_epoch,
                        keys: list,
                    });
            }
        }
    }

    /// Remove `send_id` from `pending_by_key[key]` in O(log P).
    fn detach_pending_key(
        pending_by_key: &mut BTreeMap<CooldownKey, BTreeSet<u64>>,
        key: CooldownKey,
        send_id: u64,
    ) {
        let mut remove_key = false;
        if let Some(ids) = pending_by_key.get_mut(&key) {
            ids.remove(&send_id);
            remove_key = ids.is_empty();
        }
        if remove_key {
            pending_by_key.remove(&key);
        }
    }

    /// Look up the newest still-pending detached send for `key` in O(log P), called only when
    /// `entry.provisional` has emptied.
    fn newest_pending_witness(
        pending_by_key: &BTreeMap<CooldownKey, BTreeSet<u64>>,
        pending_index: &BTreeMap<u64, IndexedProvisionalSend>,
        key: CooldownKey,
    ) -> Option<PendingWitness> {
        let &id = pending_by_key.get(&key)?.iter().next_back()?;
        pending_index.get(&id).map(|indexed| PendingWitness {
            send_id: id,
            sent_at_ms: indexed.sent_at_ms,
            owner_epoch: indexed.owner_epoch,
            hop_epoch: indexed.hop_epoch,
        })
    }

    /// Revoke `send_id` from `entry`, pruning expired stamps at `now_ms` and restoring the newest
    /// compatible still-pending send from `pending_by_key` in O(log P) ONLY when `entry.provisional`
    /// empties, without letting an old-route pending send overwrite a surviving confirmed cooldown.
    fn revoke_entry_with_witness(
        entry: &mut CooldownEntry,
        send_id: u64,
        now_ms: u128,
        pending_by_key: &BTreeMap<CooldownKey, BTreeSet<u64>>,
        pending_index: &BTreeMap<u64, IndexedProvisionalSend>,
        key: CooldownKey,
    ) -> bool {
        entry.prune(now_ms, COOLDOWN_MS);
        let _ = entry.revoke_send(send_id);
        if entry.provisional.is_empty() {
            if let Some(w) = Self::newest_pending_witness(pending_by_key, pending_index, key) {
                let compatible_route =
                    w.owner_epoch == entry.owner_epoch && w.hop_epoch == entry.hop_epoch;
                if compatible_route
                    || (entry.confirmed_at_ms.is_none()
                        && survives_prune(w.sent_at_ms, now_ms, COOLDOWN_MS))
                {
                    entry.record(w.sent_at_ms, w.owner_epoch, w.hop_epoch, Some(w.send_id));
                }
            }
        }
        entry.confirmed_at_ms.is_some() || !entry.provisional.is_empty()
    }

    /// Revoke all provisional stamps tagged with `send_id` in O(batch_size * log P).
    pub(super) fn revoke_send(&mut self, send_id: u64, now_ms: u128) {
        let Some(indexed) = self.pending_index.remove(&send_id) else {
            return;
        };
        let mut removed_overflow = false;
        for key in indexed.keys {
            Self::detach_pending_key(&mut self.pending_by_key, key, send_id);
            if let Some(entry) = self.primary.get_mut(&key) {
                if Self::revoke_entry_with_witness(
                    entry,
                    send_id,
                    now_ms,
                    &self.pending_by_key,
                    &self.pending_index,
                    key,
                ) {
                    let exp = entry.expiry_ms(COOLDOWN_MS);
                    self.primary_next_expiry_ms = self.primary_next_expiry_ms.map(|p| p.min(exp));
                } else {
                    self.primary.remove(&key);
                }
            } else if let Some(entry) = self.overflow.get_mut(&key) {
                if Self::revoke_entry_with_witness(
                    entry,
                    send_id,
                    now_ms,
                    &self.pending_by_key,
                    &self.pending_index,
                    key,
                ) {
                    let exp = entry.expiry_ms(COOLDOWN_MS);
                    self.overflow_next_expiry_ms = self.overflow_next_expiry_ms.map(|p| p.min(exp));
                } else {
                    self.overflow.remove(&key);
                    removed_overflow = true;
                }
            }
        }
        if removed_overflow {
            self.overflow_order
                .retain(|key| self.overflow.contains_key(key));
        }
    }

    /// Refresh the provisional timestamp of pending `send_id` to `now_ms` without confirming it,
    /// so slow multi-frame pushes (>30 s) stay suppressed through final-frame flight while still
    /// revoking cleanly if the final frame cancels or fails.
    pub(super) fn refresh_pending_send(&mut self, send_id: u64, now_ms: u128) {
        let Some(indexed) = self.pending_index.get_mut(&send_id) else {
            return;
        };
        if now_ms <= indexed.sent_at_ms {
            return;
        }
        indexed.sent_at_ms = now_ms;
        for &key in &indexed.keys {
            if let Some(entry) = self.primary.get_mut(&key) {
                for (ts, id) in &mut entry.provisional {
                    if *id == send_id {
                        *ts = (*ts).max(now_ms);
                    }
                }
            } else if let Some(entry) = self.overflow.get_mut(&key) {
                for (ts, id) in &mut entry.provisional {
                    if *id == send_id {
                        *ts = (*ts).max(now_ms);
                    }
                }
            }
        }
    }

    /// Promote all provisional stamps tagged with `send_id` to confirmed, even if >4 overlapping
    /// sends evicted `send_id` from a key's provisional list. When `refresh_to_completion` is
    /// `true`, starts the confirmed cooldown window from `completed_at_ms` so slow multi-frame
    /// pushes still throttle bounce-backs upon terminal completion.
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
        for &key in &indexed.keys {
            Self::detach_pending_key(&mut self.pending_by_key, key, send_id);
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
        for key in indexed.keys {
            if active_epoch(key.0) != Some(indexed.owner_epoch) {
                continue;
            }
            if let Some(entry) = self.primary.get_mut(&key) {
                entry.confirm_send_at(send_id, stamp_ms, indexed.owner_epoch, indexed.hop_epoch);
                let exp = entry.expiry_ms(COOLDOWN_MS);
                self.primary_next_expiry_ms = self.primary_next_expiry_ms.map(|p| p.min(exp));
            } else if let Some(entry) = self.overflow.get_mut(&key) {
                entry.confirm_send_at(send_id, stamp_ms, indexed.owner_epoch, indexed.hop_epoch);
                let exp = entry.expiry_ms(COOLDOWN_MS);
                self.overflow_next_expiry_ms = self.overflow_next_expiry_ms.map(|p| p.min(exp));
            } else if survives_prune(stamp_ms, completed_at_ms, COOLDOWN_MS) {
                self.maybe_prune_primary(completed_at_ms);
                let confirmed =
                    CooldownEntry::new(stamp_ms, indexed.owner_epoch, indexed.hop_epoch, None);
                if self.primary.len() < PRIMARY_CAP {
                    self.note_primary_expiry(&confirmed);
                    self.primary.insert(key, confirmed);
                } else {
                    self.insert_overflow(key, confirmed, completed_at_ms);
                }
            }
        }
    }
}
