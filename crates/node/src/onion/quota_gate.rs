//! Shared windowed concurrency and rate quota gate for onion exit and invoke accounting.
//!
//! Both [`super::exit_accounting`] and [`super::invoke_accounting`] enforce the same primitive:
//! a global + per-previous-hop [`PeerQuota`] concurrency cap paired with a fixed-duration
//! sliding-reset usage window and an RAII slot lease.

use std::sync::Arc;
use std::sync::Mutex;

use rings_core::dht::Did;

use crate::error::Error;
use crate::error::Result;
use crate::peer_quota::PeerQuota;
use crate::sync_lock::lock;

/// Concurrency and fixed-window rate state shared by exit and invoke quota gates.
pub(super) struct WindowedQuotaGate {
    /// Active concurrency slots tracked globally and per previous hop.
    concurrency: PeerQuota,
    /// Hard ceiling on global concurrent slots regardless of descriptor policy.
    hard_max_concurrent: u32,
    /// Duration of one rate window in milliseconds.
    window_ms: u128,
    /// Start timestamp in milliseconds of the current window.
    window_start_ms: u128,
    /// Units (bytes or invocations) recorded in the current window.
    window_used: u64,
}

/// RAII lease for one admitted concurrency slot; dropping it releases the slot.
pub(crate) struct WindowedQuotaLease {
    /// Quota gate owning the reserved slot.
    gate: Arc<Mutex<WindowedQuotaGate>>,
    /// Previous-hop peer DID against which the slot was reserved.
    previous_hop: Did,
}

impl Drop for WindowedQuotaLease {
    fn drop(&mut self) {
        if let Ok(mut gate) = self.gate.lock() {
            let released = gate.concurrency.release(self.previous_hop);
            debug_assert!(released);
        }
    }
}

impl WindowedQuotaGate {
    /// Construct a fresh quota gate with hard global and per-previous-hop concurrency bounds
    /// and a `window_ms` rate window.
    pub(super) fn new(
        hard_max_concurrent: u32,
        hard_max_per_previous_hop: u32,
        window_ms: u128,
    ) -> Self {
        Self {
            concurrency: PeerQuota::new(
                hard_max_concurrent as usize,
                hard_max_per_previous_hop as usize,
            ),
            hard_max_concurrent,
            window_ms,
            window_start_ms: 0,
            window_used: 0,
        }
    }

    /// Start a new window at `now_ms` once the current one has elapsed.
    pub(super) fn refresh_window(&mut self, now_ms: u128) {
        if now_ms.saturating_sub(self.window_start_ms) >= self.window_ms {
            self.window_start_ms = now_ms;
            self.window_used = 0;
        }
    }

    /// Reject when active global slots have reached `effective_limit(requested_max, hard_max)`.
    fn check_global_capacity(&self, requested_max: u32) -> Result<()> {
        let limit = effective_limit(requested_max, self.hard_max_concurrent);
        if self.concurrency.total() >= limit as usize {
            return Err(Error::NoPermission);
        }
        Ok(())
    }

    /// Compute the next window usage after charging `units`, enforcing `max_per_window` (`0` =
    /// unlimited).
    fn checked_next_window_used(&self, units: u64, max_per_window: u64) -> Result<u64> {
        if max_per_window == 0 {
            return Ok(self.window_used.saturating_add(units));
        }
        self.window_used
            .checked_add(units)
            .filter(|next| *next <= max_per_window)
            .ok_or(Error::NoPermission)
    }

    /// Reserve one concurrency slot for `previous_hop` under `requested_max` (clamped by
    /// `self.hard_max_concurrent`).
    ///
    /// # Errors
    ///
    /// [`Error::NoPermission`] if the concurrency cap or per-hop share is full.
    #[cfg(any(test, not(rings_native), feature = "exit"))]
    pub(super) fn admit_slot(
        gate: &Arc<Mutex<Self>>,
        requested_max: u32,
        previous_hop: Did,
    ) -> Result<WindowedQuotaLease> {
        let mut guard = lock(gate)?;
        guard.check_global_capacity(requested_max)?;
        guard
            .concurrency
            .reserve(previous_hop)
            .map_err(|_| Error::NoPermission)?;
        drop(guard);
        Ok(WindowedQuotaLease {
            gate: Arc::clone(gate),
            previous_hop,
        })
    }

    /// Atomically reserve one concurrency slot and charge `1` window unit at `now_ms`.
    ///
    /// # Errors
    ///
    /// [`Error::NoPermission`] if concurrency, per-hop share, or per-window limit is exhausted.
    pub(super) fn admit_slot_and_charge_one(
        gate: &Arc<Mutex<Self>>,
        requested_max: u32,
        max_per_window: u64,
        previous_hop: Did,
        now_ms: u128,
    ) -> Result<WindowedQuotaLease> {
        let mut guard = lock(gate)?;
        guard.check_global_capacity(requested_max)?;
        guard.refresh_window(now_ms);
        // Validate the window budget before reserving the slot, and commit `window_used` only
        // after `reserve` succeeds so a rejected admission never leaks quota.
        let next_used = guard.checked_next_window_used(1, max_per_window)?;
        guard
            .concurrency
            .reserve(previous_hop)
            .map_err(|_| Error::NoPermission)?;
        guard.window_used = next_used;
        drop(guard);
        Ok(WindowedQuotaLease {
            gate: Arc::clone(gate),
            previous_hop,
        })
    }

    /// Record `units` in the current window at `now_ms` under `max_per_window` (`0` = unlimited).
    ///
    /// # Errors
    ///
    /// [`Error::NoPermission`] if adding `units` would exceed `max_per_window`.
    #[cfg(any(test, not(rings_native), feature = "exit"))]
    pub(super) fn record_units(
        &mut self,
        max_per_window: u64,
        units: u64,
        now_ms: u128,
    ) -> Result<()> {
        if max_per_window == 0 || units == 0 {
            return Ok(());
        }
        self.refresh_window(now_ms);
        self.window_used = self.checked_next_window_used(units, max_per_window)?;
        Ok(())
    }

    /// Remaining units available in the current window at `now_ms`, or `None` if unlimited.
    #[cfg(any(test, not(rings_native), feature = "exit"))]
    pub(super) fn remaining_units(&mut self, max_per_window: u64, now_ms: u128) -> Option<u64> {
        if max_per_window == 0 {
            return None;
        }
        self.refresh_window(now_ms);
        Some(max_per_window.saturating_sub(self.window_used))
    }

    /// Units recorded in the current window at `now_ms`.
    #[cfg(all(test, rings_native))]
    pub(super) fn window_used_at(&mut self, now_ms: u128) -> u64 {
        self.refresh_window(now_ms);
        self.window_used
    }
}

/// Clamp `requested` concurrency to `hard_limit`, treating `0` as the hard limit.
pub(super) const fn effective_limit(requested: u32, hard_limit: u32) -> u32 {
    if requested == 0 || requested > hard_limit {
        hard_limit
    } else {
        requested
    }
}
