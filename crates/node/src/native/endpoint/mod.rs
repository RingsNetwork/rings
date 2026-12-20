//! Native JSON-RPC listeners: routing, per-listener authorization, and the JSON-RPC dispatch.
//!
//! Both listeners are built by `secure_router`, whose security layer decodes a JSON-RPC body
//! exactly once, decides the request's authorization requirement through
//! [`crate::native::api_auth::ApiListener::required_authorization`], and hands the decoded
//! request to the route handler as a `DecodedJsonRpc` extension so that no later stage buffers
//! or parses the body again.
/// HTTP error type mapping handler failures to status codes.
mod http_error;

use std::collections::HashMap;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::ConnectInfo;
use axum::extract::FromRequest;
use axum::extract::Query;
use axum::extract::Request;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::http::header::WWW_AUTHENTICATE;
use axum::http::HeaderValue;
use axum::http::Method;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::get;
use axum::routing::post;
use axum::Extension;
use axum::Router;
use jsonrpc_core::ErrorCode;
use jsonrpc_core::MetaIoHandler;
use jsonrpc_core::Version;
use rings_rpc::method::AuthorizationClass;
#[cfg(feature = "tun")]
use rings_tun::GatewayStatus;
#[cfg(feature = "tun")]
use rings_tun::GatewayStatusHandle;
use serde::Deserialize;
use serde::Serialize;
use tokio::net::TcpListener;

use self::http_error::HttpError;
use crate::native::api_auth::ApiListener;
use crate::native::api_auth::ApiSecurity;
use crate::native::api_auth::NODE_VERSION_HEADER;
use crate::node::Node;
use crate::observability::OperatorSnapshot;

/// JSON-RPC state parameterized by middleware `M` over a shared `Arc<Node>`.
#[derive(Clone)]
pub struct JsonRpcState<M>
where M: jsonrpc_core::Middleware<Arc<Node>>
{
    /// Shared canonical node kernel serving RPC calls.
    node: Arc<Node>,
    /// Configured `jsonrpc_core` dispatcher and middleware stack.
    io_handler: MetaIoHandler<Arc<Node>, M>,
}

/// Status endpoint state.
#[derive(Clone)]
pub struct StatusState {
    /// Node kernel queried for node info and operator snapshots.
    node: Arc<Node>,
}

/// Supported projections of the authenticated status route.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum StatusView {
    /// Preserve the existing full node inspection response.
    #[default]
    Full,
    /// Return bounded operator observations without storage payloads.
    Observability,
}

/// Query parameters accepted by the authenticated status route.
#[derive(Debug, Default, Deserialize)]
struct StatusQuery {
    /// Select the response projection; omission preserves the legacy full response.
    #[serde(default)]
    view: StatusView,
}

/// Compact status projection for routine operator polling.
#[derive(Serialize)]
struct ObservabilityStatusResponse {
    /// Running Rings node version.
    version: String,
    /// Versioned, bounded process and overlay observations.
    observability: OperatorSnapshot,
}

/// Optional gateway status handle passed to the internal API router.
#[cfg(feature = "tun")]
pub type OptionalGatewayStatus = Option<GatewayStatusHandle>;
/// Placeholder gateway status slot when built without the `tun` feature.
#[cfg(not(feature = "tun"))]
pub type OptionalGatewayStatus = Option<std::convert::Infallible>;

/// Gateway status endpoint state.
#[cfg(feature = "tun")]
#[derive(Clone)]
pub struct GatewayStatusState {
    /// Shared handle for reading live gateway status snapshots.
    status: GatewayStatusHandle,
}

/// Maximum request body size accepted by the unauthenticated external JSON-RPC listener (#1438).
const EXTERNAL_API_MAX_BODY_BYTES: usize = 128 * 1024;
/// Maximum concurrent in-flight requests on the external JSON-RPC listener (#1438).
const EXTERNAL_API_MAX_CONCURRENCY: usize = 64;
/// Maximum wall-clock duration for a single external JSON-RPC request (#1438).
const EXTERNAL_API_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Sliding window duration for per-IP rate limiting on the external listener (#1438).
const EXTERNAL_API_RATE_WINDOW: Duration = Duration::from_secs(60);
/// Maximum requests admitted per source IP per [`EXTERNAL_API_RATE_WINDOW`] (#1438).
const EXTERNAL_API_RATE_LIMIT_PER_IP: u32 = 60;
/// Maximum tracked source IPs in the external rate-limiter table (#1438).
const EXTERNAL_API_RATE_MAX_IPS: usize = 4_096;

/// Pure per-IP fixed-window rate-limiter state transition.
///
/// Keeps `table.len() <= EXTERNAL_API_RATE_MAX_IPS` by pruning expired windows first and evicting
/// the oldest window if still full, ensuring bounded memory under spoofed-IP floods (#1438).
fn admit_ip_window(table: &mut HashMap<IpAddr, (Instant, u32)>, ip: IpAddr, now: Instant) -> bool {
    if table.len() >= EXTERNAL_API_RATE_MAX_IPS && !table.contains_key(&ip) {
        table.retain(|_, (start, _)| {
            now.checked_duration_since(*start).unwrap_or_default() < EXTERNAL_API_RATE_WINDOW
        });
        if table.len() >= EXTERNAL_API_RATE_MAX_IPS {
            if let Some(oldest) = table
                .iter()
                .min_by_key(|(_, (start, _))| *start)
                .map(|(k, _)| *k)
            {
                table.remove(&oldest);
            }
        }
    }
    let entry = table.entry(ip).or_insert((now, 0));
    if now.checked_duration_since(entry.0).unwrap_or_default() >= EXTERNAL_API_RATE_WINDOW {
        *entry = (now, 1);
        return true;
    }
    if entry.1 >= EXTERNAL_API_RATE_LIMIT_PER_IP {
        return false;
    }
    entry.1 = entry.1.saturating_add(1);
    true
}

/// Bounded per-IP fixed-window rate limiter and concurrency gate for the external listener.
#[derive(Clone)]
struct ExternalGuards {
    /// Limits concurrent in-flight external requests.
    concurrency: Arc<tokio::sync::Semaphore>,
    /// Tracks `(window_start, request_count)` per source IP.
    per_ip: Arc<Mutex<HashMap<IpAddr, (Instant, u32)>>>,
}

impl ExternalGuards {
    /// Construct fresh external listener guards with default limits.
    fn new() -> Self {
        Self {
            concurrency: Arc::new(tokio::sync::Semaphore::new(EXTERNAL_API_MAX_CONCURRENCY)),
            per_ip: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Enforce per-IP rate limit and concurrency semaphore on one incoming external request.
    fn admit_request(
        &self,
        req: &Request,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, (StatusCode, &'static str)> {
        if let Some(ConnectInfo(addr)) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
            let mut table = self.per_ip.lock().unwrap_or_else(PoisonError::into_inner);
            if !admit_ip_window(&mut table, addr.ip(), Instant::now()) {
                return Err((StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded"));
            }
        }
        self.concurrency.clone().try_acquire_owned().map_err(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "external RPC concurrency limit reached",
            )
        })
    }
}

/// Security state of one listener: the node-wide credential policy and the listener's floor.
#[derive(Clone)]
struct ListenerSecurity {
    /// Shared bearer-token and CORS security policy.
    policy: Arc<ApiSecurity>,
    /// Listener classification determining the authorization floor.
    listener: ApiListener,
    /// Optional DoS guards enabled on the public external listener.
    external_guards: Option<ExternalGuards>,
}

/// A JSON-RPC body decoded exactly once by the security layer.
#[derive(Clone)]
pub(crate) struct DecodedJsonRpc(Result<jsonrpc_core::Request, jsonrpc_core::Error>);

impl DecodedJsonRpc {
    /// Decode a body the way `MetaIoHandler::handle_request` does, keeping its parse error.
    pub(crate) fn decode(bytes: &[u8]) -> Self {
        Self(
            serde_json::from_slice(bytes)
                .map_err(|_| jsonrpc_core::Error::new(ErrorCode::ParseError)),
        )
    }

    /// Return the decoded request, or `None` for a body that did not decode.
    pub(crate) fn request(&self) -> Option<&jsonrpc_core::Request> {
        self.0.as_ref().ok()
    }
}

/// JSON-RPC middleware dispatching external allowlisted methods.
struct ExternalRpcMiddleware;
/// JSON-RPC middleware dispatching internal operator control methods.
struct InternalRpcMiddleware;

/// Run the local JSON-RPC server over `node` (serving all standard
/// Typed failures returned by the native HTTP JSON-RPC endpoint servers.
#[derive(Debug, thiserror::Error)]
pub enum NativeEndpointError {
    /// Failed to parse the configured external listen address.
    #[error("invalid HTTP API bind address: {0}")]
    InvalidBindAddress(#[from] std::net::AddrParseError),
    /// Listener security policy rejected the requested bind address.
    #[error("HTTP API security policy error: {0}")]
    Security(#[from] crate::native::api_auth::ApiSecurityError),
    /// Binding or serving the TCP listener failed.
    #[error("HTTP API I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Run the authenticated internal HTTP control API (JSON-RPC backed by
/// [`rings_rpc::protos::rings_node_handler::InternalRpcHandler`] methods, built-in
/// [`Node::request_internal`] methods such as `lookupRegistry` and `onionInvoke`, and
/// hook-installed [`crate::node::LocalRpcMethod`] extensions) with an optional foreground-gateway
/// status endpoint.
pub async fn run_internal_api_with_gateway(
    port: u16,
    node: Arc<Node>,
    gateway: OptionalGatewayStatus,
    security: Arc<ApiSecurity>,
) -> std::result::Result<(), NativeEndpointError> {
    let gateway_configured = gateway.is_some();
    let binding_addr = SocketAddr::from(([127, 0, 0, 1], port));
    println!("JSON-RPC endpoint: http://{binding_addr}");
    if gateway_configured {
        println!("Gateway status endpoint: http://{binding_addr}/gateway/status");
    }
    let listener = TcpListener::bind(binding_addr).await?;
    serve_internal_api_on_listener(listener, node, gateway, security).await
}

/// Serve the authenticated internal JSON-RPC and status router on a pre-bound `listener`.
pub async fn serve_internal_api_on_listener(
    listener: TcpListener,
    node: Arc<Node>,
    gateway: OptionalGatewayStatus,
    security: Arc<ApiSecurity>,
) -> std::result::Result<(), NativeEndpointError> {
    let axum_make_service = internal_router(node, gateway, security)
        .into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, axum_make_service).await?;
    Ok(())
}

/// Run a web server to handle peer-facing external JSON-RPC requests.
pub async fn run_external_api(
    addr: String,
    node: Arc<Node>,
    security: Arc<ApiSecurity>,
) -> std::result::Result<(), NativeEndpointError> {
    let binding_addr: SocketAddr = addr.parse()?;
    security.validate_external_listener(binding_addr)?;
    let axum_make_service =
        external_router(node, security).into_make_service_with_connect_info::<SocketAddr>();

    println!("JSON-RPC endpoint: http://{addr}");
    let listener = TcpListener::bind(binding_addr).await?;
    axum::serve(listener, axum_make_service).await?;
    Ok(())
}

/// Build the operator's control router: JSON-RPC (backed by [`Node::request_internal`]), status,
/// and optional gateway status.
pub(crate) fn internal_router(
    node: Arc<Node>,
    gateway: OptionalGatewayStatus,
    security: Arc<ApiSecurity>,
) -> Router {
    let jsonrpc_state = Arc::new(JsonRpcState {
        node: node.clone(),
        io_handler: MetaIoHandler::with_middleware(InternalRpcMiddleware),
    });
    let status_state = Arc::new(StatusState { node });

    let router = Router::new()
        .route("/", post(jsonrpc_io_handler).with_state(jsonrpc_state))
        .route("/status", get(status_handler).with_state(status_state));
    #[cfg(feature = "tun")]
    let router = match gateway {
        Some(status) => router.route(
            "/gateway/status",
            get(gateway_status_handler).with_state(Arc::new(GatewayStatusState { status })),
        ),
        None => router,
    };
    #[cfg(not(feature = "tun"))]
    let _ = gateway;
    secure_router(router, security, ApiListener::Internal)
}

/// Build the peer-facing router: the external JSON-RPC allowlist and the status read.
fn external_router(node: Arc<Node>, security: Arc<ApiSecurity>) -> Router {
    let jsonrpc_state = Arc::new(JsonRpcState {
        node: node.clone(),
        io_handler: MetaIoHandler::with_middleware(ExternalRpcMiddleware),
    });
    let status_state = Arc::new(StatusState { node });

    let router = Router::new()
        .route("/", post(jsonrpc_io_handler).with_state(jsonrpc_state))
        .route("/status", get(status_handler).with_state(status_state));
    secure_router(router, security, ApiListener::External)
}

/// Wraps `router` with API authentication, listener-specific CORS, and node-version headers.
fn secure_router(router: Router, policy: Arc<ApiSecurity>, listener: ApiListener) -> Router {
    let cors = match listener {
        ApiListener::Internal => policy.cors_layer(),
        ApiListener::External => policy.external_cors_layer(),
    };
    let external_guards = match listener {
        ApiListener::Internal => None,
        ApiListener::External => Some(ExternalGuards::new()),
    };
    router
        .layer(axum::middleware::from_fn_with_state(
            ListenerSecurity {
                policy,
                listener,
                external_guards,
            },
            enforce_api_security,
        ))
        .layer(cors)
        .layer(axum::middleware::map_response(stamp_node_version))
}

/// Name this node's crate version on `response` ([`NODE_VERSION_HEADER`]), refusals included,
/// so a client learns it before it joins (#1104).
async fn stamp_node_version(mut response: Response) -> Response {
    response.headers_mut().insert(
        NODE_VERSION_HEADER,
        HeaderValue::from_static(env!("CARGO_PKG_VERSION")),
    );
    response
}

/// Read and decode a JSON-RPC request body once, enforcing the external size cap and timeout
/// when `bounded` is true.
async fn read_and_decode_jsonrpc(
    body: axum::body::Body,
    bounded: bool,
) -> Result<DecodedJsonRpc, Box<Response>> {
    if !bounded {
        return Bytes::from_request(Request::new(body), &())
            .await
            .map(|bytes| DecodedJsonRpc::decode(bytes.as_ref()))
            .map_err(|rejection| Box::new(rejection.into_response()));
    }
    match tokio::time::timeout(
        EXTERNAL_API_REQUEST_TIMEOUT,
        axum::body::to_bytes(body, EXTERNAL_API_MAX_BODY_BYTES),
    )
    .await
    {
        Ok(Ok(bytes)) => Ok(DecodedJsonRpc::decode(bytes.as_ref())),
        Ok(Err(_)) => Err(Box::new(
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body exceeds external RPC limit",
            )
                .into_response(),
        )),
        Err(_) => Err(Box::new(
            (StatusCode::REQUEST_TIMEOUT, "request body timed out").into_response(),
        )),
    }
}

/// Apply the listener's authorization policy and external DoS bounds to one request.
async fn enforce_api_security(
    State(security): State<ListenerSecurity>,
    mut req: Request,
    next: axum::middleware::Next,
) -> Response {
    let _external_permit = match security.external_guards.as_ref() {
        Some(guards) => match guards.admit_request(&req) {
            Ok(permit) => Some(permit),
            Err(rejection) => return rejection.into_response(),
        },
        None => None,
    };
    let bounded = security.external_guards.is_some();
    let authenticated = security.policy.authorizes(req.headers());
    let jsonrpc = is_jsonrpc_post(&req);
    let floor = if jsonrpc {
        security.listener.authorization_floor()
    } else {
        AuthorizationClass::Gated
    };
    if !floor.satisfied_by(authenticated) {
        return unauthorized();
    }
    if !jsonrpc {
        return run_with_optional_timeout(bounded, next.run(req)).await;
    }
    if !has_json_content_type(&req) {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "application/json required",
        )
            .into_response();
    }
    let decoded = match read_and_decode_jsonrpc(std::mem::take(req.body_mut()), bounded).await {
        Ok(decoded) => decoded,
        Err(response) => return *response,
    };
    let required = security.listener.required_authorization(decoded.request());
    if !required.satisfied_by(authenticated) {
        return unauthorized();
    }
    req.extensions_mut().insert(decoded);
    run_with_optional_timeout(bounded, next.run(req)).await
}

/// Awaits `future`, enforcing [`EXTERNAL_API_REQUEST_TIMEOUT`] when `bounded` is true.
async fn run_with_optional_timeout(
    bounded: bool,
    future: impl std::future::Future<Output = Response>,
) -> Response {
    if !bounded {
        return future.await;
    }
    match tokio::time::timeout(EXTERNAL_API_REQUEST_TIMEOUT, future).await {
        Ok(response) => response,
        Err(_) => (StatusCode::GATEWAY_TIMEOUT, "request timed out").into_response(),
    }
}

/// Builds a `401 Unauthorized` response advertising Bearer authentication.
fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
        "authentication required",
    )
        .into_response()
}

/// Returns `true` when `req` is a `POST /` JSON-RPC request.
fn is_jsonrpc_post(req: &Request) -> bool {
    req.method() == Method::POST && req.uri().path() == "/"
}

/// Returns `true` when `req` declares an `application/json` `Content-Type` media type.
fn has_json_content_type(req: &Request) -> bool {
    req.headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("application/json"))
}

/// Dispatches a pre-decoded JSON-RPC request extension through the router's `MetaIoHandler`.
async fn jsonrpc_io_handler<M>(
    State(state): State<Arc<JsonRpcState<M>>>,
    Extension(DecodedJsonRpc(request)): Extension<DecodedJsonRpc>,
) -> Result<JsonResponse, HttpError>
where
    M: jsonrpc_core::Middleware<Arc<Node>>,
{
    let response = match request {
        Ok(request) => {
            if let jsonrpc_core::Request::Batch(calls) = &request {
                if calls.len() > rings_rpc::method::MAX_JSONRPC_BATCH_CALLS {
                    return Err(HttpError::BadRequest);
                }
            }
            state
                .io_handler
                .handle_rpc_request(request, state.node.clone())
                .await
        }
        // The handlers are built with the default compatibility, whose version is V2.
        Err(error) => Some(jsonrpc_core::Response::from(error, Some(Version::V2))),
    };
    let response = response.ok_or(HttpError::BadRequest)?;
    let body = serde_json::to_string(&response).map_err(|_| HttpError::Internal)?;
    Ok(JsonResponse(body))
}

/// Serves `GET /status` in either the full node-info view or compact observability view.
async fn status_handler(
    Query(query): Query<StatusQuery>,
    State(state): State<Arc<StatusState>>,
) -> Result<Response, HttpError> {
    match query.view {
        StatusView::Full => {
            let response = state
                .node
                .get_node_info()
                .await
                .map_err(|_| HttpError::Internal)?;
            Ok(axum::Json(response).into_response())
        }
        StatusView::Observability => {
            let observability = state
                .node
                .operator_snapshot()
                .await
                .map_err(|_| HttpError::Internal)?;
            let response = ObservabilityStatusResponse {
                version: crate::util::build_version(),
                observability,
            };
            Ok(axum::Json(response).into_response())
        }
    }
}

/// Serves `GET /gateway/status` with the latest foreground gateway snapshot.
#[cfg(feature = "tun")]
async fn gateway_status_handler(
    State(state): State<Arc<GatewayStatusState>>,
) -> axum::Json<GatewayStatus> {
    axum::Json(state.status.snapshot())
}

/// JSON response struct
#[derive(Debug, Clone)]
pub struct JsonResponse(String);

impl IntoResponse for JsonResponse {
    fn into_response(self) -> axum::response::Response {
        ([("content-type", "application/json")], self.0).into_response()
    }
}

/// `jsonrpc_core::Middleware` implementations for internal and external listeners.
mod jsonrpc_middleware_impl {
    use std::future::Future;

    use jsonrpc_core::futures_util::future::Either;
    use jsonrpc_core::middleware::NoopCallFuture;
    use jsonrpc_core::middleware::NoopFuture;
    use jsonrpc_core::*;
    use rings_rpc::protos::rings_node_handler::ExternalRpcHandler;

    use super::*;

    impl Middleware<Arc<Node>> for InternalRpcMiddleware {
        type Future = NoopFuture;
        type CallFuture = NoopCallFuture;

        fn on_call<F, X>(&self, call: Call, meta: Arc<Node>, next: F) -> Either<Self::CallFuture, X>
        where
            F: Fn(Call, Arc<Node>) -> X + Send + Sync,
            X: Future<Output = Option<Output>> + Send + 'static,
        {
            match call {
                Call::MethodCall(req) => {
                    let params: serde_json::Value = req.params.into();
                    let method = req.method;
                    let id = req.id;
                    let jsonrpc = req.jsonrpc;
                    let fut = async move {
                        let res =
                            meta.request_internal(method, params)
                                .await
                                .map_err(|err| match err {
                                    crate::error::Error::InternalRpcError(rpc_err) => rpc_err,
                                    other => jsonrpc_core::Error::from(other),
                                });
                        Some(Output::from(res, id, jsonrpc))
                    };
                    Either::Left(Box::pin(fut))
                }
                _ => Either::Left(Box::pin(next(call, meta))),
            }
        }
    }

    impl Middleware<Arc<Node>> for ExternalRpcMiddleware {
        type Future = NoopFuture;
        type CallFuture = NoopCallFuture;

        fn on_call<F, X>(&self, call: Call, meta: Arc<Node>, next: F) -> Either<Self::CallFuture, X>
        where
            F: Fn(Call, Arc<Node>) -> X + Send + Sync,
            X: Future<Output = Option<Output>> + Send + 'static,
        {
            match call {
                Call::MethodCall(req) => {
                    let params: serde_json::Value = req.params.into();
                    let method = req.method;
                    let id = req.id;
                    let jsonrpc = req.jsonrpc;
                    let fut = async move {
                        let res = ExternalRpcHandler
                            .handle_request(meta.as_ref(), method, params)
                            .await;
                        Some(Output::from(res, id, jsonrpc))
                    };
                    Either::Left(Box::pin(fut))
                }
                _ => Either::Left(Box::pin(next(call, meta))),
            }
        }
    }
}

#[cfg(test)]
mod tests;
