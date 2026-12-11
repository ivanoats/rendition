use libvips::{ops, VipsImage};
use serde::{de::Error, Deserialize, Deserializer, Serialize};
use std::str::FromStr;

/// URL unsharp mask in output pixels and CIELAB lightness units.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct UnsharpMask {
    radius: u8,
    sigma: f64,
    amount: f64,
    threshold: f64,
}

impl Default for UnsharpMask {
    fn default() -> Self {
        Self {
            radius: 0,
            sigma: 0.5,
            amount: 3.0,
            threshold: 2.0,
        }
    }
}

impl FromStr for UnsharpMask {
    type Err = &'static str;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let mut fields = raw.split(',').map(str::trim);
        let [Some(radius), Some(sigma), Some(amount), Some(threshold), None] =
            std::array::from_fn(|_| fields.next())
        else {
            return Err("unsharp requires radius,sigma,amount,threshold");
        };
        let radius = radius
            .parse::<u8>()
            .ok()
            .filter(|r| *r <= 100)
            .ok_or("unsharp radius must be a whole number from 0 to 100")?;
        let number = |value: &str, min, max| {
            value
                .parse::<f64>()
                .ok()
                .filter(|n| (min..=max).contains(n))
                .map(|n| n.max(0.0)) // Canonicalize negative zero for cache keys.
        };
        Ok(Self {
            radius,
            sigma: number(sigma, 0.000001, 10.0)
                .ok_or("unsharp sigma must be between 0.000001 and 10")?,
            amount: number(amount, 0.0, 1_000_000.0)
                .ok_or("unsharp amount must be between 0 and 1000000")?,
            threshold: number(threshold, 0.0, 1_000_000.0)
                .ok_or("unsharp threshold must be between 0 and 1000000")?,
        })
    }
}

impl<'de> Deserialize<'de> for UnsharpMask {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

pub(super) fn deserialize_switch<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<bool>, D::Error> {
    match String::deserialize(deserializer)?.as_str() {
        "0" => Ok(Some(false)),
        "1" => Ok(Some(true)),
        _ => Err(D::Error::custom("sharp must be 0 or 1")),
    }
}

impl UnsharpMask {
    pub(super) fn is_active(&self) -> bool {
        self.amount > 0.0 && self.threshold < 100.0
    }

    pub(super) fn apply(self, image: VipsImage) -> libvips::Result<VipsImage> {
        if !image.image_hasalpha() {
            return self.sharpen_color(image);
        }
        // A LAB round trip can quantize 16-bit alpha even when only lightness changes.
        let color_bands = image.get_bands() - 1;
        let color =
            ops::extract_band_with_opts(&image, 0, &ops::ExtractBandOptions { n: color_bands })?;
        let alpha = ops::extract_band(&image, color_bands)?;
        ops::bandjoin(&mut [self.sharpen_color(color)?, alpha])
    }

    fn sharpen_color(self, image: VipsImage) -> libvips::Result<VipsImage> {
        if self.radius == 0 {
            return ops::sharpen_with_opts(
                &image,
                &ops::SharpenOptions {
                    sigma: self.sigma,
                    m_2: self.amount,
                    x_1: self.threshold,
                    ..Default::default()
                },
            );
        }

        // Native sharpen derives its kernel extent from sigma. For a caller-selected
        // radius, convolve L* with a Gaussian truncated to exactly that many pixels.
        let lab = ops::colourspace(&image, ops::Interpretation::Lab)?;
        let lightness = ops::extract_band(&lab, 0)?;
        let blurred = ops::convsep(&lightness, &self.gaussian_kernel()?)?;
        let detail = ops::subtract(&lightness, &blurred)?;
        let magnitude = ops::abs(&detail)?;
        let active = ops::relational_const(
            &magnitude,
            ops::OperationRelational::More,
            &mut [self.threshold],
        )?;

        // Match the native edge slope and its default limits of +10/-20 L*.
        let gain = ops::linear(
            &magnitude,
            &mut [self.amount],
            &mut [-self.threshold * self.amount],
        )?;
        let signed_gain = ops::multiply(&gain, &ops::sign(&detail)?)?;
        let correction = ops::bandrank(&mut [
            VipsImage::new_from_image1(&lightness, -20.0)?,
            signed_gain,
            VipsImage::new_from_image1(&lightness, 10.0)?,
        ])?;
        let sharpened = ops::add(&lightness, &correction)?;
        let chroma = ops::extract_band_with_opts(
            &lab,
            1,
            &ops::ExtractBandOptions {
                n: lab.get_bands() - 1,
            },
        )?;
        let result = ops::bandjoin(&mut [sharpened, chroma])?;
        let restored = ops::colourspace_with_opts(
            &result,
            image.get_interpretation()?,
            &ops::ColourspaceOptions {
                source_space: ops::Interpretation::Lab,
            },
        )?;
        // Keep the original samples wherever the detail is below threshold.
        ops::ifthenelse(&active, &restored, &image)
    }

    fn gaussian_kernel(self) -> libvips::Result<VipsImage> {
        let radius = i32::from(self.radius);
        let mut weights: Vec<_> = (-radius..=radius)
            .map(|x| (-0.5 * (f64::from(x) / self.sigma).powi(2)).exp())
            .collect();
        let sum: f64 = weights.iter().sum();
        for weight in &mut weights {
            *weight /= sum;
        }
        VipsImage::image_new_matrix_from_array(2 * radius + 1, 1, &weights)
    }
}

#[cfg(test)]
mod tests {
    use crate::transform::TransformParams;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn equivalent_mask_spellings_have_the_same_cache_key(
            radius in 0u8..=100, sigma in 1u8..=10, amount in 1u8..=10, threshold in 0u8..100,
        ) {
            let mask = |text: String| TransformParams {
                unsharp: Some(text.parse().unwrap()),
                ..Default::default()
            };
            let short = mask(format!("{radius},{sigma},{amount},{threshold}"));
            let long = mask(format!("{radius}, {sigma}.0, {amount}.00, {threshold}.0"));
            prop_assert_eq!(short.canonical_bytes(), long.canonical_bytes());
            prop_assert_ne!(short.canonical_bytes(), TransformParams::default().canonical_bytes());
        }
    }
}
