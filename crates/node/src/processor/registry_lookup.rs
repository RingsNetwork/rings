//! Directory lookups, descriptor publication, and onion route construction on [`Node`].

use std::collections::BTreeSet;

use rings_core::dht::Did;
use rings_core::measure::PeerQuality;
use rings_core::message::DhtProtocolMode;
use rings_core::utils::SharedRng;

use super::Node;
#[cfg(all(test, feature = "node"))]
use crate::descriptor::RegistryElement;
use crate::error::Error;
use crate::error::Result;
use crate::onion::directory;
use crate::onion::directory::OnionDirectoryReader;
use crate::onion::proxy::OnionProxyProtocol;
use crate::onion::proxy::OnionProxyRoute;
use crate::onion::proxy::OnionProxyTarget;
use crate::onion::OnionEntryGuards;
use crate::onion::OnionExitDescriptor;
use crate::onion::OnionExitRegistration;
use crate::onion::ONION_EXITS_TOPIC;
use crate::online::OnlineNodeDescriptor;
use crate::online::ONLINE_NODES_TOPIC;
use crate::prelude::entry;
use crate::registration::OnlineNodeRegistration;
use crate::registration::RegistrationContext;

/// Refresh an active [`crate::onion::OnionRoute`]'s hop KEM and signing keys from `swarm`'s
/// `ONLINE_NODES_TOPIC` and `ONION_EXITS_TOPIC` registries (#1404, #1410).
pub(crate) async fn refresh_onion_route_from_swarm(
    swarm: &std::sync::Arc<rings_core::swarm::Swarm>,
    local_did: Did,
    now_ms: u128,
    route: &crate::onion::OnionRoute,
) -> Option<crate::onion::OnionRoute> {
    use std::time::Duration;

    use futures::future::Either;
    use rings_core::lifecycle::StopSource;
    use rings_core::message::ChordStorageInterfaceCacheChecker;

    let online_key = entry::Entry::gen_did(ONLINE_NODES_TOPIC).ok()?;
    let exits_key = entry::Entry::gen_did(ONION_EXITS_TOPIC).ok()?;
    let fetch_topic = |key: Did| {
        let swarm = std::sync::Arc::clone(swarm);
        async move {
            if swarm.peer_dids().is_empty() {
                return swarm.storage_check_cache(key).await;
            }
            let stop = StopSource::new();
            let token = stop.token();
            let fetch = std::pin::pin!(super::fetch_storage_entry_from_swarm_with_stop(
                &swarm, key, &token
            ));
            let timeout =
                std::pin::pin!(crate::onion::session::session_sleep(Duration::from_secs(5)));
            match futures::future::select(fetch, timeout).await {
                Either::Left((Ok(entry), _)) => entry,
                Either::Left((Err(_), _)) | Either::Right(_) => {
                    stop.request_stop();
                    swarm.storage_check_cache(key).await
                }
            }
        }
    };
    let (online_entry, exits_entry) =
        futures::future::join(fetch_topic(online_key), fetch_topic(exits_key)).await;
    let online_nodes = online_entry
        .as_ref()
        .map(OnlineNodeRegistration::descriptors_from_entry)
        .unwrap_or_default();
    let exits = exits_entry
        .as_ref()
        .map(OnionExitRegistration::descriptors_from_entry)
        .unwrap_or_default();
    Some(route.refresh_hop_keys(
        local_did,
        swarm.dht_protocol_mode(),
        now_ms,
        online_nodes,
        exits,
    ))
}

impl Node {
    /// Builds a [`RegistrationContext`] borrowing this node for descriptor publication.
    pub(in crate::processor) fn registration_context(&self) -> RegistrationContext<'_> {
        RegistrationContext::new(self)
    }

    /// This node's online descriptor under a lease issued at `now_ms` that is fresh for 90 s
    /// and ends with it, not yet heard.
    #[cfg(all(test, feature = "node"))]
    pub(in crate::processor) fn online_node_descriptor_at(
        &self,
        now_ms: u128,
    ) -> Result<OnlineNodeDescriptor> {
        self.online_node_registration.descriptor_at(
            &self.registration_context(),
            crate::registration::LeaseTerms {
                fresh_for_ms: 90_000,
                expires_at_ms: u64::try_from(now_ms + 90_000).unwrap_or(u64::MAX),
            },
        )
    }

    /// The registry entry under `topic` whose elements are `descriptors`.
    #[cfg(all(test, feature = "node"))]
    pub(crate) fn registry_entry<D: RegistryElement>(
        topic: &str,
        descriptors: Vec<D>,
    ) -> Result<entry::Entry> {
        let data = descriptors
            .into_iter()
            .map(|descriptor| descriptor.to_element().map_err(Error::CoreError))
            .collect::<Result<Vec<_>>>()?;

        Ok(entry::Entry::new(
            entry::Entry::gen_did(topic)?,
            data,
            entry::EntryKind::Data,
        ))
    }

    /// Publish this node's signed online descriptor to the online-node registry.
    pub async fn publish_online_node_descriptor(&self) -> Result<OnlineNodeDescriptor> {
        self.online_node_registration
            .publish_descriptor(&self.registration_context())
            .await
    }

    /// List signed online-node descriptors from the registry.
    ///
    /// The registry carrier is the join of every reply this node has observed (#864), with its
    /// own writes applied (#982): it ascends in the lattice order while cached and live, so this
    /// node lists what it registered itself whichever owner its lookup reaches, but a descriptor
    /// still leaves it on a tombstone, on an overwrite's reset floor, or at the element cap.
    /// Rerouted as [`Self::storage_fetch`] documents.
    pub async fn lookup_online_nodes(
        &self,
        include_expired: bool,
    ) -> Result<Vec<OnlineNodeDescriptor>> {
        let entry_key = entry::Entry::gen_did(ONLINE_NODES_TOPIC)?;

        let Some(entry) = self.fetch_storage_entry(entry_key).await? else {
            return Ok(vec![]);
        };

        let descriptors = OnlineNodeRegistration::descriptors_from_entry(&entry)
            .into_iter()
            .filter(|descriptor| descriptor.matches_dht_protocol(self.swarm.dht_protocol_mode()));

        Ok(OnlineNodeDescriptor::latest_valid_by_did(
            descriptors,
            self.clock().now_ms(),
            self.swarm.network_id(),
            include_expired,
        ))
    }

    /// List signed onion-exit descriptors from the application-layer exit registry.
    ///
    /// Like [`Self::lookup_online_nodes`], the carrier read is the join of the observed replies
    /// (#864) with this node's own writes applied (#982). Rerouted as [`Self::storage_fetch`]
    /// documents.
    pub async fn lookup_onion_exits(
        &self,
        service: &str,
        include_expired: bool,
    ) -> Result<Vec<OnionExitDescriptor>> {
        let entry_key = entry::Entry::gen_did(ONION_EXITS_TOPIC)?;
        let service = service.trim();

        let Some(entry) = self.fetch_storage_entry(entry_key).await? else {
            return Ok(vec![]);
        };

        Ok(self.select_onion_exits_from_entry(&entry, service, include_expired))
    }

    /// List signed intermediate `invoke` descriptors from [`crate::onion::ONION_INVOKES_TOPIC`],
    /// optionally filtered by `shape` and/or canonical `backend` name.
    pub async fn lookup_onion_invokes(
        &self,
        shape: Option<crate::onion::OnionInvokeShape>,
        backend: &str,
        include_expired: bool,
    ) -> Result<Vec<crate::onion::OnionInvokeDescriptor>> {
        let entry_key = entry::Entry::gen_did(crate::onion::ONION_INVOKES_TOPIC)?;
        let backend = backend.trim();
        let Some(entry) = self.fetch_storage_entry(entry_key).await? else {
            return Ok(vec![]);
        };
        Ok(
            crate::onion::OnionInvokeDescriptor::latest_valid_by_symbol_did(
                crate::onion::OnionInvokeRegistration::descriptors_from_entry(&entry),
                self.clock().now_ms(),
                self.swarm.network_id(),
                include_expired,
            )
            .into_iter()
            .filter(|desc| shape.is_none_or(|wanted| desc.shape == wanted))
            .filter(|desc| backend.is_empty() || desc.backend.as_str() == backend)
            .collect(),
        )
    }

    /// Build a guard-closed multi-hop route for an intermediate `invoke` Kleisli pipeline.
    pub async fn build_onion_pipeline_route(
        &self,
        pipeline: &crate::onion::OnionInvokePipeline,
    ) -> Result<crate::onion::OnionPipelineRoute> {
        crate::onion::directory::build_onion_pipeline_route(self, pipeline).await
    }

    /// Build a guard-closed multi-hop route for `pipeline` whose candidate stage
    /// [`crate::onion::OnionInvokeDescriptor`]s belong to `eligible_stage_dids`.
    pub async fn build_onion_pipeline_route_for_dids(
        &self,
        pipeline: &crate::onion::OnionInvokePipeline,
        eligible_stage_dids: &BTreeSet<Did>,
    ) -> Result<crate::onion::OnionPipelineRoute> {
        crate::onion::directory::build_onion_pipeline_route_filtered(self, pipeline, |desc| {
            eligible_stage_dids.contains(&desc.did)
        })
        .await
    }

    /// Build a guard-closed multi-hop route for `pipeline` whose candidate stage
    /// [`crate::onion::OnionInvokeDescriptor`]s satisfy `predicate`.
    pub async fn build_onion_pipeline_route_filtered(
        &self,
        pipeline: &crate::onion::OnionInvokePipeline,
        predicate: impl Fn(&crate::onion::OnionInvokeDescriptor) -> bool,
    ) -> Result<crate::onion::OnionPipelineRoute> {
        crate::onion::directory::build_onion_pipeline_route_filtered(self, pipeline, predicate)
            .await
    }

    /// Fetch a DHT registry `topic` and return the newest valid [`crate::descriptor::SignedDescriptor`]
    /// per DID at the node's current clock (#918).
    pub async fn lookup_registry_descriptors<D>(
        &self,
        topic: &str,
        include_expired: bool,
    ) -> Result<Vec<D>>
    where
        D: crate::descriptor::SignedDescriptor + crate::descriptor::RegistryElement,
    {
        let Some(entry) = self.fetch_topic_entry(topic).await? else {
            return Ok(Vec::new());
        };
        Ok(crate::descriptor::latest_valid_by_did(
            crate::descriptor::heard_descriptors::<D>(&entry),
            self.clock().now_ms(),
            self.swarm.network_id(),
            include_expired,
        ))
    }

    /// Fetch the raw normalized DHT [`entry::Entry`] stored under `topic`, if any.
    pub async fn fetch_topic_entry(&self, topic: &str) -> Result<Option<entry::Entry>> {
        let entry_key = entry::Entry::gen_did(topic)?;
        self.fetch_storage_entry(entry_key).await
    }

    /// Execute one registration pass for every configured [`crate::registration::RegistrationTask`]
    /// on this node.
    ///
    /// Hidden test/simulation helper: production nodes publish registrations exclusively through
    /// the cooperative daemon started by [`Self::listen`] / [`Self::listen_with`].
    #[doc(hidden)]
    pub async fn register_all_once(&self) -> Result<()> {
        let context = self.registration_context();
        for task in &self.registration_tasks {
            task.register_once(&context).await?;
        }
        Ok(())
    }

    /// Select the newest live exit registration per `(DID, service)` of `entry` offering
    /// `service` (every service when empty).
    fn select_onion_exits_from_entry(
        &self,
        entry: &entry::Entry,
        service: &str,
        include_expired: bool,
    ) -> Vec<OnionExitDescriptor> {
        OnionExitDescriptor::latest_valid_by_service_did(
            OnionExitRegistration::descriptors_from_entry(entry),
            self.clock().now_ms(),
            self.swarm.network_id(),
            include_expired,
        )
        .into_iter()
        .filter(|descriptor| service.is_empty() || descriptor.offers_service(service))
        .collect()
    }

    /// Build an onion proxy route for a client target through a target-agnostic proxy config.
    pub async fn build_onion_proxy_route(
        &self,
        proxy: OnionProxyProtocol,
        target: OnionProxyTarget,
    ) -> Result<OnionProxyRoute> {
        directory::build_onion_proxy_route(self, proxy, target).await
    }

    /// Register this node under the service name `name`.
    ///
    /// The registration is one appended element, so it expires by the element lifetime rule of
    /// [`crate::prelude::ChordStorageInterface`] unless it is registered again.
    pub async fn register_service(&self, name: &str) -> Result<()> {
        self.append_text_element(name, self.did().to_string())
            .await
            .map_err(|error| match error {
                Error::EntryError(error) => Error::ServiceRegisterError(error),
                error => error,
            })
    }
}

#[cfg_attr(all(feature = "browser", target_family = "wasm"), async_trait::async_trait(?Send))]
#[cfg_attr(
    not(all(feature = "browser", target_family = "wasm")),
    async_trait::async_trait
)]
impl OnionDirectoryReader for Node {
    fn local_did(&self) -> Did {
        self.did()
    }

    fn dht_protocol_mode(&self) -> DhtProtocolMode {
        self.swarm.dht_protocol_mode()
    }

    async fn live_online_nodes(&self) -> Result<Vec<OnlineNodeDescriptor>> {
        self.lookup_online_nodes(false).await
    }

    async fn live_onion_exits(&self, service: &str) -> Result<Vec<OnionExitDescriptor>> {
        self.lookup_onion_exits(service, false).await
    }

    async fn live_onion_invokes(&self) -> Result<Vec<crate::onion::OnionInvokeDescriptor>> {
        self.lookup_onion_invokes(None, "", false).await
    }

    async fn peer_qualities(&self) -> Vec<(Did, PeerQuality)> {
        self.peer_measurements()
            .await
            .into_iter()
            .map(|measurement| (measurement.did, measurement.quality))
            .collect()
    }

    fn direct_peer_dids(&self) -> BTreeSet<Did> {
        let local = self.did();
        self.swarm
            .peer_dids()
            .into_iter()
            .filter(|did| *did != local)
            .collect()
    }

    fn onion_entry_guards(&self) -> &OnionEntryGuards {
        self.onion_entry_guards.as_ref()
    }

    fn now_ms(&self) -> u128 {
        self.clock().now_ms()
    }

    fn route_rng(&self) -> SharedRng {
        self.rng().clone()
    }
}
