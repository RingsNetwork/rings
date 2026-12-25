//! The onion runtime of one node: its data plane installed in the protocol registry, and the
//! client its own sessions and Kleisli pipelines dial through. One construction for native and
//! browser nodes; the platform decides only which worlds the exit's algebra registers.

use std::num::NonZeroUsize;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use futures::future::select;
use futures::future::Either;
use rings_runtime::sleep;

use super::circuit::OnionAlgebra;
use super::circuit::OnionCircuitProtocol;
use super::circuit::OnionCircuitShell;
use super::circuit::OnionClientTags;
use super::circuit::OnionInvokeBackend;
use super::circuit::OnionInvokeRegistry;
use super::circuit::OnionLinkFact;
use super::circuit::OnionLinkSender;
#[cfg(all(test, rings_native))]
use super::circuit::OnionLinkWitness;
use super::circuit::OnionLoopClient;
use super::circuit::ONION_CIRCUIT_NAMESPACE;
use super::exit_accounting::OnionExitAccounting;
#[cfg(any(not(rings_native), feature = "exit"))]
use super::https::OnionHttpsWorld;
use super::invoke_descriptor::OnionInvokePolicy;
use super::pipeline::OnionInvokePipeline;
use super::route::OnionPipelineRoute;
use super::session::dial;
use super::session::dial::OnionClientStream;
use super::session::dial::OnionSessionRequest;
#[cfg(any(not(rings_native), feature = "exit"))]
#[cfg(any(test, not(rings_native), feature = "exit"))]
use super::session::serve::OnionExitSessions;
use super::signature::OnionBackendName;
use super::signature::OnionInvokeShape;
use super::sphinx::class::OnionLoopClass;
use super::OnionEntryGuards;
use super::OnionExitOffer;
use super::OnionRouteError;
#[cfg(any(not(rings_native), feature = "exit"))]
use super::OnionServiceName;
use crate::error::Error;
use crate::error::Result;
use crate::extension::ext::Extensions;
use crate::extension::ext::Scope;

/// Installed onion runtime of one node.
#[derive(Clone)]
pub(crate) struct OnionRuntime {
    /// The data plane's scope, which the node's own loops are sent under.
    scope: Scope,
    /// The node's loop client.
    loops: OnionLoopClient,
    /// Shared `(shape, backend)` interpretation table for intermediate `invoke` evaluations.
    invokes: OnionInvokeRegistry,
    /// Shared entry-guard manager so stuck first-hop guards rotate on consecutive timeouts.
    entry_guards: Arc<OnionEntryGuards>,
    /// Network identifier scoping entry-guard state.
    network_id: u32,
    /// The witness of the data plane's link table.
    #[cfg(all(test, rings_native))]
    links: OnionLinkWitness,
    /// The exit services registered in the installed shell's algebra.
    #[cfg(all(test, rings_native))]
    registered_services: std::collections::BTreeSet<OnionServiceName>,
}

/// Node-owned onion configuration passed directly into [`OnionRuntime::install`], keeping
/// [`crate::extension::ext::Core`] orthogonal to onion-layer configuration and state.
pub(crate) struct OnionRuntimeConfig {
    /// Shared connection-slot roster exposed by the DHT (`PeerRing::edges`).
    pub(crate) slot_roster: Arc<rings_core::message::SlotRoster>,
    /// Shared entry-guard manager for this node's onion route builders.
    pub(crate) entry_guards: Arc<OnionEntryGuards>,
    /// Configured onion routing role for this node.
    pub(crate) role: super::OnionRole<OnionExitOffer>,
    /// Minimum idle cover-traffic floor for onion links.
    pub(crate) idle_floor: super::circuit::OnionIdleFloor,
    /// UDP bind and peer-IP admission settings for native onion exits.
    pub(crate) udp_bind_config: super::OnionUdpBindConfig,
    /// Process epoch cell for onion circuit keying.
    pub(crate) process_epoch: super::OnionProcessEpochCell,
}

impl OnionRuntime {
    /// Install the data plane of the processor behind `extensions` using `config`.
    pub(crate) fn install(extensions: &Extensions, config: OnionRuntimeConfig) -> Result<Self> {
        let core = extensions.core();
        let clock = core.clock().clone();
        let udp_bind_config = config.udp_bind_config;
        let exit_offer = config.role.exit().cloned();
        Self::install_with(extensions, config, |accounting, link_sender| {
            exit_algebra_with_clock_and_udp(
                exit_offer.as_ref(),
                accounting,
                link_sender,
                clock,
                udp_bind_config,
            )
        })
    }

    /// [`Self::install`] with a custom world-facing `algebra` builder; the node's shared
    /// [`OnionInvokeRegistry`] is attached automatically so intermediate `invoke` backends can be
    /// registered on the runtime.
    pub(crate) fn install_with(
        extensions: &Extensions,
        config: OnionRuntimeConfig,
        algebra: impl FnOnce(&OnionExitAccounting, &OnionLinkSender) -> OnionAlgebra,
    ) -> Result<Self> {
        let core = extensions.core();
        let clock = core.clock().clone();
        let rng = core.rng().clone();
        let link_sender = OnionLinkSender::new_with_rng(config.idle_floor, rng.clone());
        let tags = OnionClientTags::default();
        let accounting = OnionExitAccounting::new_with_clock(clock.clone());
        let invokes = OnionInvokeRegistry::new_with_clock(
            config.role.invoke(),
            link_sender.clone(),
            clock.clone(),
        );
        let capacity = NonZeroUsize::new(core.connection_registry_capacity()?)
            .ok_or_else(|| Error::InvalidConfig("connection registry of capacity 0".to_string()))?;
        let built_algebra = algebra(&accounting, &link_sender).with_invokes(invokes.clone());
        let shell = OnionCircuitShell::new_with_capabilities(
            crate::onion::circuit::OnionCircuitShellConfig {
                relays: config.role.registers_relay(),
                epoch: config.process_epoch,
                registry_capacity: capacity,
                slot_roster: config.slot_roster,
                tags: tags.clone(),
                link_sender: link_sender.clone(),
                algebra: built_algebra,
                clock: clock.clone(),
                rng: rng.clone(),
            },
        );
        #[cfg(all(test, rings_native))]
        let links = shell.link_witness();
        #[cfg(all(test, rings_native))]
        let registered_services = shell.registered_services();
        extensions.register(OnionCircuitProtocol, shell)?;
        let scope = Scope::new(core.clone(), ONION_CIRCUIT_NAMESPACE.to_string());
        // Registered first, so every admission after the read below reaches the data plane as a
        // fact behind it (`circuit::shell`, the linearisation obligation).
        let reconcile = OnionLinkFact::Reconcile.encode()?;
        let injecting = scope.clone();
        let tasks = injecting.tasks().clone();
        tasks.spawn(async move {
            if let Err(error) = injecting.inject(reconcile).await {
                tracing::warn!(%error, "onion data plane could not reconcile its link table");
            }
        })?;
        let entry_guards = config.entry_guards;
        let network_id = core.network_id();
        Ok(Self {
            scope,
            loops: OnionLoopClient::new_with_capabilities(
                core.did(),
                tags,
                link_sender,
                clock,
                rng,
            ),
            invokes,
            entry_guards,
            network_id,
            #[cfg(all(test, rings_native))]
            links,
            #[cfg(all(test, rings_native))]
            registered_services,
        })
    }

    /// The witness of the data plane's link table.
    #[cfg(all(test, rings_native))]
    pub(crate) fn links(&self) -> &OnionLinkWitness {
        &self.links
    }

    /// Register an `invoke` backend implementation `⟦(shape, backend)⟧` on this node's Σ-algebra.
    pub(crate) fn register_invoke(
        &self,
        shape: OnionInvokeShape,
        backend: OnionBackendName,
        policy: OnionInvokePolicy,
        backend_impl: impl OnionInvokeBackend + 'static,
    ) -> Result<()> {
        self.invokes.register(shape, backend, policy, backend_impl)
    }

    /// Open one session over its selected route and wait for the exit's answer.
    pub(crate) async fn open(&self, request: OnionSessionRequest) -> Result<OnionClientStream> {
        let guard = request.route.hops().guard().did;
        let result = dial::open(self.loops.clone(), self.scope.clone(), request).await;
        self.record_guard_result(guard, &result).await;
        result
    }

    /// Evaluate a one-shot Kleisli `pipeline` over `route` at its L3-minimal loop class, waiting
    /// up to `timeout` (clamped by the loop's expiry `x`).
    pub(crate) async fn invoke_with_class_and_timeout(
        &self,
        route: &OnionPipelineRoute,
        pipeline: &OnionInvokePipeline,
        class: OnionLoopClass,
        input: &[u8],
        timeout: Option<Duration>,
    ) -> Result<Vec<u8>> {
        let guard = route.hops().guard().did;
        let result = async {
            let (receiver, tag, expiry) = self
                .loops
                .send_pipeline(&self.scope, route, pipeline, class, input)
                .await?;
            let remaining_expiry_ms =
                u64::try_from(expiry.as_ms().saturating_sub(self.loops.clock().now_ms()))
                    .unwrap_or(u64::MAX);
            let expiry_bound = Duration::from_millis(remaining_expiry_ms);
            let wait_bound = timeout.map_or(expiry_bound, |requested| requested.min(expiry_bound));
            match select(pin!(receiver), pin!(sleep(wait_bound))).await {
                Either::Left((Ok(output), _)) => Ok(output),
                Either::Left((Err(_), _)) => {
                    self.loops.remove_tag(&tag);
                    Err(Error::OnionRouteError(OnionRouteError::PipelineFailed))
                }
                Either::Right((_, _)) => {
                    self.loops.remove_tag(&tag);
                    Err(Error::OnionRouteError(OnionRouteError::PipelineTimedOut))
                }
            }
        }
        .await;
        self.record_guard_result(guard, &result).await;
        result
    }

    /// Record a route success or first-hop timeout outcome against `guard` in entry-guard tracking.
    ///
    /// End-to-end timeouts (`OnionProxyRequestTimedOut`, `PipelineTimedOut`, `TcpOpenTimedOut`,
    /// `UdpOpenTimedOut`) can be induced by downstream relays, exits, or external targets and
    /// therefore must not permanently evict 30-day pinned entry guards (#1432).
    async fn record_guard_result<T>(&self, guard: rings_core::dht::Did, result: &Result<T>) {
        let outcome = match result {
            Ok(_) => Some(false),
            Err(Error::OnionRouteError(OnionRouteError::LinkSendTimedOut)) => Some(true),
            Err(_) => None,
        };
        if let Some(timed_out) = outcome {
            let now_ms = self.loops.clock().now_ms();
            if let Err(error) = self
                .entry_guards
                .record_route_outcome(self.network_id, guard, timed_out, now_ms)
                .await
            {
                tracing::warn!(%error, %guard, "failed to record onion entry-guard route outcome");
            }
        }
    }
}

/// Cross-platform handle for registering intermediate `invoke` backends and evaluating Kleisli
/// pipelines on both native and browser nodes (#834 Phase 2b).
#[derive(Clone)]
pub struct OnionPipelineHandle {
    /// Shared onion runtime used for invoke registration and pipeline evaluation.
    runtime: OnionRuntime,
}

impl OnionPipelineHandle {
    /// Wrap `runtime` in a cross-platform [`OnionPipelineHandle`].
    pub(crate) const fn new(runtime: OnionRuntime) -> Self {
        Self { runtime }
    }

    /// Register an intermediate `invoke` backend `⟦(shape, backend)⟧` on this node's Σ-algebra.
    pub fn register_invoke(
        &self,
        shape: OnionInvokeShape,
        backend: OnionBackendName,
        policy: OnionInvokePolicy,
        backend_impl: impl OnionInvokeBackend + 'static,
    ) -> Result<()> {
        self.runtime
            .register_invoke(shape, backend, policy, backend_impl)
    }

    /// Select a multi-stage route for `pipeline` from `processor`'s directory and evaluate it at
    /// `pipeline.loop_class()` (#834 D4, L3).
    pub async fn invoke_pipeline(
        &self,
        processor: &(impl crate::onion::OnionRouteProvider + ?Sized),
        pipeline: &OnionInvokePipeline,
        input: &[u8],
    ) -> Result<Vec<u8>> {
        let route = processor.build_onion_pipeline_route(pipeline).await?;
        self.invoke_pipeline_over_route(&route, pipeline, input)
            .await
    }

    /// Evaluate `pipeline` over an already selected `route` at `pipeline.loop_class()` (#834 L3).
    pub async fn invoke_pipeline_over_route(
        &self,
        route: &OnionPipelineRoute,
        pipeline: &OnionInvokePipeline,
        input: &[u8],
    ) -> Result<Vec<u8>> {
        self.invoke_pipeline_over_route_with_options(
            route,
            pipeline,
            pipeline.loop_class(),
            input,
            None,
        )
        .await
    }

    /// Evaluate `pipeline` over `route` with explicit loop `class` and optional caller `timeout`.
    pub async fn invoke_pipeline_over_route_with_options(
        &self,
        route: &OnionPipelineRoute,
        pipeline: &OnionInvokePipeline,
        class: OnionLoopClass,
        input: &[u8],
        timeout: Option<Duration>,
    ) -> Result<Vec<u8>> {
        self.runtime
            .invoke_with_class_and_timeout(route, pipeline, class, input, timeout)
            .await
    }
}

/// `⟦−⟧` of the offer: one session interpretation per offered service this platform
/// interprets, all sharing the exit accounting and the link sender.
#[cfg(all(test, rings_native))]
pub(super) fn exit_algebra(
    offer: Option<&OnionExitOffer>,
    accounting: &OnionExitAccounting,
    link_sender: &OnionLinkSender,
) -> OnionAlgebra {
    exit_algebra_with_clock(
        offer,
        accounting,
        link_sender,
        std::sync::Arc::new(rings_core::utils::SystemClock),
    )
}

/// [`exit_algebra`] driven by an explicit `clock` capability.
#[cfg(all(test, rings_native))]
pub(super) fn exit_algebra_with_clock(
    offer: Option<&OnionExitOffer>,
    accounting: &OnionExitAccounting,
    link_sender: &OnionLinkSender,
    clock: rings_core::utils::SharedClock,
) -> OnionAlgebra {
    exit_algebra_with_clock_and_udp(
        offer,
        accounting,
        link_sender,
        clock,
        super::OnionUdpBindConfig::default(),
    )
}

/// [`exit_algebra_with_clock`] with explicit `onion::udp` socket-binding configuration.
pub(super) fn exit_algebra_with_clock_and_udp(
    offer: Option<&OnionExitOffer>,
    accounting: &OnionExitAccounting,
    link_sender: &OnionLinkSender,
    clock: rings_core::utils::SharedClock,
    udp_bind_config: super::OnionUdpBindConfig,
) -> OnionAlgebra {
    let Some(offer) = offer else {
        return OnionAlgebra::default();
    };
    offer
        .services()
        .iter()
        .fold(OnionAlgebra::default(), |algebra, service| {
            let policy = offer.policy().clone();
            #[cfg(any(not(rings_native), feature = "exit"))]
            if *service == OnionServiceName::https() {
                return algebra.register(
                    service.clone(),
                    OnionExitSessions::new_with_clock(
                        OnionHttpsWorld::new(policy.clone(), accounting.clone()),
                        policy,
                        accounting.clone(),
                        link_sender.clone(),
                        clock.clone(),
                    ),
                );
            }
            #[cfg(all(rings_native, feature = "exit"))]
            if *service == OnionServiceName::udp() {
                return algebra.register(
                    service.clone(),
                    OnionExitSessions::new_with_clock(
                        super::udp::OnionUdpWorld::new(
                            policy.clone(),
                            accounting.clone(),
                            udp_bind_config,
                            clock.clone(),
                        ),
                        policy,
                        accounting.clone(),
                        link_sender.clone(),
                        clock.clone(),
                    ),
                );
            }
            #[cfg(all(rings_native, feature = "exit"))]
            {
                algebra.register(
                    service.clone(),
                    OnionExitSessions::new_with_clock(
                        super::tcp::OnionTcpWorld::new(policy.clone(), accounting.clone()),
                        policy,
                        accounting.clone(),
                        link_sender.clone(),
                        clock.clone(),
                    ),
                )
            }
            #[cfg(not(all(rings_native, feature = "exit")))]
            {
                let _ = (
                    service,
                    policy,
                    accounting,
                    link_sender,
                    &clock,
                    udp_bind_config,
                );
                algebra
            }
        })
}

#[cfg(all(test, rings_native))]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use super::*;
    use crate::onion::OnionExitPolicy;
    use crate::onion::OnionRole;
    use crate::tests::native::prepare_processor_with_onion_role;

    /// Regression (#1224 / #1229 item 5): `OnionRuntime::install` registers `ONION_CIRCUIT_NAMESPACE`
    /// and wires an exit algebra whose registered services equal the processor's offered services
    /// (`{}` for `Client` and `Relay`, and `offer.services()` for single- and dual-service `Exit`s),
    /// while `install_with` installs the caller-provided algebra verbatim.
    #[tokio::test]
    async fn test_install_registers_exact_offered_services_in_runtime_shell() -> Result<()> {
        let policy =
            OnionExitPolicy::from_target_strings(vec!["example.com:443".to_string()], Vec::new())?;
        let https_offer = OnionExitOffer::new([OnionServiceName::https()], policy.clone())?;
        let tcp_offer = OnionExitOffer::new([OnionServiceName::tcp()], policy.clone())?;
        let udp_offer = OnionExitOffer::new([OnionServiceName::udp()], policy.clone())?;
        let all_offer = OnionExitOffer::new(
            [
                OnionServiceName::tcp(),
                OnionServiceName::https(),
                OnionServiceName::udp(),
            ],
            policy.clone(),
        )?;

        for (role, expected) in [
            (OnionRole::Client, BTreeSet::new()),
            (OnionRole::Relay, BTreeSet::new()),
            (
                OnionRole::Exit(https_offer),
                BTreeSet::from([OnionServiceName::https()]),
            ),
            (
                OnionRole::Exit(tcp_offer),
                BTreeSet::from([OnionServiceName::tcp()]),
            ),
            (
                OnionRole::Exit(udp_offer),
                BTreeSet::from([OnionServiceName::udp()]),
            ),
            (
                OnionRole::Exit(all_offer),
                BTreeSet::from([
                    OnionServiceName::https(),
                    OnionServiceName::tcp(),
                    OnionServiceName::udp(),
                ]),
            ),
        ] {
            let processor = Arc::new(prepare_processor_with_onion_role(role).await);
            let config = processor.onion_runtime_config();
            let extensions = Extensions::new(processor);
            let runtime = OnionRuntime::install(&extensions, config)?;
            assert!(extensions.contains(ONION_CIRCUIT_NAMESPACE));
            assert_eq!(runtime.registered_services, expected);
        }

        // `install_with` installs the caller-chosen algebra even on a `Client` processor.
        let client = Arc::new(prepare_processor_with_onion_role(OnionRole::Client).await);
        let client_config = client.onion_runtime_config();
        let custom_extensions = Extensions::new(client);
        let custom_offer = OnionExitOffer::new([OnionServiceName::https()], policy)?;
        let custom_runtime = OnionRuntime::install_with(
            &custom_extensions,
            client_config,
            |accounting, link_sender| exit_algebra(Some(&custom_offer), accounting, link_sender),
        )?;
        assert_eq!(
            custom_runtime.registered_services,
            BTreeSet::from([OnionServiceName::https()])
        );
        Ok(())
    }
}
