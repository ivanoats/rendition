use std::{collections::BTreeMap, time::Duration};

use chrono::{DateTime, Utc};
use fred::prelude::*;
use futures_util::{StreamExt, TryStreamExt};

use super::{validate_path, EmbargoRecord, EmbargoStore, EmbargoStoreError, EmbargoUpdate};

const PREFIX: &str = "embargo:";

// Compare the value read for this edit before replacing both the JSON and its expiry.
// A concurrent edit triggers a fresh merge. A lift or expiry must never be undone.
const REPLACE_IF_CURRENT: &str = r#"
local current = redis.call('GET', KEYS[1])
if not current then return -1 end
if current ~= ARGV[1] then return 0 end
redis.call('SET', KEYS[1], ARGV[2], 'PXAT', ARGV[3])
return 1
"#;

pub struct RedisEmbargoStore {
    pool: Pool,
    runtime: tokio::runtime::Handle,
}

impl RedisEmbargoStore {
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
        record.validate()?;
        let created: Option<String> = self
            .pool
            .set(
                format!("{PREFIX}{}", record.asset_path),
                encode(&record)?,
                Some(Expiration::PXAT(expiry_millis(record.embargo_until)?)),
                Some(SetOptions::NX),
                false,
            )
            .await?;
        created.map(|_| ()).ok_or(EmbargoStoreError::AlreadyExists)
    }

    async fn update(
        &self,
        path: &str,
        update: EmbargoUpdate,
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
            let args = vec![
                raw,
                encode(&record)?,
                expiry_millis(record.embargo_until)?.to_string(),
            ];
            let result: i64 = self
                .pool
                .eval(REPLACE_IF_CURRENT, format!("{PREFIX}{path}"), args)
                .await?;
            match result {
                1 => return Ok(record),
                -1 => return Err(EmbargoStoreError::NotFound),
                0 => continue,
                _ => return Err(EmbargoStoreError::Backend),
            }
        }
        Err(EmbargoStoreError::ConcurrentUpdate)
    }

    async fn delete(&self, path: &str) -> Result<(), EmbargoStoreError> {
        validate_path(path)?;
        match self.pool.del::<u64, _>(format!("{PREFIX}{path}")).await? {
            0 => Err(EmbargoStoreError::NotFound),
            _ => Ok(()),
        }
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
