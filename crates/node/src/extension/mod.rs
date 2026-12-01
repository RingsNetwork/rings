//! Extension protocol registration, per-namespace dispatch routing, and built-in protocols.

mod dispatch;
pub mod ext;
pub mod protocols;
#[cfg(rings_native)]
pub mod transport;

use rings_core::message::AppMessage;

pub use crate::extension::dispatch::DispatchDropCounters;
pub(crate) use crate::extension::dispatch::DispatchDrops;
pub(crate) use crate::extension::dispatch::NamespaceRouter;
#[cfg(test)]
use crate::extension::ext::Extensions;
use crate::extension::ext::LinkFact;

/// Observer of peer link facts and inbound [`AppMessage`] frames routed through the node's
/// extension router.
///
/// Facts are the swarm's logical conclusions, never a physical connection state. Observer callbacks
/// run inline on the non-blocking routing path and must never block.
pub trait BackendObserver: Send + Sync {
    /// A fact about this node's link to one peer, delivered alongside every namespace's queue:
    /// [`LinkFact::Admitted`] when the peer's transport is ready and it joined the local DHT,
    /// [`LinkFact::Retired`] when it left, and [`LinkFact::Dropped`] when core's inbox dropped a
    /// message from it.
    fn link_fact(&self, _fact: LinkFact) {}

    /// An inbound [`AppMessage`] received from `from` before it is queued onto its namespace
    /// worker.
    fn app_message(&self, _from: rings_core::dht::Did, _app: &AppMessage) {}
}
