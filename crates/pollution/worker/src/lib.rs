use async_trait::async_trait;
use hongkong_pollution_skill::error::{Error, Result as SkillResult};
use hongkong_pollution_skill::http::{self, HttpBackend};
use hongkong_pollution_skill::{VERSION, mcp};
use serde_json::{Value, json};
use worker::{Context, Env, Fetch, Headers, Method, Request, RequestInit, Response, event};

const SERVER_NAME: &str = "hongkong-pollution-skill";

#[derive(Clone, Default)]
struct WorkerHttpClient;

#[async_trait]
impl HttpBackend for WorkerHttpClient {
    async fn get_text(&self, url: &str) -> SkillResult<String> {
        let url_owned = url.to_string();
        let url_err = url.to_string();
        let (sender, receiver) = futures::channel::oneshot::channel();
        wasm_bindgen_futures::spawn_local(async move {
            let result = fetch_text_inner(&url_owned).await;
            let _ = sender.send(result);
        });
        receiver
            .await
            .map_err(|err| Error::http(&url_err, format!("worker fetch task dropped: {err}")))?
    }
}

async fn fetch_text_inner(url: &str) -> SkillResult<String> {
    let headers = Headers::new();
    headers
        .set("Accept", "application/json, text/xml, text/csv, */*")
        .map_err(|err| Error::http(url, format!("header error: {err}")))?;
    headers
        .set("User-Agent", http::USER_AGENT)
        .map_err(|err| Error::http(url, format!("header error: {err}")))?;

    let mut init = RequestInit::new();
    init.with_method(Method::Get).with_headers(headers);
    let request = Request::new_with_init(url, &init)
        .map_err(|err| Error::http(url, format!("request init error: {err}")))?;
    let mut response = Fetch::Request(request)
        .send()
        .await
        .map_err(|err| Error::http(url, format!("fetch error: {err}")))?;
    let status = response.status_code();
    let body = response
        .text()
        .await
        .map_err(|err| Error::http(url, format!("response body error: {err}")))?;
    if !(200..300).contains(&status) {
        let snippet: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
        let snippet: String = snippet.chars().take(300).collect();
        return Err(Error::http(url, format!("status code {status}: {snippet}")));
    }
    Ok(body)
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
    let expected = ["MCP_API_KEY", "POLLUTION_MCP_API_KEY", "MCP_AUTH_TOKEN"]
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

async fn handle_mcp(mut req: Request) -> worker::Result<Response> {
    let payload: Value = match req.json().await {
        Ok(payload) => payload,
        Err(error) => {
            return json_response(
                &rpc_error(Value::Null, -32700, &format!("Parse error: {error}")),
                400,
            );
        }
    };

    match mcp::handle_value(&payload).await {
        Some(response) => json_response(&response, 200),
        None => cors(Response::empty()?.with_status(202)),
    }
}

#[event(fetch)]
async fn main(req: Request, env: Env, _ctx: Context) -> worker::Result<Response> {
    http::set_backend(WorkerHttpClient);

    let path = req.path();
    if req.method() == Method::Options {
        return cors(Response::empty()?.with_status(204));
    }
    if path == "/health" {
        return json_response(
            &json!({
                "status": "ok",
                "service": SERVER_NAME,
                "version": VERSION,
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
    handle_mcp(req).await
}
