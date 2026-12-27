# Pure-WASM Cloudflare Worker

This directory is the pure `wasm32-unknown-unknown` Worker for the Hong Kong bus MCP server. It reuses the shared `hongkong-bus-skill` library with Cloudflare `Fetch` replacing `reqwest` (no container image, no Tokio runtime).

## What is included

- Stateless Streamable HTTP MCP endpoint on `/mcp` (and `/`)
- Health endpoint on `/health`
- All 10 MCP tools: `bus_routes`, `bus_stops`, `bus_eta`, `private_bus_eta`, `private_bus_routes`, `red_minibus_routes`, `red_minibus_route`, `red_minibus_info`, `bus_stops_near`, `bus_journey`
- Optional API-key auth through `HKBUS_MCP_API_KEY` (with `MCP_API_KEY` and `HKBUS_AUTH_TOKEN` as aliases)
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
npx wrangler secret put HKBUS_MCP_API_KEY
```

When set to a non-empty value, `/mcp` requires either `Authorization: Bearer <key>` or `X-API-Key: <key>`. `/health` remains public.

## Local Worker check

```bash
cd worker
npx wrangler dev --port 8787
```

Then use `http://localhost:8787/mcp` as the Worker MCP URL.
