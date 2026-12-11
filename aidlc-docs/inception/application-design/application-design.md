# Application Design — Consolidated

This document consolidates the four application design artifacts into a single
reference. See the individual files for full detail.

---

## Architectural Decisions Resolved

| ADR | Decision |
|---|---|
| ADR-0010 | Embargo store: **Redis (ElastiCache)** |
| ADR-0013 | Admin API: **separate `TcpListener` on `127.0.0.1:3001`** |
| ADR-0014 | Config parsing: **`envy` crate** |
| ADR-0015 | Per-IP rate limiting: **`tower-governor`** |
| ADR-0016 | OIDC validation: **`jsonwebtoken` + manual JWKS cache** |
| ADR-0017 | Metrics: **`prometheus` crate** |
| ADR-0018 | HTTP 206 video: **custom `Range` header parsing** |

---

## Component Summary

| ID | Module | Responsibility |
|---|---|---|
| C-01 | `src/config.rs` | Load and validate all `RENDITION_*` env vars into `AppConfig` |
| C-02 | `src/storage/` | `StorageBackend` trait + `LocalStorage` + `S3Storage` with circuit breaker |
| C-03 | `src/transform/` | libvips pipeline, format negotiation, `spawn_blocking` wrapper |
| C-04 | `src/cache.rs` | In-process LRU transform cache (`moka`), SHA-256 cache key |
| C-05 | `src/embargo/` | Embargo data model, `EmbargoStore` trait, `RedisEmbargoStore`, `EmbargoEnforcer` |
| C-06 | `src/preset/` | Named preset store, `PresetStore` trait, `RedisPresetStore`, param merge |
| C-07 | `src/api/` | CDN request handler, `AppState`, full per-request pipeline |
| C-08 | `src/admin/` | Admin router, `AuthLayer` (OIDC + API key), embargo/preset/purge handlers |
| C-09 | `src/middleware/` | Tower layers: RequestId, Trace, RateLimit, SecurityHeaders, Compression |
| C-10 | `src/observability/` | Prometheus metrics, OTEL exporter, `/health/live`, `/health/ready`, `/metrics` |

---

## Implementation map

The [runtime diagrams](../../../docs/architecture.md) show the Unit 5 listeners, cache boundaries and processing order. The suggested C-09 middleware and C-10 observability modules describe the remaining units.

| Area | Current source |
|---|---|
| Configuration, bootstrap and listeners | [config](../../../src/config.rs), [router wiring](../../../src/lib.rs), [binary](../../../src/main.rs) |
| Storage, cache and transforms | [storage](../../../src/storage), [cache](../../../src/cache.rs), [transform pipeline](../../../src/transform) |
| Public delivery | [CDN handler](../../../src/api/mod.rs), [range responses](../../../src/api/ranges.rs) |
| Management | [admin routes and authentication](../../../src/admin), [embargo records and audit](../../../src/embargo), [preset storage](../../../src/preset) |
| Operational signals | [process-local counters](../../../src/metrics.rs), [storage metrics interface](../../../src/storage/mod.rs) |

## Service Summary

| ID | Service | Orchestrator | Key flow |
|---|---|---|---|
| SVC-01 | Asset Delivery | `serve_asset` | source embargo → video stream or preset resolution → watermark check → image cache and transform |
| SVC-02 | Embargo Management | `embargo_handlers` | auth → validate → Redis mutation and audit → invalidate local decision |
| SVC-03 | Preset Management | `preset_handlers` | auth → validate → store → resolve on CDN path |
| SVC-04 | Admin Authentication | `AuthLayer` | JWT validate (JWKS) or API key hash compare → inject identity |
| SVC-05 | Application Bootstrap | `main` / `lib` | config → OTEL → metrics → storage → Redis → cache → routers → listeners |
| SVC-06 | Cache Purge | `purge_handlers` | auth → validate paths → evict local variants → return distinct path count |

---

## Key Trait Boundaries (Ports)

```mermaid
classDiagram
    class StorageBackend {
        <<trait port>>
        +get(path) Asset
        +exists(path) bool
        +get_range(path, range) Asset
        +open_media(path, selection) MediaRead
    }
    class EmbargoStore {
        <<trait port>>
        +get(path) Option~EmbargoRecord~
        +put(record)
        +update(path, update)
        +delete(path)
        +list_active() Vec~EmbargoRecord~
    }
    class PresetStore {
        <<trait port>>
        +get(name) Option~TransformParams~
    }
    class TransformCache {
        <<trait port>>
        +get(key) Option~CachedResponse~
        +put(key, response)
        +invalidate(key)
        +invalidate_by_path(path)
    }

    LocalStorage ..|> StorageBackend
    S3Storage ..|> StorageBackend
    RedisEmbargoStore ..|> EmbargoStore
    RedisPresetStore ..|> PresetStore
    MokaTransformCache ..|> TransformCache
```

---

## Critical Design Constraints

1. **AWS SDK confined to `src/storage/s3.rs`** — zero leakage into API or
   transform layers (ADR-0004 / NFR-06).
2. **libvips confined to `src/transform/`** — callers see only `Vec<u8>`.
3. **Redis client confined to `src/embargo/store.rs` and
   `src/preset/redis_store.rs`** — callers see only traits.
4. **`prometheus` imports confined to `src/observability/`** — all other
   components use `Metrics::record_*()` methods.
5. **Embargoed assets must never enter the transform cache** (FR-14 /
   ADR-0008) — enforced in `serve_asset` by returning 451 before `cache.put`.
6. **Admin components must not be imported by CDN-path components** — the two
   routers share state via `Arc<dyn Trait>` boundaries only.
7. **Configuration is immutable after bootstrap.** Router construction passes the required settings and shared resources to each handler.

---

## Decisions confirmed during construction

| Question | Resolution |
|---|---|
| Redis client and pool | Fred manages a two-client pool shared by the embargo and preset stores. TLS is the default. |
| Release and audit durability | Redis uses absolute millisecond expiry for holds. A management mutation appends its audit entry in the same script. Standalone Redis uses one audit stream and Cluster uses same-slot streams. |
| Rate-limit identity | Unit 1 defaults to `peer_ip`. Unit 6 verifies extraction, proxy trust, and rate-limit responses. |
| Operational readiness | Unit 7 owns the Prometheus endpoint, OTLP, dependency checks, deployment and release tests. |
