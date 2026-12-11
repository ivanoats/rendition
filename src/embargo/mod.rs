//! Exact-path embargo records and the storage contract used by the admin API and CDN.

mod enforcer;
mod store;

use chrono::{DateTime, Utc};
pub use enforcer::EmbargoEnforcer;
use serde::{Deserialize, Deserializer, Serialize};
pub(crate) use store::AuditActor;
pub use store::RedisEmbargoStore;

/// Link operational events by asset or actor while keeping raw values in the Redis audit.
pub(crate) fn audit_fingerprint(value: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(value.as_bytes()))
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EmbargoRecord {
    pub asset_path: String,
    pub embargo_until: DateTime<Utc>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub note: Option<String>,
}

impl EmbargoRecord {
    /// Stamp a new record with its creation time and the authenticated admin identity.
    pub fn new(
        asset_path: String,
        embargo_until: DateTime<Utc>,
        created_by: String,
        note: Option<String>,
    ) -> Result<Self, EmbargoStoreError> {
        let record = Self {
            asset_path,
            embargo_until,
            created_by,
            created_at: Utc::now(),
            note,
        };
        record.validate()?;
        Ok(record)
    }

    fn validate(&self) -> Result<(), EmbargoStoreError> {
        validate_path(&self.asset_path)?;
        if self.created_by.trim().is_empty() {
            return Err(EmbargoStoreError::InvalidInput("created_by is required"));
        }
        if self.embargo_until <= self.created_at {
            return Err(EmbargoStoreError::InvalidInput(
                "embargo_until must follow created_at",
            ));
        }
        Ok(())
    }
}

pub(crate) fn validate_path(path: &str) -> Result<(), EmbargoStoreError> {
    if path.contains(['\\', '\0']) || path.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return Err(EmbargoStoreError::InvalidInput(
            "expected a relative asset path",
        ));
    }
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbargoUpdate {
    pub embargo_until: Option<DateTime<Utc>>,
    /// Omitted preserves the note, null clears it, and a string replaces it.
    #[serde(default, deserialize_with = "present_note")]
    pub note: Option<Option<String>>,
}

fn present_note<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum EmbargoStoreError {
    #[error("invalid embargo: {0}")]
    InvalidInput(&'static str),
    #[error("asset already has an embargo")]
    AlreadyExists,
    #[error("active embargo not found")]
    NotFound,
    #[error("stored embargo record is invalid")]
    CorruptRecord,
    #[error("embargo store operation failed")]
    Backend,
    #[error("embargo changed repeatedly during update")]
    ConcurrentUpdate,
}

#[allow(clippy::double_must_use)] // async_trait marks its generated futures as must_use.
#[axum::async_trait]
pub trait EmbargoStore: Send + Sync + 'static {
    async fn get(&self, path: &str) -> Result<Option<EmbargoRecord>, EmbargoStoreError>;
    /// Create only. A second creator must never overwrite the existing embargo.
    async fn put(&self, record: EmbargoRecord) -> Result<(), EmbargoStoreError>;
    async fn update(
        &self,
        path: &str,
        update: EmbargoUpdate,
    ) -> Result<EmbargoRecord, EmbargoStoreError>;
    async fn delete(&self, path: &str) -> Result<(), EmbargoStoreError>;
    async fn list_active(&self) -> Result<Vec<EmbargoRecord>, EmbargoStoreError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;
    use proptest::prelude::*;

    #[test]
    fn requires_a_future_deadline_and_creator() {
        let deadline = Utc::now() + TimeDelta::hours(1);
        assert!(EmbargoRecord::new("hero.jpg".into(), deadline, "  ".into(), None).is_err());
        assert!(EmbargoRecord::new("hero.jpg".into(), Utc::now(), "admin".into(), None).is_err());
    }

    #[test]
    fn note_edits_distinguish_omission_null_and_text() {
        for (json, expected) in [
            ("{}", None),
            (r#"{"note":null}"#, Some(None)),
            (r#"{"note":"release"}"#, Some(Some("release".into()))),
        ] {
            assert_eq!(
                serde_json::from_str::<EmbargoUpdate>(json).unwrap().note,
                expected
            );
        }
        assert!(serde_json::from_str::<EmbargoUpdate>(r#"{"created_by":"other"}"#).is_err());
    }

    proptest! {
        #[test]
        fn paths_must_be_relative_with_complete_components(segments in prop::collection::vec("[a-zA-Z0-9_.-]{3,15}", 1..5)) {
            let path = segments.join("/");
            prop_assert!(validate_path(&path).is_ok());
            for invalid in [format!("/{path}"), format!("{path}/"), format!("{path}/../a"), format!("{path}//a"), format!("{path}\\a")] {
                prop_assert!(validate_path(&invalid).is_err());
            }
        }
    }
}
