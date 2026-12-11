use super::{sharpen, LayerPosition, TransformParams, UnsharpMask, Watermark};
use serde::Deserialize;

/// Keep omissions distinct from explicit settings until the named preset is loaded.
#[derive(Deserialize)]
pub(crate) struct TransformQuery {
    pub preset: Option<String>,
    pub fmt: Option<String>,
    wid: Option<u32>,
    hei: Option<u32>,
    fit: Option<String>,
    qlt: Option<u8>,
    crop: Option<String>,
    rotate: Option<i32>,
    flip: Option<String>,
    #[serde(default, deserialize_with = "sharpen::deserialize_switch")]
    sharp: Option<bool>,
    unsharp: Option<UnsharpMask>,
    layer: Option<String>,
    layer_pos: Option<LayerPosition>,
    layer_opacity: Option<String>,
}

impl TransformQuery {
    pub fn resolve(self, defaults: TransformParams) -> Result<TransformParams, &'static str> {
        // An explicit sharpening switch selects the default mask or disables it,
        // even when the named preset had a custom mask. Explicit unsharp wins.
        let unsharp = match self.sharp {
            Some(_) => self.unsharp,
            None => self.unsharp.or(defaults.unsharp),
        };
        Ok(TransformParams {
            wid: self.wid.or(defaults.wid),
            hei: self.hei.or(defaults.hei),
            fit: self.fit.or(defaults.fit),
            fmt: self.fmt.or(defaults.fmt),
            qlt: self.qlt.or(defaults.qlt),
            crop: self.crop.or(defaults.crop),
            rotate: self.rotate.or(defaults.rotate),
            flip: self.flip.or(defaults.flip),
            sharp: self.sharp.unwrap_or(defaults.sharp),
            unsharp,
            watermark: Watermark::resolve(
                self.layer,
                self.layer_pos,
                self.layer_opacity,
                defaults.watermark,
            )?,
        })
    }
}

impl TryFrom<TransformQuery> for TransformParams {
    type Error = &'static str;

    fn try_from(query: TransformQuery) -> Result<Self, Self::Error> {
        query.resolve(Self::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Query;

    fn query(fields: &str) -> TransformQuery {
        Query::try_from_uri(&format!("/?{fields}").parse().unwrap())
            .unwrap()
            .0
    }

    #[test]
    fn resolves_each_field_before_applying_transform_defaults() {
        let stored = "wid=20&hei=18&fit=stretch&fmt=auto&qlt=75&crop=1,2,5,6&rotate=180&flip=v&sharp=1&layer=first.png&layer_pos=bottomleft&layer_opacity=30";
        let explicit = "wid=7&hei=9&fit=crop&fmt=png&qlt=91&crop=0,0,3,2&rotate=0&flip=h&sharp=0&layer=second.png&layer_pos=topright&layer_opacity=60";
        let defaults = TransformParams::try_from(query(stored)).unwrap();
        for (overrides, expected) in [
            ("", stored),
            (explicit, explicit),
            ("layer=second.png&unsharp=3,1.5,1,0",
             "wid=20&hei=18&fit=stretch&fmt=auto&qlt=75&crop=1,2,5,6&rotate=180&flip=v&unsharp=3,1.5,1,0&layer=second.png&layer_pos=bottomleft&layer_opacity=30"),
        ] {
            let resolved = query(overrides).resolve(defaults.clone()).unwrap();
            let expected = TransformParams::try_from(query(expected)).unwrap();
            assert_eq!(resolved.canonical_bytes().unwrap(), expected.canonical_bytes().unwrap());
        }
    }
}
