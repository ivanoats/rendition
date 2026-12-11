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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::StatusCode,
        routing::get,
    };
    use proptest::prelude::*;
    use tower::Service;

    async fn round_trip(router: &mut Router, values: &[&str]) -> Uuid {
        let mut request = Request::builder().uri("/");
        for value in values {
            request = request.header(REQUEST_ID, *value);
        }
        let response = router
            .as_service()
            .call(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut values = response.headers().get_all(REQUEST_ID).iter();
        let value = values.next().unwrap().to_str().unwrap();
        assert!(values.next().is_none());
        let id = Uuid::parse_str(value).unwrap();
        assert_eq!(value, id.hyphenated().to_string());
        let seen_by_handler = to_bytes(response.into_body(), 36).await.unwrap();
        assert_eq!(seen_by_handler.as_ref(), id.to_string().as_bytes());
        id
    }

    proptest! {
        #[test]
        fn preserves_one_valid_uuid_and_replaces_other_header_sets(bytes in any::<[u8; 16]>()) {
            let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
            runtime.block_on(async {
                let handler = get(|request: Request| async move {
                    let id = request.extensions().get::<Uuid>().unwrap();
                    assert_eq!(request.headers()[REQUEST_ID], id.to_string());
                    id.to_string()
                });
                let mut router = trace_requests(Router::new().route("/", handler), Listener::Cdn);
                // Leave every version and variant bit unconstrained.
                let supplied = Uuid::from_bytes(bytes);
                for representation in [
                    supplied.simple().to_string().to_ascii_uppercase(),
                    supplied.braced().to_string(),
                    supplied.urn().to_string(),
                    supplied.hyphenated().to_string(),
                ] {
                    prop_assert_eq!(round_trip(&mut router, &[&representation]).await, supplied);
                }

                let valid = supplied.to_string();
                let invalid = format!("invalid-{valid}");
                for values in [&[][..], &[invalid.as_str()], &[valid.as_str(), &valid],
                               &[valid.as_str(), &invalid], &[invalid.as_str(), &valid]] {
                    let generated = round_trip(&mut router, values).await;
                    prop_assert_eq!(generated.get_version_num(), 4);
                    prop_assert_eq!(generated.get_variant(), uuid::Variant::RFC4122);
                    prop_assert_ne!(generated, supplied);
                }
                Ok(())
            })?;
        }
    }
}
