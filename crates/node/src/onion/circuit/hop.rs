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
//! - **Paid.** Every outcome but `Refused` charged `u(b)` before the first decapsulation, and
//!   each additional decapsulation attempt against a retained key during rotation grace charges
//!   another `u(b)` before running; a `Refused` cell was neither charged nor peeled.
//! - **At most once** (L9). A layer `(x, ν)` reaches `Relayed` or `Consumed` at most once per
//!   epoch; its replay is `Dropped(Admission(Replayed))`.
//! - **Identity** (L1). A `Relayed` cell has the received class and length, and its carry is the
//!   received carry with one AEZ layer removed.
//! - **Adjacency.** A `Relayed` cell's `next` is a live link, as of the link facts this node has
//!   applied, so a layer cannot make it emit toward a peer it has no link to. A link core has
//!   just admitted is live once its `Opened` is applied; until then its loops fail closed, so a
//!   session opened over a fresh guard before that fails with `LinkDown`.

use std::borrow::Borrow;

use rings_core::crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use rings_core::dht::Did;

use super::admission::OnionAdmissionLink;
use super::admission::OnionAdmissionRejection;
use super::admission::OnionAdmissionState;
use super::admission::OnionChargeRejection;
use crate::onion::sphinx::cell::Charged;
use crate::onion::sphinx::cell::OnionAdmittedCell;
use crate::onion::sphinx::cell::OnionCell;
use crate::onion::sphinx::cell::OnionPeeledCell;
use crate::onion::sphinx::cell::OnionStep;
use crate::onion::sphinx::cell::OnionStepError;
use crate::onion::sphinx::class::OnionLoopClass;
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

/// Phase 1 of `Hop_i` (under admission lock): verify `from` is live and charge `u(b)` before any
/// header inspection or decapsulation.
pub(crate) fn hop_charge(
    admission: &mut OnionAdmissionState,
    from: Did,
    now_ms: u128,
    cell: OnionCell,
) -> Result<(OnionAdmissionLink, Charged<OnionCell>), OnionChargeRejection> {
    let link = admission
        .live_link(from)
        .ok_or(OnionChargeRejection::LinkNotLive)?;
    let charged = admission.charge(now_ms, link, cell)?;
    Ok((link, charged))
}

/// Phase 2 of `Hop_i` (outside admission lock): peel the charged cell's header, invoking
/// `charge_retry` before each additional decapsulation attempt beyond the first key.
pub(crate) fn hop_peel<K, F>(
    charged: Charged<OnionCell>,
    keys: &[K],
    mut charge_retry: F,
) -> Result<Charged<OnionPeeledCell>, OnionHopDrop>
where
    K: Borrow<Secp256k1MlKem768SecretKey>,
    F: FnMut(OnionLoopClass) -> Result<(), OnionChargeRejection>,
{
    charged
        .peel_with_charge(keys, |class| charge_retry(class).is_ok())
        .map_err(OnionHopDrop::from)
}

/// Phase 3 of `Hop_i` (under admission lock): check relay policy and next-hop liveness, then
/// admit the peeled layer (epoch, validity window, replay).
pub(crate) fn hop_admit(
    admission: &mut OnionAdmissionState,
    peeled: Charged<OnionPeeledCell>,
    relays: bool,
    now_ms: u128,
) -> Result<OnionAdmittedCell, OnionHopDrop> {
    if peeled.value().head().application == OnionLayerApplication::Relay {
        if !relays {
            return Err(OnionHopDrop::NotRelay);
        }
        // Decided on the head before replay admission and carry decipherment so an unforwardable
        // relay cell neither burns `(x, ν)` in the replay filter nor deciphers the slot.
        if admission.live_link(peeled.value().head().next).is_none() {
            return Err(OnionHopDrop::NextNotLive);
        }
    }
    peeled
        .admit_with(|charge, head| {
            admission.admit(now_ms, charge, super::OnionAdmissionLayer {
                epoch: head.epoch,
                expiry: head.expiry,
                tag: head.nonce,
            })
        })
        .map_err(OnionHopDrop::Admission)
}

/// Run `Hop_i` on one cell received from `from` at `now`; see the module diagram. `relays` is
/// whether this node registers `relay`, and `is_client_tag` recognises the tags of its own loops.
#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) fn hop<K: Borrow<Secp256k1MlKem768SecretKey>>(
    admission: &mut OnionAdmissionState,
    keys: &[K],
    relays: bool,
    is_client_tag: impl Fn(&OnionLoopTag) -> bool,
    from: Did,
    now_ms: u128,
    cell: OnionCell,
) -> OnionHopOutcome {
    let (link, charged) = match hop_charge(admission, from, now_ms, cell) {
        Ok(pair) => pair,
        Err(rejection) => return OnionHopOutcome::Refused(rejection),
    };
    let tag = charged.value().loop_tag();
    if is_client_tag(&tag) {
        return OnionHopOutcome::Returned {
            tag,
            cell: charged.settle(),
        };
    }
    let peeled = match hop_peel(charged, keys, |class| {
        admission.charge_peel_attempt(now_ms, link, class)
    }) {
        Ok(peeled) => peeled,
        Err(drop) => return OnionHopOutcome::Dropped(drop),
    };
    let admitted = match hop_admit(admission, peeled, relays, now_ms) {
        Ok(admitted) => admitted,
        Err(drop) => return OnionHopOutcome::Dropped(drop),
    };
    admitted.step().map_or_else(
        |error| OnionHopOutcome::Dropped(error.into()),
        OnionHopOutcome::Stepped,
    )
}
