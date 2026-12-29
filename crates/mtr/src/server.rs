use std::collections::HashSet;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use anyhow::{Result, bail};
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, ErrorData};
use rmcp::transport::stdio;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app::App;
use crate::http::HttpClient;

#[derive(Debug, Deserialize, JsonSchema)]
struct StatusArgs {
    /// Line code or name, e.g. TWL, Island Line, Tuen Ma Line, Light Rail.
    #[serde(default)]
    line: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AlertsArgs {
    /// Filter to a line code such as TWL, EAL, TML, AEL or LR.
    #[serde(default)]
    line: Option<String>,
    /// Language for titles and alert content: en or tc.
    #[serde(default)]
    lang: Option<String>,
    /// Include the full notice body (default true).
    #[serde(default)]
    include_content: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NextTrainsArgs {
    /// Station name in English or Chinese, or station code, e.g. Admiralty, 金鐘, ADM.
    station: String,
    /// Line code or name, e.g. TCL or Tung Chung Line.
    #[serde(default)]
    line: Option<String>,
    /// Optional direction filter: up or down.
    #[serde(default)]
    direction: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct JourneyArgs {
    /// Origin station name or code.
    from: String,
    /// Destination station name or code.
    to: String,
    /// Maximum number of route options to return (default 3).
    #[serde(default)]
    max_routes: Option<u8>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FaresArgs {
    /// Origin station name or code.
    from: String,
    /// Destination station name or code.
    to: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct StationsArgs {
    /// Partial or full station name, or code, e.g. 'tsuen', 金鐘, ADM.
    query: String,
    /// Maximum number of matches (1-20, default 8).
    #[serde(default)]
    limit: Option<u8>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LinesArgs {
    /// Include ordered station lists (default false).
    #[serde(default)]
    include_stations: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FacilitiesArgs {
    /// Station name in English or Chinese, or station code.
    station: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LrNextArgs {
    /// Light Rail stop name, code or numeric stop ID.
    stop: String,
    /// Optional Light Rail route number, e.g. 507.
    #[serde(default)]
    route: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LrRoutesArgs {
    /// Light Rail route number, stop name, or stop code.
    #[serde(default)]
    query: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LrFaresArgs {
    /// Origin Light Rail stop name or code.
    from: String,
    /// Destination Light Rail stop name or code.
    to: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct BusNextArgs {
    /// MTR Bus route number, e.g. 506, K12, K51.
    route: String,
    /// Optional stop name, partial name or stop ID.
    #[serde(default)]
    stop: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FerriesArgs {
    /// Route, pier, island, district or operator name to search for.
    #[serde(default)]
    query: Option<String>,
    /// Operator id such as star-ferry, sun-ferry, hkkf, fortune-ferry or turbojet.
    #[serde(default)]
    operator: Option<String>,
    /// Include every matching route when no query is supplied (default false).
    #[serde(default)]
    include_routes: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FerryEtaArgs {
    /// Operator id: hkkf or sun-ferry (other operators return timetable guidance).
    operator: String,
    /// Operator route code or MTR ferry route name/id, e.g. CECC, 1, Central - Cheung Chau.
    route: String,
    /// HKKF direction: outbound or inbound (default outbound).
    #[serde(default)]
    direction: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct BusRoutesArgs {
    /// Route number, route name, or partial match.
    #[serde(default)]
    query: Option<String>,
    /// Optional stop name filter.
    #[serde(default)]
    stop: Option<String>,
}

fn ok(value: Value) -> std::result::Result<CallToolResult, ErrorData> {
    let text = serde_json::to_string_pretty(&value)
        .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(value);
    Ok(result)
}

fn fail(error: anyhow::Error) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(format!("Error: {error}"))])
}

async fn finish<F>(future: F) -> std::result::Result<CallToolResult, ErrorData>
where
    F: Future<Output = Result<Value>>,
{
    match future.await {
        Ok(value) => ok(value),
        Err(error) => Ok(fail(error)),
    }
}

#[derive(Clone)]
pub struct MtrServer {
    app: App<HttpClient>,
}

#[tool_router]
impl MtrServer {
    pub fn new(app: App<HttpClient>) -> Self {
        Self { app }
    }

    #[tool(
        name = "mtr_status",
        description = "Get live MTR line service status (normal, delay, disruption, special, typhoon, non-service hours) plus matching traffic notices. Use this first for questions like 'is the MTR running normally?' or 'are there delays on the Island Line?'. Returns all lines unless a line is specified. JSON includes last update time in GMT and HKT, status labels, colours, details URLs, a summary of delayed/disrupted line codes, notice count and matching alert summaries with severity.",
        annotations(
            title = "MTR service status",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn mtr_status(
        &self,
        Parameters(args): Parameters<StatusArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        finish(async {
            let value = crate::status::get_service_status(&self.app, args.line.as_deref()).await?;
            Ok(serde_json::to_value(value)?)
        })
        .await
    }

    #[tool(
        name = "mtr_alerts",
        description = "Get current MTR Traffic News: service disruption notifications, delay notices, planned engineering, early last trains and special arrangements. Each item is classified as disruption, delay, notice or record, includes affected line names and severity, and is converted from MTR's HTML into readable text. LateCert PDFs are returned as records, not live disruptions. Optionally filter by line code and set include_content=false for titles only.",
        annotations(
            title = "MTR traffic news and disruption notices",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn mtr_alerts(
        &self,
        Parameters(args): Parameters<AlertsArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        finish(async {
            let lang = if args.lang.as_deref() == Some("tc") {
                "tc"
            } else {
                "en"
            };
            let value = crate::alerts::get_alerts(
                &self.app,
                crate::alerts::AlertOptions {
                    line: args.line.as_deref(),
                    include_content: args.include_content.unwrap_or(true),
                    lang,
                    active_only: false,
                },
            )
            .await?;
            Ok(serde_json::to_value(value)?)
        })
        .await
    }

    #[tool(
        name = "mtr_next_trains",
        description = "Get the next up to four trains in each direction at a heavy-rail MTR station, with destination, platform, minutes away and delay flag. If the station is an interchange, all real-time lines are returned. Optionally restrict to one line and/or direction.",
        annotations(
            title = "MTR next trains",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn mtr_next_trains(
        &self,
        Parameters(args): Parameters<NextTrainsArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        finish(async {
            let value = crate::next_train::get_next_trains(
                &self.app,
                &args.station,
                args.line.as_deref(),
                args.direction.as_deref(),
            )
            .await?;
            Ok(serde_json::to_value(value)?)
        })
        .await
    }

    #[tool(
        name = "mtr_plan_journey",
        description = "Plan a heavy-rail journey between two MTR stations. Returns estimated journey time, interchange count, fares, first/last train times and step-by-step legs with boarding platform and direction. Uses MTR's own trip-planner API. Journey times are weekday-morning estimates.",
        annotations(
            title = "Plan an MTR journey",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn mtr_plan_journey(
        &self,
        Parameters(args): Parameters<JourneyArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        finish(async {
            let value =
                crate::journey::plan_journey(&self.app, &args.from, &args.to, args.max_routes)
                    .await?;
            Ok(serde_json::to_value(value)?)
        })
        .await
    }

    #[tool(
        name = "mtr_fares",
        description = "Look up adult, child, elderly, student, JoyYou and Persons with Disabilities fares between two heavy-rail stations, for Octopus and single-journey tickets. Airport Express fares fall back to MTR's trip planner. Prices are in HKD.",
        annotations(
            title = "MTR heavy-rail fares",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn mtr_fares(
        &self,
        Parameters(args): Parameters<FaresArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        finish(crate::services::get_rail_fares(
            &self.app, &args.from, &args.to,
        ))
        .await
    }

    #[tool(
        name = "mtr_stations",
        description = "Search heavy-rail MTR stations by English name, Traditional/Simplified Chinese name or station code. Returns station IDs, codes, both names, serving lines and coordinates. Use this to disambiguate a station before calling other tools.",
        annotations(
            title = "Search MTR stations",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn mtr_stations(
        &self,
        Parameters(args): Parameters<StationsArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        finish(crate::services::search_stations(
            &self.app,
            &args.query,
            args.limit.unwrap_or(8),
        ))
        .await
    }

    #[tool(
        name = "mtr_lines",
        description = "List MTR lines with code, bilingual name, official colour, station count and whether real-time data is available. Includes High Speed Rail (no real-time next-train feed) plus a Light Rail summary with route, direction and stop counts. Set include_stations=true for ordered heavy-rail stations and all Light Rail route stops.",
        annotations(
            title = "List MTR lines",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn mtr_lines(
        &self,
        Parameters(args): Parameters<LinesArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        finish(crate::services::list_lines(
            &self.app,
            args.include_stations.unwrap_or(false),
        ))
        .await
    }

    #[tool(
        name = "mtr_station_facilities",
        description = "Get barrier-free facilities at an MTR station from MTR's open data: lifts, ramps, wide gates, accessible toilets, tactile guidance, induction loops and more, including which exits have step-free access. This is static facility data, not live lift outage status.",
        annotations(
            title = "MTR station accessibility facilities",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn mtr_station_facilities(
        &self,
        Parameters(args): Parameters<FacilitiesArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        finish(crate::services::get_station_facilities(
            &self.app,
            &args.station,
        ))
        .await
    }

    #[tool(
        name = "mtr_light_rail_next_trains",
        description = "Get live MTR Light Rail predictions at a stop, grouped by platform. Shows route number, destination, minutes away and whether it is a special route. Use mtr_light_rail_routes to find a stop code or route.",
        annotations(
            title = "Light Rail next trains",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn mtr_light_rail_next_trains(
        &self,
        Parameters(args): Parameters<LrNextArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        finish(crate::services::get_light_rail_next_trains(
            &self.app,
            &args.stop,
            args.route.as_deref(),
        ))
        .await
    }

    #[tool(
        name = "mtr_light_rail_routes",
        description = "Explore MTR Light Rail. With no query, lists all routes, directions and stop counts. With a route number (e.g. 507), returns its ordered stops. With a stop name, stop code or numeric stop ID, returns the routes serving that stop.",
        annotations(
            title = "Light Rail routes and stops",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn mtr_light_rail_routes(
        &self,
        Parameters(args): Parameters<LrRoutesArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        finish(crate::services::get_light_rail_routes(
            &self.app,
            args.query.as_deref(),
        ))
        .await
    }

    #[tool(
        name = "mtr_light_rail_fares",
        description = "Look up MTR Light Rail Octopus and single-journey fares between two Light Rail stops. Prices are in HKD.",
        annotations(
            title = "Light Rail fares",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn mtr_light_rail_fares(
        &self,
        Parameters(args): Parameters<LrFaresArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        finish(crate::services::get_light_rail_fares(
            &self.app, &args.from, &args.to,
        ))
        .await
    }

    #[tool(
        name = "mtr_bus_next_trains",
        description = "Get live MTR Bus / feeder bus arrival estimates for a route, optionally filtered to one stop. Returns per-stop predictions, direction, delay flag, suspension status and route fares. Use mtr_bus_routes to find routes and stops.",
        annotations(
            title = "MTR Bus next buses",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn mtr_bus_next_trains(
        &self,
        Parameters(args): Parameters<BusNextArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        finish(crate::services::get_bus_next_trains(
            &self.app,
            &args.route,
            args.stop.as_deref(),
        ))
        .await
    }

    #[tool(
        name = "mtr_ferries",
        description = "List and search Hong Kong ferry operators and routes. Covers the Star Ferry, Sun Ferry, Hong Kong & Kowloon Ferry, Discovery Bay, Park Island, Fortune Ferry, Chuen Kee, Coral Sea, Tsui Wah, Peng Chau Kai To, kaito/water-taxi services and cross-boundary Macao/Guangdong operators. Returns operator websites, scope, route counts, origin/destination, journey time, full fare and source links from the Transport Department dataset. Use mtr_ferry_eta for live HKKF and Sun Ferry predictions.",
        annotations(
            title = "Hong Kong ferry operators and routes",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn mtr_ferries(
        &self,
        Parameters(args): Parameters<FerriesArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        finish(crate::ferries::get_ferries(
            &self.app,
            args.query.as_deref(),
            args.operator.as_deref(),
            args.include_routes.unwrap_or(false),
        ))
        .await
    }

    #[tool(
        name = "mtr_ferry_eta",
        description = "Get live next-sailing predictions for Hong Kong ferries that publish a public ETA API: Hong Kong & Kowloon Ferry (HKKF) and Sun Ferry. Other operators return their timetable and official source link because they do not expose live ETA data. Use mtr_ferries first to find the operator route code.",
        annotations(
            title = "Live Hong Kong ferry ETA",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn mtr_ferry_eta(
        &self,
        Parameters(args): Parameters<FerryEtaArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        finish(crate::ferries::get_ferry_eta(
            &self.app,
            &args.operator,
            &args.route,
            args.direction.as_deref(),
        ))
        .await
    }

    #[tool(
        name = "mtr_bus_routes",
        description = "List or search MTR Bus and feeder bus routes. With no query, lists all routes with fares. With a route number, returns variants, fares and every stop in both directions. A stop name returns every route serving that stop, so this also answers 'which MTR bus goes to this stop?'. Use the optional stop filter to narrow stops within a route.",
        annotations(
            title = "MTR Bus routes and stops",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn mtr_bus_routes(
        &self,
        Parameters(args): Parameters<BusRoutesArgs>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        finish(crate::services::get_bus_routes(
            &self.app,
            args.query.as_deref(),
            args.stop.as_deref(),
        ))
        .await
    }
}

#[tool_handler(
    name = "mtr-hk",
    version = "1.0.0",
    instructions = "Tools for Hong Kong MTR: live service status and delays, traffic notices, next trains, journey planning, fares, Light Rail, MTR Bus and station accessibility. All tools return JSON. Times are Hong Kong local time. Use mtr_stations first when a station name is ambiguous. Live data comes from MTR's public open-data APIs and the endpoints used by MTR's own website/app. Fares and journey times are estimates, not guarantees. If a tool returns an error, report it rather than inventing an arrival time or service status."
)]
impl ServerHandler for MtrServer {}

pub async fn run_stdio() -> Result<()> {
    let app = App::new()?;
    let service = MtrServer::new(app)
        .serve(stdio())
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    service
        .waiting()
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(())
}

async fn health() -> axum::Json<Value> {
    axum::Json(json!({
        "status": "ok",
        "service": "mtr-hk-mcp",
        "transport": "streamable-http",
        "endpoint": "/mcp"
    }))
}

const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub addr: SocketAddr,
    pub api_key: Option<String>,
    pub allow_unauthenticated: bool,
    pub allowed_origins: Vec<String>,
}

#[derive(Clone)]
struct AuthConfig {
    key: Option<String>,
}

#[derive(Clone)]
struct OriginConfig {
    allowed: Arc<HashSet<String>>,
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn ensure_bind_auth_policy(
    ip: IpAddr,
    has_api_key: bool,
    allow_unauthenticated: bool,
) -> Result<()> {
    if has_api_key || ip.is_loopback() {
        return Ok(());
    }
    if allow_unauthenticated {
        eprintln!(
            "Warning: binding MCP server to non-loopback address '{ip}' without API key authentication (--allow-unauthenticated / MCP_ALLOW_UNAUTHENTICATED)"
        );
        return Ok(());
    }
    bail!(
        "refusing to bind MCP server to non-loopback address '{ip}' without an API key; set --api-key / MCP_API_KEY / MTR_MCP_API_KEY, bind to 127.0.0.1, or pass --allow-unauthenticated (MCP_ALLOW_UNAUTHENTICATED=1) to opt in"
    )
}

fn normalize_origin(origin: &str) -> Option<String> {
    let trimmed = origin.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    match parsed.scheme() {
        "http" | "https" => {}
        _ => return None,
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || (parsed.path() != "/" && !parsed.path().is_empty())
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    match parsed.port() {
        Some(port) => Some(format!("{}://{host}:{port}", parsed.scheme())),
        None => Some(format!("{}://{host}", parsed.scheme())),
    }
}

fn is_loopback_origin(origin: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(origin.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || (parsed.path() != "/" && !parsed.path().is_empty())
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    parsed
        .host_str()
        .map(str::to_ascii_lowercase)
        .is_some_and(|host| matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]" | "::1"))
}

fn build_origin_config(cli_origins: &[String], env_origins: Option<&str>) -> OriginConfig {
    let mut allowed = HashSet::new();
    for raw in cli_origins
        .iter()
        .map(String::as_str)
        .chain(env_origins.into_iter().flat_map(|value| value.split(',')))
    {
        if let Some(normalized) = normalize_origin(raw) {
            allowed.insert(normalized);
        }
    }
    OriginConfig {
        allowed: Arc::new(allowed),
    }
}

impl OriginConfig {
    fn is_allowed(&self, origin: &str) -> bool {
        if is_loopback_origin(origin) {
            return true;
        }
        normalize_origin(origin).is_some_and(|normalized| self.allowed.contains(&normalized))
    }

    fn allowed_hosts(&self) -> Vec<String> {
        self.allowed
            .iter()
            .filter_map(|origin| reqwest::Url::parse(origin).ok())
            .filter_map(|url| url.host_str().map(str::to_string))
            .collect()
    }
}

async fn validate_origin(
    State(config): State<OriginConfig>,
    request: Request,
    next: Next,
) -> Response {
    let origin_header = request
        .headers()
        .get(header::ORIGIN)
        .map(|value| value.to_str().map(str::to_string));

    let Some(origin_result) = origin_header else {
        return next.run(request).await;
    };

    let Ok(raw_origin) = origin_result else {
        return (StatusCode::FORBIDDEN, "invalid origin header").into_response();
    };

    if !config.is_allowed(&raw_origin) {
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }

    if request.method() == axum::http::Method::OPTIONS {
        let mut response = StatusCode::NO_CONTENT.into_response();
        let headers = response.headers_mut();
        if let Ok(value) = HeaderValue::from_str(&raw_origin) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
        }
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(
                "Authorization, Content-Type, X-API-Key, Mcp-Session-Id, Mcp-Protocol-Version, Last-Event-ID",
            ),
        );
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("Mcp-Session-Id"),
        );
        return response;
    }

    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&raw_origin) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Mcp-Session-Id"),
    );
    response
}

async fn enforce_body_limit(request: Request, next: Next) -> Response {
    if let Some(len) = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<usize>().ok())
        && len > MAX_HTTP_BODY_BYTES
    {
        return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response();
    }
    let (parts, body) = request.into_parts();
    match axum::body::to_bytes(body, MAX_HTTP_BODY_BYTES).await {
        Ok(bytes) => {
            next.run(Request::from_parts(parts, axum::body::Body::from(bytes)))
                .await
        }
        Err(_) => (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response(),
    }
}

fn extract_bearer_token(header_value: &str) -> Option<&str> {
    let trimmed = header_value.trim();
    let scheme = trimmed.get(..6)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let rest = trimmed.get(6..)?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let token = rest.trim();
    (!token.is_empty()).then_some(token)
}

async fn require_api_key(
    State(config): State<AuthConfig>,
    request: Request,
    next: Next,
) -> Response {
    let Some(expected) = config.key.as_deref() else {
        return next.run(request).await;
    };
    if request.method() == axum::http::Method::OPTIONS {
        return next.run(request).await;
    }
    let authorized = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(extract_bearer_token)
        .is_some_and(|value| constant_time_eq(value.as_bytes(), expected.as_bytes()))
        || request
            .headers()
            .get("x-api-key")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_some_and(|value| constant_time_eq(value.as_bytes(), expected.as_bytes()));
    if authorized {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "unauthorized",
        )
            .into_response()
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

fn configured_api_key() -> Option<String> {
    [
        "MCP_API_KEY",
        "MTR_MCP_API_KEY",
        "MTR_API_KEY",
        "MTR_AUTH_TOKEN",
    ]
    .into_iter()
    .find_map(|name| std::env::var(name).ok())
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty())
}

/// Resolve the HTTP bind address from CLI flags (`--host`, `--port`) and
/// environment variables (`MTR_HTTP_ADDR`, `PORT`).
pub fn resolve_http_addr(host: Option<&str>, port: Option<u16>) -> Result<SocketAddr> {
    resolve_http_addr_from_sources(host, port, |name| std::env::var(name).ok())
}

fn resolve_http_addr_from_sources<F>(
    host: Option<&str>,
    port: Option<u16>,
    lookup: F,
) -> Result<SocketAddr>
where
    F: Fn(&str) -> Option<String>,
{
    let env_addr = lookup("MTR_HTTP_ADDR")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());

    if host.is_none() && port.is_none() {
        if let Some(raw) = env_addr {
            return raw
                .parse::<SocketAddr>()
                .map_err(|error| anyhow::anyhow!("invalid MTR_HTTP_ADDR {raw:?}: {error}"));
        }
        let default_port = match lookup("PORT")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        {
            Some(raw) => raw
                .parse::<u16>()
                .map_err(|error| anyhow::anyhow!("invalid PORT {raw:?}: {error}"))?,
            None => 8080,
        };
        return Ok(SocketAddr::from(([0, 0, 0, 0], default_port)));
    }

    let base_addr: SocketAddr = if let Some(raw) = env_addr {
        raw.parse::<SocketAddr>()
            .map_err(|error| anyhow::anyhow!("invalid MTR_HTTP_ADDR {raw:?}: {error}"))?
    } else {
        let default_port = match lookup("PORT")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        {
            Some(raw) => raw
                .parse::<u16>()
                .map_err(|error| anyhow::anyhow!("invalid PORT {raw:?}: {error}"))?,
            None => 8080,
        };
        SocketAddr::from(([0, 0, 0, 0], default_port))
    };

    let resolved_ip: std::net::IpAddr = match host.map(str::trim).filter(|s| !s.is_empty()) {
        Some("localhost") => std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        Some(raw) => raw
            .parse::<std::net::IpAddr>()
            .map_err(|error| anyhow::anyhow!("invalid --host {raw:?}: {error}"))?,
        None => base_addr.ip(),
    };
    let resolved_port = port.unwrap_or_else(|| base_addr.port());
    Ok(SocketAddr::new(resolved_ip, resolved_port))
}

/// Serve MCP over the Streamable HTTP transport. The same endpoint accepts
/// JSON responses and server-sent event streams, so remote clients that use
/// either HTTP or SSE framing can connect.
pub async fn run_http(addr: SocketAddr) -> Result<()> {
    run_http_with_api_key(addr, None).await
}

/// Serve MCP over the Streamable HTTP transport with an optional CLI `--api-key`
/// that overrides `MCP_API_KEY` / `MTR_MCP_API_KEY` / `MTR_API_KEY` / `MTR_AUTH_TOKEN`.
pub async fn run_http_with_api_key(addr: SocketAddr, api_key: Option<String>) -> Result<()> {
    run_http_with_config(HttpConfig {
        addr,
        api_key,
        allow_unauthenticated: false,
        allowed_origins: Vec::new(),
    })
    .await
}

/// Serve MCP over the Streamable HTTP transport with explicit bind, auth, and
/// origin configuration.
pub async fn run_http_with_config(config: HttpConfig) -> Result<()> {
    let key = config
        .api_key
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .or_else(configured_api_key);
    let allow_unauthenticated =
        config.allow_unauthenticated || env_truthy("MCP_ALLOW_UNAUTHENTICATED");
    ensure_bind_auth_policy(config.addr.ip(), key.is_some(), allow_unauthenticated)?;

    let origins = build_origin_config(
        &config.allowed_origins,
        std::env::var("MCP_ALLOWED_ORIGINS").ok().as_deref(),
    );
    let app = App::new()?;
    let mut allowed_hosts = vec![
        config.addr.ip().to_string(),
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "0.0.0.0".to_string(),
        "[::1]".to_string(),
        "[::]".to_string(),
    ];
    allowed_hosts.extend(origins.allowed_hosts());
    let server_config = StreamableHttpServerConfig::default().with_allowed_hosts(allowed_hosts);
    let shutdown_token = server_config.cancellation_token.clone();
    let service = StreamableHttpService::new(
        move || Ok(MtrServer::new(app.clone())),
        Arc::new(LocalSessionManager::default()),
        server_config,
    );

    let auth = AuthConfig { key };
    if auth.key.is_some() {
        eprintln!("mtr-hk MCP: API-key authentication enabled");
    }
    let protected = Router::new()
        .nest_service("/mcp", service)
        .layer(middleware::from_fn_with_state(auth, require_api_key));
    let router = Router::new()
        .route("/health", get(health))
        .merge(protected)
        .layer(middleware::from_fn(enforce_body_limit))
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .layer(middleware::from_fn_with_state(origins, validate_origin));

    let listener = tokio::net::TcpListener::bind(config.addr).await?;
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            shutdown_token.cancel();
        })
        .await?;
    Ok(())
}

pub async fn run_http_from_env() -> Result<()> {
    let addr = resolve_http_addr(None, None)?;
    run_http_with_api_key(addr, None).await
}

#[cfg(test)]
mod tests {
    use super::{
        AuthConfig, MAX_HTTP_BODY_BYTES, build_origin_config, constant_time_eq, enforce_body_limit,
        ensure_bind_auth_policy, extract_bearer_token, require_api_key,
        resolve_http_addr_from_sources, validate_origin,
    };
    use axum::Router;
    use axum::extract::DefaultBodyLimit;
    use axum::http::StatusCode;
    use axum::middleware;
    use axum::routing::post;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    #[test]
    fn compares_api_keys_without_early_exit() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
        assert!(!constant_time_eq(b"", b"secret"));
    }

    #[test]
    fn parses_case_insensitive_bearer_and_trims() {
        assert_eq!(extract_bearer_token("Bearer secret"), Some("secret"));
        assert_eq!(extract_bearer_token("bearer   secret  "), Some("secret"));
        assert_eq!(extract_bearer_token("BEARER\tsecret"), Some("secret"));
        assert_eq!(extract_bearer_token("Bearer"), None);
        assert_eq!(extract_bearer_token("Bearer   "), None);
        assert_eq!(extract_bearer_token("Bearersecret"), None);
    }

    #[test]
    fn enforces_non_loopback_bind_auth_policy() {
        assert!(ensure_bind_auth_policy(IpAddr::V4(Ipv4Addr::LOCALHOST), false, false).is_ok());
        assert!(ensure_bind_auth_policy(IpAddr::V6(Ipv6Addr::LOCALHOST), false, false).is_ok());
        assert!(ensure_bind_auth_policy(IpAddr::V4(Ipv4Addr::UNSPECIFIED), false, false).is_err());
        assert!(
            ensure_bind_auth_policy(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5)), false, false)
                .is_err()
        );
        assert!(ensure_bind_auth_policy(IpAddr::V4(Ipv4Addr::UNSPECIFIED), true, false).is_ok());
        assert!(ensure_bind_auth_policy(IpAddr::V4(Ipv4Addr::UNSPECIFIED), false, true).is_ok());
    }

    #[test]
    fn validates_strict_origins() {
        let origins = build_origin_config(
            &["https://app.example.com".to_string()],
            Some("https://admin.example.com:8443"),
        );
        assert!(origins.is_allowed("http://localhost"));
        assert!(origins.is_allowed("http://localhost:3000"));
        assert!(origins.is_allowed("http://127.0.0.1:8080"));
        assert!(origins.is_allowed("http://[::1]:5173"));
        assert!(origins.is_allowed("https://app.example.com"));
        assert!(origins.is_allowed("https://admin.example.com:8443"));
        assert!(!origins.is_allowed("https://evil.example.com"));
        assert!(!origins.is_allowed("http://localhost.evil.com"));
        assert!(!origins.is_allowed("http://127.0.0.1.evil.com"));
        assert!(!origins.is_allowed("null"));
        assert!(!origins.is_allowed("file:///etc/passwd"));
        assert!(!origins.is_allowed("https://app.example.com/path"));
    }

    #[tokio::test]
    async fn origin_auth_and_body_limit_middleware_enforce_security() {
        let origins = build_origin_config(&["https://allowed.example".to_string()], None);
        let auth = AuthConfig {
            key: Some("top-secret".to_string()),
        };
        let app = Router::new()
            .route("/mcp", post(|| async { "ok" }))
            .layer(middleware::from_fn_with_state(auth, require_api_key))
            .layer(middleware::from_fn(enforce_body_limit))
            .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
            .layer(middleware::from_fn_with_state(origins, validate_origin));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/mcp");

        // Foreign Origin rejected with 403 even with valid key
        let resp = client
            .post(&url)
            .header("Origin", "https://evil.example")
            .header("Authorization", "Bearer top-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(resp.headers().get("access-control-allow-origin").is_none());

        // Allowed Origin + case-insensitive Bearer accepted
        let resp = client
            .post(&url)
            .header("Origin", "https://allowed.example")
            .header("Authorization", "bearer   top-secret ")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("https://allowed.example")
        );

        // Oversized body (> 2 MiB) rejected with 413
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let raw_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer top-secret\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            MAX_HTTP_BODY_BYTES + 1
        );
        stream.write_all(raw_req.as_bytes()).await.unwrap();
        let mut raw_resp = String::new();
        stream.read_to_string(&mut raw_resp).await.unwrap();
        assert!(
            raw_resp.starts_with("HTTP/1.1 413"),
            "expected 413 response, got: {raw_resp}"
        );

        server.abort();
    }

    #[test]
    fn resolves_http_addr_from_flags_and_env() {
        let addr = resolve_http_addr_from_sources(None, None, |_| None).unwrap();
        assert_eq!(addr, "0.0.0.0:8080".parse::<SocketAddr>().unwrap());

        let addr = resolve_http_addr_from_sources(Some("127.0.0.1"), Some(9000), |_| None).unwrap();
        assert_eq!(addr, "127.0.0.1:9000".parse::<SocketAddr>().unwrap());

        let addr = resolve_http_addr_from_sources(Some("localhost"), Some(3000), |_| None).unwrap();
        assert_eq!(addr, "127.0.0.1:3000".parse::<SocketAddr>().unwrap());

        let addr = resolve_http_addr_from_sources(None, Some(9090), |k| {
            (k == "MTR_HTTP_ADDR").then(|| "127.0.0.1:8080".to_string())
        })
        .unwrap();
        assert_eq!(addr, "127.0.0.1:9090".parse::<SocketAddr>().unwrap());

        let addr = resolve_http_addr_from_sources(None, None, |k| {
            (k == "PORT").then(|| "7070".to_string())
        })
        .unwrap();
        assert_eq!(addr, "0.0.0.0:7070".parse::<SocketAddr>().unwrap());
    }
}
