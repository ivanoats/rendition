//! Run with a container engine and cargo test --test redis_embargo -- --ignored.
use std::time::Duration;

use axum::http::{header, HeaderValue, StatusCode};
use axum_test::TestServer;
use chrono::{TimeDelta, Utc};
use rendition::config::AppConfig;
use rendition::embargo::{
    EmbargoRecord, EmbargoStore, EmbargoStoreError, EmbargoUpdate, RedisEmbargoStore,
};
use testcontainers_modules::{
    redis::Redis,
    testcontainers::{core::ExecCommand, runners::AsyncRunner, ContainerAsync, ImageExt},
};

async fn redis() -> ContainerAsync<Redis> {
    Redis::default()
        .with_tag("7.4-alpine")
        .with_cmd([
            "redis-server",
            "--appendonly",
            "yes",
            "--appendfsync",
            "always",
        ])
        .start()
        .await
        .unwrap()
}

async fn redis_url(redis: &ContainerAsync<Redis>) -> String {
    let host = redis.get_host().await.unwrap();
    let port = redis.get_host_port_ipv4(6379).await.unwrap();
    format!("redis://{host}:{port}")
}

async fn connect(redis: &ContainerAsync<Redis>) -> RedisEmbargoStore {
    RedisEmbargoStore::connect_with_transport(&redis_url(redis).await, true)
        .await
        .unwrap()
}

async fn cli(redis: &ContainerAsync<Redis>, args: &[&str]) -> String {
    let cmd = ["redis-cli", "--raw"]
        .into_iter()
        .chain(args.iter().copied());
    let mut result = redis.exec(ExecCommand::new(cmd)).await.unwrap();
    String::from_utf8(result.stdout_to_vec().await.unwrap())
        .unwrap()
        .trim()
        .to_owned()
}

fn record(path: &str) -> EmbargoRecord {
    EmbargoRecord::new(
        path.into(),
        Utc::now() + TimeDelta::hours(1),
        "editor".into(),
        Some("Launch".into()),
    )
    .unwrap()
}

#[tokio::test]
#[ignore = "requires a Redis testcontainer"]
async fn configured_cdn_rechecks_embargoes_before_serving_warm_images_and_composites() {
    let redis = redis().await;
    let store = connect(&redis).await;
    let dir = tempfile::tempdir().unwrap();
    for name in ["base.png", "mark.png"] {
        image::RgbaImage::from_pixel(8, 8, image::Rgba([12, 30, 60, 255]))
            .save(dir.path().join(name))
            .unwrap();
    }
    let config = AppConfig {
        redis_url: Some(redis_url(&redis).await),
        redis_allow_plaintext: true,
        embargo_cache_ttl_seconds: 0,
        assets_path: dir.path().into(),
        embargo_info_url: Some("https://example.com/media-policy".parse().unwrap()),
        ..Default::default()
    };
    let server = TestServer::new(rendition::build_app(&config).await.unwrap()).unwrap();
    let plain = "/cdn/base.png";
    let composite = || server.get(plain).add_query_param("layer", "mark.png");
    server.get(plain).await.assert_status_ok();
    composite().await.assert_status_ok();
    // Both variants now exist only in the transform cache.
    for name in ["base.png", "mark.png"] {
        std::fs::remove_file(dir.path().join(name)).unwrap();
    }
    store.put(record("base.png")).await.unwrap();
    let denied = server
        .get(plain)
        .add_header(header::RANGE, HeaderValue::from_static("bytes=0-7"))
        .await;
    denied.assert_status(StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    denied.assert_text("asset unavailable");
    assert_eq!(
        denied.headers()[header::LINK],
        "<https://example.com/media-policy>; rel=\"blocked-by\""
    );
    store.delete("base.png").await.unwrap();
    store.put(record("mark.png")).await.unwrap();
    server.get(plain).await.assert_status_ok();
    composite()
        .await
        .assert_status(StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    store.delete("mark.png").await.unwrap();
    composite().await.assert_status_ok();
}

#[tokio::test]
#[ignore = "requires a Redis testcontainer"]
async fn cached_release_time_rechecks_redis_for_expiry_or_extension() {
    let redis = redis().await;
    let store = connect(&redis).await;
    let dir = tempfile::tempdir().unwrap();
    let config = AppConfig {
        redis_url: Some(redis_url(&redis).await),
        redis_allow_plaintext: true,
        assets_path: dir.path().into(),
        ..Default::default()
    };
    let server = TestServer::new(rendition::build_app(&config).await.unwrap()).unwrap();
    let deadline = Utc::now() + TimeDelta::seconds(2);
    for path in ["release.mp4", "extended.mp4"] {
        std::fs::write(dir.path().join(path), b"video bytes").unwrap();
        store
            .put(EmbargoRecord {
                embargo_until: deadline,
                ..record(path)
            })
            .await
            .unwrap();
        server
            .get(&format!("/cdn/{path}"))
            .await
            .assert_status(StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    }
    store
        .update(
            "extended.mp4",
            EmbargoUpdate {
                embargo_until: Some(Utc::now() + TimeDelta::hours(1)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    tokio::time::sleep(
        (deadline - Utc::now()).to_std().unwrap_or_default() + Duration::from_millis(20),
    )
    .await;
    let released = server
        .get("/cdn/release.mp4")
        .add_header(header::RANGE, HeaderValue::from_static("bytes=0-4"))
        .await;
    released.assert_status(StatusCode::PARTIAL_CONTENT);
    released.assert_text("video");
    server
        .get("/cdn/extended.mp4")
        .await
        .assert_status(StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
}

#[tokio::test]
#[ignore = "requires a Redis testcontainer"]
async fn independent_clients_create_edit_and_lift_exact_paths() {
    let redis = redis().await;
    let writer = connect(&redis).await;
    let other = connect(&redis).await;
    let path = "launch/[hero]*.jpg";
    let original = record(path);
    let (a, b) = tokio::join!(writer.put(original.clone()), other.put(original.clone()));
    assert!(matches!(
        (a, b),
        (Ok(()), Err(EmbargoStoreError::AlreadyExists))
            | (Err(EmbargoStoreError::AlreadyExists), Ok(()))
    ));
    assert_eq!(other.get(path).await.unwrap(), Some(original.clone()));
    assert_eq!(writer.get("launch/h.jpg").await.unwrap(), None);
    let deadline = Utc::now() + TimeDelta::hours(2);
    let (a, b) = tokio::join!(
        writer.update(
            path,
            EmbargoUpdate {
                embargo_until: Some(deadline),
                ..Default::default()
            }
        ),
        other.update(
            path,
            EmbargoUpdate {
                note: Some(None),
                ..Default::default()
            }
        )
    );
    a.unwrap();
    b.unwrap();
    let expected = EmbargoRecord {
        embargo_until: deadline,
        note: None,
        ..original
    };
    let second = record("launch/h.jpg");
    writer.put(second.clone()).await.unwrap();
    assert_eq!(cli(&redis, &["SET", "preset:demo", "{}"]).await, "OK");
    assert_eq!(
        writer.list_active().await.unwrap(),
        [expected, second.clone()]
    );
    other.delete(path).await.unwrap();
    assert_eq!(writer.get(path).await.unwrap(), None);
    assert!(matches!(
        writer.delete(path).await,
        Err(EmbargoStoreError::NotFound)
    ));
    assert!(matches!(
        writer
            .update(
                path,
                EmbargoUpdate {
                    embargo_until: Some(deadline),
                    ..Default::default()
                }
            )
            .await,
        Err(EmbargoStoreError::NotFound)
    ));
    assert_eq!(writer.list_active().await.unwrap(), [second]);
}

#[tokio::test]
#[ignore = "requires a Redis testcontainer"]
async fn deadline_changes_set_native_expiry_and_expired_paths_can_be_reused() {
    let redis = redis().await;
    let store = connect(&redis).await;
    let item = record("release.jpg");
    store.put(item.clone()).await.unwrap();
    let args = ["PEXPIRETIME", "embargo:release.jpg"];
    let original_ms: i64 = cli(&redis, &args).await.parse().unwrap();
    let stored_deadline = chrono::DateTime::from_timestamp_millis(original_ms).unwrap();
    assert!(stored_deadline >= item.embargo_until);
    assert!(stored_deadline - item.embargo_until < TimeDelta::milliseconds(1));
    let note = EmbargoUpdate {
        note: Some(Some("new".into())),
        ..Default::default()
    };
    assert_eq!(
        store
            .update(&item.asset_path, note)
            .await
            .unwrap()
            .note
            .as_deref(),
        Some("new")
    );
    assert_eq!(cli(&redis, &args).await, original_ms.to_string());
    let past = EmbargoUpdate {
        embargo_until: Some(Utc::now() - TimeDelta::hours(1)),
        ..Default::default()
    };
    assert!(matches!(
        store.update(&item.asset_path, past).await,
        Err(EmbargoStoreError::InvalidInput(_))
    ));
    assert_eq!(cli(&redis, &args).await, original_ms.to_string());
    let deadline = Utc::now() + TimeDelta::seconds(1);
    store
        .update(
            &item.asset_path,
            EmbargoUpdate {
                embargo_until: Some(deadline),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while cli(&redis, &["EXISTS", "embargo:release.jpg"]).await != "0" {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(store.get(&item.asset_path).await.unwrap(), None);
    assert!(store.list_active().await.unwrap().is_empty());
    store.put(item).await.unwrap();
}

#[tokio::test]
#[ignore = "requires a Redis testcontainer"]
async fn active_record_and_absolute_expiry_survive_redis_restart() {
    let redis = redis().await;
    let item = record("campaign/hero.jpg");
    let store = connect(&redis).await;
    store.put(item.clone()).await.unwrap();
    // Docker may assign a different host port on restart. Exercise reconnection
    // while this endpoint is stable, then open a fresh store after restarting.
    let closed: u32 = cli(
        &redis,
        &["CLIENT", "KILL", "TYPE", "normal", "SKIPME", "yes"],
    )
    .await
    .parse()
    .unwrap();
    assert!(closed > 0);
    assert_eq!(
        store.get(&item.asset_path).await.unwrap(),
        Some(item.clone())
    );
    drop(store);
    let args = ["PEXPIRETIME", "embargo:campaign/hero.jpg"];
    let expiry = cli(&redis, &args).await;
    redis.stop().await.unwrap();
    redis.start().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while cli(&redis, &["PING"]).await != "PONG" {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        connect(&redis).await.get(&item.asset_path).await.unwrap(),
        Some(item)
    );
    assert_eq!(cli(&redis, &args).await, expiry);
}

#[tokio::test]
#[ignore = "requires a Redis testcontainer"]
async fn malformed_or_miskeyed_records_surface_as_errors() {
    let redis = redis().await;
    let store = connect(&redis).await;
    // A stale imported record without a Redis expiry must never grant delivery.
    let mut stale = record("hero.jpg");
    stale.created_at = Utc::now() - TimeDelta::days(1);
    stale.embargo_until = Utc::now() - TimeDelta::hours(1);
    let raw = serde_json::to_string(&stale).unwrap();
    assert_eq!(cli(&redis, &["SET", "embargo:hero.jpg", &raw]).await, "OK");
    assert!(matches!(
        store.get("hero.jpg").await,
        Err(EmbargoStoreError::Backend)
    ));
    for value in [
        "{".to_owned(),
        serde_json::to_string(&record("other.jpg")).unwrap(),
    ] {
        assert_eq!(
            cli(&redis, &["SET", "embargo:hero.jpg", &value]).await,
            "OK"
        );
        assert!(matches!(
            store.get("hero.jpg").await,
            Err(EmbargoStoreError::CorruptRecord)
        ));
        assert!(matches!(
            store.list_active().await,
            Err(EmbargoStoreError::CorruptRecord)
        ));
    }
}
