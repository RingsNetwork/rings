//! `Hop_i`, one position of a loop, as a pure step over the hop's admission state (#834 D6,
//! L9; paper Algorithm Hop).
//!
//! ```text
//! cell from `from` at arr
//!   │ link ← the live link of `from`;  tk ← charge(link, u(b))        else Refused (no ECDH)
//!   ▼
//! γ = a live client tag t_⋄ ? ──yes──▶ Returned(t_⋄, cell)            position H + 1 (D6′)
//!   │ no
//!   ▼
//! peel χ under d_i (α, ECDH, γ)                                        else Dropped(Peel)
//! relay ∧ this node relays nothing                                     ⇒ Dropped(NotRelay)
//! relay ∧ next is no live link                                         ⇒ Dropped(NextNotLive)
//! admit(tk, e, x, ν)                                                   else Dropped(Admission)
//! step (AEZ layer off, or the consumer's open)                         else Dropped(Step)
//!   ├─ relay   ⇒ Relayed(next, cell)
//!   └─ f ∈ Σ_W ⇒ Consumed(f, ā, v, υ)
//! ```
//!
//! The step has no effect: time, the key and the client's tag table are arguments, and the only
//! state it changes is the admission state it is handed, so a trace of inputs determines the
//! trace of outcomes. The shell performs each outcome (send, deliver, dispatch).
//!
//! Laws (tested in `circuit::tests::test_hop`):
//!
//! - **Paid.** Every outcome but `Refused` charged `u(b)` exactly once, before any ECDH; a
//!   `Refused` cell was neither charged nor peeled.
//! - **At most once** (L9). A layer `(x, ν)` reaches `Relayed` or `Consumed` at most once per
//!   epoch; its replay is `Dropped(Admission(Replayed))`.
//! - **Identity** (L1). A `Relayed` cell has the received class and length, and its carry is the
//!   received carry with one AEZ layer removed.
//! - **Adjacency.** A `Relayed` cell's `next` is a live link, as of the link facts this node has
//!   applied, so a layer cannot make it emit toward a peer it has no link to. A link core has
//!   just admitted is live once its `Opened` is applied; until then its loops fail closed, so a
//!   session opened over a fresh guard before that fails with `LinkDown`.

use std::borrow::Borrow;

use rings_core::dht::Did;
use rings_core::ecc::kem::Secp256k1MlKem768SecretKey;

use super::admission::OnionAdmissionRejection;
use super::admission::OnionAdmissionState;
use super::admission::OnionChargeRejection;
use crate::onion::sphinx::cell::OnionCell;
use crate::onion::sphinx::cell::OnionStep;
use crate::onion::sphinx::cell::OnionStepError;
use crate::onion::sphinx::header::OnionLoopTag;
use crate::onion::sphinx::header::OnionPeelError;
use crate::onion::sphinx::layer::OnionLayerApplication;

/// What one received cell became at this hop.
#[derive(Debug)]
pub(crate) enum OnionHopOutcome {
    /// The cell was not charged, so it was not decrypted either.
    Refused(OnionChargeRejection),
    /// The cell was charged and then dropped.
    Dropped(OnionHopDrop),
    /// The layer's carry step: a relay layer forwards the cell to `next`, a symbol layer yields
    /// the application `(f, ā)`, its input and the reply block of its output.
    Stepped(OnionStep),
    /// A cell for this node as the client of a loop: its tag `t_⋄` names a live entry.
    Returned {
        /// `t_⋄`.
        tag: OnionLoopTag,
        /// The returning cell, undecrypted: its entry holds the key.
        cell: OnionCell,
    },
}

/// Why a charged cell was dropped.
#[derive(Debug, thiserror::Error)]
pub(crate) enum OnionHopDrop {
    /// Its header did not peel (an invalid `α` or `γ`, cover included).
    #[error(transparent)]
    Peel(#[from] OnionPeelError),
    /// Admission refused its layer (epoch, window or replay).
    #[error("admission refused the layer: {0:?}")]
    Admission(OnionAdmissionRejection),
    /// A relay layer reached a node that registers no `relay`.
    #[error("relay layer at a node that relays nothing")]
    NotRelay,
    /// A relay layer names a `next` that is not a live link of this node.
    #[error("relay layer names a next hop that is not a live link")]
    NextNotLive,
    /// Its carry step failed (a weak key, or the consumer's check).
    #[error(transparent)]
    Step(#[from] OnionStepError),
}

/// Run `Hop_i` on one cell received from `from` at `now`; see the module diagram. `relays` is
/// whether this node registers `relay`, and `is_client_tag` recognises the tags of its own loops.
pub(crate) fn hop<K: Borrow<Secp256k1MlKem768SecretKey>>(
    admission: &mut OnionAdmissionState,
    keys: &[K],
    relays: bool,
    is_client_tag: impl Fn(&OnionLoopTag) -> bool,
    from: Did,
    now_ms: u128,
    cell: OnionCell,
) -> OnionHopOutcome {
    let Some(link) = admission.live_link(from) else {
        return OnionHopOutcome::Refused(OnionChargeRejection::LinkNotLive);
    };
    let charged = match admission.charge(now_ms, link, cell) {
        Ok(charged) => charged,
        Err(rejection) => return OnionHopOutcome::Refused(rejection),
    };
    let tag = charged.value().loop_tag();
    if is_client_tag(&tag) {
        return OnionHopOutcome::Returned {
            tag,
            cell: charged.settle(),
        };
    }
    let peeled = match charged.peel(keys) {
        Ok(peeled) => peeled,
        Err(error) => return OnionHopOutcome::Dropped(error.into()),
    };
    if peeled.value().head().application == OnionLayerApplication::Relay {
        if !relays {
            return OnionHopOutcome::Dropped(OnionHopDrop::NotRelay);
        }
        // Decided on the head before replay admission and carry decipherment so an unforwardable
        // relay cell neither burns `(x, ν)` in the replay filter nor deciphers the slot.
        if admission.live_link(peeled.value().head().next).is_none() {
            return OnionHopOutcome::Dropped(OnionHopDrop::NextNotLive);
        }
    }
    let admitted = match peeled.admit(admission, now_ms) {
        Ok(admitted) => admitted,
        Err(rejection) => return OnionHopOutcome::Dropped(OnionHopDrop::Admission(rejection)),
    };
    admitted.step().map_or_else(
        |error| OnionHopOutcome::Dropped(error.into()),
        OnionHopOutcome::Stepped,
    )
}
