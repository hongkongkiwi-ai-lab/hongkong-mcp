//! Streamable HTTP MCP transport (`/mcp` + `/health`).
//!
//! Designed for local HTTP MCP clients, Docker, and Apple Container.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedOrigin {
    scheme: String,
    host: String,
    port: Option<u16>,
    is_loopback: bool,
}

#[derive(Clone)]
struct HttpState {
    client: Arc<Client>,
    api_key: Option<Arc<str>>,
    allowed_origins: Arc<Vec<ParsedOrigin>>,
    allow_any_origin: bool,
}

fn content_type_is_json(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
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
        "http".to_string()
    } else if scheme_raw.eq_ignore_ascii_case("https") {
        "https".to_string()
    } else {
        return None;
    };
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
    {
        return None;
    }
    let (host, port_str, is_loopback) = if let Some(after_open) = rest.strip_prefix('[') {
        let close = after_open.find(']')?;
        let addr_str = &after_open[..close];
        let ip: Ipv6Addr = addr_str.parse().ok()?;
        let trailing = &after_open[close + 1..];
        let port_str = if trailing.is_empty() {
            None
        } else {
            Some(trailing.strip_prefix(':')?)
        };
        (format!("[{ip}]"), port_str, ip.is_loopback())
    } else {
        let (host_part, port_str) = match rest.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (rest, None),
        };
        if host_part.is_empty()
            || host_part.starts_with('.')
            || host_part.ends_with('.')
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
        let origin = parse_origin(trimmed).with_context(|| {
            format!("invalid allowed origin '{trimmed}': expected scheme://host[:port]")
        })?;
        parsed.push(origin);
    }
    Ok(parsed)
}

/// MCP Streamable HTTP DNS-rebinding protection: allow requests with no `Origin`
/// header, `Origin` pointing strictly to loopback (`localhost`, `127.0.0.0/8`,
/// `[::1]`), or an explicitly configured allowed origin.
fn valid_origin_with_allowlist(headers: &HeaderMap, allowed_origins: &[ParsedOrigin]) -> bool {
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

#[cfg(test)]
fn valid_origin(headers: &HeaderMap) -> bool {
    valid_origin_with_allowlist(headers, &[])
}

fn valid_protocol_version(headers: &HeaderMap) -> bool {
    let Some(raw) = headers.get("mcp-protocol-version") else {
        return true;
    };
    let Ok(value) = raw.to_str() else {
        return false;
    };
    mcp::SUPPORTED_VERSIONS.contains(&value.trim())
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    unbracketed
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

pub(crate) fn validate_bind_auth(
    host: &str,
    api_key: Option<&str>,
    allow_unauthenticated: bool,
) -> Result<()> {
    let has_key = api_key.is_some_and(|k| !k.trim().is_empty());
    if !is_loopback_host(host) && !has_key && !allow_unauthenticated {
        bail!(
            "refusing to bind MCP HTTP server to non-loopback host '{host}' without an API key; pass --api-key / HKEVENTS_API_KEY / MCP_API_KEY, or explicitly opt in with --allow-unauthenticated / MCP_ALLOW_UNAUTHENTICATED=1"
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
    if let Some(auth) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = auth.trim();
        if let Some((scheme, token)) = trimmed.split_once(|c: char| c.is_ascii_whitespace()) {
            let token = token.trim();
            if scheme.eq_ignore_ascii_case("bearer")
                && !token.is_empty()
                && constant_time_eq(token.as_bytes(), expected_key.as_bytes())
            {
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
    (StatusCode::METHOD_NOT_ALLOWED, [("Allow", "POST")]).into_response()
}

async fn handle_mcp(State(state): State<HttpState>, headers: HeaderMap, body: Bytes) -> Response {
    if !valid_protocol_version(&headers) {
        return (
            StatusCode::BAD_REQUEST,
            Json(mcp::error_response(
                None,
                -32600,
                "unsupported MCP-Protocol-Version header",
            )),
        )
            .into_response();
    }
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
    router_with_origins(client, api_key, Vec::new(), allow_any_origin)
}

pub(crate) fn router_with_origins(
    client: Arc<Client>,
    api_key: Option<String>,
    allowed_origins: Vec<ParsedOrigin>,
    allow_any_origin: bool,
) -> Router {
    let state = HttpState {
        client,
        api_key: api_key
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .map(Arc::from),
        allowed_origins: Arc::new(allowed_origins),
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
                if !state.allow_any_origin
                    && !valid_origin_with_allowlist(req.headers(), &state.allowed_origins)
                {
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
                        axum::http::header::WWW_AUTHENTICATE,
                        HeaderValue::from_static("Bearer"),
                    );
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

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            eprintln!("failed to install Ctrl+C handler: {err}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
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
        () = ctrl_c => {},
        () = terminate => {},
    }
}

pub async fn serve(
    client: Arc<Client>,
    host: &str,
    port: u16,
    api_key: Option<String>,
    allow_unauthenticated: bool,
    allowed_origins: &[String],
) -> Result<()> {
    validate_bind_auth(host, api_key.as_deref(), allow_unauthenticated)?;
    let parsed_origins = parse_allowed_origins(allowed_origins)?;
    let ip: IpAddr = host
        .parse()
        .with_context(|| format!("invalid listen host: {host}"))?;
    let addr = SocketAddr::new(ip, port);
    let allow_any_origin = env_truthy(&["HKEVENTS_ALLOW_ANY_ORIGIN", "MCP_ALLOW_ANY_ORIGIN"]);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot bind HTTP listener on {addr}"))?;
    eprintln!("hkevents MCP Streamable HTTP server listening on http://{addr}/mcp");
    axum::serve(
        listener,
        router_with_origins(client, api_key, parsed_origins, allow_any_origin),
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
        assert!(!valid_origin(&headers_with_origin("http://localhost?q=1")));
        assert!(parse_origin("http://localhost\r\nX-Injected: 1").is_none());
        assert!(!valid_origin(&headers_with_origin("null")));
    }

    #[test]
    fn origin_allowlist_permits_configured_origins() {
        let allowlist = parse_allowed_origins(&["https://app.example.com:8443".into()]).unwrap();
        assert!(valid_origin_with_allowlist(
            &headers_with_origin("https://app.example.com:8443"),
            &allowlist
        ));
        assert!(!valid_origin_with_allowlist(
            &headers_with_origin("https://other.example.com"),
            &allowlist
        ));
        assert!(parse_allowed_origins(&["https://bad.example/path".into()]).is_err());
    }

    #[test]
    fn bind_auth_guard_enforces_non_loopback_auth() {
        assert!(validate_bind_auth("127.0.0.1", None, false).is_ok());
        assert!(validate_bind_auth("localhost", None, false).is_ok());
        assert!(validate_bind_auth("::1", None, false).is_ok());
        assert!(validate_bind_auth("0.0.0.0", None, false).is_err());
        assert!(validate_bind_auth("::", None, false).is_err());
        assert!(validate_bind_auth("0.0.0.0", Some("secret"), false).is_ok());
        assert!(validate_bind_auth("0.0.0.0", None, true).is_ok());
    }

    #[test]
    fn bearer_parsing_is_case_insensitive() {
        for value in [
            "Bearer top-secret",
            "bearer top-secret",
            "BEARER  top-secret",
        ] {
            let mut h = HeaderMap::new();
            h.insert("authorization", HeaderValue::from_str(value).unwrap());
            assert!(authorized(&h, "top-secret"), "failed for {value}");
        }
        for bad in ["Basic top-secret", "Bearer", "Bearer wrong"] {
            let mut h = HeaderMap::new();
            h.insert("authorization", HeaderValue::from_str(bad).unwrap());
            assert!(!authorized(&h, "top-secret"), "unexpectedly accepted {bad}");
        }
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

        // Missing API key -> 401 with WWW-Authenticate: Bearer
        let resp = http
            .post(format!("{base}/mcp"))
            .header("Content-Type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok()),
            Some("Bearer")
        );

        // Unsupported MCP-Protocol-Version -> 400
        let resp = http
            .post(format!("{base}/mcp"))
            .header("Authorization", "BEARER secret-token")
            .header("MCP-Protocol-Version", "1999-01-01")
            .header("Content-Type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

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

        // Case-insensitive Bearer + valid MCP-Protocol-Version + initialize
        let init_payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}
        });
        let resp = http
            .post(format!("{base}/mcp"))
            .header("Authorization", "BEARER secret-token")
            .header("MCP-Protocol-Version", "2025-06-18")
            .header("Content-Type", "application/json")
            .body(init_payload.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get("cache-control").unwrap(), "no-store");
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
        assert_eq!(list[0]["annotations"]["readOnlyHint"], true);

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
