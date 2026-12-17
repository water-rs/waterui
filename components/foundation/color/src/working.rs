//! Conversions between the authoring spaces and Cherenkov's working colour.
//!
//! [`WorkingColor`] is linear Display P3 with straight alpha and an extended
//! range: values above `1.0` are brighter than SDR white. The authoring
//! spaces (`Srgb`, `P3`, `Oklch`) resolve into it, and the perceptual
//! adjustments on `Color` go through Oklch and back.

use cherenkov_record::{Color as SpaceColor, LinearDisplayP3, LinearSrgb, WorkingColor};
use color::{AlphaColor, Oklch as OklchSpace};

use super::{Oklch, Srgb, linear_to_srgb};

/// Builds a working colour from linear sRGB components and an alpha.
#[must_use]
pub fn from_linear_srgb([red, green, blue]: [f32; 3], alpha: f32) -> WorkingColor {
    SpaceColor::<LinearSrgb>::new([red, green, blue, alpha]).into()
}

/// The linear sRGB components of a working colour, alpha dropped.
#[must_use]
pub fn to_linear_srgb(color: WorkingColor) -> [f32; 3] {
    let [red, green, blue, _] = color.components;
    let converted = AlphaColor::<LinearDisplayP3>::new([red, green, blue, 1.0])
        .convert::<LinearSrgb>()
        .components;
    [converted[0], converted[1], converted[2]]
}

/// The gamma-encoded sRGB colour nearest to a working colour, alpha dropped.
#[must_use]
pub fn to_srgb(color: WorkingColor) -> Srgb {
    let [red, green, blue] = to_linear_srgb(color);
    Srgb::new(
        linear_to_srgb(red),
        linear_to_srgb(green),
        linear_to_srgb(blue),
    )
}

/// The Oklch coordinates of a working colour, alpha dropped.
#[must_use]
pub fn to_oklch(color: WorkingColor) -> Oklch {
    let [red, green, blue, _] = color.components;
    let [lightness, chroma, hue, _] = AlphaColor::<LinearDisplayP3>::new([red, green, blue, 1.0])
        .convert::<OklchSpace>()
        .components;
    Oklch::new(lightness, chroma, if hue.is_finite() { hue } else { 0.0 })
}

/// Builds a working colour from Oklch coordinates and an alpha.
#[must_use]
pub fn from_oklch(oklch: Oklch, alpha: f32) -> WorkingColor {
    let converted =
        AlphaColor::<OklchSpace>::new([oklch.lightness, oklch.chroma, oklch.hue, alpha])
            .convert::<LinearDisplayP3>()
            .components;
    WorkingColor::new(converted)
}

/// Scales the colour channels by `1 + headroom`, brightening it past SDR white.
///
/// Non-finite or negative headroom is no headroom.
#[must_use]
pub fn with_headroom(color: WorkingColor, headroom: f32) -> WorkingColor {
    let headroom = if headroom.is_finite() && headroom > 0.0 {
        headroom
    } else {
        0.0
    };
    let scale = 1.0 + headroom;
    let [red, green, blue, alpha] = color.components;
    WorkingColor::new([red * scale, green * scale, blue * scale, alpha])
}

/// Linearly interpolates every component, `t` clamped to `[0, 1]`.
#[must_use]
pub fn lerp(first: WorkingColor, second: WorkingColor, t: f32) -> WorkingColor {
    let t = t.clamp(0.0, 1.0);
    let mut components = [0.0; 4];
    for (index, out) in components.iter_mut().enumerate() {
        *out = (second.components[index] - first.components[index])
            .mul_add(t, first.components[index]);
    }
    WorkingColor::new(components)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPSILON: f32 = 1e-5;

    fn approx_eq(a: f32, b: f32) -> bool {
        (a - b).abs() <= EPSILON
    }

    #[test]
    fn with_headroom_scales_rgb_above_one_and_preserves_alpha() {
        let base = WorkingColor::new([0.5, 1.0, 0.25, 0.4]);
        let boosted = with_headroom(base, 1.5);

        assert!(approx_eq(boosted.components[0], 1.25));
        assert!(approx_eq(boosted.components[1], 2.5));
        assert!(approx_eq(boosted.components[2], 0.625));
        assert!(approx_eq(boosted.components[3], 0.4));

        // Applying headroom to an already extended-range color scales further.
        let stacked = with_headroom(boosted, 1.0);
        assert!(approx_eq(stacked.components[0], 2.5));
        assert!(approx_eq(stacked.components[1], 5.0));
        assert!(approx_eq(stacked.components[2], 1.25));
        assert!(approx_eq(stacked.components[3], 0.4));
    }

    #[test]
    fn with_headroom_sanitizes_zero_negative_and_non_finite_inputs() {
        let base = WorkingColor::new([0.8, 0.4, 0.2, 0.75]);
        let edge_inputs = [
            0.0,
            -0.0,
            -0.25,
            -100.0,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MIN,
        ];

        for headroom in edge_inputs {
            let result = with_headroom(base, headroom);
            assert_eq!(
                result.components, base.components,
                "headroom {headroom:?} should leave color unchanged"
            );
        }
    }

    #[test]
    fn to_srgb_preserves_sdr_boundary_and_extended_range() {
        let sdr_white = with_headroom(WorkingColor::new([1.0, 1.0, 1.0, 1.0]), 0.0);
        let sdr_encoded = to_srgb(sdr_white);
        assert!(approx_eq(sdr_encoded.red, 1.0));
        assert!(approx_eq(sdr_encoded.green, 1.0));
        assert!(approx_eq(sdr_encoded.blue, 1.0));

        let hdr_white = with_headroom(WorkingColor::new([1.0, 1.0, 1.0, 1.0]), 1.0);
        let hdr_encoded = to_srgb(hdr_white);
        assert!(hdr_encoded.red > 1.0);
        assert!(hdr_encoded.green > 1.0);
        assert!(hdr_encoded.blue > 1.0);
    }
}
