//! `water run` command implementation.

use std::path::{Path, PathBuf};

use clap::{Args as ClapArgs, ValueEnum};
use eyre::{Context as _, Result, bail};
use futures_util::StreamExt;

#[cfg(target_os = "macos")]
use jiff::Timestamp;
#[cfg(target_os = "macos")]
use waterui_cli::device::Crash;

use super::{TargetBackend, detect_stow_path};
use crate::shell::Shell;
use crate::{error, header, line, note, success, warn};
use waterui_cli::toolchain_checks;
use waterui_cli::{
    android::device::{AndroidDevice, AndroidEmulator, AndroidTarget},
    apple::{
        device::AppleSimulator,
        physical::ApplePhysicalDevice,
        platform::{build_rust_lib, package_apple},
        toolchain::AppleSdk,
    },
    build::{BuildOptions, BuildProfile, BuildProgress},
    device::{Artifact, CrashCause, Device, DeviceEvent, Local, LogLevel, RunOptions, Running},
    gtk4::platform::{build_gtk4, package_gtk4},
    hydrolysis::{
        android::{self as hydrolysis_android, HydrolysisAndroidPainter},
        platform::{
            HydrolysisWebDevServer, build_hydrolysis, package_hydrolysis,
            prepare_hydrolysis_web_dev_site,
        },
    },
    platform::{PackageOptions, TargetPlatform as LibTargetPlatform},
    project::{ManagedBackends, Project},
    web,
    winui::platform::{build_winui, package_winui},
};

#[cfg(target_os = "macos")]
use waterui_cli::debug;

#[cfg(target_os = "macos")]
struct CrashReportContext {
    host: waterui_cli::toolchain::Host,
    started_at: Timestamp,
    device_identifier: String,
    bundle_id: String,
    process_name: String,
}

#[cfg(target_os = "macos")]
impl CrashReportContext {
    fn for_bundle(
        host: waterui_cli::toolchain::Host,
        bundle_id: String,
        process_name: String,
    ) -> Result<Self> {
        let device_identifier =
            whoami::hostname().map_err(|e| eyre::eyre!("Failed to determine hostname: {e}"))?;
        Ok(Self {
            host,
            started_at: Timestamp::now(),
            device_identifier,
            bundle_id,
            process_name,
        })
    }

    fn try_new(
        project: &Project,
        platform: TargetPlatform,
        backend: TargetBackend,
    ) -> Result<Option<Self>> {
        if platform != TargetPlatform::Macos || backend != TargetBackend::Apple {
            return Ok(None);
        }

        // A crash report is filed under the executable's name, which is the
        // product name — the same one the bundle is built under.
        let process_name = waterui_cli::apple::backend::apple_product_name(project)?.to_string();
        Self::for_bundle(
            project.host().clone(),
            project.bundle_identifier().to_string(),
            process_name,
        )
        .map(Some)
    }

    fn refresh_start(&mut self) {
        self.started_at = Timestamp::now();
    }
}

#[cfg(target_os = "macos")]
async fn find_latest_ips_report(ctx: &CrashReportContext) -> Option<debug::CrashReport> {
    debug::find_macos_ips_crash_report_since(
        &ctx.host,
        "macOS",
        &ctx.device_identifier,
        &ctx.bundle_id,
        &ctx.process_name,
        None,
        ctx.started_at,
    )
    .await
}

struct RunContext {
    project: Project,
    platform: TargetPlatform,
    backend: TargetBackend,
}

struct DeviceSelection {
    device: SelectedDevice,
    needs_launch: bool,
}

struct BuildPlan {
    lib_platform: LibTargetPlatform,
    android_abi: Option<waterui_cli::android::platform::AndroidAbi>,
}

/// Target platform for running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TargetPlatform {
    /// iOS Simulator.
    Ios,
    /// Android.
    Android,
    /// macOS (current machine).
    Macos,
    /// Linux (native desktop).
    Linux,
    /// Windows (native desktop).
    Windows,
    /// Web (WASM + WebGPU in browser).
    Web,
}

impl TargetPlatform {
    /// The desktop OS this platform runs natively on the host, if it is one.
    ///
    /// Device, web and embedded platforms carry their own target triples;
    /// the desktop platforms resolve `Triple::host()` and only make sense on
    /// the OS they name.
    const fn desktop_os(self) -> Option<&'static str> {
        match self {
            Self::Macos => Some("macos"),
            Self::Linux => Some("linux"),
            Self::Windows => Some("windows"),
            _ => None,
        }
    }
}

/// Arguments for the run command.
#[derive(ClapArgs)]
// CLI flag structs collect booleans by nature; each flag is a documented
// `--flag`, not structural state.
#[expect(
    clippy::struct_excessive_bools,
    reason = "every boolean is a documented --flag, not structural state — the shape follows the CLI surface"
)]
pub struct Args {
    #[command(flatten)]
    features: super::FeatureArgs,

    /// Target platform to run on.
    /// Defaults to the host platform when omitted.
    #[arg(short, long, value_enum)]
    platform: Option<TargetPlatform>,

    /// Backend to use (must agree with any Water.toml platform declaration).
    /// Example: `--platform linux --backend hydrolysis`.
    #[arg(short, long, value_enum)]
    backend: Option<TargetBackend>,

    /// Widget theme the Hydrolysis app runs with (material3, glass).
    /// Only valid with `--backend hydrolysis`; `[hydrolysis] theme` in
    /// `Water.toml` is the project default when omitted.
    #[arg(long, value_enum)]
    theme: Option<waterui_cli::backend::HydrolysisTheme>,

    /// Android painter the Hydrolysis host draws with (gpu, cpu, hwui).
    /// Only valid with `--platform android --backend hydrolysis`; the
    /// `[hydrolysis] painter` table in `Water.toml` is the project
    /// default when omitted.
    #[arg(long, value_enum)]
    painter: Option<HydrolysisAndroidPainter>,

    /// Device identifier: an iOS device name, identifier or UDID, an
    /// Android device serial or an AVD name. Without it the remembered
    /// last-used device wins, then an unambiguous single candidate, then a
    /// picker.
    #[arg(short, long)]
    device: Option<String>,

    /// Run an existing packaged application artifact (`.app`, `.apk`, or
    /// standalone executable) without building or packaging.
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with_all = [
            "path",
            "features",
            "backend",
            "theme",
            "painter",
            "tui",
            "release",
            "profiling",
            "debug",
            "no_dev_server",
            "offline",
            "yes",
        ]
    )]
    artifact: Option<PathBuf>,

    /// Project directory path (defaults to current directory).
    #[arg(long)]
    path: Option<PathBuf>,

    /// Minimum log level to display (error, warn, info, debug, verbose).
    /// Streams device logs at or above this level and has the application log
    /// at it, so `debug` shows its `tracing::debug!` output.
    #[arg(long, value_enum)]
    logs: Option<CliLogLevel>,

    /// Include all native platform logs (`NSLog`, `print`, etc.), not just `WaterUI` logs.
    /// This is noisy but useful for debugging native code issues.
    #[arg(long)]
    native_logs: bool,

    /// Export a named environment variable into the launched application,
    /// resolved from this shell's environment. Repeatable. On Android the
    /// values travel the app's private launch-environment handoff over the
    /// device shell's stdin — never an `am` argument; other platforms keep
    /// their own launch channels.
    #[arg(long = "env", value_name = "NAME")]
    env: Vec<String>,

    /// Run the app in this terminal with the experimental TUI backend.
    ///
    /// The terminal becomes the application surface: `water` hands the TTY to
    /// the built launcher binary, so device and log streaming flags do not
    /// apply. The backend is pinned to a fixed `water-rs/tui-backend` revision; set
    /// `WATERUI_TUI_PATH` to a local checkout when developing the backend.
    #[arg(
        long,
        conflicts_with_all = ["platform", "backend", "device", "logs", "native_logs"]
    )]
    tui: bool,

    /// Build in release mode (optimized). The web dev server never runs in a
    /// release build: `include_web!` renders the staged bundle instead.
    #[arg(long)]
    release: bool,

    /// Build for profiling: full release optimization with debug info and
    /// symbols kept so a profiler can symbolicate the recording.
    #[arg(long, conflicts_with = "release")]
    profiling: bool,

    /// Build fully unoptimized, skipping the light optimization `water run`
    /// applies by default to backends whose per-frame cost is high.
    #[arg(long, conflicts_with_all = ["release", "profiling"])]
    debug: bool,

    /// Do not start the frontend dev server for `include_web!` mounts; the
    /// debug build renders the staged bundle, packaged as `water package`
    /// does.
    #[arg(long)]
    no_dev_server: bool,

    /// Run without accessing the network — the same switch as
    /// `cargo build --offline`, and `CARGO_NET_OFFLINE` is honoured the same
    /// way. A declared font missing from the font cache then fails the run
    /// instead of being fetched.
    #[arg(long)]
    offline: bool,

    /// Skip the confirmation prompt required by experimental backends
    /// (needed in non-interactive environments).
    #[arg(short = 'y', long)]
    yes: bool,

    /// Arguments forwarded to the launched application after `--`.
    #[arg(last = true, value_name = "ARG")]
    arguments: Vec<String>,
}

// `Debug` prints the declaration count only: a raw `--env` token is
// unvalidated at this point and may still be a legacy `NAME=secret`
// assignment — echoing it here would leak the secret into diagnostics.
impl std::fmt::Debug for Args {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Args")
            .field("features", &self.features)
            .field("platform", &self.platform)
            .field("backend", &self.backend)
            .field("theme", &self.theme)
            .field("painter", &self.painter)
            .field("device", &self.device)
            .field("artifact", &self.artifact)
            .field("path", &self.path)
            .field("logs", &self.logs)
            .field("native_logs", &self.native_logs)
            .field("env_declarations", &self.env.len())
            .field("tui", &self.tui)
            .field("release", &self.release)
            .field("profiling", &self.profiling)
            .field("debug", &self.debug)
            .field("no_dev_server", &self.no_dev_server)
            .field("offline", &self.offline)
            .field("yes", &self.yes)
            .field("args_count", &self.arguments.len())
            .finish()
    }
}

impl Args {
    /// The project directory this command works on, or `None` when running a
    /// prebuilt `--artifact`.
    pub(crate) fn project_dir(&self) -> Option<&std::path::Path> {
        if self.artifact.is_some() {
            None
        } else {
            Some(self.project_path())
        }
    }

    fn project_path(&self) -> &std::path::Path {
        self.path
            .as_deref()
            .unwrap_or_else(|| std::path::Path::new("."))
    }
}

/// Log level for filtering device logs (CLI argument wrapper).
#[derive(Debug, Clone, Copy, ValueEnum, Default)]
pub enum CliLogLevel {
    /// Only errors
    Error,
    /// Warnings and errors
    Warn,
    /// Info, warnings, and errors
    #[default]
    Info,
    /// Debug and above
    Debug,
    /// All logs including verbose
    Verbose,
}

impl From<CliLogLevel> for LogLevel {
    fn from(level: CliLogLevel) -> Self {
        match level {
            CliLogLevel::Error => Self::Error,
            CliLogLevel::Warn => Self::Warn,
            CliLogLevel::Info => Self::Info,
            CliLogLevel::Debug => Self::Debug,
            CliLogLevel::Verbose => Self::Verbose,
        }
    }
}

/// The managed native backends a run on `platform` and `backend` needs
/// opened.
///
/// `--platform ios` covers both the physical device and the simulator; the
/// device that decides between them is selected only after the project is
/// open, and both build with the same Apple project. Hydrolysis on Android
/// and iOS opens nothing: its runtime is the managed launcher crate
/// `ensure_generated_backend` produces.
const fn managed_backends(platform: TargetPlatform, backend: TargetBackend) -> ManagedBackends {
    ManagedBackends::for_target(lib_platform(platform), backend.lib_backend())
}

const fn lib_platform(platform: TargetPlatform) -> LibTargetPlatform {
    match platform {
        TargetPlatform::Ios => LibTargetPlatform::IOS,
        TargetPlatform::Macos => LibTargetPlatform::MacOS,
        TargetPlatform::Android => LibTargetPlatform::Android,
        TargetPlatform::Linux => LibTargetPlatform::Linux,
        TargetPlatform::Windows => LibTargetPlatform::Windows,
        TargetPlatform::Web => LibTargetPlatform::Web,
    }
}

const fn resolve_platform(platform_override: Option<TargetPlatform>) -> TargetPlatform {
    if let Some(platform) = platform_override {
        return platform;
    }

    #[cfg(target_os = "macos")]
    {
        TargetPlatform::Macos
    }
    #[cfg(target_os = "linux")]
    {
        TargetPlatform::Linux
    }
    #[cfg(target_os = "windows")]
    {
        TargetPlatform::Windows
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        panic!(
            "`water run` could not determine a default platform for this host. Please pass --platform explicitly."
        );
    }
}

/// Run the run command.
///
/// `interrupts` is the process's Ctrl-C channel: the supervised run owns
/// its shutdown through [`Running::supervise`], and the non-supervised web
/// dev-server path races it so an interrupt ends it the way the
/// command-level cancel used to.
pub async fn run(shell: &Shell, args: Args, interrupts: smol::channel::Receiver<()>) -> Result<()> {
    if args.tui {
        return Box::pin(crate::until_interrupt(
            Box::pin(run_tui_app(shell, args)),
            &interrupts,
        ))
        .await
        .map(|_| ());
    }

    let launch = Box::pin(async {
        if let Some(artifact_path) = args.artifact.as_deref() {
            return Box::pin(prepare_artifact_run(shell, &args, artifact_path))
                .await
                .map(Some);
        }

        let Some(context) = Box::pin(prepare_run_context(shell, &args)).await? else {
            return Ok(None);
        };
        print_run_header(shell, &context);

        if context.platform == TargetPlatform::Web {
            check_run_toolchain(
                shell,
                context.project.host(),
                context.project.root(),
                context.platform,
                context.backend,
                None,
            )
            .await?;
            run_web_app(shell, &context.project, &args.features).await?;
            return Ok(None);
        }

        let (selection, kotlin_toolchain) = Box::pin(prepare_device_and_toolchain(
            shell,
            &context,
            args.device.as_deref(),
        ))
        .await?;
        let config = build_run_config(shell, &args, &context.project, context.backend).await?;

        #[cfg(target_os = "macos")]
        let crash_ctx = match CrashReportContext::try_new(
            &context.project,
            context.platform,
            context.backend,
        ) {
            Ok(ctx) => ctx,
            Err(e) => {
                warn!(shell, "Crash report augmentation disabled: {e}");
                None
            }
        };

        // The dev-server guard is held for the app's whole run. Cancelling
        // this future drops it and the app's monitor acknowledges the kill.
        let (running, dev_server) = Box::pin(build_and_run(
            shell,
            &context.project.with_std_output(shell.is_interactive()),
            context.platform,
            context.backend,
            selection,
            config,
            kotlin_toolchain.as_ref(),
        ))
        .await?;
        Ok(Some(RunReady {
            log_label: backend_name(context.backend),
            host: context.project.host().clone(),
            running,
            dev_server,
            #[cfg(target_os = "macos")]
            crash_ctx,
        }))
    });

    let Some(Some(RunReady {
        log_label,
        host,
        running,
        dev_server: _dev_server,
        #[cfg(target_os = "macos")]
        mut crash_ctx,
    })) = crate::until_interrupt(launch, &interrupts).await?
    else {
        return Ok(());
    };

    line!(shell);
    note!(shell, "Press Ctrl+C to stop the application");
    line!(shell);

    // Stream device events
    #[cfg(target_os = "macos")]
    stream_running_events(shell, &host, running, interrupts, log_label, &mut crash_ctx).await?;
    #[cfg(not(target_os = "macos"))]
    stream_running_events(shell, &host, running, interrupts, log_label).await?;

    Ok(())
}

struct RunReady {
    log_label: &'static str,
    host: waterui_cli::toolchain::Host,
    running: Running,
    dev_server: Option<web::WebDevServer>,
    #[cfg(target_os = "macos")]
    crash_ctx: Option<CrashReportContext>,
}

/// Build and launch the experimental TUI backend in the invoking terminal.
///
/// This path bypasses the device pipeline entirely: the generated launcher is
/// a plain host binary that owns the TTY, so `water` hands the terminal over
/// after the build instead of streaming events through a device abstraction.
async fn run_tui_app(shell: &Shell, args: Args) -> Result<()> {
    use std::io::IsTerminal as _;

    warn!(
        shell,
        "The TUI backend is experimental — unsupported views panic instead of degrading"
    );
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("the TUI backend requires an interactive terminal");
    }
    if !super::confirm_experimental_backend(shell, "TUI", args.yes)? {
        return Ok(());
    }

    let project_path = crate::project_path::canonicalize(args.project_path())?;
    let project = Box::pin(Project::open_for_build(
        &waterui_cli::toolchain::Host::current().with_offline(args.offline),
        &project_path,
        ManagedBackends::NONE,
    ))
    .await?;
    let launcher_dir = Box::pin(waterui_cli::tui::ensure_launcher(&project)).await?;

    let stow_path = detect_stow_path(shell, project.host()).await;
    let built = Box::pin(waterui_cli::tui::build(
        &project.with_std_output(shell.is_interactive()),
        &launcher_dir,
        stow_path,
        Some(shell.build_progress()),
    ))
    .await?;

    note!(
        shell,
        "The TUI backend replaces this terminal until the app exits"
    );
    shell.clear();
    waterui_cli::tui::exec(project.host(), built)
}

async fn prepare_run_context(shell: &Shell, args: &Args) -> Result<Option<RunContext>> {
    let project_path = crate::project_path::canonicalize(args.project_path())?;
    let platform = resolve_platform(args.platform);
    waterui_cli::platform::ensure_desktop_platform_is_host(
        platform.desktop_os(),
        std::env::consts::OS,
    )?;
    let manifest = waterui_cli::project::Manifest::open(project_path.join("Water.toml")).await?;
    let backend = TargetBackend::from_lib(waterui_cli::project::resolve_backend(
        &manifest,
        lib_platform(platform),
        args.backend.map(TargetBackend::lib_backend),
    )?);
    let managed_backends = managed_backends(platform, backend);
    let project = Box::pin(Project::open_for_build(
        &waterui_cli::toolchain::Host::current().with_offline(args.offline),
        &project_path,
        managed_backends,
    ))
    .await?;
    if project.manifest().package().embedded() {
        bail!(
            "`water run` does not apply to embedded projects: the crate is a library the host app embeds — build the artifact with `water build` and run the host app"
        );
    }

    backend
        .lib_backend()
        .validate_host_support(lib_platform(platform))?;
    validate_device_arg(platform, backend, args.device.as_deref())?;
    validate_log_pipeline_args(platform, args.logs, args.native_logs)?;
    if args.painter.is_some()
        && !(platform == TargetPlatform::Android && backend == TargetBackend::Hydrolysis)
    {
        bail!("--painter only applies to `--platform android --backend hydrolysis`");
    }
    if args.theme.is_some() && backend != TargetBackend::Hydrolysis {
        bail!("--theme only applies to `--backend hydrolysis`");
    }

    if backend.is_experimental()
        && !super::confirm_experimental_backend(shell, backend_name(backend), args.yes)?
    {
        return Ok(None);
    }

    let project = if let Some(theme) = args.theme {
        project.with_hydrolysis_theme(theme)
    } else {
        project
    };
    let project = Box::pin(super::ensure_generated_backend(shell, project, backend)).await?;

    Ok(Some(RunContext {
        project,
        platform,
        backend,
    }))
}

fn print_run_header(shell: &Shell, context: &RunContext) {
    header!(
        shell,
        "Running {} on {} ({})",
        context.project.crate_name(),
        platform_name(context.platform),
        backend_name(context.backend)
    );
}

async fn prepare_device_and_toolchain(
    shell: &Shell,
    context: &RunContext,
    device_id: Option<&str>,
) -> Result<(
    DeviceSelection,
    Option<waterui_cli::android::KotlinToolchain>,
)> {
    if context.platform == TargetPlatform::Android {
        // Device selection probes connected Android devices over `adb`, while
        // the Rust target check only needs the selected device's ABI.
        toolchain_checks::check_android_platform_tools(context.project.host()).await?;
        let selection = Box::pin(select_run_device(
            shell,
            context.platform,
            context.backend,
            &context.project,
            device_id,
        ))
        .await?;
        let abi = device_android_abi(&selection.device)
            .ok_or_else(|| eyre::eyre!("Internal error: selected Android device has no ABI"))?;
        let kotlin_toolchain = check_run_toolchain(
            shell,
            context.project.host(),
            context.project.root(),
            context.platform,
            context.backend,
            Some(abi),
        )
        .await?;
        return Ok((selection, kotlin_toolchain));
    }

    let kotlin_toolchain = check_run_toolchain(
        shell,
        context.project.host(),
        context.project.root(),
        context.platform,
        context.backend,
        None,
    )
    .await?;
    let selection = Box::pin(select_run_device(
        shell,
        context.platform,
        context.backend,
        &context.project,
        device_id,
    ))
    .await?;
    Ok((selection, kotlin_toolchain))
}

async fn check_run_toolchain(
    shell: &Shell,
    host: &waterui_cli::toolchain::Host,
    project_root: &Path,
    platform: TargetPlatform,
    backend: TargetBackend,
    android_abi: Option<waterui_cli::android::platform::AndroidAbi>,
) -> Result<Option<waterui_cli::android::KotlinToolchain>> {
    let spinner = shell.spinner("Checking toolchain...");
    let kotlin_toolchain =
        check_toolchain_for_backend(host, project_root, platform, backend, android_abi).await?;
    if let Some(pb) = spinner {
        pb.finish_and_clear();
    }
    success!(shell, "Toolchain ready");
    Ok(kotlin_toolchain)
}

async fn run_web_app(
    shell: &Shell,
    project: &Project,
    features: &super::FeatureArgs,
) -> Result<()> {
    let spinner = shell.spinner("Building Hydrolysis web app...");
    let features = BuildOptions::development(BuildProfile::Debug)
        .with_features(features.values())
        .app_features(project)
        .collect::<Vec<_>>();
    let site_root = prepare_hydrolysis_web_dev_site(project, &features).await?;
    if let Some(pb) = spinner {
        pb.finish_and_clear();
    }
    success!(shell, "Built Hydrolysis web app at {}", site_root.display());

    let server = HydrolysisWebDevServer::start(site_root).await?;
    line!(shell);
    note!(shell, "Serving at http://{}/", server.address());
    note!(shell, "Press Ctrl+C to stop the web server");
    let _server = server;
    futures_util::future::pending::<()>().await;
    unreachable!("web dev server future should be cancelled by Ctrl+C")
}

async fn select_run_device(
    shell: &Shell,
    platform: TargetPlatform,
    backend: TargetBackend,
    project: &Project,
    device_id: Option<&str>,
) -> Result<DeviceSelection> {
    let device = find_device(shell, platform, backend, project, device_id).await?;

    let needs_launch = device.needs_launch();
    if needs_launch {
        note!(shell, "Will launch: {}", device_name(&device));
    } else {
        success!(shell, "Found device: {}", device_name(&device));
    }

    Ok(DeviceSelection {
        device,
        needs_launch,
    })
}

async fn prepare_artifact_run(
    shell: &Shell,
    args: &Args,
    artifact_path: &Path,
) -> Result<RunReady> {
    let host = waterui_cli::toolchain::Host::current();
    let inspected = waterui_cli::artifact::PackagedArtifact::inspect(
        artifact_path,
        args.platform.map(lib_platform),
    )?;
    let platform = cli_platform(inspected.platform())?;
    waterui_cli::platform::ensure_desktop_platform_is_host(
        platform.desktop_os(),
        std::env::consts::OS,
    )?;
    #[cfg(not(target_os = "macos"))]
    validate_artifact_host_support(platform)?;
    if args.device.is_some()
        && matches!(
            platform,
            TargetPlatform::Macos | TargetPlatform::Linux | TargetPlatform::Windows
        )
    {
        bail!("--device is not supported: this target always runs on the local machine");
    }
    validate_log_pipeline_args(platform, args.logs, args.native_logs)?;

    let display_name = inspected
        .app_name()
        .unwrap_or_else(|| inspected.artifact().bundle_id());
    header!(
        shell,
        "Running {} on {}",
        display_name,
        platform_name(platform)
    );

    let selection = Box::pin(prepare_artifact_device(
        shell,
        &host,
        platform,
        &inspected,
        args.device.as_deref(),
    ))
    .await?;

    let mut run_options = RunOptions::new();
    if let Some(app_name) = inspected.app_name() {
        run_options.insert_env_var(String::from("WATERUI_APP_NAME"), app_name.to_owned());
    }
    populate_run_options(&host, args, &mut run_options)?;

    #[cfg(target_os = "macos")]
    let crash_ctx = if platform == TargetPlatform::Macos {
        let process_name = inspected
            .executable_name()
            .unwrap_or_else(|| inspected.artifact().bundle_id())
            .to_owned();
        match CrashReportContext::for_bundle(
            host.clone(),
            inspected.artifact().bundle_id().to_owned(),
            process_name,
        ) {
            Ok(ctx) => Some(ctx),
            Err(e) => {
                warn!(shell, "Crash report augmentation disabled: {e}");
                None
            }
        }
    } else {
        None
    };

    let artifact = inspected.into_artifact();
    if selection.needs_launch {
        let _ = shell.status(">", "Waiting for device...");
    }
    let device =
        spawn_device_launch_task(host.clone(), selection.device, selection.needs_launch).await?;

    let _ = shell.status(">", format!("Running {}", artifact.path().display()));
    let running = run_with_options(&host, device, artifact, run_options).await?;

    Ok(RunReady {
        log_label: artifact_log_label(platform),
        host,
        running,
        dev_server: None,
        #[cfg(target_os = "macos")]
        crash_ctx,
    })
}

fn cli_platform(platform: LibTargetPlatform) -> Result<TargetPlatform> {
    match platform {
        LibTargetPlatform::IOS | LibTargetPlatform::IOSSimulator => Ok(TargetPlatform::Ios),
        LibTargetPlatform::MacOS => Ok(TargetPlatform::Macos),
        LibTargetPlatform::Android => Ok(TargetPlatform::Android),
        LibTargetPlatform::Linux => Ok(TargetPlatform::Linux),
        LibTargetPlatform::Windows => Ok(TargetPlatform::Windows),
        LibTargetPlatform::Web => Ok(TargetPlatform::Web),
        other => bail!("Unsupported artifact platform `{other:?}`"),
    }
}

const fn artifact_log_label(platform: TargetPlatform) -> &'static str {
    match platform {
        TargetPlatform::Ios | TargetPlatform::Macos => "Apple",
        TargetPlatform::Android => "Android",
        TargetPlatform::Linux | TargetPlatform::Windows | TargetPlatform::Web => "App",
    }
}

#[cfg(not(target_os = "macos"))]
fn validate_artifact_host_support(platform: TargetPlatform) -> Result<()> {
    if matches!(platform, TargetPlatform::Ios | TargetPlatform::Macos) {
        bail!(
            "{} artifacts can only be launched from macOS",
            platform_name(platform)
        );
    }
    Ok(())
}

async fn prepare_artifact_device(
    shell: &Shell,
    host: &waterui_cli::toolchain::Host,
    platform: TargetPlatform,
    inspected: &waterui_cli::artifact::PackagedArtifact,
    device_id: Option<&str>,
) -> Result<DeviceSelection> {
    let device = match platform {
        TargetPlatform::Macos | TargetPlatform::Linux | TargetPlatform::Windows => {
            SelectedDevice::Local(Local)
        }
        TargetPlatform::Android => {
            toolchain_checks::check_android_platform_tools(host).await?;
            let spinner = shell.spinner("Scanning for devices...");
            let device = select_android_device(
                shell,
                host,
                TargetBackend::Hydrolysis,
                device_id,
                spinner.as_ref(),
            )
            .await;
            if let Some(pb) = spinner {
                pb.finish_and_clear();
            }
            device?
        }
        TargetPlatform::Ios => {
            host.which("xcrun").await.map_err(|_| {
                eyre::eyre!("`xcrun` not found; Xcode is required to run iOS artifacts")
            })?;
            let spinner = shell.spinner("Scanning for devices...");
            let device = select_ios_device_for(
                shell,
                host,
                IosSelectionTarget::Artifact {
                    min_os: inspected.ios_min_os(),
                    target_kind: inspected.ios_target(),
                },
                device_id,
                spinner.as_ref(),
            )
            .await;
            if let Some(pb) = spinner {
                pb.finish_and_clear();
            }
            device?
        }
        TargetPlatform::Web => bail!("web platform cannot run packaged artifacts"),
    };

    let needs_launch = device.needs_launch();
    if needs_launch {
        note!(shell, "Will launch: {}", device_name(&device));
    } else {
        success!(shell, "Found device: {}", device_name(&device));
    }
    Ok(DeviceSelection {
        device,
        needs_launch,
    })
}

fn populate_run_options(
    host: &waterui_cli::toolchain::Host,
    args: &Args,
    run_options: &mut RunOptions,
) -> Result<()> {
    if let Some(level) = args.logs.map(LogLevel::from) {
        run_options.set_log_level(level);
    }
    run_options.set_native_logs(args.native_logs);
    // Explicit `--env` declarations win over derived project defaults.
    for (key, value) in waterui_cli::environment::declared_environment(host, &args.env)? {
        run_options.insert_env_var(key, value);
    }
    for argument in &args.arguments {
        run_options.push_argument(argument.clone());
    }
    Ok(())
}

async fn build_run_config(
    shell: &Shell,
    args: &Args,
    project: &Project,
    backend: TargetBackend,
) -> Result<BuildRunConfig> {
    let stow_path = detect_stow_path(shell, project.host()).await;
    let mut run_options = RunOptions::new();
    run_options.describe_project(project);
    populate_run_options(project.host(), args, &mut run_options)?;

    let profile = run_profile(args, backend);
    Ok(BuildRunConfig {
        features: args.features.values().map(str::to_owned).collect(),
        run_options,
        stow_path,
        profile,
        dev_server: !profile.is_release() && !args.no_dev_server,
        painter: hydrolysis_android::resolve_painter(project, args.painter),
    })
}

/// Resolve the Cargo profile `water run` builds under.
///
/// With no profile flag the backend's default development profile applies —
/// the same default `water build` uses, so a run reuses the units an earlier
/// build compiled into the shared target directory. `--debug` opts back into
/// a fully unoptimized build; `--release` and `--profiling` select the
/// release profile without and with debug info.
const fn run_profile(args: &Args, backend: TargetBackend) -> BuildProfile {
    if args.release {
        BuildProfile::Release
    } else if args.profiling {
        BuildProfile::Profiling
    } else if args.debug {
        BuildProfile::Debug
    } else {
        backend.lib_backend().default_development_profile()
    }
}

/// Print the run's device events until the run ends.
///
/// Shutdown policy lives in [`Running::supervise`]: the first interrupt
/// stops the app and keeps the stream alive for shutdown output, a second
/// kills it, and queued events behind a terminal event still arrive
/// before the stream ends. This loop prints, and fails the run once it ends
/// if the monitor reported an error.
#[cfg(target_os = "macos")]
async fn stream_running_events(
    shell: &Shell,
    host: &waterui_cli::toolchain::Host,
    running: Running,
    interrupts: smol::channel::Receiver<()>,
    backend_log_name: &str,
    crash_ctx: &mut Option<CrashReportContext>,
) -> Result<()> {
    let mut events = std::pin::pin!(running.supervise(interrupts));
    let mut monitor_errors = MonitorErrors::default();

    while let Some(event) = events.next().await {
        monitor_errors.observe(&event);
        if matches!(event, DeviceEvent::Started)
            && let Some(ctx) = crash_ctx.as_mut()
        {
            ctx.refresh_start();
        }

        let event = if let Some(ctx) = crash_ctx.as_ref() {
            augment_event_with_crash_report(event, ctx).await
        } else {
            event
        };

        handle_device_event(shell, host, event, backend_log_name)?;
    }
    monitor_errors.into_result()
}

/// Print the run's device events until the run ends — the non-macOS
/// twin of the function above, without crash-report augmentation.
#[cfg(not(target_os = "macos"))]
async fn stream_running_events(
    shell: &Shell,
    host: &waterui_cli::toolchain::Host,
    running: Running,
    interrupts: smol::channel::Receiver<()>,
    backend_log_name: &str,
) -> Result<()> {
    let mut events = std::pin::pin!(running.supervise(interrupts));
    let mut monitor_errors = MonitorErrors::default();

    while let Some(event) = events.next().await {
        monitor_errors.observe(&event);
        handle_device_event(shell, host, event, backend_log_name)?;
    }
    monitor_errors.into_result()
}

/// The number of monitor errors; each message is printed as it arrives.
#[derive(Default)]
struct MonitorErrors(usize);

impl MonitorErrors {
    const fn observe(&mut self, event: &DeviceEvent) {
        if matches!(event, DeviceEvent::MonitorError { .. }) {
            self.0 += 1;
        }
    }

    fn into_result(self) -> Result<()> {
        if self.0 == 0 {
            Ok(())
        } else {
            bail!("the run's monitor reported {} error(s)", self.0)
        }
    }
}

#[cfg(target_os = "macos")]
async fn augment_event_with_crash_report(
    event: DeviceEvent,
    ctx: &CrashReportContext,
) -> DeviceEvent {
    match event {
        DeviceEvent::Exited(exit) => find_latest_ips_report(ctx)
            .await
            .map_or(DeviceEvent::Exited(exit), |report| {
                DeviceEvent::Crashed(Crash::new(CrashCause::Report(Box::new(report))))
            }),
        DeviceEvent::Crashed(crash)
            if crash.report().is_none() && !matches!(crash.cause(), CrashCause::Report(_)) =>
        {
            let Some(report) = find_latest_ips_report(ctx).await else {
                return DeviceEvent::Crashed(crash);
            };
            let mut crash = crash;
            crash.set_report(Some(Box::new(report)));
            DeviceEvent::Crashed(crash)
        }
        other => other,
    }
}

/// Build, package, and run on device.
async fn build_and_run(
    shell: &Shell,
    project: &Project,
    cli_platform: TargetPlatform,
    backend: TargetBackend,
    selection: DeviceSelection,
    config: BuildRunConfig,
    kotlin_toolchain: Option<&waterui_cli::android::KotlinToolchain>,
) -> Result<(Running, Option<web::WebDevServer>)> {
    let build_plan = resolve_build_plan(cli_platform, &selection.device);
    let physical_ios = is_physical_ios(&selection.device);
    // The provisioning profile for a physical-device run must name the
    // destination's hardware UDID — capture it before the selection is
    // consumed by the launch task.
    let device_udid = match &selection.device {
        SelectedDevice::ApplePhysical(device) => Some(device.udid().to_owned()),
        _ => None,
    };
    let launch_task = spawn_device_launch_task(
        project.host().clone(),
        selection.device,
        selection.needs_launch,
    );

    // The package options and the Android signing plan are resolved before
    // the Rust build: a release run without a valid `[signing.android.release]`
    // or a debug run with an invalid `[signing.android.debug]` fails here
    // instead of after compiling. The plan binds to this project and these
    // options; the Gradle step re-proves the binding rather than resolving
    // again. `[signing.android]` is an Android platform contract, prepared
    // here for every Android run.
    let package_options =
        package_options(&config, shell.build_progress()).with_device_udid(device_udid);
    let prepared_signing = (build_plan.lib_platform == LibTargetPlatform::Android)
        .then(|| waterui_cli::android::signing::PreparedSigning::resolve(project, &package_options))
        .transpose()?;

    let _ = shell.status(">", "Building...");
    let built = Box::pin(build_for_backend(
        project,
        backend,
        &build_plan,
        build_options(&config).with_progress(shell.build_progress()),
        kotlin_toolchain,
        config.painter,
    ))
    .await?;

    // A declared `include_web!` mount is served by the bundler's own dev
    // server in debug runs — spawn it after the Rust build (its root comes
    // from the compiled metadata) and before packaging, so the packaged app
    // stages no web output.
    let dev_server = if config.dev_server {
        start_web_dev_server(shell, project, &built, physical_ios).await?
    } else {
        None
    };

    let _ = shell.status(">", "Packaging...");
    let artifact = Box::pin(package_for_backend(
        project,
        backend,
        &build_plan,
        &built,
        package_options,
        prepared_signing.as_ref(),
        config.painter,
    ))
    .await?;

    if selection.needs_launch {
        let _ = shell.status(">", "Waiting for device...");
    }
    let device = launch_task.await?;

    let mut run_options = config.run_options;
    if let Some(server) = &dev_server {
        apply_dev_url_handoff(&device, server.url(), &mut run_options)?;
    }

    let _ = shell.status(">", format!("Running {}", artifact.path().display()));
    let running = run_with_options(project.host(), device, artifact, run_options).await?;

    Ok((running, dev_server))
}

/// Spawn the declared frontend's dev server for a debug run, when the
/// compiled library mounts one with `include_web!`. `built` is the build the
/// run just produced — its app library's `waterui_meta_bundle_*` statics
/// declare the mount.
async fn start_web_dev_server(
    shell: &Shell,
    project: &Project,
    built: &waterui_cli::build::BuiltTarget,
    expose_on_lan: bool,
) -> Result<Option<web::WebDevServer>> {
    let Some(meta) = web::web_mount(&built.app_symbols().await?)? else {
        return Ok(None);
    };
    let root = meta
        .project()
        .expect("web_mount only returns a mount that declares a project");
    let package_manager = project.manifest().web().map_or_else(
        web::PackageManager::default,
        waterui_cli::web::WebConfig::package_manager,
    );
    if !package_manager.is_installed(project.host()).await {
        bail!(
            "`{}` is not installed; run `water doctor`",
            package_manager.binary()
        );
    }
    let script = web::dev_script(root)?;
    let _ = shell.status(
        ">",
        format!("Starting `{} run {script}`", package_manager.binary()),
    );
    let server = web::WebDevServer::spawn(
        project.host(),
        package_manager,
        root,
        &script,
        expose_on_lan,
    )
    .await?;
    let _ = shell.status(">", format!("Dev server ready at {}", server.url()));
    Ok(Some(server))
}

/// Route the dev-server URL into the selected target's launch channel.
fn apply_dev_url_handoff(
    device: &SelectedDevice,
    url: &url::Url,
    run_options: &mut RunOptions,
) -> Result<()> {
    let target = match device {
        SelectedDevice::Local(_) => web::DevTarget::Desktop,
        SelectedDevice::AppleSimulator(_) => web::DevTarget::IosSimulator,
        SelectedDevice::ApplePhysical(_) => web::DevTarget::IosDevice,
        SelectedDevice::AndroidDevice(_) | SelectedDevice::AndroidEmulator(_) => {
            web::DevTarget::Android
        }
    };
    // Every launch path forwards `WATERUI_DEV_URL` in the environment —
    // `cmd.env`/`open --env` on desktop, `SIMCTL_CHILD_*` under `simctl
    // launch`, `DEVICECTL_CHILD_*` on a physical device, and the private
    // launch-environment handoff on Android (where `run_on_android`
    // additionally makes the
    // port reachable with `adb reverse`). A physical device cannot reach the
    // Mac's loopback, so its URL is rewritten to the LAN address first.
    let url = web::device_facing_url(target, url)?;
    run_options.insert_env_var(web::DEV_URL_ENV.to_string(), url.to_string());
    Ok(())
}

fn resolve_build_plan(cli_platform: TargetPlatform, device: &SelectedDevice) -> BuildPlan {
    let lib_platform = match cli_platform {
        // The device decides the iOS SDK: a physical device builds
        // `aarch64-apple-ios` (iphoneos), a simulator `*-apple-ios-sim`.
        TargetPlatform::Ios => {
            if is_physical_ios(device) {
                LibTargetPlatform::IOS
            } else {
                LibTargetPlatform::IOSSimulator
            }
        }
        TargetPlatform::Macos => LibTargetPlatform::MacOS,
        TargetPlatform::Android => LibTargetPlatform::Android,
        TargetPlatform::Linux => LibTargetPlatform::Linux,
        TargetPlatform::Windows => LibTargetPlatform::Windows,
        TargetPlatform::Web => panic!("web run should not enter build_and_run"),
    };
    let android_abi = device_android_abi(device);

    BuildPlan {
        lib_platform,
        android_abi,
    }
}

/// The Android ABI the selected device builds and packages for, when it is
/// one.
///
/// The ABI is a property of the device, not the backend: Hydrolysis on a
/// desktop target selects the local machine, which has no ABI.
const fn device_android_abi(
    device: &SelectedDevice,
) -> Option<waterui_cli::android::platform::AndroidAbi> {
    match device {
        SelectedDevice::AndroidDevice(dev) => Some(dev.abi()),
        SelectedDevice::AndroidEmulator(emu) => Some(emu.expected_abi()),
        _ => None,
    }
}

fn spawn_device_launch_task(
    host: waterui_cli::toolchain::Host,
    device: SelectedDevice,
    needs_launch: bool,
) -> smol::Task<Result<SelectedDevice>> {
    smol::spawn(async move {
        if needs_launch {
            match &device {
                SelectedDevice::AppleSimulator(sim) => sim.launch(&host).await?,
                SelectedDevice::ApplePhysical(dev) => dev.launch(&host).await?,
                SelectedDevice::Local(local) => local.launch(&host).await?,
                SelectedDevice::AndroidDevice(dev) => dev.launch(&host).await?,
                SelectedDevice::AndroidEmulator(emu) => emu.launch(&host).await?,
            }
        }
        Ok(device)
    })
}

fn build_options(config: &BuildRunConfig) -> BuildOptions {
    config
        .stow_path
        .as_ref()
        .map_or_else(
            || BuildOptions::development(config.profile),
            |stow| BuildOptions::development(config.profile).with_stow(stow.clone()),
        )
        .with_dev_server(config.dev_server)
        .with_features(config.features.iter().cloned())
}

async fn build_for_backend(
    project: &Project,
    backend: TargetBackend,
    plan: &BuildPlan,
    build_options: BuildOptions,
    kotlin_toolchain: Option<&waterui_cli::android::KotlinToolchain>,
    painter: HydrolysisAndroidPainter,
) -> Result<waterui_cli::build::BuiltTarget> {
    let kotlin = || {
        kotlin_toolchain.ok_or_else(|| {
            eyre::eyre!("Internal error: Android build has no resolved Kotlin toolchain")
        })
    };
    match backend {
        TargetBackend::Apple => {
            Box::pin(build_rust_lib(project, plan.lib_platform, build_options)).await
        }
        TargetBackend::Gtk4 => Box::pin(build_gtk4(project, build_options)).await,
        TargetBackend::Hydrolysis => {
            if plan.lib_platform == LibTargetPlatform::Android {
                let abi = plan
                    .android_abi
                    .ok_or_else(|| eyre::eyre!("Internal error: missing Android ABI for build"))?;
                hydrolysis_android::clean_jni_libs(project).await?;
                Box::pin(hydrolysis_android::build(
                    project,
                    abi,
                    painter,
                    build_options,
                    kotlin()?,
                ))
                .await
            } else {
                Box::pin(build_hydrolysis(project, plan.lib_platform, build_options)).await
            }
        }
        TargetBackend::WinUi => Box::pin(build_winui(project, build_options)).await,
    }
}

fn package_options(config: &BuildRunConfig, progress: BuildProgress) -> PackageOptions {
    PackageOptions::development()
        .with_debug(!config.profile.is_release())
        .with_dev_server(config.dev_server)
        .with_progress(progress)
}

async fn package_for_backend(
    project: &Project,
    backend: TargetBackend,
    plan: &BuildPlan,
    built: &waterui_cli::build::BuiltTarget,
    package_options: PackageOptions,
    prepared_signing: Option<&waterui_cli::android::signing::PreparedSigning>,
    painter: HydrolysisAndroidPainter,
) -> Result<Artifact> {
    match backend {
        TargetBackend::Apple => {
            Box::pin(package_apple(
                project,
                plan.lib_platform,
                package_options,
                built,
            ))
            .await
        }
        TargetBackend::Gtk4 => Box::pin(package_gtk4(project, package_options, built)).await,
        TargetBackend::Hydrolysis => {
            if plan.lib_platform == LibTargetPlatform::Android {
                let abi = plan.android_abi.ok_or_else(|| {
                    eyre::eyre!("Internal error: missing Android ABI for packaging")
                })?;
                Box::pin(hydrolysis_android::package_with_abis(
                    project,
                    painter,
                    &package_options,
                    &[abi],
                    built,
                    prepared_signing.ok_or_else(|| {
                        eyre::eyre!("Internal error: Android packaging has no signing plan")
                    })?,
                ))
                .await
            } else {
                Box::pin(package_hydrolysis(
                    project,
                    plan.lib_platform,
                    package_options,
                    Some(built),
                ))
                .await
            }
        }
        TargetBackend::WinUi => Box::pin(package_winui(project, package_options, built)).await,
    }
}

struct BuildRunConfig {
    features: Vec<String>,
    run_options: RunOptions,
    stow_path: Option<PathBuf>,
    /// The Cargo profile the run builds under — see `run_profile`.
    profile: BuildProfile,
    /// Whether a declared `include_web!` mount may be served by the bundler's
    /// dev server: non-release profiles only, unless `--no-dev-server` opts
    /// out.
    dev_server: bool,
    /// The Hydrolysis Android painter the run packages with — the `--painter`
    /// override, `[hydrolysis] painter`, or the GPU default.
    painter: HydrolysisAndroidPainter,
}

/// Run artifact on device.
async fn run_with_options(
    host: &waterui_cli::toolchain::Host,
    device: SelectedDevice,
    artifact: Artifact,
    run_options: RunOptions,
) -> Result<Running> {
    let running = match device {
        SelectedDevice::AppleSimulator(sim) => sim.run(host, artifact, run_options).await?,
        SelectedDevice::ApplePhysical(dev) => dev.run(host, artifact, run_options).await?,
        SelectedDevice::Local(local) => local.run(host, artifact, run_options).await?,
        SelectedDevice::AndroidDevice(dev) => dev.run(host, artifact, run_options).await?,
        SelectedDevice::AndroidEmulator(emu) => emu.run(host, artifact, run_options).await?,
    };

    Ok(running)
}

/// A device that can be selected for running.
enum SelectedDevice {
    AppleSimulator(AppleSimulator),
    /// A paired physical iOS device (USB or "Connect via network").
    ApplePhysical(ApplePhysicalDevice),
    /// Local machine - used for desktop backends and macOS Apple backend.
    Local(Local),
    AndroidDevice(AndroidDevice),
    AndroidEmulator(AndroidEmulator),
}

impl SelectedDevice {
    /// Check if the device needs to be launched before running.
    fn needs_launch(&self) -> bool {
        match self {
            Self::AppleSimulator(sim) => sim.state() != "Booted",
            Self::ApplePhysical(_) | Self::Local(_) | Self::AndroidDevice(_) => false,
            Self::AndroidEmulator(_) => true,
        }
    }
}

/// Whether the selected device is a physical iOS device — the one target
/// whose dev-server URL and launch channel differ from every other.
const fn is_physical_ios(device: &SelectedDevice) -> bool {
    matches!(device, SelectedDevice::ApplePhysical(_))
}

/// One selectable run target, flattened across simulators, physical devices,
/// and emulators so the remembered-device check and the picker see one list.
struct DeviceCandidate {
    device: SelectedDevice,
    /// Identifier persisted as the last-used device in `~/.water/config.toml`.
    id: String,
    /// Label shown in the interactive picker and non-interactive listings.
    label: String,
}

/// The `last_used_device` slot an iOS run's device choice is kept under —
/// the same one preview and the inspector share for their targets.
const fn ios_device_memory_key() -> &'static str {
    waterui_cli::water_dir::device_memory_key(
        TargetBackend::Apple.lib_backend(),
        LibTargetPlatform::IOS,
    )
    .expect("iOS run targets keep device memory")
}

/// What `device_choice` resolved for a no-`--device` run.
#[derive(Debug)]
enum DeviceChoice {
    /// Run `candidates[index]`; `persist` records it as the last-used device.
    Use(usize, bool),
    /// The remembered device is gone — the caller warns and chooses among
    /// the candidates as if nothing were remembered.
    Stale(String),
    /// Multiple candidates and no memory — a human must pick.
    Prompt,
}

/// Pure selection rule: a remembered device still present wins; a single
/// candidate is unambiguous; otherwise the user must be asked.
fn device_choice(candidates: &[DeviceCandidate], remembered: Option<&str>) -> DeviceChoice {
    if let Some(id) = remembered {
        return candidates.iter().position(|c| c.id == id).map_or_else(
            || DeviceChoice::Stale(id.to_owned()),
            |index| DeviceChoice::Use(index, false),
        );
    }
    if candidates.len() == 1 {
        DeviceChoice::Use(0, false)
    } else {
        DeviceChoice::Prompt
    }
}

/// Pick one device out of `candidates`: the remembered last-used device when
/// it is still present, the single candidate when unambiguous, otherwise an
/// interactive picker. Choices the user or an explicit query make are
/// persisted; an unambiguous single candidate only writes when it repairs a
/// stale memory.
async fn choose_device_candidate(
    shell: &Shell,
    host: &waterui_cli::toolchain::Host,
    memory_key: &str,
    prompt: &str,
    candidates: Vec<DeviceCandidate>,
    spinner: Option<&indicatif::ProgressBar>,
) -> Result<SelectedDevice> {
    debug_assert!(!candidates.is_empty());

    let mut remembered = waterui_cli::water_dir::last_used_device(host, memory_key).await;
    let mut stale_memory = false;
    let (index, persist) = loop {
        match device_choice(&candidates, remembered.as_deref()) {
            DeviceChoice::Use(index, persist) => break (index, persist || stale_memory),
            DeviceChoice::Stale(id) => {
                warn!(shell, "Last-used device \"{id}\" is not available");
                remembered = None;
                stale_memory = true;
            }
            DeviceChoice::Prompt => {
                let options: Vec<(&str, &str)> = candidates
                    .iter()
                    .map(|candidate| (candidate.label.as_str(), candidate.id.as_str()))
                    .collect();
                break (
                    super::prompt_for_device(shell, prompt, &options, spinner)?,
                    true,
                );
            }
        }
    };

    let candidate = candidates
        .into_iter()
        .nth(index)
        .expect("the index came from the candidate list");
    if persist {
        waterui_cli::water_dir::record_last_used_device(host, memory_key, &candidate.id).await;
    }
    Ok(candidate.device)
}

/// How iOS device selection resolves deployment targets and signing
/// prerequisites: either from a source `Project` or from a prebuilt
/// `--artifact`.
#[derive(Clone, Copy)]
enum IosSelectionTarget<'a> {
    Project(&'a Project),
    Artifact {
        min_os: Option<&'a semver::Version>,
        target_kind: Option<waterui_cli::artifact::IosArtifactTarget>,
    },
}

impl IosSelectionTarget<'_> {
    const fn target_kind(self) -> Option<waterui_cli::artifact::IosArtifactTarget> {
        match self {
            Self::Project(_) => None,
            Self::Artifact { target_kind, .. } => target_kind,
        }
    }

    async fn deployment_target(
        self,
        platform: LibTargetPlatform,
    ) -> Result<Option<semver::Version>> {
        match self {
            Self::Project(project) => {
                let (_, target) =
                    waterui_cli::apple::platform::apple_deployment_target(project, platform)
                        .await?;
                let parsed =
                    waterui_cli::utils::parse_semver_version(&target).wrap_err_with(|| {
                        format!(
                            "Failed to parse the project's IPHONEOS_DEPLOYMENT_TARGET `{target}`"
                        )
                    })?;
                Ok(Some(parsed))
            }
            Self::Artifact { min_os, .. } => Ok(min_os.cloned()),
        }
    }
}

/// Select the iOS target. An explicit `--device` may name a paired physical
/// device or a simulator (matched by identifier, UDID, or name); without
/// one, the remembered last-used device wins, then an unambiguous single
/// candidate, then the picker.
async fn select_ios_device(
    shell: &Shell,
    project: &Project,
    device_id: Option<&str>,
    spinner: Option<&indicatif::ProgressBar>,
) -> Result<SelectedDevice> {
    select_ios_device_for(
        shell,
        project.host(),
        IosSelectionTarget::Project(project),
        device_id,
        spinner,
    )
    .await
}

async fn select_ios_device_for(
    shell: &Shell,
    host: &waterui_cli::toolchain::Host,
    target: IosSelectionTarget<'_>,
    device_id: Option<&str>,
    spinner: Option<&indicatif::ProgressBar>,
) -> Result<SelectedDevice> {
    use waterui_cli::artifact::IosArtifactTarget;

    let physical =
        if target.target_kind() == Some(IosArtifactTarget::Simulator) && device_id.is_none() {
            Vec::new()
        } else {
            ApplePhysicalDevice::scan(host)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!("devicectl device scan failed: {error:#}");
                    Vec::new()
                })
        };

    if let Some(query) = device_id {
        if let Some(device) = select_physical_ios(&physical, host, target, query).await? {
            if target.target_kind() == Some(IosArtifactTarget::Simulator) {
                bail!(
                    "Artifact is built for iOS Simulator and cannot run on physical device \"{}\"",
                    device.name()
                );
            }
            waterui_cli::water_dir::record_last_used_device(
                host,
                ios_device_memory_key(),
                device.identifier(),
            )
            .await;
            return Ok(SelectedDevice::ApplePhysical(device));
        }
        if target.target_kind() == Some(IosArtifactTarget::Device) {
            bail!(
                "Physical iOS device \"{query}\" not found (this artifact is built for iOS devices, not iOS Simulator)"
            );
        }
        let sim_target = target
            .deployment_target(LibTargetPlatform::IOSSimulator)
            .await?;
        let sim =
            AppleSimulator::select_ios_with_target(host, sim_target.as_ref(), Some(query)).await?;
        waterui_cli::water_dir::record_last_used_device(host, ios_device_memory_key(), sim.udid())
            .await;
        return Ok(SelectedDevice::AppleSimulator(sim));
    }

    let candidates = ios_device_candidates(host, target, &physical).await?;
    if candidates.is_empty() {
        if target.target_kind() == Some(IosArtifactTarget::Device) {
            bail!("No usable paired iOS devices found for this device `.app` artifact");
        }
        // Reuse the simulator path's diagnosis — it lists every simulator and
        // the required runtime.
        let sim_target = target
            .deployment_target(LibTargetPlatform::IOSSimulator)
            .await?;
        return Ok(SelectedDevice::AppleSimulator(
            AppleSimulator::select_ios_with_target(host, sim_target.as_ref(), None).await?,
        ));
    }
    choose_device_candidate(
        shell,
        host,
        ios_device_memory_key(),
        "Select an iOS device",
        candidates,
        spinner,
    )
    .await
}

/// Every device that can run the app on iOS: qualifying simulators (booted
/// first, the historic preference), then usable paired devices.
async fn ios_device_candidates(
    host: &waterui_cli::toolchain::Host,
    target: IosSelectionTarget<'_>,
    physical: &[ApplePhysicalDevice],
) -> Result<Vec<DeviceCandidate>> {
    use waterui_cli::artifact::IosArtifactTarget;

    let ios_version = |version: Option<&semver::Version>| {
        version.map_or_else(|| String::from("an unknown iOS"), |v| format!("iOS {v}"))
    };
    let sim_target = target
        .deployment_target(LibTargetPlatform::IOSSimulator)
        .await?;
    let device_target = target.deployment_target(LibTargetPlatform::IOS).await?;

    let mut candidates = Vec::new();
    if target.target_kind() != Some(IosArtifactTarget::Device) {
        let mut simulators = AppleSimulator::scan_ios(host).await?;
        simulators.retain(|sim| {
            sim_target
                .as_ref()
                .is_none_or(|floor| sim.supports_deployment_target(floor))
        });
        simulators.sort_by_key(|sim| usize::from(sim.state() != "Booted"));
        candidates.extend(simulators.into_iter().map(|sim| DeviceCandidate {
            label: format!(
                "{} — {} ({})",
                sim.name(),
                ios_version(sim.runtime_version()),
                sim.state()
            ),
            id: sim.udid().to_owned(),
            device: SelectedDevice::AppleSimulator(sim),
        }));
    }

    if target.target_kind() != Some(IosArtifactTarget::Simulator) {
        candidates.extend(
            physical
                .iter()
                .filter(|device| {
                    device.usability().is_ok()
                        && device_target
                            .as_ref()
                            .is_none_or(|floor| device.supports_deployment_target(floor))
                })
                .map(|device| DeviceCandidate {
                    label: format!(
                        "{} — {} ({})",
                        device.name(),
                        ios_version(device.os_version()),
                        match device.transport() {
                            waterui_cli::apple::physical::Transport::Wired => "USB",
                            waterui_cli::apple::physical::Transport::LocalNetwork => "Wi-Fi",
                            waterui_cli::apple::physical::Transport::Other => "paired",
                        }
                    ),
                    id: device.identifier().to_owned(),
                    device: SelectedDevice::ApplePhysical(device.clone()),
                }),
        );
    }
    Ok(candidates)
}

/// Match a `--device` query against paired physical devices.
///
/// Returns `Ok(None)` when nothing matches — the query may still name a
/// simulator. A matched device that cannot run the app (unreachable, no
/// Developer Mode, too-old OS) is an error naming the remedy rather than a
/// silent miss.
async fn select_physical_ios(
    devices: &[ApplePhysicalDevice],
    host: &waterui_cli::toolchain::Host,
    target: IosSelectionTarget<'_>,
    query: &str,
) -> Result<Option<ApplePhysicalDevice>> {
    let matches: Vec<&ApplePhysicalDevice> = devices
        .iter()
        .filter(|device| {
            device.identifier() == query || device.udid() == query || device.name() == query
        })
        .collect();
    let device = match matches.as_slice() {
        [] => return Ok(None),
        [device] => *device,
        candidates => {
            use std::fmt::Write as _;
            let list = candidates.iter().fold(String::new(), |mut out, device| {
                write!(out, "\n  {} ({})", device.name(), device.identifier())
                    .expect("writing to a String cannot fail");
                out
            });
            bail!(
                "Device \"{query}\" matches {} devices; select one by identifier:{list}",
                candidates.len()
            );
        }
    };

    if let Err(reason) = device.usability() {
        bail!("{}", reason.remedy(device));
    }

    if let Some(deployment_target) = target.deployment_target(LibTargetPlatform::IOS).await?
        && !device.supports_deployment_target(&deployment_target)
    {
        bail!(
            "{} runs {}, but this app requires iOS {deployment_target} (IPHONEOS_DEPLOYMENT_TARGET)",
            device.name(),
            device.os_version().map_or_else(
                || String::from("an unknown iOS version"),
                |v| format!("iOS {v}")
            ),
        );
    }

    if let IosSelectionTarget::Project(project) = target {
        // A device build must be signed; check the team resolves now rather
        // than after a multi-minute build.
        waterui_cli::apple::toolchain::resolve_development_team_id(
            host,
            project.manifest().signing().apple_team_id(),
        )
        .await?;
    }

    Ok(Some(device.clone()))
}

async fn check_toolchain_for_backend(
    host: &waterui_cli::toolchain::Host,
    project_root: &Path,
    platform: TargetPlatform,
    backend: TargetBackend,
    android_abi: Option<waterui_cli::android::platform::AndroidAbi>,
) -> Result<Option<waterui_cli::android::KotlinToolchain>> {
    match backend {
        TargetBackend::Apple => {
            let sdk = match platform {
                TargetPlatform::Ios => AppleSdk::IosSimulator,
                TargetPlatform::Macos => AppleSdk::Macos,
                TargetPlatform::Android
                | TargetPlatform::Linux
                | TargetPlatform::Windows
                | TargetPlatform::Web => {
                    bail!("Internal error: Apple backend is not supported on {platform:?}");
                }
            };
            toolchain_checks::check_apple(host, sdk).await?;
        }
        TargetBackend::Gtk4 => {
            if platform != TargetPlatform::Linux {
                bail!("Internal error: GTK4 backend is not supported on {platform:?}");
            }
            toolchain_checks::check_gtk4(host, project_root).await?;
        }
        TargetBackend::Hydrolysis => {
            if platform != TargetPlatform::Macos
                && platform != TargetPlatform::Ios
                && platform != TargetPlatform::Linux
                && platform != TargetPlatform::Windows
                && platform != TargetPlatform::Web
                && platform != TargetPlatform::Android
            {
                bail!("Internal error: hydrolysis backend is not supported on {platform:?}");
            }
            if platform == TargetPlatform::Android {
                let abi = android_abi.ok_or_else(|| {
                    eyre::eyre!("Internal error: Android toolchain check requires a resolved ABI")
                })?;
                return toolchain_checks::check_android_run_for_abis(host, &[abi])
                    .await
                    .map(Some);
            }
            if platform == TargetPlatform::Ios {
                // The device decides the SDK only after this check, so the
                // simulator's toolchain stands for both, as it does for the
                // Apple backend.
                toolchain_checks::check_apple(host, AppleSdk::IosSimulator).await?;
                return Ok(None);
            }
            if platform == TargetPlatform::Web {
                toolchain_checks::check_web(host).await?;
            } else {
                toolchain_checks::check_hydrolysis(host, project_root).await?;
            }
        }
        TargetBackend::WinUi => {
            if platform != TargetPlatform::Windows {
                bail!("Internal error: WinUI backend is not supported on {platform:?}");
            }
            toolchain_checks::check_winui(host).await?;
        }
    }
    Ok(None)
}

async fn find_device(
    shell: &Shell,
    platform: TargetPlatform,
    backend: TargetBackend,
    project: &Project,
    device_id: Option<&str>,
) -> Result<SelectedDevice> {
    // For native desktop Rust backends, always use Local device regardless of platform.
    // Hydrolysis on Android and iOS is the exception: it goes through the
    // same device pipeline the platform's own backend uses.
    if runs_on_local_machine(platform, backend) {
        return Ok(SelectedDevice::Local(Local));
    }

    let spinner = shell.spinner("Scanning for devices...");
    let device = match platform {
        TargetPlatform::Ios => select_ios_device(shell, project, device_id, spinner.as_ref()).await,
        TargetPlatform::Macos => {
            // macOS with Apple backend uses the local machine
            Ok(SelectedDevice::Local(Local))
        }
        TargetPlatform::Android => {
            select_android_device(shell, project.host(), backend, device_id, spinner.as_ref()).await
        }
        TargetPlatform::Linux | TargetPlatform::Windows => {
            // Linux and Windows run on the local machine
            Ok(SelectedDevice::Local(Local))
        }
        TargetPlatform::Web => {
            bail!("web platform does not use the device pipeline");
        }
    };
    if let Some(pb) = spinner {
        pb.finish_and_clear();
    }
    device
}

/// Select the Android target through the shared selection: an explicit
/// `--device` names a connected device serial or an AVD; without one, the
/// remembered last-used device wins, then an unambiguous single candidate,
/// then the picker.
async fn select_android_device(
    shell: &Shell,
    host: &waterui_cli::toolchain::Host,
    backend: TargetBackend,
    device_id: Option<&str>,
    spinner: Option<&indicatif::ProgressBar>,
) -> Result<SelectedDevice> {
    let target = super::select_android_target(
        shell,
        host,
        waterui_cli::water_dir::device_memory_key(
            backend.lib_backend(),
            LibTargetPlatform::Android,
        ),
        device_id,
        spinner,
    )
    .await?;
    Ok(match target {
        AndroidTarget::Device(device) => SelectedDevice::AndroidDevice(device),
        AndroidTarget::Emulator(emulator) => SelectedDevice::AndroidEmulator(emulator),
    })
}

fn device_name(device: &SelectedDevice) -> String {
    match device {
        SelectedDevice::AppleSimulator(sim) => sim.name().to_owned(),
        SelectedDevice::ApplePhysical(dev) => dev.name().to_owned(),
        SelectedDevice::Local(local) => local.name().to_string(),
        SelectedDevice::AndroidDevice(dev) => dev.identifier().to_string(),
        SelectedDevice::AndroidEmulator(emu) => format!("{} (emulator)", emu.avd_name()),
    }
}

const fn platform_name(platform: TargetPlatform) -> &'static str {
    match platform {
        TargetPlatform::Ios => "iOS",
        TargetPlatform::Android => "Android",
        TargetPlatform::Macos => "macOS",
        TargetPlatform::Linux => "Linux",
        TargetPlatform::Windows => "Windows",
        TargetPlatform::Web => "Web",
    }
}

pub(super) const fn backend_name(backend: TargetBackend) -> &'static str {
    match backend {
        TargetBackend::Apple => "Apple",
        TargetBackend::Gtk4 => "GTK4",
        TargetBackend::Hydrolysis => "Hydrolysis",
        TargetBackend::WinUi => "WinUI",
    }
}

/// Whether a run for `platform` with `backend` always executes on this
/// machine: the desktop backends, and Hydrolysis everywhere but on a phone
/// or tablet, which the platform's device pipeline selects.
const fn runs_on_local_machine(platform: TargetPlatform, backend: TargetBackend) -> bool {
    match backend {
        TargetBackend::Gtk4 | TargetBackend::WinUi => true,
        TargetBackend::Hydrolysis => {
            !matches!(platform, TargetPlatform::Android | TargetPlatform::Ios)
        }
        TargetBackend::Apple => false,
    }
}

fn validate_device_arg(
    platform: TargetPlatform,
    backend: TargetBackend,
    device: Option<&str>,
) -> Result<()> {
    if device.is_none() {
        return Ok(());
    }

    if platform == TargetPlatform::Web {
        bail!("--device is not supported with the web platform");
    }

    // Targets without a device dimension always run on this machine; a
    // `--device` there can only be a mistake, so reject it instead of
    // silently ignoring it.
    let local_only = (matches!(backend, TargetBackend::Gtk4 | TargetBackend::Hydrolysis)
        && runs_on_local_machine(platform, backend))
        || (platform, backend) == (TargetPlatform::Macos, TargetBackend::Apple);
    if local_only {
        bail!("--device is not supported: this target always runs on the local machine");
    }
    Ok(())
}

fn validate_log_pipeline_args(
    platform: TargetPlatform,
    logs: Option<CliLogLevel>,
    native_logs: bool,
) -> Result<()> {
    let log_pipeline_unsupported = match platform {
        TargetPlatform::Web => Some("web"),
        _ => None,
    };
    let Some(platform_label) = log_pipeline_unsupported else {
        return Ok(());
    };
    if logs.is_some() {
        bail!("--logs is not supported with the {platform_label} platform");
    }
    if native_logs {
        bail!("--native-logs is not supported with the {platform_label} platform");
    }
    Ok(())
}

/// Handle a device event.
///
pub(super) fn handle_device_event(
    shell: &Shell,
    host: &waterui_cli::toolchain::Host,
    event: DeviceEvent,
    platform_name: &str,
) -> Result<()> {
    match event {
        DeviceEvent::Started => {
            let _ = shell.status("*", "Application started");
            Ok(())
        }
        DeviceEvent::Stopped => {
            let _ = shell.status("o", "Application stopped");
            Ok(())
        }
        DeviceEvent::Stdout { message } => {
            line!(shell, "[stdout] {message}");
            Ok(())
        }
        DeviceEvent::Stderr { message } => {
            warn!(shell, "[stderr] {message}");
            Ok(())
        }
        DeviceEvent::Log { level, message } => {
            let _ = shell.device_log(platform_name, level, message);
            Ok(())
        }
        DeviceEvent::MonitorError { message } => {
            error!(shell, "{message}");
            Ok(())
        }
        DeviceEvent::Exited(exit) => {
            let _ = shell.status("o", exit.terminal_message());
            Ok(())
        }
        DeviceEvent::Crashed(crash) => {
            if let CrashCause::Panic(panic) = crash.cause() {
                let extra = crash.panic_note();
                shell.panic(
                    host,
                    panic,
                    extra.as_deref(),
                    crash
                        .report()
                        .map(waterui_cli::debug::CrashReport::log_path),
                );
            } else {
                error!(shell, "Application crashed: {crash}");
            }
            bail!("application crashed");
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::check_toolchain_for_backend;
    use super::{
        Args, DeviceCandidate, DeviceChoice, SelectedDevice, TargetBackend, TargetPlatform,
        device_android_abi, device_choice, handle_device_event, lib_platform, resolve_platform,
        run_profile, stream_running_events, validate_device_arg,
    };
    use crate::commands::prompt_for_device;
    use clap::Parser as _;
    use std::path::PathBuf;
    #[cfg(unix)]
    use waterui_cli::android::adb::Adb;
    #[cfg(unix)]
    use waterui_cli::android::device::AndroidDevice;
    use waterui_cli::android::device::AndroidEmulator;
    use waterui_cli::android::platform::AndroidAbi;
    use waterui_cli::build::BuildProfile;
    use waterui_cli::device::{ApplicationExit, DeviceEvent, Local, StopRequest};

    /// The run `Args` wrapped in a `Parser` so tests can exercise the real
    /// flag surface instead of constructing the clap struct field by field.
    #[derive(clap::Parser)]
    struct TestCli {
        #[command(flatten)]
        args: Args,
    }

    fn run_args(argv: &[&str]) -> Args {
        let mut full = vec!["water-run"];
        full.extend_from_slice(argv);
        TestCli::try_parse_from(full).expect("run args parse").args
    }

    #[test]
    fn args_debug_reports_the_env_count_not_the_declarations() {
        let args = Args {
            features: super::super::FeatureArgs::default(),
            platform: None,
            backend: None,
            theme: None,
            painter: None,
            device: None,
            artifact: None,
            path: Some(PathBuf::from(".")),
            logs: None,
            native_logs: false,
            env: vec![
                String::from("SECRET_NAME=secret-value"),
                String::from("OTHER_DECL"),
            ],
            tui: false,
            release: false,
            profiling: false,
            debug: false,
            no_dev_server: false,
            offline: false,
            yes: false,
            arguments: Vec::new(),
        };
        let debug = format!("{args:?}");
        assert!(debug.contains("env_declarations: 2"), "{debug}");
        for secret in ["SECRET_NAME", "secret-value", "OTHER_DECL"] {
            assert!(!debug.contains(secret), "{debug}");
        }
    }

    #[test]
    fn artifact_args_parse_launch_arguments_and_suppress_project_dir() {
        let args = run_args(&[
            "--artifact",
            "./Reminders.app",
            "--platform",
            "ios",
            "--device",
            "SIM-UDID",
            "--logs",
            "debug",
            "--env",
            "WATERUI_TRACE",
            "--",
            "--route",
            "inbox",
        ]);
        assert_eq!(args.artifact, Some(PathBuf::from("./Reminders.app")));
        assert_eq!(args.platform, Some(TargetPlatform::Ios));
        assert_eq!(args.device.as_deref(), Some("SIM-UDID"));
        assert_eq!(args.arguments, vec!["--route", "inbox"]);
        assert_eq!(args.project_dir(), None);

        let project_args = run_args(&[]);
        assert_eq!(project_args.project_dir(), Some(std::path::Path::new(".")));
    }

    #[test]
    fn artifact_rejects_build_and_project_flags() {
        for conflict in [
            ["--artifact", "./App.app", "--path", "./app"].as_slice(),
            ["--artifact", "./App.app", "--features", "gpu"].as_slice(),
            ["--artifact", "./App.app", "--backend", "apple"].as_slice(),
            ["--artifact", "./App.app", "--release"].as_slice(),
            ["--artifact", "./App.app", "--debug"].as_slice(),
            ["--artifact", "./App.app", "--offline"].as_slice(),
        ] {
            let mut full = vec!["water-run"];
            full.extend_from_slice(conflict);
            assert!(
                TestCli::try_parse_from(full).is_err(),
                "expected conflict error for {conflict:?}"
            );
        }
    }

    #[test]
    fn populate_run_options_forwards_arguments_and_logs() {
        let args = run_args(&[
            "--artifact",
            "./App.app",
            "--logs",
            "debug",
            "--native-logs",
            "--",
            "--first",
            "second",
        ]);
        let host = waterui_cli::toolchain::Host::new(
            std::iter::empty::<PathBuf>(),
            std::iter::empty::<(&str, &str)>(),
        );
        let mut options = waterui_cli::device::RunOptions::new();
        super::populate_run_options(&host, &args, &mut options).expect("populate run options");
        assert_eq!(
            options.log_level(),
            Some(waterui_cli::device::LogLevel::Debug)
        );
        assert!(options.native_logs());
        assert_eq!(options.arguments(), &["--first", "second"]);
    }

    #[cfg(unix)]
    #[test]
    fn artifact_ios_device_selection_honors_simulator_target_and_min_os() {
        use super::{IosSelectionTarget, select_ios_device_for};
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().expect("tempdir");
        let bin = temp.path().join("bin");
        std::fs::create_dir_all(&bin).expect("bin dir");
        let sim_data = temp.path().join("sim-data");
        std::fs::create_dir_all(&sim_data).expect("sim data");
        let xcrun = bin.join("xcrun");
        let sim_json = format!(
            "{{\"runtimes\":[{{\"identifier\":\"com.apple.CoreSimulator.SimRuntime.iOS-17-0\",\"version\":\"17.0\"}},{{\"identifier\":\"com.apple.CoreSimulator.SimRuntime.iOS-18-0\",\"version\":\"18.0\"}}],\"devices\":{{\"com.apple.CoreSimulator.SimRuntime.iOS-17-0\":[{{\"dataPath\":\"{sim}\",\"logPath\":\"{sim}\",\"udid\":\"OLD-SIM\",\"isAvailable\":true,\"deviceTypeIdentifier\":\"com.apple.CoreSimulator.SimDeviceType.iPhone-15\",\"state\":\"Shutdown\",\"name\":\"iPhone 15\"}}],\"com.apple.CoreSimulator.SimRuntime.iOS-18-0\":[{{\"dataPath\":\"{sim}\",\"logPath\":\"{sim}\",\"udid\":\"NEW-SIM\",\"isAvailable\":true,\"deviceTypeIdentifier\":\"com.apple.CoreSimulator.SimDeviceType.iPhone-16\",\"state\":\"Shutdown\",\"name\":\"iPhone 16\"}}]}}}}",
            sim = sim_data.display()
        );
        std::fs::write(
            &xcrun,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"simctl\" ] && [ \"$2\" = \"list\" ]; then\n\
                   printf '%s\\n' '{sim_json}'\n\
                   exit 0\n\
                 fi\n\
                 exit 1\n"
            ),
        )
        .expect("write fake xcrun");
        std::fs::set_permissions(&xcrun, std::fs::Permissions::from_mode(0o755))
            .expect("chmod xcrun");

        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).expect("home");
        let host = waterui_cli::toolchain::Host::new(
            [bin],
            [
                ("HOME", home.as_os_str()),
                ("USERPROFILE", home.as_os_str()),
            ],
        );
        let shell = crate::shell::Shell::new(false);
        let min_os = semver::Version::new(18, 0, 0);
        let selected = smol::block_on(select_ios_device_for(
            &shell,
            &host,
            IosSelectionTarget::Artifact {
                min_os: Some(&min_os),
                target_kind: Some(waterui_cli::artifact::IosArtifactTarget::Simulator),
            },
            None,
            None,
        ))
        .expect("must pick iOS 18 simulator");
        match selected {
            SelectedDevice::AppleSimulator(sim) => assert_eq!(sim.udid(), "NEW-SIM"),
            _ => panic!("expected simulator"),
        }
    }

    #[test]
    fn args_parse_the_hydrolysis_theme_override() {
        let args = run_args(&["--theme", "glass"]);
        assert_eq!(
            args.theme,
            Some(waterui_cli::backend::HydrolysisTheme::Glass)
        );
        assert_eq!(run_args(&[]).theme, None);
    }

    #[test]
    fn run_profile_defaults_to_backend_development_profile() {
        // `water run` and `water build` share the generated crates' Cargo
        // target directory; if their flag-free defaults ever disagree, every
        // dependency unit re-fingerprints and the run cold-compiles the whole
        // graph (nightly "Fresh user / Windows" timeout).
        use clap::ValueEnum;
        let args = run_args(&[]);
        for backend in TargetBackend::value_variants() {
            assert_eq!(
                run_profile(&args, *backend),
                backend.lib_backend().default_development_profile(),
                "{backend:?} flag-free profile drifted from the backend default"
            );
        }
        assert_eq!(
            run_profile(&args, TargetBackend::Hydrolysis),
            BuildProfile::Optimized
        );
        assert_eq!(
            run_profile(&args, TargetBackend::Apple),
            BuildProfile::Debug
        );
    }

    #[test]
    fn run_profile_flags_override_the_default() {
        assert_eq!(
            run_profile(&run_args(&["--debug"]), TargetBackend::Hydrolysis),
            BuildProfile::Debug
        );
        assert_eq!(
            run_profile(&run_args(&["--release"]), TargetBackend::Hydrolysis),
            BuildProfile::Release
        );
        assert_eq!(
            run_profile(&run_args(&["--profiling"]), TargetBackend::Hydrolysis),
            BuildProfile::Profiling
        );
    }

    /// Legacy assignments can reach the parser before workflow validation;
    /// Debug must hide the whole declaration while retaining device details.
    #[test]
    fn the_args_debug_hides_legacy_assignments_after_parsing() {
        let args = run_args(&[
            "--platform",
            "android",
            "--device",
            "pixel-9-pro",
            "--env",
            "WATERUI_INSPECTOR_TOKEN=s3cret-runtime-token",
        ]);
        let rendered = format!("{args:?}");
        assert!(!rendered.contains("s3cret-runtime-token"), "{rendered}");
        assert!(!rendered.contains("WATERUI_INSPECTOR_TOKEN"), "{rendered}");
        assert!(rendered.contains("env_declarations: 1"), "{rendered}");
        assert!(rendered.contains("pixel-9-pro"), "{rendered}");
        assert!(rendered.contains("Android"), "{rendered}");
    }

    #[test]
    fn only_gtk4_and_winui_are_experimental() {
        use clap::ValueEnum;
        for backend in TargetBackend::value_variants() {
            assert_eq!(
                backend.is_experimental(),
                matches!(backend, TargetBackend::Gtk4 | TargetBackend::WinUi),
                "{backend:?} experimental flag drifted"
            );
        }
    }

    #[test]
    fn rejects_device_with_desktop_backend() {
        let err = validate_device_arg(TargetPlatform::Linux, TargetBackend::Gtk4, Some("foo"))
            .expect_err("gtk4 with --device should fail");
        assert!(err.to_string().contains("--device is not supported"));
        let err = validate_device_arg(
            TargetPlatform::Linux,
            TargetBackend::Hydrolysis,
            Some("foo"),
        )
        .expect_err("hydrolysis with --device should fail");
        assert!(err.to_string().contains("--device is not supported"));
    }

    #[test]
    fn accepts_device_with_non_gtk4_backend() {
        assert!(
            validate_device_arg(TargetPlatform::Ios, TargetBackend::Apple, Some("sim-1")).is_ok()
        );
    }

    #[test]
    fn rejects_device_on_local_only_targets() {
        // The Apple backend on macOS has exactly one device — this machine —
        // so --device can only be a mistake.
        let err = validate_device_arg(TargetPlatform::Macos, TargetBackend::Apple, Some("foo"))
            .expect_err("apple/macos with --device should fail");
        assert!(err.to_string().contains("--device is not supported"));
        let err = validate_device_arg(TargetPlatform::Web, TargetBackend::Hydrolysis, Some("foo"))
            .expect_err("web with --device should fail");
        assert!(err.to_string().contains("--device is not supported"));
    }

    #[test]
    fn device_choice_prefers_remembered_device() {
        let candidates = vec![
            device_candidate("sim-1"),
            device_candidate("phys-1"),
            device_candidate("sim-2"),
        ];
        match device_choice(&candidates, Some("phys-1")) {
            DeviceChoice::Use(1, false) => {}
            other => panic!("expected Use(1, false), got {other:?}"),
        }
    }

    #[test]
    fn device_choice_reports_stale_memory() {
        let candidates = vec![device_candidate("sim-1")];
        match device_choice(&candidates, Some("gone")) {
            DeviceChoice::Stale(id) => assert_eq!(id, "gone"),
            other => panic!("expected Stale, got {other:?}"),
        }
    }

    #[test]
    fn device_choice_single_candidate_is_unambiguous() {
        let candidates = vec![device_candidate("sim-1")];
        match device_choice(&candidates, None) {
            DeviceChoice::Use(0, false) => {}
            other => panic!("expected Use(0, false), got {other:?}"),
        }
    }

    #[test]
    fn device_choice_multiple_candidates_prompts() {
        let candidates = vec![device_candidate("a"), device_candidate("b")];
        assert!(matches!(
            device_choice(&candidates, None),
            DeviceChoice::Prompt
        ));
    }

    #[test]
    fn non_interactive_multi_device_error_lists_candidates() {
        let shell = crate::shell::Shell::new(true);
        let candidates = [device_candidate("serial-a"), device_candidate("avd-b")];
        let options: Vec<(&str, &str)> = candidates
            .iter()
            .map(|candidate| (candidate.label.as_str(), candidate.id.as_str()))
            .collect();
        let err = prompt_for_device(&shell, "Pick", &options, None)
            .expect_err("non-interactive runs cannot pick");
        let message = err.to_string();
        assert!(message.contains("--device"));
        assert!(message.contains("serial-a") && message.contains("avd-b"));
    }

    fn device_candidate(id: &str) -> DeviceCandidate {
        DeviceCandidate {
            device: SelectedDevice::Local(Local),
            id: id.to_owned(),
            label: id.to_owned(),
        }
    }

    #[test]
    fn clean_device_exit_stops_without_error() {
        let shell = crate::shell::Shell::new(false);
        handle_device_event(
            &shell,
            &waterui_cli::toolchain::Host::current(),
            DeviceEvent::Exited(ApplicationExit::completed()),
            "test",
        )
        .expect("clean device exit should not fail water run");
    }

    fn monitored_stop_result(
        report_monitor_error: bool,
    ) -> (eyre::Result<()>, Option<waterui_cli::device::StopRequest>) {
        let shell = crate::shell::Shell::new(false);
        let (running, sender, control) = waterui_cli::device::Running::new();
        let (request_tx, request_rx) = smol::channel::bounded(1);
        let (interrupt_sender, interrupts) = smol::channel::unbounded();
        interrupt_sender
            .try_send(())
            .expect("queue the stop interrupt");

        smol::spawn(async move {
            let request = control.recv().await.ok();
            let _ = request_tx.try_send(request);
            if report_monitor_error {
                sender
                    .send(DeviceEvent::MonitorError {
                        message:
                            "The app did not exit within the 5s termination grace period; killing it"
                                .to_string(),
                    })
                    .await
                    .expect("send the monitor error");
            }
            sender
                .send(DeviceEvent::Exited(ApplicationExit::user_closed()))
                .await
                .expect("send the terminal event");
        })
        .detach();

        let log_label = super::backend_name(TargetBackend::Hydrolysis);
        let host = waterui_cli::toolchain::Host::current();
        #[cfg(target_os = "macos")]
        let result = smol::block_on(stream_running_events(
            &shell, &host, running, interrupts, log_label, &mut None,
        ));
        #[cfg(not(target_os = "macos"))]
        let result = smol::block_on(stream_running_events(
            &shell, &host, running, interrupts, log_label,
        ));

        let request = request_rx.try_recv().ok().flatten();
        (result, request)
    }

    #[test]
    fn stop_after_a_monitor_error_fails_the_run() {
        let (result, request) = monitored_stop_result(true);
        assert_eq!(request, Some(StopRequest::Terminate));
        let error = result.expect_err("a stop that reported an error fails water run");
        assert_eq!(error.to_string(), "the run's monitor reported 1 error(s)");
    }

    #[test]
    fn plain_stop_succeeds() {
        let (result, request) = monitored_stop_result(false);
        assert_eq!(request, Some(StopRequest::Terminate));
        result.expect("a plain stop exits 0");
    }

    #[test]
    fn android_abi_follows_the_device() {
        // The ABI is a property of the selected device: a desktop run
        // selects the local machine and resolves no ABI, whatever backend
        // the run uses — Hydrolysis included. An AVD's ABI comes from its
        // config.
        let home = tempfile::tempdir().expect("a scratch home");
        let avd = home.path().join(".android/avd/Pixel_API_37.avd");
        std::fs::create_dir_all(&avd).expect("create the AVD dir");
        std::fs::write(avd.join("config.ini"), "abi.type=arm64-v8a\n").expect("write the AVD");
        let host = waterui_cli::toolchain::Host::new(
            std::iter::empty::<std::path::PathBuf>(),
            [
                ("HOME", home.path().as_os_str()),
                ("USERPROFILE", home.path().as_os_str()),
            ],
        );
        let emulator = smol::block_on(AndroidEmulator::open(&host, "Pixel_API_37".to_string()))
            .expect("the AVD opens");
        assert_eq!(
            device_android_abi(&SelectedDevice::AndroidEmulator(emulator)),
            Some(AndroidAbi::Arm64V8a)
        );
        assert_eq!(device_android_abi(&SelectedDevice::Local(Local)), None);
    }

    /// A connected device's ABI is the one its scan read. The device holds an
    /// `adb` client, which exists only once `start-server` ran — here a
    /// stand-in `adb` in a scratch SDK that answers the scan, so no live
    /// server is involved. A Windows `adb.exe` cannot be a script, so this
    /// half is Unix-only.
    #[test]
    #[cfg(unix)]
    fn android_abi_follows_a_connected_device() {
        use std::os::unix::fs::PermissionsExt as _;

        let sdk = tempfile::tempdir().expect("a scratch SDK");
        let adb = sdk.path().join("platform-tools/adb");
        std::fs::create_dir_all(adb.parent().expect("platform-tools")).expect("platform-tools");
        std::fs::write(
            &adb,
            "#!/bin/sh\ncase \"$*\" in\n  \"devices -l\") printf 'List of devices attached\\nserial-1 device\\n' ;;\n  *getprop*) printf 'arm64-v8a\\n' ;;\nesac\nexit 0\n",
        )
        .expect("write the stand-in adb");
        std::fs::set_permissions(&adb, std::fs::Permissions::from_mode(0o755))
            .expect("make the stand-in adb executable");
        let host = waterui_cli::toolchain::Host::new(
            std::iter::empty::<std::path::PathBuf>(),
            [("ANDROID_SDK_ROOT", sdk.path().as_os_str())],
        );
        let adb = smol::block_on(Adb::locate(&host)).expect("the stand-in adb starts");
        let device = smol::block_on(AndroidDevice::scan_with_adb(&host, &adb))
            .expect("the stand-in adb scans")
            .into_iter()
            .next()
            .expect("the scan reports serial-1");
        assert_eq!(
            device_android_abi(&SelectedDevice::AndroidDevice(device)),
            Some(AndroidAbi::Arm64V8a)
        );
    }

    #[cfg(unix)]
    fn fake_android_run_host(
        installed_targets: &[&str],
    ) -> (tempfile::TempDir, waterui_cli::toolchain::Host) {
        use std::ffi::OsString;
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().expect("create scratch Android host");
        let fake_tool = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/toolchain/testdata/fake_tools.sh"
        );
        let install_tool = |path: PathBuf| {
            std::fs::create_dir_all(path.parent().expect("tool parent")).expect("create tool dir");
            std::fs::copy(fake_tool, &path).expect("copy fake tool");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake tool");
        };

        let bin = root.path().join("bin");
        let home = root.path().join("home");
        let responses = root.path().join("responses");
        let sdk = root.path().join("sdk");
        std::fs::create_dir_all(&home).expect("create fake home");
        std::fs::create_dir_all(&responses).expect("create fake responses");

        install_tool(sdk.join("cmdline-tools/latest/bin/sdkmanager"));
        install_tool(sdk.join("platform-tools/adb"));
        install_tool(
            sdk.join("ndk/29.0.14206865/toolchains/llvm/prebuilt/test-host/bin/aarch64-linux-android33-clang"),
        );
        std::fs::create_dir_all(sdk.join("platforms/android-36")).expect("create platform dir");
        std::fs::write(sdk.join("platforms/android-36/android.jar"), "")
            .expect("write android.jar");
        std::fs::create_dir_all(sdk.join("build-tools/36.0.0/lib"))
            .expect("create build-tools dir");
        std::fs::write(sdk.join("build-tools/36.0.0/lib/d8.jar"), "").expect("write d8.jar");

        for tool in ["cmake", "java", "kotlinc", "rustup"] {
            install_tool(bin.join(tool));
        }
        std::fs::write(
            responses.join("RUSTUP_ACTIVE_TOOLCHAIN"),
            "stable-x86_64-unknown-fake (default)\n",
        )
        .expect("write active toolchain response");
        std::fs::write(
            responses.join("RUSTUP_INSTALLED_TARGETS"),
            format!("{}\n", installed_targets.join("\n")),
        )
        .expect("write installed targets response");

        let host = waterui_cli::toolchain::Host::new(
            [bin],
            [
                (OsString::from("HOME"), home.as_os_str().to_os_string()),
                (
                    OsString::from("USERPROFILE"),
                    home.as_os_str().to_os_string(),
                ),
                (
                    OsString::from("WATERUI_FAKE_RESPONSES"),
                    responses.into_os_string(),
                ),
                (OsString::from("ANDROID_SDK_ROOT"), sdk.into_os_string()),
                (
                    OsString::from("WATERUI_FAKE_JAVA_VERSION"),
                    OsString::from(waterui_cli::build_info::ANDROID_JDK_VERSION),
                ),
                (
                    OsString::from("WATERUI_FAKE_KOTLINC_VERSION"),
                    OsString::from(waterui_cli::build_info::ANDROID_KOTLIN_VERSION),
                ),
            ],
        );
        (root, host)
    }

    #[test]
    #[cfg(unix)]
    fn android_run_toolchain_check_requires_only_the_selected_device_abi() {
        let (root, host) = fake_android_run_host(&["x86_64-linux-android"]);
        smol::block_on(check_toolchain_for_backend(
            &host,
            root.path(),
            TargetPlatform::Android,
            TargetBackend::Hydrolysis,
            Some(AndroidAbi::X86_64),
        ))
        .expect("water run Android check must pass when only the device's ABI target is installed");

        let error = smol::block_on(check_toolchain_for_backend(
            &host,
            root.path(),
            TargetPlatform::Android,
            TargetBackend::Hydrolysis,
            Some(AndroidAbi::Arm64V8a),
        ))
        .expect_err("water run Android check must fail when the selected device's ABI is missing");
        assert!(
            error.to_string().contains("Android Rust Targets"),
            "{error}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resolve_platform_defaults_to_host_on_macos() {
        assert_eq!(resolve_platform(None), TargetPlatform::Macos);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn resolve_platform_defaults_to_host_on_linux() {
        assert_eq!(resolve_platform(None), TargetPlatform::Linux);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn resolve_platform_defaults_to_host_on_windows() {
        assert_eq!(resolve_platform(None), TargetPlatform::Windows);
    }

    #[test]
    fn desktop_platform_must_match_the_host() {
        // `--platform linux` resolves host-native (`Triple::host()`), so on a
        // macOS host it would build a darwin binary — reject it instead.
        let err = waterui_cli::platform::ensure_desktop_platform_is_host(
            TargetPlatform::Linux.desktop_os(),
            "macos",
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "`--platform linux` targets the host; this host is macos."
        );
        assert!(
            waterui_cli::platform::ensure_desktop_platform_is_host(
                TargetPlatform::Linux.desktop_os(),
                "linux"
            )
            .is_ok()
        );
        // Device and web platforms carry their own triples.
        for platform in [
            TargetPlatform::Ios,
            TargetPlatform::Android,
            TargetPlatform::Web,
        ] {
            assert!(
                waterui_cli::platform::ensure_desktop_platform_is_host(
                    platform.desktop_os(),
                    "linux"
                )
                .is_ok()
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn desktop_backend_platform_must_match_macos_host() {
        assert!(
            TargetBackend::Gtk4
                .lib_backend()
                .validate_host_support(lib_platform(TargetPlatform::Macos))
                .is_err()
        );
        assert!(
            TargetBackend::Hydrolysis
                .lib_backend()
                .validate_host_support(lib_platform(TargetPlatform::Macos))
                .is_ok()
        );
        assert!(
            TargetBackend::Gtk4
                .lib_backend()
                .validate_host_support(lib_platform(TargetPlatform::Linux))
                .is_err()
        );
        assert!(
            TargetBackend::Hydrolysis
                .lib_backend()
                .validate_host_support(lib_platform(TargetPlatform::Linux))
                .is_err()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_backend_platform_must_match_linux_host() {
        assert!(
            TargetBackend::Gtk4
                .lib_backend()
                .validate_host_support(lib_platform(TargetPlatform::Linux))
                .is_ok()
        );
        assert!(
            TargetBackend::Hydrolysis
                .lib_backend()
                .validate_host_support(lib_platform(TargetPlatform::Linux))
                .is_ok()
        );
        assert!(
            TargetBackend::Gtk4
                .lib_backend()
                .validate_host_support(lib_platform(TargetPlatform::Macos))
                .is_err()
        );
        assert!(
            TargetBackend::Hydrolysis
                .lib_backend()
                .validate_host_support(lib_platform(TargetPlatform::Macos))
                .is_err()
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn desktop_backend_platform_must_match_windows_host() {
        assert!(
            TargetBackend::Hydrolysis
                .lib_backend()
                .validate_host_support(lib_platform(TargetPlatform::Windows))
                .is_ok()
        );
        assert!(
            TargetBackend::Gtk4
                .lib_backend()
                .validate_host_support(lib_platform(TargetPlatform::Windows))
                .is_err()
        );
        assert!(
            TargetBackend::Hydrolysis
                .lib_backend()
                .validate_host_support(lib_platform(TargetPlatform::Macos))
                .is_err()
        );
    }
}
