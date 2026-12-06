//! The reply-block pool `Q_{h,ς}` of one session at its world-facing hop `h` (#834 D8,
//! Invariant Credit).
//!
//! ```text
//! add(υ, t)  : Q ← purge_t(Q) ∪ {υ}     if |purge_t(Q)| < Q_max
//!                                        ∧ bytes(purge_t(Q)) + |υ| ≤ B_pool
//!                                        ∧ global_budget.try_reserve(|υ|),
//!                                       else υ is dropped
//! take(t)    : υ = argmin_{υ ∈ purge_t(Q)} x_υ;  Q ← purge_t(Q) ∖ {υ}
//! purge_t(Q) = { υ ∈ Q | t < x_υ }
//! ```
//!
//! Laws (tested in `session::tests`):
//!
//! - **Single use.** A block leaves the pool when it is taken, before its reply is produced, and
//!   is never returned to it, so no block produces two replies.
//! - **Bound.** `|Q| ≤ Q_max` and `bytes(Q) ≤ B_pool` after every step, and when attached to a
//!   shared exit budget the sum across all sessions never exceeds that budget; credit beyond any
//!   bound is dropped (D8).
//! - **Expiry.** No block with `x ≤ t` is ever taken at `t`, and a purge drops exactly those,
//!   releasing their bytes from both the session and any shared exit budget.
//! - **Order.** `take` returns a block of least `x`, so the blocks nearest to expiry are spent
//!   first; ties are broken by arrival, first in first out.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::onion::circuit::OnionExpiry;
use crate::onion::sphinx::cell::OnionSurb;
use crate::onion::sphinx::cell::ONION_SURB_BYTES;
use crate::onion::sphinx::class::OnionLoopClass;

/// `Q_max = 256`, the most reply blocks one session's pool holds (D8).
pub(crate) const ONION_SURB_POOL_CAPACITY: usize = 256;

/// `B_pool = 256 · 2,760 B = 706,560 B` (`≈ 690 KiB`), the byte budget of one session's pool.
///
/// Holds all `Q_max = 256` compact `Credit` SURBs (`2,760` B each) while bounding full peeled
/// forward SURBs (`18,640` B each) to at most `37` per session instead of `256 · 18,640 B ≈ 4.8 MB`.
pub(crate) const ONION_SURB_POOL_MAX_BYTES: usize = ONION_SURB_POOL_CAPACITY * ONION_SURB_BYTES;

/// Global SURB byte budget across all live sessions of one exit symbol (`64 MiB`), bounding total
/// exit SURB memory even when `ONION_EXIT_MAX_SESSIONS` sessions are concurrently open.
pub(crate) const ONION_EXIT_SURB_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// Shared atomic byte budget across all [`OnionSurbPool`]s of one exit symbol.
#[derive(Debug)]
pub(crate) struct OnionSurbBudget {
    /// Maximum aggregate SURB bytes across all attached pools.
    limit: usize,
    /// Currently reserved SURB bytes across all attached pools.
    used: AtomicUsize,
}

impl OnionSurbBudget {
    /// Create a budget capping aggregate pooled SURB bytes at `limit`.
    pub(crate) const fn new(limit: usize) -> Self {
        Self {
            limit,
            used: AtomicUsize::new(0),
        }
    }

    /// Reserve `bytes` from the shared budget if `used + bytes <= limit`.
    fn try_reserve(&self, bytes: usize) -> bool {
        self.used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|&next| next <= self.limit)
            })
            .is_ok()
    }

    /// Release `bytes` previously reserved from the shared budget.
    fn release(&self, bytes: usize) {
        let _ = self
            .used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                Some(used.saturating_sub(bytes))
            });
    }

    /// Currently reserved bytes across all attached pools.
    #[cfg(test)]
    pub(crate) fn used_bytes(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }
}

/// The reply-block pool of one session; see the module documentation.
#[derive(Debug, Default)]
pub(crate) struct OnionSurbPool {
    /// The blocks, keyed by `(x, arrival index)`: least expiry first, arrival order within one.
    surbs: BTreeMap<(OnionExpiry, u64), OnionSurb>,
    /// The next arrival index.
    arrivals: u64,
    /// Aggregate [`OnionSurb::footprint_bytes`] of all blocks currently in `surbs`.
    bytes: usize,
    /// Optional shared per-exit byte budget.
    shared_budget: Option<Arc<OnionSurbBudget>>,
}

impl Drop for OnionSurbPool {
    fn drop(&mut self) {
        if let Some(budget) = &self.shared_budget {
            if self.bytes > 0 {
                budget.release(self.bytes);
                self.bytes = 0;
            }
        }
    }
}

impl OnionSurbPool {
    /// Create an empty pool accounted against the shared per-exit `budget`.
    pub(crate) fn with_budget(budget: Arc<OnionSurbBudget>) -> Self {
        Self {
            surbs: BTreeMap::new(),
            arrivals: 0,
            bytes: 0,
            shared_budget: Some(budget),
        }
    }

    /// `|Q|` at `now`, after the purge.
    pub(crate) fn len(&mut self, now_ms: u128) -> usize {
        self.purge(now_ms);
        self.surbs.len()
    }

    /// Aggregate logical SURB bytes currently held in `Q` at `now`, after the purge.
    #[cfg(test)]
    pub(crate) fn bytes(&mut self, now_ms: u128) -> usize {
        self.purge(now_ms);
        self.bytes
    }

    /// Whether the pool holds no live block at `now`: the session then stops reading the world
    /// (Invariant Credit).
    pub(crate) fn is_empty(&mut self, now_ms: u128) -> bool {
        self.len(now_ms) == 0
    }

    /// The class of the block [`Self::take`] would return at `now`, which bounds the reply it
    /// can carry; `None` for an empty pool.
    pub(crate) fn least_class(&mut self, now_ms: u128) -> Option<OnionLoopClass> {
        self.purge(now_ms);
        self.surbs.first_key_value().map(|(_, surb)| surb.class())
    }

    /// Add one block at `now`, returning whether the pool kept it: a block whose expiry is not
    /// admissible now (passed, or beyond `now + V`, so its reply would be refused by the first
    /// relay), or credit beyond `Q_max`, `ONION_SURB_POOL_MAX_BYTES`, or the shared exit budget,
    /// is dropped (D8).
    pub(crate) fn add(&mut self, now_ms: u128, surb: OnionSurb) -> bool {
        self.purge(now_ms);
        let footprint = surb.footprint_bytes();
        let fits_pool = surb.expiry().admissible_at(now_ms)
            && self.surbs.len() < ONION_SURB_POOL_CAPACITY
            && self
                .bytes
                .checked_add(footprint)
                .is_some_and(|next| next <= ONION_SURB_POOL_MAX_BYTES);
        if !fits_pool {
            return false;
        }
        if let Some(budget) = &self.shared_budget {
            if !budget.try_reserve(footprint) {
                return false;
            }
        }
        let arrival = self.arrivals;
        self.arrivals = self.arrivals.wrapping_add(1);
        self.bytes = self.bytes.saturating_add(footprint);
        self.surbs.insert((surb.expiry(), arrival), surb);
        true
    }

    /// Take the live block of least expiry at `now`, removing it from the pool.
    pub(crate) fn take(&mut self, now_ms: u128) -> Option<OnionSurb> {
        self.purge(now_ms);
        let (_, surb) = self.surbs.pop_first()?;
        self.release_bytes(surb.footprint_bytes());
        Some(surb)
    }

    /// Drop every block whose `x` has passed at `now`.
    fn purge(&mut self, now_ms: u128) {
        while self
            .surbs
            .first_key_value()
            .is_some_and(|((expiry, _), _)| expiry.has_passed_at(now_ms))
        {
            if let Some((_, surb)) = self.surbs.pop_first() {
                self.release_bytes(surb.footprint_bytes());
            }
        }
    }

    /// Subtract `footprint` from this pool's byte count and any attached shared exit budget.
    fn release_bytes(&mut self, footprint: usize) {
        self.bytes = self.bytes.saturating_sub(footprint);
        if let Some(budget) = &self.shared_budget {
            budget.release(footprint);
        }
    }
}
