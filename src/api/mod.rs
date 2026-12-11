//! URL-based transform API.
//!
//! Routes follow Scene7 URL conventions so existing integrations can migrate
//! with minimal changes.
//!
//! ## URL format
//!
//! ```text
//! GET /cdn/{asset_path}?wid=800&hei=600&fit=crop&fmt=webp&qlt=85
//! ```
//!
//! | Parameter | Description                                               | Default     |
//! |-----------|-----------------------------------------------------------|-------------|
//! | `wid`     | Output width (px)                                         | original    |
//! | `hei`     | Output height (px)                                        | original    |
//! | `fit`     | Fit mode: `crop` · `smart` · `fill` · `stretch` · `constrain` | `constrain` |
//! | `fmt`     | Output format: `auto` · `webp` · `avif` · `jpeg` · `png`  | original    |
//! | `qlt`     | Quality 1–100 (lossy formats)                             | `85`        |
//! | `crop`    | Pre-resize crop region `x,y,w,h`                          | none        |
//! | `sharp`   | Apply the default unsharp mask with `1`                    | off         |
//! | `unsharp` | Unsharp mask `radius,sigma,amount,threshold`               | none        |
//! | `layer`   | Watermark asset path in the same backend                  | none        |
//! | `layer_pos` | Center or corner placement                              | `center`    |
//! | `layer_opacity` | Overlay opacity percentage                          | `100`       |
//! | `preset` | Named transform defaults, overridden by explicit settings  | none        |
//!
//! ## Caching
//!
//! `serve_asset` checks embargoes before looking up cached bytes. On a
//! hit the response is returned directly from [`AppState::cache`] without
//! fetching the asset or running the libvips pipeline.  On a miss the result
//! is stored in the cache after a successful transform.
//!
//! Cache hits and misses are tracked via [`AppState::metrics`].

mod ranges;

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use std::sync::Arc;

use crate::{
    cache::{self, CachedResponse, TransformCache},
    embargo::{EmbargoEnforcer, EmbargoStoreError},
    metrics::Metrics,
    preset::{self, PresetStore},
    storage::{content_type_from_ext, ByteSelection, StorageBackend, StorageError},
    transform::{self, AutoFormats, TransformParams, TransformQuery},
};

/// Shared application state injected into every handler via axum's [`State`] extractor.
#[derive(Clone)]
pub struct AppState<S> {
    pub storage: Arc<S>,
    pub presets: Arc<dyn PresetStore>,
    pub embargo: Option<Arc<EmbargoEnforcer>>,
    pub embargo_info_link: Option<HeaderValue>,
    pub max_dimension: u32,
    pub max_payload_bytes: u64,
    /// In-process transform cache — keyed on SHA-256 of (path, params).
    pub cache: Arc<dyn TransformCache>,
    /// Operational counters (cache hits/misses, etc.).
    pub metrics: Arc<Metrics>,
}

/// Returns the sub-router for all `/cdn/…` transform endpoints.
pub fn router<S>(state: AppState<S>) -> Router
where
    S: StorageBackend + Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/cdn/*asset_path", get(serve_asset::<S>))
        .with_state(state)
}

impl<S> AppState<S> {
    async fn embargo_response(&self, path: &str) -> Option<Response> {
        let embargo = self.embargo.as_ref()?;
        let (status, message) = match embargo.check(path).await {
            Ok(None) => return None,
            Ok(Some(record)) => {
                self.metrics.record_embargo_rejection();
                tracing::info!(asset_sha256 = %crate::embargo::audit_fingerprint(path), embargo_until = %record.embargo_until, "CDN request blocked by embargo");
                (
                    StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                    "asset unavailable",
                )
            }
            Err(EmbargoStoreError::InvalidInput(_)) => {
                (StatusCode::BAD_REQUEST, "invalid asset path")
            }
            Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "asset unavailable"),
        };
        let mut response = (status, [(header::CACHE_CONTROL, "no-store")], message).into_response();
        if status == StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS {
            if let Some(link) = &self.embargo_info_link {
                response.headers_mut().insert(header::LINK, link.clone());
            }
        }
        Some(response)
    }
}

/// Vary belongs to the requesting URL, even when an explicit format shares its cached bytes.
async fn serve_asset<S>(
    State(state): State<AppState<S>>,
    Path(asset_path): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response
where
    S: StorageBackend,
{
    if let Some(blocked) = state.embargo_response(&asset_path).await {
        return blocked;
    }
    let selection = ranges::requested(&method, &headers);
    let content_type = content_type_from_ext(&asset_path);
    if content_type.starts_with("video/") {
        return ranges::video(
            state.storage.as_ref(),
            &asset_path,
            content_type,
            selection,
            &method,
        )
        .await;
    }
    let query = match Query::<TransformQuery>::try_from_uri(&uri) {
        Ok(Query(query)) => query,
        Err(err) => {
            // A different parameter may be invalid even when fmt=auto is well formed.
            let auto = url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
                .any(|(name, value)| name == "fmt" && value == "auto");
            return with_vary(err.into_response(), auto);
        }
    };

    let defaults = match query.preset.as_deref() {
        Some(name) => match preset_defaults(state.presets.as_ref(), name).await {
            Ok(params) => params,
            Err(err) => {
                return with_vary(err.into_response(), query.fmt.as_deref() == Some("auto"))
            }
        },
        None => TransformParams::default(),
    };
    let auto = query.fmt.as_deref().or(defaults.fmt.as_deref()) == Some("auto");
    let response = match query.resolve(defaults) {
        Ok(params) if !params.dimensions_within(state.max_dimension) => (
            StatusCode::BAD_REQUEST,
            format!("wid and hei must be between 1 and {}", state.max_dimension),
        )
            .into_response(),
        Ok(params) => {
            let formats = if auto {
                Some(transform::negotiate_format(&headers).await)
            } else {
                None
            };
            serve_variant(&state, &asset_path, params, formats, selection).await
        }
        Err(message) => (StatusCode::BAD_REQUEST, message).into_response(),
    };
    with_vary(response, auto)
}

async fn preset_defaults(
    store: &dyn PresetStore,
    name: &str,
) -> Result<TransformParams, (StatusCode, &'static str)> {
    if !preset::valid_name(name) {
        return Err((StatusCode::BAD_REQUEST, "invalid preset name"));
    }
    match store.get(name).await {
        Ok(Some(params)) => Ok(params),
        Ok(None) => Err((StatusCode::NOT_FOUND, "preset not found")),
        Err(err) => {
            // The concrete Redis error has a safe Display message. Other preset
            // adapters may return arbitrary backend text.
            let cause = err.downcast_ref::<preset::PresetError>();
            tracing::error!(cause = %cause.map_or_else(|| "adapter error".to_owned(), ToString::to_string), "preset store lookup failed");
            Err((StatusCode::SERVICE_UNAVAILABLE, "preset store unavailable"))
        }
    }
}

fn with_vary(mut response: Response, auto: bool) -> Response {
    if auto {
        response
            .headers_mut()
            .append(header::VARY, HeaderValue::from_static("Accept"));
    }
    response
}

fn cached_variant(
    cache: &dyn TransformCache,
    path: &str,
    params: &mut TransformParams,
    formats: Option<AutoFormats>,
) -> Option<CachedResponse> {
    if let Some(formats) = formats {
        if formats.opaque != formats.with_alpha {
            // A previously requested explicit JPEG may have come from a transparent PNG.
            // Only reuse a candidate if this request would select it for that same source.
            for has_alpha in [false, true] {
                if let Some(fmt) = formats.for_source(has_alpha) {
                    params.fmt = Some(fmt.to_owned());
                    let key = cache::compute_cache_key(path, params)?;
                    if let Some(hit) = cache.get_for_alpha(&key, has_alpha) {
                        return Some(hit);
                    }
                }
            }
            return None;
        }
        params.fmt = Some(formats.opaque?.to_owned());
    }
    cache.get(&cache::compute_cache_key(path, params)?)
}

impl IntoResponse for CachedResponse {
    fn into_response(self) -> Response {
        ranges::image(ByteSelection::All, self)
    }
}

async fn serve_variant<S: StorageBackend>(
    state: &AppState<S>,
    asset_path: &str,
    mut params: TransformParams,
    formats: Option<AutoFormats>,
    selection: ByteSelection,
) -> Response {
    if let Some(mark) = params.visible_watermark() {
        if mark.path() != asset_path {
            if let Some(blocked) = state.embargo_response(mark.path()).await {
                return blocked;
            }
        }
    }
    if let Some(hit) = cached_variant(state.cache.as_ref(), asset_path, &mut params, formats) {
        state.metrics.record_cache_hit();
        return ranges::image(selection, hit);
    }
    state.metrics.record_cache_miss();
    if formats.is_some_and(|f| f.opaque.is_none() && f.with_alpha.is_none()) {
        return (StatusCode::NOT_ACCEPTABLE, "no acceptable output format").into_response();
    }

    // ── Step 2: storage fetch ───────────────────────────────────────────────
    let generation = state.cache.generation();
    match state.storage.exists(asset_path).await {
        Ok(true) => {}
        Ok(false) => {
            return (
                StatusCode::NOT_FOUND,
                format!("asset not found: {asset_path}"),
            )
                .into_response();
        }
        Err(err) => return storage_error_response(asset_path, err),
    }

    let asset = match state
        .storage
        .get_limited(asset_path, state.max_payload_bytes)
        .await
    {
        Ok(asset) => asset,
        Err(err) => return storage_error_response(asset_path, err),
    };

    let layer = if let Some(mark) = params.visible_watermark() {
        match state
            .storage
            .get_limited(mark.path(), state.max_payload_bytes)
            .await
        {
            Ok(layer) => Some(layer.data),
            Err(err) => return storage_error_response(mark.path(), err),
        }
    } else {
        None
    };

    // ── Step 3: transform ───────────────────────────────────────────────────
    match transform::apply_for_request(asset.data, params, &asset.content_type, formats, layer)
        .await
    {
        Ok(image) => {
            let response = CachedResponse {
                data: image.data.into(),
                content_type: image.content_type,
            };
            if let Some(key) = cache::compute_cache_key(asset_path, &image.params) {
                state.cache.put_variant_if_current(
                    generation,
                    key,
                    asset_path,
                    image.params.visible_watermark().map(|mark| mark.path()),
                    response.clone(),
                    image.source_has_alpha,
                );
            }
            ranges::image(selection, response)
        }
        Err(err) if err.is::<transform::NoAcceptableFormat>() => {
            (StatusCode::NOT_ACCEPTABLE, "no acceptable output format").into_response()
        }
        Err(err) => {
            // Only service-defined contexts are safe to log. Decoder errors can
            // contain arbitrary metadata from the source image.
            let stage = err
                .downcast_ref::<&'static str>()
                .copied()
                .unwrap_or("image transform");
            tracing::error!(stage, "transform failed");
            // Map "format unsupported by this libvips build" errors to 415,
            // distinguishing client-driven format requests from server faults.
            let msg = err.to_string();
            if msg.contains("is not supported by this libvips build") {
                (StatusCode::UNSUPPORTED_MEDIA_TYPE, "format not supported").into_response()
            } else {
                (StatusCode::INTERNAL_SERVER_ERROR, "transform failed").into_response()
            }
        }
    }
}

/// Log the storage outcome without including object keys or upstream error payloads.
fn storage_error_response(asset_path: &str, err: StorageError) -> Response {
    tracing::error!(outcome = ?err.outcome(), "storage read failed");
    match err {
        StorageError::NotFound => (
            StatusCode::NOT_FOUND,
            format!("asset not found: {asset_path}"),
        )
            .into_response(),
        StorageError::TooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            [(header::CACHE_CONTROL, "no-store")],
            "image input exceeds size limit",
        )
            .into_response(),
        StorageError::InvalidPath { .. } => {
            (StatusCode::BAD_REQUEST, "invalid asset path").into_response()
        }
        StorageError::CircuitOpen | StorageError::Unavailable { .. } => {
            (StatusCode::SERVICE_UNAVAILABLE, "storage unavailable").into_response()
        }
        StorageError::Timeout { .. } => {
            (StatusCode::GATEWAY_TIMEOUT, "storage timeout").into_response()
        }
        StorageError::Other { .. } => {
            (StatusCode::INTERNAL_SERVER_ERROR, "storage error").into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum_test::TestServer;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;

    use crate::cache::MokaTransformCache;
    use crate::storage::{Asset, StorageBackend, StorageError};

    // -- MockStorage ---------------------------------------------------------

    /// In-memory storage backend for tests.
    #[derive(Clone)]
    struct MockStorage(HashMap<String, Vec<u8>>);

    impl MockStorage {
        fn empty() -> Self {
            Self(HashMap::new())
        }

        fn with_file(mut self, path: &str, data: Vec<u8>) -> Self {
            self.0.insert(path.to_string(), data);
            self
        }
    }

    impl StorageBackend for MockStorage {
        async fn get(&self, path: &str) -> Result<Asset, StorageError> {
            self.0
                .get(path)
                .map(|data| Asset {
                    size: data.len(),
                    content_type: crate::storage::content_type_from_ext(path).to_string(),
                    data: data.clone(),
                })
                .ok_or(StorageError::NotFound)
        }

        async fn exists(&self, path: &str) -> Result<bool, StorageError> {
            Ok(self.0.contains_key(path))
        }
    }

    // -- Test helpers --------------------------------------------------------

    fn make_state(storage: MockStorage) -> AppState<MockStorage> {
        AppState {
            storage: Arc::new(storage),
            presets: Arc::new(crate::preset::NoopPresetStore),
            embargo: None,
            embargo_info_link: None,
            max_dimension: crate::config::default_max_dimension(),
            max_payload_bytes: crate::config::AppConfig::default().max_payload_bytes,
            cache: Arc::new(MokaTransformCache::new(100, Duration::from_secs(3600))),
            metrics: Arc::new(Metrics::new()),
        }
    }

    fn make_server(storage: MockStorage) -> TestServer {
        TestServer::new(router(make_state(storage))).expect("failed to build test server")
    }

    // -- Existing behaviour (regression) ------------------------------------

    #[tokio::test]
    async fn missing_asset_returns_404() {
        let server = make_server(MockStorage::empty());
        let resp = server.get("/cdn/ghost.jpg").await;
        assert_eq!(resp.status_code(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn existing_jpeg_returns_200_with_correct_content_type() {
        let jpeg = crate::transform::test_jpeg(32, 32);
        let server = make_server(MockStorage::empty().with_file("photo.jpg", jpeg));

        let resp = server.get("/cdn/photo.jpg").await;
        assert_eq!(resp.status_code(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("image/jpeg")
        );
    }

    #[tokio::test]
    async fn fmt_webp_returns_webp_content_type() {
        let jpeg = crate::transform::test_jpeg(32, 32);
        let server = make_server(MockStorage::empty().with_file("photo.jpg", jpeg));

        let resp = server
            .get("/cdn/photo.jpg")
            .add_query_param("fmt", "webp")
            .await;
        assert_eq!(resp.status_code(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("image/webp")
        );
    }

    #[tokio::test]
    async fn resize_params_return_200() {
        let jpeg = crate::transform::test_jpeg(64, 64);
        let server = make_server(MockStorage::empty().with_file("photo.jpg", jpeg));

        let resp = server
            .get("/cdn/photo.jpg")
            .add_query_param("wid", "16")
            .add_query_param("hei", "16")
            .await;
        assert_eq!(resp.status_code(), StatusCode::OK);
    }

    #[tokio::test]
    async fn invalid_crop_returns_500() {
        let jpeg = crate::transform::test_jpeg(32, 32);
        let server = make_server(MockStorage::empty().with_file("photo.jpg", jpeg));

        let resp = server
            .get("/cdn/photo.jpg")
            .add_query_param("crop", "not,valid")
            .await;
        assert_eq!(resp.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn rotate_90_returns_200() {
        let jpeg = crate::transform::test_jpeg(32, 32);
        let server = make_server(MockStorage::empty().with_file("photo.jpg", jpeg));

        let resp = server
            .get("/cdn/photo.jpg")
            .add_query_param("rotate", "90")
            .await;
        assert_eq!(resp.status_code(), StatusCode::OK);
    }

    #[tokio::test]
    async fn flip_hv_returns_200() {
        let jpeg = crate::transform::test_jpeg(32, 32);
        let server = make_server(MockStorage::empty().with_file("photo.jpg", jpeg));

        let resp = server
            .get("/cdn/photo.jpg")
            .add_query_param("flip", "hv")
            .await;
        assert_eq!(resp.status_code(), StatusCode::OK);
    }

    #[tokio::test]
    async fn fmt_avif_returns_avif_content_type() {
        if !crate::transform::avif_supported() {
            eprintln!("skipping fmt_avif test: libvips on this host has no AVIF saver");
            return;
        }

        let jpeg = crate::transform::test_jpeg(32, 32);
        let server = make_server(MockStorage::empty().with_file("photo.jpg", jpeg));

        let resp = server
            .get("/cdn/photo.jpg")
            .add_query_param("fmt", "avif")
            .await;
        assert_eq!(resp.status_code(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("image/avif")
        );
    }

    #[tokio::test]
    async fn fmt_avif_unsupported_returns_415() {
        if crate::transform::avif_supported() {
            eprintln!("skipping unsupported-avif test: libvips on this host has an AVIF saver");
            return;
        }

        let jpeg = crate::transform::test_jpeg(32, 32);
        let server = make_server(MockStorage::empty().with_file("photo.jpg", jpeg));

        let resp = server
            .get("/cdn/photo.jpg")
            .add_query_param("fmt", "avif")
            .await;
        assert_eq!(resp.status_code(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    #[tokio::test]
    async fn fmt_png_returns_png_content_type() {
        let jpeg = crate::transform::test_jpeg(32, 32);
        let server = make_server(MockStorage::empty().with_file("photo.jpg", jpeg));

        let resp = server
            .get("/cdn/photo.jpg")
            .add_query_param("fmt", "png")
            .await;
        assert_eq!(resp.status_code(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("image/png")
        );
    }

    // -- Cache behaviour (Unit 3 acceptance criteria) -----------------------

    /// FR-03: A second identical request must be served from cache.
    ///
    /// We verify this by asserting that after the second request the cache-hit
    /// counter is exactly 1 (and the miss counter is exactly 1, proving only
    /// the first request hit storage).
    #[tokio::test]
    async fn second_request_hits_cache() {
        let jpeg = crate::transform::test_jpeg(32, 32);
        let state = make_state(MockStorage::empty().with_file("photo.jpg", jpeg));
        let metrics = Arc::clone(&state.metrics);
        let server = TestServer::new(router(state)).expect("failed to build test server");

        // First request → cache miss → libvips transform → cache store.
        let resp1 = server.get("/cdn/photo.jpg").await;
        assert_eq!(resp1.status_code(), StatusCode::OK);
        assert_eq!(
            metrics.cache_misses_total(),
            1,
            "first request should be a miss"
        );
        assert_eq!(metrics.cache_hits_total(), 0, "no hits yet");

        // Second identical request → cache hit → no libvips invocation.
        let resp2 = server.get("/cdn/photo.jpg").await;
        assert_eq!(resp2.status_code(), StatusCode::OK);
        assert_eq!(
            metrics.cache_hits_total(),
            1,
            "second request should be a cache hit"
        );
        assert_eq!(
            metrics.cache_misses_total(),
            1,
            "miss count must not increase"
        );

        // Both responses must carry the same bytes.
        assert_eq!(
            resp1.as_bytes(),
            resp2.as_bytes(),
            "cached response must be byte-for-byte identical to the original"
        );
    }

    /// FR-03: `rendition_cache_hits_total` increments on a cache hit.
    #[tokio::test]
    async fn cache_hit_increments_metric() {
        let jpeg = crate::transform::test_jpeg(32, 32);
        let state = make_state(MockStorage::empty().with_file("photo.jpg", jpeg));
        let metrics = Arc::clone(&state.metrics);
        let server = TestServer::new(router(state)).expect("failed to build test server");

        server.get("/cdn/photo.jpg").await; // prime the cache
        server.get("/cdn/photo.jpg").await; // cache hit
        server.get("/cdn/photo.jpg").await; // cache hit

        assert_eq!(metrics.cache_hits_total(), 2);
    }

    /// FR-03: `rendition_cache_misses_total` increments on a cache miss.
    #[tokio::test]
    async fn cache_miss_increments_metric() {
        let jpeg = crate::transform::test_jpeg(32, 32);
        let state = make_state(MockStorage::empty().with_file("photo.jpg", jpeg));
        let metrics = Arc::clone(&state.metrics);
        let server = TestServer::new(router(state)).expect("failed to build test server");

        server.get("/cdn/photo.jpg").await; // miss (first request)

        assert_eq!(metrics.cache_misses_total(), 1);
        assert_eq!(metrics.cache_hits_total(), 0);
    }

    /// FR-03: Different transform params produce separate cache entries.
    #[tokio::test]
    async fn different_params_are_cached_separately() {
        let jpeg = crate::transform::test_jpeg(64, 64);
        let state = make_state(MockStorage::empty().with_file("photo.jpg", jpeg));
        let metrics = Arc::clone(&state.metrics);
        let server = TestServer::new(router(state)).expect("failed to build test server");

        server
            .get("/cdn/photo.jpg")
            .add_query_param("wid", "32")
            .await;
        server
            .get("/cdn/photo.jpg")
            .add_query_param("wid", "16")
            .await;

        // Both are distinct cache keys → two misses, zero hits.
        assert_eq!(metrics.cache_misses_total(), 2);
        assert_eq!(metrics.cache_hits_total(), 0);

        // Now repeat each → two hits.
        server
            .get("/cdn/photo.jpg")
            .add_query_param("wid", "32")
            .await;
        server
            .get("/cdn/photo.jpg")
            .add_query_param("wid", "16")
            .await;

        assert_eq!(metrics.cache_hits_total(), 2);
    }

    /// FR-03: A 404 response must NOT be cached.
    #[tokio::test]
    async fn missing_asset_not_cached() {
        let state = make_state(MockStorage::empty());
        let metrics = Arc::clone(&state.metrics);
        let server = TestServer::new(router(state)).expect("failed to build test server");

        server.get("/cdn/ghost.jpg").await; // 404
        server.get("/cdn/ghost.jpg").await; // should also be a miss, not a hit

        assert_eq!(
            metrics.cache_hits_total(),
            0,
            "404 responses must not be cached"
        );
        assert_eq!(
            metrics.cache_misses_total(),
            2,
            "each 404 request should be a miss"
        );
    }
}
