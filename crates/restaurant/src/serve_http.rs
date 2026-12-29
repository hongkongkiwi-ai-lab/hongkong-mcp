//! Streamable HTTP transport for MCP (`/mcp` + `/health`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};

use crate::api::Client;
use crate::mcp;

const MAX_BODY: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedOrigin {
    scheme: &'static str,
    host: String,
    port: Option<u16>,
    is_loopback: bool,
}

#[derive(Clone)]
struct HttpState {
    client: Arc<Client>,
    api_key: Option<Arc<String>>,
    allowed_origins: Arc<Vec<ParsedOrigin>>,
    allow_any_origin: bool,
}

fn parse(body: &[u8]) -> Result<Value, Value> {
    serde_json::from_slice(body)
        .map_err(|error| mcp::error_response(None, -32700, &format!("parse error: {error}")))
}

fn content_type(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

pub(crate) fn parse_origin(raw: &str) -> Option<ParsedOrigin> {
    if raw.is_empty()
        || raw
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return None;
    }
    let (scheme_raw, rest) = raw.split_once("://")?;
    let scheme = if scheme_raw.eq_ignore_ascii_case("http") {
        "http"
    } else if scheme_raw.eq_ignore_ascii_case("https") {
        "https"
    } else {
        return None;
    };
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
        || rest.contains('\\')
    {
        return None;
    }
    let (host, port_str, is_loopback) = if let Some(after_open) = rest.strip_prefix('[') {
        let close = after_open.find(']')?;
        let addr_str = &after_open[..close];
        let v6: Ipv6Addr = addr_str.parse().ok()?;
        let trailing = &after_open[close + 1..];
        let port_str = if trailing.is_empty() {
            None
        } else {
            Some(trailing.strip_prefix(':')?)
        };
        (format!("[{v6}]"), port_str, v6.is_loopback())
    } else {
        let (host_part, port_str) = match rest.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (rest, None),
        };
        if host_part.is_empty()
            || host_part.starts_with('.')
            || host_part.ends_with('.')
            || host_part.starts_with('-')
            || host_part.ends_with('-')
            || !host_part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        {
            return None;
        }
        let lower = host_part.to_ascii_lowercase();
        let is_loopback =
            lower == "localhost" || lower.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback());
        (lower, port_str, is_loopback)
    };
    let port = match port_str {
        None => None,
        Some(p) => {
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(p.parse::<u16>().ok()?)
        }
    };
    Some(ParsedOrigin {
        scheme,
        host,
        port,
        is_loopback,
    })
}

pub(crate) fn parse_allowed_origins(raw: &[String]) -> Result<Vec<ParsedOrigin>> {
    let mut parsed = Vec::new();
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let origin = parse_origin(trimmed)
            .ok_or_else(|| anyhow::anyhow!("invalid allowed origin: {trimmed:?}"))?;
        parsed.push(origin);
    }
    Ok(parsed)
}

#[cfg(test)]
fn valid_origin(headers: &HeaderMap) -> bool {
    valid_origin_with_allowlist(headers, &[])
}

pub(crate) fn valid_origin_with_allowlist(
    headers: &HeaderMap,
    allowed_origins: &[ParsedOrigin],
) -> bool {
    let Some(raw) = headers.get("origin") else {
        return true;
    };
    let Ok(origin) = raw.to_str() else {
        return false;
    };
    let Some(parsed) = parse_origin(origin) else {
        return false;
    };
    parsed.is_loopback || allowed_origins.contains(&parsed)
}

pub fn valid_protocol_version(headers: &HeaderMap) -> bool {
    let Some(raw) = headers.get("mcp-protocol-version") else {
        return true;
    };
    let Ok(version) = raw.to_str() else {
        return false;
    };
    mcp::SUPPORTED_VERSIONS.contains(&version.trim())
}

pub fn validate_bind_auth(
    addr: IpAddr,
    api_key: Option<&str>,
    allow_unauthenticated: bool,
) -> Result<()> {
    let has_key = api_key.is_some_and(|k| !k.trim().is_empty());
    if !addr.is_loopback() && !has_key && !allow_unauthenticated {
        bail!(
            "refusing to bind MCP HTTP server to non-loopback address {addr} without an API key; \
             pass --api-key / MCP_API_KEY, or explicitly opt in with --allow-unauthenticated / MCP_ALLOW_UNAUTHENTICATED=1"
        );
    }
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn authorized(headers: &HeaderMap, expected_key: &str) -> bool {
    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        let trimmed = auth.trim();
        if let Some((scheme, token)) = trimmed.split_once(|c: char| c.is_ascii_whitespace())
            && scheme.eq_ignore_ascii_case("bearer")
        {
            let token = token.trim();
            if !token.is_empty() && constant_time_eq(token.as_bytes(), expected_key.as_bytes()) {
                return true;
            }
        }
    }
    if let Some(key) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let key = key.trim();
        if !key.is_empty() && constant_time_eq(key.as_bytes(), expected_key.as_bytes()) {
            return true;
        }
    }
    false
}

async fn method_not_allowed_mcp() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [("allow", HeaderValue::from_static("POST"))],
    )
        .into_response()
}

async fn handle_mcp(State(state): State<HttpState>, headers: HeaderMap, body: Bytes) -> Response {
    if !valid_protocol_version(&headers) {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(mcp::error_response(
                None,
                -32600,
                "unsupported MCP-Protocol-Version header",
            )),
        )
            .into_response();
    }
    if !content_type(&headers) {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let response = match parse(&body) {
        Ok(request) => mcp::dispatch(&state.client, &request).await,
        Err(error) => Some(error),
    };
    match response {
        Some(response) => axum::Json(response).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn health() -> Response {
    axum::Json(json!({
        "status": "ok",
        "service": "hongkong-restaurant-skill",
        "version": env!("CARGO_PKG_VERSION")
    }))
    .into_response()
}

fn router_with_origins(
    client: Arc<Client>,
    api_key: Option<String>,
    allowed_origins: Vec<ParsedOrigin>,
    allow_any_origin: bool,
) -> Router {
    let api_key = api_key
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .map(Arc::new);
    let state = HttpState {
        client,
        api_key,
        allowed_origins: Arc::new(allowed_origins),
        allow_any_origin,
    };
    let protected = Router::new()
        .route("/mcp", post(handle_mcp).fallback(method_not_allowed_mcp))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            |State(state): State<HttpState>,
             request: axum::extract::Request,
             next: axum::middleware::Next| async move {
                if !state.allow_any_origin
                    && !valid_origin_with_allowlist(request.headers(), &state.allowed_origins)
                {
                    let mut resp = StatusCode::FORBIDDEN.into_response();
                    resp.headers_mut()
                        .insert("cache-control", HeaderValue::from_static("no-store"));
                    return resp;
                }
                if let Some(expected) = state.api_key.as_deref()
                    && !authorized(request.headers(), expected)
                {
                    let mut resp = StatusCode::UNAUTHORIZED.into_response();
                    resp.headers_mut()
                        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
                    resp.headers_mut()
                        .insert("cache-control", HeaderValue::from_static("no-store"));
                    return resp;
                }
                let mut response = next.run(request).await;
                response
                    .headers_mut()
                    .insert("cache-control", HeaderValue::from_static("no-store"));
                response
            },
        ))
        .with_state(state);

    Router::new().route("/health", get(health)).merge(protected)
}

#[cfg(test)]
fn router(client: Arc<Client>, api_key: Option<String>, allow_any_origin: bool) -> Router {
    router_with_origins(client, api_key, Vec::new(), allow_any_origin)
}

fn env_truthy(var: &str) -> bool {
    std::env::var(var)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            eprintln!("failed to install Ctrl+C handler: {err}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                eprintln!("failed to install SIGTERM handler: {err}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

pub async fn serve(
    client: Client,
    host: &str,
    port: u16,
    api_key: Option<String>,
    allow_unauthenticated: bool,
    allowed_origins: &[String],
) -> Result<()> {
    let addr: IpAddr = host
        .parse()
        .with_context(|| format!("invalid bind host IP address: {host}"))?;
    validate_bind_auth(addr, api_key.as_deref(), allow_unauthenticated)?;
    let parsed_origins = parse_allowed_origins(allowed_origins)?;
    let allow_any_origin =
        env_truthy("HKRESTAURANT_ALLOW_ANY_ORIGIN") || env_truthy("MCP_ALLOW_ANY_ORIGIN");
    let listener = tokio::net::TcpListener::bind((addr, port))
        .await
        .with_context(|| format!("cannot bind HTTP listener on {addr}:{port}"))?;
    eprintln!("hkrestaurant MCP HTTP server listening on http://{addr}:{port}/mcp");
    axum::serve(
        listener,
        router_with_origins(Arc::new(client), api_key, parsed_origins, allow_any_origin),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("HTTP server failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers_with_origin(origin: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("origin", HeaderValue::from_str(origin).unwrap());
        h
    }

    #[test]
    fn origin_validation_allows_absent_and_loopback() {
        assert!(valid_origin(&HeaderMap::new()));
        assert!(valid_origin(&headers_with_origin("http://localhost")));
        assert!(valid_origin(&headers_with_origin("http://localhost:3000")));
        assert!(valid_origin(&headers_with_origin("https://LOCALHOST:8787")));
        assert!(valid_origin(&headers_with_origin("http://127.0.0.1")));
        assert!(valid_origin(&headers_with_origin("http://127.0.0.1:8787")));
        assert!(valid_origin(&headers_with_origin("http://[::1]")));
        assert!(valid_origin(&headers_with_origin("http://[::1]:8787")));
    }

    #[test]
    fn origin_validation_rejects_external_and_spoofed() {
        assert!(!valid_origin(&headers_with_origin("https://evil.com")));
        assert!(!valid_origin(&headers_with_origin(
            "http://localhost.evil.com"
        )));
        assert!(!valid_origin(&headers_with_origin(
            "http://127.0.0.1.evil.com"
        )));
        assert!(!valid_origin(&headers_with_origin("http://evil@localhost")));
        assert!(!valid_origin(&headers_with_origin(
            "http://localhost:80/path"
        )));
        assert!(!valid_origin(&headers_with_origin(
            "http://localhost?query=1"
        )));
        assert!(!valid_origin(&headers_with_origin("http://localhost:+80")));
        assert!(!valid_origin(&headers_with_origin("null")));
        assert!(!valid_origin(&headers_with_origin("file://localhost")));
        assert!(parse_origin("http://localhost\r\nX-Inject: 1").is_none());
        assert!(parse_origin("http://localhost\n").is_none());
    }

    #[test]
    fn origin_allowlist_permits_configured_origins_only() {
        let allowlist = parse_allowed_origins(&["https://App.Example.com:8443".into()]).unwrap();
        assert!(valid_origin_with_allowlist(
            &headers_with_origin("https://app.example.com:8443"),
            &allowlist
        ));
        assert!(!valid_origin_with_allowlist(
            &headers_with_origin("https://app.example.com"),
            &allowlist
        ));
        assert!(!valid_origin_with_allowlist(
            &headers_with_origin("https://other.example.com:8443"),
            &allowlist
        ));
        assert!(parse_allowed_origins(&["https://bad.example/path".into()]).is_err());
    }

    #[test]
    fn bind_auth_guard_enforces_non_loopback_auth() {
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let any: IpAddr = "0.0.0.0".parse().unwrap();
        let any_v6: IpAddr = "::".parse().unwrap();

        assert!(validate_bind_auth(loopback, None, false).is_ok());
        assert!(validate_bind_auth(any, None, false).is_err());
        assert!(validate_bind_auth(any, Some("   "), false).is_err());
        assert!(validate_bind_auth(any_v6, None, false).is_err());
        assert!(validate_bind_auth(any, Some("secret"), false).is_ok());
        assert!(validate_bind_auth(any, None, true).is_ok());
    }

    #[test]
    fn bearer_parsing_is_case_insensitive() {
        for value in [
            "Bearer secret-token",
            "bearer secret-token",
            "BEARER secret-token",
            "BeArEr   secret-token ",
        ] {
            let mut h = HeaderMap::new();
            h.insert("authorization", HeaderValue::from_str(value).unwrap());
            assert!(authorized(&h, "secret-token"), "failed for {value}");
        }
        for bad in ["Basic secret-token", "Bearer", "Bearer wrong"] {
            let mut h = HeaderMap::new();
            h.insert("authorization", HeaderValue::from_str(bad).unwrap());
            assert!(
                !authorized(&h, "secret-token"),
                "unexpectedly accepted {bad}"
            );
        }
    }

    #[test]
    fn protocol_version_header_validation() {
        assert!(valid_protocol_version(&HeaderMap::new()));
        for ok in ["2025-06-18", "2025-03-26", "2024-11-05"] {
            let mut h = HeaderMap::new();
            h.insert("mcp-protocol-version", HeaderValue::from_str(ok).unwrap());
            assert!(valid_protocol_version(&h), "expected valid: {ok}");
        }
        let mut bad = HeaderMap::new();
        bad.insert(
            "mcp-protocol-version",
            HeaderValue::from_static("1999-01-01"),
        );
        assert!(!valid_protocol_version(&bad));
    }

    #[test]
    fn content_type_is_case_insensitive_and_trimmed() {
        for raw in [
            "application/json",
            "APPLICATION/JSON",
            " Application/Json ; charset=utf-8",
        ] {
            let mut h = HeaderMap::new();
            h.insert("content-type", HeaderValue::from_str(raw).unwrap());
            assert!(content_type(&h), "expected valid for {raw}");
        }
        let mut h = HeaderMap::new();
        h.insert("content-type", HeaderValue::from_static("text/plain"));
        assert!(!content_type(&h));
    }

    #[tokio::test]
    async fn http_health_and_mcp_with_api_key_work() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(
            Arc::new(Client::new().unwrap()),
            Some("secret-token".to_string()),
            false,
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        // /health is always accessible without auth
        let health_resp = http
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(health_resp.status(), StatusCode::OK);
        let health_json: Value = health_resp.json().await.unwrap();
        assert_eq!(health_json["status"], "ok");

        // /mcp without API key is 401 with WWW-Authenticate: Bearer
        let unauth = http
            .post(format!("http://{addr}/mcp"))
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            unauth
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok()),
            Some("Bearer")
        );

        // /mcp with evil Origin is 403
        let bad_origin = http
            .post(format!("http://{addr}/mcp"))
            .header("origin", "https://evil.example")
            .header("authorization", "Bearer secret-token")
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

        // /mcp with invalid MCP-Protocol-Version is 400
        let bad_ver = http
            .post(format!("http://{addr}/mcp"))
            .header("authorization", "BEARER secret-token")
            .header("mcp-protocol-version", "1999-01-01")
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_ver.status(), StatusCode::BAD_REQUEST);

        // /mcp with case-insensitive Bearer token and valid MCP-Protocol-Version succeeds
        let ok = http
            .post(format!("http://{addr}/mcp"))
            .header("authorization", "BEARER secret-token")
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "0"}
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let init: Value = ok.json().await.unwrap();
        assert_eq!(
            init["result"]["serverInfo"]["name"],
            "hongkong-restaurant-skill"
        );

        // /mcp with JSON-RPC batch array returns -32600
        let batch = http
            .post(format!("http://{addr}/mcp"))
            .header("authorization", "Bearer secret-token")
            .json(&json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]))
            .send()
            .await
            .unwrap();
        assert_eq!(batch.status(), StatusCode::OK);
        let batch_json: Value = batch.json().await.unwrap();
        assert_eq!(batch_json["error"]["code"], -32600);

        // /mcp with X-API-Key and notification returns 202
        let notif = http
            .post(format!("http://{addr}/mcp"))
            .header("x-api-key", "secret-token")
            .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .send()
            .await
            .unwrap();
        assert_eq!(notif.status(), StatusCode::ACCEPTED);

        // GET /mcp returns 405
        let get_mcp = http
            .get(format!("http://{addr}/mcp"))
            .header("x-api-key", "secret-token")
            .send()
            .await
            .unwrap();
        assert_eq!(get_mcp.status(), StatusCode::METHOD_NOT_ALLOWED);

        server.abort();
    }
}
