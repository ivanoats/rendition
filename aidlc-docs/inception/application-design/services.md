# Services

Services are logical orchestration boundaries — they describe how components
collaborate to fulfil a business capability. In Rendition's architecture these
are not separate structs but named flows wired in `src/lib.rs` and the handler
functions.

---

## SVC-01 — Asset Delivery Service

**Orchestrated by:** `serve_asset<S>` in `src/api/mod.rs`

**Purpose:** Deliver a (possibly transformed) media asset in response to a CDN
request. Enforces embargoes, uses cached transforms, and sets all required
response headers.

**Flow:**

1. Check the source embargo before content lookup. Return 451 for an active hold or 503 for an unverified path after a failed refresh.
2. For video, select the range and stream through the storage adapter.
3. For images, resolve any named preset and apply explicit URL settings. Check bounds and any visible watermark embargo.
4. Check the resolved image variant in the transform cache. On a miss, read the source and optional watermark, then run the blocking pipeline.
5. Insert the variant if its purge generation is still current. Serve all or part of the encoded representation. Negotiated formats carry `Vary: Accept`.

[Implemented request lifecycle](../../../docs/architecture.md#public-request-lifecycle)


**Components involved:** C-01, C-02, C-03, C-04, C-05, C-06, C-09, C-10

**HTTP contract across Units 5 and 6.** Unit 6 supplies rate limiting, body limits, uniform validation and generic errors.

| Condition | Status |
|---|---|
| Active embargo | 451 Unavailable For Legal Reasons |
| Asset not found | 404 Not Found |
| Invalid params | 400 Bad Request |
| Transform failure | 500 Internal Server Error (generic body) |
| Storage error | 500 Internal Server Error (circuit open → 503) |
| Rate limit exceeded | 429 Too Many Requests + Retry-After |
| Payload too large | 413 Payload Too Large |

---

## SVC-02 — Embargo Management Service

**Orchestrated by:** Admin handlers in `src/admin/mod.rs`

**Purpose:** Allow authenticated admins to create, read, update, and delete
embargo records. Maintain consistency between the durable store and the
in-process enforcer cache.

**Flow — Create embargo:**

```text
1. AuthLayer validates identity → 401/403 if invalid
2. Validate request body (embargo_until in future, valid path) → 400
3. EmbargoStore.get(path) → 409 if already embargoed
4. EmbargoStore.put(record) with audit fields (created_by, created_at)
5. The Redis mutation script appends the audit entry with the record change. The handler invalidates the local decision before replying.
6. Return 201 Created with EmbargoRecord + Surrogate-Key value for CDN purge
```

**Flow — Delete (lift) embargo:**

```text
1. AuthLayer validates identity
2. EmbargoStore.get(path) → 404 if not found
3. EmbargoStore.delete(path)
4. EmbargoEnforcer.invalidate(path)  ← immediate local cache flush
5. The deletion and its audit entry commit together in Redis
6. Return 204 No Content + Surrogate-Key header for operator CDN purge call
```

**Components involved:** C-05, C-08, C-10

---

## SVC-03 — Preset Management Service

**Orchestrated by:** Admin handlers in `src/admin/presets.rs`

**Purpose:** Allow admins to define named transform presets that simplify CDN
URLs and encapsulate approved transform configurations.

**Flow — Create preset:**

```text
1. AuthLayer validates identity
2. Validate preset name (alphanumeric + hyphens, max 64 chars)
3. Validate TransformParams in body (same rules as FR-09)
4. PresetStore.get(name) → 409 if already exists
5. PresetStore.put(NamedPreset { name, params, created_by, created_at })
6. Return 201 Created
```

**Preset resolution in serve_asset (SVC-01 step 3):**

```text
1. If ?preset=<name> present: PresetStore.get(name) → 404 if not found
2. resolve_params(preset, explicit_url_params)
3. Continue pipeline with merged params
```

**Components involved:** C-06, C-08

---

## SVC-04 — Admin Authentication Service

**Orchestrated by:** `AuthLayer` Tower middleware in `src/admin/auth.rs`

**Purpose:** Validate every request to `/admin/*` before it reaches a handler.
Support two modes: OIDC JWT and API key.

**Flow — OIDC mode:**

```text
1. Extract Authorization: Bearer <token> header → 401 if absent
2. JwksCache.validate(token):
   a. Parse JWT header to find key ID (kid)
   b. Look up key in cached JWKS
   c. Verify signature with RS256/ES256 key
   d. Verify expiry, issuer, audience claims
   e. On InvalidSignature: force-refresh JWKS once, retry
3. Extract groups claim, check RENDITION_OIDC_ADMIN_GROUP → 403 if not member
4. Inject AdminIdentity { sub, email, groups } into request extensions
5. Call next handler
```

**Flow — API key mode:**

```text
1. Extract Authorization: Bearer <key> or X-Api-Key: <key> header
2. Compute SHA-256(key)
3. Constant-time compare against RENDITION_ADMIN_API_KEYS hashes → 401 if no match
4. Inject AdminIdentity { sub: "api-key:<hash_prefix>" } into request extensions
5. Call next handler
```

**Components involved:** C-08

---

## SVC-05 — Application Bootstrap Service

**Orchestrated by:** `build_app()` in `src/lib.rs` and `main()` in
`src/main.rs`

**Purpose:** Initialise all components, wire dependencies, and start both TCP
listeners. Ensure fail-fast startup — any misconfiguration or dependency
failure prevents the server from starting.

**Flow:**

1. Initialize tracing and load validated configuration.
2. Build the local or S3 adapter and process-local caches. With a Redis URL, connect the shared pool for embargoes and presets.
3. Build the public router. When admin authentication is configured, build a separate admin router using the same pool and caches.
4. Bind the configured listeners and serve. Unit 7 adds coordinated shutdown and telemetry export.


**Components involved:** C-01 through C-10 (all)

---

## SVC-06 — Cache Purge Service

**Orchestrated by:** `POST /admin/purge` handler in `src/admin/purge.rs`

**Purpose:** Allow admins to invalidate in-process transform cache entries by
asset path, typically after uploading a new version of an asset to storage.

**Flow:**

```text
1. AuthLayer validates identity
2. Parse PurgeRequest { paths: Vec<String> }
3. For each path: TransformCache.invalidate_by_path(path)
4. Optionally: emit Surrogate-Key value for upstream CDN purge integration
5. Return 200 { purged_count }
```

**Note:** This purges only the in-process cache on the receiving pod. In a
multi-pod deployment, the operator must also call the CDN edge purge API using
the `Surrogate-Key` value returned in asset responses. A future enhancement
could broadcast purge events via Redis pub/sub to all pods.

**Components involved:** C-04, C-08
