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
    let node = Arc::new(prepare_processor().await);
    let did = node.did().to_string();
    let router = external_router(node, security);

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
    let node = Arc::new(prepare_processor().await);
    let routers = [
        internal_router(node.clone(), None, security.clone()),
        external_router(node, security),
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
impl crate::node::LocalRpcMethod for EchoLocalRpc {
    async fn call(&self, params: serde_json::Value) -> crate::error::Result<serde_json::Value> {
        Ok(serde_json::json!({ "echo": params }))
    }
}

#[tokio::test]
async fn internal_router_serves_node_local_and_custom_rpc_while_external_refuses() {
    let Some(security) = security() else {
        return;
    };
    let node = Arc::new(prepare_processor().await);
    node.register_local_rpc_method("customEcho", EchoLocalRpc)
        .expect("register customEcho");
    let internal = internal_router(node.clone(), None, security.clone());
    let external = external_router(node, security);

    // 1. Unauthenticated internal call to `lookupRegistry` is rejected with 401.
    let unauth_req = jsonrpc_request(
        r#"{"jsonrpc":"2.0","id":1,"method":"lookupRegistry","params":{"topic":"turn_services"}}"#
            .to_string(),
    );
    assert_eq!(
        status_of(internal.clone(), unauth_req).await,
        Some(StatusCode::UNAUTHORIZED)
    );

    // 2. Authenticated internal `lookupRegistry` succeeds via `Node::request_internal`.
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

/// Zero-State-Before-Auth boundedness law (#1438): the external per-IP rate limiter caps each IP
/// at `EXTERNAL_API_RATE_LIMIT_PER_IP` per window, resets after `EXTERNAL_API_RATE_WINDOW`, and
/// keeps the table strictly `<= EXTERNAL_API_RATE_MAX_IPS` under spoofed-IP floods.
#[test]
fn external_rate_limiter_bounds_table_under_spoofed_ip_flood_and_caps_per_ip() {
    use std::collections::HashMap;
    use std::net::IpAddr;
    use std::net::Ipv4Addr;
    use std::time::Instant;

    let mut table = HashMap::new();
    let start = Instant::now();
    let client = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1));

    for _ in 0..super::EXTERNAL_API_RATE_LIMIT_PER_IP {
        assert!(super::admit_ip_window(&mut table, client, start));
    }
    assert!(
        !super::admit_ip_window(&mut table, client, start),
        "request past per-IP rate cap must be rejected"
    );
    assert!(
        super::admit_ip_window(&mut table, client, start + super::EXTERNAL_API_RATE_WINDOW),
        "client must be admitted again once window rolls over"
    );

    // Flood with more distinct spoofed IPs than `EXTERNAL_API_RATE_MAX_IPS`.
    for idx in 0..(super::EXTERNAL_API_RATE_MAX_IPS + 256) {
        let ip = IpAddr::V4(Ipv4Addr::from(0x0a00_0000u32 + idx as u32));
        let _ = super::admit_ip_window(&mut table, ip, start);
        assert!(
            table.len() <= super::EXTERNAL_API_RATE_MAX_IPS,
            "rate-limiter table exceeded cap: {}",
            table.len()
        );
    }
}
