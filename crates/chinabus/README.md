![Hong Kong  /  Transport · Border crossings](.github/readme.svg)

# Hong Kong Cross-Border Travel

**Compare land crossings before you leave Hong Kong. Narrow the queue report to Shenzhen Bay or check the coach board.**

`hkchinabus` · Rust CLI and MCP server · [Install](#install) · [Usage](#usage) · [Data guide](#what-the-data-means) · [Agent skill](SKILL.md) · [Hong Kong index](https://github.com/hongkongkiwi-ai-lab/awesome-hongkong)

```sh
hkchinabus borders --point "Shenzhen Bay"
hkchinabus coaches --from "China HK City"
```

Read the queue for your direction of travel and traveller category.

- **Border queues** — live Immigration Department wait times at all nine land
  control points, split by residents and visitors, arrivals and departures.
- **Cross-border coaches** — live GoByBus departures, prices and seat counts
  between Hong Kong and Shenzhen, Guangzhou, Macao, Zhuhai and beyond.
- **Cross-boundary ferries** — the Marine Department berthing board for China
  Ferry Terminal and Macau Ferry Terminal.
- **Rail** — East Rail service to Lo Wu and Lok Ma Chau, and the official MTR
  high-speed rail timetable from West Kowloon with exact scheduled departures.

No API keys, no accounts, no scraping of booking pages. Data comes from
official government feeds and GoByBus's public schedule endpoint.

## Install

**Agent skill** — installs `SKILL.md` and the binary bootstrap script:

```bash
npx skills add hongkongkiwi-ai-lab/hongkong-chinabus-skill
npx skills update        # refresh the installed skill later
```

**Prebuilt binary** — macOS (Intel or Apple silicon) and Linux (x86_64 or
aarch64, static musl), checksum-verified, into `~/.local/bin`:

```bash
curl -fsSL https://raw.githubusercontent.com/hongkongkiwi-ai-lab/hongkong-chinabus-skill/main/scripts/install.sh | HKCHINABUS_REPO=hongkongkiwi-ai-lab/hongkong-chinabus-skill sh
```

**From source** — Rust 1.89 or newer:

```bash
git clone https://github.com/hongkongkiwi-ai-lab/hongkong-chinabus-skill
cd hongkong-chinabus-skill
cargo install --path . --locked
# or directly from GitHub:
cargo install --git https://github.com/hongkongkiwi-ai-lab/hongkong-chinabus-skill --locked
# or: cargo build --release --locked   # target/release/hkchinabus
```

Verify:

```console
$ hkchinabus --version
```

## Usage

```bash
hkchinabus borders
hkchinabus borders --point "Shenzhen Bay"

hkchinabus coaches --list
hkchinabus coaches --from "China HK City"
hkchinabus coaches --from "China HK City" --to "MGM Cotai" --date 2026-11-22
hkchinabus coaches --from 14905 --to "Hong Kong Airport" --json

hkchinabus ferries
hkchinabus ferries --port Macao --terminal mft

hkchinabus rail east-rail --station low
hkchinabus rail hsr --to "Guangzhou South" --limit 12
hkchinabus rail hsr --to "Shenzhen North" --json
hkchinabus update --check
```

Add `--json` before the subcommand for structured output:

```bash
hkchinabus --json borders
hkchinabus --json ferries --port Shekou
```

## What the data means

`borders` prints bands rather than minutes because that is what ImmD
publishes: `0` normal (under about 15 minutes), `1` busy (15–30), `2` very busy
(30–60), `3` very busy (over 60), `99` closed or not in service. A `99` before
opening or after closing is expected.

`coaches` resolves station names against GoByBus's own directory. If a name is
shared by several stations it lists the ids rather than guessing. GoByBus
opens sales a few weeks ahead, so an empty result may mean "not on sale yet".
Prices and seat counts are live and can change.

`ferries` shows berthing movements, not ticket availability. The board is
cached for 90 seconds and may still show the last sailings after service ends.

East Rail here is reference data. MTR's live Next Train API includes East Rail
again (verified 22 November 2026), so use `mtr_next_trains` from
`hongkong-mtr-skill` for live EAL departures. If MTR disables the EAL feed
(`NT-205`), the CLI reports the service pattern rather than inventing a train.

`rail hsr` reads MTR's own timetable JSON and prints the actual scheduled
departures from West Kowloon: train number, departure, arrival, duration and
intermediate stops. `--to` accepts a station code, English or Chinese name;
`--limit` caps the table; `--json` returns every match. These are scheduled
times, not live running or seat availability. 12306 remains the booking
authority, and fares/seat counts are not invented.

## MCP

```json
{
  "mcpServers": {
    "hongkong-chinabus": {
      "command": "/absolute/path/to/hkchinabus",
      "args": ["mcp"]
    }
  }
}
```

Register it with any MCP client:

```bash
npx add-mcp "$(command -v hkchinabus) mcp" --name hongkong-chinabus -a claude-code -a codex -a cursor -y
claude mcp add hongkong-chinabus -- hkchinabus mcp
codex mcp add hongkong-chinabus -- hkchinabus mcp
```

`add-mcp` detects the client configuration files in the current project; add
`-g` for a global install. `$(command -v hkchinabus)` keeps the entry correct
when the binary is on `PATH`; substitute an absolute path if your client does
not inherit the shell `PATH`.


Tools: `border_wait_times`, `search_cross_border_coaches`,
`cross_border_ferry_board`, `cross_border_rail_info`. See
[`SKILL.md`](SKILL.md) for argument schemas and agent guidance.

## Run modes and deployment

| Mode | Start with | Use for |
| --- | --- | --- |
| CLI | `hkchinabus <command>` | Interactive use and shell scripts |
| JSON | `<command>` with `--json` | `jq`, automation, other programs |
| MCP stdio | `hkchinabus mcp` | Desktop and CLI MCP clients |
| MCP Streamable HTTP | `hkchinabus serve` (alias `mcp-http`) | Remote/container MCP clients (`/mcp` + `/health`) |
| Docker | `docker run --rm -p 8080:8080 hkchinabus serve` | Multi-arch OCI container (`linux/amd64`, `linux/arm64`) |
| Apple Container | `container run --rm -p 8080:8080 hkchinabus serve` | Native macOS OCI runtime |

### Proxy configuration

All outbound HTTP requests (CLI, MCP stdio, MCP Streamable HTTP, Docker, and
Apple Container) support HTTP, HTTPS, and SOCKS5 proxies (`http://`, `https://`,
`socks5://`, `socks5h://`, with optional `user:pass@` credentials).

Precedence (highest to lowest):

1. Global CLI flags: `--proxy <URL>` and `--no-proxy <LIST>` (override all proxy
   environment variables).
2. `MCP_PROXY` (case-insensitive) — routes all schemes.
3. Standard environment variables: `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`,
   `SOCKS_PROXY`, and `NO_PROXY` (case-insensitive; uppercase checked before
   lowercase).
4. Optional `MCP_PROXY_INSECURE=1` to skip TLS certificate verification for
   corporate MITM proxies.

If both `--proxy` and any proxy environment variable are set (or both
`--no-proxy` and `NO_PROXY`/`no_proxy` are set), a redacted warning is printed
to `stderr` (never `stdout`, keeping MCP stdio JSON-RPC framing intact) listing
the overridden environment variable names without exposing credentials.

```bash
hkchinabus --proxy socks5h://127.0.0.1:1080 borders
hkchinabus --proxy http://user:pass@proxy.example:8080 --no-proxy localhost,127.0.0.1 mcp
MCP_PROXY=socks5h://127.0.0.1:1080 hkchinabus serve --host 127.0.0.1 --port 8080
```

### MCP stdio and Streamable HTTP

**Stdio** (`hkchinabus mcp`): the client launches the process and speaks MCP
over stdin/stdout. Typical client entry:

```json
{
  "mcpServers": {
    "hongkong-chinabus-skill": {
      "command": "hkchinabus",
      "args": ["mcp"]
    }
  }
}
```

If the client does not inherit `PATH`, use the absolute installed path.

**Streamable HTTP** (`hkchinabus serve` or `hkchinabus mcp-http`): exposes
`POST /mcp` (JSON-RPC 2.0, `application/json`) and `GET /health` (unauthenticated
health probe).

```bash
hkchinabus serve --host 127.0.0.1 --port 8080
hkchinabus serve --host 0.0.0.0 --port 8080 --api-key "$MCP_API_KEY"
```

- `--host` / `MCP_HOST` (default `127.0.0.1`; `0.0.0.0` in the container image)
- `--port` / `MCP_PORT` (default `8080`)
- `--api-key` / `MCP_API_KEY` (optional; when set, `/mcp` requires either
  `Authorization: Bearer <token>` or `X-API-Key: <token>`, while `/health` stays
  open for probes)
- Non-loopback `Origin` headers are rejected by default to prevent DNS rebinding
  (set `MCP_ALLOW_ANY_ORIGIN=1` when behind a reverse proxy).

### Docker and Apple Container

```bash
# Multi-arch OCI build & run with Docker
docker build -t hkchinabus .
docker run --rm hkchinabus --help
docker run --rm -i hkchinabus mcp                                     # stdio MCP
docker run --rm -p 8080:8080 -e MCP_API_KEY=secret hkchinabus serve   # Streamable HTTP MCP
docker compose up http                                                # HTTP via Compose
docker compose run --rm stdio                                         # stdio via Compose
```

Apple's `container` runtime uses the same multi-arch OCI image:

```bash
container build -t hkchinabus .
container run --rm hkchinabus --help
container run --rm -i hkchinabus mcp
container run --rm -p 8080:8080 -e MCP_API_KEY=secret hkchinabus serve
```

The runtime image contains the release binary and CA certificates, runs as a
non-root user, exposes port `8080` with `MCP_HOST=0.0.0.0`, and defaults to
`--help` so a bare `docker run` or `container run` is harmless.

### Cloudflare and WASM

There is no Cloudflare Containers, Worker, or WASM deployment. The binary talks
directly to upstream HTTP APIs over TLS and uses a Tokio runtime; CLI, stdio
MCP, Streamable HTTP MCP, Docker, and Apple Container are the supported modes.

### Releases

Pushing a `v*` tag runs the release workflow, which checks the tag against
`Cargo.toml` and `CHANGELOG.md`, builds four targets, smoke-tests native
binaries and publishes:

- `hkchinabus-<tag>-<target>.tar.gz` for macOS and static Linux
- `SHA256SUMS` covering every tarball

`scripts/install.sh` downloads the latest release, verifies its checksum and
falls back to `cargo build --release --locked` when no release is available.
`just tag X.Y.Z` creates the annotated tag locally; `just release X.Y.Z` tags
and pushes to trigger the workflow.

## Development

```bash
just                 # fmt check, clippy with -D warnings, tests
just skill-check     # validate SKILL.md and shell syntax
just container       # build the image and print CLI help
cargo test
cargo clippy -- -D warnings
cargo fmt --check
```

`rust-toolchain.toml` pins the stable toolchain with `rustfmt` and
`clippy`, so `rustup` sets contributors up automatically. `just doc`
builds the API documentation. See `CONTRIBUTING.md` for the full check
list and the signed-commit requirement.


The parsers for the GoByBus directory and the Marine Department board are
covered by unit tests; the live endpoints are exercised manually because they
change during the day.

## Licence

MIT. This is an independent project, not affiliated with the Hong Kong
government, MTR, GoByBus or any ferry operator.
