use std::sync::{Arc, OnceLock};

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use hongkong_bus_skill::api::{Client, HttpBackend};
use hongkong_bus_skill::mcp;
use serde_json::{Value, json};
use wasm_bindgen::JsValue;
use worker::{Context, Env, Fetch, Headers, Method, Request, RequestInit, Response};

const USER_AGENT: &str = concat!(
    "hongkong-bus-worker/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/hongkong-ai-labs/hongkong-bus-skill)"
);

#[derive(Clone, Default)]
struct WorkerHttpClient;

#[async_trait]
impl HttpBackend for WorkerHttpClient {
    async fn get_text(&self, url: &str) -> Result<String> {
        self.request(Method::Get, url, None).await
    }

    async fn post_json(&self, url: &str, body: &Value) -> Result<String> {
        let serialized = serde_json::to_string(body)?;
        self.request(Method::Post, url, Some(&serialized)).await
    }
}

impl WorkerHttpClient {
    async fn request(&self, method: Method, url: &str, body: Option<&str>) -> Result<String> {
        // Workers Fetch uses wasm-bindgen JsFuture, which is intentionally !Send.
        // Run it on the isolate's local executor and hand the result back through
        // a Send channel so the shared HttpBackend trait stays Send + Sync.
        let url_owned = url.to_string();
        let body_owned = body.map(str::to_string);
        let (sender, receiver) = futures::channel::oneshot::channel();
        wasm_bindgen_futures::spawn_local(async move {
            let result = Self::request_inner(method, &url_owned, body_owned.as_deref()).await;
            let _ = sender.send(result);
        });
        receiver
            .await
            .map_err(|_| anyhow!("Worker fetch task was cancelled for {url}"))?
    }

    async fn request_inner(method: Method, url: &str, body: Option<&str>) -> Result<String> {
        let headers = Headers::new();
        headers
            .set("User-Agent", USER_AGENT)
            .map_err(|err| anyhow!("setting User-Agent for {url}: {err}"))?;
        headers
            .set("Accept", "application/json, text/html, text/plain, */*")
            .map_err(|err| anyhow!("setting Accept for {url}: {err}"))?;
        if body.is_some() {
            headers
                .set("Content-Type", "application/json")
                .map_err(|err| anyhow!("setting Content-Type for {url}: {err}"))?;
        }

        let mut init = RequestInit::new();
        init.with_method(method).with_headers(headers);
        if let Some(payload) = body {
            init.with_body(Some(JsValue::from_str(payload)));
        }

        let request = Request::new_with_init(url, &init)
            .map_err(|err| anyhow!("building request for {url}: {err}"))?;
        let mut response = Fetch::Request(request)
            .send()
            .await
            .map_err(|err| anyhow!("fetching {url}: {err}"))?;
        let status = response.status_code();
        let text = response
            .text()
            .await
            .map_err(|err| anyhow!("reading body from {url}: {err}"))?;
        if !(200..300).contains(&status) {
            bail!("{url} returned HTTP {status}");
        }
        Ok(text)
    }
}

fn client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| Client::with_backend(Arc::new(WorkerHttpClient)))
}

fn cors(mut response: Response) -> worker::Result<Response> {
    let headers = response.headers_mut();
    headers.set("Access-Control-Allow-Origin", "*")?;
    headers.set(
        "Access-Control-Allow-Headers",
        "Content-Type, Authorization, X-API-Key, Mcp-Session-Id",
    )?;
    headers.set("Access-Control-Allow-Methods", "GET, POST, OPTIONS")?;
    headers.set("Access-Control-Expose-Headers", "Mcp-Session-Id")?;
    Ok(response)
}

fn json_response(value: &Value) -> worker::Result<Response> {
    cors(Response::from_json(value)?)
}

fn authorized(req: &Request, env: &Env) -> bool {
    let expected = ["HKBUS_MCP_API_KEY", "MCP_API_KEY", "HKBUS_AUTH_TOKEN"]
        .iter()
        .find_map(|name| env.var(name).ok().map(|value| value.to_string()))
        .filter(|value| !value.trim().is_empty());
    let Some(expected) = expected else {
        return true;
    };
    let bearer = req
        .headers()
        .get("Authorization")
        .ok()
        .flatten()
        .and_then(|value| {
            value
                .strip_prefix("Bearer ")
                .or_else(|| value.strip_prefix("bearer "))
                .map(str::trim)
                .map(str::to_string)
        });
    let api_key = req
        .headers()
        .get("X-API-Key")
        .ok()
        .flatten()
        .map(|value| value.trim().to_string());
    bearer.is_some_and(|value| constant_time_eq(value.as_bytes(), expected.as_bytes()))
        || api_key.is_some_and(|value| constant_time_eq(value.as_bytes(), expected.as_bytes()))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

async fn handle_rpc(mut req: Request) -> worker::Result<Response> {
    let payload: Value = match req.json().await {
        Ok(payload) => payload,
        Err(error) => {
            return json_response(&mcp::parse_error(&error.to_string()));
        }
    };

    if let Some(batch) = payload.as_array() {
        let mut responses = Vec::with_capacity(batch.len());
        for item in batch {
            if let Some(response) = mcp::handle_request(client(), item.clone()).await {
                responses.push(response);
            }
        }
        if responses.is_empty() {
            return cors(Response::empty()?.with_status(202));
        }
        return json_response(&Value::Array(responses));
    }

    match mcp::handle_request(client(), payload).await {
        Some(response) => json_response(&response),
        None => cors(Response::empty()?.with_status(202)),
    }
}

#[worker::event(fetch)]
async fn main(req: Request, env: Env, _ctx: Context) -> worker::Result<Response> {
    let path = req.path();
    if req.method() == Method::Options {
        return cors(Response::empty()?.with_status(204));
    }
    if path == "/health" {
        return json_response(&json!({
            "status": "ok",
            "service": "hongkong-bus",
            "transport": "streamable-http",
            "runtime": "cloudflare-workers"
        }));
    }
    if path != "/mcp" && path != "/" && !path.starts_with("/mcp/") {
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

#[cfg(test)]
mod tests {
    use super::constant_time_eq;

    #[test]
    fn api_keys_are_compared_without_early_exit() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreX"));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
    }
}
