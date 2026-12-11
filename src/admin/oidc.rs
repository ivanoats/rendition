//! Validate bearer tokens against keys discovered from the configured issuer.
use std::{sync::Arc, time::Duration};

use anyhow::{ensure, Context};
use jsonwebtoken::{
    decode, decode_header,
    errors::ErrorKind,
    jwk::{JwkSet, KeyOperations, PublicKeyUse},
    Algorithm, DecodingKey, Validation,
};
use reqwest::Client;
use serde::{de::DeserializeOwned, Deserialize};
use tokio::{
    sync::{Mutex, RwLock},
    time::Instant,
};
use url::Url;

use super::auth::AuthError;
use crate::config::OidcConfig;

const KEY_TTL: Duration = Duration::from_secs(3600);
const REFRESH_INTERVAL: Duration = Duration::from_secs(2700);
const RETRY_DELAY: Duration = Duration::from_secs(15);

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    jwks_uri: Url,
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    roles: Vec<String>,
}

struct Snapshot {
    keys: JwkSet,
    fetched: Instant,
}

pub(super) struct Oidc {
    client: Client,
    issuer: String,
    audience: String,
    group: String,
    snapshot: RwLock<Option<Arc<Snapshot>>>,
    last_attempt: Mutex<Option<Instant>>,
}

impl Oidc {
    pub async fn new(config: &OidcConfig) -> anyhow::Result<Arc<Self>> {
        let verifier = Arc::new(Self {
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()?,
            issuer: config.oidc_issuer.clone().context("missing OIDC issuer")?,
            audience: config
                .oidc_audience
                .clone()
                .context("missing OIDC audience")?,
            group: config
                .oidc_admin_group
                .clone()
                .context("missing OIDC admin group")?,
            snapshot: RwLock::new(None),
            last_attempt: Mutex::new(None),
        });
        verifier.refresh().await;
        if verifier.keys().await.is_some() {
            // Permit an immediate first rotation after a successful startup fetch.
            *verifier.last_attempt.lock().await = None;
        }
        let weak = Arc::downgrade(&verifier);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(REFRESH_INTERVAL).await;
                let Some(verifier) = weak.upgrade() else {
                    break;
                };
                verifier.refresh().await;
            }
        });
        Ok(verifier)
    }

    async fn json<T: DeserializeOwned>(&self, url: Url) -> anyhow::Result<T> {
        ensure!(secure_endpoint(&url), "OIDC metadata requires HTTPS");
        let mut response = self.client.get(url).send().await?.error_for_status()?;
        ensure!(
            response.status().is_success(),
            "unexpected OIDC metadata status"
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                bytes.len() + chunk.len() <= 1024 * 1024,
                "OIDC document too large"
            );
            bytes.extend_from_slice(&chunk);
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn fetch(&self) -> anyhow::Result<JwkSet> {
        let discovery = format!(
            "{}/.well-known/openid-configuration",
            self.issuer.trim_end_matches('/')
        );
        let metadata: Discovery = self.json(discovery.parse()?).await?;
        ensure!(
            metadata.issuer == self.issuer,
            "OIDC discovery issuer mismatch"
        );
        self.json(metadata.jwks_uri).await
    }

    async fn refresh(&self) {
        let mut last = self.last_attempt.lock().await;
        if last.is_some_and(|t| t.elapsed() < RETRY_DELAY) {
            return;
        }
        *last = Some(Instant::now());
        match self.fetch().await {
            Ok(keys) => {
                *self.snapshot.write().await = Some(Arc::new(Snapshot {
                    keys,
                    fetched: Instant::now(),
                }))
            }
            Err(_) => tracing::warn!("unable to refresh admin OIDC signing keys"),
        }
    }

    async fn keys(&self) -> Option<Arc<Snapshot>> {
        self.snapshot
            .read()
            .await
            .as_ref()
            .filter(|s| s.fetched.elapsed() < KEY_TTL)
            .cloned()
    }

    pub async fn authenticate(&self, token: &str) -> Result<String, AuthError> {
        let header = decode_header(token).map_err(|_| AuthError::Unauthorized)?;
        let kid = header
            .kid
            .as_deref()
            .filter(|kid| !kid.is_empty())
            .ok_or(AuthError::Unauthorized)?;
        if !matches!(
            header.alg,
            Algorithm::RS256
                | Algorithm::RS384
                | Algorithm::RS512
                | Algorithm::PS256
                | Algorithm::PS384
                | Algorithm::PS512
                | Algorithm::ES256
                | Algorithm::ES384
        ) {
            return Err(AuthError::Unauthorized);
        }
        for attempt in 0..2 {
            if attempt == 1 {
                self.refresh().await;
            }
            let Some(snapshot) = self.keys().await else {
                continue;
            };
            let Some(jwk) = snapshot.keys.find(kid) else {
                continue;
            };
            if jwk
                .common
                .key_algorithm
                .is_some_and(|alg| alg != header.alg.into())
                || jwk
                    .common
                    .public_key_use
                    .as_ref()
                    .is_some_and(|usage| *usage != PublicKeyUse::Signature)
                || jwk
                    .common
                    .key_operations
                    .as_ref()
                    .is_some_and(|ops| !ops.contains(&KeyOperations::Verify))
            {
                return Err(AuthError::Unauthorized);
            }
            let key = DecodingKey::from_jwk(jwk).map_err(|_| AuthError::Unauthorized)?;
            let mut validation = Validation::new(header.alg);
            validation.set_required_spec_claims(&["sub", "exp", "iss", "aud"]);
            validation.set_issuer(&[&self.issuer]);
            validation.set_audience(&[&self.audience]);
            validation.validate_nbf = true;
            validation.leeway = 0;
            let claims = match decode::<Claims>(token, &key, &validation) {
                Ok(data) => data.claims,
                Err(err) if matches!(err.kind(), ErrorKind::InvalidSignature) => continue,
                Err(_) => return Err(AuthError::Unauthorized),
            };
            if claims.sub.trim().is_empty() {
                return Err(AuthError::Unauthorized);
            }
            if claims.groups.contains(&self.group) || claims.roles.contains(&self.group) {
                return Ok(claims.sub);
            }
            return Err(AuthError::Forbidden);
        }
        Err(AuthError::Unauthorized)
    }
}

fn secure_endpoint(url: &Url) -> bool {
    let tls = url.scheme() == "https";
    #[cfg(test)]
    let tls = tls || (url.scheme() == "http" && url.host_str() == Some("127.0.0.1"));
    tls && url.host_str().is_some()
        && url.password().is_none()
        && url.username().is_empty()
        && url.fragment().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::{
        rand::SystemRandom,
        signature::{EcdsaKeyPair, ECDSA_P256_SHA256_ASN1_SIGNING},
    };
    use axum::{routing::get, Json, Router};
    use jsonwebtoken::{encode, jwk::Jwk, EncodingKey, Header};
    use serde_json::json;

    fn signing_key(kid: &str) -> (EncodingKey, Jwk) {
        let der =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &SystemRandom::new())
                .unwrap();
        let key = EncodingKey::from_ec_der(der.as_ref());
        let mut jwk = Jwk::from_encoding_key(&key, Algorithm::ES256).unwrap();
        jwk.common.key_id = Some(kid.into());
        (key, jwk)
    }

    #[tokio::test]
    async fn validates_signature_issuer_audience_expiry_and_group_across_rotation() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let metadata = json!({"issuer":issuer,"jwks_uri":format!("{issuer}/keys")});
        let (key, jwk) = signing_key("first");
        let keys = Arc::new(RwLock::new(JwkSet { keys: vec![jwk] }));
        let served_keys = keys.clone();
        let app = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(move || async move { Json(metadata) }),
            )
            .route(
                "/keys",
                get(move || {
                    let keys = served_keys.clone();
                    async move { Json(keys.read().await.clone()) }
                }),
            );
        let peer = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let verifier = Oidc::new(&OidcConfig {
            oidc_issuer: Some(issuer.clone()),
            oidc_audience: Some("admin".into()),
            oidc_admin_group: Some("editors".into()),
        })
        .await
        .unwrap();
        let claims = json!({"iss":issuer,"aud":"admin","sub":"alice","exp":chrono::Utc::now().timestamp()+600,"groups":["editors"]});
        let sign = |claims: &serde_json::Value, key: &EncodingKey, kid: &str| {
            let mut header = Header::new(Algorithm::ES256);
            header.kid = Some(kid.into());
            encode(&header, claims, key).unwrap()
        };
        let valid = sign(&claims, &key, "first");
        assert_eq!(verifier.authenticate(&valid).await.unwrap(), "alice");
        for (field, value) in [
            ("exp", json!(1)),
            ("iss", json!("elsewhere")),
            ("aud", json!("other")),
        ] {
            let mut wrong = claims.clone();
            wrong[field] = value;
            assert!(matches!(
                verifier.authenticate(&sign(&wrong, &key, "first")).await,
                Err(AuthError::Unauthorized)
            ));
        }
        let mut denied = claims.clone();
        denied["groups"] = json!([]);
        assert!(matches!(
            verifier.authenticate(&sign(&denied, &key, "first")).await,
            Err(AuthError::Forbidden)
        ));
        let (new_key, new_jwk) = signing_key("rotated");
        *keys.write().await = JwkSet {
            keys: vec![new_jwk],
        };
        assert_eq!(
            verifier
                .authenticate(&sign(&claims, &new_key, "rotated"))
                .await
                .unwrap(),
            "alice"
        );
        assert!(matches!(
            verifier.authenticate(&valid).await,
            Err(AuthError::Unauthorized)
        ));
        assert!(matches!(
            verifier.authenticate(&sign(&claims, &key, "rotated")).await,
            Err(AuthError::Unauthorized)
        ));
        peer.abort();
    }
}
