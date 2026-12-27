# Pure-WASM Cloudflare Worker

This directory contains the pure `wasm32-unknown-unknown` Cloudflare Worker for `hongkong-lcsd-skill`.
It shares the core `hklcsd` API client, HTML/JSON/XML/CSV parsers, query filters, and MCP JSON-RPC dispatcher while replacing `reqwest` with Cloudflare `Fetch`.

## Included

- Streamable HTTP MCP over `POST /mcp` (and `POST /`) plus `GET /health`
- All 10 LCSD MCP tools: `hk_lcsd_layers`, `hk_lcsd_facilities`, `hk_lcsd_venues`, `hk_lcsd_pools_live`, `hk_lcsd_pool_detail`, `hk_lcsd_beach_quality`, `hk_lcsd_beach_history`, `hk_lcsd_bookings`, `hk_lcsd_programmes`, `hk_lcsd_beach_attendance`
- Optional API-key auth via `MCP_API_KEY` (or `LCSD_MCP_API_KEY` / `MCP_AUTH_TOKEN`) using `Authorization: Bearer <key>` or `X-API-Key: <key>`
- CORS headers for browser-based MCP clients

## Prerequisites

- Rust 1.89+ with `wasm32-unknown-unknown`: `rustup target add wasm32-unknown-unknown`
- `worker-build 0.8+`: `cargo install worker-build@0.8.0`
- Node.js, `npx` and a Cloudflare account for deployment

## Build and check

```bash
cd worker
./build.sh
```

## Deploy

From the repository root or from `worker/`:

```bash
npx wrangler secret put MCP_API_KEY  # optional
npx wrangler deploy
```

## Local check

```bash
cd worker
npx wrangler dev --port 8787
```

Then connect an MCP client to `http://localhost:8787/mcp` or verify `http://localhost:8787/health`.
