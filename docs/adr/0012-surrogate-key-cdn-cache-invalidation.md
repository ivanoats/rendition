# ADR-0012: Surrogate-Key Headers for CDN Cache Invalidation

## Status

Accepted

## Context

When an admin lifts or updates an embargo, or when a source asset is updated in
storage, the CDN edge cache may hold stale transformed versions of that asset.
Invalidating stale cached content efficiently is a critical operational requirement
for a media CDN serving embargoed or time-sensitive retail assets.

CDN cache invalidation strategies:

- **URL-based purge** — purge a specific URL (e.g.
  `GET /cdn/hero.jpg?wid=800&fmt=webp`). Requires enumerating every cached URL
  variant (every combination of `wid`, `hei`, `fmt`, etc.) — impractical for assets
  with many transform variants.
- **Wildcard / prefix purge** — purge all URLs matching a prefix. Supported by some
  CDNs (Fastly, Cloudflare) but not standardised across providers.
- **Surrogate-Key / Cache-Tag purge** — tag every response with a key representing the
  logical asset; purge all variants with a single API call using that key. Supported
  by Fastly (`Surrogate-Key`), Varnish (`Surrogate-Key`), Cloudflare (`Cache-Tag`),
  and Akamai (`Edge-Cache-Tag`).

The `Surrogate-Key` / Cache-Tag approach allows purging all cached variants of
`hero.jpg` — regardless of transform parameters — with a single API call. This is
the industry-standard pattern used by Cloudinary, Imgix, and Fastly customers.

## Decision

Emit a `Surrogate-Key` header on all CDN responses, valued as the logical asset path.

```
Surrogate-Key: asset:campaigns/aw26/hero.jpg
```

- The header name `Surrogate-Key` is used for Fastly/Varnish compatibility. Operators
  targeting Cloudflare MUST remap it to `Cache-Tag` at the CDN layer (Cloudflare
  does not support `Surrogate-Key` directly but accepts `Cache-Tag` with equivalent
  semantics).
- Multiple keys MAY be space-separated (e.g. `asset:hero.jpg collection:aw26`) for
  group invalidation. The `collection` key is derived from the first path segment.
- Operators use the affected keys to issue a purge through the configured CDN. The deployment must establish how operators identify copies affected by a preset change or a newly restricted source or watermark.
- `Surrogate-Key` headers MUST NOT be forwarded to end clients (stripped at the CDN
  edge or by the Nginx/Kubernetes Ingress).

## Implementation through Unit 5

Embargo mutations return the key in a response header. `POST /admin/purge` evicts the receiving instance’s variants. The operator issues the edge purge. Public response tags and cache policy are tracked in Unit 6 and exercised against the deployment in Unit 7.

## Consequences

**Benefits:**

- A single purge operation invalidates all cached transform variants of an asset
  (all combinations of `wid`, `hei`, `fmt`, etc.) without enumerating them.
- An operator can invalidate tagged edge entries before their TTL expires. The time until a new hold takes effect at each edge depends on purge propagation. A CDN purge cannot recall a browser-cached response.
- Fastly, Varnish, and Cloudflare (via Cache-Tag) all support this pattern natively.
  CloudFront deployments need a path-based invalidation strategy.
- Low overhead: a single string header added to every response.

**Drawbacks:**

- CDN purge is a separate operational step — Rendition emits the key; the operator
  must integrate purge API calls into their tooling in addition to purging local transform caches. This is a deliberate separation of concerns (Rendition does not need CDN
  credentials).
- CloudFront does not natively support `Surrogate-Key` / `Cache-Tag`. CloudFront
  users must implement invalidation via path-based wildcards
  (`/cdn/campaigns/aw26/hero.jpg*`) or use CloudFront Functions to map keys.
