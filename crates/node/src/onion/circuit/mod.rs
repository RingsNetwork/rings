//! The onion loop data plane (#834 Phase 2a, #843).
//!
//! A loop is a client-sealed cycle `client → g → r → h → r′ → g → client` of Sphinx cells
//! (`onion::sphinx`): every edge carries one cell `α‖β‖γ‖y` of the loop's class `b`, exactly `b`
//! bytes, and every hop, `relay` or symbol, runs the same step `Hop_i`:
//!
//! ```text
//! wire cell ──decode──▶ Cell(from, cell) ──shell─▶ hop (pure, over the admission state)
//!                                                   ├─ Relayed(next, cell)   ─▶ link sender
//!                                                   ├─ Consumed(f, ā, v, υ)  ─▶ ⟦f⟧ in the algebra
//!                                                   ├─ Returned(t_⋄, cell)   ─▶ the tag's session
//!                                                   └─ Refused | Dropped
//! link facts (core Admitted/Retired/Dropped, a reconcile at install) ─▶ admission link table,
//!                                                   lanes, and the sessions on the link
//! ```
//!
//! Relays are stateless: the loop returns through fresh positions the client sealed, and the only
//! state of the data plane is the admission state (ledgers and the replay store, `admission`),
//! which the shell owns. Header integrity is `γ`, carry integrity is the consumer's AEZ
//! authenticator under a key only the client and the consumer hold, and the previous hop is the
//! authenticated transport link. A reply is authenticated by opening under `k_{c_n}`, which only
//! the client and the exit's process hold (#834, Prop. Reply authentication), so replies are
//! deniable.
//!
//! Every link emits at the constant rate of `send_outbox` (#880), real cells replacing cover.

mod admission;
mod codec;
mod expiry;
mod hop;
pub(crate) mod invoke;
mod loops;
mod protocol;
mod send_outbox;
mod shell;
mod tags;

#[cfg(all(test, rings_native))]
mod tests;

pub(crate) use admission::OnionAdmissionCharge;
pub(crate) use admission::OnionAdmissionLayer;
#[cfg(all(test, rings_native))]
pub(crate) use admission::OnionAdmissionLink;
pub(crate) use admission::OnionAdmissionProof;
pub(crate) use admission::ONION_ADMISSION_SENDER_UNITS;
pub(crate) use codec::OnionCircuitInput;
pub(crate) use codec::OnionLinkFact;
pub(crate) use expiry::OnionExpiry;
pub use invoke::OnionInvokeBackend;
pub use invoke::OnionInvokeCall;
pub use invoke::OnionInvokeFn;
pub(crate) use invoke::OnionInvokeRegistry;
pub(crate) use loops::OnionLoopClient;
pub(crate) use protocol::OnionCircuitProtocol;
use rings_core::dht::Did;
pub use send_outbox::OnionIdleFloor;
pub(crate) use send_outbox::OnionLinkSender;
pub(crate) use shell::OnionAlgebra;
pub(crate) use shell::OnionApplicationInput;
pub(crate) use shell::OnionCircuitShell;
pub(crate) use shell::OnionCircuitShellConfig;
#[cfg(any(test, not(rings_native), feature = "exit"))]
pub(crate) use shell::OnionInterpretation;
#[cfg(all(test, rings_native))]
pub(crate) use shell::OnionLinkWitness;
pub(crate) use tags::OnionClientTags;
pub(crate) use tags::OnionReply;
pub(crate) use tags::OnionReplySink;

/// Namespace of the onion data plane.
pub const ONION_CIRCUIT_NAMESPACE: &str = "onion-circuit";

pub use rings_sphinx::OnionReplayNonce;
pub(crate) use rings_sphinx::ONION_ADMISSION_WINDOW_MS;
pub(crate) use rings_sphinx::ONION_EXPIRY_OFFSET_MS;
pub(crate) use rings_sphinx::ONION_EXPIRY_QUANTUM_MS;

/// The next hop of one cell: the peer it is sent to over their direct link.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct OnionLink {
    /// The next hop's DID.
    peer: Did,
}

impl OnionLink {
    /// The link to `peer`.
    pub(crate) const fn new(peer: Did) -> Self {
        Self { peer }
    }
}
