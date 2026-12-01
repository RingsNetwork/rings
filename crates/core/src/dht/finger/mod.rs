//! FingerTable

#![deny(missing_docs)]

use crate::dht::Did;

/// Range-aware convergence state machine for this finger table.
mod convergence;

pub(crate) use convergence::finger_lookup_backoff_ms;
pub(crate) use convergence::finger_proof_end;
pub(crate) use convergence::FingerApplyOutcome;
pub(crate) use convergence::FingerConvergencePhase;
#[cfg(test)]
pub(crate) use convergence::FingerConvergenceProjection;
pub(crate) use convergence::FingerConvergenceState;
pub(crate) use convergence::FingerConvergenceStatus;
pub(crate) use convergence::FingerDeferOutcome;
pub use convergence::FingerFixRequest;
pub(crate) use convergence::FingerReportRejection;
pub(crate) use convergence::FingerRetireOutcome;
pub(crate) use convergence::FINGER_ADMISSION_TIMEOUT_MS;
#[cfg(test)]
pub(crate) use convergence::FINGER_LOOKUP_MIN_INTERVAL_MS;

/// Default number of Chord finger slots for a 160-bit `Did`.
pub const DEFAULT_FINGER_TABLE_SIZE: usize = 160;

/// Finger table of the Rings Chord DHT.
///
/// Equality compares the complete in-memory protocol state, including the
/// maintenance cursor, convergence ownership, evidence epochs, and retry
/// state. Call [`Self::list`] when only routing hints should be compared.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FingerTable {
    /// Local node whose outgoing fingers this table describes.
    did: Did,
    /// Fixed number of address-space slots maintained by this table.
    size: usize,
    /// Current inferred routing hint for each slot; `None` can mean self or unknown.
    finger: Vec<Option<Did>>,
    /// Verification and retry state attached to the inferred hints.
    ///
    /// This in-memory state binds every hint to freshness evidence, owns at
    /// most one maintenance request, and preserves retry pacing across topology
    /// transitions.
    convergence: FingerConvergenceState,
}

impl FingerTable {
    /// builder
    ///
    /// `Did` is represented by H160, so finger slots above 160 would wrap the
    /// `2^index` lookup target back into the same 160-bit space. Values above
    /// [`DEFAULT_FINGER_TABLE_SIZE`] are clamped; zero is allowed for tests that
    /// intentionally disable finger maintenance.
    pub fn new(did: Did, size: usize) -> Self {
        let size = size.min(DEFAULT_FINGER_TABLE_SIZE);
        Self {
            did,
            size,
            finger: vec![None; size],
            convergence: FingerConvergenceState::new(size),
        }
    }

    /// is empty
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The first occupied finger hint, if any.
    pub fn first(&self) -> Option<Did> {
        self.finger.iter().flatten().next().copied()
    }

    /// getter
    pub fn get(&self, index: usize) -> Option<Did> {
        self.finger.get(index).copied().flatten()
    }

    /// Replace the hint vector and invalidate only the evidence it changed.
    #[cfg(test)]
    fn mutate_hints(&mut self, next: Vec<Option<Did>>) {
        self.convergence
            .invalidate_hint_changes(&self.finger, &next);
        self.finger = next;
    }

    /// Seed one slot with a hint (test fixtures only).
    #[cfg(test)]
    pub(crate) fn set(&mut self, index: usize, did: Did) {
        tracing::debug!("set finger table index: {} did: {}", index, did);
        if index >= self.finger.len() {
            tracing::error!("set finger index out of range, index: {}", index);
            return;
        }
        if did == self.did {
            tracing::trace!("set finger table with self did, ignore it");
            return;
        }
        let mut next = self.finger.clone();
        if let Some(slot) = next.get_mut(index) {
            *slot = Some(did);
        }
        self.mutate_hints(next);
    }

    /// Remove a peer's hints in place (test fixtures only); the law is
    /// [`crate::dht::topology::remove_finger_peer`].
    #[cfg(test)]
    pub(crate) fn remove(&mut self, did: Did) {
        self.mutate_hints(crate::dht::topology::remove_finger_peer(&self.finger, did));
    }

    /// Check finger is contains some node
    pub fn contains(&self, v: Option<Did>) -> bool {
        self.finger.contains(&v)
    }

    /// The number of occupied finger hints.
    pub fn len(&self) -> usize {
        self.finger.iter().flatten().count()
    }

    /// Get the number of slots in this finger table.
    pub fn slot_count(&self) -> usize {
        self.size
    }

    /// Construct a [`FingerTable`] from raw hints and convergence state in tests.
    #[cfg(all(test, not(all(feature = "wasm", target_family = "wasm"))))]
    pub(crate) fn from_parts(
        did: Did,
        finger: Vec<Option<Did>>,
        convergence: FingerConvergenceState,
    ) -> Self {
        let size = finger.len();
        Self {
            did,
            size,
            finger,
            convergence,
        }
    }

    /// Borrow the convergence state associated with these finger hints in dummy transport tests.
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn convergence_state(&self) -> &FingerConvergenceState {
        &self.convergence
    }

    /// Decompose a test [`FingerTable`] back into its hints and convergence state.
    #[cfg(all(test, not(all(feature = "wasm", target_family = "wasm"))))]
    pub(crate) fn into_parts(self) -> (Vec<Option<Did>>, FingerConvergenceState) {
        (self.finger, self.convergence)
    }

    /// Prepare an exact slot request through the real convergence path.
    ///
    /// Test fixtures use a fixed monotonic timestamp and fresh UUID while the
    /// production state machine handles verification flags, attempt ownership,
    /// and pacing. An invalid slot returns `None` without creating work.
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn prepare_request_for_test(
        &mut self,
        slot: usize,
    ) -> Option<crate::dht::FingerFixRequest> {
        self.convergence
            .prepare_slot_for_test(&self.finger, slot, 1_000, crate::utils::new_uuid())
    }

    /// get finger list
    pub fn list(&self) -> &Vec<Option<Did>> {
        &self.finger
    }

    /// Reset finger table to empty vector
    #[cfg(test)]
    pub fn reset_finger(&mut self) {
        self.finger = vec![None; self.size];
        self.convergence = FingerConvergenceState::new(self.size);
    }

    /// Clone a finger table
    #[cfg(test)]
    pub fn clone_finger(self) -> Vec<Option<Did>> {
        self.finger
    }
}

#[cfg(test)]
mod test_finger;
