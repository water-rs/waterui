//! The Hydrolysis Android host integration.
//!
//! The Kotlin host lives in the framework tree itself —
//! `hydrolysis-android-host-subdirectory` names the Gradle composite root
//! inside the selected framework source (#1428). The CLI materializes that
//! source into a CLI-owned directory: a managed shallow clone of the
//! framework repository at the selected revision for a channel project, a
//! mirror of the host project staged under `<backend>/android-host/local`
//! for a `waterui_path` one — Gradle writes its `.gradle/` and `build/`
//! outputs into the materialized tree, never the framework checkout
//! (#3223). It renders the generated Gradle app against the
//! host inside it, and drives the same NDK/Gradle/ABI/signing/asset
//! machinery every Android build shares — the launcher crate
//! `templates::hydrolysis` produces is the cdylib the host activity loads.

use std::path::{Path, PathBuf};

use eyre::{Context, bail};
use serde::{Deserialize, Serialize};
use smol::fs;
use tracing::info;

/// Embedded-mode builds: the Hydrolysis launcher packaged as a consumable
/// AAR — see `embedded` for the flow.
pub mod embedded;

use crate::{
    android::KotlinToolchain,
    android::{
        output_metadata::{OutputKind, packaged_artifact},
        platform::{
            ANDROID_MAX_PAGE_SIZE_LINK_ARG, AndroidAbi, AndroidBuildContext, AndroidPlatform,
            android_cargo_envs, android_path_env, ndk_libcxx_path, resolve_android_build_context,
            run_gradle_tasks, staged_libs_need_libcxx,
        },
    },
    assets,
    build::{BuildOptions, BuiltTarget, RustBuild},
    device::Artifact,
    framework::ResolvedFramework,
    hydrolysis::backend::HydrolysisBackend,
    platform::{PackageOptions, TargetPlatform},
    project::Project,
    templates::{
        self, HydrolysisAndroidPreviewTemplateEntry, HydrolysisAndroidTemplateEntry,
        TemplateContext,
    },
    toolchain::git,
};

/// The painter the Hydrolysis Android host draws with.
///
/// `gpu` is the Cherenkov GPU attachment the host's `android/gpu` module ships;
/// `cpu` is the Cherenkov CPU attachment the host's `android/cpu` module ships;
/// `hwui` is the `RenderNode` painter of the `android/hwui` module.
/// Selection is explicit — `[hydrolysis] painter` in `Water.toml`
/// or `--painter` — and an absent module in the pinned checkout is an error
/// at scaffold time, never a substitution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum HydrolysisAndroidPainter {
    /// The `SurfaceView`-backed GPU band. Its own minimum is API 26; the
    /// generated app uses the maximum of that and the framework floor.
    #[default]
    Gpu,
    /// The `SurfaceView`-backed Cherenkov CPU band presenting RGBA8 software
    /// frames through `ANativeWindow`. Its own minimum is API 26; the
    /// generated app uses the maximum of that and the framework floor.
    Cpu,
    /// The `RenderNode` painter drawing through the host view hierarchy.
    /// Its own minimum is API 34, `Canvas.drawMesh`; the generated app uses the maximum of
    /// that and the framework floor.
    Hwui,
}

impl HydrolysisAndroidPainter {
    /// The Gradle project inside the host checkout this painter provides.
    #[must_use]
    pub const fn host_module(self) -> &'static str {
        match self {
            Self::Gpu => "gpu",
            Self::Cpu => "cpu",
            Self::Hwui => "hwui",
        }
    }

    /// The `dev.waterui.hydrolysis` coordinate the app module declares.
    #[must_use]
    pub fn gradle_dependency(self) -> String {
        format!("dev.waterui.hydrolysis:{}", self.host_module())
    }

    /// The Android API level this painter's host module requires.
    #[must_use]
    pub const fn min_api_level(self) -> u32 {
        match self {
            // Painter minimums, not the framework floor. `template_entry`
            // takes the maximum of these and `android-min-api-level`.
            Self::Gpu | Self::Cpu => 26,
            Self::Hwui => 34,
        }
    }

    /// The band `View` this painter mounts as child 0 of the host view — the
    /// GPU painter's `HydrolysisGpuBand` or the CPU painter's
    /// `HydrolysisCpuBand`. A painter that draws through the host view
    /// hierarchy itself ships no band.
    #[must_use]
    pub fn band_import(self) -> Option<String> {
        match self {
            Self::Gpu => Some("dev.waterui.hydrolysis.gpu.HydrolysisGpuBand".to_string()),
            Self::Cpu => Some("dev.waterui.hydrolysis.cpu.HydrolysisCpuBand".to_string()),
            Self::Hwui => None,
        }
    }

    /// The band class name [`Self::band_import`] supplies, when set.
    #[must_use]
    pub fn band_class(self) -> Option<String> {
        match self {
            Self::Gpu => Some("HydrolysisGpuBand".to_string()),
            Self::Cpu => Some("HydrolysisCpuBand".to_string()),
            Self::Hwui => None,
        }
    }

    /// The region band `View` this painter's platform-view registry stacks
    /// after each embedded platform view — the GPU painter's
    /// `HydrolysisGpuRegionBand` shows the self-drawn content a frame
    /// paints above that view (water-rs/waterui#2225). A painter that
    /// draws in order or has no overlay band ships none.
    #[must_use]
    pub fn region_band_import(self) -> Option<String> {
        match self {
            Self::Gpu => Some("dev.waterui.hydrolysis.gpu.HydrolysisGpuRegionBand".to_string()),
            Self::Cpu | Self::Hwui => None,
        }
    }

    /// The region band class name [`Self::region_band_import`] supplies,
    /// when set.
    #[must_use]
    pub fn region_band_class(self) -> Option<String> {
        match self {
            Self::Gpu => Some("HydrolysisGpuRegionBand".to_string()),
            Self::Cpu | Self::Hwui => None,
        }
    }

    /// The CLI's own spelling of the painter, for help text and messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Gpu => "gpu",
            Self::Cpu => "cpu",
            Self::Hwui => "hwui",
        }
    }
}

impl std::fmt::Display for HydrolysisAndroidPainter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Resolve the Android painter for a Hydrolysis build: the command's
/// `--painter` override, else `[hydrolysis] painter` in
/// `Water.toml`, else the GPU painter the plan names the default.
#[must_use]
pub fn resolve_painter(
    project: &Project,
    painter_override: Option<HydrolysisAndroidPainter>,
) -> HydrolysisAndroidPainter {
    painter_override
        .or_else(|| {
            project
                .manifest()
                .hydrolysis()
                .and_then(|config| config.painter().copied())
        })
        .unwrap_or_default()
}

/// The stamped marker recording which host revision a managed checkout holds.
const HOST_STAMP_FILE: &str = ".waterui-host-revision";

/// The CLI-owned host directory under the backend's cache for `key` — a
/// channel checkout's `revision`, or `local` for the `waterui_path` staging
/// mirror.
fn android_host_dir(backend_path: &Path, key: &str) -> PathBuf {
    backend_path.join("android-host").join(key)
}

/// The generated Gradle project's root inside the managed backend.
fn android_dir(backend_path: &Path) -> PathBuf {
    backend_path.join("android")
}

/// Ensure the directory the Hydrolysis Android host is built from exists
/// for `resolved` and return its root.
///
/// The host is a subdirectory of the selected framework source —
/// `hydrolysis-android-host-subdirectory` names the Gradle root inside the
/// directory this returns. For a channel selection the source is a shallow
/// clone of the framework repository at the selected revision, materialized
/// under `<backend>/android-host/<revision>` — a stamp file records the
/// revision a directory was produced for so a repin replaces it. For a
/// `waterui_path` selection the host project is mirrored into
/// `<backend>/android-host/local` on every call — the checkout is live
/// source, and Gradle must never write into it (#3223). The caller passes
/// the resolution it already holds, so one that also reads the resolution's
/// other metadata resolves it once.
///
/// # Errors
///
/// Returns an error when the framework's host coordinates are missing, the
/// git fetch fails, or the local mirror cannot be staged.
async fn materialize_android_host(
    project: &Project,
    resolved: &ResolvedFramework,
) -> eyre::Result<PathBuf> {
    let host = project.host();
    let backend_path = project.backend_path::<HydrolysisBackend>();
    let (url, revision) = match resolved.hydrolysis_android_host()? {
        crate::framework::HydrolysisAndroidHost::Git { url, revision } => (url, revision),
        crate::framework::HydrolysisAndroidHost::Local { root } => {
            let staging_root = android_host_dir(&backend_path, "local");
            stage_local_host(
                root,
                resolved.hydrolysis_android_host_subdirectory()?,
                &staging_root,
            )
            .await?;
            return Ok(staging_root);
        }
    };
    let host_dir = android_host_dir(&backend_path, revision);

    let stamped = fs::read_to_string(host_dir.join(HOST_STAMP_FILE))
        .await
        .ok()
        .map(|contents| contents.trim().to_string());
    if stamped.as_deref() == Some(revision) {
        return Ok(host_dir);
    }

    remove_dir_if_present(&host_dir).await?;
    fs::create_dir_all(&host_dir).await?;

    let dir = host_dir.to_string_lossy().into_owned();
    git::run(host, ["-C", dir.as_str(), "init", "-q"])
        .await
        .wrap_err_with(|| {
            format!(
                "failed to initialize the hydrolysis android host checkout at {}",
                host_dir.display()
            )
        })?;
    git::run(host, ["-C", dir.as_str(), "remote", "add", "origin", url])
        .await
        .wrap_err("failed to configure the hydrolysis android host remote")?;
    git::run(
        host,
        [
            "-C",
            dir.as_str(),
            "fetch",
            "-q",
            "--depth",
            "1",
            "origin",
            revision,
        ],
    )
    .await
    .wrap_err_with(|| {
        format!("failed to fetch the hydrolysis android host at revision {revision} from {url}")
    })?;
    git::run(
        host,
        [
            "-C",
            dir.as_str(),
            "checkout",
            "-q",
            "--detach",
            "FETCH_HEAD",
        ],
    )
    .await
    .wrap_err("failed to check out the pinned hydrolysis android host")?;

    fs::write(host_dir.join(HOST_STAMP_FILE), revision).await?;
    info!(
        "Checked out hydrolysis android host {} into {}",
        revision,
        host_dir.display()
    );
    Ok(host_dir)
}

/// Mirror the `waterui_path` host Gradle project into `staging_root`: copy
/// `root.join(subdirectory)` to `staging_root.join(subdirectory)` so every
/// generated Gradle project `includeBuild`s a CLI-owned tree and Gradle's
/// `.gradle/` and `build/` outputs never land in the framework checkout —
/// which the user running `water` need not even be able to write (#3223).
/// The host project is self-contained — no `../` references — so nothing
/// outside the subdirectory is needed.
///
/// A local checkout is live source — the developer edits it between builds
/// — so every call re-syncs the mirror rather than copying once:
///
/// - The source walks with the `ignore` crate honoring the checkout's
///   `.gitignore` files, parents included, so build outputs — `.gradle/`,
///   `build/`, `.kotlin/`, `local.properties`, `.idea/` — are never copied.
/// - A staged file is rewritten only when its bytes differ, so Gradle's
///   up-to-date checks see stable mtimes.
/// - Staged entries the source no longer yields are removed — except paths
///   the staged ignore files mark ignored, which are the staging tree's own
///   Gradle state and must survive between builds.
///
/// The whole sync is blocking filesystem work, run off the executor as one
/// unit like the surrounding `smol::unblock` users.
///
/// # Errors
///
/// Returns an error when the source cannot be walked or a file cannot be
/// copied or removed.
async fn stage_local_host(
    root: &Path,
    subdirectory: &str,
    staging_root: &Path,
) -> eyre::Result<()> {
    let source = root.join(subdirectory);
    let staged = staging_root.join(subdirectory);
    smol::unblock(move || stage_local_host_sync(&source, &staged)).await
}

/// The `ignore`-crate walker configuration the mirror's source side uses:
/// dotfiles are real entries — `.gitignore` itself must be mirrored, and
/// the host keeps dotfiles — and `.gitignore` applies without a `.git`
/// directory, because a `waterui_path` can name an exported tree whose
/// ignore files still declare its build outputs. Parent-directory ignore
/// files apply: the checkout's `.gitignore` chain reaches the host
/// subdirectory.
fn host_source_walk(root: &Path) -> ignore::WalkBuilder {
    let mut builder = ignore::WalkBuilder::new(root);
    builder.standard_filters(true);
    builder.hidden(false);
    builder.require_git(false);
    builder
}

/// The blocking mirror [`stage_local_host`] runs off the executor: copy
/// every entry the source walk yields into `staged`, then drop every
/// unignored staged entry the source no longer yields.
fn stage_local_host_sync(source: &Path, staged: &Path) -> eyre::Result<()> {
    use std::collections::HashSet;

    let mut expected_dirs = HashSet::new();
    let mut expected_files = HashSet::new();
    std::fs::create_dir_all(staged).wrap_err_with(|| {
        format!(
            "failed to create the staged hydrolysis android host at {}",
            staged.display()
        )
    })?;
    for entry in host_source_walk(source).build() {
        let entry = entry.wrap_err_with(|| {
            format!(
                "failed to walk the local hydrolysis android host at {}",
                source.display()
            )
        })?;
        let relative = entry
            .path()
            .strip_prefix(source)
            .map_err(|error| eyre::eyre!("{error}"))?;
        if relative.as_os_str().is_empty() {
            continue;
        }
        let destination = staged.join(relative);
        if entry
            .file_type()
            .is_some_and(|file_type| file_type.is_dir())
        {
            std::fs::create_dir_all(&destination)
                .wrap_err_with(|| format!("failed to create {}", destination.display()))?;
            expected_dirs.insert(relative.to_path_buf());
            continue;
        }
        if !entry
            .file_type()
            .is_some_and(|file_type| file_type.is_file())
        {
            continue;
        }
        std::fs::create_dir_all(
            destination
                .parent()
                .expect("a nested host path has a parent"),
        )
        .wrap_err_with(|| format!("failed to create {}", destination.display()))?;
        crate::utils::copy_file_if_changed_sync(entry.path(), &destination).wrap_err_with(
            || {
                format!(
                    "failed to stage {} at {}",
                    entry.path().display(),
                    destination.display()
                )
            },
        )?;
        // Windows has no mode bits to carry; the copy keeps the read-only
        // attribute on its own.
        #[cfg(unix)]
        preserve_source_permissions(entry.path(), &destination)
            .wrap_err_with(|| format!("failed to set permissions on {}", destination.display()))?;
        expected_files.insert(relative.to_path_buf());
    }
    prune_stale_staged(staged, &expected_files, &expected_dirs)
}

/// Drop every unignored staged entry the source walk no longer yields.
fn prune_stale_staged(
    staged: &Path,
    expected_files: &std::collections::HashSet<PathBuf>,
    expected_dirs: &std::collections::HashSet<PathBuf>,
) -> eyre::Result<()> {
    // The staged tree's own walk honors the staged `.gitignore` files — the
    // ones this sync just mirrored — so Gradle's `.gradle/` and `build/`
    // state under the staging root is invisible here and always survives;
    // `parents(false)` keeps the ignore decision inside the staged project,
    // independent of whatever ignores the backend directory sits under.
    let mut staged_files = Vec::new();
    let mut staged_dirs = Vec::new();
    let mut staging_walk = host_source_walk(staged);
    staging_walk.parents(false);
    for entry in staging_walk.build() {
        let entry = entry.wrap_err_with(|| {
            format!(
                "failed to walk the staged hydrolysis android host at {}",
                staged.display()
            )
        })?;
        let relative = entry
            .path()
            .strip_prefix(staged)
            .map_err(|error| eyre::eyre!("{error}"))?;
        if relative.as_os_str().is_empty() {
            continue;
        }
        if entry
            .file_type()
            .is_some_and(|file_type| file_type.is_dir())
        {
            staged_dirs.push(relative.to_path_buf());
        } else if entry
            .file_type()
            .is_some_and(|file_type| file_type.is_file())
        {
            staged_files.push(relative.to_path_buf());
        }
    }
    for file in staged_files {
        if !expected_files.contains(&file) {
            remove_staged_file(&staged.join(&file))
                .wrap_err_with(|| format!("failed to remove {}", staged.join(&file).display()))?;
        }
    }
    // Deepest first so a stale directory's children leave before it does; a
    // directory that is already gone is the outcome asked for. A stale
    // directory's ignored contents leave with it — the whole subtree is
    // dead once the source drops it.
    staged_dirs.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for dir in staged_dirs {
        if expected_dirs.contains(&dir) {
            continue;
        }
        match std::fs::remove_dir_all(staged.join(&dir)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .wrap_err_with(|| format!("failed to remove {}", staged.join(&dir).display()));
            }
        }
    }
    Ok(())
}

/// Stamp `source`'s permission bits on `destination`, widened to
/// owner-writable: the staged copy must accept the next sync's rewrite even
/// when the checkout itself is `a+rX` — #3223's runner-owned tree — and the
/// host's `gradlew` must keep its execute bit.
#[cfg(unix)]
fn preserve_source_permissions(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let mode = std::fs::metadata(source)?.permissions().mode();
    std::fs::set_permissions(destination, std::fs::Permissions::from_mode(mode | 0o600))
}

/// `remove_file` for a staged mirror entry, clearing a kept read-only bit
/// first on Windows: a copy that preserved a read-only source mode cannot
/// be unlinked until the attribute is cleared; Unix ignores it for unlink.
fn remove_staged_file(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        #[cfg(windows)]
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "Windows-only: clears the read-only attribute so the file can be unlinked; there is no Unix mode to widen"
        )]
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            let mut permissions = std::fs::metadata(path)?.permissions();
            permissions.set_readonly(false);
            std::fs::set_permissions(path, permissions)?;
            std::fs::remove_file(path)
        }
        Err(error) => Err(error),
    }
}

/// The Gradle project directory inside the host checkout the framework's
/// `hydrolysis-android-host-subdirectory` names — with the selected
/// painter's module verified inside it.
///
/// # Errors
///
/// Returns an error when the checkout ships no module for `painter` — an
/// explicit selection error, never a runtime fallback.
async fn require_painter_module(
    project: &Project,
    painter: HydrolysisAndroidPainter,
) -> eyre::Result<PathBuf> {
    let resolved = project.resolved_framework().await?;
    let host_root = materialize_android_host(project, resolved).await?;
    let subdirectory = resolved.hydrolysis_android_host_subdirectory()?;
    let host_project_dir = host_root.join(subdirectory);
    require_host_module(
        &host_project_dir,
        painter.host_module(),
        "painter selection is explicit and never falls back",
    )
    .await?;
    Ok(host_project_dir)
}

/// The pinned host checkout must ship the Gradle `module` the selection
/// needs — a painter band (`gpu`), the system-WebView bridge (`webview`) or
/// the preview host (`preview`) — or the scaffold is an error here, never at
/// Gradle's dependency substitution.
///
/// # Errors
///
/// Returns an error when the checkout has no `module/` directory.
async fn require_host_module(
    host_project_dir: &Path,
    module: &str,
    reason: &str,
) -> eyre::Result<()> {
    let module_dir = host_project_dir.join(module);
    // The module path renders with forward separators regardless of host —
    // the same normalization `template_entry` applies to paths it writes
    // into Gradle scripts, so the message names one spelling everywhere.
    let module_dir_display = module_dir.to_string_lossy().replace('\\', "/");
    let metadata = fs::metadata(&module_dir).await.wrap_err_with(|| {
        format!(
            "the hydrolysis android host at {} ships no `{module}` module: {module_dir_display} does not exist; \
             {reason}",
            host_project_dir.display(),
        )
    })?;
    if !metadata.is_dir() {
        bail!(
            "the hydrolysis android host at {} ships no `{module}` module: {module_dir_display} is not a \
             directory; {reason}",
            host_project_dir.display(),
        );
    }
    Ok(())
}

/// The `hydrolysis_android*` template entry, with the host checkout and the
/// application root expressed relative to `gradle_dir` — the directory the
/// generated `settings.gradle.kts` runs from (`<backend>/android` for the
/// app, `<backend>/android-embedded` for the library scaffold).
async fn template_entry(
    project: &Project,
    painter: HydrolysisAndroidPainter,
    host_project_dir: &Path,
    gradle_dir: &Path,
    system_webview: bool,
) -> eyre::Result<HydrolysisAndroidTemplateEntry> {
    // The system-WebView decision arrives already made: the context's
    // `webview_backend_feature` is the one predicate the Gradle module flag
    // and the Cargo `webview-system` feature both read. An engine this pair
    // cannot host is an error upstream in `browser_runtime_plan`, before the
    // scaffold ever runs.
    if system_webview {
        require_host_module(
            host_project_dir,
            "webview",
            "the app's `webview` feature selection needs the system-WebView bridge",
        )
        .await?;
    }

    let host_project_dir = pathdiff::diff_paths(host_project_dir, gradle_dir).ok_or_else(|| {
        eyre::eyre!(
            "cannot express the hydrolysis android host at {} relative to {}",
            host_project_dir.display(),
            gradle_dir.display()
        )
    })?;
    let project_root = pathdiff::diff_paths(project.root(), gradle_dir).ok_or_else(|| {
        eyre::eyre!(
            "cannot express the project root at {} relative to {}",
            project.root().display(),
            gradle_dir.display()
        )
    })?;

    let framework_min = project
        .resolved_framework()
        .await?
        .android_min_api_level()?;

    Ok(HydrolysisAndroidTemplateEntry {
        native_library_name: templates::hydrolysis::hydrolysis_library_target_name(
            &project.hydrolysis_backend_crate_name(),
        ),
        host_project_dir: host_project_dir.to_string_lossy().replace('\\', "/"),
        project_root: project_root.to_string_lossy().replace('\\', "/"),
        painter_dependency: painter.gradle_dependency(),
        painter_module: painter.host_module().to_string(),
        min_api_level: framework_min.max(painter.min_api_level()),
        painter_band_import: painter.band_import(),
        painter_band_class: painter.band_class(),
        painter_region_band_import: painter.region_band_import(),
        painter_region_band_class: painter.region_band_class(),
    })
}

/// The template context the generated Gradle app renders with: the shared
/// launcher context plus the painter/host parameters and the manifest's
/// enabled Android permissions.
async fn android_template_context(
    project: &Project,
    painter: HydrolysisAndroidPainter,
    host_project_dir: &Path,
    gradle_dir: &Path,
) -> eyre::Result<crate::templates::TemplateContext> {
    // The scaffold renders the identifier as the app's Java package name —
    // reject an Android-invalid one before the Gradle project exists.
    let _ = project
        .bundle_identifier()
        .android_package_name()
        .map_err(|error| eyre::eyre!("{error}"))?;
    let ctx =
        HydrolysisBackend::template_context(project, project.resolved_framework().await?).await?;
    let system_webview = ctx.webview_backend_feature()?.is_some();
    Ok(ctx
        .with_hydrolysis_android(
            template_entry(
                project,
                painter,
                host_project_dir,
                gradle_dir,
                system_webview,
            )
            .await?,
        )
        .with_network(project.manifest().network().clone())
        .with_links(project.manifest().links().clone()))
}

/// Render the generated Gradle app into `<backend>/android` for `painter`.
///
/// The Hydrolysis launcher's generated manifest is the feature mirror
/// `package_with_abis` reads to place the app's selection onto the Gradle
/// classpath — the launcher is what the host build compiles.
///
/// # Errors
///
/// Returns an error when template rendering or file writing fails.
pub async fn scaffold_android_project(
    project: &Project,
    painter: HydrolysisAndroidPainter,
    host_project_dir: &Path,
) -> eyre::Result<()> {
    // Validate the engine plan for this pair before anything is scaffolded:
    // an app missing a map engine or linking a web engine (Android, Hydrolysis)
    // cannot host fails here.
    project
        .validate_hydrolysis_capabilities(
            TargetPlatform::Android,
            &TargetPlatform::Android.triple(),
        )
        .await?;
    let backend_path = project.backend_path::<HydrolysisBackend>();
    let android_dir = android_dir(&backend_path);
    let ctx = android_template_context(project, painter, host_project_dir, &android_dir).await?;
    templates::hydrolysis_android::scaffold(project.host(), &android_dir, &ctx).await?;
    Ok(())
}

/// Every file the `android/` scaffold would write, as android-dir-relative
/// path and content — the regeneration check's comparison source.
///
/// # Errors
///
/// Returns an error when the template context or rendering fails.
pub async fn rendered_android_outputs(
    project: &Project,
    painter: HydrolysisAndroidPainter,
    host_project_dir: &Path,
) -> eyre::Result<Vec<(PathBuf, Vec<u8>)>> {
    let ctx = android_template_context(
        project,
        painter,
        host_project_dir,
        &android_dir(&project.backend_path::<HydrolysisBackend>()),
    )
    .await?;
    Ok(templates::hydrolysis_android::rendered_outputs(&ctx)?)
}

/// The faces this project declares for Android, fetched into the font
/// cache: the files [`copy_assets`] stages inside the asset bundle, where
/// the runtime's font collection reads them from.
///
/// The fetch also writes what the Gradle project needs before `cargo
/// build` — `icons.json` and the other font metadata the icon crates'
/// build scripts read — which is why [`prepare_for_build`] runs it ahead
/// of the build and ignores the paths it answers; the cached fetch makes
/// the staging call cheap.
pub(crate) async fn resolve_declared_fonts(
    project: &Project,
    features: &[String],
) -> eyre::Result<Vec<assets::ResolvedFont>> {
    let declarations = assets::scan_fonts_with_features(
        project,
        &project
            .backend_path::<HydrolysisBackend>()
            .join("Cargo.toml"),
        &[waterui_assets_planner::FontPlatform::Android],
        features,
    )
    .await?;
    assets::resolve_fonts(project.host(), declarations).await
}

/// The artifacts and toolchain context produced by an Android launcher build.
///
/// Includes the cargo result and the resolved NDK/SDK context for steps like
/// `llvm-strip` and `stage_runtime_libraries`. Nothing is staged yet.
#[derive(Debug)]
pub struct HydrolysisAndroidBuild {
    /// The cargo build result — the cdylib artifact and its app symbols.
    pub built: BuiltTarget,
    /// The build context this build resolved — the NDK path, linker and
    /// friends — so a caller post-processing the artifact never resolves
    /// the same toolchain a second time.
    pub(crate) context: AndroidBuildContext,
}

/// Build the Hydrolysis launcher crate's cdylib for one Android ABI.
///
/// The same configured environment and caller-built application the desktop
/// Hydrolysis backend uses, cross-compiled to `abi` with the 16 KiB
/// page-alignment flag and staged under the generated app's `jniLibs` (or
/// `options.output_dir()` when Gradle delegates back to `water build`).
///
/// `kotlin` is the toolchain the caller's toolchain check resolved — the
/// build reuses it rather than probing `kotlinc` again.
///
/// # Errors
///
/// Returns an error when the NDK or SDK cannot be resolved or the build or
/// staging fails.
pub async fn build(
    project: &Project,
    abi: AndroidAbi,
    painter: HydrolysisAndroidPainter,
    options: BuildOptions,
    kotlin: &KotlinToolchain,
) -> eyre::Result<BuiltTarget> {
    prepare_for_build(project, &options.app_features(project).collect::<Vec<_>>()).await?;
    Ok(
        build_prepared_into_jni_libs(project, abi, painter, options, kotlin)
            .await?
            .built,
    )
}

/// [`build_prepared`] without extra features, then the cdylib staged where
/// a Gradle module packages it: `app/src/main/jniLibs/<abi>/`, or
/// `options.output_dir()`.
///
/// # Errors
///
/// Returns an error when the build or the staging fails.
pub(crate) async fn build_prepared_into_jni_libs(
    project: &Project,
    abi: AndroidAbi,
    painter: HydrolysisAndroidPainter,
    options: BuildOptions,
    kotlin: &KotlinToolchain,
) -> eyre::Result<HydrolysisAndroidBuild> {
    let build = build_prepared(project, abi, painter, options.clone(), &[], kotlin).await?;
    copy_build_outputs(project, &options, abi, &build.context, &build.built).await?;
    Ok(build)
}

/// Compile the launcher cdylib for one Android ABI with extra Cargo
/// features, staging it nowhere.
///
/// The preview entry compiles with `waterui-preview-mode`, places the
/// artifact itself and completes the directory with
/// `stage_runtime_libraries`; [`build`] is this plus the Gradle
/// `jniLibs` staging.
///
/// # Errors
///
/// Returns an error when the NDK or SDK cannot be resolved or the build or
/// staging fails.
pub async fn build_with_features(
    project: &Project,
    abi: AndroidAbi,
    painter: HydrolysisAndroidPainter,
    options: BuildOptions,
    features: &[&str],
    kotlin: &KotlinToolchain,
) -> eyre::Result<HydrolysisAndroidBuild> {
    prepare_for_build(project, &options.app_features(project).collect::<Vec<_>>()).await?;
    build_prepared(project, abi, painter, options, features, kotlin).await
}

/// The ABI-independent prologue of [`build`]: validate the app's browser
/// engine plan for Android and Hydrolysis, require the generated launcher
/// crate and stage the font metadata its dependencies' build scripts read. A
/// build over several ABIs runs it once, then [`build_prepared`] per ABI.
///
/// # Errors
///
/// Returns an error when the app links an engine this pair cannot host, the
/// launcher crate has not been generated or the font resolution fails.
pub(crate) async fn prepare_for_build(project: &Project, features: &[String]) -> eyre::Result<()> {
    // Validate the engine plan for this pair before any work runs: the same
    // bound the desktop `hydrolysis::backend` enforces on its own path.
    project
        .validate_hydrolysis_capabilities(
            TargetPlatform::Android,
            &TargetPlatform::Android.triple(),
        )
        .await?;
    let backend_path = project.backend_path::<HydrolysisBackend>();
    if !fs::metadata(backend_path.join("Cargo.toml"))
        .await
        .is_ok_and(|metadata| metadata.is_file())
    {
        bail!(
            "Hydrolysis backend not found at {}. Run `water run --platform android --backend hydrolysis` to initialize it.",
            backend_path.display()
        );
    }
    resolve_declared_fonts(project, features).await.map(drop)
}

/// [`build_with_features`] for a caller that already ran
/// [`prepare_for_build`].
///
/// `kotlin` is the toolchain the caller's toolchain check resolved — the
/// build reuses it rather than probing `kotlinc` again.
///
/// # Errors
///
/// Returns an error when the NDK or SDK cannot be resolved or the build or
/// staging fails.
pub(crate) async fn build_prepared(
    project: &Project,
    abi: AndroidAbi,
    painter: HydrolysisAndroidPainter,
    options: BuildOptions,
    features: &[&str],
    kotlin: &KotlinToolchain,
) -> eyre::Result<HydrolysisAndroidBuild> {
    let host = project.host();
    // `-Cprefer-dynamic` on Android cannot resolve `std` to rustup's
    // prebuilt `libstd.so`, so the launcher — which never `dlopen`s modules —
    // links the runtime in.
    let options = options.with_static_runtime();
    let backend_path = project.backend_path::<HydrolysisBackend>();

    let platform = AndroidPlatform::new(abi);
    let triple = platform.triple();
    let framework = project.resolved_framework().await?;
    let min_api_level = framework.android_min_api_level()?;
    let context = resolve_android_build_context(host, abi, &triple, min_api_level, kotlin).await?;

    // The painter's feature is the launcher's own `gpu`/`hwui` selection —
    // the manifest routes it onto `hydrolysis` and `waterui`, so a `hwui`
    // painter links no GPU stack at all. The manifest declares it only where
    // the framework's `hydrolysis` does; a revision that predates the
    // painter is an error here, never a Cargo feature error.
    if !templates::generated_manifest_declares(&backend_path.join("Cargo.toml"), painter.name())? {
        bail!(
            "the `{painter}` Android painter is unavailable: the `hydrolysis` that {} resolves \
             declares no `{painter}` feature. Select a painter that framework revision supports \
             or move to a framework revision that ships it",
            framework.origin(),
        );
    }
    let launcher_manifest = backend_path.join("Cargo.toml");
    let strategy_feature =
        super::erased_dispatch(&launcher_manifest, options.uses_erased_dispatch())?;
    let inspector_feature = super::development_inspector(&launcher_manifest, options.is_release())?;
    let rust_build = RustBuild::for_project(project, &backend_path, triple.clone())
        .with_crate_type_override("cdylib")
        .with_rustc_flag(ANDROID_MAX_PAGE_SIZE_LINK_ARG)
        // Standard RELR tags require API 30; the framework minimum is API 33.
        // Pack other dynamic relocations with Android's API 23 encoding.
        .with_final_rustc_arg("-Clink-arg=-Wl,--pack-dyn-relocs=android+relr")
        .with_target_dir(project.water_target_dir(options.linkage()).await?)
        .with_features(
            std::iter::once(painter.name())
                .chain(features.iter().copied())
                .chain(strategy_feature),
        )
        .with_features(options.app_features(project))
        .with_envs(options.cargo_envs().iter().cloned())
        .with_envs(super::windows_arm64_llvm_envs(host).await?);
    let backend_features = assets::backend_features(
        project,
        &launcher_manifest,
        &triple,
        rust_build.features(),
        super::FEATURE_DESTINATIONS,
    )
    .await?;
    let rust_build = rust_build.with_features(backend_features);
    assets::seed_managed_crate_lock_for_features(
        project,
        &launcher_manifest,
        rust_build.features(),
    )
    .await?;
    // `app/src/debug/AndroidManifest.xml` already grants `INTERNET` for debug
    // builds, so audit the application's own feature graph before adding
    // `development_inspector`; explicit `inspector` selection still warns.
    let required_permissions =
        assets::scan_required_permissions(project, &launcher_manifest, rust_build.features())
            .await?;
    assets::warn_missing_permissions(project, &required_permissions, |key| {
        key.android_permission_name().is_some()
    });
    let rust_build = rust_build
        .with_features(inspector_feature)
        .with_envs(android_cargo_envs(&context, &triple))
        .with_env("PATH", android_path_env(host, &context).await?);

    let built = rust_build
        .build_lib(options.is_release())
        .await
        .wrap_err("failed to build the hydrolysis android launcher with cargo")?;

    Ok(HydrolysisAndroidBuild { built, context })
}

/// The file name the launcher cdylib is staged and loaded under.
pub(crate) fn launcher_library_name(project: &Project) -> String {
    format!(
        "lib{}.so",
        templates::hydrolysis::hydrolysis_library_target_name(
            &project.hydrolysis_backend_crate_name()
        )
    )
}

/// Stage the built cdylib where the generated Gradle project packages it:
/// `app/src/main/jniLibs/<abi>/` (or `options.output_dir()`), completed by
/// [`stage_runtime_libraries`].
async fn copy_build_outputs(
    project: &Project,
    options: &BuildOptions,
    abi: AndroidAbi,
    context: &AndroidBuildContext,
    built: &BuiltTarget,
) -> eyre::Result<()> {
    let output_dir = options.output_dir().map_or_else(
        || {
            android_dir(&project.backend_path::<HydrolysisBackend>())
                .join("app/src/main/jniLibs")
                .join(abi.as_str())
        },
        PathBuf::from,
    );
    fs::create_dir_all(&output_dir).await?;

    let library_name = launcher_library_name(project);
    crate::utils::copy_file_if_changed(&built.artifact, output_dir.join(&library_name)).await?;
    stage_runtime_libraries(&output_dir, library_name, abi, context).await?;
    Ok(())
}

/// Complete a directory that holds the launcher cdylib `library_name`:
/// `libc++_shared.so` joins it when the staged libraries need the STL, and
/// every staged library's 16 KiB `LOAD`-segment alignment is enforced.
/// Returns the staged library file names in `System.load` order —
/// `libc++_shared.so` first, the launcher cdylib last.
///
/// # Errors
/// Returns an error when a library cannot be read or copied, or a staged
/// library is misaligned.
pub(crate) async fn stage_runtime_libraries(
    output_dir: &Path,
    library_name: String,
    abi: AndroidAbi,
    context: &AndroidBuildContext,
) -> eyre::Result<Vec<String>> {
    // The NDK's shared STL follows the libraries that actually need it —
    // a Rust-only build never does — and loads first, ahead of the cdylib
    // that depends on it.
    let mut staged = Vec::new();
    if staged_libs_need_libcxx(output_dir).await? {
        let libcxx = "libc++_shared.so".to_string();
        crate::utils::copy_file_if_changed(
            ndk_libcxx_path(&context.ndk_path, abi),
            output_dir.join(&libcxx),
        )
        .await?;
        staged.push(libcxx);
    }
    staged.push(library_name);
    crate::elf::require_aligned_shared_libraries(output_dir).await?;
    Ok(staged)
}

/// Stage the project's `res`/`assets` tree into the generated Gradle app —
/// platform-theme resources, no `WaterUIFonts.kt` (the host registers no
/// fonts by reflection).
///
/// The faces the project declares ship inside the asset bundle, which is
/// the one tree an Android package namespaces (#2348) and the one
/// `HydrolysisEnvironment` syncs to the device: that is where
/// `hydrolysis::native_collection` reads an application's fonts from.
async fn copy_assets(
    project: &Project,
    symbols: &crate::artifact_symbols::ArtifactSymbols,
    dev_server: bool,
    features: &[String],
) -> eyre::Result<()> {
    let android_dir = android_dir(&project.backend_path::<HydrolysisBackend>());
    let fonts = resolve_declared_fonts(project, features).await?;
    assets::stage_project_assets_for_android(project, &android_dir, symbols, dev_server, &fonts)
        .await?;
    Ok(())
}

/// Package the staged Android build into an APK or AAB for `abis`.
///
/// Fetches the pinned host, verifies the painter's module exists in it,
/// renders the generated Gradle project, stages assets, then runs the
/// Gradle assemble/bundle task — the same task matrix the Android platform
/// backend drives.
///
/// # Errors
///
/// Returns an error when the host fetch fails, the painter is unavailable,
/// or the Gradle build fails.
pub async fn package_with_abis(
    project: &Project,
    painter: HydrolysisAndroidPainter,
    options: &PackageOptions,
    abis: &[AndroidAbi],
    built: &BuiltTarget,
    prepared: &crate::android::signing::PreparedSigning,
) -> eyre::Result<Artifact> {
    let host = project.host();
    // Prove the Android signing plan belongs to this project and these
    // options before any work — `[signing.android.debug]` /
    // `[signing.android.release]` is an Android platform contract, not a
    // per-backend feature.
    let signing = prepared.signing_for(project.root(), options)?;

    // The identifier becomes the app's Java package name in the Gradle
    // build below — reject an Android-invalid one before the SDK runs.
    let _ = project
        .bundle_identifier()
        .android_package_name()
        .map_err(|error| eyre::eyre!("{error}"))?;

    let host_project_dir = require_painter_module(project, painter).await?;
    scaffold_android_project(project, painter, &host_project_dir).await?;

    copy_assets(
        project,
        &built.app_symbols().await?,
        options.uses_dev_server(),
        &built.features,
    )
    .await?;

    let android_dir = android_dir(&project.backend_path::<HydrolysisBackend>());

    // Kotlin helpers and Maven coordinates declared by the dependency graph go
    // on the app module's classpath so Gradle compiles them into the dex, and
    // its manifest components into the app manifest. The scan mirrors the
    // exact feature selection used to compile the launcher, not the names of
    // capabilities enabled on its dependencies.
    let launcher_manifest = project
        .backend_path::<HydrolysisBackend>()
        .join("Cargo.toml");
    crate::assets::stage_android_declarations(
        project,
        &launcher_manifest,
        &android_dir.join("app"),
        crate::assets::AndroidDependencyScope::Implementation,
        &built.features,
    )
    .await?;

    let (command_name, output_kind, variant) = match (options.is_distribution(), options.is_debug())
    {
        (true, false) => ("bundleRelease", OutputKind::Bundle, "release"),
        (false, false) => ("assembleRelease", OutputKind::Apk, "release"),
        (false, true) => ("assembleDebug", OutputKind::Apk, "debug"),
        (true, true) => ("bundleDebug", OutputKind::Bundle, "debug"),
    };

    let abis_str = abis
        .iter()
        .map(|abi| abi.as_str())
        .collect::<Vec<_>>()
        .join(",");

    // The Rust cdylib is already staged under jniLibs; Gradle must not
    // rebuild it, and its ABI filters narrow to the requested set.
    // Release variants sign with `[signing.android.release]` unless the
    // decision was `--unsigned`, which suppresses the generated signingConfig
    // through the environment; debug variants sign with
    // `[signing.android.debug]` when configured or Gradle's default debug
    // keystore otherwise.
    let mut envs = vec![
        ("WATERUI_SKIP_RUST_BUILD", "1".to_owned()),
        ("WATERUI_ANDROID_ABIS", abis_str),
    ];
    if painter == HydrolysisAndroidPainter::Hwui {
        let directories = built
            .build_scripts
            .iter()
            .flat_map(|script| &script.env)
            .filter_map(|(key, value)| (key == "WATERUI_HWUI_KOTLIN_DIR").then_some(value))
            .collect::<std::collections::BTreeSet<_>>();
        let [directory] = directories.into_iter().collect::<Vec<_>>()[..] else {
            bail!(
                "HWUI packaging requires exactly one WATERUI_HWUI_KOTLIN_DIR from Cargo build-script outputs"
            );
        };
        envs.push(("WATERUI_HWUI_KOTLIN_DIR", directory.clone()));
    }
    if signing
        == crate::android::signing::AndroidSigning::Release(
            crate::android::signing::ReleaseSigning::Suppressed,
        )
    {
        envs.push((crate::android::signing::UNSIGNED_ENV, "1".to_owned()));
    }
    {
        // The app `includeBuild`s the materialized host directory, whose
        // `build/` and `.gradle/` every other build of it — a preview host
        // included — writes too.
        let _host_build =
            crate::water_dir::android_host_build_lock(host, &host_project_dir).await?;
        run_gradle_tasks(host, &android_dir, &[command_name], &envs).await?;
    }

    let path = packaged_artifact(&android_dir, output_kind, variant).await?;
    Ok(Artifact::new(project.bundle_identifier(), path))
}

/// Remove the staged `jniLibs` under the generated Gradle app.
///
/// # Errors
///
/// Returns an error if the directory cannot be removed.
pub async fn clean_jni_libs(project: &Project) -> eyre::Result<()> {
    let jni_libs_dir =
        android_dir(&project.backend_path::<HydrolysisBackend>()).join("app/src/main/jniLibs");
    remove_dir_if_present(&jni_libs_dir).await?;
    Ok(())
}

/// Remove `dir` and everything under it; a directory that is already gone
/// is the outcome asked for, and every other failure is reported.
async fn remove_dir_if_present(dir: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(dir).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// The preview host APK's application id — also the `run-as` package a
/// preview render stages its payload under.
pub const PREVIEW_HOST_PACKAGE: &str = "dev.waterui.hydrolysis.preview";

/// The instrumentation `am instrument` runs for a preview render.
pub const PREVIEW_HOST_INSTRUMENTATION: &str = "dev.waterui.hydrolysis.preview/dev.waterui.hydrolysis.preview.HydrolysisPreviewInstrumentation";

/// The Gradle project the preview host renders into, inside the managed
/// Hydrolysis backend.
fn preview_host_dir(backend_path: &Path) -> PathBuf {
    backend_path.join("android-preview-host")
}

/// The stamp recording the fingerprint a generated preview host was built
/// for — a match plus a resolvable APK skips the Gradle build entirely.
const PREVIEW_HOST_STAMP_FILE: &str = ".waterui-preview-host-fingerprint";

/// The sha256 a preview-host fingerprint carries — typed so its
/// `versionCode` projection needs no re-parse.
struct PreviewHostFingerprint([u8; 32]);

impl PreviewHostFingerprint {
    /// The APK `versionCode` this fingerprint installs as: its first 4
    /// bytes, big-endian, folded into `1..=2_000_000_000` so the code stays
    /// below the platform ceiling and never zero.
    const fn version_code(&self) -> u32 {
        u32::from_be_bytes([self.0[0], self.0[1], self.0[2], self.0[3]]) % 2_000_000_000 + 1
    }
}

impl std::fmt::Display for PreviewHostFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

/// The sha256 of everything a preview host APK bakes in: the host's
/// rendered scaffold (`rendered_outputs` with `versionCode` held constant,
/// so the hash covers the inputs — template trees, `minSdk`, host path —
/// not the fingerprint's own projection), the declared input set of the
/// pinned host's `preview` module — `src/` plus `build.gradle.kts`, plus
/// its manifest when it lives outside `src/`, so a `.DS_Store` or IDE file
/// dropped beside them cannot force a rebuild — and the host's root
/// `settings.gradle.kts`, `build.gradle.kts` and version catalog — hashed
/// sorted by relative path, each entry
/// length-prefixed so no pair of inputs can alias.
///
/// # Errors
///
/// Returns an error when a host file cannot be walked or read.
fn preview_host_fingerprint(
    host_project_dir: &Path,
    rendered: &[(PathBuf, Vec<u8>)],
) -> eyre::Result<PreviewHostFingerprint> {
    use sha2::Digest as _;

    let mut fingerprint_inputs: Vec<(String, Vec<u8>)> = rendered
        .iter()
        .map(|(path, contents)| {
            (
                format!("rendered:{}", path.to_string_lossy().replace('\\', "/")),
                contents.clone(),
            )
        })
        .collect();

    let preview_module = host_project_dir.join("preview");
    let mut hash_module_file = |path: &Path| -> eyre::Result<()> {
        let relative = path
            .strip_prefix(host_project_dir)
            .map_err(|error| eyre::eyre!("{error}"))?
            .to_string_lossy()
            .replace('\\', "/");
        fingerprint_inputs.push((
            relative,
            std::fs::read(path).wrap_err_with(|| format!("failed to read {}", path.display()))?,
        ));
        Ok(())
    };

    for entry in walkdir::WalkDir::new(preview_module.join("src")).follow_links(false) {
        let entry = entry.wrap_err_with(|| {
            format!(
                "failed to walk the preview host module {}",
                preview_module.display()
            )
        })?;
        if entry.file_type().is_file() {
            hash_module_file(entry.path())?;
        }
    }
    // `build.gradle.kts` is a declared input: a module without one is a
    // broken host checkout, not an empty input. Only the module-root
    // manifest is optional — most modules keep theirs under `src/`.
    hash_module_file(&preview_module.join("build.gradle.kts"))?;
    let root_manifest = preview_module.join("AndroidManifest.xml");
    match std::fs::symlink_metadata(&root_manifest) {
        Ok(_) => hash_module_file(&root_manifest)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(eyre::Report::from(error))
                .wrap_err_with(|| format!("failed to inspect {}", root_manifest.display()));
        }
    }
    // The host's root build files configure every module: the settings, the
    // root script that applies the catalog's compileSdk, and the catalog
    // that pins the Android Gradle Plugin.
    for root_file in [
        "settings.gradle.kts",
        "build.gradle.kts",
        "gradle/libs.versions.toml",
    ] {
        let path = host_project_dir.join(root_file);
        fingerprint_inputs.push((
            format!("host:{root_file}"),
            std::fs::read(&path).wrap_err_with(|| {
                format!("failed to read the preview host's {}", path.display())
            })?,
        ));
    }

    fingerprint_inputs.sort_by(|(a, _), (b, _)| a.cmp(b));
    let mut hasher = sha2::Sha256::new();
    for (path, contents) in &fingerprint_inputs {
        hasher.update((path.len() as u64).to_le_bytes());
        hasher.update(path.as_bytes());
        hasher.update((contents.len() as u64).to_le_bytes());
        hasher.update(contents);
    }
    Ok(PreviewHostFingerprint(hasher.finalize().into()))
}

/// Build — or reuse — the `water preview --platform android` host APK.
///
/// The host is a composite over the pinned Hydrolysis Android checkout
/// (`hydrolysis-android-host-subdirectory`), rendered under
/// `<backend>/android-preview-host/`; its `versionCode` is the
/// `preview_host_fingerprint`'s projection, so a changed template or a
/// changed host `preview` module produces a different code and the device
/// receives a reinstall. Returns the APK path and that `versionCode`.
///
/// A project's composite `includeBuild`s its materialized host directory,
/// whose Gradle build directories every build of it shares, so the Gradle
/// build runs under the host's build lock.
///
/// # Errors
///
/// Returns an error when the host checkout ships no `preview` module, the
/// project cannot render, or the Gradle build fails.
pub async fn ensure_preview_host_apk(project: &Project) -> eyre::Result<(PathBuf, u32)> {
    let host = project.host();
    let host_dir = preview_host_dir(&project.backend_path::<HydrolysisBackend>());
    let composite = PreviewHostComposite::prepare(project, &host_dir).await?;

    // The fingerprint covers the rendered scaffold with `versionCode` held
    // constant — hashing the real code would feed the projection back into
    // its own input.
    let rendered = templates::hydrolysis_android_preview::rendered_outputs(&composite.context(0))?;
    let fingerprint = smol::unblock({
        let host_project_dir = composite.host_project_dir.clone();
        move || preview_host_fingerprint(&host_project_dir, &rendered)
    })
    .await?;
    let version_code = fingerprint.version_code();
    composite.write(version_code).await?;

    let stamp = host_dir.join(PREVIEW_HOST_STAMP_FILE);
    if fs::read_to_string(&stamp)
        .await
        .is_ok_and(|contents| contents.trim() == fingerprint.to_string())
        && let Ok(apk) = packaged_artifact(&host_dir, OutputKind::Apk, "debug").await
    {
        return Ok((apk, version_code));
    }

    {
        let _host_build =
            crate::water_dir::android_host_build_lock(host, &composite.host_project_dir).await?;
        info!("Building the hydrolysis preview host APK");
        run_gradle_tasks(host, &host_dir, &[":app:assembleDebug"], &[]).await?;
    }
    fs::write(&stamp, fingerprint.to_string()).await?;
    let apk = packaged_artifact(&host_dir, OutputKind::Apk, "debug").await?;
    Ok((apk, version_code))
}

/// Render the preview-host composite Gradle project into `out`, stamped
/// with `version_code`.
///
/// The composite's `:app` packages the instrumentation and
/// `includeBuild`s the project's Hydrolysis Android host, resolved exactly
/// as `materialize_android_host` and `hydrolysis-android-host-subdirectory`
/// resolve it for every other build.
///
/// [`ensure_preview_host_apk`] renders the managed host through the same
/// preparation, and the `render_preview_host` example calls this so CI can
/// assemble the composite without a device.
///
/// # Errors
///
/// Returns an error when the host checkout cannot be materialized or ships
/// no `preview` module, the project's framework resolution or template
/// context cannot be built, the host cannot be expressed relative to `out`,
/// or the scaffold cannot be written.
pub async fn render_preview_host(
    project: &Project,
    out: &Path,
    version_code: u32,
) -> eyre::Result<()> {
    PreviewHostComposite::prepare(project, out)
        .await?
        .write(version_code)
        .await
}

/// A preview-host composite ready to render into `out`: the host checkout
/// materialized and its `preview` module verified, and the template context
/// built once from one framework resolution — the only place its host path
/// and `minSdk` are assembled. Only the `versionCode` varies per render.
struct PreviewHostComposite {
    /// The machine the project was opened on; the scaffold's Android SDK
    /// probe runs on it.
    toolchain_host: crate::toolchain::Host,
    out: PathBuf,
    /// The host checkout's Gradle root the composite `includeBuild`s.
    host_project_dir: PathBuf,
    /// The launcher context, without the preview entry.
    context: TemplateContext,
    /// The preview entry, its `versionCode` filled in per render.
    entry: HydrolysisAndroidPreviewTemplateEntry,
}

impl PreviewHostComposite {
    async fn prepare(project: &Project, out: &Path) -> eyre::Result<Self> {
        let resolved = project.resolved_framework().await?;
        let host_root = materialize_android_host(project, resolved).await?;
        let host_project_dir = host_root.join(resolved.hydrolysis_android_host_subdirectory()?);
        require_host_module(
            &host_project_dir,
            "preview",
            "the preview host composes the generated app against it",
        )
        .await?;
        let relative_host = pathdiff::diff_paths(&host_project_dir, out).ok_or_else(|| {
            eyre::eyre!(
                "cannot express the hydrolysis android host at {} relative to {}",
                host_project_dir.display(),
                out.display()
            )
        })?;
        let entry = HydrolysisAndroidPreviewTemplateEntry {
            host_project_dir: relative_host.to_string_lossy().replace('\\', "/"),
            min_api_level: resolved.android_min_api_level()?,
            version_code: 0,
        };
        Ok(Self {
            toolchain_host: project.host().clone(),
            out: out.to_path_buf(),
            host_project_dir,
            context: HydrolysisBackend::template_context(project, resolved).await?,
            entry,
        })
    }

    /// The template context stamped with `version_code`.
    fn context(&self, version_code: u32) -> TemplateContext {
        self.context.clone().with_hydrolysis_android_preview(
            HydrolysisAndroidPreviewTemplateEntry {
                version_code,
                ..self.entry.clone()
            },
        )
    }

    /// Write the composite stamped with `version_code` into `out`.
    async fn write(&self, version_code: u32) -> eyre::Result<()> {
        templates::hydrolysis_android_preview::scaffold(
            &self.toolchain_host,
            &self.out,
            &self.context(version_code),
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        path::{Path, PathBuf},
    };

    use super::*;
    use crate::{
        framework::ResolvedFramework,
        project::{ManagedBackends, Manifest},
        toolchain::{
            Host,
            testing::{TestMachine, tool_file_name},
        },
    };

    /// The stable resolution `fixture_project` records, pinned to a fixture
    /// mirror of the framework repository under `dir`: `write_local_checkout`'s
    /// manifest and lock plus the member crates a generated manifest resolves
    /// (`waterui` at the root, `waterui-apple` at `backends/apple`,
    /// `hydrolysis` at `backends/hydrolysis` — every
    /// directory `[workspace] members` names). The mirror's own commit is the
    /// release revision, so `git`-pinned member dependencies like
    /// `waterui-apple` — a precise source `[patch]` cannot redirect — fetch
    /// from the mirror the way a real build fetches the channel's revision.
    fn stable_checkout_framework_mirror(dir: &Path) -> std::io::Result<ResolvedFramework> {
        use crate::framework::test_fixtures::{
            git_commit_all, write_local_checkout, write_vendor_stub,
        };

        let waterui_root = dir.join("waterui");
        write_local_checkout(&waterui_root)?;
        std::fs::create_dir_all(waterui_root.join("src")).expect("waterui src");
        std::fs::write(waterui_root.join("src/lib.rs"), "").expect("waterui lib");
        write_vendor_stub(
            &waterui_root.join("backends/apple"),
            "waterui-apple",
            &["map", "video", "webview"],
        );
        write_vendor_stub(&waterui_root.join("backends/hydrolysis"), "hydrolysis", &[]);
        let revision = git_commit_all(&waterui_root, "stage member crates")?;
        Ok(
            crate::framework::test_fixtures::stable_checkout_framework_at(
                &format!("file://{}", waterui_root.display()),
                &revision,
            ),
        )
    }

    /// A minimal project whose `Water.toml` records the stable framework
    /// resolution so `resolved_framework` answers offline — the release
    /// provenance pointing at a fixture mirror `fixture_project` stages.
    async fn fixture_project(
        host: &Host,
        extra_manifest: &str,
    ) -> std::io::Result<(tempfile::TempDir, Project)> {
        fixture_project_with_deps(host, extra_manifest, "").await
    }

    /// [`fixture_project`] with extra `[dependencies]` entries on the
    /// fixture's `Cargo.toml`.
    async fn fixture_project_with_deps(
        host: &Host,
        extra_manifest: &str,
        cargo_dependencies: &str,
    ) -> std::io::Result<(tempfile::TempDir, Project)> {
        let temporary = tempfile::tempdir().expect("tempdir");
        let root = temporary.path().join("fixture");
        std::fs::create_dir_all(root.join("src")).expect("crate src");
        let mut manifest = Manifest::parse(&format!(
            "[package]\nname = \"Fixture\"\nbundle_identifier = \"dev.waterui.fixture\"\n{extra_manifest}"
        ))
        .expect("Water.toml parses");
        manifest.set_framework(Some(stable_checkout_framework_mirror(temporary.path())?));
        std::fs::write(
            root.join("Water.toml"),
            toml::to_string(&manifest).expect("manifest serializes"),
        )
        .expect("Water.toml");
        std::fs::write(
            root.join("Cargo.toml"),
            format!(
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n{cargo_dependencies}"
            ),
        )
        .expect("Cargo.toml");
        // `cargo metadata --locked` reads the lockfile; a dependency-free
        // crate's lock holds only itself.
        std::fs::write(
            root.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .expect("Cargo.lock");
        std::fs::write(root.join("src/lib.rs"), "").expect("lib.rs");

        // The launcher's feature-table probe resolves the generated
        // manifest's registry pins through `cargo metadata`; the workspace
        // `[patch.crates-io]` table the scaffold propagates redirects them to
        // local stubs — the only source `[patch]` can redirect without a
        // crates.io index — so the probe exercises the real generated
        // manifest without a published `waterui-*` 0.4.1 to find.
        let vendor_dir = temporary.path().join("vendor");
        crate::framework::test_fixtures::write_vendor_stub(
            &vendor_dir.join("waterui"),
            "waterui",
            &["image", "video", "webview"],
        );
        let manifest_path = root.join("Cargo.toml");
        let mut document: toml_edit::DocumentMut = std::fs::read_to_string(&manifest_path)
            .expect("project Cargo.toml exists")
            .parse()
            .expect("project Cargo.toml parses");
        document["patch"]["crates-io"]["waterui"]["path"] =
            toml_edit::value(vendor_dir.join("waterui").to_string_lossy().as_ref());
        std::fs::write(&manifest_path, document.to_string()).expect("write the patch table");

        // `Project::open` resolves the project's layout with `cargo metadata
        // --locked`; a plain offline resolve records the patched sources in
        // the lock first.
        let mut command = cargo_metadata::MetadataCommand::new();
        command
            .manifest_path(&manifest_path)
            .other_options(vec!["--offline".to_string()]);
        host.cargo_metadata(&command)
            .await
            .expect("offline metadata resolves the patched project");

        // The Apple companion's feature probe and the Gradle staging resolve
        // the framework mirror's `git` pins through the project's host, so
        // point cargo at a per-test `CARGO_HOME`: a fetch into the real
        // one is exactly the machine leak this seam exists to prevent.
        let host = host.with_env("CARGO_HOME", temporary.path().join("cargo-home"));
        let project = Project::open(&host, &root, ManagedBackends::NONE)
            .await
            .expect("fixture project opens");
        Ok((temporary, project))
    }

    /// A host whose `git` materializes `staged` — a fake framework checkout
    /// root carrying `backends/hydrolysis/android/<module>` directories as
    /// the host subdirectory — on checkout, as `materialize_android_host`'s fetch
    /// sequence would produce.
    fn machine_with_staged_host(staged: &Path, modules: &[&str]) -> (TestMachine, Host) {
        let machine = TestMachine::new();
        machine.install("git");
        for module in modules {
            let module_dir = machine.dir(staged.join("backends/hydrolysis/android").join(module));
            std::fs::write(module_dir.join("build.gradle.kts"), "// host module\n")
                .expect("staged gradle file");
        }
        let checkout = machine.root().join(staged).to_string_lossy().into_owned();
        let host = machine.host_with_rust_toolchain([("WATERUI_FAKE_GIT_CHECKOUT", checkout)]);
        (machine, host)
    }

    /// The painter is explicit: `--painter` wins over
    /// `[hydrolysis] painter`, which wins over the GPU default the
    /// plan names. Nothing in the chain substitutes silently.
    #[test]
    fn painter_resolution_prefers_the_override_then_the_manifest() -> std::io::Result<()> {
        smol::block_on(async {
            let home = tempfile::tempdir().expect("scratch home");
            let host = crate::toolchain::testing::real_toolchain_host(home.path());
            let (_temporary, project) = fixture_project(&host, "").await?;
            assert_eq!(
                resolve_painter(&project, None),
                HydrolysisAndroidPainter::Gpu
            );
            assert_eq!(
                resolve_painter(&project, Some(HydrolysisAndroidPainter::Hwui)),
                HydrolysisAndroidPainter::Hwui
            );

            let (_temporary, project) =
                fixture_project(&host, "\n[hydrolysis]\npainter = \"hwui\"\n").await?;
            assert_eq!(
                resolve_painter(&project, None),
                HydrolysisAndroidPainter::Hwui
            );
            assert_eq!(
                resolve_painter(&project, Some(HydrolysisAndroidPainter::Gpu)),
                HydrolysisAndroidPainter::Gpu
            );
            Ok(())
        })
    }

    /// A pinned host without a `preview` module is an explicit error naming
    /// the missing module — never a substitution.
    #[test]
    fn ensure_preview_host_apk_fails_without_the_preview_module() -> std::io::Result<()> {
        smol::block_on(async {
            let (_machine, host) = machine_with_staged_host(Path::new("staged"), &["gpu"]);
            let (_temporary, project) = fixture_project(&host, "").await?;

            let error = ensure_preview_host_apk(&project)
                .await
                .expect_err("a host without `preview` must fail");
            let message = format!("{error:#}");
            assert!(message.contains("preview"), "{message}");
            assert!(
                message.contains("backends/hydrolysis/android/preview"),
                "the error must name the missing module path: {message}"
            );
            Ok(())
        })
    }

    /// The managed host checkout is the `git -C` init/remote/fetch/checkout
    /// sequence the fake `git` materializes; the stamp file then answers the
    /// next scaffold without a fetch at all.
    #[test]
    fn materialize_android_host_materializes_then_reuses_the_stamped_checkout()
    -> std::io::Result<()> {
        smol::block_on(async {
            let (machine, host) = machine_with_staged_host(Path::new("staged"), &["gpu", "hwui"]);
            let (_temporary, project) = fixture_project(&host, "").await?;

            let resolved = project
                .resolved_framework()
                .await
                .expect("framework resolves");
            let checkout = materialize_android_host(&project, resolved)
                .await
                .expect("host materializes");
            // The checkout clones the framework repository itself at the
            // selected revision — the host lives inside it — and the stamp
            // records the revision the checkout directory names.
            let revision = match project
                .resolved_framework()
                .await
                .expect("the fixture framework resolves")
                .hydrolysis_android_host()
                .expect("the fixture pins a git host")
            {
                crate::framework::HydrolysisAndroidHost::Git { revision, .. } => {
                    revision.to_owned()
                }
                crate::framework::HydrolysisAndroidHost::Local { .. } => {
                    unreachable!("the fixture pins a git host, not a local one")
                }
            };
            assert!(checkout.ends_with(&revision));
            assert_eq!(
                std::fs::read_to_string(checkout.join(HOST_STAMP_FILE)).expect("stamp file"),
                revision,
                "the stamp records the revision the framework resolved"
            );
            assert!(
                checkout
                    .join("backends/hydrolysis/android/gpu/build.gradle.kts")
                    .is_file()
            );

            // A stamped checkout short-circuits before any fetch: remove the
            // fake git entirely and the host still resolves.
            std::fs::remove_file(machine.bin().join(tool_file_name("git")))
                .expect("remove fake git");
            let again = materialize_android_host(&project, resolved)
                .await
                .expect("stamped checkout needs no git");
            assert_eq!(again, checkout);
            Ok(())
        })
    }

    /// A `waterui_path` host mirrors into the staging root on every call:
    /// the ignore walk keeps build outputs and parent-ignored files out,
    /// edits and removals propagate on re-sync — while the staging tree's
    /// own ignored outputs, Gradle's state, survive it.
    #[test]
    fn stage_local_host_mirrors_sources_and_preserves_gradle_state() -> std::io::Result<()> {
        smol::block_on(async {
            const SUBDIRECTORY: &str = "backends/hydrolysis/android";
            let temporary = tempfile::tempdir().expect("tempdir");
            let checkout = temporary.path().join("checkout");
            let source = checkout.join("backends/hydrolysis/android");
            let staging_root = temporary.path().join("android-host/local");
            let staged = staging_root.join("backends/hydrolysis/android");

            std::fs::create_dir_all(source.join("build"))?;
            std::fs::write(source.join(".gitignore"), "build/\n")?;
            std::fs::write(source.join("settings.gradle.kts"), "// settings v1\n")?;
            std::fs::write(source.join("build/classes.jar"), "bytecode")?;
            std::fs::write(source.join("retired.gradle.kts"), "// gone next sync\n")?;
            let gradlew = source.join("gradlew");
            std::fs::write(&gradlew, "#!/bin/sh\n")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755))?;
            }
            // A checkout-root `.gitignore` reaches the host subdirectory:
            // the walk honors parents, so what it names never stages. No
            // `.git` exists here — `require_git(false)` applies the rules
            // anyway, the same an exported `waterui_path` tree would need.
            std::fs::write(checkout.join(".gitignore"), "*.log\n")?;
            std::fs::write(source.join("session.log"), "noise")?;

            stage_local_host(&checkout, SUBDIRECTORY, &staging_root)
                .await
                .expect("first stage");
            assert!(staged.join("settings.gradle.kts").is_file());
            assert!(staged.join(".gitignore").is_file());
            assert!(staged.join("retired.gradle.kts").is_file());
            assert!(!staged.join("build").exists(), "build outputs never stage");
            assert!(
                !staged.join("session.log").exists(),
                "checkout-root ignores apply"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(staged.join("gradlew"))?
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o111, 0o111, "gradlew keeps its execute bit");
            }
            let gitignore_mtime = std::fs::metadata(staged.join(".gitignore"))?.modified()?;

            std::fs::write(source.join("settings.gradle.kts"), "// settings v2\n")?;
            std::fs::remove_file(source.join("retired.gradle.kts"))?;
            // Gradle's own state in the staged tree — covered by the staged
            // `.gitignore`, so the mirror must never touch it.
            std::fs::create_dir_all(staged.join("build"))?;
            std::fs::write(staged.join("build/outputs.jar"), "gradle state")?;

            stage_local_host(&checkout, SUBDIRECTORY, &staging_root)
                .await
                .expect("re-stage");
            assert_eq!(
                std::fs::read_to_string(staged.join("settings.gradle.kts"))?,
                "// settings v2\n",
                "edits propagate on re-sync"
            );
            assert!(
                !staged.join("retired.gradle.kts").exists(),
                "a deleted source file leaves the mirror"
            );
            assert!(
                staged.join("build/outputs.jar").is_file(),
                "gradle state survives a re-sync"
            );
            assert_eq!(
                std::fs::metadata(staged.join(".gitignore"))?.modified()?,
                gitignore_mtime,
                "an unchanged file keeps its mtime for Gradle's up-to-date checks"
            );
            Ok(())
        })
    }

    /// A painter the pinned checkout does not ship is an error naming the
    /// painter and the missing module — never a substitution, per the plan's
    /// "an unavailable painter errors; it never selects another at runtime".
    #[test]
    fn an_unavailable_painter_is_an_error_not_a_fallback() -> std::io::Result<()> {
        smol::block_on(async {
            let (_machine, host) = machine_with_staged_host(Path::new("staged"), &["gpu"]);
            let (_temporary, project) = fixture_project(&host, "").await?;

            let host_project_dir = require_painter_module(&project, HydrolysisAndroidPainter::Gpu)
                .await
                .expect("gpu module exists");
            assert_eq!(host_project_dir.file_name().unwrap(), "android");

            let error = require_painter_module(&project, HydrolysisAndroidPainter::Hwui)
                .await
                .expect_err("hwui module is absent")
                .to_string();
            assert!(error.contains("hwui"), "{error}");
            assert!(error.contains("never falls back"), "{error}");
            Ok(())
        })
    }

    fn rendered_files(outputs: Vec<(PathBuf, Vec<u8>)>) -> BTreeMap<String, String> {
        outputs
            .into_iter()
            .filter_map(|(path, content)| {
                String::from_utf8(content)
                    .ok()
                    .map(|text| (path.to_string_lossy().into_owned(), text))
            })
            .collect()
    }

    /// The generated activity mounts the GPU painter's band through the
    /// host, takes its environment from intent extras, and leaves the asset
    /// sync to `HydrolysisEnvironment`.
    fn assert_gpu_app_activity(activity: &str) {
        assert!(
            activity.contains("import dev.waterui.hydrolysis.gpu.HydrolysisGpuBand"),
            "gpu band mounts on the gpu painter: {activity}"
        );
        assert!(activity.contains("HydrolysisHostView"), "{activity}");

        // The environment reaches the app through the launch-environment
        // handoff, claimed off the main thread in the host's
        // `prepareEnvironmentOverrides` slot — after the asset sync, before
        // the library load; nothing travels intent extras or system
        // properties.
        assert!(
            activity.contains("override fun prepareEnvironmentOverrides("),
            "{activity}"
        );
        assert!(
            activity.contains("LaunchEnvironmentLoader(this).prepare("),
            "{activity}"
        );
        assert!(
            activity.contains("waterui.launch.environment"),
            "{activity}"
        );
        assert!(!activity.contains("waterui.env."), "{activity}");
        assert!(!activity.contains("Os.setenv"), "{activity}");
        assert!(!activity.contains("SystemProperties"), "{activity}");

        // The host owns the asset sync off the main thread and the library
        // load behind it, so the activity carries no sync call of its own;
        // the startup marker moves behind the mount.
        assert!(!activity.contains("HydrolysisEnvironment"), "{activity}");
        assert!(!activity.contains("syncBundledAssets"), "{activity}");
        assert!(
            activity.contains("override fun onSessionMounted()"),
            "{activity}"
        );
        assert!(activity.contains("WATERUI_ROOT_READY"), "{activity}");
        // The launch screen covers the sync: it stays until the session
        // mounts instead of uncovering an empty host view.
        assert!(
            activity.contains("setKeepOnScreenCondition { !sessionMounted }"),
            "{activity}"
        );
        // The painter band arrives through the shared content-view
        // partial the embedded `WaterUi.kt` includes too.
        assert!(
            activity.contains("addView(HydrolysisGpuBand(context, session), 0)"),
            "{activity}"
        );
    }

    /// The generated Gradle project composites the pinned host checkout:
    /// `includeBuild` + `dependencySubstitution` for `host` and the selected
    /// painter, the painter's API floor, its ABI profile filters, R8 keeps,
    /// manifest permissions, and the painter's band mounted in the activity.
    #[test]
    fn the_scaffold_composites_the_pinned_host_and_gpu_painter() -> std::io::Result<()> {
        smol::block_on(async {
            let (_machine, host) = machine_with_staged_host(Path::new("staged"), &["gpu"]);
            let (_temporary, project) = fixture_project(
                &host,
                "\n[permissions]\ninternet = { enable = true, description = \"fixture\" }\n",
            )
            .await?;
            let host_project_dir = require_painter_module(&project, HydrolysisAndroidPainter::Gpu)
                .await
                .expect("host project dir");

            let files = rendered_files(
                rendered_android_outputs(
                    &project,
                    HydrolysisAndroidPainter::Gpu,
                    &host_project_dir,
                )
                .await
                .expect("scaffold renders"),
            );

            let settings = files["settings.gradle.kts"].as_str();
            assert!(
                settings.contains("includeBuild(\"../android-host/"),
                "the host checkout is an included build: {settings}"
            );
            assert!(
                settings.contains("dev.waterui.hydrolysis:host"),
                "host substitution: {settings}"
            );
            assert!(
                settings.contains(
                    "substitute(module(\"dev.waterui.hydrolysis:gpu\")).using(project(\":gpu\"))"
                ),
                "gpu painter substitution: {settings}"
            );
            crate::assets::assert_settings_plugin_markers(settings);

            let gradle = files["app/build.gradle.kts"].as_str();
            assert!(gradle.contains("minSdk = 33"), "gpu api floor: {gradle}");
            crate::assets::assert_module_plugin_markers(gradle);
            assert!(
                gradle.contains("\"dev.waterui.hydrolysis:host\""),
                "{gradle}"
            );
            assert!(
                gradle.contains("\"dev.waterui.hydrolysis:gpu\""),
                "{gradle}"
            );
            assert!(gradle.contains("WATERUI_ANDROID_ABIS"), "{gradle}");
            assert!(gradle.contains("WATERUI_SKIP_RUST_BUILD"), "{gradle}");
            // The ABI profile: release filters to the ABI map so a packaged
            // app ships the requested architectures only.
            assert!(gradle.contains("\"arm64-v8a\" to \"arm64\""), "{gradle}");
            assert!(gradle.contains("\"x86_64\" to \"x86-64\""), "{gradle}");
            // Signing/shrinking on the release profile, kept narrow.
            assert!(gradle.contains("isMinifyEnabled = true"), "{gradle}");
            assert!(gradle.contains("isShrinkResources = true"), "{gradle}");
            assert!(gradle.contains("proguard-rules.pro"), "{gradle}");

            let wrapper = files["gradle/wrapper/gradle-wrapper.properties"].as_str();
            let declared = crate::framework::test_fixtures::stable_checkout_framework()
                .android_gradle_version()
                .expect("the fixture declares its Gradle release")
                .to_owned();
            assert!(
                wrapper.contains(&format!("gradle-{declared}-bin.zip")),
                "the scaffolded wrapper pins the declared Gradle release: {wrapper}"
            );

            let manifest = files["app/src/main/AndroidManifest.xml"].as_str();
            assert!(
                manifest.contains(
                    "    <!-- begin waterui android manifest permissions -->\n    <!-- end waterui android manifest permissions -->\n    <application"
                ),
                "the scaffold leaves the permissions block empty for the stage to fill before <application>: {manifest}"
            );
            assert!(
                manifest.contains("android:name=\".MainActivity\""),
                "{manifest}"
            );
            assert!(manifest.contains("android:exported=\"true\""), "{manifest}");
            crate::assets::assert_component_markers_inside_application(manifest);

            // A debug build prepares the inspector endpoint, so the debug
            // source set declares INTERNET whatever the project declares.
            let debug_manifest = files["app/src/debug/AndroidManifest.xml"].as_str();
            assert!(
                debug_manifest.contains("android:name=\"android.permission.INTERNET\""),
                "{debug_manifest}"
            );

            assert_gpu_app_activity(files["app/src/main/java/MainActivity.kt"].as_str());

            // The JNI keep travels with the host library: its
            // consumer-rules.pro keeps every @CalledFromNative member, so
            // the app's own rules carry no per-method list.
            let proguard = files["app/proguard-rules.pro"].as_str();
            assert!(!proguard.contains("keepclassmembers"), "{proguard}");
            assert!(proguard.contains("CalledFromNative"), "{proguard}");

            // The 16 KiB page alignment the plan requires of every staged
            // native library is asserted by build(), which reuses
            // `require_aligned_shared_libraries` — the template level only
            // needs to not defeat it.
            assert!(files.contains_key("gradlew"), "gradle wrapper ships");
            assert!(
                !manifest.contains("usesCleartextTraffic")
                    && !manifest.contains("networkSecurityConfig"),
                "default Android manifest keeps strict HTTPS policy: {manifest}"
            );
            assert!(
                !files.contains_key(crate::network::ANDROID_NETWORK_SECURITY_CONFIG_PATH),
                "default Android scaffold emits no network_security_config.xml"
            );
            Ok(())
        })
    }

    #[test]
    fn network_config_lowers_to_android_manifest_security_config_and_apple_ats()
    -> std::io::Result<()> {
        smol::block_on(async {
            let (_machine, host) = machine_with_staged_host(Path::new("staged"), &["gpu"]);
            let (_temporary, project) = fixture_project(
                &host,
                "\n[network]\nallow_local_networking = true\ncleartext_domains = [\"staging.example.test\"]\n",
            )
            .await?;
            let host_project_dir = require_painter_module(&project, HydrolysisAndroidPainter::Gpu)
                .await
                .expect("host project dir");

            let files = rendered_files(
                rendered_android_outputs(
                    &project,
                    HydrolysisAndroidPainter::Gpu,
                    &host_project_dir,
                )
                .await
                .expect("scaffold renders"),
            );
            let manifest = files["app/src/main/AndroidManifest.xml"].as_str();
            assert!(
                manifest.contains(
                    "android:networkSecurityConfig=\"@xml/waterui_network_security_config\""
                ),
                "manifest must reference generated network security config: {manifest}"
            );
            assert!(
                !manifest.contains("android:usesCleartextTraffic"),
                "local/domain-only policy must not enable global cleartext traffic: {manifest}"
            );
            let xml = files[crate::network::ANDROID_NETWORK_SECURITY_CONFIG_PATH].as_str();
            assert!(xml.contains(r#"<base-config cleartextTrafficPermitted="false" />"#));
            assert!(xml.contains(r#"<domain includeSubdomains="false">localhost</domain>"#));
            assert!(
                xml.contains(r#"<domain includeSubdomains="true">staging.example.test</domain>"#)
            );

            // Apple Info.plist lowering for both macOS and iOS picks up the same `[network]` table.
            let bundle_id = project
                .bundle_identifier()
                .apple_bundle_identifier()
                .expect("valid Apple bundle id");
            let app = crate::apple::app_bundle::PlistApp {
                display_name: "Demo",
                launch: crate::templates::LaunchTemplateEntry::default(),
                accessory: false,
                multiple_scenes: false,
            };
            for platform in [TargetPlatform::MacOS, TargetPlatform::IOS] {
                let plist = crate::apple::app_bundle::apple_info_plist(
                    &app, &project, platform, "26.0", "Demo", &bundle_id,
                );
                let ats = plist
                    .get("NSAppTransportSecurity")
                    .and_then(plist::Value::as_dictionary)
                    .expect("NSAppTransportSecurity must be emitted");
                assert_eq!(
                    ats.get("NSAllowsLocalNetworking"),
                    Some(&plist::Value::Boolean(true))
                );
                let domains = ats
                    .get("NSExceptionDomains")
                    .and_then(plist::Value::as_dictionary)
                    .expect("NSExceptionDomains must be emitted");
                assert!(domains.contains_key("staging.example.test"));
            }

            // Re-scaffolding with `[network]` removed clears stale `waterui_network_security_config.xml`.
            scaffold_android_project(&project, HydrolysisAndroidPainter::Gpu, &host_project_dir)
                .await
                .expect("initial scaffold");
            let xml_path = android_dir(&project.backend_path::<HydrolysisBackend>())
                .join(crate::network::ANDROID_NETWORK_SECURITY_CONFIG_PATH);
            assert!(xml_path.is_file(), "security config xml must be written");

            let (_tmp_default, default_project) = fixture_project(&host, "").await?;
            let default_ctx = android_template_context(
                &default_project,
                HydrolysisAndroidPainter::Gpu,
                &host_project_dir,
                &android_dir(&project.backend_path::<HydrolysisBackend>()),
            )
            .await
            .expect("default context");
            crate::templates::hydrolysis_android::scaffold(
                default_project.host(),
                &android_dir(&project.backend_path::<HydrolysisBackend>()),
                &default_ctx,
            )
            .await?;
            assert!(
                !xml_path.exists(),
                "stale network_security_config.xml must be removed when policy is cleared"
            );
            Ok(())
        })
    }

    #[test]
    fn links_config_lowers_to_android_manifest_and_asset_statements() -> std::io::Result<()> {
        smol::block_on(async {
            let (_machine, host) = machine_with_staged_host(Path::new("staged"), &["gpu"]);
            let (_temporary, project) = fixture_project(
                &host,
                r#"
[links]
schemes = ["MyApp", "myapp-auth"]
universal_links = [
    "example.com",
    { host = "links.example.com", path_prefixes = ["/invite", "/a&b"] },
]
webcredentials = ["auth.example.com", "example.com"]
developer_mode = true
"#,
            )
            .await?;
            let host_project_dir = require_painter_module(&project, HydrolysisAndroidPainter::Gpu)
                .await
                .expect("host project dir");

            let files = rendered_files(
                rendered_android_outputs(
                    &project,
                    HydrolysisAndroidPainter::Gpu,
                    &host_project_dir,
                )
                .await
                .expect("scaffold renders"),
            );
            let manifest = files["app/src/main/AndroidManifest.xml"].as_str();
            assert_eq!(
                manifest
                    .matches(r#"<intent-filter android:autoVerify="true">"#)
                    .count(),
                2,
                "each universal_links entry renders its own autoVerify intent-filter: {manifest}"
            );
            assert!(
                manifest.contains(r#"<data android:scheme="https" android:host="example.com" />"#),
                "host-only universal link must emit scheme+host <data>: {manifest}"
            );
            assert!(
                manifest.contains(
                    r#"<data android:scheme="https" android:host="links.example.com" android:pathPrefix="/invite" />"#
                ),
                "path_prefixes universal link must emit pathPrefix <data>: {manifest}"
            );
            assert!(
                manifest.contains(
                    r#"<data android:scheme="https" android:host="links.example.com" android:pathPrefix="/a&#38;b" />"#
                ),
                "pathPrefix XML special characters must be escaped: {manifest}"
            );
            assert!(
                manifest.contains(r#"<data android:scheme="myapp" />"#)
                    && manifest.contains(r#"<data android:scheme="myapp-auth" />"#),
                "schemes must render in an ACTION_VIEW intent-filter: {manifest}"
            );
            assert!(
                manifest.contains(r#"android:name="asset_statements""#)
                    && manifest.contains(r#"android:resource="@string/asset_statements""#),
                "webcredentials must emit asset_statements <meta-data>: {manifest}"
            );

            let asset_statements_xml = files[crate::links::ANDROID_ASSET_STATEMENTS_PATH].as_str();
            assert!(
                asset_statements_xml
                    .contains("https://auth.example.com/.well-known/assetlinks.json")
                    && asset_statements_xml
                        .contains("https://example.com/.well-known/assetlinks.json"),
                "waterui_asset_statements.xml must list every webcredentials host: {asset_statements_xml}"
            );
            Ok(())
        })
    }

    #[test]
    fn links_config_cleanup_removes_stale_android_asset_statements() -> std::io::Result<()> {
        smol::block_on(async {
            let (_machine, host) = machine_with_staged_host(Path::new("staged"), &["gpu"]);
            let (_temporary, project) = fixture_project(
                &host,
                "\n[links]\nwebcredentials = [\"auth.example.com\"]\n",
            )
            .await?;
            let host_project_dir = require_painter_module(&project, HydrolysisAndroidPainter::Gpu)
                .await
                .expect("host project dir");

            scaffold_android_project(&project, HydrolysisAndroidPainter::Gpu, &host_project_dir)
                .await
                .expect("initial scaffold");
            let target_android_dir = android_dir(&project.backend_path::<HydrolysisBackend>());
            let statements_path =
                target_android_dir.join(crate::links::ANDROID_ASSET_STATEMENTS_PATH);
            assert!(
                statements_path.is_file(),
                "waterui_asset_statements.xml must be written"
            );

            let (_tmp_default, default_project) = fixture_project(&host, "").await?;
            let default_files = rendered_files(
                rendered_android_outputs(
                    &default_project,
                    HydrolysisAndroidPainter::Gpu,
                    &host_project_dir,
                )
                .await
                .expect("default scaffold renders"),
            );
            let default_manifest = default_files["app/src/main/AndroidManifest.xml"].as_str();
            assert!(
                !default_manifest.contains("autoVerify")
                    && !default_manifest.contains("asset_statements"),
                "default Android manifest emits no deep-link or asset_statements entries: {default_manifest}"
            );
            assert!(
                !default_files.contains_key(crate::links::ANDROID_ASSET_STATEMENTS_PATH),
                "default Android scaffold emits no waterui_asset_statements.xml"
            );

            let default_ctx = android_template_context(
                &default_project,
                HydrolysisAndroidPainter::Gpu,
                &host_project_dir,
                &target_android_dir,
            )
            .await
            .expect("default context");
            crate::templates::hydrolysis_android::scaffold(
                default_project.host(),
                &target_android_dir,
                &default_ctx,
            )
            .await?;
            assert!(
                !statements_path.exists(),
                "stale waterui_asset_statements.xml must be removed when webcredentials is cleared"
            );
            Ok(())
        })
    }

    /// The application's own graph selects the engine: a `webview` feature
    /// edge on the vendored `waterui` stub is the signal `uses_standard_webview`
    /// resolves through `cargo tree`.
    fn stage_webview_feature(temporary: &tempfile::TempDir, project: &Project) {
        let manifest_path = project.root().join("Cargo.toml");
        let mut document: toml_edit::DocumentMut = std::fs::read_to_string(&manifest_path)
            .expect("project Cargo.toml exists")
            .parse()
            .expect("project Cargo.toml parses");
        document["dependencies"]["waterui"]["path"] = toml_edit::value(
            temporary
                .path()
                .join("vendor/waterui")
                .to_string_lossy()
                .as_ref(),
        );
        document["dependencies"]["waterui"]["features"] =
            toml_edit::value(toml_edit::Array::from_iter(["webview"]));
        std::fs::write(&manifest_path, document.to_string()).expect("write Cargo.toml");
    }

    /// The Cargo feature and the Gradle module flag are one decision,
    /// `webview_backend_feature`: a project using the standard `WebView`
    /// compiles `webview-system` into the launcher's `hydrolysis` and marks
    /// the Gradle context so the scaffold substitutes the `:webview` module.
    /// Both assertions run through `HydrolysisBackend::template_context` —
    /// the context the launcher `Cargo.toml` actually renders from.
    #[test]
    fn the_launcher_manifest_enables_webview_system_for_a_webview_app() -> std::io::Result<()> {
        smol::block_on(async {
            let (_machine, host) =
                machine_with_staged_host(Path::new("staged"), &["gpu", "webview"]);
            let (temporary, project) = fixture_project(&host, "").await?;
            stage_webview_feature(&temporary, &project);

            let resolved = project
                .resolved_framework()
                .await
                .expect("the fixture's framework resolves");
            let ctx = HydrolysisBackend::template_context(&project, resolved)
                .await
                .expect("template context builds");
            assert_eq!(
                ctx.webview_backend_feature()
                    .expect("the launcher context carries Android's answers"),
                Some("webview-system")
            );
            let outputs = crate::templates::hydrolysis::rendered_outputs_with_painters(
                &ctx,
                "waterui-test-hydrolysis",
            )
            .expect("hydrolysis outputs render");
            let cargo_toml = outputs
                .iter()
                .find(|(path, _)| path == Path::new("Cargo.toml"))
                .map(|(_, content)| String::from_utf8_lossy(content).into_owned())
                .expect("a Cargo.toml output");
            // Only the Android target's hydrolysis edge counts: the desktop
            // section may carry the same feature name.
            let manifest = cargo_toml
                .parse::<toml::Table>()
                .expect("launcher Cargo.toml should parse");
            let features = manifest["target"]["cfg(target_os = \"android\")"]["dependencies"]
                ["hydrolysis"]["features"]
                .as_array()
                .expect("hydrolysis dependency features should be an array")
                .iter()
                .map(|feature| feature.as_str().expect("feature should be a string"))
                .collect::<Vec<_>>();
            assert!(
                features.contains(&"webview-system"),
                "android hydrolysis features: {features:?}"
            );

            let host_project_dir = require_painter_module(&project, HydrolysisAndroidPainter::Gpu)
                .await
                .expect("host project dir");
            let ctx = android_template_context(
                &project,
                HydrolysisAndroidPainter::Gpu,
                &host_project_dir,
                &android_dir(&project.backend_path::<HydrolysisBackend>()),
            )
            .await
            .expect("android template context builds");
            assert!(
                ctx.hydrolysis_android_has_system_webview()
                    .expect("android context carries Android browser answers")
            );
            Ok(())
        })
    }

    /// An app that enables the facade `webview` feature composites the pinned
    /// host's `webview/` module the same way it composites the painter:
    /// `dependencySubstitution` for the coordinate and the module on the app
    /// classpath. An app without it renders neither line.
    #[test]
    fn the_scaffold_composites_the_webview_module_for_a_webview_app() -> std::io::Result<()> {
        smol::block_on(async {
            let (_machine, host) =
                machine_with_staged_host(Path::new("staged"), &["gpu", "webview"]);
            let (temporary, project) = fixture_project(&host, "").await?;
            stage_webview_feature(&temporary, &project);

            let host_project_dir = require_painter_module(&project, HydrolysisAndroidPainter::Gpu)
                .await
                .expect("host project dir");

            let files = rendered_files(
                rendered_android_outputs(
                    &project,
                    HydrolysisAndroidPainter::Gpu,
                    &host_project_dir,
                )
                .await
                .expect("scaffold renders"),
            );

            let settings = files["settings.gradle.kts"].as_str();
            assert!(
                settings.contains(
                    "substitute(module(\"dev.waterui.hydrolysis:webview\")).using(project(\":webview\"))"
                ),
                "webview module substitution: {settings}"
            );
            let gradle = files["app/build.gradle.kts"].as_str();
            assert!(
                gradle.contains("implementation(\"dev.waterui.hydrolysis:webview\")"),
                "webview module on the classpath: {gradle}"
            );

            // The embedded library's launcher compiles the same
            // `webview-system` bridge, so its AAR publishes and depends on
            // the module too.
            let embedded = rendered_files(
                embedded::rendered_embedded_outputs(
                    &project,
                    HydrolysisAndroidPainter::Gpu,
                    &host_project_dir,
                    "0.0.0-webview",
                    "0.1.0",
                )
                .await
                .expect("embedded scaffold renders"),
            );
            let settings = embedded["settings.gradle.kts"].as_str();
            assert!(
                settings.contains(
                    "substitute(module(\"dev.waterui.hydrolysis:webview\")).using(project(\":webview\"))"
                ),
                "embedded webview module substitution: {settings}"
            );
            let module = embedded["waterui/build.gradle.kts"].as_str();
            assert!(
                module.contains("api(\"dev.waterui.hydrolysis:webview:0.0.0-webview\")"),
                "embedded webview module dependency: {module}"
            );

            // A staged host without the module is a scaffold-time error, not
            // a Gradle failure downstream. A fresh fixture keeps the pinned
            // checkout from the first half out of the way — it is keyed by
            // project and fake-git only overlays into it.
            let (_machine2, host) = machine_with_staged_host(Path::new("staged"), &["gpu"]);
            let (temporary2, project2) = fixture_project(&host, "").await?;
            stage_webview_feature(&temporary2, &project2);
            let missing_dir = require_painter_module(&project2, HydrolysisAndroidPainter::Gpu)
                .await
                .expect("host project dir");
            let error =
                rendered_android_outputs(&project2, HydrolysisAndroidPainter::Gpu, &missing_dir)
                    .await
                    .expect_err("a host without webview/ is an error");
            assert!(
                error.to_string().contains("webview"),
                "the error names the missing module: {error}"
            );
            Ok(())
        })
    }

    /// The same project without the `webview` feature renders neither the
    /// substitution nor the dependency.
    #[test]
    fn a_non_webview_app_composites_no_webview_module() -> std::io::Result<()> {
        smol::block_on(async {
            let (_machine, host) = machine_with_staged_host(Path::new("staged"), &["gpu"]);
            let (_temporary, project) = fixture_project(&host, "").await?;
            let host_project_dir = require_painter_module(&project, HydrolysisAndroidPainter::Gpu)
                .await
                .expect("host project dir");

            let files = rendered_files(
                rendered_android_outputs(
                    &project,
                    HydrolysisAndroidPainter::Gpu,
                    &host_project_dir,
                )
                .await
                .expect("scaffold renders"),
            );

            let settings = files["settings.gradle.kts"].as_str();
            assert!(
                !settings.contains("hydrolysis:webview"),
                "no webview substitution: {settings}"
            );
            let gradle = files["app/build.gradle.kts"].as_str();
            assert!(
                !gradle.contains("hydrolysis:webview"),
                "no webview dependency: {gradle}"
            );
            Ok(())
        })
    }

    /// Release builds carry only the permissions the project declares: one
    /// declaring none gets no INTERNET in its main manifest, while its debug
    /// source set still declares it for the inspector endpoint.
    #[test]
    fn only_the_debug_source_set_adds_internet_to_an_undeclaring_project() -> std::io::Result<()> {
        smol::block_on(async {
            let (_machine, host) = machine_with_staged_host(Path::new("staged"), &["gpu"]);
            let (_temporary, project) = fixture_project(&host, "").await?;
            let host_project_dir = require_painter_module(&project, HydrolysisAndroidPainter::Gpu)
                .await
                .expect("host project dir");

            let files = rendered_files(
                rendered_android_outputs(
                    &project,
                    HydrolysisAndroidPainter::Gpu,
                    &host_project_dir,
                )
                .await
                .expect("scaffold renders"),
            );

            let manifest = files["app/src/main/AndroidManifest.xml"].as_str();
            assert!(
                !manifest.contains("android.permission.INTERNET"),
                "{manifest}"
            );
            let debug_manifest = files["app/src/debug/AndroidManifest.xml"].as_str();
            assert!(
                debug_manifest.contains("android:name=\"android.permission.INTERNET\""),
                "{debug_manifest}"
            );
            Ok(())
        })
    }

    /// The generated Gradle script resolves `projectRoot` against the
    /// `android/` Gradle project dir, so the entry must carry the root
    /// relative to that dir — the launcher crate's backend-dir-relative path
    /// (`project_root_relative_path`) lands one `..` short and was the F2
    /// defect. Canonicalizing the joined path must land back on the project
    /// root, and the rendered script must use this value.
    #[test]
    fn the_scaffolded_project_root_resolves_against_the_android_dir() -> std::io::Result<()> {
        smol::block_on(async {
            let home = tempfile::tempdir().expect("scratch home");
            let host = crate::toolchain::testing::real_toolchain_host(home.path());
            let (_temporary, project) = fixture_project(&host, "").await?;
            let android_dir = android_dir(&project.backend_path::<HydrolysisBackend>());
            std::fs::create_dir_all(&android_dir).expect("android dir");
            let host_project_dir = project.root().join("android-host");

            let entry = template_entry(
                &project,
                HydrolysisAndroidPainter::Gpu,
                &host_project_dir,
                &android_dir,
                false,
            )
            .await
            .expect("template entry");
            let resolved = android_dir
                .join(&entry.project_root)
                .canonicalize()
                .expect("the scaffolded projectRoot resolves");
            assert_eq!(
                resolved,
                project.root().canonicalize().expect("project root"),
                "projectRoot must resolve to the application project root"
            );

            let files = rendered_files(
                rendered_android_outputs(
                    &project,
                    HydrolysisAndroidPainter::Gpu,
                    &host_project_dir,
                )
                .await
                .expect("scaffold renders"),
            );
            let gradle = files["app/build.gradle.kts"].as_str();
            assert!(
                gradle.contains(&format!("resolve(\"{}\")", entry.project_root)),
                "the rendered projectRoot uses the android-dir-relative path: {gradle}"
            );
            Ok(())
        })
    }

    /// The hwui painter renders its module and dependency coordinates and
    /// ships no GPU band view. Its own API 34 requirement sits above the
    /// framework floor, so the generated `minSdk` is the painter's.
    #[test]
    fn the_hwui_painter_renders_at_its_own_floor_and_mounts_no_band() -> std::io::Result<()> {
        smol::block_on(async {
            let (_machine, host) = machine_with_staged_host(Path::new("staged"), &["hwui"]);
            let (_temporary, project) = fixture_project(&host, "").await?;
            let host_project_dir = require_painter_module(&project, HydrolysisAndroidPainter::Hwui)
                .await
                .expect("host project dir");

            let files = rendered_files(
                rendered_android_outputs(
                    &project,
                    HydrolysisAndroidPainter::Hwui,
                    &host_project_dir,
                )
                .await
                .expect("scaffold renders"),
            );

            let settings = files["settings.gradle.kts"].as_str();
            assert!(
                settings.contains(
                    "substitute(module(\"dev.waterui.hydrolysis:hwui\")).using(project(\":hwui\"))"
                ),
                "hwui substitution: {settings}"
            );

            let gradle = files["app/build.gradle.kts"].as_str();
            assert!(
                gradle.contains("minSdk = 34"),
                "hwui painter api floor: {gradle}"
            );
            assert!(
                gradle.contains("\"dev.waterui.hydrolysis:hwui\""),
                "{gradle}"
            );

            let activity = files["app/src/main/java/MainActivity.kt"].as_str();
            assert!(
                !activity.contains("HydrolysisGpuBand"),
                "no GPU band view exists in the hwui build: {activity}"
            );
            Ok(())
        })
    }

    /// The embedded settings include the host checkout as `hydrolysis-host`
    /// with both substitutions and import that checkout's version catalog.
    fn assert_embedded_settings(settings: &str, painter: HydrolysisAndroidPainter) {
        assert!(settings.contains("include(\":waterui\")"), "{settings}");
        assert!(
            settings.contains("name = \"hydrolysis-host\""),
            "{settings}"
        );
        assert!(
            settings.contains(
                "substitute(module(\"dev.waterui.hydrolysis:host\")).using(project(\":host\"))"
            ),
            "{settings}"
        );
        assert!(
            settings.contains(&format!(
                "substitute(module(\"{}\")).using(project(\":{}\"))",
                painter.gradle_dependency(),
                painter.host_module()
            )),
            "{settings}"
        );

        // The build applies its plugins from the catalog of the host
        // checkout it includes.
        let included = settings
            .split("includeBuild(\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("the settings include the host build");
        assert!(
            settings.contains(&format!(
                "from(files(\"{included}/gradle/libs.versions.toml\"))"
            )),
            "{settings}"
        );
    }

    /// The `waterui` module publishes `group:crate:version` against the host
    /// and painter artifacts at `version`, compiling against the host's
    /// compileSdk and declaring it as its consumers' minimum.
    fn assert_embedded_module(module: &str, painter: HydrolysisAndroidPainter, version: &str) {
        assert!(module.contains("id(\"com.android.library\")"), "{module}");
        assert!(
            module.contains("namespace = \"dev.waterui.fixture.waterui\""),
            "{module}"
        );
        assert!(
            module.contains(&format!("api(\"dev.waterui.hydrolysis:host:{version}\")")),
            "{module}"
        );
        assert!(
            module.contains(&format!(
                "api(\"{}:{version}\")",
                painter.gradle_dependency()
            )),
            "{module}"
        );
        assert!(
            module.contains("groupId = \"dev.waterui.fixture\""),
            "{module}"
        );
        assert!(module.contains("artifactId = \"fixture\""), "{module}");
        assert!(module.contains("version = \"0.1.0\""), "{module}");
        assert!(
            module.contains(&format!("compileSdk = {}", embedded::TEST_COMPILE_SDK)),
            "{module}"
        );
        assert!(
            module.contains(&format!("minCompileSdk = {}", embedded::TEST_COMPILE_SDK)),
            "{module}"
        );
        assert!(module.contains("from(components[\"release\"])"), "{module}");
        // WaterUi.kt pulls in no androidx.core API — the library
        // declares no `core-ktx` dependency.
        assert!(!module.contains("core-ktx"), "{module}");
    }

    /// The embedded library scaffold: `settings.gradle.kts` includes the
    /// host checkout as a build named `hydrolysis-host` with both
    /// substitutions, the `waterui` module publishes `group:crate:version`
    /// declaring the host and painter artifacts at the stamped version, and
    /// `WaterUi.kt` carries the library name and the painter's band.
    #[test]
    fn hydrolysis_android_embedded_renders_a_publishing_library() -> std::io::Result<()> {
        smol::block_on(async {
            const VERSION: &str = "0.0.0-deadbeefcafe00";
            let (_machine, host) =
                machine_with_staged_host(Path::new("staged"), &["gpu", "cpu", "hwui"]);
            let (_temporary, project) = fixture_project(&host, "").await?;

            for painter in [
                HydrolysisAndroidPainter::Gpu,
                HydrolysisAndroidPainter::Cpu,
                HydrolysisAndroidPainter::Hwui,
            ] {
                let host_project_dir = require_painter_module(&project, painter)
                    .await
                    .expect("host project dir");
                let files = rendered_files(
                    embedded::rendered_embedded_outputs(
                        &project,
                        painter,
                        &host_project_dir,
                        VERSION,
                        "0.1.0",
                    )
                    .await
                    .expect("embedded scaffold renders"),
                );

                assert_embedded_settings(files["settings.gradle.kts"].as_str(), painter);
                // The shared root build declares the library plugin the
                // `waterui` module applies.
                let root = files["build.gradle.kts"].as_str();
                assert!(
                    root.contains("alias(libs.plugins.android.library) apply false"),
                    "{root}"
                );

                assert_embedded_module(
                    files["waterui/build.gradle.kts"].as_str(),
                    painter,
                    VERSION,
                );

                let waterui_kt = files["waterui/src/main/java/WaterUi.kt"].as_str();
                assert!(
                    waterui_kt.contains("NATIVE_LIBRARY: String = \""),
                    "{waterui_kt}"
                );
                // Two mounts under one owner need distinct session keys —
                // both overloads expose `key`.
                assert!(
                    waterui_kt.contains("key: String = NATIVE_LIBRARY"),
                    "{waterui_kt}"
                );
                assert!(waterui_kt.contains("key = key"), "{waterui_kt}");
                match painter {
                    HydrolysisAndroidPainter::Gpu => {
                        assert!(
                            waterui_kt.contains("addView(HydrolysisGpuBand(context, session), 0)"),
                            "the band is child 0 on the gpu painter: {waterui_kt}"
                        );
                    }
                    HydrolysisAndroidPainter::Cpu => {
                        assert!(
                            waterui_kt.contains("addView(HydrolysisCpuBand(context, session), 0)"),
                            "the band is child 0 on the cpu painter: {waterui_kt}"
                        );
                    }
                    HydrolysisAndroidPainter::Hwui => {
                        assert!(
                            !waterui_kt.contains("addView("),
                            "the hwui painter mounts no band: {waterui_kt}"
                        );
                    }
                }
            }
            Ok(())
        })
    }
}
