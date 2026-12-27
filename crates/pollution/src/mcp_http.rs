//! Streamable HTTP transport for the `hkpollution` MCP server.
//!
//! Endpoints:
//! - `POST /mcp`: JSON-RPC 2.0 request handler (returns `200 OK` JSON or `202 Accepted` for notifications)
//! - `GET /mcp`: `405 Method Not Allowed` (`Allow: POST, DELETE, OPTIONS`)
//! - `DELETE /mcp`: `204 No Content` (stateless session cleanup)
//! - `OPTIONS /mcp`, `OPTIONS /health`: `204 No Content` with CORS headers
//! - `GET /health`: `200 OK` JSON liveness check (no auth required)
//!
//! Security hardening:
//! - Non-loopback binds require `--api-key` / `MCP_API_KEY` unless explicitly opted in
//!   with `--allow-unauthenticated` / `MCP_ALLOW_UNAUTHENTICATED=1`.
//! - Strict `Origin` validation: absent `Origin`, loopback origins, or explicit
//!   `--allowed-origins` / `MCP_ALLOWED_ORIGINS`; foreign origins are rejected with `403`.
//! - `POST /mcp` enforces `Content-Type: application/json` (`415` otherwise).
//! - `Cache-Control: no-store` is set on all responses.
//! - Bounded HTTP header bytes/count, bounded body size (2 MiB), bounded concurrent
//!   connections (64), socket read/write timeouts, and `SIGINT`/`SIGTERM` graceful shutdown.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::error::{Error, Result};
use crate::{VERSION, mcp};

/// Default bind host when neither `--host` nor `MCP_HOST` is set.
pub const DEFAULT_HOST: &str = "127.0.0.1";
/// Default bind port when neither `--port` nor `MCP_PORT`/`PORT` is set.
pub const DEFAULT_PORT: u16 = 8080;

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADER_COUNT: usize = 64;
const MAX_CONCURRENT_CONNECTIONS: usize = 64;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(30);
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_shutdown_signal(_sig: i32) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn install_signal_handlers() {
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    unsafe extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    // SAFETY: `handle_shutdown_signal` only performs an async-signal-safe atomic store.
    unsafe {
        let _ = signal(SIGINT, handle_shutdown_signal);
        let _ = signal(SIGTERM, handle_shutdown_signal);
    }
}

#[cfg(not(unix))]
fn install_signal_handlers() {
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
}

/// Configuration for the Streamable HTTP MCP server.
#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub host: String,
    pub port: u16,
    pub api_key: Option<String>,
    pub allow_unauthenticated: bool,
    pub allowed_origins: Vec<String>,
}

/// Allowed `Origin` header set for DNS-rebinding and cross-origin protection.
#[derive(Debug, Clone, Default)]
pub(crate) struct OriginConfig {
    allowed: HashSet<String>,
}

impl OriginConfig {
    pub(crate) fn from_sources(cli_origins: &[String], env_origins: Option<&str>) -> Self {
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
        Self { allowed }
    }

    pub(crate) fn is_allowed(&self, origin: &str) -> bool {
        let Some(normalized) = normalize_origin(origin) else {
            return false;
        };
        is_loopback_origin(&normalized) || self.allowed.contains(&normalized)
    }
}

/// Returns `true` if `host` refers to a loopback address (`localhost`, `127.0.0.1`, `::1`, etc.).
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Enforce fail-closed authentication policy when binding to a non-loopback address.
///
/// # Errors
///
/// Returns [`Error::Usage`] if binding to a non-loopback address without an API key
/// and without explicit opt-in.
pub fn ensure_bind_auth_policy(
    host: &str,
    has_api_key: bool,
    allow_unauthenticated: bool,
) -> Result<()> {
    if has_api_key || is_loopback_host(host) {
        return Ok(());
    }
    if allow_unauthenticated {
        eprintln!(
            "Warning: binding MCP server to non-loopback address '{host}' without API key authentication (--allow-unauthenticated / MCP_ALLOW_UNAUTHENTICATED=1)"
        );
        return Ok(());
    }
    Err(Error::usage(format!(
        "refusing to bind MCP server to non-loopback address '{host}' without an API key; set --api-key / MCP_API_KEY, bind to 127.0.0.1, or pass --allow-unauthenticated / MCP_ALLOW_UNAUTHENTICATED=1 to opt in"
    )))
}

struct ConnectionGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_connection(active: &Arc<AtomicUsize>, max: usize) -> Option<ConnectionGuard> {
    let mut current = active.load(Ordering::Acquire);
    loop {
        if current >= max {
            return None;
        }
        match active.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                return Some(ConnectionGuard {
                    active: Arc::clone(active),
                });
            }
            Err(observed) => current = observed,
        }
    }
}

/// Bind and serve the Streamable HTTP MCP server until `SIGINT` or `SIGTERM`.
///
/// # Errors
///
/// Returns [`Error::Usage`] if non-loopback auth policy fails, or [`Error::Io`] if
/// binding or configuring the TCP listener fails.
pub fn serve(config: &HttpConfig) -> Result<()> {
    ensure_bind_auth_policy(
        &config.host,
        config.api_key.is_some(),
        config.allow_unauthenticated,
    )?;

    let bind_addr = format!("{}:{}", config.host, config.port);
    let listener = TcpListener::bind(&bind_addr)?;
    if let Ok(local_addr) = listener.local_addr()
        && !local_addr.ip().is_loopback()
    {
        ensure_bind_auth_policy(
            &local_addr.ip().to_string(),
            config.api_key.is_some(),
            config.allow_unauthenticated,
        )?;
    }

    listener.set_nonblocking(true)?;
    install_signal_handlers();

    let local_addr = listener.local_addr().map_or(bind_addr, |a| a.to_string());
    eprintln!("hkpollution MCP Streamable HTTP listening on http://{local_addr} (/mcp, /health)");
    let api_key = Arc::new(config.api_key.clone());
    let origins = Arc::new(OriginConfig::from_sources(
        &config.allowed_origins,
        std::env::var("MCP_ALLOWED_ORIGINS").ok().as_deref(),
    ));
    let active = Arc::new(AtomicUsize::new(0));

    loop {
        if SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
            break;
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let Some(guard) = try_acquire_connection(&active, MAX_CONCURRENT_CONNECTIONS)
                else {
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let busy = json_response(
                        503,
                        "Service Unavailable",
                        &json!({"error": "too many concurrent connections"}),
                        vec![],
                    );
                    let _ = write_http_response(&mut stream, &busy, None);
                    continue;
                };
                let key = Arc::clone(&api_key);
                let origin_cfg = Arc::clone(&origins);
                thread::spawn(move || {
                    let _guard = guard;
                    let _ = handle_connection(stream, key.as_deref(), &origin_cfg);
                });
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {
                continue;
            }
            Err(_) => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
        }
    }

    let deadline = Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
    while active.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Handle a single HTTP/1.1 connection.
pub(crate) fn handle_connection(
    mut stream: TcpStream,
    api_key: Option<&str>,
    origins: &OriginConfig,
) -> Result<()> {
    let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));

    let req = match read_http_request(&mut stream) {
        Ok(Some(req)) => req,
        Ok(None) => return Ok(()),
        Err(ReadError::HeadersTooLarge) => {
            let resp = json_response(
                431,
                "Request Header Fields Too Large",
                &json!({"error": "request headers exceed maximum size or count"}),
                vec![],
            );
            return write_http_response(&mut stream, &resp, None);
        }
        Err(ReadError::PayloadTooLarge) => {
            let resp = json_response(
                413,
                "Payload Too Large",
                &json!({"error": "request body too large"}),
                vec![],
            );
            return write_http_response(&mut stream, &resp, None);
        }
        Err(ReadError::BadRequest(msg)) => {
            let resp = json_response(400, "Bad Request", &json!({"error": msg}), vec![]);
            return write_http_response(&mut stream, &resp, None);
        }
        Err(ReadError::Io(err)) => return Err(Error::Io(err)),
    };

    let path = req.path.split('?').next().unwrap_or(&req.path);
    let (response, allowed_origin) =
        route_request(&req.method, path, &req.headers, &req.body, api_key, origins);
    write_http_response(&mut stream, &response, allowed_origin.as_deref())
}

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct HttpResponse {
    status: u16,
    reason: &'static str,
    content_type: Option<&'static str>,
    extra_headers: Vec<(&'static str, &'static str)>,
    body: Vec<u8>,
}

enum ReadError {
    HeadersTooLarge,
    PayloadTooLarge,
    BadRequest(&'static str),
    Io(std::io::Error),
}

impl From<std::io::Error> for ReadError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

fn read_header_line<R: BufRead>(
    reader: &mut R,
    remaining_budget: &mut usize,
) -> std::result::Result<Option<String>, ReadError> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if take > *remaining_budget {
                return Err(ReadError::HeadersTooLarge);
            }
            *remaining_budget -= take;
            buf.extend_from_slice(&available[..pos]);
            reader.consume(take);
            break;
        }
        let len = available.len();
        if len > *remaining_budget {
            return Err(ReadError::HeadersTooLarge);
        }
        *remaining_budget -= len;
        buf.extend_from_slice(available);
        reader.consume(len);
    }
    if buf.ends_with(b"\r") {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| ReadError::BadRequest("invalid UTF-8 in HTTP headers"))
}

fn read_http_request(
    stream: &mut TcpStream,
) -> std::result::Result<Option<HttpRequest>, ReadError> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut budget = MAX_HEADER_BYTES;
    let Some(request_line) = read_header_line(&mut reader, &mut budget)? else {
        return Ok(None);
    };
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Err(ReadError::BadRequest("malformed HTTP request line"));
    }
    let method = parts[0].to_ascii_uppercase();
    let path = parts[1].to_string();

    let mut headers = HashMap::new();
    let mut header_count = 0usize;
    while let Some(line) = read_header_line(&mut reader, &mut budget)? {
        if line.is_empty() {
            break;
        }
        header_count += 1;
        if header_count > MAX_HEADER_COUNT {
            return Err(ReadError::HeadersTooLarge);
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let mut body = Vec::new();
    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    if is_chunked {
        body = read_chunked_body(&mut reader)?;
    } else if let Some(len_str) = headers.get("content-length") {
        let len: usize = len_str
            .parse()
            .map_err(|_| ReadError::BadRequest("invalid Content-Length"))?;
        if len > MAX_BODY_BYTES {
            return Err(ReadError::PayloadTooLarge);
        }
        body.resize(len, 0);
        reader.read_exact(&mut body)?;
    }

    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> std::result::Result<Vec<u8>, ReadError> {
    let mut out = Vec::new();
    loop {
        let mut line_budget = 1024;
        let Some(size_line) = read_header_line(reader, &mut line_budget)? else {
            return Err(ReadError::BadRequest("truncated chunked body"));
        };
        let size_hex = size_line.trim().split(';').next().unwrap_or("");
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| ReadError::BadRequest("invalid chunk size"))?;
        if size == 0 {
            let mut trailer_budget = 1024;
            let _ = read_header_line(reader, &mut trailer_budget);
            break;
        }
        if out.len().saturating_add(size) > MAX_BODY_BYTES {
            return Err(ReadError::PayloadTooLarge);
        }
        let start = out.len();
        out.resize(start + size, 0);
        reader.read_exact(&mut out[start..])?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
    }
    Ok(out)
}

fn route_request(
    method: &str,
    path: &str,
    headers: &HashMap<String, String>,
    body: &[u8],
    api_key: Option<&str>,
    origins: &OriginConfig,
) -> (HttpResponse, Option<String>) {
    let allowed_origin = match headers.get("origin") {
        None => None,
        Some(raw) => {
            if !origins.is_allowed(raw) {
                return (
                    json_response(
                        403,
                        "Forbidden",
                        &json!({"error": "forbidden origin"}),
                        vec![],
                    ),
                    None,
                );
            }
            Some(raw.clone())
        }
    };

    if method == "OPTIONS" && (path == "/mcp" || path == "/health") {
        return (
            HttpResponse {
                status: 204,
                reason: "No Content",
                content_type: None,
                extra_headers: vec![],
                body: Vec::new(),
            },
            allowed_origin,
        );
    }

    if path == "/health" {
        if method != "GET" && method != "HEAD" {
            return (
                json_response(
                    405,
                    "Method Not Allowed",
                    &json!({"error": "method not allowed"}),
                    vec![("Allow", "GET, HEAD, OPTIONS")],
                ),
                allowed_origin,
            );
        }
        let payload = json!({
            "status": "ok",
            "service": "hongkong-pollution-skill",
            "version": VERSION,
        });
        let mut resp = json_response(200, "OK", &payload, vec![]);
        if method == "HEAD" {
            resp.body.clear();
        }
        return (resp, allowed_origin);
    }

    if path == "/mcp" {
        if let Some(expected) = api_key
            && !is_authorized(headers, expected)
        {
            return (
                json_response(
                    401,
                    "Unauthorized",
                    &json!({"error": "unauthorized: provide Authorization: Bearer <key> or X-API-Key: <key>"}),
                    vec![("WWW-Authenticate", "Bearer")],
                ),
                allowed_origin,
            );
        }

        if let Some(version) = headers.get("mcp-protocol-version")
            && !mcp::SUPPORTED_VERSIONS.contains(&version.trim())
        {
            return (
                json_response(
                    400,
                    "Bad Request",
                    &json!({
                        "jsonrpc": "2.0",
                        "id": null,
                        "error": {
                            "code": -32600,
                            "message": format!("unsupported MCP-Protocol-Version: {}", version.trim())
                        }
                    }),
                    vec![],
                ),
                allowed_origin,
            );
        }

        let resp = match method {
            "POST" => {
                if !content_type_is_json(headers) {
                    json_response(
                        415,
                        "Unsupported Media Type",
                        &json!({"error": "Content-Type must be application/json"}),
                        vec![],
                    )
                } else {
                    handle_mcp_post(body)
                }
            }
            "DELETE" => HttpResponse {
                status: 204,
                reason: "No Content",
                content_type: None,
                extra_headers: vec![],
                body: Vec::new(),
            },
            "GET" => json_response(
                405,
                "Method Not Allowed",
                &json!({"error": "SSE stream not supported on GET /mcp; use POST /mcp"}),
                vec![("Allow", "POST, DELETE, OPTIONS")],
            ),
            _ => json_response(
                405,
                "Method Not Allowed",
                &json!({"error": "method not allowed"}),
                vec![("Allow", "POST, DELETE, OPTIONS")],
            ),
        };
        return (resp, allowed_origin);
    }

    (
        json_response(
            404,
            "Not Found",
            &json!({"error": "not found", "endpoints": ["/mcp", "/health"]}),
            vec![],
        ),
        allowed_origin,
    )
}

fn content_type_is_json(headers: &HashMap<String, String>) -> bool {
    headers
        .get("content-type")
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
}

fn handle_mcp_post(body: &[u8]) -> HttpResponse {
    let Ok(text) = std::str::from_utf8(body) else {
        return json_response(
            400,
            "Bad Request",
            &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "request body must be valid UTF-8"}}),
            vec![],
        );
    };
    if text.trim().is_empty() {
        return json_response(
            400,
            "Bad Request",
            &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "empty request body"}}),
            vec![],
        );
    }
    match mcp::handle_line(text) {
        Some(value) => json_response(200, "OK", &value, vec![]),
        None => HttpResponse {
            status: 202,
            reason: "Accepted",
            content_type: None,
            extra_headers: vec![],
            body: Vec::new(),
        },
    }
}

fn normalize_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return None;
    }
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme_lower = scheme.to_ascii_lowercase();
    if scheme_lower != "http" && scheme_lower != "https" {
        return None;
    }
    if rest.is_empty() || rest.contains(['/', '?', '#', '@']) {
        return None;
    }
    let (host, port) = if let Some(after_bracket) = rest.strip_prefix('[') {
        let (v6, tail) = after_bracket.split_once(']')?;
        if v6.is_empty() {
            return None;
        }
        let port = if tail.is_empty() {
            None
        } else {
            let p = tail.strip_prefix(':')?;
            if p.is_empty() || p.parse::<u16>().is_err() {
                return None;
            }
            Some(p)
        };
        (format!("[{}]", v6.to_ascii_lowercase()), port)
    } else if let Some((h, p)) = rest.split_once(':') {
        if h.is_empty() || p.is_empty() || p.parse::<u16>().is_err() {
            return None;
        }
        (h.to_ascii_lowercase(), Some(p))
    } else {
        (rest.to_ascii_lowercase(), None)
    };
    if host.is_empty() {
        return None;
    }
    match port {
        Some(p) => Some(format!("{scheme_lower}://{host}:{p}")),
        None => Some(format!("{scheme_lower}://{host}")),
    }
}

fn is_loopback_origin(normalized: &str) -> bool {
    let Some((_, rest)) = normalized.split_once("://") else {
        return false;
    };
    let host = if rest.starts_with('[') {
        rest.split_once(']')
            .map(|(v6, _)| format!("{v6}]"))
            .unwrap_or_default()
    } else {
        rest.split_once(':').map_or(rest, |(h, _)| h).to_string()
    };
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]")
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

fn is_authorized(headers: &HashMap<String, String>, expected: &str) -> bool {
    if let Some(auth) = headers.get("authorization")
        && let Some(token) = extract_bearer_token(auth)
        && constant_time_eq(token.as_bytes(), expected.as_bytes())
    {
        return true;
    }
    if let Some(api_key) = headers.get("x-api-key")
        && !api_key.trim().is_empty()
        && constant_time_eq(api_key.trim().as_bytes(), expected.as_bytes())
    {
        return true;
    }
    false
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

fn json_response(
    status: u16,
    reason: &'static str,
    value: &serde_json::Value,
    extra_headers: Vec<(&'static str, &'static str)>,
) -> HttpResponse {
    let body = serde_json::to_vec(value).unwrap_or_default();
    HttpResponse {
        status,
        reason,
        content_type: Some("application/json"),
        extra_headers,
        body,
    }
}

fn write_http_response(
    stream: &mut TcpStream,
    resp: &HttpResponse,
    allowed_origin: Option<&str>,
) -> Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nAccess-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization, X-API-Key, Mcp-Session-Id, Mcp-Protocol-Version\r\nAccess-Control-Expose-Headers: Mcp-Session-Id\r\n",
        resp.status,
        resp.reason,
        resp.body.len()
    );
    if let Some(origin) = allowed_origin {
        head.push_str(&format!(
            "Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"
        ));
    }
    if let Some(ct) = resp.content_type {
        head.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    for (k, v) in &resp.extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if !resp.body.is_empty() {
        stream.write_all(&resp.body)?;
    }
    stream.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn spawn_one_shot(
        api_key: Option<&'static str>,
        origins: OriginConfig,
    ) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let _ = handle_connection(stream, api_key, &origins);
            }
        });
        addr
    }

    fn send_raw(addr: std::net::SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream.write_all(request.as_bytes()).expect("write");
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("read");
        response
    }

    #[test]
    fn bind_auth_policy_refuses_unauthenticated_non_loopback() {
        assert!(ensure_bind_auth_policy("127.0.0.1", false, false).is_ok());
        assert!(ensure_bind_auth_policy("::1", false, false).is_ok());
        assert!(ensure_bind_auth_policy("localhost", false, false).is_ok());
        assert!(ensure_bind_auth_policy("0.0.0.0", true, false).is_ok());
        assert!(ensure_bind_auth_policy("0.0.0.0", false, true).is_ok());
        assert!(ensure_bind_auth_policy("0.0.0.0", false, false).is_err());
        assert!(ensure_bind_auth_policy("::", false, false).is_err());
    }

    #[test]
    fn origin_validation_allows_loopback_and_configured_only() {
        let origins = OriginConfig::from_sources(
            &["https://app.example.com".to_string()],
            Some("https://extra.example.com:8443"),
        );
        assert!(origins.is_allowed("http://localhost:3000"));
        assert!(origins.is_allowed("http://127.0.0.1:8080"));
        assert!(origins.is_allowed("http://[::1]:8080"));
        assert!(origins.is_allowed("https://app.example.com"));
        assert!(origins.is_allowed("https://extra.example.com:8443"));
        assert!(!origins.is_allowed("https://evil.example"));
        assert!(!origins.is_allowed("http://localhost.evil.com"));
        assert!(!origins.is_allowed("null"));
    }

    #[test]
    fn bearer_parser_is_case_insensitive_and_rejects_empty() {
        assert_eq!(extract_bearer_token("Bearer secret"), Some("secret"));
        assert_eq!(extract_bearer_token("BEARER   secret "), Some("secret"));
        assert_eq!(extract_bearer_token("bearer\tsecret"), Some("secret"));
        assert_eq!(extract_bearer_token("Basic secret"), None);
        assert_eq!(extract_bearer_token("Bearer "), None);
        assert_eq!(extract_bearer_token("Bearer"), None);
    }

    #[test]
    fn health_endpoint_returns_ok_without_auth_and_sets_cache_control() {
        let addr = spawn_one_shot(Some("secret-token"), OriginConfig::default());
        let resp = send_raw(
            addr,
            "GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "resp: {resp}");
        assert!(resp.contains("Cache-Control: no-store\r\n"));
        assert!(!resp.contains("Access-Control-Allow-Origin: *"));
        assert!(resp.contains("\"status\":\"ok\""));
        assert!(resp.contains("\"service\":\"hongkong-pollution-skill\""));
    }

    #[test]
    fn foreign_origin_is_rejected_with_403_and_allowed_origin_is_echoed() {
        let origins = OriginConfig::from_sources(&["https://allowed.example".to_string()], None);
        let addr = spawn_one_shot(None, origins.clone());
        let evil = send_raw(
            addr,
            "GET /health HTTP/1.1\r\nHost: localhost\r\nOrigin: https://evil.example\r\n\r\n",
        );
        assert!(
            evil.starts_with("HTTP/1.1 403 Forbidden\r\n"),
            "evil: {evil}"
        );
        assert!(!evil.contains("Access-Control-Allow-Origin:"));

        let addr2 = spawn_one_shot(None, origins);
        let ok = send_raw(
            addr2,
            "GET /health HTTP/1.1\r\nHost: localhost\r\nOrigin: https://allowed.example\r\n\r\n",
        );
        assert!(ok.starts_with("HTTP/1.1 200 OK\r\n"), "ok: {ok}");
        assert!(ok.contains("Access-Control-Allow-Origin: https://allowed.example\r\n"));
        assert!(ok.contains("Vary: Origin\r\n"));
    }

    #[test]
    fn mcp_endpoint_enforces_api_key_content_type_and_protocol_version() {
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let addr = spawn_one_shot(Some("secret-token"), OriginConfig::default());
        let unauth = send_raw(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(
            unauth.starts_with("HTTP/1.1 401 Unauthorized\r\n"),
            "unauth: {unauth}"
        );
        assert!(unauth.contains("WWW-Authenticate: Bearer\r\n"));

        let addr2 = spawn_one_shot(Some("secret-token"), OriginConfig::default());
        let wrong_ct = send_raw(
            addr2,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAuthorization: bearer secret-token\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(
            wrong_ct.starts_with("HTTP/1.1 415 Unsupported Media Type\r\n"),
            "wrong_ct: {wrong_ct}"
        );

        let addr3 = spawn_one_shot(Some("secret-token"), OriginConfig::default());
        let bad_ver = send_raw(
            addr3,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAuthorization: BEARER secret-token\r\nContent-Type: application/json\r\nMCP-Protocol-Version: 1999-01-01\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(
            bad_ver.starts_with("HTTP/1.1 400 Bad Request\r\n"),
            "bad_ver: {bad_ver}"
        );

        let addr4 = spawn_one_shot(Some("secret-token"), OriginConfig::default());
        let authed = send_raw(
            addr4,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAuthorization: bearer secret-token\r\nContent-Type: application/json; charset=utf-8\r\nMCP-Protocol-Version: 2025-06-18\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(
            authed.starts_with("HTTP/1.1 200 OK\r\n"),
            "authed: {authed}"
        );
        assert!(authed.contains("\"result\":{}"));
    }

    #[test]
    fn mcp_endpoint_handles_initialize_notification_and_rejects_batch() {
        let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#;
        let addr = spawn_one_shot(None, OriginConfig::default());
        let init_resp = send_raw(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{init_body}",
                init_body.len()
            ),
        );
        assert!(
            init_resp.starts_with("HTTP/1.1 200 OK\r\n"),
            "init: {init_resp}"
        );
        assert!(init_resp.contains("\"protocolVersion\":\"2025-06-18\""));

        let notif_body = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let addr2 = spawn_one_shot(None, OriginConfig::default());
        let notif_resp = send_raw(
            addr2,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{notif_body}",
                notif_body.len()
            ),
        );
        assert!(
            notif_resp.starts_with("HTTP/1.1 202 Accepted\r\n"),
            "notif: {notif_resp}"
        );

        let batch_body = r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#;
        let addr3 = spawn_one_shot(None, OriginConfig::default());
        let batch_resp = send_raw(
            addr3,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{batch_body}",
                batch_body.len()
            ),
        );
        assert!(batch_resp.contains("-32600"), "batch_resp: {batch_resp}");
    }

    #[test]
    fn oversized_headers_and_too_many_headers_return_431() {
        let addr = spawn_one_shot(None, OriginConfig::default());
        let huge = "a".repeat(MAX_HEADER_BYTES + 100);
        let resp = send_raw(
            addr,
            &format!("GET /health HTTP/1.1\r\nHost: localhost\r\nX-Big: {huge}\r\n\r\n"),
        );
        assert!(
            resp.starts_with("HTTP/1.1 431 Request Header Fields Too Large\r\n"),
            "resp: {resp}"
        );

        let addr2 = spawn_one_shot(None, OriginConfig::default());
        let mut req = String::from("GET /health HTTP/1.1\r\nHost: localhost\r\n");
        for i in 0..=MAX_HEADER_COUNT {
            req.push_str(&format!("X-H-{i}: v\r\n"));
        }
        req.push_str("\r\n");
        let resp2 = send_raw(addr2, &req);
        assert!(
            resp2.starts_with("HTTP/1.1 431 Request Header Fields Too Large\r\n"),
            "resp2: {resp2}"
        );
    }

    #[test]
    fn concurrency_guard_enforces_limit_and_releases_on_drop() {
        let active = Arc::new(AtomicUsize::new(0));
        let g1 = try_acquire_connection(&active, 2).expect("slot 1");
        let g2 = try_acquire_connection(&active, 2).expect("slot 2");
        assert!(try_acquire_connection(&active, 2).is_none());
        drop(g1);
        let g3 = try_acquire_connection(&active, 2).expect("slot released");
        drop(g2);
        drop(g3);
        assert_eq!(active.load(Ordering::Acquire), 0);
    }
}
