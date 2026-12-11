//! Rendition library crate.
//!
//! Exposes [`build_app`] so the binary and integration tests can share
//! the same router construction logic.

pub mod api;
pub mod cache;
pub mod config;
pub mod embargo;
pub mod metrics;
pub mod preset;
pub mod storage;
pub mod transform;

use api::AppState;
use axum::{http::HeaderValue, routing::get, Json, Router};
use cache::MokaTransformCache;
use config::{AppConfig, StorageBackendKind};
use embargo::{EmbargoEnforcer, RedisEmbargoStore};
use metrics::Metrics;
use preset::{NoopPresetStore, PresetStore};
use serde_json::{json, Value};
use std::sync::Arc;
use storage::{LocalStorage, S3Storage, StorageBackend};
use tower_http::trace::TraceLayer;

/// Error returned from [`build_app`] when a backend fails to initialise.
#[derive(Debug, thiserror::Error)]
pub enum AppBuildError {
    /// An S3 backend could not be constructed (missing config,
    /// credential chain failure, etc.).
    #[error("failed to build S3 backend: {0}")]
    S3(#[from] storage::StorageError),
    #[error("failed to initialise the embargo store: {0}")]
    Embargo(#[from] embargo::EmbargoStoreError),
    #[error(transparent)]
    Config(#[from] config::ConfigError),
}

/// Build the Axum application router from a loaded [`AppConfig`].
///
/// Unit 2: `storage_backend` selects between the local filesystem and
/// S3 adapters. Unit 3 wires the in-process transform cache and metrics.
pub async fn build_app(config: &AppConfig) -> Result<Router, AppBuildError> {
    build_app_with_presets(config, Arc::new(NoopPresetStore)).await
}

/// Build the same CDN router with the supplied store for named transform presets.
pub async fn build_app_with_presets(
    config: &AppConfig,
    presets: Arc<dyn PresetStore>,
) -> Result<Router, AppBuildError> {
    let info_link = config.embargo_info_link()?;
    let embargo = match &config.redis_url {
        Some(url) => {
            let store =
                RedisEmbargoStore::connect_with_transport(url, config.redis_allow_plaintext)
                    .await?;
            Some(Arc::new(EmbargoEnforcer::new(
                Arc::new(store),
                config.embargo_cache_ttl(),
            )))
        }
        None => {
            tracing::warn!(
                "CDN embargo enforcement is disabled because RENDITION_REDIS_URL is unset"
            );
            None
        }
    };

    let router = match config.storage_backend {
        StorageBackendKind::Local => {
            let storage = LocalStorage::new(&config.assets_path, config.local_timeout_ms);
            wire_router(storage, config, presets, embargo, info_link)
        }
        StorageBackendKind::S3 => {
            let storage = S3Storage::new(&config.s3).await?;
            wire_router(storage, config, presets, embargo, info_link)
        }
    };
    Ok(router)
}

fn wire_router<S>(
    storage: S,
    config: &AppConfig,
    presets: Arc<dyn PresetStore>,
    embargo: Option<Arc<EmbargoEnforcer>>,
    embargo_info_link: Option<HeaderValue>,
) -> Router
where
    S: StorageBackend + Clone + Send + Sync + 'static,
{
    let state = AppState {
        storage: Arc::new(storage),
        presets,
        embargo,
        embargo_info_link,
        cache: Arc::new(MokaTransformCache::new(
            config.cache_max_entries,
            config.cache_ttl(),
        )),
        metrics: Arc::new(Metrics::new()),
        max_dimension: config.max_dimension,
    };
    Router::new()
        .route("/health", get(health_check))
        .merge(api::router(state))
        .layer(TraceLayer::new_for_http())
}

async fn health_check() -> Json<Value> {
    Json(json!({ "status": "ok", "service": "rendition" }))
}
