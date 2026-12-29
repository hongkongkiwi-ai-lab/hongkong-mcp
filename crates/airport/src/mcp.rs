//! MCP server exposing HKIA flight data over stdio, streamable HTTP, and legacy SSE.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Query, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::NaiveDate;
use clap::ValueEnum;
use futures::channel::mpsc::{Sender, channel};
use futures::{SinkExt, StreamExt};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    ClientJsonRpcMessage, Implementation, ListResourcesResult, PaginatedRequestParams,
    ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    ResourceContents, ResourceUpdatedNotification, ResourceUpdatedNotificationParam,
    ServerCapabilities, ServerConfig, ServerJsonRpcMessage, ServerNotification,
    SubscribeRequestParams, UnsubscribeRequestParams,
};
use rmcp::transport::stdio;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{ErrorData, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::access;
use crate::api::{
    self, Client, Direction, Flight, FlightFilter, SortKey, build_alerts, compute_stats,
    fetch_flights,
};
use crate::runway;
use crate::store::{Store, StoredEvent};
use crate::watchlist::Config;
use crate::weather::WeatherClient;

const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_SSE_SESSIONS: usize = 128;
const MAX_SUBSCRIPTIONS: usize = 64;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum McpTransport {
    Stdio,
    Http,
    Sse,
}

#[derive(Debug, Clone, clap::Args)]
pub struct McpArgs {
    /// Transport to serve: stdio, http (streamable HTTP) or sse (legacy SSE).
    #[arg(long, value_enum, default_value_t = McpTransport::Stdio)]
    pub transport: McpTransport,
    /// Bind address for http/sse transports.
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    /// Bind port for http/sse transports.
    #[arg(long, default_value_t = 8787)]
    pub port: u16,
    /// Streamable HTTP endpoint path.
    #[arg(long, default_value = "/mcp")]
    pub path: String,
    /// Require this API key on HTTP/SSE routes (alias: --api-key).
    #[arg(long, alias = "api-key")]
    pub auth_token: Option<String>,
    /// Explicitly allow binding HTTP/SSE to a non-loopback address without an API key.
    #[arg(long)]
    pub allow_unauthenticated: bool,
    /// Comma-separated list of additional allowed Origin values for HTTP/SSE requests.
    #[arg(long, value_delimiter = ',')]
    pub allowed_origins: Vec<String>,
    /// Maximum HTTP/SSE requests per minute; 0 disables. Default 240.
    #[arg(long, default_value_t = 240)]
    pub rate_limit: u32,
}

#[derive(Clone)]
struct AuthConfig {
    key: Option<String>,
}

#[derive(Clone)]
struct OriginConfig {
    allowed: Arc<HashSet<String>>,
}

#[derive(Clone)]
struct RateConfig {
    limit: u32,
    window: Arc<Mutex<(Instant, u32)>>,
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn resolve_api_key(cli_token: Option<&str>) -> Option<String> {
    cli_token
        .map(str::to_string)
        .or_else(|| std::env::var("MCP_API_KEY").ok())
        .or_else(|| std::env::var("HKIA_MCP_API_KEY").ok())
        .or_else(|| std::env::var("HKIA_API_KEY").ok())
        .or_else(|| std::env::var("HKIA_AUTH_TOKEN").ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn ensure_bind_auth_policy(
    host: &str,
    has_api_key: bool,
    allow_unauthenticated: bool,
) -> Result<()> {
    if is_loopback_host(host) || has_api_key {
        return Ok(());
    }
    if allow_unauthenticated {
        eprintln!(
            "warning: binding MCP server to non-loopback host '{host}' without API key authentication (--allow-unauthenticated / MCP_ALLOW_UNAUTHENTICATED)"
        );
        return Ok(());
    }
    bail!(
        "refusing to bind MCP server to non-loopback host '{host}' without an API key; set --api-key / MCP_API_KEY / HKIA_MCP_API_KEY, bind to 127.0.0.1, or pass --allow-unauthenticated (MCP_ALLOW_UNAUTHENTICATED=1) to opt in"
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
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    if parsed.path() != "/" || parsed.query().is_some() || parsed.fragment().is_some() {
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
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    matches!(
        parsed.host_str().map(str::to_ascii_lowercase).as_deref(),
        Some("localhost" | "127.0.0.1" | "[::1]")
    )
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
            next.run(Request::from_parts(parts, Body::from(bytes)))
                .await
        }
        Err(_) => (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response(),
    }
}

async fn validate_origin(
    State(config): State<OriginConfig>,
    request: Request,
    next: Next,
) -> Response {
    let origin_header = request.headers().get(header::ORIGIN).cloned();
    let Some(raw_origin) = origin_header else {
        return next.run(request).await;
    };
    let Ok(origin_str) = raw_origin.to_str() else {
        return (StatusCode::FORBIDDEN, "invalid Origin header").into_response();
    };
    if !config.is_allowed(origin_str) {
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }

    if request.method() == Method::OPTIONS {
        let mut response = StatusCode::NO_CONTENT.into_response();
        let headers = response.headers_mut();
        if let Ok(value) = HeaderValue::from_str(origin_str) {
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
                "Authorization, Content-Type, X-API-Key, Mcp-Session-Id, MCP-Protocol-Version, Last-Event-ID",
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
    if let Ok(value) = HeaderValue::from_str(origin_str) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Mcp-Session-Id"),
    );
    response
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

async fn require_auth(State(config): State<AuthConfig>, request: Request, next: Next) -> Response {
    let Some(expected) = config.key.as_deref() else {
        return next.run(request).await;
    };
    if request.method() == Method::OPTIONS {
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

async fn rate_limit(State(config): State<RateConfig>, request: Request, next: Next) -> Response {
    if config.limit == 0 {
        return next.run(request).await;
    }
    let allowed = {
        let mut window = config
            .window
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if window.0.elapsed() >= Duration::from_secs(60) {
            window.0 = Instant::now();
            window.1 = 0;
        }
        if window.1 >= config.limit {
            false
        } else {
            window.1 += 1;
            true
        }
    };
    if !allowed {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, "60")],
            "rate limit exceeded",
        )
            .into_response();
    }
    next.run(request).await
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

pub async fn run(
    args: McpArgs,
    cache_ttl: u64,
    db_path: Option<PathBuf>,
    config_path: Option<PathBuf>,
    keep_days: i64,
) -> Result<()> {
    let client = Arc::new(Client::new(Duration::from_secs(cache_ttl))?);
    match args.transport {
        McpTransport::Stdio => {
            eprintln!("hkia MCP server listening on stdio");
            let server = HkiaServer::new(
                client,
                db_path.as_deref(),
                config_path.as_deref(),
                keep_days,
            )?;
            let service = server.serve(stdio()).await?;
            service.waiting().await?;
            Ok(())
        }
        McpTransport::Http => serve_http(args, client, db_path, config_path, keep_days).await,
        McpTransport::Sse => serve_sse(args, client, db_path, config_path, keep_days).await,
    }
}

async fn serve_http(
    args: McpArgs,
    client: Arc<Client>,
    db_path: Option<PathBuf>,
    config_path: Option<PathBuf>,
    keep_days: i64,
) -> Result<()> {
    if !args.path.starts_with('/') {
        bail!("--path must start with '/'");
    }
    let auth = AuthConfig {
        key: resolve_api_key(args.auth_token.as_deref()),
    };
    let allow_unauthenticated =
        args.allow_unauthenticated || env_truthy("MCP_ALLOW_UNAUTHENTICATED");
    ensure_bind_auth_policy(&args.host, auth.key.is_some(), allow_unauthenticated)?;
    if auth.key.is_some() {
        eprintln!("hkia MCP: API-key authentication enabled");
    }
    let origins = build_origin_config(
        &args.allowed_origins,
        std::env::var("MCP_ALLOWED_ORIGINS").ok().as_deref(),
    );
    let rate = RateConfig {
        limit: args.rate_limit,
        window: Arc::new(Mutex::new((Instant::now(), 0))),
    };
    let cancellation = CancellationToken::new();
    let mut allowed_hosts = vec![
        args.host.clone(),
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "[::1]".to_string(),
    ];
    allowed_hosts.extend(origins.allowed_hosts());
    let config = StreamableHttpServerConfig::default()
        .with_cancellation_token(cancellation.child_token())
        .with_allowed_hosts(allowed_hosts);

    let service = StreamableHttpService::new(
        {
            let client = client.clone();
            let db_path = db_path.clone();
            let config_path = config_path.clone();
            move || {
                HkiaServer::new(
                    client.clone(),
                    db_path.as_deref(),
                    config_path.as_deref(),
                    keep_days,
                )
                .map_err(|error| std::io::Error::other(error.to_string()))
            }
        },
        LocalSessionManager::default().into(),
        config,
    );

    let protected = Router::new()
        .nest_service(&args.path, service)
        .layer(middleware::from_fn_with_state(rate, rate_limit))
        .layer(middleware::from_fn_with_state(auth, require_auth));
    let router = Router::new()
        .route("/health", get(|| async { "ok" }))
        .merge(protected)
        .layer(middleware::from_fn(enforce_body_limit))
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .layer(middleware::from_fn_with_state(origins, validate_origin));

    let address: SocketAddr = format!("{}:{}", args.host, args.port)
        .parse()
        .with_context(|| format!("invalid bind address {}:{}", args.host, args.port))?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    eprintln!(
        "hkia MCP server (streamable HTTP) listening on http://{address}{}",
        args.path
    );

    let shutdown_token = cancellation.clone();
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            shutdown_token.cancel();
        })
        .await?;
    Ok(())
}

#[derive(Clone)]
struct SseState {
    server: HkiaServer,
    sessions: Arc<Mutex<HashMap<String, Sender<ClientJsonRpcMessage>>>>,
}

struct SessionGuard {
    id: String,
    sessions: Arc<Mutex<HashMap<String, Sender<ClientJsonRpcMessage>>>>,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sessions.remove(&self.id);
    }
}

async fn serve_sse(
    args: McpArgs,
    client: Arc<Client>,
    db_path: Option<PathBuf>,
    config_path: Option<PathBuf>,
    keep_days: i64,
) -> Result<()> {
    let auth = AuthConfig {
        key: resolve_api_key(args.auth_token.as_deref()),
    };
    let allow_unauthenticated =
        args.allow_unauthenticated || env_truthy("MCP_ALLOW_UNAUTHENTICATED");
    ensure_bind_auth_policy(&args.host, auth.key.is_some(), allow_unauthenticated)?;
    if auth.key.is_some() {
        eprintln!("hkia MCP: API-key authentication enabled");
    }
    let origins = build_origin_config(
        &args.allowed_origins,
        std::env::var("MCP_ALLOWED_ORIGINS").ok().as_deref(),
    );
    let state = SseState {
        server: HkiaServer::new(
            client,
            db_path.as_deref(),
            config_path.as_deref(),
            keep_days,
        )?,
        sessions: Arc::new(Mutex::new(HashMap::new())),
    };
    let rate = RateConfig {
        limit: args.rate_limit,
        window: Arc::new(Mutex::new((Instant::now(), 0))),
    };
    let protected = Router::new()
        .route("/sse", get(sse_handler))
        .route("/messages", post(sse_post))
        .layer(middleware::from_fn_with_state(rate, rate_limit))
        .layer(middleware::from_fn_with_state(auth, require_auth));
    let router = Router::new()
        .route("/health", get(|| async { "ok" }))
        .merge(protected)
        .layer(middleware::from_fn(enforce_body_limit))
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .layer(middleware::from_fn_with_state(origins, validate_origin))
        .with_state(state);

    let address: SocketAddr = format!("{}:{}", args.host, args.port)
        .parse()
        .with_context(|| format!("invalid bind address {}:{}", args.host, args.port))?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    eprintln!("hkia MCP server (SSE) listening on http://{address}/sse");

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn sse_handler(State(state): State<SseState>) -> Response {
    let id = uuid::Uuid::new_v4().to_string();
    let (out_tx, out_rx) = channel::<ServerJsonRpcMessage>(64);
    let (in_tx, in_rx) = channel::<ClientJsonRpcMessage>(64);

    {
        let mut sessions = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if sessions.len() >= MAX_SSE_SESSIONS {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "too many active SSE sessions",
            )
                .into_response();
        }
        sessions.insert(id.clone(), in_tx);
    }

    let server = state.server.clone();
    let session_id = id.clone();
    tokio::spawn(async move {
        match server.serve((out_tx, in_rx)).await {
            Ok(running) => {
                if let Err(error) = running.waiting().await {
                    eprintln!("sse session {session_id} ended: {error}");
                }
            }
            Err(error) => eprintln!("sse session {session_id} failed: {error}"),
        }
    });

    let endpoint = Event::default()
        .event("endpoint")
        .data(format!("/messages?sessionId={id}"));
    let guard = SessionGuard {
        id,
        sessions: state.sessions.clone(),
    };

    let messages = futures::stream::unfold((out_rx, guard), |(mut receiver, guard)| async move {
        let message = receiver.next().await?;
        let event = match serde_json::to_string(&message) {
            Ok(data) => Event::default().event("message").data(data),
            Err(error) => {
                eprintln!("failed to serialise an MCP message: {error}");
                Event::default().comment("serialisation error")
            }
        };
        Some((Ok::<Event, Infallible>(event), (receiver, guard)))
    });

    Sse::new(
        futures::stream::once(async move { Ok::<Event, Infallible>(endpoint) }).chain(messages),
    )
    .keep_alive(KeepAlive::new().interval(Duration::from_secs(25)))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct SsePostQuery {
    #[serde(rename = "sessionId")]
    session_id: String,
}

async fn sse_post(
    State(state): State<SseState>,
    Query(query): Query<SsePostQuery>,
    body: Bytes,
) -> StatusCode {
    let Ok(message) = serde_json::from_slice::<ClientJsonRpcMessage>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    let sender = state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&query.session_id)
        .cloned();
    let Some(mut sender) = sender else {
        return StatusCode::NOT_FOUND;
    };
    match sender.send(message).await {
        Ok(()) => StatusCode::ACCEPTED,
        Err(_) => StatusCode::NOT_FOUND,
    }
}

#[derive(Clone)]
pub struct HkiaServer {
    client: Arc<Client>,
    fresh: Arc<Client>,
    store: Arc<Store>,
    weather: Arc<WeatherClient>,
    access: Arc<access::AccessClient>,
    config_path: Option<PathBuf>,
    subscriptions: Arc<Mutex<HashMap<String, tokio::task::JoinHandle<()>>>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListFlightsArgs {
    #[schemars(description = "Board to read: 'departure' (default) or 'arrival'")]
    direction: Option<String>,
    #[schemars(
        description = "Date as YYYY-MM-DD or today/yesterday/tomorrow. Defaults to today in Hong Kong."
    )]
    date: Option<String>,
    #[schemars(
        description = "Filter by destination (departures) or origin (arrivals) IATA code, e.g. LHR"
    )]
    airport: Option<String>,
    #[schemars(description = "Filter by operating airline ICAO code, e.g. CPA for Cathay Pacific")]
    airline: Option<String>,
    #[schemars(description = "Filter by terminal, e.g. T1 or T2")]
    terminal: Option<String>,
    #[schemars(
        description = "Filter by state: delayed, cancelled, on_time, early, scheduled, disrupted"
    )]
    status: Option<String>,
    #[schemars(description = "Only include flights delayed by at least this many minutes")]
    delayed_over: Option<i64>,
    #[schemars(description = "Maximum number of flights to return; 0 returns all. Default 50")]
    limit: Option<usize>,
    #[schemars(description = "Sort by time (default), delay, flight or state")]
    sort: Option<String>,
    #[schemars(description = "Read the cargo board instead of the passenger board")]
    cargo: Option<bool>,
    #[schemars(description = "Response language: en (default), zh_HK or zh_CN")]
    lang: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SearchFlightArgs {
    #[schemars(
        description = "Flight number such as CX251 or 'CX 251'; codeshares are matched too"
    )]
    flight_number: String,
    #[schemars(
        description = "Date as YYYY-MM-DD or today/yesterday/tomorrow. Defaults to today in Hong Kong."
    )]
    date: Option<String>,
    #[schemars(description = "Restrict to 'departure' or 'arrival'; omit to search both boards")]
    direction: Option<String>,
    #[schemars(description = "Search the cargo board")]
    cargo: Option<bool>,
    #[schemars(description = "Response language: en (default), zh_HK or zh_CN")]
    lang: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DelaysArgs {
    #[schemars(description = "Restrict to 'departure' or 'arrival'; omit to search both boards")]
    direction: Option<String>,
    #[schemars(
        description = "Date as YYYY-MM-DD or today/yesterday/tomorrow. Defaults to today in Hong Kong."
    )]
    date: Option<String>,
    #[schemars(description = "Minimum delay in minutes to report. Default 15")]
    min_delay_minutes: Option<i64>,
    #[schemars(description = "Maximum number of flights to return; 0 returns all. Default 100")]
    limit: Option<usize>,
    #[schemars(description = "Read the cargo board instead of the passenger board")]
    cargo: Option<bool>,
    #[schemars(description = "Response language: en (default), zh_HK or zh_CN")]
    lang: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AlertsArgs {
    #[schemars(description = "Restrict to 'departure' or 'arrival'; omit to cover both boards")]
    direction: Option<String>,
    #[schemars(
        description = "Date as YYYY-MM-DD or today/yesterday/tomorrow. Defaults to today in Hong Kong."
    )]
    date: Option<String>,
    #[schemars(description = "Minimum delay in minutes to flag. Default 15")]
    min_delay_minutes: Option<i64>,
    #[schemars(description = "Include cancellations. Default true")]
    include_cancelled: Option<bool>,
    #[schemars(description = "Include Hong Kong Observatory weather warnings")]
    include_weather: Option<bool>,
    #[schemars(
        description = "Include the live Airport Express delay flag from the MTR Next Train API. Default true"
    )]
    include_ael: Option<bool>,
    #[schemars(description = "Include the runway in use from the CAD ATIS. Default true")]
    include_runway: Option<bool>,
    #[schemars(description = "Maximum number of alerts to return; 0 returns all. Default 50")]
    limit: Option<usize>,
    #[schemars(description = "Read the cargo board instead of the passenger board")]
    cargo: Option<bool>,
    #[schemars(description = "Response language: en (default), zh_HK or zh_CN")]
    lang: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct StatsArgs {
    #[schemars(description = "Restrict to 'departure' or 'arrival'; omit to cover both boards")]
    direction: Option<String>,
    #[schemars(
        description = "Date as YYYY-MM-DD or today/yesterday/tomorrow. Defaults to today in Hong Kong."
    )]
    date: Option<String>,
    #[schemars(description = "Read the cargo board instead of the passenger board")]
    cargo: Option<bool>,
    #[schemars(description = "Response language: en (default), zh_HK or zh_CN")]
    lang: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WatchlistAlertsArgs {
    #[schemars(description = "Restrict to 'departure' or 'arrival'; omit to cover both boards")]
    direction: Option<String>,
    #[schemars(
        description = "Date as YYYY-MM-DD or today/yesterday/tomorrow. Defaults to today in Hong Kong."
    )]
    date: Option<String>,
    #[schemars(description = "Override the watchlist minimum delay in minutes")]
    min_delay_minutes: Option<i64>,
    #[schemars(description = "Include cancellations")]
    include_cancelled: Option<bool>,
    #[schemars(description = "Include Hong Kong Observatory weather warnings")]
    include_weather: Option<bool>,
    #[schemars(description = "Maximum alerts to return; 0 returns all. Default 50")]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FlightHistoryArgs {
    #[schemars(description = "Flight number such as CX251 or 'CX 251'")]
    flight_number: String,
    #[schemars(
        description = "Date as YYYY-MM-DD or today/yesterday/tomorrow. Defaults to today in Hong Kong."
    )]
    date: Option<String>,
    #[schemars(description = "Maximum events to return. Default 100")]
    limit: Option<usize>,
    #[schemars(description = "Read the cargo board")]
    cargo: Option<bool>,
    #[schemars(description = "Response language: en (default), zh_HK or zh_CN")]
    lang: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct HistoricalStatsArgs {
    #[schemars(description = "Start date of the range (YYYY-MM-DD), up to 91 days ago")]
    from: String,
    #[schemars(description = "End date of the range (YYYY-MM-DD); defaults to today")]
    to: Option<String>,
    #[schemars(description = "Restrict to 'departure' or 'arrival'; omit to cover both boards")]
    direction: Option<String>,
    #[schemars(description = "Focus group: airline, route, hour or weekday")]
    group_by: Option<String>,
    #[schemars(description = "Maximum rows per group. Default 25")]
    limit: Option<usize>,
    #[schemars(description = "Read the cargo board")]
    cargo: Option<bool>,
    #[schemars(description = "Response language: en (default), zh_HK or zh_CN")]
    lang: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WaitForChangesArgs {
    #[schemars(
        description = "Only return events newer than this RFC 3339 timestamp. Defaults to just before the call."
    )]
    after: Option<String>,
    #[schemars(description = "Maximum seconds to wait. Default 30, maximum 120")]
    timeout_seconds: Option<u64>,
    #[schemars(
        description = "Date as YYYY-MM-DD or today/yesterday/tomorrow. Defaults to today in Hong Kong."
    )]
    date: Option<String>,
    #[schemars(description = "Restrict to 'departure' or 'arrival'; omit to cover both boards")]
    direction: Option<String>,
    #[schemars(description = "Minimum delay in minutes to record. Default 15")]
    min_delay_minutes: Option<i64>,
    #[schemars(description = "Only watch flights matching the local watchlist config")]
    watchlist_only: Option<bool>,
    #[schemars(description = "Read the cargo board")]
    cargo: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WeatherArgs {
    #[schemars(description = "Response language: en (default), zh_HK or zh_CN")]
    lang: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RunwayHistoryArgs {
    #[schemars(
        description = "Maximum switches to return, oldest first. Default 20; 0 returns every stored switch. With daily, caps the number of days instead."
    )]
    limit: Option<usize>,
    #[schemars(
        description = "Group switches by local date instead of listing them, like the CLI --daily flag; returns days with switch counts and first/last runway."
    )]
    daily: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AirportAccessArgs {
    #[schemars(
        description = "Access mode: airport-express (live AEL trains), airport-express-status (delay flag), in-town-checkin (dated MTR hours), airport-bus (dated A-route info plus live ETAs when route is set) or trip (latest AEL departure for a flight)"
    )]
    mode: String,
    #[schemars(description = "AEL station: HOK, KOW, TSY, AIR or AWE. Default HOK.")]
    station: Option<String>,
    #[schemars(
        description = "AEL direction: to-airport, from-airport or both. Inferred from the station when omitted."
    )]
    direction: Option<String>,
    #[schemars(
        description = "Airline IATA/ICAO code or name for in-town check-in, e.g. CX, CPA or Cathay Pacific"
    )]
    airline: Option<String>,
    #[schemars(
        description = "Airport bus route for airport-bus mode, e.g. A11; omit for all routes. Live ETAs are returned only for a single route."
    )]
    route: Option<String>,
    #[schemars(
        description = "Flight departure time in Hong Kong time, HH:MM, for trip mode (required there)"
    )]
    time: Option<String>,
    #[schemars(
        description = "Flight date as YYYY-MM-DD or today/yesterday/tomorrow for trip mode. Defaults to today."
    )]
    date: Option<String>,
    #[schemars(description = "Departure terminal for trip mode, shown for context only, e.g. T1")]
    terminal: Option<String>,
    #[schemars(
        description = "Extra minutes on top of the 90-minute check-in cutoff for trip mode. Default 0."
    )]
    buffer_minutes: Option<u32>,
    #[schemars(description = "Skip live bus ETA lookups in airport-bus mode")]
    no_live: Option<bool>,
}

fn mcp_error(error: impl std::fmt::Display) -> ErrorData {
    ErrorData::internal_error(error.to_string(), None)
}

fn direction_arg(value: Option<&str>, default: Direction) -> Result<Direction, ErrorData> {
    match value {
        Some(value) => Direction::parse(value).ok_or_else(|| {
            mcp_error(format!(
                "unknown direction '{value}'; use departure or arrival"
            ))
        }),
        None => Ok(default),
    }
}

fn optional_direction(value: Option<&str>) -> Result<Option<Direction>, ErrorData> {
    match value {
        Some(value) => direction_arg(Some(value), Direction::Departure).map(Some),
        None => Ok(None),
    }
}

fn flights_payload(
    date: NaiveDate,
    direction: String,
    last_updated: Option<String>,
    flights: Vec<Flight>,
    extra: serde_json::Value,
) -> String {
    let mut payload = json!({
        "date": date.to_string(),
        "direction": direction,
        "lastUpdated": last_updated,
        "count": flights.len(),
        "flights": flights,
    });
    if let (Some(object), Some(extra)) = (payload.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            object.insert(key.clone(), value.clone());
        }
    }
    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
}

#[tool_router]
impl HkiaServer {
    pub fn new(
        client: Arc<Client>,
        db_path: Option<&Path>,
        config_path: Option<&Path>,
        keep_days: i64,
    ) -> Result<Self> {
        let store = Arc::new(match db_path {
            Some(path) => Store::open(path)?,
            None => Store::open_default()?,
        });
        let _ = store.prune(keep_days);
        Ok(Self {
            client,
            fresh: Arc::new(Client::new(Duration::ZERO)?),
            store,
            weather: Arc::new(WeatherClient::new()?),
            access: Arc::new(access::AccessClient::new(Duration::from_secs(20))?),
            config_path: config_path.map(Path::to_path_buf),
            subscriptions: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn load_config(&self) -> Result<Config, ErrorData> {
        match &self.config_path {
            Some(path) => Config::load_from(path),
            None => Config::load(),
        }
        .map_err(mcp_error)
    }

    #[tool(
        description = "List live Hong Kong International Airport (HKG) departures or arrivals for a date, with scheduled time, estimated/actual time, delay in minutes, terminal, gate/stand, check-in aisle or baggage belt, and cancellation status.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn list_flights(
        &self,
        Parameters(args): Parameters<ListFlightsArgs>,
    ) -> Result<String, ErrorData> {
        let direction = direction_arg(args.direction.as_deref(), Direction::Departure)?;
        let date = api::resolve_date(args.date.as_deref()).map_err(mcp_error)?;
        let cargo = args.cargo.unwrap_or(false);
        let lang = args.lang.as_deref().unwrap_or("en");
        let board = self
            .client
            .board(date, direction, cargo, lang)
            .await
            .map_err(mcp_error)?;

        let sort = match args.sort.as_deref() {
            Some(value) => {
                SortKey::parse(value).ok_or_else(|| mcp_error(format!("unknown sort '{value}'")))?
            }
            None => SortKey::Scheduled,
        };
        let filter = FlightFilter {
            airport: args.airport,
            airline: args.airline,
            terminal: args.terminal,
            state: args.status,
            min_delay: args.delayed_over,
            sort,
            limit: args.limit.unwrap_or(50),
            ..FlightFilter::default()
        };
        let flights = filter.apply(&board.flights);
        let total = board.flights.len();
        Ok(flights_payload(
            date,
            direction.as_str().to_string(),
            board.last_updated.clone(),
            flights,
            json!({ "totalOnBoard": total }),
        ))
    }

    #[tool(
        description = "Look up a specific HKG flight by number (e.g. CX251) across departures and arrivals, including codeshare numbers, with live status, delay, gate and baggage information.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn search_flight(
        &self,
        Parameters(args): Parameters<SearchFlightArgs>,
    ) -> Result<String, ErrorData> {
        let date = api::resolve_date(args.date.as_deref()).map_err(mcp_error)?;
        let direction = optional_direction(args.direction.as_deref())?;
        let cargo = args.cargo.unwrap_or(false);
        let lang = args.lang.as_deref().unwrap_or("en");
        let (flights, last_updated) = fetch_flights(&self.client, date, direction, cargo, lang)
            .await
            .map_err(mcp_error)?;
        let filter = FlightFilter {
            flight: Some(args.flight_number.clone()),
            limit: 0,
            ..FlightFilter::default()
        };
        let matches = filter.apply(&flights);
        Ok(flights_payload(
            date,
            direction
                .map(|direction| direction.as_str().to_string())
                .unwrap_or_else(|| "both".to_string()),
            last_updated,
            matches,
            json!({ "flightNumber": args.flight_number }),
        ))
    }

    #[tool(
        description = "Get HKG flights that are currently delayed beyond a threshold, including computed delay minutes, scheduled and latest times, gate, terminal and baggage belt.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_delays(
        &self,
        Parameters(args): Parameters<DelaysArgs>,
    ) -> Result<String, ErrorData> {
        let date = api::resolve_date(args.date.as_deref()).map_err(mcp_error)?;
        let direction = optional_direction(args.direction.as_deref())?;
        let cargo = args.cargo.unwrap_or(false);
        let lang = args.lang.as_deref().unwrap_or("en");
        let minimum = args.min_delay_minutes.unwrap_or(15);
        let (flights, last_updated) = fetch_flights(&self.client, date, direction, cargo, lang)
            .await
            .map_err(mcp_error)?;
        let filter = FlightFilter {
            state: Some("delayed".to_string()),
            min_delay: Some(minimum),
            limit: args.limit.unwrap_or(100),
            ..FlightFilter::default()
        };
        let delayed = filter.apply(&flights);
        Ok(flights_payload(
            date,
            direction
                .map(|direction| direction.as_str().to_string())
                .unwrap_or_else(|| "both".to_string()),
            last_updated,
            delayed,
            json!({ "minDelayMinutes": minimum }),
        ))
    }

    #[tool(
        description = "Get real-time disruption alerts for HKG: cancellations and delays, with severity, route, latest times, gate and baggage belt, plus the live Airport Express delay flag and the runway in use. Use this for airport-wide disruption questions.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_alerts(
        &self,
        Parameters(args): Parameters<AlertsArgs>,
    ) -> Result<String, ErrorData> {
        let date = api::resolve_date(args.date.as_deref()).map_err(mcp_error)?;
        let direction = optional_direction(args.direction.as_deref())?;
        let cargo = args.cargo.unwrap_or(false);
        let lang = args.lang.as_deref().unwrap_or("en");
        let minimum = args.min_delay_minutes.unwrap_or(15);
        let include_cancelled = args.include_cancelled.unwrap_or(true);
        let (flights, last_updated) = fetch_flights(&self.client, date, direction, cargo, lang)
            .await
            .map_err(mcp_error)?;
        let alerts = build_alerts(&flights, minimum, include_cancelled);
        let limit = args.limit.unwrap_or(50);
        let total_alerts = alerts.len();
        let alerts = if limit == 0 {
            alerts
        } else {
            alerts.into_iter().take(limit).collect::<Vec<_>>()
        };
        let weather = if args.include_weather.unwrap_or(false) {
            self.weather.report(lang).await.ok()
        } else {
            None
        };
        let airport_express = if args.include_ael.unwrap_or(true) {
            self.access.ael_status().await.ok()
        } else {
            None
        };
        let runway = if args.include_runway.unwrap_or(true) {
            match runway::fetch().await {
                Ok(status) => {
                    let last_change = self
                        .store
                        .runway_history(1)
                        .ok()
                        .and_then(|changes| changes.into_iter().next());
                    runway::status_json(&status, last_change.as_ref()).ok()
                }
                Err(_) => None,
            }
        } else {
            None
        };
        Ok(serde_json::to_string_pretty(&json!({
            "date": date.to_string(),
            "direction": direction.map(|direction| direction.as_str()).unwrap_or("both"),
            "lastUpdated": last_updated,
            "minDelayMinutes": minimum,
            "includeCancelled": include_cancelled,
            "includeWeather": args.include_weather.unwrap_or(false),
            "totalAlerts": total_alerts,
            "count": alerts.len(),
            "alerts": alerts,
            "weather": weather,
            "airportExpress": airport_express,
            "runway": runway,
        }))
        .unwrap_or_else(|_| "{}".to_string()))
    }

    #[tool(
        description = "Compute on-time performance for HKG: totals, cancellations, delayed counts, average and maximum delay, on-time percentage, and per-hour breakdown.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_stats(
        &self,
        Parameters(args): Parameters<StatsArgs>,
    ) -> Result<String, ErrorData> {
        let date = api::resolve_date(args.date.as_deref()).map_err(mcp_error)?;
        let direction = optional_direction(args.direction.as_deref())?;
        let cargo = args.cargo.unwrap_or(false);
        let lang = args.lang.as_deref().unwrap_or("en");
        let (flights, last_updated) = fetch_flights(&self.client, date, direction, cargo, lang)
            .await
            .map_err(mcp_error)?;
        let stats = compute_stats(&flights);
        Ok(serde_json::to_string_pretty(&json!({
            "date": date.to_string(),
            "direction": direction.map(|direction| direction.as_str()).unwrap_or("both"),
            "lastUpdated": last_updated,
            "stats": stats,
        }))
        .unwrap_or_else(|_| "{}".to_string()))
    }

    #[tool(
        description = "Get disruptions filtered to the user's local watchlist (flights, airports or airlines), with optional Hong Kong Observatory weather context.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_watchlist_alerts(
        &self,
        Parameters(args): Parameters<WatchlistAlertsArgs>,
    ) -> Result<String, ErrorData> {
        let config = self.load_config()?;
        if config.watchlist.is_empty() {
            return Err(mcp_error(
                "watchlist is empty; add flights, airports or airlines with `hkia watchlist add`",
            ));
        }
        let date = api::resolve_date(args.date.as_deref()).map_err(mcp_error)?;
        let direction = optional_direction(args.direction.as_deref())?;
        let lang = "en";
        let (flights, last_updated) = fetch_flights(&self.client, date, direction, false, lang)
            .await
            .map_err(mcp_error)?;
        let filtered = config.watchlist.filter(&flights);
        let minimum = args
            .min_delay_minutes
            .unwrap_or_else(|| config.watchlist.min_delay());
        let include_cancelled = args
            .include_cancelled
            .unwrap_or_else(|| config.watchlist.include_cancelled());
        let mut alerts = build_alerts(&filtered, minimum, include_cancelled);
        let total = alerts.len();
        let limit = args.limit.unwrap_or(50);
        if limit > 0 {
            alerts.truncate(limit);
        }
        let weather = if args.include_weather.unwrap_or(false) {
            self.weather.report("en").await.ok()
        } else {
            None
        };
        let now = api::hk_now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        let _ = self.store.record(&now, &filtered, minimum);
        Ok(serde_json::to_string_pretty(&json!({
            "date": date.to_string(),
            "direction": direction.map(|direction| direction.as_str()).unwrap_or("both"),
            "lastUpdated": last_updated,
            "watchlist": config.watchlist,
            "minDelayMinutes": minimum,
            "includeCancelled": include_cancelled,
            "includeWeather": args.include_weather.unwrap_or(false),
            "totalAlerts": total,
            "count": alerts.len(),
            "alerts": alerts,
            "weather": weather,
        }))
        .unwrap_or_else(|_| "{}".to_string()))
    }

    #[tool(
        description = "Get the locally observed status/gate/baggage timeline for a flight. Call this after alerts, watch, or a previous history read has stored observations; the first call establishes a baseline.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_flight_history(
        &self,
        Parameters(args): Parameters<FlightHistoryArgs>,
    ) -> Result<String, ErrorData> {
        let date = api::resolve_date(args.date.as_deref()).map_err(mcp_error)?;
        let cargo = args.cargo.unwrap_or(false);
        let lang = args.lang.as_deref().unwrap_or("en");
        let (flights, last_updated) = fetch_flights(&self.client, date, None, cargo, lang)
            .await
            .map_err(mcp_error)?;
        let now = api::hk_now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        self.store.record(&now, &flights, 15).map_err(mcp_error)?;

        let filter = FlightFilter {
            flight: Some(args.flight_number.clone()),
            limit: 0,
            ..FlightFilter::default()
        };
        let matches = filter.apply(&flights);
        let limit = args.limit.unwrap_or(100);
        let mut by_id: HashMap<i64, StoredEvent> = HashMap::new();
        for flight in &matches {
            for event in self
                .store
                .events_for_flight(&flight.flight_number, Some(&date.to_string()), limit)
                .map_err(mcp_error)?
            {
                by_id.insert(event.id, event);
            }
        }
        for event in self
            .store
            .events_for_flight(&args.flight_number, Some(&date.to_string()), limit)
            .map_err(mcp_error)?
        {
            by_id.insert(event.id, event);
        }
        let mut events: Vec<StoredEvent> = by_id.into_values().collect();
        events.sort_by(|left, right| {
            left.observed_at
                .cmp(&right.observed_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        if events.len() > limit {
            events = events.split_off(events.len() - limit);
        }
        Ok(serde_json::to_string_pretty(&json!({
            "date": date.to_string(),
            "flightNumber": args.flight_number,
            "lastUpdated": last_updated,
            "matches": matches,
            "count": events.len(),
            "events": events,
        }))
        .unwrap_or_else(|_| "{}".to_string()))
    }

    #[tool(
        description = "Compute HKG on-time performance over a historical date range (up to 91 days back), with daily, airline, route, hour and weekday breakdowns.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_historical_stats(
        &self,
        Parameters(args): Parameters<HistoricalStatsArgs>,
    ) -> Result<String, ErrorData> {
        let from = api::resolve_date(Some(args.from.as_str())).map_err(mcp_error)?;
        let to = api::resolve_date(args.to.as_deref()).map_err(mcp_error)?;
        let direction = optional_direction(args.direction.as_deref())?;
        let report = crate::analytics::range_report(
            &self.client,
            from,
            to,
            direction,
            args.cargo.unwrap_or(false),
            args.lang.as_deref().unwrap_or("en"),
        )
        .await
        .map_err(mcp_error)?;
        let mut value = serde_json::to_value(&report).map_err(mcp_error)?;
        let limit = args.limit.unwrap_or(25).max(1);
        if let Some(object) = value.as_object_mut() {
            for key in ["by_day", "by_airline", "by_route", "by_weekday", "by_hour"] {
                if let Some(array) = object.get_mut(key).and_then(|value| value.as_array_mut()) {
                    array.truncate(limit);
                }
            }
            object.insert("group_by".to_string(), json!(args.group_by));
        }
        Ok(serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_string()))
    }

    #[tool(
        description = "Long-poll for new recorded HKG flight changes. Returns when an event newer than `after` appears or the timeout expires. Use the returned timestamp as the next `after` value.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn wait_for_changes(
        &self,
        Parameters(args): Parameters<WaitForChangesArgs>,
    ) -> Result<String, ErrorData> {
        let after = match args.after.as_deref() {
            Some(value) => chrono::DateTime::parse_from_rfc3339(value)
                .map(|value| {
                    value
                        .with_timezone(&api::hk_offset())
                        .to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
                })
                .map_err(|_| mcp_error("after must be an RFC 3339 timestamp"))?,
            None => (api::hk_now() - chrono::Duration::seconds(1))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
        };
        let date = api::resolve_date(args.date.as_deref()).map_err(mcp_error)?;
        let direction = optional_direction(args.direction.as_deref())?;
        let minimum = args.min_delay_minutes.unwrap_or(15);
        let timeout = args.timeout_seconds.unwrap_or(30).clamp(1, 120);
        let watchlist = if args.watchlist_only.unwrap_or(false) {
            let config = self.load_config()?;
            if config.watchlist.is_empty() {
                return Err(mcp_error("watchlist is empty"));
            }
            Some(config.watchlist)
        } else {
            None
        };
        let deadline = Instant::now() + Duration::from_secs(timeout);

        loop {
            let (flights, last_updated) = fetch_flights(
                &self.fresh,
                date,
                direction,
                args.cargo.unwrap_or(false),
                "en",
            )
            .await
            .map_err(mcp_error)?;
            let current = match &watchlist {
                Some(watchlist) => watchlist.filter(&flights),
                None => flights.clone(),
            };
            let now = api::hk_now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
            self.store
                .record(&now, &current, minimum)
                .map_err(mcp_error)?;
            let events = self
                .store
                .events_since(&after, false, 100)
                .map_err(mcp_error)?;
            if !events.is_empty() {
                return Ok(serde_json::to_string_pretty(&json!({
                    "after": after,
                    "timestamp": now,
                    "timeout": false,
                    "lastUpdated": last_updated,
                    "count": events.len(),
                    "events": events,
                }))
                .unwrap_or_else(|_| "{}".to_string()));
            }
            if Instant::now() >= deadline {
                return Ok(serde_json::to_string_pretty(&json!({
                    "after": after,
                    "timestamp": now,
                    "timeout": true,
                    "lastUpdated": last_updated,
                    "count": 0,
                    "events": [],
                }))
                .unwrap_or_else(|_| "{}".to_string()));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            tokio::time::sleep(Duration::from_secs(remaining.as_secs().clamp(1, 5))).await;
        }
    }

    #[tool(
        description = "Get current Hong Kong Observatory weather warnings as operational context for airport disruption questions.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_weather(
        &self,
        Parameters(args): Parameters<WeatherArgs>,
    ) -> Result<String, ErrorData> {
        let report = self
            .weather
            .report(args.lang.as_deref().unwrap_or("en"))
            .await
            .map_err(mcp_error)?;
        Ok(serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string()))
    }

    #[tool(
        description = "Get the runway in use at HKG from the official CAD ATIS, with the current airport wind and computed head/tailwind and crosswind for the arrival runway. Use for questions about which direction aircraft are landing or departing from, or aircraft noise near the airport.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_runway_status(&self) -> Result<String, ErrorData> {
        let status = runway::fetch().await.map_err(mcp_error)?;
        let last_change = self
            .store
            .runway_history(1)
            .ok()
            .and_then(|changes| changes.into_iter().next());
        let value = runway::status_json(&status, last_change.as_ref()).map_err(mcp_error)?;
        Ok(serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_string()))
    }

    #[tool(
        description = "Get the runway switches observed locally while `hkia watch` was running, oldest first, with the arrival/departure runway pair and when each was seen. `limit` keeps the most recent N (default 20); `daily` groups them by local date with switch counts and first/last runway. This is a local observation log, not an official record; use get_runway_status for the runway in use now.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_runway_history(
        &self,
        Parameters(args): Parameters<RunwayHistoryArgs>,
    ) -> Result<String, ErrorData> {
        let limit = args.limit.unwrap_or(20);
        let payload = if args.daily.unwrap_or(false) {
            let days = self.store.runway_daily(limit).map_err(mcp_error)?;
            json!({ "count": days.len(), "days": days })
        } else {
            let changes = self.store.runway_history(limit).map_err(mcp_error)?;
            json!({ "count": changes.len(), "changes": changes })
        };
        Ok(serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string()))
    }

    #[tool(
        description = "Get airport access for HKG: live Airport Express trains and delay status, dated MTR in-town check-in hours for an airline, dated HKIA A-route bus windows and fares with live operator ETAs for a single route, or the latest Airport Express departure for a flight (mode=trip with time, station, date, airline, buffer_minutes). Check-in, fare and bus facts carry checked_on and source fields; they are reference data, not live availability.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn get_airport_access(
        &self,
        Parameters(args): Parameters<AirportAccessArgs>,
    ) -> Result<String, ErrorData> {
        let mode = args.mode.trim().to_ascii_lowercase().replace('_', "-");
        match mode.as_str() {
            "airport-express" | "ael" | "express" => {
                let station = access::parse_station(args.station.as_deref().unwrap_or("HOK"))
                    .ok_or_else(|| {
                        mcp_error(format!(
                            "unknown AEL station '{}'; use HOK, KOW, TSY, AIR or AWE",
                            args.station.as_deref().unwrap_or("HOK")
                        ))
                    })?;
                let direction = match args.direction.as_deref() {
                    Some(value) => access::AelDirection::parse(value).ok_or_else(|| {
                        mcp_error(format!(
                            "unknown AEL direction '{value}'; use to-airport, from-airport or both"
                        ))
                    })?,
                    None => access::AelDirection::default_for(station),
                };
                let response = self
                    .access
                    .ael(station, direction)
                    .await
                    .map_err(mcp_error)?;
                Ok(serde_json::to_string_pretty(&response).unwrap_or_else(|_| "{}".to_string()))
            }
            "in-town-checkin" | "in-town-check-in" | "checkin" | "check-in" => {
                let airline = args
                    .airline
                    .as_deref()
                    .ok_or_else(|| mcp_error("airline is required for in-town check-in lookups"))?;
                let response = access::checkin(airline);
                Ok(serde_json::to_string_pretty(&response).unwrap_or_else(|_| "{}".to_string()))
            }
            "airport-express-status" | "ael-status" | "status" => {
                let status = self.access.ael_status().await.map_err(mcp_error)?;
                Ok(serde_json::to_string_pretty(&status).unwrap_or_else(|_| "{}".to_string()))
            }
            "airport-bus" | "bus" | "buses" => {
                let direction = match args.direction.as_deref() {
                    Some(value) => access::BusDirection::parse(value).ok_or_else(|| {
                        mcp_error(format!(
                            "unknown bus direction '{value}'; use to-airport, from-airport or both"
                        ))
                    })?,
                    None => access::BusDirection::Both,
                };
                let mut response = access::bus_with_direction(args.route.as_deref(), direction)
                    .map_err(mcp_error)?;
                if args.route.is_some() && !args.no_live.unwrap_or(false) {
                    for route in response.routes.clone() {
                        response
                            .live
                            .extend(self.access.bus_live(&route, direction).await);
                    }
                }
                Ok(serde_json::to_string_pretty(&response).unwrap_or_else(|_| "{}".to_string()))
            }
            "trip" | "trip-planner" | "plan" => {
                let time = args
                    .time
                    .as_deref()
                    .ok_or_else(|| mcp_error("time (HH:MM) is required for trip mode"))?;
                let time = access::parse_time(time).map_err(mcp_error)?;
                let station = access::parse_station(args.station.as_deref().unwrap_or("HOK"))
                    .ok_or_else(|| {
                        mcp_error(format!(
                            "unknown AEL station '{}'; use HOK, KOW or TSY",
                            args.station.as_deref().unwrap_or("HOK")
                        ))
                    })?;
                let date = api::resolve_date(args.date.as_deref()).map_err(mcp_error)?;
                let trip = access::plan_ael_trip(
                    station,
                    args.airline.as_deref(),
                    date,
                    time,
                    args.terminal.clone(),
                    args.buffer_minutes.unwrap_or(0),
                    api::hk_now(),
                )
                .map_err(mcp_error)?;
                Ok(serde_json::to_string_pretty(&trip).unwrap_or_else(|_| "{}".to_string()))
            }
            other => Err(mcp_error(format!(
                "unknown access mode '{other}'; use airport-express, airport-express-status, in-town-checkin, airport-bus or trip"
            ))),
        }
    }
}

impl HkiaServer {
    async fn resource_text(&self, uri: &str) -> Result<String, ErrorData> {
        let path = uri
            .strip_prefix("hkia://")
            .ok_or_else(|| mcp_error(format!("unsupported resource URI: {uri}")))?;
        let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        match parts.as_slice() {
            ["board", date, direction] => {
                let date = api::resolve_date(Some(date)).map_err(mcp_error)?;
                let direction = Direction::parse(direction)
                    .ok_or_else(|| mcp_error(format!("unknown board direction: {direction}")))?;
                let board = self
                    .client
                    .board(date, direction, false, "en")
                    .await
                    .map_err(mcp_error)?;
                Ok(serde_json::to_string_pretty(&board).unwrap_or_else(|_| "{}".to_string()))
            }
            ["alerts", date] => {
                let date = api::resolve_date(Some(date)).map_err(mcp_error)?;
                let (flights, last_updated) = fetch_flights(&self.client, date, None, false, "en")
                    .await
                    .map_err(mcp_error)?;
                let alerts = build_alerts(&flights, 15, true);
                Ok(serde_json::to_string_pretty(&json!({
                    "date": date.to_string(),
                    "lastUpdated": last_updated,
                    "count": alerts.len(),
                    "alerts": alerts,
                }))
                .unwrap_or_else(|_| "{}".to_string()))
            }
            ["access", "ael", "status"] => {
                let status = self.access.ael_status().await.map_err(mcp_error)?;
                Ok(serde_json::to_string_pretty(&status).unwrap_or_else(|_| "{}".to_string()))
            }
            ["access", "ael", station] => {
                let station = access::parse_station(station).ok_or_else(|| {
                    mcp_error(format!(
                        "unknown AEL station '{station}'; use HOK, KOW, TSY, AIR or AWE"
                    ))
                })?;
                let response = self
                    .access
                    .ael(station, access::AelDirection::default_for(station))
                    .await
                    .map_err(mcp_error)?;
                Ok(serde_json::to_string_pretty(&response).unwrap_or_else(|_| "{}".to_string()))
            }
            ["access", "checkin", airline] => {
                let response = access::checkin(airline);
                Ok(serde_json::to_string_pretty(&response).unwrap_or_else(|_| "{}".to_string()))
            }
            ["runway", "history"] => {
                let changes = self.store.runway_history(20).map_err(mcp_error)?;
                Ok(serde_json::to_string_pretty(&json!({
                    "count": changes.len(),
                    "changes": changes,
                }))
                .unwrap_or_else(|_| "{}".to_string()))
            }
            ["runway", "status"] => {
                let status = runway::fetch().await.map_err(mcp_error)?;
                let last_change = self
                    .store
                    .runway_history(1)
                    .ok()
                    .and_then(|changes| changes.into_iter().next());
                let value =
                    runway::status_json(&status, last_change.as_ref()).map_err(mcp_error)?;
                Ok(serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_string()))
            }
            ["access", "bus", route] => {
                let direction = access::BusDirection::Both;
                let mut response =
                    access::bus_with_direction(Some(route), direction).map_err(mcp_error)?;
                for route in response.routes.clone() {
                    response
                        .live
                        .extend(self.access.bus_live(&route, direction).await);
                }
                Ok(serde_json::to_string_pretty(&response).unwrap_or_else(|_| "{}".to_string()))
            }
            _ => Err(mcp_error(format!("unknown resource URI: {uri}"))),
        }
    }
}

#[tool_handler(
    name = "hkia",
    version = "0.1.0",
    instructions = "Live Hong Kong International Airport (HKG) flight data. All times are Hong Kong time (UTC+8). Delay minutes are computed from the airport's scheduled time versus the published estimated or actual time; a flight is delayed at 15 minutes or more. The feed is public and rate-friendly, but responses are cached for a short period."
)]
impl ServerHandler for HkiaServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_resources_subscribe()
                .build(),
        )
        .with_server_info(Implementation::new("hkia", "0.1.0"))
        .with_instructions(
            "Live Hong Kong International Airport (HKG) flight data. All times are Hong Kong time (UTC+8). Resources: hkia://board/today/departures, hkia://board/today/arrivals, hkia://alerts/today, hkia://access/ael/status, hkia://access/ael/HOK, hkia://access/checkin/CX, hkia://access/bus/A11, hkia://runway/status, hkia://runway/history.",
        )
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let resources = vec![
            Resource::new("hkia://board/today/departures", "HKG departures today")
                .with_description("Live departure board, refreshed when read")
                .with_mime_type("application/json"),
            Resource::new("hkia://board/today/arrivals", "HKG arrivals today")
                .with_description("Live arrival board, refreshed when read")
                .with_mime_type("application/json"),
            Resource::new("hkia://alerts/today", "HKG disruption alerts today")
                .with_description("Cancellations and 15+ minute delays across both boards")
                .with_mime_type("application/json"),
            Resource::new("hkia://access/ael/status", "Airport Express line status")
                .with_description("MTR Next Train delay flag for HOK and AIR")
                .with_mime_type("application/json"),
            Resource::new("hkia://access/ael/HOK", "Airport Express at HOK")
                .with_description(
                    "Replace HOK with KOW, TSY, AIR or AWE for live departures, fares and journey times",
                )
                .with_mime_type("application/json"),
            Resource::new("hkia://access/checkin/CX", "In-town check-in for CX")
                .with_description(
                    "Replace CX with an airline IATA/ICAO code for dated MTR check-in hours",
                )
                .with_mime_type("application/json"),
            Resource::new("hkia://runway/status", "Runway in use at HKG")
                .with_description(
                    "Official CAD ATIS arrival and departure runway with airport wind",
                )
                .with_mime_type("application/json"),
            Resource::new("hkia://runway/history", "Observed runway switches")
                .with_description(
                    "Locally observed arrival/departure runway changes, last 20 (from watch)",
                )
                .with_mime_type("application/json"),
            Resource::new("hkia://access/bus/A11", "Airport bus A11")
                .with_description(
                    "Replace A11 with an A-route for dated windows, fares and live ETAs",
                )
                .with_mime_type("application/json"),
        ];
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let text = self.resource_text(&request.uri).await?;
        Ok(ReadResourceResult::new(vec![
            ResourceContents::text(text, request.uri).with_mime_type("application/json"),
        ])
        .into())
    }

    #[allow(deprecated)]
    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<(), ErrorData> {
        self.resource_text(&request.uri).await?;
        {
            let mut subscriptions = self
                .subscriptions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            subscriptions.retain(|_, handle| !handle.is_finished());
            if !subscriptions.contains_key(&request.uri) && subscriptions.len() >= MAX_SUBSCRIPTIONS
            {
                return Err(ErrorData::invalid_params(
                    format!("maximum concurrent subscriptions ({MAX_SUBSCRIPTIONS}) reached"),
                    None,
                ));
            }
        }
        let uri = request.uri.clone();
        let peer = context.peer.clone();
        let server = self.clone();
        let handle = tokio::spawn(async move {
            let mut previous = String::new();
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let Ok(text) = server.resource_text(&uri).await else {
                    continue;
                };
                if !previous.is_empty() && previous != text {
                    let notification = ServerNotification::ResourceUpdatedNotification(
                        ResourceUpdatedNotification::new(ResourceUpdatedNotificationParam::new(
                            uri.clone(),
                        )),
                    );
                    if peer.send_notification(notification).await.is_err() {
                        break;
                    }
                }
                previous = text;
            }
        });
        let mut subscriptions = self
            .subscriptions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        subscriptions.retain(|_, h| !h.is_finished());
        if !subscriptions.contains_key(&request.uri) && subscriptions.len() >= MAX_SUBSCRIPTIONS {
            handle.abort();
            return Err(ErrorData::invalid_params(
                format!("maximum concurrent subscriptions ({MAX_SUBSCRIPTIONS}) reached"),
                None,
            ));
        }
        if let Some(old) = subscriptions.insert(request.uri, handle) {
            old.abort();
        }
        Ok(())
    }

    #[allow(deprecated)]
    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<(), ErrorData> {
        let mut subscriptions = self
            .subscriptions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(handle) = subscriptions.remove(&request.uri) {
            handle.abort();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(extract_bearer_token("Bearer "), None);
        assert_eq!(extract_bearer_token("Basic abc"), None);
        assert_eq!(extract_bearer_token("Bearersecret"), None);
    }

    #[test]
    fn enforces_non_loopback_bind_auth_policy() {
        assert!(ensure_bind_auth_policy("127.0.0.1", false, false).is_ok());
        assert!(ensure_bind_auth_policy("::1", false, false).is_ok());
        assert!(ensure_bind_auth_policy("localhost", false, false).is_ok());
        assert!(ensure_bind_auth_policy("0.0.0.0", false, false).is_err());
        assert!(ensure_bind_auth_policy("::", false, false).is_err());
        assert!(ensure_bind_auth_policy("192.168.1.5", false, false).is_err());
        assert!(ensure_bind_auth_policy("0.0.0.0", true, false).is_ok());
        assert!(ensure_bind_auth_policy("0.0.0.0", false, true).is_ok());
    }

    #[test]
    fn validates_strict_origins() {
        let origins = build_origin_config(
            &["https://app.example.com".to_string()],
            Some("https://admin.example.com:8443"),
        );
        assert!(origins.is_allowed("http://localhost"));
        assert!(origins.is_allowed("http://localhost:3000"));
        assert!(origins.is_allowed("http://127.0.0.1:8787"));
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
    async fn origin_and_auth_middleware_enforce_security() {
        let origins = build_origin_config(&["https://allowed.example".to_string()], None);
        let auth = AuthConfig {
            key: Some("top-secret".to_string()),
        };
        let app = Router::new()
            .route("/mcp", post(|| async { "ok" }))
            .layer(middleware::from_fn_with_state(auth, require_auth))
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

        // Foreign Origin rejected with 403 even on OPTIONS or with valid key.
        let resp = client
            .post(&url)
            .header("Origin", "https://evil.example")
            .header("Authorization", "Bearer top-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(resp.headers().get("access-control-allow-origin").is_none());

        // Missing auth rejected with 401 when Origin is absent.
        let resp = client.post(&url).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Case-insensitive bearer with whitespace accepted.
        let resp = client
            .post(&url)
            .header("Origin", "https://allowed.example")
            .header("Authorization", "bearer   top-secret  ")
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

        // Oversized body (> 2 MiB) rejected with 413.
        // Send headers via raw TCP so the client can read the early 413 response
        // without racing against writing 2 MiB into a closed loopback socket.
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
}
