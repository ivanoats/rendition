use super::setup;
use axum::http::{header, HeaderValue, Method, StatusCode};
use std::fs;

#[tokio::test]
async fn videos_pass_through_with_full_and_partial_headers() {
    let (dir, server) = setup().await;
    let data: Vec<u8> = (0..=255u8).cycle().take(1500).collect();
    for (name, mime) in [
        ("show.MP4", "video/mp4"),
        ("show.webm", "video/webm"),
        ("show.mov", "video/quicktime"),
    ] {
        fs::write(dir.path().join(name), &data).unwrap();
        let path = format!("/cdn/{name}");
        let request = || server.get(&path).add_query_param("fmt", "auto");
        let full = request().await;
        full.assert_status_ok();
        assert_eq!(full.as_bytes().as_ref(), data.as_slice());
        assert_eq!(full.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(full.headers()[header::CONTENT_TYPE], mime);
        assert_eq!(full.headers()[header::CONTENT_LENGTH], "1500");
        assert!(!full.headers().contains_key(header::CONTENT_RANGE));
        assert!(!full.headers().contains_key(header::VARY));
        for (spec, first, end) in [
            ("bytes=0-1023", 0, 1024),
            ("bytes=8-8", 8, 9),
            ("Bytes=1490-", 1490, 1500),
            ("bytes=-12", 1488, 1500),
            ("bytes=1498-999999999999999999999999", 1498, 1500),
            ("bytes=-2000", 0, 1500),
        ] {
            let partial = request()
                .add_header(header::RANGE, HeaderValue::from_static(spec))
                .await;
            partial.assert_status(StatusCode::PARTIAL_CONTENT);
            assert_eq!(partial.headers()[header::ACCEPT_RANGES], "bytes");
            assert_eq!(partial.headers()[header::CONTENT_TYPE], mime);
            assert_eq!(
                partial.headers()[header::CONTENT_LENGTH],
                (end - first).to_string()
            );
            assert_eq!(
                partial.headers()[header::CONTENT_RANGE],
                format!("bytes {first}-{}/1500", end - 1)
            );
            assert_eq!(partial.as_bytes().as_ref(), &data[first..end]);
        }
    }
}

#[tokio::test]
async fn rejects_invalid_multiple_and_unsatisfiable_ranges_with_the_object_length() {
    let (dir, server) = setup().await;
    fs::write(dir.path().join("clip.mp4"), b"abc").unwrap();
    let request = || server.get("/cdn/clip.mp4");
    for spec in [
        "bytes=1-0",
        "bytes=0-1,2-2",
        "bytes=3-",
        "bytes=-0",
        "bytes=-",
        "bytes=+0-2",
        "bytes=0- 2",
        "bytes=999999999999999999999999-",
    ] {
        let res = request()
            .add_header(header::RANGE, HeaderValue::from_static(spec))
            .await;
        res.assert_status(StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(res.headers()[header::CONTENT_RANGE], "bytes */3");
        assert!(res.as_bytes().is_empty());
    }
    let repeated = request()
        .add_header(header::RANGE, HeaderValue::from_static("bytes=0-0"))
        .add_header(header::RANGE, HeaderValue::from_static("bytes=1-1"))
        .await;
    repeated.assert_status(StatusCode::RANGE_NOT_SATISFIABLE);
    fs::write(dir.path().join("empty.webm"), []).unwrap();
    let empty = server.get("/cdn/empty.webm").await;
    empty.assert_status_ok();
    assert_eq!(empty.headers()[header::CONTENT_LENGTH], "0");
    let partial = server
        .get("/cdn/empty.webm")
        .add_header(header::RANGE, HeaderValue::from_static("bytes=0-"))
        .await;
    partial.assert_status(StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(partial.headers()[header::CONTENT_RANGE], "bytes */0");
    server
        .get("/cdn/missing.mov")
        .add_header(header::RANGE, HeaderValue::from_static("bytes=3-"))
        .await
        .assert_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn head_unknown_units_and_unmatched_if_range_describe_the_full_video() {
    let (dir, server) = setup().await;
    fs::write(dir.path().join("clip.mp4"), b"abcdef").unwrap();
    let path = "/cdn/clip.mp4";
    let head = server
        .method(Method::HEAD, path)
        .add_header(header::RANGE, HeaderValue::from_static("bytes=0-0"))
        .await;
    head.assert_status_ok();
    assert!(head.as_bytes().is_empty());
    assert_eq!(head.headers()[header::CONTENT_LENGTH], "6");
    let unknown = server
        .get(path)
        .add_header(header::RANGE, HeaderValue::from_static("items=0-1"))
        .await;
    let conditional = server
        .get(path)
        .add_header(header::RANGE, HeaderValue::from_static("bytes=0-1"))
        .add_header(header::IF_RANGE, HeaderValue::from_static("\"old\""))
        .await;
    for full in [unknown, conditional] {
        full.assert_status_ok();
        assert_eq!(full.as_bytes().as_ref(), b"abcdef");
        assert!(!full.headers().contains_key(header::CONTENT_RANGE));
    }
}

#[tokio::test]
async fn image_ranges_select_the_encoded_variant_and_cache_the_whole_image() {
    let (dir, server) = setup().await;
    super::write_edge_fixture(&dir);
    let request = || {
        server
            .get("/cdn/edges.png")
            .add_query_params([("fmt", "auto"), ("wid", "13")])
            .add_header(header::ACCEPT, HeaderValue::from_static("image/jpeg"))
    };
    let part = request()
        .add_header(header::RANGE, HeaderValue::from_static("bytes=0-11"))
        .await;
    part.assert_status(StatusCode::PARTIAL_CONTENT);
    assert!(part.as_bytes().starts_with(&[0xff, 0xd8, 0xff]));
    assert_eq!(part.headers()[header::VARY], "Accept");
    fs::remove_file(dir.path().join("edges.png")).unwrap();
    let full = request().await;
    full.assert_status_ok();
    assert_eq!(full.headers()[header::ACCEPT_RANGES], "bytes");
    let bytes = full.as_bytes();
    assert_eq!(
        part.headers()[header::CONTENT_RANGE],
        format!("bytes 0-11/{}", bytes.len())
    );
    assert_eq!(part.as_bytes().as_ref(), &bytes[..12]);
    let tail = request()
        .add_header(header::RANGE, HeaderValue::from_static("bytes=-8"))
        .await;
    tail.assert_status(StatusCode::PARTIAL_CONTENT);
    assert_eq!(tail.headers()[header::CONTENT_TYPE], "image/jpeg");
    assert_eq!(tail.as_bytes().as_ref(), &bytes[bytes.len() - 8..]);
}
