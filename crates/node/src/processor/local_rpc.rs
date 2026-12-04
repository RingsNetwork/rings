//! Built-in and custom local JSON-RPC primitives directly on [`Node`].

use std::collections::BTreeSet;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
use rings_core::ecc::PublicKey;
use rings_rpc::protos::rings_node_handler::InternalRpcHandler;
use rings_runtime::MaybeSendSync;
use serde::Deserialize;
use serde::Serialize;

use super::Node;
use crate::error::Error;
use crate::error::Result;

/// JSON/JS-safe snapshot of this node's active delegation signing horizon.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SigningHorizonSnapshot {
    /// Delegation expiry timestamp in Unix epoch milliseconds (decimal string).
    pub expires_at_ms: String,
    /// First millisecond at which outbound frames can no longer be signed (decimal string).
    pub horizon_ms: String,
    /// Milliseconds remaining before `horizon_ms` at snapshot time (decimal string).
    pub remaining_ms: String,
    /// Whether this node can sign outbound frames at snapshot time.
    pub signs_now: bool,
}

/// Serde helper serializing `u128` timestamps as decimal strings while accepting strings or `u64` numbers.
mod u128_decimal_string {
    use serde::de::Error as _;
    use serde::Deserialize;
    use serde::Deserializer;
    use serde::Serializer;

    /// Untagged JSON input representation accepting either a decimal string or a `u64` integer.
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrU64 {
        /// Decimal string representation of a `u128`.
        Str(String),
        /// Numeric `u64` representation promoted to `u128`.
        Num(u64),
    }

    /// Serializes `value` as a base-10 decimal string.
    pub(super) fn serialize<S: Serializer>(value: &u128, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }

    /// Deserializes a `u128` from either a decimal string or a `u64` JSON number.
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<u128, D::Error> {
        match StringOrU64::deserialize(deserializer)? {
            StringOrU64::Str(raw) => raw.parse::<u128>().map_err(D::Error::custom),
            StringOrU64::Num(num) => Ok(u128::from(num)),
        }
    }
}

/// One raw element observed in a DHT registry carrier (`lookupRegistry`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryElementSnapshot {
    /// Base64-encoded `rings_codec` element bytes.
    pub data_base64: String,
    /// CRDT dot logical timestamp `τ*` in Unix epoch milliseconds (decimal string in JSON).
    #[serde(with = "u128_decimal_string")]
    pub heartbeat_at_ms: u128,
}

/// Response returned by the generic `lookupRegistry` local RPC primitive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LookupRegistryResponse {
    /// Queried DHT registry topic string.
    pub topic: String,
    /// Local overlay network identifier.
    pub network_id: u32,
    /// Local node clock timestamp in Unix epoch milliseconds when read (decimal string in JSON).
    #[serde(with = "u128_decimal_string")]
    pub now_ms: u128,
    /// Normalized elements currently carried in the registry entry.
    pub elements: Vec<RegistryElementSnapshot>,
}

/// Optional concrete stage filter `(did, process_epoch, delegatee_public_key)` for `onionInvoke`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnionEligibleStage {
    /// Candidate stage node account [`Did`].
    pub did: Did,
    /// Optional concrete [`crate::onion::OnionProcessEpoch`] of the target process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_epoch: Option<crate::onion::OnionProcessEpoch>,
    /// Optional concrete session [`PublicKey<33>`] of the target process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegatee_public_key: Option<PublicKey<33>>,
}

/// Request payload for the generic 1-stage `onionInvoke` local RPC primitive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnionInvokeRpcRequest {
    /// Closed `invoke<In, Out, L>` shape symbol.
    pub shape: crate::onion::OnionInvokeShape,
    /// Canonical open backend name `ω`.
    pub backend: crate::onion::OnionBackendName,
    /// Optional base64-encoded inline constants `ā′`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constants_base64: Option<String>,
    /// Base64-encoded fixed-width input frame (`0` bytes for `Unit`).
    #[serde(default)]
    pub input_base64: String,
    /// Optional eligible stage DID allowlist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eligible_dids: Option<Vec<Did>>,
    /// Optional eligible concrete `(did, process_epoch)` stage allowlist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eligible_stages: Option<Vec<OnionEligibleStage>>,
    /// Optional caller timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Response payload returned by the generic `onionInvoke` local RPC primitive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnionInvokeRpcResponse {
    /// Account [`Did`] of the selected stage host.
    pub stage_did: Did,
    /// Process epoch (`OnionProcessEpoch`) of the selected stage host.
    pub stage_process_epoch: crate::onion::OnionProcessEpoch,
    /// Session delegatee public key (`PublicKey<33>`) of the selected stage host.
    pub stage_delegatee_public_key: PublicKey<33>,
    /// Base64-encoded fixed-width output frame returned by the stage.
    pub output_base64: String,
}

/// Remote JSON-RPC directory endpoint used by browser onion lookups.
#[cfg(all(feature = "browser", target_family = "wasm"))]
#[derive(Clone)]
pub(crate) struct BrowserDirectoryEndpoint {
    /// Base URL of the remote node's JSON-RPC endpoint.
    pub(crate) url: String,
    /// Optional bearer token authorizing directory RPC requests.
    pub(crate) api_token: Option<Arc<str>>,
}

/// Extracts a [`BrowserDirectoryEndpoint`] from a `connectPeerViaHttp` RPC request, if present.
#[cfg(all(feature = "browser", target_family = "wasm"))]
fn onion_directory_endpoint_from_rpc(
    method: &str,
    params: &serde_json::Value,
) -> Option<BrowserDirectoryEndpoint> {
    if !matches!(method, "connectPeerViaHttp" | "ConnectPeerViaHttp") {
        return None;
    }
    let url = params
        .get("url")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(ToOwned::to_owned)?;
    let api_token = params
        .get("api_token")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(Arc::<str>::from)?;
    Some(BrowserDirectoryEndpoint {
        url,
        api_token: Some(api_token),
    })
}

/// Returns whether `method` is a built-in local RPC method reserved by `rings-node`.
fn is_builtin_local_rpc_method(method: &str) -> bool {
    matches!(
        method,
        "takeE2eEvents"
            | "dispatchDropCounters"
            | "signingHorizon"
            | "renewDelegateeKey"
            | "lookupRegistry"
            | "onionInvoke"
            | "ConnectPeerViaHttp"
    ) || rings_rpc::method::Method::try_from(method).is_ok()
}

/// Asynchronous local RPC handler registered on a [`Node`] by external service crates.
#[cfg_attr(all(feature = "browser", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "browser", target_family = "wasm")), async_trait)]
pub trait LocalRpcMethod: MaybeSendSync {
    /// Handle one JSON-RPC call invoked via [`Node::request_internal`].
    async fn call(&self, params: serde_json::Value) -> Result<serde_json::Value>;
}

impl Node {
    /// Register an external [`LocalRpcMethod`] reachable through [`Self::request_internal`] (and
    /// C FFI / browser RPC dispatch).
    ///
    /// Rejects empty method names, any built-in node/JSON-RPC method name, and duplicate
    /// registrations on the same [`Node`].
    pub fn register_local_rpc_method(
        &self,
        method: impl Into<String>,
        handler: impl LocalRpcMethod + 'static,
    ) -> Result<()> {
        let name = method.into();
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed != name {
            return Err(Error::InvalidConfig(format!(
                "invalid local RPC method name {name:?}"
            )));
        }
        if is_builtin_local_rpc_method(&name) {
            return Err(Error::InvalidConfig(format!(
                "cannot override built-in RPC method {name:?}"
            )));
        }
        let mut table = self.custom_rpc.lock().map_err(|_| Error::Lock)?;
        if table.contains_key(&name) {
            return Err(Error::InvalidConfig(format!(
                "local RPC method {name:?} is already registered"
            )));
        }
        table.insert(name, Arc::new(handler));
        Ok(())
    }

    /// Fetch raw normalized elements of DHT registry `topic` together with CRDT dot timestamps,
    /// local `network_id`, and local clock `now_ms`.
    pub async fn lookup_registry_raw(&self, topic: &str) -> Result<LookupRegistryResponse> {
        let trimmed = topic.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidConfig(
                "registry topic must be non-empty".to_string(),
            ));
        }
        let now_ms = self.clock().now_ms();
        let network_id = self.swarm.network_id();
        let elements = match self.fetch_topic_entry(trimmed).await? {
            Some(entry) => crate::descriptor::heard_elements(&entry)
                .map(|(bytes, heartbeat_at_ms)| RegistryElementSnapshot {
                    data_base64: base64::encode(bytes.as_ref()),
                    heartbeat_at_ms,
                })
                .collect(),
            None => Vec::new(),
        };
        Ok(LookupRegistryResponse {
            topic: trimmed.to_string(),
            network_id,
            now_ms,
            elements,
        })
    }

    /// Evaluate a generic 1-stage Kleisli `invoke` pipeline over a guard-closed Sphinx loop,
    /// optionally restricted to `eligible_dids` and/or concrete `(did, process_epoch)`
    /// `eligible_stages`.
    pub async fn onion_invoke_raw(
        &self,
        request: OnionInvokeRpcRequest,
    ) -> Result<OnionInvokeRpcResponse> {
        let constants = match request.constants_base64.as_deref() {
            Some(raw) if !raw.is_empty() => base64::decode(raw)
                .map_err(|e| Error::InvalidConfig(format!("invalid constants_base64: {e}")))?,
            _ => Vec::new(),
        };
        let input = if request.input_base64.is_empty() {
            Vec::new()
        } else {
            base64::decode(request.input_base64.as_str())
                .map_err(|e| Error::InvalidConfig(format!("invalid input_base64: {e}")))?
        };
        let stage = crate::onion::OnionInvokeStage::new(request.shape, request.backend, constants)?;
        let pipeline = stage.into_pipeline();

        let did_filter: Option<BTreeSet<Did>> =
            request.eligible_dids.map(|dids| dids.into_iter().collect());
        let stage_filter = request.eligible_stages;
        let predicate = |desc: &crate::onion::OnionInvokeDescriptor| {
            let did_ok = did_filter
                .as_ref()
                .is_none_or(|allowed| allowed.contains(&desc.did));
            let stage_ok = stage_filter.as_ref().is_none_or(|allowed| {
                allowed.iter().any(|cand| {
                    cand.did == desc.did
                        && cand
                            .process_epoch
                            .is_none_or(|epoch| epoch == desc.process_epoch)
                        && cand
                            .delegatee_public_key
                            .is_none_or(|pk| pk == desc.delegatee_public_key)
                })
            });
            did_ok && stage_ok
        };

        #[cfg(all(feature = "browser", target_family = "wasm"))]
        let route =
            crate::provider::browser::provider::onion_proxy::build_browser_onion_pipeline_route_filtered(
                self,
                self.onion_directory_endpoint()?,
                &pipeline,
                predicate,
            )
            .await?;

        #[cfg(not(all(feature = "browser", target_family = "wasm")))]
        let route = self
            .build_onion_pipeline_route_filtered(&pipeline, predicate)
            .await?;

        let stage_desc = route.descriptors().first().ok_or_else(|| {
            Error::InvalidConfig("selected onion invoke route had no stage descriptor".to_string())
        })?;
        let stage_did = stage_desc.did;
        let stage_process_epoch = stage_desc.process_epoch;
        let stage_delegatee_public_key = stage_desc.delegatee_public_key;

        let handle = self.onion_pipeline()?;
        let timeout = request.timeout_ms.map(Duration::from_millis);
        let output = handle
            .invoke_pipeline_over_route_with_options(
                &route,
                &pipeline,
                pipeline.loop_class(),
                &input,
                timeout,
            )
            .await?;
        Ok(OnionInvokeRpcResponse {
            stage_did,
            stage_process_epoch,
            stage_delegatee_public_key,
            output_base64: base64::encode(&output),
        })
    }

    /// Dispatch a local JSON-RPC request (`method`, `params`) against built-in node primitives,
    /// registered [`LocalRpcMethod`] extensions, or [`InternalRpcHandler`].
    pub async fn request_internal(
        &self,
        method: String,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        tracing::debug!("request {}", method);
        match method.as_str() {
            "takeE2eEvents" => return Ok(serde_json::to_value(self.take_e2e_events_internal()?)?),
            "dispatchDropCounters" => {
                return Ok(serde_json::to_value(self.dispatch_drop_counters())?);
            }
            "signingHorizon" => return Ok(serde_json::to_value(self.signing_horizon_snapshot())?),
            "renewDelegateeKey" => {
                let raw_key = params
                    .get("delegatee_key")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        Error::InternalRpcError(jsonrpc_core::Error::invalid_params(
                            "missing string field `delegatee_key`",
                        ))
                    })?;
                let next = DelegateeKey::from_str(raw_key)?;
                self.renew_delegatee_key(next, self.clock().now_ms())?;
                self.republish_registrations().await;
                return Ok(serde_json::to_value(self.signing_horizon_snapshot())?);
            }
            "lookupRegistry" => {
                let topic = params
                    .get("topic")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        Error::InternalRpcError(jsonrpc_core::Error::invalid_params(
                            "missing string field `topic`",
                        ))
                    })?;
                let resp = self.lookup_registry_raw(topic).await?;
                return Ok(serde_json::to_value(resp)?);
            }
            "onionInvoke" => {
                let req: OnionInvokeRpcRequest = serde_json::from_value(params).map_err(|e| {
                    Error::InternalRpcError(jsonrpc_core::Error::invalid_params(format!(
                        "invalid onionInvoke params: {e}"
                    )))
                })?;
                let resp = self.onion_invoke_raw(req).await?;
                return Ok(serde_json::to_value(resp)?);
            }
            _ => {}
        }
        if !is_builtin_local_rpc_method(method.as_str()) {
            let custom_handler = {
                let table = self.custom_rpc.lock().map_err(|_| Error::Lock)?;
                table.get(method.as_str()).cloned()
            };
            if let Some(handler) = custom_handler {
                return handler.call(params).await;
            }
        }
        #[cfg(all(feature = "browser", target_family = "wasm"))]
        let onion_directory_endpoint = onion_directory_endpoint_from_rpc(method.as_str(), &params);
        let result = InternalRpcHandler
            .handle_request(self, method, params)
            .await
            .map_err(Error::InternalRpcError)?;
        #[cfg(all(feature = "browser", target_family = "wasm"))]
        if let Some(endpoint) = onion_directory_endpoint {
            self.set_onion_directory_endpoint(Some(endpoint))?;
        }
        Ok(result)
    }

    /// Dispatch a typed built-in JSON-RPC [`rings_rpc::method::Method`] on native targets.
    #[cfg(feature = "node")]
    pub async fn request<T>(
        &self,
        method: rings_rpc::method::Method,
        params: T,
    ) -> Result<serde_json::Value>
    where
        T: Serialize,
    {
        let params = serde_json::to_value(params)?;
        self.request_internal(method.to_string(), params).await
    }

    /// Stores or clears the remote directory endpoint used by browser onion lookups.
    #[cfg(all(feature = "browser", target_family = "wasm"))]
    pub(crate) fn set_onion_directory_endpoint(
        &self,
        endpoint: Option<BrowserDirectoryEndpoint>,
    ) -> Result<()> {
        let mut slot = self
            .onion_directory_endpoint
            .lock()
            .map_err(|_| Error::Lock)?;
        *slot = endpoint;
        Ok(())
    }

    /// Returns the currently configured remote directory endpoint for browser onion lookups.
    #[cfg(all(feature = "browser", target_family = "wasm"))]
    pub(crate) fn onion_directory_endpoint(&self) -> Result<Option<BrowserDirectoryEndpoint>> {
        self.onion_directory_endpoint
            .lock()
            .map(|slot| slot.clone())
            .map_err(|_| Error::Lock)
    }
}
