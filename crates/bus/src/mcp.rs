//! MCP server over stdio and Streamable HTTP (`/mcp` + `/health`).

#[cfg(feature = "native")]
use std::net::IpAddr;
#[cfg(feature = "native")]
use std::sync::Arc;

use anyhow::Result;
#[cfg(feature = "native")]
use anyhow::{Context, bail};
#[cfg(feature = "native")]
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
#[cfg(feature = "native")]
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::api::{Client, Operator, RED_MINIBUS};
use crate::render;

#[cfg(feature = "native")]
const MAX_BODY: usize = 1024 * 1024;
#[cfg(feature = "native")]
pub const MAX_STDIO_LINE_BYTES: usize = 2 * 1024 * 1024;
pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const SUPPORTED_VERSIONS: &[&str] = &["2025-06-18", "2024-11-05"];

#[cfg(feature = "native")]
#[derive(Debug, Clone, Default)]
pub struct HttpOptions {
    pub api_key: Option<String>,
    pub allow_unauthenticated: bool,
    pub allowed_origins: Vec<String>,
}

#[cfg(feature = "native")]
pub fn env_flag_truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

#[cfg(feature = "native")]
pub fn parse_allowed_origins(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(feature = "native")]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BoundedLine {
    Eof,
    Line(String),
    TooLong,
}

#[cfg(feature = "native")]
pub(crate) async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let mut too_long = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if too_long {
                return Ok(BoundedLine::TooLong);
            }
            if buf.is_empty() {
                return Ok(BoundedLine::Eof);
            }
            let line = String::from_utf8(buf)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
            return Ok(BoundedLine::Line(line));
        }
        if let Some(newline_pos) = available.iter().position(|&b| b == b'\n') {
            let chunk = &available[..newline_pos];
            if !too_long {
                let effective = chunk.strip_suffix(b"\r").unwrap_or(chunk);
                if buf.len() + effective.len() > max_bytes {
                    too_long = true;
                    buf.clear();
                } else {
                    buf.extend_from_slice(effective);
                }
            }
            reader.consume(newline_pos + 1);
            if too_long {
                return Ok(BoundedLine::TooLong);
            }
            let line = String::from_utf8(buf)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
            return Ok(BoundedLine::Line(line));
        }
        let len = available.len();
        if !too_long {
            if buf.len() + len > max_bytes {
                too_long = true;
                buf.clear();
            } else {
                buf.extend_from_slice(available);
            }
        }
        reader.consume(len);
    }
}

#[cfg(feature = "native")]
pub async fn serve(client: Client) -> Result<()> {
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();
    loop {
        match read_bounded_line(&mut reader, MAX_STDIO_LINE_BYTES).await? {
            BoundedLine::Eof => break,
            BoundedLine::TooLong => {
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {
                        "code": -32600,
                        "message": format!("invalid request: line exceeds {MAX_STDIO_LINE_BYTES} bytes")
                    }
                });
                stdout
                    .write_all(format!("{}\n", serde_json::to_string(&response)?).as_bytes())
                    .await?;
                stdout.flush().await?;
            }
            BoundedLine::Line(line) => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let request = match serde_json::from_str::<Value>(line) {
                    Ok(request) => request,
                    Err(error) => {
                        let response = parse_error(&error.to_string());
                        stdout
                            .write_all(
                                format!("{}\n", serde_json::to_string(&response)?).as_bytes(),
                            )
                            .await?;
                        stdout.flush().await?;
                        continue;
                    }
                };
                if request.is_array() {
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": null,
                        "error": {
                            "code": -32600,
                            "message": "invalid request: JSON-RPC batches are not supported"
                        }
                    });
                    stdout
                        .write_all(format!("{}\n", serde_json::to_string(&response)?).as_bytes())
                        .await?;
                    stdout.flush().await?;
                    continue;
                }
                if let Some(response) = handle_request(&client, request).await {
                    stdout
                        .write_all(format!("{}\n", serde_json::to_string(&response)?).as_bytes())
                        .await?;
                    stdout.flush().await?;
                }
            }
        }
    }
    Ok(())
}

pub fn parse_error(message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": {"code": -32700, "message": format!("parse error: {message}")}
    })
}

fn negotiate_protocol_version(params: Option<&Value>) -> &'static str {
    let requested = params
        .and_then(|value| value.get("protocolVersion"))
        .and_then(Value::as_str);
    requested
        .and_then(|version| SUPPORTED_VERSIONS.iter().copied().find(|&v| v == version))
        .unwrap_or(PROTOCOL_VERSION)
}

pub async fn handle_request(client: &Client, request: Value) -> Option<Value> {
    let method = request["method"].as_str().unwrap_or_default();
    if method.starts_with("notifications/") {
        return None;
    }
    let id = request.get("id")?.clone();
    let response = match method {
        "initialize" => result(
            id,
            json!({
                "protocolVersion": negotiate_protocol_version(request.get("params")),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "hongkong-bus", "version": env!("CARGO_PKG_VERSION")}
            }),
        ),
        "ping" => result(id, json!({})),
        "tools/list" => result(id, json!({"tools": tools()})),
        "tools/call" => match call(client, &request).await {
            Ok(text) => result(
                id,
                json!({"content": [{"type": "text", "text": text}], "isError": false}),
            ),
            Err(error) => result(
                id,
                json!({
                    "content": [{"type": "text", "text": format!("{error:#}")}],
                    "isError": true
                }),
            ),
        },
        other => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": format!("method not found: {other}")}
        }),
    };
    Some(response)
}

#[cfg(feature = "native")]
#[derive(Clone)]
struct HttpState {
    client: Arc<Client>,
    api_key: Option<Arc<String>>,
    allowed_origins: Arc<Vec<ParsedOrigin>>,
}

#[cfg(feature = "native")]
fn content_type_is_json(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

#[cfg(feature = "native")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedOrigin {
    scheme: String,
    host: String,
    port: Option<u16>,
}

#[cfg(feature = "native")]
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

#[cfg(feature = "native")]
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

#[cfg(feature = "native")]
fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// DNS-rebinding protection: allow requests without an `Origin` header,
/// with an `Origin` pointing strictly to loopback, or matching explicit allowed origins.
#[cfg(feature = "native")]
pub fn valid_origin(headers: &HeaderMap) -> bool {
    valid_origin_with_allowed(headers, &[])
}

#[cfg(feature = "native")]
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

#[cfg(feature = "native")]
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

#[cfg(feature = "native")]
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

#[cfg(feature = "native")]
async fn health() -> Response {
    axum::Json(json!({
        "status": "ok",
        "service": "hongkong-bus"
    }))
    .into_response()
}

#[cfg(feature = "native")]
async fn method_not_allowed_mcp() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [("allow", HeaderValue::from_static("POST"))],
    )
        .into_response()
}

#[cfg(feature = "native")]
async fn handle_mcp_http(
    State(state): State<HttpState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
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
        if !SUPPORTED_VERSIONS.contains(&version.trim()) {
            return (
                StatusCode::BAD_REQUEST,
                format!("unsupported MCP protocol version: {version}"),
            )
                .into_response();
        }
    }
    let request = match serde_json::from_slice::<Value>(&body) {
        Ok(request) => request,
        Err(error) => return axum::Json(parse_error(&error.to_string())).into_response(),
    };
    if request.is_array() {
        return axum::Json(json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": {
                "code": -32600,
                "message": "invalid request: JSON-RPC batches are not supported"
            }
        }))
        .into_response();
    }
    match handle_request(&state.client, request).await {
        Some(response) => axum::Json(response).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

#[cfg(feature = "native")]
pub fn http_router(
    client: Arc<Client>,
    api_key: Option<String>,
    _allow_any_origin: bool,
) -> Router {
    http_router_with_origins(client, api_key, Vec::new())
}

#[cfg(feature = "native")]
pub(crate) fn http_router_with_origins(
    client: Arc<Client>,
    api_key: Option<String>,
    allowed_origins: Vec<ParsedOrigin>,
) -> Router {
    let state = HttpState {
        client,
        api_key: api_key.map(Arc::new),
        allowed_origins: Arc::new(allowed_origins),
    };
    let protected = Router::new()
        .route(
            "/mcp",
            post(handle_mcp_http).fallback(method_not_allowed_mcp),
        )
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            |State(state): State<HttpState>,
             request: axum::extract::Request,
             next: axum::middleware::Next| async move {
                if !valid_origin_with_allowed(request.headers(), &state.allowed_origins) {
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

#[cfg(feature = "native")]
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

#[cfg(feature = "native")]
pub async fn serve_http(
    client: Client,
    host: &str,
    port: u16,
    api_key: Option<String>,
) -> Result<()> {
    serve_http_with_options(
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

#[cfg(feature = "native")]
pub async fn serve_http_with_options(
    client: Client,
    host: &str,
    port: u16,
    options: HttpOptions,
) -> Result<()> {
    let addr: std::net::IpAddr = host
        .parse()
        .with_context(|| format!("invalid bind host IP address: {host:?}"))?;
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
    let listener = tokio::net::TcpListener::bind((addr, port))
        .await
        .with_context(|| format!("cannot bind HTTP listener on {addr}:{port}"))?;
    let local = listener.local_addr()?;
    eprintln!("hkbus MCP server listening on http://{local}/mcp");
    axum::serve(
        listener,
        http_router_with_origins(Arc::new(client), options.api_key, allowed_origins),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("HTTP server failed")
}

fn result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn tools() -> Value {
    let live_annotations = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": true
    });
    let offline_annotations = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    });
    json!([
        {
            "name": "bus_routes",
            "description": "Search Hong Kong bus routes across KMB/LWB, Citybus, green minibus, NLB and MTR Bus. Returns route number, direction, origin and destination.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "operator": {"type": "string", "enum": ["kmb", "ctb", "gmb", "nlb", "mtrbus"]},
                    "query": {"type": "string", "description": "Route number, origin or destination substring."},
                    "region": {"type": "string", "enum": ["HKI", "KLN", "NT"], "description": "Green minibus region only."},
                    "limit": {"type": "number", "description": "Maximum routes (default 40)."}
                },
                "required": ["operator"]
            }
        },
        {
            "name": "bus_stops",
            "description": "List the ordered stops and stop ids for a Hong Kong bus route.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "operator": {"type": "string", "enum": ["kmb", "ctb", "gmb", "nlb", "mtrbus"]},
                    "route": {"type": "string"},
                    "direction": {"type": "string", "description": "outbound/inbound, or O/I for KMB."}
                },
                "required": ["operator", "route"]
            }
        },
        {
            "name": "bus_eta",
            "description": "Live next-arrival predictions for a Hong Kong bus route at a stop, with minutes until arrival.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "operator": {"type": "string", "enum": ["kmb", "ctb", "gmb", "nlb", "mtrbus"]},
                    "route": {"type": "string"},
                    "stop": {"type": "string", "description": "Stop id or stop-name substring."},
                    "direction": {"type": "string", "description": "outbound/inbound, or O/I for KMB."}
                },
                "required": ["operator", "route", "stop"]
            }
        },
        {
            "name": "private_bus_eta",
            "description": "Live Park Island (PITCL) next-arrival predictions for NR330, NR332, NR334 and NR338, from the operator's public ETA backend. Discovery Bay has no public live feed.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "route": {"type": "string", "enum": ["NR330", "NR332", "NR334", "NR338"]},
                    "direction": {"type": "number", "enum": [1, 2], "description": "1 outbound, 2 inbound; omit for both."}
                },
                "required": ["route"]
            }
        },
        {
            "name": "private_bus_routes",
            "description": "Reference routes for private estate coaches without a live feed: Discovery Bay (DBTSL) and Park Island (PITCL).",
            "annotations": offline_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {"query": {"type": "string"}}
            }
        },
        {
            "name": "red_minibus_routes",
            "description": "Red minibus routes published by 16seats.net, with district, service description and published route detail. Red minibuses remain non-scheduled with no live ETA.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Route or place substring."},
                    "district": {"type": "string", "description": "District substring, e.g. Kowloon or Sha Tin."}
                }
            }
        },
        {
            "name": "red_minibus_route",
            "description": "Published timetable notes, fares and major boarding points for one red minibus route from 16seats.net. Fares and routeing remain at the driver's discretion.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "route": {"type": "string", "description": "Route code such as r_h08, or a route-name substring."}
                },
                "required": ["route"]
            }
        },
        {
            "name": "red_minibus_info",
            "description": "Reference notes and operating caveats for red minibuses.",
            "annotations": offline_annotations,
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "bus_stops_near",
            "description": "Stops within a radius of a WGS84 coordinate. KMB works without a route because it publishes a bulk stop list; Citybus and NLB need a route. GMB and MTR Bus do not publish stop coordinates.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lat": {"type": "number", "description": "Latitude, e.g. 22.3193."},
                    "lng": {"type": "number", "description": "Longitude, e.g. 114.1694."},
                    "operator": {"type": "string", "enum": ["kmb", "ctb", "gmb", "nlb", "mtrbus"], "description": "Default kmb."},
                    "route": {"type": "string", "description": "Route number; required for ctb and nlb."},
                    "radius_km": {"type": "number", "minimum": 0.01, "maximum": 20, "description": "Search radius in kilometres. Default 0.5."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "Default 20."}
                },
                "required": ["lat", "lng"]
            }
        },
        {
            "name": "bus_journey",
            "description": "Plan a direct or one-transfer bus journey between two stop or place names. Searches KMB, Citybus and NLB published route-stop data; green minibus route discovery is not covered yet.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from": {"type": "string", "description": "Origin stop or place name, or a KMB stop id."},
                    "to": {"type": "string", "description": "Destination stop or place name, or a KMB stop id."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 20, "description": "Default 5."}
                },
                "required": ["from", "to"]
            }
        }
    ])
}

async fn call(client: &Client, request: &Value) -> Result<String> {
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    let name = params["name"].as_str().unwrap_or_default();
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let arg = |key: &str| args.get(key).and_then(Value::as_str).map(ToOwned::to_owned);
    match name {
        "bus_routes" => {
            let operator = Operator::parse(&arg("operator").unwrap_or_default())?;
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(40)
                .max(1) as usize;
            let routes = client
                .routes(
                    operator,
                    arg("query").as_deref(),
                    arg("region").as_deref(),
                    limit,
                )
                .await?;
            Ok(render::routes(operator.label(), &routes))
        }
        "bus_stops" => {
            let operator = Operator::parse(&arg("operator").unwrap_or_default())?;
            let route = arg("route").ok_or_else(|| anyhow::anyhow!("route is required"))?;
            let stops = client
                .stops(operator, &route, arg("direction").as_deref())
                .await?;
            Ok(render::stops(&route, &stops))
        }
        "bus_eta" => {
            let operator = Operator::parse(&arg("operator").unwrap_or_default())?;
            let route = arg("route").ok_or_else(|| anyhow::anyhow!("route is required"))?;
            let stop = arg("stop").ok_or_else(|| anyhow::anyhow!("stop is required"))?;
            let mut etas = client
                .eta(operator, &route, &stop, arg("direction").as_deref())
                .await?;
            etas.sort_by_key(|eta| (eta.minutes.unwrap_or(i64::MAX), eta.eta.clone()));
            Ok(render::etas(&route, &stop, &etas))
        }
        "private_bus_routes" => Ok(render::private(arg("query").as_deref())),
        "private_bus_eta" => {
            let route = arg("route").ok_or_else(|| anyhow::anyhow!("route is required"))?;
            let direction = args
                .get("direction")
                .and_then(Value::as_u64)
                .map(|value| value as u8);
            let mut etas = client.pitcl_eta(&route, direction).await?;
            etas.sort_by_key(|eta| (eta.minutes.unwrap_or(i64::MAX), eta.eta.clone()));
            Ok(render::etas(&route, "Park Island stops", &etas))
        }
        "red_minibus_routes" => {
            let routes = client.red_routes().await?;
            let needle = arg("query").map(|value| value.to_lowercase());
            let area = arg("district").map(|value| value.to_lowercase());
            let filtered: Vec<_> = routes
                .into_iter()
                .filter(|route| {
                    needle.as_ref().is_none_or(|needle| {
                        route.name.to_lowercase().contains(needle)
                            || route.description.to_lowercase().contains(needle)
                    }) && area.as_ref().is_none_or(|area| {
                        route
                            .districts
                            .iter()
                            .any(|district| district.to_lowercase().contains(area))
                    })
                })
                .collect();
            Ok(render::red_routes(&filtered))
        }
        "red_minibus_route" => {
            let route = arg("route").ok_or_else(|| anyhow::anyhow!("route is required"))?;
            Ok(render::red_route(&client.red_route(&route).await?))
        }
        "red_minibus_info" => Ok(RED_MINIBUS.to_string()),
        "bus_stops_near" => {
            let lat = args
                .get("lat")
                .and_then(Value::as_f64)
                .ok_or_else(|| anyhow::anyhow!("lat is required"))?;
            let lng = args
                .get("lng")
                .and_then(Value::as_f64)
                .ok_or_else(|| anyhow::anyhow!("lng is required"))?;
            let operator = Operator::parse(arg("operator").as_deref().unwrap_or("kmb"))?;
            let radius = args.get("radius_km").and_then(Value::as_f64).unwrap_or(0.5);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(20)
                .max(1) as usize;
            let stops = client
                .stops_near(operator, lat, lng, radius, limit, arg("route").as_deref())
                .await?;
            Ok(serde_json::to_string_pretty(&stops)?)
        }
        "bus_journey" => {
            let from = arg("from").ok_or_else(|| anyhow::anyhow!("from is required"))?;
            let to = arg("to").ok_or_else(|| anyhow::anyhow!("to is required"))?;
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(5)
                .max(1) as usize;
            let journeys = client.journey(&from, &to, limit).await?;
            Ok(serde_json::to_string_pretty(&json!({
                "from": from,
                "to": to,
                "count": journeys.len(),
                "journeys": journeys
            }))?)
        }
        other => anyhow::bail!("unknown tool: {other}"),
    }
}

#[cfg(all(test, feature = "native"))]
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
        assert!(!valid_origin(&headers_with_origin("http://evillocalhost")));
        assert!(!valid_origin(&headers_with_origin(
            "http://localhost:80/path"
        )));
        assert!(!valid_origin(&headers_with_origin("null")));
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

    async fn spawn_test_http(api_key: Option<String>) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = Arc::new(Client::new().unwrap());
        let app = http_router(client, api_key, false);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    #[tokio::test]
    async fn streamable_http_health_and_mcp_lifecycle() {
        let addr = spawn_test_http(None).await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        let health_resp = http
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(health_resp.status(), StatusCode::OK);
        let health_json: Value = health_resp.json().await.unwrap();
        assert_eq!(health_json["status"], "ok");
        assert_eq!(health_json["service"], "hongkong-bus");

        let init_resp = http
            .post(format!("http://{addr}/mcp"))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {}
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(init_resp.status(), StatusCode::OK);
        let init_json: Value = init_resp.json().await.unwrap();
        assert_eq!(init_json["result"]["serverInfo"]["name"], "hongkong-bus");

        let notif_resp = http
            .post(format!("http://{addr}/mcp"))
            .json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(notif_resp.status(), StatusCode::ACCEPTED);

        let list_resp = http
            .post(format!("http://{addr}/mcp"))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_json: Value = list_resp.json().await.unwrap();
        assert!(
            list_json["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "bus_eta")
        );

        let get_mcp = http.get(format!("http://{addr}/mcp")).send().await.unwrap();
        assert_eq!(get_mcp.status(), StatusCode::METHOD_NOT_ALLOWED);

        let wrong_ct = http
            .post(format!("http://{addr}/mcp"))
            .header("content-type", "text/plain")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_ct.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    #[tokio::test]
    async fn streamable_http_enforces_api_key_when_configured() {
        let addr = spawn_test_http(Some("top-secret-key".into())).await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        let health_resp = http
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(health_resp.status(), StatusCode::OK);

        let unauth = http
            .post(format!("http://{addr}/mcp"))
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let bearer = http
            .post(format!("http://{addr}/mcp"))
            .header("authorization", "Bearer top-secret-key")
            .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bearer.status(), StatusCode::OK);

        let x_api_key = http
            .post(format!("http://{addr}/mcp"))
            .header("x-api-key", "top-secret-key")
            .json(&json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(x_api_key.status(), StatusCode::OK);

        let mixed_case_bearer = http
            .post(format!("http://{addr}/mcp"))
            .header("authorization", "BEARER top-secret-key")
            .json(&json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(mixed_case_bearer.status(), StatusCode::OK);
    }

    #[test]
    fn all_tools_have_complete_annotations() {
        let listed = tools();
        let list = listed.as_array().unwrap();
        assert_eq!(list.len(), 10);
        for tool in list {
            let name = tool["name"].as_str().unwrap();
            let ann = tool["annotations"].as_object().expect("tool annotations");
            assert_eq!(ann.get("readOnlyHint").and_then(Value::as_bool), Some(true));
            assert_eq!(
                ann.get("destructiveHint").and_then(Value::as_bool),
                Some(false)
            );
            assert_eq!(
                ann.get("idempotentHint").and_then(Value::as_bool),
                Some(true)
            );
            let expected_open_world = !matches!(name, "private_bus_routes" | "red_minibus_info");
            assert_eq!(
                ann.get("openWorldHint").and_then(Value::as_bool),
                Some(expected_open_world)
            );
        }
    }

    #[tokio::test]
    async fn protocol_version_negotiation_and_notifications() {
        let client = Client::new().unwrap();
        let v1 = handle_request(
            &client,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2024-11-05"}
            }),
        )
        .await
        .unwrap();
        assert_eq!(v1["result"]["protocolVersion"], "2024-11-05");

        let v2 = handle_request(
            &client,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "initialize",
                "params": {"protocolVersion": "1999-01-01"}
            }),
        )
        .await
        .unwrap();
        assert_eq!(v2["result"]["protocolVersion"], PROTOCOL_VERSION);

        assert!(
            handle_request(
                &client,
                json!({"jsonrpc": "2.0", "method": "notifications/cancelled"})
            )
            .await
            .is_none()
        );
    }

    #[tokio::test]
    async fn http_validates_protocol_version_batch_and_explicit_origins() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = Arc::new(Client::new().unwrap());
        let allowed = vec![parse_origin("https://app.example.com:8443").unwrap()];
        let app = http_router_with_origins(client, None, allowed);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        let bad_ver = http
            .post(format!("http://{addr}/mcp"))
            .header("mcp-protocol-version", "1999-01-01")
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_ver.status(), StatusCode::BAD_REQUEST);

        let batch = http
            .post(format!("http://{addr}/mcp"))
            .json(&json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]))
            .send()
            .await
            .unwrap();
        assert_eq!(batch.status(), StatusCode::OK);
        let batch_json: Value = batch.json().await.unwrap();
        assert_eq!(batch_json["error"]["code"], -32600);

        let allowed_origin = http
            .post(format!("http://{addr}/mcp"))
            .header("origin", "https://app.example.com:8443")
            .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(allowed_origin.status(), StatusCode::OK);

        let foreign_origin = http
            .post(format!("http://{addr}/mcp"))
            .header("origin", "https://evil.example.com")
            .json(&json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(foreign_origin.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn bounded_line_enforces_limit_and_recovers() {
        let mut reader = tokio::io::BufReader::new(&b"short\n0123456789abcdef\nnext\n"[..]);
        assert_eq!(
            read_bounded_line(&mut reader, 10).await.unwrap(),
            BoundedLine::Line("short".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 10).await.unwrap(),
            BoundedLine::TooLong
        );
        assert_eq!(
            read_bounded_line(&mut reader, 10).await.unwrap(),
            BoundedLine::Line("next".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 10).await.unwrap(),
            BoundedLine::Eof
        );
    }

    #[tokio::test]
    async fn non_loopback_bind_refuses_without_auth() {
        let client = Client::new().unwrap();
        let err = serve_http_with_options(client, "0.0.0.0", 0, HttpOptions::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("refusing to expose"));
    }
}
