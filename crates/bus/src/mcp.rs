//! MCP server over stdio and Streamable HTTP (`/mcp` + `/health`).

#[cfg(feature = "native")]
use std::sync::Arc;

#[cfg(feature = "native")]
use anyhow::Context;
use anyhow::Result;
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
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::api::{Client, Operator, RED_MINIBUS};
use crate::render;

#[cfg(feature = "native")]
const MAX_BODY: usize = 1024 * 1024;

#[cfg(feature = "native")]
pub async fn serve(client: Client) -> Result<()> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let request = match serde_json::from_str::<Value>(line) {
            Ok(request) => request,
            Err(error) => {
                let response = parse_error(&error.to_string());
                stdout
                    .write_all(format!("{}\n", serde_json::to_string(&response)?).as_bytes())
                    .await?;
                stdout.flush().await?;
                continue;
            }
        };
        if let Some(response) = handle_request(&client, request).await {
            stdout
                .write_all(format!("{}\n", serde_json::to_string(&response)?).as_bytes())
                .await?;
            stdout.flush().await?;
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

pub async fn handle_request(client: &Client, request: Value) -> Option<Value> {
    let id = request.get("id")?.clone();
    let method = request["method"].as_str().unwrap_or_default();
    let response = match method {
        "initialize" => result(
            id,
            json!({
                "protocolVersion": "2024-11-05",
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
    allow_any_origin: bool,
}

#[cfg(feature = "native")]
fn content_type_is_json(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

/// DNS-rebinding protection for loopback bindings: allow requests without an
/// `Origin` header, or with an `Origin` pointing strictly to `localhost`,
/// `127.0.0.1`, or `[::1]` over `http://` or `https://`.
#[cfg(feature = "native")]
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
    let response = match serde_json::from_slice::<Value>(&body) {
        Ok(request) => handle_request(&state.client, request).await,
        Err(error) => Some(parse_error(&error.to_string())),
    };
    match response {
        Some(response) => axum::Json(response).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

#[cfg(feature = "native")]
pub fn http_router(client: Arc<Client>, api_key: Option<String>, allow_any_origin: bool) -> Router {
    let state = HttpState {
        client,
        api_key: api_key.map(Arc::new),
        allow_any_origin,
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

#[cfg(feature = "native")]
pub async fn serve_http(
    client: Client,
    host: &str,
    port: u16,
    api_key: Option<String>,
) -> Result<()> {
    let addr: std::net::IpAddr = host
        .parse()
        .with_context(|| format!("invalid bind host IP address: {host:?}"))?;
    let allow_any_origin = !addr.is_loopback()
        || std::env::var("HKBUS_MCP_ALLOW_ANY_ORIGIN")
            .ok()
            .is_some_and(|v| {
                matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            });
    let listener = tokio::net::TcpListener::bind((addr, port))
        .await
        .with_context(|| format!("cannot bind HTTP listener on {addr}:{port}"))?;
    axum::serve(
        listener,
        http_router(Arc::new(client), api_key, allow_any_origin),
    )
    .await
    .context("HTTP server failed")
}

fn result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn tools() -> Value {
    json!([
        {
            "name": "bus_routes",
            "description": "Search Hong Kong bus routes across KMB/LWB, Citybus, green minibus, NLB and MTR Bus. Returns route number, direction, origin and destination.",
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
            "inputSchema": {
                "type": "object",
                "properties": {"query": {"type": "string"}}
            }
        },
        {
            "name": "red_minibus_routes",
            "description": "Red minibus routes published by 16seats.net, with district, service description and published route detail. Red minibuses remain non-scheduled with no live ETA.",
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
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "bus_stops_near",
            "description": "Stops within a radius of a WGS84 coordinate. KMB works without a route because it publishes a bulk stop list; Citybus and NLB need a route. GMB and MTR Bus do not publish stop coordinates.",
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
    }
}
