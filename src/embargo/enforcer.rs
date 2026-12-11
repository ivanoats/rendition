use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use chrono::Utc;
use moka::sync::Cache;
use tokio::{sync::Mutex, time::Instant};

use super::{validate_path, EmbargoRecord, EmbargoStore, EmbargoStoreError};

struct Lookup {
    checked_at: Instant,
    record: Option<EmbargoRecord>,
}

#[derive(Default)]
struct PathEntry {
    failed_refreshes: AtomicUsize,
    state: Mutex<PathState>,
}

#[derive(Default)]
struct PathState {
    cached: Option<Lookup>,
    last_error: Option<EmbargoStoreError>,
}

impl PathState {
    fn on_failure(
        &self,
        err: EmbargoStoreError,
    ) -> Result<Option<EmbargoRecord>, EmbargoStoreError> {
        // A failed refresh may preserve an active hold, but never permission.
        match self.cached.as_ref().and_then(|hit| hit.record.as_ref()) {
            Some(record) if record.embargo_until > Utc::now() => Ok(Some(record.clone())),
            _ => Err(err),
        }
    }
}

/// Read-through cache shared by all CDN handlers in one process.
pub struct EmbargoEnforcer {
    store: Arc<dyn EmbargoStore>,
    ttl: Duration,
    // Each path has its own refresh lock. Concurrent misses share a Redis read
    // without holding up requests for other assets.
    paths: Cache<String, Arc<PathEntry>>,
}

impl EmbargoEnforcer {
    pub fn new(store: Arc<dyn EmbargoStore>, ttl: Duration) -> Self {
        Self {
            store,
            ttl,
            // Bound memory even when requests continually introduce new paths.
            paths: Cache::new(10_000),
        }
    }

    pub async fn check(&self, path: &str) -> Result<Option<EmbargoRecord>, EmbargoStoreError> {
        validate_path(path)?;
        let entry = self.paths.get_with_by_ref(path, Default::default);
        // Observe failures before queueing. Callers already waiting for a refresh
        // share its failure. A request starting after it completes can retry.
        let failures_seen = entry.failed_refreshes.load(Ordering::Relaxed);
        let mut state = entry.state.lock().await;
        let checked_at = Instant::now();
        if let Some(hit) = &state.cached {
            if hit.checked_at.elapsed() < self.ttl
                && hit
                    .record
                    .as_ref()
                    .is_none_or(|record| record.embargo_until > Utc::now())
            {
                return Ok(hit.record.clone());
            }
        }

        if failures_seen != entry.failed_refreshes.load(Ordering::Relaxed) {
            if let Some(err) = &state.last_error {
                return state.on_failure(err.clone());
            }
        }
        match self.read_active(path).await {
            Ok(record) => {
                state.last_error = None;
                state.cached = Some(Lookup {
                    checked_at,
                    record: record.clone(),
                });
                Ok(record)
            }
            Err(err) => {
                tracing::warn!(asset_sha256 = %super::audit_fingerprint(path), error = %err, "embargo lookup failed");
                state.last_error = Some(err.clone());
                entry.failed_refreshes.fetch_add(1, Ordering::Relaxed);
                state.on_failure(err)
            }
        }
    }

    async fn read_active(&self, path: &str) -> Result<Option<EmbargoRecord>, EmbargoStoreError> {
        for _ in 0..2 {
            let record = self.store.get(path).await?;
            if record.as_ref().is_none_or(|r| r.embargo_until > Utc::now()) {
                return Ok(record);
            }
            // The reply expired in flight. Ask the store whether it was extended.
        }
        Err(EmbargoStoreError::Backend)
    }

    /// Call after a successful mutation. In-flight reads can only populate
    /// their detached entry, so the next request reads the committed change.
    pub fn invalidate(&self, path: &str) {
        self.paths.invalidate(path);
    }
}
