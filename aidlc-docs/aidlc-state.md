# AI-DLC State Tracking

## Project Information
- **Project Type**: Brownfield
- **Start Date**: 2026-04-09T00:00:00Z
- **Current Stage**: CONSTRUCTION - Unit 6 (Middleware) in progress.

## Workspace State
- **Existing Code**: Yes
- **Programming Languages**: Rust
- **Build System**: Cargo (Cargo.toml)
- **Project Structure**: Single binary crate with library modules (src/main.rs, src/lib.rs, src/api/, src/storage/, src/transform/)
- **Reverse Engineering Needed**: Yes
- **Workspace Root**: Rendition repository root

## Code Location Rules
- **Application Code**: Workspace root (NEVER in aidlc-docs/)
- **Documentation**: AI-DLC plans and evidence live in `aidlc-docs/`. Runtime architecture and decision records live in `docs/`.
- **Structure patterns**: See code-generation.md Critical Rules

## Extension Configuration

| Extension              | Enabled | Decided At              |
|------------------------|---------|-------------------------|
| Security Baseline      | Yes     | Requirements Analysis   |
| Property-Based Testing | Yes     | Requirements Analysis   |

## Current delivery plan

Keep the seven units. Unit 6 owns the origin HTTP contract, including the remaining FR-21 headers. Unit 7 verifies telemetry and service lifecycle first, then deployment, CDN integration and release gates. [Execution plan](inception/plans/execution-plan.md) · [Unit dependencies](inception/application-design/unit-of-work-dependency.md) · [Runtime diagrams](../docs/architecture.md)

## Stage Progress

- [x] Workspace Detection - COMPLETED (2026-04-09T00:00:00Z)
- [x] Reverse Engineering - COMPLETED (2026-04-09T00:00:00Z)
  - **Artifacts Location**: aidlc-docs/inception/reverse-engineering/
- [x] Requirements Analysis - COMPLETED (2026-04-09T00:03:00Z)
  - **Artifacts Location**: aidlc-docs/inception/requirements/
- [x] Workflow Planning - COMPLETED (2026-04-09T00:08:00Z)
  - **Artifacts Location**: aidlc-docs/inception/plans/execution-plan.md
- [x] Application Design - COMPLETED (2026-04-09T01:30:00Z)
  - **Artifacts Location**: aidlc-docs/inception/application-design/
- [x] Units Generation - COMPLETED (2026-04-10T00:00:00Z)
  - **Artifacts Location**: aidlc-docs/inception/application-design/ (unit-of-work.md, unit-of-work-dependency.md, unit-of-work-story-map.md)

## Construction Phase Progress

- [x] Unit 1 - Config - COMPLETED (2026-04-10T15:00:00Z)
  - **Code**: src/config.rs, tests/config_test.rs, Cargo.toml, src/lib.rs, src/main.rs
  - **Tests**: 19 passing (16 unit/scenario + 3 proptest invariants)
  - **Total tests**: 82 passing across all suites
- [x] Unit 2 - S3 Storage Backend - COMPLETED (2026-04-11T07:15:00Z)
  - [x] Functional Design - COMPLETED (2026-04-11T05:50:00Z)
    - **Artifacts**: aidlc-docs/construction/s3-storage/functional-design/
  - [x] NFR Requirements - COMPLETED (2026-04-11T06:00:00Z)
    - **Artifacts**: aidlc-docs/construction/s3-storage/nfr-requirements/
    - **ADRs updated**: 0004 (revised for typed errors + get_range)
    - **ADRs added**: 0019 (S3 circuit breaker)
  - [x] NFR Design - COMPLETED (2026-04-11T06:15:00Z)
    - **Artifacts**: aidlc-docs/construction/s3-storage/nfr-design/
    - **Key decisions**: 4-file module split, nested S3Settings in AppConfig,
      StorageMetrics trait stub, tokio::time::pause() for deterministic tests,
      std::sync::Mutex for CircuitBreaker state
    - **ADRs added**: 0020 (nested config groups in AppConfig)
  - [x] Infrastructure Design - COMPLETED (2026-04-11T06:35:00Z)
    - **Artifacts**: aidlc-docs/construction/s3-storage/infrastructure-design/
    - **User directive**: pluggable multi-cloud with AWS happy path
    - **Security closure**: SECURITY-01 at-rest, SECURITY-06 least-priv, SECURITY-07 network, SECURITY-09 public-access all resolved
    - **Multi-cloud boundaries**: L1 (S3-compatible — config only), L2 (new StorageBackend impl — future), L3 (per-cloud ops)
  - [x] Code Generation - COMPLETED (2026-04-11T07:15:00Z)
    - **Artifacts**: aidlc-docs/construction/s3-storage/code/code-summary.md
    - **Files created**: src/storage/{local,circuit_breaker,s3}.rs,
      tests/{s3_integration,circuit_breaker_proptest}.rs
    - **Files modified**: src/storage/mod.rs, src/config.rs, src/lib.rs,
      src/main.rs, src/api/mod.rs, tests/{config_test,api_integration,e2e}.rs,
      Cargo.toml, Cargo.lock, .github/workflows/ci.yml, README.md
    - **Tests**: 122 passing (71 lib + 7 api_integration + 3 circuit_breaker_proptest
      + 29 config + 12 e2e), 9 LocalStack tests gated with #[ignore]
    - **Status**: zero clippy warnings, `cargo fmt` clean, full suite green
- [x] Unit 3 - Transform Cache - COMPLETED (2026-04-11T00:00:00Z)
  - **Code**: src/cache.rs (new), src/metrics.rs (new), src/transform/mod.rs, src/api/mod.rs, src/lib.rs, Cargo.toml
  - **Tests**: 67 lib tests passing (incl. 3 proptest invariants); 105 total across all suites
  - **Clippy**: clean (-D warnings)
  - **Artifacts**: aidlc-docs/construction/transform-cache/
- [x] Unit 4 - Transform Pipeline Enhancements - COMPLETED (2026-12-11)
  - [x] FR-15 - Automatic format negotiation with `fmt=auto`, per-format caching, and `Vary: Accept`.
  - [x] FR-16 - Final-output sharpening with `sharp=1` and `unsharp=radius,sigma,amount,threshold`.
  - [x] FR-17 - Watermark compositing from the source storage backend with five positions and adjustable opacity.
  - [x] FR-18 (CDN) - Resolve named presets before cache lookup and apply explicit URL overrides. The default store is empty.
  - [x] FR-19 - Content-aware smart crop with libvips attention detection, verified on off-center subjects in landscape and portrait images.
  - [x] FR-22 - Stream MP4, WebM, and MOV from local storage or S3. Serve single byte ranges with HTTP 206 and report unsatisfiable ranges with HTTP 416. Image ranges use the final encoded variant.
  - **Verification**: 175 default tests and 11 LocalStack tests passed. FFmpeg sought to 4.25 seconds over HTTP and decoded the same frame as the local MP4. Formatting, Clippy, and the build passed.
- [x] Unit 5 - Embargo + Admin API - COMPLETED (2026-12-11)
  - [x] FR-11 (storage) - Create, read, edit, lift and list exact-path embargo records in Redis. Redis expires each record at its UTC release time.
    - Four Redis integration tests cover concurrent edits, native expiry, reconnects, restart persistence and corrupt records. A three-primary cluster check listed all 150 test records and verified an edit and a lift.
  - [x] FR-11 / FR-14 (CDN) - Cache exact-path hits and misses for the configured TTL and recheck at release time. Enforce HTTP 451 before cached images, visible watermark composites, video, HEAD or range delivery. Failed refreshes preserve active holds and return HTTP 503 for unverified paths.
    - Verification passed for 184 default tests, 6 Redis tests and 11 LocalStack tests. Redis-backed CDN tests covered warm variants, release and extension. Formatting, Clippy and the build passed.
    - PR review added TLS by default for Redis, revalidation of expired replies and a shared failure result for concurrent cache lookups. Regression coverage includes 20 waiters on one failed refresh.
  - [x] FR-12 / FR-13 / FR-14 (management) - Create, inspect, list, update and lift embargoes on the separate admin listener. OIDC group or role checks and hashed service keys authenticate callers. Successful writes append Redis audit entries, emit structured events and invalidate the shared local CDN cache.
    - 190 default tests, 8 Redis tests and 11 LocalStack tests passed. Coverage includes OIDC key rotation, shortening a cached hold and rejecting a mutation when the audit stream is unavailable. A live three-primary Redis Cluster test verified both HTTP listeners and all 12 audit entries across four assets.
  - [x] FR-18 (management) - Persist named presets in Redis and expose authenticated preset CRUD. The CDN resolves the current preset before checking cached variants.
    - 192 default tests, 9 Redis tests and 11 LocalStack tests passed. A live three-primary Redis Cluster test created, listed, updated and deleted 40 presets across all three primaries.
  - [x] SVC-06 - Authenticated cache purge removes variants by source or watermark path on the receiving instance. In-flight transforms cannot repopulate the cache after a purge.
    - 193 default tests, 10 Redis integration tests and 11 LocalStack tests passed. The purge test verified authentication, all-or-nothing path validation, immediate eviction and preservation of unrelated variants. Formatting, Clippy and the build passed.
- [ ] Unit 6 - Middleware - IN PROGRESS
  - [x] FR-04 - Enforce the configured inbound body limit on the public and admin listeners. Reject oversized declared or streamed bodies with 413 before dispatch and accept authenticated JSON at the configured boundary.
    - Router tests cover bodyless routes, missing routes, chunked uploads, the configured limit above Axum’s 2 MiB extractor default, and absence of writes after rejection. Size metadata is checked before authentication. Streamed admin bodies are read after authentication under a total read deadline. CDN tracing covers early body rejections.
  - [x] QA-04 asset size - Check each source image and visible watermark against `RENDITION_MAX_PAYLOAD_BYTES` before transformation. Local and S3 adapters reject oversized metadata and cap the actual read. A rejection returns HTTP 413 with `Cache-Control: no-store`.
    - 201 default tests, 12 LocalStack tests and 11 Redis tests passed. Boundary tests cover exact-limit inputs, oversized source and watermark reads, and a stream that exceeds its reported size.
  - [x] FR-07 - Both listeners reuse a single valid incoming UUID or generate a UUID v4, return it on early errors and successful responses, and emit JSON access records with the route template, method, listener, status and time to response headers. Detached admin writes carry the same request span and Redis audit ID.
    - Verified 202 default tests, 11 Redis tests and 12 LocalStack tests. Live requests to both listeners confirmed response-to-log correlation, audit correlation and redaction. With `RUST_LOG=error`, error records retained the request ID.
  - [ ] Complete rate limiting, security headers, error hardening, uniform transform validation, request deadlines, transform admission limits and public CDN cache headers.
- [ ] Unit 7 - Observability & Ops - PENDING
