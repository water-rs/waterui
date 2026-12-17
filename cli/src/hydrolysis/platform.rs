//! Hydrolysis platform build and package utilities.

use std::ffi::OsString;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use eyre::{Context, bail};
use futures_util::FutureExt as _;
use smol::{
    channel::{Sender, bounded},
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use target_lexicon::{OperatingSystem, Triple};
use tracing::info;

#[cfg(target_os = "macos")]
use crate::{
    apple::app_bundle::{AppleAppLayout, SigningFiles, sign_apple_app},
    macos_bundle::{
        MacOsAppMetadata, MacOsAppNames, MacOsUsageDescription, package_binary_as_app,
        package_cef_helper_app,
    },
    project::BrowserRuntimePlan,
};
use crate::{
    assets, browser_runtime,
    build::{
        ArtifactLockScope, BuildOptions, BuiltTarget, RustBuild, RustDynamicLibraries, RustLinkage,
        stage_dxc_runtime,
    },
    device::Artifact,
    hydrolysis::backend::HydrolysisBackend,
    platform::{PackageAudience, PackageOptions, TargetPlatform, WindowsPackageFormat},
    project::Project,
    utils::command,
};

#[cfg(target_os = "macos")]
const HYDROLYSIS_INIT_HINT: &str = "water run --platform macos --backend hydrolysis";
#[cfg(target_os = "linux")]
const HYDROLYSIS_INIT_HINT: &str = "water run --platform linux --backend hydrolysis";
#[cfg(target_os = "windows")]
const HYDROLYSIS_INIT_HINT: &str = "water run --platform windows --backend hydrolysis";
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
const HYDROLYSIS_INIT_HINT: &str = "initialize hydrolysis backend on macOS, Linux, or Windows";

/// Loader search paths the platform's dynamic linker resolves the shared runtime through.
///
/// Both situations a backend binary runs in need an entry. `water preview` and an
/// unpackaged `water run` execute the binary where Cargo left it, with the shared
/// runtime staged beside it — that is `@executable_path` on macOS and `$ORIGIN` on
/// Linux. Packaging then moves the runtime into `Contents/Frameworks`, which only
/// the bundle-relative entry reaches. macOS carried the bundle path alone, so a
/// binary run in place could not load the runtime at all (#140).
const fn hydrolysis_loader_search_paths(platform: TargetPlatform) -> &'static [&'static str] {
    match platform {
        TargetPlatform::MacOS => &["@executable_path", "@executable_path/../Frameworks"],
        TargetPlatform::Linux => &["$ORIGIN"],
        // The flat iOS bundle keeps its frameworks beside the executable.
        TargetPlatform::IOS | TargetPlatform::IOSSimulator => &["@executable_path/Frameworks"],
        _ => &[],
    }
}

/// The CEF subprocess helper binary the generated hydrolysis crate declares.
///
/// `templates::hydrolysis` emits the helper `[[bin]]` under exactly this name
/// — [`cef_helper_binary_name`] of the generated package — so the build and
/// the packaging lookup must both resolve it through here.
fn hydrolysis_cef_helper_name(backend_crate_name: &str) -> String {
    crate::project_model::project_types::cef_helper_binary_name(backend_crate_name)
}

/// The generated manifest declares the CEF helper as a second `[[bin]]`
/// when the application links the CEF engine crate; a `--bin <main>`
/// build never emits it, so it needs its own build before packaging can
/// bundle it. The gate is the manifest's own predicate — a
/// `waterui-chromium` link alone declares no helper bin, and asking
/// Cargo for it would fail with `no bin target`. Packaging resolves the
/// helper through its own `BuiltTarget`, kept here on the application's
/// — the marked `deps/` artifact path it reports is the only spelling
/// that names this variant's helper.
async fn build_cef_helper(
    project: &Project,
    build: &RustBuild,
    options: &BuildOptions,
) -> eyre::Result<BuiltTarget> {
    // Packaging reads the helper's marked `deps/` artifact; nothing
    // execs its shared `<profile>/<name>` uplift, so the artifact lock
    // is released once the marked link exists rather than held while
    // this `BuiltTarget` rides through packaging.
    Box::pin(
        build
            .clone()
            .with_artifact_lock_scope(ArtifactLockScope::UntilMarked)
            .build_binary(
                &hydrolysis_cef_helper_name(project.hydrolysis_backend_crate_name().as_str()),
                options.is_release(),
            ),
    )
    .await
    .wrap_err("Failed to build the hydrolysis CEF helper with cargo")
}

/// Stages and builds the `[[bin]]` of each service the app's graph declares.
///
/// Each service ships as its own `[[bin]]`, staged into the manifest's
/// managed block right before it builds; the block only adds targets, so the
/// graph the app built against is the same one.
async fn build_services(
    project: &Project,
    build: &RustBuild,
    cargo_toml: &Path,
    backend_path: &Path,
    options: &BuildOptions,
) -> eyre::Result<Vec<(String, BuiltTarget)>> {
    let features: Vec<String> = options.app_features(project).collect();
    let services = assets::scan_services(project, cargo_toml, &features).await?;
    let app_binary = project.hydrolysis_backend_crate_name();
    assets::services::stage_services(
        backend_path,
        &services,
        project.crate_name().rust_ident().as_str(),
        app_binary.as_str(),
    )
    .await?;
    let mut services_built = Vec::new();
    for service in services.iter() {
        let name = assets::services::service_binary_name(app_binary.as_str(), service.name());
        let target = Box::pin(
            build
                .clone()
                .with_artifact_lock_scope(ArtifactLockScope::UntilMarked)
                .build_binary(&name, options.is_release()),
        )
        .await
        .wrap_err_with(|| {
            format!(
                "Failed to build the `{}` service with cargo",
                service.name()
            )
        })?;
        services_built.push((service.name().to_owned(), target));
    }
    Ok(services_built)
}

/// Whether `platform`'s package installs the services the app's graph
/// declares.
const fn packages_services(platform: TargetPlatform) -> bool {
    matches!(platform, TargetPlatform::Linux | TargetPlatform::Windows)
}

/// Build hydrolysis binary for the host platform.
///
/// # Errors
/// Returns an error if the platform is unsupported, the backend is missing, or Cargo fails.
pub async fn build_hydrolysis(
    project: &Project,
    platform: TargetPlatform,
    options: BuildOptions,
) -> eyre::Result<BuiltTarget> {
    Box::pin(build_hydrolysis_with_envs_and_features(
        project,
        platform,
        options,
        &[],
        &[],
        false,
    ))
    .await
}

/// Build hydrolysis binary for the host platform with extra Cargo environment variables.
///
/// # Errors
/// Returns an error if the platform is unsupported, the backend is missing, or Cargo fails.
pub async fn build_hydrolysis_with_envs(
    project: &Project,
    platform: TargetPlatform,
    options: BuildOptions,
    extra_envs: &[(String, OsString)],
) -> eyre::Result<BuiltTarget> {
    Box::pin(build_hydrolysis_with_envs_and_features(
        project,
        platform,
        options,
        extra_envs,
        &[],
        false,
    ))
    .await
}

/// The launcher features selecting the Cherenkov render backends a desktop
/// build compiles: `[hydrolysis] render` in `Water.toml`, or the default
/// for `platform` — both backends when the build renders `offscreen`
/// (`water preview`, the MCP session). A default backend the resolved
/// framework does not declare is left out, so a revision that predates it
/// builds as it always did; an explicit selection it does not declare is an
/// error.
fn render_features(
    project: &Project,
    launcher_manifest: &Path,
    platform: TargetPlatform,
    offscreen: bool,
) -> eyre::Result<Vec<&'static str>> {
    let selected = project
        .manifest()
        .hydrolysis()
        .and_then(crate::backend::HydrolysisConfig::render);
    let render = selected
        .unwrap_or_else(|| crate::backend::HydrolysisRender::default_for(platform, offscreen));
    let mut features = Vec::new();
    for feature in render.features() {
        if crate::templates::generated_manifest_declares(launcher_manifest, feature)? {
            features.push(*feature);
        } else if selected.is_some() {
            bail!(
                "`[hydrolysis] render` selects the `{feature}` backend, but the `hydrolysis` this \
                 project resolves declares no `{feature}` feature. Select a backend that framework \
                 revision supports or move to a framework revision that ships it",
            );
        }
    }
    info!(?render, ?features, offscreen, "hydrolysis render backends");
    Ok(features)
}

/// The launcher painter feature for Hydrolysis web builds.
///
/// The browser renders exclusively through the Cherenkov GPU painter
/// (WebGPU / WebGL — `hydrolysis`'s CPU painter is compiled out on `wasm32`),
/// so web builds always select `gpu` whenever the generated launcher manifest
/// declares it, independent of desktop's `[hydrolysis] render` setting. A
/// framework revision that predates the `gpu` feature omits it and builds as it
/// always did.
fn web_painter_feature(launcher_manifest: &Path) -> eyre::Result<Option<&'static str>> {
    if crate::templates::generated_manifest_declares(launcher_manifest, "gpu")? {
        Ok(Some("gpu"))
    } else {
        Ok(None)
    }
}

async fn resolve_hydrolysis_web_features(
    project: &Project,
    cargo_toml: &Path,
    extra_features: &[String],
) -> eyre::Result<Vec<String>> {
    let mut resolved = Vec::new();
    if let Some(painter) = web_painter_feature(cargo_toml)? {
        resolved.push(painter.to_string());
    }
    for feature in extra_features {
        if !resolved.contains(feature) {
            resolved.push(feature.clone());
        }
    }
    let backend_features = assets::backend_features(
        project,
        cargo_toml,
        &TargetPlatform::Web.triple(),
        &resolved,
        super::FEATURE_DESTINATIONS,
    )
    .await?;
    for feature in backend_features {
        if !resolved.contains(&feature) {
            resolved.push(feature);
        }
    }
    Ok(resolved)
}

async fn append_hydrolysis_resolved_features(
    project: &Project,
    cargo_toml: &Path,
    triple: &Triple,
    linkage: RustLinkage,
    mut build: RustBuild,
) -> eyre::Result<RustBuild> {
    let backend_features = assets::backend_features(
        project,
        cargo_toml,
        triple,
        build.features(),
        super::FEATURE_DESTINATIONS,
    )
    .await?;
    build = build.with_features(backend_features);
    if linkage == RustLinkage::SharedRuntime {
        let dylib_features =
            assets::shared_runtime_features(project, cargo_toml, triple, build.features()).await?;
        build = build.with_features(dylib_features);
    }
    Ok(build)
}

/// Build hydrolysis binary for the host platform with extra Cargo environment variables and features.
///
/// `offscreen` says the binary renders without a window (`water preview`,
/// the MCP session), which selects both render backends by default.
///
/// # Errors
/// Returns an error if the platform is unsupported, the backend is missing, or Cargo fails.
pub async fn build_hydrolysis_with_envs_and_features(
    project: &Project,
    platform: TargetPlatform,
    options: BuildOptions,
    extra_envs: &[(String, OsString)],
    extra_features: &[&str],
    offscreen: bool,
) -> eyre::Result<BuiltTarget> {
    Box::pin(async move {
        if !is_hydrolysis_binary_platform(platform) {
        bail!("Hydrolysis backend is only supported on macOS, iOS, Linux, and Windows");
    }

    let backend_path = project.backend_path::<HydrolysisBackend>();
    let cargo_toml = backend_path.join("Cargo.toml");

    if !cargo_toml.exists() {
        bail!(
            "Hydrolysis backend not found at {}. Run `{HYDROLYSIS_INIT_HINT}` to initialize it.",
            backend_path.display(),
        );
    }
    project
        .validate_hydrolysis_capabilities(platform, &platform.triple())
        .await?;
    let render_features = render_features(project, &cargo_toml, platform, offscreen)?;

    // The managed crate is its own workspace root, so its `Cargo.lock` is
    // re-seeded from the application's lockfile before every resolution —
    // the binary built here must resolve the same graph the application's
    // own `cargo build` does (#178). `prepare_build` merges the same
    // lockfile into the managed lock again for channel-resolved projects;
    // this seed is the carrier when `waterui_path` pins a checkout instead —
    // the path is the record there, so the framework resolves from the
    // checkout, whose own `Cargo.lock` is the canonical pin.
    assets::seed_managed_crate_lock(project, &cargo_toml).await?;

    // The target owns the linkage decision: a Windows build links
    // statically, and a project that resolved `waterui-dylib` anyway is
    // rejected before anything compiles.
    let options = options.with_supported_linkage(&platform.triple());
    crate::build::reject_unsupported_dynamic_linking(project, &cargo_toml, &platform.triple())
        .await?;

    // The generated `build.rs` embeds `app-icon.ico` into the executable when
    // targeting Windows, so there it has to exist before the backend
    // compiles; no other target reads it. Assets and fonts stage after the
    // build instead: the mount metadata they need is read from the library
    // artifact this build produces.
    if platform.triple().operating_system == OperatingSystem::Windows {
        crate::templates::write_file_if_changed(
            &backend_path.join("app-icon.ico"),
            &assets::project_windows_ico(project)?,
        )
        .await?;
    }

    let llvm_envs = super::windows_arm64_llvm_envs(project.host()).await?;

    let mut build = RustBuild::for_project(project, &backend_path, platform.triple())
        .with_target_dir(project.water_target_dir(options.linkage()).await?)
        .with_features(
            render_features
                .into_iter()
                .chain(extra_features.iter().copied())
                .chain(super::erased_dispatch(
                    &cargo_toml,
                    options.uses_erased_dispatch(),
                )?)
                .chain(super::development_inspector(
                    &cargo_toml,
                    options.is_release(),
                )?),
        )
        .with_linkage(
            options.linkage(),
            "dev",
            hydrolysis_loader_search_paths(platform),
        )
        .with_envs(llvm_envs)
        .with_features(options.app_features(project))
        .with_envs(options.cargo_envs().iter().cloned())
        .with_envs(extra_envs.iter().cloned());
    build = append_hydrolysis_resolved_features(
        project,
        &cargo_toml,
        &platform.triple(),
        options.linkage(),
        build,
    )
    .await?;
    if let Some(stow_path) = options.stow_path() {
        build = build.with_stow(stow_path.to_path_buf());
    }
    if let Some(progress) = options.progress() {
        build = build.with_progress(progress.clone());
    }
    let mut built_target = Box::pin(build.build_binary(
        project.hydrolysis_backend_crate_name().as_str(),
        options.is_release(),
    ))
    .await
    .wrap_err("Failed to build hydrolysis backend with cargo")?;

    if project.declares_cef_helper(&platform.triple()).await? {
        built_target.cef_helper =
            Some(Box::new(build_cef_helper(project, &build, &options).await?));
    }

    if packages_services(platform) {
        built_target.services =
            build_services(project, &build, &cargo_toml, &backend_path, &options).await?;
    }

    // An iOS bundle stages its assets through the Apple asset catalog while
    // it is packaged, from the same app library artifact. Offscreen callers
    // (`water preview`, `water mcp`) stage assets together with their theme's
    // fonts via `stage_hydrolysis_resources` immediately after this build, so
    // skip the duplicate pass here.
    if !is_ios(platform) && !offscreen {
        copy_assets_and_fonts(
            project,
            platform,
            &backend_path,
            &built_target.app_symbols().await?,
            options.uses_dev_server(),
            &built_target.features,
        )
        .await?;
    }

    Ok(built_target)
    })
    .await
}

/// Stage the shared `WaterUI` runtime and Rust standard library next to a raw
/// Hydrolysis development binary.
///
/// Packaged applications stage these libraries in their platform runtime
/// directory. Preview and test binaries execute the `<profile>/<name>`
/// uplift, whose `@executable_path`/`$ORIGIN` entry resolves this adjacent
/// copy — the staging directory is the profile directory itself, never the
/// `deps/` the marked artifact's path names: `deps/` holds Cargo's own
/// unit outputs and pruning staged names there would delete sibling
/// variants' artifacts and re-dirty them on the next build.
///
/// # Errors
/// Returns an error if the required shared libraries cannot be resolved and staged.
pub(crate) async fn stage_hydrolysis_shared_runtime(
    project: &Project,
    built: &BuiltTarget,
    platform: TargetPlatform,
) -> eyre::Result<()> {
    if !is_hydrolysis_native_platform(platform) {
        bail!("Hydrolysis shared runtime can only be staged for macOS, Linux, and Windows");
    }
    // A platform without shared-runtime linkage — Windows — resolves no
    // libraries; `None` prunes whatever an earlier linkage left beside the
    // binary.
    let libraries = if RustLinkage::supports_shared_runtime(&platform.triple()) {
        Some(RustDynamicLibraries::resolve(built, &platform.triple(), project).await?)
    } else {
        None
    };
    // The staged runtime lands beside the `<profile>/<name>` uplift the
    // launch path executes — the profile directory itself, never `deps/`:
    // `built.artifact` lives there and pruning staged names would delete
    // Cargo's own unit outputs.
    synchronize_shared_runtime(
        project.host(),
        &built.profile_dir,
        libraries.as_ref(),
        &platform.triple(),
    )
    .await
}

/// The packaged CEF helper's source: the helper build's own `BuiltTarget`
/// artifact — the marked `deps/<helper>-<marker>` file this build produced —
/// never a name reconstructed under the application binary's `deps/` parent.
#[cfg(target_os = "macos")]
fn cef_helper_binary(helper: Option<&BuiltTarget>) -> eyre::Result<&Path> {
    helper
        .map(|helper| helper.artifact.as_path())
        .ok_or_else(|| {
            eyre::eyre!(
                "the project declares a CEF helper but the build produced none; package the result of `build_hydrolysis`, which keeps the helper's own `BuiltTarget`"
            )
        })
}

/// Clean Cargo build artifacts for hydrolysis.
///
/// # Errors
/// Returns an error if `cargo clean` fails or generated web output cannot be removed.
pub async fn clean_hydrolysis(project: &Project) -> eyre::Result<()> {
    let backend_path = project.backend_path::<HydrolysisBackend>();
    let cargo_toml = backend_path.join("Cargo.toml");

    if !cargo_toml.exists() {
        return Ok(());
    }

    // The target directories are shared with every other generated backend, so only
    // this backend's own package is cleaned — its dependency artifacts stay for
    // the other backends that resolve them identically. Hydrolysis builds for
    // the host triple only, so it cleans the linkages that triple supports.
    for linkage in RustLinkage::supported_on(&Triple::host()) {
        let shared_target_dir = project.water_target_dir(*linkage).await?;
        if !shared_target_dir.exists() {
            continue;
        }
        let clean_args: Vec<OsString> = vec![
            "clean".into(),
            "--manifest-path".into(),
            cargo_toml.as_os_str().to_owned(),
            "--target-dir".into(),
            shared_target_dir.as_os_str().to_owned(),
            "--package".into(),
            project.hydrolysis_backend_crate_name().as_str().into(),
        ];
        project.host().run("cargo", clean_args).await?;
    }
    let dist_web = backend_path.join("dist/web");
    if dist_web.exists() {
        fs::remove_dir_all(&dist_web).await?;
    }
    let dist_web_dev = backend_path.join("dist/web-dev");
    if dist_web_dev.exists() {
        fs::remove_dir_all(&dist_web_dev).await?;
    }
    Ok(())
}

/// Package a hydrolysis app.
///
/// Linux/Windows return a binary artifact path.
/// macOS and iOS return a `.app` bundle path.
///
/// # Errors
/// Returns an error if packaging prerequisites are missing, assets cannot be staged, or output artifacts cannot be produced.
#[expect(
    clippy::too_many_lines,
    reason = "packaging is one linear sequence of staging steps per platform; the macOS bundle already has its own function"
)]
pub async fn package_hydrolysis(
    project: &Project,
    platform: TargetPlatform,
    options: PackageOptions,
    built: Option<&BuiltTarget>,
) -> eyre::Result<Artifact> {
    if platform == TargetPlatform::Web {
        let site_root =
            package_hydrolysis_web_site(project, options.is_debug(), false, &[]).await?;
        return Ok(Artifact::new(project.bundle_identifier(), site_root));
    }

    let built = built.ok_or_else(|| {
        eyre::eyre!(
            "Hydrolysis packaging for {platform:?} needs the build result of the native backend binary"
        )
    })?;

    if !is_hydrolysis_binary_platform(platform) {
        bail!(
            "Hydrolysis backend is only supported on macOS, iOS, Linux, and Windows for binary packaging"
        );
    }

    if is_ios(platform) {
        return super::ios::package_hydrolysis_ios(project, platform, &options, built).await;
    }

    let profile = if options.is_debug() {
        "debug"
    } else {
        "release"
    };
    let backend_path = project.backend_path::<HydrolysisBackend>();
    copy_assets_and_fonts(
        project,
        platform,
        &backend_path,
        &built.app_symbols().await?,
        options.uses_dev_server(),
        &built.features,
    )
    .await?;

    let final_binary_path = &built.artifact;
    let profile_directory = built.profile_dir.as_path();
    let runtime_plan = project
        .browser_runtime_plan(
            platform,
            crate::platform::TargetBackend::Hydrolysis,
            &platform.triple(),
        )
        .await?;
    let shared_libraries = if options.uses_shared_rust_runtime(&platform.triple()) {
        Some(RustDynamicLibraries::resolve(built, &platform.triple(), project).await?)
    } else {
        None
    };

    #[cfg(target_os = "macos")]
    {
        if platform == TargetPlatform::MacOS {
            return package_hydrolysis_macos(HydrolysisMacosPackage {
                project,
                platform,
                backend_path: &backend_path,
                binary_path: final_binary_path,
                profile_directory,
                built_features: &built.features,
                cef_helper: built.cef_helper.as_deref(),
                runtime_plan,
                shared_libraries: shared_libraries.as_ref(),
                options: &options,
            })
            .await;
        }
    }

    // The shipped binary and everything `$ORIGIN` resolves beside it stage
    // into the project's own managed backend directory — the shared Cargo
    // profile directory would collide two same-named projects on
    // `<profile>/<product>`.
    let runtime_dir = crate::platforming::packaging::dist_dir(
        &backend_path,
        crate::browser_runtime::platform_name(platform)?,
        Some(profile),
    );
    fs::create_dir_all(&runtime_dir).await?;
    synchronize_shared_runtime(
        project.host(),
        &runtime_dir,
        shared_libraries.as_ref(),
        &platform.triple(),
    )
    .await?;
    browser_runtime::stage(
        project.host(),
        runtime_plan,
        platform,
        profile_directory,
        &runtime_dir,
    )
    .await?;

    // Ship the binary under the product name; the tagged Cargo artifact name
    // is internal to the shared target directory.
    let binary_name = project.hydrolysis_binary_name();
    let shipped_name = if platform == TargetPlatform::Windows {
        format!("{binary_name}.exe")
    } else {
        binary_name.to_string()
    };
    let packaged_binary = crate::platforming::packaging::stage_binary_as(
        final_binary_path,
        &runtime_dir,
        &shipped_name,
    )
    .await?;

    // The runner enumerates `resources/` relative to the launched
    // executable — `exe_dir/resources` — never the managed manifest's own
    // `resources/` the build staged into, so the staged tree ships beside
    // the binary inside the dist directory (water-rs/hydrolysis#182).
    crate::platforming::packaging::stage_backend_resources(&backend_path, &runtime_dir).await?;

    if platform == TargetPlatform::Windows
        && let Some(package) =
            package_windows(project, built, &options, &runtime_dir, binary_name.as_str()).await?
    {
        return Ok(Artifact::new(project.bundle_identifier(), package));
    }

    if platform == TargetPlatform::Linux {
        crate::platforming::linux_share::write_linux_share_material(
            project,
            project.manifest().package().name(),
            binary_name.as_str(),
            &runtime_dir.join("share"),
        )
        .await?;
        #[cfg(unix)]
        if let Some(package) =
            package_linux(project, built, &options, &runtime_dir, binary_name.as_str()).await?
        {
            return Ok(Artifact::new(project.bundle_identifier(), package));
        }
    }

    Ok(Artifact::new(project.bundle_identifier(), packaged_binary))
}

/// Writes the staged Windows runtime directory as an MSIX package.
///
/// `None` means the directory format selected for `water run`; a packaging
/// pass selects MSIX through `PackageOptions::packaging`.
async fn package_windows(
    project: &Project,
    built: &BuiltTarget,
    options: &PackageOptions,
    runtime_dir: &Path,
    binary: &str,
) -> eyre::Result<Option<PathBuf>> {
    use crate::platforming::msix_package::{
        MsixPackage, MsixPayloadFile, MsixService, msix_architecture, msix_version,
    };

    if options.windows_format() == WindowsPackageFormat::Msix
        && options.audience() == PackageAudience::Distribution
    {
        bail!(
            "Windows distribution MSIX signing is not implemented; build a development MSIX and sign it before distribution"
        );
    }

    let services = scan_and_stage_services(project, built, runtime_dir, binary, ".exe").await?;
    if options.windows_format() == WindowsPackageFormat::Dir {
        return Ok(None);
    }
    let bundle_id = project.bundle_identifier().to_string();
    let display_name = project.manifest().package().name().to_owned();
    let metadata = project.distribution_metadata().await?;
    let publisher_display_name = metadata
        .authors
        .iter()
        .find(|author| !author.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| display_name.clone());
    let description = metadata
        .description
        .filter(|description| !description.trim().is_empty())
        .unwrap_or_else(|| display_name.clone());

    let icon = assets::project_icon(project)?;
    let small_logo = assets::icon::encode_png(&icon.render(44)?)?;
    let medium_logo = assets::icon::encode_png(&icon.render(150)?)?;
    let package = MsixPackage {
        identity_name: bundle_id.clone(),
        version: msix_version(&project.crate_version().await?)?,
        architecture: msix_architecture(&TargetPlatform::Windows.triple())?.to_owned(),
        display_name: display_name.clone(),
        publisher_display_name,
        description,
        executable: format!("{binary}.exe"),
        services: services
            .iter()
            .map(|service| MsixService {
                name: assets::services::windows_service_name(&bundle_id, service),
                executable: format!(
                    "{}.exe",
                    assets::services::service_binary_name(binary, service.name())
                ),
                startup_type: service.windows_startup_type(),
                start_account: service.windows_start_account(),
                arguments: service.windows_arguments().map(ToOwned::to_owned),
            })
            .collect(),
        payload: Vec::new(),
    };
    let runtime_dir = runtime_dir.to_path_buf();
    let dist = runtime_dir
        .parent()
        .ok_or_else(|| eyre::eyre!("the staged Windows app directory has no parent"))?
        .to_path_buf();
    smol::unblock(move || {
        let mut payload = vec![
            MsixPayloadFile {
                path: "Assets/Square44x44Logo.png".to_owned(),
                bytes: small_logo,
            },
            MsixPayloadFile {
                path: "Assets/Square150x150Logo.png".to_owned(),
                bytes: medium_logo,
            },
        ];
        payload.extend(collect_msix_payload(&runtime_dir)?);
        MsixPackage { payload, ..package }.write(&dist).map(Some)
    })
    .await
}

/// Reads a staged Windows runtime directory into MSIX payload entries with
/// OPC forward-slash package paths.
fn collect_msix_payload(
    runtime_dir: &Path,
) -> eyre::Result<Vec<crate::platforming::msix_package::MsixPayloadFile>> {
    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(runtime_dir) {
        let entry = entry.wrap_err_with(|| {
            format!(
                "Failed to enumerate staged Windows app directory {}",
                runtime_dir.display()
            )
        })?;
        if entry.file_type().is_dir() {
            continue;
        }
        eyre::ensure!(
            entry.file_type().is_file(),
            "MSIX payload entry {} is not a regular file; symlinks cannot be represented in a ZIP/OPC package",
            entry.path().display()
        );
        let relative = entry.path().strip_prefix(runtime_dir).wrap_err_with(|| {
            format!(
                "Staged Windows payload entry {} escaped {}",
                entry.path().display(),
                runtime_dir.display()
            )
        })?;
        let mut parts = Vec::new();
        for component in relative.components() {
            let std::path::Component::Normal(part) = component else {
                bail!(
                    "Staged Windows payload entry {} has a path MSIX cannot represent",
                    entry.path().display()
                );
            };
            parts.push(part.to_str().ok_or_else(|| {
                eyre::eyre!(
                    "Staged Windows payload entry {} is not valid Unicode",
                    entry.path().display()
                )
            })?);
        }
        files.push(crate::platforming::msix_package::MsixPayloadFile {
            path: parts.join("/"),
            bytes: std::fs::read(entry.path()).wrap_err_with(|| {
                format!(
                    "Failed to read staged Windows payload entry {}",
                    entry.path().display()
                )
            })?,
        });
    }
    files.sort_by_key(|file| file.path.to_lowercase());
    Ok(files)
}

/// Scans the service graph and stages each declared service's executable
/// beside the app in `runtime_dir`, returning the resolved declarations.
async fn scan_and_stage_services(
    project: &Project,
    built: &BuiltTarget,
    runtime_dir: &Path,
    binary: &str,
    executable_suffix: &str,
) -> eyre::Result<assets::services::Services> {
    let backend_path = project.backend_path::<HydrolysisBackend>();
    let cargo_toml = backend_path.join("Cargo.toml");
    let features: Vec<String> = built.features.clone();
    let services = assets::scan_services(project, &cargo_toml, &features).await?;
    for service in services.iter() {
        let (_, service_built) = built
            .services
            .iter()
            .find(|(name, _)| name == service.name())
            .ok_or_else(|| {
                eyre::eyre!(
                    "the `{}` service was declared but not built",
                    service.name()
                )
            })?;
        let executable = format!(
            "{}{executable_suffix}",
            assets::services::service_binary_name(binary, service.name())
        );
        crate::platforming::packaging::stage_binary_as(
            &service_built.artifact,
            runtime_dir,
            &executable,
        )
        .await?;
    }
    Ok(services)
}

/// Stages each declared service's executable beside the app in
/// `runtime_dir` and, for a deb or rpm format, writes the package into the
/// dist directory. `None` for the directory format.
#[cfg(unix)]
async fn package_linux(
    project: &Project,
    built: &BuiltTarget,
    options: &PackageOptions,
    runtime_dir: &Path,
    binary: &str,
) -> eyre::Result<Option<std::path::PathBuf>> {
    use crate::platforming::linux_package::{
        LinuxPackage, LinuxPackageFormat, collect_entries, package_version,
    };
    let services = scan_and_stage_services(project, built, runtime_dir, binary, "").await?;
    let bundle_id = project.bundle_identifier().to_string();
    let bundle_id = bundle_id.as_str();
    let mut units = Vec::new();
    let mut policies = Vec::new();
    for service in services.iter() {
        let executable = assets::services::service_binary_name(binary, service.name());
        units.push((
            assets::services::systemd_unit_name(bundle_id, service),
            assets::services::systemd_unit(
                bundle_id,
                service,
                &format!("/opt/{bundle_id}/{executable}"),
            )?,
        ));
        if let Some(policy) = assets::services::polkit_policy(bundle_id, service)? {
            policies.push(policy);
        }
    }
    let format = options.linux_format();
    if format == LinuxPackageFormat::Dir {
        return Ok(None);
    }
    let metadata = project.distribution_metadata().await?;
    let required = |field: Option<String>, key: &str| {
        field.ok_or_else(|| {
            eyre::eyre!("a Linux package carries the app crate's `[package] {key}`, which its Cargo.toml does not set")
        })
    };
    let package = LinuxPackage {
        name: bundle_id.to_owned(),
        version: package_version(&project.crate_version().await?),
        // Hydrolysis builds Linux for the host triple only.
        architecture: Triple::host().architecture,
        maintainer: required(metadata.authors.first().cloned(), "authors")?,
        license: required(metadata.license, "license")?,
        summary: required(metadata.description, "description")?,
        units: units.iter().map(|(unit, _)| unit.clone()).collect(),
        entries: Vec::new(),
    };
    let runtime_dir = runtime_dir.to_path_buf();
    let dist = runtime_dir
        .parent()
        .ok_or_else(|| eyre::eyre!("the staged app directory has no parent"))?
        .to_path_buf();
    let binary = binary.to_owned();
    let bundle_id = bundle_id.to_owned();
    smol::unblock(move || {
        let package = LinuxPackage {
            entries: collect_entries(&runtime_dir, &bundle_id, &binary, units, policies)?,
            ..package
        };
        package.write(format, &dist).map(Some)
    })
    .await
}

/// The inputs `package_hydrolysis_macos` assembles the `.app` from.
#[cfg(target_os = "macos")]
struct HydrolysisMacosPackage<'a> {
    /// The project being packaged.
    project: &'a Project,
    /// The platform being packaged — always `TargetPlatform::MacOS`.
    platform: TargetPlatform,
    /// The managed backend directory the bundle's resources come from.
    backend_path: &'a Path,
    /// The built application binary.
    binary_path: &'a Path,
    /// The Cargo profile directory staged resources resolve against.
    profile_directory: &'a Path,
    /// The features Cargo built the launcher with, used to resolve crate-declared
    /// Apple entitlements and `Info.plist` entries.
    built_features: &'a [String],
    /// The CEF helper binary's own build result — `Some` when the project
    /// declared a helper `[[bin]]`; its `artifact` is the packaged helper's
    /// source, never a name reconstructed under the profile directory.
    cef_helper: Option<&'a BuiltTarget>,
    /// The browser runtime the bundle embeds.
    runtime_plan: BrowserRuntimePlan,
    /// The shared Rust runtime dylibs, when the package embeds them.
    shared_libraries: Option<&'a RustDynamicLibraries>,
    /// The packaging options — the audience decides how the bundle is signed.
    options: &'a PackageOptions,
}

#[cfg(target_os = "macos")]
async fn merge_apple_declarations_into_info_plist(
    info_plist_path: &Path,
    declarations: &assets::AppleDeclarations,
) -> eyre::Result<()> {
    let mut info_plist = plist::Value::from_file(info_plist_path)
        .wrap_err_with(|| format!("failed to parse {}", info_plist_path.display()))?
        .into_dictionary()
        .ok_or_else(|| {
            eyre::eyre!(
                "generated Info.plist at {} is not a dictionary",
                info_plist_path.display()
            )
        })?;
    declarations.merge_into_info_plist(&mut info_plist)?;
    let mut encoded_plist = Vec::new();
    plist::to_writer_xml(&mut encoded_plist, &plist::Value::Dictionary(info_plist))
        .wrap_err("failed to serialize merged macOS Info.plist")?;
    fs::write(info_plist_path, encoded_plist).await?;
    Ok(())
}

#[cfg(target_os = "macos")]
async fn package_hydrolysis_macos(
    HydrolysisMacosPackage {
        project,
        platform,
        backend_path,
        binary_path,
        profile_directory,
        built_features,
        cef_helper,
        runtime_plan,
        shared_libraries,
        options,
    }: HydrolysisMacosPackage<'_>,
) -> eyre::Result<Artifact> {
    // The identifier lands in the bundle's `Info.plist` and drives signing —
    // reject an Apple-invalid one before any staging or SDK work.
    let bundle_id = project
        .bundle_identifier()
        .apple_bundle_identifier()
        .map_err(|error| eyre::eyre!("{error}"))?;
    let build_manifest = backend_path.join("Cargo.toml");
    let mut declarations =
        assets::scan_apple_declarations(project, &build_manifest, built_features).await?;
    declarations.supply_app_values(project.manifest().app_values())?;
    let (_, deployment_target) =
        crate::apple::platform::apple_deployment_target(project, platform).await?;
    let app_name = project
        .manifest()
        .package()
        .name()
        .chars()
        .filter(|character| character.is_alphanumeric() || *character == ' ')
        .collect::<String>();
    let app_name = if app_name.is_empty() {
        "WaterUIHydrolysis".to_string()
    } else {
        app_name
    };
    let dist_dir = crate::platforming::packaging::dist_dir(backend_path, "macos", None);
    fs::create_dir_all(&dist_dir).await?;
    let usage_descriptions = project
        .manifest()
        .permissions()
        .iter()
        .filter(|(_, entry)| entry.is_enabled())
        .flat_map(|(key, entry)| {
            key.macos_usage_description_keys().iter().map(|&plist_key| {
                MacOsUsageDescription::new(plist_key, entry.description().to_string())
            })
        })
        .collect::<Vec<_>>();
    let icns = assets::project_macos_icns(project)?;
    let ats = project.manifest().network().apple_ats_dictionary();
    let app_path = package_binary_as_app(
        binary_path,
        MacOsAppMetadata {
            bundle_id: &bundle_id,
            names: MacOsAppNames::new(&app_name, project.hydrolysis_binary_name().as_str()),
            usage_descriptions: &usage_descriptions,
            ats: ats.as_ref(),
        },
        Some(&backend_path.join("resources")),
        &icns,
        &dist_dir,
    )
    .await?;
    merge_apple_declarations_into_info_plist(&app_path.join("Contents/Info.plist"), &declarations)
        .await?;
    synchronize_shared_runtime(
        project.host(),
        &app_path.join("Contents/Frameworks"),
        shared_libraries,
        &platform.triple(),
    )
    .await?;
    browser_runtime::stage_macos_app(
        project.host(),
        runtime_plan,
        profile_directory,
        &app_path.join("Contents"),
    )
    .await?;
    if project.declares_cef_helper(&platform.triple()).await? {
        let helper_binary = cef_helper_binary(cef_helper)?;
        // The helper apps are named after the shipped executable, so they
        // derive from the packaged copy — not the tagged Cargo artifact.
        let main_binary = app_path
            .join("Contents/MacOS")
            .join(project.hydrolysis_binary_name().as_str());
        let _helper_apps =
            package_cef_helper_app(&app_path, &main_binary, helper_binary, &bundle_id).await?;
    }
    let layout = AppleAppLayout::for_app(&app_path, "macosx");
    sign_apple_app(
        &layout,
        platform,
        options,
        &SigningFiles {
            project_entitlements: None,
            scratch_root: backend_path,
            name: &app_name,
        },
        project,
        &deployment_target,
        &declarations,
    )
    .await?;
    Ok(Artifact::new(project.bundle_identifier(), app_path))
}

pub(super) async fn synchronize_shared_runtime(
    host: &crate::toolchain::Host,
    destination: &Path,
    libraries: Option<&RustDynamicLibraries>,
    triple: &Triple,
) -> eyre::Result<()> {
    if let Some(libraries) = libraries {
        libraries.stage(destination).await?;
    } else {
        RustDynamicLibraries::remove_staged(destination, triple).await?;
    }
    // A hydrolysis binary renders through wgpu, whose DirectX 12 backend
    // `LoadLibrary`s `dxcompiler.dll` and `dxil.dll` by name at run time.
    // That holds under either linkage, so the pair sits beside the
    // executable on every Windows staging — the shared runtime is not what
    // brings it.
    if triple.operating_system == OperatingSystem::Windows {
        stage_dxc_runtime(host, destination).await?;
    }
    Ok(())
}

/// Check if a platform is supported by the hydrolysis backend.
#[must_use]
pub const fn is_hydrolysis_platform(platform: TargetPlatform) -> bool {
    matches!(
        platform,
        TargetPlatform::Linux
            | TargetPlatform::MacOS
            | TargetPlatform::IOS
            | TargetPlatform::IOSSimulator
            | TargetPlatform::Windows
            | TargetPlatform::Web
    )
}

const fn is_hydrolysis_native_platform(platform: TargetPlatform) -> bool {
    matches!(
        platform,
        TargetPlatform::Linux | TargetPlatform::MacOS | TargetPlatform::Windows
    )
}

/// Whether the launcher binary builds for `platform`: the desktops and iOS.
const fn is_hydrolysis_binary_platform(platform: TargetPlatform) -> bool {
    is_hydrolysis_native_platform(platform) || is_ios(platform)
}

/// Whether `platform` is an iOS device or simulator, whose packaged form is a
/// flat `.app` assembled by the Apple bundle path.
const fn is_ios(platform: TargetPlatform) -> bool {
    matches!(platform, TargetPlatform::IOS | TargetPlatform::IOSSimulator)
}

/// Stage the project's assets and fonts under the backend's `resources`
/// directory. Runs after the backend build: `symbols` is the app library
/// artifact it produced, whose `waterui_meta_bundle_*` statics declare the
/// asset mounts.
async fn copy_assets_and_fonts(
    project: &Project,
    platform: TargetPlatform,
    backend_path: &Path,
    symbols: &crate::artifact_symbols::ArtifactSymbols,
    dev_server: bool,
    features: &[String],
) -> eyre::Result<()> {
    let resources_dir = backend_path.join("resources");
    fs::create_dir_all(&resources_dir).await?;
    let manifest =
        assets::stage_project_assets_for_gtk(project, &resources_dir, symbols, dev_server).await?;

    let font_declarations = assets::scan_fonts_with_features(
        project,
        &backend_path.join("Cargo.toml"),
        &[platform.font_platform()],
        features,
    )
    .await?;
    let mut resolved_fonts = assets::resolve_fonts(project.host(), font_declarations).await?;
    resolved_fonts.extend(assets::scan_project_font_assets(&manifest)?);
    if !resolved_fonts.is_empty() {
        let fonts_dest = resources_dir.join("fonts");
        assets::copy_fonts(&resolved_fonts, &fonts_dest).await?;
        info!(
            "Copied {} fonts to hydrolysis resources",
            resolved_fonts.len()
        );
    }
    Ok(())
}

/// Build the Hydrolysis web site in debug mode for `water run --platform web`.
///
/// # Errors
/// Returns an error if the web site cannot be packaged.
pub async fn prepare_hydrolysis_web_dev_site(
    project: &Project,
    features: &[String],
) -> eyre::Result<PathBuf> {
    package_hydrolysis_web_site(project, true, true, features).await
}

/// A lightweight static-file server for packaged Hydrolysis web output.
#[derive(Debug)]
pub struct HydrolysisWebDevServer {
    address: SocketAddr,
    shutdown_tx: Option<Sender<()>>,
    _task: smol::Task<()>,
}

impl HydrolysisWebDevServer {
    /// Start serving the provided Hydrolysis web site root on a random localhost port.
    ///
    /// # Errors
    /// Returns an error if the local TCP listener cannot be bound.
    pub async fn start(site_root: PathBuf) -> eyre::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .wrap_err("Failed to bind Hydrolysis web dev server")?;
        let address = listener
            .local_addr()
            .wrap_err("Failed to resolve Hydrolysis web dev server address")?;
        let (shutdown_tx, shutdown_rx) = bounded::<()>(1);

        let task = smol::spawn(async move {
            let shutdown = shutdown_rx.recv().fuse();
            futures_util::pin_mut!(shutdown);

            loop {
                let accept = listener.accept().fuse();
                futures_util::pin_mut!(accept);

                match futures_util::future::select(accept, shutdown.as_mut()).await {
                    futures_util::future::Either::Left((Ok((mut stream, _peer)), _)) => {
                        let site_root = site_root.clone();
                        smol::spawn(async move {
                            if let Err(error) = serve_http_request(&mut stream, &site_root).await {
                                tracing::warn!(
                                    target: "waterui::hydrolysis::web",
                                    error = %error,
                                    "Hydrolysis web dev server request failed"
                                );
                            }
                        })
                        .detach();
                    }
                    futures_util::future::Either::Left((Err(error), _)) => {
                        tracing::warn!(
                            target: "waterui::hydrolysis::web",
                            error = %error,
                            "Hydrolysis web dev server accept failed"
                        );
                        break;
                    }
                    futures_util::future::Either::Right((_shutdown, _)) => break,
                }
            }
        });

        Ok(Self {
            address,
            shutdown_tx: Some(shutdown_tx),
            _task: task,
        })
    }

    /// Get the bound localhost address for this server instance.
    #[must_use]
    pub const fn address(&self) -> SocketAddr {
        self.address
    }
}

impl Drop for HydrolysisWebDevServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.try_send(());
        }
    }
}

/// Build a web site with the same explicit Cargo features used by native builds.
///
/// # Errors
/// Returns an error if building or staging the web site fails.
pub async fn package_hydrolysis_web_site(
    project: &Project,
    debug: bool,
    dev_site: bool,
    features: &[String],
) -> eyre::Result<PathBuf> {
    let backend_path = project.backend_path::<HydrolysisBackend>();
    let cargo_toml = backend_path.join("Cargo.toml");
    let lib_rs = backend_path.join("src/lib.rs");
    if !cargo_toml.exists() {
        bail!(
            "The generated Hydrolysis backend is missing at {}; `water build`, `water run` \
             and `water package` generate it.",
            backend_path.display(),
        );
    }
    if !lib_rs.exists() {
        bail!(
            "Hydrolysis backend at {} is missing src/lib.rs for web packaging. Re-scaffold the backend and try again.",
            backend_path.display(),
        );
    }
    project
        .validate_hydrolysis_capabilities(TargetPlatform::Web, &TargetPlatform::Web.triple())
        .await?;

    // wasm-pack resolves the managed crate the moment its `cargo metadata`
    // and `cargo build` run, so the `Cargo.lock` seed has to land first, the
    // same way `build_hydrolysis` seeds before its build — an unseeded
    // resolution pins whatever the registry holds newest, and the font
    // scan's later seed then rewrites the lock under the graph the build
    // already compiled (#2493).
    assets::seed_managed_crate_lock(project, &cargo_toml).await?;
    let resolved_features = resolve_hydrolysis_web_features(project, &cargo_toml, features).await?;

    let site_root = backend_path.join(if dev_site { "dist/web-dev" } else { "dist/web" });
    if site_root.exists() {
        fs::remove_dir_all(&site_root).await?;
    }
    fs::create_dir_all(&site_root).await?;

    // The shell is written after the bundle so the page knows the wasm size.
    build_hydrolysis_web_bundle(
        project,
        &backend_path,
        &site_root,
        debug,
        &resolved_features,
    )
    .await?;
    super::web_launch::write_web_shell(project, &site_root).await?;
    copy_web_assets_and_fonts(project, &backend_path, &site_root, &resolved_features).await?;

    Ok(site_root)
}

async fn build_hydrolysis_web_bundle(
    project: &Project,
    backend_path: &Path,
    site_root: &Path,
    debug: bool,
    features: &[String],
) -> eyre::Result<()> {
    let host = project.host();
    let wasm_pack = host
        .which("wasm-pack")
        .await
        .wrap_err("wasm-pack is required to build Hydrolysis web bundles")?;
    let pkg_dir = site_root.join("pkg");
    fs::create_dir_all(&pkg_dir).await?;

    // wasm-pack's `cargo build` compiles into the shared static target the
    // native builds use — the managed backend's own `target/` is not a
    // `CACHE_PATHS` entry, so artifacts cached there die with the next
    // backend regeneration (#2493). The directory rides the trailing `--`
    // options wasm-pack forwards to cargo; the emitted `.wasm` is located
    // through cargo's own `--message-format` artifact records, so the
    // lookup follows the same target dir. The lease keeps the tree out of
    // the build-cache collector's reach for the compile, the same guard
    // `RustBuild` holds for the native builds.
    let target_dir = project.water_target_dir(RustLinkage::Static).await?;
    let shared_root = crate::water_dir::shared_target_dir_path(host).await?;
    let _target_lease = if target_dir.starts_with(&shared_root) {
        Some(crate::water_dir::lease_shared_target_dir(&shared_root).await?)
    } else {
        None
    };

    let mut wasm_pack_cmd = host.command(wasm_pack)?;
    let wasm_pack_cmd = command(&mut wasm_pack_cmd, host.std_output());
    wasm_pack_cmd
        .current_dir(backend_path)
        .arg("build")
        .arg("--target")
        .arg("web")
        .arg("--out-dir")
        .arg(&pkg_dir)
        .arg("--out-name")
        .arg("app");
    if debug {
        wasm_pack_cmd.arg("--dev");
    } else {
        wasm_pack_cmd.arg("--release");
    }
    wasm_pack_cmd.arg("--").arg("--target-dir").arg(&target_dir);

    if !features.is_empty() {
        wasm_pack_cmd.arg("--features").arg(features.join(","));
    }

    let output = wasm_pack_cmd.output().await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let details = if stderr.trim().is_empty() {
            stdout.to_string()
        } else {
            stderr.to_string()
        };
        bail!(
            "Failed to build Hydrolysis web bundle with wasm-pack (status {}):\n{}",
            output.status,
            details
        );
    }

    Ok(())
}

async fn copy_web_assets_and_fonts(
    project: &Project,
    backend_path: &Path,
    site_root: &Path,
    features: &[String],
) -> eyre::Result<()> {
    assets::stage_project_assets_for_web(project, site_root).await?;
    assets::stage_hydrolysis_web_fonts(project, backend_path, site_root, features).await?;
    Ok(())
}

async fn serve_http_request(
    stream: &mut smol::net::TcpStream,
    site_root: &Path,
) -> eyre::Result<()> {
    let mut buffer = vec![0u8; 8192];
    let bytes_read = stream
        .read(&mut buffer)
        .await
        .wrap_err("Failed to read HTTP request")?;
    if bytes_read == 0 {
        return Ok(());
    }

    let request = std::str::from_utf8(&buffer[..bytes_read])
        .wrap_err("Hydrolysis web dev server received non-UTF-8 request head")?;
    let request_line = request
        .lines()
        .next()
        .ok_or_else(|| eyre::eyre!("Hydrolysis web dev server received an empty request"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or("/");
    if method != "GET" && method != "HEAD" {
        write_response(
            stream,
            405,
            "text/plain; charset=utf-8",
            b"Method Not Allowed",
        )
        .await?;
        return Ok(());
    }

    let Ok(file_path) = resolve_site_path(site_root, path) else {
        write_response(stream, 404, "text/plain; charset=utf-8", b"Not Found").await?;
        return Ok(());
    };
    let body = match fs::read(&file_path).await {
        Ok(body) => body,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            write_response(stream, 404, "text/plain; charset=utf-8", b"Not Found").await?;
            return Ok(());
        }
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("Failed to read {}", file_path.display()));
        }
    };
    let mime = mime_type_for_path(&file_path);
    if method == "HEAD" {
        write_headers(stream, 200, mime, body.len()).await?;
        return Ok(());
    }
    write_response(stream, 200, mime, &body).await
}

fn resolve_site_path(site_root: &Path, request_path: &str) -> eyre::Result<PathBuf> {
    let request_path = request_path.split('?').next().unwrap_or("/");
    let trimmed = request_path.trim_start_matches('/');
    let relative = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    };

    let mut resolved = site_root.to_path_buf();
    for segment in relative.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." || segment.contains('\\') {
            bail!("Hydrolysis web dev server rejected invalid path {request_path}");
        }
        resolved.push(segment);
    }

    if resolved.is_dir() {
        resolved.push("index.html");
    }
    if !resolved.exists() {
        bail!("Hydrolysis web dev server could not resolve {request_path}");
    }
    Ok(resolved)
}

async fn write_headers(
    stream: &mut smol::net::TcpStream,
    status_code: u16,
    content_type: &str,
    content_length: usize,
) -> eyre::Result<()> {
    let status_text = match status_code {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    };
    let headers = format!(
        "HTTP/1.1 {status_code} {status_text}\r\nContent-Type: {content_type}\r\nContent-Length: {content_length}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(headers.as_bytes()).await?;
    Ok(())
}

async fn write_response(
    stream: &mut smol::net::TcpStream,
    status_code: u16,
    content_type: &str,
    body: &[u8],
) -> eyre::Result<()> {
    write_headers(stream, status_code, content_type, body.len()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

fn mime_type_for_path(path: &Path) -> &'static str {
    match path.extension().and_then(std::ffi::OsStr::to_str) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("wasm") => "application/wasm",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("ico") => "image/x-icon",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::{
        framework::test_fixtures::stable_framework,
        project::ResolvedWebViewBackend,
        project_types::{BundleIdentifier, CrateName, declares_cef_helper},
        templates::TemplateContext,
    };

    #[test]
    fn collect_msix_payload_uses_sorted_forward_slash_relative_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("nested")).expect("nested directory");
        std::fs::write(dir.path().join("app.exe"), b"app").expect("app");
        std::fs::write(dir.path().join("nested").join("config.toml"), b"config").expect("config");
        std::fs::write(dir.path().join("empty.bin"), b"").expect("empty");

        let files = super::collect_msix_payload(dir.path()).expect("collect payload");

        assert_eq!(
            files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            vec!["app.exe", "empty.bin", "nested/config.toml"]
        );
        assert_eq!(files[0].bytes, b"app");
        assert_eq!(files[1].bytes, b"");
        assert_eq!(files[2].bytes, b"config");
    }

    fn demo_context() -> TemplateContext {
        TemplateContext::for_support_app(
            &crate::toolchain::Host::current(),
            crate::templates::SupportAppIdentity {
                display_name: "Demo".to_string(),
                crate_name: CrateName::try_from("demo").expect("crate name must be valid"),
                bundle_identifier: BundleIdentifier::try_from("dev.waterui.demo")
                    .expect("bundle id must be valid"),
            },
            None,
            &stable_framework(),
            false,
            &crate::templates::LocalBackendSources::default(),
        )
        .with_project_packages(std::collections::BTreeSet::from(["demo".to_string()]))
    }

    /// `ctx` with `answers` recorded for every desktop OS and the Android
    /// section — the hydrolysis manifest writes a `cfg` section per OS,
    /// so all four must answer for a render to compute.
    fn all_os_browser(
        ctx: TemplateContext,
        answers: crate::templates::BrowserAnswers,
    ) -> TemplateContext {
        ctx.with_browser(crate::templates::BrowserTemplateContext::desktop(
            answers, answers, answers, answers,
        ))
    }

    fn rendered_bin_names(ctx: &TemplateContext, package_name: &str) -> Vec<String> {
        let cargo_toml =
            crate::templates::hydrolysis::rendered_outputs_with_painters(ctx, package_name)
                .expect("hydrolysis outputs should render")
                .into_iter()
                .find_map(|(path, content)| {
                    (path == Path::new("Cargo.toml"))
                        .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
                })
                .expect("hydrolysis Cargo.toml output should exist");
        cargo_toml
            .parse::<toml::Table>()
            .expect("hydrolysis Cargo.toml should parse")["bin"]
            .as_array()
            .expect("a hydrolysis manifest should declare binaries")
            .iter()
            .filter_map(|bin| bin["name"].as_str().map(str::to_string))
            .collect()
    }

    /// `package_hydrolysis_macos` locates the built helper under the name
    /// [`super::hydrolysis_cef_helper_name`] returns; the generated manifest
    /// declares the helper `[[bin]]` under `cef_helper_binary_name` of the
    /// package. Pin the two together so a rename on either side fails here
    /// instead of at packaging time on a user's machine.
    #[test]
    fn cef_helper_lookup_name_is_a_bin_the_manifest_declares() {
        let ctx = all_os_browser(
            demo_context(),
            crate::templates::BrowserAnswers {
                webview_enabled: true,
                engine: Some(ResolvedWebViewBackend::Cef),
                video_gpu: false,
                map_gpu: false,
            },
        );
        let package_name = "demo-hydrolysis-deadbeef";
        let bin_names = rendered_bin_names(&ctx, package_name);
        let helper_name = super::hydrolysis_cef_helper_name(package_name);
        assert!(
            bin_names.contains(&helper_name),
            "the helper the packager looks up must be a declared bin: {bin_names:?}"
        );
        assert!(
            bin_names.contains(&package_name.to_string()),
            "the main binary must remain declared too: {bin_names:?}"
        );
    }

    /// water-rs/hydrolysis#182: `native_resource_fonts` resolves
    /// `<exe_dir>/resources/fonts` — the directory beside the executable the
    /// CLI launches — and never beside the managed backend's `Cargo.toml`,
    /// which is where the build stages `resources/`. A packaged app
    /// therefore ships the staged tree inside `dist/<platform>/<profile>`,
    /// or the launched binary finds no fonts at all.
    #[test]
    fn a_packaged_app_ships_staged_fonts_beside_the_launched_executable() {
        smol::block_on(async {
            use crate::{
                platforming::platform::PackageOptions,
                project::{ManagedBackends, Project},
                project_model::project_types::{CrateName, generated_crate_name},
            };
            use tempfile::tempdir;

            let temporary = tempdir().expect("tempdir");
            let root = temporary.path().join("fixture");
            std::fs::create_dir_all(root.join("src")).expect("crate src");
            std::fs::write(
                root.join("Water.toml"),
                "[package]\nname = \"Fixture\"\n\
                 bundle_identifier = \"dev.waterui.fixture\"\n\n\
                 [[assets.font]]\nname = \"Fixture Sans\"\n\
                 local_path = \"assets/fonts/FixtureSans.ttf\"\n",
            )
            .expect("Water.toml");
            std::fs::write(
                root.join("Cargo.toml"),
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .expect("Cargo.toml");
            std::fs::write(root.join("src/lib.rs"), "").expect("lib.rs");

            // A `resources/fonts` face the app bundles.
            std::fs::create_dir_all(root.join("assets/fonts")).expect("assets dir");
            std::fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/fonts/Roboto-Regular.ttf"),
                root.join("assets/fonts/FixtureSans.ttf"),
            )
            .expect("fixture font");

            let project = Project::open(
                &crate::toolchain::testing::real_toolchain_host(temporary.path()),
                &root,
                ManagedBackends::NONE,
            )
            .await
            .expect("fixture project opens");
            // The managed backend crate the build compiles, kept dependency-
            // free so its `cargo metadata` resolves without the network.
            let backend_path =
                project.backend_path::<crate::hydrolysis::backend::HydrolysisBackend>();
            std::fs::create_dir_all(backend_path.join("src")).expect("backend src");
            let backend_crate = generated_crate_name(
                &CrateName::try_from("fixture").expect("crate name"),
                "hydrolysis",
                &root,
            );
            std::fs::write(
                backend_path.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{backend_crate}\"\nversion = \"0.1.0\"\n\
                     edition = \"2021\"\n\n\
                     [[bin]]\nname = \"{backend_crate}\"\npath = \"src/main.rs\"\n"
                ),
            )
            .expect("backend manifest");
            std::fs::write(backend_path.join("src/main.rs"), "fn main() {}\n").expect("main.rs");

            let built = crate::build::RustBuild::new(
                project.host(),
                &backend_path,
                target_lexicon::Triple::host(),
            )
            .with_target_dir(temporary.path().join("target"))
            .build_binary(backend_crate.as_str(), false)
            .await
            .expect("fixture backend builds");
            let artifact = super::package_hydrolysis(
                &project,
                crate::platform::TargetPlatform::Linux,
                PackageOptions::packaging(crate::platform::PackageAudience::Development, true),
                Some(&built),
            )
            .await
            .expect("packaging succeeds");

            // The face ships at the path the runner searches relative to the
            // launched executable: `<exe_dir>/resources/fonts`.
            let executable = artifact.path().to_path_buf();
            let searched = executable
                .parent()
                .expect("packaged executable has a directory")
                .join("resources")
                .join("fonts")
                .join("FixtureSans.ttf");
            assert!(
                searched.is_file(),
                "the packaged app ships the staged font beside the executable {}: {}",
                executable.display(),
                searched.display()
            );
        });
    }

    /// The build compiles the helper under
    /// [`crate::project_types::declares_cef_helper`] — the manifest's own
    /// predicate — not `BrowserRuntimePlan::requires_cef`, which is wider:
    /// a `waterui-chromium` link without a CEF engine still requires the CEF
    /// runtime but declares no helper `[[bin]]`, and gating the build on the
    /// wider predicate fails with Cargo's `no bin target`.
    #[test]
    fn chromium_without_the_cef_engine_declares_no_helper_bin() {
        let package_name = "demo-hydrolysis-deadbeef";

        // Chromium linked, no engine crate: the runtime plan requires CEF
        // but the manifest declares only the main binary.
        let ctx = all_os_browser(demo_context(), crate::templates::BrowserAnswers::default());
        assert_eq!(rendered_bin_names(&ctx, package_name), [package_name]);

        // Chromium plus a non-CEF engine is the same shape.
        let ctx = all_os_browser(
            demo_context(),
            crate::templates::BrowserAnswers {
                webview_enabled: false,
                engine: Some(ResolvedWebViewBackend::Wpe),
                video_gpu: false,
                map_gpu: false,
            },
        );
        assert_eq!(rendered_bin_names(&ctx, package_name), [package_name]);

        // The predicate the build and packaging gates consult agrees with
        // both renders — and still says yes for the CEF engine.
        assert!(declares_cef_helper(Some(ResolvedWebViewBackend::Cef)));
        assert!(!declares_cef_helper(Some(ResolvedWebViewBackend::Wpe)));
        assert!(!declares_cef_helper(None));
    }

    /// water-rs/waterui#2493: `wasm-pack` resolves and compiles the managed
    /// backend crate the moment it runs, so the crate's `Cargo.lock` must be
    /// seeded before the invocation — an unseeded resolution pins whatever
    /// the registry holds newest instead of the graph the application locks
    /// — and the build must write into the shared static target the native
    /// builds use, because the backend's own `target/` is deleted with every
    /// backend regeneration. The fake `wasm-pack` records whether the lock
    /// and its seed stamp were in place when it ran, and the invocation log
    /// records the `--target-dir` cargo was pointed at.
    #[test]
    fn web_packaging_seeds_the_lock_and_builds_in_the_shared_target() {
        smol::block_on(async {
            use crate::{
                build::RustLinkage,
                project::{ManagedBackends, Manifest, Project},
                project_model::project_types::{CrateName, generated_crate_name},
                toolchain::testing::TestMachine,
            };

            let machine = TestMachine::new();
            let root = machine.root().join("app");
            std::fs::create_dir_all(root.join("src")).expect("crate src");
            std::fs::create_dir_all(root.join("assets/fonts")).expect("assets dir");
            std::fs::write(
                root.join("Cargo.toml"),
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .expect("Cargo.toml");
            std::fs::write(root.join("src/lib.rs"), "").expect("lib.rs");
            // `cargo metadata --locked` reads the lockfile; a
            // dependency-free crate's lock holds only itself.
            std::fs::write(
                root.join("Cargo.lock"),
                "version = 4\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
            )
            .expect("Cargo.lock");
            let mut manifest = Manifest::parse(
                "[package]\nname = \"Fixture\"\nbundle_identifier = \"dev.waterui.fixture\"\n\n\
                 [[assets.font]]\nname = \"Fixture Sans\"\n\
                 local_path = \"assets/fonts/FixtureSans.ttf\"\n",
            )
            .expect("Water.toml parses");
            manifest.set_framework(Some(stable_framework()));
            std::fs::write(
                root.join("Water.toml"),
                toml::to_string(&manifest).expect("manifest serializes"),
            )
            .expect("Water.toml");
            std::fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/fonts/Roboto-Regular.ttf"),
                root.join("assets/fonts/FixtureSans.ttf"),
            )
            .expect("fixture font");

            machine.install("wasm-pack");
            let log = machine.file("invocations.log", "");
            let host = machine.host_with_rust_toolchain([("WATERUI_FAKE_LOG", log.as_os_str())]);
            let project = Project::open(&host, &root, ManagedBackends::NONE)
                .await
                .expect("fixture project opens");

            // The managed backend crate wasm-pack compiles, kept
            // dependency-free so its `cargo metadata` resolves without the
            // network.
            let backend_path =
                project.backend_path::<crate::hydrolysis::backend::HydrolysisBackend>();
            let backend_crate = generated_crate_name(
                &CrateName::try_from("fixture").expect("crate name"),
                "hydrolysis",
                &root,
            );
            std::fs::create_dir_all(backend_path.join("src")).expect("backend src");
            std::fs::write(
                backend_path.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{backend_crate}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"
                ),
            )
            .expect("backend manifest");
            std::fs::write(backend_path.join("src/lib.rs"), "").expect("backend lib");

            let site_root = super::package_hydrolysis_web_site(&project, false, false, &[])
                .await
                .expect("web packaging succeeds");

            assert!(
                site_root.join("pkg/app_bg.wasm").is_file(),
                "the site ships the bundle wasm-pack emitted"
            );
            let invocations = std::fs::read_to_string(&log).expect("invocation log");
            assert!(
                invocations
                    .contains("wasm-pack-observes Cargo.lock=present Cargo.lock.seed=present"),
                "wasm-pack must run only after the managed lock is seeded: {invocations}"
            );
            let wasm_pack_build = invocations
                .lines()
                .find(|line| line.starts_with("wasm-pack build"))
                .expect("wasm-pack was invoked for the bundle");
            let target_dir = project
                .water_target_dir(RustLinkage::Static)
                .await
                .expect("the shared static target resolves");
            assert!(
                wasm_pack_build.contains(&format!("--target-dir {}", target_dir.display())),
                "wasm-pack's cargo build must write into the shared static target \
                 {}: {wasm_pack_build}",
                target_dir.display()
            );
        });
    }

    struct WebFeatureFixture {
        _machine: crate::toolchain::testing::TestMachine,
        project: crate::project::Project,
        log: std::path::PathBuf,
    }

    struct FakeWebCrates {
        waterui: std::path::PathBuf,
        hydrolysis: std::path::PathBuf,
        m3: std::path::PathBuf,
        glass: std::path::PathBuf,
    }

    fn write_fake_web_crates(deps_root: &Path) -> FakeWebCrates {
        let write_crate = |name: &str, cargo_toml: &str| {
            let dir = deps_root.join(name);
            std::fs::create_dir_all(dir.join("src")).expect("dep src");
            std::fs::write(dir.join("Cargo.toml"), cargo_toml).expect("dep Cargo.toml");
            std::fs::write(dir.join("src/lib.rs"), "").expect("dep lib.rs");
            dir
        };

        let controls = write_crate(
            "waterui-controls",
            "[package]\nname = \"waterui-controls\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [features]\nmenu = []\nslider = []\nstepper = []\ntext-field = [\"menu\"]\ntoggle = []\n",
        );
        let waterui = write_crate(
            "waterui",
            &format!(
                "[package]\nname = \"waterui\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                 [package.metadata.waterui]\n\
                 backend-contract = {}\n\
                 minimum-cli-version = \"0.4.6\"\n\
                 [dependencies]\nwaterui-controls = {{ path = {:?}, default-features = false }}\n\
                 [features]\ngpu = []\ncpu = []\n\
                 menu = [\"waterui-controls/menu\"]\n\
                 slider = [\"waterui-controls/slider\"]\n\
                 stepper = [\"waterui-controls/stepper\"]\n\
                 text-field = [\"waterui-controls/text-field\"]\n\
                 toggle = [\"waterui-controls/toggle\"]\n",
                crate::framework::BACKEND_CONTRACT,
                controls.display()
            ),
        );
        let hydrolysis = write_crate(
            "hydrolysis",
            "[package]\nname = \"hydrolysis\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [features]\nweb = []\ngpu = []\ncpu = []\n\
             menu = []\nslider = []\nstepper = []\ntext-field = [\"menu\"]\ntoggle = []\n\
             all-controls = [\"menu\", \"slider\", \"stepper\", \"text-field\", \"toggle\"]\n",
        );
        // Deliberately omits `menu` to verify per-destination filtering.
        let m3 = write_crate(
            "hydrolysis-m3",
            "[package]\nname = \"hydrolysis-m3\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [features]\nslider = []\nstepper = []\ntext-field = []\ntoggle = []\n\
             all-controls = [\"slider\", \"stepper\", \"text-field\", \"toggle\"]\n",
        );
        let glass = write_crate(
            "hydrolysis-glass",
            "[package]\nname = \"hydrolysis-glass\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [features]\nslider = []\ntoggle = []\n",
        );
        FakeWebCrates {
            waterui,
            hydrolysis,
            m3,
            glass,
        }
    }

    fn write_fake_web_backend(
        project: &crate::project::Project,
        app_root: &Path,
        crates: &FakeWebCrates,
        include_glass: bool,
    ) {
        use crate::project_model::project_types::{CrateName, generated_crate_name};

        let backend_path = project.backend_path::<crate::hydrolysis::backend::HydrolysisBackend>();
        let backend_crate = generated_crate_name(
            &CrateName::try_from("fixture").expect("crate name"),
            "hydrolysis",
            app_root,
        );
        std::fs::create_dir_all(backend_path.join("src")).expect("backend src");
        let glass_opt = if include_glass {
            ""
        } else {
            ", optional = true"
        };
        std::fs::write(
            backend_path.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{backend_crate}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                 [features]\n\
                 gpu = [\"hydrolysis/gpu\", \"waterui/gpu\"]\n\
                 cpu = [\"hydrolysis/cpu\", \"waterui/cpu\"]\n\
                 [dependencies]\n\
                 fixture = {{ path = {:?} }}\n\
                 waterui = {{ path = {:?}, default-features = false }}\n\
                 [target.'cfg(target_arch = \"wasm32\")'.dependencies]\n\
                 hydrolysis = {{ path = {:?}, default-features = false, features = [\"web\"] }}\n\
                 hydrolysis-m3 = {{ path = {:?}, default-features = false }}\n\
                 hydrolysis-glass = {{ path = {:?}, default-features = false{glass_opt} }}\n",
                app_root.display(),
                crates.waterui.display(),
                crates.hydrolysis.display(),
                crates.m3.display(),
                crates.glass.display(),
            ),
        )
        .expect("backend manifest");
        std::fs::write(backend_path.join("src/lib.rs"), "").expect("backend lib");
    }

    /// Builds an offline fixture project and managed Hydrolysis backend crate
    /// whose `cfg(target_arch = "wasm32")` table links fake local `waterui`,
    /// `waterui-controls`, `hydrolysis`, `hydrolysis-m3`, and optionally
    /// `hydrolysis-glass` crates so `cargo metadata --filter-platform
    /// wasm32-unknown-unknown` resolves real feature graphs without touching
    /// the network.
    async fn web_feature_fixture(
        app_control_features: &[&str],
        water_toml_extra: &str,
        include_glass: bool,
    ) -> WebFeatureFixture {
        use crate::{
            project::{ManagedBackends, Manifest, Project},
            toolchain::testing::TestMachine,
        };

        let machine = TestMachine::new();
        let crates = write_fake_web_crates(&machine.root().join("deps"));

        let root = machine.root().join("app");
        std::fs::create_dir_all(root.join("src")).expect("app src");
        std::fs::create_dir_all(root.join("assets/fonts")).expect("assets dir");
        let enabled_list = app_control_features
            .iter()
            .map(|feature| format!("\"{feature}\""))
            .collect::<Vec<_>>()
            .join(", ");
        std::fs::write(
            root.join("Cargo.toml"),
            format!(
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                 [dependencies]\n\
                 waterui = {{ path = {:?}, default-features = false, features = [{enabled_list}] }}\n\
                 [features]\n\
                 extra-slider = [\"waterui/slider\"]\n",
                crates.waterui.display()
            ),
        )
        .expect("app Cargo.toml");
        std::fs::write(root.join("src/lib.rs"), "").expect("app lib.rs");

        let mut manifest = Manifest::parse(&format!(
            "[package]\nname = \"Fixture\"\nbundle_identifier = \"dev.waterui.fixture\"\n\n\
             [[assets.font]]\nname = \"Fixture Sans\"\n\
             local_path = \"assets/fonts/FixtureSans.ttf\"\n\
             {water_toml_extra}\n"
        ))
        .expect("Water.toml parses");
        manifest.set_framework(Some(stable_framework()));
        std::fs::write(
            root.join("Water.toml"),
            toml::to_string(&manifest).expect("manifest serializes"),
        )
        .expect("Water.toml");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fonts/Roboto-Regular.ttf"),
            root.join("assets/fonts/FixtureSans.ttf"),
        )
        .expect("fixture font");

        machine.install("wasm-pack");
        let log = machine.file("invocations.log", "");
        let host = machine.host_with_rust_toolchain([("WATERUI_FAKE_LOG", log.as_os_str())]);

        // Generate a real offline `Cargo.lock` for the local path crates.
        let lock_status = host
            .command("cargo")
            .expect("cargo command")
            .arg("generate-lockfile")
            .arg("--offline")
            .arg("--manifest-path")
            .arg(root.join("Cargo.toml"))
            .status()
            .await
            .expect("generate app lockfile");
        assert!(lock_status.success(), "app lockfile generation succeeded");

        let project = Project::open(&host, &root, ManagedBackends::NONE)
            .await
            .expect("fixture project opens");
        write_fake_web_backend(&project, &root, &crates, include_glass);

        WebFeatureFixture {
            _machine: machine,
            project,
            log,
        }
    }

    fn wasm_pack_features_from_log(log_path: &Path) -> Vec<String> {
        let invocations = std::fs::read_to_string(log_path).expect("invocation log");
        let wasm_pack_build = invocations
            .lines()
            .find(|line| line.starts_with("wasm-pack build"))
            .expect("wasm-pack was invoked for the bundle");
        let mut tokens = wasm_pack_build.split_whitespace();
        while let Some(token) = tokens.next() {
            if token == "--features" {
                return tokens
                    .next()
                    .expect("--features has an argument")
                    .split(',')
                    .map(ToString::to_string)
                    .collect();
            }
        }
        Vec::new()
    }

    #[test]
    fn web_packaging_forwards_gpu_painter_and_only_enabled_control_features() {
        smol::block_on(async {
            let fixture = web_feature_fixture(&["slider", "text-field", "toggle"], "", false).await;

            super::package_hydrolysis_web_site(&fixture.project, true, false, &[])
                .await
                .expect("web packaging succeeds");

            let forwarded = wasm_pack_features_from_log(&fixture.log);
            assert_eq!(
                forwarded,
                vec![
                    "gpu",
                    "hydrolysis/menu",
                    "hydrolysis/slider",
                    "hydrolysis-m3/slider",
                    "hydrolysis/text-field",
                    "hydrolysis-m3/text-field",
                    "hydrolysis/toggle",
                    "hydrolysis-m3/toggle",
                ]
            );
            assert!(
                !forwarded.iter().any(|feature| feature.contains("stepper")
                    || feature.contains("all-controls")
                    || feature.contains("hydrolysis-glass")),
                "unused controls and optional themes must stay pruned: {forwarded:?}"
            );
        });
    }

    #[test]
    fn web_packaging_for_minimal_app_forwards_only_gpu_painter() {
        smol::block_on(async {
            let fixture = web_feature_fixture(&[], "", false).await;

            super::package_hydrolysis_web_site(&fixture.project, true, false, &[])
                .await
                .expect("minimal web packaging succeeds");

            assert_eq!(wasm_pack_features_from_log(&fixture.log), vec!["gpu"]);
        });
    }

    #[test]
    fn web_packaging_selects_gpu_painter_even_when_desktop_render_is_cpu() {
        smol::block_on(async {
            let fixture =
                web_feature_fixture(&["slider"], "\n[hydrolysis]\nrender = \"cpu\"\n", false).await;

            super::package_hydrolysis_web_site(&fixture.project, false, false, &[])
                .await
                .expect("web packaging with desktop render=cpu succeeds");

            let forwarded = wasm_pack_features_from_log(&fixture.log);
            assert_eq!(
                forwarded,
                vec!["gpu", "hydrolysis/slider", "hydrolysis-m3/slider"]
            );
            assert!(
                !forwarded.iter().any(|feature| feature == "cpu"),
                "web must never forward desktop's cpu painter: {forwarded:?}"
            );
        });
    }

    #[test]
    fn web_dev_site_derives_control_features_enabled_by_caller_features() {
        smol::block_on(async {
            let fixture = web_feature_fixture(&[], "", true).await;

            let site_root = super::prepare_hydrolysis_web_dev_site(
                &fixture.project,
                &["fixture/extra-slider".to_string()],
            )
            .await
            .expect("web dev site builds");

            assert!(
                site_root.ends_with("dist/web-dev"),
                "dev site lands under dist/web-dev: {}",
                site_root.display()
            );
            assert_eq!(
                wasm_pack_features_from_log(&fixture.log),
                vec![
                    "gpu",
                    "fixture/extra-slider",
                    "hydrolysis/slider",
                    "hydrolysis-m3/slider",
                    "hydrolysis-glass/slider",
                ]
            );
        });
    }
}
