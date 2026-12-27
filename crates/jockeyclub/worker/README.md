# Pure-WASM Cloudflare Worker

This directory contains the pure `wasm32-unknown-unknown` Cloudflare Worker for the Hong Kong Jockey Club MCP server. It reuses the core `hongkong-jockeyclub-skill` crate with a Cloudflare `Fetch` backend (`HttpBackend`) instead of `reqwest`, `tokio`, or `rusqlite`.

## Endpoints

- `POST /mcp` and `POST /` — Streamable HTTP MCP (JSON-RPC 2.0)
- `GET /health` — health check
- `OPTIONS *` — CORS preflight

## Tools

All 16 MCP tools from the native server are exposed statelessly (`hk_odds_history` returns empty history in the stateless Worker since SQLite is disabled on `wasm32`):

- `hk_race_meetings`
- `hk_race_card`
- `hk_race_odds`
- `hk_race_results`
- `hk_marksix_results`
- `hk_marksix_latest`
- `hk_marksix_stats`
- `hk_race_fixtures`
- `hk_football_matches`
- `hk_football_match`
- `hk_race_profile`
- `hk_race_lookup`
- `hk_race_standings`
- `hk_race_trials`
- `hk_race_sectionals`
- `hk_marksix_check`
- `hk_odds_history`
- `hk_source_health`

## Authentication

Optional API-key authentication via Cloudflare Worker secrets (`MCP_API_KEY`, `HKJC_MCP_TOKEN`, or `MCP_AUTH_TOKEN`). When set, `/mcp` and `/` require either `Authorization: Bearer <key>` or `X-API-Key: <key>`. `/health` stays public.

## Build & Deploy

Prerequisites:
- Rust 1.89 with the `wasm32-unknown-unknown` target
- `worker-build@0.8.0` (`cargo install worker-build@0.8.0`)

```bash
cd worker
./build.sh
npx wrangler deploy
```
