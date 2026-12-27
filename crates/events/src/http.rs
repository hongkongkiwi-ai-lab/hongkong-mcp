//! Streamable HTTP MCP transport (`/mcp` + `/health`).
//!
//! Designed for local HTTP MCP clients, Docker, and Apple Container.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::api::Client;
use crate::mcp;

const MAX_BODY: usize = 1024 * 1024;

#[derive(Clone)]
struct HttpState {
    client: Arc<Client>,
    api_key: Option<Arc<str>>,
    allow_any_origin: bool,
}

fn content_type_is_json(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

/// MCP Streamable HTTP DNS-rebinding protection: allow requests with no `Origin`
/// header, or `Origin` pointing strictly to `localhost`, `127.0.0.1`, or `[::1]`
/// over `http` or `https`.
fn valid_origin(headers: &HeaderMap) -> bool {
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
    if let Some(after_v6) = rest.strip_prefix("[::1]") {
        return after_v6.is_empty()
            || after_v6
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
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn authorized(headers: &HeaderMap, expected_key: &str) -> bool {
    if let Some(auth) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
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
    (StatusCode::METHOD_NOT_ALLOWED, [("Allow", "POST")]).into_response()
}

async fn handle_mcp(State(state): State<HttpState>, headers: HeaderMap, body: Bytes) -> Response {
    if !content_type_is_json(&headers) {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let request: Value = match serde_json::from_slice(&body) {
        Ok(val) => val,
        Err(err) => {
            return (
                StatusCode::OK,
                Json(mcp::error_response(
                    None,
                    -32700,
                    &format!("parse error: {err}"),
                )),
            )
                .into_response();
        }
    };
    match mcp::dispatch(&state.client, &request).await {
        Some(response) => (StatusCode::OK, Json(response)).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn health() -> impl IntoResponse {
    Json(json!({
        "status": "ok",
        "service": "hongkong-events-skill",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

pub fn router(client: Arc<Client>, api_key: Option<String>, allow_any_origin: bool) -> Router {
    let state = HttpState {
        client,
        api_key: api_key.filter(|k| !k.trim().is_empty()).map(Arc::from),
        allow_any_origin,
    };

    let protected = Router::new()
        .route("/mcp", post(handle_mcp).fallback(method_not_allowed_mcp))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            |State(state): State<HttpState>,
             req: axum::extract::Request,
             next: middleware::Next| async move {
                if !state.allow_any_origin && !valid_origin(req.headers()) {
                    let mut resp = StatusCode::FORBIDDEN.into_response();
                    resp.headers_mut().insert(
                        axum::http::header::CACHE_CONTROL,
                        HeaderValue::from_static("no-store"),
                    );
                    return resp;
                }
                if let Some(expected) = state.api_key.as_deref()
                    && !authorized(req.headers(), expected)
                {
                    let mut resp = StatusCode::UNAUTHORIZED.into_response();
                    resp.headers_mut().insert(
                        axum::http::header::CACHE_CONTROL,
                        HeaderValue::from_static("no-store"),
                    );
                    return resp;
                }
                let mut resp = next.run(req).await;
                resp.headers_mut().insert(
                    axum::http::header::CACHE_CONTROL,
                    HeaderValue::from_static("no-store"),
                );
                resp
            },
        ))
        .with_state(state);

    Router::new().route("/health", get(health)).merge(protected)
}

fn env_truthy(keys: &[&str]) -> bool {
    keys.iter().any(|key| {
        std::env::var(key)
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    })
}

pub async fn serve(
    client: Arc<Client>,
    host: &str,
    port: u16,
    api_key: Option<String>,
) -> Result<()> {
    let ip: std::net::IpAddr = host
        .parse()
        .with_context(|| format!("invalid listen host: {host}"))?;
    let addr = SocketAddr::new(ip, port);
    let allow_any_origin = env_truthy(&["HKEVENTS_ALLOW_ANY_ORIGIN", "MCP_ALLOW_ANY_ORIGIN"]);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot bind HTTP listener on {addr}"))?;
    eprintln!("hkevents MCP Streamable HTTP server listening on http://{addr}/mcp");
    axum::serve(listener, router(client, api_key, allow_any_origin))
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
        assert!(valid_origin(&headers_with_origin("https://LOCALHOST:8921")));
        assert!(valid_origin(&headers_with_origin("http://127.0.0.1")));
        assert!(valid_origin(&headers_with_origin("http://127.0.0.1:8787")));
        assert!(valid_origin(&headers_with_origin("http://[::1]:8787")));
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
        assert!(!valid_origin(&headers_with_origin("null")));
    }

    #[tokio::test]
    async fn http_health_and_mcp_endpoints_work() {
        let client = Arc::new(Client::new().unwrap());
        let app = router(client, Some("secret-token".into()), false);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{addr}");

        // Health is unauthenticated
        let resp = http.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
        assert_eq!(body["status"], "ok");
        assert_eq!(body["service"], "hongkong-events-skill");

        // Missing API key -> 401
        let resp = http
            .post(format!("{base}/mcp"))
            .header("Content-Type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Evil Origin -> 403
        let resp = http
            .post(format!("{base}/mcp"))
            .header("Origin", "https://evil.example")
            .header("Authorization", "Bearer secret-token")
            .header("Content-Type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Bearer auth + initialize
        let init_payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}
        });
        let resp = http
            .post(format!("{base}/mcp"))
            .header("Authorization", "Bearer secret-token")
            .header("Content-Type", "application/json")
            .body(init_payload.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let init: Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
        assert_eq!(
            init["result"]["serverInfo"]["name"],
            "hongkong-events-skill"
        );

        // X-API-Key + tools/list
        let resp = http
            .post(format!("{base}/mcp"))
            .header("X-API-Key", "secret-token")
            .header("Content-Type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let tools: Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
        let list = tools["result"]["tools"].as_array().unwrap();
        assert!(list.iter().any(|t| t["name"] == "list_hk_events"));

        // Notification -> 202 Accepted
        let resp = http
            .post(format!("{base}/mcp"))
            .header("Authorization", "Bearer secret-token")
            .header("Content-Type", "application/json")
            .body(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        // GET /mcp -> 405 Method Not Allowed
        let resp = http
            .get(format!("{base}/mcp"))
            .header("Authorization", "Bearer secret-token")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }
}
