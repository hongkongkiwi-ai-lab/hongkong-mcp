//! Offline regression tests for the MCP streamable HTTP transport.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

struct Server {
    child: Child,
    address: String,
}

impl Server {
    fn spawn() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hkjc"))
            .args(["mcp", "--http", "127.0.0.1:0", "--token", "test-secret"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn HTTP MCP server");
        let stderr = child.stderr.take().expect("server stderr");
        let mut line = String::new();
        BufReader::new(stderr)
            .read_line(&mut line)
            .expect("read server address");
        let address = line
            .trim()
            .strip_prefix("hkjc MCP server listening on http://")
            .and_then(|rest| rest.strip_suffix("/mcp"))
            .unwrap_or_else(|| panic!("unexpected server line: {line:?}"))
            .to_string();
        Self { child, address }
    }

    fn request(&self, method: &str, path: &str, body: &str, token: Option<&str>) -> Response {
        let mut stream = TcpStream::connect(&self.address).expect("connect to MCP HTTP server");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("read timeout");
        let authorization = token
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n{authorization}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.address,
            body.len()
        );
        stream
            .write_all(request.as_bytes())
            .expect("write HTTP request");
        stream.flush().expect("flush HTTP request");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("read HTTP response");
        Response::parse(&raw)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Response {
    status: u16,
    body: String,
}

impl Response {
    fn parse(raw: &[u8]) -> Self {
        let text = String::from_utf8(raw.to_vec()).expect("UTF-8 response");
        let (head, body) = text
            .split_once("\r\n\r\n")
            .unwrap_or_else(|| panic!("malformed HTTP response: {text:?}"));
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("missing HTTP status: {head:?}"));
        Self {
            status,
            body: body.to_string(),
        }
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|error| panic!("response was not JSON ({error}): {:?}", self.body))
    }
}

#[test]
fn http_transport_serves_mcp_and_requires_its_token() {
    let server = Server::spawn();

    let unauthorized = server.request(
        "POST",
        "/mcp",
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string(),
        None,
    );
    assert_eq!(unauthorized.status, 401);

    let initialize = server.request(
        "POST",
        "/mcp",
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "hkjc-http-test", "version": "0" }
            }
        })
        .to_string(),
        Some("test-secret"),
    );
    assert_eq!(initialize.status, 200);
    let initialize = initialize.json();
    assert_eq!(initialize["id"], 1);
    assert_eq!(initialize["result"]["protocolVersion"], "2025-06-18");

    let list = server.request(
        "POST",
        "/mcp",
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }).to_string(),
        Some("test-secret"),
    );
    assert_eq!(list.status, 200);
    let list = list.json();
    assert_eq!(list["id"], 2);
    assert_eq!(
        list["result"]["tools"]
            .as_array()
            .expect("tools array")
            .len(),
        18
    );

    let notification = server.request(
        "POST",
        "/mcp",
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
        Some("test-secret"),
    );
    assert_eq!(notification.status, 202);
    assert!(notification.body.is_empty());

    let health = server.request("GET", "/health", "", None);
    assert_eq!(health.status, 200);
    let health = health.json();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["service"], "hongkong-jockeyclub-skill");

    let get = server.request("GET", "/mcp", "", Some("test-secret"));
    assert_eq!(get.status, 405);
}

#[test]
fn standalone_mcp_http_supports_host_port_and_api_key() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hkjc-mcp"))
        .args([
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--api-key",
            "api-key-123",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn standalone HTTP MCP server");
    let stderr = child.stderr.take().expect("server stderr");
    let mut line = String::new();
    BufReader::new(stderr)
        .read_line(&mut line)
        .expect("read server address");
    let address = line
        .trim()
        .strip_prefix("hkjc MCP server listening on http://")
        .and_then(|rest| rest.strip_suffix("/mcp"))
        .unwrap_or_else(|| panic!("unexpected server line: {line:?}"))
        .to_string();
    let server = Server { child, address };

    let health = server.request("GET", "/health", "", None);
    assert_eq!(health.status, 200);
    assert_eq!(health.json()["status"], "ok");

    let unauthorized = server.request(
        "POST",
        "/mcp",
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string(),
        None,
    );
    assert_eq!(unauthorized.status, 401);

    let ok = server.request(
        "POST",
        "/mcp",
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string(),
        Some("api-key-123"),
    );
    assert_eq!(ok.status, 200);
    assert_eq!(ok.json()["id"], 1);
}

impl Server {
    fn raw_request(&self, raw: &str) -> Response {
        let mut stream = TcpStream::connect(&self.address).expect("connect to MCP HTTP server");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("read timeout");
        stream
            .write_all(raw.as_bytes())
            .expect("write raw HTTP request");
        stream.flush().expect("flush raw HTTP request");
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .expect("read HTTP response");
        Response::parse(&response)
    }

    fn spawn_with_args(args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hkjc-mcp"))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn standalone HTTP MCP server");
        let stderr = child.stderr.take().expect("server stderr");
        let mut line = String::new();
        BufReader::new(stderr)
            .read_line(&mut line)
            .expect("read server address");
        let address = line
            .trim()
            .strip_prefix("hkjc MCP server listening on http://")
            .and_then(|rest| rest.strip_suffix("/mcp"))
            .unwrap_or_else(|| panic!("unexpected server line: {line:?}"))
            .to_string();
        Self { child, address }
    }
}

#[test]
fn http_hardening_origin_host_protocol_and_smuggling_checks() {
    let server = Server::spawn_with_args(&[
        "--host",
        "127.0.0.1",
        "--port",
        "0",
        "--api-key",
        "test-key",
        "--allowed-origins",
        "https://trusted.example.com",
    ]);

    let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string();

    // Reject Origin bypasses with 403.
    for bad_origin in [
        "http://evil.example.com",
        "http://localhost@evil.example.com",
        "http://localhost/evil",
    ] {
        let raw = format!(
            "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer test-key\r\nOrigin: {bad_origin}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ping}",
            server.address,
            ping.len()
        );
        let resp = server.raw_request(&raw);
        assert_eq!(resp.status, 403, "origin {bad_origin} should be rejected");
    }

    // Allow explicitly configured origin and case-insensitive Bearer.
    let raw = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: bearer test-key\r\nOrigin: https://trusted.example.com\r\nMCP-Protocol-Version: 2025-03-26\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ping}",
        server.address,
        ping.len()
    );
    let resp = server.raw_request(&raw);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.json()["id"], 1);

    // Reject unsupported MCP-Protocol-Version.
    let raw = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer test-key\r\nMCP-Protocol-Version: 1999-01-01\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ping}",
        server.address,
        ping.len()
    );
    let resp = server.raw_request(&raw);
    assert_eq!(resp.status, 400);

    // Reject foreign Host header on loopback bind (DNS rebinding guard).
    let raw = "GET /health HTTP/1.1\r\nHost: attacker.example.com\r\nConnection: close\r\n\r\n";
    let resp = server.raw_request(raw);
    assert_eq!(resp.status, 403);

    // Reject duplicate Content-Length and Transfer-Encoding.
    let raw = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer test-key\r\nContent-Type: application/json\r\nContent-Length: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ping}",
        server.address,
        ping.len(),
        ping.len()
    );
    let resp = server.raw_request(&raw);
    assert_eq!(resp.status, 400);

    let raw = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer test-key\r\nTransfer-Encoding: chunked\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n0\r\n\r\n",
        server.address
    );
    let resp = server.raw_request(&raw);
    assert_eq!(resp.status, 400);
}

#[test]
fn non_loopback_bind_requires_api_key_unless_explicitly_opted_in() {
    let output = Command::new(env!("CARGO_BIN_EXE_hkjc-mcp"))
        .args(["--host", "0.0.0.0", "--port", "0"])
        .env_remove("MCP_API_KEY")
        .env_remove("HKJC_MCP_TOKEN")
        .env_remove("MCP_ALLOW_UNAUTHENTICATED")
        .output()
        .expect("run hkjc-mcp on 0.0.0.0");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("refusing to expose"),
        "expected auth guard error, got: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn http_server_shuts_down_gracefully_on_sigterm() {
    let mut server = Server::spawn_with_args(&["--host", "127.0.0.1", "--port", "0"]);
    let pid = server.child.id().to_string();
    let status = Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("send SIGTERM");
    assert!(status.success());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(exit) = server.child.try_wait().expect("poll server exit") {
            assert!(exit.success(), "expected clean exit on SIGTERM, got {exit}");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "server did not exit within 5s after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}
