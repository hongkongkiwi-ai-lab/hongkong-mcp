![Hong Kong  /  Dining · Restaurant finder](.github/readme.svg)

# Hong Kong Restaurants

**Search OpenRice for sushi, look up a restaurant licence or see who delivers to your location.**

`hkrestaurant` · Rust CLI and MCP server · [Install](#install) · [CLI](#cli) · [Limits](#limits) · [Agent skill](SKILL.md) · [Hong Kong index](https://github.com/hongkongkiwi-ai-lab/awesome-hongkong)

```sh
hkrestaurant openrice sushi --limit 5
hkrestaurant licences --district "Yau Tsim" --kind General
```

These are independent searches. Match the name and address before associating a listing with a licence.

- **FEHD** — official licensed-restaurant list (name, address, district,
  licence type and expiry)
- **OpenRice** — editorial search with scores, reviews, price bands and open
  status
- **Foodpanda** — nearby delivery vendors with minimum order, fee and ETA

Keeta is **not** supported: it has no public consumer API, only a credentialed
merchant API. This project does not scrape the app.

## Install

**Agent skill** — installs `SKILL.md` and the binary bootstrap script:

```bash
npx skills add hongkongkiwi-ai-lab/hongkong-restaurant-skill
npx skills update        # refresh the installed skill later
```

**Prebuilt binary** — macOS (Intel or Apple silicon) and Linux (x86_64 or
aarch64, static musl), checksum-verified, into `~/.local/bin`:

```bash
curl -fsSL https://raw.githubusercontent.com/hongkongkiwi-ai-lab/hongkong-restaurant-skill/main/scripts/install.sh | HKRESTAURANT_REPO=hongkongkiwi-ai-lab/hongkong-restaurant-skill sh
```

**From source** — Rust 1.89 or newer:

```bash
git clone https://github.com/hongkongkiwi-ai-lab/hongkong-restaurant-skill
cd hongkong-restaurant-skill
cargo install --path . --locked
# or directly from GitHub:
cargo install --git https://github.com/hongkongkiwi-ai-lab/hongkong-restaurant-skill --locked
# or: cargo build --release --locked   # target/release/hkrestaurant
```

Verify:

```console
$ hkrestaurant --version
```

`hkrestaurant update` detects whether the binary came from cargo, the release
installer, a source checkout or Homebrew, and updates with that same
method. `hkrestaurant update --check` only reports.

## CLI

```bash
hkrestaurant licences --query "jade" --limit 5
hkrestaurant licences --district "Yau Tsim" --kind General
hkrestaurant openrice sushi --limit 5
hkrestaurant foodpanda --lat 22.2793 --lng 114.1628
hkrestaurant foodpanda --lat 22.2793 --lng 114.1628 --query sushi
hkrestaurant sources
hkrestaurant mcp
hkrestaurant update --check
```

## MCP

```json
{
  "mcpServers": {
    "hongkong-restaurant": { "command": "hkrestaurant", "args": ["mcp"] }
  }
}
```

Register it with any MCP client:

```bash
npx add-mcp "$(command -v hkrestaurant) mcp" --name hongkong-restaurant -a claude-code -a codex -a cursor -y
claude mcp add hongkong-restaurant -- hkrestaurant mcp
codex mcp add hongkong-restaurant -- hkrestaurant mcp
```

`add-mcp` detects the client configuration files in the current project; add
`-g` for a global install. `$(command -v hkrestaurant)` keeps the entry correct
when the binary is on `PATH`; substitute an absolute path if your client does
not inherit the shell `PATH`.


Tools: `search_restaurant_licences`, `search_openrice`,
`list_foodpanda_vendors`, `list_restaurant_sources`.

## Limits

OpenRice and Foodpanda are undocumented public endpoints, not partner APIs.
They can change or rate-limit without notice and remain subject to their terms.
Foodpanda keyword filtering is client-side over the nearby list. FEHD licences
do not include hygiene grades, menus or opening hours.

## Proxy configuration

All outbound HTTP requests support HTTP, HTTPS, and SOCKS (`http://`, `https://`,
`socks5://`, `socks5h://`, `socks4://`, `socks4a://`, with optional
`user:pass@host:port` credentials).

Precedence (highest to lowest):

1. Global CLI flags `--proxy <URL>` and `--no-proxy <LIST>` — override all
   proxy environment variables.
2. `MCP_PROXY` — routes all schemes.
3. Standard environment variables: `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`,
   `SOCKS_PROXY`, and `NO_PROXY` (uppercase checked before lowercase).

Optional TLS flag: set `MCP_PROXY_INSECURE=1` (or `true`/`yes`) for corporate
TLS-intercepting proxies with self-signed certificates.

When both a CLI flag (`--proxy` or `--no-proxy`) and a corresponding proxy
environment variable are set, a warning listing the overridden variable names is
printed to `stderr` (never `stdout`, so MCP stdio JSON-RPC framing stays intact)
with any embedded proxy credentials redacted as `***`.

```bash
hkrestaurant --proxy socks5h://127.0.0.1:1080 --no-proxy localhost,127.0.0.1 openrice sushi
MCP_PROXY=http://127.0.0.1:8080 hkrestaurant licences --district "Yau Tsim"
```

## Run modes and deployment

| Mode | Start with | Use for |
| --- | --- | --- |
| CLI | `hkrestaurant <command>` | Interactive use and shell scripts |
| JSON | `<command>` with `--json` | `jq`, automation, other programs |
| MCP stdio | `hkrestaurant mcp` | Desktop and CLI MCP clients |
| MCP Streamable HTTP | `hkrestaurant serve` | Networked / containerized MCP clients |
| Container | `docker run --rm -p 8787:8787 hkrestaurant serve` | No local Rust toolchain |

### MCP stdio

The client launches the process and speaks MCP over stdin/stdout:

```json
{
  "mcpServers": {
    "hongkong-restaurant-skill": {
      "command": "hkrestaurant",
      "args": ["mcp"]
    }
  }
}
```

If the client does not inherit `PATH`, use the absolute installed path.

### MCP Streamable HTTP

Serve MCP over HTTP on `/mcp` with a `/health` readiness endpoint:

```bash
hkrestaurant serve --host 127.0.0.1 --port 8787
hkrestaurant serve --host 0.0.0.0 --port 8787 --api-key "$MCP_API_KEY"
```

Environment variables:

- `HKRESTAURANT_HOST` (default `127.0.0.1`, set to `0.0.0.0` in the container image)
- `HKRESTAURANT_PORT` (default `8787`)
- `MCP_API_KEY` — optional key enforced on `/mcp` via `Authorization: Bearer <key>` or `X-API-Key: <key>` (`/health` stays unauthenticated)
- `HKRESTAURANT_ALLOW_ANY_ORIGIN` — set to `1`/`true` to relax loopback `Origin` DNS-rebinding checks when proxied locally (automatically enabled when bound to a non-loopback address)

### Docker and Apple Container

The multi-arch OCI `Dockerfile` builds for both `linux/amd64` and `linux/arm64`
and works with Docker and Apple's `container` runtime:

```bash
docker build -t hkrestaurant .
docker run --rm hkrestaurant --help
docker run --rm -i hkrestaurant mcp                                   # stdio MCP
docker run --rm -p 8787:8787 hkrestaurant serve                       # HTTP MCP on :8787
docker run --rm -p 8787:8787 -e MCP_API_KEY=secret hkrestaurant serve # HTTP MCP with auth
docker compose up http                                                # same, through Compose
```

Apple's `container` runtime uses the same OCI image:

```bash
container build -t hkrestaurant .
container run --rm hkrestaurant --help
container run --rm -i hkrestaurant mcp
container run --rm -p 8787:8787 hkrestaurant serve
```

The runtime image contains the release binary and CA certificates, runs as a
non-root user, exposes port `8787`, and defaults to `--help` so a bare
`docker run` is harmless.

### Releases

Pushing a `v*` tag runs the release workflow, which checks the tag against
`Cargo.toml` and `CHANGELOG.md`, builds four targets, smoke-tests native
binaries and publishes:

- `hkrestaurant-<tag>-<target>.tar.gz` for macOS and static Linux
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

MIT. Data remains subject to FEHD, OpenRice and Foodpanda terms.
