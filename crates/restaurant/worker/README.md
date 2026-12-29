# Pure-WASM Cloudflare Worker

This directory is the pure `wasm32-unknown-unknown` Cloudflare Worker for `hongkong-restaurant-skill`. It reuses the core `hongkong-restaurant-skill` library with Cloudflare `worker::Fetch` implementing `HttpBackend`.

## What Is Included

- Streamable HTTP MCP over `POST /mcp` (and `POST /`)
- `GET /health`
- All 4 MCP tools from the native server:
  - `search_restaurant_licences`
  - `search_openrice`
  - `list_foodpanda_vendors`
  - `list_restaurant_sources`
- Optional API-key auth via `HKRESTAURANT_MCP_API_KEY`, `MCP_API_KEY`, or `HKRESTAURANT_AUTH_TOKEN` (Bearer or `X-API-Key`)
- CORS for browser-based MCP clients

## Prerequisites

- Rust 1.89+ with the `wasm32-unknown-unknown` target:
  ```bash
  rustup target add wasm32-unknown-unknown
  ```
- `worker-build`:
  ```bash
  cargo install worker-build@0.9.0
  ```
- Node.js, `npx`, and a Cloudflare account for deployment

## Build

```bash
./build.sh
```

## Deploy

From this directory:

```bash
npx wrangler secret put MCP_API_KEY # optional
npx wrangler deploy
```

The endpoint is:

```text
https://<worker-name>.<account>.workers.dev/mcp
```

## Local Development

```bash
npx wrangler dev
```
