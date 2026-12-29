![Hong Kong  /  Transport · Bus arrivals](.github/readme.svg)

# Hong Kong Buses

**Find the right stop for KMB route 1 and check when the next bus reaches Chuk Yuen.**

`hkbus` · Rust CLI and MCP server · [Install](#install) · [Usage](#usage) · [MCP](#mcp) · [Agent skill](SKILL.md) · [Hong Kong index](https://github.com/hongkongkiwi-ai-lab/awesome-hongkong)

```sh
hkbus stops kmb 1 --direction outbound
hkbus eta kmb 1 "Chuk Yuen"
```

For stops with similar names, check the direction on the route list first.

## Operator coverage

| Operator | Routes | Stops | Live ETA |
| --- | --- | --- | --- |
| KMB / LWB | yes | yes | yes |
| Citybus | yes | yes | yes |
| Green minibus (GMB) | yes | yes | yes |
| New Lantao Bus (NLB) | yes | yes | yes |
| MTR Bus | yes | ids only | yes |
| Discovery Bay (DBTSL) | reference | no | no |
| Park Island (PITCL) | reference | no | NR330/332/334/338 |
| Red minibus (16seats.net) | yes | major points | no |

## Install

**Agent skill** — installs `SKILL.md` and the binary bootstrap script:

```bash
npx skills add hongkongkiwi-ai-lab/hongkong-bus-skill
npx skills update        # refresh the installed skill later
```

**Prebuilt binary** — macOS (Intel or Apple silicon) and Linux (x86_64 or
aarch64, static musl), checksum-verified, into `~/.local/bin`:

```bash
curl -fsSL https://raw.githubusercontent.com/hongkongkiwi-ai-lab/hongkong-bus-skill/main/scripts/install.sh | HKBUS_REPO=hongkongkiwi-ai-lab/hongkong-bus-skill sh
```

**From source** — Rust 1.89 or newer:

```bash
git clone https://github.com/hongkongkiwi-ai-lab/hongkong-bus-skill
cd hongkong-bus-skill
cargo install --path . --locked
# or directly from GitHub:
cargo install --git https://github.com/hongkongkiwi-ai-lab/hongkong-bus-skill --locked
# or: cargo build --release --locked   # target/release/hkbus
```

Verify:

```console
$ hkbus --version
```

## Usage

```bash
hkbus routes kmb --query 1
hkbus routes gmb --region HKI --query 1
hkbus stops kmb 1 --direction outbound
hkbus eta kmb 1 "Chuk Yuen"
hkbus eta ctb 1 "Central"
hkbus eta gmb N40 "Stanley Beach"
hkbus eta nlb 1 "Mui Wo"
hkbus eta mtrbus K51 K51-U210
hkbus near 22.3193 114.1694 --radius 0.5 --limit 10
hkbus near 22.2883 114.1504 --operator ctb --route 1 --radius 0.3
hkbus journey "Chuk Yuen" "Central" --limit 3
hkbus private --query "Discovery Bay"
hkbus private-eta NR330
hkbus red-minibus --query "Kennedy Town"
hkbus red-minibus --district "Sha Tin"
hkbus red-route r_h08
hkbus update --check
```

`--json` before the subcommand prints structured output.

## Notes

- KMB routes carry a direction and service type. `stops` and `eta` cover every
  matching variant unless `--direction` narrows them.
- Green minibus route numbers are regional; `--region HKI|KLN|NT` avoids
  ambiguity.
- An empty ETA list is normal at night or at a route's terminus. The CLI says
  `no ETA` when a stop exists but has no prediction.
- `near` uses the KMB bulk stop list, which carries coordinates. Citybus and
  NLB need `--route` because their coordinates only appear in route stop
  lists. GMB and MTR Bus publish no stop coordinates.
- `journey` queries KMB, Citybus and NLB together and ranks the merged
  results; no operator is used only as a fallback. KMB supplies direct and
  one-transfer options from its bulk route-stop graph; Citybus and NLB supply
  direct options. GMB route discovery is not implemented because the feed has
  no bulk route-stop endpoint. A journey is a route option, not a live journey
  time.
- MTR Bus publishes stop ids only. The feed does not include stop names.
- Discovery Bay and Park Island routes and fares are reference data. Park
  Island NR330/332/334/338 have live ETA via `private-eta`; Discovery Bay has
  no public live arrival feed.
- Red minibuses are not scheduled, but `red-minibus` lists recognised routes
  from the 16seats.net directory and `red-route` shows the published fares and
  major boarding points. There is still no live ETA.

## MCP

```json
{
  "mcpServers": {
    "hongkong-bus": {
      "command": "/absolute/path/to/hkbus",
      "args": ["mcp"]
    }
  }
}
```

Register it with any MCP client:

```bash
npx add-mcp "$(command -v hkbus) mcp" --name hongkong-bus -a claude-code -a codex -a cursor -y
claude mcp add hongkong-bus -- hkbus mcp
codex mcp add hongkong-bus -- hkbus mcp
```

`add-mcp` detects the client configuration files in the current project; add
`-g` for a global install. `$(command -v hkbus)` keeps the entry correct
when the binary is on `PATH`; substitute an absolute path if your client does
not inherit the shell `PATH`.


Tools: `bus_routes`, `bus_stops`, `bus_eta`, `private_bus_routes`,
`private_bus_eta`, `red_minibus_routes`, `red_minibus_route`,
`red_minibus_info`, `bus_stops_near`, `bus_journey`. See
[`SKILL.md`](SKILL.md) for schemas.

## Proxy configuration

All outbound HTTP requests (CLI, MCP stdio, and MCP Streamable HTTP) honor
unified proxy settings. Precedence from highest to lowest:

1. Global CLI flags `--proxy <URL>` and `--no-proxy <LIST>`.
2. `MCP_PROXY` (routes all schemes).
3. Standard environment variables: `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`,
   `SOCKS_PROXY`, and `NO_PROXY` (case-insensitive; uppercase takes precedence
   over lowercase).

Supported proxy schemes: `http://`, `https://`, `socks5://`, `socks5h://`,
`socks4://`, and `socks4a://` (with optional `user:pass@host:port`
credentials). Credentials are always redacted in logs and error messages.

If both `--proxy` and any proxy environment variable are set, or both
`--no-proxy` and `NO_PROXY`/`no_proxy` are set, `hkbus` prints a redacted
warning to `stderr` (never `stdout`, preserving MCP stdio framing) and uses the
CLI value.

```bash
hkbus --proxy socks5h://127.0.0.1:1080 eta kmb 1 "Chuk Yuen"
hkbus --proxy http://user:pass@proxy.example:8080 --no-proxy localhost,127.0.0.1 mcp
MCP_PROXY=http://127.0.0.1:8080 hkbus serve --host 127.0.0.1 --port 8080
```

## Run modes and deployment

| Mode | Start with | Use for |
| --- | --- | --- |
| CLI | `hkbus <command>` | Interactive use and shell scripts |
| JSON | `<command>` with `--json` | `jq`, automation, other programs |
| MCP stdio | `hkbus mcp` | Desktop and CLI MCP clients |
| MCP Streamable HTTP | `hkbus serve --host 127.0.0.1 --port 8080` | Remote or containerized MCP clients (`/mcp` + `/health`) |
| Container | `docker run --rm -i hkbus mcp` / `docker run --rm -p 8080:8080 hkbus serve` | No local Rust toolchain |

### MCP stdio

The default MCP transport runs over stdin/stdout:

```json
{
  "mcpServers": {
    "hongkong-bus-skill": {
      "command": "hkbus",
      "args": ["mcp"]
    }
  }
}
```

If the client does not inherit `PATH`, use the absolute installed path.

### MCP Streamable HTTP

Run the Streamable HTTP server on `/mcp` with an unauthenticated `/health`
endpoint:

```bash
hkbus serve --host 127.0.0.1 --port 8080
hkbus serve --host 0.0.0.0 --port 8080 --api-key "your-secret-key"
MCP_API_KEY="your-secret-key" hkbus serve --host 0.0.0.0 --port 8080
```

- `POST /mcp` accepts JSON-RPC 2.0 requests (`Content-Type: application/json`)
  and returns `200 OK` (or `202 Accepted` for notifications).
- `GET /health` returns `{"status":"ok","service":"hongkong-bus"}`.
- When `--api-key` or `MCP_API_KEY` is set, `/mcp` requires either
  `Authorization: Bearer <key>` or `X-API-Key: <key>`.
- Loopback bindings enforce `Origin` validation to prevent DNS rebinding (set
  `HKBUS_MCP_ALLOW_ANY_ORIGIN=1` to disable).

### Docker and Apple Container

The multi-arch OCI `Dockerfile` builds for both `linux/amd64` and `linux/arm64`
and works with Docker and Apple's `container` runtime:

```bash
docker build -t hkbus .
docker run --rm hkbus --help
docker run --rm -i hkbus mcp                        # stdio MCP
docker run --rm -p 8080:8080 hkbus serve            # Streamable HTTP on :8080
docker run --rm -p 8080:8080 -e MCP_API_KEY=secret hkbus serve
docker compose run --rm stdio                       # stdio through Compose
docker compose up http                              # Streamable HTTP through Compose
```

Apple's `container` runtime uses the same OCI image:

```bash
container build -t hkbus .
container run --rm hkbus --help
container run --rm -i hkbus mcp
container run --rm -p 8080:8080 hkbus serve
container run --rm -p 8080:8080 -e MCP_API_KEY=secret hkbus serve
```

The runtime image contains the release binary and CA certificates, runs as a
non-root user, exposes port `8080` with `HKBUS_MCP_HOST=0.0.0.0`, and defaults
to `--help` so a bare `docker run` is harmless.

### Cloudflare and WASM

There is no Worker or WASM deployment. The binary talks directly to upstream
HTTP APIs over TLS and uses a Tokio runtime; packaging it as a stdio server is
the supported integration. A Worker would need a separate HTTP/JavaScript
adapter and is out of scope for this repo.

### Releases

Pushing a `v*` tag runs the release workflow, which checks the tag against
`Cargo.toml` and `CHANGELOG.md`, builds four targets, smoke-tests native
binaries and publishes:

- `hkbus-<tag>-<target>.tar.gz` for macOS and static Linux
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


## Licence

MIT. Independent project, not affiliated with any operator or the Transport
Department.
