//! Management routes for the internal listener.
mod auth;
mod oidc;
mod presets;
mod purge;

use crate::{
    config::AppConfig,
    embargo::{
        AuditActor, EmbargoEnforcer, EmbargoRecord, EmbargoStore, EmbargoStoreError, EmbargoUpdate,
        RedisEmbargoStore,
    },
};
use axum::{
    extract::{rejection::JsonRejection, Path, State},
    http::{HeaderValue, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::get,
    Extension, Json, Router,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Clone)]
struct AdminState {
    store: Arc<RedisEmbargoStore>,
    enforcer: Arc<EmbargoEnforcer>,
}

pub(crate) async fn router(
    config: &AppConfig,
    store: Arc<RedisEmbargoStore>,
    enforcer: Arc<EmbargoEnforcer>,
    preset_store: Arc<crate::preset::RedisPresetStore>,
    cache: Arc<crate::cache::MokaTransformCache>,
) -> anyhow::Result<Router> {
    let auth = Arc::new(auth::Auth::new(config).await?);
    let router = Router::new()
        .route("/admin/embargoes", get(list).post(create))
        .route(
            "/admin/embargoes/*path",
            get(status).put(update).delete(lift),
        )
        .with_state(AdminState { store, enforcer })
        .merge(presets::router(preset_store))
        .merge(purge::router(cache));
    use crate::middleware::{check_body_length, limit_body_reads, trace_requests, Listener};
    let router = limit_body_reads(router, config, Listener::Admin)
        .route_layer(middleware::from_fn_with_state(auth, auth::authorize));
    Ok(trace_requests(
        check_body_length(router, config.max_payload_bytes),
        Listener::Admin,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    asset_path: String,
    embargo_until: DateTime<Utc>,
    note: Option<String>,
}

struct ApiError(EmbargoStoreError);
impl From<EmbargoStoreError> for ApiError {
    fn from(err: EmbargoStoreError) -> Self {
        Self(err)
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        use EmbargoStoreError::*;
        match self.0 {
            InvalidInput(reason) => (StatusCode::BAD_REQUEST, reason),
            AlreadyExists | ConcurrentUpdate => (StatusCode::CONFLICT, "embargo conflict"),
            NotFound => (StatusCode::NOT_FOUND, "embargo not found"),
            Backend | CorruptRecord => {
                (StatusCode::SERVICE_UNAVAILABLE, "embargo store unavailable")
            }
        }
        .into_response()
    }
}

async fn list(State(state): State<AdminState>) -> Result<Json<Vec<EmbargoRecord>>, ApiError> {
    Ok(Json(state.store.list_active().await?))
}
async fn status(
    State(state): State<AdminState>,
    Path(path): Path<String>,
) -> Result<Json<EmbargoRecord>, ApiError> {
    Ok(Json(
        state
            .store
            .get(&path)
            .await?
            .ok_or(EmbargoStoreError::NotFound)?,
    ))
}

enum Mutation {
    Create(EmbargoRecord),
    Edit(EmbargoUpdate),
    Lift,
}

impl AdminState {
    async fn change(
        self,
        path: String,
        actor: AuditActor,
        mutation: Mutation,
    ) -> Result<Response, ApiError> {
        // Once accepted, finish the write and invalidate the shared CDN cache even
        // if the HTTP caller disconnects. The durable audit entry is part of the write.
        use tracing::Instrument;
        tokio::spawn(self.apply_change(path, actor, mutation).in_current_span())
            .await
            .map_err(|_| ApiError(EmbargoStoreError::Backend))?
    }

    async fn apply_change(
        self,
        path: String,
        actor: AuditActor,
        mutation: Mutation,
    ) -> Result<Response, ApiError> {
        let (action, status, result) = match mutation {
            Mutation::Create(record) => {
                let result = self.store.create_record(&record, Some(&actor)).await;
                ("create", StatusCode::CREATED, result.map(|_| Some(record)))
            }
            Mutation::Edit(edit) => {
                let result = self.store.edit_record(&path, edit, Some(&actor)).await;
                ("update", StatusCode::OK, result.map(Some))
            }
            Mutation::Lift => {
                let result = self.store.lift_record(&path, Some(&actor)).await;
                ("delete", StatusCode::NO_CONTENT, result.map(|()| None))
            }
        };
        // A lost Redis reply can mean the write committed. Recheck on next read.
        self.enforcer.invalidate(&path);
        let record = result?;
        tracing::info!(
            target: "rendition::audit",
            action, asset_sha256 = %crate::embargo::audit_fingerprint(&path), actor_sha256 = %crate::embargo::audit_fingerprint(&actor.actor),
            request_id = %actor.request_id,
            embargo_until = ?record.as_ref().map(|r| r.embargo_until),
            "embargo mutation"
        );
        let mut response = match record {
            Some(record) => (status, Json(record)).into_response(),
            None => status.into_response(),
        };
        const TAG_ESCAPE: &percent_encoding::AsciiSet =
            &percent_encoding::CONTROLS.add(b' ').add(b'%');
        let tag = percent_encoding::utf8_percent_encode(&path, TAG_ESCAPE);
        response.headers_mut().insert(
            "surrogate-key",
            HeaderValue::from_str(&format!("asset:{tag}")).expect("encoded asset path"),
        );
        Ok(response)
    }
}

fn json_input<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, (StatusCode, &'static str)> {
    body.map(|Json(value)| value).map_err(|err| {
        let status = if err.status() == StatusCode::UNPROCESSABLE_ENTITY {
            StatusCode::BAD_REQUEST
        } else {
            err.status()
        };
        (status, "invalid JSON request")
    })
}

async fn create(
    State(state): State<AdminState>,
    Extension(actor): Extension<AuditActor>,
    body: Result<Json<Create>, JsonRejection>,
) -> Response {
    let input = match json_input(body) {
        Ok(input) => input,
        Err(response) => return response.into_response(),
    };
    let path = input.asset_path;
    let record = match EmbargoRecord::new(
        path.clone(),
        input.embargo_until,
        actor.actor.clone(),
        input.note,
    ) {
        Ok(record) => record,
        Err(err) => return ApiError(err).into_response(),
    };
    state
        .change(path, actor, Mutation::Create(record))
        .await
        .into_response()
}
async fn update(
    State(state): State<AdminState>,
    Extension(actor): Extension<AuditActor>,
    Path(path): Path<String>,
    body: Result<Json<EmbargoUpdate>, JsonRejection>,
) -> Response {
    match json_input(body) {
        Ok(edit) => state
            .change(path, actor, Mutation::Edit(edit))
            .await
            .into_response(),
        Err(response) => response.into_response(),
    }
}
async fn lift(
    State(state): State<AdminState>,
    Extension(actor): Extension<AuditActor>,
    Path(path): Path<String>,
) -> Result<Response, ApiError> {
    state.change(path, actor, Mutation::Lift).await
}
