//! Correlated access logs on both HTTP listeners.
use super::Listener;
use axum::{
    extract::{MatchedPath, Request, State},
    http::{header, HeaderValue},
    middleware::{self, Next},
    response::Response,
    Router,
};
use std::time::Duration;
use tower_http::trace::TraceLayer;
use tracing::Span;
use uuid::Uuid;

const REQUEST_ID: &str = "x-request-id";

pub(crate) fn trace_requests(router: Router, listener: Listener) -> Router {
    let name = match listener {
        Listener::Cdn => "cdn",
        Listener::Admin => "admin",
    };
    let trace = TraceLayer::new_for_http()
        .make_span_with(move |request: &Request| {
            let path = request
                .extensions()
                .get::<MatchedPath>()
                .map_or("<unmatched>", MatchedPath::as_str);
            let request_id = request
                .extensions()
                .get::<Uuid>()
                .expect("correlation middleware sets the request ID");
            tracing::info_span!(target: "rendition::request_context", "request",
                listener = name, method = %request.method(), path, %request_id)
        })
        .on_request(())
        .on_response(|response: &Response, latency: Duration, _: &Span| {
            tracing::info!(target: "rendition::http", status = response.status().as_u16(),
                latency_us = latency.as_micros() as u64, "response ready");
        })
        .on_failure(());
    router
        .layer(trace)
        .layer(middleware::from_fn_with_state(listener, correlate))
}

async fn correlate(State(listener): State<Listener>, mut request: Request, next: Next) -> Response {
    let mut values = request.headers().get_all(REQUEST_ID).iter();
    let id = values
        .next()
        .and_then(|h| Uuid::parse_str(h.to_str().ok()?).ok())
        .filter(|_| values.next().is_none())
        .unwrap_or_else(Uuid::new_v4);
    let value = HeaderValue::from_str(&id.to_string()).expect("UUID is ASCII");
    request.headers_mut().insert(REQUEST_ID, value.clone());
    request.extensions_mut().insert(id);
    let mut response = next.run(request).await;
    response.headers_mut().insert(REQUEST_ID, value);
    if matches!(listener, Listener::Admin) {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}
