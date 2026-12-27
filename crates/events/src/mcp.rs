//! MCP over stdio for Hong Kong event sources.

use anyhow::{Result, bail};
use chrono::NaiveDate;
use serde_json::{Value, json};
#[cfg(feature = "native")]
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::api::{self, Client, Filter};

pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const SUPPORTED_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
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

#[cfg(feature = "native")]
pub async fn serve(client: Client) -> Result<()> {
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();
    eprintln!("hkevents MCP server listening on stdio");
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

pub async fn dispatch(client: &Client, request: &Value) -> Option<Value> {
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
            "name": "hongkong-events-skill",
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

fn tools() -> Value {
    let read_only_open_world = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": true
    });
    let read_only_closed_world = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    });
    json!({ "tools": [
        {
            "name": "list_hk_events",
            "description": "Upcoming Hong Kong events from the compiled-in sources, filtered by date, venue, source, free-text query and free admission.",
            "annotations": read_only_open_world,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from": {"type": "string", "description": "First date, YYYY-MM-DD. Default today."},
                    "days": {"type": "integer", "minimum": 0, "description": "Days from `from`; 0 means all. Default 30."},
                    "venue": {"type": "string", "description": "Venue name substring."},
                    "source": {"type": "string", "description": "Comma-separated source slugs, for example lcsd,popticket. Default all compiled in."},
                    "query": {"type": "string", "description": "Free-text search in title, description and presenter."},
                    "free": {"type": "boolean", "description": "Only programmes marked Free."},
                    "limit": {"type": "integer", "minimum": 0, "description": "Maximum rows; 0 means all. Default 30."}
                }
            }
        },
        {
            "name": "get_hk_event",
            "description": "Full details for one event id from list_hk_events.",
            "annotations": read_only_open_world,
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "string", "description": "Programme id from list_hk_events."}},
                "required": ["id"]
            }
        },
        {
            "name": "list_event_venues",
            "description": "LCSD cultural venues, with a name or district filter.",
            "annotations": read_only_open_world,
            "inputSchema": {
                "type": "object",
                "properties": {"query": {"type": "string", "description": "Venue name or district substring."}}
            }
        },
        {
            "name": "list_event_sources",
            "description": "Event sources compiled into this server, with their kind (official, ticketing, venue or promoter).",
            "annotations": read_only_closed_world,
            "inputSchema": {"type": "object", "properties": {}}
        }
    ]})
}

async fn call(client: &Client, id: Option<Value>, params: Option<&Value>) -> Value {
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
            "list_hk_events" => {
                let from = match args.get("from").and_then(Value::as_str) {
                    Some(value) => NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d")
                        .map_err(|_| anyhow::anyhow!("from must be YYYY-MM-DD"))?,
                    None => api::hong_kong_today(),
                };
                let days = args.get("days").and_then(Value::as_i64).unwrap_or(30);
                if days < 0 {
                    bail!("days must be zero or positive");
                }
                let to = if days == 0 {
                    None
                } else {
                    Some(from + chrono::Days::new(days as u64))
                };
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize)
                    .unwrap_or(30);
                let index = client.load(days).await?;
                for warning in &index.warnings {
                    eprintln!("warning: {warning}");
                }
                let events = api::filter_events(
                    &index.events,
                    &Filter {
                        from: Some(from),
                        to,
                        venue: args
                            .get("venue")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        query: args
                            .get("query")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        sources: source_filter(args.get("source")),
                        free_only: args.get("free").and_then(Value::as_bool).unwrap_or(false),
                        limit,
                    },
                );
                Ok(serde_json::to_value(events)?)
            }
            "get_hk_event" => {
                let id = args
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("id is required"))?;
                let index = client.load(365).await?;
                let event = index
                    .events
                    .iter()
                    .find(|event| event.id == id)
                    .ok_or_else(|| anyhow::anyhow!("no event with id {id}"))?;
                Ok(serde_json::to_value(event)?)
            }
            "list_event_venues" => {
                let index = client.load(0).await?;
                let mut venues = index.venues;
                if let Some(query) = args.get("query").and_then(Value::as_str) {
                    let needle = query.to_lowercase();
                    venues.retain(|venue| {
                        venue.name_en.to_lowercase().contains(&needle)
                            || venue.name_zh.contains(query)
                    });
                }
                Ok(serde_json::to_value(venues)?)
            }
            "list_event_sources" => Ok(serde_json::to_value(Client::sources())?),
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

fn source_filter(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(value)) => value
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(Value::as_str)
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        _ => Vec::new(),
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
