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

fn extract_bearer_token(header_value: &str) -> Option<&str> {
    let trimmed = header_value.trim();
    let scheme = trimmed.get(..6)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let rest = trimmed.get(6..)?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let token = rest.trim();
    (!token.is_empty()).then_some(token)
}

fn is_origin_allowed(origin: &str, env: &Env) -> bool {
    let trimmed = origin.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return false;
    }
    if let Ok(parsed) = worker::Url::parse(trimmed)
        && matches!(parsed.scheme(), "http" | "https")
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && (parsed.path() == "/" || parsed.path().is_empty())
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && parsed
            .host_str()
            .map(str::to_ascii_lowercase)
            .is_some_and(|h| matches!(h.as_str(), "localhost" | "127.0.0.1" | "[::1]"))
    {
        return true;
    }
    if let Ok(allowed) = env.var("MCP_ALLOWED_ORIGINS") {
        let allowed = allowed.to_string();
        for entry in allowed.split(',') {
            let entry = entry.trim().trim_end_matches('/');
            if !entry.is_empty() && entry.eq_ignore_ascii_case(trimmed.trim_end_matches('/')) {
                return true;
            }
        }
    }
    false
}

fn content_type_is_json(req: &Request) -> bool {
    req.headers()
        .get("Content-Type")
        .ok()
        .flatten()
        .and_then(|v| v.split(';').next().map(|s| s.trim().to_string()))
        .is_some_and(|mime| mime.eq_ignore_ascii_case("application/json"))
}

fn cors(mut response: Response, origin: Option<&str>) -> worker::Result<Response> {
    let headers = response.headers_mut();
    if let Some(origin) = origin {
        headers.set("Access-Control-Allow-Origin", origin)?;
        headers.set("Vary", "Origin")?;
    }
    headers.set("Access-Control-Allow-Methods", "GET, POST, OPTIONS")?;
    headers.set("Access-Control-Expose-Headers", "mcp-session-id")?;
    headers.set("Cache-Control", "no-store")?;
    headers.set(
        "Access-Control-Allow-Headers",
        "content-type, authorization, x-api-key, mcp-session-id, mcp-protocol-version",
    )?;
    Ok(response)
}

fn json_response(value: &Value, status: u16, origin: Option<&str>) -> worker::Result<Response> {
    let response = Response::from_json(value)?.with_status(status);
    cors(response, origin)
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
    if let Some(auth) = req.headers().get("Authorization").ok().flatten()
        && let Some(token) = extract_bearer_token(&auth)
        && constant_time_eq(token.as_bytes(), expected.as_bytes())
    {
        return true;
    }
    if let Some(api_key) = req.headers().get("X-API-Key").ok().flatten()
        && !api_key.trim().is_empty()
        && constant_time_eq(api_key.trim().as_bytes(), expected.as_bytes())
    {
        return true;
    }
    false
}

async fn handle_mcp(mut req: Request, origin: Option<&str>) -> worker::Result<Response> {
    let payload: Value = match req.json().await {
        Ok(payload) => payload,
        Err(error) => {
            return json_response(
                &rpc_error(Value::Null, -32700, &format!("Parse error: {error}")),
                400,
                origin,
            );
        }
    };

    match mcp::handle_value(&payload).await {
        Some(response) => json_response(&response, 200, origin),
        None => cors(Response::empty()?.with_status(202), origin),
    }
}

#[event(fetch)]
async fn main(req: Request, env: Env, _ctx: Context) -> worker::Result<Response> {
    http::set_backend(WorkerHttpClient);

    let path = req.path();
    let req_origin = req.headers().get("Origin").ok().flatten();

    if req.method() == Method::Options {
        if let Some(ref origin) = req_origin
            && !is_origin_allowed(origin, &env)
        {
            return Response::error("Forbidden origin", 403);
        }
        return cors(Response::empty()?.with_status(204), req_origin.as_deref());
    }
    if path == "/health" {
        if let Some(ref origin) = req_origin
            && !is_origin_allowed(origin, &env)
        {
            return Response::error("Forbidden origin", 403);
        }
        return json_response(
            &json!({
                "status": "ok",
                "service": SERVER_NAME,
                "version": VERSION,
                "transport": "streamable-http",
                "runtime": "cloudflare-workers"
            }),
            200,
            req_origin.as_deref(),
        );
    }
    if path != "/mcp" && !path.starts_with("/mcp/") && path != "/" {
        return cors(Response::error("Not found", 404)?, req_origin.as_deref());
    }
    if let Some(ref origin) = req_origin
        && !is_origin_allowed(origin, &env)
    {
        return Response::error("Forbidden origin", 403);
    }
    if req.method() != Method::Post {
        return cors(
            Response::error("Use POST for Streamable HTTP MCP", 405)?,
            req_origin.as_deref(),
        );
    }
    if !authorized(&req, &env) {
        let mut resp = Response::error("Unauthorized", 401)?;
        resp.headers_mut().set("WWW-Authenticate", "Bearer")?;
        return cors(resp, req_origin.as_deref());
    }
    if !content_type_is_json(&req) {
        return cors(
            Response::error("Content-Type must be application/json", 415)?,
            req_origin.as_deref(),
        );
    }
    if let Some(version) = req.headers().get("MCP-Protocol-Version").ok().flatten()
        && !mcp::SUPPORTED_VERSIONS.contains(&version.trim())
    {
        return cors(
            Response::error("Unsupported MCP-Protocol-Version", 400)?,
            req_origin.as_deref(),
        );
    }
    handle_mcp(req, req_origin.as_deref()).await
}
