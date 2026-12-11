//! LocalStack-backed integration tests for `rendition::storage::S3Storage`.
//!
//! Every test in this file is gated with `#[ignore]` so the default
//! `cargo test` loop stays fast. Run explicitly with:
//!
//! ```ignore
//! cargo test --test s3_integration -- --ignored
//! ```
//!
//! A Docker daemon must be running locally — the test harness spawns a
//! LocalStack container via `testcontainers-modules` and shares it
//! across all tests in this binary via a `OnceCell`.

use std::sync::OnceLock;

use rendition::storage::{S3Storage, StorageBackend, StorageError};
use testcontainers_modules::localstack::LocalStack;
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use testcontainers_modules::testcontainers::{ContainerAsync, ImageExt};
use tokio::sync::OnceCell;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Shared container (one per test binary run)
// ---------------------------------------------------------------------------

/// Lazily-initialised LocalStack container. Started on first use and
/// dropped when the test binary exits (`testcontainers` handles Docker
/// cleanup via its `Drop` impl).
fn container_cell() -> &'static OnceCell<ContainerAsync<LocalStack>> {
    static CELL: OnceLock<OnceCell<ContainerAsync<LocalStack>>> = OnceLock::new();
    CELL.get_or_init(OnceCell::new)
}

async fn endpoint() -> String {
    let container = container_cell()
        .get_or_init(|| async {
            LocalStack::default()
                // The module's default 3.0 image sends the whole-object CRC32 on partial reads.
                .with_tag("4.12.0")
                .start()
                .await
                .expect("failed to start LocalStack container")
        })
        .await;
    let host = container
        .get_host()
        .await
        .expect("failed to read container host");
    let port = container
        .get_host_port_ipv4(4566)
        .await
        .expect("failed to read container port");
    format!("http://{host}:{port}")
}

async fn fresh_bucket_and_storage() -> (String, S3Storage) {
    let ep = endpoint().await;
    let bucket = format!("rendition-test-{}", Uuid::new_v4().simple());

    // Create the bucket via a dedicated SDK client — we deliberately
    // avoid exposing bucket-creation from S3Storage (it's a read-only
    // consumer per the unit definition).
    create_bucket(&ep, &bucket).await;

    let storage = S3Storage::new_for_test(&ep, "test", "test", bucket.clone())
        .await
        .expect("S3Storage::new_for_test");
    (bucket, storage)
}

async fn fixture_client(endpoint: &str) -> aws_sdk_s3::Client {
    use aws_config::{BehaviorVersion, Region};
    use aws_credential_types::Credentials;
    let creds = Credentials::new("test", "test", None, None, "rendition-test-setup");
    let sdk = aws_config::defaults(BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .endpoint_url(endpoint)
        .credentials_provider(creds)
        .load()
        .await;
    // The mapped LocalStack endpoint has no bucket-specific hostnames.
    let config = aws_sdk_s3::config::Builder::from(&sdk)
        .force_path_style(true)
        .build();
    aws_sdk_s3::Client::from_conf(config)
}

async fn create_bucket(endpoint: &str, bucket: &str) {
    fixture_client(endpoint)
        .await
        .create_bucket()
        .bucket(bucket)
        .send()
        .await
        .expect("create_bucket");
}

async fn put_fixture(endpoint: &str, bucket: &str, key: &str, body: &[u8], content_type: &str) {
    use aws_sdk_s3::primitives::ByteStream;
    fixture_client(endpoint)
        .await
        .put_object()
        .bucket(bucket)
        .key(key)
        .body(ByteStream::from(body.to_vec()))
        .content_type(content_type)
        .send()
        .await
        .expect("put_object");
}

fn cdn(storage: S3Storage, max_payload_bytes: u64) -> axum_test::TestServer {
    use rendition::{api, cache::MokaTransformCache, metrics::Metrics};
    use std::{sync::Arc, time::Duration};
    axum_test::TestServer::new(api::router(api::AppState {
        storage: Arc::new(storage),
        presets: Arc::new(rendition::preset::NoopPresetStore),
        embargo: None,
        embargo_info_link: None,
        max_dimension: rendition::config::AppConfig::default().max_dimension,
        max_payload_bytes,
        cache: Arc::new(MokaTransformCache::new(10, Duration::from_secs(60))),
        metrics: Arc::new(Metrics::new()),
    }))
    .unwrap()
}

// ---------------------------------------------------------------------------
// Tests — each one asserts a single acceptance criterion from the unit
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires LocalStack — run with `cargo test -- --ignored`"]
async fn get_fetches_existing_object() {
    let ep = endpoint().await;
    let (bucket, storage) = fresh_bucket_and_storage().await;
    let body = b"hello, rendition";
    put_fixture(&ep, &bucket, "hello.txt", body, "text/plain").await;

    let asset = storage.get("hello.txt").await.expect("get should succeed");
    assert_eq!(asset.data, body);
    assert_eq!(asset.size, body.len());
    assert_eq!(asset.content_type, "text/plain");
}

#[tokio::test]
#[ignore = "requires LocalStack — run with `cargo test -- --ignored`"]
async fn cdn_composites_a_watermark_from_the_same_bucket() {
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    let ep = endpoint().await;
    let (bucket, storage) = fresh_bucket_and_storage().await;
    let background = Rgb([10, 20, 30]);
    let logo = Rgb([200, 150, 0]);
    for (key, size, color) in [
        ("product/base.png", 3, background),
        ("brand/logo.png", 1, logo),
    ] {
        let mut png = Cursor::new(Vec::new());
        RgbImage::from_pixel(size, size, color)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        put_fixture(&ep, &bucket, key, png.get_ref(), "image/png").await;
    }

    let server = cdn(storage, 1024);
    let response = server
        .get("/cdn/product/base.png")
        .add_query_param("layer", "brand/logo.png")
        .await;
    response.assert_status_ok();
    let output = image::load_from_memory(response.as_bytes())
        .unwrap()
        .to_rgb8();
    assert_eq!(*output.get_pixel(1, 1), logo);
    assert_eq!(*output.get_pixel(0, 0), background);
}

#[tokio::test]
#[ignore = "requires LocalStack — run with `cargo test -- --ignored`"]
async fn cdn_bounds_both_s3_image_inputs_without_opening_the_breaker() {
    use axum::http::StatusCode;
    use image::{ImageFormat, RgbImage};
    use std::io::Cursor;
    let ep = endpoint().await;
    let (bucket, storage) = fresh_bucket_and_storage().await;
    let mut png = Cursor::new(Vec::new());
    RgbImage::new(2, 2)
        .write_to(&mut png, ImageFormat::Png)
        .unwrap();
    let exact = png.into_inner();
    let limit = exact.len() as u64;
    let mut large = exact.clone();
    large.push(0);
    put_fixture(&ep, &bucket, "exact.png", &exact, "image/png").await;
    put_fixture(&ep, &bucket, "large.png", &large, "image/png").await;

    let server = cdn(storage.clone(), limit);
    server
        .get("/cdn/large.png")
        .await
        .assert_status(StatusCode::PAYLOAD_TOO_LARGE);
    server
        .get("/cdn/exact.png")
        .add_query_param("layer", "large.png")
        .await
        .assert_status(StatusCode::PAYLOAD_TOO_LARGE);
    // Consecutive rejections must not trip the five-failure breaker. Direct reads
    // avoid the successful existence check that precedes a normal CDN miss.
    for _ in 0..5 {
        assert!(matches!(
            storage.get_limited("large.png", limit).await,
            Err(StorageError::TooLarge)
        ));
    }
    assert!(storage.is_healthy());
    server
        .get("/cdn/exact.png")
        .add_query_param("layer", "exact.png")
        .await
        .assert_status_ok();
}

#[tokio::test]
#[ignore = "requires LocalStack — run with `cargo test -- --ignored`"]
async fn cdn_serves_native_s3_video_ranges_with_the_complete_length() {
    use axum::http::{header, HeaderValue, Method, StatusCode};
    let ep = endpoint().await;
    let (bucket, storage) = fresh_bucket_and_storage().await;
    let data: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
    put_fixture(
        &ep,
        &bucket,
        "video/show.mp4",
        &data,
        "application/octet-stream",
    )
    .await;
    let server = cdn(storage, 1024);
    let path = "/cdn/video/show.mp4";
    let head = server.method(Method::HEAD, path).await;
    head.assert_status_ok();
    assert_eq!(head.headers()[header::CONTENT_LENGTH], "4096");
    assert!(head.as_bytes().is_empty());
    for (spec, first, end) in [("bytes=0-1023", 0, 1024), ("bytes=-37", 4059, 4096)] {
        let res = server
            .get(path)
            .add_header(header::RANGE, HeaderValue::from_static(spec))
            .await;
        res.assert_status(StatusCode::PARTIAL_CONTENT);
        assert_eq!(res.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(res.headers()[header::CONTENT_TYPE], "video/mp4");
        assert_eq!(
            res.headers()[header::CONTENT_RANGE],
            format!("bytes {first}-{}/4096", end - 1)
        );
        assert_eq!(res.as_bytes().as_ref(), &data[first..end]);
    }
    let res = server
        .get(path)
        .add_header(header::RANGE, HeaderValue::from_static("bytes=4096-"))
        .await;
    res.assert_status(StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(res.headers()[header::CONTENT_RANGE], "bytes */4096");
    let full = server.get(path).await;
    full.assert_status_ok();
    assert_eq!(full.as_bytes().as_ref(), data.as_slice());
}

#[tokio::test]
#[ignore = "requires LocalStack — run with `cargo test -- --ignored`"]
async fn get_returns_not_found_for_missing_key() {
    let (_bucket, storage) = fresh_bucket_and_storage().await;
    let err = storage.get("does-not-exist.jpg").await.unwrap_err();
    assert_eq!(err, StorageError::NotFound);
}

#[tokio::test]
#[ignore = "requires LocalStack — run with `cargo test -- --ignored`"]
async fn exists_true_for_present_object() {
    let ep = endpoint().await;
    let (bucket, storage) = fresh_bucket_and_storage().await;
    put_fixture(&ep, &bucket, "here.png", b"x", "image/png").await;

    assert!(storage.exists("here.png").await.unwrap());
}

#[tokio::test]
#[ignore = "requires LocalStack — run with `cargo test -- --ignored`"]
async fn exists_false_for_missing_object() {
    let (_bucket, storage) = fresh_bucket_and_storage().await;
    assert!(!storage.exists("ghost.png").await.unwrap());
}

#[tokio::test]
#[ignore = "requires LocalStack — run with `cargo test -- --ignored`"]
async fn get_range_returns_only_requested_bytes() {
    let ep = endpoint().await;
    let (bucket, storage) = fresh_bucket_and_storage().await;
    let full: Vec<u8> = (0u8..=255).collect();
    put_fixture(&ep, &bucket, "bytes.bin", &full, "application/octet-stream").await;

    let asset = storage
        .get_range("bytes.bin", 10..50)
        .await
        .expect("get_range should succeed");
    assert_eq!(asset.data, full[10..50]);
    assert_eq!(asset.size, 40);
}

#[tokio::test]
#[ignore = "requires LocalStack — run with `cargo test -- --ignored`"]
async fn get_range_rejects_inverted_range() {
    let (_bucket, storage) = fresh_bucket_and_storage().await;
    // Construct the inverted range at runtime so clippy's
    // `reversed_empty_ranges` lint doesn't fire on a literal.
    let start: u64 = 20;
    let end: u64 = 10;
    let err = storage
        .get_range("anything.bin", start..end)
        .await
        .unwrap_err();
    assert!(matches!(err, StorageError::InvalidPath { .. }));
}

#[tokio::test]
#[ignore = "requires LocalStack — run with `cargo test -- --ignored`"]
async fn content_type_from_upload_metadata_is_preferred() {
    let ep = endpoint().await;
    let (bucket, storage) = fresh_bucket_and_storage().await;
    // Upload with an unusual but legitimate content type that extension
    // inference would get wrong.
    put_fixture(&ep, &bucket, "weird.jpg", b"not-really-jpeg", "image/heic").await;

    let asset = storage.get("weird.jpg").await.unwrap();
    assert_eq!(asset.content_type, "image/heic");
}

#[tokio::test]
#[ignore = "requires LocalStack — run with `cargo test -- --ignored`"]
async fn content_type_falls_back_to_extension_when_octet_stream() {
    let ep = endpoint().await;
    let (bucket, storage) = fresh_bucket_and_storage().await;
    put_fixture(
        &ep,
        &bucket,
        "photo.jpg",
        b"bytes",
        "application/octet-stream",
    )
    .await;

    let asset = storage.get("photo.jpg").await.unwrap();
    // Falls back to extension inference per R-05.
    assert_eq!(asset.content_type, "image/jpeg");
}

#[tokio::test]
#[ignore = "requires LocalStack — run with `cargo test -- --ignored`"]
async fn is_healthy_true_after_successful_call() {
    let ep = endpoint().await;
    let (bucket, storage) = fresh_bucket_and_storage().await;
    put_fixture(&ep, &bucket, "ok.txt", b"x", "text/plain").await;
    let _ = storage.get("ok.txt").await.unwrap();
    assert!(storage.is_healthy());
}
