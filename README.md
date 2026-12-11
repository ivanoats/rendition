# Rendition

![Rendition — open source enterprise media CDN](https://github.com/user-attachments/assets/76328afc-bfcc-4e60-a1cb-4be9b577209e)

[![Build](https://github.com/ivanoats/rendition/actions/workflows/ci.yml/badge.svg)](https://github.com/ivanoats/rendition/actions)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust 1.78+](https://img.shields.io/badge/rust-1.78%2B-orange.svg)](https://www.rust-lang.org/)

**Open-source, self-hosted media CDN. Scene7-compatible. Built in Rust.**

---

## The Problem

Adobe Scene7 / Dynamic Media powers the image pipelines of many of the world's
largest retailers. It is also a six-figure annual contract, a proprietary URL
scheme, and a deployment model that sits entirely outside the cloud-native
infrastructure you have spent years building.

Modern SaaS alternatives — Cloudinary, Imgix, ImageKit — are genuinely excellent.
But at 100 million+ monthly image requests, usage-based pricing scales with your
success in the wrong direction. And every one of them is still someone else's
infrastructure, someone else's uptime, someone else's data agreement.

## The Solution

Rendition is a self-hosted media CDN origin server. You deploy it on your own
infrastructure, behind any CDN edge (CloudFront, Fastly, Cloudflare). It reads
from your existing S3 bucket. Your Scene7 URLs keep working — Rendition uses the
same parameter names. The vendor contract goes away. The CDN bill reflects only
what you actually cache.

```text
https://images.example.com/cdn/products/shoe.jpg?wid=800&fmt=auto&qlt=85
```

That is a real Rendition URL. If it looks like a Scene7 URL, that is the point.

---

## Features

### Image transformation

- Resize (`wid`, `hei`) with five fit modes: `constrain`, `crop`, `stretch`,
  `fill`, `smart` (content-aware focal-point crop via libvips)
- Format conversion: `webp`, `avif`, `jpeg`, `png`, and `auto` (picks the best
  format the client accepts via the `Accept` header)
- Quality tuning (`qlt`), pre-resize crop (`crop`), rotation (`rotate`),
  flip (`flip`)
- Unsharp mask (`unsharp`) and one-shot sharpening (`sharp=1`)
- Watermark / compositing (`layer`, `layer_pos`, `layer_opacity`)
- Named transform preset resolution (`?preset=thumbnail`) with per-request overrides

### Delivery

- Scene7-compatible URL parameter names — migrate with a DNS change
- Automatic format negotiation (`fmt=auto`) with `Vary: Accept` so CDN edges
  cache format variants correctly
- `Surrogate-Key: asset:{path}` on every response for targeted CDN cache purge
- Video passthrough with byte-range support (`HTTP 206`) for HTML5 `<video>`
  seeking
- Per-IP GCRA rate limiting with `429 Too Many Requests` + `Retry-After`
- Full HTTP security header set (HSTS, CSP, `X-Content-Type-Options`,
  `X-Frame-Options`)

### Operations

- Pluggable storage backends: Amazon S3 (with circuit breaker) or local
  filesystem for development. S3-compatible stores (MinIO, Cloudflare R2,
  Wasabi, Backblaze B2, DigitalOcean Spaces) work via
  `RENDITION_S3_ENDPOINT` — no code changes needed
- In-process LRU transform cache (`moka`) — configurable capacity and TTL;
  SHA-256 cache keys
- Redis-backed embargoes with HTTP 451 enforcement for images, watermark layers,
  and video on the CDN
- Authenticated embargo management on a separate internal port (`127.0.0.1:3001`) — OIDC SSO
  (Okta, Azure AD, Google Workspace) or SHA-256 API key authentication
- Prometheus `/metrics` endpoint and OpenTelemetry OTLP traces
- Split health probes: `/health/live` (always 200) and `/health/ready`
  (checks S3 circuit breaker and Redis reachability)
- Kubernetes-ready: Dockerfile, HPA on CPU + cache-miss rate, graceful shutdown

---

## Quick Start

### Prerequisites

- Rust 1.78+ — `rustup update stable`
- libvips 8.x — `brew install vips` (macOS) or `apt install libvips-dev` (Linux)
- An `assets/` directory with some images, or an S3 bucket

### Run locally

```bash
git clone https://github.com/ivanoats/rendition
cd rendition
mkdir -p assets
cp /path/to/some/image.jpg assets/
RUST_LOG=info cargo run
```

The CDN server starts on <http://localhost:3000>.

```bash
# Health check
curl http://localhost:3000/health/live
# {"status":"ok"}

# Serve and transform an image
curl -o out.webp "http://localhost:3000/cdn/image.jpg?wid=400&fmt=webp&qlt=80"
```

### Run with Docker

```bash
docker build -t rendition .
docker run -p 3000:3000 -v $(pwd)/assets:/assets \
  -e RENDITION_ASSETS_PATH=/assets \
  rendition
```

### Run tests

```bash
cargo test
# With coverage
cargo llvm-cov --open
```

---

## URL Transform API

```text
GET /cdn/{asset_path}?param=value&…
```

All parameters are optional. Unknown values fall back to documented defaults.

### Resize

| Parameter | Values | Default | Description |
|---|---|---|---|
| `wid` | 1–8192 by default | original | Output width in pixels |
| `hei` | 1–8192 by default | original | Output height in pixels |
| `fit` | `constrain` `crop` `stretch` `fill` `smart` | `constrain` | How to fit into the requested dimensions |

For a square thumbnail, use `/cdn/runway/look-12.jpg?wid=200&hei=200&fit=smart`.
Rendition uses the libvips attention detector to place the crop around visually
prominent detail, then scales it to 200 × 200. An explicit `crop=x,y,w,h`
limits the area searched. `fit=crop` centers the same-sized box geometrically.
Both modes can enlarge a crop to fill the box. With just `wid` or `hei`, the
image shrinks proportionally when needed. With neither, it keeps its size.

`fit=constrain`, the default, fits the whole image inside the box. Widths and
heights outside the configured range return HTTP 400, including values inherited
from presets.

### Format and quality

| Parameter | Values | Default | Description |
|---|---|---|---|
| `fmt` | `jpeg` `webp` `avif` `png` `auto` | Source format when supported | Use `auto` to negotiate the output format from `Accept`. |
| `qlt` | 1–100 | `85` | Quality for lossy formats |

`fmt=auto` honors the client's quality weights. For equal weights, Rendition
prefers AVIF, then WebP, then PNG for sources with an alpha channel, then JPEG.
AVIF and WebP require an explicit media type in `Accept` and an available
encoder. With a missing or wildcard-only header, opaque images use JPEG and
images with alpha use PNG. If no eligible format is acceptable, Rendition
returns HTTP 406. Negotiated responses include `Vary: Accept` on cache hits
and misses.

### Crop, rotate, flip

| Parameter | Values | Default | Description |
|---|---|---|---|
| `crop` | `x,y,w,h` | — | Pre-resize crop rectangle (non-negative integers, `w`/`h` > 0) |
| `rotate` | `0` `90` `180` `270` | `0` | Clockwise rotation |
| `flip` | `h` `v` `hv` | — | Horizontal, vertical, or both |

### Sharpening

| Parameter | Values | Description |
|---|---|---|
| `sharp` | `0` or `1` | Enable the default mask with `sharp=1`, equivalent to `unsharp=0,0.5,3,2`. Defaults to off. |
| `unsharp` | `radius,sigma,amount,threshold` | Apply a custom mask. Takes precedence when both parameters are present. |

For example, `/cdn/photo.jpg?wid=800&unsharp=3,1.5,1,2` sharpens the
resized image immediately before encoding. Radius is a whole number from 1 to
100 output pixels on either side of the pixel being sharpened. A radius of 0 lets libvips choose
the kernel size. Sigma controls the Gaussian blur width in pixels (0.000001–10).
Threshold is the minimum contrast in CIELAB lightness units. Amount controls
how strongly contrast above that threshold is amplified. Both accept values
from 0 to 1,000,000. An amount of 0 disables sharpening.
The alpha channel is preserved. Invalid settings return HTTP 400.

### Watermark / compositing

| Parameter | Values | Description |
|---|---|---|
| `layer` | relative asset path | Overlay image, relative to the root of the source asset’s storage backend |
| `layer_pos` | `center` `topleft` `topright` `bottomleft` `bottomright` | Placement on the resized image. Defaults to `center`. |
| `layer_opacity` | integer 0–100 | Percentage of the overlay’s own opacity. Defaults to `100`. A value of `0` skips the overlay. |

For example, this request places a logo at the bottom right of an 800-pixel-wide image.

```text
/cdn/products/boot.jpg?wid=800&layer=brand/logo.png&layer_pos=bottomright&layer_opacity=60
```

Rendition draws the overlay at its native size after crop and resize. Any part
outside the canvas is clipped. Rotation, flipping, and sharpening then apply to
the composite. Invalid layer settings return HTTP 400. A missing visible
overlay returns HTTP 404.

### Presets

| Parameter | Values | Description |
|---|---|---|
| `preset` | 1–64 ASCII letters, digits, or hyphens | Load named transform defaults before format negotiation and cache lookup. |

Given a `thumbnail` preset with `wid=300&hei=300&fit=crop&fmt=auto`,
`/cdn/products/boot.jpg?preset=thumbnail&wid=200` produces a 200 × 300 crop
in a format the client accepts. Equivalent explicit URLs share the cached image.
Watermark options can be overridden individually. An explicit `sharp=0` also
disables a preset’s custom unsharp mask.

The CDN loads named presets from Redis when `RENDITION_REDIS_URL` is set.
Without Redis, its default store is empty. Applications can inject a store with
`build_app_with_presets`. Unknown names return HTTP 404,
invalid names return HTTP 400, and a store failure returns HTTP 503.

---

## HTTP byte-range delivery

`GET /cdn/videos/show.mp4` streams the original file. MP4, WebM, and MOV
use `video/mp4`, `video/webm`, and `video/quicktime` respectively. Image
transforms and presets apply only to image requests.

For a 4096-byte file, a request with `Range: bytes=0-1023` returns HTTP 206,
`Content-Range: bytes 0-1023/4096`, and exactly 1024 bytes. Open-ended
(`bytes=1024-`) and suffix (`bytes=-512`) requests are also supported.
An end beyond the file is clipped. A malformed, unsatisfiable, or multiple
byte range returns HTTP 416 with `Content-Range: bytes */4096`.

Successful video and image responses advertise `Accept-Ranges: bytes`.
Image offsets refer to the encoded result of the URL’s transforms and format
negotiation. A regular GET returns the full representation with HTTP 200.
HEAD returns the full response headers and an empty body. Requests with
`If-Range` receive the full representation because the CDN currently emits
no matching validator.

## Request IDs and access logs

Both listeners return `X-Request-Id` on success and error responses. Send one UUID to correlate a request with an upstream service. Rendition normalizes valid UUIDs to hyphenated form and generates a UUID v4 for missing, malformed or duplicate values.

Rendition writes JSON logs to stdout. Each `rendition::http` response event records the status and `latency_us` through response headers. Its request span identifies the listener, method, matched route template and request ID. Unmatched routes use `<unmatched>`. This keeps asset names, query strings and credentials out of access records. Set `RUST_LOG` to control verbosity.

## Embargo storage

Set `RENDITION_REDIS_URL` to enable embargo enforcement on the CDN. Rendition
connects at startup. With the URL unset it logs a warning and serves assets
with embargo enforcement disabled. Each Redis key `embargo:<asset_path>` holds
a JSON record and expires at its UTC release time.

The CDN checks the requested asset and any visible watermark before accessing
storage or returning cached bytes. An active hold returns HTTP 451 with
`Cache-Control: no-store` and the body `asset unavailable`. HEAD returns the
same status with an empty body. Set `RENDITION_EMBARGO_INFO_URL` to include a
public policy link on 451 responses.

Each instance caches both active holds and misses for up to 30 seconds by
default. It checks Redis again at a cached release time so an extension takes
effect before serving the asset. On a failed refresh, a known active hold still
returns 451. An unverified path returns 503, and the next request retries.
Changes made directly in Redis can take up to the configured TTL to take effect
at the origin. An upstream CDN with a previously cached copy also needs a purge
when a new embargo begins.

Run `docker compose up -d redis` to start a local Redis instance at
`redis://127.0.0.1:6379` with append-only persistence on a named volume.
Set `RENDITION_REDIS_ALLOW_PLAINTEXT=true` to use this development instance.
Use `rediss://` or `rediss-cluster://` for TLS connections.
Run `cargo test --locked --test redis_embargo -- --ignored` to exercise the
adapter with isolated Redis containers.

## Admin API

Set `RENDITION_REDIS_URL` and configure at least one authentication mode to
start the admin listener. It binds to `RENDITION_ADMIN_BIND_ADDR`, which
defaults to `127.0.0.1:3001`. The CDN listener serves public media.

Send credentials in the `Authorization: Bearer <token>` header.

- For OIDC, configure an HTTPS issuer, audience and admin group. Rendition
  discovers the issuer's signing keys, refreshes them periodically and on key
  rotation, and checks the signature, expiry, issuer, audience and membership
  in the required group or role.
- For service clients, configure a comma-separated list of 64-character
  hexadecimal SHA-256 digests in `RENDITION_ADMIN_API_KEYS`. Clients send the
  original key. Audit records identify each service key by a digest prefix.
- Missing or invalid credentials return HTTP 401. A valid OIDC token without
  the configured group or role returns HTTP 403.

### Embargo endpoints

```text
POST   /admin/embargoes              Create an embargo
GET    /admin/embargoes              List active embargoes
GET    /admin/embargoes/{path}       Get embargo for a path
PUT    /admin/embargoes/{path}       Update embargo date or note
DELETE /admin/embargoes/{path}       Lift an embargo immediately
```

Create accepts an exact relative `asset_path`, a future RFC 3339
`embargo_until`, and an optional `note`. A successful create returns 201.
Update accepts a new deadline or note. Omitting the note preserves it and
sending JSON null clears it. A duplicate create returns 409, a missing record
returns 404, and a successful lift returns 204.

Every successful mutation invalidates that instance's CDN embargo cache before
responding and returns a `Surrogate-Key` for upstream purges. Other instances
refresh within their configured TTL.

Admin writes require Redis 7 or newer. A single Redis script appends the action,
actor, request ID, path, and before/after records to an audit stream and changes
the embargo. The stream ID supplies the Redis timestamp. The stream survives
embargo expiry and lifting. Standalone Redis uses `embargo-audit`. Cluster mode
uses streams named `embargo-audit:{tag}` in the records' hash slots. The API
exposes no audit edit or deletion routes. Configure Redis persistence, backup
and retention for the audit history. Each mutation also emits a structured
`rendition::audit` event with fingerprints of its asset and actor. The Redis audit retains their original values. The response carries the correlation UUID in
`X-Request-Id`.

### Preset endpoints

```text
POST   /admin/presets                Create a named preset
GET    /admin/presets                List all presets
GET    /admin/presets/{name}         Get a preset
PUT    /admin/presets/{name}         Update a preset
DELETE /admin/presets/{name}         Delete a preset
```

Create a preset on the admin listener with this JSON body.

```json
{"name":"thumbnail","params":{"wid":300,"hei":300,"fit":"crop","fmt":"auto"}}
```

Use it at `/cdn/product.jpg?preset=thumbnail`. The `params` object uses the
CDN query parameter names and accepts numbers or strings. Saving a preset with an unknown format or fit mode returns HTTP 400. PUT takes
`{"params":{...}}` and replaces the complete parameter set while preserving
the creator and creation time. Duplicate names return 409 and missing names
return 404. Presets persist in Redis under `preset:<name>`. Each CDN request
resolves the current definition before it checks the image cache.

### Cache purge

```text
POST   /admin/purge                  Invalidate in-process cache by path list
```

Send `{"paths":["products/boot.jpg","brand/logo.png"]}` to the admin listener.
The response `{"purged_count":2}` counts distinct paths requested. The purge
covers cached images that use a listed path as their source or watermark.
Transforms already in progress can finish their responses, but cannot refill
the cache with pre-purge data. Call each serving instance to purge its local
cache and use your CDN provider to purge edge copies.

---

## Configuration

All configuration is via environment variables. The server fails fast at startup
with a clear error if required variables are missing.

| Variable | Default | Description |
|---|---|---|
| `RENDITION_BIND_ADDR` | `0.0.0.0:3000` | CDN listener address |
| `RENDITION_ADMIN_BIND_ADDR` | `127.0.0.1:3001` | Admin API listener address |
| `RENDITION_STORAGE_BACKEND` | `local` | `local` or `s3` |
| `RENDITION_ASSETS_PATH` | `./assets` | Root path for local storage |
| `RENDITION_S3_BUCKET` | — | S3 bucket name (required when backend is `s3`) |
| `RENDITION_S3_REGION` | — | AWS region |
| `RENDITION_S3_ENDPOINT` | — | Custom endpoint for S3-compatible stores (MinIO, R2) — must be `https://` unless the insecure flag is set |
| `RENDITION_S3_PREFIX` | `""` | Key prefix within the bucket |
| `RENDITION_S3_MAX_CONNECTIONS` | `100` | HTTP connection pool size to S3 |
| `RENDITION_S3_TIMEOUT_MS` | `5000` | Per-attempt S3 call timeout |
| `RENDITION_S3_MAX_RETRIES` | `3` | Max retry attempts for transient S3 failures |
| `RENDITION_S3_RETRY_BASE_MS` | `50` | Base delay for full-jitter retry backoff |
| `RENDITION_S3_CB_THRESHOLD` | `5` | Consecutive failures before the circuit breaker opens |
| `RENDITION_S3_CB_COOLDOWN_SECS` | `30` | Circuit breaker cooldown before a half-open probe |
| `RENDITION_S3_ALLOW_INSECURE_ENDPOINT` | `false` | Permit `http://` S3 endpoints — LocalStack tests only, **never set in production** |
| `RENDITION_LOCAL_TIMEOUT_MS` | `2000` | Local filesystem read timeout |
| `RENDITION_CACHE_MAX_ENTRIES` | `1000` | Max transform cache entries (LRU eviction) |
| `RENDITION_CACHE_TTL_SECONDS` | `3600` | Cache entry TTL |
| `RENDITION_MAX_PAYLOAD_BYTES` | `52428800` | Maximum inbound request body on either listener, and maximum stored bytes per source image or visible watermark (50 MiB each). Exceeding a limit returns HTTP 413. Video passthrough streams independently. |
| `RENDITION_REQUEST_TIMEOUT_MS` | `30000` | Total time allowed to read an inbound body. Incomplete uploads receive HTTP 408. |
| `RENDITION_MAX_DIMENSION` | `8192` | Maximum requested width or height in pixels |
| `RENDITION_RATE_LIMIT_RPS` | `100` | Per-IP requests per second |
| `RENDITION_RATE_LIMIT_BURST` | `200` | Per-IP burst capacity |
| `RENDITION_RATE_LIMIT_KEY` | `peer_ip` | `peer_ip` or `x_forwarded_for` |
| `RENDITION_CACHE_CONTROL_PUBLIC` | `public, max-age=31536000, immutable` | CDN `Cache-Control` header value |
| `RENDITION_PUBLIC_BASE_URL` | — | Base URL for canonical asset URLs in API responses |
| `RENDITION_REDIS_URL` | — | Redis connection URL that enables CDN embargo enforcement |
| `RENDITION_REDIS_ALLOW_PLAINTEXT` | `false` | Allow plaintext Redis transport in local development |
| `RENDITION_EMBARGO_CACHE_TTL_SECONDS` | `30` | In-process embargo lookup TTL in seconds. Use `0` to refresh on every request |
| `RENDITION_EMBARGO_INFO_URL` | — | Public HTTP(S) policy page for the optional `rel="blocked-by"` link |
| `RENDITION_OIDC_ISSUER` | — | OIDC issuer URL (e.g. `https://company.okta.com/oauth2/default`) |
| `RENDITION_OIDC_AUDIENCE` | — | OIDC audience (e.g. `rendition-admin`) |
| `RENDITION_OIDC_ADMIN_GROUP` | — | Required group claim for admin access |
| `RENDITION_ADMIN_API_KEYS` | — | Comma-separated SHA-256-hashed API keys |
| `RENDITION_OTEL_ENDPOINT` | — | OTLP collector endpoint (e.g. `http://collector:4317`) |
| `RUST_LOG` | `info` | Log level (`error` `warn` `info` `debug` `trace`) |

---

## Architecture

Rendition is a single Rust binary with a hexagonal (ports and adapters)
architecture. AWS SDK, Redis, and libvips are each confined to their own adapter
module and never leak into the API or transform layers.

```text
src/
├── config.rs          — typed env-var configuration (envy)
├── storage/           — StorageBackend trait + LocalStorage + S3Storage
├── transform/         — libvips pipeline, format negotiation, spawn_blocking
├── cache.rs           — in-process LRU (moka), SHA-256 cache keys
├── embargo/           — EmbargoEnforcer, EmbargoStore trait, RedisEmbargoStore
├── preset/            — PresetStore trait, RedisPresetStore
├── api/               — CDN request handler, AppState
├── admin/             — admin router, AuthLayer, JwksCache, CRUD handlers
├── middleware/        — Tower layers: RequestId, Trace, RateLimit, SecurityHeaders
└── observability/     — Prometheus metrics, OTEL exporter, health probes
```

- [`docs/architecture.md`](docs/architecture.md) — C4 diagrams (context,
  container, component), sequence diagrams, middleware stack, deployment topology
- [`docs/adr/`](docs/adr/) — 18 Architecture Decision Records covering every
  significant technical choice

---

## Scene7 / Dynamic Media Migration

Rendition uses the same URL parameter names as Scene7 by design. For most
implementations, migration is:

1. Deploy Rendition pointing at your existing asset S3 bucket
2. Update your CDN origin from the Scene7 hostname to your Rendition hostname
3. Done — existing `wid`, `hei`, `fit`, `fmt`, `qlt`, `crop`, `rotate`, `flip`
   parameters work without changes

Scene7 features not yet in Rendition: full video transcoding / HLS / DASH,
image templates with data-driven text, spin sets, eCatalogs. These are noted
as known gaps in the architecture documentation.

---

## Contributing

Contributions are welcome. Rendition follows standard open-source conventions:

1. **Open an issue** before starting significant work — alignment saves time
2. **Fork, branch, PR** — branch names like `feat/smart-crop` or `fix/s3-retry`
3. **Tests required** — new behaviour needs unit or integration test coverage;
   property-based tests (`proptest`) for pure functions
4. **Security issues** — please disclose privately via GitHub Security Advisories,
   not public issues

### Development setup

```bash
# Install libvips
brew install vips          # macOS
apt install libvips-dev    # Ubuntu / Debian

# Run the test suite
cargo test

# Run with debug logging
RUST_LOG=debug RENDITION_ASSETS_PATH=./assets cargo run

# Lint and format
cargo clippy -- -D warnings
cargo fmt --check

# Check for dependency vulnerabilities
cargo audit
```

---

## License

MIT — see [LICENSE](LICENSE).

---

## Get Involved

If Rendition solves a problem you recognise, the most useful things you can do:

- **Star the repo** — it helps others find the project
- **Open an issue** describing your use case or a gap you hit
- **Submit a PR** — the [good first issue](https://github.com/ivanoats/rendition/issues?q=label%3A%22good+first+issue%22)
  label is a good starting point
- **Spread the word** — if your team is evaluating Scene7 alternatives,
  Rendition is worth a look
