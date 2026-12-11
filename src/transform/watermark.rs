use anyhow::Context;
use libvips::{ops, VipsImage};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LayerPosition {
    #[default]
    Center,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl LayerPosition {
    fn offset(self, dx: i32, dy: i32) -> (i32, i32) {
        match self {
            Self::Center => (dx.div_euclid(2), dy.div_euclid(2)),
            Self::TopLeft => (0, 0),
            Self::TopRight => (dx, 0),
            Self::BottomLeft => (0, dy),
            Self::BottomRight => (dx, dy),
        }
    }
}

/// A single overlay in the source asset's storage backend.
#[derive(Clone, Debug, Serialize)]
pub struct Watermark {
    path: String,
    position: LayerPosition,
    opacity: u8,
}

impl Watermark {
    pub(super) fn resolve(
        path: Option<String>,
        position: Option<LayerPosition>,
        opacity: Option<String>,
        defaults: Option<Self>,
    ) -> Result<Option<Self>, &'static str> {
        let (default_path, default_position, default_opacity) = match defaults {
            Some(mark) => (Some(mark.path), mark.position, mark.opacity),
            None => (None, LayerPosition::Center, 100),
        };
        let Some(path) = path.or(default_path) else {
            return if position.is_some() || opacity.is_some() {
                Err("layer_pos and layer_opacity require layer")
            } else {
                Ok(None)
            };
        };
        let position = position.unwrap_or(default_position);
        let opacity = match opacity {
            Some(value) => value
                .parse()
                .map_err(|_| "layer_opacity must be a whole percentage from 0 to 100")?,
            None => default_opacity,
        };
        Self::new(path, position, opacity).map(Some)
    }

    pub fn new(path: String, position: LayerPosition, opacity: u8) -> Result<Self, &'static str> {
        if path.contains(['\\', '\0']) || path.split('/').any(|p| matches!(p, "" | "." | "..")) {
            return Err("layer must be a relative asset path");
        }
        if opacity > 100 {
            return Err("layer_opacity must be a whole percentage from 0 to 100");
        }
        Ok(Self {
            path,
            position,
            opacity,
        })
    }

    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    pub(super) fn visible(&self) -> bool {
        self.opacity > 0
    }

    pub(super) fn composite(&self, base: VipsImage, bytes: &[u8]) -> anyhow::Result<VipsImage> {
        let overlay =
            VipsImage::new_from_buffer(bytes, "").context("failed to decode watermark")?;
        let (x, y) = self.position.offset(
            base.get_width() - overlay.get_width(),
            base.get_height() - overlay.get_height(),
        );
        use ops::Interpretation::{Grey16, Rgb16, Srgb, BW};
        let base_space = base.get_interpretation()?;
        let overlay_space = overlay.get_interpretation()?;
        let grey = matches!(base_space, BW | Grey16) && matches!(overlay_space, BW | Grey16);
        let sixteen_bit = matches!(base_space, Rgb16 | Grey16);
        let space = match (grey, sixteen_bit) {
            (true, true) => Grey16,
            (true, false) => BW,
            (false, true) => Rgb16,
            (false, false) => Srgb,
        };
        let overlay = ops::colourspace(&overlay, space)?;
        let overlay = if self.opacity < 100 {
            let rgba = if overlay.image_hasalpha() {
                overlay
            } else {
                ops::addalpha(&overlay)?
            };
            let bands = rgba.get_bands() as usize;
            let mut gains = vec![1.0; bands];
            gains[bands - 1] = f64::from(self.opacity) / 100.0;
            ops::linear(&rgba, &mut gains, &mut vec![0.0; bands])?
        } else {
            overlay
        };
        let merged = ops::composite_2_with_opts(
            &base,
            &overlay,
            ops::BlendMode::Over,
            &ops::Composite2Options {
                x,
                y,
                compositing_space: space,
                ..Default::default()
            },
        )?;
        // Composite adds an opaque alpha band to bases without one.
        let merged = if base.image_hasalpha() {
            merged
        } else {
            ops::extract_band_with_opts(
                &merged,
                0,
                &ops::ExtractBandOptions {
                    n: merged.get_bands() - 1,
                },
            )?
        };
        let format = if sixteen_bit {
            ops::BandFormat::Ushort
        } else {
            ops::BandFormat::Uchar
        };
        Ok(ops::cast(&merged, format)?)
    }
}
