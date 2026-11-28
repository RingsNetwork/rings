//! Native JSON-RPC listeners: routing, per-listener authorization, and the JSON-RPC dispatch.
//!
//! Both listeners are built by `secure_router`, whose security layer decodes a JSON-RPC body
//! exactly once, decides the request's authorization requirement through
//! [`crate::native::api_auth::ApiListener::required_authorization`], and hands the decoded
//! request to the route handler as a `DecodedJsonRpc` extension so that no later stage buffers
//! or parses the body again.
/// HTTP error type mapping handler failures to status codes.
mod http_error;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Bytes;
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
use rings_gateway::GatewayStatus;
use rings_gateway::GatewayStatusHandle;
use rings_rpc::method::AuthorizationClass;
use serde::Deserialize;
use serde::Serialize;
use tokio::net::TcpListener;

use self::http_error::HttpError;
use crate::native::api_auth::ApiListener;
use crate::native::api_auth::ApiSecurity;
use crate::native::api_auth::NODE_VERSION_HEADER;
use crate::observability::OperatorSnapshot;
use crate::processor::Processor;
use crate::provider::Provider;

/// JSON-RPC state parameterized by handler metadata `Meta` and middleware `M`.
#[derive(Clone)]
pub struct JsonRpcState<M, Meta = Arc<Processor>>
where
    Meta: jsonrpc_core::Metadata,
    M: jsonrpc_core::Middleware<Meta>,
{
    /// Node metadata (`Arc<Provider>` on internal API, `Arc<Processor>` on external API).
    meta: Meta,
    /// Configured `jsonrpc_core` dispatcher and middleware stack.
    io_handler: MetaIoHandler<Meta, M>,
}

/// Status state
#[derive(Clone)]
pub struct StatusState {
    /// Node processor queried for node info and operator snapshots.
    processor: Arc<Processor>,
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

/// Gateway status endpoint state.
#[derive(Clone)]
pub struct GatewayStatusState {
    /// Shared handle for reading live gateway status snapshots.
    status: GatewayStatusHandle,
}

/// Security state of one listener: the node-wide credential policy and the listener's floor.
#[derive(Clone)]
struct ListenerSecurity {
    /// Shared bearer-token and CORS security policy.
    policy: Arc<ApiSecurity>,
    /// Listener classification determining the authorization floor.
    listener: ApiListener,
}

/// A JSON-RPC body decoded exactly once by the security layer.
///
/// The layer attaches it as a request extension and forwards an empty body, so the route
/// handler dispatches the decoded request instead of parsing again. A body that failed to
/// decode carries the JSON-RPC parse error the handler must answer with. Invariant: every
/// request reaching the JSON-RPC route carries this extension, because `secure_router` is the
/// only constructor of a served router. Test-only decode-boundary checks drive this exact
/// decoder, not a re-implementation of it.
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

/// Run the local JSON-RPC server over a newly wrapped [`Provider`] with an optional
/// foreground-gateway status endpoint.
pub async fn run_internal_api_with_gateway(
    port: u16,
    processor: Arc<Processor>,
    gateway: Option<GatewayStatusHandle>,
    security: Arc<ApiSecurity>,
) -> anyhow::Result<()> {
    run_internal_api_with_provider_and_gateway(
        port,
        Arc::new(Provider::from_processor(processor)),
        gateway,
        security,
    )
    .await
}

/// Run the local JSON-RPC server over `provider` (serving all standard
/// [`rings_rpc::protos::rings_node_handler::InternalRpcHandler`] methods, built-in
/// [`Provider::request_internal`] methods such as `lookupRegistry` and `onionInvoke`, and
/// hook-installed [`crate::provider::LocalRpcMethod`] extensions) with an optional
/// foreground-gateway status endpoint.
pub async fn run_internal_api_with_provider_and_gateway(
    port: u16,
    provider: Arc<Provider>,
    gateway: Option<GatewayStatusHandle>,
    security: Arc<ApiSecurity>,
) -> anyhow::Result<()> {
    let gateway_configured = gateway.is_some();
    let binding_addr = SocketAddr::from(([127, 0, 0, 1], port));
    println!("JSON-RPC endpoint: http://{binding_addr}");
    if gateway_configured {
        println!("Gateway status endpoint: http://{binding_addr}/gateway/status");
    }
    let listener = TcpListener::bind(binding_addr).await?;
    serve_internal_api_on_listener(listener, provider, gateway, security).await
}

/// Serve the authenticated internal JSON-RPC and status router on a pre-bound `listener`.
pub async fn serve_internal_api_on_listener(
    listener: TcpListener,
    provider: Arc<Provider>,
    gateway: Option<GatewayStatusHandle>,
    security: Arc<ApiSecurity>,
) -> anyhow::Result<()> {
    let axum_make_service = internal_provider_router(provider, gateway, security)
        .into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, axum_make_service).await?;
    Ok(())
}

/// Run a web server to handle jsonrpc request from external
pub async fn run_external_api(
    addr: String,
    processor: Arc<Processor>,
    security: Arc<ApiSecurity>,
) -> anyhow::Result<()> {
    let binding_addr: SocketAddr = addr.parse()?;
    security.validate_external_listener(binding_addr)?;
    let axum_make_service =
        external_router(processor, security).into_make_service_with_connect_info::<SocketAddr>();

    println!("JSON-RPC endpoint: http://{addr}");
    let listener = TcpListener::bind(binding_addr).await?;
    axum::serve(listener, axum_make_service).await?;
    Ok(())
}

/// Build the operator's control router from a bare [`Processor`].
#[cfg(test)]
fn internal_router(
    processor: Arc<Processor>,
    gateway: Option<GatewayStatusHandle>,
    security: Arc<ApiSecurity>,
) -> Router {
    internal_provider_router(
        Arc::new(Provider::from_processor(processor)),
        gateway,
        security,
    )
}

/// Build the operator's control router: JSON-RPC (backed by [`Provider::request_internal`]),
/// status, and optional gateway status.
pub(crate) fn internal_provider_router(
    provider: Arc<Provider>,
    gateway: Option<GatewayStatusHandle>,
    security: Arc<ApiSecurity>,
) -> Router {
    let processor = Arc::clone(provider.processor());
    let jsonrpc_state = Arc::new(JsonRpcState {
        meta: provider,
        io_handler: MetaIoHandler::with_middleware(InternalRpcMiddleware),
    });
    let status_state = Arc::new(StatusState { processor });

    let mut router = Router::new()
        .route("/", post(jsonrpc_io_handler).with_state(jsonrpc_state))
        .route("/status", get(status_handler).with_state(status_state));
    if let Some(status) = gateway {
        router = router.route(
            "/gateway/status",
            get(gateway_status_handler).with_state(Arc::new(GatewayStatusState { status })),
        );
    }
    secure_router(router, security, ApiListener::Internal)
}

/// Build the peer-facing router: the external JSON-RPC allowlist and the status read.
fn external_router(processor: Arc<Processor>, security: Arc<ApiSecurity>) -> Router {
    let jsonrpc_state = Arc::new(JsonRpcState {
        meta: processor.clone(),
        io_handler: MetaIoHandler::with_middleware(ExternalRpcMiddleware),
    });
    let status_state = Arc::new(StatusState { processor });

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
    router
        .layer(axum::middleware::from_fn_with_state(
            ListenerSecurity { policy, listener },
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

/// Apply the listener's authorization policy to one request.
///
/// Routes other than the JSON-RPC root are status and control reads, so their floor is `⊤` on
/// both listeners; the JSON-RPC root takes the listener's floor. The requirement of a JSON-RPC
/// request is `floor ⊔ class(body)`, and since `⊤` absorbs under `⊔` a floor of `⊤` settles an
/// unauthenticated request before its body is read; only a public floor needs the body decoded
/// to reach a verdict. The body is read through the `Bytes` extractor so axum's default size
/// limit and its rejections apply as they did when the route handler extracted the body, and the
/// decoded request is forwarded as [`DecodedJsonRpc`] so the handler never parses it again.
async fn enforce_api_security(
    State(security): State<ListenerSecurity>,
    mut req: Request,
    next: axum::middleware::Next,
) -> Response {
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
        return next.run(req).await;
    }
    if !has_json_content_type(&req) {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "application/json required",
        )
            .into_response();
    }
    let body = std::mem::take(req.body_mut());
    let decoded = match Bytes::from_request(Request::new(body), &()).await {
        Ok(bytes) => DecodedJsonRpc::decode(bytes.as_ref()),
        Err(rejection) => return rejection.into_response(),
    };
    let required = security.listener.required_authorization(decoded.request());
    if !required.satisfied_by(authenticated) {
        return unauthorized();
    }
    req.extensions_mut().insert(decoded);
    next.run(req).await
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
async fn jsonrpc_io_handler<M, Meta>(
    State(state): State<Arc<JsonRpcState<M, Meta>>>,
    Extension(DecodedJsonRpc(request)): Extension<DecodedJsonRpc>,
) -> Result<JsonResponse, HttpError>
where
    Meta: jsonrpc_core::Metadata,
    M: jsonrpc_core::Middleware<Meta>,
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
                .handle_rpc_request(request, state.meta.clone())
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
                .processor
                .get_node_info()
                .await
                .map_err(|_| HttpError::Internal)?;
            Ok(axum::Json(response).into_response())
        }
        StatusView::Observability => {
            let observability = state
                .processor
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

    use jsonrpc_core::futures_util::future;
    use jsonrpc_core::futures_util::future::Either;
    use jsonrpc_core::futures_util::FutureExt;
    use jsonrpc_core::middleware::NoopCallFuture;
    use jsonrpc_core::middleware::NoopFuture;
    use jsonrpc_core::*;
    use rings_rpc::protos::rings_node_handler::ExternalRpcHandler;

    use super::*;

    impl Middleware<Arc<Provider>> for InternalRpcMiddleware {
        type Future = NoopFuture;
        type CallFuture = NoopCallFuture;

        fn on_call<F, X>(
            &self,
            call: Call,
            meta: Arc<Provider>,
            next: F,
        ) -> Either<Self::CallFuture, X>
        where
            F: Fn(Call, Arc<Provider>) -> X + Send + Sync,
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

    impl Middleware<Arc<Processor>> for ExternalRpcMiddleware {
        type Future = NoopFuture;
        type CallFuture = NoopCallFuture;

        fn on_call<F, X>(
            &self,
            call: Call,
            meta: Arc<Processor>,
            next: F,
        ) -> Either<Self::CallFuture, X>
        where
            F: Fn(Call, Arc<Processor>) -> X + Send + Sync,
            X: Future<Output = Option<Output>> + Send + 'static,
        {
            match call {
                Call::MethodCall(req) => {
                    let fut = ExternalRpcHandler
                        .handle_request(meta, req.method, req.params.into())
                        .then(move |res| {
                            future::ready(Some(Output::from(res, req.id, req.jsonrpc)))
                        });
                    Either::Left(Box::pin(fut))
                }
                _ => Either::Left(Box::pin(next(call, meta))),
            }
        }
    }
}

#[cfg(test)]
mod security_tests {
    use axum::body::Body;
    use axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN;
    use axum::http::header::AUTHORIZATION;
    use axum::http::header::ORIGIN;
    use tower::ServiceExt;

    use super::*;
    use crate::tests::native::prepare_processor;

    macro_rules! token {
        () => {
            "0123456789abcdef0123456789abcdef"
        };
    }

    const TOKEN: &str = token!();
    const ORIGIN_ALLOWED: &str = "https://app.example.com";

    #[test]
    fn jsonrpc_content_type_rejects_simple_cross_origin_posts() {
        let plain = Request::builder()
            .method(Method::POST)
            .uri("/")
            .header(CONTENT_TYPE, "text/plain")
            .body(Body::empty());
        let json = Request::builder()
            .method(Method::POST)
            .uri("/")
            .header(CONTENT_TYPE, "application/json; charset=utf-8")
            .body(Body::empty());
        assert!(matches!(plain, Ok(request) if !has_json_content_type(&request)));
        assert!(matches!(json, Ok(request) if has_json_content_type(&request)));
    }

    fn security() -> Option<Arc<ApiSecurity>> {
        let origins = [ORIGIN_ALLOWED.to_string()];
        ApiSecurity::new(TOKEN.to_string(), &origins, false)
            .ok()
            .map(Arc::new)
    }

    /// A router whose JSON-RPC route accepts whatever the security layer lets through.
    fn stub_router(listener: ApiListener) -> Router {
        let Some(security) = security() else {
            return Router::new();
        };
        let router = Router::new()
            .route("/", post(|| async { "accepted" }))
            .route("/status", get(|| async { "status" }))
            .route("/gateway/status", get(|| async { "gateway status" }));
        secure_router(router, security, listener)
    }

    fn call(method: &str) -> String {
        format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{{}}}}"#)
    }

    fn batch(methods: &[&str]) -> String {
        let calls = methods.iter().copied().map(call).collect::<Vec<_>>();
        format!("[{}]", calls.join(","))
    }

    fn jsonrpc_request(body: String) -> std::result::Result<Request, axum::http::Error> {
        Request::builder()
            .method(Method::POST)
            .uri("/")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(body))
    }

    fn bearer(
        request: std::result::Result<Request, axum::http::Error>,
    ) -> std::result::Result<Request, axum::http::Error> {
        request.map(|mut request| {
            request.headers_mut().insert(
                AUTHORIZATION,
                HeaderValue::from_static(concat!("Bearer ", token!())),
            );
            request
        })
    }

    fn authorized_request(content_type: &str) -> std::result::Result<Request, axum::http::Error> {
        bearer(
            Request::builder()
                .method(Method::POST)
                .uri("/")
                .header(CONTENT_TYPE, content_type)
                .body(Body::from(call("nodeInfo"))),
        )
    }

    async fn status_of(
        router: Router,
        request: std::result::Result<Request, axum::http::Error>,
    ) -> Option<StatusCode> {
        let request = request.ok()?;
        router
            .oneshot(request)
            .await
            .ok()
            .map(|response| response.status())
    }

    #[tokio::test]
    async fn every_listener_requires_auth_before_every_control_route() {
        for listener in [ApiListener::Internal, ApiListener::External] {
            for (method, path) in [
                (Method::POST, "/"),
                (Method::GET, "/status"),
                (Method::GET, "/gateway/status"),
            ] {
                let request = Request::builder()
                    .method(method)
                    .uri(path)
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(call("nodeInfo")));
                assert_eq!(
                    status_of(stub_router(listener), request).await,
                    Some(StatusCode::UNAUTHORIZED),
                    "{listener:?} route {path} was not protected"
                );
            }
        }
    }

    #[tokio::test]
    async fn external_listener_serves_the_handshake_without_a_token() {
        for method in ["nodeDid", "answerOffer", "acceptAnswer"] {
            assert_eq!(
                status_of(
                    stub_router(ApiListener::External),
                    jsonrpc_request(call(method))
                )
                .await,
                Some(StatusCode::OK),
                "{method} must be public on the external listener"
            );
        }
        let handshake = batch(&["nodeDid", "answerOffer", "acceptAnswer"]);
        assert_eq!(
            status_of(
                stub_router(ApiListener::External),
                jsonrpc_request(handshake)
            )
            .await,
            Some(StatusCode::OK)
        );
        let oversized_public: Vec<&str> = (0..=rings_rpc::method::MAX_PUBLIC_BATCH_CALLS)
            .map(|_| "nodeDid")
            .collect();
        assert_eq!(
            status_of(
                stub_router(ApiListener::External),
                jsonrpc_request(batch(&oversized_public))
            )
            .await,
            Some(StatusCode::UNAUTHORIZED),
            "unauthenticated batch exceeding MAX_PUBLIC_BATCH_CALLS must be gated"
        );
    }

    #[tokio::test]
    async fn external_listener_gates_status_and_registry_reads() {
        for method in [
            "nodeInfo",
            "lookupOnlineNodes",
            "lookupOnionExits",
            "listPeers",
        ] {
            assert_eq!(
                status_of(
                    stub_router(ApiListener::External),
                    jsonrpc_request(call(method))
                )
                .await,
                Some(StatusCode::UNAUTHORIZED),
                "{method} must be gated on the external listener"
            );
        }
    }

    #[tokio::test]
    async fn internal_listener_gates_every_method_including_the_handshake() {
        for method in ["nodeDid", "answerOffer", "acceptAnswer", "nodeInfo"] {
            assert_eq!(
                status_of(
                    stub_router(ApiListener::Internal),
                    jsonrpc_request(call(method))
                )
                .await,
                Some(StatusCode::UNAUTHORIZED),
                "{method} must be gated on the internal listener"
            );
        }
    }

    #[tokio::test]
    async fn a_batch_is_gated_by_its_strictest_member() {
        let mixed = batch(&["nodeDid", "nodeInfo"]);
        assert_eq!(
            status_of(
                stub_router(ApiListener::External),
                jsonrpc_request(mixed.clone())
            )
            .await,
            Some(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(
            status_of(
                stub_router(ApiListener::External),
                bearer(jsonrpc_request(mixed))
            )
            .await,
            Some(StatusCode::OK)
        );
    }

    #[tokio::test]
    async fn undecodable_and_unknown_bodies_are_gated() {
        for body in ["{}", "not json", "[]{", &call("notAMethod")] {
            assert_eq!(
                status_of(
                    stub_router(ApiListener::External),
                    jsonrpc_request(body.to_string())
                )
                .await,
                Some(StatusCode::UNAUTHORIZED),
                "body {body:?} must not be served without a token"
            );
        }
    }

    #[tokio::test]
    async fn a_public_call_still_requires_json_content_type() {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/")
            .header(CONTENT_TYPE, "text/plain")
            .body(Body::from(call("nodeDid")));
        assert_eq!(
            status_of(stub_router(ApiListener::External), request).await,
            Some(StatusCode::UNSUPPORTED_MEDIA_TYPE)
        );
    }

    #[tokio::test]
    async fn router_rejects_simple_content_type_and_accepts_authenticated_json() {
        for listener in [ApiListener::Internal, ApiListener::External] {
            assert_eq!(
                status_of(stub_router(listener), authorized_request("text/plain")).await,
                Some(StatusCode::UNSUPPORTED_MEDIA_TYPE)
            );
            assert_eq!(
                status_of(
                    stub_router(listener),
                    authorized_request("application/json")
                )
                .await,
                Some(StatusCode::OK)
            );
        }
    }

    #[tokio::test]
    async fn router_emits_cors_only_for_the_configured_exact_origin() {
        let with_origin = |origin: &'static str| {
            authorized_request("application/json").map(|mut request| {
                request
                    .headers_mut()
                    .insert(ORIGIN, HeaderValue::from_static(origin));
                request
            })
        };
        let allowed = stub_router(ApiListener::Internal)
            .oneshot(with_origin(ORIGIN_ALLOWED).expect("test request must build"))
            .await;
        let denied = stub_router(ApiListener::Internal)
            .oneshot(with_origin("https://attacker.example").expect("test request must build"))
            .await;
        assert!(matches!(
            allowed,
            Ok(response)
                if response.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN)
                    == Some(&HeaderValue::from_static(ORIGIN_ALLOWED))
        ));
        assert!(matches!(
            denied,
            Ok(response) if response.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN).is_none()
        ));

        let preflight = Request::builder()
            .method(Method::OPTIONS)
            .uri("/")
            .header(ORIGIN, "https://dapp.example")
            .header("access-control-request-method", "POST")
            .header("access-control-request-headers", "content-type")
            .body(Body::empty())
            .expect("preflight request must build");
        let external_preflight = stub_router(ApiListener::External)
            .oneshot(preflight)
            .await
            .expect("external preflight response");
        assert!(external_preflight.status().is_success());
        assert_eq!(
            external_preflight
                .headers()
                .get(ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&HeaderValue::from_static("*"))
        );
    }

    async fn json_reply(
        router: Router,
        request: std::result::Result<Request, axum::http::Error>,
    ) -> Option<(StatusCode, serde_json::Value)> {
        let response = router.oneshot(request.ok()?).await.ok()?;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .ok()?;
        let reply = serde_json::from_slice(bytes.as_ref()).ok()?;
        Some((status, reply))
    }

    /// The decoded body reaches the real dispatcher: an unauthenticated `nodeDid` on the
    /// external router answers with the node's DID, and a parse failure answers with the
    /// JSON-RPC parse error rather than an HTTP error.
    #[tokio::test]
    async fn external_router_dispatches_the_decoded_public_call() {
        let Some(security) = security() else {
            return;
        };
        let processor = Arc::new(prepare_processor().await);
        let did = processor.did().to_string();
        let router = external_router(processor, security);

        let served = json_reply(router.clone(), jsonrpc_request(call("nodeDid"))).await;
        assert_eq!(
            served
                .as_ref()
                .map(|(status, reply)| (*status, reply.pointer("/result/did"))),
            Some((StatusCode::OK, Some(&serde_json::Value::String(did))))
        );

        let malformed = json_reply(router, bearer(jsonrpc_request("not json".to_string()))).await;
        assert_eq!(
            malformed
                .as_ref()
                .map(|(status, reply)| (*status, reply.pointer("/error/code"))),
            Some((StatusCode::OK, Some(&serde_json::Value::from(-32700))))
        );
    }

    /// A joining client learns both versions from the public `nodeDid` call alone (#1104): the
    /// wire version in the reply, and the crate version in the `x-node-version` header, which a
    /// refusal carries as well.
    #[tokio::test]
    async fn test_the_public_node_did_call_names_the_wire_and_crate_versions() {
        let Some(security) = security() else {
            return;
        };
        let router = external_router(Arc::new(prepare_processor().await), security);
        let crate_version = HeaderValue::from_static(env!("CARGO_PKG_VERSION"));

        let served = router
            .clone()
            .oneshot(jsonrpc_request(call("nodeDid")).expect("test request must build"))
            .await;
        assert!(matches!(
            served,
            Ok(response) if response.headers().get(NODE_VERSION_HEADER) == Some(&crate_version)
        ));
        let reply = json_reply(router.clone(), jsonrpc_request(call("nodeDid"))).await;
        assert_eq!(
            reply
                .as_ref()
                .and_then(|(_, reply)| reply.pointer("/result/wire_version")),
            Some(&serde_json::Value::from(rings_core::message::WIRE_VERSION))
        );

        let refused = router
            .oneshot(jsonrpc_request(call("nodeInfo")).expect("test request must build"))
            .await;
        assert!(matches!(
            refused,
            Ok(response) if response.status() == StatusCode::UNAUTHORIZED
                && response.headers().get(NODE_VERSION_HEADER) == Some(&crate_version)
        ));
    }

    #[tokio::test]
    async fn status_preserves_full_response_and_offers_compact_observability() {
        let Some(security) = security() else {
            return;
        };
        let processor = Arc::new(prepare_processor().await);
        let routers = [
            internal_router(processor.clone(), None, security.clone()),
            external_router(processor, security),
        ];
        for router in &routers {
            let response = json_reply(
                router.clone(),
                bearer(
                    Request::builder()
                        .method(Method::GET)
                        .uri("/status")
                        .body(Body::empty()),
                ),
            )
            .await;
            assert_eq!(
                response.as_ref().map(|(status, _)| *status),
                Some(StatusCode::OK)
            );
            assert!(response
                .as_ref()
                .and_then(|(_, body)| body.pointer("/version"))
                .is_some());
            assert!(response
                .as_ref()
                .and_then(|(_, body)| body.pointer("/swarm"))
                .is_some());
            assert!(response
                .as_ref()
                .and_then(|(_, body)| body.pointer("/observability"))
                .is_none());
        }

        for router in routers {
            let response = json_reply(
                router,
                bearer(
                    Request::builder()
                        .method(Method::GET)
                        .uri("/status?view=observability")
                        .body(Body::empty()),
                ),
            )
            .await;
            assert_eq!(
                response.as_ref().map(|(status, _)| *status),
                Some(StatusCode::OK)
            );
            assert!(matches!(
                response
                    .as_ref()
                    .and_then(|(_, body)| body.pointer("/observability/schema_version")),
                Some(serde_json::Value::Number(version)) if version.as_u64() == Some(1)
            ));
            assert!(response
                .as_ref()
                .and_then(|(_, body)| body.pointer("/version"))
                .is_some());
            assert!(response
                .as_ref()
                .and_then(|(_, body)| body.pointer("/swarm"))
                .is_none());
        }

        for path in ["/operator/v1/observability", "/operator/v1/metrics"] {
            let removed = bearer(
                Request::builder()
                    .method(Method::GET)
                    .uri(path)
                    .body(Body::empty()),
            );
            assert_eq!(
                status_of(stub_router(ApiListener::Internal), removed).await,
                Some(StatusCode::NOT_FOUND)
            );
        }
    }

    struct EchoLocalRpc;

    #[async_trait::async_trait]
    impl crate::provider::LocalRpcMethod for EchoLocalRpc {
        async fn call(&self, params: serde_json::Value) -> crate::error::Result<serde_json::Value> {
            Ok(serde_json::json!({ "echo": params }))
        }
    }

    #[tokio::test]
    async fn internal_provider_router_serves_provider_local_and_custom_rpc_while_external_refuses()
    {
        let Some(security) = security() else {
            return;
        };
        let processor = Arc::new(prepare_processor().await);
        let provider = Arc::new(Provider::from_processor(processor.clone()));
        provider
            .register_local_rpc_method("customEcho", EchoLocalRpc)
            .expect("register customEcho");
        let internal = internal_provider_router(provider, None, security.clone());
        let external = external_router(processor, security);

        // 1. Unauthenticated internal call to `lookupRegistry` is rejected with 401.
        let unauth_req = jsonrpc_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"lookupRegistry","params":{"topic":"turn_services"}}"#
                .to_string(),
        );
        assert_eq!(
            status_of(internal.clone(), unauth_req).await,
            Some(StatusCode::UNAUTHORIZED)
        );

        // 2. Authenticated internal `lookupRegistry` succeeds via `Provider::request_internal`.
        let auth_lookup = bearer(Request::builder()
            .method(Method::POST)
            .uri("/")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":1,"method":"lookupRegistry","params":{"topic":"turn_services"}}"#,
            )));
        let lookup_reply = json_reply(internal.clone(), auth_lookup).await;
        assert_eq!(
            lookup_reply.as_ref().map(|(status, _)| *status),
            Some(StatusCode::OK)
        );
        assert_eq!(
            lookup_reply
                .as_ref()
                .and_then(|(_, body)| body.pointer("/result/topic")),
            Some(&serde_json::Value::String("turn_services".to_string()))
        );

        // 3. Authenticated internal `signingHorizon` and hook-registered `customEcho` succeed.
        let auth_horizon = bearer(jsonrpc_request(call("signingHorizon")));
        let horizon_reply = json_reply(internal.clone(), auth_horizon).await;
        assert_eq!(
            horizon_reply
                .as_ref()
                .and_then(|(_, body)| body.pointer("/result/signs_now")),
            Some(&serde_json::Value::Bool(true))
        );

        let auth_custom = bearer(
            Request::builder()
                .method(Method::POST)
                .uri("/")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"customEcho","params":{"ok":1}}"#,
                )),
        );
        let custom_reply = json_reply(internal.clone(), auth_custom).await;
        assert_eq!(
            custom_reply
                .as_ref()
                .and_then(|(_, body)| body.pointer("/result/echo/ok")),
            Some(&serde_json::Value::from(1))
        );

        // 4. Malformed `lookupRegistry` params preserve JSON-RPC `-32602` (`InvalidParams`)
        //    and unknown methods preserve `-32601` (`MethodNotFound`).
        let bad_params = bearer(jsonrpc_request(call("lookupRegistry")));
        let bad_params_reply = json_reply(internal.clone(), bad_params).await;
        assert_eq!(
            bad_params_reply
                .as_ref()
                .and_then(|(_, body)| body.pointer("/error/code")),
            Some(&serde_json::Value::from(-32602))
        );

        let unknown = bearer(jsonrpc_request(call("noSuchMethod")));
        let unknown_reply = json_reply(internal, unknown).await;
        assert_eq!(
            unknown_reply
                .as_ref()
                .and_then(|(_, body)| body.pointer("/error/code")),
            Some(&serde_json::Value::from(-32601))
        );

        // 5. External listener refuses `lookupRegistry` even when Bearer-authenticated (`-32601`).
        let ext_lookup = bearer(Request::builder()
            .method(Method::POST)
            .uri("/")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":1,"method":"lookupRegistry","params":{"topic":"turn_services"}}"#,
            )));
        let ext_reply = json_reply(external, ext_lookup).await;
        assert_eq!(
            ext_reply
                .as_ref()
                .and_then(|(_, body)| body.pointer("/error/code")),
            Some(&serde_json::Value::from(-32601))
        );
    }
}
