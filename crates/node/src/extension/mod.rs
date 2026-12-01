//! This module provide basic mechanism.

mod dispatch;
pub mod ext;
pub mod protocols;
#[cfg(rings_native)]
pub mod transport;
use std::sync::Arc;

use futures::FutureExt;
use rings_core::lifecycle::StopToken;
use rings_core::message::AppMessage;
use rings_core::swarm::application::ApplicationData;
use rings_core::swarm::application::ApplicationDelivery;
use rings_core::swarm::application::ApplicationInbox;
use rings_core::swarm::application::ApplicationMessage;

pub use crate::extension::dispatch::DispatchDropCounters;
pub(crate) use crate::extension::dispatch::DispatchDrops;
use crate::extension::ext::Extensions;
use crate::extension::ext::LinkFact;
use crate::provider::Provider;

/// Observer of what the [`Backend`] reads from the application inbox: peer link facts and inbound
/// [`AppMessage`] frames.
///
/// The backend hands the observer each item in inbox order, before it reads the next. Facts are
/// the swarm's logical conclusions, never a physical connection state. The observer must not
/// block: it runs on the inbox's one reader.
pub trait BackendObserver: Send + Sync {
    /// A fact about this node's link to one peer, the same fact every namespace's queue is
    /// given: [`LinkFact::Admitted`] when the peer's transport is ready and it joined the local
    /// DHT, [`LinkFact::Retired`] when it left, whichever physical event or local decision caused
    /// it, and [`LinkFact::Dropped`] when the core's inbox dropped a message from it.
    fn link_fact(&self, _fact: LinkFact) {}

    /// An inbound [`AppMessage`] received from `from` before it is queued onto its namespace
    /// worker.
    fn app_message(&self, _from: rings_core::dht::Did, _app: &AppMessage) {}
}

/// Backend consumes the swarm's application inbox: it routes each inbound [`AppMessage`] to its
/// namespace's protocol via the [`Extensions`] registry, and hands link facts and application
/// messages to the optional [`BackendObserver`]. The registry is shared with the [`Provider`], so
/// protocols registered there are visible to inbound dispatch here. Each protocol's interpreter
/// does its IO through a namespace-scoped [`Scope`](ext::Scope).
///
/// The swarm never waits on the backend (#935): it reads at its own pace, and a full inbox
/// drops further live messages. Each registered namespace is dispatched by its own task, in the
/// order its messages arrived, so a protocol waiting on a slow send holds back neither another
/// namespace nor the peer facts; a namespace whose queue is full drops further messages,
/// counted, as the inbox does.
///
/// Every message the backend drops is counted in the provider's
/// [`dispatch_drop_counters`](Provider::dispatch_drop_counters).
pub struct Backend {
    /// Shared registry of protocol routes and node tasks.
    extensions: Extensions,
    /// Cumulative counters for dropped inbound envelopes.
    drops: Arc<DispatchDrops>,
    /// Optional observer for link facts and inbound [`AppMessage`] frames.
    observer: Option<Arc<dyn BackendObserver>>,
}

impl Backend {
    /// Create a new backend over a provider, sharing its protocol registry.
    pub fn new(provider: Arc<Provider>) -> Self {
        Self {
            extensions: provider.extensions(),
            drops: provider.dispatch_drops(),
            observer: None,
        }
    }

    /// Attach the observer that receives peer facts and inbound [`AppMessage`] frames.
    pub fn observed_by(mut self, observer: Arc<dyn BackendObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Consume `inbox` until the swarm is gone or `stop` is requested; the namespace workers it
    /// starts end with it once `stop` is requested.
    pub async fn serve(self, inbox: ApplicationInbox, stop: StopToken) {
        let mut namespaces = dispatch::NamespaceQueues::new(
            self.extensions.core(),
            Arc::clone(&self.drops),
            stop.clone(),
        );
        loop {
            let delivery = futures::select_biased! {
                () = stop.stopped().fuse() => return,
                delivery = inbox.next().fuse() => delivery,
            };
            let Some(delivery) = delivery else {
                return;
            };
            self.route(&mut namespaces, delivery);
        }
    }

    /// Route one item of the application inbox: an [`AppMessage`] to its namespace's queue, or a
    /// peer's admission (#843), retirement (#963), or drop (#969) as one [`LinkFact`] to every
    /// namespace's queue and to the observer. Never waits.
    fn route(&self, namespaces: &mut dispatch::NamespaceQueues, delivery: ApplicationDelivery) {
        match delivery {
            ApplicationDelivery::Message(ApplicationMessage {
                from,
                origin_delegatee,
                data: ApplicationData::App(app),
                ..
            }) => {
                if let Some(observer) = self.observer.as_deref() {
                    observer.app_message(from, &app);
                }
                namespaces.submit(from, origin_delegatee, app);
            }
            ApplicationDelivery::Event(event) => {
                if let Some(fact) = LinkFact::of(&event) {
                    namespaces.submit_link_fact(fact);
                    if let Some(observer) = self.observer.as_deref() {
                        observer.link_fact(fact);
                    }
                }
            }
            _ => {}
        }
    }
}
