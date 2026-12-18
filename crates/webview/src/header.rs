use url::Url;

use crate::error::Result;
use crate::rewrite::rewrite_refresh_value;
use crate::types::GatewayHeader;
use crate::types::GatewayRequest;
use crate::types::GatewayResponse;
use crate::url::GatewayPrefix;

/// Return the bundled gateway Content-Security-Policy header value.
#[must_use]
pub fn gateway_content_security_policy() -> &'static str {
    include_str!("../gateway-content-security-policy.txt").trim_end()
}

/// Return the stricter Content-Security-Policy header for `image/svg+xml` responses, which do not
/// receive the HTML runtime bootstrap and must remain script-free.
#[must_use]
pub fn svg_content_security_policy() -> &'static str {
    "sandbox; default-src 'self' data: blob:; base-uri 'self'; connect-src 'none'; font-src 'self' data:; form-action 'none'; frame-src 'none'; img-src 'self' data: blob:; media-src 'self' data: blob:; object-src 'none'; script-src 'none'; style-src 'self' data: 'unsafe-inline'; webrtc 'block'; worker-src 'none'"
}

/// Header policy for controlled webview documents.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HeaderPolicy {
    /// Route prefix used when rewriting redirect and refresh URLs.
    gateway_prefix: GatewayPrefix,
}

/// Policy decision for one upstream response header.
#[derive(Clone, Debug, Eq, PartialEq)]
enum HeaderAction {
    /// Remove the header from the normalized response.
    Drop,
    /// Forward the header unchanged.
    Keep(GatewayHeader),
    /// Forward a rewritten replacement header.
    Replace(GatewayHeader),
}

impl HeaderAction {
    /// Extract the emitted header, if this action retains one.
    fn into_header(self) -> Option<GatewayHeader> {
        match self {
            Self::Drop => None,
            Self::Keep(header) | Self::Replace(header) => Some(header),
        }
    }
}

impl HeaderPolicy {
    /// Build a header policy that rewrites target redirects into `gateway_prefix`.
    pub fn new(gateway_prefix: GatewayPrefix) -> Self {
        Self { gateway_prefix }
    }

    /// Normalize controlled-origin request headers before they reach a target transport.
    pub fn normalize_request(&self, mut request: GatewayRequest) -> GatewayRequest {
        request
            .headers
            .retain(|header| should_forward_request_header(header.name.as_str()));
        request.headers.push(GatewayHeader {
            name: "Accept".to_string(),
            value: "*/*".to_string(),
        });
        request.headers.push(GatewayHeader {
            name: "Accept-Encoding".to_string(),
            value: "identity".to_string(),
        });
        if request.is_cross_origin_runtime_request() {
            let Some(source_origin) = request.source_origin() else {
                return request;
            };
            request.headers.push(GatewayHeader {
                name: "Origin".to_string(),
                value: source_origin.ascii_serialization(),
            });
        }
        request
    }

    /// Normalize transport response headers for a proxied target URL.
    pub fn normalize_response(
        &self,
        target: &Url,
        response: GatewayResponse,
    ) -> Result<GatewayResponse> {
        let actions = response
            .headers
            .into_iter()
            .map(|header| classify_response_header(target, &self.gateway_prefix, header))
            .collect::<Result<Vec<_>>>()?;
        let mut headers = actions
            .into_iter()
            .filter_map(HeaderAction::into_header)
            .collect::<Vec<_>>();
        let is_svg = headers.iter().any(|header| {
            header.name.eq_ignore_ascii_case("content-type")
                && header
                    .value
                    .split(';')
                    .next()
                    .is_some_and(|media| media.trim().eq_ignore_ascii_case("image/svg+xml"))
        });
        headers.push(GatewayHeader::new(
            "Content-Security-Policy",
            if is_svg {
                svg_content_security_policy()
            } else {
                gateway_content_security_policy()
            },
        )?);
        headers.push(GatewayHeader::new("X-Content-Type-Options", "nosniff")?);
        GatewayResponse::new(response.status, headers, response.body)
    }
}

/// Classify one upstream response header as dropped, kept, or rewritten.
fn classify_response_header(
    target: &Url,
    gateway_prefix: &GatewayPrefix,
    header: GatewayHeader,
) -> Result<HeaderAction> {
    if should_strip_response_header(header.name.as_str()) {
        return Ok(HeaderAction::Drop);
    }
    if header.name_eq("location") {
        return gateway_prefix
            .rewrite_url_value(target, header.value.as_str())?
            .map(|value| GatewayHeader::new(header.name, value))
            .transpose()
            .map(|header| header.map_or(HeaderAction::Drop, HeaderAction::Replace));
    }
    if header.name_eq("refresh") {
        return GatewayHeader::new(
            header.name,
            rewrite_refresh_value(header.value.as_str(), target, gateway_prefix)?,
        )
        .map(HeaderAction::Replace);
    }
    Ok(HeaderAction::Keep(header))
}

/// Request metadata is an anonymity boundary, so forwarding is a closed allowlist. Browser and
/// locale fingerprints (`Accept-Language`, `DNT`, client hints, fetch metadata, and arbitrary
/// page headers) never reach the exit origin. `Accept` and `Accept-Encoding` are added separately
/// with canonical values.
pub(crate) fn should_forward_request_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "access-control-request-headers"
            | "access-control-request-method"
            | "authorization"
            | "cache-control"
            | "content-type"
            | "if-match"
            | "if-modified-since"
            | "if-none-match"
            | "if-range"
            | "if-unmodified-since"
            | "pragma"
            | "range"
    )
}

/// Return whether an upstream response header must be stripped by gateway policy.
fn should_strip_response_header(name: &str) -> bool {
    const STRIPPED: &[&str] = &[
        "connection",
        "content-encoding",
        "content-length",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "content-security-policy",
        "content-security-policy-report-only",
        "x-frame-options",
        "strict-transport-security",
        "set-cookie",
    ];
    STRIPPED
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::GatewayRequestKind;

    #[test]
    fn test_response_header_classification_is_pure_and_explicit() -> Result<()> {
        let target = Url::parse("https://example.com/app/page")?;
        let prefix = GatewayPrefix::new("/webview/")?;

        assert_eq!(
            classify_response_header(
                &target,
                &prefix,
                GatewayHeader::new("Set-Cookie", "sid=one")?,
            )?,
            HeaderAction::Drop
        );
        assert!(matches!(
            classify_response_header(
                &target,
                &prefix,
                GatewayHeader::new("Location", "../login")?,
            )?,
            HeaderAction::Replace(header) if header.name_eq("location")
                && header.value.starts_with("/webview/")
        ));
        assert!(matches!(
            classify_response_header(
                &target,
                &prefix,
                GatewayHeader::new("Content-Type", "text/html")?,
            )?,
            HeaderAction::Keep(header) if header.name_eq("content-type")
        ));
        Ok(())
    }

    #[test]
    fn test_request_header_allowlist_removes_browser_fingerprints_and_normalizes_accept(
    ) -> Result<()> {
        let policy = HeaderPolicy::new(GatewayPrefix::new("/webview/")?);
        let mut request = GatewayRequest::navigation(Url::parse("https://example.com/")?);
        request.headers = vec![
            GatewayHeader::new("Accept", "text/html,application/xhtml+xml")?,
            GatewayHeader::new("Accept-Language", "en-US,fr;q=0.7")?,
            GatewayHeader::new("Content-Language", "en-US")?,
            GatewayHeader::new("DNT", "1")?,
            GatewayHeader::new("Sec-CH-UA", "fingerprint")?,
            GatewayHeader::new("X-Page-Fingerprint", "unique")?,
            GatewayHeader::new("Range", "bytes=0-99")?,
        ];

        let normalized = policy.normalize_request(request);
        assert_eq!(
            normalized
                .headers
                .iter()
                .filter(|header| header.name_eq("accept"))
                .map(|header| header.value.as_str())
                .collect::<Vec<_>>(),
            vec!["*/*"]
        );
        assert!(normalized
            .headers
            .iter()
            .any(|header| header.name_eq("range")));
        for denied in [
            "accept-language",
            "content-language",
            "dnt",
            "sec-ch-ua",
            "x-page-fingerprint",
        ] {
            assert!(!normalized
                .headers
                .iter()
                .any(|header| header.name_eq(denied)));
        }
        Ok(())
    }

    #[test]
    fn test_redirect_location_rewrites_to_gateway_url() -> Result<()> {
        let target = Url::parse("https://example.com/app/page")?;
        let policy = HeaderPolicy::new(GatewayPrefix::new("/webview/")?);
        let response = GatewayResponse::new(
            302,
            vec![
                GatewayHeader::new("Location", "../login?next=1")?,
                GatewayHeader::new("Content-Security-Policy", "default-src 'none'")?,
                GatewayHeader::new("Content-Type", "text/html")?,
            ],
            Vec::new(),
        )?;

        let normalized = policy.normalize_response(&target, response)?;

        assert_eq!(normalized.headers.len(), 4);
        assert!(normalized
            .headers
            .iter()
            .any(|header| { header.name_eq("location") && header.value.starts_with("/webview/") }));
        assert!(normalized.headers.iter().any(|header| {
            header.name_eq("content-security-policy")
                && header.value == gateway_content_security_policy()
        }));
        assert!(gateway_content_security_policy().starts_with("sandbox "));
        assert!(!gateway_content_security_policy().contains("allow-same-origin"));
        assert!(normalized.headers.iter().any(|header| {
            header.name_eq("x-content-type-options") && header.value == "nosniff"
        }));
        Ok(())
    }

    #[test]
    fn test_gateway_sandbox_intentionally_creates_an_opaque_origin() {
        let policy = gateway_content_security_policy();
        assert!(policy.starts_with("sandbox "));
        assert!(policy.contains("allow-scripts"));
        assert!(!policy.contains("allow-same-origin"));
    }

    #[test]
    fn test_response_policy_strips_headers_invalidated_by_gateway_rewrites() -> Result<()> {
        let target = Url::parse("https://example.com/app/page")?;
        let policy = HeaderPolicy::new(GatewayPrefix::new("/webview/")?);
        let response = GatewayResponse::new(
            200,
            vec![
                GatewayHeader::new("Content-Encoding", "gzip")?,
                GatewayHeader::new("Content-Length", "128")?,
                GatewayHeader::new("Content-Type", "text/html")?,
                GatewayHeader::new("X-Frame-Options", "DENY")?,
            ],
            Vec::new(),
        )?;

        let normalized = policy.normalize_response(&target, response)?;

        assert!(normalized.headers.iter().all(|header| {
            !matches!(
                header.name.to_ascii_lowercase().as_str(),
                "content-encoding" | "content-length" | "x-frame-options"
            )
        }));
        assert!(normalized
            .headers
            .iter()
            .any(|header| header.name_eq("content-type") && header.value == "text/html"));
        assert!(normalized.headers.iter().any(|header| {
            header.name_eq("content-security-policy")
                && header.value == gateway_content_security_policy()
        }));
        assert!(normalized.headers.iter().any(|header| {
            header.name_eq("x-content-type-options") && header.value == "nosniff"
        }));
        Ok(())
    }

    #[test]
    fn test_refresh_header_rewrites_to_gateway_url() -> Result<()> {
        let target = Url::parse("https://example.com/app/page")?;
        let policy = HeaderPolicy::new(GatewayPrefix::new("/webview/")?);
        let response = GatewayResponse::new(
            200,
            vec![GatewayHeader::new("Refresh", "0; URL='../login?next=1'")?],
            Vec::new(),
        )?;

        let normalized = policy.normalize_response(&target, response)?;

        let refresh = normalized
            .headers
            .iter()
            .find(|header| header.name_eq("refresh"))
            .ok_or_else(|| {
                crate::error::WebviewError::Header("missing refresh header".to_string())
            })?;
        assert!(refresh
            .value
            .contains("/webview/https%3A%2F%2Fexample%2Ecom%2Flogin%3Fnext%3D1"));
        assert!(!refresh.value.contains("../login?next=1"));
        Ok(())
    }

    #[test]
    fn test_request_policy_strips_controlled_origin_and_hop_headers() -> Result<()> {
        let target = Url::parse("https://example.com/app/page")?;
        let policy = HeaderPolicy::new(GatewayPrefix::new("/webview/")?);
        let request = GatewayRequest {
            target,
            method: "GET".to_string(),
            headers: vec![
                GatewayHeader::new("Host", "127.0.0.1:3000")?,
                GatewayHeader::new("Origin", "http://127.0.0.1:3000")?,
                GatewayHeader::new("Referer", "http://127.0.0.1:3000/webview/x")?,
                GatewayHeader::new("Sec-Fetch-Dest", "document")?,
                GatewayHeader::new("Cookie", "caller=leak")?,
                GatewayHeader::new("Accept-Encoding", "gzip")?,
                GatewayHeader::new("X-Rings-Webview-Kind", "fetch")?,
                GatewayHeader::new("X-Rings-Webview-Target", "https://example.com/app/page")?,
                GatewayHeader::new("Accept", "text/html")?,
                GatewayHeader::new("X-App-Trace", "kept")?,
            ],
            body: Vec::new(),
            kind: GatewayRequestKind::Navigation,
            source_target: None,
            credentials: crate::types::GatewayCredentials::SameOrigin,
            top_level_navigation: true,
        };

        let normalized = policy.normalize_request(request);

        assert!(normalized.headers.iter().all(|header| !matches!(
            header.name.to_ascii_lowercase().as_str(),
            "host"
                | "origin"
                | "referer"
                | "sec-fetch-dest"
                | "cookie"
                | "x-rings-webview-kind"
                | "x-rings-webview-target"
        )));
        assert!(normalized
            .headers
            .iter()
            .any(|header| header.name_eq("accept") && header.value == "*/*"));
        assert!(normalized.headers.iter().any(|header| {
            header.name_eq("accept-encoding") && header.value.eq_ignore_ascii_case("identity")
        }));
        assert!(normalized
            .headers
            .iter()
            .all(|header| !header.name_eq("x-app-trace")));
        Ok(())
    }

    #[test]
    fn test_request_policy_does_not_synthesize_origin_for_subresources() -> Result<()> {
        let target = Url::parse("https://cdn.example.test/app.js")?;
        let policy = HeaderPolicy::new(GatewayPrefix::new("/webview/")?);
        let request = GatewayRequest::subresource(target)
            .with_source_target(Url::parse("https://app.example.test/page")?);

        let normalized = policy.normalize_request(request);

        assert!(normalized
            .headers
            .iter()
            .all(|header| !header.name_eq("origin")));
        Ok(())
    }
}
