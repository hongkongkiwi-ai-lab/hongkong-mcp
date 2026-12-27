//! MCP Streamable HTTP transport (`/mcp` + `/health`).

use std::net::IpAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};

use hongkong_ferry_skill::api::Client;
use hongkong_ferry_skill::mcp;

const MAX_BODY: usize = 1024 * 1024;

#[derive(Clone)]
struct HttpState {
    client: Arc<Client>,
    api_key: Option<Arc<String>>,
    allow_any_origin: bool,
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

/// MCP Streamable HTTP DNS-rebinding protection:
/// allow requests with no `Origin` header, or `Origin` pointing strictly to
/// `localhost`, `127.0.0.1`, or `[::1]` over `http://` or `https://`.
pub fn valid_origin(headers: &HeaderMap) -> bool {
    let Some(raw) = headers.get("origin") else {
        return true;
    };
    let Ok(origin) = raw.to_str() else {
        return false;
    };
    let origin = origin.trim();
    let rest = if origin.len() >= 7 && origin[..7].eq_ignore_ascii_case("http://") {
        &origin[7..]
    } else if origin.len() >= 8 && origin[..8].eq_ignore_ascii_case("https://") {
        &origin[8..]
    } else {
        return false;
    };
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
    {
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
    for (&x, &y) in a.iter().zip(b.iter()) {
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
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [("allow", HeaderValue::from_static("POST"))],
    )
        .into_response()
}

async fn handle_mcp(State(state): State<HttpState>, headers: HeaderMap, body: Bytes) -> Response {
    if !is_json_content_type(&headers) {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let response = match serde_json::from_slice::<Value>(&body) {
        Ok(request) => mcp::dispatch(&state.client, &request).await,
        Err(error) => Some(mcp::error_response(
            None,
            -32700,
            &format!("parse error: {error}"),
        )),
    };
    match response {
        Some(response) => axum::Json(response).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn health() -> Response {
    axum::Json(json!({
        "status": "ok",
        "service": "hongkong-ferry-skill",
        "version": env!("CARGO_PKG_VERSION"),
    }))
    .into_response()
}

pub fn router(client: Arc<Client>, api_key: Option<String>, allow_any_origin: bool) -> Router {
    let state = HttpState {
        client,
        api_key: api_key.map(Arc::new),
        allow_any_origin,
    };

    let protected = Router::new()
        .route("/mcp", post(handle_mcp).fallback(method_not_allowed_mcp))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            |State(state): State<HttpState>, request: Request, next: Next| async move {
                if !state.allow_any_origin && !valid_origin(request.headers()) {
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

pub async fn serve(client: Client, host: &str, port: u16, api_key: Option<String>) -> Result<()> {
    let addr: IpAddr = host
        .parse()
        .with_context(|| format!("invalid bind host IP address '{host}'"))?;
    let allow_any_origin = !addr.is_loopback()
        || std::env::var("HKFERRY_ALLOW_ANY_ORIGIN")
            .ok()
            .is_some_and(|v| {
                matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            });
    let listener = tokio::net::TcpListener::bind((addr, port))
        .await
        .with_context(|| format!("failed to bind {addr}:{port}"))?;
    let bound = listener.local_addr()?;
    eprintln!("hkferry MCP Streamable HTTP server listening on http://{bound}/mcp");
    axum::serve(
        listener,
        router(Arc::new(client), api_key, allow_any_origin),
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
        assert!(valid_origin(&headers_with_origin("https://LOCALHOST:8080")));
        assert!(valid_origin(&headers_with_origin("http://127.0.0.1")));
        assert!(valid_origin(&headers_with_origin("http://127.0.0.1:8080")));
        assert!(valid_origin(&headers_with_origin("http://[::1]")));
        assert!(valid_origin(&headers_with_origin("http://[::1]:8080")));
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
        assert!(!valid_origin(&headers_with_origin("null")));
        assert!(!valid_origin(&headers_with_origin("file://localhost")));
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
            assert!(is_json_content_type(&h), "expected valid for {raw}");
        }
        let mut h = HeaderMap::new();
        h.insert("content-type", HeaderValue::from_static("text/plain"));
        assert!(!is_json_content_type(&h));
    }

    async fn spawn_test_server(api_key: Option<String>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = Arc::new(Client::new().unwrap());
        let app = router(client, api_key, false);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn health_and_mcp_streamable_http_work() {
        let base = spawn_test_server(None).await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        let health_resp = http.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(health_resp.status(), StatusCode::OK);
        let health_json: Value = health_resp.json().await.unwrap();
        assert_eq!(health_json["status"], "ok");

        let init_resp = http
            .post(format!("{base}/mcp"))
            .header("content-type", "application/json")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-06-18" }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(init_resp.status(), StatusCode::OK);
        let init_json: Value = init_resp.json().await.unwrap();
        assert_eq!(init_json["id"], 1);
        assert_eq!(
            init_json["result"]["serverInfo"]["name"],
            "hongkong-ferry-skill"
        );

        let notif_resp = http
            .post(format!("{base}/mcp"))
            .header("content-type", "application/json")
            .json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(notif_resp.status(), StatusCode::ACCEPTED);

        let get_mcp = http.get(format!("{base}/mcp")).send().await.unwrap();
        assert_eq!(get_mcp.status(), StatusCode::METHOD_NOT_ALLOWED);

        let bad_origin = http
            .post(format!("{base}/mcp"))
            .header("content-type", "application/json")
            .header("origin", "https://evil.example")
            .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn api_key_protects_mcp_but_leaves_health_open() {
        let base = spawn_test_server(Some("secret-token".to_string())).await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        let health_resp = http.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(health_resp.status(), StatusCode::OK);

        let unauth = http
            .post(format!("{base}/mcp"))
            .header("content-type", "application/json")
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let bearer_ok = http
            .post(format!("{base}/mcp"))
            .header("content-type", "application/json")
            .header("authorization", "Bearer secret-token")
            .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }))
            .send()
            .await
            .unwrap();
        assert_eq!(bearer_ok.status(), StatusCode::OK);

        let header_ok = http
            .post(format!("{base}/mcp"))
            .header("content-type", "application/json")
            .header("x-api-key", "secret-token")
            .json(&json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }))
            .send()
            .await
            .unwrap();
        assert_eq!(header_ok.status(), StatusCode::OK);
    }
}
