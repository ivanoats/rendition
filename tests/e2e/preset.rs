use axum::http::{header, HeaderValue, StatusCode};
use axum_test::TestServer;
use image::GenericImageView;
use rendition::{config::AppConfig, preset::PresetStore, transform::TransformParams};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

#[derive(Default)]
struct TestStore {
    thumbnail: Mutex<Option<TransformParams>>,
}

#[axum::async_trait]
impl PresetStore for TestStore {
    async fn get(&self, name: &str) -> anyhow::Result<Option<TransformParams>> {
        match name {
            "thumbnail" => Ok(self.thumbnail.lock().unwrap().clone()),
            "unavailable" => anyhow::bail!("internal store failure"),
            _ => Ok(None),
        }
    }
}

async fn server_with_store(store: Arc<TestStore>) -> (TempDir, TestServer) {
    let dir = TempDir::new().unwrap();
    super::write_edge_fixture(&dir);
    let config = AppConfig {
        assets_path: dir.path().into(),
        max_dimension: 64,
        ..Default::default()
    };
    let app = rendition::build_app_with_presets(&config, store)
        .await
        .unwrap();
    (dir, TestServer::new(app).unwrap())
}

#[tokio::test]
async fn smart_crop_checks_resolved_dimensions_before_fetching_assets() {
    let store = Arc::new(TestStore::default());
    *store.thumbnail.lock().unwrap() = Some(TransformParams {
        wid: Some(65),
        hei: Some(20),
        fit: Some("smart".into()),
        fmt: Some("auto".into()),
        ..Default::default()
    });
    let (_dir, server) = server_with_store(store).await;
    for (key, value) in [("preset", "thumbnail"), ("wid", "0"), ("hei", "65")] {
        let rejected = server
            .get("/cdn/missing.png")
            .add_query_params([("fit", "smart"), (key, value)])
            .await;
        rejected.assert_status(StatusCode::BAD_REQUEST);
    }
    let accepted = server
        .get("/cdn/edges.png")
        .add_query_params([("preset", "thumbnail"), ("wid", "64")])
        .add_header(header::ACCEPT, HeaderValue::from_static("image/png"))
        .await;
    accepted.assert_status_ok();
    assert_eq!(accepted.headers()[header::VARY], "Accept");
    assert_eq!(
        image::load_from_memory(accepted.as_bytes())
            .unwrap()
            .dimensions(),
        (64, 20)
    );
}

#[tokio::test]
async fn preset_inherits_settings_and_shares_cache_with_explicit_transforms() {
    let store = Arc::new(TestStore::default());
    *store.thumbnail.lock().unwrap() = Some(TransformParams {
        wid: Some(12),
        hei: Some(6),
        fit: Some("stretch".into()),
        fmt: Some("auto".into()),
        ..Default::default()
    });
    let (dir, server) = server_with_store(store.clone()).await;
    let request = || {
        server
            .get("/cdn/edges.png")
            .add_query_param("preset", "thumbnail")
    };
    let inherited = request()
        .add_header(header::ACCEPT, HeaderValue::from_static("image/png"))
        .await;
    inherited.assert_status_ok();
    assert_eq!(inherited.headers()[header::VARY], "Accept");
    assert_eq!(
        image::load_from_memory(inherited.as_bytes())
            .unwrap()
            .dimensions(),
        (12, 6)
    );

    let overridden = request()
        .add_query_params([("wid", "9"), ("fmt", "png")])
        .await;
    overridden.assert_status_ok();
    assert!(!overridden.headers().contains_key(header::VARY));
    assert_eq!(
        image::load_from_memory(overridden.as_bytes())
            .unwrap()
            .dimensions(),
        (9, 6)
    );

    // With the source gone, only a lookup using the same effective parameters can succeed.
    std::fs::remove_file(dir.path().join("edges.png")).unwrap();
    let direct = server
        .get("/cdn/edges.png")
        .add_query_params([
            ("wid", "9"),
            ("hei", "6"),
            ("fit", "stretch"),
            ("fmt", "png"),
        ])
        .await;
    direct.assert_status_ok();
    assert_eq!(direct.as_bytes(), overridden.as_bytes());
    store.thumbnail.lock().unwrap().as_mut().unwrap().wid = Some(9);
    let updated = request()
        .add_header(header::ACCEPT, HeaderValue::from_static("image/png"))
        .await;
    updated.assert_status_ok();
    assert_eq!(updated.headers()[header::VARY], "Accept");
    assert_eq!(updated.as_bytes(), overridden.as_bytes());
    *store.thumbnail.lock().unwrap() = None;
    request().await.assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn explicit_watermark_and_sharpening_options_override_stored_values() {
    use rendition::transform::{LayerPosition, Watermark};
    let store = Arc::new(TestStore::default());
    *store.thumbnail.lock().unwrap() = Some(TransformParams {
        watermark: Some(Watermark::new("logo.png".into(), LayerPosition::Center, 30).unwrap()),
        unsharp: Some("3,1.5,1,0".parse().unwrap()),
        ..Default::default()
    });
    let (dir, server) = server_with_store(store).await;
    image::RgbImage::from_pixel(2, 2, image::Rgb([250, 10, 10]))
        .save(dir.path().join("logo.png"))
        .unwrap();
    let response = server
        .get("/cdn/edges.png")
        .add_query_params([
            ("preset", "thumbnail"),
            ("layer_pos", "topright"),
            ("layer_opacity", "100"),
            ("sharp", "0"),
        ])
        .await;
    response.assert_status_ok();
    let direct = server
        .get("/cdn/edges.png")
        .add_query_params([("layer", "logo.png"), ("layer_pos", "topright")])
        .await;
    direct.assert_status_ok();
    assert_eq!(direct.as_bytes(), response.as_bytes());
    assert_eq!(
        image::load_from_memory(response.as_bytes())
            .unwrap()
            .get_pixel(47, 0),
        image::Rgba([250, 10, 10, 255])
    );
}

#[tokio::test]
async fn invalid_unknown_and_unavailable_presets_are_distinct() {
    let (_dir, server) = server_with_store(Arc::new(TestStore::default())).await;
    server.get("/cdn/edges.png").await.assert_status_ok();
    for name in ["", "two words", "a/b", &"a".repeat(65)] {
        server
            .get("/cdn/edges.png")
            .add_query_param("preset", name)
            .await
            .assert_status(StatusCode::BAD_REQUEST);
    }
    server
        .get("/cdn/edges.png")
        .add_raw_query_param("preset=a&preset=b")
        .await
        .assert_status(StatusCode::BAD_REQUEST);
    for name in ["unknown-1", &"A".repeat(64)] {
        server
            .get("/cdn/edges.png")
            .add_query_param("preset", name)
            .await
            .assert_status(StatusCode::NOT_FOUND);
    }
    let error = server
        .get("/cdn/edges.png")
        .add_query_params([("preset", "unavailable"), ("fmt", "auto")])
        .await;
    error.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(error.text(), "preset store unavailable");
    assert_eq!(error.headers()[header::VARY], "Accept");
}
