//! Apple platform build and package utilities.
//!
//! This module provides utility functions for building and packaging Apple apps.
//! These functions are used by `AppleBackend` to implement the `Backend` trait.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use eyre::{Context, bail};
use smol::fs;
use tracing::info;

#[cfg(target_os = "macos")]
use crate::browser_runtime;
#[cfg(target_os = "macos")]
use crate::macos_bundle::{package_cef_helper_app, remove_cef_helper_apps};
use target_lexicon::Triple;

use crate::{
    apple::app_bundle,
    apple::backend::AppleBackend,
    apple::dynamic_runtime,
    apple::widgets,
    assets,
    build::{
        ArtifactLockScope, BuildOptions, BuiltTarget, RustBuild, RustDynamicLibraries, RustLinkage,
        SharedExecutable,
    },
    device::Artifact,
    platform::{PackageOptions, TargetBackend, TargetPlatform},
    project::{BrowserRuntimePlan, Project},
    utils::copy_file,
};

/// The generated Apple companion's application binary — the `[[bin]]` target
/// `src/bin/waterui-apple-main.rs` declares.
///
/// Entry-owning Apple packaging installs it as the bundle executable; the
/// library target stays for the embedding path.
pub const APPLE_ENTRY_BINARY_NAME: &str = "waterui-apple-main";

/// Validate the architecture supported by every Apple build and package path.
///
/// # Errors
/// Returns a diagnostic for any architecture other than ARM64.
pub fn validate_architecture(architecture: target_lexicon::Architecture) -> eyre::Result<()> {
    if architecture
        != target_lexicon::Architecture::Aarch64(target_lexicon::Aarch64Architecture::Aarch64)
    {
        bail!("Apple targets only support arm64; unsupported architecture {architecture}");
    }
    Ok(())
}

// ============================================================================
// Build Utilities
// ============================================================================

/// The library shape an Apple build hands to Xcode.
///
/// A packaged app links the runtime into itself and needs a self-contained archive. A
/// development build resolves the runtime from `libwaterui_dylib.dylib` at load time, so
/// the archive's contents are redundant there: `ld` satisfies the symbols from the dylib
/// and pulls almost nothing out of the archive, which is why the shipped executable comes
/// out around 19 MB from a 428 MB input. Emitting a `cdylib` instead expresses the same
/// final link without materializing the archive at all — 9.8 MB instead of 428 MB, and
/// proportionally less I/O on machines whose storage is slower than the one this was
/// measured on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppleHostLibrary {
    /// Self-contained archive linked into a packaged application.
    Archive,
    /// Shared library that resolves the `WaterUI` runtime at load time.
    Dynamic,
}

impl AppleHostLibrary {
    const fn for_linkage(linkage: RustLinkage) -> Self {
        match linkage {
            RustLinkage::Static => Self::Archive,
            RustLinkage::SharedRuntime => Self::Dynamic,
        }
    }

    const fn crate_type(self) -> &'static str {
        match self {
            Self::Archive => "staticlib",
            Self::Dynamic => "cdylib",
        }
    }

    /// Name Xcode links against, via `-lwaterui_app` in `OTHER_LDFLAGS`.
    const fn linked_file_name(self) -> &'static str {
        match self {
            Self::Archive => "libwaterui_app.a",
            Self::Dynamic => "libwaterui_app.dylib",
        }
    }

    /// The shape this build must delete, so `-lwaterui_app` cannot resolve to a stale
    /// artifact left by a build of the other kind.
    const fn superseded(self) -> Self {
        match self {
            Self::Archive => Self::Dynamic,
            Self::Dynamic => Self::Archive,
        }
    }
}

/// Remove the host library shape this build did not produce.
///
/// `-lwaterui_app` resolves against whatever sits in the products directory, and `ld`
/// prefers a `.dylib` over a `.a` when both are present. Leaving the previous build's
/// artifact behind would let a packaging build silently link the development shared
/// library, or leave a stale archive shadowing nothing at all.
async fn remove_superseded_host_library(
    directory: &Path,
    produced: AppleHostLibrary,
) -> eyre::Result<()> {
    let stale = directory.join(produced.superseded().linked_file_name());
    match fs::remove_file(&stale).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).wrap_err_with(|| {
            format!(
                "Failed to remove superseded host library {}",
                stale.display()
            )
        }),
    }
}

/// Whether `dest` still carries `source`'s last-processed bytes — `false`
/// when `dest` is missing: the record asserts provenance, not presence.
///
/// `dest` is rewritten in place after each copy — the runtime retarget and
/// install-name canonicalisation a shared-runtime build applies — so its
/// bytes can never match `source`'s again and a plain
/// [`crate::utils::copy_file_if_changed`] would recopy and re-rewrite on
/// every build. A `.<file>.preimage` file beside `dest` records the source
/// artifact the last completed staging processed instead; while it still
/// names the same output — same size and mtime, the identity a Cargo
/// artifact carries — `dest` already holds that artifact's post-processed
/// form and the caller skips the copy.
///
/// # Errors
/// - If `source` or `dest` cannot be statted.
async fn staged_source_current(source: &Path, dest: &Path) -> eyre::Result<bool> {
    let record = staged_source_record(dest);
    let source = source.to_path_buf();
    let dest = dest.to_path_buf();
    smol::unblock(move || -> std::io::Result<bool> {
        Ok(dest.try_exists()? && crate::utils::cargo_output_unmodified(&source, &record)?)
    })
    .await
    .map_err(Into::into)
}

/// Record `source` as `dest`'s preimage — the artifact `dest`'s
/// post-processed bytes were made from. Call only once the rewrite the
/// [`staged_source_current`] gate assumes done has completed: a failure
/// before this point leaves the stale record, so the next build recopies.
///
/// # Errors
/// - If `source` cannot be copied or the record cannot be written.
async fn record_staged_source(source: &Path, dest: &Path) -> eyre::Result<()> {
    copy_file(source, &staged_source_record(dest)).await?;
    Ok(())
}

/// The `.<file>.preimage` path beside `dest` whose bytes record the source
/// artifact its last completed staging processed.
fn staged_source_record(dest: &Path) -> PathBuf {
    dest.with_file_name(format!(
        ".{}.preimage",
        dest.file_name()
            .expect("a staged library path names a file")
            .to_string_lossy()
    ))
}

/// Stage the packaged app's static host library beside the `.app` `water
/// package` reports.
///
/// A packaged app's consumers — the device-test job links
/// `dirname(<Packaged at>)/libwaterui_app.a` into its test bundle — read the
/// library from the directory the report names, so this runs once the
/// artifact has landed there, not inside [`package_apple`] where the bundle
/// still sits in the build cache. `water package` always links the app
/// statically, so the archive shape is the only one this staging contract
/// covers; a `SharedRuntime` packaging build would need a different
/// destination contract, not this copy.
///
/// # Errors
/// Returns an error if the copy or the superseded-shape removal fails.
pub async fn stage_packaged_host_library(
    built: &BuiltTarget,
    packaged_dir: &Path,
) -> eyre::Result<()> {
    const HOST_LIBRARY: AppleHostLibrary = AppleHostLibrary::Archive;
    copy_file(
        &built.artifact,
        &packaged_dir.join(HOST_LIBRARY.linked_file_name()),
    )
    .await?;
    remove_superseded_host_library(packaged_dir, HOST_LIBRARY).await
}

/// The features an Apple runtime's generated native companion is compiled with.
///
/// Each name is a feature the generated manifest forwards to the native backend
/// or framework, so the resolve stays inside the seeded
/// lockfile. Anything loaded into that runtime has to be compiled with the
/// same set. Cargo
/// unifies features per build and folds the result into the `-C metadata` hash it
/// mangles into every symbol, so a module that enables one feature more or fewer
/// than its host links against a runtime whose symbols no longer match. Both
/// callers derive the set here rather than each listing it, so the two cannot
/// drift apart.
///
/// # Errors
///
/// Returns an error when the project's enabled capabilities cannot be resolved.
pub(crate) async fn apple_dependency_features(
    project: &Project,
    browser_runtime: &BrowserRuntimePlan,
    target: &Triple,
) -> eyre::Result<Vec<String>> {
    let build_manifest = project.apple_crate_path().join("Cargo.toml");
    let mut features = Vec::new();
    features.extend(
        crate::project_model::assets::capability_features(project, &build_manifest, target).await?,
    );
    if browser_runtime.chromium() {
        features.push("chromium".to_string());
    }
    if browser_runtime.cef_webview() {
        features.retain(|feature| feature != "webview");
        features.push("webview-cef".to_string());
    }
    Ok(features)
}

async fn apple_build_features(
    project: &Project,
    browser_runtime: &BrowserRuntimePlan,
    options: &BuildOptions,
    target: &Triple,
) -> eyre::Result<Vec<String>> {
    let mut features = apple_dependency_features(project, browser_runtime, target).await?;
    let apple_manifest = project.apple_crate_path().join("Cargo.toml");
    if options.linkage() == RustLinkage::SharedRuntime {
        features.push("dev".to_string());
        // The inspector is devtooling: development sessions get it through the
        // shared-runtime linkage while a packaged build leaves its server
        // stack out. The generated manifest forwards `inspector` only when
        // the resolved `waterui-apple` declares it, so the build can only
        // name it when the scaffold declared it.
        if crate::templates::generated_manifest_declares(&apple_manifest, "inspector")? {
            features.push("inspector".to_string());
        }
    }
    if options.uses_erased_dispatch()
        && crate::templates::generated_manifest_declares(&apple_manifest, "erased-dispatch")?
    {
        features.push("erased-dispatch".to_string());
    }
    Ok(features)
}

/// The cargo configuration every Apple build of a generated crate compiles
/// under: the companion `water build`/`water run` link, and the in-process
/// preview binary.
///
/// Everything that reaches a unit's fingerprint — features, the
/// `CARGO_PROFILE_*` overrides of `options`' profile, the rustflags of its
/// linkage, the environment build scripts read, the target directory — is
/// decided here once. The generated crates share the target directory, so
/// two builds that disagreed on any of it would recompile the shared runtime
/// and its dependency graph on every switch between them. A caller adds only
/// what is specific to its final artifact, as `cargo rustc` trailing
/// arguments that leave dependency fingerprints alone.
///
/// # Errors
///
/// Returns an error when the browser runtime plan, the features, or the
/// target directory cannot be resolved.
pub(crate) async fn apple_rust_build(
    project: &Project,
    crate_path: PathBuf,
    platform: TargetPlatform,
    triple: Triple,
    options: &BuildOptions,
) -> eyre::Result<RustBuild> {
    let browser_runtime_plan = project
        .browser_runtime_plan(platform, TargetBackend::Apple, &triple)
        .await?;
    let features = apple_build_features(project, &browser_runtime_plan, options, &triple).await?;
    let manifest_path = crate_path.join("Cargo.toml");
    let target = triple.to_string();
    let target_underscore = target.replace('-', "_");
    let mut build = RustBuild::for_project(project, crate_path, triple.clone())
        .with_features(features)
        .with_features(options.app_features(project))
        .with_envs(options.cargo_envs().iter().cloned())
        .with_env("PKG_CONFIG_ALLOW_CROSS", "1")
        .with_env(format!("PKG_CONFIG_ALLOW_CROSS_{target_underscore}"), "1")
        .with_env(format!("PKG_CONFIG_ALLOW_CROSS_{target}"), "1")
        .with_target_dir(project.water_target_dir(options.linkage()).await?);
    if options.linkage() == RustLinkage::SharedRuntime {
        let dylib_features =
            assets::shared_runtime_features(project, &manifest_path, &triple, build.features())
                .await?;
        build = build
            .with_features(dylib_features)
            .with_preferred_dynamic_linking();
    }
    if let Some(stow_path) = options.stow_path() {
        build = build.with_stow(stow_path.to_path_buf());
    }
    if let Some(progress) = options.progress() {
        build = build.with_progress(progress.clone());
    }
    Ok(build)
}

/// The triple an Apple build produces — the explicitly requested target,
/// or the platform's own. The backend build's `WebView` validation and
/// the library build it drives share this one derivation so the two can
/// never resolve different targets.
pub(crate) fn apple_build_triple(
    platform: TargetPlatform,
    options: &crate::build::BuildOptions,
) -> Triple {
    options
        .target_triple()
        .cloned()
        .unwrap_or_else(|| platform.triple())
}

/// Build Rust library for an Apple platform.
///
/// # Errors
/// Returns an error if the Rust build fails or the expected Apple archive cannot be copied.
pub async fn build_rust_lib(
    project: &Project,
    platform: TargetPlatform,
    options: BuildOptions,
) -> eyre::Result<BuiltTarget> {
    build_rust_lib_with_links(project, platform, options)
        .await
        .map(|(built, _)| built)
}

/// Compile the library and retain rustc's native dependency contract for embedding.
#[expect(
    clippy::too_many_lines,
    reason = "the build pipeline is one ordered sequence of toolchain steps; splitting it would hide the order"
)]
pub(crate) async fn build_rust_lib_with_links(
    project: &Project,
    platform: TargetPlatform,
    options: BuildOptions,
) -> eyre::Result<(BuiltTarget, Vec<crate::build::NativeLink>)> {
    let triple = apple_build_triple(platform, &options);
    validate_architecture(triple.architecture)?;
    // A packaged app stamps the identifier as `CFBundleIdentifier`; reject an
    // Apple-invalid one before the Rust build pays for it. An embedded build
    // produces a library the host app embeds, so its identifier never reaches
    // an Apple manifest here.
    if !project.manifest().package().embedded() {
        let _ = project
            .bundle_identifier()
            .apple_bundle_identifier()
            .map_err(|error| eyre::eyre!("{error}"))?;
    }
    let options = if project.manifest().package().embedded() {
        options.with_static_runtime()
    } else {
        options
    };

    // The Apple companion is the crate this builds — render it for the graph
    // its `cfg` tables serve before anything reads its manifest.
    project.scaffold_apple_companion().await?;

    // Resolve fonts BEFORE cargo build - this ensures icons.json is present
    // for crates like fontawesome7 that need it during build.rs
    let font_declarations = crate::assets::scan_fonts_with_features(
        project,
        &project.apple_crate_path().join("Cargo.toml"),
        &[platform.font_platform()],
        &options.app_features(project).collect::<Vec<_>>(),
    )
    .await?;
    let _resolved_fonts = crate::assets::resolve_fonts(project.host(), font_declarations).await?;

    let target = triple.to_string();
    let host_library = AppleHostLibrary::for_linkage(options.linkage());
    let mut build = apple_rust_build(
        project,
        project.apple_crate_path(),
        platform,
        triple.clone(),
        &options,
    )
    .await?;
    if project.manifest().package().embedded() {
        build = build.with_final_rustc_arg("--print=native-static-libs");
    }
    let target_dir = project.water_target_dir(options.linkage()).await?;
    let mut built_target = match host_library {
        // The shared runtime's lib build emits every crate type the
        // manifest declares — not a `--crate-type` selection, which
        // writes only the chosen artifact — because this build feeds
        // two consumers: the staged cdylib and the companion `.rlib`
        // artifacts Cargo reports in `library_rlibs` (localized below
        // before the entry binary links). Selecting
        // `cdylib` alone leaves the rlib unwritten on a clean target
        // dir; the dylib is picked out of Cargo's report by extension.
        AppleHostLibrary::Dynamic => build.build_dylib(options.is_release()).await?,
        // An embedded project never builds the entry binary, so the archive
        // keeps its single-crate-type build and the `native_static_libraries`
        // call below stays in the same dependency mode — a union emit here
        // would leave the override compiling the whole graph a second time.
        AppleHostLibrary::Archive if project.manifest().package().embedded() => {
            build
                .clone()
                .with_crate_type_override(host_library.crate_type())
                .build_lib(options.is_release())
                .await?
        }
        // Everywhere else the entry (and any CEF helper) binary follows in the
        // same target dir. A `--crate-type` selection narrows the lib to one
        // artifact and puts its dependencies in a mode the binary builds
        // cannot reuse — under LTO they get `-Clinker-plugin-lto` while the
        // binaries' graph wants plain objects, so the entire dependency
        // graph compiled a second time. Emitting the manifest's declared
        // types shares one dependency fingerprint set across every build;
        // the `.a` is picked out of Cargo's report by extension.
        AppleHostLibrary::Archive => build.build_staticlib(options.is_release()).await?,
    };

    let staged_dir = options.output_dir().map(PathBuf::from);
    let deps_dir = target_dir
        .join(&target)
        .join(if options.is_release() {
            "release"
        } else {
            "debug"
        })
        .join("deps");

    // The executable's `-l` names the runtime soname this build recorded —
    // `RustDynamicLibraries` reads it from the artifact's own dynamic
    // section; absent a dynamic runtime it stays the canonical name.
    let mut runtime_link_name = "waterui_dylib".to_string();

    // Stage the host library and shared runtime before the executable links,
    // so its dependencies already carry their final install names.
    if let Some(output_dir) = options.output_dir() {
        fs::create_dir_all(output_dir).await?;
        let dest_lib = output_dir.join(host_library.linked_file_name());
        // The `Dynamic` shape's copy is rewritten in place below — the
        // runtime retarget and install-name canonicalisation — so its
        // bytes never match the artifact's again: the recorded preimage,
        // not the copy's contents, gates the copy (#2073).
        let rewrites_dest_lib = options.linkage() == RustLinkage::SharedRuntime
            && host_library == AppleHostLibrary::Dynamic;
        let mut restaged_dest_lib = false;
        if rewrites_dest_lib {
            restaged_dest_lib = !staged_source_current(&built_target.artifact, &dest_lib).await?;
            if restaged_dest_lib {
                copy_file(&built_target.artifact, &dest_lib).await?;
            }
        } else {
            crate::utils::copy_file_if_changed(&built_target.artifact, &dest_lib).await?;
        }
        remove_superseded_host_library(output_dir, host_library).await?;
        if options.linkage() == RustLinkage::SharedRuntime {
            let libraries = RustDynamicLibraries::resolve(&built_target, &triple, project).await?;
            runtime_link_name = dynamic_runtime::runtime_link_name(
                &libraries.waterui_staged_name().to_string_lossy(),
            );
            libraries.stage(output_dir).await?;
            let staged_runtime = libraries.stage_apple_canonical(output_dir).await?;
            if rewrites_dest_lib {
                // The app library records the runtime's cargo-written
                // install name; retarget while the canonical copy still
                // carries it. Both rewrites read the recorded names first
                // and leave an already-canonical dylib untouched.
                dynamic_runtime::retarget_module(project.host(), &dest_lib, &staged_runtime)
                    .await?;
                // The executable binds the app dylib by its install name.
                dynamic_runtime::canonicalize_install_name(project.host(), &dest_lib).await?;
                // Only once the copy's rewrites completed may the preimage
                // name the artifact again — a failure before this leaves
                // it stale and the next build recopies.
                if restaged_dest_lib {
                    record_staged_source(&built_target.artifact, &dest_lib).await?;
                }
            }
            dynamic_runtime::prepare_host_runtime(project.host(), &staged_runtime).await?;
        }
    } else if host_library == AppleHostLibrary::Dynamic {
        // Without an output directory the link's runtime search dir is the
        // deps dir below, which Cargo fills only with the hashed
        // `libwaterui_dylib-<metadata>.dylib` the `-l` below resolves.
        // Stage the canonical install-name copy there first, with the same
        // `@rpath` handling the packaged staging path performs (cli#272).
        let libraries = RustDynamicLibraries::resolve(&built_target, &triple, project).await?;
        runtime_link_name =
            dynamic_runtime::runtime_link_name(&libraries.waterui_staged_name().to_string_lossy());
        let staged_runtime = libraries.stage_apple_canonical(&deps_dir).await?;
        dynamic_runtime::prepare_host_runtime(project.host(), &staged_runtime).await?;
    }

    if project.manifest().package().embedded() {
        let links = build
            .clone()
            .with_crate_type_override("staticlib")
            .native_static_libraries(options.is_release())
            .await?;
        return Ok((built_target, links));
    }

    // The Rust entry links the companion rlib, carrying backend native links
    // and app exports into one image.
    #[cfg(target_os = "macos")]
    if host_library == AppleHostLibrary::Dynamic {
        if built_target.library_rlibs.is_empty() {
            eyre::bail!(
                "Cargo reported no `.rlib` artifact for {}",
                project.apple_crate_path().display()
            );
        }
        // The rlib's codegen units also export `rust_eh_personality`. The
        // copy lives in the build dir and is only consumed by this link, so
        // localize it in place.
        for ffi_rlib in &built_target.library_rlibs {
            localize_archive_symbols(project.host(), ffi_rlib, &["rust_eh_personality"]).await?;
        }
    }

    let mut executable = build
        .clone()
        .with_final_rustc_arg("-Clink-arg=-Wl,-rpath,@executable_path/../Frameworks")
        .with_final_rustc_arg("-Clink-arg=-Wl,-rpath,@executable_path/Frameworks")
        .with_final_rustc_arg("-Clink-arg=-lc++");

    // VideoToolbox serves the video codec chain (`waterkit-codec`'s hardware
    // decode); an app without the video capability never loads it, so it
    // joins the link line only when the resolved graph says so — the same
    // predicate that selects the `video` capability surface.
    if crate::project_model::assets::capability_enabled(
        project,
        &project.apple_crate_path().join("Cargo.toml"),
        "video",
        &triple,
    )
    .await?
    {
        executable = executable
            .with_final_rustc_arg("-Clink-arg=-framework")
            .with_final_rustc_arg("-Clink-arg=VideoToolbox");
    }

    if host_library == AppleHostLibrary::Dynamic {
        let runtime_dir = staged_dir.clone().unwrap_or(deps_dir);
        executable = executable
            .with_final_rustc_arg(link_search_flag(runtime_dir.as_os_str()))
            .with_final_rustc_arg(format!("-Clink-arg=-l{runtime_link_name}"));
    }
    // The entry `[[bin]]`'s own `BuiltTarget` rides on this build's result
    // so packaging reads its marked `deps/` artifact, never a name
    // reconstructed under the profile directory. Nothing execs the shared
    // `<profile>/waterui-apple-main` uplift — its lock file sits in the
    // shared profile directory for every Apple project — so the lock is
    // released once the marked link exists instead of riding a `BuiltTarget`
    // a `water run` holds through packaging and launch.
    built_target.entry_binary = Some(Box::new(
        executable
            .with_artifact_lock_scope(ArtifactLockScope::UntilMarked)
            .build_binary(APPLE_ENTRY_BINARY_NAME, options.is_release())
            .await?,
    ));

    // The helper `[[bin]]` exists only when the manifest declared it — the
    // application's linked engine, not chromium alone — so the build gates
    // on the manifest's own predicate or Cargo reports `no bin target`. Its
    // `BuiltTarget` rides on this build's result so packaging reads the
    // helper's own artifact, never a name reconstructed in a directory.
    if project.declares_cef_helper(&triple).await? {
        let helper = build
            .clone()
            .with_final_rustc_arg("-Clink-arg=-Wl,-rpath,@executable_path/../Frameworks")
            .with_artifact_lock_scope(ArtifactLockScope::UntilMarked)
            .build_binary(
                &crate::project_model::project_types::cef_helper_binary_name(
                    project.apple_crate_name().as_str(),
                ),
                options.is_release(),
            )
            .await?;
        built_target.cef_helper = Some(Box::new(helper));
    }

    Ok((built_target, Vec::new()))
}

fn link_search_flag(dir: &OsStr) -> String {
    let mut flag = OsString::from("-Clink-arg=-L");
    flag.push(dir);
    flag.to_string_lossy().into_owned()
}

/// Turns `symbols` (C names without the Mach-O underscore) into local
/// symbols inside every archive member that defines them as global text.
/// The archive keeps every member — only the symbol's visibility changes —
/// so the symbols still resolve for the member's own internal references
/// while stopping `ld`'s duplicate-symbol diagnostics.
///
/// The members are read in-process; `ld -r` and `ar r` run only for a
/// member that still exports one of the symbols, so an archive localized
/// by an earlier build — Cargo did not rewrite it — costs one read.
#[cfg(target_os = "macos")]
async fn localize_archive_symbols(
    host: &crate::toolchain::Host,
    archive: &Path,
    symbols: &[&str],
) -> eyre::Result<()> {
    let path = archive.to_path_buf();
    let names = symbols
        .iter()
        .map(|symbol| format!("_{symbol}"))
        .collect::<Vec<_>>();
    let exporting = smol::unblock(move || archive_members_exporting(&path, &names)).await?;
    if exporting.is_empty() {
        return Ok(());
    }
    let scratch = archive.with_extension("localize-work");
    fs::create_dir_all(&scratch).await?;
    for member in exporting {
        let member_path = scratch.join(&member.name);
        fs::write(&member_path, &member.data).await?;
        let mut args = vec![OsString::from("-r"), member_path.clone().into_os_string()];
        for symbol in member.symbols {
            args.push("-unexported_symbol".into());
            args.push(symbol.into());
        }
        args.push("-o".into());
        args.push(member_path.clone().into_os_string());
        host.run("ld", args).await?;
        host.run(
            "ar",
            [
                OsString::from("r"),
                archive.as_os_str().to_owned(),
                member_path.into_os_string(),
            ],
        )
        .await?;
    }
    let _ = fs::remove_dir_all(&scratch).await;
    Ok(())
}

/// An archive member that defines some of the wanted symbols as global
/// text — `nm`'s `T`.
#[cfg(target_os = "macos")]
struct ExportingMember {
    name: String,
    data: Vec<u8>,
    symbols: Vec<String>,
}

/// The members of the archive at `archive` that define one of `symbols`
/// (Mach-O names, underscore included) as an external text symbol. A
/// member that is not an object file — `lib.rmeta` — defines nothing.
#[cfg(target_os = "macos")]
fn archive_members_exporting(
    archive: &Path,
    symbols: &[String],
) -> eyre::Result<Vec<ExportingMember>> {
    use object::{Object as _, ObjectSymbol as _};

    let data =
        std::fs::read(archive).wrap_err_with(|| format!("cannot read {}", archive.display()))?;
    let parsed = object::read::archive::ArchiveFile::parse(data.as_slice())
        .wrap_err_with(|| format!("{} is not an archive", archive.display()))?;
    let mut exporting = Vec::new();
    for member in parsed.members() {
        let member = member.wrap_err_with(|| format!("{} is corrupt", archive.display()))?;
        let bytes = member
            .data(data.as_slice())
            .wrap_err_with(|| format!("{} is corrupt", archive.display()))?;
        let Ok(file) = object::File::parse(bytes) else {
            continue;
        };
        let defined = file
            .symbols()
            .filter(|symbol| {
                symbol.is_global()
                    && symbol.is_definition()
                    && symbol.kind() == object::SymbolKind::Text
            })
            .filter_map(|symbol| symbol.name().ok())
            .filter(|name| symbols.iter().any(|symbol| symbol == name))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if !defined.is_empty() {
            exporting.push(ExportingMember {
                name: String::from_utf8(member.name().to_vec()).wrap_err_with(|| {
                    format!("{} names a member in non-UTF-8", archive.display())
                })?,
                data: bytes.to_vec(),
                symbols: defined,
            });
        }
    }
    Ok(exporting)
}

/// The framework metadata key for each Apple platform family.
const fn apple_deployment_platform(platform: TargetPlatform) -> Option<&'static str> {
    match platform {
        TargetPlatform::MacOS => Some("macos"),
        TargetPlatform::IOS | TargetPlatform::IOSSimulator | TargetPlatform::MacCatalyst => {
            Some("ios")
        }
        TargetPlatform::TvOS | TargetPlatform::TvOSSimulator => Some("tvos"),
        TargetPlatform::WatchOS | TargetPlatform::WatchOSSimulator => Some("watchos"),
        TargetPlatform::VisionOS | TargetPlatform::VisionOSSimulator => Some("visionos"),
        _ => None,
    }
}

/// Resolve the deployment-target environment variable an Apple build must
/// carry, and the effective target it is set to: the project's
/// `[apple.deployment-targets]` declaration, else the framework's floor.
///
/// # Errors
///
/// Returns an error when the platform has no Apple deployment target.
pub async fn apple_deployment_target(
    project: &Project,
    platform: TargetPlatform,
) -> eyre::Result<(&'static str, String)> {
    let environment = platform.deployment_target_setting().ok_or_else(|| {
        eyre::eyre!("Platform {platform:?} does not have an Apple deployment target")
    })?;
    let key = apple_deployment_platform(platform).ok_or_else(|| {
        eyre::eyre!("Platform {platform:?} does not have an Apple deployment target")
    })?;
    let target = project
        .manifest()
        .apple()
        .deployment_targets()
        .effective(project.resolved_framework().await?, key)?;
    Ok((environment, target))
}

/// The `*_DEPLOYMENT_TARGET` environment variable a Cargo compilation for
/// `triple` must carry, when `triple` names an Apple platform.
///
/// Every cargo process the CLI starts whose compilation target is Apple gets
/// this — including host builds, where the host triple *is* the Apple target.
/// A simulator triple shares its device variant's setting name and floor, so
/// `Environment::Sim` reaches the same pair as `Environment::Unknown`.
/// Mac Catalyst keys on the iOS variable: the build scripts a macabi
/// compilation runs read `IPHONEOS_DEPLOYMENT_TARGET`, and no consumer in
/// the graph reads `MACOSX_DEPLOYMENT_TARGET` for it.
///
/// The value is the effective target: what `declared` raises above the
/// framework's floor.
pub(crate) fn apple_deployment_target_env(
    framework: &crate::framework::ResolvedFramework,
    declared: &crate::apple_targets::AppleDeploymentTargets,
    triple: &target_lexicon::Triple,
) -> eyre::Result<Option<(&'static str, String)>> {
    use target_lexicon::{Environment, OperatingSystem};
    let platform = match triple.operating_system {
        OperatingSystem::Darwin(_) | OperatingSystem::MacOSX(_) => TargetPlatform::MacOS,
        OperatingSystem::IOS(_) => match triple.environment {
            Environment::Macabi => TargetPlatform::MacCatalyst,
            _ => TargetPlatform::IOS,
        },
        OperatingSystem::TvOS(_) => TargetPlatform::TvOS,
        OperatingSystem::WatchOS(_) => TargetPlatform::WatchOS,
        OperatingSystem::VisionOS(_) | OperatingSystem::XROS(_) => TargetPlatform::VisionOS,
        _ => return Ok(None),
    };
    Ok(Some((
        platform
            .deployment_target_setting()
            .expect("Apple platform"),
        declared.effective(
            framework,
            apple_deployment_platform(platform).expect("Apple platform"),
        )?,
    )))
}

// ============================================================================
// Validation
// ============================================================================

// ============================================================================
// Clean
// ============================================================================

/// Clean build artifacts for an Apple platform.
///
/// Entry-owning packaging keeps only the assembled products directory; the
/// Rust target dir is cleaned by the shared target-dir cache logic.
///
/// # Errors
/// Returns an error when the generated build directories cannot be removed.
pub async fn clean_apple(project: &Project) -> eyre::Result<()> {
    if project.apple_backend().is_none() {
        return Ok(()); // Nothing to clean if no backend configured
    }

    let project_path = project.backend_path::<AppleBackend>();
    for directory in [project_path.join("DerivedData"), project_path.join("build")] {
        if directory.exists() {
            fs::remove_dir_all(&directory).await?;
        }
    }

    Ok(())
}

// ============================================================================
// Package
// ============================================================================

/// Package an Apple app in entry-owning mode.
///
/// The `.app` bundle is assembled directly — the companion crate's
/// `waterui-apple-main` binary as the executable, resources copied in,
/// `actool` compiling the asset catalog, `codesign` signing — with no Xcode
/// project anywhere in the generated tree.
///
/// # Errors
/// Returns an error if the backend is missing, packaging prerequisites are
/// invalid, or bundle assembly/signing fails.
#[expect(
    clippy::too_many_lines,
    reason = "bundle assembly is one ordered sequence of packaging steps; splitting it would hide the order"
)]
pub async fn package_apple(
    project: &Project,
    platform: TargetPlatform,
    options: PackageOptions,
    built: &BuiltTarget,
) -> eyre::Result<Artifact> {
    let backend = project
        .apple_backend()
        .ok_or_else(|| eyre::eyre!("Apple backend must be configured"))?;
    // The identifier lands in `Info.plist` as `CFBundleIdentifier` and drives
    // codesign/provisioning below — reject an Apple-invalid one before any
    // asset staging or SDK work.
    let bundle_id = project
        .bundle_identifier()
        .apple_bundle_identifier()
        .map_err(|error| eyre::eyre!("{error}"))?;
    let triple = platform.triple();
    // The Apple companion's manifest feeds the declaration scan below —
    // render it before it is read.
    project.scaffold_apple_companion().await?;
    let browser_runtime_plan = project
        .browser_runtime_plan(platform, TargetBackend::Apple, &triple)
        .await?;
    // Crate-declared entitlements and `Info.plist` keys (collected from the
    // graph the companion compiles with) merged with `Water.toml
    // [apple.entitlements]` — a conflict fails before any bundle work.
    let mut apple_declarations = crate::assets::scan_apple_declarations(
        project,
        &project.apple_crate_path().join("Cargo.toml"),
        &apple_dependency_features(project, &browser_runtime_plan, &triple).await?,
    )
    .await?;
    apple_declarations.supply_app_values(project.manifest().app_values())?;

    let project_path = project.backend_path::<AppleBackend>();

    let configuration = if options.is_debug() {
        "Debug"
    } else {
        "Release"
    };
    let sdk_name = platform
        .sdk_name()
        .ok_or_else(|| eyre::eyre!("Platform {platform:?} is not an Apple platform"))?;
    let (_, deployment_target) = apple_deployment_target(project, platform).await?;

    let app_symbols = built.app_symbols().await?;
    if !widgets::declared_widgets(&app_symbols)?.is_empty() {
        apple_declarations.add_widget_app_group(&widgets::widget_app_group_id(&bundle_id))?;
    }
    let packet_tunnel = super::network_extension::declared_packet_tunnel(&app_symbols)?
        .map(|provider| {
            let bundle = super::network_extension::ProviderBundle::for_package(
                platform == TargetPlatform::MacOS,
                options.is_distribution(),
            );
            let group = widgets::widget_app_group_id(&bundle_id);
            // A system extension's Mach service must sit under a
            // team-prefixed App Group.
            let app_group = match bundle {
                super::network_extension::ProviderBundle::SystemExtension => {
                    let team = project
                        .manifest()
                        .signing()
                        .macos_distribution_team_id()
                        .ok_or_else(|| {
                            eyre::eyre!(
                                "the app declares a packet tunnel provider, which ships as a system extension in a Developer ID package, but `Water.toml` sets `team_id` in neither `[signing.apple]` nor `[signing.macos]`"
                            )
                        })?;
                    format!("{team}.{group}")
                }
                _ => group,
            };
            eyre::Ok((provider, bundle, app_group))
        })
        .transpose()?;
    if let Some((_, bundle, app_group)) = &packet_tunnel {
        apple_declarations.add_packet_tunnel_provider(
            super::network_extension::host_entitlements(*bundle, app_group),
            app_group,
        )?;
    }

    // Assets are staged into a scratch directory; the bundle copies them out
    // from there (`waterui_assets`, `fonts`) and `actool` compiles the asset
    // catalog (`WaterUIAssets.xcassets`).
    let staging_dir = project_path.join("DerivedData/AssetStaging");
    copy_assets_and_fonts(
        project,
        platform,
        &staging_dir,
        &project.apple_crate_path().join("Cargo.toml"),
        &app_symbols,
        options.uses_dev_server(),
        &built.features,
    )
    .await?;

    // Xcode used "Debug-iphonesimulator"-style product configuration names;
    // the same layout keeps `simctl`/`devicectl` installs pointed at a stable
    // location.
    let products_config = if sdk_name == "macosx" {
        configuration.to_string()
    } else {
        format!("{configuration}-{sdk_name}")
    };
    let products_dir = project_path
        .join("DerivedData")
        .join("Build/Products")
        .join(&products_config);
    let product_name = crate::apple::backend::apple_product_name(project)?.to_string();
    let app_path = products_dir.join(format!("{product_name}.app"));

    #[cfg(target_os = "macos")]
    if platform == TargetPlatform::MacOS {
        browser_runtime::remove_macos_app(&app_path.join("Contents")).await?;
        remove_cef_helper_apps(&app_path, &product_name).await?;
    }

    let ctx = AppleBackend::template_context(project).await?;
    let layout = app_bundle::AppleAppLayout::for_app(&app_path, sdk_name);

    // Packaging reads the variant-stable `deps/<name>-<marker>` link, not
    // the reported `executable`: the `<profile>/<name>` uplift is shared
    // between variants and a same-named build can re-uplift it once the
    // binary artifact lock is gone.
    let executable = &built
        .entry_binary
        .as_deref()
        .ok_or_else(|| {
            eyre::eyre!(
                "the build produced no `{APPLE_ENTRY_BINARY_NAME}` entry binary; package the result of `build_rust_lib`"
            )
        })?
        .artifact;
    let mut info_plist = app_bundle::apple_info_plist(
        &app_bundle::PlistApp::apple_backend(&ctx),
        project,
        platform,
        &deployment_target,
        &product_name,
        &bundle_id,
    );
    apple_declarations.merge_into_info_plist(&mut info_plist)?;

    app_bundle::assemble_app_bundle(
        project.host(),
        &layout,
        executable,
        &product_name,
        &staging_dir,
        &info_plist,
        &app_bundle::AppleSdkSpec::new(sdk_name, &deployment_target),
    )
    .await?;

    // The shared-runtime development linkage ships `libwaterui_dylib` and the
    // Rust standard library inside the bundle's Frameworks directory; a
    // statically linked package carries neither.
    let shared_runtime = if options.uses_shared_rust_runtime(&triple) {
        let bin_built = BuiltTarget {
            build_scripts: Vec::new(),
            features: built.features.clone(),
            profile_dir: built.profile_dir.clone(),
            artifact: layout.executable_file(&product_name),
            executable: Some(SharedExecutable::unlocked(
                layout.executable_file(&product_name),
            )),
            entry_binary: None,
            shared_runtime: built.shared_runtime.clone(),
            app_library: None,
            catalog_library: None,
            waterui_internal_library: None,
            waterui_ts_library: None,
            library_rlibs: Vec::new(),
            cef_helper: None,
            services: Vec::new(),
        };
        let libraries = RustDynamicLibraries::resolve(&bin_built, &triple, project).await?;
        libraries.stage(layout.frameworks_dir()).await?;
        let staged_runtime = libraries
            .stage_apple_canonical(layout.frameworks_dir())
            .await?;
        // Redirect the executable's recorded runtime dependency to the
        // canonical `@rpath` name of the staged Rust runtime.
        dynamic_runtime::retarget_module(
            project.host(),
            &layout.executable_file(&product_name),
            &staged_runtime,
        )
        .await?;
        dynamic_runtime::prepare_host_runtime(project.host(), &staged_runtime).await?;
        Some(libraries)
    } else {
        RustDynamicLibraries::remove_staged(layout.frameworks_dir(), &triple).await?;
        None
    };
    let _ = shared_runtime;

    #[cfg(target_os = "macos")]
    if platform == TargetPlatform::MacOS && browser_runtime_plan.requires_cef() {
        browser_runtime::stage_macos_app(
            project.host(),
            browser_runtime_plan,
            &built.profile_dir,
            &app_path.join("Contents"),
        )
        .await?;
        // Helper bundles wrap the helper `[[bin]]`, which the manifest
        // declares only when the application links the CEF engine crate —
        // chromium alone stages the runtime but builds no helper.
        if project.declares_cef_helper(&triple).await? {
            let main_binary = layout.executable_file(&product_name);
            let helper_binary = built
                .cef_helper
                .as_ref()
                .map(|helper| helper.artifact.as_path())
                .ok_or_else(|| {
                    eyre::eyre!("the project declares a CEF helper but the build produced none")
                })?;
            package_cef_helper_app(&app_path, &main_binary, helper_binary, &bundle_id).await?;
        }
    }

    // `#[widget]` declarations the app artifact carries compile into a
    // `WidgetKit` extension under `PlugIns/` — after the shared-runtime
    // libraries are staged (the extension links `libwaterui_app.dylib` in a
    // development build), before the app's signature seals the bundle.
    widgets::assemble_widget_extensions(
        project,
        platform,
        &triple,
        &layout,
        built,
        &options,
        project_path.as_path(),
        &deployment_target,
        &bundle_id,
        &product_name,
    )
    .await?;

    #[cfg(target_os = "macos")]
    if let Some((provider, bundle, app_group)) = &packet_tunnel {
        super::network_extension::assemble_packet_tunnel(
            &super::network_extension::HostApp {
                project,
                platform,
                triple: &triple,
                layout: &layout,
                built,
                options: &options,
                backend_root: project_path.as_path(),
                deployment_target: &deployment_target,
                bundle_id: &bundle_id,
                product_name: &product_name,
            },
            provider,
            *bundle,
            app_group,
        )
        .await?;
    }

    let project_entitlements =
        app_bundle::apple_project_entitlements_path(backend.scheme(), &project_path);
    app_bundle::sign_apple_app(
        &layout,
        platform,
        &options,
        &app_bundle::SigningFiles {
            project_entitlements: Some(&project_entitlements),
            scratch_root: &project_path,
            name: backend.scheme(),
        },
        project,
        &deployment_target,
        &apple_declarations,
    )
    .await?;

    Ok(Artifact::new(project.bundle_identifier(), app_path))
}

// ============================================================================
// Asset and Font Handling
// ============================================================================

/// Copy project assets and dependency fonts to the app resources directory.
/// `build_manifest` is the generated crate the bundle's executable builds
/// from, whose graph declares the fonts. `symbols` is the app library
/// artifact the target build produced, whose `waterui_meta_bundle_*`
/// statics declare the asset mounts.
pub(crate) async fn copy_assets_and_fonts(
    project: &Project,
    platform: TargetPlatform,
    dest_dir: &Path,
    build_manifest: &Path,
    symbols: &crate::artifact_symbols::ArtifactSymbols,
    dev_server: bool,
    features: &[String],
) -> eyre::Result<()> {
    // Stage project assets using platform-native conventions.
    let manifest =
        assets::stage_project_assets_for_apple(project, dest_dir, symbols, dev_server).await?;

    // Scan and resolve dependency fonts
    let font_declarations = assets::scan_fonts_with_features(
        project,
        build_manifest,
        &[platform.font_platform()],
        features,
    )
    .await?;
    let mut resolved_fonts = assets::resolve_fonts(project.host(), font_declarations).await?;
    resolved_fonts.extend(assets::scan_project_font_assets(&manifest)?);

    if !resolved_fonts.is_empty() {
        // Copy fonts to app resources; `waterui-apple` registers every font
        // file in the bundle at startup.
        let fonts_dest = dest_dir.join("fonts");
        assets::copy_fonts(&resolved_fonts, &fonts_dest).await?;

        info!("Copied {} fonts to Apple app", resolved_fonts.len());
    }

    Ok(())
}

// ============================================================================
// Platform Support Check
// ============================================================================

/// Check if a platform is supported by the Apple backend.
#[must_use]
pub const fn is_apple_platform(platform: TargetPlatform) -> bool {
    matches!(
        platform,
        TargetPlatform::MacOS
            | TargetPlatform::IOS
            | TargetPlatform::IOSSimulator
            | TargetPlatform::TvOS
            | TargetPlatform::TvOSSimulator
            | TargetPlatform::WatchOS
            | TargetPlatform::WatchOSSimulator
            | TargetPlatform::VisionOS
            | TargetPlatform::VisionOSSimulator
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second build over an unchanged artifact rewrites nothing: the
    /// staged dylib is rewritten in place — retargeted and canonicalised —
    /// so its bytes never match the source's again, and only the recorded
    /// preimage keeps the copy from recopying on every build (#2073).
    #[test]
    fn staged_source_record_gates_rewritten_dylib_staging() {
        let temporary = tempfile::tempdir().expect("tempdir");
        let output = temporary.path();
        let source = output.join("libffi-cargo.dylib");
        let dest = output.join("libffi.dylib");
        std::fs::write(&source, b"cargo artifact").expect("write the artifact");

        // Build 1: nothing recorded, so the caller copies, rewrites the
        // copy in place — a byte append standing in for install_name_tool —
        // and records the artifact the copy was made from.
        assert!(
            !smol::block_on(staged_source_current(&source, &dest)).expect("nothing is staged yet")
        );
        smol::block_on(copy_file(&source, &dest)).expect("copy the artifact");
        let mut bytes = std::fs::read(&dest).expect("read the copy");
        bytes.extend_from_slice(b" retargeted");
        std::fs::write(&dest, bytes).expect("rewrite the copy");
        smol::block_on(record_staged_source(&source, &dest)).expect("record the processed source");
        let staged = std::fs::read(&dest).expect("read the staged dylib");
        assert_eq!(staged, b"cargo artifact retargeted");

        // Build 2: the copy's bytes no longer match the artifact's, but the
        // record still names it — the dylib is already this artifact's
        // post-processed form, so the caller skips the copy.
        assert!(
            smol::block_on(staged_source_current(&source, &dest))
                .expect("the record gates the second build")
        );
        assert_eq!(std::fs::read(&dest).expect("read the staged dylib"), staged);

        // A rebuilt artifact — every Cargo write carries a new mtime —
        // restages, byte length aside.
        std::fs::write(&source, b"cargo artifact").expect("rewrite the artifact");
        filetime::set_file_mtime(
            &source,
            filetime::FileTime::from_unix_time(1_800_000_000, 0),
        )
        .expect("stamp the rebuilt artifact's mtime");
        assert!(
            !smol::block_on(staged_source_current(&source, &dest))
                .expect("a rebuilt source restages")
        );
    }
}
