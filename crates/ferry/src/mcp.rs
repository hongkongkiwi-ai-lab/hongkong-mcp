//! MCP JSON-RPC dispatch and stdio transport for ferry routes, ETAs and timetables.

use anyhow::{Result, bail};
use serde_json::{Value, json};
#[cfg(feature = "native")]
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::api::{self, Client, HttpBackend, Operator};

pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const SUPPORTED_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
#[cfg(feature = "native")]
pub const MAX_STDIO_LINE_BYTES: usize = 2 * 1024 * 1024;

#[cfg(feature = "native")]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LineRead {
    Eof,
    Line(String),
    TooLarge,
    InvalidUtf8,
}

#[cfg(feature = "native")]
pub(crate) async fn read_bounded_line<R: AsyncBufRead + Unpin>(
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
        }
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
    if buf.ends_with(b"\r") {
        buf.pop();
    }
    match String::from_utf8(buf) {
        Ok(line) => Ok(LineRead::Line(line)),
        Err(_) => Ok(LineRead::InvalidUtf8),
    }
}

#[cfg(feature = "native")]
pub async fn serve(client: Client) -> Result<()> {
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();
    eprintln!("hkferry MCP server listening on stdio");
    loop {
        let line = match read_bounded_line(&mut reader, MAX_STDIO_LINE_BYTES).await? {
            LineRead::Eof => break,
            LineRead::TooLarge => {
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
            LineRead::InvalidUtf8 => {
                let response = error_response(None, -32700, "parse error: invalid UTF-8");
                let mut out = serde_json::to_string(&response)?;
                out.push('\n');
                stdout.write_all(out.as_bytes()).await?;
                stdout.flush().await?;
                continue;
            }
            LineRead::Line(line) => line,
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

pub async fn dispatch<H: HttpBackend>(client: &Client<H>, request: &Value) -> Option<Value> {
    if request.is_array() {
        return Some(error_response(
            None,
            -32600,
            "invalid request: JSON-RPC batch requests are not supported",
        ));
    }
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
            "name": "hongkong-ferry-skill",
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

fn tools() -> Value {
    let open_world_read = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": true
    });
    json!({ "tools": [
        {
            "name": "list_ferry_routes",
            "description": "List Hong Kong ferry routes for HKKF, Sun Ferry, or both.",
            "annotations": open_world_read,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "operator": {"type": "string", "enum": ["all", "hkkf", "sunferry"], "description": "Operator filter. Default all."}
                }
            }
        },
        {
            "name": "get_ferry_eta",
            "description": "Next sailings for one Hong Kong ferry route.",
            "annotations": open_world_read,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "operator": {"type": "string", "enum": ["hkkf", "sunferry"]},
                    "route": {"type": "string", "description": "Route id, code, slug or name substring, e.g. '2', 'CECC', 'Cheung Chau'."},
                    "direction": {"type": "string", "enum": ["outbound", "inbound"], "description": "HKKF direction. Default outbound."}
                },
                "required": ["operator", "route"]
            }
        },
        {
            "name": "get_ferry_timetable",
            "description": "Published timetable for one Hong Kong ferry route.",
            "annotations": open_world_read,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "operator": {"type": "string", "enum": ["hkkf", "sunferry"]},
                    "route": {"type": "string", "description": "Route id, code, slug or name substring."},
                    "direction": {"type": "string", "enum": ["outbound", "inbound"], "description": "HKKF direction. Default outbound."}
                },
                "required": ["operator", "route"]
            }
        }
    ]})
}

async fn call<H: HttpBackend>(
    client: &Client<H>,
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
            "list_ferry_routes" => {
                let operator = args
                    .get("operator")
                    .and_then(Value::as_str)
                    .unwrap_or("all");
                let routes = if operator.eq_ignore_ascii_case("all") {
                    client.all_routes().await?
                } else {
                    client.routes(Operator::parse(operator)?).await?
                };
                Ok(serde_json::to_value(routes)?)
            }
            "get_ferry_eta" => {
                let operator = required_operator(&args)?;
                let query = args
                    .get("route")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("route is required"))?;
                let direction = optional_direction(&args)?;
                let routes = client.routes(operator).await?;
                let route = api::find_route(&routes, query)
                    .ok_or_else(|| anyhow::anyhow!("unknown route '{query}'"))?;
                let report = client.eta(operator, route, direction.as_deref()).await?;
                Ok(serde_json::to_value(report)?)
            }
            "get_ferry_timetable" => {
                let operator = required_operator(&args)?;
                let query = args
                    .get("route")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("route is required"))?;
                let direction = optional_direction(&args)?;
                let routes = client.routes(operator).await?;
                let route = api::find_route(&routes, query)
                    .ok_or_else(|| anyhow::anyhow!("unknown route '{query}'"))?;
                let report = client
                    .timetable(operator, route, direction.as_deref())
                    .await?;
                Ok(serde_json::to_value(report)?)
            }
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
                "content": [{"type": "text", "text": format!("{error:#}")}],
                "isError": true
            }),
        ),
    }
}

fn required_operator(args: &Value) -> Result<Operator> {
    let operator = args
        .get("operator")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("operator is required"))?;
    Operator::parse(operator)
}

fn optional_direction(args: &Value) -> Result<Option<String>> {
    let direction = args
        .get("direction")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    if let Some(value) = &direction
        && !matches!(value.as_str(), "outbound" | "inbound")
    {
        bail!("direction must be outbound or inbound");
    }
    Ok(direction)
}

fn success(id: Option<Value>, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub fn error_response(id: Option<Value>, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "native")]
    #[tokio::test]
    async fn rejects_json_rpc_batch_arrays() {
        let client = Client::new().unwrap();
        let batch = json!([
            { "jsonrpc": "2.0", "id": 1, "method": "ping" },
            { "jsonrpc": "2.0", "id": 2, "method": "ping" }
        ]);
        let resp = dispatch(&client, &batch).await.unwrap();
        assert_eq!(resp["error"]["code"], -32600);
        assert!(resp["error"]["message"].as_str().unwrap().contains("batch"));
    }

    #[test]
    fn every_tool_has_complete_annotations() {
        let list = tools();
        let entries = list["tools"].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        for tool in entries {
            let ann = tool
                .get("annotations")
                .expect("every tool must define annotations");
            assert_eq!(ann["readOnlyHint"], true);
            assert_eq!(ann["destructiveHint"], false);
            assert_eq!(ann["idempotentHint"], true);
            assert_eq!(ann["openWorldHint"], true);
        }
    }

    #[cfg(feature = "native")]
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
