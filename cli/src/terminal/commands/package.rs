//! `water package` command implementation.

use std::path::{Path, PathBuf};

use clap::{Args as ClapArgs, ValueEnum};
use eyre::{Result, bail};

use crate::shell::Shell;
use crate::{header, success};
use waterui_cli::toolchain_checks;
use waterui_cli::{
    android::platform::AndroidAbi,
    apple::{
        platform::{build_rust_lib, package_apple, stage_packaged_host_library},
        toolchain::AppleSdk,
    },
    build::{BuildOptions, BuildProfile, BuiltTarget, stage_dxc_runtime},
    device::Artifact,
    gtk4::platform::{build_gtk4, package_gtk4},
    hydrolysis::{
        android::{self as hydrolysis_android, HydrolysisAndroidPainter},
        platform::{build_hydrolysis, package_hydrolysis},
    },
    package_output::place_in_project,
    platform::{
        DeviceSigning, PackageAudience, PackageOptions, TargetBackend as LibTargetBackend,
        TargetPlatform as LibTargetPlatform,
    },
    project::{ManagedBackends, Project},
    winui::platform::{build_winui, package_winui},
};

/// Target platform for packaging.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TargetPlatform {
    /// iOS (physical device).
    Ios,
    /// iOS Simulator.
    IosSimulator,
    /// Android.
    Android,
    /// macOS.
    Macos,
    /// Linux.
    Linux,
    /// Windows.
    Windows,
    /// Web.
    Web,
}

/// The package a Linux build is written as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum LinuxFormat {
    /// The staged app directory.
    #[default]
    Dir,
    /// A Debian package installing the app and its services.
    Deb,
    /// An RPM package installing the app and its services.
    Rpm,
}

impl LinuxFormat {
    const fn lib(self) -> waterui_cli::platform::LinuxPackageFormat {
        match self {
            Self::Dir => waterui_cli::platform::LinuxPackageFormat::Dir,
            Self::Deb => waterui_cli::platform::LinuxPackageFormat::Deb,
            Self::Rpm => waterui_cli::platform::LinuxPackageFormat::Rpm,
        }
    }
}

/// Target backend for packaging.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TargetBackend {
    /// Apple backend (UIKit/AppKit).
    Apple,
    /// GTK4 backend.
    Gtk4,
    /// Hydrolysis backend.
    Hydrolysis,
    /// `WinUI` backend.
    #[value(name = "winui")]
    WinUi,
}

impl TargetBackend {
    const fn from_lib(backend: LibTargetBackend) -> Self {
        match backend {
            LibTargetBackend::Apple => Self::Apple,
            LibTargetBackend::Gtk4 => Self::Gtk4,
            LibTargetBackend::Hydrolysis => Self::Hydrolysis,
            LibTargetBackend::WinUi => Self::WinUi,
        }
    }

    /// Whether the backend is experimental — shipped without full testing
    /// ahead of milestone releases — so selecting it asks for confirmation.
    const fn is_experimental(self) -> bool {
        self.cli_backend().lib_backend().is_experimental()
    }

    /// The shared command-line backend this packaging backend is.
    const fn cli_backend(self) -> super::TargetBackend {
        match self {
            Self::Apple => super::TargetBackend::Apple,
            Self::Gtk4 => super::TargetBackend::Gtk4,
            Self::Hydrolysis => super::TargetBackend::Hydrolysis,
            Self::WinUi => super::TargetBackend::WinUi,
        }
    }
}

/// Target architecture for Android builds.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum AndroidArch {
    /// ARM64 (arm64-v8a) - modern Android devices
    Arm64,
    /// `x86_64` - emulators on Intel/AMD
    X86_64,
    /// `ARMv7` (armeabi-v7a) - older 32-bit devices
    Armv7,
    /// x86 - older 32-bit emulators
    X86,
}

impl AndroidArch {
    /// Convert to Android ABI string.
    const fn to_abi(self) -> AndroidAbi {
        match self {
            Self::Arm64 => AndroidAbi::Arm64V8a,
            Self::X86_64 => AndroidAbi::X86_64,
            Self::Armv7 => AndroidAbi::ArmeabiV7a,
            Self::X86 => AndroidAbi::X86,
        }
    }
}

/// Arguments for the package command.
#[derive(ClapArgs, Debug)]
// CLI flag structs collect booleans by nature; each flag is a documented
// `--flag`, not structural state.
#[expect(
    clippy::struct_excessive_bools,
    reason = "every boolean is a documented --flag, not structural state — the shape follows the CLI surface"
)]
pub struct Args {
    #[command(flatten)]
    features: super::FeatureArgs,

    /// Target platform to package for.
    #[arg(short, long, value_enum)]
    platform: TargetPlatform,

    /// Backend to use (must agree with any Water.toml platform declaration).
    #[arg(short, long, value_enum)]
    backend: Option<TargetBackend>,

    /// Android painter the Hydrolysis host draws with (gpu, cpu, hwui).
    /// Only valid with `--platform android --backend hydrolysis`; the
    /// `[hydrolysis] painter` table in `Water.toml` is the project
    /// default when omitted.
    #[arg(long, value_enum)]
    painter: Option<HydrolysisAndroidPainter>,

    #[command(flatten)]
    profile: ProfileArgs,

    /// Package for store distribution (App Store, Play Store).
    #[arg(long)]
    distribution: bool,

    /// Leave a release build unsigned, for a host with no signing identity
    /// (CI, a build VM). Applies to iOS device builds with the Apple backend
    /// and Android builds with the Hydrolysis backend. Linkage and
    /// profile are those of the signed build; sign the artifact (`codesign`,
    /// `apksigner`) before installing it. On Android it combines with
    /// `--distribution` to produce an unsigned AAB; on iOS it does not.
    #[arg(long)]
    unsigned: bool,

    /// Hardware UDID of the iOS device the package is provisioned for; the
    /// embedded development profile is selected — or requested from Xcode —
    /// to cover that device. Only valid with `--platform ios`.
    #[arg(long)]
    device: Option<String>,

    /// Project directory path (defaults to current directory).
    #[arg(long, default_value = ".")]
    path: PathBuf,

    /// Target architectures for Android (comma-separated).
    /// Examples: --arch arm64, --arch `arm64,x86-64`
    /// Required when packaging Android backend.
    #[arg(long, value_enum, value_delimiter = ',')]
    arch: Vec<AndroidArch>,

    /// Package without accessing the network — the same switch as
    /// `cargo build --offline`, and `CARGO_NET_OFFLINE` is honoured the same
    /// way. A declared font missing from the font cache then fails the
    /// packaging instead of being fetched.
    #[arg(long)]
    offline: bool,

    /// The package a Linux build is written as: the staged directory, or a
    /// deb or rpm that installs the app and enables the services its
    /// dependencies declare. Only valid with `--platform linux`.
    #[arg(long, value_enum)]
    format: Option<LinuxFormat>,

    /// Skip the confirmation prompt required by experimental backends
    /// (needed in non-interactive environments).
    #[arg(short = 'y', long)]
    yes: bool,
}

impl Args {
    /// The project directory this command works on.
    pub(crate) fn project_dir(&self) -> &std::path::Path {
        &self.path
    }
}

/// The build profile flags: at most one of them, and `release` when neither is
/// given — `water package` builds what users ship unless asked otherwise.
#[derive(ClapArgs, Debug)]
#[group(multiple = false)]
struct ProfileArgs {
    /// Build the shipped `release` profile. This is the default; the flag
    /// states it explicitly.
    #[arg(long)]
    release: bool,

    /// Build the unoptimized `dev` profile instead of the shipped `release`
    /// profile.
    #[arg(long, conflicts_with = "distribution")]
    debug: bool,
}

impl ProfileArgs {
    const fn build_profile(&self) -> BuildProfile {
        if self.release || !self.debug {
            BuildProfile::Release
        } else {
            BuildProfile::Debug
        }
    }
}

impl Args {
    /// The profile the package builds.
    const fn profile(&self) -> BuildProfile {
        self.profile.build_profile()
    }
}

struct PackagingContext {
    project: Project,
    backend: TargetBackend,
    build_options: BuildOptions,
    /// The final package options the Gradle/Xcode step runs with, resolved
    /// alongside the signing plan so the plan binds to exactly these values.
    package_options: PackageOptions,
    /// The Android signing plan resolved before the Rust builds — bound to
    /// this project and `package_options`. `None` on every other platform.
    prepared_signing: Option<waterui_cli::android::signing::PreparedSigning>,
}

/// Run the package command.
pub async fn run(shell: &Shell, args: Args) -> Result<()> {
    // The packaging context carries the opened project, the resolved backend and
    // the build options; on Windows that future crosses clippy's `large_futures`
    // threshold (16 KiB), so it is pinned on the heap instead of the caller's stack.
    let Some(context) = Box::pin(prepare_packaging_context(shell, &args)).await? else {
        return Ok(());
    };
    print_packaging_header(
        shell,
        &context.project,
        args.platform,
        context.backend,
        args.profile(),
        args.distribution,
    );
    let kotlin_toolchain = check_packaging_toolchain(
        shell,
        context.project.root(),
        args.platform,
        context.backend,
        &args.arch,
    )
    .await?;
    // The per-backend artifact builds cross clippy's `large_futures` threshold
    // (16 KiB) on Windows, so the future is pinned on the heap.
    let built = Box::pin(build_packaging_artifacts(
        shell,
        &args,
        &context,
        kotlin_toolchain.as_ref(),
    ))
    .await?;
    // The packaging step's future crosses the same threshold, so it is
    // pinned too.
    Box::pin(package_artifact(shell, &args, &context, built.as_ref())).await
}

async fn prepare_packaging_context(shell: &Shell, args: &Args) -> Result<Option<PackagingContext>> {
    let project_path = crate::project_path::canonicalize(&args.path)?;
    let manifest = waterui_cli::project::Manifest::open(project_path.join("Water.toml")).await?;
    let backend = TargetBackend::from_lib(waterui_cli::project::resolve_backend(
        &manifest,
        lib_platform(args.platform),
        args.backend
            .map(|backend| backend.cli_backend().lib_backend()),
    )?);
    // Hydrolysis on Android and iOS opens no managed backend crate: its
    // runtime is the Hydrolysis launcher crate `ensure_generated_backend`
    // produces.
    let managed_backends = ManagedBackends::for_target(
        lib_platform(args.platform),
        backend.cli_backend().lib_backend(),
    );
    let project = Project::open_for_build(
        &waterui_cli::toolchain::Host::current().with_offline(args.offline),
        &project_path,
        managed_backends,
    )
    .await?;
    if project.manifest().package().embedded() {
        bail!(
            "`water package` does not apply to embedded projects: `water build` already produces the host-consumable artifact"
        );
    }

    validate_arch_args(args.platform, backend, &args.arch)?;
    validate_unsigned_args(
        args.platform,
        backend,
        args.profile(),
        args.unsigned,
        args.distribution,
    )?;
    validate_device_args(args.platform, args.device.as_deref(), args.unsigned)?;
    backend
        .cli_backend()
        .lib_backend()
        .validate_host_support(lib_platform(args.platform))?;
    if args.format.is_some() && args.platform != TargetPlatform::Linux {
        bail!("--format only applies to `--platform linux`");
    }
    if args.painter.is_some()
        && !(args.platform == TargetPlatform::Android && backend == TargetBackend::Hydrolysis)
    {
        bail!("--painter only applies to `--platform android --backend hydrolysis`");
    }

    // Resolve the Android signing plan once, before the Rust builds: a
    // release package without `[signing.android.release]` (and without
    // `--unsigned`), or a debug package with an invalid
    // `[signing.android.debug]`, fails here before compilation. The plan is
    // bound to this project and to the final package options, and the Gradle
    // step re-proves that binding instead of re-probing the manifest and the
    // environment. `[signing.android]` is an Android platform contract,
    // resolved here for every Android package.
    let package_options = PackageOptions::packaging(
        if args.distribution {
            PackageAudience::Distribution
        } else {
            PackageAudience::Development
        },
        args.profile().is_development(),
    )
    .with_device_signing(if args.unsigned {
        DeviceSigning::Unsigned
    } else {
        DeviceSigning::Automatic
    })
    .with_device_udid(args.device.clone())
    .with_linux_format(args.format.unwrap_or_default().lib())
    .with_progress(shell.build_progress());
    let prepared_signing = (lib_platform(args.platform) == LibTargetPlatform::Android)
        .then(|| {
            waterui_cli::android::signing::PreparedSigning::resolve(&project, &package_options)
        })
        .transpose()?;

    if backend.is_experimental()
        && !super::confirm_experimental_backend(shell, backend_name(backend), args.yes)?
    {
        return Ok(None);
    }
    let project = super::ensure_generated_backend(shell, project, backend.cli_backend()).await?;

    let mut build_options = BuildOptions::packaging(args.profile())
        .with_progress(shell.build_progress())
        .with_features(args.features.values());
    if let Some(stow_path) =
        super::detect_stow_path(shell, &waterui_cli::toolchain::Host::current()).await
    {
        build_options = build_options.with_stow(stow_path);
    }

    Ok(Some(PackagingContext {
        project,
        backend,
        build_options,
        package_options,
        prepared_signing,
    }))
}

fn print_packaging_header(
    shell: &Shell,
    project: &Project,
    platform: TargetPlatform,
    backend: TargetBackend,
    profile: BuildProfile,
    distribution: bool,
) {
    let mode = if profile.is_release() {
        "release"
    } else {
        "debug"
    };
    let dist = if distribution { " (distribution)" } else { "" };
    header!(
        shell,
        "Packaging {} for {} via {} ({}){}",
        project.crate_name(),
        platform_name(platform),
        backend_name(backend),
        mode,
        dist
    );
}

async fn check_packaging_toolchain(
    shell: &Shell,
    project_root: &Path,
    platform: TargetPlatform,
    backend: TargetBackend,
    arch: &[AndroidArch],
) -> Result<Option<waterui_cli::android::KotlinToolchain>> {
    let spinner = shell.spinner("Checking toolchain...");
    let kotlin_toolchain = check_toolchain_for_backend(
        &waterui_cli::toolchain::Host::current(),
        project_root,
        platform,
        backend,
        arch,
    )
    .await?;
    if let Some(pb) = spinner {
        pb.finish_and_clear();
    }
    success!(shell, "Toolchain ready");
    Ok(kotlin_toolchain)
}

async fn build_packaging_artifacts(
    shell: &Shell,
    args: &Args,
    context: &PackagingContext,
    kotlin_toolchain: Option<&waterui_cli::android::KotlinToolchain>,
) -> Result<Option<BuiltTarget>> {
    match context.backend {
        TargetBackend::Apple => {
            Box::pin(build_apple_packaging_artifacts(
                shell,
                &context.project,
                args.platform,
                context.build_options.clone(),
            ))
            .await
        }
        TargetBackend::Gtk4 => {
            build_gtk4_packaging_artifacts(shell, &context.project, context.build_options.clone())
                .await
        }
        TargetBackend::Hydrolysis => {
            Box::pin(build_hydrolysis_packaging_artifacts(
                shell,
                &context.project,
                args.platform,
                &args.arch,
                context.build_options.clone(),
                kotlin_toolchain,
                hydrolysis_android::resolve_painter(&context.project, args.painter),
            ))
            .await
        }
        TargetBackend::WinUi => {
            build_winui_packaging_artifacts(shell, &context.project, context.build_options.clone())
                .await
        }
    }
}

async fn build_apple_packaging_artifacts(
    shell: &Shell,
    project: &Project,
    platform: TargetPlatform,
    build_options: BuildOptions,
) -> Result<Option<BuiltTarget>> {
    let spinner = shell.spinner("Building Rust library...");
    let built = Box::pin(build_rust_lib(
        &project.with_std_output(shell.is_interactive()),
        lib_platform(platform),
        build_options,
    ))
    .await?;
    if let Some(pb) = spinner {
        pb.finish_and_clear();
    }
    success!(shell, "Built Rust library");
    Ok(Some(built))
}

async fn build_gtk4_packaging_artifacts(
    shell: &Shell,
    project: &Project,
    build_options: BuildOptions,
) -> Result<Option<BuiltTarget>> {
    let spinner = shell.spinner("Building GTK4 app...");
    let built = build_gtk4(
        &project.with_std_output(shell.is_interactive()),
        build_options,
    )
    .await?;
    if let Some(pb) = spinner {
        pb.finish_and_clear();
    }
    success!(shell, "Built GTK4 app");
    Ok(Some(built))
}

async fn build_winui_packaging_artifacts(
    shell: &Shell,
    project: &Project,
    build_options: BuildOptions,
) -> Result<Option<BuiltTarget>> {
    let spinner = shell.spinner("Building WinUI app...");
    let built = build_winui(
        &project.with_std_output(shell.is_interactive()),
        build_options,
    )
    .await?;
    if let Some(pb) = spinner {
        pb.finish_and_clear();
    }
    success!(shell, "Built WinUI app");
    Ok(Some(built))
}

async fn build_hydrolysis_packaging_artifacts(
    shell: &Shell,
    project: &Project,
    platform: TargetPlatform,
    arch: &[AndroidArch],
    build_options: BuildOptions,
    kotlin_toolchain: Option<&waterui_cli::android::KotlinToolchain>,
    painter: HydrolysisAndroidPainter,
) -> Result<Option<BuiltTarget>> {
    if platform == TargetPlatform::Web {
        return Ok(None);
    }

    if platform == TargetPlatform::Android {
        let kotlin = kotlin_toolchain.ok_or_else(|| {
            eyre::eyre!("Internal error: Android build has no resolved Kotlin toolchain")
        })?;
        let mut built = None;
        hydrolysis_android::clean_jni_libs(project).await?;
        for arch in arch {
            let abi = arch.to_abi();
            let spinner = shell.spinner(format!("Building Rust library ({})...", abi.as_str()));
            let target = hydrolysis_android::build(
                &project.with_std_output(shell.is_interactive()),
                abi,
                painter,
                build_options.clone(),
                kotlin,
            )
            .await?;
            built = Some(target);
            if let Some(pb) = spinner {
                pb.finish_and_clear();
            }
            success!(shell, "Built for {}", abi.as_str());
        }
        return Ok(built);
    }

    let spinner = shell.spinner("Building hydrolysis app...");
    let built = Box::pin(build_hydrolysis(
        &project.with_std_output(shell.is_interactive()),
        hydrolysis_platform(platform),
        build_options,
    ))
    .await?;
    if let Some(pb) = spinner {
        pb.finish_and_clear();
    }
    success!(shell, "Built hydrolysis app");
    Ok(Some(built))
}

async fn package_artifact(
    shell: &Shell,
    args: &Args,
    context: &PackagingContext,
    built: Option<&BuiltTarget>,
) -> Result<()> {
    let spinner = shell.spinner("Packaging application...");
    let artifact = package_artifact_inner(args, context, built, shell.is_interactive()).await?;
    let artifact = place_in_project(&context.project, artifact).await?;
    // Consumers read the host library beside the `.app` this command reports,
    // so it stages against the placed path, which only exists after the move.
    if context.backend == TargetBackend::Apple
        && let Some(built) = built
        && let Some(dir) = artifact.path().parent()
    {
        stage_packaged_host_library(built, dir).await?;
    }
    // A packaged Windows hydrolysis binary is statically linked, but wgpu's
    // DirectX 12 backend still `LoadLibrary`s `dxcompiler.dll` and `dxil.dll`
    // by name at run time; the pair has to ship beside the artifact.
    if cfg!(windows)
        && context.backend == TargetBackend::Hydrolysis
        && args.platform == TargetPlatform::Windows
    {
        let destination = artifact.path().parent().ok_or_else(|| {
            eyre::eyre!(
                "packaged artifact {} has no parent directory",
                artifact.path().display()
            )
        })?;
        stage_dxc_runtime(context.project.host(), destination).await?;
    }
    if let Some(pb) = spinner {
        pb.finish_and_clear();
    }
    success!(shell, "Packaged at {}", artifact.path().display());
    Ok(())
}

async fn package_artifact_inner(
    args: &Args,
    context: &PackagingContext,
    built: Option<&BuiltTarget>,
    std_output: bool,
) -> Result<Artifact> {
    // The only project in scope carries the output policy the packaging
    // tools run under.
    let project = &context.project.with_std_output(std_output);
    let package_options = context.package_options.clone();
    if args.platform == TargetPlatform::Web {
        let features = context
            .build_options
            .app_features(project)
            .collect::<Vec<_>>();
        let site = waterui_cli::hydrolysis::platform::package_hydrolysis_web_site(
            project,
            package_options.is_debug(),
            false,
            &features,
        )
        .await?;
        return Ok(Artifact::new(project.bundle_identifier(), site));
    }

    match context.backend {
        TargetBackend::Apple => {
            let built = built.ok_or_else(|| {
                eyre::eyre!("Internal error: Apple packaging has no build result")
            })?;
            package_apple(project, lib_platform(args.platform), package_options, built).await
        }
        TargetBackend::Gtk4 => {
            package_gtk4(
                project,
                package_options,
                built.ok_or_else(|| {
                    eyre::eyre!("Internal error: GTK4 packaging has no build result")
                })?,
            )
            .await
        }
        TargetBackend::WinUi => {
            package_winui(
                project,
                package_options,
                built.ok_or_else(|| {
                    eyre::eyre!("Internal error: WinUI packaging has no build result")
                })?,
            )
            .await
        }
        TargetBackend::Hydrolysis => {
            if args.platform == TargetPlatform::Android {
                let abis: Vec<AndroidAbi> = args.arch.iter().map(|arch| arch.to_abi()).collect();
                let painter = hydrolysis_android::resolve_painter(project, args.painter);
                hydrolysis_android::package_with_abis(
                    project,
                    painter,
                    &package_options,
                    &abis,
                    built.ok_or_else(|| {
                        eyre::eyre!(
                            "Internal error: Hydrolysis Android packaging has no build result"
                        )
                    })?,
                    context.prepared_signing.as_ref().ok_or_else(|| {
                        eyre::eyre!("Internal error: Android packaging has no signing plan")
                    })?,
                )
                .await
            } else {
                package_hydrolysis(
                    project,
                    hydrolysis_platform(args.platform),
                    package_options,
                    built,
                )
                .await
            }
        }
    }
}

fn validate_unsigned_args(
    platform: TargetPlatform,
    backend: TargetBackend,
    profile: BuildProfile,
    unsigned: bool,
    distribution: bool,
) -> Result<()> {
    let android = platform == TargetPlatform::Android;
    let applies = (platform == TargetPlatform::Ios
        && matches!(backend, TargetBackend::Apple | TargetBackend::Hydrolysis))
        || (android && backend == TargetBackend::Hydrolysis);
    if unsigned && !applies {
        bail!(
            "--unsigned only applies to an iOS device build or an Android build with the \
             Hydrolysis backend; simulator and desktop packages are not signed per device"
        );
    }
    // Debug+unsigned is only a problem on Android, where --unsigned would be
    // silently ignored: an Android debug package always signs with the debug
    // keystore. iOS's credential-free debug package path relies on the
    // combination, so it stays valid there.
    if unsigned && profile.is_development() && android {
        bail!(
            "--unsigned applies to release packages only; a debug build signs \
             with the debug signing identity"
        );
    }
    // The App Store rejects unsigned bundles, so an unsigned iOS
    // distribution package cannot exist; Play accepts an unsigned AAB the
    // uploader signs themselves, so Android permits the combination.
    if unsigned && distribution && platform == TargetPlatform::Ios {
        bail!(
            "--unsigned cannot produce an iOS distribution package; the App Store requires a signed bundle"
        );
    }
    Ok(())
}

fn validate_device_args(
    platform: TargetPlatform,
    device: Option<&str>,
    unsigned: bool,
) -> Result<()> {
    if device.is_none() {
        return Ok(());
    }
    if platform != TargetPlatform::Ios {
        bail!(
            "--device only applies to `--platform ios`; {} packages are not provisioned per device",
            platform_name(platform)
        );
    }
    if unsigned {
        bail!(
            "--device cannot combine with --unsigned: an unsigned package embeds no provisioning profile"
        );
    }
    Ok(())
}

fn validate_arch_args(
    platform: TargetPlatform,
    backend: TargetBackend,
    arch: &[AndroidArch],
) -> Result<()> {
    let packages_android =
        platform == TargetPlatform::Android && backend == TargetBackend::Hydrolysis;

    if packages_android && arch.is_empty() {
        let backend_arg = format!("{backend:?}").to_lowercase();
        bail!(
            "Packaging for Android requires --arch.\n\
             Examples:\n  \
             water package --platform android --backend {backend_arg} --arch arm64\n  \
             water package --platform android --backend {backend_arg} --arch arm64,x86-64"
        );
    }

    if !packages_android && !arch.is_empty() {
        bail!("--arch is only valid when packaging for Android");
    }

    Ok(())
}

async fn check_toolchain_for_backend(
    host: &waterui_cli::toolchain::Host,
    project_root: &Path,
    platform: TargetPlatform,
    backend: TargetBackend,
    arch: &[AndroidArch],
) -> Result<Option<waterui_cli::android::KotlinToolchain>> {
    match backend {
        TargetBackend::Apple => {
            let sdk = match platform {
                TargetPlatform::Ios => AppleSdk::Ios,
                TargetPlatform::IosSimulator => AppleSdk::IosSimulator,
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
            match platform {
                TargetPlatform::Ios => {
                    toolchain_checks::check_apple(host, AppleSdk::Ios).await?;
                    return Ok(None);
                }
                TargetPlatform::IosSimulator => {
                    toolchain_checks::check_apple(host, AppleSdk::IosSimulator).await?;
                    return Ok(None);
                }
                TargetPlatform::Macos
                | TargetPlatform::Linux
                | TargetPlatform::Windows
                | TargetPlatform::Web
                | TargetPlatform::Android => {}
            }
            if platform == TargetPlatform::Android {
                let required_abis = arch.iter().map(|arch| arch.to_abi()).collect::<Vec<_>>();
                return toolchain_checks::check_android_build_or_package_for_abis(
                    host,
                    &required_abis,
                )
                .await
                .map(Some);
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

const fn lib_platform(platform: TargetPlatform) -> LibTargetPlatform {
    match platform {
        TargetPlatform::Ios => LibTargetPlatform::IOS,
        TargetPlatform::IosSimulator => LibTargetPlatform::IOSSimulator,
        TargetPlatform::Android => LibTargetPlatform::Android,
        TargetPlatform::Macos => LibTargetPlatform::MacOS,
        TargetPlatform::Linux => LibTargetPlatform::Linux,
        TargetPlatform::Windows => LibTargetPlatform::Windows,
        TargetPlatform::Web => LibTargetPlatform::Web,
    }
}

const fn hydrolysis_platform(platform: TargetPlatform) -> LibTargetPlatform {
    match platform {
        TargetPlatform::Macos => LibTargetPlatform::MacOS,
        TargetPlatform::Ios => LibTargetPlatform::IOS,
        TargetPlatform::IosSimulator => LibTargetPlatform::IOSSimulator,
        TargetPlatform::Linux => LibTargetPlatform::Linux,
        TargetPlatform::Windows => LibTargetPlatform::Windows,
        TargetPlatform::Web => LibTargetPlatform::Web,
        TargetPlatform::Android => {
            panic!("unsupported hydrolysis platform")
        }
    }
}

const fn platform_name(platform: TargetPlatform) -> &'static str {
    match platform {
        TargetPlatform::Ios => "iOS",
        TargetPlatform::IosSimulator => "iOS Simulator",
        TargetPlatform::Android => "Android",
        TargetPlatform::Macos => "macOS",
        TargetPlatform::Linux => "Linux",
        TargetPlatform::Windows => "Windows",
        TargetPlatform::Web => "Web",
    }
}

const fn backend_name(backend: TargetBackend) -> &'static str {
    match backend {
        TargetBackend::Apple => "Apple",
        TargetBackend::Gtk4 => "GTK4",
        TargetBackend::Hydrolysis => "Hydrolysis",
        TargetBackend::WinUi => "WinUI",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AndroidArch, BuildProfile, TargetBackend, TargetPlatform, validate_arch_args,
        validate_device_args, validate_unsigned_args,
    };

    #[test]
    fn unsigned_args_follow_the_platform_signing_contract() {
        let v = validate_unsigned_args;
        let (ios, android, macos) = (
            TargetPlatform::Ios,
            TargetPlatform::Android,
            TargetPlatform::Macos,
        );
        let (apple, hydrolysis, gtk4) = (
            TargetBackend::Apple,
            TargetBackend::Hydrolysis,
            TargetBackend::Gtk4,
        );
        let (release, debug) = (BuildProfile::Release, BuildProfile::Debug);

        // iOS: release unsigned is the credential-free path — including debug,
        // which never needed an identity — but an unsigned App Store bundle
        // cannot exist.
        assert!(v(ios, apple, release, true, false).is_ok());
        assert!(v(ios, apple, debug, true, false).is_ok());
        assert!(v(ios, apple, release, true, true).is_err());
        // Hydrolysis on iOS signs through the same Apple path, so the same
        // contract holds.
        assert!(v(ios, hydrolysis, release, true, false).is_ok());
        assert!(v(ios, hydrolysis, debug, true, false).is_ok());
        assert!(v(ios, hydrolysis, release, true, true).is_err());

        // Android, both backends: unsigned is valid for release APK and AAB
        // (distribution), never for debug — the flag would be ignored since a
        // debug build always signs with the debug keystore.
        assert!(v(android, hydrolysis, release, true, false).is_ok());
        assert!(v(android, hydrolysis, release, true, true).is_ok());
        assert!(v(android, hydrolysis, debug, true, false).is_err());

        // Everywhere else --unsigned means nothing.
        assert!(v(macos, apple, release, true, false).is_err());
        assert!(v(macos, hydrolysis, release, true, false).is_err());
        assert!(v(macos, gtk4, release, true, false).is_err());
        // No --unsigned: every combination validates.
        for (platform, backend) in [(ios, apple), (android, hydrolysis), (macos, gtk4)] {
            assert!(v(platform, backend, release, false, false).is_ok());
            assert!(v(platform, backend, debug, false, false).is_ok());
        }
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
    fn rejects_empty_arch_for_android() {
        assert!(
            validate_arch_args(TargetPlatform::Android, TargetBackend::Hydrolysis, &[]).is_err()
        );
    }

    #[test]
    fn rejects_arch_for_a_non_android_target() {
        let err = validate_arch_args(
            TargetPlatform::Macos,
            TargetBackend::Apple,
            &[AndroidArch::Arm64],
        )
        .expect_err("non-android --arch should fail");
        assert!(err.to_string().contains("--arch is only valid"));
        // Hydrolysis carries --arch only on Android.
        assert!(
            validate_arch_args(
                TargetPlatform::Linux,
                TargetBackend::Hydrolysis,
                &[AndroidArch::Arm64]
            )
            .is_err()
        );
    }

    #[test]
    fn accepts_android_arch_values() {
        assert!(
            validate_arch_args(
                TargetPlatform::Android,
                TargetBackend::Hydrolysis,
                &[AndroidArch::Arm64]
            )
            .is_ok()
        );
    }

    #[test]
    fn device_arg_applies_to_ios_device_packages_only() {
        const UDID: &str = "00008140-0000ABCD00112233";

        // A signed iOS package accepts --device; every other platform
        // rejects it naming the platform.
        assert!(validate_device_args(TargetPlatform::Ios, Some(UDID), false).is_ok());
        for (platform, name) in [
            (TargetPlatform::IosSimulator, "iOS Simulator"),
            (TargetPlatform::Android, "Android"),
            (TargetPlatform::Macos, "macOS"),
        ] {
            let Err(err) = validate_device_args(platform, Some(UDID), false) else {
                panic!("{name} must reject --device");
            };
            assert!(err.to_string().contains(name), "{err}");
        }
        // An unsigned package embeds no profile for --device to steer.
        assert!(validate_device_args(TargetPlatform::Ios, Some(UDID), true).is_err());
        // No --device: every platform validates.
        assert!(validate_device_args(TargetPlatform::Macos, None, false).is_ok());
    }
}
