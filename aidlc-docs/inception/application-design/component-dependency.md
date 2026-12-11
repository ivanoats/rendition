# Component Dependencies

## Runtime dependencies through Unit 5

```mermaid
flowchart LR
    Bootstrap["Validated configuration and router construction"] --> Public["CDN handler"]
    Bootstrap --> Admin["Authenticated admin router"]
    Public --> Enforcer["Embargo decision cache"]
    Admin -->|invalidate| Enforcer
    Enforcer --> Holds["Embargo store"]
    Admin -->|write and audit| Holds
    Public -->|resolve| Presets["Preset store"]
    Admin -->|manage| Presets
    Holds --> Pool["Shared Redis pool"]
    Presets --> Pool
    Public --> Cache["Transform cache"]
    Admin -->|purge| Cache
    Public --> Storage["Local or S3 storage"]
    Public --> Pipeline["Transform pipeline"]
    Public --> Metrics["In-process counters"]
```

Unit 6 wraps the listener routers. Unit 7 connects metrics, probes and traces to their operational consumers. [Dependency and delivery plan](unit-of-work-dependency.md)

## Communication Patterns

### In-Process Synchronous (function call / trait method)

All component interactions within a single request are in-process function calls.
There are no message queues, channels, or RPCs between components at runtime.

| Caller | Callee | Pattern |
|---|---|---|
| `serve_asset` | `EmbargoEnforcer` | `async fn check()` — awaited |
| `serve_asset` | `TransformCache` | sync `get()` / `put()` — moka is thread-safe |
| `serve_asset` | `StorageBackend` | `async fn get()` — awaited |
| `serve_asset` | `transform::apply()` | `tokio::spawn_blocking` — offloads to thread pool |
| `serve_asset` | `PresetStore` | `async fn get()` — awaited only if `?preset=` present |
| Admin handlers | `EmbargoStore` | `async fn put/delete/list` — awaited |
| Admin handlers | `EmbargoEnforcer` | sync `invalidate()` — in-process HashMap |

### External I/O

| Component | External System | Protocol | Sync model |
|---|---|---|---|
| `S3Storage` | Amazon S3 | HTTPS / AWS SDK | async |
| `RedisEmbargoStore` | Redis / ElastiCache | TCP / RESP | async (`fred`) |
| `RedisPresetStore` | Redis / ElastiCache | TCP / RESP | async (`fred`) |
| `JwksCache` | OIDC Provider (JWKS URL) | HTTPS / `reqwest` | async (cached) |
| `OtelExporter` | OTEL Collector | gRPC / OTLP | async (background) |
| Prometheus scraper | `GET /metrics` | HTTP | sync (text render) |

---

## Data flow on a CDN request

The request first checks the source embargo. Video goes to the storage streaming adapter. Images resolve any preset and check any visible watermark before looking in the transform cache. A cache miss reads the needed assets, runs the transform, and conditionally publishes the result. [CDN request diagram](../../../docs/architecture.md#public-request-lifecycle)

## Coupling Constraints

These rules are enforced by module visibility (`pub(crate)`, `pub(super)`) and
the hexagonal architecture principle (ADR-0004):

1. **No AWS SDK types outside `src/storage/s3.rs`** — `Asset` is the only type
   that crosses the storage boundary.
2. **No libvips types outside `src/transform/`** — callers see only `Vec<u8>`
   and `&'static str`.
3. **No Redis types outside `src/embargo/store.rs` and
   `src/preset/redis_store.rs`** — callers interact via `EmbargoStore` and
   `PresetStore` traits.
4. **No `prometheus` imports outside `src/observability/`** — other components
   call `Metrics::record_*()` methods.
5. **`AppConfig` is read-only after startup** — validated once and its settings passed to the routers.
6. **Admin components must not be imported by CDN-path components** — admin
   code lives only in `src/admin/`; CDN code must not depend on it.
