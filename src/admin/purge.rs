use super::json_input;
use crate::{cache::MokaTransformCache, embargo::validate_path};
use axum::{
    extract::{rejection::JsonRejection, State},
    http::StatusCode,
    routing::post,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, sync::Arc};

pub(super) fn router(cache: Arc<MokaTransformCache>) -> Router {
    Router::new()
        .route("/admin/purge", post(purge))
        .with_state(cache)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PurgeRequest {
    paths: HashSet<String>,
}

#[derive(Serialize)]
struct PurgeResult {
    purged_count: usize,
}

async fn purge(
    State(cache): State<Arc<MokaTransformCache>>,
    body: Result<Json<PurgeRequest>, JsonRejection>,
) -> Result<Json<PurgeResult>, (StatusCode, &'static str)> {
    let request = json_input(body)?;
    if request.paths.iter().any(|p| validate_path(p).is_err()) {
        return Err((StatusCode::BAD_REQUEST, "expected relative asset paths"));
    }
    let purged_count = request.paths.len();
    cache.invalidate_paths(request.paths);
    Ok(Json(PurgeResult { purged_count }))
}
