//! Minimal MCP server over stdio.
//!
//! The transport is JSON-RPC 2.0, one object per line. This implements the
//! subset the skills use: `initialize`, `ping`, `tools/list` and `tools/call`.
//!
//! Two behaviours matter more than the rest:
//! - A tool that fails returns `"isError": true` inside a successful `tools/call`
//!   result. Returning a JSON-RPC error instead makes clients drop the call (and
//!   sometimes the session), so upstream outages would look like a broken server.
//! - The server never builds a Tokio runtime of its own. It is an `async fn`
//!   that runs on the caller's `#[tokio::main]` so handlers cannot panic with
//!   "Cannot start a runtime from within a runtime".
//!
//! Not implemented: prompts, resources, sampling, pagination and notifications.
//! None of the weather, airport, MTR and Ma Wan skills use them.

use std::future::Future;

use anyhow::Result;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Latest MCP protocol revision this server can speak, newest first.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// Revisions this server accepts, newest first.
pub const SUPPORTED_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Maximum allowed size of a single JSON-RPC stdio line (2 MiB).
pub const MAX_STDIO_LINE_BYTES: usize = 2 * 1024 * 1024;

/// MCP tool annotations describing read-only / side-effect characteristics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolAnnotations {
    pub read_only_hint: bool,
    pub destructive_hint: bool,
    pub idempotent_hint: bool,
    pub open_world_hint: bool,
}

impl ToolAnnotations {
    pub fn to_json(&self) -> Value {
        json!({
            "readOnlyHint": self.read_only_hint,
            "destructiveHint": self.destructive_hint,
            "idempotentHint": self.idempotent_hint,
            "openWorldHint": self.open_world_hint,
        })
    }
}

/// One tool advertised by `tools/list`.
#[derive(Debug, Clone)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub annotations: Option<ToolAnnotations>,
}

impl Tool {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema,
            annotations: None,
        }
    }

    pub fn with_annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = Some(annotations);
        self
    }

    /// The object placed in the `tools` array of a `tools/list` response.
    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
        });
        if let Some(annotations) = self.annotations
            && let Some(map) = obj.as_object_mut()
        {
            map.insert("annotations".into(), annotations.to_json());
        }
        obj
    }
}

/// Pick the protocol revision to answer with. A client that asks for a
/// supported revision keeps it. Anything else gets the server's preferred
/// revision, which is what the specification asks for.
pub fn negotiate(requested: Option<&str>) -> &'static str {
    requested
        .and_then(|value| {
            SUPPORTED_VERSIONS
                .iter()
                .find(|supported| **supported == value)
        })
        .copied()
        .unwrap_or(PROTOCOL_VERSION)
}

/// Build the `initialize` result.
pub fn initialize_result(requested: Option<&str>, server_name: &str, version: &str) -> Value {
    json!({
        "protocolVersion": negotiate(requested),
        "capabilities": { "tools": {} },
        "serverInfo": {
            "name": server_name,
            "version": version,
        }
    })
}

/// Build the `tools/list` result.
pub fn tools_result(tools: &[Tool]) -> Value {
    let entries: Vec<Value> = tools.iter().map(Tool::to_json).collect();
    json!({ "tools": entries })
}

/// A successful JSON-RPC response.
pub fn success(id: Option<Value>, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

/// A JSON-RPC protocol error.
pub fn error(id: Option<Value>, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}

/// Wrap a tool payload as a successful `tools/call` result.
///
/// String payloads are sent as text only; everything else is pretty-printed
/// and also exposed as `structuredContent`.
pub fn tool_result(value: Value) -> Value {
    let (text, structured) = match &value {
        Value::String(text) => (text.clone(), None),
        other => (
            serde_json::to_string_pretty(other).unwrap_or_default(),
            Some(other.clone()),
        ),
    };
    let mut result = json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false,
    });
    if let Some(structured) = structured {
        result["structuredContent"] = structured;
    }
    result
}

/// Wrap a tool error as an `isError: true` result.
pub fn tool_error(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true,
    })
}

/// Outcome of reading one bounded newline-delimited frame from stdio.
#[derive(Debug, PartialEq, Eq)]
pub enum LineRead {
    Eof,
    Line(String),
    TooLarge,
    InvalidUtf8,
}

/// Read one `\n`-terminated line up to `max_bytes`, draining any oversized remainder
/// until `\n` or EOF so subsequent lines remain aligned.
pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<LineRead> {
    let mut buf = Vec::new();
    let mut exceeded = false;

    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if exceeded {
                return Ok(LineRead::TooLarge);
            }
            if buf.is_empty() {
                return Ok(LineRead::Eof);
            }
            break;
        }

        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let chunk = &available[..pos];
            if !exceeded {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    exceeded = true;
                    buf.clear();
                } else {
                    buf.extend_from_slice(chunk);
                }
            }
            reader.consume(pos + 1);
            if exceeded {
                return Ok(LineRead::TooLarge);
            }
            break;
        } else {
            let len = available.len();
            if !exceeded {
                if buf.len().saturating_add(len) > max_bytes {
                    exceeded = true;
                    buf.clear();
                } else {
                    buf.extend_from_slice(available);
                }
            }
            reader.consume(len);
        }
    }

    if buf.ends_with(b"\r") {
        buf.pop();
    }
    match String::from_utf8(buf) {
        Ok(line) => Ok(LineRead::Line(line)),
        Err(_) => Ok(LineRead::InvalidUtf8),
    }
}

/// Serve one MCP session over stdin and stdout.
///
/// The handler receives the tool name and its arguments and returns either a
/// payload (`tool_result`) or a human-readable failure (`tool_error`). Unknown
/// tool names are rejected here, before the handler runs.
pub async fn serve_stdio<F, Fut>(
    server_name: &str,
    server_version: &str,
    tools: Vec<Tool>,
    mut handler: F,
) -> Result<()>
where
    F: FnMut(String, Value) -> Fut,
    Fut: Future<Output = Result<Value, String>>,
{
    let names: Vec<String> = tools.iter().map(|tool| tool.name.clone()).collect();
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();

    loop {
        let line = match read_bounded_line(&mut reader, MAX_STDIO_LINE_BYTES).await? {
            LineRead::Eof => break,
            LineRead::TooLarge => {
                write_frame(
                    &mut stdout,
                    &error(
                        None,
                        -32600,
                        &format!("invalid request: line exceeds {MAX_STDIO_LINE_BYTES} bytes"),
                    ),
                )
                .await?;
                continue;
            }
            LineRead::InvalidUtf8 => {
                write_frame(
                    &mut stdout,
                    &error(None, -32700, "parse error: invalid UTF-8"),
                )
                .await?;
                continue;
            }
            LineRead::Line(line) => line,
        };

        if line.trim().is_empty() {
            continue;
        }

        let request: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(cause) => {
                write_frame(
                    &mut stdout,
                    &error(None, -32700, &format!("parse error: {cause}")),
                )
                .await?;
                continue;
            }
        };

        if request.is_array() {
            write_frame(
                &mut stdout,
                &error(None, -32600, "batch requests are not supported"),
            )
            .await?;
            continue;
        }

        // No id means a notification (for example notifications/initialized).
        let Some(id) = request.get("id").cloned() else {
            continue;
        };

        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();

        let response = match method {
            "initialize" => {
                let requested = request
                    .get("params")
                    .and_then(|params| params.get("protocolVersion"))
                    .and_then(Value::as_str);
                success(
                    Some(id),
                    initialize_result(requested, server_name, server_version),
                )
            }
            "ping" => success(Some(id), json!({})),
            "tools/list" => success(Some(id), tools_result(&tools)),
            "tools/call" => {
                let params = request.get("params");
                let name = params
                    .and_then(|params| params.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !names.iter().any(|known| known == name) {
                    error(Some(id), -32602, &format!("unknown tool: {name}"))
                } else {
                    let arguments = params
                        .and_then(|params| params.get("arguments"))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    match handler(name.to_string(), arguments).await {
                        Ok(value) => success(Some(id), tool_result(value)),
                        Err(message) => success(Some(id), tool_error(&message)),
                    }
                }
            }
            other => error(Some(id), -32601, &format!("method not found: {other}")),
        };

        write_frame(&mut stdout, &response).await?;
    }

    Ok(())
}

async fn write_frame(stdout: &mut tokio::io::Stdout, response: &Value) -> Result<()> {
    stdout
        .write_all(serde_json::to_string(response)?.as_bytes())
        .await?;
    stdout.write_all(b"\n").await?;
    stdout.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools() -> Vec<Tool> {
        vec![
            Tool::new(
                "hko_warnings",
                "Active warnings",
                json!({ "type": "object", "properties": {} }),
            )
            .with_annotations(ToolAnnotations {
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
                open_world_hint: true,
            }),
        ]
    }

    #[test]
    fn negotiates_known_versions_and_falls_back() {
        assert_eq!(negotiate(Some("2025-06-18")), "2025-06-18");
        assert_eq!(negotiate(Some("2025-03-26")), "2025-03-26");
        assert_eq!(negotiate(Some("2024-11-05")), "2024-11-05");
        assert_eq!(negotiate(Some("1999-01-01")), PROTOCOL_VERSION);
        assert_eq!(negotiate(None), PROTOCOL_VERSION);
    }

    #[test]
    fn initialize_advertises_tools_and_version() {
        let result = initialize_result(Some("2024-11-05"), "test-skill", "1.2.3");
        assert_eq!(result["protocolVersion"], "2024-11-05");
        assert!(result["capabilities"]["tools"].is_object());
        assert_eq!(result["serverInfo"]["name"], "test-skill");
        assert_eq!(result["serverInfo"]["version"], "1.2.3");
    }

    #[test]
    fn tools_list_has_the_expected_shape() {
        let result = tools_result(&tools());
        let listed = result["tools"].as_array().expect("tools array");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["name"], "hko_warnings");
        assert!(listed[0]["inputSchema"].is_object());
        assert_eq!(listed[0]["annotations"]["readOnlyHint"], true);
        assert_eq!(listed[0]["annotations"]["destructiveHint"], false);
        assert_eq!(listed[0]["annotations"]["idempotentHint"], true);
        assert_eq!(listed[0]["annotations"]["openWorldHint"], true);
    }

    #[test]
    fn failures_are_tool_errors_not_protocol_errors() {
        let result = tool_error("upstream unavailable");
        assert_eq!(result["isError"], true);
        assert_eq!(result["content"][0]["text"], "upstream unavailable");
        assert!(result.get("structuredContent").is_none());
    }

    #[test]
    fn object_payloads_carry_structured_content() {
        let result = tool_result(json!({ "count": 0, "warnings": [] }));
        assert_eq!(result["isError"], false);
        assert_eq!(result["structuredContent"]["count"], 0);
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("count")
        );
    }

    #[test]
    fn string_payloads_stay_text_only() {
        let result = tool_result(Value::String("table".into()));
        assert_eq!(result["content"][0]["text"], "table");
        assert!(result.get("structuredContent").is_none());
    }

    #[tokio::test]
    async fn bounded_line_reader_enforces_limit_and_recovers() {
        let data = b"ok\n0123456789abcdef\nafter\r\n";
        let mut reader = BufReader::new(&data[..]);
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::Line("ok".into())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::TooLarge
        );
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::Line("after".into())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            LineRead::Eof
        );
    }
}
