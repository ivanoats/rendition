//! Read access to named transform defaults on the CDN path.

use crate::transform::TransformParams;

#[axum::async_trait]
pub trait PresetStore: Send + Sync + 'static {
    /// Return the current defaults, or `None` if the named preset does not exist.
    #[allow(clippy::double_must_use)] // async_trait also marks the generated future as must_use.
    async fn get(&self, name: &str) -> anyhow::Result<Option<TransformParams>>;
}

/// The default for Unit 4, until Unit 5 wires in the shared Redis store.
pub struct NoopPresetStore;

#[axum::async_trait]
impl PresetStore for NoopPresetStore {
    async fn get(&self, _name: &str) -> anyhow::Result<Option<TransformParams>> {
        Ok(None)
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}
