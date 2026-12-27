# Pure-WASM Cloudflare Worker

This directory is the pure `wasm32-unknown-unknown` Worker for the Hong Kong LCSD cultural events MCP server. It reuses the shared `hongkong-events-skill` library with Cloudflare `Fetch` replacing `reqwest` (no container image, no Tokio runtime).

## What is included

- Stateless Streamable HTTP MCP endpoint on `/mcp` (and `/`)
- Health endpoint on `/health`
- All 3 MCP tools: `list_hk_events`, `get_hk_event`, `list_event_venues`
- Optional API-key auth through `HKEVENTS_MCP_API_KEY` (with `MCP_API_KEY`, `HKEVENTS_API_KEY`, and `HKEVENTS_AUTH_TOKEN` as aliases)
- CORS for browser-based MCP clients

## Prerequisites

- Rust 1.89 with the WASM target:
  ```bash
  rustup toolchain install 1.89.0
  rustup target add wasm32-unknown-unknown --toolchain 1.89.0
  ```
- `worker-build` 0.9:
  ```bash
  cargo install worker-build
  ```
- Node.js, `npx` and a Cloudflare account for deployment.

## Build and check

```bash
cd worker
./build.sh
```

## Deploy

```bash
cd worker
npx wrangler deploy
```

Optional authentication secret:

```bash
npx wrangler secret put MCP_API_KEY
```

When set to a non-empty value, `/mcp` requires either `Authorization: Bearer <key>` or `X-API-Key: <key>`. `/health` remains public.

## Local Worker check

```bash
cd worker
npx wrangler dev --port 8787
```

Then use `http://localhost:8787/mcp` as the Worker MCP URL.
