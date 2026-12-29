//! MCP for Hong Kong Jockey Club racing and Mark Six.
//!
//! The server speaks JSON-RPC over stdio, or streamable HTTP via
//! [`serve_http`]. The HTTP transport is stateless: every POST is a complete
//! request and the response is a JSON document.

#[cfg(feature = "native")]
use std::io::{BufRead, Write};
#[cfg(feature = "native")]
use std::net::IpAddr;
#[cfg(feature = "native")]
use std::sync::Arc;
#[cfg(feature = "native")]
use std::time::Duration;

#[cfg(feature = "native")]
use anyhow::Context;
use anyhow::{Result, bail};
use serde_json::{Value, json};
#[cfg(feature = "native")]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(feature = "native")]
use tokio::net::TcpStream;
#[cfg(feature = "native")]
use tokio::sync::Semaphore;

#[cfg(feature = "native")]
use crate::api::Client;
use crate::api::{self, HkjcClient, HttpBackend};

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
const SUPPORTED_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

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

/// Check whether an env flag string is truthy (`1`, `true`, `yes`, case-insensitive).
pub fn env_flag_truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

#[cfg(feature = "native")]
mod native_transport {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum BoundedLine {
        Eof,
        Line(String),
        TooLong,
    }

    pub(super) fn read_bounded_line<R: BufRead>(
        reader: &mut R,
        max_bytes: usize,
    ) -> std::io::Result<BoundedLine> {
        let mut buf = Vec::new();
        let mut too_long = false;
        loop {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                if too_long {
                    return Ok(BoundedLine::TooLong);
                }
                if buf.is_empty() {
                    return Ok(BoundedLine::Eof);
                }
                let line = String::from_utf8(buf).map_err(|error| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
                })?;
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
                let line = String::from_utf8(buf).map_err(|error| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
                })?;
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

    pub async fn serve(client: Client) -> Result<()> {
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        let mut stdout = std::io::BufWriter::new(std::io::stdout().lock());
        eprintln!("hkjc MCP server listening on stdio");
        loop {
            let line = match read_bounded_line(&mut reader, MAX_STDIO_LINE_BYTES)? {
                BoundedLine::Eof => break,
                BoundedLine::TooLong => {
                    let response = error_response(
                        None,
                        -32600,
                        &format!("invalid request: line exceeds {MAX_STDIO_LINE_BYTES} bytes"),
                    );
                    writeln!(stdout, "{}", serde_json::to_string(&response)?)?;
                    stdout.flush()?;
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
                writeln!(stdout, "{}", serde_json::to_string(&response)?)?;
                stdout.flush()?;
            }
        }
        Ok(())
    }

    /// Blocking entry point for binaries whose `main` is not async.
    ///
    /// This builds the runtime at the top level, never inside an async context, so
    /// it cannot hit "Cannot start a runtime from within a runtime".
    pub fn serve_blocking(client: Client) -> Result<()> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(serve(client))
    }

    /// Serve MCP's streamable HTTP transport.
    ///
    /// `POST /mcp` accepts one JSON-RPC request and returns one JSON response.
    /// Notifications get `202 Accepted`. `GET` is not supported because this
    /// server has no server-initiated stream. A bearer token can be required with
    /// `token`; a non-loopback bind refuses to start without one.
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
    pub async fn serve_http_with_options(
        client: Client,
        address: &str,
        options: HttpOptions,
    ) -> Result<()> {
        let listener = tokio::net::TcpListener::bind(address)
            .await
            .with_context(|| format!("binding MCP HTTP server to {address}"))?;
        let local = listener.local_addr()?;
        if !local.ip().is_loopback() && options.token.is_none() && !options.allow_unauthenticated {
            bail!(
                "refusing to expose the MCP server on {local} without --api-key/--token (or MCP_API_KEY / HKJC_MCP_TOKEN); pass --allow-unauthenticated or set MCP_ALLOW_UNAUTHENTICATED=1 to override"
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
        eprintln!("hkjc MCP server listening on http://{local}/mcp");
        let client = Arc::new(client);
        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
        let shutdown = shutdown_signal();
        tokio::pin!(shutdown);

        loop {
            let permit = tokio::select! {
                _ = &mut shutdown => {
                    let _ = writeln!(std::io::stderr(), "hkjc MCP server shutting down");
                    break;
                }
                permit = semaphore.clone().acquire_owned() => {
                    match permit {
                        Ok(permit) => permit,
                        Err(_) => break,
                    }
                }
            };

            let accepted = tokio::select! {
                _ = &mut shutdown => {
                    drop(permit);
                    let _ = writeln!(std::io::stderr(), "hkjc MCP server shutting down");
                    break;
                }
                accepted = listener.accept() => accepted,
            };

            let (stream, peer) = accepted.with_context(|| "accepting an MCP HTTP connection")?;
            let client = Arc::clone(&client);
            let config = Arc::clone(&config);
            tokio::spawn(async move {
                let _permit = permit;
                if let Err(error) = handle_http(&client, stream, &config).await {
                    eprintln!("hkjc MCP HTTP {peer}: {error:#}");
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

    struct HttpServerConfig {
        token: Option<String>,
        bind_is_loopback: bool,
        allowed_origins: Vec<ParsedOrigin>,
    }

    struct HttpRequest {
        method: String,
        path: String,
        version: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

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

    enum HttpReadError {
        Closed,
        BadRequest(String),
        PayloadTooLarge(String),
        HeadersTooLarge,
    }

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
                    "authorization, content-type, mcp-protocol-version",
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
            let body = serde_json::to_vec(&json!({
                "status": "ok",
                "service": "hongkong-jockeyclub-skill",
                "version": env!("CARGO_PKG_VERSION"),
            }))?;
            respond_with_timeout(&mut stream, 200, "OK", "application/json", &body, &cors).await?;
            return Ok(());
        }
        if request.method != "POST" {
            let mut headers = cors.clone();
            headers.push(("Allow", "POST, OPTIONS"));
            respond_with_timeout(
                &mut stream,
                405,
                "Method Not Allowed",
                "text/plain; charset=utf-8",
                b"use POST /mcp for JSON-RPC\n",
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
                b"MCP is served at /mcp\n",
                &cors,
            )
            .await?;
            return Ok(());
        }
        if let Some(token) = config.token.as_deref()
            && !bearer_matches(request.header("authorization"), token)
        {
            let mut headers = cors.clone();
            headers.push(("WWW-Authenticate", "Bearer"));
            respond_with_timeout(
                &mut stream,
                401,
                "Unauthorized",
                "text/plain; charset=utf-8",
                b"a valid bearer token is required\n",
                &headers,
            )
            .await?;
            return Ok(());
        }
        if !request
            .header("content-type")
            .is_some_and(|value| value.to_ascii_lowercase().starts_with("application/json"))
        {
            respond_with_timeout(
                &mut stream,
                415,
                "Unsupported Media Type",
                "text/plain; charset=utf-8",
                b"content-type must be application/json\n",
                &cors,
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
                format!("unsupported MCP protocol version {version:?}\n").as_bytes(),
                &cors,
            )
            .await?;
            return Ok(());
        }

        let message: Value = match serde_json::from_slice(&request.body) {
            Ok(message) => message,
            Err(error) => {
                let body = error_response(None, -32700, &format!("parse error: {error}"));
                let body = serde_json::to_vec(&body)?;
                respond_with_timeout(&mut stream, 200, "OK", "application/json", &body, &cors)
                    .await?;
                return Ok(());
            }
        };
        if message.is_array() {
            let body = error_response(
                None,
                -32600,
                "invalid request: JSON-RPC batches are not supported",
            );
            let body = serde_json::to_vec(&body)?;
            respond_with_timeout(&mut stream, 200, "OK", "application/json", &body, &cors).await?;
            return Ok(());
        }

        match dispatch(client, &message).await {
            Some(response) => {
                let body = serde_json::to_vec(&response)?;
                respond_with_timeout(&mut stream, 200, "OK", "application/json", &body, &cors)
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

    async fn read_http_request(
        stream: &mut TcpStream,
    ) -> std::result::Result<HttpRequest, HttpReadError> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(index) = find_bytes(&buffer, b"\r\n\r\n") {
                break index + 4;
            }
            if buffer.len() >= MAX_HEADER_BYTES {
                return Err(HttpReadError::HeadersTooLarge);
            }
            let read = stream.read(&mut chunk).await.map_err(|error| {
                HttpReadError::BadRequest(format!("reading request headers: {error}"))
            })?;
            if read == 0 {
                return if buffer.is_empty() {
                    Err(HttpReadError::Closed)
                } else {
                    Err(HttpReadError::BadRequest(
                        "connection closed before the request headers".to_string(),
                    ))
                };
            }
            buffer.extend_from_slice(&chunk[..read]);
        };

        let head = std::str::from_utf8(&buffer[..header_end])
            .map_err(|_| HttpReadError::BadRequest("request headers are not UTF-8".to_string()))?;
        let mut lines = head.split("\r\n");
        let request_line = lines
            .next()
            .ok_or_else(|| HttpReadError::BadRequest("missing request line".to_string()))?;
        let mut parts = request_line.split_whitespace();
        let method = parts
            .next()
            .ok_or_else(|| HttpReadError::BadRequest("missing request method".to_string()))?
            .to_string();
        let target = parts
            .next()
            .ok_or_else(|| HttpReadError::BadRequest("missing request target".to_string()))?;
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
            headers.push((name.to_string(), value.trim().to_string()));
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
        let length = match content_lengths.first() {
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
        let mut body = buffer[header_end..].to_vec();
        if body.len() > MAX_BODY_BYTES {
            return Err(HttpReadError::PayloadTooLarge(
                "request body is too large".to_string(),
            ));
        }
        while body.len() < length {
            let read = stream.read(&mut chunk).await.map_err(|error| {
                HttpReadError::BadRequest(format!("reading request body: {error}"))
            })?;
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

    fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    pub(super) fn bearer_matches(header: Option<&str>, token: &str) -> bool {
        let Some((scheme, value)) = header.and_then(|value| value.split_once(' ')) else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("bearer") {
            return false;
        }
        let provided = value.trim().as_bytes();
        let expected = token.as_bytes();
        if provided.len() != expected.len() {
            return false;
        }
        let mut difference = 0u8;
        for (left, right) in provided.iter().zip(expected) {
            difference |= left ^ right;
        }
        difference == 0
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct ParsedOrigin {
        scheme: String,
        host: String,
        port: Option<u16>,
    }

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

    pub(super) fn parse_origin(origin: &str) -> Option<ParsedOrigin> {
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

    fn is_loopback_host(host: &str) -> bool {
        if host.eq_ignore_ascii_case("localhost") {
            return true;
        }
        host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    pub(super) fn allowed_origin(origin: &str, extra_allowed: &[ParsedOrigin]) -> bool {
        let Some(parsed) = parse_origin(origin) else {
            return false;
        };
        if is_loopback_host(&parsed.host) {
            return true;
        }
        extra_allowed.contains(&parsed)
    }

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
}

#[cfg(feature = "native")]
pub use native_transport::{serve, serve_blocking, serve_http, serve_http_with_options};

pub async fn dispatch<B: HttpBackend>(client: &HkjcClient<B>, request: &Value) -> Option<Value> {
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
            "name": "hongkong-jockeyclub-skill",
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

fn read_only_annotations(open_world: bool) -> Value {
    json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": open_world
    })
}

fn tools() -> Value {
    let mut list = vec![
        json!({
            "name": "hk_race_meetings",
            "description": "Current Hong Kong Jockey Club race meeting(s): date, venue, races, post times, class, distance and field size. Covers the meeting HKJC currently publishes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "date": {"type": "string", "description": "Meeting date, YYYY-MM-DD. Default: all active meetings."},
                    "venue": {"type": "string", "description": "Venue code: ST (Sha Tin), HV (Happy Valley), CH (Conghua) or S1-S9."}
                }
            }
        }),
        json!({
            "name": "hk_race_card",
            "description": "Race card for one race: runners with horse names, jockeys, trainers, barrier draws, weights, ratings, recent form and win odds.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "race": {"type": "integer", "minimum": 1, "description": "Race number. Default 1."},
                    "date": {"type": "string", "description": "Meeting date, YYYY-MM-DD."},
                    "venue": {"type": "string", "description": "Venue code: ST, HV or CH."}
                }
            }
        }),
        json!({
            "name": "hk_race_odds",
            "description": "Live tote odds for one race, by pool (WIN, PLA, QIN, QPL, FCT, TCE, TRI, FF, QTT, CWA, IWN and others).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "race": {"type": "integer", "minimum": 1, "description": "Race number. Default 1."},
                    "types": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Pools to return. Default WIN and PLA."
                    },
                    "date": {"type": "string", "description": "Meeting date, YYYY-MM-DD."},
                    "venue": {"type": "string", "description": "Venue code: ST, HV or CH."}
                }
            }
        }),
        json!({
            "name": "hk_race_results",
            "description": "Historical race result: finishing order, jockey, trainer, weight, draw, lengths behind, finish time, starting odds, dividends and incidents.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "date": {"type": "string", "description": "Race date, YYYY-MM-DD. Default today."},
                    "venue": {"type": "string", "description": "Venue code: ST or HV. Default: try Sha Tin, then Happy Valley."},
                    "race": {"type": "integer", "minimum": 1, "description": "Race number. Default 1."}
                }
            }
        }),
        json!({
            "name": "hk_marksix_results",
            "description": "Mark Six draw results: drawn numbers, extra number, jackpot, turnover and prize divisions. Filter by recent count or a date range.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "draws": {"type": "integer", "minimum": 1, "description": "Number of most recent draws. Default 10."},
                    "from": {"type": "string", "description": "First draw date, YYYY-MM-DD."},
                    "to": {"type": "string", "description": "Last draw date, YYYY-MM-DD."}
                }
            }
        }),
        json!({
            "name": "hk_marksix_latest",
            "description": "The latest Mark Six draw with the full prize breakdown.",
            "inputSchema": {"type": "object", "properties": {}}
        }),
        json!({
            "name": "hk_marksix_stats",
            "description": "Mark Six number frequency over recent draws: hot and cold numbers, odd/even split, average sum and last draw seen for each number.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "draws": {"type": "integer", "minimum": 1, "description": "Recent draws to analyse. Default 100."}
                }
            }
        }),
        json!({
            "name": "hk_race_fixtures",
            "description": "Season fixture list of Hong Kong race meetings with dates and venues. Use for future meetings beyond the current live race card.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from": {"type": "string", "description": "First date, YYYY-MM-DD. Default today, or the season start with all=true."},
                    "to": {"type": "string", "description": "Last date, YYYY-MM-DD. Default 90 days after from."},
                    "venue": {"type": "string", "description": "Venue code: ST, HV, CH or S1-S9."},
                    "all": {"type": "boolean", "description": "Return the whole published season."}
                }
            }
        }),
        json!({
            "name": "hk_football_matches",
            "description": "HKJC football matches with status, score and HAD odds. Filter by date range or tournament.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from": {"type": "string", "description": "First match date, YYYY-MM-DD."},
                    "to": {"type": "string", "description": "Last match date, YYYY-MM-DD."},
                    "tournament": {"type": "string", "description": "Tournament name or code substring."},
                    "limit": {"type": "integer", "minimum": 0, "description": "Maximum matches. Default 50; 0 means all."}
                }
            }
        }),
        json!({
            "name": "hk_football_match",
            "description": "Full odds board for one HKJC football match: HAD, handicap, correct score, total goals and other pools.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "Match id from hk_football_matches."},
                    "types": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Pools to return. Default HAD, HHA, CRS, TTG."
                    }
                },
                "required": ["id"]
            }
        }),
        json!({
            "name": "hk_race_profile",
            "description": "Official HKJC profile for a jockey, trainer or horse: age, background, season statistics and recent form.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["jockey", "trainer", "horse"], "description": "Profile kind."},
                    "id": {"type": "string", "description": "Jockey code, trainer code or horse id from hk_race_lookup."}
                },
                "required": ["kind", "id"]
            }
        }),
        json!({
            "name": "hk_race_lookup",
            "description": "Find a jockey, trainer or horse in the current meeting by English or Chinese name, returning the id for hk_race_profile.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Name or part of a name."}
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "hk_race_standings",
            "description": "Jockey or trainer championship standings for a season, with wins, placings, starts, win rate and stakes won, optionally limited to one racecourse.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["jockey", "trainer"], "description": "Championship table to return."},
                    "season": {"type": "string", "description": "Season code such as 25/26. Default: the current season."},
                    "venue": {"type": "string", "description": "Venue code: ST or HV. Default: both."}
                },
                "required": ["kind"]
            }
        }),
        json!({
            "name": "hk_race_trials",
            "description": "Barrier trial results for one date: batches, distance, going, and each horse's rider, trainer, draw, running position and time.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "date": {"type": "string", "description": "Trial date, YYYY-MM-DD. Default today."}
                }
            }
        }),
        json!({
            "name": "hk_race_sectionals",
            "description": "Sectional times for one race: race and sectional splits plus every runner's position, margin, sectional time and finish time. The per-runner positions also form the pace map.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "date": {"type": "string", "description": "Race date, YYYY-MM-DD. Default today."},
                    "race": {"type": "integer", "minimum": 1, "description": "Race number. Default 1."}
                }
            }
        }),
        json!({
            "name": "hk_marksix_check",
            "description": "Check six Mark Six numbers against a draw, returning matched numbers, whether the extra number matches, the prize division and dividend.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "numbers": {
                        "type": "array",
                        "items": {"type": "integer", "minimum": 1, "maximum": 49},
                        "minItems": 6,
                        "maxItems": 6,
                        "description": "Six ticket numbers."
                    },
                    "draw": {"type": "integer", "minimum": 1, "description": "Draw number. Default: the latest draw."}
                },
                "required": ["numbers"]
            }
        }),
        json!({
            "name": "hk_odds_history",
            "description": "Odds snapshots previously saved with `hkjc odds --record`: first and last odds per combination, movement and capture times. Empty until odds have been recorded locally.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "date": {"type": "string", "description": "Meeting date, YYYY-MM-DD. Default today."},
                    "venue": {"type": "string", "description": "Venue code: ST, HV or CH. Default ST."},
                    "race": {"type": "integer", "minimum": 1, "description": "Race number. Default 1."},
                    "pool": {"type": "string", "description": "Only this pool, e.g. WIN."},
                    "limit": {"type": "integer", "minimum": 0, "description": "Maximum combinations. Default 40; 0 means all."}
                }
            }
        }),
        json!({
            "name": "hk_source_health",
            "description": "Probe each HKJC endpoint used by the skill and report availability, latency and failure detail.",
            "inputSchema": {"type": "object", "properties": {}}
        }),
    ];
    for tool in &mut list {
        let open_world = tool
            .get("name")
            .and_then(Value::as_str)
            .is_none_or(|name| name != "hk_odds_history");
        if let Some(map) = tool.as_object_mut() {
            map.insert("annotations".to_string(), read_only_annotations(open_world));
        }
    }
    json!({ "tools": list })
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn arg_date(args: &Value, key: &str) -> Result<Option<chrono::NaiveDate>> {
    arg_str(args, key).map(api::parse_date).transpose()
}

fn arg_venue(args: &Value) -> Option<String> {
    arg_str(args, "venue").map(|value| value.to_uppercase())
}

async fn call<B: HttpBackend>(
    client: &HkjcClient<B>,
    id: Option<Value>,
    params: Option<&Value>,
) -> Value {
    let Some(params) = params else {
        return error_response(id, -32602, "missing params");
    };
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let outcome: Result<Value> = async {
        match name {
            "hk_race_meetings" => {
                let date = arg_date(&args, "date")?;
                let venue = arg_venue(&args);
                let data = client.meetings(date, venue.as_deref()).await?;
                Ok(serde_json::to_value(
                    data.views_for(date, venue.as_deref()),
                )?)
            }
            "hk_race_card" => {
                let race = args.get("race").and_then(Value::as_i64).unwrap_or(1);
                let date = arg_date(&args, "date")?;
                let venue = arg_venue(&args);
                let data = client.meetings(date, venue.as_deref()).await?;
                let meeting = data
                    .pick(date, venue.as_deref())
                    .ok_or_else(|| anyhow::anyhow!("no race meeting is currently published"))?;
                let found = meeting.race(race).ok_or_else(|| {
                    anyhow::anyhow!(
                        "race {race} not found; the meeting has {} races",
                        meeting.races.len()
                    )
                })?;
                Ok(serde_json::to_value(found.card(meeting))?)
            }
            "hk_race_odds" => {
                let race = args.get("race").and_then(Value::as_i64).unwrap_or(1);
                let types = args.get("types").and_then(Value::as_array).map(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|value| value.to_uppercase())
                        .collect::<Vec<_>>()
                });
                let date = arg_date(&args, "date")?;
                let venue = arg_venue(&args);
                let data = client.meetings(date, venue.as_deref()).await?;
                let meeting = data
                    .pick(date, venue.as_deref())
                    .ok_or_else(|| anyhow::anyhow!("no race meeting is currently published"))?;
                if meeting.race(race).is_none() {
                    bail!(
                        "race {race} not found; the meeting has {} races",
                        meeting.races.len()
                    );
                }
                let meeting_date = api::parse_date(&meeting.date)?;
                let odds = client
                    .odds(meeting_date, &meeting.venue_code, race, types)
                    .await?;
                Ok(serde_json::to_value(odds.view(
                    meeting_date,
                    &meeting.venue_code,
                    race,
                ))?)
            }
            "hk_race_results" => {
                let date = arg_date(&args, "date")?.unwrap_or_else(api::hong_kong_today);
                let race = args.get("race").and_then(Value::as_i64).unwrap_or(1);
                let result = match arg_venue(&args) {
                    Some(venue) => client.race_results(date, &venue, race).await?,
                    None => match client.race_results(date, "ST", race).await {
                        Ok(result) => result,
                        Err(first) => match client.race_results(date, "HV", race).await {
                            Ok(result) => result,
                            Err(_) => return Err(first),
                        },
                    },
                };
                Ok(serde_json::to_value(result)?)
            }
            "hk_marksix_results" => {
                let draws = args.get("draws").and_then(Value::as_i64).unwrap_or(10);
                let from = arg_date(&args, "from")?;
                let to = arg_date(&args, "to")?;
                let views = client
                    .mark_six(Some(draws), from, to)
                    .await?
                    .iter()
                    .map(|draw| draw.view())
                    .collect::<Vec<_>>();
                Ok(serde_json::to_value(views)?)
            }
            "hk_marksix_latest" => {
                let draws = client.mark_six(Some(1), None, None).await?;
                let draw = draws
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("no Mark Six draw is published"))?;
                Ok(serde_json::to_value(draw.view())?)
            }
            "hk_marksix_stats" => {
                let draws = args
                    .get("draws")
                    .and_then(Value::as_i64)
                    .unwrap_or(100)
                    .max(1);
                let history = client.mark_six(Some(draws), None, None).await?;
                Ok(serde_json::to_value(api::mark_six_stats(&history))?)
            }
            "hk_race_fixtures" => {
                let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
                let today = api::hong_kong_today();
                let (season_start, season_end) = api::season_bounds(today);
                let from = arg_date(&args, "from")?;
                let to = arg_date(&args, "to")?;
                let from = if all {
                    from.unwrap_or(season_start)
                } else {
                    from.unwrap_or(today)
                };
                let to = to.unwrap_or_else(|| {
                    if all {
                        season_end
                    } else {
                        from.checked_add_days(chrono::Days::new(90))
                            .unwrap_or(season_end)
                    }
                });
                let fixtures = client.fixtures(from, to).await?;
                let views = api::fixture_views(
                    &fixtures,
                    Some(from),
                    Some(to),
                    arg_venue(&args).as_deref(),
                );
                Ok(serde_json::to_value(views)?)
            }
            "hk_football_matches" => {
                let matches = client.football().await?;
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize)
                    .unwrap_or(50);
                let views = api::football_views(
                    &matches,
                    arg_date(&args, "from")?,
                    arg_date(&args, "to")?,
                    arg_str(&args, "tournament"),
                    limit,
                );
                Ok(serde_json::to_value(views)?)
            }
            "hk_football_match" => {
                let id = arg_str(&args, "id").ok_or_else(|| anyhow::anyhow!("id is required"))?;
                let types = args.get("types").and_then(Value::as_array).map(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|value| value.to_uppercase())
                        .collect::<Vec<_>>()
                });
                Ok(serde_json::to_value(
                    client.football_match(id, types).await?,
                )?)
            }
            "hk_race_profile" => {
                let kind = arg_str(&args, "kind")
                    .and_then(crate::model::ProfileKind::parse)
                    .ok_or_else(|| anyhow::anyhow!("kind must be jockey, trainer or horse"))?;
                let id = arg_str(&args, "id").ok_or_else(|| anyhow::anyhow!("id is required"))?;
                Ok(serde_json::to_value(client.profile(kind, id).await?)?)
            }
            "hk_race_lookup" => {
                let query =
                    arg_str(&args, "query").ok_or_else(|| anyhow::anyhow!("query is required"))?;
                Ok(serde_json::to_value(client.lookup(query).await?)?)
            }
            "hk_race_standings" => {
                let kind =
                    arg_str(&args, "kind").ok_or_else(|| anyhow::anyhow!("kind is required"))?;
                let view = client
                    .standings(kind, arg_str(&args, "season"), arg_venue(&args).as_deref())
                    .await?;
                Ok(serde_json::to_value(view)?)
            }
            "hk_race_trials" => {
                let date = arg_date(&args, "date")?.unwrap_or_else(api::hong_kong_today);
                Ok(serde_json::to_value(client.trials(date).await?)?)
            }
            "hk_race_sectionals" => {
                let date = arg_date(&args, "date")?.unwrap_or_else(api::hong_kong_today);
                let race = args.get("race").and_then(Value::as_i64).unwrap_or(1);
                Ok(serde_json::to_value(client.sectionals(date, race).await?)?)
            }
            "hk_marksix_check" => {
                let numbers = args
                    .get("numbers")
                    .and_then(Value::as_array)
                    .ok_or_else(|| anyhow::anyhow!("numbers must be an array of six integers"))?;
                let mut ticket = Vec::with_capacity(numbers.len());
                for number in numbers {
                    let value = number
                        .as_u64()
                        .filter(|value| (1..=49).contains(value))
                        .ok_or_else(|| anyhow::anyhow!("every Mark Six number must be 1-49"))?;
                    ticket.push(value as u8);
                }
                if ticket.len() != 6 {
                    bail!("numbers must contain exactly six Mark Six numbers");
                }
                let draw = args.get("draw").and_then(Value::as_i64);
                let draws = client
                    .mark_six(Some(draw.map_or(1, |_| 30)), None, None)
                    .await?;
                let selected =
                    match draw {
                        Some(selected) => draws
                            .iter()
                            .find(|item| item.no == selected)
                            .ok_or_else(|| {
                                anyhow::anyhow!("draw {selected} is not in the recent results")
                            })?,
                        None => draws
                            .first()
                            .ok_or_else(|| anyhow::anyhow!("no Mark Six draw is published"))?,
                    };
                Ok(serde_json::to_value(api::check_mark_six(
                    &ticket,
                    &selected.view(),
                ))?)
            }
            "hk_odds_history" => {
                let date = arg_date(&args, "date")?.unwrap_or_else(api::hong_kong_today);
                let venue = arg_venue(&args).unwrap_or_else(|| "ST".to_string());
                let race = args.get("race").and_then(Value::as_i64).unwrap_or(1);
                #[cfg(feature = "native")]
                {
                    let limit = args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .map(|value| value as usize)
                        .unwrap_or(40);
                    let view = crate::history::load(
                        &date.to_string(),
                        &venue,
                        race,
                        arg_str(&args, "pool"),
                        limit,
                        None,
                    )?;
                    Ok(serde_json::to_value(view)?)
                }
                #[cfg(not(feature = "native"))]
                {
                    let view = crate::model::HistoryView {
                        meeting_date: date.to_string(),
                        venue,
                        race_no: race,
                        snapshots: 0,
                        entries: Vec::new(),
                    };
                    Ok(serde_json::to_value(view)?)
                }
            }
            "hk_source_health" => Ok(serde_json::to_value(client.health().await)?),
            other => bail!("unknown tool: {other}"),
        }
    }
    .await;
    match outcome {
        Ok(value) => success(
            id,
            json!({
                "content": [{
                    "type": "text",
                    "text": serde_json::to_string_pretty(&value).unwrap_or_default()
                }],
                "structuredContent": value,
                "isError": false
            }),
        ),
        Err(error) => success(
            id,
            json!({
                "content": [{
                    "type": "text",
                    "text": format!("{error:#}")
                }],
                "isError": true
            }),
        ),
    }
}

fn success(id: Option<Value>, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: Option<Value>, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "native")]
    use super::native_transport::{
        BoundedLine, allowed_origin, bearer_matches, parse_origin, read_bounded_line,
    };
    use super::*;

    #[cfg(feature = "native")]
    #[test]
    fn origin_validation_rejects_bypasses_and_header_splitting() {
        assert!(allowed_origin("http://localhost", &[]));
        assert!(allowed_origin("http://localhost:3000", &[]));
        assert!(allowed_origin("https://127.0.0.1:8443", &[]));
        assert!(allowed_origin("http://[::1]:8765", &[]));
        assert!(allowed_origin("http://127.0.0.2:8080", &[]));

        // Header splitting and authority/path/userinfo bypass attempts.
        assert!(!allowed_origin("http://localhost\r\nX-Injected: 1", &[]));
        assert!(!allowed_origin("http://localhost\nX-Injected: 1", &[]));
        assert!(!allowed_origin("http://localhost@evil.com", &[]));
        assert!(!allowed_origin("http://localhost/evil", &[]));
        assert!(!allowed_origin("http://localhost?evil=1", &[]));
        assert!(!allowed_origin("http://localhost#evil", &[]));
        assert!(!allowed_origin("http://localhost:abc", &[]));
        assert!(!allowed_origin("http://localhost:0", &[]));
        assert!(!allowed_origin("javascript://localhost", &[]));
        assert!(!allowed_origin("http://evil.com", &[]));
        assert!(!allowed_origin("null", &[]));

        let extra = vec![parse_origin("https://app.example.com:8443").unwrap()];
        assert!(allowed_origin("https://app.example.com:8443", &extra));
        assert!(allowed_origin("HTTPS://APP.EXAMPLE.COM:8443", &extra));
        assert!(!allowed_origin("https://app.example.com", &extra));
        assert!(!allowed_origin("http://app.example.com:8443", &extra));
    }

    #[cfg(feature = "native")]
    #[test]
    fn bounded_line_enforces_limit_and_recovers_on_next_line() {
        let mut reader = std::io::Cursor::new(b"short\n0123456789abcdef\nnext\n".as_slice());
        assert_eq!(
            read_bounded_line(&mut reader, 10).unwrap(),
            BoundedLine::Line("short".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 10).unwrap(),
            BoundedLine::TooLong
        );
        assert_eq!(
            read_bounded_line(&mut reader, 10).unwrap(),
            BoundedLine::Line("next".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 10).unwrap(),
            BoundedLine::Eof
        );
    }

    #[cfg(feature = "native")]
    #[test]
    fn bearer_matches_is_case_insensitive_and_exact() {
        assert!(bearer_matches(Some("Bearer secret"), "secret"));
        assert!(bearer_matches(Some("bearer secret"), "secret"));
        assert!(bearer_matches(Some("BEARER secret"), "secret"));
        assert!(!bearer_matches(Some("Basic secret"), "secret"));
        assert!(!bearer_matches(Some("Bearer wrong"), "secret"));
        assert!(!bearer_matches(Some("Bearer secret2"), "secret"));
        assert!(!bearer_matches(None, "secret"));
    }

    #[test]
    fn all_tools_have_complete_annotations() {
        let value = tools();
        let list = value["tools"].as_array().expect("tools array");
        assert_eq!(list.len(), 18);
        for tool in list {
            let name = tool["name"].as_str().expect("tool name");
            let ann = tool["annotations"]
                .as_object()
                .unwrap_or_else(|| panic!("missing annotations for {name}"));
            assert_eq!(ann.get("readOnlyHint").and_then(Value::as_bool), Some(true));
            assert_eq!(
                ann.get("destructiveHint").and_then(Value::as_bool),
                Some(false)
            );
            assert_eq!(
                ann.get("idempotentHint").and_then(Value::as_bool),
                Some(true)
            );
            let expected_open_world = name != "hk_odds_history";
            assert_eq!(
                ann.get("openWorldHint").and_then(Value::as_bool),
                Some(expected_open_world)
            );
        }
    }
}
