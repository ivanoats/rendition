//! HTTP middleware shared by the CDN and admin listeners.
mod request_trace;
pub(crate) use request_trace::trace_requests;

use axum::{
    body::{Body, HttpBody},
    extract::{DefaultBodyLimit, MatchedPath, Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    Router,
};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use std::time::Duration;

use crate::config::AppConfig;

#[derive(Clone, Copy)]
pub(crate) enum Listener {
    Cdn,
    Admin,
}

/// Check available size metadata before authorization or body I/O.
pub(crate) fn check_body_length(router: Router, limit: u64) -> Router {
    router.layer(middleware::from_fn_with_state(limit, check_length))
}

pub(crate) fn limit_body_reads(router: Router, config: &AppConfig, listener: Listener) -> Router {
    let limit = config.max_payload_bytes;
    let deadline = Duration::from_millis(config.request_timeout_ms);
    router
        .layer(DefaultBodyLimit::max(
            usize::try_from(limit).unwrap_or(usize::MAX),
        ))
        .layer(middleware::from_fn_with_state(
            (limit, deadline, listener),
            enforce,
        ))
}

fn reject(status: StatusCode) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")]).into_response()
}

async fn check_length(State(limit): State<u64>, req: Request, next: Next) -> Response {
    let declared = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|h| h.to_str().ok()?.parse::<u64>().ok());
    if declared.is_some_and(|size| size > limit) || req.body().size_hint().lower() > limit {
        return reject(StatusCode::PAYLOAD_TOO_LARGE);
    }
    next.run(req).await
}

async fn enforce(
    State((limit, deadline, listener)): State<(u64, Duration, Listener)>,
    req: Request,
    next: Next,
) -> Response {
    if req.body().size_hint().upper() == Some(0) {
        return next.run(req).await;
    }

    // Only matched, authenticated admin routes consume bodies. CDN and
    // fallback handlers still enforce the limit without retaining the bytes.
    let keep =
        matches!(listener, Listener::Admin) && req.extensions().get::<MatchedPath>().is_some();
    let (parts, body) = req.into_parts();
    match tokio::time::timeout(deadline, read_body(body, limit, keep)).await {
        Ok(Ok(bytes)) => {
            next.run(Request::from_parts(parts, Body::from(bytes)))
                .await
        }
        Ok(Err(status)) => reject(status),
        Err(_) => reject(StatusCode::REQUEST_TIMEOUT),
    }
}

async fn read_body(body: Body, mut remaining: u64, keep: bool) -> Result<Bytes, StatusCode> {
    let mut stream = body.into_data_stream();
    let mut data = BytesMut::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;
        remaining = remaining
            .checked_sub(chunk.len() as u64)
            .ok_or(StatusCode::PAYLOAD_TOO_LARGE)?;
        if keep {
            data.extend_from_slice(&chunk);
        }
    }
    Ok(data.freeze())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::to_bytes, routing::post};
    use futures_util::stream;
    use proptest::prelude::*;
    use std::{
        convert::Infallible,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };
    use tower::Service;

    proptest! {
        #[test]
        fn body_limits_preserve_bytes_across_chunk_boundaries(
            chunks in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..32), 0..20),
            limit in 1u64..256,
        ) {
            tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(async {
                let payload = chunks.concat();
                let config = AppConfig { max_payload_bytes: limit, ..Default::default() };
                for listener in [Listener::Admin, Listener::Cdn] {
                    let calls = Arc::new(AtomicUsize::new(0));
                    let counter = calls.clone();
                    let router = Router::new().route("/", post(move |data: Bytes| async move {
                        counter.fetch_add(1, Ordering::Relaxed);
                        data
                    }));
                    let mut router = check_body_length(limit_body_reads(router, &config, listener), limit);
                    let frames = chunks.clone().into_iter().map(|c| Ok::<_, Infallible>(Bytes::from(c)));
                    let request = Request::post("/").body(Body::from_stream(stream::iter(frames))).unwrap();
                    let response = router.as_service().call(request).await.unwrap();
                    let accepted = payload.len() as u64 <= limit;
                    prop_assert_eq!(calls.load(Ordering::Relaxed), usize::from(accepted));
                    if accepted {
                        prop_assert_eq!(response.status(), StatusCode::OK);
                        let body = to_bytes(response.into_body(), limit as usize).await.unwrap();
                        let expected = if matches!(listener, Listener::Admin) { payload.as_slice() } else { &[] };
                        prop_assert_eq!(body.as_ref(), expected);
                    } else {
                        prop_assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
                    }
                }
                Ok(())
            })?;
        }
    }
}
