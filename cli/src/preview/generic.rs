//! Generic in-process preview runner driven purely from a backend's
//! `[package.metadata.waterui.preview-backends]` coordinates.
//!
//! Any backend crate implementing `OffscreenMount` / `MountedSession` and
//! declaring its coordinates in `[package.metadata.waterui.preview-backends]`
//! (such as `gtk4`, `winui`, `tui`, or a custom backend) gets single-image,
//! scenario, video, HDR, and `water preview test` support here without any
//! backend-specific CLI code.

use std::path::{Path, PathBuf};
use std::time::Duration;

use askama::Template;
use eyre::{Context as _, Result};
use target_lexicon::Triple;
use waterui_meta::PreviewMeta;
use waterui_preview_protocol::run::{
    DEFAULT_CONTENT_DEADLINE, DEFAULT_PREVIEW_SCALE, PreviewColorScheme, PreviewEdgeInsets,
    PreviewRunConfig, PreviewRunMode, VideoCaptureConfig,
};

use crate::artifact_symbols::ArtifactSymbols;
use crate::build::{BuildProgress, BuiltTarget, RustBuild, RustLinkage};
use crate::framework::PreviewBackendCoordinates;
use crate::platform::TargetPlatform;
use crate::preview::hydrolysis::scenario_frame_path;
use crate::preview::run::{self, absolute_output_path, expect_nonempty_output, write_run_config};
use crate::preview::{
    PreviewScenario, PreviewSource, PreviewTargetTemplate, PreviewVideoOptions,
    effective_preview_frame, encode_raw_frame_stream_to_mp4,
};
use crate::project::Project;
use crate::project_model::assets;
use crate::toolchain::Host;

/// Request for rendering or testing a preview on any metadata-declared backend.
#[derive(Debug, Clone)]
pub struct GenericPreviewRequest<'a> {
    /// The host the preview spawns on.
    pub host: &'a Host,
    /// `WaterUI` project directory.
    pub project_path: &'a Path,
    /// Metadata coordinates of the preview backend from `[package.metadata.waterui.preview-backends]`.
    pub coordinates: &'a PreviewBackendCoordinates,
    /// Target platform the host binary builds for.
    pub platform: TargetPlatform,
    /// Preview view source.
    pub source: PreviewSource<'a>,
    /// Preview width in logical points.
    pub width: f32,
    /// Preview height in logical points.
    pub height: f32,
    /// Whether the caller explicitly set `--frame`.
    pub explicit_frame: bool,
    /// How long a capture waits for owed content.
    pub content_deadline: Duration,
    /// Optional color scheme override.
    pub color_scheme: Option<PreviewColorScheme>,
    /// Optional BCP 47 locale tag override.
    pub locale: Option<String>,
    /// Display scale factor applied to captures.
    pub scale: f32,
    /// Optional window safe-area inset override.
    pub safe_area: Option<PreviewEdgeInsets>,
    /// Capture extended-dynamic-range HDR output.
    pub hdr: bool,
    /// Optional `stow` binary path.
    pub stow_path: Option<PathBuf>,
    /// Optional build progress sink.
    pub progress: Option<BuildProgress>,
}

async fn write_generic_preview_target(
    crate_dir: &Path,
    project: &Project,
    backend_label: &str,
    source: &PreviewSource<'_>,
    automation_body: Option<&str>,
) -> Result<()> {
    let crate_name_ident = project.crate_name().rust_ident();
    let rendered = PreviewTargetTemplate::standalone(
        backend_label,
        *source,
        crate_name_ident.as_str(),
        project.has_app_entry(),
        automation_body,
    )
    .render()
    .map_err(eyre::Report::new)?;
    crate::project_model::templates::write_file_if_changed(
        &crate_dir.join("src/preview_target.rs"),
        rendered.as_bytes(),
    )
    .await
    .wrap_err("Failed to write the preview target module")
}

async fn stage_generic_preview_resources(
    crate_dir: &Path,
    project: &Project,
    platform: TargetPlatform,
    symbols: &ArtifactSymbols,
) -> Result<()> {
    let resources_dir = crate_dir.join("resources");
    let manifest = assets::plan_library_resources(project, symbols, false).await?;
    assets::write_library_resources(&manifest, &resources_dir).await?;

    let font_manifest = crate_dir.join("Cargo.toml");
    let font_declarations =
        assets::scan_fonts(project, &font_manifest, &[platform.font_platform()]).await?;
    let mut resolved_fonts = assets::resolve_fonts(project.host(), font_declarations).await?;
    resolved_fonts.extend(assets::cached_project_fonts(project, &manifest).await?);
    if !resolved_fonts.is_empty() {
        assets::copy_fonts(&resolved_fonts, &resources_dir.join("fonts")).await?;
    }
    Ok(())
}

async fn build_generic_preview(
    request: &GenericPreviewRequest<'_>,
    automation_body: Option<&str>,
) -> Result<(Project, PathBuf, BuiltTarget, ArtifactSymbols, (f32, f32))> {
    let project = Project::open_for_preview_build(request.host, request.project_path).await?;
    let crate_dir = project.generic_preview_crate_path(&request.coordinates.name);
    let crate_name = project.generic_preview_crate_name(&request.coordinates.name);
    let semantic_test = automation_body.is_some();

    project
        .scaffold_generic_preview_companion(request.coordinates, semantic_test)
        .await?;
    write_generic_preview_target(
        &crate_dir,
        &project,
        &request.coordinates.name,
        &request.source,
        automation_body,
    )
    .await?;

    let mut rust_build = RustBuild::for_project(&project, &crate_dir, Triple::host())
        .with_target_dir(project.water_target_dir(RustLinkage::Static).await?);
    if let Some(stow_path) = request.stow_path.clone() {
        rust_build = rust_build.with_stow(stow_path);
    }
    if let Some(progress) = request.progress.clone() {
        rust_build = rust_build.with_progress(progress);
    }
    let built = rust_build
        .build_binary(crate_name.as_str(), false)
        .await
        .wrap_err_with(|| {
            format!(
                "Failed to build the `{}` preview binary",
                request.coordinates.name
            )
        })?;
    let symbols = built.app_symbols().await?;
    let frame = effective_preview_frame(
        &symbols,
        request.source,
        request.explicit_frame,
        request.width,
        request.height,
    )?;
    stage_generic_preview_resources(&crate_dir, &project, request.platform, &symbols).await?;
    Ok((project, crate_dir, built, symbols, frame))
}

/// Enumerate the `#[preview]` `.wmeta` records the project crate carries by
/// probe-building the generic preview binary.
///
/// # Errors
/// Returns an error when the preview build fails or its artifact cannot be parsed.
pub async fn discover_generic_previews(
    host: &Host,
    project_path: &Path,
    coordinates: &PreviewBackendCoordinates,
    platform: TargetPlatform,
    stow_path: Option<PathBuf>,
    progress: Option<BuildProgress>,
) -> Result<Vec<PreviewMeta>> {
    let request = GenericPreviewRequest {
        host,
        project_path,
        coordinates,
        platform,
        source: PreviewSource::Expression("text(\"\")"),
        width: 0.0,
        height: 0.0,
        explicit_frame: false,
        content_deadline: DEFAULT_CONTENT_DEADLINE,
        color_scheme: None,
        locale: None,
        scale: DEFAULT_PREVIEW_SCALE,
        safe_area: None,
        hdr: false,
        stow_path,
        progress,
    };
    let (_project, _dir, _built, symbols, _frame) = build_generic_preview(&request, None).await?;
    symbols.preview_records()
}

/// Discover all `#[preview]` records and build a single standalone preview
/// binary linking every discovered symbol for batch gallery rendering.
///
/// # Errors
/// Returns an error if discovery or the single batch binary build fails.
pub async fn prepare_generic_batch_preview(
    host: &Host,
    project_path: &Path,
    coordinates: &PreviewBackendCoordinates,
    platform: TargetPlatform,
    stow_path: Option<PathBuf>,
    progress: Option<BuildProgress>,
) -> Result<crate::preview::gallery::PreparedBatchPreview> {
    let probe = GenericPreviewRequest {
        host,
        project_path,
        coordinates,
        platform,
        source: PreviewSource::Expression("text(\"\")"),
        width: 0.0,
        height: 0.0,
        explicit_frame: false,
        content_deadline: DEFAULT_CONTENT_DEADLINE,
        color_scheme: None,
        locale: None,
        scale: DEFAULT_PREVIEW_SCALE,
        safe_area: None,
        hdr: false,
        stow_path: stow_path.clone(),
        progress: progress.clone(),
    };
    let (probe_project, _crate_dir, probe_built, probe_symbols, _) =
        build_generic_preview(&probe, None).await?;
    let crate_name = probe_project.crate_name().to_string();
    let catalog_symbols = probe_built.catalog_symbols().await?;
    // Release the binary artifact lock held by `probe_built` before rebuilding
    // the same preview binary in batch mode.
    drop(probe_built);
    drop(probe_project);
    let (previews, catalog) =
        crate::preview::gallery::merge_batch_symbols(&probe_symbols, &catalog_symbols)?;
    let symbols: Vec<String> = previews
        .iter()
        .map(|meta| meta.symbol().to_string())
        .collect();
    if symbols.is_empty() {
        return Ok(crate::preview::gallery::PreparedBatchPreview::empty(
            crate_name,
            coordinates.name.clone(),
            platform,
            catalog,
        ));
    }
    let batch_request = GenericPreviewRequest {
        host,
        project_path,
        coordinates,
        platform,
        source: PreviewSource::Batch(&symbols),
        width: 0.0,
        height: 0.0,
        explicit_frame: false,
        content_deadline: DEFAULT_CONTENT_DEADLINE,
        color_scheme: None,
        locale: None,
        scale: DEFAULT_PREVIEW_SCALE,
        safe_area: None,
        hdr: false,
        stow_path,
        progress,
    };
    let (_project, crate_dir, built, _symbols, _) =
        build_generic_preview(&batch_request, None).await?;
    let binary_path = built.executable()?.to_path_buf();
    Ok(crate::preview::gallery::PreparedBatchPreview::new(
        crate_name,
        coordinates.name.clone(),
        platform,
        crate_dir,
        binary_path,
        previews,
        catalog,
    ))
}

/// Render a preview using a metadata-declared preview backend.
///
/// # Errors
/// Returns an error if the preview binary cannot be built, executed, or fails
/// to produce the requested image/scenario/video outputs.
pub async fn render_preview_with_generic(
    request: GenericPreviewRequest<'_>,
    output_path: &Path,
    scenario: Option<&PreviewScenario>,
) -> Result<()> {
    let (project, crate_dir, built, _symbols, (width, height)) =
        build_generic_preview(&request, None).await?;
    let host = project.host();
    let video_target = scenario
        .and_then(PreviewScenario::video)
        .map(|video| -> Result<_> {
            let raw_dir = tempfile::tempdir()
                .wrap_err("Failed to create temp dir for preview video frames")?;
            let raw_path = raw_dir.path().join("frames.wuirf");
            let output = absolute_output_path(host, video.output_path());
            Ok((raw_dir, raw_path, output, video.fps()))
        })
        .transpose()?;
    let mode = scenario.map_or_else(
        || PreviewRunMode::Image {
            output: absolute_output_path(host, output_path),
        },
        |scenario| PreviewRunMode::Scenario {
            output_dir: scenario
                .output_dir()
                .map(|dir| absolute_output_path(host, dir)),
            captures_ms: scenario.captures_ms().to_vec(),
            events: scenario.events().to_vec(),
            video: video_target.as_ref().map(|(_, raw_path, _, fps)| {
                VideoCaptureConfig::new(raw_path.clone(), *fps)
                    .with_duration_ms(scenario.duration_ms())
            }),
        },
    );
    let config = PreviewRunConfig::new(width, height, mode, request.content_deadline)
        .with_optional_color_scheme(request.color_scheme)
        .with_optional_locale(request.locale.clone())
        .with_scale(request.scale)
        .with_optional_safe_area(request.safe_area)
        .with_hdr(request.hdr);
    let config_path = write_run_config(&crate_dir, &config).await?;
    let label = format!("{} preview", request.coordinates.name);
    run::run_preview_binary(host, &crate_dir, built.executable()?, &config_path, &label).await?;

    match config.mode() {
        PreviewRunMode::Image { output } => {
            expect_nonempty_output(output, "output").await?;
        }
        PreviewRunMode::Scenario {
            output_dir,
            captures_ms,
            ..
        } => {
            if let Some(output_dir) = output_dir {
                for capture_ms in captures_ms {
                    let frame_path = scenario_frame_path(output_dir, *capture_ms);
                    expect_nonempty_output(&frame_path, "scenario frame").await?;
                }
            }
        }
        PreviewRunMode::Semantic { .. } => {
            unreachable!("render runs only produce images or scenarios")
        }
    }
    if let Some((_raw_dir, raw_path, video_output, _)) = video_target {
        let video_output_for_encode = video_output.clone();
        let _ = smol::unblock(move || {
            encode_raw_frame_stream_to_mp4(&raw_path, &video_output_for_encode)
        })
        .await?;
        expect_nonempty_output(&video_output, "preview video").await?;
    }
    Ok(())
}

/// Run a semantic preview test session via a metadata-declared preview backend.
///
/// # Errors
/// Returns an error if the preview binary cannot be built or executed, or if
/// video encoding fails.
pub async fn test_preview_with_generic(
    request: GenericPreviewRequest<'_>,
    automation_body: &str,
    video: Option<&PreviewVideoOptions>,
) -> Result<String> {
    let (project, crate_dir, built, _symbols, (width, height)) =
        build_generic_preview(&request, Some(automation_body)).await?;
    let host = project.host();
    let video_target = video
        .map(|video| -> Result<_> {
            let raw_dir =
                tempfile::tempdir().wrap_err("Failed to create temp dir for preview test video")?;
            let raw_path = raw_dir.path().join("frames.wuirf");
            let output = absolute_output_path(host, video.output_path());
            Ok((raw_dir, raw_path, output, video.fps()))
        })
        .transpose()?;
    let config = PreviewRunConfig::new(
        width,
        height,
        PreviewRunMode::Semantic {
            video: video_target
                .as_ref()
                .map(|(_, raw_path, _, fps)| VideoCaptureConfig::new(raw_path.clone(), *fps)),
        },
        request.content_deadline,
    )
    .with_optional_color_scheme(request.color_scheme)
    .with_optional_locale(request.locale)
    .with_scale(request.scale)
    .with_optional_safe_area(request.safe_area)
    .with_hdr(request.hdr);
    let config_path = write_run_config(&crate_dir, &config).await?;
    let label = format!("{} preview test", request.coordinates.name);
    let output =
        run::run_preview_binary(host, &crate_dir, built.executable()?, &config_path, &label)
            .await?;
    if let Some((_raw_dir, raw_path, video_output, _)) = video_target {
        let video_output_for_encode = video_output.clone();
        let _ = smol::unblock(move || {
            encode_raw_frame_stream_to_mp4(&raw_path, &video_output_for_encode)
        })
        .await?;
        expect_nonempty_output(&video_output, "preview test video").await?;
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}
