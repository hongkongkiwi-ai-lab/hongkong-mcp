//! Streamable HTTP transport for the `hkpollution` MCP server.
//!
//! Endpoints:
//! - `POST /mcp`: JSON-RPC 2.0 request/batch handler (returns `200 OK` JSON or `202 Accepted` for notifications)
//! - `GET /mcp`: `405 Method Not Allowed` (`Allow: POST, DELETE, OPTIONS`)
//! - `DELETE /mcp`: `204 No Content` (stateless session cleanup)
//! - `OPTIONS /mcp`, `OPTIONS /health`: `204 No Content` with CORS headers
//! - `GET /health`: `200 OK` JSON liveness check (no auth required)
//!
//! When `--api-key` or `MCP_API_KEY` is configured, `/mcp` requires either
//! `Authorization: Bearer <key>` or `X-API-Key: <key>`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde_json::json;

use crate::error::{Error, Result};
use crate::{VERSION, mcp};

/// Default bind host when neither `--host` nor `MCP_HOST` is set.
pub const DEFAULT_HOST: &str = "127.0.0.1";
/// Default bind port when neither `--port` nor `MCP_PORT`/`PORT` is set.
pub const DEFAULT_PORT: u16 = 8080;

const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration for the Streamable HTTP MCP server.
#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub host: String,
    pub port: u16,
    pub api_key: Option<String>,
}

/// Bind and serve the Streamable HTTP MCP server until interrupted.
///
/// # Errors
///
/// Returns [`Error::Io`] if binding the TCP listener fails.
pub fn serve(config: &HttpConfig) -> Result<()> {
    let bind_addr = format!("{}:{}", config.host, config.port);
    let listener = TcpListener::bind(&bind_addr)?;
    let local_addr = listener.local_addr().map_or(bind_addr, |a| a.to_string());
    eprintln!("hkpollution MCP Streamable HTTP listening on http://{local_addr} (/mcp, /health)");
    let api_key = Arc::new(config.api_key.clone());

    for incoming in listener.incoming() {
        let Ok(stream) = incoming else {
            continue;
        };
        let key = Arc::clone(&api_key);
        thread::spawn(move || {
            let _ = handle_connection(stream, key.as_deref());
        });
    }
    Ok(())
}

/// Handle a single HTTP/1.1 connection.
pub(crate) fn handle_connection(mut stream: TcpStream, api_key: Option<&str>) -> Result<()> {
    let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));

    let Some(req) = read_http_request(&mut stream)? else {
        return Ok(());
    };

    let path = req.path.split('?').next().unwrap_or(&req.path);
    let response = route_request(&req.method, path, &req.headers, &req.body, api_key);
    write_http_response(&mut stream, &response)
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

fn read_http_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line)?;
    if n == 0 {
        return Ok(None);
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Err(Error::usage("malformed HTTP request line"));
    }
    let method = parts[0].to_ascii_uppercase();
    let path = parts[1].to_string();

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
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
            .map_err(|_| Error::usage("invalid Content-Length"))?;
        if len > MAX_BODY_BYTES {
            return Err(Error::usage("request body too large"));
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

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        reader.read_line(&mut size_line)?;
        let size_hex = size_line.trim().split(';').next().unwrap_or("");
        let size =
            usize::from_str_radix(size_hex, 16).map_err(|_| Error::usage("invalid chunk size"))?;
        if size == 0 {
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer);
            break;
        }
        if out.len().saturating_add(size) > MAX_BODY_BYTES {
            return Err(Error::usage("request body too large"));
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
) -> HttpResponse {
    if method == "OPTIONS" && (path == "/mcp" || path == "/health") {
        return HttpResponse {
            status: 204,
            reason: "No Content",
            content_type: None,
            extra_headers: vec![],
            body: Vec::new(),
        };
    }

    if path == "/health" {
        if method != "GET" && method != "HEAD" {
            return json_response(
                405,
                "Method Not Allowed",
                &json!({"error": "method not allowed"}),
                vec![("Allow", "GET, HEAD, OPTIONS")],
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
        return resp;
    }

    if path == "/mcp" {
        if let Some(expected) = api_key
            && !is_authorized(headers, expected)
        {
            return json_response(
                401,
                "Unauthorized",
                &json!({"error": "unauthorized: provide Authorization: Bearer <key> or X-API-Key: <key>"}),
                vec![("WWW-Authenticate", "Bearer")],
            );
        }

        return match method {
            "POST" => handle_mcp_post(body),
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
    }

    json_response(
        404,
        "Not Found",
        &json!({"error": "not found", "endpoints": ["/mcp", "/health"]}),
        vec![],
    )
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

fn is_authorized(headers: &HashMap<String, String>, expected: &str) -> bool {
    if let Some(auth) = headers.get("authorization")
        && let Some((scheme, token)) = auth.split_once(' ')
        && scheme.eq_ignore_ascii_case("bearer")
        && constant_time_eq(token.trim().as_bytes(), expected.as_bytes())
    {
        return true;
    }
    if let Some(api_key) = headers.get("x-api-key")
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

fn write_http_response(stream: &mut TcpStream, resp: &HttpResponse) -> Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization, X-API-Key, Mcp-Session-Id, Mcp-Protocol-Version\r\n",
        resp.status,
        resp.reason,
        resp.body.len()
    );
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

    fn spawn_one_shot(api_key: Option<&'static str>) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let _ = handle_connection(stream, api_key);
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
    fn health_endpoint_returns_ok_without_auth() {
        let addr = spawn_one_shot(Some("secret-token"));
        let resp = send_raw(
            addr,
            "GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "resp: {resp}");
        assert!(resp.contains("\"status\":\"ok\""));
        assert!(resp.contains("\"service\":\"hongkong-pollution-skill\""));
    }

    #[test]
    fn mcp_endpoint_enforces_api_key_when_configured() {
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let addr = spawn_one_shot(Some("secret-token"));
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

        let addr2 = spawn_one_shot(Some("secret-token"));
        let authed = send_raw(
            addr2,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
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
    fn mcp_endpoint_handles_initialize_and_notification() {
        let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#;
        let addr = spawn_one_shot(None);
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
        let addr2 = spawn_one_shot(None);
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
    }
}
