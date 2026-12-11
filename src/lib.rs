//! Rendition library crate.
//!
//! Exposes [`build_app`] so the binary and integration tests can share
//! the same router construction logic.

mod admin;
pub mod api;
pub mod cache;
pub mod config;
pub mod embargo;
pub mod metrics;
mod middleware;
pub mod preset;
pub mod storage;
pub mod transform;

use api::AppState;
use axum::{http::HeaderValue, routing::get, Json, Router};
use cache::MokaTransformCache;
use config::{AppConfig, StorageBackendKind};
use embargo::{EmbargoEnforcer, RedisEmbargoStore};
use metrics::Metrics;
use preset::{NoopPresetStore, PresetStore, RedisPresetStore};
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
    #[error("failed to initialise admin API: {0}")]
    Admin(#[from] anyhow::Error),
    #[error(transparent)]
    Config(#[from] config::ConfigError),
}

/// Build the Axum application router from a loaded [`AppConfig`].
///
/// Unit 2: `storage_backend` selects between the local filesystem and
/// S3 adapters. Unit 3 wires the in-process transform cache and metrics.
pub async fn build_app(config: &AppConfig) -> Result<Router, AppBuildError> {
    Ok(build_routers_with_presets(config, None, false).await?.0)
}

/// Build the same CDN router with the supplied store for named transform presets.
pub async fn build_app_with_presets(
    config: &AppConfig,
    presets: Arc<dyn PresetStore>,
) -> Result<Router, AppBuildError> {
    Ok(build_routers_with_presets(config, Some(presets), false)
        .await?
        .0)
}

/// Build the two separately bound routers, sharing the store and embargo cache.
pub async fn build_routers(config: &AppConfig) -> Result<(Router, Option<Router>), AppBuildError> {
    build_routers_with_presets(config, None, true).await
}

async fn build_routers_with_presets(
    config: &AppConfig,
    mut presets: Option<Arc<dyn PresetStore>>,
    serve_admin: bool,
) -> Result<(Router, Option<Router>), AppBuildError> {
    config.validate()?;
    let admin_enabled =
        serve_admin && (config.oidc.is_configured() || !config.admin_api_keys.is_empty());
    if admin_enabled && config.redis_url.is_none() {
        return Err(config::ConfigError::Validation(
            "admin API requires RENDITION_REDIS_URL".into(),
        )
        .into());
    }
    let cache = Arc::new(MokaTransformCache::new(
        config.cache_max_entries,
        config.cache_ttl(),
    ));
    let mut admin = None;
    let info_link = config.embargo_info_link()?;
    let embargo = match &config.redis_url {
        Some(url) => {
            let store = Arc::new(
                RedisEmbargoStore::connect_with_transport(url, config.redis_allow_plaintext)
                    .await?,
            );
            let enforcer = Arc::new(EmbargoEnforcer::new(
                store.clone(),
                config.embargo_cache_ttl(),
            ));
            let redis_presets =
                Arc::new(RedisPresetStore::new(store.clone(), config.max_dimension));
            presets.get_or_insert_with(|| redis_presets.clone());
            if admin_enabled {
                admin = Some(
                    admin::router(
                        config,
                        store,
                        enforcer.clone(),
                        redis_presets,
                        cache.clone(),
                    )
                    .await?,
                );
            }
            Some(enforcer)
        }
        None => {
            tracing::warn!(
                "CDN embargo enforcement is disabled because RENDITION_REDIS_URL is unset"
            );
            None
        }
    };

    let presets = presets.unwrap_or_else(|| Arc::new(NoopPresetStore));
    let router = match config.storage_backend {
        StorageBackendKind::Local => {
            let storage = LocalStorage::new(&config.assets_path, config.local_timeout_ms);
            wire_router(storage, config, presets, embargo, info_link, cache)
        }
        StorageBackendKind::S3 => {
            let storage = S3Storage::new(&config.s3).await?;
            wire_router(storage, config, presets, embargo, info_link, cache)
        }
    };
    use middleware::{check_body_length, limit_body_reads, Listener};
    let router = limit_body_reads(router, config, Listener::Cdn);
    let router =
        check_body_length(router, config.max_payload_bytes).layer(TraceLayer::new_for_http());
    Ok((router, admin))
}

fn wire_router<S>(
    storage: S,
    config: &AppConfig,
    presets: Arc<dyn PresetStore>,
    embargo: Option<Arc<EmbargoEnforcer>>,
    embargo_info_link: Option<HeaderValue>,
    cache: Arc<MokaTransformCache>,
) -> Router
where
    S: StorageBackend + Clone + Send + Sync + 'static,
{
    let state = AppState {
        storage: Arc::new(storage),
        presets,
        embargo,
        embargo_info_link,
        cache,
        metrics: Arc::new(Metrics::new()),
        max_dimension: config.max_dimension,
        max_payload_bytes: config.max_payload_bytes,
    };
    Router::new()
        .route("/health", get(health_check))
        .merge(api::router(state))
}

async fn health_check() -> Json<Value> {
    Json(json!({ "status": "ok", "service": "rendition" }))
}
