use std::{sync::Arc, time::Duration};

use chrono::Utc;
use moka::sync::Cache;
use tokio::{sync::Mutex, time::Instant};

use super::{validate_path, EmbargoRecord, EmbargoStore, EmbargoStoreError};

struct Lookup {
    checked_at: Instant,
    record: Option<EmbargoRecord>,
}

/// Read-through cache shared by all CDN handlers in one process.
pub struct EmbargoEnforcer {
    store: Arc<dyn EmbargoStore>,
    ttl: Duration,
    // Each path has its own refresh lock. Concurrent misses share a Redis read
    // without holding up requests for other assets.
    paths: Cache<String, Arc<Mutex<Option<Lookup>>>>,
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
        let mut cached = entry.lock().await;
        let checked_at = Instant::now();
        if let Some(hit) = cached.as_ref() {
            if hit.checked_at.elapsed() < self.ttl
                && hit
                    .record
                    .as_ref()
                    .is_none_or(|record| record.embargo_until > Utc::now())
            {
                return Ok(hit.record.clone());
            }
        }

        match self.store.get(path).await {
            Ok(record) => {
                let record = record.filter(|record| record.embargo_until > Utc::now());
                *cached = Some(Lookup {
                    checked_at,
                    record: record.clone(),
                });
                Ok(record)
            }
            Err(err) => {
                tracing::warn!(asset_path = path, error = %err, "embargo lookup failed");
                // Retain the last known active embargo during an outage. An error
                // never creates or renews permission to serve an asset.
                match cached.as_ref().and_then(|hit| hit.record.as_ref()) {
                    Some(record) if record.embargo_until > Utc::now() => Ok(Some(record.clone())),
                    _ => Err(err),
                }
            }
        }
    }

    /// Call after a successful mutation. In-flight reads can only populate
    /// their detached entry, so the next request reads the committed change.
    pub fn invalidate(&self, path: &str) {
        self.paths.invalidate(path);
    }
}
