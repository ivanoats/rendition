//! Shared inbound request limits for the CDN and admin listeners.
use axum::{
    body::{Body, HttpBody},
    extract::{DefaultBodyLimit, Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    Router,
};
use bytes::BytesMut;
use futures_util::StreamExt;

#[derive(Clone, Copy)]
pub(crate) enum Listener {
    Cdn,
    Admin,
}

pub(crate) fn limit_requests(router: Router, max: u64, listener: Listener) -> Router {
    let extractor_limit = usize::try_from(max).unwrap_or(usize::MAX);
    router
        .layer(DefaultBodyLimit::max(extractor_limit))
        .layer(middleware::from_fn_with_state((max, listener), enforce))
}

fn reject(status: StatusCode) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")]).into_response()
}

async fn enforce(
    State((limit, listener)): State<(u64, Listener)>,
    req: Request,
    next: Next,
) -> Response {
    let declared = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|h| h.to_str().ok()?.parse::<u64>().ok());
    let hint = req.body().size_hint();
    if declared.is_some_and(|size| size > limit) || hint.lower() > limit {
        return reject(StatusCode::PAYLOAD_TOO_LARGE);
    }
    if hint.upper().is_some_and(|size| size <= limit) {
        return next.run(req).await;
    }

    // Routes such as GET /cdn/* never extract a body. Count unknown-length
    // bodies before dispatch so chunked requests obey the same ceiling.
    let (parts, body) = req.into_parts();
    let mut stream = body.into_data_stream();
    let mut remaining = limit;
    let mut data = BytesMut::new();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            return reject(StatusCode::BAD_REQUEST);
        };
        let Some(left) = remaining.checked_sub(chunk.len() as u64) else {
            return reject(StatusCode::PAYLOAD_TOO_LARGE);
        };
        remaining = left;
        // Only the admin listener currently has body-consuming handlers.
        if matches!(listener, Listener::Admin) {
            data.extend_from_slice(&chunk);
        }
    }
    next.run(Request::from_parts(parts, Body::from(data.freeze())))
        .await
}
