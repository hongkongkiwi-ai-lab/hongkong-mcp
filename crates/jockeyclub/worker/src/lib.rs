use anyhow::{Result, anyhow};
use async_trait::async_trait;
use hkjc::api::{HkjcClient, HttpBackend};
use hkjc::mcp;
use serde_json::{Value, json};
use worker::{Context, Env, Fetch, Headers, Method, Request, RequestInit, Response, event};

const SERVER_NAME: &str = "hongkong-jockeyclub-skill";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Default)]
struct WorkerHttpClient;

#[async_trait]
impl HttpBackend for WorkerHttpClient {
    async fn get_text(&self, url: &str, accept: &str) -> Result<String> {
        let url_owned = url.to_string();
        let accept_owned = accept.to_string();
        let (sender, receiver) = futures::channel::oneshot::channel();
        wasm_bindgen_futures::spawn_local(async move {
            let result = fetch_inner(&url_owned, Method::Get, &accept_owned, None, None).await;
            let _ = sender.send(result);
        });
        receiver
            .await
            .map_err(|err| anyhow!("worker fetch task dropped for {url}: {err}"))?
    }

    async fn post_json(&self, url: &str, body: &Value, referer: &str) -> Result<String> {
        let url_owned = url.to_string();
        let body_str = serde_json::to_string(body)?;
        let referer_owned = referer.to_string();
        let (sender, receiver) = futures::channel::oneshot::channel();
        wasm_bindgen_futures::spawn_local(async move {
            let result = fetch_inner(
                &url_owned,
                Method::Post,
                "application/json",
                Some(body_str),
                Some(&referer_owned),
            )
            .await;
            let _ = sender.send(result);
        });
        receiver
            .await
            .map_err(|err| anyhow!("worker fetch task dropped for {url}: {err}"))?
    }
}

async fn fetch_inner(
    url: &str,
    method: Method,
    accept: &str,
    body: Option<String>,
    referer: Option<&str>,
) -> Result<String> {
    let headers = Headers::new();
    headers
        .set("Accept", accept)
        .map_err(|err| anyhow!("header error: {err}"))?;
    headers
        .set(
            "User-Agent",
            &format!("{SERVER_NAME}/{SERVER_VERSION} (+https://github.com/hongkong-ai-labs/hongkong-jockeyclub-skill)"),
        )
        .map_err(|err| anyhow!("header error: {err}"))?;
    if let Some(referer) = referer {
        headers
            .set("Content-Type", "application/json")
            .map_err(|err| anyhow!("header error: {err}"))?;
        headers
            .set("Referer", referer)
            .map_err(|err| anyhow!("header error: {err}"))?;
        headers
            .set("Origin", referer.trim_end_matches('/'))
            .map_err(|err| anyhow!("header error: {err}"))?;
    }

    let mut init = RequestInit::new();
    init.with_method(method).with_headers(headers);
    if let Some(body) = body {
        init.with_body(Some(wasm_bindgen::JsValue::from_str(&body)));
    }

    let request = Request::new_with_init(url, &init)
        .map_err(|err| anyhow!("request init error for {url}: {err}"))?;
    let mut response = Fetch::Request(request)
        .send()
        .await
        .map_err(|err| anyhow!("fetch error for {url}: {err}"))?;
    let status = response.status_code();
    let text = response
        .text()
        .await
        .map_err(|err| anyhow!("response body error for {url}: {err}"))?;
    if !(200..300).contains(&status) {
        let snippet: String = text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(300)
            .collect();
        return Err(anyhow!("{url} returned HTTP {status}: {snippet}"));
    }
    Ok(text)
}

fn cors(mut response: Response) -> worker::Result<Response> {
    let headers = response.headers_mut();
    headers.set("Access-Control-Allow-Origin", "*")?;
    headers.set("Access-Control-Allow-Methods", "GET, POST, OPTIONS")?;
    headers.set("Access-Control-Expose-Headers", "mcp-session-id")?;
    headers.set("Cache-Control", "no-store")?;
    headers.set(
        "Access-Control-Allow-Headers",
        "content-type, authorization, x-api-key, mcp-session-id, mcp-protocol-version",
    )?;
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
    let expected = ["MCP_API_KEY", "HKJC_MCP_TOKEN", "MCP_AUTH_TOKEN"]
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
        .and_then(|v| v.strip_prefix("Bearer ").map(str::to_string));
    let api_key = req.headers().get("X-API-Key").ok().flatten();
    bearer.is_some_and(|v| constant_time_eq(v.as_bytes(), expected.as_bytes()))
        || api_key.is_some_and(|v| constant_time_eq(v.as_bytes(), expected.as_bytes()))
}

async fn handle_rpc(mut req: Request) -> worker::Result<Response> {
    let payload: Value = match req.json().await {
        Ok(payload) => payload,
        Err(error) => {
            return json_response(
                &rpc_error(Value::Null, -32700, &format!("Parse error: {error}")),
                200,
            );
        }
    };

    let client = HkjcClient::with_backend(WorkerHttpClient);

    if let Some(batch) = payload.as_array() {
        let mut responses = Vec::with_capacity(batch.len());
        for item in batch {
            if let Some(response) = mcp::dispatch(&client, item).await {
                responses.push(response);
            }
        }
        if responses.is_empty() {
            return cors(Response::empty()?.with_status(202));
        }
        return json_response(&Value::Array(responses), 200);
    }

    match mcp::dispatch(&client, &payload).await {
        Some(response) => json_response(&response, 200),
        None => cors(Response::empty()?.with_status(202)),
    }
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
    if path != "/mcp" && !path.starts_with("/mcp/") && path != "/" {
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
