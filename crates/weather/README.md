![Hong Kong  /  Observatory · Local weather](.github/readme.svg)

# Hong Kong Weather

**Check the rain and temperature near home, then see which Observatory warnings are active across Hong Kong.**

`hkweather` · Rust CLI and MCP server · [Install](#install) · [Forecasts](#cli) · [MCP](#mcp) · [Agent skill](SKILL.md) · [Hong Kong index](https://github.com/hongkongkiwi-ai-lab/awesome-hongkong)

```sh
hkweather current --place "Sha Tin"
hkweather rain
hkweather warnings
```

Use `current` for station readings and `rain` for the district breakdown.

`hkweather` reads public data from the Hong Kong Observatory. It supports local and nine-day forecasts, UV readings and JSON output.

It is an independent, unofficial project, not affiliated with the Hong Kong
Observatory.

## Install

**Agent skill** — installs `SKILL.md` and the binary bootstrap script:

```bash
npx skills add hongkongkiwi-ai-lab/hongkong-weather-skill
npx skills update        # refresh the installed skill later
```

**Prebuilt binary** — macOS (Intel or Apple silicon) and Linux (x86_64 or
aarch64, static musl), checksum-verified, into `~/.local/bin`:

```bash
curl -fsSL https://raw.githubusercontent.com/hongkongkiwi-ai-lab/hongkong-weather-skill/main/scripts/install.sh | HKWEATHER_REPO=hongkongkiwi-ai-lab/hongkong-weather-skill sh
```

**From source** — Rust 1.89 or newer:

```bash
git clone https://github.com/hongkongkiwi-ai-lab/hongkong-weather-skill
cd hongkong-weather-skill
cargo install --path . --locked
# or directly from GitHub:
cargo install --git https://github.com/hongkongkiwi-ai-lab/hongkong-weather-skill --locked
# or: cargo build --release --locked   # target/release/hkweather
```

Verify:

```console
$ hkweather --version
```

`hkweather update` detects whether the binary came from cargo, the release
installer, a source checkout or Homebrew, and updates with that same
method. `hkweather update --check` only reports.

## CLI

```bash
hkweather current                       # all current readings
hkweather current --place "Sha Tin"     # one place
hkweather forecast --days 3             # first three forecast days
hkweather warnings                      # active warnings
hkweather warnings --all                # include cancelled
hkweather local                         # local forecast + outlook
hkweather rain                          # district rainfall
hkweather uv                            # UV index
hkweather all                           # everything
hkweather --json current                # machine-readable
hkweather --lang tc forecast            # Traditional Chinese HKO text
hkweather mcp                           # MCP over stdio
hkweather update --check
```

## MCP

```json
{
  "mcpServers": {
    "hongkong-weather": {
      "command": "hkweather",
      "args": ["mcp"]
    }
  }
}
```

Register it with any MCP client:

```bash
npx add-mcp "$(command -v hkweather) mcp" --name hongkong-weather -a claude-code -a codex -a cursor -y
claude mcp add hongkong-weather -- hkweather mcp
codex mcp add hongkong-weather -- hkweather mcp
```

`add-mcp` detects the client configuration files in the current project; add
`-g` for a global install. `$(command -v hkweather)` keeps the entry correct
when the binary is on `PATH`; substitute an absolute path if your client does
not inherit the shell `PATH`.


Tools: `hko_current_weather`, `hko_forecast`, `hko_warnings`,
`hko_local_forecast`, `hko_rainfall`.

## Data

| Dataset | HKO `dataType` |
| --- | --- |
| Current readings | `rhrread` |
| Nine-day forecast | `fnd` |
| Local forecast | `flw` |
| Warnings | `warninginfo` |

Source: `https://data.weather.gov.hk/weatherAPI/opendata/weather.php`.
No API key. Responses are cached for 60 seconds (`--cache-ttl 0` disables).

## Limits

HKO data is published for general information. Warnings and forecasts can
change; always check HKO directly for safety-critical decisions. The API does
not provide a per-minute nowcast, lightning location, or official district
rainfall forecast.

## Run modes and deployment

| Mode | Start with | Use for |
| --- | --- | --- |
| CLI | `hkweather <command>` | Interactive use and shell scripts |
| JSON | `<command>` with `--json` | `jq`, automation, other programs |
| MCP stdio | `hkweather mcp` | Desktop and CLI MCP clients |
| MCP Streamable HTTP | `hkweather serve` | Networked MCP clients (`/mcp` + `/health`) |
| Container | `docker run --rm -p 8921:8921 hkweather serve` | Docker or Apple Container |

### MCP stdio

The client launches the process and speaks MCP over stdin/stdout:

```json
{
  "mcpServers": {
    "hongkong-weather-skill": {
      "command": "hkweather",
      "args": ["mcp"]
    }
  }
}
```

If the client does not inherit `PATH`, use the absolute installed path.

### MCP Streamable HTTP

Expose JSON-RPC MCP over HTTP at `/mcp` plus a liveness check at `/health`:

```bash
hkweather serve --host 127.0.0.1 --port 8921
```

Options and environment variables:

- `--host <HOST>` / `HKWEATHER_HOST` (default: `127.0.0.1`; use `0.0.0.0` in containers)
- `--port <PORT>` / `HKWEATHER_PORT` (default: `8921`)
- `--api-key <KEY>` / `HKWEATHER_API_KEY` / `MCP_API_KEY` — optional shared secret enforced on `/mcp` via `Authorization: Bearer <KEY>` or `X-API-Key: <KEY>` (`/health` stays unauthenticated)

When bound to a loopback address (`127.0.0.1`, `localhost`, `::1`), requests with a non-loopback `Origin` header are rejected with `403 Forbidden` to prevent DNS-rebinding attacks.

### Outbound proxy configuration

CLI, MCP stdio, and MCP HTTP modes share unified outbound proxy support (`http://`, `https://`, `socks5://`, `socks5h://`, `socks4://`, `socks4a://`):

- `--proxy <URL>` — global flag overriding all proxy environment variables
- `--no-proxy <LIST>` — global flag (comma-separated host/domain bypass list) overriding `NO_PROXY`/`no_proxy`

Precedence (highest to lowest):

1. `--proxy <URL>` / `--no-proxy <LIST>` CLI flags
2. `MCP_PROXY` (routes all schemes)
3. `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `SOCKS_PROXY`, `NO_PROXY` (uppercase checked before lowercase)

If both `--proxy` and any proxy environment variable are set (or both `--no-proxy` and `NO_PROXY`/`no_proxy` are set), a warning is printed to `stderr` (never `stdout`, keeping stdio JSON-RPC framing intact) with any proxy credentials redacted as `***`.

```bash
hkweather --proxy socks5h://127.0.0.1:1080 current
hkweather --proxy http://proxy.internal:8080 --no-proxy localhost,127.0.0.1 serve
```

### Docker and Apple Container

The multi-arch OCI `Dockerfile` builds for both `linux/amd64` and `linux/arm64`:

```bash
docker build -t hkweather .
docker run --rm hkweather --help
docker run --rm -i hkweather mcp                                  # stdio MCP
docker run --rm -p 8921:8921 hkweather serve                      # Streamable HTTP MCP
docker run --rm -p 8921:8921 -e MCP_API_KEY=secret hkweather serve
docker compose up http                                            # HTTP via Compose
docker compose --profile stdio run --rm stdio                     # stdio via Compose
```

Apple's `container` runtime uses the same OCI image:

```bash
container build -t hkweather .
container run --rm hkweather --help
container run --rm -i hkweather mcp
container run --rm -p 8921:8921 hkweather serve
```

The runtime image contains the release binary and CA certificates, runs as a
non-root user (`uid 10001`), sets `HKWEATHER_HOST=0.0.0.0` and
`HKWEATHER_PORT=8921`, exposes port `8921`, and defaults to `--help` so a bare
`docker run` is harmless.

### Cloudflare and WASM

There is no Cloudflare Containers, Worker, or WASM deployment. The binary talks
directly to upstream HTTP APIs over TLS and uses a Tokio runtime; CLI, stdio,
Streamable HTTP, Docker, and Apple Container are the supported run modes.

### Releases

Pushing a `v*` tag runs the release workflow, which checks the tag against
`Cargo.toml` and `CHANGELOG.md`, builds four targets, smoke-tests native
binaries and publishes:

- `hkweather-<tag>-<target>.tar.gz` for macOS and static Linux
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

MIT. See [LICENSE](LICENSE). HKO data remains subject to the Observatory's
terms of use.
