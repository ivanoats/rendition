# Components

The [runtime architecture](../../../docs/architecture.md) illustrates how these components interact.

## Overview

Rendition is one Rust crate. The two HTTP listeners share storage and application state. The component identifiers below also appear in the inception design sketches.

## C-01 — Config (`src/config.rs`)

`AppConfig` loads and validates environment settings once at startup. It selects local or S3 storage, configures Redis and each listener, and validates OIDC and service-key settings. `S3Settings` holds the S3 fields and `OidcConfig` holds the identity provider fields.

## C-02 — Storage (`src/storage/`)

`StorageBackend` supports whole-asset reads, existence checks, ranges and streaming through `open_media`. The local adapter reads files. The S3 adapter owns the AWS SDK client, retry policy and circuit breaker. Its health signal feeds Unit 7 readiness. The configured S3 connection limit still needs to be applied and exercised under load.

## C-03 — Transform (`src/transform/`)

The transform module negotiates against Accept, encoder availability and source alpha. Its blocking image pipeline crops, resizes, composites the watermark, rotates, flips, sharpens and encodes, in that order. Unit 6 will bound the number of running and waiting transforms.

## C-04 — Transform Cache (`src/cache.rs`)

`MokaTransformCache` is process-local and bounded by capacity and TTL. `compute_cache_key` hashes the path and canonical resolved parameters, including the selected format. The handler checks source and visible watermark holds before serving a hit. Each purge advances a generation so a transform already in flight cannot restore stale bytes.

## C-05 — Embargo (`src/embargo/`)

`EmbargoEnforcer` uses a bounded Moka cache for both holds and misses. It rechecks the Redis-backed `EmbargoStore` on expiry, including an earlier release deadline. An active hold yields 451. A failed lookup on an unverified path yields 503. Admin writes atomically update the record and append its audit entry, then invalidate the local decision.

## C-06 — Preset (`src/preset/`)

`PresetStore::get` provides the CDN read interface. `RedisPresetStore` also exposes the management operations and shares the embargo store’s Redis pool. The CDN merges the stored parameters with explicit URL overrides before it selects a variant.

## C-07 — CDN API (`src/api/`)

The public listener serves `/health` and `/cdn/*`. The asset handler checks the source embargo before media I/O. Video can stream a single range. Image requests resolve presets and check visible watermarks before variant lookup, then read and transform on a miss. Current responses support ranges, format negotiation and uncacheable embargo denials. Unit 6 adds public surrogate tags and cache policy.

## C-08 — Admin API (`src/admin/`)

The management router binds to a separate configurable address, defaulting to `127.0.0.1:3001`. Bearer authentication accepts a validated OIDC token with the configured group or role, or a configured service key. Authenticated routes manage embargoes and presets. `POST /admin/purge` invalidates local variants by exact source or watermark path.

## C-09 — Middleware (`src/middleware/`)

Unit 6 applies inbound body limits and shared correlation, tracing and security headers to both listeners. Per-IP rate limiting and public asset cache policy belong to the CDN route. Shared outer layers must cover early errors. Existing admin authentication and audit events reuse the request ID.

## C-10 — Observability (`src/observability/`)

The current `src/metrics.rs` records cache hits, misses and embargo rejections in process. The public health endpoint is `/health`. Unit 7 will expose Prometheus metrics, export request traces, split liveness and readiness, and drain both listeners on shutdown.
