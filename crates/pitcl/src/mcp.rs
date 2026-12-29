//! MCP server exposing Ma Wan buses, ferries, weather, traffic and PITCL guidance.

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::transport::stdio;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::model::{parse_day, parse_day_with_date};
use crate::service::{self, Service};

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum McpTransport {
    Stdio,
    Http,
}

#[derive(Debug, Clone, clap::Args)]
pub struct McpArgs {
    /// Transport: stdio or http (streamable HTTP)
    #[arg(long, value_enum, default_value_t = McpTransport::Stdio)]
    pub transport: McpTransport,
    /// Bind address for the HTTP transport
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    /// Bind port for the HTTP transport
    #[arg(long, default_value_t = 8788)]
    pub port: u16,
    /// Streamable HTTP endpoint path
    #[arg(long, default_value = "/mcp")]
    pub path: String,
    /// Require this API key on HTTP requests (or set MCP_API_KEY / MAWAN_MCP_API_KEY)
    #[arg(long, alias = "auth-token")]
    pub api_key: Option<String>,
    /// Explicitly allow binding to a non-loopback address without an API key
    #[arg(long)]
    pub allow_unauthenticated: bool,
    /// Comma-separated list of additional allowed Origin values for HTTP requests (extends MCP_ALLOWED_ORIGINS)
    #[arg(long, value_delimiter = ',')]
    pub allowed_origins: Vec<String>,
}

const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;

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
            "Warning: binding MCP server to non-loopback address `{ip}` without API key authentication (--allow-unauthenticated / MCP_ALLOW_UNAUTHENTICATED)"
        );
        return Ok(());
    }
    bail!(
        "refusing to bind MCP server to non-loopback address `{ip}` without an API key; set --api-key / MCP_API_KEY / MAWAN_MCP_API_KEY, bind to 127.0.0.1, or pass --allow-unauthenticated / MCP_ALLOW_UNAUTHENTICATED=1 to opt in"
    );
}

fn normalize_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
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
        .is_some_and(|host| matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]"))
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

fn is_origin_allowed(origin: &str, config: &OriginConfig) -> bool {
    let Some(normalized) = normalize_origin(origin) else {
        return false;
    };
    is_loopback_origin(&normalized) || config.allowed.contains(&normalized)
}

async fn require_origin(
    State(config): State<OriginConfig>,
    request: Request,
    next: Next,
) -> Response {
    let origin_header = request.headers().get(header::ORIGIN).cloned();
    let Some(origin_value) = origin_header else {
        return next.run(request).await;
    };
    let Ok(raw_origin) = origin_value.to_str() else {
        return (StatusCode::FORBIDDEN, "forbidden origin").into_response();
    };
    if !is_origin_allowed(raw_origin, &config) {
        return (StatusCode::FORBIDDEN, "forbidden origin").into_response();
    }

    if request.method() == axum::http::Method::OPTIONS {
        let mut response = StatusCode::NO_CONTENT.into_response();
        let headers = response.headers_mut();
        if let Ok(value) = HeaderValue::from_str(raw_origin) {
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
                "Content-Type, Authorization, X-API-Key, Mcp-Session-Id, Mcp-Protocol-Version, Last-Event-ID",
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
    if let Ok(value) = HeaderValue::from_str(raw_origin) {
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

pub async fn run(args: McpArgs, cache_ttl: Duration) -> Result<()> {
    let service = Arc::new(Service::new(cache_ttl)?);
    match args.transport {
        McpTransport::Stdio => {
            eprintln!("mawan MCP server listening on stdio");
            let server = MawanServer::new(service);
            let running = server.serve(stdio()).await?;
            running.waiting().await?;
            Ok(())
        }
        McpTransport::Http => serve_http(args, service).await,
    }
}

fn build_http_router(
    path: &str,
    host: &str,
    service: Arc<Service>,
    auth: AuthConfig,
    origins: OriginConfig,
    cancellation: CancellationToken,
) -> Router {
    let config = StreamableHttpServerConfig::default()
        .with_cancellation_token(cancellation.child_token())
        .with_allowed_hosts([
            host.to_string(),
            "localhost".to_string(),
            "127.0.0.1".to_string(),
            "0.0.0.0".to_string(),
            "[::1]".to_string(),
        ]);
    let http_service = StreamableHttpService::new(
        move || Ok::<_, std::io::Error>(MawanServer::new(service.clone())),
        LocalSessionManager::default().into(),
        config,
    );
    let protected = Router::new()
        .nest_service(path, http_service)
        .layer(middleware::from_fn(enforce_body_limit))
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .layer(middleware::from_fn_with_state(auth, require_api_key));
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .merge(protected)
        .layer(middleware::from_fn_with_state(origins, require_origin))
}

async fn serve_http(args: McpArgs, service: Arc<Service>) -> Result<()> {
    if !args.path.starts_with('/') {
        bail!("--path must start with '/'");
    }
    let address: SocketAddr = format!("{}:{}", args.host, args.port)
        .parse()
        .with_context(|| format!("invalid bind address {}:{}", args.host, args.port))?;
    let auth = AuthConfig {
        key: args
            .api_key
            .clone()
            .or_else(|| std::env::var("MCP_API_KEY").ok())
            .or_else(|| std::env::var("MAWAN_MCP_API_KEY").ok())
            .or_else(|| std::env::var("MAWAN_API_KEY").ok())
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty()),
    };
    let allow_unauthenticated =
        args.allow_unauthenticated || env_truthy("MCP_ALLOW_UNAUTHENTICATED");
    ensure_bind_auth_policy(address.ip(), auth.key.is_some(), allow_unauthenticated)?;
    if auth.key.is_some() {
        eprintln!("mawan MCP: API-key authentication enabled");
    }
    let origins = build_origin_config(
        &args.allowed_origins,
        std::env::var("MCP_ALLOWED_ORIGINS").ok().as_deref(),
    );
    let cancellation = CancellationToken::new();
    let router = build_http_router(
        &args.path,
        &args.host,
        service,
        auth,
        origins,
        cancellation.clone(),
    );
    let listener = tokio::net::TcpListener::bind(address).await?;
    eprintln!(
        "mawan MCP server (streamable HTTP) listening on http://{address}{}",
        args.path
    );
    let shutdown = cancellation.clone();
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            shutdown.cancel();
        })
        .await?;
    Ok(())
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RouteOnlyArgs {
    /// Route code: NR330, NR332, NR334, NR338, NR338S, NR331, NR331S, or 230R
    pub route: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RouteArgs {
    /// Route code: NR330, NR332, NR334, NR338, NR338S, NR331, NR331S, or 230R
    pub route: String,
    /// Direction: 1/outbound or 2/inbound. Defaults to 1.
    pub direction: Option<u8>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ArrivalsArgs {
    /// Route code: NR330, NR332, NR334, NR338, or 230R
    pub route: String,
    /// Direction: 1/outbound or 2/inbound. Defaults to 1.
    pub direction: Option<u8>,
    /// Stop sequence number, or part of the stop name in English or Chinese
    pub stop: Option<String>,
    /// Arrivals to show per stop. Defaults to 3.
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NewsArgs {
    /// Number of notices to list. Defaults to 10.
    pub limit: Option<usize>,
    /// Notice id to read in full. Omit to list the latest notices.
    pub id: Option<u32>,
    /// Language: en or tc. Defaults to en.
    pub lang: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GuideArgs {
    /// Topic: contact, weather, or policies
    pub topic: String,
    /// Language: en or tc. Defaults to en.
    pub lang: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StatusArgs {
    /// Language: en or tc. Defaults to en.
    pub lang: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NextArgs {
    /// Origin: park-island, ma-wan, central, tsuen-wan, tsuen-wan-west, tsing-yi, kwai-fong, airport, or kowloon-station. Defaults to park-island.
    pub from: Option<String>,
    /// weekday, saturday, sunday, holiday, today, tomorrow, or YYYY-MM-DD
    pub day: Option<String>,
    /// Departures to show per service. Defaults to 3.
    pub limit: Option<usize>,
    /// Language: en or tc. Defaults to en.
    pub lang: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WeatherArgs {
    /// Language: en or tc. Defaults to en.
    pub lang: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TrafficArgs {
    /// Include all territory-wide messages, not just Ma Wan-related ones.
    pub all: Option<bool>,
    /// Messages to return. Defaults to 10; 0 means no limit.
    pub limit: Option<usize>,
    /// Language: en or tc. Defaults to en.
    pub lang: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FerryScheduleArgs {
    /// Ferry route: central or tsuen-wan
    pub route: String,
    /// weekday, saturday, sunday, holiday, today, tomorrow, or YYYY-MM-DD
    pub day: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScheduleArgs {
    /// Route code: NR330, NR332, NR334, NR338, NR338S, NR331, NR331S, or 230R
    pub route: String,
    /// Direction: 1/outbound or 2/inbound. Defaults to 1.
    pub direction: Option<u8>,
    /// weekday, saturday, sunday, holiday, today, tomorrow, or YYYY-MM-DD
    pub day: Option<String>,
}

#[derive(Clone)]
pub struct MawanServer {
    service: Arc<Service>,
}

fn tool_error(error: impl std::fmt::Display) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(error.to_string())])
}

fn lang_code(value: Option<&str>) -> Result<&'static str> {
    match value.unwrap_or("en") {
        "en" => Ok("en"),
        "tc" => Ok("tc"),
        other => Err(anyhow!("lang must be en or tc (got '{other}')")),
    }
}

fn pretty(value: &impl serde::Serialize) -> CallToolResult {
    match serde_json::to_string_pretty(value) {
        Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
        Err(error) => tool_error(error),
    }
}

fn pretty_result(result: Result<impl serde::Serialize>) -> CallToolResult {
    match result {
        Ok(value) => pretty(&value),
        Err(error) => tool_error(error),
    }
}

#[tool_router]
impl MawanServer {
    pub fn new(service: Arc<Service>) -> Self {
        Self { service }
    }

    #[tool(
        description = "List every bus route serving Ma Wan (Park Island): NR330, NR332, NR334, NR338, NR338S, NR331, NR331S and KMB 230R, with operator, termini, and whether a live ETA feed exists.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_ma_wan_routes(&self) -> CallToolResult {
        pretty(&self.service.routes())
    }

    #[tool(
        description = "Get one Ma Wan bus route with both directions, operator, data source, fares, notes, the ordered stops, and the operator-published route geometry (encoded shape plus a GeoJSON LineString) when available.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_ma_wan_route(
        &self,
        Parameters(args): Parameters<RouteOnlyArgs>,
    ) -> CallToolResult {
        let info = match self.service.route_with_geometry(&args.route).await {
            Ok(info) => info,
            Err(error) => return tool_error(error),
        };
        let first = self.service.stops(&info.code, 1).await.unwrap_or_default();
        let second = self.service.stops(&info.code, 2).await.unwrap_or_default();
        pretty(&json!({
            "route": info,
            "stops": { "1": first, "2": second },
        }))
    }

    #[tool(
        description = "List the ordered stops for one direction of a Ma Wan bus route. Direction 1 is the operator's outbound direction and 2 is inbound; for 230R, 1 is Kowloon Station → Ma Wan.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_ma_wan_stops(&self, Parameters(args): Parameters<RouteArgs>) -> CallToolResult {
        let direction = args.direction.unwrap_or(1);
        pretty_result(self.service.stops(&args.route, direction).await)
    }

    #[tool(
        description = "Real-time estimated arrivals for a Ma Wan bus route (PITCL NR330/NR332/NR334/NR338 and KMB 230R only), with per-stop ETAs in Hong Kong time, minutes away, and whether each value is live or schedule-based. Filter by stop sequence or stop-name fragment. NR331/NR331S/NR338S have no public live feed.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_ma_wan_arrivals(
        &self,
        Parameters(args): Parameters<ArrivalsArgs>,
    ) -> CallToolResult {
        let direction = args.direction.unwrap_or(1);
        let etas = match self.service.etas(&args.route, direction).await {
            Ok(etas) => etas,
            Err(error) => return tool_error(error),
        };
        let etas = match service::filter_stop(etas, args.stop.as_deref()) {
            Ok(etas) => etas,
            Err(error) => return tool_error(error),
        };
        let etas = service::limit_per_stop(etas, args.limit.unwrap_or(3));
        pretty(&etas)
    }

    #[tool(
        description = "Published timetable for a Ma Wan bus route and day type (weekday, saturday, sunday, holiday, today, tomorrow, or YYYY-MM-DD). Returns exact departure times where the operator publishes them, otherwise frequency windows. All times are Hong Kong time.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_ma_wan_schedule(
        &self,
        Parameters(args): Parameters<ScheduleArgs>,
    ) -> CallToolResult {
        let direction = args.direction.unwrap_or(1);
        let day = match parse_day(args.day.as_deref().unwrap_or("today")) {
            Ok(day) => day,
            Err(error) => return tool_error(error),
        };
        pretty_result(self.service.schedule(&args.route, direction, day).await)
    }

    #[tool(
        description = "Latest notices from the PITCL (Park Island Transport) website. Returns titles and links, newest first. Pass an id from the list to read that notice in full. Use lang 'tc' for Traditional Chinese. These are operator announcements: service changes, fares, weather and ferry/bus adjustments.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_ma_wan_news(&self, Parameters(args): Parameters<NewsArgs>) -> CallToolResult {
        let lang = match lang_code(args.lang.as_deref()) {
            Ok(lang) => lang,
            Err(error) => return tool_error(error),
        };
        if let Some(id) = args.id {
            return pretty_result(self.service.news_detail(lang, id).await);
        }
        pretty_result(self.service.news(lang, args.limit.unwrap_or(10)).await)
    }

    #[tool(
        description = "List Park Island ferry routes (Park Island ↔ Central Pier No. 2 and Park Island ↔ Tsuen Wan Pier) with piers and published fares. Ferries have no public real-time feed; use get_ma_wan_ferry_schedule for times.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_ma_wan_ferries(&self) -> CallToolResult {
        pretty(&self.service.ferry_routes())
    }

    #[tool(
        description = "Published Park Island ferry timetable for a day type (weekday, saturday, sunday, holiday, today, tomorrow, or YYYY-MM-DD). Returns sailings from Park Island Pier and from the other pier, plus fares. Times are pier gate-closing times in Hong Kong time; there is no real-time ferry feed.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_ma_wan_ferry_schedule(
        &self,
        Parameters(args): Parameters<FerryScheduleArgs>,
    ) -> CallToolResult {
        let day = match parse_day(args.day.as_deref().unwrap_or("today")) {
            Ok(day) => day,
            Err(error) => return tool_error(error),
        };
        pretty_result(self.service.ferry_schedule(&args.route, day))
    }

    #[tool(
        description = "Current Hong Kong Observatory weather relevant to Ma Wan, plus a PITCL-specific impact assessment: temperatures at the nearest stations, humidity, rainfall, UV, regional 10-minute wind, active warnings (typhoon, rainstorm, thunderstorm, monsoon), the local forecast, and separate bus/ferry guidance. A T8 does not automatically cancel buses: ferries suspend about 2 hours after T8, while buses continue until Stage 2 high-wind management on Tsing Ma Bridge (>75 km/h). HKO's open wind feed has no Tsing Ma Bridge station, so bridge_wind.available is false. The bridge stage is unknown unless TD publishes a high-wind traffic notice, in which case bridge_wind.stage and stage_source report that official stage.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_ma_wan_weather(
        &self,
        Parameters(args): Parameters<WeatherArgs>,
    ) -> CallToolResult {
        let lang = match lang_code(args.lang.as_deref()) {
            Ok(lang) => lang,
            Err(error) => return tool_error(error),
        };
        pretty_result(self.service.weather_with_stage(lang).await)
    }

    #[tool(
        description = "Real-time Transport Department special traffic news. By default only messages matching the Ma Wan corridor, ferry piers, airport, Tsing Yi/Kwai Fong/Tsuen Wan or connecting districts are returned; set all=true for every territory-wide message. Each item includes headline, detail, districts, reference time and whether it is Ma Wan-related.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_ma_wan_traffic(
        &self,
        Parameters(args): Parameters<TrafficArgs>,
    ) -> CallToolResult {
        let lang = match lang_code(args.lang.as_deref()) {
            Ok(lang) => lang,
            Err(error) => return tool_error(error),
        };
        pretty_result(
            self.service
                .traffic(lang, args.all.unwrap_or(false), args.limit.unwrap_or(10))
                .await,
        )
    }

    #[tool(
        description = "Static PITCL guidance that is not in the live feeds. Topics: 'contact' for the hotline, email, address and resident Octopus registration; 'weather' for the official high-wind and typhoon contingency plan (Tsing Ma Bridge wind thresholds, bus suspension, ferry strengthening); 'policies' for ferry fares, luggage, pets and on-board rules. Supports lang 'tc'. These are published policies, not live predictions — check get_ma_wan_weather and get_ma_wan_news for the current situation.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_pitcl_guide(&self, Parameters(args): Parameters<GuideArgs>) -> CallToolResult {
        let lang = match lang_code(args.lang.as_deref()) {
            Ok(lang) => lang,
            Err(error) => return tool_error(error),
        };
        pretty_result(self.service.guide(&args.topic, lang))
    }

    #[tool(
        description = "One-call Ma Wan transport status: HKO warning impact for buses and ferries, active warnings, nearest regional wind, Ma Wan-related TD traffic messages, and the latest PITCL notices. Use this first for 'is anything disrupted?' or 'are ferries running?'. There is no public PITCL real-time service-status or ferry ETA feed, so the result combines official feeds and says so.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_ma_wan_status(&self, Parameters(args): Parameters<StatusArgs>) -> CallToolResult {
        let lang = match lang_code(args.lang.as_deref()) {
            Ok(lang) => lang,
            Err(error) => return tool_error(error),
        };
        let report = self.service.status(lang).await;
        pretty(&report)
    }

    #[tool(
        description = "Next departures from a chosen Ma Wan origin, combining live bus ETAs, exact published timetables and ferry sailings. Origins: park-island, ma-wan, central, tsuen-wan, tsuen-wan-west, tsing-yi, kwai-fong, airport, kowloon-station. Returns up to `limit` per service with time, minutes away, destination and whether the source is live, scheduled or timetable. Ferries have no live feed.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_ma_wan_next_departures(
        &self,
        Parameters(args): Parameters<NextArgs>,
    ) -> CallToolResult {
        let lang = match lang_code(args.lang.as_deref()) {
            Ok(lang) => lang,
            Err(error) => return tool_error(error),
        };
        let (day, date) = match parse_day_with_date(args.day.as_deref().unwrap_or("today")) {
            Ok(parsed) => parsed,
            Err(error) => return tool_error(error),
        };
        pretty_result(
            self.service
                .next(
                    args.from.as_deref().unwrap_or("park-island"),
                    day,
                    date,
                    args.limit.unwrap_or(3),
                    lang,
                )
                .await,
        )
    }

    #[tool(
        description = "Provenance and freshness for the static datasets: PITCL/KMB live feeds, bus and ferry fares, published timetables, the PITCL contingency plan, passenger rules, HKO weather and TD traffic. Includes printed effective dates where the publisher provides one and the date this project last verified the source.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_ma_wan_data_info(&self) -> CallToolResult {
        pretty(&self.service.datasets())
    }
}

#[tool_handler(
    name = "mawan",
    version = "0.1.0",
    instructions = "Ma Wan (Park Island) transport: buses, ferries, PITCL notices, weather and traffic. Live bus data covers PITCL NR330/NR332/NR334/NR338 and KMB 230R; published timetables cover NR338S, NR331 and NR331S. Ferries (Central and Tsuen Wan) are timetable-only. Start with get_ma_wan_status for disruption questions and get_ma_wan_next_departures for 'next bus/ferry'. Use get_ma_wan_weather for HKO warnings, forecast and regional wind, get_ma_wan_traffic for TD special traffic news, get_ma_wan_news for operator announcements, get_ma_wan_data_info for freshness, and get_pitcl_guide for static contact, adverse-weather and passenger-policy information. All times are Hong Kong time (UTC+8); never describe static timetables as live. HKO publishes no Tsing Ma Bridge anemometer, so bridge wind is a regional proxy; report bridge_wind.stage only when a TD high-wind notice supplies it."
)]
impl ServerHandler for MawanServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder().enable_tools().build(),
        )
        .with_server_info(Implementation::new("mawan", "0.1.0"))
        .with_instructions(
            "Ma Wan (Park Island) buses, ferries, PITCL notices, HKO weather and TD traffic. Live buses: PITCL NR330/NR332/NR334/NR338 and KMB 230R. Timetable only: NR338S, NR331, NR331S and both ferry routes. Use get_ma_wan_status for a combined disruption view and get_ma_wan_next_departures for the next bus or ferry. Times are Hong Kong time (UTC+8). HKO has no public Tsing Ma Bridge anemometer; bridge_wind.stage is reported only when TD publishes a high-wind traffic notice.",
        )
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::sync::Arc;
    use std::time::Duration;

    use axum::http::{StatusCode, header};
    use tokio_util::sync::CancellationToken;

    use super::{
        AuthConfig, MAX_HTTP_BODY_BYTES, MawanServer, build_http_router, build_origin_config,
        constant_time_eq, ensure_bind_auth_policy, extract_bearer_token, is_origin_allowed,
    };
    use crate::service::Service;

    #[test]
    fn compares_api_keys_without_early_exit() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
        assert!(!constant_time_eq(b"", b"secret"));
    }

    #[test]
    fn parses_case_insensitive_bearer_tokens() {
        assert_eq!(extract_bearer_token("Bearer abc123"), Some("abc123"));
        assert_eq!(extract_bearer_token("bearer   abc123 "), Some("abc123"));
        assert_eq!(extract_bearer_token("BEARER tok"), Some("tok"));
        assert_eq!(extract_bearer_token("Basic abc123"), None);
        assert_eq!(extract_bearer_token("Bearer"), None);
        assert_eq!(extract_bearer_token("Bearer   "), None);
    }

    #[test]
    fn bind_auth_policy_refuses_unauthenticated_non_loopback() {
        assert!(ensure_bind_auth_policy(IpAddr::V4(Ipv4Addr::LOCALHOST), false, false).is_ok());
        assert!(ensure_bind_auth_policy(IpAddr::V6(Ipv6Addr::LOCALHOST), false, false).is_ok());
        assert!(ensure_bind_auth_policy(IpAddr::V4(Ipv4Addr::UNSPECIFIED), true, false).is_ok());
        assert!(ensure_bind_auth_policy(IpAddr::V4(Ipv4Addr::UNSPECIFIED), false, true).is_ok());
        assert!(ensure_bind_auth_policy(IpAddr::V4(Ipv4Addr::UNSPECIFIED), false, false).is_err());
    }

    #[test]
    fn origin_validation_allows_loopback_and_configured_only() {
        let origins = build_origin_config(
            &["https://app.example.com".to_string()],
            Some("https://extra.example.com:8443"),
        );
        assert!(is_origin_allowed("http://localhost:3000", &origins));
        assert!(is_origin_allowed("http://127.0.0.1:8788", &origins));
        assert!(is_origin_allowed("http://[::1]:8788", &origins));
        assert!(is_origin_allowed("https://app.example.com", &origins));
        assert!(is_origin_allowed(
            "https://extra.example.com:8443",
            &origins
        ));
        assert!(!is_origin_allowed("https://evil.example.com", &origins));
        assert!(!is_origin_allowed("null", &origins));
    }

    #[tokio::test]
    async fn http_router_enforces_origin_auth_and_body_limit() {
        let service = Arc::new(Service::new(Duration::from_secs(60)).unwrap());
        let cancellation = CancellationToken::new();
        let router = build_http_router(
            "/mcp",
            "127.0.0.1",
            service,
            AuthConfig {
                key: Some("secret-key".to_string()),
            },
            build_origin_config(&["https://allowed.example".to_string()], None),
            cancellation.clone(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = cancellation.clone();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move { shutdown.cancelled().await })
                .await;
        });

        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        // Foreign origin is rejected with 403
        let resp = client
            .get(format!("{base}/health"))
            .header(header::ORIGIN, "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Allowed origin succeeds and echoes exact Origin (never *)
        let resp = client
            .get(format!("{base}/health"))
            .header(header::ORIGIN, "https://allowed.example")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("https://allowed.example")
        );

        // Missing API key returns 401 with WWW-Authenticate: Bearer
        let resp = client
            .post(format!("{base}/mcp"))
            .header(header::CONTENT_TYPE, "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get(header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer")
        );

        // Oversized body with valid case-insensitive Bearer token returns 413
        let resp = client
            .post(format!("{base}/mcp"))
            .header(header::AUTHORIZATION, "bearer secret-key")
            .header(header::CONTENT_TYPE, "application/json")
            .body(vec![b'a'; MAX_HTTP_BODY_BYTES + 1])
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        cancellation.cancel();
        let _ = handle.await;
    }

    #[test]
    fn all_tools_have_complete_annotations() {
        let tools = MawanServer::tool_router().list_all();
        assert_eq!(tools.len(), 14);
        for tool in tools {
            let ann = tool
                .annotations
                .as_ref()
                .unwrap_or_else(|| panic!("missing annotations on tool {}", tool.name));
            assert_eq!(ann.read_only_hint, Some(true), "tool {}", tool.name);
            assert_eq!(ann.destructive_hint, Some(false), "tool {}", tool.name);
            assert_eq!(ann.idempotent_hint, Some(true), "tool {}", tool.name);
            assert!(ann.open_world_hint.is_some(), "tool {}", tool.name);
        }
    }
}
