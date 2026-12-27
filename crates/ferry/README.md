![Hong Kong  /  Transport · Ferry departures](.github/readme.svg)

# Hong Kong Ferries

**Compare the Central–Cheung Chau timetable with the latest Sun Ferry arrival estimates.**

`hkferry` · Rust CLI and MCP server · [Install](#install) · [Routes](#routes) · [MCP](#mcp) · [Agent skill](SKILL.md) · [Hong Kong index](https://github.com/hongkongkiwi-ai-lab/awesome-hongkong)

```sh
hkferry timetable sunferry CECC
hkferry eta sunferry CECC --json
```

`CECC` is the route code. Keep scheduled sailings separate from live estimates when planning a connection.

`hkferry` reads public data from Hong Kong & Kowloon Ferry (HKKF) and Sun Ferry without an API key.

## Install

**Agent skill** — installs `SKILL.md` and the binary bootstrap script:

```bash
npx skills add hongkongkiwi-ai-lab/hongkong-ferry-skill
npx skills update        # refresh the installed skill later
```

**Prebuilt binary** — macOS (Intel or Apple silicon) and Linux (x86_64 or
aarch64, static musl), checksum-verified, into `~/.local/bin`:

```bash
curl -fsSL https://raw.githubusercontent.com/hongkongkiwi-ai-lab/hongkong-ferry-skill/main/scripts/install.sh | HKFERRY_REPO=hongkongkiwi-ai-lab/hongkong-ferry-skill sh
```

**From source** — Rust 1.89 or newer:

```bash
git clone https://github.com/hongkongkiwi-ai-lab/hongkong-ferry-skill
cd hongkong-ferry-skill
cargo install --path . --locked
# or directly from GitHub:
cargo install --git https://github.com/hongkongkiwi-ai-lab/hongkong-ferry-skill --locked
# or: cargo build --release --locked   # target/release/hkferry
```

Verify:

```console
$ hkferry --version
```

`hkferry update` detects whether the binary came from cargo, the release
installer, a source checkout or Homebrew, and updates with that same
method. `hkferry update --check` only reports.

## CLI

```bash
hkferry routes
hkferry routes --operator hkkf
hkferry eta hkkf 2
hkferry eta hkkf 2 --direction inbound
hkferry eta sunferry CECC --json
hkferry timetable hkkf 1 --direction outbound
hkferry timetable sunferry CECC
hkferry mcp
hkferry update --check
```

## Routes

| Operator | Routes |
| --- | --- |
| HKKF | Central–Sok Kwu Wan, Central–Yung Shue Wan, Central–Peng Chau, Peng Chau–Hei Ling Chau |
| Sun Ferry | Central–Cheung Chau, Central–Mui Wo, North Point–Hung Hom, North Point–Kowloon City |

## MCP

```json
{
  "mcpServers": {
    "hongkong-ferry": { "command": "hkferry", "args": ["mcp"] }
  }
}
```

Register it with any MCP client:

```bash
npx add-mcp "$(command -v hkferry) mcp" --name hongkong-ferry -a claude-code -a codex -a cursor -y
claude mcp add hongkong-ferry -- hkferry mcp
codex mcp add hongkong-ferry -- hkferry mcp
```

`add-mcp` detects the client configuration files in the current project; add
`-g` for a global install. `$(command -v hkferry)` keeps the entry correct
when the binary is on `PATH`; substitute an absolute path if your client does
not inherit the shell `PATH`.


Tools: `list_ferry_routes`, `get_ferry_eta`, `get_ferry_timetable`.

## Limits

Live ETA is a prediction and can lag special arrangements. Star Ferry, Fortune
Ferry and the Discovery Bay / Park Island ferries are not included. Timetable
remarks are operator text; read the operator notice for a disruption.

## Run modes and deployment

| Mode | Start with | Use for |
| --- | --- | --- |
| CLI | `hkferry <command>` | Interactive use and shell scripts |
| JSON | `<command>` with `--json` | `jq`, automation, other programs |
| MCP stdio | `hkferry mcp` | Desktop and CLI MCP clients |
| MCP Streamable HTTP | `hkferry serve --host 127.0.0.1 --port 8080` | Remote or containerised MCP clients (`/mcp` + `/health`) |
| Container | `docker run --rm -i hkferry mcp` | Docker or Apple Container without a local Rust toolchain |

### Proxy configuration

All outbound HTTP requests support unified HTTP, HTTPS, and SOCKS5 (`socks5://`, `socks5h://`, `socks4://`, `socks4a://`) proxies across CLI, MCP stdio, MCP Streamable HTTP, Docker, and Apple Container.

Precedence (highest first):
1. Global CLI flags: `--proxy <URL>` and `--no-proxy <LIST>` (comma-separated bypass list).
2. `MCP_PROXY` (routes all schemes).
3. Standard environment variables: `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `SOCKS_PROXY`, and `NO_PROXY` (uppercase checked before lowercase).

If both `--proxy` and any proxy environment variable are set, or both `--no-proxy` and `NO_PROXY`/`no_proxy` are set, the CLI flag wins and a warning with redacted credentials is printed to `stderr` (never `stdout`, preserving MCP stdio JSON-RPC framing).

```bash
hkferry --proxy socks5h://127.0.0.1:1080 routes
hkferry --proxy http://user:pass@proxy.example:8080 --no-proxy localhost,127.0.0.1 mcp
MCP_PROXY=socks5h://127.0.0.1:1080 hkferry serve --host 127.0.0.1 --port 8080
```

### MCP stdio and Streamable HTTP

**Stdio** (local MCP clients):

```json
{
  "mcpServers": {
    "hongkong-ferry-skill": {
      "command": "hkferry",
      "args": ["mcp"]
    }
  }
}
```

If the client does not inherit `PATH`, use the absolute installed path.

**Streamable HTTP** (`/mcp` and `/health`):

```bash
hkferry serve --host 127.0.0.1 --port 8080
# With optional API key (checked via Authorization: Bearer <key> or X-API-Key: <key>):
MCP_API_KEY=your-secret hkferry serve --host 0.0.0.0 --port 8080
```

Environment variables `HKFERRY_HOST`, `HKFERRY_PORT`, and `MCP_API_KEY` configure the same options. When bound to a loopback address, `/mcp` enforces DNS-rebinding `Origin` checks; `/health` remains open for liveness probes.

### Docker and Apple Container

```bash
docker build -t hkferry .
docker run --rm hkferry --help
docker run --rm -i hkferry mcp                                  # stdio MCP
docker run --rm -p 8080:8080 -e MCP_API_KEY=secret hkferry serve --host 0.0.0.0 --port 8080
docker compose run --rm stdio                                   # stdio via Compose
docker compose up http                                          # Streamable HTTP via Compose
```

Apple's `container` runtime uses the same multi-arch OCI image:

```bash
container build -t hkferry .
container run --rm hkferry --help
container run --rm -i hkferry mcp
container run --rm -p 8080:8080 -e MCP_API_KEY=secret hkferry serve --host 0.0.0.0 --port 8080
```

The runtime image contains the release binary and CA certificates, runs as a
non-root user, exposes port `8080`, and defaults to `--help` so a bare
`docker run` is harmless.

### Cloudflare and WASM

There is no Worker, Cloudflare Container, or WASM deployment. The binary talks directly to upstream
HTTP APIs over TLS and uses a Tokio runtime; CLI, MCP stdio, MCP Streamable HTTP, Docker, and Apple Container are the supported modes.

### Releases

Pushing a `v*` tag runs the release workflow, which checks the tag against
`Cargo.toml` and `CHANGELOG.md`, builds four targets, smoke-tests native
binaries and publishes:

- `hkferry-<tag>-<target>.tar.gz` for macOS and static Linux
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

MIT. Ferry data remains subject to the operators' terms and DATA.GOV.HK terms.
