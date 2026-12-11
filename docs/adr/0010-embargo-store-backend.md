# ADR-0010: Embargo Store Backend Selection

## Status

Accepted — resolved in Application Design (2026-04-09)

## Context

The embargo feature (FR-11) requires durable storage for embargo records that survives
process restarts and is consistent across all instances of Rendition running in a
Kubernetes deployment. Three candidates were evaluated:

| Store | Latency | Durability | Operational overhead | TTL native |
|---|---|---|---|---|
| **Redis** | < 1 ms | Configurable (AOF/RDB) | Moderate (HA needs Sentinel or Cluster) | Yes |
| **Amazon DynamoDB** | 1–5 ms | Fully managed, multi-AZ | Low (serverless) | Yes (TTL attribute) |
| **PostgreSQL** | 1–5 ms | ACID, WAL | Moderate (needs RDS or self-managed) | No (via cron job) |

The embargo check fires on every CDN request (hot path). Embargo records are few
(hundreds to thousands), written infrequently, but read on every request.

Constraints:

- The embargo check must complete in < 5 ms P99 (to meet the ≤ 10 ms cache-hit
  latency target when the in-process embargo cache misses).
- The store must be reachable from within the Kubernetes cluster.
- Adding a new infrastructure dependency should be justified by clear need.

## Decision

**Redis (Amazon ElastiCache, Redis OSS).**

Embargo records and named presets (FR-18) are stored as JSON strings under namespaced
keys (`embargo:<path>`, `preset:<name>`). Embargo records use absolute millisecond expiry with `SET … PXAT`. Presets persist until deleted. Fred supplies the shared Redis connection pool.

Key implementation details:

- ElastiCache cluster mode with at least one replica for HA.
- The `EmbargoStore` trait (`get`, `put`, `delete`, `list_active`) remains
  backend-agnostic. `RedisEmbargoStore` is the v1 implementation.
- A `docker-compose.yml` Redis service is provided for local development.
- The in-process read-through cache (FR-11, 30 s TTL) absorbs CDN-path hot reads;
  Redis is queried on cold misses, expired decisions and at a cached release time. Admin reads and writes also use Redis.

DynamoDB was rejected because it couples the embargo store to AWS, reducing
cloud portability (QA-06). PostgreSQL was rejected because its query power is
not needed in v1 and TTL management adds operational complexity.

## Consequences

- `src/embargo/store.rs` — `RedisEmbargoStore` implements `EmbargoStore` trait.
- `Cargo.toml` — `fred` provides standalone and Redis Cluster support.
- `docker-compose.yml` — Redis service for local development. CI provisions Redis with Testcontainers.
- Kubernetes manifests — ElastiCache endpoint referenced via `RENDITION_REDIS_URL`
  environment variable.
- Operators not on AWS may substitute any Redis-compatible store (Upstash,
  Valkey, Redis Cloud) by setting `RENDITION_REDIS_URL`.
