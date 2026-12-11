//! Named transform presets shared by the admin API and CDN.
mod redis_store;

pub(crate) use redis_store::{NamedPreset, PresetError, RedisPresetStore};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::transform::TransformParams;

#[axum::async_trait]
pub trait PresetStore: Send + Sync + 'static {
    /// Return the current defaults, or `None` if the named preset does not exist.
    #[allow(clippy::double_must_use)] // async_trait also marks the generated future as must_use.
    async fn get(&self, name: &str) -> anyhow::Result<Option<TransformParams>>;
}

/// The default when no Redis backend is configured.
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

/// Preserve the public query parameter names and the values supplied by the admin.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct PresetParams(Map<String, Value>);

impl PresetParams {
    pub fn validate_for_write(&self, max_dimension: u32) -> Result<(), PresetError> {
        let params = self.resolve(max_dimension)?;
        if params
            .fmt
            .as_deref()
            .is_some_and(|f| !matches!(f, "jpeg" | "png" | "webp" | "avif" | "auto"))
        {
            return Err(PresetError::Invalid("unsupported preset format"));
        }
        if params
            .fit
            .as_deref()
            .is_some_and(|f| !matches!(f, "constrain" | "crop" | "stretch" | "fill" | "smart"))
        {
            return Err(PresetError::Invalid("unsupported preset fit mode"));
        }
        Ok(())
    }

    pub fn resolve(&self, max_dimension: u32) -> Result<TransformParams, PresetError> {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        for (name, value) in &self.0 {
            if !matches!(
                name.as_str(),
                "wid"
                    | "hei"
                    | "fit"
                    | "fmt"
                    | "qlt"
                    | "crop"
                    | "rotate"
                    | "flip"
                    | "sharp"
                    | "unsharp"
                    | "layer"
                    | "layer_pos"
                    | "layer_opacity"
            ) {
                return Err(PresetError::Invalid("unknown transform parameter"));
            }
            match value {
                Value::Number(n) => query.append_pair(name, &n.to_string()),
                Value::String(s) => query.append_pair(name, s),
                _ => {
                    return Err(PresetError::Invalid(
                        "expected a number or string for a transform parameter",
                    ))
                }
            };
        }
        let params: TransformParams = serde_urlencoded::from_str(&query.finish())
            .map_err(|_| PresetError::Invalid("invalid transform parameter"))?;
        if !params.dimensions_within(max_dimension) {
            return Err(PresetError::Invalid("dimensions exceed configured limits"));
        }
        if params.qlt.is_some_and(|q| !(1..=100).contains(&q)) {
            return Err(PresetError::Invalid("qlt must be between 1 and 100"));
        }
        if params
            .rotate
            .is_some_and(|r| !matches!(r, 0 | 90 | 180 | 270))
        {
            return Err(PresetError::Invalid("rotate must be 0, 90, 180 or 270"));
        }
        if params
            .flip
            .as_deref()
            .is_some_and(|s| !matches!(s, "h" | "v" | "hv" | "vh"))
        {
            return Err(PresetError::Invalid("flip must be h, v, hv or vh"));
        }
        if let Some(crop) = &params.crop {
            crate::transform::crop_rectangle(crop).map_err(PresetError::Invalid)?;
        }
        Ok(params)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    proptest! {
        #[test]
        fn submitted_json_round_trips_and_resolves_like_the_url(
            width in proptest::option::of(1u32..=32),
            quality in 1u8..=100, text_width in any::<bool>(),
            include_layer in any::<bool>(), crop_size in 1..=16u8,
            layer_id in "[a-z0-9]{1,8}",
        ) {
            let mut input = json!({"qlt":quality.to_string(),"crop":format!("0, 1, {crop_size}, {crop_size}")});
            let mut url = format!("qlt={quality}&crop=0%2C+1%2C+{crop_size}%2C+{crop_size}");
            if let Some(w) = width {
                input["wid"] = if text_width {json!(w.to_string())} else { json!(w) };
                url.push_str(&format!("&wid={w}"));
            }
            if include_layer {
                input["layer"] = json!(format!("brand/{layer_id} &+%.png"));
                url.push_str(&format!("&layer=brand%2F{layer_id}+%26%2B%25.png"));
            }
            let preset: PresetParams = serde_json::from_value(input.clone()).unwrap();
            prop_assert_eq!(serde_json::to_value(&preset).unwrap(),input);
            let direct: TransformParams = serde_urlencoded::from_str(&url).unwrap();
            prop_assert_eq!(preset.resolve(32).unwrap().canonical_bytes(),direct.canonical_bytes());
        }
    }

    #[test]
    fn preset_parameters_follow_the_cdn_query_syntax() {
        let input = json!({"wid":16,"hei":8,"crop":"0,0,32,32","fit":"smart","fmt":"auto","rotate":90,"flip":"h","qlt":83,"sharp":1,"unsharp":"3,1,2,0","layer":"brand/mark.png","layer_pos":"topright","layer_opacity":70});
        let params: PresetParams = serde_json::from_value(input).unwrap();
        let result = params.resolve(32).unwrap();
        let direct: TransformParams = serde_urlencoded::from_str("wid=16&hei=8&crop=0,0,32,32&fit=smart&fmt=auto&rotate=90&flip=h&qlt=83&sharp=1&unsharp=3,1,2,0&layer=brand%2Fmark.png&layer_pos=topright&layer_opacity=70").unwrap();
        assert_eq!(result.canonical_bytes(), direct.canonical_bytes());
    }

    #[test]
    fn rejects_invalid_or_recursive_preset_parameters() {
        for bad in [
            json!({"wid":33}),
            json!({"hei":0}),
            json!({"qlt":101}),
            json!({"rotate":17}),
            json!({"crop":"1,2,3"}),
            json!({"crop":"0,-1,2,3"}),
            json!({"layer_opacity":120}),
            json!({"layer":"../logo.png"}),
            json!({"sharp":3}),
            json!({"preset":"nested"}),
            json!({"width":100}),
            json!({"wid":[1]}),
        ] {
            let params: PresetParams = serde_json::from_value(bad.clone()).unwrap();
            assert!(params.resolve(32).is_err(), "{bad}");
        }
    }
}
