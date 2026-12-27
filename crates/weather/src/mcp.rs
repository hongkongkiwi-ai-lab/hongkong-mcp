//! MCP over stdio and Streamable HTTP for HKO data.
//!
//! The stdio protocol loop lives in `hongkong-skill-core`; this file declares
//! the tools, maps them onto the HKO client, and also serves Streamable HTTP
//! (`/mcp` + `/health`). Tool failures become `isError: true` results, so a
//! client keeps its session when HKO is down.

#[cfg(feature = "native")]
use std::sync::Arc;

#[cfg(feature = "native")]
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
#[cfg(feature = "native")]
use hongkong_skill_core::mcp::{self, Tool};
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

pub fn tool_specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "hko_current_weather",
            description: "Current HKO temperature, humidity, rainfall, UV index and warning messages, optionally filtered to one place.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "station": {"type": "string", "description": "Place-name substring, e.g. 'Observatory', 'Sha Tin' or 'Central'."},
                    "lang": {"type": "string", "enum": ["en", "tc", "sc"], "description": "Response language. Default en."}
                }
            }),
        },
        ToolSpec {
            name: "hko_forecast",
            description: "HKO nine-day forecast with daily weather, temperatures, humidity and rain probability.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "days": {"type": "integer", "minimum": 1, "maximum": 9, "description": "Number of days to return. Default all."},
                    "lang": {"type": "string", "enum": ["en", "tc", "sc"]}
                }
            }),
        },
        ToolSpec {
            name: "hko_warnings",
            description: "Active Hong Kong weather warnings, with cancelled warnings optional.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "include_cancelled": {"type": "boolean", "description": "Include recently cancelled warnings. Default false."},
                    "lang": {"type": "string", "enum": ["en", "tc", "sc"]}
                }
            }),
        },
        ToolSpec {
            name: "hko_local_forecast",
            description: "HKO local weather forecast: general situation, forecast period, description and outlook.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "lang": {"type": "string", "enum": ["en", "tc", "sc"]}
                }
            }),
        },
        ToolSpec {
            name: "hko_rainfall",
            description: "Rainfall since midnight for every Hong Kong district.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "lang": {"type": "string", "enum": ["en", "tc", "sc"]}
                }
            }),
        },
    ]
}

#[cfg(feature = "native")]
fn tools() -> Vec<Tool> {
    tool_specs()
        .into_iter()
        .map(|spec| Tool::new(spec.name, spec.description, spec.input_schema))
        .collect()
}

#[cfg(feature = "native")]
pub async fn serve(client: Client) -> anyhow::Result<()> {
    let client = Arc::new(client);
    mcp::serve_stdio(
        "hongkong-weather-skill",
        env!("CARGO_PKG_VERSION"),
        tools(),
        move |name, args| {
            let client = Arc::clone(&client);
            async move { call_tool(&client, &name, &args).await }
        },
    )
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
                    "year_to_date_mm": report.rainfall_january_to_last_month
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
                "days": report.days.into_iter().take(days).collect::<Vec<_>>()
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
                        "contents": warning.contents
                    })
                })
                .collect();
            Ok(json!({ "count": warnings.len(), "warnings": warnings }))
        }
        "hko_local_forecast" => {
            let report = client.local_forecast(lang).await.map_err(err)?;
            Ok(json!({
                "update_time": report.update_time,
                "general_situation": report.general_situation,
                "forecast_period": report.forecast_period,
                "forecast": report.forecast_desc,
                "outlook": report.outlook,
                "fire_danger_warning": report.fire_danger_warning
            }))
        }
        "hko_rainfall" => {
            let report = client.current(lang).await.map_err(err)?;
            Ok(json!({
                "update_time": report.update_time,
                "rainfall": report.rainfall.data,
                "midnight_to_noon_mm": report.rainfall_00_12,
                "last_month_mm": report.rainfall_last_month,
                "year_to_date_mm": report.rainfall_january_to_last_month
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

    #[derive(Clone)]
    struct HttpState {
        client: Arc<Client>,
        tools: Arc<Vec<Tool>>,
        tool_names: Arc<Vec<String>>,
        api_key: Option<Arc<String>>,
        allow_any_origin: bool,
    }

    fn content_type_json(headers: &HeaderMap) -> bool {
        headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
    }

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
        if rest.is_empty() || rest.contains('/') || rest.contains('\\') || rest.contains('@') {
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

    fn is_authorized(headers: &HeaderMap, expected_key: &str) -> bool {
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
        if !content_type_json(&headers) {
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
        let tools = tools();
        let tool_names = tools.iter().map(|t| t.name.clone()).collect();
        let state = HttpState {
            client,
            tools: Arc::new(tools),
            tool_names: Arc::new(tool_names),
            api_key: api_key
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty())
                .map(Arc::new),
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
                    if !state.allow_any_origin && !valid_origin(request.headers()) {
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

    /// Serve Streamable HTTP MCP (`/mcp` + `/health`).
    pub async fn serve_http(
        client: Client,
        host: &str,
        port: u16,
        api_key: Option<String>,
    ) -> anyhow::Result<()> {
        let allow_any_origin = host != "127.0.0.1" && host != "localhost" && host != "::1";
        let app = http_router(Arc::new(client), api_key, allow_any_origin);
        let listener = TcpListener::bind((host, port)).await?;
        eprintln!("Listening on http://{host}:{port} (/mcp, /health)");
        axum::serve(listener, app).await?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::time::Duration;

        async fn spawn_test_server(api_key: Option<String>, allow_any_origin: bool) -> String {
            let client = Arc::new(Client::new(Duration::from_secs(60)).unwrap());
            let app = http_router(client, api_key, allow_any_origin);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            format!("http://{addr}")
        }

        #[tokio::test]
        async fn http_health_and_mcp_initialize_and_tools_list() {
            let base = spawn_test_server(None, false).await;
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
            assert_eq!(health_resp["server"], SERVER_NAME);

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
                .json(&json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/list",
                    "params": {}
                }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(list_resp["result"]["tools"].as_array().unwrap().len(), 5);
        }

        #[tokio::test]
        async fn http_enforces_optional_api_key_and_origin() {
            let base = spawn_test_server(Some("top-secret".into()), false).await;
            let http = reqwest::Client::builder().no_proxy().build().unwrap();

            // /health stays unauthenticated
            let health_status = http
                .get(format!("{base}/health"))
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(health_status, StatusCode::OK);

            // Missing API key -> 401
            let unauth = http
                .post(format!("{base}/mcp"))
                .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(unauth, StatusCode::UNAUTHORIZED);

            // Bad Origin -> 403
            let bad_origin = http
                .post(format!("{base}/mcp"))
                .header("origin", "https://evil.example")
                .header("authorization", "Bearer top-secret")
                .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(bad_origin, StatusCode::FORBIDDEN);

            // Valid Bearer token -> 200
            let ok = http
                .post(format!("{base}/mcp"))
                .header("authorization", "Bearer top-secret")
                .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
                .send()
                .await
                .unwrap();
            assert_eq!(ok.status(), StatusCode::OK);
            assert_eq!(ok.headers().get("cache-control").unwrap(), "no-store");

            // Valid X-API-Key -> 200
            let ok_x = http
                .post(format!("{base}/mcp"))
                .header("x-api-key", "top-secret")
                .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(ok_x, StatusCode::OK);
        }
    }
}

#[cfg(feature = "native")]
pub use http_server::{http_router, serve_http};
