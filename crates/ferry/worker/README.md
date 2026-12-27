# Pure-WASM Cloudflare Worker

This directory contains the pure `wasm32-unknown-unknown` Cloudflare Worker for `hongkong-ferry-skill`. It shares the core `hongkong-ferry-skill` API client, CSV/JSON parsers, and MCP JSON-RPC dispatcher while replacing `reqwest` with Cloudflare `Fetch`.

## Included

- Streamable HTTP MCP over `POST /mcp` (and `POST /`) plus `GET /health`
- All 3 ferry MCP tools: `list_ferry_routes`, `get_ferry_eta`, `get_ferry_timetable`
- Optional API-key auth via `MCP_API_KEY` (or `FERRY_MCP_API_KEY` / `MCP_AUTH_TOKEN`)
- CORS headers for browser-based MCP clients
- In-isolate response cache for route lists, ETAs, and timetables

## Prerequisites

- Rust 1.89 with the WASM target:
  ```bash
  rustup toolchain install 1.89.0
  rustup target add wasm32-unknown-unknown --toolchain 1.89.0
  ```
- `worker-build` 0.8+:
  ```bash
  cargo install worker-build@0.8.0
  ```
- Node.js, `npx` and a Cloudflare account for deployment.

## Build and check

```bash
cd worker
./build.sh
```

## Deploy

From the repository root or from `worker/`:

```bash
npx wrangler secret put MCP_API_KEY # optional
npx wrangler deploy
```

## Local check

```bash
cd worker
npx wrangler dev --port 8787
```

Then connect an MCP client to `http://localhost:8787/mcp` or verify `http://localhost:8787/health`.
