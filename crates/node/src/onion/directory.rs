//! Directory reader boundary for onion route construction.

use std::collections::BTreeSet;

use rings_core::dht::Did;
use rings_core::measure::PeerQuality;
use rings_core::message::DhtProtocolMode;
use rings_core::utils::Clock;
use rings_core::utils::SharedRng;
use rings_core::utils::SystemClock;

use super::invoke_descriptor::OnionInvokeDescriptor;
use super::pipeline::OnionInvokePipeline;
use super::route::select_onion_pipeline_route_from_candidates;
use super::route::OnionPipelineRoute;
use super::route::OnionPipelineRouteCandidates;
use super::route::OnionPipelineRouteRequest;
use super::select_onion_route_from_candidates;
use super::OnionEntryGuards;
use super::OnionExitDescriptor;
use super::OnionRoute;
use super::OnionRouteCandidates;
use super::OnionRouteError;
use super::OnionRouteRequest;
use crate::error::Error;
use crate::error::Result;
use crate::onion::proxy::OnionProxyProtocol;
use crate::onion::proxy::OnionProxyRoute;
use crate::onion::proxy::OnionProxyTarget;
use crate::online::OnlineNodeDescriptor;

/// Read-only directory effects required by onion route construction.
#[cfg_attr(rings_browser, async_trait::async_trait(?Send))]
#[cfg_attr(rings_native, async_trait::async_trait)]
pub(crate) trait OnionDirectoryReader: rings_runtime::MaybeSendSync {
    /// Return the local DID that must not appear as a selected relay.
    fn local_did(&self) -> Did;

    /// Return the local DHT protocol mode used to reject foreign directory entries.
    fn dht_protocol_mode(&self) -> DhtProtocolMode;

    /// Return live online-node descriptors eligible for relay filtering.
    async fn live_online_nodes(&self) -> Result<Vec<OnlineNodeDescriptor>>;

    /// Return live onion exits that offer `service`.
    async fn live_onion_exits(&self, service: &str) -> Result<Vec<OnionExitDescriptor>>;

    /// Return live intermediate `invoke` descriptors across the directory.
    async fn live_onion_invokes(&self) -> Result<Vec<OnionInvokeDescriptor>> {
        Ok(Vec::new())
    }

    /// Return local peer-quality observations for route weighting.
    async fn peer_qualities(&self) -> Vec<(Did, PeerQuality)>;

    /// Return the DIDs of directly connected peers eligible as first-hop guards.
    fn direct_peer_dids(&self) -> BTreeSet<Did>;

    /// Return the local entry-guard manager for this client.
    fn onion_entry_guards(&self) -> &OnionEntryGuards;

    /// Return the current Unix epoch timestamp in milliseconds for directory validation.
    fn now_ms(&self) -> u128 {
        SystemClock.now_ms()
    }

    /// Return the cryptographic RNG capability used to sample entry guards and route hops.
    fn route_rng(&self) -> SharedRng {
        SharedRng::system()
    }
}

/// Build an onion proxy route for a concrete target whose first hop is a directly connected peer.
pub(crate) async fn build_onion_proxy_route(
    reader: &impl OnionDirectoryReader,
    proxy: OnionProxyProtocol,
    target: OnionProxyTarget,
) -> Result<OnionProxyRoute> {
    let direct_peers = reader.direct_peer_dids();
    let allowed_peers = direct_peers.clone();
    let route = build_onion_proxy_route_with_first_hop(reader, proxy, target, move |did| {
        allowed_peers.contains(&did)
    })
    .await?;
    let first_hop = route.route.hops().guard().did;
    if first_hop != reader.local_did() && direct_peers.contains(&first_hop) {
        return Ok(route);
    }
    Err(Error::OnionRouteError(OnionRouteError::NoPermittedFirstHop))
}

/// Build an onion proxy route to `target` using `proxy` whose first hop satisfies `first_hop_permitted`.
pub(crate) async fn build_onion_proxy_route_with_first_hop(
    reader: &impl OnionDirectoryReader,
    proxy: OnionProxyProtocol,
    target: OnionProxyTarget,
    first_hop_permitted: impl Fn(Did) -> bool,
) -> Result<OnionProxyRoute> {
    let service_name = proxy.exit_service_name();
    let service = service_name.as_str().to_string();
    let now_ms = reader.now_ms();
    let directory_exits = OnionExitDescriptor::latest_valid_by_service_did(
        reader.live_onion_exits("").await?,
        now_ms,
        reader.dht_protocol_mode().network_id,
        false,
    );
    let service_exits = directory_exits
        .into_iter()
        .filter(|exit| exit.service == service_name)
        .collect::<Vec<_>>();
    if service_exits.is_empty() {
        return Err(Error::OnionRouteError(OnionRouteError::NoLiveExit {
            service,
        }));
    }
    let protocol_exits = service_exits
        .into_iter()
        .filter(|exit| proxy.accepts_exit_descriptor(exit))
        .collect::<Vec<_>>();
    if protocol_exits.is_empty() {
        return Err(Error::OnionRouteError(
            OnionRouteError::NoExitForProxyProtocol {
                service: service.clone(),
                protocol: proxy.label().to_string(),
            },
        ));
    }
    let policy_exits = protocol_exits
        .into_iter()
        .filter(|exit| {
            proxy.admits_target(&exit.policy, &target)
                && (exit.node_type != crate::online::OnlineNodeType::Browser
                    || super::target::validate_public_ip_literal(&target).is_ok())
        })
        .collect::<Vec<_>>();
    if policy_exits.is_empty() {
        return Err(Error::OnionRouteError(
            OnionRouteError::NoExitAllowsTarget {
                service,
                target: target.authority(),
            },
        ));
    }
    let request = OnionRouteRequest::from_service_name(service_name);
    let route =
        build_onion_route_from_exits(reader, request, policy_exits, first_hop_permitted).await?;

    Ok(OnionProxyRoute { target, route })
}

/// Build a guard-closed multi-hop route for an intermediate `invoke` Kleisli pipeline
/// whose first hop is a directly connected peer.
pub(crate) async fn build_onion_pipeline_route(
    reader: &impl OnionDirectoryReader,
    pipeline: &OnionInvokePipeline,
) -> Result<OnionPipelineRoute> {
    build_onion_pipeline_route_filtered(reader, pipeline, |_| true).await
}

/// Build a guard-closed multi-hop route for `pipeline` whose candidate `OnionInvokeDescriptor`s
/// satisfy `invoke_filter`.
pub(crate) async fn build_onion_pipeline_route_filtered(
    reader: &impl OnionDirectoryReader,
    pipeline: &OnionInvokePipeline,
    invoke_filter: impl Fn(&OnionInvokeDescriptor) -> bool,
) -> Result<OnionPipelineRoute> {
    let direct_peers = reader.direct_peer_dids();
    let allowed_peers = direct_peers.clone();
    let route = build_onion_pipeline_route_with_first_hop_and_filter(
        reader,
        pipeline,
        move |did| allowed_peers.contains(&did),
        invoke_filter,
    )
    .await?;
    let first_hop = route.hops().guard().did;
    if first_hop != reader.local_did() && direct_peers.contains(&first_hop) {
        return Ok(route);
    }
    Err(Error::OnionRouteError(OnionRouteError::NoPermittedFirstHop))
}

/// Build an onion pipeline route using predicates to filter permitted first hops and invoke descriptors.
pub(crate) async fn build_onion_pipeline_route_with_first_hop_and_filter(
    reader: &impl OnionDirectoryReader,
    pipeline: &OnionInvokePipeline,
    first_hop_permitted: impl Fn(Did) -> bool,
    invoke_filter: impl Fn(&OnionInvokeDescriptor) -> bool,
) -> Result<OnionPipelineRoute> {
    let request = OnionPipelineRouteRequest::from_pipeline(pipeline);
    let online_nodes = reader.live_online_nodes().await?;
    let invokes: Vec<_> = reader
        .live_onion_invokes()
        .await?
        .into_iter()
        .filter(invoke_filter)
        .collect();
    let now_ms = reader.now_ms();
    let candidates = OnionPipelineRouteCandidates::from_validated_descriptors(
        reader.local_did(),
        reader.dht_protocol_mode(),
        now_ms,
        online_nodes,
        invokes,
    );
    let qualities = reader.peer_qualities().await;
    let mut entropy = reader.route_rng();
    let first_hop_permitted = &first_hop_permitted;
    let guard_set = reader
        .onion_entry_guards()
        .select_relay_guards_at(
            reader.dht_protocol_mode().network_id,
            &candidates.relays,
            &qualities,
            now_ms,
            &mut entropy,
            first_hop_permitted,
        )
        .await?;
    select_onion_pipeline_route_from_candidates(
        &request,
        candidates,
        qualities,
        &mut entropy,
        |did| guard_set.contains(did) && first_hop_permitted(did),
    )
}

/// Select a guard-closed multi-hop route for `request` from pre-filtered `exits`.
async fn build_onion_route_from_exits(
    reader: &impl OnionDirectoryReader,
    request: OnionRouteRequest,
    exits: Vec<OnionExitDescriptor>,
    first_hop_permitted: impl Fn(Did) -> bool,
) -> Result<OnionRoute> {
    let online_nodes = reader.live_online_nodes().await?;
    let now_ms = reader.now_ms();
    let candidates = OnionRouteCandidates::from_validated_descriptors(
        reader.local_did(),
        reader.dht_protocol_mode(),
        now_ms,
        request.service_name(),
        online_nodes,
        exits,
    );
    let qualities = reader.peer_qualities().await;
    let mut entropy = reader.route_rng();
    let first_hop_permitted = &first_hop_permitted;
    let guard_set = reader
        .onion_entry_guards()
        .select_relay_guards_at(
            reader.dht_protocol_mode().network_id,
            &candidates.relays,
            &qualities,
            now_ms,
            &mut entropy,
            first_hop_permitted,
        )
        .await?;
    select_onion_route_from_candidates(&request, candidates, qualities, &mut entropy, |did| {
        guard_set.contains(did) && first_hop_permitted(did)
    })
}

/// High-level route provider boundary implemented by `Node` (`Processor`), keeping the `onion`
/// subsystem decoupled from the concrete `processor` module.
#[cfg_attr(rings_browser, async_trait::async_trait(?Send))]
#[cfg_attr(rings_native, async_trait::async_trait)]
pub trait OnionRouteProvider: rings_runtime::MaybeSendSync {
    /// Select a multi-stage route for `pipeline` from the node's directory.
    async fn build_onion_pipeline_route(
        &self,
        pipeline: &OnionInvokePipeline,
    ) -> Result<OnionPipelineRoute>;

    /// Select an onion proxy route for `protocol` and `target`.
    async fn build_onion_proxy_route(
        &self,
        protocol: OnionProxyProtocol,
        target: OnionProxyTarget,
    ) -> Result<OnionProxyRoute>;

    /// Spawn a node-scoped background task (e.g., an HTTP CONNECT proxy connection handler).
    #[cfg(rings_native)]
    fn spawn_background_task(&self, future: futures::future::BoxFuture<'static, ()>) -> Result<()>;
}

#[cfg_attr(rings_browser, async_trait::async_trait(?Send))]
#[cfg_attr(rings_native, async_trait::async_trait)]
impl<T: OnionRouteProvider + ?Sized> OnionRouteProvider for std::sync::Arc<T> {
    async fn build_onion_pipeline_route(
        &self,
        pipeline: &OnionInvokePipeline,
    ) -> Result<OnionPipelineRoute> {
        (**self).build_onion_pipeline_route(pipeline).await
    }

    async fn build_onion_proxy_route(
        &self,
        protocol: OnionProxyProtocol,
        target: OnionProxyTarget,
    ) -> Result<OnionProxyRoute> {
        (**self).build_onion_proxy_route(protocol, target).await
    }

    #[cfg(rings_native)]
    fn spawn_background_task(&self, future: futures::future::BoxFuture<'static, ()>) -> Result<()> {
        (**self).spawn_background_task(future)
    }
}

/// Refresh an active [`OnionRoute`]'s hop KEM and signing keys from live DHT descriptors via an
/// extension [`crate::extension::ext::Scope`] (#1404, #1410).
pub(crate) async fn refresh_onion_route_from_scope(
    scope: &crate::extension::ext::Scope,
    route: &OnionRoute,
) -> Option<OnionRoute> {
    use std::time::Duration;

    use crate::onion::OnionExitRegistration;
    use crate::onion::ONION_EXITS_TOPIC;
    use crate::online::ONLINE_NODES_TOPIC;
    use crate::prelude::entry;
    use crate::registration::OnlineNodeRegistration;

    let mode = scope.dht_protocol_mode()?;
    let online_key = entry::Entry::gen_did(ONLINE_NODES_TOPIC).ok()?;
    let exits_key = entry::Entry::gen_did(ONION_EXITS_TOPIC).ok()?;
    let timeout = Duration::from_secs(5);
    let (online_entry, exits_entry) = futures::future::join(
        scope.fetch_storage_entry_bounded(online_key, timeout),
        scope.fetch_storage_entry_bounded(exits_key, timeout),
    )
    .await;
    let online_nodes = online_entry
        .as_ref()
        .map(OnlineNodeRegistration::descriptors_from_entry)
        .unwrap_or_default();
    let exits = exits_entry
        .as_ref()
        .map(OnionExitRegistration::descriptors_from_entry)
        .unwrap_or_default();
    Some(route.refresh_hop_keys(scope.did(), mode, scope.now_ms(), online_nodes, exits))
}
