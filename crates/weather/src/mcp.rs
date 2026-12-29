//! MCP over stdio and Streamable HTTP for HKO data.
//!
//! Each tool returns the structured JSON from the HKO client, with a
//! pretty-printed copy in `content[0].text`. Tool failures are wrapped as
//! `isError: true` rather than JSON-RPC errors so upstream outages do not break
//! the MCP session.

#[cfg(feature = "native")]
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
#[cfg(feature = "native")]
use std::sync::Arc;

#[cfg(feature = "native")]
use anyhow::{Context, Result, bail};
#[cfg(feature = "native")]
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
#[cfg(feature = "native")]
use hongkong_skill_core::mcp::{self, Tool, ToolAnnotations};
use serde_json::{Value, json};
#[cfg(feature = "native")]
use tokio::net::TcpListener;

#[cfg(feature = "native")]
use crate::api::Client;
use crate::api::{HttpBackend, Lang, WeatherClient};

pub const SERVER_NAME: &str = "hongkong-weather-skill";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
#[cfg(feature = "native")]
const MAX_BODY: usize = 1024 * 1024;

fn lang_from(args: &Value) -> Lang {
    args.get("lang")
        .and_then(Value::as_str)
        .and_then(|value| Lang::parse(value).ok())
        .unwrap_or(Lang::En)
}

fn station(args: &Value) -> Option<String> {
    args.get("station")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

/// Portable MCP tool metadata shared by native servers and Cloudflare Workers.
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

#[cfg(feature = "native")]
fn read_only_open_world() -> ToolAnnotations {
    ToolAnnotations {
        read_only_hint: true,
        destructive_hint: false,
        idempotent_hint: true,
        open_world_hint: true,
    }
}

pub fn tool_specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "hko_current_weather",
            description: "Current HKO temperature, humidity, rainfall, UV index and warning messages, optionally filtered to one place.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "station": {
                        "type": "string",
                        "description": "Place-name substring, e.g. 'Observatory', 'Sha Tin' or 'Central'."
                    },
                    "lang": {
                        "type": "string",
                        "enum": ["en", "tc", "sc"],
                        "description": "Response language. Default en."
                    }
                }
            }),
        },
        ToolSpec {
            name: "hko_forecast",
            description: "HKO nine-day forecast with daily weather, temperatures, humidity and rain probability.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "days": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 9,
                        "description": "Number of days to return. Default all 9."
                    },
                    "lang": {
                        "type": "string",
                        "enum": ["en", "tc", "sc"]
                    }
                }
            }),
        },
        ToolSpec {
            name: "hko_warnings",
            description: "Active Hong Kong weather warnings, with cancelled warnings optional.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "include_cancelled": {
                        "type": "boolean",
                        "description": "Include recently cancelled warnings. Default false."
                    },
                    "lang": {
                        "type": "string",
                        "enum": ["en", "tc", "sc"]
                    }
                }
            }),
        },
        ToolSpec {
            name: "hko_local_forecast",
            description: "HKO local weather forecast: general situation, forecast period, description and outlook.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "lang": {
                        "type": "string",
                        "enum": ["en", "tc", "sc"]
                    }
                }
            }),
        },
        ToolSpec {
            name: "hko_rainfall",
            description: "Rainfall since midnight for every Hong Kong district.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "lang": {
                        "type": "string",
                        "enum": ["en", "tc", "sc"]
                    }
                }
            }),
        },
    ]
}

#[cfg(feature = "native")]
fn tools() -> Vec<Tool> {
    let annotations = read_only_open_world();
    tool_specs()
        .into_iter()
        .map(|spec| {
            Tool::new(spec.name, spec.description, spec.input_schema).with_annotations(annotations)
        })
        .collect()
}

#[cfg(feature = "native")]
pub async fn serve(client: Client) -> anyhow::Result<()> {
    let client = Arc::new(client);
    mcp::serve_stdio(SERVER_NAME, SERVER_VERSION, tools(), move |name, args| {
        let client = Arc::clone(&client);
        async move { call_tool(&client, &name, &args).await }
    })
    .await
}

pub async fn call_tool<B: HttpBackend>(
    client: &WeatherClient<B>,
    name: &str,
    args: &Value,
) -> Result<Value, String> {
    let lang = lang_from(args);
    match name {
        "hko_current_weather" => {
            let report = client.current(lang).await.map_err(err)?;
            let place = station(args);
            Ok(json!({
                "update_time": report.update_time,
                "place_filter": place,
                "temperature": report.temperatures(place.as_deref()),
                "humidity": report.humidity(place.as_deref()),
                "rainfall": report.rainfall(place.as_deref()),
                "uv_index": report.uvindex.data,
                "warnings": report.warning_message,
                "tropical_cyclone": report.tc_message,
                "special_tips": report.special_tips,
                "rainfall_totals": {
                    "midnight_to_noon_mm": report.rainfall_00_12,
                    "last_month_mm": report.rainfall_last_month,
                    "year_to_date_mm": report.rainfall_january_to_last_month,
                }
            }))
        }
        "hko_forecast" => {
            let report = client.forecast(lang).await.map_err(err)?;
            let days = args
                .get("days")
                .and_then(Value::as_u64)
                .map(|value| value as usize)
                .unwrap_or(report.days.len())
                .clamp(1, 9);
            Ok(json!({
                "update_time": report.update_time,
                "general_situation": report.general_situation,
                "tropical_cyclone": report.tc_info,
                "outlook": report.outlook,
                "days": report.days.into_iter().take(days).collect::<Vec<_>>(),
            }))
        }
        "hko_warnings" => {
            let report = client.warnings(lang).await.map_err(err)?;
            let include = args
                .get("include_cancelled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let warnings: Vec<Value> = report
                .details
                .into_iter()
                .filter(|warning| include || !warning.is_cancelled())
                .map(|warning| {
                    json!({
                        "code": warning.code,
                        "name": warning.name(),
                        "cancelled": warning.is_cancelled(),
                        "subtype": warning.subtype,
                        "update_time": warning.update_time,
                        "expiry_time": warning.expiry_time,
                        "contents": warning.contents,
                    })
                })
                .collect();
            Ok(json!({
                "count": warnings.len(),
                "warnings": warnings,
            }))
        }
        "hko_local_forecast" => {
            let report = client.local_forecast(lang).await.map_err(err)?;
            Ok(json!({
                "update_time": report.update_time,
                "general_situation": report.general_situation,
                "forecast_period": report.forecast_period,
                "forecast_desc": report.forecast_desc,
                "outlook": report.outlook,
                "fire_danger_warning": report.fire_danger_warning,
            }))
        }
        "hko_rainfall" => {
            let report = client.current(lang).await.map_err(err)?;
            Ok(json!({
                "update_time": report.update_time,
                "rainfall": report.rainfall.data,
                "midnight_to_noon_mm": report.rainfall_00_12,
                "last_month_mm": report.rainfall_last_month,
                "year_to_date_mm": report.rainfall_january_to_last_month,
            }))
        }
        other => Err(format!("unknown tool: {other}")),
    }
}

fn err(error: anyhow::Error) -> String {
    format!("{error:#}")
}

#[cfg(feature = "native")]
mod http_server {
    use super::*;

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
        tools: Arc<Vec<Tool>>,
        tool_names: Arc<Vec<String>>,
        api_key: Option<Arc<String>>,
        allowed_origins: Arc<Vec<ParsedOrigin>>,
        allow_any_origin: bool,
    }

    fn content_type_is_json(headers: &HeaderMap) -> bool {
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

    /// MCP Streamable HTTP DNS-rebinding protection:
    /// Allow requests with no `Origin` header, `Origin` pointing strictly to
    /// loopback (`localhost`, `127.0.0.0/8`, `[::1]`), or an explicitly configured allowlist.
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

    #[cfg(test)]
    fn valid_origin(headers: &HeaderMap) -> bool {
        valid_origin_with_allowlist(headers, &[])
    }

    pub(crate) fn valid_protocol_version(headers: &HeaderMap) -> bool {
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
        let ip_str = trimmed
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(trimmed);
        ip_str.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    pub(crate) fn validate_bind_auth(
        host: &str,
        api_key: Option<&str>,
        allow_unauthenticated: bool,
    ) -> Result<()> {
        let has_key = api_key.is_some_and(|k| !k.trim().is_empty());
        if !is_loopback_host(host) && !has_key && !allow_unauthenticated {
            bail!(
                "refusing to bind MCP HTTP server to non-loopback host '{host}' without an API key; pass --api-key / HKWEATHER_API_KEY / MCP_API_KEY, or explicitly opt in with --allow-unauthenticated / MCP_ALLOW_UNAUTHENTICATED=1"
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

    fn is_authorized(headers: &HeaderMap, expected_key: &str) -> bool {
        if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
            let trimmed = auth.trim();
            if let Some((scheme, token)) = trimmed.split_once(|c: char| c.is_ascii_whitespace())
                && scheme.eq_ignore_ascii_case("bearer")
            {
                let token = token.trim();
                if !token.is_empty() && constant_time_eq(token.as_bytes(), expected_key.as_bytes())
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

    async fn dispatch_rpc(state: &HttpState, request: Value) -> Option<Value> {
        if request.is_array() {
            return Some(mcp::error(None, -32600, "batch requests are not supported"));
        }
        let id = request.get("id").cloned();
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let response = match method {
            "initialize" => {
                let requested = request
                    .get("params")
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(Value::as_str);
                mcp::success(
                    id,
                    mcp::initialize_result(requested, SERVER_NAME, SERVER_VERSION),
                )
            }
            "ping" => mcp::success(id, json!({})),
            "tools/list" => mcp::success(id, mcp::tools_result(&state.tools)),
            "tools/call" => {
                let params = request.get("params");
                let name = params.and_then(|p| p.get("name")).and_then(Value::as_str);
                let arguments = params
                    .and_then(|p| p.get("arguments"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match name {
                    Some(tool) if state.tool_names.iter().any(|known| known == tool) => {
                        match call_tool(&state.client, tool, &arguments).await {
                            Ok(value) => mcp::success(id, mcp::tool_result(value)),
                            Err(message) => mcp::success(id, mcp::tool_error(&message)),
                        }
                    }
                    Some(tool) => mcp::error(id, -32602, &format!("unknown tool: {tool}")),
                    None => mcp::error(id, -32602, "missing tool name"),
                }
            }
            other if id.is_some() => mcp::error(id, -32601, &format!("method not found: {other}")),
            _ => return None,
        };
        Some(response)
    }

    async fn mcp_post(State(state): State<HttpState>, headers: HeaderMap, body: Bytes) -> Response {
        if !valid_protocol_version(&headers) {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(mcp::error(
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
            Ok(value) => value,
            Err(error) => {
                return axum::Json(mcp::error(None, -32700, &format!("parse error: {error}")))
                    .into_response();
            }
        };
        if request.get("id").is_none() && !request.is_array() {
            let _ = dispatch_rpc(&state, request).await;
            return StatusCode::ACCEPTED.into_response();
        }
        match dispatch_rpc(&state, request).await {
            Some(response) => axum::Json(response).into_response(),
            None => StatusCode::ACCEPTED.into_response(),
        }
    }

    async fn method_not_allowed_mcp() -> Response {
        (
            StatusCode::METHOD_NOT_ALLOWED,
            [("allow", HeaderValue::from_static("POST"))],
        )
            .into_response()
    }

    async fn health() -> Response {
        axum::Json(json!({
            "status": "ok",
            "server": SERVER_NAME,
            "version": SERVER_VERSION
        }))
        .into_response()
    }

    pub fn http_router(
        client: Arc<Client>,
        api_key: Option<String>,
        allow_any_origin: bool,
    ) -> Router {
        http_router_with_origins(client, api_key, Vec::new(), allow_any_origin)
    }

    fn http_router_with_origins(
        client: Arc<Client>,
        api_key: Option<String>,
        allowed_origins: Vec<ParsedOrigin>,
        allow_any_origin: bool,
    ) -> Router {
        let tools = tools();
        let tool_names: Vec<String> = tools.iter().map(|t| t.name.clone()).collect();
        let state = HttpState {
            client,
            tools: Arc::new(tools),
            tool_names: Arc::new(tool_names),
            api_key: api_key
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty())
                .map(Arc::new),
            allowed_origins: Arc::new(allowed_origins),
            allow_any_origin,
        };

        let protected = Router::new()
            .route("/mcp", post(mcp_post).fallback(method_not_allowed_mcp))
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
                        && !is_authorized(request.headers(), expected)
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

    /// Serve Streamable HTTP MCP (`/mcp` + `/health`).
    pub async fn serve_http(
        client: Client,
        host: &str,
        port: u16,
        api_key: Option<String>,
        allow_unauthenticated: bool,
        allowed_origins: &[String],
    ) -> anyhow::Result<()> {
        validate_bind_auth(host, api_key.as_deref(), allow_unauthenticated)?;
        let parsed_origins = parse_allowed_origins(allowed_origins)?;
        let allow_any_origin =
            env_truthy("HKWEATHER_ALLOW_ANY_ORIGIN") || env_truthy("MCP_ALLOW_ANY_ORIGIN");
        let listener = TcpListener::bind((host, port))
            .await
            .with_context(|| format!("cannot bind HTTP listener on {host}:{port}"))?;
        eprintln!("Listening on http://{host}:{port} (/mcp, /health)");
        axum::serve(
            listener,
            http_router_with_origins(Arc::new(client), api_key, parsed_origins, allow_any_origin),
        )
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("HTTP server failed")
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::time::Duration;

        fn headers_with_origin(origin: &str) -> HeaderMap {
            let mut h = HeaderMap::new();
            h.insert("origin", HeaderValue::from_str(origin).unwrap());
            h
        }

        async fn spawn_test_server(
            api_key: Option<String>,
            allowed_origins: Vec<ParsedOrigin>,
            allow_any_origin: bool,
        ) -> String {
            let client = Arc::new(Client::new(Duration::from_secs(60)).unwrap());
            let app = http_router_with_origins(client, api_key, allowed_origins, allow_any_origin);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            format!("http://{addr}")
        }

        #[test]
        fn origin_validation_allows_absent_and_loopback_only() {
            assert!(valid_origin(&HeaderMap::new()));
            assert!(valid_origin(&headers_with_origin("http://localhost")));
            assert!(valid_origin(&headers_with_origin("http://localhost:8921")));
            assert!(valid_origin(&headers_with_origin("http://127.0.0.1:8921")));
            assert!(valid_origin(&headers_with_origin("http://[::1]:8921")));
            assert!(!valid_origin(&headers_with_origin("https://evil.example")));
            assert!(!valid_origin(&headers_with_origin(
                "http://localhost.evil.com"
            )));
            assert!(!valid_origin(&headers_with_origin("http://evil@localhost")));
            assert!(!valid_origin(&headers_with_origin("http://localhost/path")));
            assert!(!valid_origin(&headers_with_origin("http://localhost?q=1")));
            assert!(parse_origin("http://localhost\r\nX-Injected: 1").is_none());
        }

        #[test]
        fn origin_allowlist_permits_configured_origins() {
            let allowlist =
                parse_allowed_origins(&["https://app.example.com:8443".into()]).unwrap();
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
                "BEARER   top-secret",
            ] {
                let mut h = HeaderMap::new();
                h.insert("authorization", HeaderValue::from_str(value).unwrap());
                assert!(is_authorized(&h, "top-secret"), "failed for {value}");
            }
            for bad in ["Basic top-secret", "Bearer", "Bearer wrong"] {
                let mut h = HeaderMap::new();
                h.insert("authorization", HeaderValue::from_str(bad).unwrap());
                assert!(
                    !is_authorized(&h, "top-secret"),
                    "unexpectedly accepted {bad}"
                );
            }
        }

        #[test]
        fn every_tool_has_complete_annotations() {
            let all = tools();
            assert_eq!(all.len(), 5);
            for tool in all {
                let json = tool.to_json();
                let ann = json
                    .get("annotations")
                    .expect("every tool must define annotations");
                assert_eq!(ann["readOnlyHint"], true);
                assert_eq!(ann["destructiveHint"], false);
                assert_eq!(ann["idempotentHint"], true);
                assert_eq!(ann["openWorldHint"], true);
            }
        }

        #[tokio::test]
        async fn http_health_and_mcp_initialize_and_tools_list() {
            let base = spawn_test_server(None, Vec::new(), false).await;
            let http = reqwest::Client::builder().no_proxy().build().unwrap();

            let health_resp: Value = http
                .get(format!("{base}/health"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(health_resp["status"], "ok");

            let init_resp: Value = http
                .post(format!("{base}/mcp"))
                .json(&json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "clientInfo": { "name": "test", "version": "0.1" }
                    }
                }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(init_resp["result"]["serverInfo"]["name"], SERVER_NAME);

            let list_resp: Value = http
                .post(format!("{base}/mcp"))
                .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let listed = list_resp["result"]["tools"].as_array().unwrap();
            assert_eq!(listed.len(), 5);
            assert_eq!(listed[0]["annotations"]["readOnlyHint"], true);
        }

        #[tokio::test]
        async fn http_enforces_optional_api_key_origin_and_protocol_version() {
            let base = spawn_test_server(Some("top-secret".into()), Vec::new(), false).await;
            let http = reqwest::Client::builder().no_proxy().build().unwrap();
            // /health stays unauthenticated
            let health_status = http
                .get(format!("{base}/health"))
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(health_status, StatusCode::OK);

            // Missing API key -> 401 with WWW-Authenticate: Bearer
            let unauth = http
                .post(format!("{base}/mcp"))
                .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))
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

            // Bad Origin -> 403
            let bad_origin = http
                .post(format!("{base}/mcp"))
                .header("origin", "https://evil.example")
                .header("authorization", "Bearer top-secret")
                .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))
                .send()
                .await
                .unwrap();
            assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

            // Unsupported MCP-Protocol-Version -> 400
            let bad_ver = http
                .post(format!("{base}/mcp"))
                .header("authorization", "BEARER top-secret")
                .header("mcp-protocol-version", "1999-01-01")
                .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))
                .send()
                .await
                .unwrap();
            assert_eq!(bad_ver.status(), StatusCode::BAD_REQUEST);

            // Case-insensitive Bearer + valid MCP-Protocol-Version -> 200
            let ok = http
                .post(format!("{base}/mcp"))
                .header("authorization", "bearer top-secret")
                .header("mcp-protocol-version", "2025-06-18")
                .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))
                .send()
                .await
                .unwrap();
            assert_eq!(ok.status(), StatusCode::OK);
            assert_eq!(ok.headers().get("cache-control").unwrap(), "no-store");

            // Valid X-API-Key -> 200
            let ok_x = http
                .post(format!("{base}/mcp"))
                .header("x-api-key", "top-secret")
                .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }))
                .send()
                .await
                .unwrap();
            assert_eq!(ok_x.status(), StatusCode::OK);
        }
    }
}

#[cfg(feature = "native")]
pub use http_server::{http_router, serve_http};
