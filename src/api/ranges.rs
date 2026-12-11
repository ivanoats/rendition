use axum::{
    body::Body,
    http::{header, HeaderMap, Method, StatusCode},
    response::Response,
};
use std::ops::Range;

use crate::{
    cache::CachedResponse,
    storage::{ByteSelection, StorageBackend},
};

pub(super) fn requested(method: &Method, headers: &HeaderMap) -> ByteSelection {
    // We do not emit a strong validator, so If-Range cannot match.
    if method != Method::GET || headers.contains_key(header::IF_RANGE) {
        return ByteSelection::All;
    }
    let mut values = headers.get_all(header::RANGE).iter();
    let Some(value) = values.next() else {
        return ByteSelection::All;
    };
    let Some((unit, spec)) = value.to_str().ok().and_then(|s| s.trim().split_once('=')) else {
        return ByteSelection::None;
    };
    if !unit.trim_end().eq_ignore_ascii_case("bytes") {
        return ByteSelection::All;
    }
    if unit != unit.trim_end() || values.next().is_some() {
        return ByteSelection::None;
    }
    let Some((first, last)) = spec.split_once('-') else {
        return ByteSelection::None;
    };
    let range = match (first, last) {
        ("", suffix) => decimal(suffix).map(ByteSelection::Suffix),
        (start, "") => decimal(start).map(|first| ByteSelection::From { first, last: None }),
        (start, end) => decimal(start)
            .zip(decimal(end))
            .map(|(first, last)| ByteSelection::From {
                first,
                last: Some(last),
            }),
    };
    range.unwrap_or(ByteSelection::None)
}

// A decimal end or suffix larger than u64 still covers the end of any object.
fn decimal(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(raw.parse().unwrap_or(u64::MAX))
}

fn response(
    selection: ByteSelection,
    total: u64,
    content_type: &'static str,
    body: impl FnOnce(Range<u64>) -> Body,
) -> Response {
    let mut response = Response::builder().header(header::ACCEPT_RANGES, "bytes");
    let Some(range) = selection.resolve(total) else {
        return response
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{total}"))
            .header(header::CONTENT_LENGTH, 0)
            .body(Body::empty())
            .expect("valid range headers");
    };
    if selection != ByteSelection::All {
        response = response.status(StatusCode::PARTIAL_CONTENT).header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{total}", range.start, range.end - 1),
        );
    }
    response
        .header(header::CONTENT_LENGTH, range.end - range.start)
        .header(header::CONTENT_TYPE, content_type)
        .body(body(range))
        .expect("valid asset headers")
}

pub(super) fn image(selection: ByteSelection, image: CachedResponse) -> Response {
    response(
        selection,
        image.data.len() as u64,
        image.content_type,
        |range| Body::from(image.data.slice(range.start as usize..range.end as usize)),
    )
}

pub(super) async fn video<S: StorageBackend>(
    storage: &S,
    path: &str,
    content_type: &'static str,
    selection: ByteSelection,
    method: &Method,
) -> Response {
    let read = if method == Method::HEAD {
        ByteSelection::None
    } else {
        selection
    };
    match storage.open_media(path, read).await {
        Ok(media) => response(selection, media.total, content_type, |range| {
            if method == Method::HEAD {
                return Body::empty();
            }
            Body::from_stream(media.into_stream(range.end - range.start))
        }),
        Err(err) => super::storage_error_response(path, err),
    }
}
