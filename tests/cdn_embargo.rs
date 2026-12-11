use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use axum::http::{header, HeaderValue, Method, StatusCode};
use axum_test::TestServer;
use chrono::{TimeDelta, Utc};
use rendition::{
    api::{router, AppState},
    cache::MokaTransformCache,
    embargo::{EmbargoEnforcer, EmbargoRecord, EmbargoStore, EmbargoStoreError, EmbargoUpdate},
    metrics::Metrics,
    preset::PresetStore,
    storage::{Asset, StorageBackend, StorageError},
    transform::{LayerPosition, TransformParams, Watermark},
};

const TTL: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Store {
    record: Mutex<Option<EmbargoRecord>>,
    offline: AtomicBool,
    reads: AtomicUsize,
}

impl Store {
    fn hold(&self, path: &str) {
        *self.record.lock().unwrap() = Some(
            EmbargoRecord::new(
                path.into(),
                Utc::now() + TimeDelta::hours(1),
                "editor".into(),
                Some("launch".into()),
            )
            .unwrap(),
        );
    }
}

#[axum::async_trait]
impl EmbargoStore for Store {
    async fn get(&self, path: &str) -> Result<Option<EmbargoRecord>, EmbargoStoreError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        if self.offline.load(Ordering::Relaxed) {
            tokio::task::yield_now().await;
            return Err(EmbargoStoreError::Backend);
        }
        let record = self
            .record
            .lock()
            .unwrap()
            .clone()
            .filter(|record| record.asset_path == path);
        // Model the interval between Redis reading its value and the caller receiving it.
        tokio::task::yield_now().await;
        Ok(record)
    }
    async fn put(&self, _: EmbargoRecord) -> Result<(), EmbargoStoreError> {
        unreachable!()
    }
    async fn update(&self, _: &str, _: EmbargoUpdate) -> Result<EmbargoRecord, EmbargoStoreError> {
        unreachable!()
    }
    async fn delete(&self, _: &str) -> Result<(), EmbargoStoreError> {
        unreachable!()
    }
    async fn list_active(&self) -> Result<Vec<EmbargoRecord>, EmbargoStoreError> {
        unreachable!()
    }
}

#[tokio::test(start_paused = true)]
async fn hits_and_misses_share_one_lookup_per_path_until_ttl_or_invalidation() {
    let store = Arc::new(Store::default());
    let cache = EmbargoEnforcer::new(store.clone(), TTL);
    let path = "a.jpg";
    let (a, b) = tokio::join!(cache.check(path), cache.check(path));
    assert!(a.unwrap().is_none() && b.unwrap().is_none());
    store.hold(path);
    assert!(cache.check(path).await.unwrap().is_none());
    assert_eq!(store.reads.load(Ordering::Relaxed), 1);
    tokio::time::advance(TTL).await;
    assert!(cache.check(path).await.unwrap().is_some());
    store.record.lock().unwrap().take();
    assert!(cache.check(path).await.unwrap().is_some());
    assert_eq!(store.reads.load(Ordering::Relaxed), 2);
    cache.invalidate(path);
    assert!(cache.check(path).await.unwrap().is_none());
    assert_eq!(store.reads.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn invalidation_detaches_a_lookup_that_started_before_an_embargo_was_created() {
    let store = Arc::new(Store::default());
    let cache = EmbargoEnforcer::new(store.clone(), TTL);
    let path = "a.jpg";
    let mut old = std::pin::pin!(cache.check(path));
    assert!(futures_util::poll!(&mut old).is_pending());
    store.hold(path);
    cache.invalidate(path);
    assert!(cache.check(path).await.unwrap().is_some());
    assert!(old.await.unwrap().is_none());
    assert!(cache.check(path).await.unwrap().is_some());
    assert_eq!(store.reads.load(Ordering::Relaxed), 2);
}

#[tokio::test(start_paused = true)]
async fn a_failed_refresh_never_extends_a_cached_permission() {
    let store = Arc::new(Store::default());
    let enforcer = EmbargoEnforcer::new(store.clone(), TTL);
    let path = "soon.jpg";
    assert!(enforcer.check(path).await.unwrap().is_none());
    store.hold(path);
    store.offline.store(true, Ordering::Relaxed);
    tokio::time::advance(TTL).await;
    assert!(matches!(
        enforcer.check(path).await,
        Err(EmbargoStoreError::Backend)
    ));
    store.offline.store(false, Ordering::Relaxed);
    assert!(enforcer.check(path).await.unwrap().is_some());
}

#[tokio::test]
async fn expired_replies_are_rechecked_and_never_cached_as_permission() {
    let path = "release.jpg";
    let store = Arc::new(Store::default());
    store.hold(path);
    let mut expired = store.record.lock().unwrap().clone().unwrap();
    expired.created_at = Utc::now() - TimeDelta::days(1);
    expired.embargo_until = Utc::now() - TimeDelta::seconds(1);
    *store.record.lock().unwrap() = Some(expired.clone());
    let cache = EmbargoEnforcer::new(store.clone(), TTL);
    let mut first = std::pin::pin!(cache.check(path));
    assert!(futures_util::poll!(&mut first).is_pending());
    store.hold(path);
    assert!(first.await.unwrap().is_some());
    assert_eq!(store.reads.load(Ordering::Relaxed), 2);

    cache.invalidate(path);
    *store.record.lock().unwrap() = Some(expired);
    assert!(matches!(
        cache.check(path).await,
        Err(EmbargoStoreError::Backend)
    ));
    assert_eq!(store.reads.load(Ordering::Relaxed), 4);
    store.record.lock().unwrap().take();
    assert!(cache.check(path).await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn queued_requests_share_a_failed_refresh_and_the_next_request_retries() {
    let store = Arc::new(Store::default());
    let cache = EmbargoEnforcer::new(store.clone(), TTL);
    let path = "queued.jpg";
    store.hold(path);
    assert!(cache.check(path).await.unwrap().is_some());
    store.offline.store(true, Ordering::Relaxed);
    tokio::time::advance(TTL).await;
    let results = futures_util::future::join_all((0..20).map(|_| cache.check(path))).await;
    assert!(results.iter().all(|result| matches!(result, Ok(Some(_)))));
    assert_eq!(store.reads.load(Ordering::Relaxed), 2);
    store.offline.store(false, Ordering::Relaxed);
    store.record.lock().unwrap().take();
    assert!(cache.check(path).await.unwrap().is_none());
    assert_eq!(store.reads.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn startup_requires_a_working_store_when_a_redis_url_is_configured() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = rendition::config::AppConfig {
        redis_allow_plaintext: true,
        redis_url: Some(format!("redis://{}", listener.local_addr().unwrap())),
        ..Default::default()
    };
    let peer = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            drop(socket);
        }
    });
    let result = tokio::time::timeout(Duration::from_secs(5), rendition::build_app(&config))
        .await
        .unwrap();
    peer.abort();
    assert!(matches!(result, Err(rendition::AppBuildError::Embargo(_))));
}

#[derive(Clone)]
struct UnusedStorage;

struct WatermarkedPreset;

#[axum::async_trait]
impl PresetStore for WatermarkedPreset {
    async fn get(&self, _: &str) -> anyhow::Result<Option<TransformParams>> {
        Ok(Some(TransformParams {
            watermark: Some(Watermark::new("mark.png".into(), LayerPosition::Center, 100).unwrap()),
            ..Default::default()
        }))
    }
}

impl StorageBackend for UnusedStorage {
    async fn exists(&self, _: &str) -> Result<bool, StorageError> {
        panic!("unexpected storage lookup")
    }
    async fn get(&self, _: &str) -> Result<Asset, StorageError> {
        panic!("unexpected asset read")
    }
}

#[tokio::test]
async fn cdn_denies_images_video_head_and_ranges_before_touching_media_or_transform_cache() {
    let store = Arc::new(Store::default());
    let metrics = Arc::new(Metrics::new());
    let server = TestServer::new(router(AppState {
        storage: Arc::new(UnusedStorage),
        presets: Arc::new(WatermarkedPreset),
        embargo: Some(Arc::new(EmbargoEnforcer::new(
            store.clone(),
            Duration::ZERO,
        ))),
        embargo_info_link: None,
        max_dimension: 4096,
        max_payload_bytes: rendition::config::AppConfig::default().max_payload_bytes,
        cache: Arc::new(MokaTransformCache::new(10, TTL)),
        metrics: metrics.clone(),
    }))
    .unwrap();

    for path in ["image.jpg", "video.mp4"] {
        store.hold(path);
        for method in [Method::GET, Method::HEAD] {
            let res = server
                .method(method.clone(), &format!("/cdn/{path}"))
                .add_header(header::RANGE, HeaderValue::from_static("bytes=1-3"))
                .await;
            res.assert_status(StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
            assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
            assert!(!res.headers().contains_key(header::LINK));
            assert!(!res.headers().contains_key(header::CONTENT_RANGE));
            if method == Method::HEAD {
                assert!(res.as_bytes().is_empty());
            } else {
                res.assert_text("asset unavailable");
            }
        }
    }
    store.offline.store(true, Ordering::Relaxed);
    // Even when a refresh fails, the known embargo remains active.
    server
        .get("/cdn/video.mp4")
        .await
        .assert_status(StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    let unknown = server.get("/cdn/unknown.jpg").await;
    unknown.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    unknown.assert_text("asset unavailable");
    assert_eq!(unknown.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(metrics.embargo_rejections_total(), 5);
    assert_eq!(metrics.cache_hits_total(), 0);
    assert_eq!(metrics.cache_misses_total(), 0);
    store.offline.store(false, Ordering::Relaxed);
    store.hold("unknown.jpg");
    server
        .get("/cdn/unknown.jpg")
        .await
        .assert_status(StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    store.hold("mark.png");
    server
        .get("/cdn/base.png")
        .add_query_param("preset", "branded")
        .await
        .assert_status(StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    assert_eq!(metrics.cache_misses_total(), 0);
}
