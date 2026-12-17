use std::fs;
use std::io;
use std::path::Path;

use image::{ImageError, ImageResult};

use crate::error::VisualDiffError;
#[cfg(feature = "flip")]
use crate::flip::{FlipConfig, FlipResult, compare_flip_rgba8};
use crate::golden::{
    GoldenReport, GoldenThreshold, assert_golden_baseline, compare_golden_baseline,
    default_golden_diff_dir,
};
use crate::image::{
    BlankFrameAnalysis, RgbaImage, analyze_blank_rgba8, encode_png_display_p3_pq_rgba16,
    encode_png_display_p3_rgba8, validate_rgba8_len,
};

/// Pixel-by-pixel RGBA8 comparison summary between two [`Snapshot`]s.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct ExactDiff {
    /// Total pixels compared (`width * height`).
    pub total_pixels: usize,
    /// Number of pixels whose RGBA channels differed by more than
    /// `max_channel_delta`.
    pub differing_pixels: usize,
    /// Fraction of pixels exceeding `max_channel_delta` (`0.0..=1.0`).
    pub differing_fraction: f64,
    /// Maximum per-channel absolute difference observed across all pixels.
    pub max_channel_delta: u8,
}

/// RGBA8 frame captured from a headless hydrolysis render pass.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Snapshot {
    /// Frame width in pixels.
    width: u32,
    /// Frame height in pixels.
    height: u32,
    /// Pixel data in RGBA8 row-major order.
    rgba8: Vec<u8>,
}

impl Snapshot {
    /// Creates a Snapshot from its parts.
    #[must_use]
    pub const fn new(width: u32, height: u32, rgba8: Vec<u8>) -> Self {
        Self {
            width,
            height,
            rgba8,
        }
    }

    /// Frame width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Frame height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Pixel data in RGBA8 row-major order.
    #[must_use]
    pub const fn rgba8(&self) -> &[u8] {
        self.rgba8.as_slice()
    }

    /// Pixel data in RGBA8 row-major order, for editing in place.
    pub const fn rgba8_mut(&mut self) -> &mut [u8] {
        self.rgba8.as_mut_slice()
    }

    /// Consumes the snapshot and returns `(width, height, rgba8)`.
    #[must_use]
    pub fn into_parts(self) -> (u32, u32, Vec<u8>) {
        (self.width, self.height, self.rgba8)
    }
}

impl Snapshot {
    /// Loads a PNG file into a [`Snapshot`] using pure-Rust decoding.
    ///
    /// # Errors
    ///
    /// Returns [`VisualDiffError::Io`] or [`VisualDiffError::Image`] if the
    /// file cannot be read or decoded as a PNG image.
    pub fn load_png(path: impl AsRef<Path>) -> Result<Self, VisualDiffError> {
        RgbaImage::load_png(path).map(Self::from)
    }

    /// Saves the snapshot to a PNG file tagged with the Display P3 `cICP`
    /// chunk (`(12, 13, 0, 1)`).
    ///
    /// # Errors
    ///
    /// Returns image I/O or encoding errors from the underlying PNG writer.
    ///
    /// # Panics
    ///
    /// Panics if the stored RGBA buffer length does not match the snapshot dimensions.
    pub fn save_png(&self, path: impl AsRef<Path>) -> ImageResult<()> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(ImageError::IoError)?;
        }
        assert_eq!(
            self.rgba8.len(),
            self.width as usize * self.height as usize * 4,
            "Snapshot::save_png: rgba buffer shape must match dimensions"
        );
        let encoded =
            encode_png_display_p3_rgba8(self.width, self.height, &self.rgba8).map_err(|error| {
                ImageError::IoError(io::Error::other(format!(
                    "failed to encode Display P3 PNG: {error}"
                )))
            })?;
        fs::write(path, encoded).map_err(ImageError::IoError)
    }

    /// Analyzes the snapshot to detect blank (empty, fully transparent, or
    /// uniform single-color) captures.
    #[must_use]
    pub fn analyze_blank(&self) -> BlankFrameAnalysis {
        analyze_blank_rgba8(self.width, self.height, &self.rgba8)
    }

    /// Compares this reference snapshot against `candidate` using NVIDIA
    /// LDR-FLIP with [`FlipConfig::default`].
    ///
    /// # Errors
    ///
    /// Returns [`VisualDiffError::InvalidImageBuffer`] if either snapshot's
    /// buffer length does not match its dimensions,
    /// [`VisualDiffError::DimensionMismatch`] when the snapshots differ in
    /// size, or [`VisualDiffError::EmptyImage`] when either dimension is zero.
    #[cfg(feature = "flip")]
    pub fn compare_flip(&self, candidate: &Self) -> Result<FlipResult, VisualDiffError> {
        self.compare_flip_with(candidate, FlipConfig::default())
    }

    /// Compares this reference snapshot against `candidate` using NVIDIA
    /// LDR-FLIP with an explicit [`FlipConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`VisualDiffError::InvalidConfig`] for invalid parameters,
    /// [`VisualDiffError::InvalidImageBuffer`] if either snapshot's buffer
    /// length does not match its dimensions,
    /// [`VisualDiffError::DimensionMismatch`] when the snapshots differ in
    /// size, or [`VisualDiffError::EmptyImage`] when either dimension is zero.
    #[cfg(feature = "flip")]
    pub fn compare_flip_with(
        &self,
        candidate: &Self,
        config: FlipConfig,
    ) -> Result<FlipResult, VisualDiffError> {
        compare_flip_rgba8(
            self.width,
            self.height,
            &self.rgba8,
            candidate.width,
            candidate.height,
            &candidate.rgba8,
            config,
        )
    }

    /// Compares this reference snapshot against `candidate` pixel-by-pixel,
    /// counting pixels where any RGBA channel differs by more than
    /// `max_channel_delta`.
    ///
    /// # Errors
    ///
    /// Returns [`VisualDiffError::InvalidImageBuffer`] if either buffer length
    /// does not match `width * height * 4`,
    /// [`VisualDiffError::DimensionMismatch`] if dimensions differ, or
    /// [`VisualDiffError::EmptyImage`] if either dimension is zero.
    pub fn compare_exact(
        &self,
        candidate: &Self,
        max_channel_delta: u8,
    ) -> Result<ExactDiff, VisualDiffError> {
        self.validate_comparison_pair(candidate)?;
        let total_pixels = (self.width as usize) * (self.height as usize);
        let mut differing_pixels = 0usize;
        let mut observed_max_delta = 0u8;

        for (lhs, rhs) in self
            .rgba8
            .as_chunks::<4>()
            .0
            .iter()
            .zip(candidate.rgba8.as_chunks::<4>().0.iter())
        {
            let pixel_delta = lhs[0]
                .abs_diff(rhs[0])
                .max(lhs[1].abs_diff(rhs[1]))
                .max(lhs[2].abs_diff(rhs[2]))
                .max(lhs[3].abs_diff(rhs[3]));
            observed_max_delta = observed_max_delta.max(pixel_delta);
            if pixel_delta > max_channel_delta {
                differing_pixels += 1;
            }
        }

        #[expect(
            clippy::cast_precision_loss,
            reason = "pixel counts fit well below f64 exact-integer limits for snapshot viewports"
        )]
        let differing_fraction = differing_pixels as f64 / total_pixels as f64;

        Ok(ExactDiff {
            total_pixels,
            differing_pixels,
            differing_fraction,
            max_channel_delta: observed_max_delta,
        })
    }

    /// Builds a visual pixel-diff [`Snapshot`] highlighting pixels that differ
    /// beyond `max_channel_delta` in high-contrast magenta over a dimmed
    /// grayscale rendering of `self`.
    ///
    /// # Errors
    ///
    /// Returns [`VisualDiffError::InvalidImageBuffer`],
    /// [`VisualDiffError::DimensionMismatch`], or
    /// [`VisualDiffError::EmptyImage`] on invalid or mismatched snapshots.
    pub fn pixel_diff_snapshot(
        &self,
        candidate: &Self,
        max_channel_delta: u8,
    ) -> Result<Self, VisualDiffError> {
        self.validate_comparison_pair(candidate)?;
        let mut diff_rgba = Vec::with_capacity(self.rgba8.len());
        for (lhs, rhs) in self
            .rgba8
            .as_chunks::<4>()
            .0
            .iter()
            .zip(candidate.rgba8.as_chunks::<4>().0.iter())
        {
            let pixel_delta = lhs[0]
                .abs_diff(rhs[0])
                .max(lhs[1].abs_diff(rhs[1]))
                .max(lhs[2].abs_diff(rhs[2]))
                .max(lhs[3].abs_diff(rhs[3]));
            if pixel_delta > max_channel_delta {
                diff_rgba.extend_from_slice(&[255, 0, 128, 255]);
            } else {
                let luma =
                    u8::try_from((u16::from(lhs[0]) + u16::from(lhs[1]) + u16::from(lhs[2])) / 9)
                        .unwrap_or(u8::MAX);
                diff_rgba.extend_from_slice(&[luma, luma, luma, 255]);
            }
        }
        Ok(Self::new(self.width, self.height, diff_rgba))
    }

    /// Compares this candidate snapshot against the golden baseline PNG at
    /// `baseline_path` under `threshold`, writing failure artifacts beneath
    /// `WATERUI_TEST_ARTIFACTS_DIR/golden-diffs`.
    ///
    /// Respects `WATERUI_UPDATE_GOLDENS=1` to record or update `baseline_path`.
    ///
    /// # Errors
    ///
    /// Returns [`VisualDiffError`] if `WATERUI_UPDATE_GOLDENS` is invalid, the
    /// baseline is missing (when not updating), PNG decoding/encoding fails, or
    /// diff artifact writing fails.
    pub fn compare_golden(
        &self,
        baseline_path: impl AsRef<Path>,
        threshold: GoldenThreshold,
    ) -> Result<GoldenReport, VisualDiffError> {
        let diff_dir = default_golden_diff_dir();
        self.compare_golden_in(baseline_path, diff_dir, threshold)
    }

    /// Compares this candidate snapshot against the golden baseline PNG at
    /// `baseline_path`, writing any failure artifacts (`actual` and `diff`
    /// PNGs) into `diff_dir`.
    ///
    /// # Errors
    ///
    /// Returns [`VisualDiffError`] on I/O, image decoding/encoding, missing
    /// baseline, or invalid configuration errors.
    pub fn compare_golden_in(
        &self,
        baseline_path: impl AsRef<Path>,
        diff_dir: impl AsRef<Path>,
        threshold: GoldenThreshold,
    ) -> Result<GoldenReport, VisualDiffError> {
        compare_golden_baseline(
            baseline_path.as_ref(),
            diff_dir.as_ref(),
            self,
            threshold,
            None,
        )
    }

    /// Asserts that this candidate snapshot matches the golden baseline PNG at
    /// `baseline_path` under `threshold` (or updates it when
    /// `WATERUI_UPDATE_GOLDENS=1`), panicking with the metric failures and
    /// written artifact paths on mismatch.
    ///
    /// # Panics
    ///
    /// Panics if comparison fails with an error or if any threshold is
    /// exceeded.
    #[track_caller]
    pub fn assert_golden(
        &self,
        baseline_path: impl AsRef<Path>,
        threshold: GoldenThreshold,
    ) -> GoldenReport {
        let diff_dir = default_golden_diff_dir();
        assert_golden_baseline(baseline_path.as_ref(), &diff_dir, self, threshold, None)
    }

    fn validate_comparison_pair(&self, candidate: &Self) -> Result<(), VisualDiffError> {
        validate_rgba8_len(self.width, self.height, self.rgba8.len())?;
        validate_rgba8_len(candidate.width, candidate.height, candidate.rgba8.len())?;
        if self.width == 0 || self.height == 0 {
            return Err(VisualDiffError::EmptyImage {
                width: self.width,
                height: self.height,
            });
        }
        if candidate.width == 0 || candidate.height == 0 {
            return Err(VisualDiffError::EmptyImage {
                width: candidate.width,
                height: candidate.height,
            });
        }
        if self.width != candidate.width || self.height != candidate.height {
            return Err(VisualDiffError::DimensionMismatch {
                ref_width: self.width,
                ref_height: self.height,
                test_width: candidate.width,
                test_height: candidate.height,
            });
        }
        Ok(())
    }
}

/// Extended linear Display P3 `f32` RGBA frame captured from an HDR offscreen
/// render pass (`Rgba16Float` / `OutputColor::LinearDisplayP3`).
///
/// RGB channels hold unclamped linear light in Display P3 primaries where `1.0`
/// corresponds to SDR reference white (`203` nits under ITU-R BT.2408) and
/// values above `1.0` preserve HDR / EDR highlights.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct HdrSnapshot {
    width: u32,
    height: u32,
    rgba_f32: Vec<f32>,
    headroom: f32,
}

impl HdrSnapshot {
    /// Creates an [`HdrSnapshot`] from row-major linear Display P3 `f32` RGBA
    /// pixels (`width * height * 4` floats).
    ///
    /// # Errors
    ///
    /// Returns [`VisualDiffError::InvalidImageBuffer`] when `rgba_f32.len()`
    /// does not equal `width * height * 4`.
    pub fn new(width: u32, height: u32, rgba_f32: Vec<f32>) -> Result<Self, VisualDiffError> {
        Self::with_headroom(width, height, rgba_f32, 10_000.0 / 203.0)
    }

    /// Creates an [`HdrSnapshot`] recording the capture target's display
    /// headroom ceiling (`>= 1.0`).
    ///
    /// # Errors
    ///
    /// Returns [`VisualDiffError::InvalidImageBuffer`] when `rgba_f32.len()`
    /// does not equal `width * height * 4`.
    pub fn with_headroom(
        width: u32,
        height: u32,
        rgba_f32: Vec<f32>,
        headroom: f32,
    ) -> Result<Self, VisualDiffError> {
        validate_rgba8_len(width, height, rgba_f32.len())?;
        Ok(Self {
            width,
            height,
            rgba_f32,
            headroom: if headroom.is_finite() && headroom > 1.0 {
                headroom
            } else {
                1.0
            },
        })
    }

    /// Frame width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Frame height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Row-major extended linear Display P3 `f32` RGBA channels
    /// (`width * height * 4` floats).
    #[must_use]
    pub const fn rgba_f32(&self) -> &[f32] {
        self.rgba_f32.as_slice()
    }

    /// Configured capture target headroom ceiling (`>= 1.0`).
    #[must_use]
    pub const fn headroom(&self) -> f32 {
        self.headroom
    }

    /// Consumes the snapshot and returns `(width, height, rgba_f32)`.
    #[must_use]
    pub fn into_parts(self) -> (u32, u32, Vec<f32>) {
        (self.width, self.height, self.rgba_f32)
    }

    /// Returns the `[R, G, B, A]` linear Display P3 pixel at `(x, y)`.
    ///
    /// # Panics
    ///
    /// Panics if `x >= width` or `y >= height`.
    #[must_use]
    pub fn pixel(&self, x: u32, y: u32) -> [f32; 4] {
        assert!(
            x < self.width && y < self.height,
            "pixel ({x}, {y}) out of bounds for {}x{}",
            self.width,
            self.height
        );
        let offset = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        [
            self.rgba_f32[offset],
            self.rgba_f32[offset + 1],
            self.rgba_f32[offset + 2],
            self.rgba_f32[offset + 3],
        ]
    }

    /// Maximum finite RGB channel value across the entire frame (`0.0` if
    /// empty).
    #[must_use]
    pub fn max_channel(&self) -> f32 {
        self.rgba_f32
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|px| [px[0], px[1], px[2]])
            .filter(|v| v.is_finite())
            .fold(0.0_f32, f32::max)
    }

    /// Peak EDR headroom observed in this frame relative to SDR white
    /// (`>= 1.0`).
    #[must_use]
    pub fn max_edr_headroom(&self) -> f32 {
        self.max_channel().max(1.0)
    }

    /// Encodes this HDR snapshot as a 16-bit big-endian RGBA PNG tagged with
    /// Display P3 SMPTE ST 2084 PQ `cICP` `(12, 16, 0, 1)` at ITU-R BT.2408
    /// `203`-nit reference white.
    ///
    /// # Errors
    ///
    /// Returns [`VisualDiffError::InvalidImageBuffer`] or
    /// [`VisualDiffError::EncodePng`] if PNG encoding fails.
    pub fn to_hdr_png(&self) -> Result<Vec<u8>, VisualDiffError> {
        encode_png_display_p3_pq_rgba16(self.width, self.height, &self.rgba_f32)
    }

    /// Writes this HDR snapshot to `path` as a 16-bit Display P3 PQ PNG
    /// (`cICP (12, 16, 0, 1)`), creating parent directories as needed.
    ///
    /// # Errors
    ///
    /// Returns [`VisualDiffError::Io`] or [`VisualDiffError::EncodePng`] if
    /// writing or PNG encoding fails.
    pub fn save_hdr_png(&self, path: impl AsRef<Path>) -> Result<(), VisualDiffError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|source| VisualDiffError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let encoded = self.to_hdr_png()?;
        fs::write(path, encoded).map_err(|source| VisualDiffError::Io {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Converts this extended linear Display P3 snapshot into an 8-bit SDR
    /// Display P3 [`Snapshot`] by clamping/tone-mapping highlights to SDR white
    /// and applying the sRGB transfer function (Display P3's OETF).
    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "sRGB OETF output is clamped to [0.0, 1.0] before scaling to 0..=255"
    )]
    pub fn to_sdr_snapshot(&self) -> Snapshot {
        let mut rgba8 = Vec::with_capacity(self.rgba_f32.len());
        for px in self.rgba_f32.as_chunks::<4>().0 {
            let max_rgb = px[0].max(px[1]).max(px[2]);
            let scale = if max_rgb > 1.0 { 1.0 / max_rgb } else { 1.0 };
            for ch in [px[0] * scale, px[1] * scale, px[2] * scale] {
                let encoded = linear_to_srgb(ch.clamp(0.0, 1.0));
                rgba8.push((encoded * 255.0).round() as u8);
            }
            let alpha = if px[3].is_finite() {
                px[3].clamp(0.0, 1.0)
            } else {
                0.0
            };
            rgba8.push((alpha * 255.0).round() as u8);
        }
        Snapshot::new(self.width, self.height, rgba8)
    }
}

/// IEC 61966-2-1 sRGB OETF (also used by Display P3).
fn linear_to_srgb(linear: f32) -> f32 {
    if linear <= 0.003_130_8 {
        linear * 12.92
    } else {
        1.055_f32.mul_add(linear.powf(1.0 / 2.4), -0.055)
    }
}
