//! JSON-RPC 2.0 over stdio: the `hkpollution mcp` server.
//!
//! One JSON object per line in, one JSON object per line out. Unknown methods
//! answer `-32601`, unparsable lines answer `-32700`, and the loop never exits
//! on a bad request — it keeps serving until stdin closes.

#[cfg(feature = "native")]
use std::io::{BufRead, Write};

use serde_json::{Value, json};

use crate::advice::{self, Lang};
use crate::error::{Error, Result};
use crate::model::resolve_station;
use crate::{
    VERSION, aqhi, brief, digest, doctor, epd_app, http, pollutants, praise, radiation, recycling,
    redtide, stats, uv, watch, water, weather,
};

/// Newest MCP protocol revision this server implements.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// Revisions this server still answers for older clients.
pub const SUPPORTED_VERSIONS: [&str; 2] = ["2025-06-18", "2024-11-05"];

/// Maximum allowed size of a single JSON-RPC stdio line (2 MiB).
#[cfg(feature = "native")]
pub const MAX_STDIO_LINE_BYTES: usize = 2 * 1024 * 1024;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

#[cfg(feature = "native")]
#[derive(Debug, PartialEq, Eq)]
enum LineRead {
    Line(String),
    TooLarge,
    Eof,
}

#[cfg(feature = "native")]
fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> std::io::Result<LineRead> {
    let mut buf = Vec::new();
    let mut oversized = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() && !oversized {
                return Ok(LineRead::Eof);
            }
            if oversized {
                return Ok(LineRead::TooLarge);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if !oversized {
                if buf.len().saturating_add(pos) > max_bytes {
                    oversized = true;
                } else {
                    buf.extend_from_slice(&available[..pos]);
                }
            }
            reader.consume(pos + 1);
            if oversized {
                return Ok(LineRead::TooLarge);
            }
            break;
        }
        let len = available.len();
        if !oversized {
            if buf.len().saturating_add(len) > max_bytes {
                oversized = true;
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
    String::from_utf8(buf)
        .map(LineRead::Line)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Serve JSON-RPC on stdin/stdout until stdin reaches EOF.
///
/// # Errors
///
/// Returns [`Error::Io`] when stdin or stdout fails.
#[cfg(feature = "native")]
pub fn serve() -> Result<()> {
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let mut stdout = std::io::BufWriter::new(std::io::stdout().lock());
    loop {
        let response = match read_bounded_line(&mut reader, MAX_STDIO_LINE_BYTES)? {
            LineRead::Eof => break,
            LineRead::TooLarge => Some(error_response(
                None,
                INVALID_REQUEST,
                &format!("request line exceeds maximum size of {MAX_STDIO_LINE_BYTES} bytes"),
            )),
            LineRead::Line(line) => {
                if line.trim().is_empty() {
                    continue;
                }
                handle_line(&line)
            }
        };
        if let Some(response) = response {
            let encoded = serde_json::to_string(&response)?;
            writeln!(stdout, "{encoded}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// Turn one JSON-RPC payload string into an optional response.
#[must_use]
#[maybe_async::maybe_async]
pub async fn handle_line(line: &str) -> Option<Value> {
    match serde_json::from_str::<Value>(line) {
        Ok(request) => handle_value(&request).await,
        Err(error) => Some(error_response(
            None,
            PARSE_ERROR,
            &format!("parse error: {error}"),
        )),
    }
}

/// Dispatch a parsed JSON-RPC 2.0 request.
///
/// JSON-RPC batch arrays are rejected with `-32600` per MCP 2025-06-18.
#[must_use]
#[maybe_async::maybe_async]
pub async fn handle_value(request: &Value) -> Option<Value> {
    if request.is_array() {
        return Some(error_response(
            None,
            INVALID_REQUEST,
            "JSON-RPC batch requests are not supported",
        ));
    }
    dispatch(request).await
}

#[maybe_async::maybe_async]
async fn dispatch(request: &Value) -> Option<Value> {
    let id = request.get("id").cloned();
    if !request.is_object() {
        return Some(error_response(
            id,
            INVALID_REQUEST,
            "invalid request: expected a JSON object",
        ));
    }
    let Some(method) = request.get("method").and_then(Value::as_str) else {
        return Some(error_response(
            id,
            INVALID_REQUEST,
            "invalid request: missing method",
        ));
    };
    if method.starts_with("notifications/") {
        return None;
    }
    match method {
        "initialize" => Some(success(id, initialize_result(request.get("params")))),
        "ping" => Some(success(id, json!({}))),
        "tools/list" => Some(success(id, tools_list())),
        "tools/call" => Some(call_tool(id, request.get("params")).await),
        other => Some(error_response(
            id,
            METHOD_NOT_FOUND,
            &format!("method not found: {other}"),
        )),
    }
}

/// Answer `initialize`, echoing the client's revision when it is one we speak.
fn initialize_result(params: Option<&Value>) -> Value {
    let requested = params
        .and_then(|value| value.get("protocolVersion"))
        .and_then(Value::as_str);
    let version = requested
        .filter(|value| SUPPORTED_VERSIONS.contains(value))
        .unwrap_or(PROTOCOL_VERSION);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "hongkong-pollution-skill", "version": VERSION }
    })
}

fn tools_list() -> Value {
    let mut value = json!({
        "tools": [
            {
                "name": "air_quality_aqhi",
                "description": "Current Air Quality Health Index (AQHI) for every Hong Kong EPD \
                                monitoring station, optionally filtered by station name.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "station": {
                            "type": "string",
                            "description": "Case-insensitive station name substring, e.g. \"Mong Kok\"."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "pollutant_concentrations",
                "description": "Past 24-hour NO2, O3, SO2, CO, PM10 and PM2.5 concentrations \
                                (µg/m³) per station, with the requested hourly window and averages.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "station": {
                            "type": "string",
                            "description": "Case-insensitive station name substring."
                        },
                        "hours": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 24,
                            "description": "Newest hourly readings to keep per station (default 1)."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "pollution_summary",
                "description": "Network summary: worst and mean AQHI, risk-level counts, worst \
                                PM2.5 and NO2 stations, optionally with HKO weather.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "include_weather": {
                            "type": "boolean",
                            "description": "Also include HKO temperature, humidity and warnings."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "hong_kong_weather",
                "description": "Current HKO temperature and humidity observations plus any \
                                active weather warnings.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            },
            {
                "name": "aqhi_forecast",
                "description": "EPD app API forecast of the AQHI range for the next general and \
                                roadside periods (undocumented endpoint).",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            },
            {
                "name": "station_history",
                "description": "EPD app API hourly AQHI and pollutant history per station, \
                                newest first; defaults to every station's latest reading.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "station": {
                            "type": "string",
                            "description": "Case-insensitive station name substring."
                        },
                        "hours": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 23,
                            "description": "Newest hourly table window (default 1)."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "street_level_aqhi",
                "description": "PRAISE-HK street-level AQHI, added health risk and pollutant \
                                forecast at a Hong Kong latitude/longitude (undocumented endpoint).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "lat": {
                            "type": "number",
                            "description": "Latitude in Hong Kong (22.1-22.6)."
                        },
                        "lng": {
                            "type": "number",
                            "description": "Longitude in Hong Kong (113.8-114.5)."
                        },
                        "hours": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 48,
                            "description": "Hourly rows to return (default 24)."
                        }
                    },
                    "required": ["lat", "lng"],
                    "additionalProperties": false
                }
            },
            {
                "name": "air_quality_briefing",
                "description": "One-call briefing for a Hong Kong coordinate: place name, \
                                street-level AQHI and added health risk, the nearest EPD \
                                station's official AQHI, HKO weather, and the advice that \
                                applies to the worse of the two AQHI values.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "lat": {
                            "type": "number",
                            "description": "Latitude in Hong Kong (22.1-22.6)."
                        },
                        "lng": {
                            "type": "number",
                            "description": "Longitude in Hong Kong (113.8-114.5)."
                        },
                        "no_cache": {
                            "type": "boolean",
                            "description": "Bypass the on-disk cache for this call."
                        }
                    },
                    "required": ["lat", "lng"],
                    "additionalProperties": false
                }
            },
            {
                "name": "health_advice",
                "description": "Official EPD precautionary actions per AQHI risk band, for the \
                                general public, people with heart or respiratory illnesses, \
                                children and the elderly, and outdoor workers. English is \
                                compiled in; tc/both read the EPD app API.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "risk": {
                            "type": "string",
                            "description": "low, moderate, high, very-high, serious, or an AQHI range such as 4-6."
                        },
                        "lang": {
                            "type": "string",
                            "enum": ["en", "tc", "both"],
                            "description": "Advice language (default en)."
                        },
                        "no_cache": {
                            "type": "boolean",
                            "description": "Bypass the on-disk cache for this call."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "beach_water_quality",
                "description": "Latest EPD beach water-quality grading for Hong Kong gazetted \
                                beaches, with district, grade, open/closed status, WGS84 \
                                coordinates and the most recent published E. coli sampling \
                                history (latest count per 100 mL, recent samples, geometric \
                                mean).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Beach name or district substring, e.g. \"Silver Mine\"."
                        },
                        "district": {
                            "type": "string",
                            "description": "District substring, e.g. \"Islands\"."
                        },
                        "grade": {
                            "type": "string",
                            "enum": ["good", "fair", "poor", "very-poor", "graded", "ungraded", "open"],
                            "description": "Keep only this grade band."
                        },
                        "lat": {
                            "type": "number",
                            "description": "Latitude in Hong Kong; with lng, sort beaches by distance."
                        },
                        "lng": {
                            "type": "number",
                            "description": "Longitude in Hong Kong; with lat, sort beaches by distance."
                        },
                        "history": {
                            "type": "integer",
                            "minimum": 0,
                            "maximum": 10,
                            "description": "Extra published E. coli years per beach (default 0)."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "water_quality",
                "description": "EPD monthly river or marine water quality: dissolved oxygen \
                                and BOD5 per station, newest sampling month first. Not live.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "kind": {
                            "type": "string",
                            "enum": ["river", "marine"],
                            "description": "Which network to read (default river)."
                        },
                        "zone": {
                            "type": "string",
                            "description": "Water control zone substring, e.g. \"Deep Bay\"."
                        },
                        "station": {
                            "type": "string",
                            "description": "Station code or river name substring."
                        },
                        "months": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 60,
                            "description": "Months kept per station (default 6)."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "red_tide",
                "description": "AFCD red tide sightings: active reports and those within a \
                                recent window, optionally sorted by distance from a coordinate.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "days": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 3650,
                            "description": "Recent window in days (default 90)."
                        },
                        "active": {
                            "type": "boolean",
                            "description": "Keep only sightings with no dissipation date."
                        },
                        "lat": {
                            "type": "number",
                            "description": "Latitude in Hong Kong; with lng, sort by distance."
                        },
                        "lng": {
                            "type": "number",
                            "description": "Longitude in Hong Kong; with lat, sort by distance."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "radiation_level",
                "description": "HKO hourly ambient gamma radiation dose rate per station, \
                                in microsievert per hour, with each reading relative to the \
                                network median.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "station": {
                            "type": "string",
                            "description": "Station name substring, e.g. \"Tap Mun\"."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "uv_index",
                "description": "HKO latest 15-minute mean UV index with the WHO exposure band.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            },
            {
                "name": "air_quality_stats",
                "description": "AQHI statistics over a window: min, max, mean and hours at or \
                                above a threshold per station, from a local observation log \
                                topped up by the documented 24-hour feed.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "days": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 365,
                            "description": "Window in days (default 30)."
                        },
                        "station": {
                            "type": "string",
                            "description": "Station substring."
                        },
                        "threshold": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 11,
                            "description": "Exceedance threshold (default 7)."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "station_comparison",
                "description": "Current AQHI ranked across stations, separated into general \
                                and roadside means so the comparison is fair.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            },
            {
                "name": "environment_digest",
                "description": "One line per Hong Kong environmental source (air, beach, red \
                                tide, radiation, river, UV, warnings); each part degrades \
                                independently.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            },
            {
                "name": "recycling",
                "description": "Nearest recyclable collection points with accepted waste types, \
                                opening hours and distance.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "lat": { "type": "number", "description": "Latitude in Hong Kong." },
                        "lng": { "type": "number", "description": "Longitude in Hong Kong." },
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 50,
                            "description": "How many points to return (default 5)."
                        },
                        "type": {
                            "type": "string",
                            "description": "Waste type substring, e.g. \"Plastics\" or \"Glass\"."
                        }
                    },
                    "required": ["lat", "lng"],
                    "additionalProperties": false
                }
            },
            {
                "name": "environment_alerts",
                "description": "One alert evaluation across live sources: worst AQHI against a \
                                threshold, active red tides and radiation stations above twice \
                                the network median. Each source degrades independently.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "aqhi": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 11,
                            "description": "AQHI alert threshold (default 7)."
                        },
                        "red_tide": {
                            "type": "boolean",
                            "description": "Also alert on active red tide sightings."
                        },
                        "radiation": {
                            "type": "boolean",
                            "description": "Also alert on radiation above twice the median."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "source_health",
                "description": "Probe every upstream source once and report latency, failures, \
                                schema mismatches and stale payloads, plus cache statistics.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            }
        ]
    });
    // Every tool is a read-only, idempotent query against public data, and every
    // result is a JSON object, so the hints and the permissive output schema are
    // identical for all of them.
    if let Some(tools) = value.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools.iter_mut() {
            if let Some(object) = tool.as_object_mut() {
                object.insert(
                    "annotations".to_string(),
                    json!({
                        "readOnlyHint": true,
                        "destructiveHint": false,
                        "idempotentHint": true,
                        "openWorldHint": true
                    }),
                );
                object.insert(
                    "outputSchema".to_string(),
                    json!({ "type": "object", "additionalProperties": true }),
                );
            }
        }
    }
    value
}

#[maybe_async::maybe_async]
async fn call_tool(id: Option<Value>, params: Option<&Value>) -> Value {
    let Some(params) = params.filter(|value| value.is_object()) else {
        return error_response(id, INVALID_PARAMS, "invalid params: expected an object");
    };
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return error_response(id, INVALID_PARAMS, "invalid params: missing tool name");
    };
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let _cache_guard = apply_call_cache(&arguments);
    let outcome = match name {
        "air_quality_aqhi" => tool_aqhi(&arguments).await,
        "pollutant_concentrations" => tool_pollutants(&arguments).await,
        "pollution_summary" => tool_summary(&arguments).await,
        "hong_kong_weather" => tool_weather().await,
        "beach_water_quality" => tool_beach(&arguments).await,
        "aqhi_forecast" => tool_forecast().await,
        "station_history" => tool_history(&arguments).await,
        "street_level_aqhi" => tool_street(&arguments).await,
        "air_quality_briefing" => tool_brief(&arguments).await,
        "health_advice" => tool_advice(&arguments).await,
        "water_quality" => tool_water(&arguments).await,
        "red_tide" => tool_red_tide(&arguments).await,
        "radiation_level" => tool_radiation(&arguments).await,
        "uv_index" => tool_uv().await,
        "air_quality_stats" => tool_stats(&arguments).await,
        "station_comparison" => tool_compare().await,
        "environment_digest" => serde_json::to_value(digest::build().await).map_err(Error::from),
        "recycling" => tool_recycling(&arguments).await,
        "environment_alerts" => tool_alerts(&arguments).await,
        "source_health" => tool_source_health().await,
        other => {
            return error_response(id, INVALID_PARAMS, &format!("unknown tool: {other}"));
        }
    };
    success(id, tool_payload(outcome))
}

/// Honour the optional `no_cache` and `max_age` arguments of a single call
/// using a thread-local RAII guard so concurrent calls never race.
fn apply_call_cache(arguments: &Value) -> http::CacheOverrideGuard {
    let no_cache = arguments
        .get("no_cache")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_age = arguments.get("max_age").and_then(Value::as_u64);
    http::scoped_cache_override(no_cache, max_age)
}

fn tool_payload(outcome: Result<Value>) -> Value {
    match outcome {
        Ok(value) => {
            let text = serde_json::to_string_pretty(&value)
                .unwrap_or_else(|error| format!("{{\"error\":\"{error}\"}}"));
            json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": value,
                "isError": false
            })
        }
        Err(error) => json!({
            "content": [{ "type": "text", "text": error.to_string() }],
            "isError": true
        }),
    }
}

#[maybe_async::maybe_async]
async fn tool_aqhi(arguments: &Value) -> Result<Value> {
    let mut report = aqhi::fetch().await?;
    if let Some(query) = arguments.get("station").and_then(Value::as_str) {
        let names = resolve_station(query)?;
        aqhi::retain_stations(&mut report.stations, &names);
    }
    Ok(serde_json::to_value(&report)?)
}

#[maybe_async::maybe_async]
async fn tool_pollutants(arguments: &Value) -> Result<Value> {
    let hours = match arguments.get("hours") {
        None | Some(Value::Null) => 1,
        Some(value) => value
            .as_u64()
            .and_then(|raw| u32::try_from(raw).ok())
            .ok_or_else(|| Error::usage("hours must be an integer between 1 and 24"))?,
    };
    if hours == 0 || hours > pollutants::MAX_HOURS {
        return Err(Error::usage("hours must be between 1 and 24"));
    }
    let mut report = pollutants::fetch(hours).await?;
    if let Some(query) = arguments.get("station").and_then(Value::as_str) {
        let names = resolve_station(query)?;
        pollutants::retain_stations(&mut report, &names);
    }
    Ok(serde_json::to_value(&report)?)
}

#[maybe_async::maybe_async]
async fn tool_summary(arguments: &Value) -> Result<Value> {
    let include_weather = arguments
        .get("include_weather")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let report = aqhi::summary(include_weather).await?;
    Ok(serde_json::to_value(&report)?)
}

#[maybe_async::maybe_async]
async fn tool_brief(arguments: &Value) -> Result<Value> {
    let lat = arguments
        .get("lat")
        .and_then(Value::as_f64)
        .ok_or_else(|| Error::usage("lat must be a number between 22.1 and 22.6"))?;
    let lng = arguments
        .get("lng")
        .and_then(Value::as_f64)
        .ok_or_else(|| Error::usage("lng must be a number between 113.8 and 114.5"))?;
    let report = brief::build(lat, lng).await?;
    Ok(serde_json::to_value(&report)?)
}

#[maybe_async::maybe_async]
async fn tool_advice(arguments: &Value) -> Result<Value> {
    let lang = match arguments.get("lang").and_then(Value::as_str) {
        Some(value) => Lang::parse(value)?,
        None => Lang::En,
    };
    let risk = match arguments.get("risk").and_then(Value::as_str) {
        Some(value) => Some(advice::parse_risk(value)?),
        None => None,
    };
    let report = advice::fetch(lang, risk).await?;
    Ok(serde_json::to_value(&report)?)
}

#[maybe_async::maybe_async]
async fn tool_source_health() -> Result<Value> {
    let report = doctor::run(&doctor::default_probes()).await;
    Ok(serde_json::to_value(&report)?)
}

#[maybe_async::maybe_async]
async fn tool_weather() -> Result<Value> {
    let report = weather::fetch().await?;
    Ok(serde_json::to_value(&report)?)
}

#[maybe_async::maybe_async]
async fn tool_beach(arguments: &Value) -> Result<Value> {
    let history = match arguments.get("history") {
        None | Some(Value::Null) => 0,
        Some(value) => value
            .as_u64()
            .and_then(|raw| u32::try_from(raw).ok())
            .ok_or_else(|| Error::usage("history must be an integer between 0 and 10"))?,
    };
    let mut report = crate::beach::fetch_with_history(history).await?;
    if let Some(query) = arguments.get("name").and_then(Value::as_str) {
        crate::beach::retain_query(&mut report, query);
    }
    if let Some(query) = arguments.get("district").and_then(Value::as_str) {
        let needle = query.trim().to_lowercase();
        report
            .beaches
            .retain(|item| item.district.to_lowercase().contains(&needle));
        report.count = report.beaches.len();
    }
    if let Some(band) = arguments.get("grade").and_then(Value::as_str) {
        crate::beach::retain_grade(&mut report, band)?;
    }
    match (
        arguments.get("lat").and_then(Value::as_f64),
        arguments.get("lng").and_then(Value::as_f64),
    ) {
        (Some(lat), Some(lng)) => crate::beach::sort_by_distance(&mut report, lat, lng),
        (None, None) => {}
        _ => return Err(Error::usage("lat and lng must be given together")),
    }
    Ok(serde_json::to_value(&report)?)
}

#[maybe_async::maybe_async]
async fn tool_water(arguments: &Value) -> Result<Value> {
    let kind = match arguments.get("kind").and_then(Value::as_str) {
        None => water::Kind::River,
        Some(value) => water::Kind::parse(value)?,
    };
    let months = match arguments.get("months") {
        None | Some(Value::Null) => 6,
        Some(value) => value
            .as_u64()
            .and_then(|raw| u32::try_from(raw).ok())
            .ok_or_else(|| Error::usage("months must be an integer between 1 and 60"))?,
    };
    let mut report = water::fetch(kind, months).await?;
    if let Some(zone) = arguments.get("zone").and_then(Value::as_str) {
        water::retain_zone(&mut report, zone);
    }
    if let Some(query) = arguments.get("station").and_then(Value::as_str) {
        water::retain_query(&mut report, query);
    }
    Ok(serde_json::to_value(&report)?)
}

#[maybe_async::maybe_async]
async fn tool_red_tide(arguments: &Value) -> Result<Value> {
    let days = match arguments.get("days") {
        None | Some(Value::Null) => redtide::DEFAULT_DAYS,
        Some(value) => value
            .as_u64()
            .and_then(|raw| u32::try_from(raw).ok())
            .ok_or_else(|| Error::usage("days must be an integer between 1 and 3650"))?,
    };
    let mut report = redtide::fetch(days).await?;
    if arguments
        .get("active")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        redtide::retain_active(&mut report);
    }
    match (
        arguments.get("lat").and_then(Value::as_f64),
        arguments.get("lng").and_then(Value::as_f64),
    ) {
        (Some(lat), Some(lng)) => redtide::sort_by_distance(&mut report, lat, lng),
        (None, None) => {}
        _ => return Err(Error::usage("lat and lng must be given together")),
    }
    Ok(serde_json::to_value(&report)?)
}

#[maybe_async::maybe_async]
async fn tool_radiation(arguments: &Value) -> Result<Value> {
    let mut report = radiation::fetch().await?;
    if let Some(query) = arguments.get("station").and_then(Value::as_str) {
        radiation::retain_query(&mut report, query);
    }
    Ok(serde_json::to_value(&report)?)
}

#[maybe_async::maybe_async]
async fn tool_recycling(arguments: &Value) -> Result<Value> {
    let lat = arguments
        .get("lat")
        .and_then(Value::as_f64)
        .ok_or_else(|| Error::usage("lat is required"))?;
    let lng = arguments
        .get("lng")
        .and_then(Value::as_f64)
        .ok_or_else(|| Error::usage("lng is required"))?;
    let limit = match arguments.get("limit") {
        None | Some(Value::Null) => recycling::DEFAULT_LIMIT,
        Some(value) => value
            .as_u64()
            .and_then(|raw| usize::try_from(raw).ok())
            .ok_or_else(|| Error::usage("limit must be an integer between 1 and 50"))?,
    };
    let waste = arguments.get("type").and_then(Value::as_str);
    Ok(serde_json::to_value(
        recycling::near(lat, lng, limit, waste).await?,
    )?)
}

#[maybe_async::maybe_async]
async fn tool_alerts(arguments: &Value) -> Result<Value> {
    let mut thresholds = watch::Thresholds::default();
    if let Some(value) = arguments.get("aqhi") {
        thresholds.aqhi = value
            .as_i64()
            .ok_or_else(|| Error::usage("aqhi must be an integer between 1 and 11"))?;
    }
    thresholds.red_tide = arguments
        .get("red_tide")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    thresholds.radiation = arguments
        .get("radiation")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(serde_json::to_value(watch::check(&thresholds).await?)?)
}

#[maybe_async::maybe_async]
async fn tool_uv() -> Result<Value> {
    Ok(serde_json::to_value(uv::fetch().await?)?)
}

#[maybe_async::maybe_async]
async fn tool_stats(arguments: &Value) -> Result<Value> {
    let days = match arguments.get("days") {
        None | Some(Value::Null) => 30,
        Some(value) => value
            .as_u64()
            .and_then(|raw| u32::try_from(raw).ok())
            .ok_or_else(|| Error::usage("days must be an integer between 1 and 365"))?,
    };
    let threshold = match arguments.get("threshold") {
        None | Some(Value::Null) => stats::DEFAULT_THRESHOLD,
        Some(value) => value
            .as_i64()
            .ok_or_else(|| Error::usage("threshold must be an integer between 1 and 11"))?,
    };
    let station = arguments.get("station").and_then(Value::as_str);
    Ok(serde_json::to_value(
        stats::build(days, station, threshold).await?,
    )?)
}

#[maybe_async::maybe_async]
async fn tool_compare() -> Result<Value> {
    Ok(serde_json::to_value(stats::compare().await?)?)
}

#[maybe_async::maybe_async]
async fn tool_forecast() -> Result<Value> {
    let report = epd_app::fetch_forecast().await?;
    Ok(serde_json::to_value(&report)?)
}

#[maybe_async::maybe_async]
async fn tool_history(arguments: &Value) -> Result<Value> {
    let hours = match arguments.get("hours") {
        None | Some(Value::Null) => 1,
        Some(value) => value
            .as_u64()
            .and_then(|raw| u32::try_from(raw).ok())
            .ok_or_else(|| Error::usage("hours must be an integer between 1 and 23"))?,
    };
    if hours == 0 || hours > epd_app::MAX_HOURS {
        return Err(Error::usage("hours must be between 1 and 23"));
    }
    let station = arguments.get("station").and_then(Value::as_str);
    let report = epd_app::fetch_history(station, hours).await?;
    Ok(serde_json::to_value(&report)?)
}

#[maybe_async::maybe_async]
async fn tool_street(arguments: &Value) -> Result<Value> {
    let lat = arguments
        .get("lat")
        .and_then(Value::as_f64)
        .ok_or_else(|| Error::usage("lat must be a number"))?;
    let lng = arguments
        .get("lng")
        .and_then(Value::as_f64)
        .ok_or_else(|| Error::usage("lng must be a number"))?;
    let hours = match arguments.get("hours") {
        None | Some(Value::Null) => praise::DEFAULT_HOURS,
        Some(value) => value
            .as_u64()
            .and_then(|raw| u32::try_from(raw).ok())
            .ok_or_else(|| Error::usage("hours must be an integer between 1 and 48"))?,
    };
    if hours == 0 || hours > praise::MAX_HOURS {
        return Err(Error::usage("hours must be between 1 and 48"));
    }
    let report = praise::fetch(lat, lng, hours).await?;
    Ok(serde_json::to_value(&report)?)
}

fn success(id: Option<Value>, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(Value::Null),
        "result": result
    })
}

fn error_response(id: Option<Value>, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(Value::Null),
        "error": { "code": code, "message": message }
    })
}

#[cfg(all(test, feature = "native"))]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn batch_arrays_are_rejected_with_invalid_request() {
        let batch = json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]);
        let resp = handle_value(&batch).expect("error response");
        assert_eq!(resp["error"]["code"], INVALID_REQUEST);
    }

    #[test]
    fn all_tools_have_complete_annotations() {
        let list = tools_list();
        let tools = list["tools"].as_array().expect("tools array");
        assert!(!tools.is_empty());
        for tool in tools {
            let ann = &tool["annotations"];
            assert_eq!(ann["readOnlyHint"], true, "tool {}", tool["name"]);
            assert_eq!(ann["destructiveHint"], false, "tool {}", tool["name"]);
            assert_eq!(ann["idempotentHint"], true, "tool {}", tool["name"]);
            assert_eq!(ann["openWorldHint"], true, "tool {}", tool["name"]);
        }
    }

    #[test]
    fn bounded_line_reader_rejects_oversized_and_recovers() {
        let input = b"{\"ok\":1}\n0123456789abcdef\n{\"ok\":2}\n";
        let mut cursor = Cursor::new(&input[..]);
        assert_eq!(
            read_bounded_line(&mut cursor, 10).unwrap(),
            LineRead::Line("{\"ok\":1}".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut cursor, 10).unwrap(),
            LineRead::TooLarge
        );
        assert_eq!(
            read_bounded_line(&mut cursor, 10).unwrap(),
            LineRead::Line("{\"ok\":2}".to_string())
        );
        assert_eq!(read_bounded_line(&mut cursor, 10).unwrap(), LineRead::Eof);
    }
}
