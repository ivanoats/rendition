use super::{valid_name, PresetParams, PresetStore};
use crate::{embargo::RedisEmbargoStore, transform::TransformParams};
use chrono::{DateTime, Utc};
use fred::prelude::*;
use futures_util::{StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};

const PREFIX: &str = "preset:";
const REPLACE: &str = r#"
local current = redis.call('GET', KEYS[1])
if not current then return -1 end
if current ~= ARGV[1] then return 0 end
redis.call('SET', KEYS[1], ARGV[2])
return 1
"#;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct NamedPreset {
    pub name: String,
    pub params: PresetParams,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PresetError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("preset not found")]
    Missing,
    #[error("preset conflict")]
    Conflict,
    #[error("invalid stored preset")]
    Corrupt,
    #[error("preset store unavailable")]
    Backend(#[from] fred::error::Error),
}

pub(crate) struct RedisPresetStore {
    redis: Arc<RedisEmbargoStore>,
    max_dimension: u32,
}

impl RedisPresetStore {
    pub fn new(redis: Arc<RedisEmbargoStore>, max_dimension: u32) -> Self {
        Self {
            redis,
            max_dimension,
        }
    }

    fn key(name: &str) -> Result<String, PresetError> {
        if !valid_name(name) {
            return Err(PresetError::Invalid("invalid preset name"));
        }
        Ok(format!("{PREFIX}{name}"))
    }

    async fn read(&self, name: &str) -> Result<Option<(String, NamedPreset)>, PresetError> {
        let raw: Option<String> = self.redis.pool().get(Self::key(name)?).await?;
        let Some(raw) = raw else { return Ok(None) };
        let preset: NamedPreset = serde_json::from_str(&raw).map_err(|_| PresetError::Corrupt)?;
        if preset.name != name || preset.created_by.trim().is_empty() {
            return Err(PresetError::Corrupt);
        }
        Ok(Some((raw, preset)))
    }

    pub async fn record(&self, name: &str) -> Result<NamedPreset, PresetError> {
        self.read(name)
            .await?
            .map(|(_, p)| p)
            .ok_or(PresetError::Missing)
    }

    pub async fn create(
        &self,
        name: String,
        params: PresetParams,
        actor: String,
    ) -> Result<NamedPreset, PresetError> {
        let key = Self::key(&name)?;
        params.validate_for_write(self.max_dimension)?;
        let record = NamedPreset {
            name,
            params,
            created_by: actor,
            created_at: Utc::now(),
        };
        let json = serde_json::to_string(&record).map_err(|_| PresetError::Corrupt)?;
        let ok: Option<String> = self
            .redis
            .pool()
            .set(key, json, None, Some(SetOptions::NX), false)
            .await?;
        ok.map(|_| record).ok_or(PresetError::Conflict)
    }

    pub async fn update(
        &self,
        name: &str,
        params: PresetParams,
    ) -> Result<NamedPreset, PresetError> {
        let key = Self::key(name)?;
        params.validate_for_write(self.max_dimension)?;
        for _ in 0..8 {
            let (raw, mut record) = self.read(name).await?.ok_or(PresetError::Missing)?;
            record.params = params.clone();
            let json = serde_json::to_string(&record).map_err(|_| PresetError::Corrupt)?;
            match self
                .redis
                .pool()
                .eval::<i64, _, _, _>(REPLACE, &key, vec![raw, json])
                .await?
            {
                1 => return Ok(record),
                -1 => return Err(PresetError::Missing),
                0 => continue,
                _ => return Err(PresetError::Corrupt),
            }
        }
        Err(PresetError::Conflict)
    }

    pub async fn delete(&self, name: &str) -> Result<(), PresetError> {
        match self.redis.pool().del::<u64, _>(Self::key(name)?).await? {
            0 => Err(PresetError::Missing),
            _ => Ok(()),
        }
    }

    pub async fn list(&self) -> Result<Vec<NamedPreset>, PresetError> {
        let client = self.redis.pool().next();
        let pattern = format!("{PREFIX}*");
        let mut keys = if client.is_clustered() {
            client
                .scan_cluster_buffered(pattern, Some(128), None)
                .boxed()
        } else {
            client.scan_buffered(pattern, Some(128), None).boxed()
        };
        let mut records = BTreeMap::new();
        while let Some(key) = keys.try_next().await? {
            let name = key
                .as_str()
                .and_then(|k| k.strip_prefix(PREFIX))
                .filter(|s| valid_name(s))
                .ok_or(PresetError::Corrupt)?;
            if let Some((_, record)) = self.read(name).await? {
                records.insert(record.name.clone(), record);
            }
        }
        Ok(records.into_values().collect())
    }
}

#[axum::async_trait]
impl PresetStore for RedisPresetStore {
    async fn get(&self, name: &str) -> anyhow::Result<Option<TransformParams>> {
        self.read(name)
            .await?
            .map(|(_, record)| record.params.resolve(u32::MAX))
            .transpose()
            .map_err(Into::into)
    }
}
