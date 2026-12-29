//! MCP JSON-RPC dispatch and stdio transport for restaurant sources.

use anyhow::{Result, bail};
use serde_json::{Value, json};
#[cfg(feature = "native")]
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};

#[cfg(feature = "native")]
use crate::api::Client;
use crate::api::{self, ApiClient, HttpBackend};

pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const SUPPORTED_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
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
    eprintln!("hkrestaurant MCP server listening on stdio");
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

pub async fn dispatch<H: HttpBackend>(client: &ApiClient<H>, request: &Value) -> Option<Value> {
    if request.is_array() {
        return Some(error_response(
            None,
            -32600,
            "invalid request: JSON-RPC batch requests are not supported",
        ));
    }
    if !request.is_object() {
        return Some(error_response(
            None,
            -32600,
            "invalid request: expected a JSON object",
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
            "name": "hongkong-restaurant-skill",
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
    let closed_world_read = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    });
    json!({ "tools": [
        {
            "name": "search_restaurant_licences",
            "description": "Search the official FEHD list of licensed restaurants by name, address, district or licence type.",
            "annotations": open_world_read,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Restaurant name or address substring."},
                    "district": {"type": "string", "description": "District substring, e.g. Central, Yau Tsim, Islands."},
                    "type": {"type": "string", "description": "Licence type substring or code: General, Light Refreshment, Marine, RL, RR, MR."},
                    "limit": {"type": "integer", "minimum": 0, "description": "Maximum rows; 0 means all. Default 50."}
                }
            }
        },
        {
            "name": "search_openrice",
            "description": "Search OpenRice Hong Kong by cuisine, dish or restaurant name. Uses the public website JSON endpoint.",
            "annotations": open_world_read,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Cuisine, dish or restaurant name."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 150, "description": "Maximum rows. Default 15."}
                },
                "required": ["query"]
            }
        },
        {
            "name": "list_foodpanda_vendors",
            "description": "List Foodpanda vendors delivering near a Hong Kong coordinate, optionally filtered client-side by name or cuisine.",
            "annotations": open_world_read,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lat": {"type": "number", "description": "Latitude, e.g. 22.2793."},
                    "lng": {"type": "number", "description": "Longitude, e.g. 114.1628."},
                    "query": {"type": "string", "description": "Restaurant name or cuisine filter."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 48, "description": "Maximum rows. Default 24."}
                },
                "required": ["lat", "lng"]
            }
        },
        {
            "name": "list_restaurant_sources",
            "description": "Describe each restaurant source, its coverage, and known limitations (including Keeta not being supported).",
            "annotations": closed_world_read,
            "inputSchema": {"type": "object", "properties": {}}
        }
    ]})
}

async fn call<H: HttpBackend>(
    client: &ApiClient<H>,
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
            "search_restaurant_licences" => {
                let mut report = client.licences().await?;
                api::filter_licences(
                    &mut report,
                    args.get("query").and_then(Value::as_str),
                    args.get("district").and_then(Value::as_str),
                    args.get("type").and_then(Value::as_str),
                );
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize)
                    .unwrap_or(50);
                if limit > 0 {
                    report.restaurants.truncate(limit);
                    report.count = report.restaurants.len();
                }
                Ok(serde_json::to_value(report)?)
            }
            "search_openrice" => {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("query is required"))?;
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize)
                    .unwrap_or(15);
                Ok(serde_json::to_value(client.openrice(query, limit).await?)?)
            }
            "list_foodpanda_vendors" => {
                let lat = args
                    .get("lat")
                    .and_then(Value::as_f64)
                    .ok_or_else(|| anyhow::anyhow!("lat is required"))?;
                let lng = args
                    .get("lng")
                    .and_then(Value::as_f64)
                    .ok_or_else(|| anyhow::anyhow!("lng is required"))?;
                if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lng) {
                    bail!("lat must be -90..90 and lng must be -180..180");
                }
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize)
                    .unwrap_or(24);
                let vendors = client
                    .foodpanda(
                        lat,
                        lng,
                        args.get("query").and_then(Value::as_str),
                        limit,
                    )
                    .await?;
                Ok(serde_json::to_value(vendors)?)
            }
            "list_restaurant_sources" => {
                // Keep this in sync with the CLI's `sources` command.
                Ok(json!({
                    "sources": [
                        {"id": "fehd", "name": "FEHD restaurant licences", "kind": "official open data", "auth": "none"},
                        {"id": "openrice", "name": "OpenRice search", "kind": "undocumented public endpoint", "auth": "none"},
                        {"id": "foodpanda", "name": "Foodpanda nearby vendors", "kind": "undocumented public endpoint", "auth": "none"},
                        {"id": "keeta", "name": "Keeta", "kind": "not supported", "auth": "merchant credentials required"}
                    ]
                }))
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
            {"jsonrpc": "2.0", "id": 1, "method": "ping"},
            {"jsonrpc": "2.0", "id": 2, "method": "ping"}
        ]);
        let resp = dispatch(&client, &batch).await.unwrap();
        assert_eq!(resp["error"]["code"], -32600);
        assert!(resp["error"]["message"].as_str().unwrap().contains("batch"));
    }

    #[test]
    fn every_tool_has_complete_annotations() {
        let list = tools();
        let entries = list["tools"].as_array().unwrap();
        assert_eq!(entries.len(), 4);
        for tool in entries {
            let ann = tool
                .get("annotations")
                .expect("every tool must define annotations");
            assert_eq!(ann["readOnlyHint"], true);
            assert_eq!(ann["destructiveHint"], false);
            assert_eq!(ann["idempotentHint"], true);
            assert!(ann["openWorldHint"].is_boolean());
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
