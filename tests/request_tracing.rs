//! Verify request IDs and the JSON fields emitted by the public router.
#[path = "support/request_logs.rs"]
mod request_logs;

use rendition::config::AppConfig;
use std::path::PathBuf;

#[tokio::test]
async fn public_access_logs_correlate_responses_without_raw_request_data() {
    use axum::{
        body::Body,
        http::{header, Request},
    };
    use serde_json::Value;
    use tower::Service;
    use uuid::Uuid;

    let logs = request_logs::RequestLogs::capture();
    let mut router = rendition::build_app(&AppConfig {
        assets_path: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets"),
        ..Default::default()
    })
    .await
    .unwrap();

    let supplied = Uuid::new_v4();
    let requests = [
        (
            Request::get("/health?signature=private-query")
                .header("x-request-id", supplied.to_string()),
            "/health",
            200,
        ),
        (
            Request::get("/cdn/sample.png").header(header::RANGE, "bytes=0-2"),
            "/cdn/*asset_path",
            206,
        ),
        (
            Request::get("/cdn/sample.png?layer=private-watermark.png"),
            "/cdn/*asset_path",
            404,
        ),
        (
            Request::head("/cdn/sample.png").header("x-request-id", "private-invalid-id"),
            "/cdn/*asset_path",
            200,
        ),
        (
            Request::get("/private-unmatched")
                .header("x-request-id", supplied.to_string())
                .header("x-request-id", supplied.to_string()),
            "<unmatched>",
            404,
        ),
        (
            Request::get("/cdn/private-key.png").header(header::CONTENT_LENGTH, u64::MAX),
            "/cdn/*asset_path",
            413,
        ),
    ];
    let mut expected = Vec::new();
    for (i, (builder, path, status)) in requests.into_iter().enumerate() {
        let req = builder
            .header(header::AUTHORIZATION, "Bearer private-credential")
            .body(Body::empty())
            .unwrap();
        let method = req.method().clone();
        let response = router.as_service().call(req).await.unwrap();
        assert_eq!(response.status().as_u16(), status);
        let id = Uuid::parse_str(response.headers()["x-request-id"].to_str().unwrap()).unwrap();
        if i == 0 {
            assert_eq!(id, supplied);
        } else {
            assert_eq!(id.get_version_num(), 4);
            assert!(expected.iter().all(|(_, _, _, previous)| previous != &id));
        }
        expected.push((method, path, status, id));
    }

    let events = logs.events();
    let lines = serde_json::to_string(&events).unwrap();
    for secret in [
        "private-query",
        "private-credential",
        "private-invalid-id",
        "private-unmatched",
        "private-key.png",
        "private-watermark.png",
    ] {
        assert!(!lines.contains(secret));
    }
    let events: Vec<Value> = events
        .into_iter()
        .filter(|e| e["target"] == "rendition::http" && e["fields"]["message"] == "response ready")
        .collect();
    assert_eq!(events.len(), expected.len());
    for (event, (method, path, status, id)) in events.iter().zip(expected) {
        assert!(event["timestamp"].is_string());
        assert_eq!(event["fields"]["status"], status);
        assert!(event["fields"]["latency_us"].is_u64());
        let span = &event["spans"][0];
        assert_eq!(span["listener"], "cdn");
        assert_eq!(span["method"], method.as_str());
        assert_eq!(span["path"], path);
        assert_eq!(span["request_id"], id.to_string());
    }
}
