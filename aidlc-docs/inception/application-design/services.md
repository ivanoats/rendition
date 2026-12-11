# Services

The following flows describe the two listeners through Unit 5. The component IDs correspond to the application design.

## SVC-01 — Asset Delivery Service

The public router handles GET and HEAD on the CDN path.

1. Check the source embargo before reading media. Return 451 for an active hold or 503 when the decision cannot be verified after a failed lookup.
2. For video, select the range and stream through the storage adapter.
3. For images, resolve a named preset and apply explicit URL settings. Check dimensions and the embargo on any visible watermark.
4. Look up the resolved variant. On a miss, read the source and optional watermark, then run the blocking transform.
5. Publish the variant if the purge generation is still current. Serve the full representation or the selected range. Negotiated images carry `Vary: Accept`.

Unit 6 extends this flow with HTTP limits, uniform input validation, request correlation and public cache headers. [Implemented request lifecycle](../../../docs/architecture.md#public-request-lifecycle)

## SVC-02 — Embargo Management Service

The authenticated handlers in `src/admin/mod.rs` pass an `AuditActor` containing the identity and request ID to each Redis mutation.

| Request | Audited store operation | Redis decision and successful response |
|---|---|---|
| Create | `create_record(&record, Some(&actor))` | Validate the path and deadline. The Redis script checks for a conflicting record, appends the audit entry and stores the new record with its expiry. An existing record returns 409. Success returns 201 and the record. |
| Edit | `edit_record(&path, edit, Some(&actor))` | Compare the expected record before appending the audit entry and replacing the record. Success returns 200 and the updated record. |
| Lift | `lift_record(&path, Some(&actor))` | The Redis script checks that the record exists, appends the audit entry and deletes the record. A missing record returns 404. Success returns 204. |

The handler invalidates the local embargo decision after the Redis operation and before replying. It also invalidates on an uncertain outcome, since Redis may have committed a write whose reply was lost. Successful mutations emit a structured audit log and a `Surrogate-Key` response header for operator-managed edge purges.

## SVC-03 — Preset Management Service

Authenticated preset routes use `RedisPresetStore`. On create, the store validates the name and parameters, attaches the actor and creation time and writes to Redis with `SET NX`. Success returns 201. An existing name returns 409. Admin writes reject unknown formats and fit modes.

On the CDN path, `PresetStore::get` supplies the stored defaults. A missing preset returns 404 and a failed lookup returns 503. Explicit URL parameters override the stored values before the variant is selected.

## SVC-04 — Admin Authentication Service

The authorization middleware in `src/admin/auth.rs` accepts a single bearer credential in the Authorization header. It keeps a valid UUID request ID or generates one.

1. Compare the credential's SHA-256 digest with the configured service-key digests in constant time. A match yields a service identity.
2. Otherwise, when OIDC is configured, validate the JWT signature and claims against the configured issuer and audience using cached signing keys. Require the configured membership in the groups or roles claim.
3. Missing or invalid credentials return 401. A valid identity without the required membership receives 403. Denials log the route template, method, status and request ID.
4. On success, the middleware passes the actor and request ID to the handler. Admin responses carry the request ID and `Cache-Control: no-store`.

## SVC-05 — Application Bootstrap Service

`main` initializes tracing and validates configuration. `build_routers` in `src/lib.rs` constructs the storage adapter, application counters and process-local caches. When Redis is configured it connects the pool shared by the embargo and preset stores. Configured admin authentication enables the second router. The process binds the applicable addresses and serves each listener. Unit 7 adds coordinated shutdown and telemetry export.

## SVC-06 — Cache Purge Service

Authenticated `POST /admin/purge` accepts a JSON array of exact asset paths in the `paths` field. The handler deduplicates and validates the paths before changing the cache. It evicts entries depending on a listed source or watermark and advances the purge generation to prevent a stale in-flight transform from repopulating them. The 200 response reports the number of distinct requested paths in `purged_count`.

This action affects the receiving process. Invalidating other replicas and already-cached edge responses requires additional propagation in the deployment.
