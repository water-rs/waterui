//! `water preview` command implementation.
//!
//! Renders or semantically tests a `WaterUI` preview.

use std::path::{Path, PathBuf};

use clap::{Args as ClapArgs, Subcommand};
use eyre::{Result, bail};
use serde::Deserialize;

use crate::shell::Shell;
use crate::{header, note, success};
use waterui_cli::build::BuildProgress;
use waterui_cli::mcp::preview::PreviewArgs;
use waterui_cli::preview::request::{
    self, CliHydrolysisPreviewTheme, CliPreviewBackend, CliPreviewColorScheme, CliPreviewPlatform,
    PreviewTarget, ResolvedPreviewBackend,
};
use waterui_cli::preview::{
    ApplePreviewRequest, BatchGalleryOptions, DEFAULT_BATCH_CASE_TIMEOUT, DEFAULT_VIDEO_FPS,
    GenericPreviewRequest, HydrolysisPreviewRequest, HydrolysisPreviewTheme, PreparedBatchPreview,
    PreviewEventKind, PreviewPointerButton, PreviewScenario, PreviewScenarioEvent,
    PreviewVideoOptions, ReferenceFlipLimits, discover_apple_previews, discover_generic_previews,
    discover_hydrolysis_previews, prepare_apple_batch_preview, prepare_generic_batch_preview,
    prepare_hydrolysis_batch_preview, render_gallery_batch, render_preview_with_apple,
    render_preview_with_generic, render_preview_with_hydrolysis, test_preview_with_apple,
    test_preview_with_generic, test_preview_with_hydrolysis,
};
use waterui_cli::project::{Project, read_project_crate_name};

#[expect(
    clippy::too_many_lines,
    reason = "keeps preview test lifecycle linear across backend dispatch"
)]
async fn run_preview_test(shell: &Shell, args: PreviewTestArgs) -> Result<()> {
    let video = resolve_video_options(args.video.clone(), args.fps)?;
    if video.is_some() && args.all {
        bail!(
            "`--video` cannot be combined with `--all` because each preview test needs its own output path."
        );
    }
    let host = waterui_cli::toolchain::Host::current().with_offline(args.offline);
    let project_path = crate::project_path::canonicalize(&args.path)?;
    let project = Project::open_for_preview_build(&host, &project_path).await?;
    let backends = project.resolved_framework().await?.preview_backends()?;
    let manifest = project.manifest();
    let platform = request::resolve_preview_platform(args.platform)?;
    let backend = request::resolve_preview_test_backend_with(
        manifest,
        platform,
        args.backend.as_ref(),
        &backends,
    )?;
    let hydrolysis_theme = request::resolve_hydrolysis_preview_theme(&backend, args.theme)?;
    request::check_toolchain_for_backend(&host, &project_path, &backend).await?;
    let explicit_frame = args.frame.is_some();
    let (default_width, default_height) =
        request::parse_frame(args.frame.as_deref().unwrap_or(request::DEFAULT_FRAME))?;
    let scale = request::parse_scale(args.scale)?;
    let color_scheme = args.color_scheme.map(Into::into);
    let locale = request::parse_locale(args.locale.as_deref())?;
    let safe_area = request::parse_safe_area(args.safe_area.as_deref())?;
    let crate_name = read_project_crate_name(&project_path).await?;
    let stow_path = super::detect_stow_path(shell, &host).await;
    let targets = Box::pin(resolve_test_targets(
        &host,
        &project_path,
        &crate_name,
        &args,
        &backend,
        hydrolysis_theme,
        stow_path.as_deref(),
        Some(&shell.build_progress()),
    ))
    .await?;
    let automation_body = load_automation_body(
        args.code.as_deref(),
        args.code_file.as_deref(),
        "",
        "`water preview test`",
    )
    .await?;
    for (target, declared_frame) in targets {
        let (width, height) = if explicit_frame {
            (default_width, default_height)
        } else {
            declared_frame.unwrap_or((default_width, default_height))
        };
        header!(shell, "Preview test: {}", target.display_name());
        let spinner = shell.spinner(format!("Building and testing with {}...", backend.name()));
        let output = if backend.is_hydrolysis() {
            Box::pin(test_preview_with_hydrolysis(
                HydrolysisPreviewRequest {
                    host: &host,
                    project_path: &project_path,
                    source: target.source(),
                    theme: hydrolysis_theme.expect("hydrolysis preview theme must be resolved"),
                    platform: backend.platform(),
                    width,
                    height,
                    explicit_frame,
                    content_deadline: request::DEFAULT_CONTENT_DEADLINE,
                    color_scheme,
                    locale: locale.clone(),
                    scale,
                    safe_area,
                    hdr: args.hdr,
                    stow_path: stow_path.clone(),
                    progress: Some(shell.build_progress()),
                },
                &automation_body,
                video.as_ref(),
            ))
            .await?
        } else if backend.is_apple() {
            Box::pin(test_preview_with_apple(
                ApplePreviewRequest {
                    host: &host,
                    project_path: &project_path,
                    platform: backend.platform(),
                    source: target.source(),
                    width,
                    height,
                    explicit_frame,
                    content_deadline: request::DEFAULT_CONTENT_DEADLINE,
                    color_scheme,
                    locale: locale.clone(),
                    scale,
                    safe_area,
                    hdr: args.hdr,
                    stow_path: stow_path.clone(),
                    progress: Some(shell.build_progress()),
                },
                &automation_body,
                video.as_ref(),
            ))
            .await?
        } else {
            Box::pin(test_preview_with_generic(
                GenericPreviewRequest {
                    host: &host,
                    project_path: &project_path,
                    coordinates: backend.coordinates(),
                    platform: backend.platform(),
                    source: target.source(),
                    width,
                    height,
                    explicit_frame,
                    content_deadline: request::DEFAULT_CONTENT_DEADLINE,
                    color_scheme,
                    locale: locale.clone(),
                    scale,
                    safe_area,
                    hdr: args.hdr,
                    stow_path: stow_path.clone(),
                    progress: Some(shell.build_progress()),
                },
                &automation_body,
                video.as_ref(),
            ))
            .await?
        };
        if let Some(s) = spinner {
            s.finish_and_clear();
        }
        emit_child_output(shell, &output);
        if let Some(video) = &video {
            success!(
                shell,
                "Preview test video saved to {}",
                video.output_path().display()
            );
        }
        success!(
            shell,
            "Preview semantic test passed: {}",
            target.display_name()
        );
    }

    Ok(())
}

/// Arguments for the preview command.
#[derive(ClapArgs, Debug)]
#[command(args_conflicts_with_subcommands = true)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "clap CLI flags map directly to independent boolean options"
)]
pub struct Args {
    /// Preview operation. Omit this to render a preview image.
    #[command(subcommand)]
    command: Option<PreviewCommand>,

    /// Preview target: a `#[preview]` function path or a `WaterUI` expression.
    target: Option<String>,

    /// Discover and render every `#[preview]` function in light and dark
    /// appearance, writing `<suite>/<case>/<appearance>.png`, `report.json`,
    /// and `index.html` into `--output-dir`.
    #[arg(long)]
    all: bool,

    /// Treat the target as a `WaterUI` expression returning `impl View`.
    #[arg(long)]
    expr: bool,

    /// Target platform (defaults to the native preview platform).
    #[arg(short, long, value_enum)]
    platform: Option<CliPreviewPlatform>,

    /// Rendering backend (must agree with any Water.toml platform declaration).
    #[arg(long)]
    backend: Option<CliPreviewBackend>,

    /// Theme package for Hydrolysis preview.
    #[arg(long, value_enum)]
    theme: Option<CliHydrolysisPreviewTheme>,

    /// Color scheme override (`light` or `dark`).
    #[arg(long, value_enum)]
    color_scheme: Option<CliPreviewColorScheme>,

    /// BCP 47 locale tag override (for example `en-US`, `ar`, `ja-JP`).
    #[arg(long)]
    locale: Option<String>,

    /// Display scale factor applied to the captured image (default: `2.0`).
    #[arg(long)]
    scale: Option<f32>,

    /// Window safe-area inset override (`all`, `vertical,horizontal`, or `top,leading,bottom,trailing`).
    #[arg(long, value_name = "INSETS")]
    safe_area: Option<String>,

    /// Frame size `WIDTHxHEIGHT` (default: `#[preview]` frame or `375x667`).
    #[arg(short, long)]
    frame: Option<String>,

    /// Output file (default: preview.png).
    #[arg(short, long, default_value = "preview.png")]
    output: PathBuf,

    /// Seconds the capture waits for content its views still owe — a
    /// decoding image, a `Suspense` future — before the preview fails naming
    /// them.
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = request::DEFAULT_CONTENT_DEADLINE.as_secs_f64()
    )]
    content_timeout: f64,

    /// Scenario TOML for interaction/timeline capture.
    #[arg(long)]
    scenario: Option<PathBuf>,

    /// Output directory for `--all` gallery artifacts or `--scenario` PNG frames.
    #[arg(long)]
    output_dir: Option<PathBuf>,

    /// Reference backend for FLIP comparison (requires `--all`).
    #[arg(long)]
    reference: Option<CliPreviewBackend>,

    /// Target platform for the `--reference` backend (defaults to `--platform`).
    #[arg(long, value_enum)]
    reference_platform: Option<CliPreviewPlatform>,

    /// Theme package when `--reference` selects Hydrolysis.
    #[arg(long, value_enum)]
    reference_theme: Option<CliHydrolysisPreviewTheme>,

    /// Maximum allowed FLIP mean error for `--reference` comparisons.
    #[arg(long)]
    flip_mean_max: Option<f64>,

    /// Maximum allowed FLIP 95th-percentile error for `--reference` comparisons.
    #[arg(long)]
    flip_p95_max: Option<f64>,

    /// Per-case timeout in seconds when rendering with `--all` (default: 60).
    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = DEFAULT_BATCH_CASE_TIMEOUT.as_secs_f64()
    )]
    case_timeout: f64,

    /// Hardware-encoded MP4 video output path (requires `--scenario`).
    #[arg(long, value_name = "PATH")]
    video: Option<PathBuf>,

    /// Fixed video frame rate in frames per second (default: 60; requires `--video`).
    #[arg(long, value_name = "FPS")]
    fps: Option<u32>,

    /// Capture extended-dynamic-range HDR output (16-bit Display P3 PQ PNGs
    /// and 10-bit PQ HEVC video when `--video` is set).
    #[arg(long)]
    hdr: bool,

    /// Android device serial or AVD name (only with `--platform android`).
    /// Without it the remembered last-used device wins, then an unambiguous
    /// single candidate, then a picker.
    #[arg(short, long)]
    device: Option<String>,

    /// Preview without accessing the network — the same switch as
    /// `cargo build --offline`, and `CARGO_NET_OFFLINE` is honoured the same
    /// way. A declared font missing from the font cache then fails the
    /// preview instead of being fetched.
    #[arg(long)]
    offline: bool,

    /// Project directory path (defaults to current directory).
    #[arg(long, default_value = ".")]
    path: PathBuf,
}

impl Args {
    /// The project directory this command works on — the `test`
    /// subcommand's own `--path` when it runs.
    pub(crate) fn project_dir(&self) -> &Path {
        match &self.command {
            Some(PreviewCommand::Test(test)) => &test.path,
            None => &self.path,
        }
    }

    /// The shared preview arguments — the same shape the MCP `preview` tool
    /// accepts, so `water preview` and `tools/call preview` resolve identically.
    fn preview_args(&self, target: &str) -> PreviewArgs {
        PreviewArgs {
            target: target.to_string(),
            expr: self.expr,
            frame: self.frame.clone(),
            backend: self.backend.clone(),
            theme: self.theme,
            color_scheme: self.color_scheme,
            locale: self.locale.clone(),
            scale: self.scale,
            safe_area: self.safe_area.clone(),
            platform: self.platform,
            device: self.device.clone(),
            content_timeout: Some(self.content_timeout),
            hdr: self.hdr,
        }
    }
}

#[derive(Subcommand, Debug)]
enum PreviewCommand {
    /// Run semantic assertions against a preview.
    Test(PreviewTestArgs),
}

#[derive(ClapArgs, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "clap CLI flags map directly to independent boolean options"
)]
struct PreviewTestArgs {
    /// Preview target: a `#[preview]` function path or a `WaterUI` expression.
    target: Option<String>,

    /// Discover and test every `#[preview]` function in the crate.
    #[arg(long)]
    all: bool,

    /// Treat the target as a `WaterUI` expression returning `impl View`.
    #[arg(long)]
    expr: bool,

    /// Target platform (defaults to the native preview platform).
    #[arg(short, long, value_enum)]
    platform: Option<CliPreviewPlatform>,

    /// Rendering backend (must agree with any Water.toml platform declaration).
    #[arg(long)]
    backend: Option<CliPreviewBackend>,

    /// Theme package for Hydrolysis preview testing.
    #[arg(long, value_enum)]
    theme: Option<CliHydrolysisPreviewTheme>,

    /// Color scheme override (`light` or `dark`).
    #[arg(long, value_enum)]
    color_scheme: Option<CliPreviewColorScheme>,

    /// BCP 47 locale tag override (for example `en-US`, `ar`, `ja-JP`).
    #[arg(long)]
    locale: Option<String>,

    /// Display scale factor applied to the preview test runtime (default: `2.0`).
    #[arg(long)]
    scale: Option<f32>,

    /// Window safe-area inset override (`all`, `vertical,horizontal`, or `top,leading,bottom,trailing`).
    #[arg(long, value_name = "INSETS")]
    safe_area: Option<String>,

    /// Frame size `WIDTHxHEIGHT` (default: `#[preview]` frame or `375x667`).
    #[arg(short, long)]
    frame: Option<String>,

    /// Rust automation body. Receives `app: &mut waterui_testing::SemanticApp`.
    #[arg(long)]
    code: Option<String>,

    /// File containing a Rust automation body.
    #[arg(long)]
    code_file: Option<PathBuf>,

    /// Hardware-encoded MP4 video output path recorded across the test timeline.
    #[arg(long, value_name = "PATH")]
    video: Option<PathBuf>,

    /// Fixed video frame rate in frames per second (default: 60; requires `--video`).
    #[arg(long, value_name = "FPS")]
    fps: Option<u32>,

    /// Capture extended-dynamic-range HDR output (16-bit Display P3 PQ PNGs
    /// and 10-bit PQ HEVC video when `--video` is set).
    #[arg(long)]
    hdr: bool,

    /// Test without accessing the network — the same switch as
    /// `cargo build --offline`, and `CARGO_NET_OFFLINE` is honoured the same
    /// way. A declared font missing from the font cache then fails the
    /// preview instead of being fetched.
    #[arg(long)]
    offline: bool,

    /// Project directory path (defaults to current directory).
    #[arg(long, default_value = ".")]
    path: PathBuf,
}

/// Run the preview command.
///
/// # Errors
/// Returns an error if preview fails.
#[expect(
    clippy::too_many_lines,
    reason = "keeps preview command dispatch in one linear lifecycle"
)]
pub async fn run(shell: &Shell, args: Args) -> Result<()> {
    match args.command {
        Some(PreviewCommand::Test(args)) => {
            return Box::pin(run_preview_test(shell, args)).await;
        }
        None => {}
    }

    if args.all {
        return Box::pin(run_preview_all(shell, args)).await;
    }
    if args.reference.is_some() {
        bail!("`--reference` requires `--all`.");
    }
    if args.flip_mean_max.is_some() || args.flip_p95_max.is_some() {
        bail!("`--flip-mean-max` and `--flip-p95-max` require `--all --reference <backend>`.");
    }

    let Some(target) = args.target.as_deref() else {
        bail!(
            "`water preview` requires a target or `--all`. Use `water preview <target>`, `water preview --all --output-dir <dir>`, or `water preview test`."
        );
    };

    // Canonicalize project path
    let host = waterui_cli::toolchain::Host::current().with_offline(args.offline);
    let project_path = crate::project_path::canonicalize(&args.path)?;

    let crate_name = read_project_crate_name(&project_path).await?;

    // Resolve through the shared `PreviewArgs` contract — the same arguments
    // the MCP `preview` tool takes — against the framework's metadata table.
    let project = Project::open_for_preview_build(&host, &project_path).await?;
    let backends = project.resolved_framework().await?.preview_backends()?;
    let request = args.preview_args(target).resolve_with_backends(
        project.manifest(),
        &crate_name,
        &backends,
    )?;
    if args.device.is_some() && !request.backend().is_hydrolysis_android() {
        bail!("`--device` is supported only with `--platform android`.");
    }
    header!(shell, "Preview: {}", request.target().display_name());

    let kotlin_toolchain =
        request::check_toolchain_for_backend(&host, &project_path, request.backend()).await?;

    // Detect stow for compilation caching
    let stow_path = super::detect_stow_path(shell, &host).await;

    let scenario = load_preview_scenario(
        args.scenario.as_deref(),
        args.output_dir,
        args.video,
        args.fps,
    )
    .await?;

    let backend = request.backend();
    if backend.is_hydrolysis() {
        let platform = backend.platform();
        let android = if platform == waterui_cli::platform::TargetPlatform::Android {
            let spinner = shell.spinner("Scanning for devices...");
            let target = super::select_android_target(
                shell,
                &host,
                waterui_cli::water_dir::device_memory_key(
                    waterui_cli::platform::TargetBackend::Hydrolysis,
                    waterui_cli::platform::TargetPlatform::Android,
                ),
                args.device.as_deref(),
                spinner.as_ref(),
            )
            .await;
            if let Some(pb) = spinner {
                pb.finish_and_clear();
            }
            Some(target?)
        } else {
            None
        };
        let spinner = shell.spinner("Building and rendering with hydrolysis...");
        Box::pin(render_preview_with_hydrolysis(
            HydrolysisPreviewRequest {
                host: &host,
                project_path: &project_path,
                source: request.target().source(),
                theme: request
                    .hydrolysis_theme()
                    .expect("hydrolysis preview theme must be resolved"),
                platform,
                width: request.width(),
                height: request.height(),
                explicit_frame: request.explicit_frame(),
                content_deadline: request.content_deadline(),
                color_scheme: request.color_scheme(),
                locale: request.locale().map(str::to_owned),
                scale: request.scale(),
                safe_area: request.safe_area(),
                hdr: request.hdr(),
                stow_path,
                progress: Some(shell.build_progress()),
            },
            &args.output,
            scenario.as_ref(),
            kotlin_toolchain.as_ref(),
            android,
        ))
        .await?;
        if let Some(s) = spinner {
            s.finish_and_clear();
        }
        report_preview_outputs(shell, &args.output, scenario.as_ref());
        return Ok(());
    }

    if backend.is_apple() {
        let spinner = shell.spinner("Building and rendering with the Apple backend...");
        render_preview_with_apple(
            ApplePreviewRequest {
                host: &host,
                project_path: &project_path,
                platform: backend.platform(),
                source: request.target().source(),
                width: request.width(),
                height: request.height(),
                explicit_frame: request.explicit_frame(),
                content_deadline: request.content_deadline(),
                color_scheme: request.color_scheme(),
                locale: request.locale().map(str::to_owned),
                scale: request.scale(),
                safe_area: request.safe_area(),
                hdr: request.hdr(),
                stow_path,
                progress: Some(shell.build_progress()),
            },
            &args.output,
            scenario.as_ref(),
        )
        .await?;
        if let Some(s) = spinner {
            s.finish_and_clear();
        }
        report_preview_outputs(shell, &args.output, scenario.as_ref());
        return Ok(());
    }

    let spinner = shell.spinner(format!("Building and rendering with {}...", backend.name()));
    Box::pin(render_preview_with_generic(
        GenericPreviewRequest {
            host: &host,
            project_path: &project_path,
            coordinates: backend.coordinates(),
            platform: backend.platform(),
            source: request.target().source(),
            width: request.width(),
            height: request.height(),
            explicit_frame: request.explicit_frame(),
            content_deadline: request.content_deadline(),
            color_scheme: request.color_scheme(),
            locale: request.locale().map(str::to_owned),
            scale: request.scale(),
            safe_area: request.safe_area(),
            hdr: request.hdr(),
            stow_path,
            progress: Some(shell.build_progress()),
        },
        &args.output,
        scenario.as_ref(),
    ))
    .await?;
    if let Some(s) = spinner {
        s.finish_and_clear();
    }
    report_preview_outputs(shell, &args.output, scenario.as_ref());
    Ok(())
}

async fn prepare_batch_for_backend(
    shell: &Shell,
    host: &waterui_cli::toolchain::Host,
    project_path: &Path,
    backend: &ResolvedPreviewBackend,
    hydrolysis_theme: Option<HydrolysisPreviewTheme>,
    stow_path: Option<PathBuf>,
) -> Result<PreparedBatchPreview> {
    if backend.is_hydrolysis() {
        let platform = backend.platform();
        if platform == waterui_cli::platform::TargetPlatform::Android {
            bail!("`water preview --all` does not yet support `--platform android`.");
        }
        let spinner = shell.spinner("Building Hydrolysis batch preview binary...");
        let prepared = Box::pin(prepare_hydrolysis_batch_preview(
            host,
            project_path,
            hydrolysis_theme.expect("hydrolysis preview theme must be resolved"),
            platform,
            stow_path,
            Some(shell.build_progress()),
        ))
        .await;
        if let Some(pb) = spinner {
            pb.finish_and_clear();
        }
        return prepared;
    }

    if backend.is_apple() {
        let spinner = shell.spinner("Building Apple batch preview binary...");
        let prepared = Box::pin(prepare_apple_batch_preview(
            host,
            project_path,
            backend.platform(),
            stow_path,
            Some(shell.build_progress()),
        ))
        .await;
        if let Some(pb) = spinner {
            pb.finish_and_clear();
        }
        return prepared;
    }

    let spinner = shell.spinner(format!(
        "Building {} batch preview binary...",
        backend.name()
    ));
    let prepared = Box::pin(prepare_generic_batch_preview(
        host,
        project_path,
        backend.coordinates(),
        backend.platform(),
        stow_path,
        Some(shell.build_progress()),
    ))
    .await;
    if let Some(pb) = spinner {
        pb.finish_and_clear();
    }
    prepared
}

#[expect(
    clippy::too_many_lines,
    reason = "validates flags, builds primary and optional reference batch binaries, and emits the gallery summary"
)]
async fn run_preview_all(shell: &Shell, args: Args) -> Result<()> {
    if args.target.is_some() {
        bail!("`--all` cannot be combined with a positional preview target.");
    }
    if args.expr {
        bail!("`--all` cannot be combined with `--expr`.");
    }
    if args.scenario.is_some() || args.video.is_some() || args.fps.is_some() {
        bail!("`--all` cannot be combined with `--scenario`, `--video`, or `--fps`.");
    }
    if args.color_scheme.is_some() {
        bail!(
            "`--all` renders every case in both light and dark appearance; omit `--color-scheme`."
        );
    }
    if (args.flip_mean_max.is_some() || args.flip_p95_max.is_some()) && args.reference.is_none() {
        bail!("`--flip-mean-max` and `--flip-p95-max` require `--reference <backend>`.");
    }
    let Some(output_dir) = args.output_dir.as_deref() else {
        bail!("`water preview --all` requires `--output-dir <dir>`.");
    };
    if !args.case_timeout.is_finite() || args.case_timeout <= 0.0 {
        bail!("`--case-timeout` must be a finite positive number of seconds.");
    }

    let host = waterui_cli::toolchain::Host::current().with_offline(args.offline);
    let project_path = crate::project_path::canonicalize(&args.path)?;
    let crate_name = read_project_crate_name(&project_path).await?;
    let project = Project::open_for_preview_build(&host, &project_path).await?;
    let backends = project.resolved_framework().await?.preview_backends()?;

    let primary_request = PreviewArgs {
        target: "all".to_string(),
        expr: true,
        frame: args.frame.clone(),
        backend: args.backend.clone(),
        theme: args.theme,
        color_scheme: None,
        locale: args.locale.clone(),
        scale: args.scale,
        safe_area: args.safe_area.clone(),
        platform: args.platform,
        device: args.device.clone(),
        content_timeout: Some(args.content_timeout),
        hdr: args.hdr,
    }
    .resolve_with_backends(project.manifest(), &crate_name, &backends)?;

    let reference_request = match &args.reference {
        Some(reference_backend) => Some(
            PreviewArgs {
                target: "all".to_string(),
                expr: true,
                frame: args.frame.clone(),
                backend: Some(reference_backend.clone()),
                theme: args.reference_theme.or(args.theme),
                color_scheme: None,
                locale: args.locale.clone(),
                scale: args.scale,
                safe_area: args.safe_area.clone(),
                platform: args.reference_platform.or(args.platform),
                device: None,
                content_timeout: Some(args.content_timeout),
                hdr: args.hdr,
            }
            .resolve_with_backends(project.manifest(), &crate_name, &backends)?,
        ),
        None => None,
    };

    header!(
        shell,
        "Preview gallery: {} ({})",
        crate_name,
        primary_request.backend().name()
    );

    let _ = request::check_toolchain_for_backend(&host, &project_path, primary_request.backend())
        .await?;
    if let Some(ref_req) = &reference_request {
        let _ =
            request::check_toolchain_for_backend(&host, &project_path, ref_req.backend()).await?;
    }

    let stow_path = super::detect_stow_path(shell, &host).await;
    let primary_batch = prepare_batch_for_backend(
        shell,
        &host,
        &project_path,
        primary_request.backend(),
        primary_request.hydrolysis_theme(),
        stow_path.clone(),
    )
    .await?;

    let reference_batch = match &reference_request {
        Some(ref_req) => Some(
            prepare_batch_for_backend(
                shell,
                &host,
                &project_path,
                ref_req.backend(),
                ref_req.hydrolysis_theme(),
                stow_path,
            )
            .await?,
        ),
        None => None,
    };

    let options = BatchGalleryOptions {
        output_dir,
        default_width: primary_request.width(),
        default_height: primary_request.height(),
        explicit_frame: primary_request.explicit_frame(),
        scale: primary_request.scale(),
        locale: primary_request.locale().map(str::to_owned),
        safe_area: primary_request.safe_area(),
        hdr: primary_request.hdr(),
        content_deadline: primary_request.content_deadline(),
        case_timeout: std::time::Duration::from_secs_f64(args.case_timeout),
        flip_limits: ReferenceFlipLimits {
            flip_mean_max: args.flip_mean_max,
            flip_p95_max: args.flip_p95_max,
        },
    };

    let spinner = shell.spinner(format!(
        "Rendering {} preview case(s) (light + dark)...",
        primary_batch.previews().len()
    ));
    let outcome = Box::pin(render_gallery_batch(
        &host,
        &primary_batch,
        reference_batch.as_ref(),
        &options,
    ))
    .await?;
    if let Some(pb) = spinner {
        pb.finish_and_clear();
    }

    let summary = &outcome.report.summary;
    note!(
        shell,
        "Gallery report: {} ({} suites, {} cases, {}/{} stages passed)",
        outcome.paths.report_json.display(),
        summary.total_suites,
        summary.total_cases,
        summary.passed_stages,
        summary.total_stages
    );
    note!(
        shell,
        "HTML gallery: {}",
        outcome.paths.index_html.display()
    );
    if let Some(coverage) = &outcome.report.coverage {
        note!(
            shell,
            "Catalog coverage: {}/{} rendered, {} failed, {} no_case, {} feature_disabled",
            coverage.summary.rendered,
            coverage.summary.total,
            coverage.summary.failed,
            coverage.summary.no_case,
            coverage.summary.feature_disabled
        );
    }
    if !outcome.report.passed() {
        bail!(
            "preview gallery had {} failed stage(s); inspect {}",
            summary.failed_stages,
            outcome.paths.report_json.display()
        );
    }
    success!(
        shell,
        "Preview gallery saved to {}",
        outcome.paths.root.display()
    );
    Ok(())
}

fn report_preview_outputs(shell: &Shell, output: &Path, scenario: Option<&PreviewScenario>) {
    if let Some(scenario) = scenario {
        if let Some(output_dir) = scenario.output_dir() {
            success!(shell, "Preview frames saved to {}", output_dir.display());
        }
        if let Some(video) = scenario.video() {
            success!(
                shell,
                "Preview video saved to {}",
                video.output_path().display()
            );
        }
    } else {
        success!(shell, "Preview saved to {}", output.display());
    }
}

fn resolve_video_options(
    video: Option<PathBuf>,
    fps: Option<u32>,
) -> Result<Option<PreviewVideoOptions>> {
    match (video, fps) {
        (None, Some(_)) => bail!("`--fps` requires `--video`."),
        (None, None) => Ok(None),
        (Some(path), fps) => {
            PreviewVideoOptions::new(path, fps.unwrap_or(DEFAULT_VIDEO_FPS)).map(Some)
        }
    }
}

#[derive(Debug, Deserialize)]
struct ScenarioFile {
    #[serde(default)]
    captures_ms: Vec<u64>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    events: Vec<ScenarioEventFile>,
}

#[derive(Debug, Deserialize)]
struct ScenarioEventFile {
    at_ms: u64,
    kind: String,
    x: Option<f32>,
    y: Option<f32>,
    button: Option<String>,
    dx: Option<f32>,
    dy: Option<f32>,
    is_line_delta: Option<bool>,
}

async fn load_preview_scenario(
    scenario_path: Option<&Path>,
    output_dir: Option<PathBuf>,
    video: Option<PathBuf>,
    fps: Option<u32>,
) -> Result<Option<PreviewScenario>> {
    let video = resolve_video_options(video, fps)?;
    let Some(scenario_path) = scenario_path else {
        if output_dir.is_some() {
            bail!("`--output-dir` requires `--scenario`.");
        }
        if video.is_some() {
            bail!("`--video` requires `--scenario`.");
        }
        return Ok(None);
    };
    if output_dir.is_none() && video.is_none() {
        bail!("`--scenario` requires `--output-dir` and/or `--video`.");
    }
    let source = smol::fs::read_to_string(scenario_path).await?;
    parse_preview_scenario_toml(&source, output_dir, video).map(Some)
}

fn parse_preview_scenario_toml(
    source: &str,
    output_dir: Option<PathBuf>,
    video: Option<PreviewVideoOptions>,
) -> Result<PreviewScenario> {
    let mut scenario: ScenarioFile = toml::from_str(source)?;
    if output_dir.is_some() && scenario.captures_ms.is_empty() {
        bail!("Preview scenario with `--output-dir` must contain at least one capture timestamp.");
    }
    scenario.captures_ms.sort_unstable();
    let capture_count = scenario.captures_ms.len();
    scenario.captures_ms.dedup();
    if scenario.captures_ms.len() != capture_count {
        bail!("Preview scenario capture timestamps must be unique.");
    }
    let mut events = scenario
        .events
        .iter()
        .map(parse_scenario_event)
        .collect::<Result<Vec<_>>>()?;
    events.sort_by_key(PreviewScenarioEvent::at_ms);
    if output_dir.is_none()
        && scenario.duration_ms.is_none()
        && scenario.captures_ms.is_empty()
        && events.is_empty()
    {
        bail!(
            "Preview video scenario must specify `duration_ms`, `captures_ms`, or at least one event."
        );
    }
    Ok(PreviewScenario::new(
        scenario.captures_ms,
        events,
        output_dir,
        scenario.duration_ms,
        video,
    ))
}

fn parse_scenario_event(event: &ScenarioEventFile) -> Result<PreviewScenarioEvent> {
    let kind = match event.kind.as_str() {
        "pointer_move" | "hover" => PreviewEventKind::PointerMove,
        "pointer_down" => PreviewEventKind::PointerDown,
        "pointer_up" => PreviewEventKind::PointerUp,
        "pointer_cancel" => PreviewEventKind::PointerCancel,
        "scroll" | "wheel" => PreviewEventKind::Scroll,
        other => {
            bail!("unsupported preview scenario event kind `{other}`");
        }
    };
    let button = event
        .button
        .as_deref()
        .map(|button| match button {
            "primary" => Ok(PreviewPointerButton::Primary),
            "secondary" => Ok(PreviewPointerButton::Secondary),
            "middle" => Ok(PreviewPointerButton::Middle),
            other => {
                bail!("unsupported preview pointer button `{other}`");
            }
        })
        .transpose()?
        .unwrap_or_default();
    let needs_point = !matches!(kind, PreviewEventKind::PointerCancel);
    let x = match event.x {
        Some(x) => x,
        None if needs_point => {
            bail!("preview scenario event requires x coordinate");
        }
        None => 0.0,
    };
    let y = match event.y {
        Some(y) => y,
        None if needs_point => {
            bail!("preview scenario event requires y coordinate");
        }
        None => 0.0,
    };
    let dx = event.dx.unwrap_or(0.0);
    let dy = event.dy.unwrap_or(0.0);
    if matches!(kind, PreviewEventKind::Scroll)
        && dx.abs() <= f32::EPSILON
        && dy.abs() <= f32::EPSILON
    {
        bail!("preview scroll event requires non-zero dx or dy");
    }
    Ok(PreviewScenarioEvent::new(event.at_ms, kind, x, y)
        .with_button(button)
        .with_scroll_delta(dx, dy, event.is_line_delta.unwrap_or(false)))
}

#[expect(
    clippy::too_many_arguments,
    reason = "forwards discovery options for the resolved preview backend"
)]
async fn resolve_test_targets(
    host: &waterui_cli::toolchain::Host,
    project_path: &Path,
    crate_name: &str,
    args: &PreviewTestArgs,
    backend: &ResolvedPreviewBackend,
    hydrolysis_theme: Option<HydrolysisPreviewTheme>,
    stow_path: Option<&Path>,
    progress: Option<&BuildProgress>,
) -> Result<Vec<(PreviewTarget, Option<(f32, f32)>)>> {
    match (args.all, args.target.as_deref()) {
        (true, Some(_)) => {
            bail!("`--all` cannot be combined with an explicit preview target.");
        }
        (true, None) if args.expr => {
            bail!("`--all` cannot be combined with `--expr`.");
        }
        (true, None) => {
            discover_preview_targets(
                host,
                project_path,
                crate_name,
                backend,
                hydrolysis_theme,
                stow_path,
                progress,
            )
            .await
        }
        (false, Some(target)) => {
            if args.expr {
                Ok(vec![(
                    PreviewTarget::Expression {
                        expression: target.to_string(),
                    },
                    None,
                )])
            } else {
                Ok(vec![(
                    request::resolve_preview_target(crate_name, target, false),
                    None,
                )])
            }
        }
        (false, None) => {
            bail!("preview test requires a target or `--all`.");
        }
    }
}

/// Probe-build the project through its resolved preview backend and read the
/// `waterui_meta_preview_*` `.wmeta` records off the app library the build
/// produced.
async fn discover_preview_targets(
    host: &waterui_cli::toolchain::Host,
    project_path: &Path,
    crate_name: &str,
    backend: &ResolvedPreviewBackend,
    hydrolysis_theme: Option<HydrolysisPreviewTheme>,
    stow_path: Option<&Path>,
    progress: Option<&BuildProgress>,
) -> Result<Vec<(PreviewTarget, Option<(f32, f32)>)>> {
    let records = if backend.is_hydrolysis() {
        discover_hydrolysis_previews(
            host,
            project_path,
            hydrolysis_theme.expect("hydrolysis preview theme must be resolved"),
            backend.platform(),
            stow_path.map(Path::to_path_buf),
            progress.cloned(),
        )
        .await?
    } else if backend.is_apple() {
        discover_apple_previews(
            host,
            project_path,
            backend.platform(),
            stow_path.map(Path::to_path_buf),
            progress.cloned(),
        )
        .await?
    } else {
        discover_generic_previews(
            host,
            project_path,
            backend.coordinates(),
            backend.platform(),
            stow_path.map(Path::to_path_buf),
            progress.cloned(),
        )
        .await?
    };
    let normalized_crate = crate_name.replace('-', "_");
    let found: Vec<_> = records
        .into_iter()
        .filter(|record| record.crate_name() == normalized_crate)
        .collect();
    if found.is_empty() {
        bail!("no `#[preview]` `.wmeta` records found in {project_path:?}");
    }
    Ok(found
        .into_iter()
        .map(|record| {
            let frame_size = record.frame_size();
            (
                PreviewTarget::Function {
                    function_path: record.crate_relative_path(),
                    symbol: record.symbol().to_string(),
                },
                frame_size,
            )
        })
        .collect())
}

async fn load_automation_body(
    code: Option<&str>,
    code_file: Option<&Path>,
    default_body: &str,
    command_name: &str,
) -> Result<String> {
    match (code, code_file) {
        (Some(_), Some(_)) => {
            bail!("{command_name} accepts either `--code` or `--code-file`, not both.");
        }
        (Some(code), None) => Ok(code.to_string()),
        (None, Some(path)) => smol::fs::read_to_string(path).await.map_err(Into::into),
        (None, None) => Ok(default_body.to_string()),
    }
}

fn emit_child_output(shell: &Shell, output: &str) {
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        note!(shell, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use waterui_cli::project::Manifest;

    fn project_manifest() -> Manifest {
        Manifest::parse("[package]\nname = 'Demo'\nbundle_identifier = 'dev.example.demo'\n[platforms.linux]\nbackend = 'hydrolysis'").unwrap()
    }

    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct PreviewCommandLine {
        #[command(flatten)]
        args: Args,
    }

    fn parse(args: &[&str]) -> Args {
        PreviewCommandLine::try_parse_from(args)
            .expect("args parse")
            .args
    }

    /// This host's desktop preview platform label — a resolved `--platform`
    /// must name the host OS, so tests substitute it rather than hardcoding
    /// one.
    fn host_platform_name() -> &'static str {
        match std::env::consts::OS {
            "macos" | "linux" | "windows" => std::env::consts::OS,
            other => panic!("test host {other} has no native preview platform"),
        }
    }

    #[test]
    fn cli_and_mcp_args_resolve_to_the_same_request() {
        // `water preview --expr --frame 800x600 --backend hydrolysis --theme
        // material3 --platform <host> 'text("hi")'` and the equivalent MCP
        // `preview` call must produce the identical render request.
        let platform = host_platform_name();
        let cli_args = parse(&[
            "preview",
            "text(\"hi\")",
            "--expr",
            "--frame",
            "800x600",
            "--backend",
            "hydrolysis",
            "--theme",
            "material3",
            "--platform",
            platform,
        ]);
        let cli_request = cli_args
            .preview_args(cli_args.target.as_deref().expect("target"))
            .resolve(&project_manifest(), "demo_app")
            .expect("cli resolve");

        let mcp_args: PreviewArgs = serde_json::from_value(serde_json::json!({
            "target": "text(\"hi\")",
            "expr": true,
            "frame": "800x600",
            "backend": "hydrolysis",
            "theme": "material3",
            "platform": platform,
        }))
        .expect("mcp args parse");
        let mcp_request = mcp_args
            .resolve(&project_manifest(), "demo_app")
            .expect("mcp resolve");

        assert_eq!(cli_request, mcp_request);
    }

    #[test]
    fn cli_and_mcp_defaults_resolve_to_the_same_request() {
        let platform = host_platform_name();
        let cli_args = parse(&["preview", "views::home", "--platform", platform]);
        let cli_request = cli_args
            .preview_args(cli_args.target.as_deref().expect("target"))
            .resolve(&project_manifest(), "demo_app")
            .expect("cli resolve");

        let mcp_args: PreviewArgs = serde_json::from_value(serde_json::json!({
            "target": "views::home",
            "platform": platform,
        }))
        .expect("mcp args parse");
        let mcp_request = mcp_args
            .resolve(&project_manifest(), "demo_app")
            .expect("mcp resolve");

        assert_eq!(cli_request, mcp_request);
    }

    #[test]
    fn rejects_non_positive_frame_values() {
        assert!(request::parse_frame("0x100").is_err());
        assert!(request::parse_frame("-1x100").is_err());
        assert!(request::parse_frame("100x0").is_err());
        assert!(request::parse_frame("100x-1").is_err());
    }

    #[test]
    fn rejects_non_finite_frame_values() {
        assert!(request::parse_frame("NaNx100").is_err());
        assert!(request::parse_frame("100xinf").is_err());
    }

    #[test]
    fn resolves_plain_path_as_preview_function() {
        let target = request::resolve_preview_target("my-crate", "dashboard::card", false);
        let PreviewTarget::Function {
            function_path,
            symbol,
        } = target
        else {
            panic!("expected function target");
        };
        assert_eq!(function_path, "dashboard::card");
        assert_eq!(symbol, "waterui_preview_my_crate::dashboard::card");
    }

    #[test]
    fn resolves_expression_syntax_as_expression_preview() {
        let target = request::resolve_preview_target("my-crate", "button(\"Save\")", false);
        let PreviewTarget::Expression { expression } = target else {
            panic!("expected expression target");
        };
        assert_eq!(expression, "button(\"Save\")");
    }

    #[test]
    fn expr_flag_forces_identifier_as_expression_preview() {
        let target = request::resolve_preview_target("my-crate", "main_view", true);
        let PreviewTarget::Expression { expression } = target else {
            panic!("expected expression target");
        };
        assert_eq!(expression, "main_view");
    }

    #[test]
    fn hydrolysis_preview_theme_defaults_to_material3() {
        let backends = waterui_cli::framework::default_preview_backends();
        let backend = ResolvedPreviewBackend::new(
            backends["hydrolysis"].clone(),
            waterui_cli::platform::TargetPlatform::Linux,
        );
        let result = request::resolve_hydrolysis_preview_theme(&backend, None);
        assert_eq!(result.unwrap(), Some(HydrolysisPreviewTheme::Material3));
    }

    #[test]
    fn rejects_theme_for_non_hydrolysis_preview() {
        let backends = waterui_cli::framework::default_preview_backends();
        let backend = ResolvedPreviewBackend::new(
            backends["apple"].clone(),
            waterui_cli::platform::TargetPlatform::MacCatalyst,
        );
        let result = request::resolve_hydrolysis_preview_theme(
            &backend,
            Some(CliHydrolysisPreviewTheme::Material3),
        );
        assert!(result.is_err());
    }

    #[test]
    fn cli_and_mcp_glass_dark_args_resolve_to_the_same_request() {
        use waterui_cli::preview::PreviewColorScheme;

        let platform = host_platform_name();
        let cli_args = parse(&[
            "preview",
            "views::button_glass",
            "--frame",
            "220x80",
            "--backend",
            "hydrolysis",
            "--theme",
            "glass",
            "--color-scheme",
            "dark",
            "--scale",
            "2.0",
            "--platform",
            platform,
        ]);
        let cli_request = cli_args
            .preview_args(cli_args.target.as_deref().expect("target"))
            .resolve(&project_manifest(), "demo_app")
            .expect("cli resolve");

        let mcp_args: PreviewArgs = serde_json::from_value(serde_json::json!({
            "target": "views::button_glass",
            "frame": "220x80",
            "backend": "hydrolysis",
            "theme": "glass",
            "color_scheme": "dark",
            "scale": 2.0,
            "platform": platform,
        }))
        .expect("mcp args parse");
        let mcp_request = mcp_args
            .resolve(&project_manifest(), "demo_app")
            .expect("mcp resolve");

        assert_eq!(cli_request, mcp_request);
        assert_eq!(
            cli_request.hydrolysis_theme(),
            Some(HydrolysisPreviewTheme::Glass)
        );
        assert_eq!(cli_request.color_scheme(), Some(PreviewColorScheme::Dark));
        assert!((cli_request.scale() - 2.0).abs() < f32::EPSILON);
    }

    #[test]
    fn cli_and_mcp_args_resolve_locale_and_safe_area_identically() {
        use waterui_cli::preview::{PreviewEdgeInsets, PreviewTarget};

        let platform = match std::env::consts::OS {
            "macos" => "macos",
            "linux" => "linux",
            "windows" => "windows",
            other => panic!("test host {other} has no native preview platform"),
        };
        let cli_args = parse(&[
            "preview",
            "views::rtl_card",
            "--backend",
            "hydrolysis",
            "--platform",
            platform,
            "--locale",
            "ar",
            "--safe-area",
            "44,12,34,8",
        ]);
        let cli_request = cli_args
            .preview_args(cli_args.target.as_deref().expect("target"))
            .resolve(&project_manifest(), "demo_app")
            .expect("cli resolve");

        let mcp_args: PreviewArgs = serde_json::from_value(serde_json::json!({
            "target": "views::rtl_card",
            "backend": "hydrolysis",
            "platform": platform,
            "locale": "ar",
            "safe_area": "44,12,34,8",
        }))
        .expect("mcp args parse");
        let mcp_request = mcp_args
            .resolve(&project_manifest(), "demo_app")
            .expect("mcp resolve");

        assert_eq!(cli_request, mcp_request);
        assert_eq!(
            cli_request.target(),
            &PreviewTarget::Function {
                function_path: "views::rtl_card".to_string(),
                symbol: "waterui_preview_demo_app::views::rtl_card".to_string(),
            }
        );
        assert_eq!(cli_request.locale(), Some("ar"));
        assert_eq!(
            cli_request.safe_area(),
            Some(PreviewEdgeInsets::new(44.0, 12.0, 34.0, 8.0))
        );
    }

    #[test]
    fn parses_video_and_fps_flags_for_preview_and_preview_test() {
        let args = parse(&[
            "preview",
            "views::home",
            "--scenario",
            "scenario.toml",
            "--video",
            "out.mp4",
            "--fps",
            "30",
            "--hdr",
        ]);
        assert_eq!(args.scenario, Some(PathBuf::from("scenario.toml")));
        assert_eq!(args.video, Some(PathBuf::from("out.mp4")));
        assert_eq!(args.fps, Some(30));
        assert!(args.hdr);

        let test_args = parse(&[
            "preview",
            "test",
            "views::home",
            "--video",
            "test.mp4",
            "--fps",
            "60",
            "--hdr",
        ]);
        let Some(PreviewCommand::Test(test)) = test_args.command else {
            panic!("expected test subcommand");
        };
        assert_eq!(test.video, Some(PathBuf::from("test.mp4")));
        assert_eq!(test.fps, Some(60));
        assert!(test.hdr);
    }

    #[test]
    fn cli_and_mcp_hdr_args_resolve_to_the_same_request() {
        let platform = host_platform_name();
        let cli_args = parse(&[
            "preview",
            "views::hdr_glass",
            "--backend",
            "hydrolysis",
            "--platform",
            platform,
            "--hdr",
        ]);
        let cli_request = cli_args
            .preview_args(cli_args.target.as_deref().expect("target"))
            .resolve(&project_manifest(), "demo_app")
            .expect("cli hdr resolve");
        let mcp_args: PreviewArgs = serde_json::from_value(serde_json::json!({
            "target": "views::hdr_glass",
            "backend": "hydrolysis",
            "platform": platform,
            "hdr": true,
        }))
        .expect("mcp hdr args parse");
        let mcp_request = mcp_args
            .resolve(&project_manifest(), "demo_app")
            .expect("mcp hdr resolve");
        assert_eq!(cli_request, mcp_request);
        assert!(cli_request.hdr());
    }

    #[test]
    fn resolves_and_validates_video_options() {
        let defaulted = resolve_video_options(Some(PathBuf::from("a.mp4")), None)
            .expect("default fps")
            .expect("some video");
        assert_eq!(defaulted.fps(), DEFAULT_VIDEO_FPS);
        assert!(resolve_video_options(None, Some(60)).is_err());
        assert!(resolve_video_options(Some(PathBuf::from("a.mp4")), Some(0)).is_err());
    }

    #[test]
    fn parses_video_only_scenario_toml_with_duration_ms() {
        let video = PreviewVideoOptions::new(PathBuf::from("clip.mp4"), 60).expect("valid video");
        let scenario = parse_preview_scenario_toml(
            "duration_ms = 500\n[[events]]\nat_ms = 100\nkind = 'pointer_down'\nx = 50.0\ny = 50.0\n",
            None,
            Some(video),
        )
        .expect("video-only scenario parses");
        assert_eq!(scenario.duration_ms(), Some(500));
        assert_eq!(scenario.captures_ms(), [0_u64; 0]);
        assert_eq!(scenario.events().len(), 1);
        assert!(scenario.output_dir().is_none());
        assert!(scenario.video().is_some());

        assert!(
            parse_preview_scenario_toml(
                "",
                None,
                Some(PreviewVideoOptions::new("a.mp4".into(), 60).unwrap())
            )
            .is_err(),
            "empty video scenario without duration_ms/captures_ms/events must fail"
        );
    }
}
