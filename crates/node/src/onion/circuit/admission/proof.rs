//! Affine charge and admission-proof tokens for `crate::onion::circuit::admission`.

use crate::onion::OnionProcessEpoch;

/// Evidence of one charge, taken at `arrival_ms` by a state of this epoch; it is not bound to a
/// particular cell or to its units (the shell's obligation, see the Charging law). It is affine: it
/// is neither `Clone` nor `Copy`, only [`super::OnionAdmissionState::charge`] can build it, and
/// [`super::OnionAdmissionState::admit`] consumes it. Dropping it settles an invalid `α` or a
/// failed `γ`, which are already paid for.
#[must_use = "a charged cell is admitted with its token, or dropped after an invalid α or γ"]
#[derive(Debug)]
pub(crate) struct OnionAdmissionCharge {
    /// The cell's arrival: the monotone clock at its charge. The window is judged here.
    pub(super) arrival_ms: u128,
    /// The epoch of the state that charged the cell.
    pub(super) epoch: OnionProcessEpoch,
}

/// Affine proof token proving that an onion cell passed epoch, expiry-window, and replay checks.
///
/// Can only be constructed inside `crate::onion::circuit::admission` via [`Self::mint`].
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct OnionAdmissionProof(());

impl OnionAdmissionProof {
    /// Mint a fresh admission proof after all admission checks succeed.
    pub(super) const fn mint() -> Self {
        Self(())
    }
}
