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

#[path = "e2e/preset.rs"]
mod preset;
#[path = "e2e/ranges.rs"]
mod ranges;
#[path = "e2e/watermark.rs"]
mod watermark;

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

fn write_edge_fixture(dir: &TempDir) -> image::RgbaImage {
    let image = image::RgbaImage::from_fn(48, 24, |x, y| {
        let level: u8 = [64, 175, 98, 112][(x / 6 % 4) as usize];
        image::Rgba([level, level, level, (25 + 5 * y) as u8])
    });
    image.save(dir.path().join("edges.png")).unwrap();
    image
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

#[tokio::test]
async fn sharpening_preset_and_custom_masks_change_edges_and_preserve_alpha() {
    let (dir, server) = setup().await;
    let source = write_edge_fixture(&dir);
    let preset = server
        .get("/cdn/edges.png")
        .add_query_param("sharp", "1")
        .await;
    preset.assert_status_ok();
    let mut outputs = Vec::new();
    for mask in [
        "3,1.5,1,0",
        "1,1.5,1,0",
        "3,0.7,1,0",
        "3,1.5,0.3,0",
        "3,1.5,1,5",
    ] {
        let res = server
            .get("/cdn/edges.png")
            .add_query_param("unsharp", mask)
            .await;
        res.assert_status_ok();
        outputs.push(image::load_from_memory(res.as_bytes()).unwrap().to_rgba8());
    }
    for variant in &outputs[1..] {
        assert_ne!(
            outputs[0].as_raw(),
            variant.as_raw(),
            "each mask control affects the pixels"
        );
    }
    outputs.push(
        image::load_from_memory(preset.as_bytes())
            .unwrap()
            .to_rgba8(),
    );
    for output in outputs {
        assert_eq!(output.dimensions(), source.dimensions());
        assert!(
            output.get_pixel(5, 12)[0] < source.get_pixel(5, 12)[0],
            "dark side of edge"
        );
        assert!(
            output.get_pixel(6, 12)[0] > source.get_pixel(6, 12)[0],
            "light side of edge"
        );
        assert!(
            output
                .pixels()
                .zip(source.pixels())
                .all(|(a, b)| a[3] == b[3]),
            "alpha changed"
        );
    }
}

#[tokio::test]
async fn sharpening_preserves_grayscale_depth_and_alpha() {
    let (dir, server) = setup().await;
    let source = image::ImageBuffer::from_fn(24, 12, |x, y| {
        image::LumaA([
            if x < 12 { 16001u16 } else { 47003 },
            (x * 1927 + y * 53) as u16,
        ])
    });
    source.save(dir.path().join("gray.png")).unwrap();
    for mask in ["0,0.5,3,2", "3,1,2,0"] {
        let res = server
            .get("/cdn/gray.png")
            .add_query_param("unsharp", mask)
            .await;
        res.assert_status_ok();
        let output = image::load_from_memory(res.as_bytes()).unwrap();
        let output = output
            .as_luma_alpha16()
            .expect("expected 16-bit grayscale and alpha");
        assert!(output.get_pixel(11, 6)[0] < source.get_pixel(11, 6)[0]);
        assert!(
            output
                .pixels()
                .zip(source.pixels())
                .all(|(a, b)| a[1] == b[1]),
            "alpha changed for {mask}"
        );
    }
}

#[tokio::test]
async fn sharpening_uses_output_pixels_and_caches_equivalent_masks() {
    let (dir, server) = setup().await;
    write_edge_fixture(&dir);
    let geometry = || {
        server
            .get("/cdn/edges.png")
            .add_query_param("crop", "2,2,40,18")
            .add_query_param("wid", "20")
            .add_query_param("fmt", "auto")
    };
    let resized = geometry().await;
    resized.assert_status_ok();
    fs::write(dir.path().join("resized.png"), resized.as_bytes()).unwrap();
    let reference = server
        .get("/cdn/resized.png")
        .add_query_param("unsharp", "2,1,2,1")
        .await;
    reference.assert_status_ok();
    let custom = geometry().add_query_param("unsharp", "2,1,2,1").await;
    custom.assert_status_ok();
    assert_eq!(
        image::load_from_memory(custom.as_bytes()).unwrap(),
        image::load_from_memory(reference.as_bytes()).unwrap()
    );
    let preset = geometry().add_query_param("sharp", "1").await;
    preset.assert_status_ok();
    assert_ne!(custom.as_bytes(), resized.as_bytes());
    assert_ne!(custom.as_bytes(), preset.as_bytes());

    fs::remove_file(dir.path().join("edges.png")).unwrap();
    for (mask, cached) in [
        ("2,1.00,2,1", &custom),
        ("0,0.5,3,2", &preset),
        ("2,1,0,1", &resized),
    ] {
        let hit = geometry()
            .add_query_param("sharp", "1")
            .add_query_param("unsharp", mask)
            .await;
        hit.assert_status_ok();
        assert_eq!(hit.headers()[header::VARY], "Accept");
        assert_eq!(hit.as_bytes(), cached.as_bytes());
    }
    let off = geometry().add_query_param("sharp", "0").await;
    off.assert_status_ok();
    assert_eq!(off.as_bytes(), resized.as_bytes());
}

#[tokio::test]
async fn sharpening_rejects_invalid_inputs_before_storage() {
    let (_dir, server) = setup().await;
    for (key, value) in [
        ("sharp", "2"),
        ("sharp", "true"),
        ("unsharp", ""),
        ("unsharp", "1,2,3"),
        ("unsharp", "1,2,3,4,5"),
        ("unsharp", "-1,1,1,0"),
        ("unsharp", "101,1,1,0"),
        ("unsharp", "1,0,1,0"),
        ("unsharp", "1,11,1,0"),
        ("unsharp", "1,NaN,1,0"),
        ("unsharp", "1,1,inf,0"),
        ("unsharp", "1,1,-1,0"),
        ("unsharp", "1,1,1,-1"),
    ] {
        let res = server
            .get("/cdn/missing.png")
            .add_query_param("fmt", "auto")
            .add_query_param(key, value)
            .await;
        res.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(res.headers()[header::VARY], "Accept");
    }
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

#[tokio::test]
async fn smart_crop_keeps_an_off_center_subject_in_landscape_and_portrait_thumbnails() {
    use image::{Rgb, RgbImage};
    let (dir, server) = setup().await;
    let landscape = RgbImage::from_fn(300, 100, |x, y| {
        let dx = x as i32 - 250;
        let dy = y as i32 - 50;
        if dx * dx + dy * dy <= 18 * 18 {
            Rgb([235, 35, 15])
        } else {
            Rgb([100, 100, 100])
        }
    });
    let portrait = image::imageops::rotate90(&landscape);
    for (file, source) in [("landscape.png", landscape), ("portrait.png", portrait)] {
        source.save(dir.path().join(file)).unwrap();
        for fit in ["crop", "smart"] {
            let response = server
                .get(&format!("/cdn/{file}"))
                .add_query_params([("wid", "50"), ("hei", "50"), ("fit", fit)])
                .await;
            response.assert_status_ok();
            let thumbnail = image::load_from_memory(response.as_bytes())
                .unwrap()
                .to_rgb8();
            assert_eq!(thumbnail.dimensions(), (50, 50), "{file} {fit}");
            let subject_pixels = thumbnail
                .pixels()
                .filter(|p| p[0] > 180 && p[1] < 60)
                .count();
            if fit == "smart" {
                // At half scale the disc covers about 250 pixels; tolerate resampling at its edge.
                assert!(
                    subject_pixels >= 220,
                    "{file} kept {subject_pixels} subject pixels"
                );
            } else {
                assert_eq!(subject_pixels, 0, "{file} center crop");
            }
        }
    }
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
