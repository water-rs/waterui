//! In-process Apple preview for `water preview --platform macos` and
//! `--platform ios`.
//!
//! Builds the managed Apple preview package — the generated binary that
//! calls `waterui_apple::preview::run` — with one cargo invocation in the
//! shared runtime's target directory, then runs it with the run
//! configuration. The render happens inside the generated process: no
//! TCP, no support app. The package is the same for both platforms; only
//! the target differs: `aarch64-apple-darwin` renders the `AppKit`
//! realization directly on macOS, and `aarch64-apple-ios-sim` renders the
//! `UIKit` realization headlessly against the installed Xcode iOS Simulator
//! runtime without booting `CoreSimulator` or creating any macOS window.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

mod staging;

use askama::Template;
use eyre::{Context as _, Result};

use crate::apple::platform::apple_rust_build;
use crate::artifact_symbols::ArtifactSymbols;
use crate::build::{BuildOptions, BuildProgress};
use crate::framework::PreviewBackendCoordinates;
use crate::platform::{TargetBackend, TargetPlatform};
use crate::preview::hydrolysis::scenario_frame_path;
use crate::preview::ios_sim::{IosSimPreviewLaunch, run_ios_sim_preview};
use crate::preview::run::{self, absolute_output_path, expect_nonempty_output, write_run_config};
use crate::preview::{
    PreviewScenario, PreviewSource, PreviewTargetTemplate, PreviewVideoOptions,
    effective_preview_frame, encode_raw_frame_stream_to_mp4,
};
use crate::project::Project;
use crate::project_model::assets;
use crate::toolchain::Host;
use waterui_meta::PreviewMeta;

use waterui_preview_protocol::run::{
    DEFAULT_CONTENT_DEADLINE, DEFAULT_PREVIEW_SCALE, PreviewColorScheme, PreviewEdgeInsets,
    PreviewRunConfig, PreviewRunMode, VideoCaptureConfig,
};

/// Request for Apple in-process preview rendering.
#[derive(Debug, Clone)]
pub struct ApplePreviewRequest<'a> {
    /// The host the preview spawns on.
    pub host: &'a crate::toolchain::Host,
    /// Path to the project to preview.
    pub project_path: &'a Path,
    /// The Apple target the preview binary builds for:
    /// `TargetPlatform::MacOS` or `TargetPlatform::IOSSimulator`.
    pub platform: TargetPlatform,
    /// Source used to produce the preview view.
    pub source: PreviewSource<'a>,
    /// Preview width in logical pixels.
    pub width: f32,
    /// Preview height in logical pixels.
    pub height: f32,
    /// Whether the caller explicitly set `--frame` (overriding any frame size
    /// declared on `#[preview(width = ..., height = ...)]`).
    pub explicit_frame: bool,
    /// How long a capture waits for the content its views owe — a decoding
    /// image, a `Suspense` future — before the preview fails naming them.
    pub content_deadline: Duration,
    /// Optional color scheme override (`None` follows the host default).
    pub color_scheme: Option<PreviewColorScheme>,
    /// Optional BCP 47 locale tag override (`None` uses the host locale).
    pub locale: Option<String>,
    /// Display scale factor applied to the captured image.
    pub scale: f32,
    /// Optional window safe-area inset override (`None` uses host defaults).
    pub safe_area: Option<PreviewEdgeInsets>,
    /// Capture extended-dynamic-range HDR output (`--hdr`).
    pub hdr: bool,
    /// Optional `stow` binary path.
    pub stow_path: Option<PathBuf>,
    /// Optional build progress sink.
    pub progress: Option<BuildProgress>,
}

/// Generate `payload/src/preview_target.rs`, the module wiring the preview
/// payload `cdylib` to the requested target.
///
/// Written through `write_file_if_changed`: a run that repeats a target
/// leaves the payload unit alone in the shared target directory, and the
/// `runner` binary never depends on it at all.
async fn write_apple_preview_target(
    project: &Project,
    source: &PreviewSource<'_>,
    automation_body: Option<&str>,
) -> Result<()> {
    let crate_name_ident = project.crate_name().rust_ident();
    let rendered = PreviewTargetTemplate::standalone(
        "Apple",
        *source,
        crate_name_ident.as_str(),
        project.has_app_entry(),
        automation_body,
    )
    .render()
    .map_err(eyre::Report::new)?;
    crate::project_model::templates::write_file_if_changed(
        &project
            .apple_preview_crate_path()
            .join("payload/src/preview_target.rs"),
        rendered.as_bytes(),
    )
    .await
    .wrap_err("Failed to write the preview target module")
}

/// Stage the project's assets and fonts where the preview binary's
/// `ResourceContext` looks for them, the way the Hydrolysis preview
/// locates them.
async fn stage_apple_preview_resources(
    project: &Project,
    platform: TargetPlatform,
    symbols: &ArtifactSymbols,
) -> Result<()> {
    let resources_dir = project.apple_preview_crate_path().join("resources");
    let manifest = assets::plan_library_resources(project, symbols, false).await?;
    assets::write_library_resources(&manifest, &resources_dir).await?;

    let mut resolved_fonts = {
        let font_manifest = project.apple_crate_path().join("Cargo.toml");
        let font_declarations =
            assets::scan_fonts(project, &font_manifest, &[platform.font_platform()]).await?;
        assets::resolve_fonts(project.host(), font_declarations).await?
    };
    resolved_fonts.extend(assets::cached_project_fonts(project, &manifest).await?);
    if resolved_fonts.is_empty() {
        return Ok(());
    }
    assets::copy_fonts(&resolved_fonts, &resources_dir.join("fonts")).await
}

/// The Apple preview runner and payload [`build_preview_with_apple`] built,
/// with their shared runtime and resources staged beside them — ready to exec.
#[derive(Debug)]
pub struct ApplePreviewBinary {
    project: Project,
    platform: TargetPlatform,
    executable: PathBuf,
    payload: PathBuf,
    effective_frame: (f32, f32),
}

/// Options for executing a built [`ApplePreviewBinary`].
#[derive(Debug, Clone)]
pub struct ApplePreviewRenderOptions<'a> {
    /// Preview width in logical pixels.
    pub width: f32,
    /// Preview height in logical pixels.
    pub height: f32,
    /// How long a capture waits for owed content.
    pub content_deadline: Duration,
    /// Optional color-scheme override.
    pub color_scheme: Option<PreviewColorScheme>,
    /// Optional BCP 47 locale tag override.
    pub locale: Option<String>,
    /// Capture scale factor.
    pub scale: f32,
    /// Optional window safe-area inset override.
    pub safe_area: Option<PreviewEdgeInsets>,
    /// Capture extended-dynamic-range HDR output (`--hdr`).
    pub hdr: bool,
    /// Destination PNG path for single-image captures.
    pub output_path: &'a Path,
    /// Optional scenario timeline (PNG frames and/or hardware-encoded MP4 video).
    pub scenario: Option<&'a PreviewScenario>,
}

impl ApplePreviewBinary {
    /// The built runner executable.
    #[must_use]
    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// The staged payload `cdylib` loaded by [`Self::executable`].
    #[must_use]
    pub fn payload(&self) -> &Path {
        &self.payload
    }

    /// Execute the binary in the preview package's directory with the run
    /// configuration it reads from `WATERUI_PREVIEW_RUN_CONFIG`, and check
    /// it wrote the PNG (or scenario frames / hardware-encoded MP4 video).
    ///
    /// # Errors
    ///
    /// Returns an error when the run configuration cannot be written, the
    /// binary fails, an expected output was not produced, or video encoding fails.
    pub async fn render(&self, options: ApplePreviewRenderOptions<'_>) -> Result<()> {
        let ApplePreviewRenderOptions {
            width,
            height,
            content_deadline,
            color_scheme,
            locale,
            scale,
            safe_area,
            hdr,
            output_path,
            scenario,
        } = options;
        let host = self.project.host();
        let crate_dir = self.project.apple_preview_crate_path();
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
        let run_config = PreviewRunConfig::new(width, height, mode, content_deadline)
            .with_optional_color_scheme(color_scheme)
            .with_optional_locale(locale)
            .with_scale(scale)
            .with_optional_safe_area(safe_area)
            .with_hdr(hdr);
        let run_config_path = write_run_config(&crate_dir, &run_config).await?;
        let process_started = Instant::now();
        let fps = video_target.as_ref().map(|(_, _, _, fps)| *fps);
        let output = self
            .execute_preview_binary(
                host,
                &crate_dir,
                &run_config_path,
                width,
                height,
                scale,
                fps,
            )
            .await?;
        tracing::info!(
            phase = "process",
            elapsed_ms = process_started.elapsed().as_millis(),
            "Apple preview phase"
        );
        for line in String::from_utf8_lossy(&output.stderr).lines() {
            tracing::info!("{line}");
        }
        match run_config.mode() {
            PreviewRunMode::Image { output } => {
                expect_nonempty_output(output, "the Apple preview binary's PNG").await?;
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
                unreachable!("Apple preview only runs image or scenario modes")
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

    #[expect(
        clippy::too_many_arguments,
        reason = "forwards launch geometry and run config to the platform runner"
    )]
    async fn execute_preview_binary(
        &self,
        host: &Host,
        crate_dir: &Path,
        run_config_path: &Path,
        width: f32,
        height: f32,
        scale: f32,
        fps: Option<u32>,
    ) -> Result<Output> {
        match self.platform {
            TargetPlatform::IOSSimulator => {
                run_ios_sim_preview(
                    host,
                    IosSimPreviewLaunch {
                        working_dir: crate_dir,
                        binary_path: &self.executable,
                        payload_path: &self.payload,
                        run_config_path,
                        width,
                        height,
                        scale,
                        fps,
                        preview_symbol: None,
                    },
                )
                .await
            }
            _ => {
                run::run_preview_binary_with_env(
                    host,
                    crate_dir,
                    &self.executable,
                    run_config_path,
                    &[(run::PREVIEW_PAYLOAD_LIB_ENV, self.payload.as_path())],
                    "Apple preview",
                )
                .await
            }
        }
    }
}

/// Build the Apple preview binary for `request.platform` and stage what it
/// loads at run time, without running it.
///
/// # Errors
///
/// Returns an error when the project cannot be opened, the preview package
/// cannot be scaffolded or built, or its runtime and resources cannot be
/// staged.
pub async fn build_preview_with_apple(
    request: ApplePreviewRequest<'_>,
) -> Result<ApplePreviewBinary> {
    build_preview_with_apple_mode(request, None)
        .await
        .map(|(binary, _, _)| binary)
}

async fn build_preview_with_apple_mode(
    request: ApplePreviewRequest<'_>,
    automation_body: Option<&str>,
) -> Result<(ApplePreviewBinary, ArtifactSymbols, ArtifactSymbols)> {
    let project = Project::open_for_preview_build(request.host, request.project_path).await?;
    let framework = project.resolved_framework().await?;
    let backends = framework.preview_backends()?;
    let coordinates: &PreviewBackendCoordinates = backends
        .get("apple")
        .ok_or_else(|| eyre::eyre!("framework declares no `apple` preview backend coordinates"))?;
    let semantic_test = automation_body.is_some();
    // The Apple companion is scaffolded too: its manifest owns the shared
    // runtime's feature forwards and the font declarations the resources
    // scan reads, and its build already lives in the shared target
    // directory. The two generated crates live in disjoint directories and
    // share the project's `Facts` cache, so scaffolding them concurrently
    // avoids serializing their manifest and patch resolution.
    let ((), has_apple_runtime) = futures_util::try_join!(
        Box::pin(project.scaffold_apple_companion()),
        Box::pin(project.scaffold_apple_preview_companion(coordinates, semantic_test)),
    )?;
    write_apple_preview_target(&project, &request.source, automation_body).await?;

    let triple = request.platform.triple();
    // The preview workspace compiles under the configuration `water run`
    // builds the companion with — the default development options for the
    // Apple backend, through the one function both builds derive their cargo
    // invocation from — so the shared runtime it links is the unit `water
    // run` already compiled, not a variant that relinks on every switch.
    let mut options = BuildOptions::default_development(TargetBackend::Apple);
    if let Some(stow) = request.stow_path {
        options = options.with_stow(stow);
    }
    if let Some(progress) = request.progress {
        options = options.with_progress(progress);
    }
    let runtime_package = has_apple_runtime.then(|| project.apple_preview_runtime_crate_name());
    let build_started = Instant::now();
    let built = apple_rust_build(
        &project,
        project.apple_preview_crate_path(),
        request.platform,
        triple.clone(),
        &options,
    )
    .await?
    .build_apple_preview_workspace(
        project.apple_preview_crate_name().as_str(),
        project.apple_preview_payload_crate_name().as_str(),
        runtime_package.as_deref(),
        false,
    )
    .await;
    let built = match built {
        Ok(built) => built,
        Err(error) => {
            crate::toolchain_checks::check_apple_preview(request.host, request.platform).await?;
            return Err(error).wrap_err("Failed to build the Apple preview workspace");
        }
    };

    tracing::info!(
        phase = "build",
        elapsed_ms = build_started.elapsed().as_millis(),
        "Apple preview phase"
    );
    let staging_started = Instant::now();

    let (staged, (effective_frame, symbols, catalog_symbols)) =
        futures_util::try_join!(staging::prepare_runtime(&project, &built, &triple), async {
            let (symbols, catalog_symbols) = futures_util::try_join!(
                built.runner.app_symbols(),
                built.runner.catalog_symbols()
            )?;
            let frame = effective_preview_frame(
                &symbols,
                request.source,
                request.explicit_frame,
                request.width,
                request.height,
            )?;
            stage_apple_preview_resources(&project, request.platform, &symbols).await?;
            eyre::Ok((frame, symbols, catalog_symbols))
        },)?;
    tracing::info!(
        phase = "staging",
        elapsed_ms = staging_started.elapsed().as_millis(),
        "Apple preview phase"
    );
    Ok((
        ApplePreviewBinary {
            project,
            platform: request.platform,
            executable: staged.executable,
            payload: staged.payload,
            effective_frame,
        },
        symbols,
        catalog_symbols,
    ))
}

/// Enumerate the `#[preview]` `.wmeta` records the project crate carries by
/// probe-building the Apple preview binary.
///
/// # Errors
/// Returns an error when the preview build fails or its artifact cannot be parsed.
pub async fn discover_apple_previews(
    host: &Host,
    project_path: &Path,
    platform: TargetPlatform,
    stow_path: Option<PathBuf>,
    progress: Option<BuildProgress>,
) -> Result<Vec<PreviewMeta>> {
    let request = ApplePreviewRequest {
        host,
        project_path,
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
    let (_binary, symbols, _catalog_symbols) = build_preview_with_apple_mode(request, None).await?;
    symbols.preview_records()
}

/// Run a semantic preview test session via the Apple in-process preview binary.
///
/// # Errors
/// Returns an error if the Apple preview binary cannot be built, staged, or executed.
pub async fn test_preview_with_apple(
    request: ApplePreviewRequest<'_>,
    automation_body: &str,
    video: Option<&PreviewVideoOptions>,
) -> Result<String> {
    let (content_deadline, color_scheme, locale, scale, safe_area, hdr) = (
        request.content_deadline,
        request.color_scheme,
        request.locale.clone(),
        request.scale,
        request.safe_area,
        request.hdr,
    );
    let (binary, _symbols, _catalog_symbols) =
        build_preview_with_apple_mode(request, Some(automation_body)).await?;
    let (width, height) = binary.effective_frame;
    let host = binary.project.host();
    let crate_dir = binary.project.apple_preview_crate_path();
    let video_target = video
        .map(|video| -> Result<_> {
            let raw_dir =
                tempfile::tempdir().wrap_err("Failed to create temp dir for preview test video")?;
            let raw_path = raw_dir.path().join("frames.wuirf");
            let output = absolute_output_path(host, video.output_path());
            Ok((raw_dir, raw_path, output, video.fps()))
        })
        .transpose()?;
    let run_config = PreviewRunConfig::new(
        width,
        height,
        PreviewRunMode::Semantic {
            video: video_target
                .as_ref()
                .map(|(_, raw_path, _, fps)| VideoCaptureConfig::new(raw_path.clone(), *fps)),
        },
        content_deadline,
    )
    .with_optional_color_scheme(color_scheme)
    .with_optional_locale(locale)
    .with_scale(scale)
    .with_optional_safe_area(safe_area)
    .with_hdr(hdr);
    let run_config_path = write_run_config(&crate_dir, &run_config).await?;
    let fps = video_target.as_ref().map(|(_, _, _, fps)| *fps);
    let output = binary
        .execute_preview_binary(
            host,
            &crate_dir,
            &run_config_path,
            width,
            height,
            scale,
            fps,
        )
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

/// Discover all `#[preview]` records and build a single Apple preview binary
/// linking every discovered symbol for batch gallery rendering.
///
/// # Errors
/// Returns an error if discovery or the single batch binary build fails.
pub async fn prepare_apple_batch_preview(
    host: &Host,
    project_path: &Path,
    platform: TargetPlatform,
    stow_path: Option<PathBuf>,
    progress: Option<BuildProgress>,
) -> Result<crate::preview::gallery::PreparedBatchPreview> {
    let probe = ApplePreviewRequest {
        host,
        project_path,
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
    let (probe_binary, probe_symbols, catalog_symbols) =
        build_preview_with_apple_mode(probe, None).await?;
    let crate_name = probe_binary.project.crate_name().to_string();
    drop(probe_binary);
    let (previews, catalog) =
        crate::preview::gallery::merge_batch_symbols(&probe_symbols, &catalog_symbols)?;
    let symbols: Vec<String> = previews
        .iter()
        .map(|meta| meta.symbol().to_string())
        .collect();
    if symbols.is_empty() {
        return Ok(crate::preview::gallery::PreparedBatchPreview::empty(
            crate_name,
            "apple".to_string(),
            platform,
            catalog,
        ));
    }
    let batch_request = ApplePreviewRequest {
        host,
        project_path,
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
    let (binary, _symbols, _catalog_symbols) =
        build_preview_with_apple_mode(batch_request, None).await?;
    let working_dir = binary.project.apple_preview_crate_path();
    Ok(crate::preview::gallery::PreparedBatchPreview::new(
        crate_name,
        "apple".to_string(),
        platform,
        working_dir,
        binary.executable,
        previews,
        catalog,
    )
    .with_payload_path(binary.payload))
}

/// Render a preview with the Apple backend in-process: build the binary,
/// then run it.
///
/// # Errors
///
/// Returns an error when the binary cannot be built or staged, the binary
/// fails, or the image was not produced.
pub async fn render_preview_with_apple(
    request: ApplePreviewRequest<'_>,
    output_path: &Path,
    scenario: Option<&PreviewScenario>,
) -> Result<()> {
    let (content_deadline, color_scheme, locale, scale, safe_area, hdr) = (
        request.content_deadline,
        request.color_scheme,
        request.locale.clone(),
        request.scale,
        request.safe_area,
        request.hdr,
    );
    let binary = build_preview_with_apple(request).await?;
    let (width, height) = binary.effective_frame;
    binary
        .render(ApplePreviewRenderOptions {
            width,
            height,
            content_deadline,
            color_scheme,
            locale,
            scale,
            safe_area,
            hdr,
            output_path,
            scenario,
        })
        .await
}
