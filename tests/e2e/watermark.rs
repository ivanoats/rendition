use super::setup;
use axum::http::{header, StatusCode};
use axum_test::TestResponse;
use image::{Rgb, RgbImage, Rgba, RgbaImage};
use std::fs;

fn png(response: TestResponse) -> RgbaImage {
    response.assert_status_ok();
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
    image::load_from_memory(response.as_bytes())
        .unwrap()
        .to_rgba8()
}

#[tokio::test]
async fn placement_uses_the_resized_canvas_and_precedes_rotation() {
    let (dir, server) = setup().await;
    let background = Rgba([0, 0, 0, 255]);
    let logo = Rgba([240, 50, 20, 255]);
    RgbaImage::from_pixel(16, 12, background)
        .save(dir.path().join("base.png"))
        .unwrap();
    fs::create_dir(dir.path().join("brand")).unwrap();
    RgbaImage::from_pixel(2, 2, logo)
        .save(dir.path().join("brand/logo.png"))
        .unwrap();
    let request = || {
        server
            .get("/cdn/base.png")
            .add_query_param("wid", "8")
            .add_query_param("layer", "brand/logo.png")
    };
    for (position, x, y) in [
        ("center", 3, 2),
        ("topleft", 0, 0),
        ("topright", 6, 0),
        ("bottomleft", 0, 4),
        ("bottomright", 6, 4),
    ] {
        let output = png(request().add_query_param("layer_pos", position).await);
        assert_eq!(output.dimensions(), (8, 6));
        for (col, row, pixel) in output.enumerate_pixels() {
            let covered = (x..x + 2).contains(&col) && (y..y + 2).contains(&row);
            assert_eq!(
                *pixel,
                if covered { logo } else { background },
                "{position} at ({col},{row})"
            );
        }
    }
    let rotated = png(request()
        .add_query_param("layer_pos", "bottomright")
        .add_query_param("rotate", "90")
        .await);
    assert_eq!(rotated.dimensions(), (6, 8));
    assert_eq!(*rotated.get_pixel(0, 7), logo);
    assert_eq!(*rotated.get_pixel(5, 7), background);
}

#[tokio::test]
async fn opacity_scales_existing_alpha_and_blends_over_transparent_pixels() {
    let (dir, server) = setup().await;
    let base = RgbaImage::from_fn(3, 1, |x, _| Rgba([0, 0, 200, if x == 0 { 0 } else { 255 }]));
    base.save(dir.path().join("base.png")).unwrap();
    RgbaImage::from_fn(3, 1, |x, _| Rgba([200, 0, 0, if x == 2 { 0 } else { 128 }]))
        .save(dir.path().join("logo.png"))
        .unwrap();
    let output = png(server
        .get("/cdn/base.png")
        .add_query_param("layer", "logo.png")
        .add_query_param("layer_opacity", "50")
        .await);
    for (pixel, expected) in
        output
            .pixels()
            .zip([[200, 0, 0, 64], [50, 0, 150, 255], [0, 0, 200, 255]])
    {
        assert!(
            pixel
                .0
                .iter()
                .zip(expected)
                .all(|(a, b)| a.abs_diff(b) <= 1),
            "{pixel:?} vs {expected:?}"
        );
    }
}

#[tokio::test]
async fn oversized_opaque_layer_is_clipped_and_preserves_16_bit_color() {
    let (dir, server) = setup().await;
    let base = image::ImageBuffer::from_pixel(2, 2, Rgb([20001u16, 30003, 40005]));
    base.save(dir.path().join("base.png")).unwrap();
    let logo = image::ImageBuffer::from_fn(4, 1, |x, _| Rgb([1000u16 * x as u16, 7001, 7101]));
    logo.save(dir.path().join("logo.png")).unwrap();
    let res = server
        .get("/cdn/base.png")
        .add_query_param("layer", "logo.png")
        .add_query_param("layer_pos", "bottomright")
        .add_query_param("layer_opacity", "50")
        .await;
    res.assert_status_ok();
    let image = image::load_from_memory(res.as_bytes()).unwrap();
    let rgb = image.as_rgb16().expect("16-bit opaque source");
    assert_eq!(rgb.dimensions(), (2, 2));
    assert_eq!(rgb.get_pixel(0, 0), base.get_pixel(0, 0));
    for x in 0..2 {
        let expected =
            (u32::from(base.get_pixel(x, 1)[0]) + u32::from(logo.get_pixel(x + 2, 0)[0])) / 2;
        assert!(rgb.get_pixel(x, 1)[0].abs_diff(expected as u16) <= 1);
    }
}

#[tokio::test]
async fn cache_distinguishes_layers_and_normalizes_defaults_and_zero_opacity() {
    let (dir, server) = setup().await;
    RgbaImage::from_pixel(5, 5, Rgba([10, 20, 30, 100]))
        .save(dir.path().join("base.png"))
        .unwrap();
    for (file, color) in [("red.png", [200, 0, 0]), ("blue.png", [0, 0, 200])] {
        RgbImage::from_pixel(1, 1, Rgb(color))
            .save(dir.path().join(file))
            .unwrap();
    }
    let request = || server.get("/cdn/base.png").add_query_param("fmt", "auto");
    let original = png(request().await);
    let request_layer = || request().add_query_param("layer", "red.png");
    let red = png(request_layer().await);
    let blue = png(request().add_query_param("layer", "blue.png").await);
    assert_eq!(*red.get_pixel(2, 2), Rgba([200, 0, 0, 255]));
    assert_eq!(*blue.get_pixel(2, 2), Rgba([0, 0, 200, 255]));
    let half = png(request_layer().add_query_param("layer_opacity", "50").await);
    assert_ne!(half, red);
    assert_ne!(half, original);
    fs::remove_file(dir.path().join("red.png")).unwrap();
    fs::remove_file(dir.path().join("base.png")).unwrap();
    let cached = request_layer()
        .add_query_param("layer_pos", "center")
        .add_query_param("layer_opacity", "100")
        .await;
    assert_eq!(cached.headers()[header::VARY], "Accept");
    assert_eq!(png(cached), red);
    assert_eq!(
        png(request()
            .add_query_param("layer", "absent.png")
            .add_query_param("layer_opacity", "0")
            .await),
        original
    );
}

#[tokio::test]
async fn invalid_or_missing_layers_never_return_an_unmarked_success() {
    let (dir, server) = setup().await;
    for query in [
        "layer=",
        "layer=%2Flogo.png",
        "layer=foo%2F..%2Flogo.png",
        "layer=foo%5Clogo.png",
        "layer=logo%00.png",
        "layer=https%3A%2F%2Fexample.test%2Flogo",
        "layer_pos=center",
        "layer_opacity=0",
        "layer=logo&layer_pos=unknown",
        "layer=logo&layer_opacity=101",
        "layer=logo&layer_opacity=-1",
        "layer=one&layer=two",
    ] {
        server
            .get("/cdn/missing.png")
            .add_raw_query_param(query)
            .await
            .assert_status(StatusCode::BAD_REQUEST);
    }
    let request = || {
        server
            .get("/cdn/sample.jpg")
            .add_query_param("layer", "logo.png")
            .add_query_param("fmt", "png")
    };
    request().await.assert_status(StatusCode::NOT_FOUND);
    fs::write(dir.path().join("logo.png"), b"invalid image").unwrap();
    request()
        .await
        .assert_status(StatusCode::INTERNAL_SERVER_ERROR);
    RgbImage::from_pixel(2, 2, Rgb([255, 0, 0]))
        .save(dir.path().join("logo.png"))
        .unwrap();
    assert_eq!(
        *png(request().await).get_pixel(32, 32),
        Rgba([255, 0, 0, 255])
    );
}

#[tokio::test]
async fn stored_image_and_watermark_each_obey_the_configured_byte_limit() {
    use axum::http::HeaderValue;
    use rendition::config::AppConfig;

    let dir = tempfile::tempdir().unwrap();
    let mut image = super::FIXTURE_JPEG.to_vec();
    let limit = image.len().max(1024);
    image.resize(limit, 0);
    std::fs::write(dir.path().join("source.jpg"), &image).unwrap();
    std::fs::write(dir.path().join("mark.jpg"), &image).unwrap();
    image.push(0);
    std::fs::write(dir.path().join("large.jpg"), &image).unwrap();

    let config = AppConfig {
        assets_path: dir.path().into(),
        max_payload_bytes: limit as u64,
        ..AppConfig::default()
    };
    let server = axum_test::TestServer::new(rendition::build_app(&config).await.unwrap()).unwrap();
    server
        .get("/cdn/source.jpg")
        .add_query_param("layer", "mark.jpg")
        .await
        .assert_status_ok();
    let denied = server
        .get("/cdn/large.jpg")
        .add_header(header::RANGE, HeaderValue::from_static("bytes=0-1"))
        .await;
    denied.assert_status(StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(denied.headers()[header::CACHE_CONTROL], "no-store");
    server
        .get("/cdn/source.jpg")
        .add_query_param("layer", "large.jpg")
        .await
        .assert_status(StatusCode::PAYLOAD_TOO_LARGE);
    server
        .get("/cdn/source.jpg")
        .add_query_param("layer", "large.jpg")
        .add_query_param("layer_opacity", "0")
        .await
        .assert_status_ok();

    // Replacing the rejected input makes the identical composite request succeed.
    std::fs::write(dir.path().join("large.jpg"), &image[..limit]).unwrap();
    server
        .get("/cdn/source.jpg")
        .add_query_param("layer", "large.jpg")
        .await
        .assert_status_ok();
}
