# Unit of Work — Story Map

Functional requirements (FR) and quality attributes (QA) mapped to units.
Each item lists the requirement, the component it lands in, and its
acceptance test type.

---

## Unit 1 — Config

| Requirement | Component | Test type |
|---|---|---|
| FR-02: All `RENDITION_*` env vars parsed into typed struct | `AppConfig` | Unit + proptest |
| FR-02: Fail-fast on missing required vars | `AppConfig::validate()` | Unit |
| FR-02: Fail-fast on invalid var values | `envy` + `validate()` | Unit |
| FR-02: S3 fields required only when `RENDITION_STORAGE_BACKEND=s3` | `validate()` cross-field | Unit |
| FR-02: OIDC fields validated when OIDC is configured | `AppConfig::validate()` | Unit |
| NFR-02 (PBT): Valid env var sets always produce valid `AppConfig` | `AppConfig` | Proptest |
| NFR-02 (PBT): Invalid sets always fail with typed error | `AppConfig::load()` | Proptest |

---

## Unit 2 — S3 Storage Backend

| Requirement | Component | Test type |
|---|---|---|
| FR-01: `S3Storage::get` fetches bytes from S3 | `S3Storage` | Integration (LocalStack) |
| FR-01: `S3Storage::exists` uses `HeadObject` (no body) | `S3Storage` | Integration |
| FR-01: S3 endpoint configurable for MinIO / R2 | `S3Settings::s3_endpoint` | Integration |
| FR-01: No AWS SDK types outside `src/storage/s3.rs` | Module boundary | Compile-time |
| FR-10: Replace `todo!()` panics with typed errors | `S3Storage` | Unit |
| QA-02 (reliability): Circuit breaker opens after threshold errors | `CircuitBreaker` | Unit |
| QA-02: Circuit breaker auto-closes after cooldown | `CircuitBreaker` | Unit |
| QA-02: `is_healthy()` reflects circuit state | `CircuitBreaker` | Unit |
| NFR-06: `StorageBackend` trait unchanged by S3 impl | Trait boundary | Compile-time |

---

## Unit 3 — Transform Cache

| Requirement | Component | Test type |
|---|---|---|
| FR-03: Cache transformed outputs to avoid redundant libvips work | `MokaTransformCache` | Integration |
| FR-03: Cache key includes path + full transform params | `compute_cache_key` | Unit + proptest |
| FR-03: Cache bounded by `RENDITION_CACHE_MAX_ENTRIES` (LRU eviction) | `MokaTransformCache` | Unit |
| FR-03: Cache entries expire after `RENDITION_CACHE_TTL_SECONDS` | `MokaTransformCache` | Unit |
| FR-03: Cache safe for concurrent access | `MokaTransformCache` | Unit (threaded) |
| FR-03: Cache hits bypass libvips | `serve_asset` wire-up | Integration |
| FR-03: Cache hit/miss metrics emitted | `Metrics` counters | Unit |
| FR-14: Embargoed responses must not enter cache | `serve_asset` | Integration |
| NFR-02 (PBT): `compute_cache_key` deterministic for same inputs | `compute_cache_key` | Proptest |
| NFR-02 (PBT): Distinct keys for differing params | `compute_cache_key` | Proptest |

---

## Unit 4 — Transform Pipeline Enhancements

| Requirement | Component | Test type |
|---|---|---|
| FR-15: `fmt=auto` selects best format from `Accept` header | `negotiate_format()` | Unit |
| FR-15: `Vary: Accept` set on `fmt=auto` responses | `serve_asset` | Integration |
| FR-15: Accept quality, codec availability and source alpha select the output | `negotiate_format()` | Unit |
| FR-16: `sharp=1` applies default unsharp mask | `apply_blocking` sharpen step | Integration |
| FR-16: `unsharp=r,s,a,t` applies full unsharp mask | `apply_blocking` | Integration |
| FR-16: Sharpening applied after resize, before encode | Pipeline order | Unit |
| FR-17: `layer=path` composites watermark onto source | `apply_blocking` composite step | Integration |
| FR-17: `layer_pos` controls overlay position | `apply_blocking` | Integration |
| FR-17: `layer_opacity` controls blend | `apply_blocking` | Integration |
| FR-18: `?preset=name` expands stored params | `resolve_params()` + `PresetStore` | Integration |
| FR-18: Explicit URL params override preset defaults | `resolve_params()` | Unit |
| FR-19: `fit=smart` uses libvips `smartcrop` | `apply_blocking` resize step | Integration |
| FR-22: `Range: bytes=start-end` returns `206 Partial Content` | `serve_asset` | Integration |
| FR-22: `Accept-Ranges: bytes` on successful image and video responses | `serve_asset` | Integration |
| FR-22: Multi-range request returns `416` | `serve_asset` | Unit |
| FR-22: `S3Storage::get_range` uses S3 native range fetch | `S3Storage` | Integration |
| FR-09: Transform-specific validation, with uniform input checks assigned to Unit 6 | `TransformParams::validate()` | Unit + proptest |
| NFR-02 (PBT): Output dimensions satisfy fit-mode invariants | `apply_blocking` | Proptest |
| NFR-02 (PBT): `fmt=auto` always produces a valid format | `negotiate_format` | Proptest |

---

## Unit 5 — Embargo + Admin API

| Requirement | Component | Test type |
|---|---|---|
| FR-11: `EmbargoRecord` data model with all required fields | `EmbargoRecord` | Unit |
| FR-11: Embargo records persisted in Redis | `RedisEmbargoStore` | Integration (Redis) |
| FR-11: In-process cache with `RENDITION_EMBARGO_CACHE_TTL_SECONDS` | `EmbargoEnforcer` | Unit |
| FR-12: `POST /admin/embargoes` creates embargo | `create_embargo` handler | Integration |
| FR-12: `GET /admin/embargoes` lists active embargoes | `list_embargoes` handler | Integration |
| FR-12: `GET /admin/embargoes/{path}` fetches one | `get_embargo` handler | Integration |
| FR-12: `PUT /admin/embargoes/{path}` updates date/note | `update_embargo` handler | Integration |
| FR-12: `DELETE /admin/embargoes/{path}` lifts embargo | `delete_embargo` handler | Integration |
| FR-12: `POST` on existing path returns `409 Conflict` | `create_embargo` | Integration |
| FR-12: `embargo_until` in past returns `400` | `create_embargo` validation | Unit |
| FR-12: Delete immediately invalidates local cache | `EmbargoEnforcer::invalidate()` | Unit |
| FR-13: OIDC JWT validation via JWKS endpoint | `JwksCache::validate()` | Unit (mock JWKS) |
| FR-13: Group claim check for `RENDITION_OIDC_ADMIN_GROUP` | `AuthLayer` | Unit |
| FR-13: API key SHA-256 comparison | `AuthLayer` | Unit |
| FR-13: Unauthenticated request returns `401` | `AuthLayer` | Integration |
| FR-13: Wrong group returns `403` | `AuthLayer` | Integration |
| FR-13: Separate internal listener, default `127.0.0.1:3001` | `admin_router` binding | Integration |
| FR-14: CDN path checks embargo before any storage I/O | `serve_asset` | Integration |
| FR-14: Active embargo returns `451` with generic body | `serve_asset` | Integration |
| FR-14: `embargo_until` not in `451` response body | `serve_asset` | Integration |
| FR-14: Embargoed responses not cached | `serve_asset` + cache | Integration |
| FR-18: `POST /admin/presets` creates preset | `create_preset` handler | Integration |
| FR-18: `GET /admin/presets` lists presets | `list_presets` handler | Integration |
| FR-18: `PUT /admin/presets/{name}` updates preset | `update_preset` handler | Integration |
| FR-18: `DELETE /admin/presets/{name}` removes preset | `delete_preset` handler | Integration |
| FR-14 (audit): Embargo mutations include actor and request ID | Redis audit stream and structured log | Integration including an audit-write failure |
| NFR-03 (SECURITY-07): API keys stored as SHA-256 hashes only | `AppConfig` + `AuthLayer` | Code review |

---

## Unit 6 — Middleware

| Requirement | Component | Test type |
|---|---|---|
| FR-21: Surrogate keys on public media responses | Origin response headers | Integration across hits, misses and ranges |
| FR-21: Configurable public cache control. Preserve no-store denials. | Origin response headers | Integration on success, 451 and 503 |
| FR-21: Preserve Unit 4's `Vary: Accept` behavior | Response middleware | Regression |
| FR-04: `413` for requests exceeding `RENDITION_MAX_PAYLOAD_BYTES` | Both listener routers | Boundary and streamed-body integration |
| QA-04: Reject oversized source images and watermarks before libvips | Storage reads and transform dispatch | Boundary tests on both adapters |
| QA-01 / QA-06: Bounded transform workers and queue, with 503 and `Retry-After` when full | Transform dispatch | Concurrent hits and misses |
| QA-02: Enforce total request timeout | HTTP middleware | Slow dependency and slow transform tests |
| FR-05: Per-IP rate limiting on `/cdn/*` | `GovernorLayer` | Integration |
| FR-05: `429` + `Retry-After` on breach | `GovernorLayer` | Integration |
| FR-05: Rate limit params configurable | `AppConfig` + middleware wiring | Unit |
| FR-06: `Strict-Transport-Security` on all responses | `SecurityHeadersLayer` | Integration |
| FR-06: `X-Content-Type-Options: nosniff` | `SecurityHeadersLayer` | Integration |
| FR-06: `X-Frame-Options: DENY` | `SecurityHeadersLayer` | Integration |
| FR-06: `Referrer-Policy` | `SecurityHeadersLayer` | Integration |
| FR-06: `Content-Security-Policy: default-src 'none'` | `SecurityHeadersLayer` | Integration |
| FR-07: Every request logged with method, path, status, latency, request ID | `TraceLayer` | Integration |
| FR-07: `X-Request-Id` in response header | `RequestIdLayer` | Integration |
| FR-07: No credentials or PII in logs | Log output | Code review |
| FR-08: `500` body contains no internal details | Error handler | Integration |
| FR-08: Internal details logged server-side with request ID | `tracing` spans | Integration |
| FR-09: `wid` / `hei` ≤ 8192 | `TransformParams::validate()` | Unit |
| FR-09: `qlt` in 1–100 | `TransformParams::validate()` | Unit |
| FR-09: `rotate` one of 0/90/180/270 | `TransformParams::validate()` | Unit |
| FR-09: `crop` four non-negative integers | `TransformParams::validate()` | Unit |
| NFR-03 (SECURITY-04): Security headers on all responses | `SecurityHeadersLayer` | Integration |
| NFR-03 (SECURITY-05): Input validation on all params | `TransformParams::validate()` | Unit + proptest |
| NFR-03 (SECURITY-08): Rate limiting on public endpoints | `GovernorLayer` | Integration |
| NFR-03 (SECURITY-09): Error responses hide internals | Error handler | Integration |

---

## Unit 7 — Observability and Operations

| Requirement | Component | Test type |
|---|---|---|
| NFR-05: `GET /metrics` in Prometheus text format | `metrics_handler` | Integration |
| NFR-05: `rendition_cache_hits_total` counter | `Metrics` | Integration |
| NFR-05: `rendition_cache_misses_total` counter | `Metrics` | Integration |
| NFR-05: `rendition_transform_duration_seconds` histogram | `Metrics` | Integration |
| NFR-05: `rendition_embargo_rejections_total` counter | `Metrics` | Integration |
| NFR-05: `rendition_storage_errors_total` counter | `Metrics` | Integration |
| QA-03: `rendition_circuit_breaker_state{backend}` gauge for closed, open and half-open | `Metrics` | Integration |
| QA-03 (observability): OTLP traces exported per request | `init_otel` + `TraceLayer` | Integration |
| QA-02 (reliability): `GET /health/live` always `200` | `liveness_handler` | Integration |
| QA-02: `GET /health/ready` returns `503` when S3 CB open | `readiness_handler` | Integration |
| QA-02: `GET /health/ready` returns `503` when Redis down | `readiness_handler` | Integration |
| QA-05 (deployability): SIGTERM drains in-flight requests | `main` + `CancellationToken` | Integration |
| FR-20: `RENDITION_PUBLIC_BASE_URL` used in API responses | `AppConfig` + preset list | Unit |
| FR-10: Document and enforce the minimum native libvips and verify WebP encoding | Build, README and release image | CI build and codec test |
| NFR-04 / QA-04: Cache-hit, transform and embargo-check latency targets | Release load tests | Representative workload and reported percentiles |
| NFR-06: Verify adapter boundaries and portable build | Library and release image | Build and architecture review |
| NFR-01: ≥ 80% line/branch coverage | `cargo llvm-cov` | CI gate |
| NFR-07: `cargo-audit` zero high/critical CVEs | `cargo-audit` | CI gate |
| NFR-07: `Cargo.lock` committed | Repository | Convention |
| QA-05 (deployability): Dockerfile multi-stage build | `Dockerfile` | CI (docker build) |
| QA-05: K8s `Deployment` + `Service` + `HPA` manifests | `k8s/` | Review |
| QA-08: Local Redis via Compose and isolated Redis/LocalStack via Testcontainers | Development and CI | Integration |

---

## Reading the coverage map

Rows assign delivery and verification work. Passing status is recorded in the [tracker](../../aidlc-state.md). For the remaining units, release evidence includes HTTP response tests in Unit 6 and measured coverage, latency, audit results and deployment behavior in Unit 7. The [requirements](../requirements/requirements.md#quality-attributes) define QA-01 through QA-09.
