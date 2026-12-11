use std::{collections::BTreeMap, time::Duration};

use chrono::{DateTime, Utc};
use fred::prelude::*;
use futures_util::{StreamExt, TryStreamExt};

use super::{validate_path, EmbargoRecord, EmbargoStore, EmbargoStoreError, EmbargoUpdate};

const PREFIX: &str = "embargo:";

#[derive(Clone)]
pub(crate) struct AuditActor {
    pub actor: String,
    pub request_id: uuid::Uuid,
}

// Each cluster script may only touch one hash slot. Precompute one numeric
// hash tag per slot so existing record keys, including paths with braces,
// need no migration. Standalone deployments use a single audit stream.
async fn audit_stream(record_key: &str, clustered: bool) -> Result<String, EmbargoStoreError> {
    if !clustered {
        return Ok("embargo-audit".into());
    }
    static TAGS: tokio::sync::OnceCell<Vec<u32>> = tokio::sync::OnceCell::const_new();
    let tags = TAGS
        .get_or_try_init(|| async {
            tokio::task::spawn_blocking(cluster_slot_tags)
                .await
                .map_err(|_| EmbargoStoreError::Backend)
        })
        .await?;
    let slot = fred::util::redis_keyslot(record_key.as_bytes()) as usize;
    Ok(format!("embargo-audit:{{{}}}", tags[slot]))
}

fn cluster_slot_tags() -> Vec<u32> {
    let mut tags = vec![0; 16384];
    let mut remaining = tags.len();
    for tag in 1u32.. {
        let slot = fred::util::redis_keyslot(tag.to_string().as_bytes()) as usize;
        if tags[slot] == 0 {
            tags[slot] = tag;
            remaining -= 1;
            if remaining == 0 {
                break;
            }
        }
    }
    tags
}

pub struct RedisEmbargoStore {
    pool: Pool,
    runtime: tokio::runtime::Handle,
}

impl RedisEmbargoStore {
    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Open a standalone or cluster connection using the configured Redis URL.
    pub async fn connect(redis_url: &str) -> Result<Self, EmbargoStoreError> {
        Self::connect_with_transport(redis_url, false).await
    }

    /// Plaintext transport must be explicitly enabled for development servers.
    pub async fn connect_with_transport(
        redis_url: &str,
        allow_plaintext: bool,
    ) -> Result<Self, EmbargoStoreError> {
        let (scheme, _) = redis_url
            .split_once("://")
            .ok_or(EmbargoStoreError::InvalidInput("invalid Redis URL"))?;
        crate::config::validate_redis_scheme(scheme, allow_plaintext)
            .map_err(EmbargoStoreError::InvalidInput)?;
        let config = Config::from_url(redis_url)
            .map_err(|_| EmbargoStoreError::InvalidInput("invalid Redis URL"))?;
        let pool = Builder::from_config(config)
            .set_policy(ReconnectPolicy::default())
            .with_performance_config(|config| {
                config.default_command_timeout = Duration::from_secs(5)
            })
            .build_pool(2)?;
        pool.init().await?;
        Ok(Self {
            pool,
            runtime: tokio::runtime::Handle::current(),
        })
    }

    async fn mutate(
        &self,
        action: &str,
        path: &str,
        expected: String,
        record: Option<&EmbargoRecord>,
        actor: Option<&AuditActor>,
    ) -> Result<i64, EmbargoStoreError> {
        let key = format!("{PREFIX}{path}");
        let mut keys = vec![key];
        let (json, deadline) = match record {
            Some(record) => (
                encode(record)?,
                expiry_millis(record.embargo_until)?.to_string(),
            ),
            None => (String::new(), String::new()),
        };
        let mut args = vec![action.to_owned(), expected, json, deadline];
        if let Some(actor) = actor {
            keys.push(audit_stream(&keys[0], self.pool.next().is_clustered()).await?);
            args.extend([
                path.to_owned(),
                actor.actor.clone(),
                actor.request_id.to_string(),
            ]);
        }
        match self
            .pool
            .eval(include_str!("mutate.lua"), keys, args)
            .await?
        {
            -1 => Err(EmbargoStoreError::NotFound),
            -2 => Err(EmbargoStoreError::InvalidInput(
                "embargo_until must be in the future",
            )),
            result => Ok(result),
        }
    }

    pub(crate) async fn create_record(
        &self,
        record: &EmbargoRecord,
        actor: Option<&AuditActor>,
    ) -> Result<(), EmbargoStoreError> {
        record.validate()?;
        match self
            .mutate(
                "create",
                &record.asset_path,
                String::new(),
                Some(record),
                actor,
            )
            .await?
        {
            1 => Ok(()),
            _ => Err(EmbargoStoreError::AlreadyExists),
        }
    }

    pub(crate) async fn lift_record(
        &self,
        path: &str,
        actor: Option<&AuditActor>,
    ) -> Result<(), EmbargoStoreError> {
        validate_path(path)?;
        self.mutate("delete", path, String::new(), None, actor)
            .await?;
        Ok(())
    }

    pub(crate) async fn edit_record(
        &self,
        path: &str,
        update: EmbargoUpdate,
        actor: Option<&AuditActor>,
    ) -> Result<EmbargoRecord, EmbargoStoreError> {
        if update.embargo_until.is_none() && update.note.is_none() {
            return Err(EmbargoStoreError::InvalidInput(
                "specify embargo_until or note",
            ));
        }
        for _ in 0..8 {
            let (raw, mut record) = self.read(path).await?.ok_or(EmbargoStoreError::NotFound)?;
            if let Some(deadline) = update.embargo_until {
                record.embargo_until = deadline;
            }
            if let Some(note) = &update.note {
                record.note.clone_from(note);
            }
            record.validate()?;
            let result = self
                .mutate("update", path, raw, Some(&record), actor)
                .await?;
            match result {
                1 => return Ok(record),

                0 => continue,
                _ => return Err(EmbargoStoreError::Backend),
            }
        }
        Err(EmbargoStoreError::ConcurrentUpdate)
    }

    async fn read(&self, path: &str) -> Result<Option<(String, EmbargoRecord)>, EmbargoStoreError> {
        validate_path(path)?;
        let key = format!("{PREFIX}{path}");
        // A reply can cross the old deadline while another writer extends it.
        // Only Redis reporting a missing key establishes absence.
        for _ in 0..2 {
            let raw: Option<String> = self.pool.get(&key).await?;
            let Some(raw) = raw else { return Ok(None) };
            let record: EmbargoRecord =
                serde_json::from_str(&raw).map_err(|_| EmbargoStoreError::CorruptRecord)?;
            if record.asset_path != path || record.validate().is_err() {
                return Err(EmbargoStoreError::CorruptRecord);
            }
            if record.embargo_until > Utc::now() {
                return Ok(Some((raw, record)));
            }
        }
        Err(EmbargoStoreError::Backend)
    }
}

impl Drop for RedisEmbargoStore {
    fn drop(&mut self) {
        // Fred's connection tasks keep running until quit, including while reconnecting.
        let pool = self.pool.clone();
        self.runtime.spawn(async move { pool.quit().await });
    }
}

impl From<fred::error::Error> for EmbargoStoreError {
    fn from(error: fred::error::Error) -> Self {
        tracing::warn!(kind = ?error.kind(), "Redis embargo store operation failed");
        Self::Backend
    }
}

fn expiry_millis(deadline: DateTime<Utc>) -> Result<i64, EmbargoStoreError> {
    if deadline <= Utc::now() {
        return Err(EmbargoStoreError::InvalidInput(
            "embargo_until must be in the future",
        ));
    }
    // Redis has millisecond precision. Round up so Redis cannot release an asset early.
    Ok(deadline.timestamp_millis()
        + i64::from(!deadline.timestamp_subsec_nanos().is_multiple_of(1_000_000)))
}

fn encode(record: &EmbargoRecord) -> Result<String, EmbargoStoreError> {
    serde_json::to_string(record).map_err(|_| EmbargoStoreError::CorruptRecord)
}

#[axum::async_trait]
impl EmbargoStore for RedisEmbargoStore {
    async fn get(&self, path: &str) -> Result<Option<EmbargoRecord>, EmbargoStoreError> {
        Ok(self.read(path).await?.map(|(_, record)| record))
    }

    async fn put(&self, record: EmbargoRecord) -> Result<(), EmbargoStoreError> {
        self.create_record(&record, None).await
    }

    async fn update(
        &self,
        path: &str,
        update: EmbargoUpdate,
    ) -> Result<EmbargoRecord, EmbargoStoreError> {
        self.edit_record(path, update, None).await
    }

    async fn delete(&self, path: &str) -> Result<(), EmbargoStoreError> {
        self.lift_record(path, None).await
    }

    async fn list_active(&self) -> Result<Vec<EmbargoRecord>, EmbargoStoreError> {
        let client = self.pool.next();
        let pattern = format!("{PREFIX}*");
        let mut keys = if client.is_clustered() {
            client
                .scan_cluster_buffered(pattern, Some(128), None)
                .boxed()
        } else {
            client.scan_buffered(pattern, Some(128), None).boxed()
        };
        // SCAN can yield duplicates, and keys may expire between SCAN and GET.
        let mut records = BTreeMap::new();
        while let Some(key) = keys.try_next().await? {
            let path = key
                .as_str()
                .and_then(|key| key.strip_prefix(PREFIX))
                .ok_or(EmbargoStoreError::CorruptRecord)?;
            if let Some(record) = self.get(path).await? {
                records.insert(path.to_owned(), record);
            }
        }
        let now = Utc::now();
        Ok(records
            .into_values()
            .filter(|record| record.embargo_until > now)
            .collect())
    }
}
