# Pure-WASM Cloudflare Worker

This directory contains the pure `wasm32-unknown-unknown` Cloudflare Worker for the Hong Kong air pollution MCP server. It reuses the core `hongkong-pollution-skill` crate with a Cloudflare `Fetch` backend (`HttpBackend`) instead of `ureq` and runs statelessly without on-disk caching.

## Endpoints

- `POST /mcp` and `POST /` — Streamable HTTP MCP (JSON-RPC 2.0)
- `GET /health` — health check
- `OPTIONS *` — CORS preflight

## Tools

All 20 MCP tools from the native server:
- `air_quality_aqhi`
- `pollutant_concentrations`
- `pollution_summary`
- `hong_kong_weather`
- `beach_water_quality`
- `aqhi_forecast`
- `station_history`
- `street_level_aqhi`
- `air_quality_briefing`
- `health_advice`
- `water_quality`
- `red_tide`
- `radiation_level`
- `uv_index`
- `air_quality_stats`
- `station_comparison`
- `environment_digest`
- `recycling`
- `environment_alerts`
- `source_health`

## Authentication

Optional API-key authentication via Cloudflare Worker secrets (`MCP_API_KEY`, `POLLUTION_MCP_API_KEY`, or `MCP_AUTH_TOKEN`). When set, `/mcp` and `/` require either `Authorization: Bearer <key>` or `X-API-Key: <key>`. `/health` stays public.

## Build & Deploy

Prerequisites:
- Rust 1.89 with the `wasm32-unknown-unknown` target
- `worker-build@0.8.0` (`cargo install worker-build@0.8.0`)

```bash
cd worker
./build.sh
npx wrangler deploy
```
