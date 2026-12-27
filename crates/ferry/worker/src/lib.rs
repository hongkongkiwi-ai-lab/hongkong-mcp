use std::sync::OnceLock;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use hongkong_ferry_skill::api::{Client, HttpBackend};
use hongkong_ferry_skill::mcp;
use serde_json::{Value, json};
use worker::{Context, Env, Fetch, Headers, Method, Request, RequestInit, Response, event};

const SERVER_NAME: &str = "hongkong-ferry-skill";

#[derive(Clone, Default)]
struct WorkerHttpClient;

#[async_trait]
impl HttpBackend for WorkerHttpClient {
    async fn get_text(&self, url: &str) -> Result<String> {
        // Workers fetch uses wasm-bindgen JsFuture, which is intentionally !Send.
        // Run it on the isolate's local executor and hand the result back through a Send channel.
        let url = url.to_string();
        let (sender, receiver) = futures::channel::oneshot::channel();
        wasm_bindgen_futures::spawn_local(async move {
            let result = fetch_text_inner(&url).await;
            let _ = sender.send(result);
        });
        receiver
            .await
            .map_err(|_| anyhow!("worker fetch task cancelled"))?
    }
}

async fn fetch_text_inner(url: &str) -> Result<String> {
    let headers = Headers::new();
    headers
        .set("Accept", "application/json, text/csv, text/plain, */*")
        .map_err(|err| anyhow!("failed setting Accept header for {url}: {err}"))?;
    headers
        .set(
            "User-Agent",
            concat!(
                "hongkong-ferry-worker/",
                env!("CARGO_PKG_VERSION"),
                " (+https://github.com/hongkong-ai-labs/hongkong-ferry-skill)"
            ),
        )
        .map_err(|err| anyhow!("failed setting User-Agent header for {url}: {err}"))?;

    let mut init = RequestInit::new();
    init.with_method(Method::Get).with_headers(headers);
    let request = Request::new_with_init(url, &init)
        .map_err(|err| anyhow!("failed creating request for {url}: {err}"))?;
    let mut response = Fetch::Request(request)
        .send()
        .await
        .map_err(|err| anyhow!("requesting {url}: {err}"))?;
    let status = response.status_code();
    let body = response
        .text()
        .await
        .map_err(|err| anyhow!("reading body from {url}: {err}"))?;
    if !(200..300).contains(&status) {
        let snippet: String = body
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(300)
            .collect();
        bail!("{url} returned HTTP {status}: {snippet}");
    }
    Ok(body)
}

static CLIENT: OnceLock<Client<WorkerHttpClient>> = OnceLock::new();

fn client() -> &'static Client<WorkerHttpClient> {
    CLIENT.get_or_init(|| Client::with_backend(WorkerHttpClient))
}

fn cors(mut response: Response) -> Result<Response, worker::Error> {
    let headers = response.headers_mut();
    headers.set("Access-Control-Allow-Origin", "*")?;
    headers.set(
        "Access-Control-Allow-Headers",
        "Content-Type, Authorization, X-API-Key, MCP-Protocol-Version",
    )?;
    headers.set("Access-Control-Allow-Methods", "GET, POST, OPTIONS")?;
    headers.set("Access-Control-Expose-Headers", "MCP-Protocol-Version")?;
    headers.set("Cache-Control", "no-store")?;
    Ok(response)
}

fn json_response(value: &Value, status: u16) -> Result<Response, worker::Error> {
    let response = Response::from_json(value)?.with_status(status);
    cors(response)
}

fn authorized(req: &Request, env: &Env) -> bool {
    let expected = ["MCP_API_KEY", "FERRY_MCP_API_KEY", "MCP_AUTH_TOKEN"]
        .iter()
        .find_map(|name| env.var(name).ok().map(|v| v.to_string()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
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
                .map(|s| s.trim().to_string())
        });
    let api_key = req
        .headers()
        .get("X-API-Key")
        .ok()
        .flatten()
        .map(|s| s.trim().to_string());

    bearer.is_some_and(|v| constant_time_eq(v.as_bytes(), expected.as_bytes()))
        || api_key.is_some_and(|v| constant_time_eq(v.as_bytes(), expected.as_bytes()))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (l, r) in left.iter().zip(right.iter()) {
        difference |= l ^ r;
    }
    difference == 0
}

async fn handle_rpc(mut req: Request) -> Result<Response, worker::Error> {
    let payload: Value = match req.json().await {
        Ok(value) => value,
        Err(err) => {
            return json_response(
                &mcp::error_response(None, -32700, &format!("Parse error: {err}")),
                400,
            );
        }
    };

    if let Some(batch) = payload.as_array() {
        let mut responses = Vec::with_capacity(batch.len());
        for item in batch {
            if let Some(resp) = mcp::dispatch(client(), item).await {
                responses.push(resp);
            }
        }
        if responses.is_empty() {
            return cors(Response::empty()?.with_status(202));
        }
        return json_response(&Value::Array(responses), 200);
    }

    match mcp::dispatch(client(), &payload).await {
        Some(response) => json_response(&response, 200),
        None => cors(Response::empty()?.with_status(202)),
    }
}

#[event(fetch)]
async fn main(req: Request, env: Env, _ctx: Context) -> Result<Response, worker::Error> {
    let path = req.path();
    if req.method() == Method::Options {
        return cors(Response::empty()?.with_status(204));
    }

    if path == "/health" {
        return json_response(
            &json!({
                "status": "ok",
                "service": SERVER_NAME,
                "version": env!("CARGO_PKG_VERSION"),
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
        return cors(Response::error(
            "Use POST with JSON-RPC 2.0 for Streamable HTTP MCP",
            405,
        )?);
    }

    if !authorized(&req, &env) {
        return cors(Response::error("Unauthorized", 401)?);
    }

    handle_rpc(req).await
}

#[cfg(test)]
mod tests {
    use super::constant_time_eq;

    #[test]
    fn api_keys_are_compared_without_early_exit() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secrex"));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
    }
}
