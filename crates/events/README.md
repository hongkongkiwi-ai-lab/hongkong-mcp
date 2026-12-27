![Hong Kong  /  Culture · What’s on](.github/readme.svg)

# Hong Kong Events

**Find a performance this week or look for a concert at the Hong Kong Cultural Centre.**

`hkevents` · Rust CLI and MCP server · [Install](#install) · [CLI](#cli) · [MCP](#mcp) · [Agent skill](SKILL.md) · [Hong Kong index](https://github.com/hongkongkiwi-ai-lab/awesome-hongkong)

```sh
hkevents list --days 7 --limit 10
hkevents list --venue "Cultural Centre" --query concert
```

Brings together the official LCSD Cultural Programmes dataset, POPTICKET's
public event listing, and venue and promoter calendars from Tai Kwun,
AsiaWorld-Expo, M+ and Live Nation HK. Every source is a separate Rust module
behind a Cargo feature, so a build can include only the feeds it needs. No API key is required.

## Install

**Agent skill** — installs `SKILL.md` and the binary bootstrap script:

```bash
npx skills add hongkongkiwi-ai-lab/hongkong-events-skill
npx skills update        # refresh the installed skill later
```

**Prebuilt binary** — macOS (Intel or Apple silicon) and Linux (x86_64 or
aarch64, static musl), checksum-verified, into `~/.local/bin`:

```bash
curl -fsSL https://raw.githubusercontent.com/hongkongkiwi-ai-lab/hongkong-events-skill/main/scripts/install.sh | HKEVENTS_REPO=hongkongkiwi-ai-lab/hongkong-events-skill sh
```

**From source** — Rust 1.89 or newer:

```bash
git clone https://github.com/hongkongkiwi-ai-lab/hongkong-events-skill
cd hongkong-events-skill
cargo install --path . --locked
# or directly from GitHub:
cargo install --git https://github.com/hongkongkiwi-ai-lab/hongkong-events-skill --locked
# or: cargo build --release --locked   # target/release/hkevents
```

Verify:

```console
$ hkevents --version
```

`hkevents update` detects whether the binary came from cargo, the release
installer, a source checkout or Homebrew, and updates with that same
method. `hkevents update --check` only reports.

## CLI

```bash
hkevents list
hkevents list --days 7 --limit 10
hkevents list --from 2026-12-01 --days 31
hkevents list --venue "Cultural Centre" --query concert
hkevents list --free
hkevents list --source popticket --limit 10
hkevents list --json
hkevents show 188273
hkevents show popticket:operation-oops-26
hkevents venues --query "Town Hall"
hkevents sources
hkevents mcp
hkevents update --check
```

## MCP

```json
{
  "mcpServers": {
    "hongkong-events": { "command": "hkevents", "args": ["mcp"] }
  }
}
```

Register it with any MCP client:

```bash
npx add-mcp "$(command -v hkevents) mcp" --name hongkong-events -a claude-code -a codex -a cursor -y
claude mcp add hongkong-events -- hkevents mcp
codex mcp add hongkong-events -- hkevents mcp
```

`add-mcp` detects the client configuration files in the current project; add
`-g` for a global install. `$(command -v hkevents)` keeps the entry correct
when the binary is on `PATH`; substitute an absolute path if your client does
not inherit the shell `PATH`.


Tools: `list_hk_events`, `get_hk_event`, `list_event_venues`,
`list_event_sources`.

## Sources

| Source | Coverage | Access |
| --- | --- | --- |
| `lcsd` | LCSD cultural programmes | Official XML feed |
| `popticket` | Theatre, music, dance, stand-up and design | Public listing API used by the site |
| `partner` | Licensed Cityline/Ticketflap export | Local path or URL in `HKEVENTS_PARTNER_FEED` |
| `taikwun` | Tai Kwun exhibitions, performances and events | Public calendar HTML |
| `awe` | AsiaWorld-Expo concerts, expos and sports | Public calendar HTML |
| `mplus` | M+ exhibitions | Public calendar HTML |
| `livenation` | Live Nation HK concerts and tours | Public calendar HTML |

Venue and promoter calendars publish HTML, not a shared API. Each adapter is
small and fails independently: a broken calendar produces a warning and the
other sources still return results. POPTICKET's public listing API is used the
same way its own event page uses it; the skill does not bypass bot protection
or call account, cart or checkout endpoints.

### Compile-time source selection

All sources are enabled by default. Build a smaller binary with:

```bash
# Only the official LCSD feed
cargo build --release --no-default-features --features source-lcsd

# LCSD plus POPTICKET
cargo build --release --no-default-features \
  --features source-lcsd,source-popticket

# One venue calendar
cargo build --release --no-default-features --features source-taikwun
```

The features are `source-lcsd`, `source-popticket`, `source-partner`,
`source-taikwun`, `source-awe`, `source-mplus` and `source-livenation`.
`source-venues` enables all four venue/promoter calendars. Run
`hkevents sources` to see what a binary contains.

### Partner feed

Cityline and Ticketflap do not publish a public discovery API. If either
gives you a licensed JSON export, point the skill at it:

```bash
export HKEVENTS_PARTNER_FEED=/path/to/cityline-events.json
# or
HKEVENTS_PARTNER_FEED=https://partner.example/events.json hkevents list --source partner
```

The feed can be a bare array or `{"events": [...]}`. Recognised fields are
`id`, `title`, `title_zh`, `start` (or `date`), `end`, `venue`, `category`,
`price`, `description`, `presenter` and `url` (or `link`). Without the
environment variable the adapter returns no rows and does not warn.

## Data

Official LCSD files:

- `https://www.lcsd.gov.hk/datagovhk/event/events.xml`
- `https://www.lcsd.gov.hk/datagovhk/event/eventDates.xml`
- `https://www.lcsd.gov.hk/datagovhk/event/venues.xml`

Commercial and venue sources are listed in [Sources](#sources). Coverage is
current and forthcoming events, not every event in Hong Kong. Dates, prices
and line-ups can change; check the ticketing page or venue. Event data remains
subject to each publisher's terms; always link to the original page.

## Run modes and deployment

| Mode | Start with | Use for |
| --- | --- | --- |
| CLI | `hkevents <command>` | Interactive use and shell scripts |
| JSON | `<command>` with `--json` | `jq`, automation, other programs |
| MCP stdio | `hkevents mcp` | Desktop and CLI MCP clients |
| MCP Streamable HTTP | `hkevents serve --host 127.0.0.1 --port 8787` | Local or container HTTP MCP clients (`/mcp`, `/health`) |
| Container (Docker / Apple Container) | `docker run --rm -p 8787:8787 hkevents serve` | No local Rust toolchain |

### MCP stdio

The client launches the process and speaks MCP over stdin/stdout:

```json
{
  "mcpServers": {
    "hongkong-events-skill": {
      "command": "hkevents",
      "args": ["mcp"]
    }
  }
}
```

If the client does not inherit `PATH`, use the absolute installed path.

### MCP Streamable HTTP and authentication

Run the Streamable HTTP server on `/mcp` with a liveness probe at `/health`:

```bash
hkevents serve --host 127.0.0.1 --port 8787
# Optional API key protection (checked via Authorization: Bearer <key> or X-API-Key: <key>)
MCP_API_KEY=your-secret hkevents serve --host 127.0.0.1 --port 8787
# Or via flag:
hkevents serve --host 127.0.0.1 --port 8787 --api-key your-secret
```

- `GET /health` returns `200 OK` JSON (`{"status":"ok","service":"hongkong-events-skill","version":"..."}`) and is unauthenticated for container healthchecks.
- `POST /mcp` serves JSON-RPC 2.0 MCP requests (returns `202 Accepted` for notifications).
- DNS rebinding protection rejects non-loopback `Origin` headers with `403 Forbidden` unless `MCP_ALLOW_ANY_ORIGIN=1` (or `HKEVENTS_ALLOW_ANY_ORIGIN=1`) is set.
- `MCP_HOST` (default `127.0.0.1`), `MCP_PORT` (default `8787`), and `MCP_API_KEY` (fallback `HKEVENTS_API_KEY`) configure defaults via environment variables.

### Outbound proxy support

All modes (CLI, MCP stdio, MCP Streamable HTTP, Docker, and Apple Container) share unified outbound proxy configuration for `http://`, `https://`, `socks5://`, `socks5h://`, `socks4://`, and `socks4a://` URLs (including `user:pass@host:port` credentials).

Precedence (highest to lowest):

1. Global CLI flags: `--proxy <URL>` and `--no-proxy <LIST>`
2. `MCP_PROXY` (routes all schemes)
3. Standard environment variables: `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `SOCKS_PROXY`, and `NO_PROXY` (case-insensitive; uppercase checked before lowercase)

```bash
# CLI flag overrides all proxy env vars
hkevents --proxy socks5h://127.0.0.1:1080 --no-proxy localhost,127.0.0.1 list
hkevents --proxy http://user:pass@proxy.example:8080 serve --host 127.0.0.1 --port 8787

# Environment variables
HTTPS_PROXY=http://127.0.0.1:8080 NO_PROXY=localhost hkevents mcp
```

When both `--proxy` and any proxy environment variable are set (or both `--no-proxy` and `NO_PROXY`/`no_proxy`), `hkevents` prints a warning to `stderr` (never `stdout`) listing the overridden variable names with any embedded credentials redacted as `***`. Set `MCP_PROXY_INSECURE=1` only if you need to trust a self-signed TLS-intercepting proxy.

### Docker and Apple Container

The `Dockerfile` produces a multi-arch OCI image (`linux/amd64`, `linux/arm64`) with the release binary and CA certificates, runs as a non-root user, exposes port `8787` (`MCP_HOST=0.0.0.0`, `MCP_PORT=8787`), and defaults to `--help`.

```bash
# Build with Docker (single-arch or multi-arch)
docker build -t hkevents .
docker buildx build --platform linux/amd64,linux/arm64 -t hkevents .

# Run CLI, stdio MCP, or Streamable HTTP
docker run --rm hkevents --help
docker run --rm -i hkevents mcp
docker run --rm -p 127.0.0.1:8787:8787 -e MCP_API_KEY=your-secret hkevents serve

# Docker Compose
docker compose run --rm stdio
docker compose up http
```

Apple's `container` runtime uses the same OCI image:

```bash
container build -t hkevents .
container run --rm hkevents --help
container run --rm -i hkevents mcp
container run --rm -p 127.0.0.1:8787:8787 -e MCP_API_KEY=your-secret hkevents serve
```

### Cloudflare and WASM

There is no Cloudflare Containers, Worker, or WASM deployment. Use the native binary, Docker, or Apple Container.

### Releases

Pushing a `v*` tag runs the release workflow, which checks the tag against
`Cargo.toml` and `CHANGELOG.md`, builds four targets, smoke-tests native
binaries and publishes:

- `hkevents-<tag>-<target>.tar.gz` for macOS and static Linux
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
cargo test --all --locked
cargo clippy --all-targets --locked -- -D warnings
cargo fmt --all -- --check
```

`rust-toolchain.toml` pins the stable toolchain with `rustfmt` and
`clippy`, so `rustup` sets contributors up automatically. `just doc`
builds the API documentation. See `CONTRIBUTING.md` for the full check
list and the signed-commit requirement.


CI runs the same checks. Dependabot proposes weekly Cargo and GitHub Actions
updates, and the audit workflow checks the lockfile against the RustSec
advisory database.

## Licence

MIT. Event data remains subject to DATA.GOV.HK and LCSD terms.
