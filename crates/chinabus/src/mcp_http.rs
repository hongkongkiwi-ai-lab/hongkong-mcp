//! Streamable HTTP MCP transport (`/mcp` + `/health`).
//!
//! Endpoints:
//! - `POST /mcp`    — JSON-RPC 2.0 Streamable HTTP endpoint (`application/json`)
//! - `GET  /health` — unauthenticated health probe (`200 OK`)
//!
//! Security:
//! - Binds to `127.0.0.1` by default (override with `--host 0.0.0.0` in containers).
//! - Rejects non-loopback `Origin` headers by default to prevent DNS rebinding
//!   (set `MCP_ALLOW_ANY_ORIGIN=1` when behind a reverse proxy).
//! - Optional bearer / `X-API-Key` auth via `--api-key` or `MCP_API_KEY`.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::Value;

use crate::api::Client;
use crate::mcp;

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone)]
struct HttpState {
    client: Arc<Client>,
    api_key: Arc<Option<String>>,
    allow_any_origin: bool,
}

fn content_type_is_json(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

/// MCP Streamable HTTP DNS-rebinding protection: allow requests with no `Origin`
/// header, or `Origin` pointing strictly to `localhost`, `127.0.0.1`, or `[::1]`
/// over `http://` or `https://`.
pub fn valid_origin(headers: &HeaderMap) -> bool {
    let Some(raw) = headers.get("origin") else {
        return true;
    };
    let Ok(origin) = raw.to_str() else {
        return false;
    };
    let origin = origin.trim();
    let rest = if let Some(r) = origin.strip_prefix("http://") {
        r
    } else if let Some(r) = origin.strip_prefix("https://") {
        r
    } else if origin.len() >= 7 && origin[..7].eq_ignore_ascii_case("http://") {
        &origin[7..]
    } else if origin.len() >= 8 && origin[..8].eq_ignore_ascii_case("https://") {
        &origin[8..]
    } else {
        return false;
    };
    if rest.is_empty() || rest.contains('/') || rest.contains('?') || rest.contains('#') {
        return false;
    }
    if rest.contains('@') {
        return false;
    }
    if let Some(after_v6) = rest.strip_prefix("[::1]") {
        if after_v6.is_empty() {
            return true;
        }
        return after_v6
            .strip_prefix(':')
            .is_some_and(|port| !port.is_empty() && port.parse::<u16>().is_ok());
    }
    let (host, port) = match rest.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (rest, None),
    };
    let host_ok = host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1";
    let port_ok = match port {
        None => true,
        Some(p) => !p.is_empty() && p.parse::<u16>().is_ok(),
    };
    host_ok && port_ok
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
        && let Some(token) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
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
    let request = match serde_json::from_slice::<Value>(&body) {
        Ok(req) => req,
        Err(err) => return (StatusCode::OK, Json(mcp::parse_error(err))).into_response(),
    };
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

pub fn router_with_options(
    client: Arc<Client>,
    api_key: Option<String>,
    allow_any_origin: bool,
) -> Router {
    let state = HttpState {
        client,
        api_key: Arc::new(api_key),
        allow_any_origin,
    };

    let mcp_routes = Router::new()
        .route("/mcp", post(mcp_post).fallback(method_not_allowed_mcp))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            |State(state): State<HttpState>, req: Request, next: Next| async move {
                if !state.allow_any_origin && !valid_origin(req.headers()) {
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

pub async fn serve(client: Client, host: &str, port: u16, api_key: Option<String>) -> Result<()> {
    let addr: IpAddr = host
        .parse()
        .with_context(|| format!("invalid bind host IP address: {host}"))?;
    let allow_any_origin = std::env::var("MCP_ALLOW_ANY_ORIGIN")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    let bind = SocketAddr::from((addr, port));
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("cannot bind HTTP listener on {bind}"))?;
    eprintln!("hongkong-chinabus MCP HTTP server listening on http://{bind} (/mcp, /health)");
    axum::serve(
        listener,
        router_with_options(Arc::new(client), api_key, allow_any_origin),
    )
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
    }
}
