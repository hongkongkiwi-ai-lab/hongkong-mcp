use anyhow::{Result as AnyResult, anyhow, bail};
use async_trait::async_trait;
use hongkong_restaurant::api::{ApiClient, BROWSER_AGENT, HttpBackend};
use hongkong_restaurant::mcp;
use serde_json::{Value, json};
use worker::{Context, Env, Fetch, Headers, Method, Request, RequestInit, Response, Result, event};

#[derive(Clone, Default)]
struct WorkerHttpBackend;

#[async_trait]
impl HttpBackend for WorkerHttpBackend {
    async fn get_text(
        &self,
        _key: &str,
        url: &str,
        _ttl_secs: u64,
        headers: &[(&str, &str)],
    ) -> AnyResult<String> {
        let url_owned = url.to_string();
        let headers_owned: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        let (sender, receiver) = futures::channel::oneshot::channel();
        wasm_bindgen_futures::spawn_local(async move {
            let result = fetch_text_inner(&url_owned, &headers_owned).await;
            let _ = sender.send(result);
        });
        receiver
            .await
            .map_err(|_| anyhow!("worker fetch task dropped for {url}"))?
    }
}

async fn fetch_text_inner(url: &str, headers: &[(String, String)]) -> AnyResult<String> {
    let request_headers = Headers::new();
    request_headers
        .set("User-Agent", BROWSER_AGENT)
        .map_err(|e| anyhow!("setting User-Agent header: {e}"))?;
    for (name, value) in headers {
        request_headers
            .set(name, value)
            .map_err(|e| anyhow!("setting header {name}: {e}"))?;
    }

    let mut init = RequestInit::new();
    init.with_method(Method::Get).with_headers(request_headers);
    let request = Request::new_with_init(url, &init)
        .map_err(|e| anyhow!("building request for {url}: {e}"))?;

    let mut response = Fetch::Request(request)
        .send()
        .await
        .map_err(|e| anyhow!("requesting {url}: {e}"))?;
    let status = response.status_code();
    let body = response
        .text()
        .await
        .map_err(|e| anyhow!("reading response from {url}: {e}"))?;
    if !(200..300).contains(&status) {
        bail!("{url} returned HTTP {status}");
    }
    Ok(body)
}

fn cors(mut response: Response) -> Result<Response> {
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

fn json_response(value: &Value, status: u16) -> Result<Response> {
    let response = Response::from_json(value)?.with_status(status);
    cors(response)
}

fn authorized(req: &Request, env: &Env) -> bool {
    let expected = [
        "HKRESTAURANT_MCP_API_KEY",
        "MCP_API_KEY",
        "HKRESTAURANT_AUTH_TOKEN",
    ]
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
                .map(str::trim)
                .map(ToOwned::to_owned)
        });
    let api_key = req.headers().get("X-API-Key").ok().flatten();
    bearer
        .as_deref()
        .is_some_and(|v| constant_time_eq(v.as_bytes(), expected.as_bytes()))
        || api_key
            .as_deref()
            .is_some_and(|v| constant_time_eq(v.as_bytes(), expected.as_bytes()))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

async fn handle_rpc(mut req: Request) -> Result<Response> {
    let payload: Value = match req.json().await {
        Ok(payload) => payload,
        Err(error) => {
            return json_response(
                &mcp::error_response(None, -32700, &format!("parse error: {error}")),
                200,
            );
        }
    };

    let client = ApiClient::with_backend(WorkerHttpBackend);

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
async fn main(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    let path = req.path();
    if req.method() == Method::Options {
        return cors(Response::empty()?.with_status(204));
    }
    if path == "/health" {
        return json_response(
            &json!({
                "status": "ok",
                "service": "hongkong-restaurant-skill",
                "transport": "streamable-http",
                "runtime": "cloudflare-workers"
            }),
            200,
        );
    }
    if path != "/mcp" && path != "/" {
        return json_response(&json!({ "error": "not found" }), 404);
    }
    if req.method() != Method::Post {
        return json_response(&json!({ "error": "Use POST for Streamable HTTP MCP" }), 405);
    }
    if !authorized(&req, &env) {
        return json_response(&json!({ "error": "unauthorized" }), 401);
    }
    handle_rpc(req).await
}

#[cfg(test)]
mod tests {
    use super::constant_time_eq;

    #[test]
    fn api_keys_are_compared_without_early_exit() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
    }
}
