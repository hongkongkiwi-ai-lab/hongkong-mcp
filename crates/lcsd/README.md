![Hong Kong  /  Leisure · Pools and beaches](.github/readme.svg)

# Hong Kong Leisure Facilities

**Find an open public pool, check how much capacity is left and look up beach advisories before a swim.**

`hklcsd` · Rust CLI and MCP server · [Install](#install) · [Facilities](#what-you-can-ask-it) · [Data notes](#data-notes) · [Agent skill](SKILL.md) · [Hong Kong index](https://github.com/hongkongkiwi-ai-lab/awesome-hongkong)

No API key, no account. Every command reads an official endpoint: the LCSD
`datagovhk` facility files, data.gov.hk's CKAN API, the CSDI spatial portal, the
EPD beach grading feed and SmartPLAY's live availability.

Sample output

```console
$ hklcsd pools --open
28 pools (28 open) — live as of the fetch

POOL                                         DISTRICT              CAP     IN    FREE  USE%
Kennedy Town Swimming Pool                   Central and Western   364     48     316   13%
Sun Yat Sen Memorial Park Swimming Pool      Central and Western  1041     51     990    5%
Morrison Hill Swimming Pool                  Wan Chai              900     71     829    8%
```

## Install

```sh
HKLCSD_REPO=hongkongkiwi-ai-lab/hongkong-lcsd-skill sh scripts/install.sh          # downloads the release asset for this platform
```

Or build it:

```sh
cargo install --path . --locked
```

Agents should call `scripts/ensure-binary.sh`, which prints one absolute path.

## What you can ask it

| Command | Answers |
|---|---|
| `hklcsd facilities` | Beaches, pools, parks, barbecue sites, dog gardens, tennis courts, pitches, skateparks, playgrounds, fitness rooms, jogging tracks — 53 layers |
| `hklcsd venues` | Official opening hours, phone, fax, email for 629 venues |
| `hklcsd pools` | **Live** occupancy: capacity, bathers, free places, utilisation |
| `hklcsd pool-detail` | Pool depths and dimensions, winter sessions, weekly cleansing weekday |
| `hklcsd beaches` | EPD water quality grade per beach, with advisories called out |
| `hklcsd beach-history` | One beach's year: every sampling date, grade and E. coli count |
| `hklcsd bookings` | Live free SmartPLAY slots for tennis, badminton, basketball, volleyball |
| `hklcsd programmes` | Community programmes with fee, quota, places left, enrolment window |
| `hklcsd attendance` | Yearly visitors per gazetted beach |
| `hklcsd catalogue` | What LCSD datasets data.gov.hk publishes right now |
| `hklcsd layers` | The facility layer codes this build knows |

Add `--json` to any query for machine-readable output, `--lang zh` for Chinese names.

```console
$ hklcsd beaches
ADVISORY — EPD rates these Poor or worse:
  ! Silverstrand Beach — Poor

6 beaches graded Fri, 04 Dec 2026 14:03:01:
```

## MCP & Hosting Modes

Ten tools, all prefixed `hk_lcsd_`. See [SKILL.md](SKILL.md) for the table.

### CLI

```sh
hklcsd pools --open
hklcsd beaches --advisory --json
```

### MCP stdio

```sh
hklcsd mcp        # or standalone binary: hklcsd-mcp
```

### MCP Streamable HTTP

Serves JSON-RPC over Streamable HTTP at `POST /mcp` and a liveness probe at `GET /health`.

```sh
# Bind on localhost (default port 8791)
hklcsd mcp --host 127.0.0.1 --port 8791

# Or pass a combined address
hklcsd mcp --bind 127.0.0.1:8791

# Bind on non-loopback (requires --api-key / MCP_API_KEY / HK_LCSD_MCP_TOKEN)
MCP_API_KEY=your-secret hklcsd mcp --host 0.0.0.0 --port 8791
```

Clients authenticate with either `Authorization: Bearer <key>` or `X-API-Key: <key>`.
`GET /health` always returns `200 OK` with `{"status":"ok","server":"hongkong-lcsd-skill","version":"..."}` without requiring authentication.

### Docker

The multi-arch OCI `Dockerfile` defaults to Streamable HTTP on `0.0.0.0:8791`.

```sh
# Build
docker build -t hklcsd:local .

# Run Streamable HTTP MCP (requires MCP_API_KEY on 0.0.0.0)
docker run --rm -p 8791:8791 -e MCP_API_KEY=your-secret hklcsd:local

# Run CLI one-shot
docker run --rm hklcsd:local pools --open

# Run MCP over stdio
docker run --rm -i hklcsd:local mcp
```

### Apple Container

```sh
# Build
container build -t hklcsd:local .

# Run Streamable HTTP MCP
container run --rm -p 8791:8791 -e MCP_API_KEY=your-secret hklcsd:local

# Run CLI one-shot
container run --rm hklcsd:local pools --open

# Run MCP over stdio
container run --rm -i hklcsd:local mcp
```

## Proxy Configuration

All outbound HTTP requests (CLI, MCP stdio, MCP HTTP, Docker, and Apple Container) support unified proxy configuration for `http://`, `https://`, `socks5://`, `socks5h://`, `socks4://`, and `socks4a://` proxies (with optional `user:pass@` credentials).

Precedence (highest to lowest):

1. Global CLI flags: `--proxy <URL>` and `--no-proxy <LIST>` (comma-separated hosts/domains)
2. `MCP_PROXY` (routes all schemes)
3. Standard environment variables: `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `SOCKS_PROXY`, and `NO_PROXY` (uppercase checked before lowercase)

```sh
# Override environment proxy settings from the CLI
hklcsd --proxy socks5h://127.0.0.1:1080 --no-proxy "localhost,127.0.0.1" pools --open
hklcsd --proxy http://127.0.0.1:8080 mcp --host 127.0.0.1 --port 8791

# Or via environment variables
MCP_PROXY=socks5h://127.0.0.1:1080 hklcsd pools --open
```

If both `--proxy` and any proxy environment variable are set, or both `--no-proxy` and `NO_PROXY`/`no_proxy` are set, the CLI flag wins and a warning listing the overridden variables is printed to `stderr` (never `stdout`, keeping MCP stdio framing intact) with any proxy credentials redacted (`***`).

## Data notes

The interesting parts are documented in [notes/PROTOCOL.md](notes/PROTOCOL.md):
every endpoint, the three payload dialects, the DMS coordinates, the BOMs, and
which of it is undocumented. [notes/CSDI.md](notes/CSDI.md) lists the 64 LCSD
spatial dataset ids for the CSDI file API and OGC WFS.

Two limits worth repeating:

- Pool occupancy is scraped from an HTML table LCSD refreshes every 60 seconds.
  There is no JSON API for it. If LCSD changes the layout, the command fails with a
  clear message rather than returning stale or empty data.
- The EPD beach feed lists only beaches graded Fair or above plus advisories, so a
  beach missing from it is not necessarily closed.

## Development

```sh
just check       # fmt, clippy -D warnings, tests
just test        # offline only — every parser is fixture-driven
just live        # smoke the live endpoints
```

Parsers are pure and tested against fixtures captured from the real endpoints, so
`cargo test` makes no network calls.

## Licence and attribution

MIT. Facility, venue, booking and attendance data © Leisure and Cultural Services
Department, HKSAR Government, via data.gov.hk. Beach water quality © Environmental
Protection Department.

Unofficial project; not affiliated with the LCSD, the EPD or the HKSAR Government.
