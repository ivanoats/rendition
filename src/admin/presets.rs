use super::json_input;
use crate::{
    embargo::AuditActor,
    preset::{NamedPreset, PresetError, PresetParams, RedisPresetStore},
};
use axum::{
    extract::{rejection::JsonRejection, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Extension, Json, Router,
};
use serde::Deserialize;
use std::sync::Arc;

pub(super) fn router(store: Arc<RedisPresetStore>) -> Router {
    Router::new()
        .route("/admin/presets", get(list).post(create))
        .route("/admin/presets/:name", get(read).put(update).delete(remove))
        .with_state(store)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    name: String,
    params: PresetParams,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    params: PresetParams,
}

impl IntoResponse for PresetError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::Missing => StatusCode::NOT_FOUND,
            Self::Conflict => StatusCode::CONFLICT,
            Self::Backend(_) | Self::Corrupt => StatusCode::SERVICE_UNAVAILABLE,
        };
        (status, self.to_string()).into_response()
    }
}

async fn list(
    State(store): State<Arc<RedisPresetStore>>,
) -> Result<Json<Vec<NamedPreset>>, PresetError> {
    Ok(Json(store.list().await?))
}

async fn read(
    State(store): State<Arc<RedisPresetStore>>,
    Path(name): Path<String>,
) -> Result<Json<NamedPreset>, PresetError> {
    Ok(Json(store.record(&name).await?))
}

async fn create(
    State(store): State<Arc<RedisPresetStore>>,
    Extension(actor): Extension<AuditActor>,
    body: Result<Json<Create>, JsonRejection>,
) -> Response {
    let input = match json_input(body) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    store
        .create(input.name, input.params, actor.actor)
        .await
        .map(|p| (StatusCode::CREATED, Json(p)))
        .into_response()
}

async fn update(
    State(store): State<Arc<RedisPresetStore>>,
    Path(name): Path<String>,
    body: Result<Json<Update>, JsonRejection>,
) -> Response {
    let input = match json_input(body) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    store
        .update(&name, input.params)
        .await
        .map(Json)
        .into_response()
}

async fn remove(
    State(store): State<Arc<RedisPresetStore>>,
    Path(name): Path<String>,
) -> Result<StatusCode, PresetError> {
    store.delete(&name).await?;
    Ok(StatusCode::NO_CONTENT)
}
