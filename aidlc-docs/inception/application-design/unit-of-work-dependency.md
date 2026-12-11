# Unit of work dependencies

Arrows identify the producer of an interface or behavior needed for integration. Config underlies every unit. The diagram omits transitive arrows.

```mermaid
flowchart LR
    U1["1 · Config"] --> U2["2 · S3 storage"]
    U1 --> U3["3 · Transform cache"]
    U2 -->|media reads and ranges| U4["4 · Transform pipeline"]
    U3 -->|variant cache| U4
    U4 -->|preset reads and CDN request path| U5["5 · Embargo and admin"]
    U3 -->|path invalidation| U5
    U5 -->|public and admin routers| U6["6 · Middleware"]
    U6 -->|HTTP and tracing contracts| U7A["7 · Service instrumentation"]
    U2 -->|storage health and breaker state| U7A
    U5 -->|Redis health and mutation correlation| U7A
    U7A --> U7B["7 · Deployment verification"]
```

| Producer | Interface | Consumer |
|---|---|---|
| Unit 1 | Validated `AppConfig`, public and internal bind addresses | Router construction, backend initialization, middleware and deployment |
| Unit 2 | `StorageBackend` reads and S3 breaker health | Unit 4 streams media through `open_media`. Unit 7 uses health for readiness. |
| Unit 3 | `TransformCache`, canonical keys and process-local counters | Unit 4 caches resolved variants. Unit 5 purges by source or watermark. Unit 7 exports counters. |
| Unit 4 | `PresetStore::get`, resolved transforms, single-range delivery and `Vary: Accept` | Unit 5 supplies the Redis adapter and enforces embargoes before media delivery. Unit 6 preserves response semantics. |
| Unit 5 | Separately constructed public and admin routers, Redis-backed holds and presets, generation-aware cache purge | Unit 6 applies shared and route-specific middleware. Unit 7 verifies isolation, dependency readiness and multi-instance operation. |
| Unit 6 | Request ID, tracing, limits, validation, error and cache headers | Unit 7 correlates telemetry and verifies the contract behind an actual proxy and CDN. |

Unit 6 can develop individual layers with a small test router. Its exit tests use the integrated public and admin listeners. Unit 7 can develop instrumentation before deployment work and can use the resulting metrics for load and scaling tests.

[Delivery plan](../plans/execution-plan.md) · [Implementation and planned deployment](../../../docs/architecture.md)
