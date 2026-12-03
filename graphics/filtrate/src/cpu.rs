//! SIMD CPU kernels for colour filters.
//!
//! A kernel runs on premultiplied RGBA in its stage's operating space. Most
//! kernels are linear maps in the linear working space itself, so each
//! builds a 4x4 matrix from its parameters and runs the shared SIMD loop:
//! one `f32x4` per pixel, the output accumulated column by column with
//! fused multiply-adds. A kernel whose stage declares
//! [`OperatingSpace::Srgb`] runs on sRGB-encoded pixels; the generated
//! `apply_cpu` brackets it in `filtrate_core`'s [`to_srgb`]/[`from_srgb`],
//! the CPU twins of the executor's `to_srgb`/`from_srgb` conversion stages
//! (`filtrate_core::space::{TO_SRGB_WGSL, FROM_SRGB_WGSL}`).

use fearless_simd::{Simd, SimdBase, SimdFloat, f32x4};
use filtrate_core::{
    AuxData, AuxFormat, AuxImage, CpuFilter, CpuFilterError, CpuImage, FilterParam, OperatingSpace,
    SpatialFilter, WorkingSpace,
    space::{convert, from_srgb, to_srgb},
};
use waterui_contract::contract_violation;

use crate::filters::{
    BlendWithImage, Blur, GAUSSIAN_RADIUS_PER_SIGMA, GaussianBlur, OverscrollStretch, SRGB_LUMA,
    STRETCH_INTERPOLATION_STRENGTH,
};

/// A 4x4 matrix on premultiplied RGBA, stored as columns: the output is
/// `c[0] * r + c[1] * g + c[2] * b + c[3] * a`.
struct Matrix([[f32; 4]; 4]);

impl Matrix {
    fn apply(&self, pixels: &mut [[f32; 4]]) {
        cherenkov_simd::dispatch!(cherenkov_simd::detect(), simd => self.apply_simd(simd, pixels));
    }

    #[expect(clippy::inline_always, reason = "inherits dispatched target features")]
    #[inline(always)]
    fn apply_simd<S: Simd>(&self, simd: S, pixels: &mut [[f32; 4]]) {
        let red = f32x4::load_array(simd, self.0[0]);
        let green = f32x4::load_array(simd, self.0[1]);
        let blue = f32x4::load_array(simd, self.0[2]);
        let alpha = f32x4::load_array(simd, self.0[3]);
        for pixel in pixels {
            let [r, g, b, a] = *pixel;
            let out = alpha * simd.splat_f32x4(a);
            let out = blue.mul_add(simd.splat_f32x4(b), out);
            let out = green.mul_add(simd.splat_f32x4(g), out);
            *pixel = red.mul_add(simd.splat_f32x4(r), out).to_array();
        }
    }

    /// `rgb' = keep * rgb + toward * luma(rgb)`, alpha unchanged: the shape
    /// of saturation and grayscale.
    fn luma_mix(space: &WorkingSpace, keep: f32, toward: f32) -> Self {
        let column = |channel: usize| {
            let mut column = [toward * space.luma[channel]; 4];
            column[channel] += keep;
            column[3] = 0.0;
            column
        };
        Self([column(0), column(1), column(2), [0.0, 0.0, 0.0, 1.0]])
    }
}

/// [`Brightness`](crate::filters::Brightness): `rgb + amount * a`.
pub fn brightness(params: [f32; 1], _space: &WorkingSpace, pixels: &mut [[f32; 4]]) {
    let amount = params[0];
    Matrix([
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [amount, amount, amount, 1.0],
    ])
    .apply(pixels);
}

/// [`Saturation`](crate::filters::Saturation): `mix(luma, rgb, amount)`.
pub fn saturation(params: [f32; 1], space: &WorkingSpace, pixels: &mut [[f32; 4]]) {
    let amount = params[0];
    Matrix::luma_mix(space, amount, 1.0 - amount).apply(pixels);
}

/// [`Grayscale`](crate::filters::Grayscale): `mix(rgb, luma, intensity)`.
pub fn grayscale(params: [f32; 1], space: &WorkingSpace, pixels: &mut [[f32; 4]]) {
    let intensity = params[0];
    Matrix::luma_mix(space, 1.0 - intensity, intensity).apply(pixels);
}

/// [`HueRotation`](crate::filters::HueRotation): the CSS/SVG `hue-rotate`
/// matrix (Filter Effects Module Level 1, `feColorMatrix
/// type="hueRotate"`) on premultiplied RGB, alpha unchanged.
pub fn hue_rotation(params: [f32; 1], _space: &WorkingSpace, pixels: &mut [[f32; 4]]) {
    let (sin, cos) = params[0].to_radians().sin_cos();
    // A spec coefficient: `base + cos·cos_k + sin·sin_k`.
    let coefficient =
        |base: f32, cos_k: f32, sin_k: f32| sin.mul_add(sin_k, cos.mul_add(cos_k, base));
    Matrix([
        // Columns are the red, green and blue input channels' contributions
        // to (r', g', b').
        [
            coefficient(0.213, 0.787, -0.213),
            coefficient(0.213, -0.213, 0.143),
            coefficient(0.213, -0.213, -0.787),
            0.0,
        ],
        [
            coefficient(0.715, -0.715, -0.715),
            coefficient(0.715, 0.285, 0.140),
            coefficient(0.715, -0.715, 0.715),
            0.0,
        ],
        [
            coefficient(0.072, -0.072, 0.928),
            coefficient(0.072, -0.072, -0.283),
            coefficient(0.072, 0.928, 0.072),
            0.0,
        ],
        [0.0, 0.0, 0.0, 1.0],
    ])
    .apply(pixels);
}

/// [`ColorMatrix`](crate::filters::ColorMatrix): the 3x4 matrix on
/// straight-alpha RGB, whose bias column scales with alpha on premultiplied
/// colour.
pub fn color_matrix(params: [f32; 12], _space: &WorkingSpace, pixels: &mut [[f32; 4]]) {
    let column =
        |index: usize, alpha: f32| [params[index], params[4 + index], params[8 + index], alpha];
    Matrix([
        column(0, 0.0),
        column(1, 0.0),
        column(2, 0.0),
        column(3, 1.0),
    ])
    .apply(pixels);
}

/// [`LumaCurve`](crate::filters::LumaCurve): the Bézier tone curve on the
/// sRGB luma plus the chroma gain, on premultiplied sRGB colour — the
/// stage's declared operating space is sRGB, so the kernel runs between
/// [`to_srgb`](filtrate_core::space::to_srgb) and
/// [`from_srgb`](filtrate_core::space::from_srgb).
#[expect(
    clippy::suboptimal_flops,
    reason = "preserves the WGSL Bézier evaluation order"
)]
pub fn luma_curve(params: [f32; 7], _space: &WorkingSpace, pixels: &mut [[f32; 4]]) {
    let [v0, v1, v2, v3, amount, chroma, offset] = params;
    convert(pixels, |straight| {
        let luma = straight[0].mul_add(
            SRGB_LUMA[0],
            straight[1].mul_add(SRGB_LUMA[1], straight[2] * SRGB_LUMA[2]),
        );
        let t = luma.clamp(0.0, 1.0);
        let u = 1.0 - t;
        let curve = u * u * u * v0 + 3.0 * t * u * u * v1 + 3.0 * t * t * u * v2 + t * t * t * v3;
        let tone = amount.mul_add(curve - luma, luma) + offset;
        straight.map(|channel| tone + chroma * (channel - luma))
    });
}

impl<T: FilterParam> CpuFilter for GaussianBlur<T> {
    fn cpu_footprint(params: &Self::Params) -> filtrate_core::Footprint {
        Self::footprint_of(params)
    }

    fn apply_cpu_image(
        &self,
        params: &Self::Params,
        _space: &WorkingSpace,
        image: &mut CpuImage<'_>,
    ) -> Result<(), CpuFilterError> {
        match self.space {
            OperatingSpace::Working => gaussian_blur(params[0], image),
            OperatingSpace::Srgb => {
                to_srgb(image.pixels);
                gaussian_blur(params[0], image);
                from_srgb(image.pixels);
            }
            other => unreachable!("unsupported OperatingSpace variant: {other:?}"),
        }
        Ok(())
    }
}

impl<T: FilterParam> CpuFilter for Blur<T> {
    fn cpu_footprint(params: &Self::Params) -> filtrate_core::Footprint {
        Self::footprint_of(params)
    }

    fn apply_cpu_image(
        &self,
        params: &Self::Params,
        _space: &WorkingSpace,
        image: &mut CpuImage<'_>,
    ) -> Result<(), CpuFilterError> {
        box_blur(params[0], image);
        Ok(())
    }
}

impl<A: FilterParam> CpuFilter for BlendWithImage<A> {
    fn cpu_footprint(params: &Self::Params) -> filtrate_core::Footprint {
        Self::footprint_of(params)
    }

    fn apply_cpu_image(
        &self,
        params: &Self::Params,
        _space: &WorkingSpace,
        image: &mut CpuImage<'_>,
    ) -> Result<(), CpuFilterError> {
        let data = self
            .image
            .data()
            .ok_or(CpuFilterError::GpuImage { index: 0 })?;
        blend_with_image(
            *params,
            data,
            self.image.width(),
            self.image.height(),
            image,
        );
        Ok(())
    }
}

impl<T: FilterParam> CpuFilter for OverscrollStretch<T> {
    fn cpu_footprint(params: &Self::Params) -> filtrate_core::Footprint {
        Self::footprint_of(params)
    }

    fn apply_cpu_image(
        &self,
        params: &Self::Params,
        _space: &WorkingSpace,
        image: &mut CpuImage<'_>,
    ) -> Result<(), CpuFilterError> {
        overscroll_stretch(*params, image);
        Ok(())
    }
}

/// The stage's `stretch_axis`: HWUI's `computeOverscroll` for a position
/// inside `[0, extent]`.
#[expect(
    clippy::suboptimal_flops,
    reason = "mirrors the WGSL stage's evaluation order"
)]
fn stretch_axis(position: f32, overscroll: f32, extent: f32) -> f32 {
    // `mix(1, offset / extent, strength)`.
    let mix = |offset: f32| {
        (1.0 - STRETCH_INTERPOLATION_STRENGTH)
            + offset * (1.0 / extent) * STRETCH_INTERPOLATION_STRENGTH
    };
    let stretched = extent / (1.0 + overscroll.abs());
    if overscroll > 0.0 {
        let offset = extent - position;
        stretched - offset / (1.0 + overscroll * mix(offset))
    } else if overscroll < 0.0 {
        let offset = position;
        extent - (stretched - offset / (1.0 - overscroll * mix(offset)))
    } else {
        position
    }
}

/// [`OverscrollStretch`]: each pixel inside the frame takes the bilinear
/// sample at its warped position, read from the window's input and clamped
/// like [`CpuImage`] samples; pixels outside the frame keep their value.
///
/// A frame that is not invertible breaks the stage's contract: the image is
/// left unchanged.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::many_single_char_names,
    clippy::suboptimal_flops,
    reason = "surface coordinates fit f32 and i64; the frame mapping mirrors the WGSL stage's `frame_a`..`frame_f`"
)]
fn overscroll_stretch(params: [f32; 10], image: &mut CpuImage<'_>) {
    let [a, b, c, d, e, f, width, height, stretch_x, stretch_y] = params;
    let determinant = a * d - b * c;
    if !(determinant.is_finite() && determinant != 0.0) {
        contract_violation!(
            "OverscrollStretch: the frame [{a}, {b}, {c}, {d}, {e}, {f}] is not invertible; \
             the image is left unchanged"
        );
        return;
    }
    let columns = image.size.0;
    let rows = image.pixels.len().checked_div(columns).unwrap_or(0);
    if rows == 0 {
        return;
    }
    // Half a pixel along each frame axis: the stage's edge-texel clamp.
    let inset = [0.5 / a.hypot(b), 0.5 / c.hypot(d)];
    let input = image.pixels.to_vec();
    let texel = |x: i64, y: i64| {
        let x = x.clamp(0, columns as i64 - 1) as usize;
        let y = (y - image.top as i64).clamp(0, rows as i64 - 1) as usize;
        input[y * columns + x]
    };
    for row in 0..rows {
        let pixel_y = (image.top + row) as f32 + 0.5;
        for column in 0..columns {
            let relative = [column as f32 + 0.5 - e, pixel_y - f];
            let local = [
                (d * relative[0] - c * relative[1]) / determinant,
                (a * relative[1] - b * relative[0]) / determinant,
            ];
            if !(0.0..=width).contains(&local[0]) || !(0.0..=height).contains(&local[1]) {
                continue;
            }
            let warped = [
                stretch_axis(local[0], stretch_x, width)
                    .max(inset[0])
                    .min(width - inset[0]),
                stretch_axis(local[1], stretch_y, height)
                    .max(inset[1])
                    .min(height - inset[1]),
            ];
            let source = [
                a * warped[0] + c * warped[1] + e - 0.5,
                b * warped[0] + d * warped[1] + f - 0.5,
            ];
            let base = [source[0].floor(), source[1].floor()];
            let t = [source[0] - base[0], source[1] - base[1]];
            let (x0, y0) = (base[0] as i64, base[1] as i64);
            let lerp = |p: [f32; 4], q: [f32; 4], t: f32| -> [f32; 4] {
                std::array::from_fn(|channel| p[channel] * (1.0 - t) + q[channel] * t)
            };
            image.pixels[row * columns + column] = lerp(
                lerp(texel(x0, y0), texel(x0 + 1, y0), t[0]),
                lerp(texel(x0, y0 + 1), texel(x0 + 1, y0 + 1), t[0]),
                t[1],
            );
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the positive WGSL radius is converted to the CPU loop index"
)]
fn gaussian_blur(sigma: f32, image: &mut CpuImage<'_>) {
    let width = image.size.0;
    if width == 0 || image.pixels.is_empty() {
        return;
    }
    let height = image.pixels.len() / width;
    debug_assert_eq!(height * width, image.pixels.len());
    let sigma = sigma.max(0.001);
    let radius = (sigma * GAUSSIAN_RADIUS_PER_SIGMA).ceil() as usize;
    let (mut weights, weight_total) = gaussian_weights(sigma, radius);
    let inv_total = 1.0 / weight_total;
    for weight in &mut weights {
        *weight *= inv_total;
    }
    let mut temporary = vec![[0.0; 4]; image.pixels.len()];
    cherenkov_simd::dispatch!(cherenkov_simd::detect(), simd => {
        gaussian_pass_horizontal_simd(simd, image.pixels, &mut temporary, width, height, &weights);
        gaussian_pass_vertical_simd(simd, &temporary, image.pixels, width, height, &weights);
    });
}

fn gaussian_weights(sigma: f32, radius: usize) -> (Vec<f32>, f32) {
    cherenkov_simd::dispatch!(cherenkov_simd::detect(), simd => gaussian_weights_simd(simd, sigma, radius))
}

#[expect(
    clippy::cast_precision_loss,
    reason = "blur offsets fit f32 pixel coordinates"
)]
#[expect(clippy::inline_always, reason = "inherits dispatched target features")]
#[inline(always)]
fn gaussian_weights_simd<S: Simd>(simd: S, sigma: f32, radius: usize) -> (Vec<f32>, f32) {
    let k = 1.0 / (sigma * std::f32::consts::SQRT_2);
    let mut edge = cherenkov_simd::math::erf4(simd, simd.splat_f32x4(0.5 * k))[0];
    let mut weights = Vec::with_capacity(radius + 1);
    weights.push(edge);
    let mut total = edge;
    for offset in (1..=radius).step_by(4) {
        let points = f32x4::load_array(
            simd,
            [
                (offset as f32 + 0.5) * k,
                ((offset + 1) as f32 + 0.5) * k,
                ((offset + 2) as f32 + 0.5) * k,
                ((offset + 3) as f32 + 0.5) * k,
            ],
        );
        let edges = cherenkov_simd::math::erf4(simd, points).to_array();
        for next_edge in &edges[..(radius + 1 - offset).min(4)] {
            let weight = 0.5 * (*next_edge - edge);
            weights.push(weight);
            total = 2.0_f32.mul_add(weight, total);
            edge = *next_edge;
        }
    }
    (weights, total)
}

#[expect(clippy::inline_always, reason = "inherits dispatched target features")]
#[inline(always)]
fn gaussian_pass_horizontal_simd<S: Simd>(
    simd: S,
    input: &[[f32; 4]],
    output: &mut [[f32; 4]],
    width: usize,
    height: usize,
    weights: &[f32],
) {
    let radius = weights.len().saturating_sub(1);
    let w0 = simd.splat_f32x4(weights[0]);
    let inner_start = radius.min(width);
    let inner_end = width.saturating_sub(radius).max(inner_start);
    let last_x = width - 1;

    for y in 0..height {
        let row_start = y * width;
        let in_row = &input[row_start..row_start + width];
        let out_row = &mut output[row_start..row_start + width];

        for (x, dst) in out_row[..inner_start].iter_mut().enumerate() {
            let mut sum = f32x4::load_array(simd, in_row[x]) * w0;
            for (offset, &weight) in weights.iter().enumerate().skip(1) {
                let minus = f32x4::load_array(simd, in_row[x.saturating_sub(offset)]);
                let plus = f32x4::load_array(simd, in_row[x.saturating_add(offset).min(last_x)]);
                sum = (minus + plus).mul_add(simd.splat_f32x4(weight), sum);
            }
            *dst = sum.to_array();
        }

        let mut x = inner_start;
        while x + 4 <= inner_end {
            let mut s0 = f32x4::load_array(simd, in_row[x]) * w0;
            let mut s1 = f32x4::load_array(simd, in_row[x + 1]) * w0;
            let mut s2 = f32x4::load_array(simd, in_row[x + 2]) * w0;
            let mut s3 = f32x4::load_array(simd, in_row[x + 3]) * w0;
            for (offset, &weight) in weights.iter().enumerate().skip(1) {
                let w = simd.splat_f32x4(weight);
                let l = &in_row[x - offset..x - offset + 4];
                let r = &in_row[x + offset..x + offset + 4];
                s0 = (f32x4::load_array(simd, l[0]) + f32x4::load_array(simd, r[0])).mul_add(w, s0);
                s1 = (f32x4::load_array(simd, l[1]) + f32x4::load_array(simd, r[1])).mul_add(w, s1);
                s2 = (f32x4::load_array(simd, l[2]) + f32x4::load_array(simd, r[2])).mul_add(w, s2);
                s3 = (f32x4::load_array(simd, l[3]) + f32x4::load_array(simd, r[3])).mul_add(w, s3);
            }
            out_row[x] = s0.to_array();
            out_row[x + 1] = s1.to_array();
            out_row[x + 2] = s2.to_array();
            out_row[x + 3] = s3.to_array();
            x += 4;
        }
        for x in x..inner_end {
            let mut sum = f32x4::load_array(simd, in_row[x]) * w0;
            for (offset, &weight) in weights.iter().enumerate().skip(1) {
                let minus = f32x4::load_array(simd, in_row[x - offset]);
                let plus = f32x4::load_array(simd, in_row[x + offset]);
                sum = (minus + plus).mul_add(simd.splat_f32x4(weight), sum);
            }
            out_row[x] = sum.to_array();
        }

        for (i, dst) in out_row[inner_end..].iter_mut().enumerate() {
            let x = inner_end + i;
            let mut sum = f32x4::load_array(simd, in_row[x]) * w0;
            for (offset, &weight) in weights.iter().enumerate().skip(1) {
                let minus = f32x4::load_array(simd, in_row[x.saturating_sub(offset)]);
                let plus = f32x4::load_array(simd, in_row[x.saturating_add(offset).min(last_x)]);
                sum = (minus + plus).mul_add(simd.splat_f32x4(weight), sum);
            }
            *dst = sum.to_array();
        }
    }
}

#[expect(clippy::inline_always, reason = "inherits dispatched target features")]
#[inline(always)]
fn gaussian_pass_vertical_simd<S: Simd>(
    simd: S,
    input: &[[f32; 4]],
    output: &mut [[f32; 4]],
    width: usize,
    height: usize,
    weights: &[f32],
) {
    let w0 = simd.splat_f32x4(weights[0]);
    let last_y = height - 1;

    for y in 0..height {
        let row_start = y * width;
        let center_row = &input[row_start..row_start + width];
        let out_row = &mut output[row_start..row_start + width];

        let mut x = 0;
        while x + 4 <= width {
            let mut s0 = f32x4::load_array(simd, center_row[x]) * w0;
            let mut s1 = f32x4::load_array(simd, center_row[x + 1]) * w0;
            let mut s2 = f32x4::load_array(simd, center_row[x + 2]) * w0;
            let mut s3 = f32x4::load_array(simd, center_row[x + 3]) * w0;
            for (offset, &weight) in weights.iter().enumerate().skip(1) {
                let y0 = y.saturating_sub(offset) * width + x;
                let y1 = y.saturating_add(offset).min(last_y) * width + x;
                let a = &input[y0..y0 + 4];
                let b = &input[y1..y1 + 4];
                let w = simd.splat_f32x4(weight);
                s0 = (f32x4::load_array(simd, a[0]) + f32x4::load_array(simd, b[0])).mul_add(w, s0);
                s1 = (f32x4::load_array(simd, a[1]) + f32x4::load_array(simd, b[1])).mul_add(w, s1);
                s2 = (f32x4::load_array(simd, a[2]) + f32x4::load_array(simd, b[2])).mul_add(w, s2);
                s3 = (f32x4::load_array(simd, a[3]) + f32x4::load_array(simd, b[3])).mul_add(w, s3);
            }
            out_row[x] = s0.to_array();
            out_row[x + 1] = s1.to_array();
            out_row[x + 2] = s2.to_array();
            out_row[x + 3] = s3.to_array();
            x += 4;
        }
        for x in x..width {
            let mut sum = f32x4::load_array(simd, center_row[x]) * w0;
            for (offset, &weight) in weights.iter().enumerate().skip(1) {
                let a = f32x4::load_array(simd, input[y.saturating_sub(offset) * width + x]);
                let b = f32x4::load_array(
                    simd,
                    input[y.saturating_add(offset).min(last_y) * width + x],
                );
                sum = (a + b).mul_add(simd.splat_f32x4(weight), sum);
            }
            out_row[x] = sum.to_array();
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the nonnegative WGSL radius is converted to the CPU loop index"
)]
fn box_blur(radius: f32, image: &mut CpuImage<'_>) {
    let width = image.size.0;
    if width == 0 || image.pixels.is_empty() {
        return;
    }
    let height = image.pixels.len() / width;
    debug_assert_eq!(height * width, image.pixels.len());
    // WGSL's `round`, which the stage uses, rounds half to even.
    let radius = radius.round_ties_even().max(0.0) as usize;
    if radius == 0 {
        return;
    }
    let mut temporary = vec![[0.0; 4]; image.pixels.len()];
    box_pass_horizontal(image.pixels, &mut temporary, width, height, radius);
    box_pass_vertical(&temporary, image.pixels, width, height, radius);
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "blur radii fit f64 exactly and outputs are f32 RGBA channels"
)]
fn box_pass_horizontal(
    input: &[[f32; 4]],
    output: &mut [[f32; 4]],
    width: usize,
    height: usize,
    radius: usize,
) {
    let inv_divisor = 1.0 / (radius.saturating_mul(2).saturating_add(1) as f64);
    let last_x = width - 1;
    let init_weight = (radius + 1) as f64;

    for y in 0..height {
        let row_start = y * width;
        let in_row = &input[row_start..row_start + width];
        let out_row = &mut output[row_start..row_start + width];

        let first = in_row[0];
        let mut running = [
            f64::from(first[0]) * init_weight,
            f64::from(first[1]) * init_weight,
            f64::from(first[2]) * init_weight,
            f64::from(first[3]) * init_weight,
        ];
        for offset in 1..=radius {
            let pixel = in_row[offset.min(last_x)];
            for c in 0..4 {
                running[c] += f64::from(pixel[c]);
            }
        }
        out_row[0] = [
            (running[0] * inv_divisor) as f32,
            (running[1] * inv_divisor) as f32,
            (running[2] * inv_divisor) as f32,
            (running[3] * inv_divisor) as f32,
        ];

        for x in 1..width {
            let old = in_row[(x - 1).saturating_sub(radius)];
            let new = in_row[x.saturating_add(radius).min(last_x)];
            for c in 0..4 {
                running[c] += f64::from(new[c]) - f64::from(old[c]);
            }
            out_row[x] = [
                (running[0] * inv_divisor) as f32,
                (running[1] * inv_divisor) as f32,
                (running[2] * inv_divisor) as f32,
                (running[3] * inv_divisor) as f32,
            ];
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "blur radii fit f64 exactly and outputs are f32 RGBA channels"
)]
fn box_pass_vertical(
    input: &[[f32; 4]],
    output: &mut [[f32; 4]],
    width: usize,
    height: usize,
    radius: usize,
) {
    let inv_divisor = 1.0 / (radius.saturating_mul(2).saturating_add(1) as f64);
    let last_y = height - 1;
    let init_weight = (radius + 1) as f64;

    let first_row = &input[..width];
    let mut running: Vec<[f64; 4]> = first_row
        .iter()
        .map(|p| {
            [
                f64::from(p[0]) * init_weight,
                f64::from(p[1]) * init_weight,
                f64::from(p[2]) * init_weight,
                f64::from(p[3]) * init_weight,
            ]
        })
        .collect();
    for offset in 1..=radius {
        let row_start = offset.min(last_y) * width;
        let src_row = &input[row_start..row_start + width];
        for (acc, pixel) in running.iter_mut().zip(src_row) {
            for c in 0..4 {
                acc[c] += f64::from(pixel[c]);
            }
        }
    }
    for (dst, acc) in output[..width].iter_mut().zip(&running) {
        *dst = [
            (acc[0] * inv_divisor) as f32,
            (acc[1] * inv_divisor) as f32,
            (acc[2] * inv_divisor) as f32,
            (acc[3] * inv_divisor) as f32,
        ];
    }

    for y in 1..height {
        let old_start = (y - 1).saturating_sub(radius) * width;
        let new_start = y.saturating_add(radius).min(last_y) * width;
        let old_row = &input[old_start..old_start + width];
        let new_row = &input[new_start..new_start + width];
        let out_row = &mut output[y * width..(y + 1) * width];
        for (((acc, old), new), dst) in running.iter_mut().zip(old_row).zip(new_row).zip(out_row) {
            for c in 0..4 {
                acc[c] += f64::from(new[c]) - f64::from(old[c]);
            }
            *dst = [
                (acc[0] * inv_divisor) as f32,
                (acc[1] * inv_divisor) as f32,
                (acc[2] * inv_divisor) as f32,
                (acc[3] * inv_divisor) as f32,
            ];
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "WGSL samples and mode selectors use f32 and bounded Raster dimensions"
)]
#[expect(
    clippy::suboptimal_flops,
    reason = "preserves the WGSL blend interpolation order"
)]
fn blend_with_image(
    params: [f32; 2],
    data: AuxData<'_>,
    aux_width: u32,
    aux_height: u32,
    image: &mut CpuImage<'_>,
) {
    let width = image.size.0;
    let height = image.pixels.len().checked_div(width).unwrap_or(0);
    if width == 0 || height == 0 {
        return;
    }
    let amount = params[0].clamp(0.0, 1.0);
    let mode = (params[1] + 0.5) as u32;
    for y in 0..height {
        let v = (image.top + y) as f32 + 0.5;
        let aux_y = ((v / image.size.1 as f32) * aux_height as f32)
            .floor()
            .clamp(0.0, aux_height.saturating_sub(1) as f32) as usize;
        for x in 0..width {
            let u = x as f32 + 0.5;
            let aux_x = ((u / width as f32) * aux_width as f32)
                .floor()
                .clamp(0.0, aux_width.saturating_sub(1) as f32) as usize;
            let index = aux_y * aux_width as usize + aux_x;
            let top = aux_pixel(data, index);
            let base = image.pixels[y * width + x];
            if base[3] <= 0.0 {
                continue;
            }
            let colour = [base[0] / base[3], base[1] / base[3], base[2] / base[3]];
            let blended = blend_color(colour, [top[0], top[1], top[2]], mode);
            for channel in 0..3 {
                image.pixels[y * width + x][channel] =
                    (colour[channel] * (1.0 - amount) + blended[channel] * amount) * base[3];
            }
            image.pixels[y * width + x][3] = base[3];
        }
    }
}

pub fn aux_pixel(data: AuxData<'_>, index: usize) -> [f32; 4] {
    match data.format {
        AuxFormat::Rgba8 => {
            let start = index * 4;
            std::array::from_fn(|channel| f32::from(data.bytes[start + channel]) / 255.0)
        }
        AuxFormat::Rgba16Float => {
            let start = index * 8;
            std::array::from_fn(|channel| {
                let byte = start + channel * 2;
                half::f16::from_bits(u16::from_le_bytes([data.bytes[byte], data.bytes[byte + 1]]))
                    .to_f32()
            })
        }
        AuxFormat::Rgba32Float => {
            let start = index * 16;
            std::array::from_fn(|channel| {
                let byte = start + channel * 4;
                f32::from_le_bytes([
                    data.bytes[byte],
                    data.bytes[byte + 1],
                    data.bytes[byte + 2],
                    data.bytes[byte + 3],
                ])
            })
        }
        other => unreachable!("unsupported AuxFormat variant: {other:?}"),
    }
}

#[expect(clippy::suboptimal_flops, reason = "preserves the WGSL blend formulas")]
fn blend_color(base: [f32; 3], top: [f32; 3], mode: u32) -> [f32; 3] {
    match mode {
        1 => std::array::from_fn(|i| base[i] * top[i]),
        2 => std::array::from_fn(|i| 1.0 - (1.0 - base[i]) * (1.0 - top[i])),
        3 => blend_overlay(base, top),
        4 => std::array::from_fn(|i| base[i].min(top[i])),
        5 => std::array::from_fn(|i| base[i].max(top[i])),
        6 => blend_soft_light(base, top),
        7 => blend_overlay(top, base),
        8 => std::array::from_fn(|i| (base[i] - top[i]).abs()),
        9 => std::array::from_fn(|i| base[i] + top[i] - 2.0 * base[i] * top[i]),
        10 => std::array::from_fn(|i| base[i] / (1.0 - top[i]).max(0.0001)),
        11 => std::array::from_fn(|i| 1.0 - (1.0 - base[i]) / top[i].max(0.0001)),
        12 => blend_hsl(base, top, true, false, false),
        13 => blend_hsl(base, top, false, true, false),
        14 => blend_hsl(base, top, true, true, false),
        15 => blend_hsl(base, top, false, false, true),
        _ => top,
    }
}

#[expect(
    clippy::suboptimal_flops,
    reason = "preserves the WGSL overlay formula"
)]
fn blend_overlay(base: [f32; 3], top: [f32; 3]) -> [f32; 3] {
    std::array::from_fn(|i| {
        if base[i] < 0.5 {
            2.0 * base[i] * top[i]
        } else {
            1.0 - 2.0 * (1.0 - base[i]) * (1.0 - top[i])
        }
    })
}

#[expect(
    clippy::suboptimal_flops,
    reason = "preserves the WGSL soft-light formula"
)]
fn blend_soft_light(base: [f32; 3], top: [f32; 3]) -> [f32; 3] {
    std::array::from_fn(|i| {
        if top[i] < 0.5 {
            base[i] - (1.0 - 2.0 * top[i]) * base[i] * (1.0 - base[i])
        } else {
            base[i] + (2.0 * top[i] - 1.0) * (base[i].max(0.0).sqrt() - base[i])
        }
    })
}

fn blend_hsl(
    base: [f32; 3],
    top: [f32; 3],
    hue_from_top: bool,
    saturation_from_top: bool,
    lightness_from_top: bool,
) -> [f32; 3] {
    let base_hsl = rgb_to_hsl(base);
    let top_hsl = rgb_to_hsl(top);
    hsl_to_rgb([
        if hue_from_top {
            top_hsl[0]
        } else {
            base_hsl[0]
        },
        if saturation_from_top {
            top_hsl[1]
        } else {
            base_hsl[1]
        },
        if lightness_from_top {
            top_hsl[2]
        } else {
            base_hsl[2]
        },
    ])
}

#[expect(
    clippy::float_cmp,
    reason = "the branch matches the WGSL HSL implementation exactly"
)]
fn rgb_to_hsl(rgb: [f32; 3]) -> [f32; 3] {
    let max = rgb[0].max(rgb[1]).max(rgb[2]);
    let min = rgb[0].min(rgb[1]).min(rgb[2]);
    let lightness = f32::midpoint(max, min);
    if max == min {
        return [0.0, 0.0, lightness];
    }
    let delta = max - min;
    let saturation = if lightness > 0.5 {
        delta / (2.0 - max - min)
    } else {
        delta / (max + min)
    };
    let hue = if max == rgb[0] {
        (rgb[1] - rgb[2]) / delta + if rgb[1] < rgb[2] { 6.0 } else { 0.0 }
    } else if max == rgb[1] {
        (rgb[2] - rgb[0]) / delta + 2.0
    } else {
        (rgb[0] - rgb[1]) / delta + 4.0
    } / 6.0;
    [hue, saturation, lightness]
}

#[expect(
    clippy::suboptimal_flops,
    reason = "preserves the WGSL hue conversion order"
)]
fn hue_to_rgb(p: f32, q: f32, mut t: f32) -> f32 {
    if t < 0.0 {
        t += 1.0;
    }
    if t > 1.0 {
        t -= 1.0;
    }
    if t < 1.0 / 6.0 {
        p + (q - p) * 6.0 * t
    } else if t < 0.5 {
        q
    } else if t < 2.0 / 3.0 {
        p + (q - p) * (2.0 / 3.0 - t) * 6.0
    } else {
        p
    }
}

#[expect(
    clippy::suboptimal_flops,
    reason = "preserves the WGSL HSL conversion order"
)]
fn hsl_to_rgb(hsl: [f32; 3]) -> [f32; 3] {
    if hsl[1] == 0.0 {
        return [hsl[2]; 3];
    }
    let q = if hsl[2] < 0.5 {
        hsl[2] * (1.0 + hsl[1])
    } else {
        hsl[2] + hsl[1] - hsl[2] * hsl[1]
    };
    let p = 2.0 * hsl[2] - q;
    [
        hue_to_rgb(p, q, hsl[0] + 1.0 / 3.0),
        hue_to_rgb(p, q, hsl[0]),
        hue_to_rgb(p, q, hsl[0] - 1.0 / 3.0),
    ]
}

#[cfg(test)]
mod tests {
    use super::{
        GAUSSIAN_RADIUS_PER_SIGMA, gaussian_blur, gaussian_weights, hsl_to_rgb, overscroll_stretch,
        rgb_to_hsl,
    };
    use crate::FilterImage;
    use crate::filters::{BlendMode, BlendWithImage};
    use filtrate_core::{CpuFilter, CpuImage, Filter, WorkingSpace};

    #[expect(
        clippy::suboptimal_flops,
        reason = "the reference follows the Abramowitz and Stegun 7.1.26 evaluation order"
    )]
    fn erf_reference(x: f64) -> f64 {
        let sign = x.signum();
        let a = x.abs();
        let t = 1.0 / (1.0 + 0.327_591_1 * a);
        let y = 1.0
            - (((((1.061_405_429 * t - 1.453_152_027) * t + 1.421_413_741) * t - 0.284_496_736)
                * t
                + 0.254_829_592)
                * t
                * (-a * a).exp());
        sign * y
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        clippy::suboptimal_flops,
        reason = "fixed positive test sigmas keep reference radii and offsets bounded"
    )]
    #[test]
    fn gaussian_weights_match_integrated_kernel() {
        for sigma in [0.3_f32, 0.6, 1.7, 4.0, 12.0] {
            let radius = (sigma * GAUSSIAN_RADIUS_PER_SIGMA).ceil() as usize;
            let (weights, total) = gaussian_weights(sigma, radius);
            let k = 1.0 / (f64::from(sigma) * std::f64::consts::SQRT_2);
            let mut edge = erf_reference(0.5 * k);
            let mut reference = vec![edge];
            for offset in 1..=radius {
                let next_edge = erf_reference((offset as f64 + 0.5) * k);
                reference.push(0.5 * (next_edge - edge));
                edge = next_edge;
            }

            for (offset, (actual, expected)) in weights.iter().zip(reference).enumerate() {
                assert!(
                    (f64::from(*actual) - expected).abs() <= 2.0e-6,
                    "sigma {sigma}, offset {offset}: expected {expected}, got {actual}"
                );
            }

            let normalized_sum = (weights[0] + 2.0 * weights.iter().skip(1).sum::<f32>()) / total;
            assert!(
                (normalized_sum - 1.0).abs() <= 1.0e-6,
                "sigma {sigma}: normalized sum is {normalized_sum}"
            );
        }
    }

    #[test]
    fn gaussian_blur_at_minimum_sigma_is_identity() {
        let expected = [
            [0.25, 0.5, 0.75, 1.0],
            [2.0, 1.0, 0.5, 1.0],
            [0.0, 0.25, 0.125, 0.5],
            [4.0, 3.0, 2.0, 1.0],
        ];
        let mut pixels = expected;
        gaussian_blur(
            0.001,
            &mut CpuImage {
                pixels: &mut pixels,
                top: 0,
                size: (2, 2),
            },
        );
        assert_eq!(pixels, expected);
    }

    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "is not invertible"))]
    fn overscroll_stretch_leaves_the_image_unchanged_for_a_singular_frame() {
        let expected = [[0.25, 0.5, 0.75, 1.0], [2.0, 1.0, 0.5, 1.0]];
        let mut pixels = expected;
        overscroll_stretch(
            [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.0, 1.0, 1.0, 1.0],
            &mut CpuImage {
                pixels: &mut pixels,
                top: 0,
                size: (2, 1),
            },
        );
        assert_eq!(pixels, expected);
    }

    fn apply_blend(mode: BlendMode, pixels: &mut [[f32; 4]]) {
        let filter = BlendWithImage {
            image: FilterImage::from_rgba8(1, 1, vec![240, 36, 48, 255]),
            amount: 1.0_f32,
            mode,
        };
        let params = filter.params();
        let size = (pixels.len(), 1);
        filter
            .apply_cpu_image(
                &params,
                &WorkingSpace::LINEAR_DISPLAY_P3,
                &mut CpuImage {
                    pixels,
                    top: 0,
                    size,
                },
            )
            .expect("CPU image blend should succeed");
    }

    #[test]
    fn hsl_saturation_uses_the_lightness_branch_and_round_trips() {
        let light = [0.9, 0.6, 0.5];
        let light_hsl = rgb_to_hsl(light);
        assert!(
            (light_hsl[1] - 0.4 / 0.6).abs() < 1.0e-6,
            "unexpected light saturation: {}",
            light_hsl[1]
        );

        let dark_hsl = rgb_to_hsl([0.4, 0.2, 0.1]);
        assert!(
            (dark_hsl[1] - 0.3 / 0.5).abs() < 1.0e-6,
            "unexpected dark saturation: {}",
            dark_hsl[1]
        );

        let round_trip = hsl_to_rgb(light_hsl);
        for channel in 0..3 {
            assert!(
                (round_trip[channel] - light[channel]).abs() < 1.0e-6,
                "channel {channel}: expected {}, got {}",
                light[channel],
                round_trip[channel]
            );
        }
    }

    #[test]
    fn image_blend_uses_unpremultiplied_colour_for_all_modes() {
        let modes = [
            BlendMode::Normal,
            BlendMode::Multiply,
            BlendMode::Screen,
            BlendMode::Overlay,
            BlendMode::Darken,
            BlendMode::Lighten,
            BlendMode::SoftLight,
            BlendMode::HardLight,
            BlendMode::Difference,
            BlendMode::Exclusion,
            BlendMode::ColorDodge,
            BlendMode::ColorBurn,
            BlendMode::Hue,
            BlendMode::Saturation,
            BlendMode::Color,
            BlendMode::Luminosity,
        ];
        let colour = [0.6_f32, 0.1, 0.1];
        let top = [240.0_f32 / 255.0, 36.0 / 255.0, 48.0 / 255.0];
        let low_alpha = 1.0e-8_f32;
        let mid_alpha = 0.3_f32;

        for mode in modes {
            let mut pixels = [
                [0.0; 4],
                [
                    colour[0] * low_alpha,
                    colour[1] * low_alpha,
                    colour[2] * low_alpha,
                    low_alpha,
                ],
                [
                    colour[0] * mid_alpha,
                    colour[1] * mid_alpha,
                    colour[2] * mid_alpha,
                    mid_alpha,
                ],
                [colour[0], colour[1], colour[2], 1.0],
            ];
            apply_blend(mode, &mut pixels);

            assert_eq!(pixels[0].map(f32::to_bits), [0; 4], "{mode:?}");
            for (index, alpha) in [(1, low_alpha), (2, mid_alpha)] {
                for (channel, full) in pixels[3][..3].iter().enumerate() {
                    let expected = *full * alpha;
                    let tolerance = expected.abs().mul_add(1.0e-5, 1.0e-12);
                    assert!(
                        (pixels[index][channel] - expected).abs() <= tolerance,
                        "{mode:?}, alpha {alpha}, channel {channel}: expected {expected}, got {}",
                        pixels[index][channel]
                    );
                }
                assert_eq!(pixels[index][3].to_bits(), alpha.to_bits(), "{mode:?}");
            }

            if mode == BlendMode::Multiply {
                for (channel, base) in colour.iter().enumerate() {
                    let expected = base * top[channel];
                    assert!(
                        (pixels[3][channel] - expected).abs() <= 1.0e-6,
                        "Multiply, channel {channel}: expected {expected}, got {}",
                        pixels[3][channel]
                    );
                }
            }
        }
    }
}
