//! Minimal MCP server over stdio (JSON-RPC 2.0, one message per line).

use anyhow::Result;
use chrono::NaiveDate;
use serde_json::{Value, json};
#[cfg(feature = "native")]
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::api::{Client, today_hkt};
use crate::render;

pub const MAX_STDIO_LINE_BYTES: usize = 2 * 1024 * 1024;
pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const SUPPORTED_VERSIONS: &[&str] = &["2025-06-18", "2024-11-05"];

#[cfg(feature = "native")]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BoundedLine {
    Eof,
    Line(String),
    TooLong,
}

#[cfg(feature = "native")]
pub(crate) async fn read_bounded_line<R: AsyncBufRead + Unpin>(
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
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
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
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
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

#[cfg(feature = "native")]
pub async fn serve(client: Client) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut stdout = tokio::io::stdout();
    loop {
        match read_bounded_line(&mut reader, MAX_STDIO_LINE_BYTES).await? {
            BoundedLine::Eof => break,
            BoundedLine::TooLong => {
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {
                        "code": -32600,
                        "message": format!("invalid request: line exceeds {MAX_STDIO_LINE_BYTES} bytes")
                    }
                });
                stdout
                    .write_all(format!("{}\n", serde_json::to_string(&response)?).as_bytes())
                    .await?;
                stdout.flush().await?;
            }
            BoundedLine::Line(line) => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let request = match serde_json::from_str::<Value>(line) {
                    Ok(request) => request,
                    Err(error) => {
                        let response = parse_error(error);
                        stdout
                            .write_all(
                                format!("{}\n", serde_json::to_string(&response)?).as_bytes(),
                            )
                            .await?;
                        stdout.flush().await?;
                        continue;
                    }
                };
                if request.is_array() {
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": null,
                        "error": {
                            "code": -32600,
                            "message": "invalid request: JSON-RPC batches are not supported"
                        }
                    });
                    stdout
                        .write_all(format!("{}\n", serde_json::to_string(&response)?).as_bytes())
                        .await?;
                    stdout.flush().await?;
                    continue;
                }
                let Some(response) = dispatch(&client, &request).await else {
                    continue;
                };
                stdout
                    .write_all(format!("{}\n", serde_json::to_string(&response)?).as_bytes())
                    .await?;
                stdout.flush().await?;
            }
        }
    }
    Ok(())
}

pub fn parse_error(error: serde_json::Error) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": {"code": -32700, "message": format!("parse error: {error}")}
    })
}

fn negotiate_protocol_version(params: Option<&Value>) -> &'static str {
    let requested = params
        .and_then(|value| value.get("protocolVersion"))
        .and_then(Value::as_str);
    requested
        .and_then(|version| SUPPORTED_VERSIONS.iter().copied().find(|&v| v == version))
        .unwrap_or(PROTOCOL_VERSION)
}

/// Dispatch one parsed JSON-RPC 2.0 request. Returns `None` for notifications.
pub async fn dispatch(client: &Client, request: &Value) -> Option<Value> {
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if method.starts_with("notifications/") {
        return None;
    }
    let id = request.get("id")?.clone();
    let response = match method {
        "initialize" => ok(
            id,
            json!({
                "protocolVersion": negotiate_protocol_version(request.get("params")),
                "capabilities": {"tools": {}},
                "serverInfo": {
                    "name": "hongkong-chinabus",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "ping" => ok(id, json!({})),
        "tools/list" => ok(id, json!({"tools": tools()})),
        "tools/call" => match call_tool(client, request).await {
            Ok(text) => ok(
                id,
                json!({"content": [{"type": "text", "text": text}], "isError": false}),
            ),
            Err(error) => ok(
                id,
                json!({
                    "content": [{"type": "text", "text": format!("{error:#}")}],
                    "isError": true
                }),
            ),
        },
        other => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": format!("method not found: {other}")}
        }),
    };
    Some(response)
}

fn ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn tools() -> Value {
    let live_annotations = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": true
    });
    json!([
        {
            "name": "border_wait_times",
            "description": "Live Immigration Department queue times at Hong Kong land boundary control points (Lo Wu, Lok Ma Chau, Shenzhen Bay, HZMB, Heung Yuen Wai, Huanggang, Man Kam To, Sha Tau Kok).",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "point": {"type": "string", "description": "Optional control point name or code, e.g. SBC or Shenzhen Bay."}
                }
            }
        },
        {
            "name": "search_cross_border_coaches",
            "description": "Live GoByBus cross-border coach departures between Hong Kong and mainland China or Macao, including prices and seats. Resolves station names such as 'China HK City' or 'MGM Cotai'.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from": {"type": "string", "description": "Boarding point name or GoByBus station id."},
                    "to": {"type": "string", "description": "Alighting point name or GoByBus station id."},
                    "date": {"type": "string", "description": "Travel date YYYY-MM-DD (Hong Kong time). Defaults to today."},
                    "limit": {"type": "number", "description": "Maximum departures to return (default 20)."}
                },
                "required": ["from", "to"]
            }
        },
        {
            "name": "cross_border_ferry_board",
            "description": "Live Marine Department berthing board for ferries between Hong Kong (China Ferry Terminal, Macau Ferry Terminal) and mainland China / Macao ports.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "port": {"type": "string", "description": "Filter by port or operator, e.g. Macao, Shekou, Zhuhai."},
                    "terminal": {"type": "string", "description": "cft (China Ferry Terminal) or mft (Macau Ferry Terminal)."},
                    "direction": {"type": "string", "description": "arrival or departure."}
                }
            }
        },
        {
            "name": "cross_border_rail_info",
            "description": "East Rail service to Lo Wu and Lok Ma Chau, and the official MTR high-speed rail timetable from West Kowloon to Shenzhen and Guangzhou. HSR results are scheduled departures, not live train times.",
            "annotations": live_annotations,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": {"type": "string", "enum": ["east-rail", "hsr"], "description": "Rail mode."},
                    "destination": {"type": "string", "description": "Station or destination slug/name; defaults to all."},
                    "limit": {"type": "number", "description": "Maximum HSR departures to return (default 40)."}
                },
                "required": ["mode"]
            }
        }
    ])
}

async fn call_tool(client: &Client, request: &Value) -> Result<String> {
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let arg = |key: &str| args.get(key).and_then(Value::as_str).map(ToOwned::to_owned);

    match name {
        "border_wait_times" => {
            let mut report = client.borders().await?;
            if let Some(filter) = arg("point") {
                let needle = filter.to_lowercase();
                report.points.retain(|item| {
                    item.code.to_lowercase() == needle
                        || item.name.to_lowercase().contains(&needle)
                        || item.name_zh.contains(&filter)
                });
            }
            Ok(render::borders(&report))
        }
        "search_cross_border_coaches" => {
            let from = arg("from").ok_or_else(|| anyhow::anyhow!("from is required"))?;
            let to = arg("to").ok_or_else(|| anyhow::anyhow!("to is required"))?;
            let (stations, adjacency) = client.coach_directory().await?;
            let origin = resolve(&stations, &adjacency, &from)?;
            let ids = adjacency
                .get(&origin.id)
                .ok_or_else(|| anyhow::anyhow!("{} has no cross-border departures", origin.name))?;
            let destinations: Vec<_> = ids
                .iter()
                .filter_map(|id| stations.iter().find(|station| &station.id == id).cloned())
                .collect();
            let arrival = resolve(&destinations, &adjacency, &to)?;
            let day = match arg("date") {
                Some(value) => NaiveDate::parse_from_str(&value, "%Y-%m-%d")?,
                None => today_hkt(),
            };
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
            let mut trips = client.coach_trips(&origin.id, &arrival.id, day).await?;
            trips.sort_by(|left, right| left.depart.cmp(&right.depart));
            trips.truncate(limit);
            Ok(render::coach_trips(
                &origin,
                &arrival,
                &day.to_string(),
                &trips,
            ))
        }
        "cross_border_ferry_board" => {
            let mut report = client.ferries().await?;
            if let Some(filter) = arg("port") {
                let needle = filter.to_lowercase();
                report.movements.retain(|item| {
                    item.port.to_lowercase().contains(&needle)
                        || item.operator.to_lowercase().contains(&needle)
                });
            }
            if let Some(filter) = arg("terminal") {
                let needle = filter.to_lowercase();
                let code = match needle.as_str() {
                    "cft" | "china" => "CFT".to_string(),
                    "mft" | "macau" | "macao" => "MFT".to_string(),
                    other => other.to_uppercase(),
                };
                report
                    .movements
                    .retain(|item| item.terminal.eq_ignore_ascii_case(&code));
            }
            if let Some(filter) = arg("direction") {
                report.movements.retain(|item| {
                    item.direction
                        .to_lowercase()
                        .starts_with(&filter.to_lowercase())
                });
            }
            Ok(render::ferries(&report))
        }
        "cross_border_rail_info" => match arg("mode").as_deref() {
            Some("east-rail") => Ok(render::east_rail(
                &arg("destination").unwrap_or_else(|| "all".to_string()),
            )),
            Some("hsr") => {
                let destination = arg("destination").unwrap_or_else(|| "all".to_string());
                let report = client.hsr_timetable(&destination).await?;
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(40) as usize;
                Ok(render::hsr_timetable(&report, limit))
            }
            other => anyhow::bail!("mode must be east-rail or hsr, got {other:?}"),
        },
        other => anyhow::bail!("unknown tool: {other}"),
    }
}

fn resolve(
    stations: &[crate::api::CoachStation],
    adjacency: &std::collections::HashMap<String, Vec<String>>,
    query: &str,
) -> Result<crate::api::CoachStation> {
    if let Some(station) = stations.iter().find(|station| station.id == query) {
        return Ok(station.clone());
    }
    let needle = query.to_lowercase();
    let exact: Vec<&crate::api::CoachStation> = stations
        .iter()
        .filter(|station| station.name.to_lowercase() == needle)
        .collect();
    if let Some(best) = exact
        .into_iter()
        .max_by_key(|station| adjacency.get(&station.id).map(Vec::len).unwrap_or(0))
        .cloned()
    {
        return Ok(best);
    }
    let mut matches: Vec<&crate::api::CoachStation> = stations
        .iter()
        .filter(|station| {
            station.name.to_lowercase().contains(&needle)
                || station.address.to_lowercase().contains(&needle)
        })
        .collect();
    matches.sort_by_key(|station| {
        (
            !station.name.to_lowercase().starts_with(&needle),
            station.name.len(),
        )
    });
    match matches.len() {
        0 => anyhow::bail!("no GoByBus station matches {query:?}"),
        1 => Ok(matches[0].clone()),
        _ => {
            let options: Vec<String> = matches
                .iter()
                .take(8)
                .map(|station| format!("{} ({})", station.name, station.id))
                .collect();
            anyhow::bail!(
                "{query:?} matches several stations: {}. Use a station id.",
                options.join(", ")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_tools_have_complete_annotations() {
        let listed = tools();
        let list = listed.as_array().unwrap();
        assert_eq!(list.len(), 4);
        for tool in list {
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
            assert_eq!(
                ann.get("openWorldHint").and_then(Value::as_bool),
                Some(true)
            );
        }
    }

    #[tokio::test]
    async fn protocol_version_negotiation_and_notifications() {
        let client = Client::new().unwrap();
        let v1 = dispatch(
            &client,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2024-11-05"}
            }),
        )
        .await
        .unwrap();
        assert_eq!(v1["result"]["protocolVersion"], "2024-11-05");

        let v2 = dispatch(
            &client,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "initialize",
                "params": {"protocolVersion": "1999-01-01"}
            }),
        )
        .await
        .unwrap();
        assert_eq!(v2["result"]["protocolVersion"], PROTOCOL_VERSION);

        assert!(
            dispatch(
                &client,
                &json!({"jsonrpc": "2.0", "method": "notifications/cancelled"})
            )
            .await
            .is_none()
        );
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
}
