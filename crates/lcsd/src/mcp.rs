//! MCP server for LCSD facilities, pools, beaches, parks and bookings.
//!
//! Hand-rolled JSON-RPC 2.0 over stdio, plus a stateless streamable-HTTP transport.
//! `tools/list` answers with no credentials and no network call; a failing tool
//! returns `isError: true` inside a successful result rather than a protocol error,
//! so an LCSD outage never looks like a broken server.

#[cfg(feature = "native")]
use std::net::IpAddr;
#[cfg(feature = "native")]
use std::sync::Arc;
#[cfg(feature = "native")]
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
#[cfg(feature = "native")]
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
#[cfg(feature = "native")]
use tokio::net::TcpStream;
#[cfg(feature = "native")]
use tokio::sync::Semaphore;

use crate::api::{self, Client, HttpBackend};
use crate::catalogue::{self, Group};
use crate::model::{Lang, Origin};
use crate::queries::{self, FacilityFilter, ProgrammeFilter};
use crate::render;

#[cfg(feature = "native")]
const MAX_HEADER_BYTES: usize = 16 * 1024;
#[cfg(feature = "native")]
const MAX_BODY_BYTES: usize = 1024 * 1024;
pub const MAX_STDIO_LINE_BYTES: usize = 2 * 1024 * 1024;
#[cfg(feature = "native")]
const MAX_CONCURRENT_CONNECTIONS: usize = 64;
#[cfg(feature = "native")]
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(feature = "native")]
const HTTP_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(feature = "native")]
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

pub const PROTOCOL_VERSION: &str = "2025-06-18";
const SUPPORTED_VERSIONS: [&str; 2] = ["2025-06-18", "2024-11-05"];
pub const SERVER_NAME: &str = "hongkong-lcsd-skill";

/// Configuration for the HTTP MCP server.
#[derive(Debug, Clone, Default)]
pub struct HttpOptions {
    pub token: Option<String>,
    pub allow_unauthenticated: bool,
    pub allowed_origins: Vec<String>,
}

/// Parse a comma-separated list of allowed origins (from `--allowed-origins` or `MCP_ALLOWED_ORIGINS`).
pub fn parse_allowed_origins(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

/// Returns true for truthy environment flag values (`1`, `true`, `yes`, `on`).
pub fn env_flag_truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

#[cfg(feature = "native")]
#[derive(Debug, PartialEq, Eq)]
enum BoundedLine {
    Eof,
    Line(String),
    TooLong,
}

#[cfg(feature = "native")]
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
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
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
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
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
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

/// Serve MCP over stdio until EOF.
#[cfg(feature = "native")]
pub async fn serve(client: Client) -> Result<()> {
    let mut reader = tokio::io::BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();
    eprintln!("hklcsd MCP server listening on stdio");
    loop {
        let line = match read_bounded_line(&mut reader, MAX_STDIO_LINE_BYTES).await? {
            BoundedLine::Eof => break,
            BoundedLine::TooLong => {
                let response = error_response(
                    None,
                    -32600,
                    &format!("invalid request: line exceeds {MAX_STDIO_LINE_BYTES} bytes"),
                );
                let mut out = serde_json::to_string(&response)?;
                out.push('\n');
                stdout.write_all(out.as_bytes()).await?;
                stdout.flush().await?;
                continue;
            }
            BoundedLine::Line(line) => line,
        };
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(&line) {
            Ok(value) => dispatch(&client, &value).await,
            Err(error) => Some(error_response(
                None,
                -32700,
                &format!("parse error: {error}"),
            )),
        };
        if let Some(response) = response {
            let mut out = serde_json::to_string(&response)?;
            out.push('\n');
            stdout.write_all(out.as_bytes()).await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

/// Blocking entry point that builds the runtime at the top level.
///
/// Building it inside an async context would panic with "Cannot start a runtime
/// from within a runtime", which is a real MCP failure mode.
#[cfg(feature = "native")]
pub fn serve_blocking(client: Client) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(serve(client))
}

/// Serve MCP's streamable HTTP transport at `POST /mcp` and health probe at `GET /health`.
#[cfg(feature = "native")]
pub async fn serve_http(client: Client, address: &str, token: Option<String>) -> Result<()> {
    serve_http_with_options(
        client,
        address,
        HttpOptions {
            token,
            ..HttpOptions::default()
        },
    )
    .await
}

/// Serve MCP's streamable HTTP transport with explicit security options.
#[cfg(feature = "native")]
pub async fn serve_http_with_options(
    client: Client,
    address: &str,
    options: HttpOptions,
) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .with_context(|| format!("binding the MCP HTTP server to {address}"))?;
    let local = listener.local_addr()?;
    if !local.ip().is_loopback() && options.token.is_none() && !options.allow_unauthenticated {
        bail!(
            "refusing to expose the MCP server on {local} without --api-key (or MCP_API_KEY / HK_LCSD_MCP_TOKEN); pass --allow-unauthenticated or set MCP_ALLOW_UNAUTHENTICATED=1 to override"
        );
    }
    let normalized_origins: Vec<ParsedOrigin> = options
        .allowed_origins
        .iter()
        .filter_map(|raw| parse_origin(raw))
        .collect();
    let config = Arc::new(HttpServerConfig {
        token: options.token,
        bind_is_loopback: local.ip().is_loopback(),
        allowed_origins: normalized_origins,
    });
    eprintln!("hklcsd MCP server listening on http://{local}/mcp (health: http://{local}/health)");
    let client = Arc::new(client);
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    loop {
        let permit = tokio::select! {
            _ = &mut shutdown => {
                eprintln!("hklcsd MCP server shutting down");
                break;
            }
            permit = semaphore.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            }
        };
        let accepted = tokio::select! {
            _ = &mut shutdown => {
                drop(permit);
                eprintln!("hklcsd MCP server shutting down");
                break;
            }
            accepted = listener.accept() => accepted,
        };
        let (stream, peer) = accepted.context("accepting an MCP HTTP connection")?;
        let client = Arc::clone(&client);
        let config = Arc::clone(&config);
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = handle_http(&client, stream, &config).await {
                eprintln!("hklcsd MCP HTTP {peer}: {error:#}");
            }
        });
    }
    let _ = tokio::time::timeout(
        SHUTDOWN_DRAIN_TIMEOUT,
        semaphore.acquire_many(MAX_CONCURRENT_CONNECTIONS as u32),
    )
    .await;
    Ok(())
}

#[cfg(feature = "native")]
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            let _ = signal.recv().await;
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

#[cfg(feature = "native")]
struct HttpServerConfig {
    token: Option<String>,
    bind_is_loopback: bool,
    allowed_origins: Vec<ParsedOrigin>,
}

#[cfg(feature = "native")]
struct HttpRequest {
    method: String,
    path: String,
    version: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[cfg(feature = "native")]
impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn header_count(&self, name: &str) -> usize {
        self.headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .count()
    }
}

#[cfg(feature = "native")]
enum HttpReadError {
    Closed,
    BadRequest(String),
    PayloadTooLarge(String),
    HeadersTooLarge,
}

#[cfg(feature = "native")]
async fn handle_http(
    client: &Client,
    mut stream: TcpStream,
    config: &HttpServerConfig,
) -> Result<()> {
    let request =
        match tokio::time::timeout(HTTP_READ_TIMEOUT, read_http_request(&mut stream)).await {
            Ok(Ok(request)) => request,
            Ok(Err(HttpReadError::Closed)) => return Ok(()),
            Err(_) => {
                let _ = respond_with_timeout(
                    &mut stream,
                    408,
                    "Request Timeout",
                    "text/plain; charset=utf-8",
                    b"request timed out\n",
                    &[],
                )
                .await;
                return Ok(());
            }
            Ok(Err(HttpReadError::HeadersTooLarge)) => {
                respond_with_timeout(
                    &mut stream,
                    431,
                    "Request Header Fields Too Large",
                    "text/plain; charset=utf-8",
                    b"request headers are too large\n",
                    &[],
                )
                .await?;
                return Ok(());
            }
            Ok(Err(HttpReadError::PayloadTooLarge(message))) => {
                respond_with_timeout(
                    &mut stream,
                    413,
                    "Payload Too Large",
                    "text/plain; charset=utf-8",
                    format!("{message}\n").as_bytes(),
                    &[],
                )
                .await?;
                return Ok(());
            }
            Ok(Err(HttpReadError::BadRequest(message))) => {
                respond_with_timeout(
                    &mut stream,
                    400,
                    "Bad Request",
                    "text/plain; charset=utf-8",
                    format!("{message}\n").as_bytes(),
                    &[],
                )
                .await?;
                return Ok(());
            }
        };

    if let Err((status, reason, message)) = validate_host(&request, config) {
        respond_with_timeout(
            &mut stream,
            status,
            reason,
            "text/plain; charset=utf-8",
            message.as_bytes(),
            &[],
        )
        .await?;
        return Ok(());
    }

    let origin = request.header("origin").map(str::to_string);
    if let Some(ref origin_value) = origin
        && !allowed_origin(origin_value, &config.allowed_origins)
    {
        respond_with_timeout(
            &mut stream,
            403,
            "Forbidden",
            "text/plain; charset=utf-8",
            b"origin is not allowed\n",
            &[],
        )
        .await?;
        return Ok(());
    }
    let cors: Vec<(&str, &str)> = match origin.as_deref() {
        None => Vec::new(),
        Some(origin_value) => vec![
            ("Access-Control-Allow-Origin", origin_value),
            ("Vary", "Origin"),
            (
                "Access-Control-Allow-Headers",
                "authorization, x-api-key, content-type, mcp-protocol-version",
            ),
        ],
    };

    if request.method == "OPTIONS" {
        let mut headers = cors.clone();
        headers.push(("Access-Control-Allow-Methods", "GET, POST, OPTIONS"));
        respond_with_timeout(
            &mut stream,
            204,
            "No Content",
            "text/plain; charset=utf-8",
            b"",
            &headers,
        )
        .await?;
        return Ok(());
    }
    if request.method == "GET" && request.path == "/health" {
        let body = json!({
            "status": "ok",
            "server": SERVER_NAME,
            "version": env!("CARGO_PKG_VERSION"),
        });
        respond_with_timeout(
            &mut stream,
            200,
            "OK",
            "application/json",
            serde_json::to_string(&body)?.as_bytes(),
            &cors,
        )
        .await?;
        return Ok(());
    }
    if request.method != "POST" {
        let mut headers = cors.clone();
        headers.push(("Allow", "GET, POST, OPTIONS"));
        respond_with_timeout(
            &mut stream,
            405,
            "Method Not Allowed",
            "text/plain; charset=utf-8",
            b"use POST /mcp for JSON-RPC or GET /health for liveness\n",
            &headers,
        )
        .await?;
        return Ok(());
    }
    if request.path != "/mcp" && request.path != "/" {
        respond_with_timeout(
            &mut stream,
            404,
            "Not Found",
            "text/plain; charset=utf-8",
            b"MCP is served at /mcp and health at /health\n",
            &cors,
        )
        .await?;
        return Ok(());
    }
    if let Some(token) = config.token.as_deref()
        && !auth_matches(
            request.header("authorization"),
            request.header("x-api-key"),
            token,
        )
    {
        let mut headers = cors.clone();
        headers.push(("WWW-Authenticate", "Bearer"));
        respond_with_timeout(
            &mut stream,
            401,
            "Unauthorized",
            "text/plain; charset=utf-8",
            b"a valid API key or bearer token is required\n",
            &headers,
        )
        .await?;
        return Ok(());
    }
    if let Some(version) = request.header("mcp-protocol-version")
        && !SUPPORTED_VERSIONS.contains(&version)
    {
        respond_with_timeout(
            &mut stream,
            400,
            "Bad Request",
            "text/plain; charset=utf-8",
            format!("unsupported MCP protocol version ({version})\n").as_bytes(),
            &cors,
        )
        .await?;
        return Ok(());
    }

    let message: Value = match serde_json::from_slice(&request.body) {
        Ok(value) => value,
        Err(error) => {
            let response = error_response(None, -32700, &format!("parse error: {error}"));
            respond_with_timeout(
                &mut stream,
                200,
                "OK",
                "application/json",
                serde_json::to_string(&response)?.as_bytes(),
                &cors,
            )
            .await?;
            return Ok(());
        }
    };
    if message.is_array() {
        let response = error_response(
            None,
            -32600,
            "invalid request: JSON-RPC batches are not supported",
        );
        respond_with_timeout(
            &mut stream,
            200,
            "OK",
            "application/json",
            serde_json::to_string(&response)?.as_bytes(),
            &cors,
        )
        .await?;
        return Ok(());
    }

    match dispatch(client, &message).await {
        Some(response) => {
            respond_with_timeout(
                &mut stream,
                200,
                "OK",
                "application/json",
                serde_json::to_string(&response)?.as_bytes(),
                &cors,
            )
            .await?;
        }
        None => {
            respond_with_timeout(
                &mut stream,
                202,
                "Accepted",
                "text/plain; charset=utf-8",
                b"",
                &cors,
            )
            .await?;
        }
    }
    Ok(())
}

#[cfg(feature = "native")]
async fn read_http_request(
    stream: &mut TcpStream,
) -> std::result::Result<HttpRequest, HttpReadError> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];

    let header_end = loop {
        if let Some(position) = find_bytes(&buffer, b"\r\n\r\n") {
            break position;
        }
        if buffer.len() > MAX_HEADER_BYTES {
            return Err(HttpReadError::HeadersTooLarge);
        }
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|error| HttpReadError::BadRequest(format!("reading request: {error}")))?;
        if read == 0 {
            if buffer.is_empty() {
                return Err(HttpReadError::Closed);
            }
            return Err(HttpReadError::BadRequest(
                "connection closed before the request headers were complete".to_string(),
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
    };

    let headers_text = std::str::from_utf8(&buffer[..header_end])
        .map_err(|_| HttpReadError::BadRequest("request headers are not UTF-8".to_string()))?;
    let mut lines = headers_text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| HttpReadError::BadRequest("missing request line".to_string()))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| HttpReadError::BadRequest("missing method".to_string()))?
        .to_string();
    let target = parts
        .next()
        .ok_or_else(|| HttpReadError::BadRequest("missing path".to_string()))?;
    let version = parts
        .next()
        .ok_or_else(|| HttpReadError::BadRequest("missing HTTP version".to_string()))?
        .to_string();
    if parts.next().is_some() {
        return Err(HttpReadError::BadRequest(
            "malformed request line".to_string(),
        ));
    }
    let path = target.split('?').next().unwrap_or(target).to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| HttpReadError::BadRequest("malformed request header".to_string()))?;
        let name = name.trim();
        if name.is_empty() || name.bytes().any(|b| b.is_ascii_control() || b == b' ') {
            return Err(HttpReadError::BadRequest(
                "malformed request header name".to_string(),
            ));
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }
    if headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding"))
    {
        return Err(HttpReadError::BadRequest(
            "transfer-encoding is not supported".to_string(),
        ));
    }
    let content_lengths: Vec<&str> = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| value.as_str())
        .collect();
    if content_lengths.len() > 1 {
        return Err(HttpReadError::BadRequest(
            "multiple content-length headers are not allowed".to_string(),
        ));
    }
    let length: usize = match content_lengths.first() {
        Some(value) => {
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(HttpReadError::BadRequest(
                    "invalid content-length".to_string(),
                ));
            }
            value
                .parse::<usize>()
                .map_err(|_| HttpReadError::BadRequest("invalid content-length".to_string()))?
        }
        None => 0,
    };
    if length > MAX_BODY_BYTES {
        return Err(HttpReadError::PayloadTooLarge(
            "request body is too large".to_string(),
        ));
    }

    let mut body = buffer[header_end + 4..].to_vec();
    if body.len() > MAX_BODY_BYTES {
        return Err(HttpReadError::PayloadTooLarge(
            "request body is too large".to_string(),
        ));
    }
    while body.len() < length {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|error| HttpReadError::BadRequest(format!("reading request body: {error}")))?;
        if read == 0 {
            return Err(HttpReadError::BadRequest(
                "connection closed before the request body was complete".to_string(),
            ));
        }
        body.extend_from_slice(&chunk[..read]);
        if body.len() > MAX_BODY_BYTES {
            return Err(HttpReadError::PayloadTooLarge(
                "request body is too large".to_string(),
            ));
        }
    }
    body.truncate(length);

    Ok(HttpRequest {
        method,
        path,
        version,
        headers,
        body,
    })
}

#[cfg(feature = "native")]
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(feature = "native")]
fn constant_time_eq(provided: &[u8], expected: &[u8]) -> bool {
    if provided.len() != expected.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in provided.iter().zip(expected) {
        difference |= left ^ right;
    }
    difference == 0
}

#[cfg(feature = "native")]
fn bearer_matches(header: Option<&str>, token: &str) -> bool {
    let Some((scheme, value)) = header.and_then(|value| value.split_once(' ')) else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    constant_time_eq(value.trim().as_bytes(), token.as_bytes())
}

#[cfg(feature = "native")]
fn auth_matches(authorization: Option<&str>, api_key: Option<&str>, expected: &str) -> bool {
    if bearer_matches(authorization, expected) {
        return true;
    }
    api_key
        .map(str::trim)
        .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected.as_bytes()))
}

#[cfg(feature = "native")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedOrigin {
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
        if parts.next().is_some() {
            return None;
        }
        if raw_host.is_empty()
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
fn parse_origin(origin: &str) -> Option<ParsedOrigin> {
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

#[cfg(feature = "native")]
fn allowed_origin(origin: &str, extra_allowed: &[ParsedOrigin]) -> bool {
    let Some(parsed) = parse_origin(origin) else {
        return false;
    };
    if is_loopback_host(&parsed.host) {
        return true;
    }
    extra_allowed.contains(&parsed)
}

#[cfg(feature = "native")]
fn validate_host(
    request: &HttpRequest,
    config: &HttpServerConfig,
) -> std::result::Result<(), (u16, &'static str, &'static str)> {
    let host_count = request.header_count("host");
    if host_count > 1 {
        return Err((
            400,
            "Bad Request",
            "multiple Host headers are not allowed\n",
        ));
    }
    let Some(raw_host) = request.header("host") else {
        if request.version.eq_ignore_ascii_case("HTTP/1.1") {
            return Err((400, "Bad Request", "Host header is required\n"));
        }
        return Ok(());
    };
    let Some((host, _)) = parse_host_port(raw_host) else {
        return Err((400, "Bad Request", "invalid Host header\n"));
    };
    if config.bind_is_loopback
        && !is_loopback_host(&host)
        && !config
            .allowed_origins
            .iter()
            .any(|allowed| allowed.host == host)
    {
        return Err((403, "Forbidden", "host is not allowed\n"));
    }
    Ok(())
}

#[cfg(feature = "native")]
async fn respond_with_timeout(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    headers: &[(&str, &str)],
) -> Result<()> {
    tokio::time::timeout(
        HTTP_WRITE_TIMEOUT,
        respond(stream, status, reason, content_type, body, headers),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timed out writing HTTP response"))?
}

#[cfg(feature = "native")]
async fn respond(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    headers: &[(&str, &str)],
) -> Result<()> {
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n",
        body.len()
    );
    for (name, value) in headers {
        response.push_str(name);
        response.push_str(": ");
        response.push_str(value);
        response.push_str("\r\n");
    }
    response.push_str("\r\n");
    stream
        .write_all(response.as_bytes())
        .await
        .context("writing response headers")?;
    stream
        .write_all(body)
        .await
        .context("writing response body")?;
    stream.flush().await.context("flushing response")?;
    Ok(())
}

pub async fn dispatch<H: HttpBackend>(client: &Client<H>, request: &Value) -> Option<Value> {
    let id = request.get("id").cloned();
    let method = match request.get("method").and_then(Value::as_str) {
        Some(method) => method,
        None => {
            return Some(error_response(
                id,
                -32600,
                "invalid request: missing method",
            ));
        }
    };
    if method.starts_with("notifications/") {
        return None;
    }
    match method {
        "initialize" => Some(success(id, initialize(request.get("params")))),
        "ping" => Some(success(id, json!({}))),
        "tools/list" => Some(success(id, tools())),
        "tools/call" => Some(call(client, id, request.get("params")).await),
        other => Some(error_response(
            id,
            -32601,
            &format!("method not found: {other}"),
        )),
    }
}

fn initialize(params: Option<&Value>) -> Value {
    let requested = params
        .and_then(|value| value.get("protocolVersion"))
        .and_then(Value::as_str);
    let version = requested
        .filter(|value| SUPPORTED_VERSIONS.contains(value))
        .unwrap_or(PROTOCOL_VERSION);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": {
            "name": SERVER_NAME,
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

/// Every advertised tool, with its JSON Schema.
pub fn tools() -> Value {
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
    json!({ "tools": [
        {
            "name": "hk_lcsd_facilities",
            "description": "Search LCSD facilities by free text, district, group or layer: beaches, swimming pools, parks, barbecue sites, sports centres, pitches and courts, skateparks, pet gardens and the rest of the published layers. Returns name, district, address, coordinates, phone, opening hours and facilities. Pass lat/lon to rank by distance.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Free text matched against English and Chinese names, addresses and district."},
                    "district": {"type": "string", "description": "District substring, e.g. 'Sha Tin' or 'Wan Chai'."},
                    "group": {"type": "string", "enum": ["water", "parks", "sports", "community"], "description": "Broad grouping to search. Default: all layers."},
                    "layer": {"type": "string", "description": "One layer code, e.g. beaches, swimming-pools, bbqs, tc, sp. Use hk_lcsd_layers for the list."},
                    "has": {"type": "string", "description": "Only rows whose facilities or remarks mention this word, e.g. 'shower', 'shark prevention net'."},
                    "geocoded_only": {"type": "boolean", "description": "Only rows that carry coordinates."},
                    "lat": {"type": "number", "description": "Latitude to rank by distance."},
                    "lon": {"type": "number", "description": "Longitude to rank by distance."},
                    "limit": {"type": "integer", "minimum": 0, "description": "Maximum rows. Default 20; 0 means all."},
                    "lang": {"type": "string", "enum": ["en", "zh"], "description": "Output language for names. Default en."}
                }
            }
        },
        {
            "name": "hk_lcsd_layers",
            "description": "List the LCSD facility layers this server can query, with code, group and payload shape. Use it to pick a layer code for hk_lcsd_facilities.",
            "annotations": offline_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "group": {"type": "string", "enum": ["water", "parks", "sports", "community"], "description": "Restrict to one group."}
                }
            }
        },
        {
            "name": "hk_lcsd_venues",
            "description": "LCSD venues with official opening hours, phone, fax, email and page URL: beaches, pools, sports centres, major parks, libraries, museums, performance venues and district leisure services offices. Use for 'what time does X open'.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Venue name or address substring."},
                    "category": {"type": "string", "description": "Category substring, e.g. 'Beaches and Swimming Pools', 'Major Parks', 'Library'."},
                    "district": {"type": "string", "description": "District substring."},
                    "limit": {"type": "integer", "minimum": 0, "description": "Maximum rows. Default 20; 0 means all."},
                    "lang": {"type": "string", "enum": ["en", "zh"], "description": "Output language. Default en."}
                }
            }
        },
        {
            "name": "hk_lcsd_pools_live",
            "description": "Live admission figures for every LCSD public swimming pool: status (open/closed/annual maintenance), maximum capacity, current bathers, allowed admission and utilisation. Refetched on every call.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Pool or district substring."},
                    "district": {"type": "string", "description": "District substring, e.g. 'Wan Chai'."},
                    "open_only": {"type": "boolean", "description": "Only pools admitting swimmers now."},
                    "min_utilisation": {"type": "number", "description": "Minimum percent of capacity in use, e.g. 80 for 'nearly full'."},
                    "sort_by": {"type": "string", "enum": ["quietest", "busiest"], "description": "Order by utilisation: quietest first (default for 'where is it empty') or busiest first."},
                    "limit": {"type": "integer", "minimum": 0, "description": "Maximum rows; 0 means all. Applied after sorting."},
                    "lang": {"type": "string", "enum": ["en", "zh"], "description": "Output language. Default en."}
                }
            }
        },
        {
            "name": "hk_lcsd_pool_detail",
            "description": "Pool facilities, dimensions and depths, barrier-free access, winter opening sessions and the weekly cleansing weekday for LCSD public pools, optionally for one district.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Pool name substring, e.g. 'Kennedy Town'."},
                    "district": {"type": "string", "description": "District name; limits the fetch to that pool page."}
                }
            }
        },
        {
            "name": "hk_lcsd_beach_quality",
            "description": "EPD beach water quality grading for every graded beach, with an advisory block for beaches rated Poor or Very Poor. Grades come from the official weekly grading feed.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Beach name substring."},
                    "advisory_only": {"type": "boolean", "description": "Only beaches graded Poor or worse."},
                    "lang": {"type": "string", "enum": ["en", "zh"], "description": "Output language. Default en."}
                }
            }
        },
        {
            "name": "hk_lcsd_beach_history",
            "description": "One beach's sampling history for the current year: every sampling date with its grade and E. coli count per 100 ml, plus the year-to-date tally. Use code from hk_lcsd_beach_quality (e.g. CAS, CW2) or a beach name.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "beach": {"type": "string", "description": "Beach name or EPD report code, e.g. 'Repulse Bay' or 'REP'."},
                    "lang": {"type": "string", "enum": ["en", "zh"], "description": "Report language. Default en."}
                },
                "required": ["beach"]
            }
        },
        {
            "name": "hk_lcsd_bookings",
            "description": "Live free booking slots from SmartPLAY for tennis, badminton, basketball and volleyball: venue, district, date, session time and number of free courts.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sport": {"type": "string", "enum": ["tennis", "badminton", "basketball", "volleyball"], "description": "Sport feed. Default tennis."},
                    "district": {"type": "string", "description": "District substring."},
                    "venue": {"type": "string", "description": "Venue name substring."},
                    "date": {"type": "string", "description": "Exact date, YYYY-MM-DD."},
                    "limit": {"type": "integer", "minimum": 0, "description": "Maximum rows. Default 40; 0 means all."}
                }
            }
        },
        {
            "name": "hk_lcsd_programmes",
            "description": "LCSD community recreation and sports programmes with venue, dates, fee, quota, places left, age range and enrolment window or walk-in entry.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Programme name or venue substring."},
                    "district": {"type": "string", "description": "District substring."},
                    "activity_type": {"type": "string", "description": "Activity type substring, e.g. 'Swimming', 'Fitness'."},
                    "age": {"type": "integer", "description": "Only programmes open to this age."},
                    "with_places": {"type": "boolean", "description": "Only programmes with places left."},
                    "open_enrolment_only": {"type": "boolean", "description": "Only programmes whose enrolment window is open today."},
                    "limit": {"type": "integer", "minimum": 0, "description": "Maximum rows. Default 20; 0 means all."},
                    "lang": {"type": "string", "enum": ["en", "zh"], "description": "Output language. Default en."}
                }
            }
        },
        {
            "name": "hk_lcsd_beach_attendance",
            "description": "Yearly attendance for each gazetted beach, with remarks such as 'Lifeguard services not available'. Use for popularity comparisons between beaches.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "beach": {"type": "string", "description": "Beach name substring."},
                    "year": {"type": "integer", "description": "Only this year."},
                    "limit": {"type": "integer", "minimum": 0, "description": "Maximum rows. Default 30; 0 means all."}
                }
            }
        }
    ]})
}

async fn call<H: HttpBackend>(
    client: &Client<H>,
    id: Option<Value>,
    params: Option<&Value>,
) -> Value {
    let name = params
        .and_then(|params| params.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments = params
        .and_then(|params| params.get("arguments"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    match run(client, name, &arguments).await {
        Ok(text) => success(
            id,
            json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": { "tool": name, "text": text },
                "isError": false
            }),
        ),
        Err(error) => success(
            id,
            json!({
                "content": [{ "type": "text", "text": format!("{error:#}") }],
                "isError": true
            }),
        ),
    }
}

fn lang_from(arguments: &Value) -> Lang {
    arguments
        .get("lang")
        .and_then(Value::as_str)
        .and_then(Lang::parse)
        .unwrap_or(Lang::En)
}

fn string_arg(arguments: &Value, key: &str) -> Option<String> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn number_arg(arguments: &Value, key: &str) -> Option<f64> {
    arguments.get(key).and_then(Value::as_f64)
}

fn integer_arg(arguments: &Value, key: &str) -> Option<u32> {
    arguments
        .get(key)
        .and_then(Value::as_u64)
        .map(|value| value as u32)
}

fn bool_arg(arguments: &Value, key: &str) -> bool {
    arguments.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// Run one tool by name. Public so tests can exercise the handlers offline.
pub async fn run<H: HttpBackend>(
    client: &Client<H>,
    name: &str,
    arguments: &Value,
) -> Result<String> {
    let lang = lang_from(arguments);
    match name {
        "hk_lcsd_layers" => {
            let group = string_arg(arguments, "group").and_then(|raw| Group::parse(&raw));
            Ok(render::layers(&catalogue::in_group(group)))
        }
        "hk_lcsd_facilities" => {
            let group = string_arg(arguments, "group").and_then(|raw| Group::parse(&raw));
            let filter = FacilityFilter {
                query: string_arg(arguments, "query"),
                district: string_arg(arguments, "district"),
                group,
                layer: string_arg(arguments, "layer"),
                geocoded_only: bool_arg(arguments, "geocoded_only"),
                has: string_arg(arguments, "has"),
            };
            let facilities = match &filter.layer {
                Some(code) => {
                    let layer = catalogue::find(code).with_context(|| {
                        format!("unknown layer `{code}`; run hk_lcsd_layers for the list")
                    })?;
                    client.facilities(layer).await?
                }
                None => {
                    let (rows, errors) = client
                        .facilities_in(filter.group, filter.geocoded_only)
                        .await;
                    if rows.is_empty() && !errors.is_empty() {
                        let detail = errors
                            .iter()
                            .map(|(layer, error)| format!("{layer}: {error}"))
                            .collect::<Vec<_>>()
                            .join("; ");
                        bail!("every facility layer failed: {detail}");
                    }
                    rows
                }
            };
            let origin = match (number_arg(arguments, "lat"), number_arg(arguments, "lon")) {
                (Some(latitude), Some(longitude)) => Some(Origin {
                    latitude,
                    longitude,
                }),
                _ => None,
            };
            let limit = integer_arg(arguments, "limit").unwrap_or(20) as usize;
            let ranked = queries::rank_facilities(facilities, &filter, origin, limit);
            Ok(render::facilities(&ranked, lang, 0))
        }
        "hk_lcsd_venues" => {
            let venues = client.venues().await?;
            let selected = queries::filter_venues(
                &venues,
                string_arg(arguments, "query").as_deref(),
                string_arg(arguments, "category").as_deref(),
                string_arg(arguments, "district").as_deref(),
            );
            let limit = integer_arg(arguments, "limit").unwrap_or(20) as usize;
            Ok(render::venues(&selected, lang, limit))
        }
        "hk_lcsd_pools_live" => {
            let pools = client.pool_occupancy(lang).await?;
            let selected = queries::filter_pools(
                &pools,
                string_arg(arguments, "query").as_deref(),
                string_arg(arguments, "district").as_deref(),
                bool_arg(arguments, "open_only"),
            );
            let selected = match number_arg(arguments, "min_utilisation") {
                Some(threshold) => queries::crowded_pools(&selected, threshold),
                None => selected,
            };
            let selected = match string_arg(arguments, "sort_by").as_deref() {
                Some("quietest") => queries::sort_pools_by_utilisation(selected, false),
                Some("busiest") => queries::sort_pools_by_utilisation(selected, true),
                _ => selected,
            };
            let limit = integer_arg(arguments, "limit").unwrap_or(0) as usize;
            let selected: Vec<crate::model::PoolOccupancy> = if limit == 0 {
                selected
            } else {
                selected.into_iter().take(limit).collect()
            };
            Ok(render::pool_occupancy(&selected))
        }
        "hk_lcsd_pool_detail" => {
            let district = string_arg(arguments, "district");
            let details = match &district {
                Some(name) => {
                    let slug = api::district_slug(name)
                        .with_context(|| format!("unknown district `{name}`"))?;
                    client.pool_details(slug, name).await?
                }
                None => client.all_pool_details().await.0,
            };
            let query = string_arg(arguments, "query");
            let selected: Vec<&crate::model::PoolDetail> = details
                .iter()
                .filter(|detail| {
                    query
                        .as_deref()
                        .is_none_or(|needle| queries::contains_ignore_case(&detail.name, needle))
                })
                .collect();
            if selected.is_empty() {
                return Ok("No pool detail matched.".to_string());
            }
            Ok(selected
                .iter()
                .map(|detail| render::pool_detail(detail))
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "hk_lcsd_beach_quality" => {
            let beaches = client.beach_quality(lang).await?;
            let query = string_arg(arguments, "query");
            let mut selected: Vec<crate::model::BeachQuality> = beaches
                .into_iter()
                .filter(|beach| {
                    query
                        .as_deref()
                        .is_none_or(|needle| queries::contains_ignore_case(&beach.name, needle))
                })
                .collect();
            if bool_arg(arguments, "advisory_only") {
                selected.retain(|beach| beach.grade.is_some_and(|grade| grade.is_advisory()));
            }
            Ok(render::beach_quality(&selected))
        }
        "hk_lcsd_beach_history" => {
            let beach = string_arg(arguments, "beach").context("`beach` is required")?;
            let (code, name) = resolve_beach(client, &beach, lang).await?;
            let tally = client.beach_tally(&code, &name, lang).await?;
            Ok(render::beach_tally(&tally))
        }
        "hk_lcsd_bookings" => {
            let sport = string_arg(arguments, "sport").unwrap_or_else(|| "tennis".into());
            let sessions = client.sessions(&sport).await?;
            let selected = queries::filter_sessions(
                &sessions,
                string_arg(arguments, "district").as_deref(),
                string_arg(arguments, "date").as_deref(),
                string_arg(arguments, "venue").as_deref(),
            );
            let limit = integer_arg(arguments, "limit").unwrap_or(40) as usize;
            Ok(render::sessions(&selected, limit))
        }
        "hk_lcsd_programmes" => {
            let programmes = client.programmes().await?;
            let today = chrono::Local::now().format("%Y-%m-%d").to_string();
            let filter = ProgrammeFilter {
                district: string_arg(arguments, "district"),
                activity_type: string_arg(arguments, "activity_type"),
                query: string_arg(arguments, "query"),
                enrolable: bool_arg(arguments, "open_enrolment_only").then(|| today.clone()),
                min_age: integer_arg(arguments, "age"),
                with_places: bool_arg(arguments, "with_places"),
            };
            let selected: Vec<crate::model::Programme> = programmes
                .into_iter()
                .filter(|programme| filter.matches(programme))
                .collect();
            let limit = integer_arg(arguments, "limit").unwrap_or(20) as usize;
            Ok(render::programmes(&selected, lang, limit))
        }
        "hk_lcsd_beach_attendance" => {
            let rows = client.beach_attendance().await?;
            let beach = string_arg(arguments, "beach");
            let year = integer_arg(arguments, "year").map(|year| year as u16);
            let selected: Vec<crate::model::BeachAttendance> = rows
                .into_iter()
                .filter(|row| {
                    beach
                        .as_deref()
                        .is_none_or(|needle| queries::contains_ignore_case(&row.venue, needle))
                        && year.is_none_or(|year| row.year == year)
                })
                .collect();
            let limit = integer_arg(arguments, "limit").unwrap_or(30) as usize;
            Ok(render_beach_attendance(&selected, limit))
        }
        other => bail!("unknown tool: {other}"),
    }
}

fn render_beach_attendance(rows: &[crate::model::BeachAttendance], limit: usize) -> String {
    if rows.is_empty() {
        return "No attendance rows matched.".to_string();
    }
    let take = if limit == 0 { rows.len() } else { limit };
    let mut out = format!("{} attendance rows\n\n", rows.len());
    out.push_str(&format!(
        "{:<6} {:<34} {:>10}  {}\n",
        "YEAR", "BEACH", "VISITORS", "REMARKS"
    ));
    for row in rows.iter().take(take) {
        out.push_str(&format!(
            "{:<6} {:<34} {:>10}  {}\n",
            row.year,
            row.venue.chars().take(34).collect::<String>(),
            row.attendance
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into()),
            row.remarks.as_deref().unwrap_or("")
        ));
    }
    out
}

/// Accept either a beach name or an EPD report code.
async fn resolve_beach<H: HttpBackend>(
    client: &Client<H>,
    name_or_code: &str,
    lang: Lang,
) -> Result<(String, String)> {
    if name_or_code
        .chars()
        .all(|character| character.is_ascii_uppercase() || character.is_ascii_digit())
        && name_or_code.len() <= 4
    {
        return Ok((name_or_code.to_string(), name_or_code.to_string()));
    }
    let beaches = client.beach_quality(lang).await?;
    let beach = beaches
        .iter()
        .find(|beach| queries::contains_ignore_case(&beach.name, name_or_code))
        .with_context(|| {
            format!(
                "no graded beach matches `{name_or_code}`; the EPD feed lists {} beaches",
                beaches.len()
            )
        })?;
    let code = beach
        .code
        .clone()
        .with_context(|| format!("the feed entry for {} has no report code", beach.name))?;
    Ok((code, beach.name.clone()))
}

pub fn success(id: Option<Value>, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub fn error_response(id: Option<Value>, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

#[cfg(all(test, feature = "native"))]
mod tests {
    use super::*;

    #[test]
    fn tools_list_is_offline_and_complete() {
        let listed = tools();
        let tools = listed["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 10);
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            assert!(name.starts_with("hk_lcsd_"));
            assert!(tool["description"].as_str().unwrap().len() > 40);
            assert_eq!(tool["inputSchema"]["type"], "object");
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
            let expected_open_world = name != "hk_lcsd_layers";
            assert_eq!(
                ann.get("openWorldHint").and_then(Value::as_bool),
                Some(expected_open_world)
            );
        }
    }

    #[test]
    fn tool_names_are_unique() {
        let listed = tools();
        let mut names: Vec<String> = listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect();
        names.sort();
        let before = names.len();
        names.dedup();
        assert_eq!(before, names.len());
    }

    #[test]
    fn initialize_negotiates_a_supported_version() {
        let result = initialize(Some(&json!({ "protocolVersion": "2024-11-05" })));
        assert_eq!(result["protocolVersion"], "2024-11-05");
        assert_eq!(result["serverInfo"]["name"], SERVER_NAME);

        let fallback = initialize(Some(&json!({ "protocolVersion": "1999-01-01" })));
        assert_eq!(fallback["protocolVersion"], PROTOCOL_VERSION);
    }

    #[test]
    fn bearer_comparison_is_exact_and_case_insensitive_scheme() {
        assert!(bearer_matches(Some("Bearer abc"), "abc"));
        assert!(bearer_matches(Some("bearer abc"), "abc"));
        assert!(bearer_matches(Some("BEARER abc"), "abc"));
        assert!(!bearer_matches(Some("Bearer abd"), "abc"));
        assert!(!bearer_matches(Some("Basic abc"), "abc"));
        assert!(!bearer_matches(None, "abc"));
    }

    #[test]
    fn loopback_and_explicit_origins_only() {
        assert!(allowed_origin("http://localhost:3000", &[]));
        assert!(allowed_origin("http://127.0.0.1", &[]));
        assert!(allowed_origin("http://[::1]:8791", &[]));
        assert!(!allowed_origin("https://evil.example", &[]));
        assert!(!allowed_origin("http://localhost\r\nX-Injected: 1", &[]));
        assert!(!allowed_origin("http://localhost/evil", &[]));
        assert!(!allowed_origin("http://localhost@evil.com", &[]));
        assert!(!allowed_origin("javascript://localhost", &[]));

        let extra = vec![parse_origin("https://app.example.com:8443").unwrap()];
        assert!(allowed_origin("https://app.example.com:8443", &extra));
        assert!(allowed_origin("HTTPS://APP.EXAMPLE.COM:8443", &extra));
        assert!(!allowed_origin("https://app.example.com", &extra));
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
    async fn tool_call_includes_structured_content() {
        let client = Client::new().unwrap();
        let response = call(
            &client,
            Some(json!(1)),
            Some(&json!({
                "name": "hk_lcsd_layers",
                "arguments": { "group": "water" }
            })),
        )
        .await;
        assert_eq!(response["result"]["isError"], false);
        assert_eq!(
            response["result"]["structuredContent"]["tool"],
            "hk_lcsd_layers"
        );
        assert!(
            response["result"]["structuredContent"]["text"]
                .as_str()
                .unwrap()
                .contains("beaches")
        );
    }

    #[tokio::test]
    async fn non_loopback_bind_refuses_without_auth() {
        let client = Client::new().unwrap();
        let err = serve_http_with_options(client, "0.0.0.0:0", HttpOptions::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("refusing to expose"));
    }

    #[test]
    fn unknown_tool_is_reported_as_a_tool_error() {
        let client = Client::new().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime
            .block_on(run(&client, "hk_not_a_tool", &json!({})))
            .unwrap_err();
        assert!(error.to_string().contains("unknown tool"));
    }

    #[test]
    fn layers_tool_needs_no_network() {
        let client = Client::new().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let text = runtime
            .block_on(run(&client, "hk_lcsd_layers", &json!({"group": "water"})))
            .unwrap();
        assert!(text.contains("beaches"));
        assert!(!text.contains("bbqs"));
    }

    #[test]
    fn unknown_layer_fails_with_a_hint() {
        let client = Client::new().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime
            .block_on(run(
                &client,
                "hk_lcsd_facilities",
                &json!({"layer": "not-real"}),
            ))
            .unwrap_err();
        assert!(format!("{error:#}").contains("hk_lcsd_layers"));
    }

    #[test]
    fn auth_matches_bearer_and_api_key() {
        assert!(auth_matches(Some("Bearer secret"), None, "secret"));
        assert!(auth_matches(None, Some("secret"), "secret"));
        assert!(auth_matches(None, Some(" secret "), "secret"));
        assert!(!auth_matches(Some("Bearer wrong"), Some("wrong"), "secret"));
        assert!(!auth_matches(None, None, "secret"));
    }

    async fn send_raw_http(client: &Client, token: Option<&str>, raw_request: &[u8]) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client_clone = client.clone();
        let config = HttpServerConfig {
            token: token.map(str::to_string),
            bind_is_loopback: true,
            allowed_origins: Vec::new(),
        };
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_http(&client_clone, stream, &config).await.unwrap();
        });
        let mut conn = TcpStream::connect(addr).await.unwrap();
        conn.write_all(raw_request).await.unwrap();
        let mut response = Vec::new();
        conn.read_to_end(&mut response).await.unwrap();
        server.await.unwrap();
        String::from_utf8(response).unwrap()
    }

    #[tokio::test]
    async fn http_health_and_mcp_auth() {
        let client = Client::new().unwrap();

        // /health is always accessible without auth.
        let health = send_raw_http(
            &client,
            Some("secret-key"),
            b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(health.starts_with("HTTP/1.1 200 OK"));
        assert!(health.contains("\"status\":\"ok\""));
        assert!(health.contains(SERVER_NAME));

        // /mcp rejects missing auth when api key is set.
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let unauth_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let unauth = send_raw_http(&client, Some("secret-key"), unauth_req.as_bytes()).await;
        assert!(unauth.starts_with("HTTP/1.1 401 Unauthorized"));

        // /mcp accepts X-API-Key.
        let x_api_key_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nX-API-Key: secret-key\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let ok = send_raw_http(&client, Some("secret-key"), x_api_key_req.as_bytes()).await;
        assert!(ok.starts_with("HTTP/1.1 200 OK"));
        assert!(ok.contains("\"id\":1"));
    }

    #[tokio::test]
    async fn http_hardening_rejects_bad_headers_origins_hosts_and_versions() {
        let client = Client::new().unwrap();
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

        // Invalid Content-Length is rejected with 400.
        let bad_cl = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Length: notanumber\r\n\r\n{body}"
        );
        let resp = send_raw_http(&client, None, bad_cl.as_bytes()).await;
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request"));

        // Transfer-Encoding is rejected with 400.
        let te_req =
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        let resp = send_raw_http(&client, None, te_req.as_bytes()).await;
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request"));

        // Foreign Host on loopback bind is rejected with 403.
        let bad_host = format!(
            "POST /mcp HTTP/1.1\r\nHost: evil.example\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let resp = send_raw_http(&client, None, bad_host.as_bytes()).await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"));

        // Foreign Origin is rejected with 403.
        let bad_origin = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nOrigin: https://evil.example\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let resp = send_raw_http(&client, None, bad_origin.as_bytes()).await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"));

        // Unsupported MCP-Protocol-Version is rejected with 400.
        let bad_ver = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nMCP-Protocol-Version: 1999-01-01\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let resp = send_raw_http(&client, None, bad_ver.as_bytes()).await;
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request"));

        // JSON-RPC batch array is rejected with -32600.
        let batch = r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#;
        let batch_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{batch}",
            batch.len()
        );
        let resp = send_raw_http(&client, None, batch_req.as_bytes()).await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains("-32600"));
    }
}
