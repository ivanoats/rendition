use super::oidc::Oidc;
use crate::{config::AppConfig, embargo::AuditActor};
use axum::{
    extract::{MatchedPath, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use subtle::{Choice, ConstantTimeEq};
use uuid::Uuid;

pub(super) struct Auth {
    hashes: Vec<[u8; 32]>,
    oidc: Option<Arc<Oidc>>,
}

#[derive(Debug)]
pub(super) enum AuthError {
    Unauthorized,
    Forbidden,
}

impl Auth {
    pub async fn new(config: &AppConfig) -> anyhow::Result<Self> {
        let hashes = config
            .admin_api_keys
            .iter()
            .map(|key| {
                let mut hash = [0; 32];
                hex::decode_to_slice(key.trim(), &mut hash)?;
                Ok(hash)
            })
            .collect::<Result<_, hex::FromHexError>>()?;
        let oidc = if config.oidc.is_configured() {
            Some(Oidc::new(&config.oidc).await?)
        } else {
            None
        };
        Ok(Self { hashes, oidc })
    }

    async fn identify(&self, token: &str) -> Result<String, AuthError> {
        if !self.hashes.is_empty() {
            let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
            let matched = self
                .hashes
                .iter()
                .fold(Choice::from(0), |found, key| found | key.ct_eq(&digest));
            if bool::from(matched) {
                return Ok(format!("api-key:{}", hex::encode(&digest[..8])));
            }
        }
        self.oidc
            .as_ref()
            .ok_or(AuthError::Unauthorized)?
            .authenticate(token)
            .await
    }
}

pub(super) async fn authorize(
    State(auth): State<Arc<Auth>>,
    axum::Extension(request_id): axum::Extension<Uuid>,
    mut request: Request,
    next: Next,
) -> Response {
    let mut headers = request.headers().get_all(header::AUTHORIZATION).iter();
    let bearer = headers
        .next()
        .and_then(|h| h.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, token)| {
            scheme.eq_ignore_ascii_case("bearer")
                && !token.is_empty()
                && !token.contains(char::is_whitespace)
                && headers.next().is_none()
        });
    let identity = match bearer {
        Some((_, token)) => auth.identify(token).await,
        None => Err(AuthError::Unauthorized),
    };
    match identity {
        Ok(actor) => {
            request
                .extensions_mut()
                .insert(AuditActor { actor, request_id });
            next.run(request).await
        }
        Err(denial) => {
            let response = match denial {
                AuthError::Unauthorized => (
                    StatusCode::UNAUTHORIZED,
                    [(header::WWW_AUTHENTICATE, "Bearer")],
                )
                    .into_response(),
                AuthError::Forbidden => StatusCode::FORBIDDEN.into_response(),
            };
            let path = request
                .extensions()
                .get::<MatchedPath>()
                .map_or("/admin", MatchedPath::as_str);
            tracing::warn!(target: "rendition::audit", %request_id, method = %request.method(), path,
                status = response.status().as_u16(), "admin access denied");
            response
        }
    }
}

pub(super) async fn correlate(mut request: Request, next: Next) -> Response {
    let request_id = request
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| Uuid::parse_str(v).ok())
        .unwrap_or_else(Uuid::new_v4);
    request.extensions_mut().insert(request_id);
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        "x-request-id",
        HeaderValue::from_str(&request_id.to_string()).expect("UUID is ASCII"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
