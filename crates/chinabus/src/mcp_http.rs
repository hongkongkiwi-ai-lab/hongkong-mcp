//! Streamable HTTP MCP transport (`/mcp` + `/health`).
//!
//! Endpoints:
//! - `POST /mcp`    — JSON-RPC 2.0 Streamable HTTP endpoint (`application/json`)
//! - `GET  /health` — unauthenticated health probe (`200 OK`)
//!
//! Security:
//! - Binds to `127.0.0.1` by default (override with `--host 0.0.0.0` in containers).
//! - Refuses non-loopback binds without `--api-key` / `MCP_API_KEY` unless
//!   `--allow-unauthenticated` or `MCP_ALLOW_UNAUTHENTICATED=1` is set.
//! - Rejects non-loopback `Origin` headers by default to prevent DNS rebinding
//!   (allow explicit origins via `--allowed-origins` / `MCP_ALLOWED_ORIGINS`).
//! - Optional bearer / `X-API-Key` auth via `--api-key` or `MCP_API_KEY`.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::api::Client;
use crate::mcp;

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub struct HttpOptions {
    pub api_key: Option<String>,
    pub allow_unauthenticated: bool,
    pub allowed_origins: Vec<String>,
}

pub fn env_flag_truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

pub fn parse_allowed_origins(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedOrigin {
    scheme: String,
    host: String,
    port: Option<u16>,
}

#[derive(Clone)]
struct HttpState {
    client: Arc<Client>,
    api_key: Arc<Option<String>>,
    allowed_origins: Arc<Vec<ParsedOrigin>>,
}

fn content_type_is_json(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

fn parse_host_port(authority: &str) -> Option<(String, Option<u16>)> {
    if authority.is_empty()
        || authority.bytes().any(|b| {
            b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(b, b'@' | b'/' | b'?' | b'#' | b'\\')
        })
    {
        return None;
    }
    let (host, port_str) = if let Some(rest) = authority.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        let ip: IpAddr = addr.parse().ok()?;
        if !matches!(ip, IpAddr::V6(_)) {
            return None;
        }
        let port = if after.is_empty() {
            None
        } else {
            Some(after.strip_prefix(':')?)
        };
        (ip.to_string(), port)
    } else {
        let mut parts = authority.split(':');
        let raw_host = parts.next()?;
        let port = parts.next();
        if parts.next().is_some()
            || raw_host.is_empty()
            || !raw_host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        {
            return None;
        }
        (raw_host.to_ascii_lowercase(), port)
    };
    let port = match port_str {
        None => None,
        Some(raw) => {
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let parsed = raw.parse::<u16>().ok()?;
            if parsed == 0 {
                return None;
            }
            Some(parsed)
        }
    };
    Some((host, port))
}

pub(crate) fn parse_origin(origin: &str) -> Option<ParsedOrigin> {
    if origin.is_empty()
        || origin
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return None;
    }
    let (scheme, authority) = origin.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let (host, port) = parse_host_port(authority)?;
    Some(ParsedOrigin { scheme, host, port })
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// MCP Streamable HTTP DNS-rebinding protection: allow requests with no `Origin`
/// header, `Origin` pointing strictly to loopback, or matching explicit allowed origins.
#[cfg_attr(not(test), allow(dead_code))]
pub fn valid_origin(headers: &HeaderMap) -> bool {
    valid_origin_with_allowed(headers, &[])
}

pub(crate) fn valid_origin_with_allowed(
    headers: &HeaderMap,
    extra_allowed: &[ParsedOrigin],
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
    is_loopback_host(&parsed.host) || extra_allowed.contains(&parsed)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn authorized(headers: &HeaderMap, expected_key: &str) -> bool {
    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok())
        && let Some((scheme, token)) = auth.split_once(' ')
        && scheme.eq_ignore_ascii_case("bearer")
        && constant_time_eq(token.trim().as_bytes(), expected_key.as_bytes())
    {
        return true;
    }
    if let Some(key) = headers.get("x-api-key").and_then(|v| v.to_str().ok())
        && constant_time_eq(key.trim().as_bytes(), expected_key.as_bytes())
    {
        return true;
    }
    false
}

async fn method_not_allowed_mcp() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, [("allow", "POST")]).into_response()
}

async fn mcp_post(State(state): State<HttpState>, headers: HeaderMap, body: Bytes) -> Response {
    if !content_type_is_json(&headers) {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    if let Some(version_header) = headers.get("mcp-protocol-version") {
        let Ok(version) = version_header.to_str() else {
            return (
                StatusCode::BAD_REQUEST,
                "invalid MCP-Protocol-Version header",
            )
                .into_response();
        };
        if !mcp::SUPPORTED_VERSIONS.contains(&version.trim()) {
            return (
                StatusCode::BAD_REQUEST,
                format!("unsupported MCP protocol version: {version}"),
            )
                .into_response();
        }
    }
    let request = match serde_json::from_slice::<Value>(&body) {
        Ok(req) => req,
        Err(err) => return (StatusCode::OK, Json(mcp::parse_error(err))).into_response(),
    };
    if request.is_array() {
        return (
            StatusCode::OK,
            Json(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {
                    "code": -32600,
                    "message": "invalid request: JSON-RPC batches are not supported"
                }
            })),
        )
            .into_response();
    }
    match mcp::dispatch(&state.client, &request).await {
        Some(response) => (StatusCode::OK, Json(response)).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn health() -> Response {
    Json(serde_json::json!({
        "status": "ok",
        "service": "hongkong-chinabus",
        "version": env!("CARGO_PKG_VERSION"),
    }))
    .into_response()
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn router_with_options(
    client: Arc<Client>,
    api_key: Option<String>,
    _allow_any_origin: bool,
) -> Router {
    router_with_allowed_origins(client, api_key, Vec::new())
}

pub(crate) fn router_with_allowed_origins(
    client: Arc<Client>,
    api_key: Option<String>,
    allowed_origins: Vec<ParsedOrigin>,
) -> Router {
    let state = HttpState {
        client,
        api_key: Arc::new(api_key),
        allowed_origins: Arc::new(allowed_origins),
    };

    let mcp_routes = Router::new()
        .route("/mcp", post(mcp_post).fallback(method_not_allowed_mcp))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            |State(state): State<HttpState>, req: Request, next: Next| async move {
                if !valid_origin_with_allowed(req.headers(), &state.allowed_origins) {
                    let mut resp = StatusCode::FORBIDDEN.into_response();
                    resp.headers_mut()
                        .insert("cache-control", HeaderValue::from_static("no-store"));
                    return resp;
                }
                if let Some(expected) = state.api_key.as_deref()
                    && !authorized(req.headers(), expected)
                {
                    let mut resp = StatusCode::UNAUTHORIZED.into_response();
                    resp.headers_mut()
                        .insert("cache-control", HeaderValue::from_static("no-store"));
                    return resp;
                }
                let mut resp = next.run(req).await;
                resp.headers_mut()
                    .insert("cache-control", HeaderValue::from_static("no-store"));
                resp
            },
        ))
        .with_state(state);

    Router::new()
        .route("/health", get(health))
        .merge(mcp_routes)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                let _ = signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

#[allow(dead_code)]
pub async fn serve(client: Client, host: &str, port: u16, api_key: Option<String>) -> Result<()> {
    serve_with_options(
        client,
        host,
        port,
        HttpOptions {
            api_key,
            ..HttpOptions::default()
        },
    )
    .await
}

pub async fn serve_with_options(
    client: Client,
    host: &str,
    port: u16,
    options: HttpOptions,
) -> Result<()> {
    let addr: IpAddr = host
        .parse()
        .with_context(|| format!("invalid bind host IP address: {host}"))?;
    if !addr.is_loopback() && options.api_key.is_none() && !options.allow_unauthenticated {
        bail!(
            "refusing to expose the MCP server on {addr} without --api-key (or MCP_API_KEY); pass --allow-unauthenticated or set MCP_ALLOW_UNAUTHENTICATED=1 to override"
        );
    }
    let allowed_origins: Vec<ParsedOrigin> = options
        .allowed_origins
        .iter()
        .filter_map(|raw| parse_origin(raw))
        .collect();
    let bind = SocketAddr::from((addr, port));
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("cannot bind HTTP listener on {bind}"))?;
    let local = listener.local_addr()?;
    eprintln!("hongkong-chinabus MCP HTTP server listening on http://{local} (/mcp, /health)");
    axum::serve(
        listener,
        router_with_allowed_origins(Arc::new(client), options.api_key, allowed_origins),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("HTTP server failed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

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
        assert!(valid_origin(&headers_with_origin("https://LOCALHOST:8921")));
        assert!(valid_origin(&headers_with_origin("http://127.0.0.1")));
        assert!(valid_origin(&headers_with_origin("http://127.0.0.1:8080")));
        assert!(valid_origin(&headers_with_origin("http://[::1]")));
        assert!(valid_origin(&headers_with_origin("http://[::1]:8080")));
    }

    #[test]
    fn origin_validation_rejects_evil_origins() {
        assert!(!valid_origin(&headers_with_origin("http://evil.com")));
        assert!(!valid_origin(&headers_with_origin(
            "http://localhost.evil.com"
        )));
        assert!(!valid_origin(&headers_with_origin(
            "http://127.0.0.1.evil.com"
        )));
        assert!(!valid_origin(&headers_with_origin("http://evillocalhost")));
        assert!(!valid_origin(&headers_with_origin(
            "http://localhost:80/path"
        )));
        assert!(!valid_origin(&headers_with_origin("null")));
        assert!(!valid_origin(&headers_with_origin("file://localhost")));
    }

    #[test]
    fn content_type_is_case_insensitive_and_trimmed() {
        for raw in [
            "application/json",
            "APPLICATION/JSON",
            "Application/Json ; charset=utf-8",
        ] {
            let mut h = HeaderMap::new();
            h.insert("content-type", HeaderValue::from_str(raw).unwrap());
            assert!(content_type_is_json(&h), "expected valid for {raw}");
        }
        let mut h = HeaderMap::new();
        h.insert("content-type", HeaderValue::from_static("text/plain"));
        assert!(!content_type_is_json(&h));
    }

    async fn spawn_test_server(api_key: Option<String>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = Arc::new(Client::new().unwrap());
        let app = router_with_options(client, api_key, false);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    #[tokio::test]
    async fn health_and_mcp_endpoints_work_without_auth() {
        let addr = spawn_test_server(None).await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        let health_resp = http
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(health_resp.status(), StatusCode::OK);
        let health_json: Value = health_resp.json().await.unwrap();
        assert_eq!(health_json["status"], "ok");
        assert_eq!(health_json["service"], "hongkong-chinabus");

        let init_resp = http
            .post(format!("http://{addr}/mcp"))
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2024-11-05"}
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(init_resp.status(), StatusCode::OK);
        let init_json: Value = init_resp.json().await.unwrap();
        assert_eq!(init_json["id"], 1);
        assert_eq!(
            init_json["result"]["serverInfo"]["name"],
            "hongkong-chinabus"
        );

        let notif_resp = http
            .post(format!("http://{addr}/mcp"))
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(notif_resp.status(), StatusCode::ACCEPTED);

        let list_resp = http
            .post(format!("http://{addr}/mcp"))
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_json: Value = list_resp.json().await.unwrap();
        let tools = list_json["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 4);

        let get_mcp = http.get(format!("http://{addr}/mcp")).send().await.unwrap();
        assert_eq!(get_mcp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn api_key_auth_protects_mcp_but_leaves_health_open() {
        let addr = spawn_test_server(Some("s3cr3t-token".into())).await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        let health_resp = http
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(health_resp.status(), StatusCode::OK);

        let unauth = http
            .post(format!("http://{addr}/mcp"))
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let with_bearer = http
            .post(format!("http://{addr}/mcp"))
            .header("Authorization", "Bearer s3cr3t-token")
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(with_bearer.status(), StatusCode::OK);

        let with_header = http
            .post(format!("http://{addr}/mcp"))
            .header("X-API-Key", "s3cr3t-token")
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(with_header.status(), StatusCode::OK);

        let mixed_case_bearer = http
            .post(format!("http://{addr}/mcp"))
            .header("Authorization", "BEARER s3cr3t-token")
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(mixed_case_bearer.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn http_validates_protocol_version_batch_and_explicit_origins() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = Arc::new(Client::new().unwrap());
        let allowed = vec![parse_origin("https://app.example.com:8443").unwrap()];
        let app = router_with_allowed_origins(client, None, allowed);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        let bad_ver = http
            .post(format!("http://{addr}/mcp"))
            .header("mcp-protocol-version", "1999-01-01")
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_ver.status(), StatusCode::BAD_REQUEST);

        let batch = http
            .post(format!("http://{addr}/mcp"))
            .json(&serde_json::json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]))
            .send()
            .await
            .unwrap();
        assert_eq!(batch.status(), StatusCode::OK);
        let batch_json: Value = batch.json().await.unwrap();
        assert_eq!(batch_json["error"]["code"], -32600);

        let allowed_origin = http
            .post(format!("http://{addr}/mcp"))
            .header("origin", "https://app.example.com:8443")
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(allowed_origin.status(), StatusCode::OK);

        let foreign_origin = http
            .post(format!("http://{addr}/mcp"))
            .header("origin", "https://evil.example.com")
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(foreign_origin.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn non_loopback_bind_refuses_without_auth() {
        let client = Client::new().unwrap();
        let err = serve_with_options(client, "0.0.0.0", 0, HttpOptions::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("refusing to expose"));
    }
}
