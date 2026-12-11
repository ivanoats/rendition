//! Run with a container engine and cargo test --test redis_embargo -- --ignored.
#[path = "support/request_logs.rs"]
mod request_logs;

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

#[tokio::test]
#[ignore = "requires a Redis testcontainer"]
async fn admin_mutations_invalidate_cdn_cache_and_append_actor_and_snapshots() {
    use sha2::{Digest, Sha256};
    let redis = redis().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("launch")).unwrap();
    let path = "launch/clip.mp4";
    std::fs::write(dir.path().join(path), b"video").unwrap();
    let token = uuid::Uuid::new_v4().to_string();
    let hash = hex::encode(Sha256::digest(token.as_bytes()));
    let config = AppConfig {
        redis_url: Some(redis_url(&redis).await),
        redis_allow_plaintext: true,
        assets_path: dir.path().into(),
        admin_api_keys: vec![hash.clone()],
        ..Default::default()
    };
    let logs = request_logs::RequestLogs::capture();
    let (cdn, admin) = rendition::build_routers(&config).await.unwrap();
    let cdn = TestServer::new(cdn).unwrap();
    let admin = TestServer::new(admin.unwrap()).unwrap();
    let collection = "/admin/embargoes";
    let item = format!("{collection}/{path}");
    let asset = format!("/cdn/{path}");
    let auth = HeaderValue::from_str(&format!("Bearer {token}")).unwrap();
    let create = serde_json::json!({"asset_path":path,"embargo_until":Utc::now()+TimeDelta::hours(1),"note":"launch"});
    cdn.get(collection).await.assert_status_not_found();
    admin.get(&asset).await.assert_status_not_found();
    cdn.get(&asset).await.assert_status_ok(); // cache a negative decision
    for req in [
        admin.get(collection),
        admin.get(&item),
        admin.post(collection),
        admin.put(&item),
        admin.delete(&item),
    ] {
        req.await.assert_status(StatusCode::UNAUTHORIZED);
    }
    admin
        .post(collection)
        .add_header(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer invalid"),
        )
        .json(&create)
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    let supplied_id = uuid::Uuid::new_v4().to_string();
    let created = admin
        .post(collection)
        .add_header(header::AUTHORIZATION, auth.clone())
        .add_header(
            header::HeaderName::from_static("x-request-id"),
            HeaderValue::from_str(&supplied_id).unwrap(),
        )
        .json(&create)
        .await;
    created.assert_status(StatusCode::CREATED);
    assert_eq!(created.headers()["surrogate-key"], "asset:launch/clip.mp4");
    let request_id = created.headers()["x-request-id"]
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(request_id, supplied_id);
    let events = logs.events();
    assert!(!serde_json::to_string(&events).unwrap().contains(&token));
    let scope_for_create = |event: &&serde_json::Value| {
        event["spans"][0]["listener"] == "admin" && event["spans"][0]["request_id"] == supplied_id
    };
    let correlated: Vec<_> = events.iter().filter(scope_for_create).collect();
    assert!(correlated.iter().any(|e| e["target"] == "rendition::http"
        && e["fields"]["status"] == 201
        && e["spans"][0]["path"] == collection));
    assert!(correlated.iter().any(|e| e["target"] == "rendition::audit"
        && e["fields"]["action"] == "create"
        && e["fields"]["request_id"] == supplied_id));
    assert!(events.iter().any(|e| e["target"] == "rendition::http"
        && e["fields"]["status"] == 401
        && e["spans"][0]["listener"] == "admin"));
    let first = created.json::<EmbargoRecord>();
    assert_eq!(first.created_by, format!("api-key:{}", &hash[..16]));
    cdn.get(&asset)
        .await
        .assert_status(StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    admin
        .post(collection)
        .add_header(header::AUTHORIZATION, auth.clone())
        .json(&create)
        .await
        .assert_status(StatusCode::CONFLICT);
    let changed = admin
        .put(&item)
        .add_header(header::AUTHORIZATION, auth.clone())
        .json(&serde_json::json!({"note":null}))
        .await
        .json::<EmbargoRecord>();
    assert_eq!(changed.created_at, first.created_at);
    assert_eq!(changed.note, None);
    assert_eq!(
        admin
            .get(&item)
            .add_header(header::AUTHORIZATION, auth.clone())
            .await
            .json::<EmbargoRecord>(),
        changed
    );
    assert_eq!(
        admin
            .get(collection)
            .add_header(header::AUTHORIZATION, auth.clone())
            .await
            .json::<Vec<EmbargoRecord>>(),
        [changed]
    );
    admin
        .put(&item)
        .add_header(header::AUTHORIZATION, auth.clone())
        .json(&serde_json::json!({"created_by":"spoof"}))
        .await
        .assert_status_bad_request();
    cdn.get(&asset)
        .await
        .assert_status(StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    let release = Utc::now() + TimeDelta::seconds(2);
    admin
        .put(&item)
        .add_header(header::AUTHORIZATION, auth.clone())
        .json(&serde_json::json!({"embargo_until": release}))
        .await
        .assert_status_ok();
    let wait = (release - Utc::now()).to_std().unwrap_or_default();
    tokio::time::sleep(wait + std::time::Duration::from_millis(10)).await;
    cdn.get(&asset).await.assert_status_ok();
    admin
        .post(collection)
        .add_header(header::AUTHORIZATION, auth.clone())
        .json(&create)
        .await
        .assert_status(StatusCode::CREATED);
    cdn.get(&asset)
        .await
        .assert_status(StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
    let lifted = admin
        .delete(&item)
        .add_header(header::AUTHORIZATION, auth.clone())
        .await;
    lifted.assert_status(StatusCode::NO_CONTENT);
    cdn.get(&asset).await.assert_status_ok();
    admin
        .delete(&item)
        .add_header(header::AUTHORIZATION, auth.clone())
        .await
        .assert_status_not_found();
    admin
        .get(&item)
        .add_header(header::AUTHORIZATION, auth)
        .await
        .assert_status_not_found();
    assert_eq!(cli(&redis, &["XLEN", "embargo-audit"]).await, "5");
    let events = cli(&redis, &["XRANGE", "embargo-audit", "-", "+"]).await;
    for field in [
        "create",
        "update",
        "delete",
        path,
        &request_id,
        &first.created_by,
        "before",
        "after",
    ] {
        assert!(events.contains(field), "missing audit field {field}");
    }
    assert!(!events.contains(&token));
}

#[tokio::test]
#[ignore = "requires a Redis testcontainer"]
async fn admin_cannot_change_an_embargo_if_the_audit_append_fails() {
    use sha2::{Digest, Sha256};
    let redis = redis().await;
    let token = uuid::Uuid::new_v4().to_string();
    let config = AppConfig {
        redis_url: Some(redis_url(&redis).await),
        redis_allow_plaintext: true,
        admin_api_keys: vec![hex::encode(Sha256::digest(token.as_bytes()))],
        ..Default::default()
    };
    let (_, admin) = rendition::build_routers(&config).await.unwrap();
    let admin = TestServer::new(admin.unwrap()).unwrap();
    let path = "hold.mp4";
    let store = connect(&redis).await;
    store.put(record(path)).await.unwrap();
    assert_eq!(
        cli(&redis, &["SET", "embargo-audit", "wrong type"]).await,
        "OK"
    );
    admin
        .delete("/admin/embargoes/hold.mp4")
        .add_header(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        )
        .await
        .assert_status(StatusCode::SERVICE_UNAVAILABLE);
    assert!(store.get(path).await.unwrap().is_some());
}

#[tokio::test]
#[ignore = "requires a Redis testcontainer"]
async fn authenticated_presets_persist_and_change_cdn_output() {
    use image::GenericImageView;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};

    let redis = redis().await;
    let assets = tempfile::tempdir().unwrap();
    image::RgbImage::from_pixel(48, 48, image::Rgb([10, 20, 30]))
        .save(assets.path().join("product.png"))
        .unwrap();
    let token = uuid::Uuid::new_v4().to_string();
    let hash = hex::encode(Sha256::digest(token.as_bytes()));
    let config = AppConfig {
        assets_path: assets.path().into(),
        redis_url: Some(redis_url(&redis).await),
        redis_allow_plaintext: true,
        admin_api_keys: vec![hash.clone()],
        max_dimension: 64,
        ..Default::default()
    };
    let (cdn, admin) = rendition::build_routers(&config).await.unwrap();
    let cdn = TestServer::new(cdn).unwrap();
    let admin_router = admin.unwrap();
    let other_client = TestServer::new(admin_router.clone()).unwrap();
    let admin = TestServer::new(admin_router).unwrap();
    let collection = "/admin/presets";
    let item = "/admin/presets/thumbnail";
    let media = "/cdn/product.png";
    let create = json!({"name":"thumbnail","params":{"wid":12,"hei":8,"fit":"stretch","sharp":1}});
    for req in [
        admin.get(collection),
        admin.get(item),
        admin.post(collection),
        admin.put(item),
        admin.delete(item),
    ] {
        req.await.assert_status(StatusCode::UNAUTHORIZED);
    }
    cdn.get(collection).await.assert_status_not_found();
    let auth = HeaderValue::from_str(&format!("Bearer {token}")).unwrap();
    for bad in [
        json!({"name":"bad/name","params":{}}),
        json!({"name":"nested","params":{"preset":"another"}}),
        json!({"name":"badformat","params":{"fmt":"pnng"}}),
        json!({"name":"badfit","params":{"fit":"stetch"}}),
        json!({"name":"big","params":{"wid":65}}),
    ] {
        admin
            .post(collection)
            .add_header(header::AUTHORIZATION, auth.clone())
            .json(&bad)
            .await
            .assert_status_bad_request();
    }
    let new_preset = |client: &TestServer| {
        client
            .post(collection)
            .add_header(header::AUTHORIZATION, auth.clone())
            .json(&create)
    };
    let (a, b) = tokio::join!(new_preset(&admin), new_preset(&other_client));
    let (created, duplicate) = if a.status_code() == StatusCode::CREATED {
        (a, b)
    } else {
        (b, a)
    };
    created.assert_status(StatusCode::CREATED);
    duplicate.assert_status(StatusCode::CONFLICT);
    let record = created.json::<Value>();
    assert_eq!(record["created_by"], format!("api-key:{}", &hash[..16]));
    assert_eq!(record["params"], create["params"]);
    assert_eq!(
        admin
            .get(item)
            .add_header(header::AUTHORIZATION, auth.clone())
            .await
            .json::<Value>(),
        record
    );
    assert_eq!(
        admin
            .get(collection)
            .add_header(header::AUTHORIZATION, auth.clone())
            .await
            .json::<Value>(),
        json!([record])
    );
    let media_request = || cdn.get(media).add_query_param("preset", "thumbnail");
    let dimensions = |r: axum_test::TestResponse| {
        r.assert_status_ok();
        image::load_from_memory(r.as_bytes()).unwrap().dimensions()
    };
    assert_eq!(dimensions(media_request().await), (12, 8));
    assert_eq!(
        dimensions(media_request().add_query_param("wid", "9").await),
        (9, 8)
    );

    admin
        .put(item)
        .add_header(header::AUTHORIZATION, auth.clone())
        .json(&json!({"params":{"fmt":"pnng"}}))
        .await
        .assert_status_bad_request();
    assert_eq!(dimensions(media_request().await), (12, 8));
    let changed = admin
        .put(item)
        .add_header(header::AUTHORIZATION, auth.clone())
        .json(&json!({"params":{"wid":6,"fmt":"png"}}))
        .await;
    changed.assert_status_ok();
    let changed = changed.json::<Value>();
    assert_eq!(changed["created_at"], record["created_at"]);
    assert_eq!(changed["created_by"], record["created_by"]);
    assert_eq!(dimensions(media_request().await), (6, 6));
    let independent = TestServer::new(rendition::build_app(&config).await.unwrap()).unwrap();
    assert_eq!(
        dimensions(
            independent
                .get(media)
                .add_query_param("preset", "thumbnail")
                .await
        ),
        (6, 6)
    );
    admin
        .delete(item)
        .add_header(header::AUTHORIZATION, auth.clone())
        .await
        .assert_status(StatusCode::NO_CONTENT);
    independent
        .get(media)
        .add_query_param("preset", "thumbnail")
        .await
        .assert_status_not_found();
    admin
        .put(item)
        .add_header(header::AUTHORIZATION, auth.clone())
        .json(&json!({"params":{}}))
        .await
        .assert_status_not_found();
    admin
        .delete(item)
        .add_header(header::AUTHORIZATION, auth)
        .await
        .assert_status_not_found();
}

#[tokio::test]
#[ignore = "requires a Redis testcontainer"]
async fn admin_purge_removes_cached_sources_and_watermark_dependents() {
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    let redis = redis().await;
    let assets = tempfile::tempdir().unwrap();
    for name in ["first.png", "second.png", "logo.png"] {
        image::RgbaImage::from_pixel(8, 8, image::Rgba([12, 30, 60, 255]))
            .save(assets.path().join(name))
            .unwrap();
    }
    let token = uuid::Uuid::new_v4().to_string();
    let config = AppConfig {
        assets_path: assets.path().into(),
        redis_url: Some(redis_url(&redis).await),
        redis_allow_plaintext: true,
        admin_api_keys: vec![hex::encode(Sha256::digest(token.as_bytes()))],
        ..Default::default()
    };
    let (cdn, admin) = rendition::build_routers(&config).await.unwrap();
    let cdn = TestServer::new(cdn).unwrap();
    let admin = TestServer::new(admin.unwrap()).unwrap();
    let branded = || {
        cdn.get("/cdn/second.png")
            .add_query_param("layer", "logo.png")
    };
    cdn.get("/cdn/first.png").await.assert_status_ok();
    cdn.get("/cdn/second.png").await.assert_status_ok();
    branded().await.assert_status_ok();
    for name in ["first.png", "second.png", "logo.png"] {
        std::fs::remove_file(assets.path().join(name)).unwrap();
    }
    let url = "/admin/purge";
    cdn.post(url).await.assert_status_not_found();
    let paths = json!({"paths":["first.png","logo.png","logo.png"]});
    admin
        .post(url)
        .json(&paths)
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
    let authorized = || {
        admin.post(url).add_header(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        )
    };
    authorized()
        .json(&json!({"paths":["first.png","../invalid"]}))
        .await
        .assert_status_bad_request();
    cdn.get("/cdn/first.png").await.assert_status_ok();
    branded().await.assert_status_ok();
    let reply = authorized().json(&paths).await;
    reply.assert_status_ok();
    assert_eq!(reply.json::<Value>(), json!({"purged_count":2}));
    cdn.get("/cdn/first.png").await.assert_status_not_found();
    branded().await.assert_status_not_found();
    cdn.get("/cdn/second.png").await.assert_status_ok();
}

#[tokio::test]
#[ignore = "requires a Redis testcontainer"]
async fn admin_limit_checks_chunked_json_before_writing() {
    use axum::{body::Body, http::Request};
    use bytes::Bytes;
    use futures_util::stream;
    use sha2::{Digest, Sha256};
    use std::convert::Infallible;
    use tower::Service;

    let redis = redis().await;
    let token = uuid::Uuid::new_v4().to_string();
    // Above Axum's default 2 MiB extractor limit.
    let limit = 2 * 1024 * 1024 + 256;
    let config = AppConfig {
        max_payload_bytes: limit as u64,
        redis_url: Some(redis_url(&redis).await),
        redis_allow_plaintext: true,
        admin_api_keys: vec![hex::encode(Sha256::digest(token.as_bytes()))],
        ..Default::default()
    };
    let (_, admin) = rendition::build_routers(&config).await.unwrap();
    let admin = admin.unwrap();
    for declared in [None, Some(limit + 1)] {
        let unread = stream::poll_fn(|_| -> std::task::Poll<Option<Result<Bytes, Infallible>>> {
            panic!("an unauthorized body must not be polled")
        });
        let mut request = Request::post("/admin/presets");
        if let Some(length) = declared {
            request = request.header(header::CONTENT_LENGTH, length);
        }
        let request = request.body(Body::from_stream(unread)).unwrap();
        let response = admin.clone().as_service().call(request).await.unwrap();
        let expected = if declared.is_some() {
            StatusCode::PAYLOAD_TOO_LARGE
        } else {
            StatusCode::UNAUTHORIZED
        };
        assert_eq!(response.status(), expected);
    }
    for (name, extra, expected) in [
        ("oversize", 1, StatusCode::PAYLOAD_TOO_LARGE),
        ("boundary", 0, StatusCode::CREATED),
    ] {
        let json = serde_json::json!({"name":name, "params":{"wid":10}}).to_string();
        let padding = Bytes::from(vec![b' '; limit + extra - json.len()]);
        let body = Body::from_stream(stream::iter([
            Ok::<_, Infallible>(Bytes::from(json)),
            Ok(padding),
        ]));
        let request = Request::post("/admin/presets")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .unwrap();
        let reply = admin.clone().as_service().call(request).await.unwrap();
        assert_eq!(reply.status(), expected);
        assert!(uuid::Uuid::parse_str(reply.headers()["x-request-id"].to_str().unwrap()).is_ok());
        assert_eq!(reply.headers()[header::CACHE_CONTROL], "no-store");
    }
    assert_eq!(cli(&redis, &["EXISTS", "preset:oversize"]).await, "0");
    assert_eq!(cli(&redis, &["EXISTS", "preset:boundary"]).await, "1");
}
