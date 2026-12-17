//! Batch gallery rendering for `water preview --all --output-dir <dir>`.
//!
//! Builds a single preview binary per backend containing every discovered
//! `#[preview]` export, renders each preview in both light and dark appearance
//! to `<suite>/<case>/<appearance>.png`, optionally runs a `--reference`
//! backend for NVIDIA LDR-FLIP comparisons, computes catalog coverage from
//! `waterui_meta_catalog`, and writes `report.json` + `index.html` through
//! `waterui-testing`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use eyre::{Context as _, Result, bail};
use waterui_meta::PreviewMeta;
use waterui_meta::catalog::{CatalogEntry, ComponentKind};
use waterui_preview_protocol::run::{
    PreviewColorScheme, PreviewEdgeInsets, PreviewRunConfig, PreviewRunMode,
};
use waterui_testing::{
    BlankFrameAnalysis, CaseReport, CatalogCoverageEntry, CatalogCoverageReport,
    CatalogCoverageStatus, GalleryArtifactPaths, GalleryReport, RgbaImage, StageComparison,
    StageReport, SuiteReport, analyze_blank_frame, compare_flip, sanitize_artifact_segment,
    write_gallery_artifacts,
};

use crate::artifact_symbols::ArtifactSymbols;
use crate::platform::TargetPlatform;
use crate::preview::PREVIEW_SYMBOL_ENV;
use crate::preview::ios_sim::{IosSimPreviewLaunch, run_ios_sim_preview};
use crate::preview::run::{self, absolute_output_path, expect_nonempty_output, write_run_config};
use crate::toolchain::Host;

/// Default per-case execution timeout for batch gallery rendering.
pub const DEFAULT_BATCH_CASE_TIMEOUT: Duration = Duration::from_secs(60);

/// Merges `#[preview]` and `waterui_meta_catalog` metadata from the target
/// crate and any linked `waterui-catalog` dependency artifact.
///
/// # Errors
/// Returns an error if either artifact's preview or catalog records fail to decode.
pub(crate) fn merge_batch_symbols(
    app: &ArtifactSymbols,
    catalog_dep: &ArtifactSymbols,
) -> Result<(Vec<PreviewMeta>, Option<Vec<CatalogEntry>>)> {
    let mut seen = BTreeSet::new();
    let mut previews = Vec::new();
    for meta in app
        .preview_records()?
        .into_iter()
        .chain(catalog_dep.preview_records()?)
    {
        if seen.insert(meta.symbol().to_string()) {
            previews.push(meta);
        }
    }
    previews.sort_by(|left, right| left.symbol().cmp(right.symbol()));
    let catalog = match app.catalog_entries()? {
        Some(entries) => Some(entries),
        None => catalog_dep.catalog_entries()?,
    };
    Ok((previews, catalog))
}

const APPEARANCES: [(&str, PreviewColorScheme); 2] = [
    ("light", PreviewColorScheme::Light),
    ("dark", PreviewColorScheme::Dark),
];

/// Compiled single-binary batch runner for one backend.
#[derive(Debug)]
pub struct PreparedBatchPreview {
    crate_name: String,
    backend_label: String,
    platform: TargetPlatform,
    working_dir: Option<PathBuf>,
    binary_path: Option<PathBuf>,
    payload_path: Option<PathBuf>,
    previews: Vec<PreviewMeta>,
    catalog: Option<Vec<CatalogEntry>>,
}

#[derive(Debug, Clone, Copy)]
struct RenderCaseRequest<'a> {
    symbol: &'a str,
    width: f32,
    height: f32,
    scale: f32,
    color_scheme: PreviewColorScheme,
    locale: Option<&'a str>,
    safe_area: Option<PreviewEdgeInsets>,
    hdr: bool,
    content_deadline: Duration,
    case_timeout: Duration,
    output_path: &'a Path,
}

impl PreparedBatchPreview {
    /// Creates a batch runner backed by a built preview executable.
    #[must_use]
    pub const fn new(
        crate_name: String,
        backend_label: String,
        platform: TargetPlatform,
        working_dir: PathBuf,
        binary_path: PathBuf,
        previews: Vec<PreviewMeta>,
        catalog: Option<Vec<CatalogEntry>>,
    ) -> Self {
        Self {
            crate_name,
            backend_label,
            platform,
            working_dir: Some(working_dir),
            binary_path: Some(binary_path),
            payload_path: None,
            previews,
            catalog,
        }
    }

    /// Attaches a dynamically loaded preview payload library (used by Apple's
    /// split runner/payload preview workspace).
    #[must_use]
    pub fn with_payload_path(mut self, payload_path: PathBuf) -> Self {
        self.payload_path = Some(payload_path);
        self
    }

    /// Creates an empty batch runner when a crate defines zero `#[preview]`
    /// functions (still preserving any discovered catalog entries for
    /// `no_case` / `feature_disabled` coverage reporting).
    #[must_use]
    pub const fn empty(
        crate_name: String,
        backend_label: String,
        platform: TargetPlatform,
        catalog: Option<Vec<CatalogEntry>>,
    ) -> Self {
        Self {
            crate_name,
            backend_label,
            platform,
            working_dir: None,
            binary_path: None,
            payload_path: None,
            previews: Vec::new(),
            catalog,
        }
    }

    /// Name of the target crate being rendered.
    #[must_use]
    pub fn crate_name(&self) -> &str {
        &self.crate_name
    }

    /// Backend name shown in gallery labels and report titles.
    #[must_use]
    pub fn backend_label(&self) -> &str {
        &self.backend_label
    }

    /// Discovered preview records in deterministic order.
    #[must_use]
    pub fn previews(&self) -> &[PreviewMeta] {
        &self.previews
    }

    /// Decoded catalog entries if the crate emitted `waterui_meta_catalog`.
    #[must_use]
    pub fn catalog(&self) -> Option<&[CatalogEntry]> {
        self.catalog.as_deref()
    }

    async fn render_one(&self, host: &Host, request: RenderCaseRequest<'_>) -> Result<()> {
        let Some(working_dir) = self.working_dir.as_deref() else {
            bail!(
                "batch runner `{}` has no built preview binary",
                self.backend_label
            );
        };
        let Some(binary_path) = self.binary_path.as_deref() else {
            bail!(
                "batch runner `{}` has no built preview binary",
                self.backend_label
            );
        };
        if let Some(parent) = request.output_path.parent() {
            smol::fs::create_dir_all(parent)
                .await
                .wrap_err_with(|| format!("Failed to create {}", parent.display()))?;
        }
        let abs_output = absolute_output_path(host, request.output_path);
        let config = PreviewRunConfig::new(
            request.width,
            request.height,
            PreviewRunMode::Image {
                output: abs_output.clone(),
            },
            request.content_deadline,
        )
        .with_color_scheme(request.color_scheme)
        .with_optional_locale(request.locale.map(str::to_owned))
        .with_scale(request.scale)
        .with_optional_safe_area(request.safe_area)
        .with_hdr(request.hdr);
        let config_path = write_run_config(working_dir, &config).await?;
        let label = format!("{} preview", self.backend_label);
        if self.platform == TargetPlatform::IOSSimulator {
            let Some(payload_path) = self.payload_path.as_deref() else {
                bail!(
                    "batch runner `{}` for iOS Simulator has no staged preview payload",
                    self.backend_label
                );
            };
            run_ios_sim_preview(
                host,
                IosSimPreviewLaunch {
                    working_dir,
                    binary_path,
                    payload_path,
                    run_config_path: &config_path,
                    width: request.width,
                    height: request.height,
                    scale: request.scale,
                    fps: None,
                    preview_symbol: Some(request.symbol),
                },
            )
            .await?;
        } else {
            let mut extra_env: Vec<(&str, &OsStr)> =
                vec![(PREVIEW_SYMBOL_ENV, OsStr::new(request.symbol))];
            if let Some(payload_path) = self.payload_path.as_deref() {
                extra_env.push((run::PREVIEW_PAYLOAD_LIB_ENV, payload_path.as_os_str()));
            }
            run::run_preview_binary_with_options(
                host,
                working_dir,
                binary_path,
                &config_path,
                &label,
                &extra_env,
                Some(request.case_timeout),
            )
            .await?;
        }
        expect_nonempty_output(&abs_output, "preview PNG").await
    }
}

/// Optional FLIP error ceilings applied only when `--reference` is enabled.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ReferenceFlipLimits {
    /// Maximum allowed mean FLIP error (`0.0..=1.0`).
    pub flip_mean_max: Option<f64>,
    /// Maximum allowed 95th-percentile FLIP error (`0.0..=1.0`).
    pub flip_p95_max: Option<f64>,
}

/// Rendering options for [`render_gallery_batch`].
#[derive(Debug, Clone)]
pub struct BatchGalleryOptions<'a> {
    /// Output directory receiving `<suite>/<case>/<appearance>.png`,
    /// `report.json`, and `index.html`.
    pub output_dir: &'a Path,
    /// Fallback logical viewport width when neither `--frame` nor
    /// `#[preview(width = ..., height = ...)]` is specified.
    pub default_width: f32,
    /// Fallback logical viewport height when neither `--frame` nor
    /// `#[preview(width = ..., height = ...)]` is specified.
    pub default_height: f32,
    /// Whether `--frame` was explicitly provided (overrides per-preview frame).
    pub explicit_frame: bool,
    /// Display scale factor applied to every capture.
    pub scale: f32,
    /// Optional BCP 47 locale tag override.
    pub locale: Option<String>,
    /// Optional window safe-area inset override.
    pub safe_area: Option<PreviewEdgeInsets>,
    /// Whether to capture HDR output.
    pub hdr: bool,
    /// Deadline for views owing async content per case.
    pub content_deadline: Duration,
    /// Wall-clock timeout per rendered case before killing the child.
    pub case_timeout: Duration,
    /// Optional FLIP limits applied to `--reference` comparisons.
    pub flip_limits: ReferenceFlipLimits,
}

/// Outcome returned by [`render_gallery_batch`].
#[derive(Debug)]
pub struct BatchGalleryOutcome {
    /// Generated gallery report (already written to `report.json` and `index.html`).
    pub report: GalleryReport,
    /// Output paths written on disk.
    pub paths: GalleryArtifactPaths,
}

#[derive(Debug, Clone)]
struct PlannedCase {
    meta: PreviewMeta,
    suite: String,
    case: String,
    width: f32,
    height: f32,
}

#[derive(Debug, Default)]
struct ComponentOutcome {
    cases: BTreeSet<String>,
    failures: Vec<String>,
}

/// Renders every discovered preview in `primary` (and optionally `reference`)
/// in light and dark appearance, computes catalog coverage, and writes
/// `report.json` and `index.html` into `options.output_dir`.
///
/// # Errors
/// Returns an error if the output directory, PNGs, or gallery artifacts cannot
/// be written. Individual preview render failures are recorded in the report
/// rather than aborting the batch.
pub async fn render_gallery_batch(
    host: &Host,
    primary: &PreparedBatchPreview,
    reference: Option<&PreparedBatchPreview>,
    options: &BatchGalleryOptions<'_>,
) -> Result<BatchGalleryOutcome> {
    let output_dir = absolute_output_path(host, options.output_dir);
    smol::fs::create_dir_all(&output_dir)
        .await
        .wrap_err_with(|| format!("Failed to create {}", output_dir.display()))?;

    let planned = plan_cases(
        primary.previews(),
        primary.crate_name(),
        options.explicit_frame,
        options.default_width,
        options.default_height,
    );
    let reference_symbols: BTreeSet<&str> = reference.map_or_default(|ref_batch| {
        ref_batch
            .previews()
            .iter()
            .map(PreviewMeta::symbol)
            .collect()
    });

    let mut suites_by_name = BTreeMap::<String, Vec<CaseReport>>::new();
    let mut component_outcomes = BTreeMap::<String, ComponentOutcome>::new();

    for plan in &planned {
        let (case_report, case_failures) = render_planned_case(
            host,
            primary,
            reference,
            &reference_symbols,
            plan,
            &output_dir,
            options,
        )
        .await?;

        if let Some(component) = plan.meta.component() {
            let entry = component_outcomes.entry(component.to_string()).or_default();
            entry.cases.insert(plan.case.clone());
            for failure in &case_failures {
                entry.failures.push(format!("{}: {failure}", plan.case));
            }
        }

        suites_by_name
            .entry(plan.suite.clone())
            .or_default()
            .push(case_report);
    }

    let suites: Vec<SuiteReport> = suites_by_name
        .into_iter()
        .map(|(name, cases)| SuiteReport { name, cases })
        .collect();

    let title = reference.map_or_else(
        || {
            format!(
                "{} — {} Preview Gallery",
                primary.crate_name(),
                primary.backend_label()
            )
        },
        |ref_batch| {
            format!(
                "{} — {} vs {} Preview Gallery",
                primary.crate_name(),
                primary.backend_label(),
                ref_batch.backend_label()
            )
        },
    );

    let mut report = GalleryReport::new(title, suites);
    if let Some(catalog_entries) = primary.catalog() {
        let coverage = compute_catalog_coverage(catalog_entries, &component_outcomes);
        report = report.with_coverage(coverage);
    }

    let paths = write_gallery_artifacts(&output_dir, &report)
        .wrap_err_with(|| format!("Failed to write gallery report in {}", output_dir.display()))?;
    Ok(BatchGalleryOutcome { report, paths })
}

async fn render_planned_case(
    host: &Host,
    primary: &PreparedBatchPreview,
    reference: Option<&PreparedBatchPreview>,
    reference_symbols: &BTreeSet<&str>,
    plan: &PlannedCase,
    output_dir: &Path,
    options: &BatchGalleryOptions<'_>,
) -> Result<(CaseReport, Vec<String>)> {
    let mut stages = Vec::with_capacity(APPEARANCES.len());
    let mut case_failures = Vec::new();

    for (appearance_name, scheme) in APPEARANCES {
        let rel_image = format!("{}/{}/{}.png", plan.suite, plan.case, appearance_name);
        let abs_image = output_dir.join(&rel_image);

        let primary_result = primary
            .render_one(
                host,
                RenderCaseRequest {
                    symbol: plan.meta.symbol(),
                    width: plan.width,
                    height: plan.height,
                    scale: options.scale,
                    color_scheme: scheme,
                    locale: options.locale.as_deref(),
                    safe_area: options.safe_area,
                    hdr: options.hdr,
                    content_deadline: options.content_deadline,
                    case_timeout: options.case_timeout,
                    output_path: &abs_image,
                },
            )
            .await;

        match primary_result {
            Ok(()) => {
                let loaded = load_png_image(&abs_image)?;
                let blank = analyze_blank_frame(&loaded);
                let mut failures = Vec::new();
                let comparison = if let Some(ref_batch) = reference {
                    render_reference_comparison(
                        host,
                        ref_batch,
                        reference_symbols,
                        plan,
                        appearance_name,
                        scheme,
                        &loaded,
                        output_dir,
                        options,
                        &mut failures,
                    )
                    .await
                } else {
                    None
                };

                // Per #5648, blank/uniform pixel content never fails a stage or coverage.
                let passed = failures.is_empty();
                stages.push(StageReport {
                    name: appearance_name.to_string(),
                    image_path: rel_image,
                    candidate_label: Some(primary.backend_label().to_string()),
                    width: loaded.width(),
                    height: loaded.height(),
                    blank,
                    comparison,
                    max_edr_headroom: None,
                    passed,
                    failures,
                });
            }
            Err(error) => {
                let reason = format!("{appearance_name}: {error:#}");
                case_failures.push(reason.clone());
                stages.push(StageReport {
                    name: appearance_name.to_string(),
                    image_path: String::new(),
                    candidate_label: Some(primary.backend_label().to_string()),
                    width: 0,
                    height: 0,
                    blank: empty_blank_analysis(),
                    comparison: None,
                    max_edr_headroom: None,
                    passed: false,
                    failures: vec![reason],
                });
            }
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "validated positive logical viewport dimensions fit u32"
    )]
    let (viewport_width, viewport_height) = (plan.width.round() as u32, plan.height.round() as u32);
    let report = CaseReport {
        name: plan.case.clone(),
        appearance: "light+dark".to_string(),
        viewport_width,
        viewport_height,
        scale_factor: f64::from(options.scale),
        stages,
    };
    Ok((report, case_failures))
}

#[expect(
    clippy::too_many_arguments,
    reason = "reference render comparison forwards plan, appearance, candidate image, paths, and options"
)]
async fn render_reference_comparison(
    host: &Host,
    ref_batch: &PreparedBatchPreview,
    reference_symbols: &BTreeSet<&str>,
    plan: &PlannedCase,
    appearance_name: &str,
    scheme: PreviewColorScheme,
    candidate_image: &RgbaImage,
    output_dir: &Path,
    options: &BatchGalleryOptions<'_>,
    failures: &mut Vec<String>,
) -> Option<StageComparison> {
    if !reference_symbols.contains(plan.meta.symbol()) {
        failures.push(format!(
            "reference backend `{}` did not export preview `{}`",
            ref_batch.backend_label(),
            plan.meta.symbol()
        ));
        return None;
    }
    let rel_ref = format!(
        "{}/{}/{}__reference.png",
        plan.suite, plan.case, appearance_name
    );
    let abs_ref = output_dir.join(&rel_ref);
    if let Err(error) = ref_batch
        .render_one(
            host,
            RenderCaseRequest {
                symbol: plan.meta.symbol(),
                width: plan.width,
                height: plan.height,
                scale: options.scale,
                color_scheme: scheme,
                locale: options.locale.as_deref(),
                safe_area: options.safe_area,
                hdr: options.hdr,
                content_deadline: options.content_deadline,
                case_timeout: options.case_timeout,
                output_path: &abs_ref,
            },
        )
        .await
    {
        failures.push(format!(
            "reference backend `{}` failed: {error:#}",
            ref_batch.backend_label()
        ));
        return None;
    }
    let ref_image = match load_png_image(&abs_ref) {
        Ok(image) => image,
        Err(error) => {
            failures.push(format!("failed to decode reference PNG: {error:#}"));
            return None;
        }
    };
    let diff = match compare_flip(&ref_image, candidate_image) {
        Ok(result) => result,
        Err(error) => {
            failures.push(format!("FLIP comparison failed: {error}"));
            return None;
        }
    };
    let metrics = diff.metrics();
    check_flip_limits(metrics, options.flip_limits, failures);
    let rel_heatmap = format!(
        "{}/{}/{}__flip_heatmap.png",
        plan.suite, plan.case, appearance_name
    );
    let abs_heatmap = output_dir.join(&rel_heatmap);
    let heatmap_path = match diff.magma_heatmap().save_png(&abs_heatmap) {
        Ok(()) => Some(rel_heatmap),
        Err(error) => {
            failures.push(format!("failed to write FLIP heatmap: {error}"));
            None
        }
    };
    Some(StageComparison {
        reference_path: rel_ref,
        reference_label: Some(ref_batch.backend_label().to_string()),
        heatmap_path,
        metrics,
    })
}

fn check_flip_limits(
    metrics: waterui_testing::FlipMetrics,
    limits: ReferenceFlipLimits,
    failures: &mut Vec<String>,
) {
    if let Some(max_mean) = limits.flip_mean_max
        && metrics.flip_mean > max_mean
    {
        failures.push(format!(
            "FLIP mean {:.4} exceeded limit {:.4}",
            metrics.flip_mean, max_mean
        ));
    }
    if let Some(max_p95) = limits.flip_p95_max
        && metrics.flip_p95 > max_p95
    {
        failures.push(format!(
            "FLIP p95 {:.4} exceeded limit {:.4}",
            metrics.flip_p95, max_p95
        ));
    }
}

fn load_png_image(path: &Path) -> Result<RgbaImage> {
    RgbaImage::load_png(path)
        .map_err(|error| eyre::eyre!("Failed to load rendered PNG {}: {error}", path.display()))
}

const fn empty_blank_analysis() -> BlankFrameAnalysis {
    BlankFrameAnalysis {
        reason: None,
        non_transparent_ratio: 0.0,
        max_channel_spread: 0,
    }
}

fn plan_cases(
    previews: &[PreviewMeta],
    crate_name: &str,
    explicit_frame: bool,
    default_width: f32,
    default_height: f32,
) -> Vec<PlannedCase> {
    let mut seen = BTreeMap::<(String, String), usize>::new();
    let mut planned = Vec::with_capacity(previews.len());
    let fallback_suite = sanitize_artifact_segment(crate_name);

    for meta in previews {
        let (suite, base_case) = meta.component().map_or_else(
            || {
                let rel = meta.crate_relative_path();
                let suite = rel.rsplit_once("::").map_or_else(
                    || fallback_suite.clone(),
                    |(module, _)| sanitize_artifact_segment(module),
                );
                let case = sanitize_artifact_segment(meta.name());
                (suite, case)
            },
            |component| {
                let suite = sanitize_artifact_segment(component);
                let case = sanitize_artifact_segment(meta.variant().unwrap_or_else(|| meta.name()));
                (suite, case)
            },
        );

        let count = seen.entry((suite.clone(), base_case.clone())).or_insert(0);
        let case = if *count == 0 {
            base_case
        } else {
            format!("{base_case}-{}", *count + 1)
        };
        *count += 1;

        let (width, height) = if explicit_frame {
            (default_width, default_height)
        } else {
            meta.frame_size().unwrap_or((default_width, default_height))
        };

        planned.push(PlannedCase {
            meta: meta.clone(),
            suite,
            case,
            width,
            height,
        });
    }

    planned
}

fn compute_catalog_coverage(
    catalog: &[CatalogEntry],
    outcomes: &BTreeMap<String, ComponentOutcome>,
) -> CatalogCoverageReport {
    let entries = catalog
        .iter()
        .filter(|entry| entry.renders())
        .map(|entry| {
            let kind = match entry.kind() {
                ComponentKind::Native => "native",
                ComponentKind::Parent => "parent",
                ComponentKind::Metadata => "metadata",
                ComponentKind::ParentMetadata => "parent_metadata",
                _ => "other",
            }
            .to_string();

            if !entry.enabled() {
                return CatalogCoverageEntry {
                    component: entry.name().to_string(),
                    kind,
                    status: CatalogCoverageStatus::FeatureDisabled,
                    cases: Vec::new(),
                    failures: Vec::new(),
                };
            }

            match outcomes.get(entry.name()) {
                None => CatalogCoverageEntry {
                    component: entry.name().to_string(),
                    kind,
                    status: CatalogCoverageStatus::NoCase,
                    cases: Vec::new(),
                    failures: Vec::new(),
                },
                Some(outcome) if outcome.failures.is_empty() => CatalogCoverageEntry {
                    component: entry.name().to_string(),
                    kind,
                    status: CatalogCoverageStatus::Rendered,
                    cases: outcome.cases.iter().cloned().collect(),
                    failures: Vec::new(),
                },
                Some(outcome) => CatalogCoverageEntry {
                    component: entry.name().to_string(),
                    kind,
                    status: CatalogCoverageStatus::Failed,
                    cases: outcome.cases.iter().cloned().collect(),
                    failures: outcome.failures.clone(),
                },
            }
        })
        .collect();

    CatalogCoverageReport::new(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use waterui_meta::catalog::{
        ComponentKey, catalog_payload, catalog_payload_len, decode_catalog,
    };
    use waterui_meta::{PREVIEW_EXPORT_PREFIX, PreviewFields};

    fn preview_meta(
        module_path: &str,
        name: &str,
        component: Option<&str>,
        variant: Option<&str>,
    ) -> PreviewMeta {
        let symbol = format!("{PREVIEW_EXPORT_PREFIX}{module_path}::{name}");
        let mut fields = PreviewFields::new(&symbol, name, module_path, "src/lib.rs", 1);
        if let Some(component) = component {
            fields = fields.catalog(component, variant.unwrap_or(""));
        }
        PreviewMeta::from(fields)
    }

    #[test]
    fn plan_cases_uses_component_and_variant_and_disambiguates_collisions() {
        let previews = vec![
            preview_meta(
                "waterui_catalog::controls",
                "button_styles",
                Some("button"),
                Some("styles"),
            ),
            preview_meta(
                "waterui_catalog::controls",
                "button_styles_alt",
                Some("button"),
                Some("styles"),
            ),
            preview_meta("my_canvas::shapes", "rounded_rect", None, None),
            preview_meta("my_canvas", "top_level", None, None),
        ];

        let planned = plan_cases(&previews, "my-canvas", false, 375.0, 667.0);
        assert_eq!(planned[0].suite, "button");
        assert_eq!(planned[0].case, "styles");
        assert_eq!(planned[1].suite, "button");
        assert_eq!(planned[1].case, "styles-2");
        assert_eq!(planned[2].suite, "shapes");
        assert_eq!(planned[2].case, "rounded_rect");
        assert_eq!(planned[3].suite, "my-canvas");
        assert_eq!(planned[3].case, "top_level");
    }

    #[test]
    fn catalog_coverage_classifies_all_four_states_and_skips_non_rendering() {
        const KEYS: [ComponentKey; 5] = [
            ComponentKey::new("button", ComponentKind::Parent, true, true),
            ComponentKey::new("slider", ComponentKind::Native, true, true),
            ComponentKey::new("toggle", ComponentKind::Parent, true, true),
            ComponentKey::new("webview", ComponentKind::Native, true, false),
            ComponentKey::new("env", ComponentKind::Metadata, false, true),
        ];
        const LEN: usize = catalog_payload_len(&KEYS);
        let payload = catalog_payload::<LEN>(&KEYS);
        let entries = decode_catalog(&payload).expect("decode catalog");

        let mut outcomes = BTreeMap::new();
        outcomes.insert(
            "button".to_string(),
            ComponentOutcome {
                cases: BTreeSet::from(["styles".to_string()]),
                failures: Vec::new(),
            },
        );
        outcomes.insert(
            "slider".to_string(),
            ComponentOutcome {
                cases: BTreeSet::from(["value".to_string()]),
                failures: vec!["value: dark: timed out after 60.0s".to_string()],
            },
        );

        let report = compute_catalog_coverage(&entries, &outcomes);
        assert_eq!(report.summary.total, 4);
        assert_eq!(report.summary.rendered, 1);
        assert_eq!(report.summary.failed, 1);
        assert_eq!(report.summary.no_case, 1);
        assert_eq!(report.summary.feature_disabled, 1);
        assert_eq!(report.entries[0].status, CatalogCoverageStatus::Rendered);
        assert_eq!(report.entries[1].status, CatalogCoverageStatus::Failed);
        assert_eq!(report.entries[2].status, CatalogCoverageStatus::NoCase);
        assert_eq!(
            report.entries[3].status,
            CatalogCoverageStatus::FeatureDisabled
        );
    }

    #[test]
    fn flip_limits_fail_only_when_explicit_ceiling_is_exceeded() {
        let metrics = waterui_testing::FlipMetrics {
            flip_mean: 0.03,
            flip_p95: 0.04,
            flip_max: 0.1,
            max_block_flip_mean: 0.05,
            max_local_error: 0.02,
        };
        let mut none_failures = Vec::new();
        check_flip_limits(metrics, ReferenceFlipLimits::default(), &mut none_failures);
        assert_eq!(none_failures, [] as [std::string::String; 0]);

        let mut limit_failures = Vec::new();
        check_flip_limits(
            metrics,
            ReferenceFlipLimits {
                flip_mean_max: Some(0.02),
                flip_p95_max: Some(0.05),
            },
            &mut limit_failures,
        );
        assert_eq!(limit_failures.len(), 1);
        assert!(limit_failures[0].contains("FLIP mean"));
    }
}
