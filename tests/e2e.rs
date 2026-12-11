//! End-to-end tests for the Rendition HTTP API.
//!
//! These tests spin up the full application router (real `LocalStorage` + real
//! libvips transform pipeline) against a temporary asset directory and drive it
//! via [`axum_test::TestServer`].

use axum::http::{header, HeaderValue, StatusCode};
use axum_test::TestServer;
use libvips::{ops, VipsApp};
use std::fs;
use std::sync::OnceLock;
use tempfile::TempDir;

// Keep a process-lifetime VipsApp so fixture creation doesn't trigger
// vips_shutdown.  The transform pipeline creates its own static VipsApp via
// the same pattern; libvips handles double-init as a no-op.
static TEST_VIPS: OnceLock<VipsApp> = OnceLock::new();

fn ensure_vips() {
    TEST_VIPS.get_or_init(|| VipsApp::new("rendition_e2e", false).expect("vips init failed"));
}

fn make_fixture_jpeg(w: i32, h: i32) -> Vec<u8> {
    ensure_vips();
    let img = ops::black_with_opts(w, h, &ops::BlackOptions { bands: 3 })
        .expect("failed to create fixture image");
    ops::jpegsave_buffer(&img).expect("failed to encode fixture JPEG")
}

async fn setup() -> (TempDir, TestServer) {
    let dir = TempDir::new().expect("failed to create temp dir");
    let jpeg = make_fixture_jpeg(64, 64);
    fs::write(dir.path().join("sample.jpg"), &jpeg).expect("failed to write fixture");

    let config = rendition::config::AppConfig {
        assets_path: dir.path().to_path_buf(),
        ..rendition::config::AppConfig::default()
    };
    let app = rendition::build_app(&config)
        .await
        .expect("LocalStorage backend cannot fail to build");
    let server = TestServer::new(app).expect("failed to build test server");
    (dir, server)
}

// ---------------------------------------------------------------------------
// Health endpoint
// ---------------------------------------------------------------------------

#[tokio::test]
async fn health_returns_ok() {
    let (_dir, server) = setup().await;
    let resp = server.get("/health").await;
    assert_eq!(resp.status_code(), StatusCode::OK);
    let body: serde_json::Value = resp.json();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["service"], "rendition");
}

// ---------------------------------------------------------------------------
// Asset serving
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cdn_serves_existing_jpeg() {
    let (_dir, server) = setup().await;
    let resp = server.get("/cdn/sample.jpg").await;
    assert_eq!(resp.status_code(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/jpeg")
    );
    assert!(!resp.as_bytes().is_empty());
}

#[tokio::test]
async fn cdn_returns_404_for_missing_asset() {
    let (_dir, server) = setup().await;
    let resp = server.get("/cdn/does-not-exist.jpg").await;
    assert_eq!(resp.status_code(), StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------
// Format conversion
// ---------------------------------------------------------------------------

#[tokio::test]
async fn auto_serves_each_clients_variant_on_cache_hits() {
    let (dir, server) = setup().await;
    let variant = |accept| {
        server
            .get("/cdn/sample.jpg")
            .add_query_param("fmt", "auto")
            .add_header(header::ACCEPT, HeaderValue::from_static(accept))
    };
    let jpeg = variant("*/*").await;
    let webp = variant("image/webp").await;
    for (response, mime) in [(&jpeg, "image/jpeg"), (&webp, "image/webp")] {
        response.assert_status_ok();
        assert_eq!(response.headers()[header::CONTENT_TYPE], mime);
        assert_eq!(response.headers()[header::VARY], "Accept");
    }
    assert!(jpeg.as_bytes().starts_with(&[0xff, 0xd8]));
    assert_eq!(webp.as_bytes().get(8..12), Some(&b"WEBP"[..]));

    // Only a transform-cache hit can deliver the image after its source is removed.
    fs::remove_file(dir.path().join("sample.jpg")).unwrap();
    for (accept, original) in [("image/webp,image/jpeg;q=0.5", webp), ("*/*", jpeg)] {
        let cached = variant(accept).await;
        cached.assert_status_ok();
        assert_eq!(cached.as_bytes(), original.as_bytes());
        assert_eq!(
            cached.headers()[header::CONTENT_TYPE],
            original.headers()[header::CONTENT_TYPE]
        );
        assert_eq!(cached.headers()[header::VARY], "Accept");
    }
    let explicit = server
        .get("/cdn/sample.jpg")
        .add_query_param("fmt", "webp")
        .await;
    explicit.assert_status_ok();
    assert!(!explicit.headers().contains_key(header::VARY));
}

#[tokio::test]
async fn auto_preserves_alpha_even_with_an_explicit_jpeg_in_cache() {
    let (dir, server) = setup().await;
    let path = dir.path().join("alpha.png");
    image::RgbaImage::from_pixel(2, 2, image::Rgba([1, 2, 3, 100]))
        .save(&path)
        .unwrap();
    let explicit = server
        .get("/cdn/alpha.png")
        .add_query_param("fmt", "jpeg")
        .await;
    explicit.assert_status_ok();
    let auto = || server.get("/cdn/alpha.png").add_query_param("fmt", "auto");
    let png = auto().await;
    png.assert_status_ok();
    assert_eq!(png.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(
        image::load_from_memory(png.as_bytes())
            .unwrap()
            .to_rgba8()
            .get_pixel(0, 0)[3],
        100
    );
    fs::remove_file(path).unwrap();
    let cached = auto()
        .add_header(
            header::ACCEPT,
            HeaderValue::from_static("image/jpeg, image/png"),
        )
        .await;
    cached.assert_status_ok();
    assert_eq!(cached.headers()[header::VARY], "Accept");
    assert_eq!(cached.as_bytes(), png.as_bytes());
}

#[tokio::test]
async fn auto_respects_all_accept_fields_and_varies_errors() {
    let (_dir, server) = setup().await;
    let auto = || server.get("/cdn/sample.jpg").add_query_param("fmt", "auto");
    let response = auto()
        .add_header(header::ACCEPT, HeaderValue::from_static("image/jpeg;q=0.5"))
        .add_header(
            header::ACCEPT,
            HeaderValue::from_static("image/avif,image/webp"),
        )
        .await;
    response.assert_status_ok();
    let expected = if rendition::transform::avif_supported() {
        assert_eq!(response.as_bytes().get(4..12), Some(&b"ftypavif"[..]));
        "image/avif"
    } else {
        "image/webp"
    };
    assert_eq!(response.headers()[header::CONTENT_TYPE], expected);
    for accept in ["text/html", "image/*;q=0", "image/png"] {
        let rejected = auto()
            .add_header(header::ACCEPT, HeaderValue::from_static(accept))
            .await;
        rejected.assert_status(StatusCode::NOT_ACCEPTABLE);
        assert_eq!(rejected.headers()[header::VARY], "Accept");
    }
    let missing = server
        .get("/cdn/missing.jpg")
        .add_query_param("fmt", "auto")
        .await;
    missing.assert_status(StatusCode::NOT_FOUND);
    assert_eq!(missing.headers()[header::VARY], "Accept");
    let invalid = auto().add_query_param("wid", "abc").await;
    invalid.assert_status(StatusCode::BAD_REQUEST);
    assert_eq!(invalid.headers()[header::VARY], "Accept");
}

#[tokio::test]
async fn cdn_converts_to_webp() {
    let (_dir, server) = setup().await;
    let resp = server
        .get("/cdn/sample.jpg")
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
async fn cdn_converts_to_avif() {
    if !rendition::transform::avif_supported() {
        eprintln!("skipping cdn_converts_to_avif: libvips on this host has no AVIF saver");
        return;
    }
    let (_dir, server) = setup().await;
    let resp = server
        .get("/cdn/sample.jpg")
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
async fn cdn_converts_to_png() {
    let (_dir, server) = setup().await;
    let resp = server
        .get("/cdn/sample.jpg")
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

// ---------------------------------------------------------------------------
// Resize
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cdn_resizes_by_width() {
    let (_dir, server) = setup().await;
    let resp = server
        .get("/cdn/sample.jpg")
        .add_query_param("wid", "32")
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);
    assert!(!resp.as_bytes().is_empty());
}

#[tokio::test]
async fn cdn_resizes_with_crop_fit() {
    let (_dir, server) = setup().await;
    let resp = server
        .get("/cdn/sample.jpg")
        .add_query_param("wid", "20")
        .add_query_param("hei", "40")
        .add_query_param("fit", "crop")
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);
}

// ---------------------------------------------------------------------------
// Quality
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cdn_accepts_quality_param() {
    let (_dir, server) = setup().await;
    let resp = server
        .get("/cdn/sample.jpg")
        .add_query_param("fmt", "webp")
        .add_query_param("qlt", "50")
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);
}

// ---------------------------------------------------------------------------
// Rotate & flip
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cdn_rotates_90_degrees() {
    let (_dir, server) = setup().await;
    let resp = server
        .get("/cdn/sample.jpg")
        .add_query_param("rotate", "90")
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);
}

#[tokio::test]
async fn cdn_flips_horizontally() {
    let (_dir, server) = setup().await;
    let resp = server
        .get("/cdn/sample.jpg")
        .add_query_param("flip", "h")
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);
}

// ---------------------------------------------------------------------------
// Error cases
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cdn_returns_500_for_invalid_crop() {
    let (_dir, server) = setup().await;
    let resp = server
        .get("/cdn/sample.jpg")
        .add_query_param("crop", "bad,data")
        .await;
    assert_eq!(resp.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
}
