//! Host-projection [`Provider`] wrapper over the canonical [`Node`] kernel (browser WASM & C FFI).

use std::future::Future;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::Arc;

use rings_core::delegation::DelegateeKey;
use rings_core::delegation::DelegationBuilder;
use rings_core::dht::EntryStorage;
use rings_core::dht::RemovalStorage;
#[cfg(feature = "node")]
use rings_core::lifecycle::StopToken;
use rings_core::message::ReplayStorage;
use rings_core::storage::MemStorage;

use crate::error::Error;
use crate::error::Result;
pub use crate::extension::protocols::e2e::E2eEvent;
pub use crate::extension::protocols::e2e::TakeE2eEventsResponse;
use crate::mail::registration::MailOffer;
use crate::measure::MeasureStorage;
use crate::measure::PeriodicMeasure;
#[cfg(all(feature = "browser", target_family = "wasm"))]
pub(crate) use crate::node::BrowserDirectoryEndpoint;
#[cfg(not(all(feature = "browser", target_family = "wasm")))]
use crate::node::DelegationHorizon;
pub use crate::node::LocalRpcMethod;
pub use crate::node::LookupRegistryResponse;
use crate::node::Node;
use crate::node::NodeBuilder;
use crate::node::NodeConfig;
pub use crate::node::OnionEligibleStage;
pub use crate::node::OnionInvokeRpcRequest;
pub use crate::node::OnionInvokeRpcResponse;
pub use crate::node::RegistryElementSnapshot;
pub use crate::node::SigningHorizonSnapshot;
use crate::node::CLOSE_DRAIN_TIMEOUT;
use crate::onion::OnionEntryGuardStorage;
use crate::prelude::wasm_export;
use crate::release::StoresReleased;

#[cfg(all(feature = "browser", target_family = "wasm"))]
pub mod browser;
#[cfg(feature = "ffi")]
pub mod ffi;

/// Host-projection [`Provider`] wrapping a shared [`Node`] kernel for browser WASM and C FFI.
///
/// Dereferences directly to [`Node`] in Rust so every [`Node`] capability (`extensions`,
/// `register_protocol`, `send`, `onion_pipeline`, `onion_circuit`, `set_backend`,
/// `application_service`, `register_local_rpc_method`, `lookup_registry_raw`, `onion_invoke_raw`,
/// `request_internal`, `peer_measurements`, `did`, etc.) is shared without a duplicate registry or
/// forwarding layer (`#1378`).
#[derive(Clone)]
#[wasm_export]
pub struct Provider {
    /// Canonical node kernel managing the swarm, DHT, extensions, and local RPC.
    pub(crate) node: Arc<Node>,
    /// Retained browser inbox and its recipient, shared by provider clones.
    #[cfg(all(feature = "browser", target_family = "wasm"))]
    browser_mail: Option<std::rc::Rc<browser::provider::mail::BrowserMail>>,
    /// Best-effort `pagehide` departure listener for browser providers (#1057).
    #[cfg(all(feature = "browser", target_family = "wasm"))]
    pagehide: Option<std::rc::Rc<browser::provider::listener::PagehideListener>>,
}

impl Deref for Provider {
    type Target = Node;

    fn deref(&self) -> &Self::Target {
        &self.node
    }
}

/// Async signer, without `Send` required on browser WASM.
#[cfg(all(feature = "browser", target_family = "wasm"))]
pub type AsyncSigner = Box<dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Vec<u8>>>>>>;

/// Async signer requiring `Send` on native targets.
#[cfg(not(all(feature = "browser", target_family = "wasm")))]
pub type AsyncSigner = Box<dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Vec<u8>>> + Send>>>;

/// Signer supporting either synchronous or asynchronous delegation signing.
#[allow(clippy::type_complexity)]
pub enum Signer {
    /// Synchronous signer closure.
    Sync(Box<dyn Fn(String) -> Result<Vec<u8>>>),
    /// Asynchronous signer closure.
    Async(AsyncSigner),
}

/// Persistent stores a [`Provider`] / [`Node`] is built over, each optional.
#[derive(Default)]
pub(crate) struct ProviderStores {
    /// The DHT data store (element sides).
    pub(crate) entry: Option<EntryStorage>,
    /// The relay-inbox store.
    pub(crate) relay: Option<EntryStorage>,
    /// The store of the data namespace's remove sides (#920).
    pub(crate) removals: Option<RemovalStorage>,
    /// The peer measurement store.
    pub(crate) measure: Option<MeasureStorage>,
    /// The onion entry-guard store.
    pub(crate) guards: Option<OnionEntryGuardStorage>,
    /// The transaction replay store.
    pub(crate) replay: Option<ReplayStorage>,
    /// Release witnesses of the persistent stores above.
    pub(crate) released: StoresReleased,
}

impl Provider {
    /// Project a [`Provider`] directly over an `Arc<Node>`.
    pub fn from_node(node: Arc<Node>) -> Self {
        #[cfg(all(feature = "browser", target_family = "wasm"))]
        let pagehide =
            browser::provider::listener::PagehideListener::register(&node).map(std::rc::Rc::new);
        Self {
            node,
            #[cfg(all(feature = "browser", target_family = "wasm"))]
            browser_mail: None,
            #[cfg(all(feature = "browser", target_family = "wasm"))]
            pagehide,
        }
    }

    /// Compatibility constructor projecting a [`Provider`] over `processor` (`Arc<Node>`).
    pub fn from_processor(processor: Arc<Node>) -> Self {
        Self::from_node(processor)
    }

    /// Borrow the underlying `Arc<Node>`.
    pub const fn node(&self) -> &Arc<Node> {
        &self.node
    }

    /// Compatibility accessor returning the underlying `Arc<Node>`.
    pub const fn processor(&self) -> &Arc<Node> {
        &self.node
    }

    /// Renew this node's active session key in process at `self.clock().now_ms()`.
    #[cfg(not(all(feature = "browser", target_family = "wasm")))]
    pub fn renew_delegatee_key(&self, next: DelegateeKey) -> Result<DelegationHorizon> {
        self.node.renew_delegatee_key_now(next)
    }

    /// Close this node and release every store it holds (#1085).
    ///
    /// Executes [`Node::close_owned`] across all 5 phases (`stop -> drain -> network -> flush ->
    /// release`), dropping browser attachments before store release.
    pub async fn close(self) -> Result<()> {
        self.close_with_drain_timeout(CLOSE_DRAIN_TIMEOUT).await
    }

    /// Runs [`Self::close`] with an explicit per-phase `drain_timeout`.
    pub(crate) async fn close_with_drain_timeout(
        self,
        drain_timeout: std::time::Duration,
    ) -> Result<()> {
        let closed = self.node.stop_and_drain_network(drain_timeout).await;
        let Self {
            node,
            #[cfg(all(feature = "browser", target_family = "wasm"))]
            browser_mail,
            #[cfg(all(feature = "browser", target_family = "wasm"))]
            pagehide,
        } = self;
        #[cfg(all(feature = "browser", target_family = "wasm"))]
        drop((browser_mail, pagehide));
        node.finish_close_release(closed, drain_timeout).await
    }

    /// Create a provider instance over `stores`.
    #[allow(dead_code)]
    pub(crate) async fn new_provider_with_storage_internal(
        config: NodeConfig,
        stores: ProviderStores,
    ) -> Result<Provider> {
        Self::new_provider_with_storage_and_mail_internal(config, stores, None).await
    }

    /// Build a [`Node`] over `stores` (with optional `mail_offer`).
    #[allow(dead_code)]
    pub(crate) async fn build_node_with_stores(
        config: NodeConfig,
        stores: ProviderStores,
        mail_offer: Option<MailOffer>,
    ) -> Result<Arc<Node>> {
        let ProviderStores {
            entry: entry_storage,
            relay: relay_storage,
            removals: removal_storage,
            measure: measure_storage,
            guards: onion_entry_guard_storage,
            replay: replay_storage,
            released,
        } = stores;
        let entry_storage = entry_storage.unwrap_or_else(|| Box::new(MemStorage::new()));
        let measure_storage = measure_storage.unwrap_or_else(|| Box::new(MemStorage::new()));
        let onion_entry_guard_storage =
            onion_entry_guard_storage.unwrap_or_else(|| Box::new(MemStorage::new()));

        let measure =
            PeriodicMeasure::new_with_shared_clock(measure_storage, config.clock().clone()).await?;

        let builder = NodeBuilder::from_config(&config)?
            .storage(entry_storage)
            .onion_entry_guard_storage(onion_entry_guard_storage)
            .measure(measure)
            .stores_released(released);
        let builder = match replay_storage {
            Some(replay_storage) => builder.replay_storage(replay_storage),
            None => builder,
        };
        let builder = match relay_storage {
            Some(relay_storage) => builder.relay_storage(relay_storage),
            None => builder,
        };
        let builder = match removal_storage {
            Some(removal_storage) => builder.removal_storage(removal_storage),
            None => builder,
        };
        let builder = match mail_offer {
            Some(offer) => builder.receive_mail(offer),
            None => builder,
        };

        Ok(Arc::new(builder.build()?))
    }

    /// Build a [`Node`] over `stores` (with optional `mail_offer`) and wrap it in a [`Provider`].
    #[allow(dead_code)]
    async fn new_provider_with_storage_and_mail_internal(
        config: NodeConfig,
        stores: ProviderStores,
        mail_offer: Option<MailOffer>,
    ) -> Result<Provider> {
        Ok(Self::from_node(
            Self::build_node_with_stores(config, stores, mail_offer).await?,
        ))
    }

    /// Create a [`Provider`] by minting a session key via `signer` over `stores`.
    #[allow(dead_code)]
    pub(crate) async fn new_provider_internal(
        network_id: u32,
        ice_servers: String,
        stabilize_interval: u64,
        account: String,
        account_type: String,
        signer: Signer,
        stores: ProviderStores,
    ) -> Result<Provider> {
        Self::new_provider_internal_with_config(
            network_id,
            ice_servers,
            stabilize_interval,
            account,
            account_type,
            signer,
            stores,
            core::convert::identity,
        )
        .await
    }

    /// Mints a new delegated session key for `account` using the supplied `signer`.
    #[allow(dead_code)]
    pub(crate) async fn mint_delegatee_key(
        account: String,
        account_type: String,
        signer: Signer,
    ) -> Result<DelegateeKey> {
        let mut sk_builder = DelegationBuilder::new(account, account_type);
        let proof = sk_builder
            .try_unsigned_proof()
            .map_err(Error::InternalError)?;
        let sig = match signer {
            Signer::Sync(s) => s(proof)?,
            Signer::Async(s) => s(proof).await?,
        };
        sk_builder = sk_builder.set_delegator_signature(sig);
        sk_builder.build().map_err(Error::InternalError)
    }

    /// Mints a session key, customizes [`NodeConfig`] via `configure`, and constructs a [`Provider`].
    #[allow(dead_code, clippy::too_many_arguments)]
    pub(crate) async fn new_provider_internal_with_config(
        network_id: u32,
        ice_servers: String,
        stabilize_interval: u64,
        account: String,
        account_type: String,
        signer: Signer,
        stores: ProviderStores,
        configure: impl FnOnce(NodeConfig) -> NodeConfig,
    ) -> Result<Provider> {
        let delegatee_key = Self::mint_delegatee_key(account, account_type, signer).await?;
        let config = NodeConfig::new(network_id, ice_servers, delegatee_key, stabilize_interval);
        let config = configure(config);
        Self::new_provider_with_storage_internal(config, stores).await
    }
}

#[cfg(feature = "node")]
impl Provider {
    /// Listen for messages until this future is dropped or aborted, installing the onion runtime
    /// first when this node's role registers `relay`.
    pub async fn listen(&self) -> Result<()> {
        self.node.install_relay_onion_runtime()?;
        self.node.listen().await;
        Ok(())
    }

    /// Listen for messages until `stop` requests cooperative shutdown, installing the onion
    /// runtime first when this node's role registers `relay`.
    pub async fn listen_with(&self, stop: StopToken) -> Result<()> {
        self.node.install_relay_onion_runtime()?;
        self.node.listen_with(stop).await;
        Ok(())
    }
}

#[cfg(all(test, feature = "node", not(target_family = "wasm")))]
mod local_rpc_tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use rings_core::delegation::DelegateeKey;
    use rings_core::ecc::SecretKey;
    use rings_core::storage::MemStorage;
    use serde_json::json;

    use super::LocalRpcMethod;
    use crate::node::Node;
    use crate::node::NodeBuilder;
    use crate::node::NodeConfig;

    struct EchoMethod;

    #[async_trait]
    impl LocalRpcMethod for EchoMethod {
        async fn call(&self, params: serde_json::Value) -> crate::error::Result<serde_json::Value> {
            Ok(params)
        }
    }

    fn test_node() -> crate::error::Result<Arc<Node>> {
        let key = SecretKey::random();
        let delegatee_key = DelegateeKey::new_with_seckey(&key)?;
        let config = NodeConfig::new(1, String::new(), delegatee_key, 200).dht_virtual_nodes(0);
        let replay = Box::new(MemStorage::new());
        Ok(Arc::new(
            NodeBuilder::from_config(&config)?
                .advertise_presence(false)
                .replay_storage(replay)
                .build()?,
        ))
    }

    #[tokio::test]
    async fn register_local_rpc_method_rejects_builtins_whitespace_and_duplicates(
    ) -> crate::error::Result<()> {
        let node = test_node()?;
        for invalid in [
            "",
            "   ",
            " customMethod",
            "customMethod ",
            "nodeDid",
            "connectPeerViaHttp",
            "ConnectPeerViaHttp",
            "takeE2eEvents",
            "dispatchDropCounters",
            "signingHorizon",
            "renewDelegateeKey",
            "lookupRegistry",
            "onionInvoke",
        ] {
            assert!(
                node.register_local_rpc_method(invalid, EchoMethod).is_err(),
                "expected {invalid:?} to be rejected"
            );
        }

        node.register_local_rpc_method("ext.echo", EchoMethod)?;
        assert!(
            node.register_local_rpc_method("ext.echo", EchoMethod)
                .is_err(),
            "duplicate custom RPC method must be rejected"
        );
        let echoed = node
            .request_internal("ext.echo".to_string(), json!({"hello": "world"}))
            .await?;
        assert_eq!(echoed, json!({"hello": "world"}));
        node.close_owned().await?;
        Ok(())
    }
}
