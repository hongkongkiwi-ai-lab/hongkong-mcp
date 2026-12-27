# Pure-WASM Cloudflare Worker

This directory contains the pure `wasm32-unknown-unknown` Cloudflare Worker for the Hong Kong Observatory weather MCP server. It reuses the core `hongkong-weather-skill` crate with a Cloudflare `Fetch` backend (`HttpBackend`) instead of `reqwest` or `tokio`.

## Endpoints

- `POST /mcp` and `POST /` — Streamable HTTP MCP (JSON-RPC 2.0)
- `GET /health` — health check
- `OPTIONS *` — CORS preflight

## Tools

All 5 MCP tools from the native server:
- `hko_current_weather`
- `hko_forecast`
- `hko_warnings`
- `hko_local_forecast`
- `hko_rainfall`

## Authentication

Optional API-key authentication via Cloudflare Worker secrets (`MCP_API_KEY`, `WEATHER_MCP_API_KEY`, or `MCP_AUTH_TOKEN`). When set, `/mcp` and `/` require either `Authorization: Bearer <key>` or `X-API-Key: <key>`. `/health` stays public.

## Build & Deploy

Prerequisites:
- Rust 1.89 with the `wasm32-unknown-unknown` target
- `worker-build@0.8.0` (`cargo install worker-build@0.8.0`)

```bash
cd worker
./build.sh
npx wrangler deploy
```
