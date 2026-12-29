use anyhow::{Result, anyhow};
use async_trait::async_trait;
use hk_weather::api::{HttpBackend, WeatherClient};
use hk_weather::mcp::{SERVER_NAME, SERVER_VERSION, call_tool, tool_specs};
use serde_json::{Value, json};
use worker::{Context, Env, Fetch, Headers, Method, Request, RequestInit, Response, event};

const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

#[derive(Clone, Default)]
struct WorkerHttpClient;

#[async_trait]
impl HttpBackend for WorkerHttpClient {
    async fn get_text(&self, url: &str) -> Result<String> {
        let url_owned = url.to_string();
        let (sender, receiver) = futures::channel::oneshot::channel();
        wasm_bindgen_futures::spawn_local(async move {
            let result = fetch_text_inner(&url_owned).await;
            let _ = sender.send(result);
        });
        receiver
            .await
            .map_err(|err| anyhow!("worker fetch channel error for {url}: {err}"))?
    }
}

async fn fetch_text_inner(url: &str) -> Result<String> {
    let headers = Headers::new();
    headers
        .set("Accept", "application/json")
        .map_err(|err| anyhow!("header error: {err}"))?;
    headers
        .set(
            "User-Agent",
            &format!("{SERVER_NAME}/{SERVER_VERSION} (+https://github.com/hongkong-ai-labs/hongkong-weather-skill)"),
        )
        .map_err(|err| anyhow!("header error: {err}"))?;

    let mut init = RequestInit::new();
    init.with_method(Method::Get).with_headers(headers);

    let request =
        Request::new_with_init(url, &init).map_err(|err| anyhow!("request init error: {err}"))?;
    let mut response = Fetch::Request(request)
        .send()
        .await
        .map_err(|err| anyhow!("fetch error for {url}: {err}"))?;
    let status = response.status_code();
    let body = response
        .text()
        .await
        .map_err(|err| anyhow!("response body error for {url}: {err}"))?;

    if !(200..300).contains(&status) {
        let snippet: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
        let snippet: String = snippet.chars().take(300).collect();
        return Err(anyhow!("HKO returned HTTP {status}: {snippet}"));
    }

    Ok(body)
}

fn tools_json() -> Vec<Value> {
    tool_specs()
        .into_iter()
        .map(|spec| {
            json!({
                "name": spec.name,
                "description": spec.description,
                "inputSchema": spec.input_schema,
                "annotations": {
                    "readOnlyHint": true,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": true,
                }
            })
        })
        .collect()
}

fn cors(mut response: Response) -> worker::Result<Response> {
    let headers = response.headers_mut();
    headers.set("Access-Control-Allow-Origin", "*")?;
    headers.set(
        "Access-Control-Allow-Headers",
        "content-type, authorization, x-api-key, mcp-session-id, mcp-protocol-version",
    )?;
    headers.set("Access-Control-Allow-Methods", "GET, POST, OPTIONS")?;
    headers.set("Access-Control-Expose-Headers", "mcp-session-id")?;
    headers.set("Cache-Control", "no-store")?;
    Ok(response)
}

fn json_response(value: &Value, status: u16) -> worker::Result<Response> {
    let response = Response::from_json(value)?.with_status(status);
    cors(response)
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

fn tool_result(value: Value) -> Value {
    let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": value,
        "isError": false,
    })
}

fn tool_error(message: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": format!("Error: {message}") }],
        "isError": true,
    })
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (l, r) in left.iter().zip(right) {
        diff |= l ^ r;
    }
    diff == 0
}

fn authorized(req: &Request, env: &Env) -> bool {
    let expected = ["MCP_API_KEY", "WEATHER_MCP_API_KEY", "MCP_AUTH_TOKEN"]
        .iter()
        .find_map(|name| env.var(name).ok().map(|v| v.to_string()))
        .filter(|v| !v.trim().is_empty());

    let Some(expected) = expected else {
        return true;
    };

    let bearer = req
        .headers()
        .get("Authorization")
        .ok()
        .flatten()
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
                .map(str::to_string)
        });
    let api_key = req.headers().get("X-API-Key").ok().flatten();

    bearer.is_some_and(|v| constant_time_eq(v.trim().as_bytes(), expected.as_bytes()))
        || api_key.is_some_and(|v| constant_time_eq(v.trim().as_bytes(), expected.as_bytes()))
}

async fn handle_one(payload: Value) -> Value {
    let id = payload.get("id").cloned().unwrap_or(Value::Null);
    let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
    let params = payload.get("params").cloned().unwrap_or_else(|| json!({}));

    if method.starts_with("notifications/") {
        return Value::Null;
    }

    match method {
        "initialize" => {
            let protocol = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": protocol,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION },
                    "instructions": "Hong Kong Observatory (HKO) weather data tools. Live data comes from data.weather.gov.hk. All tools return JSON."
                }
            })
        }
        "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": tools_json() }
        }),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let client = WeatherClient::with_backend(WorkerHttpClient);
            match call_tool(&client, name, &arguments).await {
                Ok(value) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": tool_result(value),
                }),
                Err(error) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": tool_error(error),
                }),
            }
        }
        _ => rpc_error(id, -32601, &format!("Method not found: {method}")),
    }
}

async fn handle_rpc(mut req: Request) -> worker::Result<Response> {
    let payload: Value = match req.json().await {
        Ok(payload) => payload,
        Err(error) => {
            return json_response(
                &rpc_error(Value::Null, -32700, &format!("Parse error: {error}")),
                400,
            );
        }
    };

    if let Some(batch) = payload.as_array() {
        let mut responses = Vec::with_capacity(batch.len());
        for item in batch {
            let response = handle_one(item.clone()).await;
            if !response.is_null() {
                responses.push(response);
            }
        }
        if responses.is_empty() {
            return cors(Response::empty()?.with_status(202));
        }
        return json_response(&Value::Array(responses), 200);
    }

    let response = handle_one(payload).await;
    if response.is_null() {
        return cors(Response::empty()?.with_status(202));
    }
    json_response(&response, 200)
}

#[event(fetch)]
async fn main(req: Request, env: Env, _ctx: Context) -> worker::Result<Response> {
    let path = req.path();

    if req.method() == Method::Options {
        return cors(Response::empty()?.with_status(204));
    }

    if path == "/health" {
        return json_response(
            &json!({
                "status": "ok",
                "service": SERVER_NAME,
                "version": SERVER_VERSION,
                "transport": "streamable-http",
                "runtime": "cloudflare-workers"
            }),
            200,
        );
    }

    if path != "/" && path != "/mcp" && !path.starts_with("/mcp/") {
        return cors(Response::error("Not found", 404)?);
    }

    if req.method() != Method::Post {
        return cors(Response::error("Use POST for Streamable HTTP MCP", 405)?);
    }

    if !authorized(&req, &env) {
        return cors(Response::error("Unauthorized", 401)?);
    }

    handle_rpc(req).await
}
