# Rendition architecture

This view describes the Unit 5 origin. The last two diagrams show the planned middleware and deployment. Use the [execution plan](../aidlc-docs/inception/plans/execution-plan.md) for delivery order and the [tracker](../aidlc-docs/aidlc-state.md) for completion evidence.

## System context and listeners

```mermaid
flowchart LR
    Client["Media client"] --> Edge["Operator's CDN"]
    Edge --> Public["Public listener<br/>GET or HEAD /cdn/* and GET /health"]
    Operator["Admin or service client"] --> Admin["Internal listener<br/>/admin/embargoes, /admin/presets, /admin/purge"]
    Admin -->|OIDC discovery and signing keys| IdP["Configured identity provider"]
    Admin -->|holds, audit entries and presets| Redis[(Redis)]
    Public -->|holds and named presets| Redis
    Public --> Media["Local filesystem or S3-compatible storage"]
```

The binary validates configuration before binding. The internal listener defaults to `127.0.0.1:3001` and starts when admin authentication is configured with Redis. Without Redis, the public listener can serve media with embargo enforcement disabled and an empty default preset store. Redis connections require TLS by default. [Router construction](../src/lib.rs) · [Process entry point](../src/main.rs)

## Components inside one process

```mermaid
flowchart TD
    Public["CDN router"] --> Check["EmbargoEnforcer"]
    Public --> Presets["PresetStore read interface"]
    Public --> Images["Image transform handler"]
    Public --> Video["Video range handler"]
    Video --> Storage["StorageBackend"]
    Images --> Storage
    Images --> Cache["Moka transform cache"]
    Images --> Vips["libvips on blocking workers"]
    Admin["Admin router"] --> Auth["Bearer authentication"]
    Auth --> Manage["Embargo and preset handlers"]
    Auth --> Purge["Purge handler"]
    Purge --> Cache
    Manage -->|invalidate local decision| Check
    Check --> Holds["RedisEmbargoStore"]
    Presets --> RP["RedisPresetStore"]
    Manage --> Holds
    Manage --> RP
    Holds --> Pool["Shared Redis pool"]
    RP --> Pool
```

Admin JWTs use cached signing keys, issuer, audience, expiration and group or role membership. Service keys use a constant-time comparison against configured SHA-256 digests. Both listeners return a correlation UUID, including early errors and unmatched routes. A shared Tower trace layer records the route template, listener, method, response status and latency to response headers as JSON on stdout. The admin audit uses the same ID. Atomic counters record cache hits, misses and embargo rejections. Unit 7 will expose metrics and dependency-aware probes. [Admin authentication](../src/admin/auth.rs) · [OIDC validation](../src/admin/oidc.rs) · [Counters](../src/metrics.rs)

## Public request lifecycle

```mermaid
flowchart TD
    Request["GET or HEAD"] --> SourceCheck{"Source embargo decision"}
    SourceCheck -->|active| Block["451 · no-store"]
    SourceCheck -->|unverified after failed lookup| Unavailable["503 · no-store"]
    SourceCheck -->|clear| Type{"Media type"}
    Type -->|video| Range["Open full or ranged media stream"]
    Type -->|image| Resolve["Resolve named preset and URL overrides"]
    Resolve --> Layer{"Visible watermark?"}
    Layer -->|yes| Mark["Check watermark embargo"]
    Mark -->|active| Block
    Mark -->|unverified| Unavailable
    Mark -->|clear| Lookup["Negotiate format and look up variant"]
    Layer -->|no| Lookup
    Lookup -->|hit| Image["Serve full image or selected bytes"]
    Lookup -->|miss| Read["Read source and optional watermark"]
    Read --> Transform["Transform and encode"]
    Transform --> Put["Cache if purge generation is current"]
    Put --> Image
```

An active hold returns the plain-text body `asset unavailable` on GET. Holds and misses are cached per path. At the cached release time Rendition rechecks Redis for an extension. A failed refresh preserves an active hold and denies delivery of an unverified path. Creating, editing or lifting a hold invalidates the local decision before the admin response. Other replicas recheck within their TTL. Edge copies require operator-managed invalidation. [Enforcer](../src/embargo/enforcer.rs) · [CDN handler](../src/api/mod.rs)

Video can stream a single range from disk or from an S3 ranged GET. For images, offsets refer to the final encoded bytes. Both paths support 206 and unsatisfiable ranges return 416. `fmt=auto` uses the client's Accept header and available encoders, with `Vary: Accept` on negotiated image responses. Public surrogate keys and configurable public cache control are remaining Unit 6 work. [Range handling](../src/api/ranges.rs) · [Storage interfaces](../src/storage/mod.rs)

## Admin mutations and cache scope

```mermaid
sequenceDiagram
    participant A as Admin client
    participant H as Authenticated admin router
    participant R as Redis
    participant E as Local embargo cache
    A->>H: POST /admin/embargoes with path and release time
    H->>R: Atomically append audit entry and create record
    R-->>H: Mutation outcome
    H->>E: Invalidate path decision
    H-->>A: 201 with record, request ID and Surrogate-Key header
```

The Redis script applies create, edit and lift with their audit entry. Audit records include actor, request ID and before/after state and survive the hold's expiry. Clustered deployments co-locate each record and its audit stream in one hash slot. A failed audit append prevents the mutation. A lost reply also triggers local invalidation. [Redis mutation script](../src/embargo/mutate.lua)

Named presets persist under `preset:<name>` and resolve before variant lookup. Authenticated `POST /admin/purge` evicts entries using a listed path as source or watermark. A purge generation prevents an in-flight transform from repopulating the cache with pre-purge bytes. It acts on the receiving process. [Preset store](../src/preset/redis_store.rs) · [Transform cache](../src/cache.rs)

## Image processing order

```mermaid
flowchart LR
    Decode --> Crop["Explicit crop"] --> Resize["Resize and fit<br/>including smart crop"]
    Resize --> Overlay["Composite visible watermark"]
    Overlay --> Rotate --> Flip --> Sharpen --> Encode
```

The blocking pipeline applies the requested operations in this order. Cache keys include resolved transform parameters. Alpha-sensitive negotiation can reuse a variant when its source alpha metadata matches. [Transform implementation](../src/transform/mod.rs)

## Middleware planned for Unit 6

```mermaid
flowchart TD
    Public["CDN listener"] --> PublicOuter["Request ID, trace and security headers"]
    Private["Admin listener"] --> AdminOuter["Request ID, trace and security headers"]
    PublicOuter --> PublicLimit["Inbound body limit"]
    AdminOuter --> AdminLimit["Check declared and minimum body size"]
    PublicLimit --> Route{"Public route"}
    Route -->|/cdn/*| Rate["Per-IP rate limit"] --> Asset["Validate, serve media and apply cache policy"]
    Route -->|/health| Health["Health handler"]
    AdminLimit --> Auth["Verify bearer and authorize"] --> Body["Bound and time the body read"] --> AdminRoutes["Management routes"]
```

Request correlation and tracing wrap early rejections on both listeners. Unit 6 will add the shared security headers. The public asset policy preserves media ranges, negotiation and `no-store` denials. The internal listener keeps authentication and audit correlation. Both listeners enforce the inbound body limit and time streamed reads. On an image cache miss, the local or S3 adapter checks each source and visible watermark against the same byte limit before libvips runs. The full request deadline and limits on concurrent and queued transforms remain planned. [Unit 6 acceptance criteria](../aidlc-docs/inception/plans/execution-plan.md#unit-6-acceptance)

## Deployment topology planned for Unit 7

This is the release target. The repository currently provides Redis Compose configuration and uses Testcontainers for LocalStack. The image, manifests, split probes, exporter and autoscaling verification belong to Unit 7.

```mermaid
flowchart LR
    Browser["Media client"] --> Edge["CDN edge<br/>consume purge tags"]
    Edge --> Ingress["Public ingress and TLS"] --> Service["CDN service"]
    Private["Private admin client"] --> AdminSvc["Internal admin service<br/>restricted by network policy"]
    Service --> CDN["Public listener on pod port 3000"]
    AdminSvc --> Admin["Admin listener on private pod port 3001"]
    CDN --> S3["S3-compatible storage"]
    CDN --> Redis[(Redis)]
    Admin --> Redis
    Kubelet["Kubelet"] -->|liveness and readiness| CDN
    Prom["Prometheus"] -->|scrape metrics| CDN
    CDN -.->|OTLP| Collector["Telemetry collector"]
```

- **Admin access.** Keep the loopback default for a same-pod client or port-forward. A ClusterIP service needs a pod-reachable internal bind address and restricted ingress to that port. Public ingress routes only to the CDN service.
- **Cache and embargo propagation.** Each replica has its own transform and embargo decision caches. Rehearse an embargo change and local purge across replicas and an already-warm CDN edge. The edge must receive the origin's tags before stripping them from client responses.
- **Rollouts and scaling.** Verify dependency-aware readiness, liveness, graceful draining and resource settings with multiple replicas. Use measured CPU, cache and latency signals to validate scaling. Keep metrics and probes reachable by their intended consumers.

## ADR Quick Reference

| ADR | Decision | Status |
|---|---|---|
| [0001](adr/0001-rust-as-runtime.md) | Rust as the primary runtime | Accepted |
| [0002](adr/0002-axum-http-framework.md) | Axum as the HTTP framework | Accepted |
| [0003](adr/0003-libvips-image-processing.md) | libvips for image processing | Accepted |
| [0004](adr/0004-pluggable-storage-backends.md) | Pluggable storage via trait abstraction | Accepted |
| [0005](adr/0005-scene7-url-compatibility.md) | Scene7-compatible URL parameter naming | Accepted |
| [0006](adr/0006-library-binary-crate-split.md) | Split into library + binary crates | Accepted |
| [0007](adr/0007-oidc-sso-admin-authentication.md) | OIDC / SSO for admin authentication | Accepted |
| [0008](adr/0008-http-451-for-embargoed-assets.md) | HTTP 451 for embargoed assets | Accepted |
| [0009](adr/0009-lru-transform-cache.md) | In-process LRU transform cache (`moka`) | Accepted |
| [0010](adr/0010-embargo-store-backend.md) | Embargo store — Redis (ElastiCache) | Accepted |
| [0011](adr/0011-automatic-format-negotiation.md) | `fmt=auto` via Accept header | Accepted |
| [0012](adr/0012-surrogate-key-cdn-cache-invalidation.md) | Surrogate-Key CDN cache invalidation | Accepted |
| [0013](adr/0013-admin-api-dual-port-listener.md) | Admin API on separate port `127.0.0.1:3001` | Accepted |
| [0014](adr/0014-envy-configuration-parsing.md) | `envy` for environment variable config | Accepted |
| [0015](adr/0015-tower-governor-rate-limiting.md) | `tower-governor` GCRA per-IP rate limiting | Accepted |
| [0016](adr/0016-jsonwebtoken-oidc-validation.md) | `jsonwebtoken` + JWKS cache for OIDC | Accepted |
| [0017](adr/0017-prometheus-metrics-crate.md) | `prometheus` crate for metrics | Accepted |
| [0018](adr/0018-http-206-custom-range-parsing.md) | Custom `Range` parsing for HTTP 206 video | Accepted |
