//! Golden snapshot baseline storage, comparison, and env-gated regeneration.
//!
//! Baselines are PNG files checked against candidate [`Snapshot`] captures
//! using either exact RGBA8 comparison (always available) or NVIDIA LDR-FLIP
//! perceptual diffing (when the `flip` feature is enabled). Setting
//! `WATERUI_UPDATE_GOLDENS=1` records or updates baselines in place instead of
//! failing, while comparison failures emit `<stage>.actual.png` and
//! `<stage>.diff.png` artifacts beneath the diff directory (defaulting to
//! `WATERUI_TEST_ARTIFACTS_DIR/golden-diffs`) without modifying the baseline.

use std::path::{Path, PathBuf};

use crate::artifacts::artifact_root;
use crate::error::VisualDiffError;
#[cfg(feature = "flip")]
use crate::flip::{ColorGamut, FlipConfig, FlipMetrics, FlipThresholds};
use crate::snapshot::{ExactDiff, Snapshot};

/// Environment variable enabling golden baseline recording/updating.
///
/// Recognized truthy values are `1`, `true`, `yes`, and `all` (case-insensitive);
/// recognized falsy values are `0`, `false`, `no`, or empty/unset. Any other
/// value fails with [`VisualDiffError::InvalidUpdateFlag`].
pub const UPDATE_GOLDENS_ENV: &str = "WATERUI_UPDATE_GOLDENS";

/// Strategy and pass/fail limits used to compare a candidate [`Snapshot`]
/// against a stored golden baseline.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum GoldenThreshold {
    /// Pixel-exact RGBA8 comparison with an optional per-channel tolerance and
    /// allowed fraction of differing pixels (`0.0..=1.0`).
    Exact {
        /// Maximum per-channel absolute delta tolerated without marking a pixel
        /// as differing (`0` requires byte equality).
        max_channel_delta: u8,
        /// Maximum fraction of pixels allowed to exceed `max_channel_delta`
        /// (`0.0` allows zero differing pixels).
        max_differing_fraction: f64,
    },
    /// Perceptual image comparison backed by NVIDIA LDR-FLIP.
    #[cfg(feature = "flip")]
    Perceptual {
        /// FLIP evaluation parameters (viewing distance, block size, gamut).
        config: FlipConfig,
        /// Metric ceilings that pass/fail the comparison.
        thresholds: FlipThresholds,
    },
}

impl GoldenThreshold {
    /// Zero-tolerance byte-exact RGBA8 pixel comparison.
    #[must_use]
    pub const fn exact() -> Self {
        Self::Exact {
            max_channel_delta: 0,
            max_differing_fraction: 0.0,
        }
    }

    /// Exact comparison tolerating up to `max_channel_delta` per channel and at
    /// most `max_differing_fraction` (`0.0..=1.0`) differing pixels.
    #[must_use]
    pub const fn tolerant(max_channel_delta: u8, max_differing_fraction: f64) -> Self {
        Self::Exact {
            max_channel_delta,
            max_differing_fraction,
        }
    }

    /// Strict NVIDIA LDR-FLIP comparison (`FlipConfig::default()` +
    /// [`FlipThresholds::strict`]).
    #[cfg(feature = "flip")]
    #[must_use]
    pub fn perceptual() -> Self {
        Self::Perceptual {
            config: FlipConfig::default(),
            thresholds: FlipThresholds::strict(),
        }
    }

    /// Strict NVIDIA LDR-FLIP comparison configured for Display P3 captures
    /// produced by [`Snapshot::save_png`].
    #[cfg(feature = "flip")]
    #[must_use]
    pub fn perceptual_display_p3() -> Self {
        Self::Perceptual {
            config: FlipConfig {
                gamut: ColorGamut::DisplayP3,
                ..FlipConfig::default()
            },
            thresholds: FlipThresholds::strict(),
        }
    }

    /// Perceptual NVIDIA LDR-FLIP comparison with custom [`FlipConfig`] and
    /// [`FlipThresholds`].
    #[cfg(feature = "flip")]
    #[must_use]
    pub const fn perceptual_with(config: FlipConfig, thresholds: FlipThresholds) -> Self {
        Self::Perceptual { config, thresholds }
    }
}

impl Default for GoldenThreshold {
    fn default() -> Self {
        Self::exact()
    }
}

/// Result of comparing (or regenerating) a candidate [`Snapshot`] against a
/// golden baseline PNG.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct GoldenReport {
    /// Path to the golden baseline PNG on disk.
    pub baseline_path: PathBuf,
    /// Whether the baseline PNG was recorded or updated rather than checked.
    pub updated_baseline: bool,
    /// Path to the saved candidate PNG (written on comparison failure).
    pub actual_path: Option<PathBuf>,
    /// Path to the saved diff or FLIP heatmap PNG (written on failure when
    /// dimensions matched).
    pub diff_path: Option<PathBuf>,
    /// Exact pixel diff metrics when evaluated under [`GoldenThreshold::Exact`].
    pub exact: Option<ExactDiff>,
    /// Perceptual FLIP metrics when evaluated under [`GoldenThreshold::Perceptual`].
    #[cfg(feature = "flip")]
    pub flip: Option<FlipMetrics>,
    /// Human-readable threshold failure descriptions (empty on match or update).
    pub failures: Vec<String>,
}

impl GoldenReport {
    /// Returns `true` when the baseline matched within thresholds or was
    /// regenerated.
    #[must_use]
    pub const fn is_match(&self) -> bool {
        self.failures.is_empty()
    }
}

/// Canonical golden baseline store organized as `<root>/<case>/<stage>.png`.
#[derive(Debug, Clone)]
pub struct GoldenStore {
    baseline_root: PathBuf,
    diff_root: Option<PathBuf>,
    threshold: GoldenThreshold,
    update: Option<bool>,
}

impl GoldenStore {
    /// Creates a store reading and recording baselines beneath `baseline_root`.
    #[must_use]
    pub fn new(baseline_root: impl Into<PathBuf>) -> Self {
        Self {
            baseline_root: baseline_root.into(),
            diff_root: None,
            threshold: GoldenThreshold::default(),
            update: None,
        }
    }

    /// Directs failure artifacts (`actual` and `diff` PNGs) under `diff_root`
    /// instead of `WATERUI_TEST_ARTIFACTS_DIR/golden-diffs`.
    #[must_use]
    pub fn with_diff_root(mut self, diff_root: impl Into<PathBuf>) -> Self {
        self.diff_root = Some(diff_root.into());
        self
    }

    /// Sets the comparison threshold used by [`Self::check`] and
    /// [`Self::assert_match`].
    #[must_use]
    pub const fn with_threshold(mut self, threshold: GoldenThreshold) -> Self {
        self.threshold = threshold;
        self
    }

    /// Overrides `WATERUI_UPDATE_GOLDENS` for this store (`Some(true)` always
    /// records, `Some(false)` never updates regardless of environment).
    #[must_use]
    pub const fn with_update(mut self, update: bool) -> Self {
        self.update = Some(update);
        self
    }

    /// Root directory holding golden baseline PNGs.
    #[must_use]
    pub fn baseline_root(&self) -> &Path {
        &self.baseline_root
    }

    /// Canonical golden PNG path for `(case, stage)`.
    #[must_use]
    pub fn baseline_path(&self, case: impl AsRef<str>, stage: impl AsRef<str>) -> PathBuf {
        self.baseline_root
            .join(case.as_ref())
            .join(format!("{}.png", stage.as_ref()))
    }

    /// Directory receiving failure artifacts for `case`.
    #[must_use]
    pub fn diff_dir(&self, case: impl AsRef<str>) -> PathBuf {
        self.diff_root
            .clone()
            .unwrap_or_else(default_golden_diff_dir)
            .join(case.as_ref())
    }

    /// Compares `candidate` against the golden baseline for `(case, stage)`.
    ///
    /// # Errors
    ///
    /// Returns [`VisualDiffError`] if `WATERUI_UPDATE_GOLDENS` is invalid, the
    /// baseline is missing (in check mode), PNG decoding/encoding fails, or
    /// failure artifact writing fails.
    pub fn check(
        &self,
        case: impl AsRef<str>,
        stage: impl AsRef<str>,
        candidate: &Snapshot,
    ) -> Result<GoldenReport, VisualDiffError> {
        let baseline_path = self.baseline_path(case.as_ref(), stage.as_ref());
        let diff_dir = self.diff_dir(case.as_ref());
        compare_golden_baseline(
            &baseline_path,
            &diff_dir,
            candidate,
            self.threshold,
            self.update,
        )
    }

    /// Asserts that `candidate` matches the golden baseline for `(case, stage)`
    /// (or updates it when regeneration is enabled), panicking with failure
    /// metrics and artifact paths on mismatch.
    ///
    /// # Panics
    ///
    /// Panics when comparison errors or any configured threshold fails.
    #[track_caller]
    pub fn assert_match(
        &self,
        case: impl AsRef<str>,
        stage: impl AsRef<str>,
        candidate: &Snapshot,
    ) -> GoldenReport {
        let baseline_path = self.baseline_path(case.as_ref(), stage.as_ref());
        let diff_dir = self.diff_dir(case.as_ref());
        assert_golden_baseline(
            &baseline_path,
            &diff_dir,
            candidate,
            self.threshold,
            self.update,
        )
    }
}

pub(crate) fn default_golden_diff_dir() -> PathBuf {
    artifact_root().join("golden-diffs")
}

pub(crate) fn compare_golden_baseline(
    baseline_path: &Path,
    diff_dir: &Path,
    candidate: &Snapshot,
    threshold: GoldenThreshold,
    update_override: Option<bool>,
) -> Result<GoldenReport, VisualDiffError> {
    validate_threshold(threshold)?;

    let should_update = match update_override {
        Some(flag) => flag,
        None => read_update_env()?,
    };

    if should_update {
        save_snapshot_png(candidate, baseline_path)?;
        return Ok(GoldenReport {
            baseline_path: baseline_path.to_path_buf(),
            updated_baseline: true,
            actual_path: None,
            diff_path: None,
            exact: None,
            #[cfg(feature = "flip")]
            flip: None,
            failures: Vec::new(),
        });
    }

    if !baseline_path
        .try_exists()
        .map_err(|source| VisualDiffError::Io {
            path: baseline_path.to_path_buf(),
            source,
        })?
    {
        return Err(VisualDiffError::MissingBaseline {
            path: baseline_path.to_path_buf(),
            update_env: UPDATE_GOLDENS_ENV,
        });
    }

    let baseline = Snapshot::load_png(baseline_path)?;
    evaluate_against_baseline(baseline_path, diff_dir, &baseline, candidate, threshold)
}

#[track_caller]
pub(crate) fn assert_golden_baseline(
    baseline_path: &Path,
    diff_dir: &Path,
    candidate: &Snapshot,
    threshold: GoldenThreshold,
    update_override: Option<bool>,
) -> GoldenReport {
    let report = compare_golden_baseline(
        baseline_path,
        diff_dir,
        candidate,
        threshold,
        update_override,
    )
    .unwrap_or_else(|error| panic!("golden snapshot check failed: {error}"));
    if !report.is_match() {
        let actual_note = report.actual_path.as_ref().map_or_else(
            || String::from("<not written>"),
            |path| path.display().to_string(),
        );
        let diff_note = report.diff_path.as_ref().map_or_else(
            || String::from("<not written>"),
            |path| path.display().to_string(),
        );
        panic!(
            "golden snapshot mismatch for `{}`:\n  failures: {}\n  actual: {actual_note}\n  diff: {diff_note}\n  hint: set {UPDATE_GOLDENS_ENV}=1 to regenerate baselines if the change is intended",
            report.baseline_path.display(),
            report.failures.join("; ")
        );
    }
    report
}

fn evaluate_against_baseline(
    baseline_path: &Path,
    diff_dir: &Path,
    baseline: &Snapshot,
    candidate: &Snapshot,
    threshold: GoldenThreshold,
) -> Result<GoldenReport, VisualDiffError> {
    let mut exact_metrics = None;
    #[cfg(feature = "flip")]
    let mut flip_metrics = None;
    let mut failures = Vec::new();
    let mut diff_snapshot = None;

    match threshold {
        GoldenThreshold::Exact {
            max_channel_delta,
            max_differing_fraction,
        } => match baseline.compare_exact(candidate, max_channel_delta) {
            Ok(diff) => {
                if diff.differing_fraction > max_differing_fraction {
                    failures.push(format!(
                        "{} of {} pixels ({:.4}%) differed by more than {max_channel_delta} (observed max delta {}; allowed {:.4}%)",
                        diff.differing_pixels,
                        diff.total_pixels,
                        diff.differing_fraction * 100.0,
                        diff.max_channel_delta,
                        max_differing_fraction * 100.0
                    ));
                    diff_snapshot =
                        Some(baseline.pixel_diff_snapshot(candidate, max_channel_delta)?);
                }
                exact_metrics = Some(diff);
            }
            Err(VisualDiffError::DimensionMismatch {
                ref_width,
                ref_height,
                test_width,
                test_height,
            }) => {
                failures.push(format!(
                    "image dimensions differ: baseline is {ref_width}x{ref_height}, candidate is {test_width}x{test_height}"
                ));
            }
            Err(error) => return Err(error),
        },
        #[cfg(feature = "flip")]
        GoldenThreshold::Perceptual { config, thresholds } => {
            match baseline.compare_flip_with(candidate, config) {
                Ok(result) => {
                    let metrics = result.metrics();
                    failures = thresholds.evaluate(&metrics);
                    if !failures.is_empty() {
                        diff_snapshot = Some(result.magma_heatmap_snapshot());
                    }
                    flip_metrics = Some(metrics);
                }
                Err(VisualDiffError::DimensionMismatch {
                    ref_width,
                    ref_height,
                    test_width,
                    test_height,
                }) => {
                    failures.push(format!(
                        "image dimensions differ: baseline is {ref_width}x{ref_height}, candidate is {test_width}x{test_height}"
                    ));
                }
                Err(error) => return Err(error),
            }
        }
    }

    let (actual_path, diff_path) = if failures.is_empty() {
        (None, None)
    } else {
        write_failure_artifacts(baseline_path, diff_dir, candidate, diff_snapshot.as_ref())?
    };

    Ok(GoldenReport {
        baseline_path: baseline_path.to_path_buf(),
        updated_baseline: false,
        actual_path,
        diff_path,
        exact: exact_metrics,
        #[cfg(feature = "flip")]
        flip: flip_metrics,
        failures,
    })
}

fn write_failure_artifacts(
    baseline_path: &Path,
    diff_dir: &Path,
    candidate: &Snapshot,
    diff_snapshot: Option<&Snapshot>,
) -> Result<(Option<PathBuf>, Option<PathBuf>), VisualDiffError> {
    let stem = baseline_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("snapshot");
    let actual = diff_dir.join(format!("{stem}.actual.png"));
    save_snapshot_png(candidate, &actual)?;

    let diff = if let Some(diff_image) = diff_snapshot {
        let diff_file = diff_dir.join(format!("{stem}.diff.png"));
        save_snapshot_png(diff_image, &diff_file)?;
        Some(diff_file)
    } else {
        None
    };

    Ok((Some(actual), diff))
}

fn validate_threshold(threshold: GoldenThreshold) -> Result<(), VisualDiffError> {
    match threshold {
        GoldenThreshold::Exact {
            max_differing_fraction,
            ..
        } => {
            if !max_differing_fraction.is_finite() || !(0.0..=1.0).contains(&max_differing_fraction)
            {
                return Err(VisualDiffError::InvalidConfig(
                    "max_differing_fraction must be finite and within 0.0..=1.0",
                ));
            }
        }
        #[cfg(feature = "flip")]
        GoldenThreshold::Perceptual { config, .. } => {
            if !config.ppd.is_finite() || config.ppd <= 0.0 {
                return Err(VisualDiffError::InvalidConfig(
                    "FLIP ppd must be finite and positive",
                ));
            }
            if config.block_size == 0 {
                return Err(VisualDiffError::InvalidConfig(
                    "FLIP block_size must be greater than zero",
                ));
            }
        }
    }
    Ok(())
}

fn read_update_env() -> Result<bool, VisualDiffError> {
    let Some(raw) = std::env::var_os(UPDATE_GOLDENS_ENV) else {
        return Ok(false);
    };
    let text = raw
        .into_string()
        .map_err(|bad| VisualDiffError::InvalidUpdateFlag {
            env: UPDATE_GOLDENS_ENV,
            value: bad.to_string_lossy().into_owned(),
        })?;
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("no")
    {
        Ok(false)
    } else if trimmed.eq_ignore_ascii_case("1")
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("yes")
        || trimmed.eq_ignore_ascii_case("all")
    {
        Ok(true)
    } else {
        Err(VisualDiffError::InvalidUpdateFlag {
            env: UPDATE_GOLDENS_ENV,
            value: text,
        })
    }
}

fn save_snapshot_png(snapshot: &Snapshot, path: &Path) -> Result<(), VisualDiffError> {
    snapshot
        .save_png(path)
        .map_err(|source| VisualDiffError::Image {
            path: path.to_path_buf(),
            source,
        })
}
