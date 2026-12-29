# Hong Kong MCP & Skills Workspace

Unified Rust Cargo workspace for public Hong Kong civic, transport, weather, leisure, and lifestyle CLI + MCP servers and agent skills.

## Crates

| Directory | Package | Binary | Coverage |
| --- | --- | --- | --- |
| [`crates/airport`](crates/airport) | `hongkong-airport-skill` | `hkia` | HKIA flight board, airport access, CAD runway reports |
| [`crates/bus`](crates/bus) | `hongkong-bus-skill` | `hkbus` | KMB, Citybus, green minibus, NLB, and MTR Bus arrivals |
| [`crates/chinabus`](crates/chinabus) | `hongkong-chinabus-skill` | `hkchinabus` | Cross-border wait times, coach seats, ferry berths |
| [`crates/events`](crates/events) | `hongkong-events-skill` | `hkevents` | Hong Kong concerts, exhibitions, and performances |
| [`crates/ferry`](crates/ferry) | `hongkong-ferry-skill` | `hkferry` | Sun Ferry and HKKF sailings, fares, and live estimates |
| [`crates/jockeyclub`](crates/jockeyclub) | `hongkong-jockeyclub-skill` | `hkjc` | HKJC race meetings, race cards, results, and Mark Six |
| [`crates/lcsd`](crates/lcsd) | `hongkong-lcsd-skill` | `hklcsd` | LCSD pools, beaches, parks, and SmartPLAY venues |
| [`crates/mtr`](crates/mtr) | `hongkong-mtr-skill` | `mtr-hk`, `mtr-hk-mcp` | MTR line status, next trains, fares, and accessible journeys |
| [`crates/pitcl`](crates/pitcl) | `hongkong-pitcl-skill` | `ma-wan-bus` | Ma Wan and Park Island bus and ferry timetables |
| [`crates/pollution`](crates/pollution) | `hongkong-pollution-skill` | `hkpollution` | EPD AQHI air quality stations and beach water quality |
| [`crates/restaurant`](crates/restaurant) | `hongkong-restaurant-skill` | `hkrestaurant` | FEHD licences, OpenRice listings, and delivery options |
| [`crates/weather`](crates/weather) | `hongkong-weather-skill` | `hkweather` | HKO warnings, district rainfall, UV, and forecasts |
| [`crates/weather/core`](crates/weather/core) | `hongkong-skill-core` | *(lib)* | Shared MCP stdio server and runtime helpers |

Planned specifications without a Rust crate yet live under [`docs/scameter`](docs/scameter).

## Install

Install any individual binary directly from this workspace with Rust 1.89+:

```sh
cargo install --git https://github.com/hongkongkiwi-ai-lab/hongkong-mcp hongkong-airport-skill --locked
cargo install --git https://github.com/hongkongkiwi-ai-lab/hongkong-mcp hongkong-mtr-skill --locked
```

Install an agent skill with `npx skills`:

```sh
npx skills add hongkongkiwi-ai-lab/hongkong-mcp --skill hongkong-airport-skill -a codex
```

## Development

```sh
# Check and test the full native workspace
cargo check --workspace --all-targets
cargo test --workspace

# Check a single crate
cargo test -p hongkong-weather-skill

# Build a Cloudflare Worker crate (excluded from native workspace)
cd crates/weather/worker && worker-build --release
```

## License

MIT — see [LICENSE](LICENSE).
