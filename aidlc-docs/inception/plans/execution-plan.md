# Execution plan

Reviewed 2026-12-11 against the Unit 5 source, integration suites and CI workflow. Rendition is one Rust crate with two HTTP listeners and shared state. Keep the seven units. Units 1–5 provide the service that Unit 6 hardens and Unit 7 deploys.

## Delivery sequence

| Unit | Delivery | Evidence or next verification |
|---|---|---|
| 1. Configuration | Complete. Typed environment settings, defaults and startup validation. | [Configuration tests](../../../tests/config_test.rs) |
| 2. S3 storage | Complete. S3 and local adapters, retries, circuit breaker and storage error handling. | [S3 integration tests](../../../tests/s3_integration.rs) |
| 3. Transform cache | Complete. Bounded process-local cache with canonical keys and hit/miss counters. | [Cache implementation and tests](../../../src/cache.rs) |
| 4. Transform pipeline | Complete. Format negotiation, sharpening, overlays, smart crop, preset resolution, and image and video ranges. | [End-to-end tests](../../../tests/e2e) |
| 5. Embargo and admin API | Complete. Both listeners share the embargo decision cache, Redis stores and transform cache. | [Unit 5 tracker and verification](../../aidlc-state.md), [Redis integration tests](../../../tests/redis_embargo.rs) |
| 6. Middleware | Start with FR-04 on both listeners. Follow with request IDs and tracing, rate limiting, security headers, error and query validation, and the remaining FR-21 origin response headers. | Exercise both successful and early error responses through the routers. Test image cache hits and misses, video, HEAD and range requests. |
| 7. Observability and operations | Instrument the running service, then verify the deployment using those signals. | Probe dependencies during failure, observe shutdown, exercise the container and ingress, and record quality and load results. |

## Changes to the original plan

- **Unit 4 supplies the CDN-facing preset interface.** Unit 5 supplies Redis persistence and authenticated writes. Unit 4 also consumes Unit 2's streaming storage interface. These dependencies belong in the build order.
- **Unit 6 owns the origin response contract for FR-21.** Unit 4 already emits `Vary: Accept` for negotiated images. Unit 5 emits a surrogate key on successful embargo mutations. Public asset tags and configurable public cache control still need implementation and tests. An embargo or an unverified hold must retain `Cache-Control: no-store`.
- **Unit 7 has two milestones.** First connect existing counters and storage health to metrics, traces, readiness and graceful shutdown. Then verify the image, Kubernetes deployment, custom domain, edge purge procedure, audit retention, coverage, dependency audit and performance targets. Keep both in Unit 7 so deployment acceptance exercises the instrumented binary.
- **Carry the remaining FR-10 native-library work into Unit 7.** Unit 2 removed the S3 stubs. The release image and CI should demonstrate the supported libvips minimum and WebP encoder behavior before closing the rest of FR-10.

## Unit 6 acceptance

1. Reject over-limit request bodies with HTTP 413, including streamed bodies, and accept bodies at the configured boundary. Separately enforce the QA-04 size limit on images fetched from storage before transforming them, including watermark inputs. A bodyless GET can still select an oversized image.
2. Correlate responses and structured logs with one request ID, including early errors. Preserve the management audit correlation. Keep credentials and sensitive query data out of logs.
3. Limit public CDN traffic by the configured key. Verify an HTTP 429 and `Retry-After` under load. Use the TCP peer by default and exercise forwarded addresses behind the deployment's trusted proxy.
4. Apply the five FR-06 headers to success and error responses. Check that the range, negotiation and embargo headers survive middleware.
5. Validate transform inputs before storage or libvips work where possible. Keep the documented format and fit fallbacks for direct URLs. Reject unknown format and fit values on admin preset writes. Use a generic 500 response and log the internal error with the request ID.
6. Verify FR-21 tags and cache policy on public media responses, including variants derived from a watermark. Reserve immutable caching for versioned URLs. Check how mutable presets and embargo-eligible media are cached by browsers and shared edges. Denial responses must remain uncacheable.
7. Bound the full request deadline (QA-02) and transform concurrency and queue depth (QA-01 and QA-06). Verify that overload on uncached transforms returns 503 with `Retry-After` and that cache hits still succeed.

## Unit 7 acceptance

| Milestone | Acceptance evidence |
|---|---|
| Service instrumentation and lifecycle | Scrape Prometheus counters and latency metrics, export a request trace, exercise separate liveness and dependency-aware readiness, and drain both listeners on shutdown. Keep the existing `/health` contract during the transition. |
| Deployment and release | Build and run the non-root image, route a custom domain only to the public listener, exercise readiness during a dependency outage, verify canonical URLs and origin tags through the edge, and demonstrate purge propagation across replicas and the CDN. Verify that production permissions and retention protect audit history after a hold expires. |
| Quality and performance | Publish line and branch coverage against the 80% target. Run the dependency audit, validate the libvips floor and codec behavior, and measure the specified P99 workloads. The single-core targets are ≤10 ms for a cache hit, ≤100 ms for JPEG passthrough up to 2 MB and ≤500 ms for a 2–5 MB source resized to 800 px WebP. Verify the ≤5 ms embargo hot path separately, apply and exercise the configured S3 connection limit, and report the four-core throughput targets, peak RSS and cache hit ratio from QA-01 and QA-04. |

The tracker records completion. Inception questionnaires, reverse-engineering reports and per-unit construction plans retain their original decision context. [Project tracker](../../aidlc-state.md) · [Unit definitions](../application-design/unit-of-work.md) · [Requirements](../requirements/requirements.md) · [Runtime architecture](../../../docs/architecture.md)
