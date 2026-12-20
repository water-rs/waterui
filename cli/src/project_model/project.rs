//! Project management and build utilities for `WaterUI` CLI.

pub use super::platforms::{PlatformConfig, PlatformName, resolve_backend};

use std::fmt::Write as _;
use std::slice;

use cargo_toml::Manifest as CargoManifest;
use eyre::WrapErr as _;
use futures_util::future::{BoxFuture, Shared, try_join3};
use futures_util::stream::{self, StreamExt as _};
use futures_util::{FutureExt as _, TryFutureExt as _};
use target_lexicon::Triple;
use tracing::info;

use super::facts::{Fact, Facts, Scope};
use super::skill::SkillTarget;
use crate::apple_targets::{AppleConfig, AppleDeploymentTargets};
use crate::build::{BuildProgress, RustLinkage};
use crate::framework::{
    CheckoutMember, FrameworkChannel, ResolvedFramework, local_checkout_members,
    validate_resolved_cli,
};
use crate::toolchain::{Host, git};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenMode {
    Full,
    Build,
    PreviewBuild,
}

/// The managed native backends [`Project::open`] initialises.
///
/// A project delegates its Apple project to the CLI, which scaffolds it
/// into the build cache when the project is opened. Each
/// scaffold costs time and leaves a generated project behind, so a command
/// declares the platforms it is about to act on and only their backends are
/// initialised. The other managed backends (GTK4, hydrolysis, `WinUI`) are
/// generated on demand by the command that runs them and are not part of
/// this selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ManagedBackends {
    apple: bool,
}

impl ManagedBackends {
    /// No managed native backend.
    pub const NONE: Self = Self { apple: false };

    /// Every managed native backend, for commands that act on all of them.
    pub const ALL: Self = Self { apple: true };

    /// The managed backend `platform` builds with: Apple for the Apple
    /// platforms, none for the rest.
    #[must_use]
    pub const fn for_platform(platform: TargetPlatform) -> Self {
        Self {
            apple: crate::apple::platform::is_apple_platform(platform),
        }
    }

    /// The managed backend a command acting on `platform` with `backend`
    /// opens. Hydrolysis on Android and iOS builds from its own generated
    /// launcher crate, so it opens no managed native backend; every other
    /// pair opens what `platform` builds with.
    #[must_use]
    pub const fn for_target(platform: TargetPlatform, backend: TargetBackend) -> Self {
        match (platform, backend) {
            (
                TargetPlatform::Android | TargetPlatform::IOS | TargetPlatform::IOSSimulator,
                TargetBackend::Hydrolysis,
            ) => Self::NONE,
            _ => Self::for_platform(platform),
        }
    }

    /// The union of [`Self::for_platform`] over `platforms`.
    #[must_use]
    pub fn for_platforms(platforms: &[TargetPlatform]) -> Self {
        platforms.iter().fold(Self::NONE, |selected, platform| {
            selected.union(Self::for_platform(*platform))
        })
    }

    /// The managed backend `backend` itself is, if it is one: Apple.
    #[must_use]
    pub const fn for_backend(backend: TargetBackend) -> Self {
        Self {
            apple: matches!(backend, TargetBackend::Apple),
        }
    }

    #[must_use]
    const fn union(self, other: Self) -> Self {
        Self {
            apple: self.apple || other.apple,
        }
    }

    /// Whether the Apple backend is selected.
    #[must_use]
    pub const fn apple(self) -> bool {
        self.apple
    }
}

/// What `cargo metadata` reports about the tree a project builds in.
///
/// Resolved once per [`Project`] and shared by everything that needs it, so
/// one `cargo metadata` run serves the target directory, the lockfile, and
/// the package spec every `cargo tree` evaluation roots at.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CargoLayout {
    target_dir: PathBuf,
    /// Root of the Cargo workspace the project belongs to — the project itself
    /// when it is not a workspace member. This is where its `Cargo.lock` lives.
    workspace_root: PathBuf,
    /// The application package's resolved id — the `--package` spec every
    /// `cargo tree` evaluation passes so the application crate, not the
    /// workspace root, roots the printed graph.
    root_package_id: String,
    /// The application package's resolved `[package] version`, workspace
    /// inheritance already applied by Cargo.
    root_package_version: String,
    /// The application package's `[package] authors`, `license` and
    /// `description`, which distribution packages carry.
    root_package_distribution: DistributionMetadata,
}

/// The `[package]` fields a distribution package (deb, rpm, MSIX) carries.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DistributionMetadata {
    /// `[package] authors`.
    pub authors: Vec<String>,
    /// `[package] license`.
    pub license: Option<String>,
    /// `[package] description`.
    pub description: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum CargoResolution {
    Local,
    Locked,
    Update,
}

/// The triples the managed Apple companion compiles for — the serving set
/// of its shared `[profile]` package-override table.
fn apple_companion_targets() -> Vec<Triple> {
    crate::platform::apple_target_triples()
}

fn cargo_layout_resolution(
    facts: &Facts,
    current_dir: &Path,
    framework: Option<ResolvedFramework>,
    local: bool,
) -> Shared<BoxFuture<'static, Result<CargoLayout, String>>> {
    let facts = facts.clone();
    let current_dir = current_dir.to_path_buf();
    let mode = if local {
        CargoResolution::Local
    } else if framework.is_some() {
        CargoResolution::Locked
    } else {
        CargoResolution::Update
    };
    // A draft can be discarded without ever needing its layout. Starting Cargo
    // here would race rollback for the project directory on Windows.
    async move {
        facts
            .answer(&CargoLayoutFact {
                current_dir,
                mode,
                framework,
            })
            .await
            .map(|layout| layout.as_ref().clone())
            .map_err(|error: eyre::Report| error.to_string())
    }
    .boxed()
    .shared()
}

/// The generated-manifest section a graph answer is written to, named in
/// a disagreement error so the message says which section cannot express
/// the per-target difference — and, through `remedy`, how a manifest that
/// legitimately needs one can express it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GraphSection {
    /// The generated manifest the section is written into.
    pub manifest: &'static str,
    /// The table the answer is written under — a `cfg(...)` key or the
    /// consumer that carries the answer.
    pub table: &'static str,
    /// How a manifest that needs different answers per target expresses
    /// the split — named per section because not every split axis can
    /// fix every disagreement: a gnu/musl difference is a `target_env`
    /// split, not a `target_os` one, and a feature list shared by every
    /// ABI's build cannot be split at all.
    pub remedy: &'static str,
}

/// Represents a `WaterUI` project with its manifest and crate information.
#[derive(Debug, Clone)]
pub struct Project {
    host: Host,
    root: PathBuf,
    manifest: Manifest,
    crate_name: CrateName,
    cargo_layout: Shared<BoxFuture<'static, Result<CargoLayout, String>>>,
    /// The Cargo and toolchain facts this project's commands ask —
    /// `cargo metadata`, `cargo tree`, the selected toolchain — answered
    /// once per invocation and replayed across invocations while their
    /// inputs are unchanged.
    facts: Facts,
    /// The bound [`Self::CARGO_RESOLVE_PERMITS`] states, shared by every
    /// resolution this project's cached answers drive.
    cargo_resolve_permits: Arc<async_lock::Semaphore>,
    /// The framework selection, resolved once per project and shared by
    /// every backend, scaffold and asset scan this project drives.
    framework: Arc<async_lock::OnceCell<Result<ResolvedFramework, String>>>,
    managed_backends_root: PathBuf,
    /// The runtime backends this open generated — project-owned state, never
    /// persisted. Persisted backend-facing configuration lives in the
    /// manifest's typed tables (`[hydrolysis]`).
    backends: Backends,
    /// The canonical local backend sources the manifest's `waterui_path`
    /// checkout supplies, resolved before any template or backend
    /// generation ran — a malformed slot already failed the open.
    local_sources: crate::templates::LocalBackendSources,
    /// Whether this project was opened from an on-disk `Water.toml` manifest
    /// (`false` for library crates opened directly for preview builds).
    has_water_manifest: bool,
    /// Whether the crate exposes a top-level `app(env)` composition root.
    has_app_entry: bool,
}

impl Project {
    /// Select or update a framework channel and persist its exact dependency selection.
    /// `rev` pins `dev` to an exact commit of the branch's history; the
    /// certified channels reject it.
    ///
    /// When `path` is a member of a Cargo workspace or a Cargo workspace root
    /// containing `WaterUI` members, `[workspace.dependencies]`, `[patch]`, and
    /// `Cargo.lock` are updated at the workspace root while every `WaterUI`
    /// member in the workspace stays pinned to the same certified revision.
    ///
    /// # Errors
    /// Returns an error when resolution, workspace discovery, manifest updates,
    /// or dependency verification fails.
    pub async fn select_channel(
        host: &Host,
        path: impl AsRef<Path>,
        channel: FrameworkChannel,
        rev: Option<&str>,
    ) -> eyre::Result<Self> {
        let (framework, lockfile) = ResolvedFramework::resolve(host, channel, rev).await?;
        Self::apply_resolved_channel(host, path, framework, lockfile).await
    }

    /// Inspect the active framework channel manifest for `path`.
    ///
    /// When `path` directly contains `Water.toml`, that manifest is opened as
    /// is. When `path` is a Cargo workspace root without a root `Water.toml`,
    /// every `WaterUI` member in the workspace is inspected and must agree on its
    /// framework selection.
    ///
    /// # Errors
    /// Returns an error when no `Water.toml` can be located, workspace metadata
    /// fails, or `WaterUI` members in the workspace record conflicting selections.
    pub async fn inspect_channel_manifest(
        host: &Host,
        path: impl AsRef<Path>,
    ) -> eyre::Result<Manifest> {
        let path = path.as_ref();
        let direct_water = path.join("Water.toml");
        if smol::fs::metadata(&direct_water).await.is_ok() {
            return Manifest::open(direct_water).await.map_err(Into::into);
        }
        let layout = resolve_channel_workspace(host, path).await?;
        let (_, manifest) = inspect_workspace_channel_manifest(&layout).await?;
        Ok(manifest)
    }

    pub(in crate::project_model) async fn resolve_skill_target(
        host: &Host,
        path: &Path,
    ) -> eyre::Result<(SkillTarget, ResolvedFramework)> {
        let direct_water = path.join("Water.toml");
        let (target, manifest_dir, manifest) = if smol::fs::metadata(&direct_water).await.is_ok() {
            let project_root = canonicalize_dir(path).await?;
            let manifest = Manifest::open(project_root.join("Water.toml")).await?;
            (
                SkillTarget::Project(project_root.clone()),
                project_root,
                manifest,
            )
        } else {
            let layout = resolve_channel_workspace(host, path).await?;
            let (member_dir, manifest) = inspect_workspace_channel_manifest(&layout).await?;
            (
                SkillTarget::Workspace(layout.workspace_root),
                member_dir,
                manifest,
            )
        };
        let framework = resolve_manifest_framework(host, &manifest, &manifest_dir).await?;
        Ok((target, framework))
    }

    pub(crate) async fn apply_resolved_channel(
        host: &Host,
        path: impl AsRef<Path>,
        framework: ResolvedFramework,
        lockfile: Option<Vec<u8>>,
    ) -> eyre::Result<Self> {
        let layout = resolve_channel_workspace(host, path.as_ref()).await?;
        let mut waterui_states = Vec::with_capacity(layout.waterui_members.len());
        let mut workspace_previous_patches = cargo_toml::PatchSet::new();
        for member in &layout.waterui_members {
            let water_path = member.join("Water.toml");
            let water: toml_edit::DocumentMut =
                smol::fs::read_to_string(&water_path).await?.parse()?;
            let previous = Manifest::parse(&water.to_string())?;
            let mut member_previous_patches = templates::project_patches(member, &previous)?;
            extend_patch_set(&mut member_previous_patches, previous.waterui_patches());
            extend_patch_set(&mut workspace_previous_patches, &member_previous_patches);
            waterui_states.push(WateruiMemberChannelState {
                dir: member.clone(),
                water_path,
                water,
                previous,
                previous_patches: member_previous_patches,
            });
        }

        let mut updates = Vec::new();
        let root_cargo_path = layout.workspace_root.join("Cargo.toml");
        let mut root_cargo: toml_edit::DocumentMut =
            smol::fs::read_to_string(&root_cargo_path).await?.parse()?;
        if layout.is_workspace {
            framework
                .update_workspace_root_manifest(&mut root_cargo, &workspace_previous_patches)?;
        } else {
            framework.update_manifest(&mut root_cargo, &workspace_previous_patches)?;
        }
        updates.push((root_cargo_path, root_cargo.to_string().into_bytes()));

        if layout.is_workspace {
            let empty_patches = cargo_toml::PatchSet::new();
            for member in &layout.all_members {
                if member == &layout.workspace_root {
                    continue;
                }
                let member_cargo_path = member.join("Cargo.toml");
                let original_text = smol::fs::read_to_string(&member_cargo_path).await?;
                let mut member_cargo: toml_edit::DocumentMut = original_text.parse()?;
                let member_previous_patches = waterui_states
                    .iter()
                    .find(|state| &state.dir == member)
                    .map_or(&empty_patches, |state| &state.previous_patches);
                framework
                    .update_workspace_member_manifest(&mut member_cargo, member_previous_patches)?;
                let updated_text = member_cargo.to_string();
                if updated_text != original_text {
                    updates.push((member_cargo_path, updated_text.into_bytes()));
                }
            }
        }

        let framework_table = toml_edit::ser::to_document(&framework)?.into_table();
        for state in &mut waterui_states {
            state.water.remove("waterui_path");
            state.water.remove(WATERUI_PATCHES_KEY);
            state.water["framework"] = toml_edit::Item::Table(framework_table.clone());
            updates.push((
                state.water_path.clone(),
                state.water.to_string().into_bytes(),
            ));
            if let Some(lockfile) = &lockfile {
                updates.push((state.dir.join("Water.lock"), lockfile.clone()));
            }
        }
        if let Some(lockfile) = lockfile {
            updates.push((
                layout.workspace_root.join("Cargo.lock"),
                framework.cargo_lock(&lockfile)?.to_string().into_bytes(),
            ));
        }

        let updates: Vec<_> = updates
            .into_iter()
            .map(|(file, contents)| (file, Some(contents)))
            .collect();
        let config_members: Vec<_> = waterui_states
            .iter()
            .map(|state| {
                (
                    state.dir.as_path(),
                    state.previous.apple().deployment_targets(),
                )
            })
            .collect();
        apply_channel_selection_in_workspace(
            host,
            &layout.workspace_root,
            &layout.primary_member,
            framework,
            &config_members,
            updates,
        )
        .await?;
        Self::open_for_preview_build(host, &layout.primary_member)
            .await
            .map_err(Into::into)
    }

    /// Run the `WaterUI` project on the specified device.
    ///
    /// This method handles building, packaging, and running the project.
    ///
    /// # Arguments
    /// - `backend`: The backend to use for building and packaging
    /// - `platform`: The target platform to build for
    /// - `device`: The device to run on
    ///
    /// # Errors
    /// - If any step in the build, package, or run process fails.
    pub async fn run<B: Backend, D: Device>(
        &self,
        backend: &B,
        platform: TargetPlatform,
        device: D,
    ) -> Result<Running, FailToRun> {
        self.run_with_options(backend, platform, device, RunOptions::new(), None)
            .await
    }

    /// Run the `WaterUI` project with explicit run options.
    ///
    /// This allows callers (like preview) to inject extra environment variables.
    /// `progress`, when given, receives cargo compile events from both the
    /// library build and the packaging pass's asset-manifest compile.
    ///
    /// # Errors
    /// Returns an error if building, packaging, or launching the app fails.
    pub async fn run_with_options<B: Backend, D: Device>(
        &self,
        backend: &B,
        platform: TargetPlatform,
        device: D,
        run_options: RunOptions,
        progress: Option<BuildProgress>,
    ) -> Result<Running, FailToRun> {
        let mut build_options = BuildOptions::development(BuildProfile::Debug);
        if let Some(progress) = &progress {
            build_options = build_options.with_progress(progress.clone());
        }
        // Build rust library for the target platform
        let built = backend
            .build(self, platform, build_options)
            .await
            .map_err(FailToRun::Build)?;

        let mut package_options = PackageOptions::development();
        if let Some(progress) = progress {
            package_options = package_options.with_progress(progress);
        }
        // A physical-device package must be provisioned for the exact
        // device it will install on — the device reports its UDID.
        if let Some(udid) = device.device_udid() {
            package_options = package_options.with_device_udid(Some(udid.to_string()));
        }
        // Package the build artifacts for the target platform
        let artifact = backend
            .package(self, platform, package_options, &built)
            .await
            .map_err(FailToRun::Package)?;

        self.run_packaged(device, artifact, run_options).await
    }

    async fn run_packaged<D: Device>(
        &self,
        device: D,
        artifact: Artifact,
        run_options: RunOptions,
    ) -> Result<Running, FailToRun> {
        info!("Running on device");

        let running = device.run(self.host(), artifact, run_options).await?;
        Ok(running)
    }

    /// Get the root path of the project.
    ///
    /// Same as the directory containing `Water.toml`.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The host the project was opened on — the machine its toolchain
    /// probes, builds, and launches run against.
    #[must_use]
    pub const fn host(&self) -> &Host {
        &self.host
    }

    /// A project whose spawned tools echo their captured output to the
    /// terminal — [`Host::with_std_output`] applied to the host this
    /// project was opened with, for the commands the user is watching.
    #[must_use]
    pub fn with_std_output(&self, enabled: bool) -> Self {
        let mut project = self.clone();
        project.host = project.host.with_std_output(enabled);
        project
    }

    /// Get the target directory for Rust build artifacts.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo metadata cannot resolve the target directory.
    pub async fn target_dir(&self) -> eyre::Result<PathBuf> {
        Ok(self.cargo_layout().await?.target_dir)
    }

    /// The lockfile the application builds against.
    ///
    /// The workspace `Cargo.lock` when the project is a workspace member,
    /// otherwise the project's own. It need not exist yet: a project that has
    /// never been resolved has none.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo metadata cannot resolve the workspace.
    pub async fn lockfile_path(&self) -> eyre::Result<PathBuf> {
        Ok(self.cargo_layout().await?.workspace_root.join("Cargo.lock"))
    }

    /// The application crate's `[package] version` as Cargo resolves it —
    /// a workspace-inherited `version.workspace = true` included.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo metadata cannot resolve the package.
    pub(crate) async fn crate_version(&self) -> eyre::Result<String> {
        Ok(self.cargo_layout().await?.root_package_version)
    }

    /// The application crate's `[package]` fields a distribution package
    /// carries, as Cargo resolves them.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo metadata cannot resolve the package.
    pub(crate) async fn distribution_metadata(&self) -> eyre::Result<DistributionMetadata> {
        Ok(self.cargo_layout().await?.root_package_distribution)
    }

    async fn cargo_layout(&self) -> eyre::Result<CargoLayout> {
        self.cargo_layout
            .clone()
            .await
            .map_err(|error| eyre::eyre!(error))
    }

    /// Resolve the Cargo target directory every generated backend crate builds into.
    ///
    /// The directory is shared by every project on the machine — one
    /// `~/.water/build_cache/target` subtree — because Cargo already keys each
    /// compiled unit by target triple, resolved features, and profile: a second
    /// project's build reuses the dependency graph the first one compiled
    /// instead of cold-building it, the way stow-equipped machines behave.
    /// The shared root sits beside the per-project managed containers rather
    /// than inside one: generated backend sources are deleted and regenerated
    /// whenever the CLI's scaffold templates change, while compiled artifacts
    /// do not become stale for that reason — keeping them together meant one
    /// CLI upgrade discarded the compiled dependency graph of every project on
    /// the machine.
    ///
    /// One directory serves every backend, platform, and feature set of a
    /// linkage: switching backends only rebuilds the units the two graphs do
    /// not share — measured on an example app, over 80% of the Apple graph
    /// resolves identically to the Hydrolysis graph and is reused as-is.
    /// Builds must therefore agree on everything Cargo hashes into every unit —
    /// pass an explicit `--target` and keep final-artifact link flags out of
    /// `RUSTFLAGS` (see `RustBuild::with_final_rustc_arg`) — or two variants
    /// sharing this directory re-fingerprint each other's entire dependency
    /// graph on every switch.
    ///
    /// Linkage is the one axis Cargo cannot separate: shared-runtime development
    /// builds carry `-Cprefer-dynamic -Crpath` in `RUSTFLAGS` and static packaging
    /// builds carry none, so each linkage keeps its own directory instead of the two
    /// variants invalidating each other whenever a developer alternates `water run`
    /// and `water package`.
    ///
    /// Explicit Cargo target-directory environment overrides use Cargo's resolved
    /// directory directly for compilation and artifact lookup. Without an override,
    /// each linkage retains its managed shared cache.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo metadata or the shared cache cannot be resolved.
    pub async fn water_target_dir(&self, linkage: RustLinkage) -> eyre::Result<PathBuf> {
        if self.host().env("CARGO_TARGET_DIR").is_some()
            || self.host().env("CARGO_BUILD_TARGET_DIR").is_some()
        {
            return self.target_dir().await;
        }
        let variant = match linkage {
            RustLinkage::SharedRuntime => "shared",
            RustLinkage::Static => "static",
        };
        Ok(crate::water_dir::shared_target_dir(self.host())
            .await?
            .join(variant))
    }

    /// Get the runtime backends configured for the project.
    #[must_use]
    pub const fn backends(&self) -> &Backends {
        &self.backends
    }

    /// Get the crate name of the project.
    #[must_use]
    pub const fn crate_name(&self) -> &CrateName {
        &self.crate_name
    }

    /// Get configured or default Apple companion crate name.
    ///
    /// The default is tagged with this project's root — see
    /// [`generated_crate_name`]; an explicit `[crates]` override is verbatim.
    #[must_use]
    pub fn apple_crate_name(&self) -> CrateName {
        self.app_crate_overrides()
            .and_then(|crates| crates.apple.clone())
            .unwrap_or_else(|| generated_crate_name(&self.crate_name, "apple", &self.root))
    }

    /// Get the generated Apple in-process preview runner binary's crate name.
    #[must_use]
    pub fn apple_preview_crate_name(&self) -> CrateName {
        generated_crate_name(&self.crate_name, "apple-preview", &self.root)
    }

    /// Get the generated Apple in-process preview payload `cdylib` crate name.
    #[must_use]
    pub fn apple_preview_payload_crate_name(&self) -> CrateName {
        generated_crate_name(&self.crate_name, "apple-preview-payload", &self.root)
    }

    /// Get the generated Apple preview shared `waterui-apple` runtime `dylib`
    /// crate name (emitted when the application crate depends directly on
    /// `waterui-apple` or when semantic preview tests link `PreviewSession`
    /// across the `runner`/`payload` boundary).
    #[must_use]
    pub fn apple_preview_runtime_crate_name(&self) -> CrateName {
        generated_crate_name(&self.crate_name, "apple-preview-runtime", &self.root)
    }

    /// Get the generated preview binary crate name for a metadata-declared backend.
    #[must_use]
    pub fn generic_preview_crate_name(&self, backend: &str) -> CrateName {
        let suffix = format!("{backend}-preview");
        generated_crate_name(&self.crate_name, &suffix, &self.root)
    }

    /// Get configured or default GTK backend crate name.
    #[must_use]
    pub fn gtk_backend_crate_name(&self) -> CrateName {
        self.app_crate_overrides()
            .and_then(|crates| crates.gtk.clone())
            .unwrap_or_else(|| generated_crate_name(&self.crate_name, "gtk4", &self.root))
    }

    /// Get configured or default hydrolysis backend crate name.
    #[must_use]
    pub fn hydrolysis_backend_crate_name(&self) -> CrateName {
        self.app_crate_overrides()
            .and_then(|crates| crates.hydrolysis.clone())
            .unwrap_or_else(|| generated_crate_name(&self.crate_name, "hydrolysis", &self.root))
    }

    /// Get configured or default `WinUI` backend crate name.
    #[must_use]
    pub fn winui_backend_crate_name(&self) -> CrateName {
        self.app_crate_overrides()
            .and_then(|crates| crates.winui.clone())
            .unwrap_or_else(|| generated_crate_name(&self.crate_name, "winui", &self.root))
    }

    /// Get the crate name of the generated experimental TUI launcher.
    #[must_use]
    pub fn tui_backend_crate_name(&self) -> CrateName {
        generated_crate_name(&self.crate_name, "tui", &self.root)
    }

    /// The executable name a packaged backend binary ships under: the
    /// configured `[crates]` override verbatim, or `<crate>-<suffix>` when
    /// the crate is generated.
    ///
    /// [`generated_crate_name`]'s project-root tag exists to keep a shared
    /// Cargo target directory unambiguous; it is internal to the build and
    /// must never name a shipped executable.
    fn shipped_backend_binary_name(
        &self,
        suffix: &str,
        configured: Option<&CrateName>,
    ) -> CrateName {
        configured
            .cloned()
            .unwrap_or_else(|| self.crate_name.with_suffix(suffix))
    }

    /// The executable name the packaged GTK4 binary ships under.
    #[must_use]
    pub fn gtk4_binary_name(&self) -> CrateName {
        self.shipped_backend_binary_name(
            "gtk4",
            self.app_crate_overrides()
                .and_then(|crates| crates.gtk.as_ref()),
        )
    }

    /// The executable name the packaged hydrolysis binary ships under.
    #[must_use]
    pub fn hydrolysis_binary_name(&self) -> CrateName {
        self.shipped_backend_binary_name(
            "hydrolysis",
            self.app_crate_overrides()
                .and_then(|crates| crates.hydrolysis.as_ref()),
        )
    }

    /// The executable name the packaged `WinUI` binary ships under.
    #[must_use]
    pub fn winui_binary_name(&self) -> CrateName {
        self.shipped_backend_binary_name(
            "winui",
            self.app_crate_overrides()
                .and_then(|crates| crates.winui.as_ref()),
        )
    }

    /// Get the Apple backend if this open generated one.
    #[must_use]
    pub const fn apple_backend(&self) -> Option<&AppleBackend> {
        self.backends.apple()
    }

    /// Get the full path to a generated backend directory in the managed
    /// build cache.
    #[must_use]
    pub fn backend_path<B: Backend>(&self) -> PathBuf {
        self.managed_backends_root.join(B::DEFAULT_PATH)
    }

    /// Get the full path to the managed native Apple companion crate.
    #[must_use]
    pub fn apple_crate_path(&self) -> PathBuf {
        Self::apple_crate_path_in(&self.managed_backends_root)
    }

    /// Locate the Apple companion workspace before its project is scaffolded.
    #[must_use]
    pub(crate) fn apple_crate_path_in(managed_backends_root: &Path) -> PathBuf {
        managed_backends_root.join("apple-companion")
    }

    /// Out-of-tree directory where generated TypeScript `.d.ts` declarations
    /// (`waterui` module + per-mount `Props`) are written for `tsconfig.json`
    /// `paths` resolution.
    #[must_use]
    pub fn ts_declarations_dir(&self) -> PathBuf {
        self.managed_backends_root.join("ts_types")
    }

    /// The directory a project's fact records live in. It is inside the
    /// managed build cache, so the version wipe, garbage collection and
    /// `water clean` that remove the cache remove the records with it.
    fn facts_dir(managed_backends_root: &Path) -> PathBuf {
        managed_backends_root.join("facts")
    }

    /// The Cargo and toolchain facts of this project.
    pub(crate) const fn facts(&self) -> &Facts {
        &self.facts
    }

    /// Get the full path to the managed Apple in-process preview package.
    ///
    /// It sits next to the Apple companion crate: the two share one
    /// dependency-table function so the preview binary resolves the same
    /// `waterui` and `libwaterui_dylib` build `water run` produces.
    #[must_use]
    pub fn apple_preview_crate_path(&self) -> PathBuf {
        self.managed_backends_root.join("apple-preview")
    }

    /// Get the full path to a metadata-declared preview backend's generated package.
    #[must_use]
    pub fn generic_preview_crate_path(&self, backend: &str) -> PathBuf {
        self.managed_backends_root.join("preview").join(backend)
    }

    /// The canonical local backend sources the `waterui_path` checkout
    /// supplies, resolved at open — empty means the pinned remote sources.
    #[must_use]
    pub const fn local_sources(&self) -> &crate::templates::LocalBackendSources {
        &self.local_sources
    }

    /// Get the manifest of the project.
    #[must_use]
    pub const fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Return a copy whose in-memory manifest carries `theme` as its Hydrolysis
    /// widget-theme selection, without writing `Water.toml`.
    ///
    /// Command-line overrides apply before the managed backend is generated;
    /// the project's manifest on disk remains the persistent default.
    #[must_use]
    pub fn with_hydrolysis_theme(mut self, theme: crate::backend::HydrolysisTheme) -> Self {
        self.manifest.set_hydrolysis_theme(theme);
        self
    }

    /// The framework this project resolves generated code against — the
    /// channel selection `Water.toml` records, or the checkout `waterui_path`
    /// names.
    ///
    /// The selection is a function of the manifest and the checkout it
    /// names, so it is resolved once per project and every caller reads that
    /// one answer: a build never observes the resolution disagree with
    /// itself, and no layer pays for it twice.
    ///
    /// # Errors
    ///
    /// Returns an error when the manifest records no framework source, its
    /// saved selection is invalid, or the local checkout's framework facts
    /// cannot be read.
    pub async fn resolved_framework(&self) -> eyre::Result<&ResolvedFramework> {
        let framework = self
            .framework
            .get_or_init(|| async {
                tracing::debug!(
                    root = %self.root.display(),
                    "resolving the project's framework selection"
                );
                ResolvedFramework::for_manifest(&self.facts, self.manifest(), &self.root)
                    .await
                    .map_err(|error| format!("{error:#}"))
            })
            .await;
        match framework {
            Ok(framework) => Ok(framework),
            Err(error) => Err(eyre::eyre!(error.clone())),
        }
    }

    /// Assert the selected framework channel distributes every scaffold
    /// package `backend` links — the git-pinned experimental set `stable`
    /// withholds. Runs before the backend writes a file, so a withheld
    /// package fails the init with the channel fix rather than partway
    /// through the generated tree.
    ///
    /// # Errors
    ///
    /// Returns an error naming the withheld package and the channel fix.
    pub async fn require_distributable_backend(
        &self,
        backend: TargetBackend,
    ) -> Result<(), crate::backend::FailToInitBackend> {
        let packages = backend.scaffold_packages();
        if packages.is_empty() {
            return Ok(());
        }
        let framework = self
            .resolved_framework()
            .await
            .map_err(crate::backend::FailToInitBackend::Config)?;
        for package in packages {
            framework
                .require_distributable(package)
                .map_err(crate::backend::FailToInitBackend::Config)?;
        }
        Ok(())
    }

    /// `cargo tree` evaluations issued to answer one generated-manifest
    /// question run concurrently up to this bound — the serving sets a
    /// render resolves hold a dozen-plus triples on a cold cache, and an
    /// unbounded fan-out would race Cargo's own lockfile and the machine's
    /// I/O.
    const TARGET_GRAPH_CONCURRENCY: usize = 8;

    /// Cargo resolutions across the whole project run under this many
    /// permits — the bound is global to the `Project`, not per call, so a
    /// backend render's dozen-plus `cargo tree`/`cargo metadata` probes
    /// cannot all contend on Cargo's package-cache and lockfile lock and
    /// on the machine's I/O at once.
    const CARGO_RESOLVE_PERMITS: usize = 8;

    /// The parsed `cargo tree --edges <edges>` evaluation for `targets` —
    /// one triple, or a serving set evaluated as one invocation. The
    /// evaluation is a [`Fact`]: answered once per invocation and replayed
    /// from its record while every input it resolved from observes the
    /// same, so a target's answer is never served to another target set.
    async fn cached_tree_answer<T>(
        &self,
        edges: &'static str,
        targets: &[Triple],
        parse: fn(&str) -> eyre::Result<T>,
    ) -> eyre::Result<T> {
        let mut targets = targets.to_vec();
        targets.sort_unstable_by_key(ToString::to_string);
        targets.dedup();
        let layout = self
            .cargo_layout
            .clone()
            .await
            .map_err(|error| eyre::eyre!(error))?;
        let fact = CargoTree {
            project_root: self.root.clone(),
            package: layout.root_package_id,
            lockfile: layout.workspace_root.join("Cargo.lock"),
            edges,
            targets,
            permits: Arc::clone(&self.cargo_resolve_permits),
        };
        parse(&self.facts.answer(&fact).await?)
    }

    /// The resolved `{p}` entries of the application's normal-edge
    /// dependency graph for `target` — every printed occurrence, keyed by
    /// package name.
    async fn linked_packages(&self, target: &Triple) -> eyre::Result<LinkedPackages> {
        self.cached_tree_answer("normal", std::slice::from_ref(target), |tree| {
            Ok(linked_packages_from_tree(tree))
        })
        .await
    }

    /// The feature names enabled across the application's normal-edge
    /// dependency graph for `target`.
    ///
    /// Resolved from `cargo tree --edges normal --format "{p}\t{f}"` rather
    /// than `--edges features`: Cargo's forward `--edges features` traversal
    /// starts at the root package node and omits features activated only
    /// through the root package's own `[features] default = [...]`.
    async fn enabled_features(&self, target: &Triple) -> eyre::Result<BTreeSet<String>> {
        self.cached_tree_answer("normal", slice::from_ref(target), |tree| {
            Ok(enabled_features_from_tree(tree))
        })
        .await
    }

    /// Every package's enabled features in `build_manifest`'s resolved
    /// graph for `target` — `cargo metadata --filter-platform <triple>`,
    /// a [`Fact`] per manifest and triple, so a build's ABI-by-ABI feature
    /// checks share one resolve each and an answer resolved for one
    /// target is never served to another. Packages whose names repeat in
    /// the graph merge their resolved feature sets, the question asked of
    /// this map always being "is package X's feature Y enabled".
    ///
    /// # Errors
    ///
    /// Returns an error when `cargo metadata` cannot resolve the manifest.
    pub(crate) async fn generated_manifest_features(
        &self,
        build_manifest: &Path,
        target: &Triple,
        features: &[String],
    ) -> eyre::Result<Arc<ResolvedManifestFeatures>> {
        self.facts
            .answer(&ManifestFeatures {
                manifest: build_manifest.to_path_buf(),
                target: target.to_string(),
                features: features.to_vec(),
                permits: Arc::clone(&self.cargo_resolve_permits),
            })
            .await
    }

    /// The one answer `query` gives for every build target `targets`
    /// names, each resolved through its own `cargo tree --target`
    /// evaluation — concurrently, bounded by
    /// [`Self::TARGET_GRAPH_CONCURRENCY`].
    ///
    /// `targets` is the serving set of the generated-manifest section
    /// `section` names: the answer is written once and must hold for every
    /// triple the section compiles for, so it has to agree across the set.
    /// A query that answers differently for two triples fails naming the
    /// manifest and table, every triple grouped by the answer it
    /// resolved, and the remedy — the manifest cannot express a per-target
    /// difference, and silently picking one side would misrender it.
    ///
    /// `query` runs against `self` and each triple; the futures it hands
    /// back stay inside this call — they are polled by the bounded stream
    /// and never escape — so they may borrow `self` but must be `Send`.
    pub(crate) async fn unanimous_graph_answer<'q, T, F, Fut>(
        &'q self,
        targets: &[Triple],
        what: &'static str,
        section: GraphSection,
        describe: impl Fn(&T) -> String + Send + Sync,
        query: F,
    ) -> eyre::Result<T>
    where
        T: PartialEq + Send,
        F: Fn(&'q Self, Triple) -> Fut + Send + Sync,
        Fut: Future<Output = eyre::Result<T>> + Send,
    {
        let mut resolved = stream::iter(targets.iter().cloned())
            .map(|target| {
                let answer = query(self, target.clone());
                async move { answer.await.map(|answer| (target, answer)) }
            })
            .buffered(Self::TARGET_GRAPH_CONCURRENCY);
        let mut answers = Vec::new();
        while let Some(next) = resolved.next().await {
            answers.push(next?);
        }
        let Some((_, first)) = answers.first() else {
            eyre::bail!("{what} was queried for no build targets");
        };
        if answers.iter().all(|(_, answer)| answer == first) {
            return Ok(answers.into_iter().next().expect("answers is non-empty").1);
        }
        // Every triple the table serves groups under the answer its own
        // graph resolved — naming two would still leave the rest of the
        // disagreement unnamed.
        let mut groups: BTreeMap<String, Vec<&Triple>> = BTreeMap::new();
        for (triple, answer) in &answers {
            groups.entry(describe(answer)).or_default().push(triple);
        }
        let mut grouped = String::new();
        for (answer, triples) in &groups {
            let triples = triples
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(grouped, "\n    {answer}: {triples}");
        }
        eyre::bail!(
            "{what} differs across the build targets {manifest}'s {table} serves:{grouped}\n\
             {remedy}",
            manifest = section.manifest,
            table = section.table,
            remedy = section.remedy,
        )
    }

    /// Returns whether the packaged application links `package_name` for
    /// `target`.
    ///
    /// Development-only and build-only dependencies are excluded because they
    /// do not become part of the packaged application. The resolved graph is
    /// cached per triple so backend regeneration and scaffolding share each
    /// Cargo resolution.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo cannot resolve the application graph or
    /// omits a package referenced by that graph.
    pub async fn links_runtime_package(
        &self,
        target: &Triple,
        package_name: &str,
    ) -> eyre::Result<bool> {
        Ok(self
            .linked_packages(target)
            .await?
            .contains_key(package_name))
    }

    /// The application's own packages across `targets`' graphs: the app
    /// crate plus every other package in its normal-edge dependency graph
    /// that is a path package and does not belong to the resolved framework
    /// — the set `generated_profiles` keeps at `opt-level = 0` with line
    /// tables so the user's own code stays steppable in development builds.
    ///
    /// The set is a union, not an agreement: a `[profile.dev.package]`
    /// override applies to whichever build's resolve carries the package,
    /// and an entry for a package a given target does not link merely never
    /// applies. One `cargo tree` evaluation answers the whole set — every
    /// triple rides the same resolve as its own `--target` flag, and the
    /// printed union is the per-target union exactly.
    ///
    /// A package belongs to the framework when its manifest lies inside one of
    /// the framework's local roots — see `framework_local_roots`. Channel
    /// and git framework packages have non-path sources, so the path condition
    /// already excludes them. `framework` is the framework the caller already
    /// resolved — [`Self::resolved_framework`] — so a command resolves it
    /// once rather than once per profile lookup.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo cannot resolve the application graph for
    /// one of the targets, or a framework source or a path package's
    /// directory cannot be canonicalized.
    pub async fn project_packages(
        &self,
        framework: &ResolvedFramework,
        targets: &[Triple],
    ) -> eyre::Result<BTreeSet<String>> {
        if targets.is_empty() {
            return Ok(BTreeSet::new());
        }
        let packages = self
            .cached_tree_answer("normal", targets, |tree| {
                Ok(linked_packages_from_tree(tree))
            })
            .await?;
        let framework_roots = framework_local_roots(&self.root, self.manifest(), framework)?;
        project_packages_from_tree(self.crate_name.as_str(), &packages, &framework_roots)
    }

    /// Whether the application's graph turns on the standard `WebView`
    /// component for `target`.
    ///
    /// The signal is a `webview` feature enabled inside the application's own
    /// subtree — the facade's `webview` feature, or an engine crate's `webview`
    /// hookup — resolved by `cargo tree --edges features`. The
    /// `waterui-webview` *package* cannot be the signal: engines link it for
    /// the shared asset-server types a `ChromiumPage` answers over CDP
    /// (#586), so its presence no longer means the component is used.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo cannot resolve the application graph or
    /// omits a package referenced by that graph.
    pub async fn uses_standard_webview(&self, target: &Triple) -> eyre::Result<bool> {
        Ok(self.enabled_features(target).await?.contains("webview"))
    }

    /// The one `WebView` answer for every target `targets` names — the
    /// serving set of the generated manifest `section` the caller writes.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo cannot resolve the application graph, or
    /// when the answer differs across `targets`.
    pub(crate) async fn uses_standard_webview_for(
        &self,
        targets: &[Triple],
        section: GraphSection,
    ) -> eyre::Result<bool> {
        self.unanimous_graph_answer(
            targets,
            "the standard WebView usage",
            section,
            |enabled: &bool| enabled.to_string(),
            |project, target| async move { project.uses_standard_webview(&target).await },
        )
        .await
    }

    /// Whether the application's graph links the GPU video player for
    /// `target`: a `video-gpu` feature enabled inside the application's own
    /// subtree, resolved the way [`Self::uses_standard_webview`] resolves
    /// `webview`.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo cannot resolve the application graph or
    /// omits a package referenced by that graph.
    pub async fn uses_video_gpu(&self, target: &Triple) -> eyre::Result<bool> {
        Ok(self.enabled_features(target).await?.contains("video-gpu"))
    }

    pub(crate) async fn uses_video_gpu_for(
        &self,
        targets: &[Triple],
        section: GraphSection,
    ) -> eyre::Result<bool> {
        self.unanimous_graph_answer(
            targets,
            "the GPU video player usage",
            section,
            |enabled: &bool| enabled.to_string(),
            |project, target| async move { project.uses_video_gpu(&target).await },
        )
        .await
    }

    /// Whether the application's graph selects the GPU map (`waterui`'s
    /// `map-gpu` feature or a direct `waterui-map-gpu` dependency) for
    /// `target`, which Hydrolysis then realizes `Map` with.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo metadata cannot be resolved.
    pub async fn uses_map_gpu(&self, target: &Triple) -> eyre::Result<bool> {
        if self.enabled_features(target).await?.contains("map-gpu") {
            return Ok(true);
        }
        self.links_runtime_package(target, "waterui-map-gpu").await
    }

    pub(crate) async fn uses_map_gpu_for(
        &self,
        targets: &[Triple],
        section: GraphSection,
    ) -> eyre::Result<bool> {
        self.unanimous_graph_answer(
            targets,
            "the GPU map usage",
            section,
            |enabled: &bool| enabled.to_string(),
            |project, target| async move { project.uses_map_gpu(&target).await },
        )
        .await
    }

    /// Whether the application's graph enables `waterui`'s `map` feature for
    /// `target`.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo cannot resolve the application graph or
    /// omits a package referenced by that graph.
    pub async fn uses_map(&self, target: &Triple) -> eyre::Result<bool> {
        self.cached_tree_answer("normal", slice::from_ref(target), |tree| {
            Ok(package_enables_feature_in_tree(tree, "waterui", "map"))
        })
        .await
    }

    /// Whether the application's graph turns on the `video` component for
    /// `target`: a `video` feature enabled inside the application's own
    /// subtree, resolved the way [`Self::uses_standard_webview`] resolves
    /// `webview`.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo cannot resolve the application graph or
    /// omits a package referenced by that graph.
    pub async fn uses_video(&self, target: &Triple) -> eyre::Result<bool> {
        Ok(self.enabled_features(target).await?.contains("video"))
    }

    /// The web answers the generated wasm32 table gets from the
    /// application's own graph, resolved from every wasm32 target it serves.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo cannot resolve the application graph or
    /// an answer differs across the wasm32 targets.
    pub(crate) async fn web_answers(
        &self,
        section: GraphSection,
    ) -> eyre::Result<crate::templates::WebAnswers> {
        let targets = crate::platform::wasm_target_triples();
        let (video, webview, map_gpu) = futures_util::future::try_join3(
            self.unanimous_graph_answer(
                &targets,
                "the video usage",
                section,
                |enabled: &bool| enabled.to_string(),
                |project, target| async move { project.uses_video(&target).await },
            ),
            self.uses_standard_webview_for(&targets, section),
            self.uses_map_gpu_for(&targets, section),
        )
        .await?;
        Ok(crate::templates::WebAnswers {
            video,
            webview,
            map_gpu,
        })
    }

    /// The iOS GPU capability answers the generated `cfg(target_os = "ios")`
    /// table gets from the application's own graph, resolved from every iOS
    /// target Hydrolysis serves (`aarch64-apple-ios` and
    /// `aarch64-apple-ios-sim`).
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo cannot resolve the application graph or
    /// an answer differs across the iOS targets.
    pub(crate) async fn ios_answers(
        &self,
        section: GraphSection,
    ) -> eyre::Result<crate::templates::IosAnswers> {
        let targets = crate::platform::ios_target_triples();
        let (video_gpu, map_gpu) = futures_util::future::try_join(
            self.uses_video_gpu_for(&targets, section),
            self.uses_map_gpu_for(&targets, section),
        )
        .await?;
        Ok(crate::templates::IosAnswers { video_gpu, map_gpu })
    }

    /// The two `WebView` answers `os`'s generated-manifest table gets from
    /// the application's own graphs — usage and linked engine — resolved
    /// together from `os`'s serving set. Every graph-derived answer a
    /// table writes goes through this one resolution, so a table can never
    /// read half its answers from a different set.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo cannot resolve the application graph or
    /// an answer differs across `os`'s serving set.
    pub(crate) async fn native_browser_answers(
        &self,
        os: crate::platform::NativeOs,
        section: GraphSection,
    ) -> eyre::Result<crate::templates::BrowserAnswers> {
        self.browser_answers_for(&os.serving_triples(), section)
            .await
    }

    /// The same two answers for a serving set that names its triples
    /// directly — a manifest section outside the `NativeOs` model, like
    /// the Android `cfg` table whose set is ABI triples.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo cannot resolve the application graph or
    /// an answer differs across `targets`.
    pub(crate) async fn browser_answers_for(
        &self,
        targets: &[Triple],
        section: GraphSection,
    ) -> eyre::Result<crate::templates::BrowserAnswers> {
        let (webview_enabled, engine, video_gpu, map_gpu) = futures_util::future::try_join4(
            self.uses_standard_webview_for(targets, section),
            self.linked_browser_engine_for(targets, section),
            self.uses_video_gpu_for(targets, section),
            self.uses_map_gpu_for(targets, section),
        )
        .await?;
        Ok(crate::templates::BrowserAnswers {
            webview_enabled,
            engine,
            video_gpu,
            map_gpu,
        })
    }

    /// Resolve and validate the standard `WebView` engine for a build.
    ///
    /// The application's own dependency graph is the selection: linking
    /// `waterui-browser-cef` or `waterui-browser-wpe` picks that engine, and an
    /// app that links neither uses whatever web engine the target platform
    /// bridges. Nothing in `Water.toml` names an engine, because nothing else
    /// could keep the packaged runtime and the code that loads it in step.
    ///
    /// Returns `None` when no `webview` feature is enabled in the
    /// application's graph, so an engine crate reaching the graph through some
    /// other component never adds a `WebView` runtime to the package on its
    /// own.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo metadata cannot be resolved, when the
    /// application links two engines at once, or when the selected engine is
    /// unsupported for the requested platform and backend.
    pub async fn resolved_webview_backend(
        &self,
        platform: TargetPlatform,
        backend: TargetBackend,
        target: &Triple,
    ) -> eyre::Result<Option<ResolvedWebViewBackend>> {
        if !self.uses_standard_webview(target).await? {
            return Ok(None);
        }
        let engine = self.linked_browser_engine(target).await?;
        engine
            .unwrap_or(ResolvedWebViewBackend::System)
            .validate(platform, backend)
            .map(Some)
            .map_err(Into::into)
    }

    /// The browser engine crate the application links for `target`, if any.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo metadata cannot be resolved, or when the
    /// application links more than one engine — two engines cannot both draw
    /// one `WebView`, and the second `install` would fail at startup.
    pub async fn linked_browser_engine(
        &self,
        target: &Triple,
    ) -> eyre::Result<Option<ResolvedWebViewBackend>> {
        let cef = self
            .links_runtime_package(target, "waterui-browser-cef")
            .await?;
        let wpe = self
            .links_runtime_package(target, "waterui-browser-wpe")
            .await?;
        match (cef, wpe) {
            (true, true) => eyre::bail!(
                "the application links both waterui-browser-cef and waterui-browser-wpe; \
                 exactly one browser engine can draw a WebView"
            ),
            (true, false) => Ok(Some(ResolvedWebViewBackend::Cef)),
            (false, true) => Ok(Some(ResolvedWebViewBackend::Wpe)),
            (false, false) => Ok(None),
        }
    }

    /// The one engine answer for every target `targets` names — the
    /// serving set of the generated manifest `section` the caller writes.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo metadata cannot be resolved, when the
    /// application links two engines at once, or when the answer differs
    /// across `targets`.
    pub(crate) async fn linked_browser_engine_for(
        &self,
        targets: &[Triple],
        section: GraphSection,
    ) -> eyre::Result<Option<ResolvedWebViewBackend>> {
        self.unanimous_graph_answer(
            targets,
            "the linked browser engine",
            section,
            |engine: &Option<ResolvedWebViewBackend>| {
                engine.map_or_else(|| "none".to_string(), |e| e.to_string())
            },
            |project, target| async move { project.linked_browser_engine(&target).await },
        )
        .await
    }

    /// Whether the generated backend manifests declare the CEF subprocess
    /// helper `[[bin]]` for a build of `target`.
    ///
    /// This is the manifest's own predicate: the helper exists only when the
    /// application links the CEF engine crate, while a `waterui-chromium`
    /// link alone does not declare it. Builds and packaging that touch the
    /// helper must gate on this rather than
    /// [`BrowserRuntimePlan::requires_cef`], which is wider — it also turns
    /// on for chromium — and would request a bin target Cargo never
    /// received.
    ///
    /// # Errors
    ///
    /// Returns an error when Cargo metadata cannot be resolved or the
    /// application links two engines at once.
    pub async fn declares_cef_helper(&self, target: &Triple) -> eyre::Result<bool> {
        Ok(crate::project_types::declares_cef_helper(
            self.linked_browser_engine(target).await?,
        ))
    }

    /// Resolves and validates every embedded browser runtime linked by the
    /// application for a build of `target`.
    ///
    /// # Errors
    ///
    /// Returns an error when standard `WebView` or Chromium is unsupported for
    /// the requested platform and backend.
    pub async fn browser_runtime_plan(
        &self,
        platform: TargetPlatform,
        backend: TargetBackend,
        target: &Triple,
    ) -> eyre::Result<BrowserRuntimePlan> {
        let webview = self
            .resolved_webview_backend(platform, backend, target)
            .await?;
        let chromium = self
            .links_runtime_package(target, "waterui-chromium")
            .await?;
        if chromium && !cef_is_supported(platform) {
            eyre::bail!(
                "waterui-chromium requires CEF, which is unsupported for platform {platform:?} \
                 with backend {backend:?}"
            );
        }
        let wpe = if matches!(webview, Some(ResolvedWebViewBackend::Wpe)) {
            Some(self.resolved_wpe_runtime(target).await?)
        } else {
            None
        };
        Ok(BrowserRuntimePlan {
            wpe,
            cef_webview: matches!(webview, Some(ResolvedWebViewBackend::Cef)),
            chromium,
        })
    }

    /// Validates that every optional component enabled in the application's
    /// `waterui` graph has a supported Hydrolysis engine realization for
    /// `platform` and `target`.
    ///
    /// # Errors
    ///
    /// Returns an error when `waterui`'s `map` feature is enabled without
    /// linking `waterui-map-gpu`, or when `waterui`'s `webview` feature is
    /// enabled without a web engine supported for `(platform, Hydrolysis)`.
    pub async fn validate_hydrolysis_capabilities(
        &self,
        platform: TargetPlatform,
        target: &Triple,
    ) -> eyre::Result<()> {
        let (map_enabled, map_gpu, _browser_plan) = try_join3(
            self.uses_map(target),
            self.uses_map_gpu(target),
            self.browser_runtime_plan(platform, TargetBackend::Hydrolysis, target),
        )
        .await?;
        validate_hydrolysis_map_engine(map_enabled, map_gpu, platform)?;
        Ok(())
    }

    /// The `waterui-browser-wpe` package the application's resolved graph for
    /// `target` reaches through normal dependency edges, with the producer
    /// contract its `[package.metadata.waterui.wpe-runtime]` declares.
    ///
    /// The answer comes from `cargo metadata --filter-platform <triple>`,
    /// not `cargo tree` — the tree's `{p}` spellings carry no manifest path
    /// or declared metadata.
    ///
    /// # Errors
    ///
    /// Returns an error when the graph reaches zero or several such
    /// packages, or when the selected package's producer metadata or native
    /// source directory is missing or malformed.
    async fn resolved_wpe_runtime(&self, target: &Triple) -> eyre::Result<ResolvedWpeRuntime> {
        let layout = self.cargo_layout().await?;
        let fact = WpeRuntimePackage {
            project_root: self.root.clone(),
            manifest: application_manifest(&self.root).await?,
            root_package_id: layout.root_package_id,
            target: target.to_string(),
            permits: Arc::clone(&self.cargo_resolve_permits),
        };
        let package = self.facts.answer(&fact).await?;
        if package.declared.native_source.is_absolute() {
            eyre::bail!(
                "waterui-browser-wpe {} declares an absolute native-source {}; it must be package-relative",
                package.package_version,
                package.declared.native_source.display()
            );
        }
        let native_source = package
            .manifest_directory
            .join(&package.declared.native_source);
        Ok(ResolvedWpeRuntime {
            package_name: package.package_name.clone(),
            package_version: package.package_version.clone(),
            manifest_directory: package.manifest_directory.clone(),
            native_source,
            webkit_version: package.declared.version.clone(),
            identity: package.declared.identity.clone(),
            bridge_abi: package.declared.bridge_abi,
            target: target.clone(),
        })
    }

    /// Get the bundle identifier of the project.
    #[must_use]
    pub const fn bundle_identifier(&self) -> &BundleIdentifier {
        &self.manifest.package.bundle_identifier
    }

    /// Get the assets directory path relative to project root.
    #[must_use]
    pub fn assets_path(&self) -> &str {
        &self.manifest.package.assets_path
    }

    /// Get the full path to the assets directory.
    #[must_use]
    pub fn assets_dir(&self) -> PathBuf {
        self.root.join(&self.manifest.package.assets_path)
    }

    /// Clean build artifacts for the project using the specified backend.
    ///
    /// # Errors
    ///
    /// Returns an error if cleaning fails.
    pub async fn clean<B: Backend>(
        &self,
        backend: &B,
        platform: TargetPlatform,
    ) -> Result<(), eyre::Report> {
        backend.clean(self, platform).await
    }

    /// The names of every crate the CLI generates for this project: the
    /// backend, companion, preview and launcher crates. Each is tagged with this
    /// project's root (see [`generated_crate_name`]) unless `[crates]`
    /// overrides it, so their units in the shared Cargo target directory are
    /// this project's alone.
    #[must_use]
    pub fn generated_crate_names(&self) -> Vec<String> {
        let mut names: Vec<String> = [
            self.apple_crate_name(),
            self.apple_preview_crate_name(),
            self.apple_preview_payload_crate_name(),
            self.apple_preview_runtime_crate_name(),
            self.gtk_backend_crate_name(),
            self.hydrolysis_backend_crate_name(),
            self.winui_backend_crate_name(),
            self.tui_backend_crate_name(),
        ]
        .into_iter()
        .map(|name| name.as_str().to_owned())
        .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    /// Remove this project's own units from the shared Cargo target directory.
    ///
    /// The shared target is one directory for every project on the machine,
    /// so only units Cargo named after this project's generated crates go;
    /// dependency artifacts stay for the other projects that resolve them.
    async fn clean_shared_target_units(&self) -> Result<(), eyre::Report> {
        let removed = crate::water_dir::remove_project_units_from_shared_target(
            self.host(),
            &self.generated_crate_names(),
        )
        .await?;
        for path in &removed {
            info!(path = %path.display(), "removed this project's unit from the shared target");
        }
        Ok(())
    }

    /// Clean all build artifacts for the project.
    ///
    /// This removes this project's own units in the shared Cargo target
    /// directory and its managed build cache, where every generated backend
    /// lives. Dependency artifacts in the shared Cargo target directory are
    /// left in place: every project on the machine resolves them identically,
    /// and `water gc build-cache --shared-target` drops them all.
    ///
    /// # Errors
    ///
    /// Returns an error if any cleaning operation fails.
    pub async fn clean_all(&self) -> Result<(), eyre::Report> {
        // The generated backends' units go first: once the managed manifests
        // below are gone, nothing else names them.
        self.clean_shared_target_units().await?;
        crate::water_dir::remove_project_build_cache(self.host(), self.root()).await?;
        // What remains to sweep is the `water-backends` subtree older CLI
        // layouts left under the project's own Cargo target directory — never
        // the user's other compiled artifacts.
        let water_backends_root = self.target_dir().await?.join("water-backends");
        if water_backends_root.exists() {
            smol::fs::remove_dir_all(&water_backends_root).await?;
        }
        Ok(())
    }

    /// Package the project for the specified platform.
    ///
    /// # Errors
    ///
    /// Returns an error if packaging fails.
    pub async fn package<B: Backend>(
        &self,
        backend: &B,
        platform: TargetPlatform,
        options: PackageOptions,
        built: &crate::build::BuiltTarget,
    ) -> Result<Artifact, eyre::Report> {
        backend.package(self, platform, options, built).await
    }

    fn app_crate_overrides(&self) -> Option<&AppCrates> {
        self.manifest.app.as_ref()?.crates.as_ref()
    }
}

/// Errors that can occur when opening a `WaterUI` project.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FailToOpenProject {
    /// Failed to open the Water.toml manifest.
    #[error("Failed to open project manifest: {0}")]
    Manifest(FailToOpenManifest),
    /// The project's declared fonts are not available for a build.
    #[error("{0:#}")]
    Fonts(eyre::Report),
    /// Failed to read the Cargo.toml file.
    #[error("Failed to read Cargo.toml: {0}")]
    CargoManifest(cargo_toml::Error),

    /// Failed to get Cargo metadata.
    #[error("Failed to get Cargo metadata: {0}")]
    TargetDirError(#[from] cargo_metadata::Error),

    /// The selected framework could not be validated for this CLI.
    #[error("Framework compatibility check failed: {0}")]
    Framework(eyre::Report),
    /// The project's `[patch]` tables could not be brought in line with the
    /// local checkout's.
    #[error("Failed to refresh the [patch] tables from the local checkout: {0}")]
    LocalPatches(eyre::Report),

    /// A canonical `backends/<name>` slot under the `waterui_path` checkout
    /// is present but not a usable backend source.
    #[error("Invalid local backend source under `waterui_path`: {0}")]
    LocalSources(eyre::Report),

    /// Missing crate name in Cargo.toml.
    #[error("Invalid Cargo.toml: missing crate name")]
    MissingCrateName,

    /// Crate name in Cargo.toml is invalid.
    #[error("Invalid Cargo.toml crate name: {0}")]
    InvalidCrateName(String),

    /// Failed to initialize a managed backend.
    #[error("Failed to initialize backend: {0}")]
    BackendInit(#[from] crate::backend::FailToInitBackend),

    /// Failed to manage the global build cache directory.
    #[error("Failed to prepare managed build cache: {0}")]
    BuildCache(#[from] eyre::Report),
}

/// Errors that can occur when creating a new `WaterUI` project.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FailToCreateProject {
    /// Failed to resolve a coherent framework distribution.
    #[error("Failed to resolve framework: {0}")]
    Framework(eyre::Report),
    /// A canonical `backends/<name>` slot under the `waterui_path` checkout
    /// is present but not a usable backend source.
    #[error("Invalid local backend source under `waterui_path`: {0}")]
    LocalSources(eyre::Report),
    /// The project directory already exists.
    #[error("Directory already exists: {0}")]
    DirectoryExists(PathBuf),
    /// The directory is already a `WaterUI` project.
    #[error("{0} is already a WaterUI project (Water.toml exists)")]
    AlreadyProject(PathBuf),
    /// The directory already contains a Cargo manifest that scaffolding
    /// would overwrite.
    #[error(
        "{0} already contains a Cargo.toml; merge the generated scaffold manually or remove it first"
    )]
    CargoManifestExists(PathBuf),
    /// The display name derives a crate name Cargo rejects as a package
    /// name — a leading digit is the common case. The derivation runs ahead
    /// of every scaffold write, so a rejected name leaves nothing behind.
    #[error(
        "the crate name '{derived}' derived from the project name '{name}' is not usable: {reason}"
    )]
    UnderivableCrateName {
        /// The project display name.
        name: String,
        /// The crate name the derivation produced.
        derived: String,
        /// Why Cargo rejects it as a package name.
        reason: String,
    },
    /// Failed to create project directory.
    #[error("Failed to create directory: {0}")]
    CreateDir(std::io::Error),
    /// Failed to scaffold project files.
    #[error("Failed to scaffold project: {0}")]
    Scaffold(std::io::Error),
    /// Failed to save manifest.
    #[error("Failed to save manifest: {0}")]
    SaveManifest(#[from] FailToSaveManifest),

    /// Failed to get Cargo metadata.
    #[error("Failed to get Cargo metadata: {0}")]
    TargetDirError(#[from] cargo_metadata::Error),

    /// Failed to resolve the managed build cache path.
    #[error("Failed to resolve managed build cache: {0}")]
    BuildCache(#[from] eyre::Report),

    /// Failed to initialize git repository.
    #[error("Failed to initialize git repository: {0}")]
    GitInit(std::io::Error),
    /// Failed to check git repository status.
    #[error("Failed to check git repository status: {0}")]
    GitStatus(std::io::Error),
    /// Creation failed and its partial output could not be removed.
    #[error(
        "{error:#}; removing the partially created project at {} also failed: {cleanup:#}",
        root.display()
    )]
    Rollback {
        /// The error that caused creation to fail.
        error: eyre::Report,
        /// The partially created project root.
        root: PathBuf,
        /// The error encountered while removing partial output.
        cleanup: eyre::Report,
    },
}

/// Options for creating a new `WaterUI` project.
#[derive(Debug, Clone)]
pub struct CreateOptions {
    /// Application display name (e.g., "Water Example").
    name: String,
    /// Bundle identifier (e.g., "dev.waterui.waterexample").
    bundle_identifier: BundleIdentifier,
    /// Path to local `WaterUI` repository for development.
    waterui_path: Option<PathBuf>,
    /// Framework channel, mutually exclusive with a local source path and a
    /// manifest file.
    channel: Option<FrameworkChannel>,
    /// A certified `framework.json` on disk, mutually exclusive with a channel
    /// and a local source path: the project pins the channel and revision the
    /// manifest declares.
    framework_manifest: Option<PathBuf>,
    /// An already-resolved framework selection — how a support app inherits
    /// the host project's framework exactly. Mutually exclusive with every
    /// resolving source above.
    framework: Option<ResolvedFramework>,
    /// The `Water.lock` bytes `framework` was resolved against: a caller
    /// passing `framework` carries the host project's lock verbatim, so the
    /// scaffolded project's `Water.lock`/`Cargo.lock` match it.
    framework_lock: Option<Vec<u8>>,
    /// Author name for Cargo.toml.
    author: String,
    /// The declared web frontend: `Some` generates the `include_web!` root
    /// view and writes `[web] package_manager`.
    web: Option<WebScaffold>,
}
impl CreateOptions {
    /// Application display name (e.g., "Water Example").
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Bundle identifier (e.g., "dev.waterui.waterexample").
    #[must_use]
    pub const fn bundle_identifier(&self) -> &BundleIdentifier {
        &self.bundle_identifier
    }

    /// Path to local `WaterUI` repository for development.
    #[must_use]
    pub fn waterui_path(&self) -> Option<&Path> {
        self.waterui_path.as_deref()
    }

    /// Framework channel, mutually exclusive with a local source path and a
    /// manifest file.
    #[must_use]
    pub const fn channel(&self) -> Option<&FrameworkChannel> {
        self.channel.as_ref()
    }

    /// A certified `framework.json` on disk, mutually exclusive with a channel
    /// and a local source path: the project pins the channel and revision the
    /// manifest declares.
    #[must_use]
    pub fn framework_manifest(&self) -> Option<&Path> {
        self.framework_manifest.as_deref()
    }

    /// An already-resolved framework selection — how a support app inherits
    /// the host project's framework exactly. Mutually exclusive with every
    /// resolving source above.
    #[must_use]
    pub const fn framework(&self) -> Option<&ResolvedFramework> {
        self.framework.as_ref()
    }

    /// Record the resolved framework and backend selection.
    pub fn set_framework(&mut self, framework: Option<ResolvedFramework>) {
        self.framework = framework;
    }

    /// The `Water.lock` bytes `framework` was resolved against: a caller
    /// passing `framework` carries the host project's lock verbatim, so the
    /// scaffolded project's `Water.lock`/`Cargo.lock` match it.
    #[must_use]
    pub fn framework_lock(&self) -> Option<&[u8]> {
        self.framework_lock.as_deref()
    }

    /// Author name for Cargo.toml.
    #[must_use]
    pub fn author(&self) -> &str {
        &self.author
    }

    /// The declared web frontend: `Some` generates the `include_web!` root
    /// view and writes `[web] package_manager`.
    #[must_use]
    pub const fn web(&self) -> Option<&WebScaffold> {
        self.web.as_ref()
    }
}

impl CreateOptions {
    /// Options creating `name` under `bundle_identifier`, authored by
    /// `author`, from the default framework source and without a web
    /// frontend.
    #[must_use]
    pub const fn new(name: String, bundle_identifier: BundleIdentifier, author: String) -> Self {
        Self {
            name,
            bundle_identifier,
            waterui_path: None,
            channel: None,
            framework_manifest: None,
            framework: None,
            framework_lock: None,
            author,
            web: None,
        }
    }

    /// Resolves the framework from a local `WaterUI` checkout.
    #[must_use]
    pub fn with_waterui_path(mut self, waterui_path: Option<PathBuf>) -> Self {
        self.waterui_path = waterui_path;
        self
    }

    /// Resolves the framework from a channel.
    #[must_use]
    pub const fn with_channel(mut self, channel: Option<FrameworkChannel>) -> Self {
        self.channel = channel;
        self
    }

    /// Resolves the framework from a certified `framework.json` on disk.
    #[must_use]
    pub fn with_framework_manifest(mut self, framework_manifest: Option<PathBuf>) -> Self {
        self.framework_manifest = framework_manifest;
        self
    }

    /// Resolves the framework from an already resolved selection.
    #[must_use]
    pub fn with_framework(mut self, framework: Option<ResolvedFramework>) -> Self {
        self.framework = framework;
        self
    }

    /// Resolves the framework from a lockfile entry.
    #[must_use]
    pub fn with_framework_lock(mut self, framework_lock: Option<Vec<u8>>) -> Self {
        self.framework_lock = framework_lock;
        self
    }

    /// Declares the web frontend the scaffold wires in.
    #[must_use]
    pub fn with_web(mut self, web: Option<WebScaffold>) -> Self {
        self.web = web;
        self
    }
}

/// How `create`/`init` wires a declared web frontend into the scaffold.
#[derive(Debug, Clone)]
pub struct WebScaffold {
    /// The package manager written to `[web] package_manager`.
    package_manager: web::PackageManager,
    /// The `include_web!` argument: `"web"` for the conventional layout, or a
    /// path relative to the project root for a frontend referenced in place.
    include_arg: String,
}
impl WebScaffold {
    /// The package manager written to `[web] package_manager`.
    #[must_use]
    pub const fn package_manager(&self) -> &web::PackageManager {
        &self.package_manager
    }

    /// The `include_web!` argument: `"web"` for the conventional layout, or a
    /// path relative to the project root for a frontend referenced in place.
    #[must_use]
    pub fn include_arg(&self) -> &str {
        &self.include_arg
    }
}

impl WebScaffold {
    /// A frontend managed by `package_manager`, included through
    /// `include_web!(include_arg)`.
    #[must_use]
    pub fn new(package_manager: web::PackageManager, include_arg: impl Into<String>) -> Self {
        Self {
            package_manager,
            include_arg: include_arg.into(),
        }
    }
}

/// A project `water create` has written but not finished: its directory and
/// build-cache container belong to this create, so any failure before
/// [`ProjectDraft::finish`] succeeds removes both.
#[must_use = "a draft is finished or discarded; dropping it keeps a half-created project"]
#[derive(Debug)]
pub struct ProjectDraft {
    project: Project,
}

impl ProjectDraft {
    /// Create a draft using the given host.
    ///
    /// # Errors
    /// Returns an error if project scaffolding fails. Any partial project and
    /// its managed build-cache container are removed before returning.
    pub async fn create(
        host: &Host,
        path: impl AsRef<Path>,
        options: CreateOptions,
    ) -> Result<Self, FailToCreateProject> {
        Project::create_on(host, path, options)
            .await
            .map(|project| Self { project })
    }

    /// The project being created.
    #[must_use]
    pub const fn project(&self) -> &Project {
        &self.project
    }

    /// Finish the draft — the created project.
    ///
    /// Creation ends here: generated backend crates and the fonts they
    /// declare are produced by the build that needs them, so finishing only
    /// ends the draft's rollback window.
    #[must_use]
    pub fn finish(self) -> Project {
        self.project
    }

    /// Remove this draft after a failure outside it and return that error.
    ///
    /// # Errors
    /// The returned report wraps `error` in a rollback error if removing the
    /// project or its managed build-cache container fails.
    pub async fn discard(self, error: eyre::Report) -> eyre::Report {
        let root = self.project.root.clone();
        match remove_project_and_cache(&self.project.host, &root).await {
            Ok(()) => error,
            Err(cleanup) => eyre::Report::new(FailToCreateProject::Rollback {
                error,
                root,
                cleanup,
            }),
        }
    }
}

async fn remove_project_and_cache(host: &Host, root: &Path) -> eyre::Result<()> {
    let cache_container = crate::water_dir::build_cache_container_for_on(host, root)?;
    if root.exists() {
        smol::fs::remove_dir_all(root).await.wrap_err_with(|| {
            format!(
                "failed to remove the partially created project at {}",
                root.display()
            )
        })?;
    }
    if cache_container.exists() {
        smol::fs::remove_dir_all(&cache_container)
            .await
            .wrap_err_with(|| {
                format!(
                    "failed to remove the managed build-cache container at {}",
                    cache_container.display()
                )
            })?;
    }

    Ok(())
}

async fn roll_back(host: &Host, root: PathBuf, error: FailToCreateProject) -> FailToCreateProject {
    match remove_project_and_cache(host, &root).await {
        Ok(()) => error,
        Err(cleanup) => FailToCreateProject::Rollback {
            error: error.into(),
            root,
            cleanup,
        },
    }
}

impl CreateOptions {
    /// The Cargo package name `water create` derives from the display name.
    ///
    /// # Errors
    ///
    /// Returns [`FailToCreateProject::UnderivableCrateName`] when the derived
    /// name is not a valid package name.
    pub fn crate_name(&self) -> Result<CrateName, FailToCreateProject> {
        let name = self
            .name
            .chars()
            .map(|character| {
                if character.is_alphanumeric() {
                    character.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect::<String>();
        CrateName::try_from(name.clone()).map_err(|reason| {
            FailToCreateProject::UnderivableCrateName {
                name: self.name.clone(),
                derived: name,
                reason,
            }
        })
    }

    /// The framework the scaffold resolves against — always resolved: a
    /// channel's certified release, a manifest file's, a caller-supplied
    /// selection, or the checkout `waterui_path` names. A checkout's framework
    /// is a filesystem source, so it is never persisted into `Water.toml`;
    /// `waterui_path` itself is the record.
    async fn resolve_framework(
        &mut self,
        host: &Host,
    ) -> eyre::Result<(ResolvedFramework, Option<Vec<u8>>)> {
        let selected = [
            self.waterui_path.is_some(),
            self.channel.is_some(),
            self.framework_manifest.is_some(),
            self.framework.is_some(),
        ]
        .into_iter()
        .filter(|selected| *selected)
        .count();
        if selected > 1 {
            eyre::bail!(
                "a framework channel, a local source path, a framework manifest, \
                 and a resolved framework are mutually exclusive"
            );
        }
        if let Some(path) = &self.waterui_path {
            // `dunce`, not `std`'s canonicalize: on Windows the standard one
            // returns an extended-length path (`\\?\C:\…`), and a scaffolded
            // manifest that carries it as a dependency `path` is one Cargo
            // refuses to parse ("invalid path url").
            let path = path.clone();
            let root = unblock(move || dunce::canonicalize(path)).await?;
            self.waterui_path = Some(root.clone());
            return Ok((
                ResolvedFramework::for_local_checkout(host, &root).await?,
                None,
            ));
        }
        if let Some(path) = &self.framework_manifest {
            return ResolvedFramework::resolve_manifest(host, path).await;
        }
        if let Some(framework) = &self.framework {
            let framework = framework.clone().validated()?;
            framework.validate_cli(host)?;
            return Ok((framework, self.framework_lock.take()));
        }
        ResolvedFramework::resolve(host, self.channel.unwrap_or_default(), None).await
    }
}

impl Project {
    /// The `TemplateContext` the generated crates this project builds for
    /// Apple targets share — the Apple companion and the Apple preview
    /// package read one context so their generated dependency tables cannot
    /// drift.
    ///
    /// The render is a function of the project, not of the invocation: on
    /// macOS the Apple pieces — the `waterui-apple` pin included — render
    /// into every Apple companion render, whatever the invocation selected,
    /// because that is the only host an Apple build can run from. A host
    /// that cannot produce an Apple build must not resolve the Apple
    /// backend crate. The graph-derived answers resolve from the triples
    /// each manifest section serves: the `cfg(target_os = "macos")`
    /// table's answers come from the macOS build, and `profile_targets`
    /// is the serving set of the shared `[profile]` package overrides.
    async fn apple_managed_crate_context(
        &self,
        backend_project_path: PathBuf,
        profile_targets: &[Triple],
    ) -> Result<(TemplateContext, &ResolvedFramework), crate::backend::FailToInitBackend> {
        let apple_pieces = cfg!(target_os = "macos");
        let manifest = self.manifest();
        let app_name = manifest
            .package
            .name
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>();
        // The managed Apple crates' sections read only the engine their
        // macOS table links — `cef_runtime_enabled` — so the context
        // records that answer alone; the `--edges features` resolve that
        // would answer `webview_enabled` feeds nothing here.
        let (engine, framework) = futures_util::future::try_join(
            self.linked_browser_engine_for(
                &crate::platform::NativeOs::MacOs.serving_triples(),
                GraphSection {
                    manifest: "the generated Apple companion manifest",
                    table: crate::platform::NativeOs::MacOs.cfg(),
                    remedy: "that section needs a per-target split inside its own OS — a \
                             narrower cfg separates the disagreeing targets",
                },
            )
            .map_err(crate::backend::FailToInitBackend::Config),
            self.resolved_framework()
                .map_err(crate::backend::FailToInitBackend::Config),
        )
        .await?;
        let ctx = TemplateContext::for_project_manifest(
            self.host(),
            manifest,
            self.crate_name().clone(),
            app_name,
            framework,
            self.local_sources(),
        )
        .with_backend_project_path(backend_project_path)
        .with_project_root_path(self.root.clone())
        .with_project_packages(
            self.project_packages(framework, profile_targets)
                .await
                .map_err(crate::backend::FailToInitBackend::Config)?,
        )
        .with_apple_pieces(apple_pieces)
        .with_browser(crate::templates::BrowserTemplateContext::apple_managed(
            engine,
        ));
        Ok((ctx, framework))
    }

    /// Seed `crate_dir`'s `Cargo.lock` from the project's lock and the
    /// channel's certified `Water.lock` — the lock every managed crate
    /// resolves with.
    async fn seed_managed_crate_lock(
        &self,
        crate_dir: &Path,
        framework: &ResolvedFramework,
    ) -> Result<(), crate::backend::FailToInitBackend> {
        let lockfile = self
            .lockfile_path()
            .await
            .map_err(crate::backend::FailToInitBackend::Config)?;
        let canonical = framework
            .canonical_lock(&self.root)
            .await
            .map_err(crate::backend::FailToInitBackend::Config)?;
        templates::seed_lockfile(crate_dir, &lockfile, canonical.as_ref())
            .await
            .map_err(crate::backend::FailToInitBackend::Io)
    }

    /// Scaffold the managed native Apple companion crate.
    ///
    /// The crate is a pure function of the project: every path that builds,
    /// packages, previews or font-scans it renders it the same way, so the
    /// manifest does not change between a macOS build and an Android build
    /// of one project.
    ///
    /// # Errors
    ///
    /// Returns an error when the generated crate cannot be written.
    pub(crate) async fn scaffold_apple_companion(
        &self,
    ) -> Result<(), crate::backend::FailToInitBackend> {
        let companion_targets = apple_companion_targets();
        let ts_decls_dir = self.ts_declarations_dir();
        let ((ctx, framework), ts_meta) = futures_util::try_join!(
            self.apple_managed_crate_context(self.apple_crate_path(), &companion_targets),
            async {
                crate::ts::prepare_project_ts_artifacts(self, &[], None, Some(&ts_decls_dir))
                    .await
                    .map_err(crate::backend::FailToInitBackend::Config)
            }
        )?;
        let ctx = ctx.with_ts_enabled(ts_meta.uses_ts());

        let crate_path = self.apple_crate_path();
        smol::fs::create_dir_all(&crate_path)
            .await
            .map_err(crate::backend::FailToInitBackend::Io)?;
        self.seed_managed_crate_lock(&crate_path, framework).await?;

        templates::apple_companion::scaffold(
            self.facts(),
            &crate_path,
            &ctx,
            &self.apple_crate_name(),
        )
        .await
        .map_err(crate::backend::FailToInitBackend::Io)?;

        crate::ts::sync_leaf_ts_requirement_with_ota(&crate_path, &ts_meta, self.manifest().ota())
            .await
            .map_err(crate::backend::FailToInitBackend::Config)?;

        Ok(())
    }

    /// Scaffold the managed Apple in-process preview workspace `water preview
    /// --platform macos` and `--platform ios` build and exec, returning whether
    /// the workspace includes the shared `apple-runtime` dynamic library (used
    /// when the application crate depends directly on `waterui-apple`).
    ///
    /// The workspace sits next to the Apple companion in the managed build
    /// cache and splits into `runner` (`[[bin]]`) and `payload` (`cdylib`)
    /// built in one Cargo invocation so user edits keep `runner` fresh and
    /// preserve its validated Mach-O executable inode. Its lock is seeded like
    /// the other managed crates.
    ///
    /// # Errors
    ///
    /// Returns an error when the generated workspace cannot be written.
    pub(crate) async fn scaffold_apple_preview_companion(
        &self,
        coordinates: &crate::framework::PreviewBackendCoordinates,
        semantic_test: bool,
    ) -> Result<bool, crate::backend::FailToInitBackend> {
        let targets = [
            TargetPlatform::MacOS.triple(),
            TargetPlatform::IOSSimulator.triple(),
        ];
        let ((ctx, framework), macos_uses_apple, ios_uses_apple) = futures_util::try_join!(
            self.apple_managed_crate_context(self.apple_preview_crate_path(), &targets),
            self.links_runtime_package(&targets[0], "waterui-apple")
                .map_err(crate::backend::FailToInitBackend::Config),
            self.links_runtime_package(&targets[1], "waterui-apple")
                .map_err(crate::backend::FailToInitBackend::Config),
        )?;
        let use_apple_runtime = semantic_test || macos_uses_apple || ios_uses_apple;

        let crate_path = self.apple_preview_crate_path();
        smol::fs::create_dir_all(&crate_path)
            .await
            .map_err(crate::backend::FailToInitBackend::Io)?;
        self.seed_managed_crate_lock(&crate_path, framework).await?;

        let runtime_name = use_apple_runtime.then(|| self.apple_preview_runtime_crate_name());
        templates::apple_preview::scaffold(
            self.facts(),
            &crate_path,
            &ctx,
            &self.apple_preview_crate_name(),
            &self.apple_preview_payload_crate_name(),
            runtime_name.as_deref(),
            coordinates,
            self.has_app_entry(),
            semantic_test,
        )
        .await
        .map_err(crate::backend::FailToInitBackend::Io)?;

        Ok(use_apple_runtime)
    }

    /// Scaffold the standalone preview binary crate for a metadata-declared
    /// preview backend.
    ///
    /// # Errors
    /// Returns an error when the framework cannot be resolved or the generated
    /// crate cannot be written.
    pub(crate) async fn scaffold_generic_preview_companion(
        &self,
        coordinates: &crate::framework::PreviewBackendCoordinates,
        semantic_test: bool,
    ) -> Result<(), crate::backend::FailToInitBackend> {
        let crate_path = self.generic_preview_crate_path(&coordinates.name);
        let framework = self
            .resolved_framework()
            .await
            .map_err(|error| crate::backend::FailToInitBackend::Io(std::io::Error::other(error)))?;
        let app_name = self
            .manifest()
            .package()
            .name()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>();
        let ctx = templates::TemplateContext::for_project_manifest(
            self.host(),
            self.manifest(),
            self.crate_name().clone(),
            app_name,
            framework,
            self.local_sources(),
        )
        .with_backend_project_path(crate_path.clone())
        .with_project_root_path(self.root().to_path_buf())
        .with_project_packages(
            self.project_packages(framework, &[target_lexicon::Triple::host()])
                .await
                .map_err(|error| {
                    crate::backend::FailToInitBackend::Io(std::io::Error::other(error))
                })?,
        );

        smol::fs::create_dir_all(&crate_path)
            .await
            .map_err(crate::backend::FailToInitBackend::Io)?;
        self.seed_managed_crate_lock(&crate_path, framework).await?;

        templates::generic_preview::scaffold(
            &crate_path,
            &ctx,
            &self.generic_preview_crate_name(&coordinates.name),
            coordinates,
            self.has_app_entry(),
            semantic_test,
        )
        .await
        .map_err(crate::backend::FailToInitBackend::Io)?;

        Ok(())
    }

    /// Create a new `WaterUI` project at the specified path.
    ///
    /// This creates the project directory, scaffolds root files (Cargo.toml, src/lib.rs),
    /// and saves the Water.toml manifest. Backend projects are generated and
    /// managed by the CLI in the build cache, never in the project directory.
    ///
    /// # Errors
    /// - `FailToCreateProject::DirectoryExists`: If the directory already exists.
    /// - `FailToCreateProject::CreateDir`: If creating the directory fails.
    /// - `FailToCreateProject::Scaffold`: If scaffolding files fails.
    /// - `FailToCreateProject::SaveManifest`: If saving the manifest fails.
    /// - `FailToCreateProject::Rollback`: If the partial project cannot be removed after failure.
    pub async fn create(
        host: &Host,
        path: impl AsRef<Path>,
        options: CreateOptions,
    ) -> Result<Self, FailToCreateProject> {
        Self::create_on(host, path, options).await
    }

    async fn create_on(
        host: &Host,
        path: impl AsRef<Path>,
        options: CreateOptions,
    ) -> Result<Self, FailToCreateProject> {
        let path = path.as_ref().to_path_buf();

        if path.exists() {
            return Err(FailToCreateProject::DirectoryExists(path));
        }

        match Self::scaffold_project(host, path.clone(), options).await {
            Ok(project) => Ok(project),
            Err(error) if path.exists() => Err(roll_back(host, path, error).await),
            Err(error) => Err(error),
        }
    }

    /// Initialize a `WaterUI` project inside an existing directory
    /// (`water init`): the same scaffold as [`Project::create`] without the
    /// directory-creation step.
    ///
    /// # Errors
    /// - `FailToCreateProject::AlreadyProject`: If `Water.toml` already exists.
    /// - `FailToCreateProject::CargoManifestExists`: If `Cargo.toml` already
    ///   exists and would be overwritten.
    /// - the [`Project::create`] scaffold errors.
    pub async fn init(
        host: &Host,
        path: impl AsRef<Path>,
        options: CreateOptions,
    ) -> Result<Self, FailToCreateProject> {
        let path = path.as_ref().to_path_buf();
        if path.join("Water.toml").exists() {
            return Err(FailToCreateProject::AlreadyProject(path));
        }
        if path.join("Cargo.toml").exists() {
            return Err(FailToCreateProject::CargoManifestExists(path));
        }
        Self::scaffold_project(host, path, options).await
    }

    async fn write_scaffold_lockfiles(
        path: &Path,
        framework: &ResolvedFramework,
        options: &CreateOptions,
        lockfile: Option<Vec<u8>>,
    ) -> Result<(), FailToCreateProject> {
        if let Some(lockfile) = lockfile {
            let contents = framework
                .cargo_lock(&lockfile)
                .map_err(FailToCreateProject::Framework)?
                .to_string();
            smol::fs::write(path.join("Water.lock"), lockfile)
                .await
                .map_err(FailToCreateProject::Scaffold)?;
            smol::fs::write(path.join("Cargo.lock"), contents)
                .await
                .map_err(FailToCreateProject::Scaffold)?;
        } else if let Some(checkout) = options.waterui_path.as_deref()
            && path.join(checkout).join("Cargo.lock").is_file()
            && let Some(canonical) = framework
                .canonical_lock(path)
                .await
                .map_err(FailToCreateProject::Framework)?
        {
            let contents = canonical
                .lock()
                .map_err(FailToCreateProject::Framework)?
                .to_string();
            smol::fs::write(path.join("Cargo.lock"), contents)
                .await
                .map_err(FailToCreateProject::Scaffold)?;
        }
        Ok(())
    }

    async fn scaffold_project(
        host: &Host,
        path: PathBuf,
        mut options: CreateOptions,
    ) -> Result<Self, FailToCreateProject> {
        // Derive crate name from display name
        let crate_name = options.crate_name()?;
        let has_explicit_framework = options.framework.is_some();
        let (framework, lockfile) = options
            .resolve_framework(host)
            .await
            .map_err(FailToCreateProject::Framework)?;
        let apple = Self::scaffold_apple_config(&options, &framework)
            .map_err(FailToCreateProject::Framework)?;
        let cargo_config = framework
            .cargo_config(&path, apple.deployment_targets())
            .await
            .map_err(FailToCreateProject::Framework)?;

        // Framework validation precedes directory creation so a rejected
        // local checkout leaves nothing behind; on `init` the directory
        // already exists and this is a no-op.
        smol::fs::create_dir_all(&path)
            .await
            .map_err(FailToCreateProject::CreateDir)?;

        // The canonical local source slots a `waterui_path` checkout
        // declares are validated once here — a malformed slot is an error,
        // never a silent remote fallback during template rendering.
        let workspace_members = match &options.waterui_path {
            Some(checkout) => crate::framework::checkout_member_packages(&path.join(checkout))
                .map_err(FailToCreateProject::LocalSources)?,
            None => Vec::new(),
        };
        let local_sources = crate::templates::project_local_backend_sources(
            options.waterui_path.as_deref(),
            &path,
            workspace_members,
        )
        .await
        .map_err(FailToCreateProject::LocalSources)?;

        // Build template context for root files
        let ctx = TemplateContext::for_create_options(
            host,
            &options,
            crate_name.clone(),
            &framework,
            &local_sources,
        );

        // The assets root is derived once and shared with both the scaffold and
        // the manifest, so the created directory and `Water.toml` cannot disagree.
        let assets_path = default_assets_path();

        // Scaffold root files (Cargo.toml, src/lib.rs, .gitignore, assets/README.md)
        templates::root::scaffold(&path, &ctx, &assets_path)
            .await
            .map_err(FailToCreateProject::Scaffold)?;
        write_channel_file(
            &path.join(".cargo/config.toml"),
            Some(cargo_config.to_string().as_bytes()),
        )
        .await
        .map_err(FailToCreateProject::Scaffold)?;

        // `.mcp.json` lets MCP clients launched in the project root find
        // `water mcp` without any user configuration.
        crate::mcp::ensure_mcp_json(&path)
            .await
            .map_err(FailToCreateProject::Scaffold)?;
        // `.claude/skills/waterui/` pairs with `.mcp.json` so agent clients
        // start with documentation matching the project's framework revision.
        if !has_explicit_framework
            || ctx.framework.local_checkout_root().is_some()
            || crate::project_model::skill::is_cached_for(host, &ctx.framework)
                .await
                .map_err(|error| FailToCreateProject::Scaffold(std::io::Error::other(error)))?
        {
            crate::project_model::skill::ensure_project_skill(host, &path, &ctx.framework)
                .await
                .map_err(|error| FailToCreateProject::Scaffold(std::io::Error::other(error)))?;
        }
        Self::write_scaffold_lockfiles(&path, &ctx.framework, &options, lockfile).await?;

        let manifest = Self::scaffold_manifest(&options, framework, assets_path, apple);

        // Save Water.toml
        manifest.save(&path).await?;

        // Initialize git repository if not already in one
        Self::ensure_git_init(host, &path).await?;

        let managed_backends_root = crate::water_dir::project_build_cache_dir(host, &path)
            .await
            .map_err(FailToCreateProject::BuildCache)?;
        let facts = Facts::new(host, &path, &Self::facts_dir(&managed_backends_root))
            .map_err(FailToCreateProject::BuildCache)?;

        let cargo_layout = if let Some(framework) = &manifest.framework {
            let layout = resolve_cargo_layout(
                host,
                &path,
                Some(framework.clone()),
                CargoResolution::Update,
            )
            .await
            .map_err(FailToCreateProject::Framework)?;
            futures_util::future::ready(Ok::<CargoLayout, String>(layout))
                .boxed()
                .shared()
        } else {
            cargo_layout_resolution(&facts, &path, None, true)
        };
        Ok(Self {
            host: host.clone(),
            root: path,
            manifest,
            crate_name,
            cargo_layout,
            facts,
            cargo_resolve_permits: Arc::new(async_lock::Semaphore::new(
                Self::CARGO_RESOLVE_PERMITS,
            )),
            framework: Arc::new(async_lock::OnceCell::new()),
            managed_backends_root,
            backends: Backends::default(),
            local_sources,
            has_water_manifest: true,
            has_app_entry: true,
        })
    }

    /// The `[apple]` section a scaffold records. A bundled web frontend
    /// installs a navigation policy, which only compiles at the Apple OS
    /// version the framework names; the project declares it so every build and
    /// the generated Cargo config agree.
    fn scaffold_apple_config(
        options: &CreateOptions,
        framework: &ResolvedFramework,
    ) -> eyre::Result<AppleConfig> {
        if options.web.is_some() {
            Ok(AppleConfig::new(
                framework.web_frontend_apple_deployment_targets()?,
            ))
        } else {
            Ok(AppleConfig::default())
        }
    }

    /// The `Water.toml` a scaffold records: the create options' identity and
    /// web section, the resolved framework's channel when it names one.
    fn scaffold_manifest(
        options: &CreateOptions,
        framework: ResolvedFramework,
        assets_path: String,
        apple: AppleConfig,
    ) -> Manifest {
        Manifest {
            package: Package {
                name: options.name.clone(),
                bundle_identifier: options.bundle_identifier.clone(),
                assets_path,
                accessory: false,
                embedded: false,
            },
            platforms: BTreeMap::new(),
            hydrolysis: None,
            waterui_path: options
                .waterui_path
                .as_ref()
                .map(|p| p.display().to_string()),
            // The scaffold's copy of the checkout's tables is identical to the
            // checkout's, which the first open adopts and records.
            waterui_patches: cargo_toml::PatchSet::new(),
            // A local checkout's framework is a filesystem source — never
            // persisted; `waterui_path` above is the record.
            framework: framework.channel().is_some().then_some(framework),
            permissions: BTreeMap::default(),
            app: None,
            theme: None,
            launch: None,
            web: options
                .web
                .as_ref()
                .map(|scaffold| web::WebConfig::new(scaffold.package_manager)),
            apple,
            network: crate::network::NetworkConfig::default(),
            links: crate::links::LinksConfig::default(),
            signing: SigningConfig::default(),
            assets: None,
            app_values: crate::assets::AppValuesConfig::default(),
            ota: None,
        }
    }

    /// Ensure the project is initialized with git.
    ///
    /// Checks if the project directory is already part of a git repository.
    /// If not, initializes a new git repository.
    async fn ensure_git_init(host: &Host, path: &Path) -> Result<(), FailToCreateProject> {
        // Check if already in a git repository

        let mut cmd = git::command(host).map_err(FailToCreateProject::GitStatus)?;

        let is_in_git = command(&mut cmd, host.std_output())
            .args(["rev-parse", "--git-dir"])
            .current_dir(path)
            .output()
            .await
            .map_err(FailToCreateProject::GitStatus)?
            .status
            .success();

        if !is_in_git {
            // Initialize a new git repository
            let mut cmd = git::command(host).map_err(FailToCreateProject::GitInit)?;
            command(&mut cmd, host.std_output())
                .args(["init"])
                .current_dir(path)
                .status()
                .await
                .map_err(FailToCreateProject::GitInit)?;
        }

        Ok(())
    }

    /// Open a `WaterUI` project located at the specified path.
    ///
    /// This loads both the `Water.toml` manifest and the `Cargo.toml` file.
    /// The managed backends in `backends` — those the caller's target
    /// platforms need — are initialised; the accessor of a
    /// backend not selected returns `None`.
    ///
    /// # Errors
    /// - `FailToOpenProject::Manifest`: If there was an error opening the `Water.toml` manifest.
    /// - `FailToOpenProject::CargoManifest`: If there was an error reading the `Cargo.toml` file.
    /// - `FailToOpenProject::MissingCrateName`: If the crate name is missing in `Cargo.toml`.
    pub async fn open(
        host: &Host,
        path: impl AsRef<Path>,
        backends: ManagedBackends,
    ) -> Result<Self, FailToOpenProject> {
        Self::open_with_mode(host, path, OpenMode::Full, backends).await
    }

    /// Open a project for building, running, or packaging.
    ///
    /// Resolves the project's own font declarations before invoking Cargo or
    /// initializing backends — fetching what the font cache misses unless the
    /// host is offline, where a missing declared font fails.
    ///
    /// # Errors
    /// Returns [`FailToOpenProject::Fonts`] for unavailable declared fonts, or
    /// any error returned by [`Self::open`].
    pub async fn open_for_build(
        host: &Host,
        path: impl AsRef<Path>,
        backends: ManagedBackends,
    ) -> Result<Self, FailToOpenProject> {
        Self::open_with_mode(host, path, OpenMode::Build, backends).await
    }

    /// Open a project for preview dylib builds without initializing native app backends.
    ///
    /// Preview dylib builds only need the managed preview wrapper crate. Native
    /// backend initialization is reserved for support app projects that actually launch apps.
    ///
    /// # Errors
    /// - `FailToOpenProject::Manifest`: If there was an error opening the `Water.toml` manifest.
    /// - `FailToOpenProject::CargoManifest`: If there was an error reading the `Cargo.toml` file.
    /// - `FailToOpenProject::MissingCrateName`: If the crate name is missing in `Cargo.toml`.
    pub async fn open_for_preview_build(
        host: &Host,
        path: impl AsRef<Path>,
    ) -> Result<Self, FailToOpenProject> {
        Self::open_with_mode(host, path, OpenMode::PreviewBuild, ManagedBackends::NONE).await
    }

    /// Open a project or library crate for preview builds with explicit managed
    /// backends enabled (such as Hydrolysis).
    ///
    /// # Errors
    /// Returns [`FailToOpenProject`] if `Cargo.toml` cannot be read or the
    /// framework checkout cannot be resolved.
    pub async fn open_for_preview_build_with_backends(
        host: &Host,
        path: impl AsRef<Path>,
        backends: ManagedBackends,
    ) -> Result<Self, FailToOpenProject> {
        Self::open_with_mode(host, path, OpenMode::PreviewBuild, backends).await
    }

    /// Whether this project has an on-disk `Water.toml` manifest.
    #[must_use]
    pub const fn has_water_manifest(&self) -> bool {
        self.has_water_manifest
    }

    /// Whether the target crate exposes a top-level `app(env)` composition root.
    #[must_use]
    pub const fn has_app_entry(&self) -> bool {
        self.has_app_entry
    }

    /// Keep the checkout's entries in a local-checkout project's `[patch]`
    /// tables current, beside the project's own.
    ///
    /// Cargo applies `[patch]` only from the workspace it builds, so a project
    /// on a `waterui_path` carries a copy of the checkout's tables, and the
    /// copy has to follow the checkout: a fork pin moves, an entry is added or
    /// dropped, and a project scaffolded earlier would otherwise build a graph
    /// the checkout no longer produces, silently. `Water.toml` records the
    /// copy last written under `waterui_patches`, so the entries the CLI owns
    /// are known exactly: they are replaced with the checkout's current set,
    /// and every other entry is the project's own and stays (#1997). An entry
    /// identical to the checkout's is the checkout's. A project entry for a
    /// crate the checkout patches differently overrides it, as Cargo's root
    /// `[patch]` does: the checkout's entry is not written beside it, and the
    /// override is logged. The manifests are rewritten only when they change,
    /// so an up-to-date project stays untouched.
    ///
    /// A project that is itself a member of the checkout's workspace — every
    /// example in this repository — needs no copy, because the
    /// tables Cargo reads are the checkout's own. Writing one anyway put a
    /// `[patch.crates-io]` table into a member manifest, where Cargo ignores it
    /// and says so on every single build.
    async fn refresh_local_patches(
        project_root: &Path,
        waterui_path: &Path,
        written: &cargo_toml::PatchSet,
        members: &[CheckoutMember],
    ) -> eyre::Result<()> {
        let project_root = project_root.to_path_buf();
        let waterui_path = waterui_path.to_path_buf();
        let written = written.clone();
        let members = members.to_vec();
        unblock(move || {
            let checkout = project_root.join(&waterui_path);
            let patch_root = templates::patch_manifest_dir(&project_root)?;
            if same_directory(&patch_root, &checkout)? {
                return Ok(());
            }
            if !same_directory(&patch_root, &project_root)? {
                // Cargo reads `[patch]` from `patch_root` and nothing this
                // function writes into the project could change that, so the
                // honest move is to say which manifest the tables belong in
                // rather than write a copy that is read by nobody.
                eyre::bail!(
                    "This project is a member of the Cargo workspace at {}, so Cargo reads \
                     [patch] from {} and ignores any copy here. Move the WaterUI checkout's \
                     [patch] tables — the ones in {} — into that workspace manifest, or take \
                     the project out of that workspace.",
                    patch_root.display(),
                    patch_root.join("Cargo.toml").display(),
                    checkout.join("Cargo.toml").display(),
                );
            }
            let cargo_path = project_root.join("Cargo.toml");
            let text = std::fs::read_to_string(&cargo_path)?;
            let current = CargoManifest::from_slice(text.as_bytes())?.patch;
            let next = templates::local_framework_patches(&project_root, &waterui_path, &members)?;
            let own = crate::patch_tables::beyond(&current, &written);
            let own = crate::patch_tables::beyond(&own, &next);
            // The checkout's entries the project does not override: exactly
            // what this refresh writes, and so what it records.
            let copy = crate::patch_tables::without(&next, &own);
            let tables = crate::patch_tables::merge(next, own.clone());
            if current != tables {
                // Only the checkout's entries are rewritten; the project's own
                // keep their spelling.
                let mut document: toml_edit::DocumentMut = text.parse()?;
                let copied = crate::patch_tables::beyond(&current, &own);
                crate::framework::rewrite_patch_tables(&mut document, &copied, &copy)?;
                std::fs::write(&cargo_path, document.to_string())?;
                info!(
                    path = %cargo_path.display(),
                    "Refreshed the [patch] tables from the local checkout"
                );
            }
            if written != copy {
                let water_path = project_root.join("Water.toml");
                let mut water: toml_edit::DocumentMut =
                    std::fs::read_to_string(&water_path)?.parse()?;
                water.remove(WATERUI_PATCHES_KEY);
                // Rendered the way `Manifest::save` renders the whole file —
                // one `[waterui_patches.<source>.<crate>]` table per entry —
                // then spliced in, so the rest of the file keeps its spelling.
                let mut rendered: toml_edit::DocumentMut =
                    toml::to_string_pretty(&WateruiPatchesRecord { patches: &copy })?.parse()?;
                if let Some(record) = rendered.remove(WATERUI_PATCHES_KEY) {
                    water[WATERUI_PATCHES_KEY] = record;
                }
                std::fs::write(&water_path, water.to_string())?;
            }
            Ok(())
        })
        .await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "each open mode is one linear sequence; splitting the dispatch would scatter the mode table"
    )]
    async fn open_with_mode(
        host: &Host,
        path: impl AsRef<Path>,
        open_mode: OpenMode,
        backends: ManagedBackends,
    ) -> Result<Self, FailToOpenProject> {
        use crate::backend::Backend;

        let total_start = std::time::Instant::now();
        let path = path.as_ref().to_path_buf();

        let manifest_start = std::time::Instant::now();
        let water_toml_path = path.join("Water.toml");
        let (manifest, has_water_manifest, auto_detected_waterui_path, preloaded_crate_name) =
            if open_mode == OpenMode::PreviewBuild && !water_toml_path.exists() {
                let cargo_path = path.join("Cargo.toml");
                let cargo_manifest = unblock(move || CargoManifest::from_path(cargo_path))
                    .await
                    .map_err(FailToOpenProject::CargoManifest)?;
                let crate_name = cargo_manifest
                    .package
                    .map(|p| p.name)
                    .ok_or(FailToOpenProject::MissingCrateName)
                    .and_then(|value| {
                        CrateName::try_from(value).map_err(FailToOpenProject::InvalidCrateName)
                    })?;
                let waterui_path = detect_library_waterui_path(host, &path)
                    .await
                    .map_err(FailToOpenProject::Framework)?;
                (
                    synthetic_preview_manifest(&crate_name, waterui_path),
                    false,
                    true,
                    Some(crate_name),
                )
            } else {
                let mut manifest = Manifest::open(water_toml_path)
                    .await
                    .map_err(FailToOpenProject::Manifest)?;
                let auto_detected = if open_mode == OpenMode::PreviewBuild
                    && manifest.waterui_path.is_none()
                    && manifest.framework.is_none()
                {
                    let waterui_path = detect_library_waterui_path(host, &path)
                        .await
                        .map_err(FailToOpenProject::Framework)?;
                    manifest.waterui_path = Some(waterui_path);
                    true
                } else {
                    false
                };
                (manifest, true, auto_detected, None)
            };
        if open_mode == OpenMode::Build {
            crate::assets::validate_manifest_fonts(host, &manifest, &path)
                .await
                .map_err(FailToOpenProject::Fonts)?;
        }
        if let Some(framework) = &manifest.framework {
            framework
                .validate_cli(host)
                .map_err(FailToOpenProject::Framework)?;
        }
        info!(
            path = %path.display(),
            open_mode = ?open_mode,
            has_water_manifest,
            elapsed_ms = manifest_start.elapsed().as_millis(),
            "Project::open loaded manifest"
        );

        let build_cache_start = std::time::Instant::now();
        let managed_backends_root = crate::water_dir::ensure_project_build_cache(host, &path)
            .await
            .map_err(FailToOpenProject::BuildCache)?;
        info!(
            path = %path.display(),
            open_mode = ?open_mode,
            elapsed_ms = build_cache_start.elapsed().as_millis(),
            "Project::open ensured project build cache"
        );
        let facts = Facts::new(host, &path, &Self::facts_dir(&managed_backends_root))
            .map_err(FailToOpenProject::BuildCache)?;

        let workspace_members = match &manifest.waterui_path {
            Some(local) => local_checkout_members(&facts, &path.join(local))
                .await
                .map_err(FailToOpenProject::Framework)?,
            None => Vec::new(),
        };
        let local_sources = crate::templates::project_local_backend_sources(
            manifest.waterui_path.as_deref().map(Path::new),
            &path,
            workspace_members,
        )
        .await
        .map_err(FailToOpenProject::LocalSources)?;
        if has_water_manifest
            && !auto_detected_waterui_path
            && let Some(local) = &manifest.waterui_path
        {
            Self::refresh_local_patches(
                &path,
                Path::new(local),
                &manifest.waterui_patches,
                local_sources.workspace_members(),
            )
            .await
            .map_err(FailToOpenProject::LocalPatches)?;
        }

        let crate_name = if let Some(crate_name) = preloaded_crate_name {
            crate_name
        } else {
            let cargo_path = path.join("Cargo.toml");
            let cargo_manifest_start = std::time::Instant::now();
            let cargo_manifest = unblock(move || CargoManifest::from_path(cargo_path))
                .await
                .map_err(FailToOpenProject::CargoManifest)?;
            info!(
                path = %path.display(),
                open_mode = ?open_mode,
                elapsed_ms = cargo_manifest_start.elapsed().as_millis(),
                "Project::open loaded Cargo.toml"
            );
            cargo_manifest
                .package
                .map(|p| p.name)
                .ok_or(FailToOpenProject::MissingCrateName)
                .and_then(|value| {
                    CrateName::try_from(value).map_err(FailToOpenProject::InvalidCrateName)
                })?
        };

        let has_app_entry = if open_mode == OpenMode::PreviewBuild {
            let root = path.clone();
            unblock(move || detect_crate_has_app_entry(&root)).await
        } else {
            true
        };

        let cargo_layout = cargo_layout_resolution(
            &facts,
            &path,
            manifest.framework.clone(),
            manifest.waterui_path.is_some(),
        );
        cargo_layout
            .clone()
            .await
            .map_err(|error| FailToOpenProject::Framework(eyre::eyre!(error)))?;

        let mut project = Self {
            host: host.clone(),
            root: path,
            manifest,
            crate_name,
            cargo_layout,
            facts,
            cargo_resolve_permits: Arc::new(async_lock::Semaphore::new(
                Self::CARGO_RESOLVE_PERMITS,
            )),
            framework: Arc::new(async_lock::OnceCell::new()),
            managed_backends_root,
            backends: Backends::default(),
            local_sources,
            has_water_manifest,
            has_app_entry,
        };

        // Initialize the managed backends the caller selected.
        // Always re-scaffold templates on each run to pick up manifest changes (e.g., permissions)
        // Build cache (build/, .gradle/, DerivedData/) is preserved since scaffold only writes template files
        //
        // Skip backend initialization when:
        // 1. Running inside Xcode's sandboxed build script phase (WATERUI_SKIP_RUST_BUILD=1)
        // 2. Running inside any sandbox (sandbox-exec sets __XCODE_BUILT_PRODUCTS_DIR_PATHS or similar)
        // 3. Xcode is the current build tool (ACTION env var is set by Xcode)
        let skip_backend_init = project
            .host()
            .env("WATERUI_SKIP_RUST_BUILD")
            .is_some_and(|value| value == "1")
            || project.host().env("ACTION").is_some() // Xcode sets this during builds
            || project.host().env("XCODE_PRODUCT_BUILD_VERSION").is_some();

        if !skip_backend_init && matches!(open_mode, OpenMode::Full | OpenMode::Build) {
            // Rendering target-derived scaffolds is not part of opening a
            // project: the Apple companion is rendered by the path that builds
            // it (`scaffold_apple_companion`), so `water clean`, `water fetch`
            // and backend inits never resolve a dependency graph here.

            if backends.apple() {
                let apple_backend_start = std::time::Instant::now();
                let apple_backend = AppleBackend::init(&project)
                    .await
                    .map_err(FailToOpenProject::BackendInit)?;
                info!(
                    path = %project.root.display(),
                    elapsed_ms = apple_backend_start.elapsed().as_millis(),
                    "Project::open initialized Apple backend"
                );
                project.backends.set_apple(apple_backend);
            }
        }

        info!(
            path = %project.root.display(),
            open_mode = ?open_mode,
            elapsed_ms = total_start.elapsed().as_millis(),
            "Project::open completed"
        );

        Ok(project)
    }
}

fn synthetic_preview_manifest(crate_name: &CrateName, waterui_path: String) -> Manifest {
    let sanitized: String = crate_name
        .as_str()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let bundle_identifier = BundleIdentifier::try_from(format!("dev.waterui.preview.{sanitized}"))
        .unwrap_or_else(|_| {
            BundleIdentifier::try_from("dev.waterui.preview.crate".to_string())
                .expect("fallback bundle identifier is valid")
        });
    Manifest {
        package: Package {
            name: crate_name.as_str().to_string(),
            bundle_identifier,
            assets_path: "assets".to_string(),
            accessory: false,
            embedded: false,
        },
        platforms: BTreeMap::new(),
        hydrolysis: None,
        waterui_path: Some(waterui_path),
        waterui_patches: cargo_toml::PatchSet::new(),
        framework: None,
        permissions: BTreeMap::default(),
        app: None,
        theme: None,
        launch: None,
        web: None,
        apple: AppleConfig::default(),
        network: crate::network::NetworkConfig::default(),
        signing: SigningConfig::default(),
        assets: None,
        app_values: crate::assets::AppValuesConfig::default(),
        links: crate::links::LinksConfig::default(),
        ota: None,
    }
}

fn is_waterui_workspace_root(dir: &Path) -> bool {
    let cargo_toml = dir.join("Cargo.toml");
    let Ok(manifest) = CargoManifest::from_path(&cargo_toml) else {
        return false;
    };
    manifest.workspace.is_some()
        && manifest
            .package
            .as_ref()
            .is_some_and(|pkg| pkg.name == "waterui")
}

async fn detect_library_waterui_path(host: &Host, crate_dir: &Path) -> eyre::Result<String> {
    let canonical = canonicalize_dir(crate_dir).await?;
    for ancestor in canonical.ancestors() {
        if is_waterui_workspace_root(ancestor) {
            if let Some(rel) = pathdiff::diff_paths(ancestor, &canonical) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                return Ok(if rel_str.is_empty() {
                    ".".to_string()
                } else {
                    rel_str
                });
            }
            return Ok(ancestor.display().to_string());
        }
    }

    let mut command = cargo_metadata::MetadataCommand::new();
    command.current_dir(&canonical);
    let metadata = host.cargo_metadata(&command).await?;
    for package in &metadata.packages {
        if package.name.as_str() == "waterui"
            && let Some(dir) = package.manifest_path.as_std_path().parent()
            && is_waterui_workspace_root(dir)
        {
            return Ok(dir.display().to_string());
        }
    }

    eyre::bail!(
        "{} has no `Water.toml` and no local or git `waterui` workspace checkout in its Cargo graph",
        canonical.display()
    )
}

fn detect_crate_has_app_entry(crate_dir: &Path) -> bool {
    let lib_path = crate_dir.join("src/lib.rs");
    let Ok(source) = std::fs::read_to_string(&lib_path) else {
        return false;
    };
    source.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.starts_with("pub fn app(")
            || trimmed.starts_with("pub fn app<")
            || trimmed.starts_with("pub fn app ")
            || (trimmed.starts_with("pub use ")
                && (trimmed.contains("::app;")
                    || trimmed.contains("::app,")
                    || trimmed.contains(" as app;")))
    })
}

struct ChannelWorkspace {
    workspace_root: PathBuf,
    is_workspace: bool,
    all_members: Vec<PathBuf>,
    waterui_members: Vec<PathBuf>,
    primary_member: PathBuf,
}

struct WateruiMemberChannelState {
    dir: PathBuf,
    water_path: PathBuf,
    water: toml_edit::DocumentMut,
    previous: Manifest,
    previous_patches: cargo_toml::PatchSet,
}

async fn canonicalize_dir(path: &Path) -> eyre::Result<PathBuf> {
    let path = path.to_path_buf();
    unblock(move || {
        dunce::canonicalize(&path)
            .wrap_err_with(|| format!("cannot canonicalize {}", path.display()))
    })
    .await
}

fn extend_patch_set(target: &mut cargo_toml::PatchSet, source: &cargo_toml::PatchSet) {
    for (registry, dependencies) in source {
        let table = target.entry(registry.clone()).or_default();
        for (name, dependency) in dependencies {
            table
                .entry(name.clone())
                .or_insert_with(|| dependency.clone());
        }
    }
}

fn channel_selection_fingerprint(
    manifest: &Manifest,
) -> eyre::Result<(Option<String>, Option<String>)> {
    let framework = manifest
        .framework()
        .map(toml::to_string)
        .transpose()
        .wrap_err("cannot serialize framework selection")?;
    Ok((framework, manifest.waterui_path().map(str::to_owned)))
}

fn channel_selection_summary(manifest: &Manifest) -> String {
    manifest.framework().map_or_else(
        || {
            manifest.waterui_path().map_or_else(
                || "none".to_owned(),
                |path| format!("local checkout {path}"),
            )
        },
        ToString::to_string,
    )
}

async fn resolve_channel_workspace(host: &Host, path: &Path) -> eyre::Result<ChannelWorkspace> {
    let canonical_path = canonicalize_dir(path).await?;
    let mut command = cargo_metadata::MetadataCommand::new();
    command.current_dir(&canonical_path).no_deps();
    let metadata = host.cargo_metadata(&command).await?;
    let workspace_root = canonicalize_dir(metadata.workspace_root.as_std_path()).await?;

    let member_ids: BTreeSet<_> = metadata.workspace_members.iter().collect();
    let mut all_members_set = BTreeSet::new();
    for package in &metadata.packages {
        if member_ids.contains(&package.id)
            && let Some(dir) = package.manifest_path.as_std_path().parent()
        {
            all_members_set.insert(canonicalize_dir(dir).await?);
        }
    }
    let all_members: Vec<PathBuf> = all_members_set.into_iter().collect();

    let root_cargo_text = smol::fs::read_to_string(workspace_root.join("Cargo.toml")).await?;
    let root_cargo: toml_edit::DocumentMut = root_cargo_text.parse()?;
    let is_workspace = root_cargo.contains_key("workspace");

    let mut waterui_members = Vec::new();
    for member in &all_members {
        if smol::fs::metadata(member.join("Water.toml")).await.is_ok() {
            waterui_members.push(member.clone());
        }
    }

    let primary_member = if waterui_members.contains(&canonical_path) {
        canonical_path
    } else if canonical_path == workspace_root && is_workspace {
        waterui_members.first().cloned().ok_or_else(|| {
            eyre::eyre!(
                "no Water.toml found in Cargo workspace at {}",
                workspace_root.display()
            )
        })?
    } else {
        eyre::bail!(
            "{} does not contain Water.toml and is not the Cargo workspace root ({})",
            canonical_path.display(),
            workspace_root.display()
        );
    };

    Ok(ChannelWorkspace {
        workspace_root,
        is_workspace,
        all_members,
        waterui_members,
        primary_member,
    })
}

async fn inspect_workspace_channel_manifest(
    layout: &ChannelWorkspace,
) -> eyre::Result<(PathBuf, Manifest)> {
    let mut manifests = Vec::with_capacity(layout.waterui_members.len());
    for member in &layout.waterui_members {
        let manifest = Manifest::open(member.join("Water.toml")).await?;
        let fingerprint = channel_selection_fingerprint(&manifest)?;
        let summary = channel_selection_summary(&manifest);
        manifests.push((member.clone(), manifest, fingerprint, summary));
    }
    let Some(first) = manifests.first() else {
        eyre::bail!(
            "no Water.toml found in Cargo workspace at {}",
            layout.workspace_root.display()
        );
    };
    let first_fingerprint = &first.2;
    if manifests
        .iter()
        .any(|(_, _, fingerprint, _)| fingerprint != first_fingerprint)
    {
        let details = manifests
            .iter()
            .map(|(member, _, _, summary)| {
                let label = member
                    .strip_prefix(&layout.workspace_root)
                    .unwrap_or(member);
                format!("{}: {summary}", label.display())
            })
            .collect::<Vec<_>>()
            .join(", ");
        eyre::bail!(
            "WaterUI members in the Cargo workspace at {} disagree on their framework \
             selection ({details}); run `water channel <channel>` to synchronize them",
            layout.workspace_root.display()
        );
    }
    let (member_dir, manifest, _, _) = manifests
        .into_iter()
        .next()
        .expect("checked non-empty above");
    Ok((member_dir, manifest))
}

async fn resolve_manifest_framework(
    host: &Host,
    manifest: &Manifest,
    manifest_dir: &Path,
) -> eyre::Result<ResolvedFramework> {
    if let Some(framework) = manifest.framework() {
        let framework = framework.clone().validated().map_err(|error| {
            eyre::eyre!(
                "Water.toml records a framework selection waterui-cli {} cannot scaffold: {error:#}",
                env!("CARGO_PKG_VERSION")
            )
        })?;
        framework.validate_cli(host)?;
        return Ok(framework);
    }
    let Some(waterui_path) = manifest.waterui_path() else {
        eyre::bail!(
            "the project records no framework selection; run `water channel` \
             to select one or point `waterui_path` at a checkout"
        );
    };
    let joined = manifest_dir.join(waterui_path);
    let root = unblock(move || dunce::canonicalize(joined)).await?;
    ResolvedFramework::for_local_checkout(host, &root).await
}

#[cfg(test)]
async fn apply_channel_selection(
    host: &Host,
    root: &Path,
    framework: ResolvedFramework,
    declared: &AppleDeploymentTargets,
    updates: Vec<(PathBuf, Option<Vec<u8>>)>,
) -> eyre::Result<()> {
    apply_channel_selection_in_workspace(host, root, root, framework, &[(root, declared)], updates)
        .await
}

async fn apply_channel_selection_in_workspace(
    host: &Host,
    workspace_root: &Path,
    validation_root: &Path,
    framework: ResolvedFramework,
    config_members: &[(&Path, &AppleDeploymentTargets)],
    mut updates: Vec<(PathBuf, Option<Vec<u8>>)>,
) -> eyre::Result<()> {
    for &(member_root, declared) in config_members {
        updates.push((
            member_root.join(".cargo/config.toml"),
            Some(
                framework
                    .cargo_config(member_root, declared)
                    .await?
                    .to_string()
                    .into_bytes(),
            ),
        ));
    }
    let mut previous = BTreeMap::new();
    for file in updates
        .iter()
        .map(|(file, _)| file.clone())
        .chain([workspace_root.join("Cargo.lock")])
    {
        let contents = match smol::fs::read(&file).await {
            Ok(contents) => Some(contents),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        previous.insert(file, contents);
    }
    let result = async {
        for (file, contents) in &updates {
            write_channel_file(file, contents.as_deref()).await?;
        }
        resolve_cargo_layout(
            host,
            validation_root,
            Some(framework),
            CargoResolution::Update,
        )
        .await?;
        Ok(())
    }
    .await;
    if let Err(error) = result {
        for (file, contents) in previous {
            write_channel_file(&file, contents.as_deref())
                .await
                .map_err(|restore| {
                    eyre::eyre!("{error}; could not restore {}: {restore}", file.display())
                })?;
        }
        return Err(error);
    }
    Ok(())
}

async fn write_channel_file(path: &Path, contents: Option<&[u8]>) -> std::io::Result<()> {
    match contents {
        Some(contents) => {
            if let Some(parent) = path.parent() {
                smol::fs::create_dir_all(parent).await?;
            }
            smol::fs::write(path, contents).await
        }
        None => match smol::fs::remove_file(path).await {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        },
    }
}

/// The `cargo metadata` invocation a [`CargoLayout`] is read from: run in
/// `current_dir`, so Cargo loads that directory's configuration, and
/// handed `application_manifest` — the spelling [`package_at_manifest`]
/// looks the application package up by.
fn cargo_layout_command(
    current_dir: &Path,
    application_manifest: &Path,
    mode: CargoResolution,
) -> cargo_metadata::MetadataCommand {
    let mut command = cargo_metadata::MetadataCommand::new();
    command
        .current_dir(current_dir)
        .manifest_path(application_manifest);
    match mode {
        CargoResolution::Local => {
            command.no_deps();
        }
        CargoResolution::Locked => {
            command.other_options(vec!["--locked".to_string()]);
        }
        CargoResolution::Update => {}
    }
    command
}

/// Resolve the layout with a fresh `cargo metadata` run — the path for
/// the commands whose purpose is to change the resolve (`create`,
/// channel selection), which must never replay a recorded one.
async fn resolve_cargo_layout(
    host: &Host,
    current_dir: &Path,
    framework: Option<ResolvedFramework>,
    mode: CargoResolution,
) -> eyre::Result<CargoLayout> {
    let application_manifest = application_manifest(current_dir).await?;
    let mut metadata = host
        .cargo_metadata(&cargo_layout_command(
            current_dir,
            &application_manifest,
            mode,
        ))
        .await?;
    if mode == CargoResolution::Update {
        let lockfile = metadata.workspace_root.as_std_path().join("Cargo.lock");
        if lockfile_has_multiple_unused_patches(&lockfile).await? {
            // Cargo < 1.102 resolves unused registry patches through
            // `FuturesUnordered` and writes `[[patch.unused]]` in async
            // completion order when the sparse index cache is cold
            // (rust-lang/cargo#17375), which then causes the very next
            // `--locked` invocation to fail once the cache is warm. Running
            // one offline pass against the cache just populated by the pass
            // above rewrites `Cargo.lock` into the deterministic order the
            // installed Cargo expects under `--locked`.
            let mut stabilize = cargo_layout_command(current_dir, &application_manifest, mode);
            stabilize.other_options(vec!["--offline".to_string()]);
            metadata = host.cargo_metadata(&stabilize).await?;
        }
    }
    let water_lock = match &framework {
        Some(framework) if framework.channel() != Some(FrameworkChannel::Stable) => {
            Some(smol::fs::read(current_dir.join("Water.lock")).await?)
        }
        _ => None,
    };
    cargo_layout_from(
        host,
        &application_manifest,
        framework.as_ref(),
        &metadata,
        water_lock.as_deref(),
    )
}

async fn lockfile_has_multiple_unused_patches(lockfile: &Path) -> eyre::Result<bool> {
    let contents = match smol::fs::read_to_string(lockfile).await {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let lock: cargo_lock::Lockfile = contents.parse()?;
    Ok(lock.patch.unused.len() > 1)
}

/// The project's [`CargoLayout`] as a [`Fact`]: the small answer a
/// build replays instead of the whole `cargo metadata` document.
struct CargoLayoutFact {
    current_dir: PathBuf,
    mode: CargoResolution,
    framework: Option<ResolvedFramework>,
}

impl Fact for CargoLayoutFact {
    const KIND: &'static str = "cargo-layout";
    /// The project directory and how its resolve may move; the framework
    /// selection is `Water.toml`'s, an input of every fact.
    type Question = (PathBuf, CargoResolution);
    type Value = CargoLayout;

    fn question(&self) -> Self::Question {
        (self.current_dir.clone(), self.mode)
    }

    async fn resolve(&self, scope: &Scope<'_>) -> eyre::Result<CargoLayout> {
        let application_manifest = application_manifest(&self.current_dir).await?;
        let metadata = scope
            .cargo_metadata(&cargo_layout_command(
                &self.current_dir,
                &application_manifest,
                self.mode,
            ))
            .await?;
        let water_lock = match &self.framework {
            Some(framework) if framework.channel() != Some(FrameworkChannel::Stable) => Some(
                scope
                    .read(&self.current_dir.join("Water.lock"))
                    .await?
                    .ok_or_else(|| {
                        eyre::eyre!(
                            "{} is missing",
                            self.current_dir.join("Water.lock").display()
                        )
                    })?,
            ),
            _ => None,
        };
        cargo_layout_from(
            scope.host(),
            &application_manifest,
            self.framework.as_ref(),
            &metadata,
            water_lock.as_deref(),
        )
    }
}

/// The layout `metadata` reports for the project whose manifest is
/// `application_manifest`, once the resolve is checked against the CLI and
/// — for a channel framework — the framework's lock, `water_lock`.
fn cargo_layout_from(
    host: &Host,
    application_manifest: &Path,
    framework: Option<&ResolvedFramework>,
    metadata: &cargo_metadata::Metadata,
    water_lock: Option<&[u8]>,
) -> eyre::Result<CargoLayout> {
    validate_resolved_cli(host, metadata, framework)?;
    if let Some(framework) = framework {
        framework.validate_public_api_dependencies(metadata)?;
        if let Some(lockfile) = water_lock {
            framework.validate_dependencies(metadata, lockfile)?;
        }
    }

    let root_package = package_at_manifest(metadata, application_manifest)?;
    let root_package_id = root_package.id.to_string();
    let root_package_version = root_package.version.to_string();
    let root_package_distribution = DistributionMetadata {
        authors: root_package.authors.clone(),
        license: root_package.license.clone(),
        description: root_package.description.clone(),
    };

    Ok(CargoLayout {
        target_dir: metadata.target_directory.clone().into_std_path_buf(),
        workspace_root: metadata.workspace_root.clone().into_std_path_buf(),
        root_package_id,
        root_package_version,
        root_package_distribution,
    })
}

/// The canonical path of the application manifest at `project_root` — the
/// one spelling every Cargo invocation that must find the application
/// package is handed through `--manifest-path`.
///
/// Cargo reports a package's `manifest_path` lexically derived from the
/// manifest path it was given, or from its working directory when given
/// none, and never canonicalizes it. A project directory can be spelled
/// many ways — through a symlink, or on Windows with an 8.3 short-name
/// component such as `C:\Users\RUNNER~1\...` — so a manifest path
/// derived from the working directory cannot be compared with one this
/// CLI derived itself. Handing Cargo this path makes its report and the
/// lookup in [`package_at_manifest`] the same string by construction.
/// `dunce`, not `std::fs::canonicalize`, because on Windows the standard
/// one returns an extended-length `\\?\` path no other tool spells.
async fn application_manifest(project_root: &Path) -> eyre::Result<PathBuf> {
    let manifest = project_root.join("Cargo.toml");
    unblock(move || {
        dunce::canonicalize(&manifest)
            .wrap_err_with(|| format!("cannot canonicalize {}", manifest.display()))
    })
    .await
}

/// The package whose manifest is `application_manifest`, as returned by
/// [`application_manifest`] and handed to the `cargo metadata` run that
/// produced `metadata`.
fn package_at_manifest<'a>(
    metadata: &'a cargo_metadata::Metadata,
    application_manifest: &Path,
) -> eyre::Result<&'a cargo_metadata::Package> {
    metadata
        .packages
        .iter()
        .find(|package| {
            // Cargo may report the manifest under a verbatim `\\?\`-prefixed
            // spelling where `application_manifest` carries the ordinary one.
            dunce::simplified(package.manifest_path.as_std_path()) == application_manifest
        })
        .ok_or_else(|| {
            eyre::eyre!(
                "Cargo metadata omitted the application package at {}",
                application_manifest.display()
            )
        })
}

/// Run `cargo tree` for the application package rooted at `project_root`'s
/// manifest, over the given edge kinds, and return the `{p}`-formatted tree.
///
/// Every triple in `targets` rides the same resolve as its own `--target`
/// flag — one `cargo tree` invocation answers a whole serving set, and the
/// printed union is exactly the per-target union because a package line
/// names its source, never the target that selected it. `package_spec` is
/// the application package's resolved id — [`CargoLayout`] carries it at
/// open for every evaluation this project runs.
///
/// `locked` passes `--locked` to the resolve: trees that are read-only input —
/// the shared pinned-framework checkout — must fail loudly on a stale
/// committed lockfile instead of letting cargo rewrite it in place.
async fn cargo_tree(
    host: &Host,
    project_root: &Path,
    package_spec: &str,
    edges: &str,
    targets: &[Triple],
    locked: bool,
) -> eyre::Result<String> {
    let application_manifest = application_manifest(project_root).await?;
    let mut tree = host.command("cargo")?;
    tree.arg("tree")
        .arg("--manifest-path")
        .arg(&application_manifest)
        .arg("--package")
        .arg(package_spec)
        .arg("--edges")
        .arg(edges)
        .arg("--prefix")
        .arg("none")
        .arg("--format")
        .arg("{p}\t{f}")
        .current_dir(project_root);
    for target in targets {
        tree.arg("--target").arg(target.to_string());
    }
    if locked {
        tree.arg("--locked");
    }
    let output = tree.output().await?;
    if !output.status.success() {
        return Err(eyre::eyre!(
            "failed to resolve runtime dependency graph for {}: {}",
            application_manifest.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    String::from_utf8(output.stdout)
        .map_err(|error| eyre::eyre!("Cargo runtime dependency graph is not UTF-8: {error}"))
}

/// The application's `cargo tree --edges <edges>` evaluation for a target
/// set, as a [`Fact`].
struct CargoTree {
    project_root: PathBuf,
    /// The application package's resolved id, the `--package` spec.
    package: String,
    /// The workspace lockfile the evaluation resolves against.
    lockfile: PathBuf,
    edges: &'static str,
    /// The `--target` set, sorted and deduplicated.
    targets: Vec<Triple>,
    permits: Arc<async_lock::Semaphore>,
}

impl Fact for CargoTree {
    const KIND: &'static str = "cargo-tree-v2";
    /// The project root, package spec, edge kinds and target set.
    type Question = (PathBuf, String, String, Vec<String>);
    /// The `{p}\t{f}` lines Cargo printed.
    type Value = String;

    fn question(&self) -> Self::Question {
        (
            self.project_root.clone(),
            self.package.clone(),
            self.edges.to_owned(),
            self.targets.iter().map(ToString::to_string).collect(),
        )
    }

    /// Cargo reads the application manifest, the lockfile, and the
    /// manifest of every path package the tree printed.
    async fn resolve(&self, scope: &Scope<'_>) -> eyre::Result<String> {
        let _permit = self.permits.acquire_arc().await;
        scope.toolchain(&self.project_root);
        let tree = cargo_tree(
            scope.host(),
            &self.project_root,
            &self.package,
            self.edges,
            &self.targets,
            false,
        )
        .await?;
        scope.manifests([
            dunce::canonicalize(self.project_root.join("Cargo.toml"))?,
            self.lockfile.clone(),
        ]);
        scope.manifests(
            tree.lines()
                .filter_map(tree_package_directory)
                .map(|directory| directory.join("Cargo.toml")),
        );
        Ok(tree)
    }
}

/// The producer metadata `[package.metadata.waterui.wpe-runtime]` declares,
/// decoded as a typed value so a malformed or overflowing ABI fails serde
/// decoding rather than truncating.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct WpeRuntimeMetadata {
    /// The `WebKit` version the package pins.
    pub version: String,
    /// The published runtime's identity — the `wpe-runtime-<version>-<identity>`
    /// release tag water-rs/browsers publishes its artifacts under.
    pub identity: String,
    /// The bridge ABI the package declares.
    pub bridge_abi: u32,
    /// The package-relative directory the bridge sources live in.
    pub native_source: PathBuf,
}

/// What a resolved WPE package is, before the domain type attaches the
/// target.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ResolvedWpePackage {
    /// The resolved package name.
    pub package_name: String,
    /// The resolved package version.
    pub package_version: String,
    /// The directory holding the package's manifest.
    pub manifest_directory: PathBuf,
    /// The producer metadata, decoded.
    pub declared: WpeRuntimeMetadata,
}

/// The `waterui-browser-wpe` package one resolved application graph reaches,
/// with the producer metadata the staging contract reads.
struct WpeRuntimePackage {
    project_root: PathBuf,
    manifest: PathBuf,
    root_package_id: String,
    target: String,
    permits: Arc<async_lock::Semaphore>,
}

impl Fact for WpeRuntimePackage {
    const KIND: &'static str = "wpe-runtime-package";
    type Question = (PathBuf, PathBuf, String, String);
    type Value = ResolvedWpePackage;

    fn question(&self) -> Self::Question {
        (
            self.project_root.clone(),
            self.manifest.clone(),
            self.root_package_id.clone(),
            self.target.clone(),
        )
    }

    /// Cargo reads the application manifest, the lockfile, and the manifest
    /// of every package the resolve reaches.
    async fn resolve(&self, scope: &Scope<'_>) -> eyre::Result<ResolvedWpePackage> {
        let metadata = {
            let _permit = self.permits.acquire_arc().await;
            let mut command = cargo_metadata::MetadataCommand::new();
            command
                .current_dir(&self.project_root)
                .manifest_path(&self.manifest)
                .other_options(vec!["--filter-platform".to_string(), self.target.clone()]);
            scope.cargo_metadata(&command).await?
        };
        let package = select_wpe_package(&metadata, &self.root_package_id, &self.target)?;
        let manifest_directory = package
            .manifest_path
            .parent()
            .ok_or_else(|| eyre::eyre!("waterui-browser-wpe manifest path has no parent"))?
            .as_std_path()
            .to_path_buf();
        let declared: WpeRuntimeMetadata =
            serde_json::from_value(package.metadata["waterui"]["wpe-runtime"].clone())
                .wrap_err("waterui-browser-wpe declares malformed wpe-runtime metadata")?;
        scope.manifests([package.manifest_path.as_std_path().to_path_buf()]);
        Ok(ResolvedWpePackage {
            package_name: package.name.as_str().to_owned(),
            package_version: package.version.to_string(),
            manifest_directory,
            declared,
        })
    }
}

/// Every package reachable from the root through normal dependency edges —
/// dev and build dependencies excluded — deduplicated by package ID. The
/// graph's root package is not itself part of the result.
pub(crate) fn normal_dependency_packages<'m>(
    metadata: &'m cargo_metadata::Metadata,
    root_package_id: &str,
) -> eyre::Result<Vec<&'m cargo_metadata::Package>> {
    let resolve = metadata
        .resolve
        .as_ref()
        .ok_or_else(|| eyre::eyre!("cargo metadata returned no resolve graph"))?;
    let root = resolve
        .nodes
        .iter()
        .find(|node| node.id.to_string() == root_package_id)
        .ok_or_else(|| {
            eyre::eyre!("the resolved graph holds no node for root package {root_package_id}")
        })?;
    let mut packages = std::collections::BTreeMap::new();
    let mut stack = vec![root];
    let mut visited = std::collections::BTreeSet::new();
    visited.insert(root.id.clone());
    while let Some(node) = stack.pop() {
        for dependency in node.deps.iter().filter(|dependency| {
            dependency
                .dep_kinds
                .iter()
                .any(|kind| kind.kind == cargo_metadata::DependencyKind::Normal)
        }) {
            let package = metadata
                .packages
                .iter()
                .find(|package| package.id == dependency.pkg)
                .ok_or_else(|| {
                    eyre::eyre!(
                        "the resolved graph references a package {} that metadata omits",
                        dependency.pkg
                    )
                })?;
            packages.entry(package.id.to_string()).or_insert(package);
            let next = resolve
                .nodes
                .iter()
                .find(|node| node.id == dependency.pkg)
                .ok_or_else(|| {
                    eyre::eyre!(
                        "the resolved graph references a node {} it omits",
                        dependency.pkg
                    )
                })?;
            if visited.insert(next.id.clone()) {
                stack.push(next);
            }
        }
    }
    Ok(packages.into_values().collect())
}

/// The `waterui-browser-wpe` package `root_package_id`'s resolved graph for
/// `target` reaches through normal dependency edges — pure over the
/// `cargo metadata` document so synthetic graphs exercise it directly.
///
/// Normal edges only: dev and build dependencies do not reach the runtime
/// the application actually links. Candidates deduplicate on package id — a
/// diamond reaching one package through two parents is not an ambiguity —
/// while two distinct versions error.
fn select_wpe_package<'m>(
    metadata: &'m cargo_metadata::Metadata,
    root_package_id: &str,
    target: &str,
) -> eyre::Result<&'m cargo_metadata::Package> {
    let found: Vec<&'m cargo_metadata::Package> =
        normal_dependency_packages(metadata, root_package_id)?
            .into_iter()
            .filter(|package| package.name.as_str() == "waterui-browser-wpe")
            .collect();
    match found.as_slice() {
        [package] => Ok(*package),
        [] => eyre::bail!(
            "the resolved graph for {target} reaches no waterui-browser-wpe through normal edges"
        ),
        _ => eyre::bail!(
            "the resolved graph for {target} reaches {} distinct waterui-browser-wpe versions; \
             unify the dependency before staging a runtime",
            found.len()
        ),
    }
}

/// Every package's enabled features in a manifest's resolved graph for
/// one target — the answer `Project::generated_manifest_features` replays
/// instead of the whole `cargo metadata --filter-platform` document.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct ResolvedManifestFeatures {
    pub(crate) enabled: BTreeMap<String, BTreeSet<String>>,
    pub(crate) declared: BTreeMap<String, BTreeSet<String>>,
}

struct ManifestFeatures {
    manifest: PathBuf,
    target: String,
    features: Vec<String>,
    permits: Arc<async_lock::Semaphore>,
}

impl Fact for ManifestFeatures {
    const KIND: &'static str = "manifest-features";
    type Question = (PathBuf, String, Vec<String>);
    type Value = ResolvedManifestFeatures;

    fn question(&self) -> Self::Question {
        (
            self.manifest.clone(),
            self.target.clone(),
            self.features.clone(),
        )
    }

    async fn resolve(&self, scope: &Scope<'_>) -> eyre::Result<Self::Value> {
        let metadata = {
            let _permit = self.permits.acquire_arc().await;
            let mut command = cargo_metadata::MetadataCommand::new();
            command
                .manifest_path(&self.manifest)
                .other_options(vec!["--filter-platform".to_string(), self.target.clone()]);
            command.features(cargo_metadata::CargoOpt::SomeFeatures(
                self.features.clone(),
            ));
            scope.cargo_metadata(&command).await?
        };
        resolved_manifest_features(&metadata)
    }
}

fn resolved_manifest_features(
    metadata: &cargo_metadata::Metadata,
) -> eyre::Result<ResolvedManifestFeatures> {
    let resolve = metadata
        .resolve
        .as_ref()
        .ok_or_else(|| eyre::eyre!("cargo metadata returned no resolve graph"))?;
    let roots: Vec<_> = metadata
        .root_package()
        .map_or_else(|| metadata.workspace_packages(), |root| vec![root]);
    if roots.is_empty() {
        eyre::bail!("the generated build manifest has no packages");
    }
    let mut packages: BTreeMap<_, _> = BTreeMap::new();
    for root in roots {
        packages.insert(&root.id, root.name.as_str());
        for package in normal_dependency_packages(metadata, root.id.repr.as_str())? {
            packages.insert(&package.id, package.name.as_str());
        }
    }
    let mut features: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for node in &resolve.nodes {
        if let Some(name) = packages.get(&node.id) {
            features
                .entry((*name).to_owned())
                .or_default()
                .extend(node.features.iter().map(ToString::to_string));
        }
    }
    let mut declared: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for package in &metadata.packages {
        if packages.contains_key(&package.id) {
            declared
                .entry(package.name.to_string())
                .or_default()
                .extend(package.features.keys().map(ToString::to_string));
        }
    }
    Ok(ResolvedManifestFeatures {
        enabled: features,
        declared,
    })
}

/// The framework's local source roots — directories whose packages are the
/// framework's, never the user's own code:
///
/// - the resolved framework's local checkout — `Source::Local`, the
///   `waterui_path` project;
/// - `waterui_path` itself: `refresh_local_patches` copies its `[patch]`
///   tables into the project's manifest and the generated manifests resolve
///   backend crates through it whether or not a channel is recorded
///   alongside, so a recorded framework plus a checkout still builds the
///   framework from there;
/// - the `path` entries of the checkout's own `[patch]` tables, recorded
///   project-root-relative under `waterui_patches` — an entry escaping the
///   checkout (`path = "../sibling"`) still resolves inside the framework's
///   source.
///
/// Channel and git sources name no local root and contribute nothing. Every
/// root is canonicalized: `cargo tree` prints a path package's directory as
/// the dependency declared it, symlinks included, so nothing here may be
/// compared against it before both sides are canonical.
///
/// # Errors
///
/// Returns an error naming the framework source whose canonicalization
/// fails.
fn framework_local_roots(
    project_root: &Path,
    manifest: &Manifest,
    framework: &ResolvedFramework,
) -> eyre::Result<BTreeSet<PathBuf>> {
    let mut candidates = Vec::new();
    if let Some(root) = framework.local_checkout_root() {
        candidates.push(root.to_path_buf());
    }
    // `waterui_patches` is the record of the checkout's `[patch]` tables that
    // `refresh_local_patches` maintains while `waterui_path` is set; older
    // manifests switched to a channel may still carry the record, so it names
    // framework sources only alongside the path it was written for.
    if let Some(local) = &manifest.waterui_path {
        candidates.push(project_root.join(local));
        for dependency in manifest
            .waterui_patches
            .values()
            .flat_map(std::collections::BTreeMap::values)
        {
            if let cargo_toml::Dependency::Detailed(detail) = dependency
                && let Some(path) = &detail.path
            {
                candidates.push(project_root.join(path));
            }
        }
    }
    let mut roots = BTreeSet::new();
    for root in candidates {
        let root = dunce::canonicalize(&root).wrap_err_with(|| {
            format!(
                "the framework source {} cannot be canonicalized",
                root.display()
            )
        })?;
        roots.insert(root);
    }
    Ok(roots)
}

/// The `{p}` lines a `cargo tree` evaluation printed for each package name —
/// every occurrence, in print order. `[profile.dev.package.<name>]` keys on
/// the name alone, so a name's entries stay together until classification.
type LinkedPackages = BTreeMap<String, Vec<String>>;

/// The application package's resolved id at `project_root` — the spec
/// [`cargo_tree`] passes to `--package`. [`CargoLayout`] carries the same
/// value for every [`Project`] evaluation; this is the standalone path for
/// callers that have no open project.
#[cfg(test)]
async fn application_package_spec(
    host: &Host,
    project_root: &Path,
    locked: bool,
) -> eyre::Result<String> {
    let application_manifest = application_manifest(project_root).await?;
    let mut command = cargo_metadata::MetadataCommand::new();
    command.no_deps().manifest_path(&application_manifest);
    if locked {
        command.other_options(vec!["--locked".to_string()]);
    }
    let metadata = host.cargo_metadata(&command).await?;
    Ok(package_at_manifest(&metadata, &application_manifest)?
        .id
        .to_string())
}

#[cfg(test)]
async fn resolve_linked_runtime_packages(
    host: &Host,
    project_root: PathBuf,
    target: &Triple,
    locked: bool,
) -> eyre::Result<LinkedPackages> {
    let package_spec = application_package_spec(host, &project_root, locked).await?;
    let tree = cargo_tree(
        host,
        &project_root,
        &package_spec,
        "normal",
        std::slice::from_ref(target),
        locked,
    )
    .await?;
    Ok(linked_packages_from_tree(&tree))
}

/// The `{p}` lines of a normal-edge `cargo tree` evaluation keyed by
/// package name — every printed occurrence, in print order. A multi-target
/// invocation prints one tree per `--target`, blank lines separating the
/// blocks; the union across blocks is the union across targets.
fn linked_packages_from_tree(tree: &str) -> LinkedPackages {
    let mut linked: LinkedPackages = BTreeMap::new();
    for line in tree.lines() {
        let stripped = line.strip_suffix(" (*)").unwrap_or(line);
        let package = stripped.split('\t').next().unwrap_or(stripped);
        let Some(name) = package.split_ascii_whitespace().next() else {
            continue;
        };
        // A package repeated in the graph prints again — a path `foo` beside
        // a registry `foo` included — and every occurrence is kept:
        // `[profile.dev.package.<name>]` keys on the name alone, so whichever
        // line kept the path must not be lost to print order.
        linked
            .entry(name.to_string())
            .or_default()
            .push(package.to_string());
    }

    linked
}

/// Feature names turned on inside the application's normal-edge subtree,
/// resolved from `cargo tree --edges normal --format "{p}\t{f}"`.
#[cfg(test)]
async fn resolve_enabled_features(
    host: &Host,
    project_root: PathBuf,
    target: &Triple,
    locked: bool,
) -> eyre::Result<BTreeSet<String>> {
    let package_spec = application_package_spec(host, &project_root, locked).await?;
    let tree = cargo_tree(
        host,
        &project_root,
        &package_spec,
        "normal",
        std::slice::from_ref(target),
        locked,
    )
    .await?;
    Ok(enabled_features_from_tree(&tree))
}

/// The feature names reported by `cargo tree --edges normal --format "{p}\t{f}"`
/// (and legacy `--edges features` fixtures of the form `<pkg> feature "<name>"`).
fn enabled_features_from_tree(tree: &str) -> BTreeSet<String> {
    let mut features = BTreeSet::new();
    for raw in tree.lines() {
        let node = raw.strip_suffix(" (*)").unwrap_or(raw);
        if let Some((_, feature_list)) = node.split_once('\t') {
            for feature in feature_list.split(',').filter(|entry| !entry.is_empty()) {
                features.insert(feature.to_string());
            }
        } else if let Some(feature) = node
            .split_once(" feature \"")
            .and_then(|(_, rest)| rest.strip_suffix('"'))
        {
            features.insert(feature.to_string());
        }
    }
    features
}

fn package_enables_feature_in_tree(tree: &str, package: &str, feature: &str) -> bool {
    let expected = format!("{package} feature \"{feature}\"");
    tree.lines().any(|raw| {
        let line = raw.strip_suffix(" (*)").unwrap_or(raw);
        if let Some((pkg_part, feature_list)) = line.split_once('\t') {
            pkg_part.split_ascii_whitespace().next() == Some(package)
                && feature_list.split(',').any(|entry| entry == feature)
        } else {
            line == expected
        }
    })
}

/// The package directory a `cargo tree --format {p}` (or `{p}\t{f}`) line's annotation
/// carries, when it names a path package. The `{p}` grammar on Cargo 1.99 is
/// `name vX [annotations] [*]`: a path package annotates its directory as a
/// bare absolute path — `mymacro v0.1.0 (proc-macro) (/checkouts/mymacro)` —
/// a git source annotates `git+…`, a registry package annotates nothing, a
/// repeated package ends in ` (*)`, and a directory is printed unescaped,
/// parentheses included.
fn tree_package_directory(entry: &str) -> Option<PathBuf> {
    let entry = entry.strip_suffix(" (*)").unwrap_or(entry);
    let entry = entry.split('\t').next().unwrap_or(entry);
    let mut line = entry.strip_suffix(" (*)").unwrap_or(entry);
    // `(proc-macro)` sits ahead of the path annotation on Cargo 1.99, but a
    // version that prints it last is handled the same way: strip it as a
    // suffix either way and the remaining last group is the source.
    if let Some(stripped) = line.strip_suffix(" (proc-macro)") {
        line = stripped;
    }
    let line = line.strip_suffix(')')?;
    // The source annotation is the line's last parenthesised group — it
    // closes the line — but a directory printed raw may itself contain
    // parentheses, so the group's opening ` (` boundary cannot be located
    // positionally. Of the boundaries present, the first whose contents form
    // an absolute path is the annotation's: a marker like `(proc-macro)`
    // leaves a remainder that is never absolute.
    for (boundary, _) in line.match_indices(" (") {
        let directory = &line[boundary + 2..];
        if Path::new(directory).is_absolute() {
            return Some(PathBuf::from(directory));
        }
    }
    None
}

/// The project's own packages read out of the resolved `{p}` graph:
/// `crate_name` — the app crate, always, even when its own manifest lies
/// inside the framework checkout the way the in-tree examples do — plus
/// every other package whose name has at least one occurrence that is a path
/// package outside `framework_roots`. Channel and git packages carry no
/// path, so the directory condition excludes them on its own; a name is
/// checked against every occurrence because `[profile.dev.package.<name>]`
/// keys on the name alone — a path `foo` beside a registry `foo` is the
/// project's own code whatever the print order.
///
/// `cargo tree` prints a path package's directory as the dependency declared
/// it — symlinks included — so it is canonicalized before the
/// `starts_with` comparison, the same canonicalization the framework roots
/// already went through. A directory that does not resolve is an error
/// naming it.
fn project_packages_from_tree(
    crate_name: &str,
    tree: &LinkedPackages,
    framework_roots: &BTreeSet<PathBuf>,
) -> eyre::Result<BTreeSet<String>> {
    let mut packages = BTreeSet::from([crate_name.to_string()]);
    for (name, entries) in tree {
        if name.as_str() == crate_name {
            continue;
        }
        for entry in entries {
            let Some(directory) = tree_package_directory(entry) else {
                continue;
            };
            let directory = dunce::canonicalize(&directory).wrap_err_with(|| {
                format!(
                    "the path package directory {} cannot be canonicalized",
                    directory.display()
                )
            })?;
            if framework_roots
                .iter()
                .any(|root| directory.starts_with(root))
            {
                continue;
            }
            // The name is a project package: the override applies to every
            // occurrence anyway, so the rest need no evaluation.
            packages.insert(name.clone());
            break;
        }
    }
    Ok(packages)
}

#[cfg(test)]
mod project_package_tests {
    use super::*;

    #[test]
    fn tree_package_directory_reads_only_absolute_annotations() {
        // `cargo tree --edges normal --format {p}` lines observed on Cargo
        // 1.99.0 (b940084d7): a path proc-macro prints `(proc-macro)` ahead
        // of its directory, a repeated package ends in ` (*)`, a directory
        // containing parentheses prints raw, and a registry package
        // annotates nothing. The format prints the platform's own absolute
        // paths, so the fixtures anchor theirs under a temp dir — a
        // `/workspace` or `/private/tmp` literal is absolute only on Unix.
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        let probe = temp.path().join("p2072-tree-probe");
        let weird = probe.join("weird (dir)");
        let cases = [
            (
                format!("app v0.1.0 ({})", workspace.join("app").display()),
                Some(workspace.join("app")),
            ),
            (
                format!("dep v0.1.0 ({}) (*)", workspace.join("dep").display()),
                Some(workspace.join("dep")),
            ),
            (
                format!(
                    "mymacro v0.1.0 (proc-macro) ({})",
                    probe.join("mymacro").display()
                ),
                Some(probe.join("mymacro")),
            ),
            (
                format!("weirdname v0.1.0 ({})", weird.display()),
                Some(weird),
            ),
            (
                format!(
                    "bitflags v2.9.4 ({})",
                    probe.join("bitflags-fork").display()
                ),
                Some(probe.join("bitflags-fork")),
            ),
            ("serde v1.0.229".to_string(), None),
            ("bitflags v2.13.2".to_string(), None),
            ("serde_derive v1.0.229 (proc-macro)".to_string(), None),
            ("proc-macro2 v1.0.107 (*)".to_string(), None),
            (
                "wgpu v26.0.0 (git+https://github.com/gfx-rs/wgpu?rev=abc#abc)".to_string(),
                None,
            ),
        ];
        for (entry, expected) in cases {
            assert_eq!(tree_package_directory(&entry), expected, "entry: {entry}");
        }
    }

    /// A `water create` app gives the app crate: registry and git packages
    /// carry no path, so nothing else qualifies.
    #[test]
    fn project_packages_keep_only_path_packages() {
        let temp = tempfile::tempdir().expect("tempdir");
        let app = temp.path().join("workspace").join("app");
        std::fs::create_dir_all(&app).expect("app dir");
        let dep = temp.path().join("my_dep");
        std::fs::create_dir_all(&dep).expect("dep dir");
        let tree = BTreeMap::from([
            (
                "app".to_string(),
                vec![format!("app v0.1.0 ({})", app.display())],
            ),
            (
                "my_dep".to_string(),
                vec![format!("my_dep v0.1.0 ({})", dep.display())],
            ),
            ("serde".to_string(), vec!["serde v1.0.228".to_string()]),
            (
                "wgpu".to_string(),
                vec!["wgpu v26.0.0 (git+https://github.com/gfx-rs/wgpu?rev=abc#abc)".to_string()],
            ),
        ]);
        assert_eq!(
            project_packages_from_tree("app", &tree, &BTreeSet::new())
                .expect("path packages resolve"),
            BTreeSet::from(["app".to_string(), "my_dep".to_string()])
        );
    }

    /// A package whose manifest lies inside the `waterui_path` checkout root
    /// belongs to the framework, whatever the package is — except the app
    /// crate itself, which an in-tree example puts there on purpose.
    #[test]
    fn project_packages_exclude_the_framework_checkout() {
        let temp = tempfile::tempdir().expect("tempdir");
        let checkout = temp.path().join("checkout");
        std::fs::create_dir_all(checkout.join("waterui/core")).expect("framework dirs");
        let app = temp.path().join("workspace").join("app");
        std::fs::create_dir_all(&app).expect("app dir");
        let my_dep = temp.path().join("my_dep");
        std::fs::create_dir_all(&my_dep).expect("dep dir");
        let framework_roots =
            BTreeSet::from([dunce::canonicalize(&checkout).expect("checkout canonicalizes")]);
        let tree = BTreeMap::from([
            (
                "app".to_string(),
                vec![format!("app v0.1.0 ({})", app.display())],
            ),
            (
                "my_dep".to_string(),
                vec![format!("my_dep v0.1.0 ({})", my_dep.display())],
            ),
            (
                "waterui".to_string(),
                vec![format!(
                    "waterui v0.6.0 ({})",
                    checkout.join("waterui").display()
                )],
            ),
            (
                "waterui-core".to_string(),
                vec![format!(
                    "waterui-core v0.6.0 ({})",
                    checkout.join("waterui/core").display()
                )],
            ),
        ]);
        assert_eq!(
            project_packages_from_tree("app", &tree, &framework_roots)
                .expect("path packages resolve"),
            BTreeSet::from(["app".to_string(), "my_dep".to_string()])
        );

        let gallery = checkout.join("waterui/examples/gallery");
        std::fs::create_dir_all(&gallery).expect("example dir");
        let example_tree = BTreeMap::from([
            (
                "waterui-example-gallery".to_string(),
                vec![format!(
                    "waterui-example-gallery v0.1.0 ({})",
                    gallery.display()
                )],
            ),
            (
                "waterui".to_string(),
                vec![format!(
                    "waterui v0.6.0 ({})",
                    checkout.join("waterui").display()
                )],
            ),
        ]);
        assert_eq!(
            project_packages_from_tree("waterui-example-gallery", &example_tree, &framework_roots)
                .expect("path packages resolve"),
            BTreeSet::from(["waterui-example-gallery".to_string()])
        );
    }

    /// `cargo tree` prints a path package's directory as declared — symlinks
    /// included — while the framework roots were canonicalized. A checkout
    /// reached through a symlinked parent must still classify as framework.
    #[cfg(unix)]
    #[test]
    fn project_packages_canonicalize_the_tree_directories() {
        let temp = tempfile::tempdir().expect("tempdir");
        let checkout = temp.path().join("real/checkout");
        std::fs::create_dir_all(checkout.join("waterui")).expect("framework dirs");
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(temp.path().join("real"), &alias).expect("symlink");
        let aliased_checkout = alias.join("checkout");
        let framework_roots = BTreeSet::from([
            dunce::canonicalize(&aliased_checkout).expect("checkout canonicalizes")
        ]);
        let app = temp.path().join("workspace").join("app");
        std::fs::create_dir_all(&app).expect("app dir");
        let tree = BTreeMap::from([
            (
                "app".to_string(),
                vec![format!("app v0.1.0 ({})", app.display())],
            ),
            (
                "waterui".to_string(),
                vec![format!(
                    "waterui v0.6.0 ({})",
                    aliased_checkout.join("waterui").display()
                )],
            ),
        ]);
        assert_eq!(
            project_packages_from_tree("app", &tree, &framework_roots)
                .expect("path packages resolve"),
            BTreeSet::from(["app".to_string()])
        );
    }

    /// A path package whose directory cannot be canonicalized is an error
    /// naming that directory.
    #[test]
    fn project_packages_fail_on_an_unresolvable_directory() {
        // The directory must be absolute on every platform and guaranteed
        // missing: a not-yet-created path under a fresh temp dir is both.
        let temp = tempfile::tempdir().expect("tempdir");
        let missing = temp.path().join("missing").join("path").join("package");
        let tree = BTreeMap::from([(
            "my_dep".to_string(),
            vec![format!("my_dep v0.1.0 ({})", missing.display())],
        )]);
        let error = project_packages_from_tree("app", &tree, &BTreeSet::new())
            .expect_err("an unresolvable directory is an error");
        assert!(
            error.to_string().contains(&missing.display().to_string()),
            "the error names the directory: {error}"
        );
    }

    /// `[profile.dev.package.<name>]` keys on the package name alone, so a
    /// name whose occurrences mix a path package with a registry one is the
    /// project's own code whichever line `cargo tree` printed first.
    #[test]
    fn project_packages_classify_a_name_by_every_occurrence() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fork = temp.path().join("bitflags-fork");
        std::fs::create_dir_all(&fork).expect("fork dir");
        let path_line = format!("bitflags v2.9.4 ({})", fork.display());
        for entries in [
            vec!["bitflags v2.13.2".to_string(), path_line.clone()],
            vec![path_line, "bitflags v2.13.2".to_string()],
        ] {
            let tree = BTreeMap::from([("bitflags".to_string(), entries)]);
            assert_eq!(
                project_packages_from_tree("app", &tree, &BTreeSet::new())
                    .expect("path packages resolve"),
                BTreeSet::from(["app".to_string(), "bitflags".to_string()])
            );
        }
    }

    /// A checkout `[patch]` path escaping the checkout (`path =
    /// "../sibling"`) is recorded project-root-relative under
    /// `waterui_patches`, and the directory it resolves to is the
    /// framework's — a package inside it is excluded from the project's own
    /// packages.
    #[test]
    fn framework_roots_include_an_escaping_patch() {
        let temp = tempfile::tempdir().expect("tempdir");
        let project_root = temp.path();
        let checkout = project_root.join("vendor/waterui");
        // `../sibling` declared by the checkout names the directory beside
        // it, recorded project-root-relative as
        // `vendor/waterui/../sibling`.
        let sibling = project_root.join("vendor/sibling");
        std::fs::create_dir_all(&checkout).expect("checkout dir");
        std::fs::create_dir_all(sibling.join("crates/sibling_crate")).expect("sibling dirs");
        let mut manifest = Manifest::new(Package {
            name: "Test App".to_string(),
            bundle_identifier: crate::project_types::BundleIdentifier::try_from("dev.test.app")
                .expect("bundle identifier"),
            assets_path: "assets".to_string(),
            accessory: false,
            embedded: false,
        });
        manifest.waterui_path = Some("vendor/waterui".to_string());
        manifest.waterui_patches.insert(
            "crates-io".to_string(),
            BTreeMap::from([(
                "sibling_crate".to_string(),
                cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                    path: Some("vendor/waterui/../sibling".to_string()),
                    ..cargo_toml::DependencyDetail::default()
                })),
            )]),
        );
        let framework = crate::framework::test_fixtures::stable_framework();
        let roots = framework_local_roots(project_root, &manifest, &framework)
            .expect("framework roots resolve");
        assert_eq!(
            roots,
            BTreeSet::from([
                dunce::canonicalize(&checkout).expect("checkout canonicalizes"),
                dunce::canonicalize(&sibling).expect("sibling canonicalizes"),
            ])
        );
        let tree = BTreeMap::from([(
            "sibling_crate".to_string(),
            vec![format!(
                "sibling_crate v0.1.0 ({})",
                sibling.join("crates/sibling_crate").display()
            )],
        )]);
        assert_eq!(
            project_packages_from_tree("app", &tree, &roots).expect("path packages resolve"),
            BTreeSet::from(["app".to_string()])
        );
    }
}

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use smol::{fs::read_to_string, unblock};
use waterui_assets_planner::{LaunchConfig, ThemeConfig};

use crate::{
    android::signing::AndroidSigningConfig,
    apple::backend::AppleBackend,
    backend::{Backend, Backends},
    build::{BuildOptions, BuildProfile},
    device::{Artifact, Device, FailToRun, RunOptions, Running},
    platform::{PackageOptions, TargetBackend, TargetPlatform},
    project_types::{BundleIdentifier, CrateName, PermissionKey, generated_crate_name},
    templates::{self, TemplateContext},
    utils::command,
    web,
};

/// The `Water.toml` key of [`Manifest::waterui_patches`].
const WATERUI_PATCHES_KEY: &str = "waterui_patches";

/// [`Manifest::waterui_patches`] alone, serialized to splice into an existing
/// `Water.toml`.
#[derive(Serialize)]
struct WateruiPatchesRecord<'a> {
    #[serde(
        rename = "waterui_patches",
        skip_serializing_if = "cargo_toml::PatchSet::is_empty"
    )]
    patches: &'a cargo_toml::PatchSet,
}

/// Configuration for a `WaterUI` project persisted to `Water.toml`.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Manifest {
    /// Package information.
    package: Package,
    /// Per-platform backend declarations (`[platforms.<platform>]`).
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "super::platforms::deserialize"
    )]
    platforms: BTreeMap<PlatformName, PlatformConfig>,
    /// Hydrolysis backend selections (`[hydrolysis]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hydrolysis: Option<crate::backend::HydrolysisConfig>,
    /// Path to local `WaterUI` repository for dev mode.
    /// When set, all backends will use this path instead of the published versions.
    #[serde(skip_serializing_if = "Option::is_none")]
    waterui_path: Option<String>,
    /// The `[patch]` entries the CLI last copied from the `waterui_path`
    /// checkout into the project's `Cargo.toml`. Every other entry there is
    /// the project's own — an override of a checkout entry included — which
    /// the next copy keeps.
    #[serde(default, skip_serializing_if = "cargo_toml::PatchSet::is_empty")]
    waterui_patches: cargo_toml::PatchSet,
    /// Exact framework and backend selection, resolved only by explicit version operations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    framework: Option<ResolvedFramework>,
    /// Permission configuration.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    permissions: BTreeMap<PermissionKey, PermissionEntry>,
    /// App-only configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    app: Option<AppConfig>,
    /// Cross-platform app theme slots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    theme: Option<ThemeConfig>,
    /// The launch screen shown until the app's first frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    launch: Option<LaunchConfig>,
    /// Web-frontend toolchain declarations (`[web]`); only the CLI reads this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    web: Option<web::WebConfig>,
    /// Apple platform declarations (`[apple]`): the deployment targets the
    /// project runs on and any app-level entitlements it claims.
    #[serde(default, skip_serializing_if = "AppleConfig::is_empty")]
    apple: AppleConfig,
    /// Cross-platform transport-security and cleartext HTTP declarations (`[network]`).
    #[serde(
        default,
        skip_serializing_if = "crate::network::NetworkConfig::is_empty"
    )]
    network: crate::network::NetworkConfig,
    /// Cross-platform custom URL schemes, Universal Links / App Links, and
    /// Passkey / Web Credentials declarations (`[links]`).
    #[serde(default, skip_serializing_if = "crate::links::LinksConfig::is_empty")]
    links: crate::links::LinksConfig,
    /// Assets the project bundles beyond what dependency crates declare for
    /// themselves (`[assets]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assets: Option<AssetsConfig>,
    /// Distribution signing configuration (`[signing]`).
    #[serde(default, skip_serializing_if = "SigningConfig::is_empty")]
    signing: SigningConfig,
    /// Values dependency crates request from the app (`[app_values]`):
    /// the Firebase configuration, Apple Pay merchant IDs, the Cast receiver.
    #[serde(
        default,
        skip_serializing_if = "crate::assets::AppValuesConfig::is_empty"
    )]
    app_values: crate::assets::AppValuesConfig,
    /// Over-the-air TypeScript bundle signing and update configuration (`[ota]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ota: Option<crate::ota::OtaConfig>,
}
impl Manifest {
    /// Package information.
    #[must_use]
    pub const fn package(&self) -> &Package {
        &self.package
    }

    /// Per-platform backend declarations (`[platforms.<platform>]`).
    #[must_use]
    pub const fn platforms(&self) -> &BTreeMap<PlatformName, PlatformConfig> {
        &self.platforms
    }

    /// Replace the per-platform backend declarations.
    pub fn set_platforms(&mut self, platforms: BTreeMap<PlatformName, PlatformConfig>) {
        self.platforms = platforms;
    }

    /// Hydrolysis backend selections (`[hydrolysis]`).
    #[must_use]
    pub const fn hydrolysis(&self) -> Option<&crate::backend::HydrolysisConfig> {
        self.hydrolysis.as_ref()
    }

    /// Set the Hydrolysis widget theme selection (`[hydrolysis] theme`).
    pub fn set_hydrolysis_theme(&mut self, theme: crate::backend::HydrolysisTheme) {
        self.hydrolysis
            .get_or_insert_with(crate::backend::HydrolysisConfig::default)
            .set_theme(theme);
    }

    /// Path to local `WaterUI` repository for dev mode.
    #[must_use]
    pub fn waterui_path(&self) -> Option<&str> {
        self.waterui_path.as_deref()
    }

    /// Update the local `WaterUI` repository path.
    pub fn set_waterui_path(&mut self, waterui_path: Option<String>) {
        self.waterui_path = waterui_path;
    }

    /// The `[patch]` entries the CLI last copied from the `waterui_path`
    /// checkout into the project's `Cargo.toml`.
    #[must_use]
    pub const fn waterui_patches(&self) -> &cargo_toml::PatchSet {
        &self.waterui_patches
    }

    /// Exact framework and backend selection, resolved only by explicit
    /// version operations.
    #[must_use]
    pub const fn framework(&self) -> Option<&ResolvedFramework> {
        self.framework.as_ref()
    }

    /// Record the resolved framework and backend selection.
    pub fn set_framework(&mut self, framework: Option<ResolvedFramework>) {
        self.framework = framework;
    }

    /// Permission configuration.
    #[must_use]
    pub const fn permissions(&self) -> &BTreeMap<PermissionKey, PermissionEntry> {
        &self.permissions
    }

    /// Transport-security and cleartext HTTP configuration (`[network]`).
    #[must_use]
    pub const fn network(&self) -> &crate::network::NetworkConfig {
        &self.network
    }

    /// Replace the transport-security and cleartext HTTP configuration.
    pub fn set_network(&mut self, network: crate::network::NetworkConfig) {
        self.network = network;
    }

    /// Deep link, Universal Link, App Link, and Passkey associated-domain
    /// configuration (`[links]`).
    #[must_use]
    pub const fn links(&self) -> &crate::links::LinksConfig {
        &self.links
    }

    /// Replace the deep link, Universal Link, App Link, and Passkey
    /// associated-domain configuration.
    pub fn set_links(&mut self, links: crate::links::LinksConfig) {
        self.links = links;
    }

    /// App-only configuration.
    #[must_use]
    pub const fn app(&self) -> Option<&AppConfig> {
        self.app.as_ref()
    }

    /// Cross-platform app theme slots.
    #[must_use]
    pub const fn theme(&self) -> Option<&ThemeConfig> {
        self.theme.as_ref()
    }

    /// The launch screen shown until the app's first frame.
    #[must_use]
    pub const fn launch(&self) -> Option<&LaunchConfig> {
        self.launch.as_ref()
    }

    /// Web-frontend toolchain declarations (`[web]`).
    #[must_use]
    pub const fn web(&self) -> Option<&web::WebConfig> {
        self.web.as_ref()
    }

    /// Over-the-air TypeScript bundle configuration (`[ota]`).
    #[must_use]
    pub const fn ota(&self) -> Option<&crate::ota::OtaConfig> {
        self.ota.as_ref()
    }

    /// Replace the over-the-air TypeScript bundle configuration (`[ota]`).
    pub fn set_ota(&mut self, ota: Option<crate::ota::OtaConfig>) {
        self.ota = ota.filter(|cfg| !cfg.is_empty());
    }

    /// Apple platform declarations (`[apple]`).
    #[must_use]
    pub const fn apple(&self) -> &AppleConfig {
        &self.apple
    }

    /// Assets the project bundles beyond what dependency crates declare
    /// (`[assets]`).
    #[must_use]
    pub const fn assets(&self) -> Option<&AssetsConfig> {
        self.assets.as_ref()
    }

    /// Distribution signing configuration (`[signing]`).
    #[must_use]
    pub const fn signing(&self) -> &SigningConfig {
        &self.signing
    }

    /// Values dependency crates request from the app (`[app_values]`).
    #[must_use]
    pub const fn app_values(&self) -> &crate::assets::AppValuesConfig {
        &self.app_values
    }

    /// Takes the package information out of the value.
    #[must_use]
    pub fn into_package(self) -> Package {
        self.package
    }
}

/// Signing configuration (`[signing]`).
///
/// Shared Apple team selection lives under `[signing.apple]`; platform signing
/// reads `[signing.macos]` and `[signing.android]` (`debug` / `release`).
/// A project that relies on host defaults leaves the table out; entries carry
/// no secrets — passwords and credentials live in the keychain or environment.
#[derive(Debug, Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SigningConfig {
    /// Shared Apple development & provisioning team (`[signing.apple]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    apple: Option<AppleSigningConfig>,
    /// macOS Developer ID distribution signing (`[signing.macos]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    macos: Option<MacosSigningConfig>,
    /// Android signing (`[signing.android.debug]` and `[signing.android.release]`).
    #[serde(default, skip_serializing_if = "option_android_signing_is_empty")]
    android: Option<AndroidSigningConfig>,
}

// `serde(skip_serializing_if = ...)` passes `&Option<T>` directly.
#[allow(clippy::ref_option)]
const fn option_android_signing_is_empty(android: &Option<AndroidSigningConfig>) -> bool {
    match android {
        Some(config) => config.is_empty(),
        None => true,
    }
}

impl SigningConfig {
    /// A `SigningConfig` carrying each of its fields.
    #[must_use]
    pub const fn new(
        apple: Option<AppleSigningConfig>,
        macos: Option<MacosSigningConfig>,
        android: Option<AndroidSigningConfig>,
    ) -> Self {
        Self {
            apple,
            macos,
            android,
        }
    }

    /// Shared Apple development & provisioning signing (`[signing.apple]`).
    #[must_use]
    pub const fn apple(&self) -> Option<&AppleSigningConfig> {
        self.apple.as_ref()
    }

    /// macOS Developer ID distribution signing (`[signing.macos]`).
    #[must_use]
    pub const fn macos(&self) -> Option<&MacosSigningConfig> {
        self.macos.as_ref()
    }

    /// Android signing (`[signing.android.debug]` and `[signing.android.release]`).
    #[must_use]
    pub const fn android(&self) -> Option<&AndroidSigningConfig> {
        self.android.as_ref()
    }
}

impl SigningConfig {
    /// Whether no platform carries signing configuration.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.apple.is_none()
            && self.macos.is_none()
            && option_android_signing_is_empty(&self.android)
    }

    /// The Apple Developer team configured under `[signing.apple]`, when set.
    #[must_use]
    pub fn apple_team_id(&self) -> Option<&str> {
        self.apple.as_ref().map(AppleSigningConfig::team_id)
    }

    /// The Apple Developer team for macOS distribution signing:
    /// `[signing.macos].team_id` when set, otherwise inherited from
    /// `[signing.apple].team_id`.
    #[must_use]
    pub fn macos_distribution_team_id(&self) -> Option<&str> {
        self.macos
            .as_ref()
            .and_then(MacosSigningConfig::team_id)
            .or_else(|| self.apple_team_id())
    }
}

/// Validate an Apple Developer Team ID (`[signing.apple].team_id` or
/// `[signing.macos].team_id`): non-empty uppercase ASCII letters and digits.
fn validate_apple_team_id(section: &str, value: &str) -> eyre::Result<()> {
    if value.is_empty() {
        eyre::bail!("{section}.team_id cannot be empty");
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
    {
        eyre::bail!(
            "{section}.team_id `{value}` must contain only uppercase ASCII letters and digits"
        );
    }
    Ok(())
}

fn deserialize_apple_team_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    validate_apple_team_id("[signing.apple]", &value).map_err(serde::de::Error::custom)?;
    Ok(value)
}

fn deserialize_optional_macos_team_id<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    if let Some(team_id) = &value {
        validate_apple_team_id("[signing.macos]", team_id).map_err(serde::de::Error::custom)?;
    }
    Ok(value)
}

/// Shared Apple signing configuration (`[signing.apple]`).
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AppleSigningConfig {
    /// The Apple Developer team ID used for Apple development signing and
    /// provisioning, and inherited by `[signing.macos]` when omitted there.
    #[serde(deserialize_with = "deserialize_apple_team_id")]
    team_id: String,
}

impl AppleSigningConfig {
    /// Build an `AppleSigningConfig`, validating `team_id`.
    ///
    /// # Errors
    /// Returns an error when `team_id` is empty or contains invalid characters.
    pub fn new(team_id: impl Into<String>) -> eyre::Result<Self> {
        let team_id = team_id.into();
        validate_apple_team_id("[signing.apple]", &team_id)?;
        Ok(Self { team_id })
    }

    /// The Apple Developer team ID.
    #[must_use]
    pub fn team_id(&self) -> &str {
        &self.team_id
    }
}

/// macOS Developer ID distribution signing (`[signing.macos]`).
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MacosSigningConfig {
    /// The Apple Developer team the package signs for — matched against the
    /// Developer ID Application certificate's subject organizational unit.
    /// When omitted, inherits `[signing.apple].team_id`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_macos_team_id"
    )]
    team_id: Option<String>,
    /// The `notarytool` keychain profile the submission authenticates with,
    /// created with `xcrun notarytool store-credentials`.
    notary_profile: String,
}
impl MacosSigningConfig {
    /// A `MacosSigningConfig` carrying each of its fields.
    ///
    /// # Errors
    /// Returns an error when `team_id` is `Some` and invalid.
    pub fn new(team_id: Option<String>, notary_profile: String) -> eyre::Result<Self> {
        if let Some(team_id) = &team_id {
            validate_apple_team_id("[signing.macos]", team_id)?;
        }
        Ok(Self {
            team_id,
            notary_profile,
        })
    }

    /// The Apple Developer team explicitly configured on `[signing.macos]`,
    /// when overriding `[signing.apple].team_id`.
    #[must_use]
    pub fn team_id(&self) -> Option<&str> {
        self.team_id.as_deref()
    }

    /// The `notarytool` keychain profile the submission authenticates with,
    /// created with `xcrun notarytool store-credentials`.
    #[must_use]
    pub fn notary_profile(&self) -> &str {
        &self.notary_profile
    }
}

/// Permission entry in `[permissions]`.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PermissionEntry {
    enable: bool,
    /// Explain why this permission is needed.
    description: String,
}

impl PermissionEntry {
    /// Create an enabled permission entry with the given rationale.
    #[must_use]
    pub fn enabled(description: impl Into<String>) -> Self {
        Self {
            enable: true,
            description: description.into(),
        }
    }

    /// Check if this permission is enabled.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enable
    }

    /// Get the description of why this permission is needed.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }
}

/// Errors that can occur when opening a `Water.toml` manifest file.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FailToOpenManifest {
    /// Failed to read the manifest file from the filesystem.
    #[error("Failed to read manifest file: {0}")]
    ReadError(std::io::Error),
    /// The manifest file is invalid or malformed.
    #[error("Invalid manifest file: {0}")]
    InvalidManifest(toml::de::Error),

    /// The manifest file was not found at the specified path.
    #[error("Manifest file not found at the specified path")]
    NotFound,

    /// The project carries configuration from the removed app mode.
    #[error("{0}")]
    AppMode(crate::project_model::app_mode::AppModeLeftovers),
}

/// Errors that can occur when saving a `Water.toml` manifest file.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FailToSaveManifest {
    /// Failed to serialize the manifest to TOML.
    #[error("Failed to serialize manifest: {0}")]
    Serialize(toml::ser::Error),
    /// Failed to write the manifest file to disk.
    #[error("Failed to write manifest file: {0}")]
    Write(std::io::Error),
}
impl Manifest {
    /// Open and parse a `Water.toml` manifest file from the specified path.
    ///
    /// # Errors
    /// - `FailToOpenManifest::ReadError`: If there was an error reading the file.
    /// - `FailToOpenManifest::InvalidManifest`: If the file contents are not valid TOML.
    /// - `FailToOpenManifest::NotFound`: If the file does not exist at the specified path.
    /// - `FailToOpenManifest::AppMode`: If the project carries app-mode keys.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, FailToOpenManifest> {
        match read_to_string(path.as_ref()).await {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(FailToOpenManifest::NotFound),
            Err(e) => Err(FailToOpenManifest::ReadError(e)),
        }
    }

    /// Parse `Water.toml` text, refusing a project that still carries
    /// app-mode leftovers.
    ///
    /// # Errors
    /// - `FailToOpenManifest::InvalidManifest`: If the text is not a valid manifest.
    /// - `FailToOpenManifest::AppMode`: If the project carries app-mode keys.
    pub fn parse(text: &str) -> Result<Self, FailToOpenManifest> {
        let table: toml::Table = text.parse().map_err(FailToOpenManifest::InvalidManifest)?;
        if let Some(leftovers) = crate::project_model::app_mode::AppModeLeftovers::find(&table) {
            return Err(FailToOpenManifest::AppMode(leftovers));
        }
        toml::from_str(text).map_err(FailToOpenManifest::InvalidManifest)
    }

    /// Save the manifest to a `Water.toml` file at the specified directory.
    ///
    /// # Errors
    /// - If there was an error serializing the manifest to TOML.
    /// - If there was an error writing the file.
    pub async fn save(&self, dir: impl AsRef<Path>) -> Result<(), FailToSaveManifest> {
        let path = dir.as_ref().join("Water.toml");
        let content = toml::to_string_pretty(self).map_err(FailToSaveManifest::Serialize)?;
        smol::fs::write(&path, content)
            .await
            .map_err(FailToSaveManifest::Write)
    }

    /// Create a new `Manifest` with the specified package information.
    #[must_use]
    pub fn new(package: Package) -> Self {
        Self {
            package,
            platforms: BTreeMap::new(),
            hydrolysis: None,
            waterui_path: None,
            waterui_patches: cargo_toml::PatchSet::new(),
            framework: None,
            permissions: BTreeMap::default(),
            app: None,
            theme: None,
            launch: None,
            web: None,
            apple: AppleConfig::default(),
            network: crate::network::NetworkConfig::default(),
            links: crate::links::LinksConfig::default(),
            assets: None,
            signing: SigningConfig::default(),
            app_values: crate::assets::AppValuesConfig::default(),
            ota: None,
        }
    }
}

/// The engine that draws this application's standard `WebView`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResolvedWebViewBackend {
    /// Platform-provided `WebView`.
    System,
    /// Bundled WPE `WebKit` runtime.
    Wpe,
    /// Bundled Chromium Embedded Framework runtime.
    Cef,
}

impl std::fmt::Display for ResolvedWebViewBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The WPE browser package the application's resolved graph selected, with
/// the producer contract its staging reads.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResolvedWpeRuntime {
    package_name: String,
    package_version: String,
    manifest_directory: std::path::PathBuf,
    native_source: std::path::PathBuf,
    webkit_version: String,
    identity: String,
    bridge_abi: u32,
    target: Triple,
}

impl ResolvedWpeRuntime {
    /// The resolved `waterui-browser-wpe` package name.
    #[must_use]
    pub fn package_name(&self) -> &str {
        &self.package_name
    }

    /// The resolved package version.
    #[must_use]
    pub fn package_version(&self) -> &str {
        &self.package_version
    }

    /// The directory holding the package's Cargo manifest.
    #[must_use]
    pub fn manifest_directory(&self) -> &std::path::Path {
        &self.manifest_directory
    }

    /// The absolute path to the package's native source directory — the
    /// package-relative `native-source` joined onto the manifest directory.
    #[must_use]
    pub fn native_source(&self) -> &std::path::Path {
        &self.native_source
    }

    /// The `WebKit` version the package's producer metadata pins.
    #[must_use]
    pub fn webkit_version(&self) -> &str {
        &self.webkit_version
    }

    /// The published runtime's identity — with `webkit_version` it names the
    /// `wpe-runtime-<version>-<identity>` release water-rs/browsers publishes.
    #[must_use]
    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// The bridge ABI the package's producer metadata declares — the value a
    /// source build asserts the headers agree with.
    #[must_use]
    pub const fn bridge_abi(&self) -> u32 {
        self.bridge_abi
    }

    /// The build target triple this package was resolved for — the SDK's
    /// architecture answers to it, not to the host.
    #[must_use]
    pub const fn target(&self) -> &Triple {
        &self.target
    }

    /// A resolved package fixed at construction, for tests of the staging
    /// path that never consult `cargo metadata`.
    #[cfg(all(test, unix))]
    pub(crate) fn testing(
        manifest_directory: std::path::PathBuf,
        native_source: std::path::PathBuf,
        target: Triple,
    ) -> Self {
        Self {
            package_name: "waterui-browser-wpe".to_owned(),
            package_version: "0.1.0".to_owned(),
            manifest_directory,
            native_source,
            webkit_version: "2.52.5".to_owned(),
            identity: "0123456789abcdef".to_owned(),
            bridge_abi: 5,
            target,
        }
    }
}

/// Browser engines that must be staged for one resolved application graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserRuntimePlan {
    /// The resolved WPE package, when the standard `WebView` engine is WPE.
    wpe: Option<ResolvedWpeRuntime>,
    /// Whether the standard `WebView` resolved to the CEF engine.
    cef_webview: bool,
    /// Whether the independent full Chromium component is linked.
    chromium: bool,
}
impl BrowserRuntimePlan {
    /// A `BrowserRuntimePlan` carrying each of its fields.
    #[must_use]
    pub const fn new(wpe: Option<ResolvedWpeRuntime>, cef_webview: bool, chromium: bool) -> Self {
        Self {
            wpe,
            cef_webview,
            chromium,
        }
    }

    /// The resolved WPE package, when the standard `WebView` engine is WPE.
    #[must_use]
    pub const fn wpe(&self) -> Option<&ResolvedWpeRuntime> {
        self.wpe.as_ref()
    }

    /// Whether the standard `WebView` resolved to the CEF engine.
    #[must_use]
    pub const fn cef_webview(&self) -> bool {
        self.cef_webview
    }

    /// Whether the independent full Chromium component is linked.
    #[must_use]
    pub const fn chromium(&self) -> bool {
        self.chromium
    }
}

impl BrowserRuntimePlan {
    /// Returns whether this application requires a packaged CEF runtime and
    /// subprocess helper.
    #[must_use]
    pub const fn requires_cef(&self) -> bool {
        self.cef_webview || self.chromium
    }
}

impl ResolvedWebViewBackend {
    /// Return whether this engine can be hosted by a platform and backend pair.
    #[must_use]
    pub const fn supports(self, platform: TargetPlatform, backend: TargetBackend) -> bool {
        match self {
            Self::System => matches!(
                (platform, backend),
                (
                    TargetPlatform::MacOS,
                    TargetBackend::Apple | TargetBackend::Hydrolysis
                ) | (
                    TargetPlatform::IOS
                        | TargetPlatform::IOSSimulator
                        | TargetPlatform::VisionOS
                        | TargetPlatform::VisionOSSimulator,
                    TargetBackend::Apple
                ) | (
                    TargetPlatform::Android | TargetPlatform::Web,
                    TargetBackend::Hydrolysis
                ) | (TargetPlatform::Linux, TargetBackend::Gtk4)
            ),
            Self::Wpe => {
                matches!(platform, TargetPlatform::Linux)
                    && matches!(backend, TargetBackend::Gtk4 | TargetBackend::Hydrolysis)
            }
            Self::Cef => cef_is_supported(platform),
        }
    }

    /// Returns this engine, or an error naming what cannot host it.
    ///
    /// # Errors
    ///
    /// Returns an error when this platform and backend pair cannot host the
    /// engine the application selected.
    pub const fn validate(
        self,
        platform: TargetPlatform,
        backend: TargetBackend,
    ) -> Result<Self, UnsupportedWebViewBackend> {
        if self.supports(platform, backend) {
            Ok(self)
        } else {
            Err(UnsupportedWebViewBackend {
                resolved: self,
                platform,
                backend,
            })
        }
    }

    /// Stable lowercase name used for Cargo features, runtime manifests, and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Wpe => "wpe",
            Self::Cef => "cef",
        }
    }
}

const fn cef_is_supported(platform: TargetPlatform) -> bool {
    matches!(
        platform,
        TargetPlatform::MacOS | TargetPlatform::Linux | TargetPlatform::Windows
    )
}

/// Error returned for an unsupported `WebView` engine/platform/backend combination.
#[derive(Debug, thiserror::Error)]
#[error(
    "this application's WebView engine resolves to {resolved:?}, which is unsupported for \
     platform {platform:?} with backend {backend:?}. The engine follows the application's \
     dependencies: link waterui-browser-cef or waterui-browser-wpe to select one, or \
     neither to use the engine this platform bridges."
)]
pub struct UnsupportedWebViewBackend {
    resolved: ResolvedWebViewBackend,
    platform: TargetPlatform,
    backend: TargetBackend,
}

/// Validates that Hydrolysis has a map engine whenever `waterui/map` is enabled.
///
/// # Errors
///
/// Returns [`MissingHydrolysisMapEngine`] when `map_enabled` is `true` and
/// `map_gpu` is `false`.
pub(crate) const fn validate_hydrolysis_map_engine(
    map_enabled: bool,
    map_gpu: bool,
    platform: TargetPlatform,
) -> Result<(), MissingHydrolysisMapEngine> {
    if map_enabled && !map_gpu {
        return Err(MissingHydrolysisMapEngine { platform });
    }
    Ok(())
}

/// Error returned when a Hydrolysis build enables `waterui/map` without
/// selecting `waterui/map-gpu` or linking `waterui-map-gpu`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "this application enables `waterui`'s `map` feature for {platform:?} with the \
     Hydrolysis backend, but does not enable `waterui/map-gpu` or link `waterui-map-gpu` \
     (which enables `hydrolysis/map-gpu`). Hydrolysis bridges no platform map; enable \
     `waterui`'s `map-gpu` feature (or add `waterui-map-gpu`), or disable `waterui`'s \
     `map` feature."
)]
pub struct MissingHydrolysisMapEngine {
    platform: TargetPlatform,
}

/// `[assets]` section in `Water.toml`: assets the project bundles beyond what
/// dependency crates declare through `[package.metadata.waterui.assets]`.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct AssetsConfig {
    /// Font families to bundle, one `[[assets.font]]` table per family.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    font: Vec<FontConfig>,
}
impl AssetsConfig {
    /// A `AssetsConfig` carrying each of its fields.
    #[must_use]
    pub const fn new(font: Vec<FontConfig>) -> Self {
        Self { font }
    }

    /// Font families to bundle, one `[[assets.font]]` table per family.
    #[must_use]
    pub fn font(&self) -> &[FontConfig] {
        &self.font
    }
}

/// One `[[assets.font]]` declaration in `Water.toml`.
///
/// `name` alone resolves through the CLI's built-in registry; `local_path`
/// bundles a font file relative to the project root; `remote_path` names a
/// face — or an archive containing it — that must already sit in the font
/// cache, since builds perform no network access. A declaration sets at most
/// one source.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FontConfig {
    /// Font family name.
    name: String,
    /// Font file relative to the project root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_path: Option<String>,
    /// URL the font — or an archive containing it — is fetched from when
    /// pre-seeding the font cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote_path: Option<String>,
    /// The platforms whose builds bundle the font; absent bundles it on
    /// every platform. An unknown name fails to parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    platforms: Option<Vec<waterui_assets_planner::FontPlatform>>,
}
impl FontConfig {
    /// A `FontConfig` carrying each of its fields.
    #[must_use]
    pub const fn new(
        name: String,
        local_path: Option<String>,
        remote_path: Option<String>,
        platforms: Option<Vec<waterui_assets_planner::FontPlatform>>,
    ) -> Self {
        Self {
            name,
            local_path,
            remote_path,
            platforms,
        }
    }

    /// Font family name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Font file relative to the project root.
    #[must_use]
    pub fn local_path(&self) -> Option<&str> {
        self.local_path.as_deref()
    }

    /// URL the font — or an archive containing it — is fetched from when
    /// pre-seeding the font cache.
    #[must_use]
    pub fn remote_path(&self) -> Option<&str> {
        self.remote_path.as_deref()
    }

    /// The platforms whose builds bundle the font; absent bundles it on
    /// every platform. An unknown name fails to parse.
    #[must_use]
    pub fn platforms(&self) -> Option<&[waterui_assets_planner::FontPlatform]> {
        self.platforms.as_deref()
    }
}

/// App-specific configuration in `Water.toml`.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct AppConfig {
    /// Optional crate name overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    crates: Option<AppCrates>,
}
impl AppConfig {
    /// A `AppConfig` carrying each of its fields.
    #[must_use]
    pub const fn new(crates: Option<AppCrates>) -> Self {
        Self { crates }
    }

    /// Optional crate name overrides.
    #[must_use]
    pub const fn crates(&self) -> Option<&AppCrates> {
        self.crates.as_ref()
    }
}

/// Crate name overrides for the generated crates (`[app.crates]`).
#[derive(Debug, Serialize, Clone, Default)]
pub struct AppCrates {
    /// Optional override crate name for the generated Apple companion crate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    apple: Option<CrateName>,
    /// Optional override crate name for generated GTK backend crate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gtk: Option<CrateName>,
    /// Optional override crate name for generated hydrolysis backend crate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hydrolysis: Option<CrateName>,
    /// Optional override crate name for generated `WinUI` backend crate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    winui: Option<CrateName>,
}
impl AppCrates {
    /// A `AppCrates` carrying each of its fields.
    #[must_use]
    pub const fn new(
        apple: Option<CrateName>,
        gtk: Option<CrateName>,
        hydrolysis: Option<CrateName>,
        winui: Option<CrateName>,
    ) -> Self {
        Self {
            apple,
            gtk,
            hydrolysis,
            winui,
        }
    }

    /// Optional override crate name for the generated Apple companion crate.
    #[must_use]
    pub const fn apple(&self) -> Option<&CrateName> {
        self.apple.as_ref()
    }

    /// Optional override crate name for generated GTK backend crate.
    #[must_use]
    pub const fn gtk(&self) -> Option<&CrateName> {
        self.gtk.as_ref()
    }

    /// Optional override crate name for generated hydrolysis backend crate.
    #[must_use]
    pub const fn hydrolysis(&self) -> Option<&CrateName> {
        self.hydrolysis.as_ref()
    }

    /// Optional override crate name for generated `WinUI` backend crate.
    #[must_use]
    pub const fn winui(&self) -> Option<&CrateName> {
        self.winui.as_ref()
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AppCratesDeserializer {
    #[serde(rename = "ffi", deserialize_with = "reject_ffi_crate_override")]
    _removed_ffi: (),
    apple: Option<CrateName>,
    gtk: Option<CrateName>,
    hydrolysis: Option<CrateName>,
    winui: Option<CrateName>,
}

impl<'de> serde::Deserialize<'de> for AppCrates {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let crates = <AppCratesDeserializer as serde::Deserialize>::deserialize(deserializer)?;
        Ok(Self {
            apple: crates.apple,
            gtk: crates.gtk,
            hydrolysis: crates.hydrolysis,
            winui: crates.winui,
        })
    }
}

fn reject_ffi_crate_override<'de, D: serde::Deserializer<'de>>(
    _deserializer: D,
) -> Result<(), D::Error> {
    Err(serde::de::Error::custom(
        "[app.crates] ffi was removed; use [app.crates] apple for the Apple companion crate",
    ))
}

#[cfg(test)]
mod removed_ffi_override_tests {
    use super::{AppCrates, Project};

    #[test]
    fn ffi_override_error_points_to_apple() {
        let error = toml::from_str::<AppCrates>("ffi = \"example-companion\"")
            .expect_err("the removed `ffi` override must fail");
        assert!(
            error
                .to_string()
                .contains("use [app.crates] apple for the Apple companion crate"),
            "{error}"
        );
    }

    #[test]
    fn apple_companion_path_is_shared_under_the_managed_root() {
        let root = std::path::Path::new("/managed");
        assert_eq!(
            Project::apple_crate_path_in(root),
            root.join("apple-companion")
        );
    }
}

/// `[package]` section in `Water.toml`.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Package {
    /// Human-readable name of the application (e.g., "Water Demo").
    name: String,
    /// Bundle identifier for the application (e.g., "dev.waterui.waterdemo").
    bundle_identifier: BundleIdentifier,
    /// Path to assets directory relative to project root. Defaults to "assets".
    #[serde(
        default = "default_assets_path",
        skip_serializing_if = "is_default_assets_path"
    )]
    assets_path: String,
    /// Whether to build as an accessory (headless) app on macOS.
    #[serde(default, skip_serializing_if = "is_false")]
    accessory: bool,
    /// Whether the crate is embedded into a host application rather than
    /// owning the app entry itself.
    ///
    /// An embedded crate is a library: `water build` produces the artifact the
    /// host's build system consumes (an AAR on Android) instead of a runnable
    /// app, and `water run`/`water package` refuse.
    #[serde(default, skip_serializing_if = "is_false")]
    embedded: bool,
}
impl Package {
    /// The section of an app named `name` under `bundle_identifier`, with
    /// assets in the default directory, owning its entry, and not an
    /// accessory app.
    #[must_use]
    pub fn new(name: impl Into<String>, bundle_identifier: BundleIdentifier) -> Self {
        Self {
            name: name.into(),
            bundle_identifier,
            assets_path: default_assets_path(),
            accessory: false,
            embedded: false,
        }
    }

    /// Human-readable name of the application.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Bundle identifier for the application.
    #[must_use]
    pub const fn bundle_identifier(&self) -> &BundleIdentifier {
        &self.bundle_identifier
    }

    /// Path to assets directory relative to project root.
    #[must_use]
    pub fn assets_path(&self) -> &str {
        &self.assets_path
    }

    /// Whether to build as an accessory (headless) app on macOS.
    #[must_use]
    pub const fn accessory(&self) -> bool {
        self.accessory
    }

    /// Whether the crate is embedded into a host application rather than
    /// owning the app entry itself.
    #[must_use]
    pub const fn embedded(&self) -> bool {
        self.embedded
    }
}

/// Reads the `package.name` of a project's `Cargo.toml` — the crate name the
/// generated backends and preview symbols build on.
///
/// Lighter than [`Project::open`]: this only parses the manifest, so callers
/// that need just the crate name (the `water preview`/`water mcp` entry
/// points) do not pay for a full project open.
///
/// # Errors
/// Returns an error if `Cargo.toml` cannot be read or has no `package.name`.
pub async fn read_project_crate_name(project_path: &Path) -> eyre::Result<String> {
    let cargo_toml = project_path.join("Cargo.toml");
    let cargo_content = smol::fs::read_to_string(&cargo_toml).await?;
    let cargo: toml::Table = cargo_content.parse()?;
    cargo
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .map(ToString::to_string)
        .ok_or_else(|| eyre::eyre!("Could not find package name in Cargo.toml"))
}

/// Whether two paths name the same directory on disk.
///
/// Compared after canonicalization, because the two sides come from different
/// places — one walked up from the project, one joined from a relative
/// `waterui_path` — and `examples/filter/../..` is the repository root however
/// it is spelled.
fn same_directory(left: &Path, right: &Path) -> std::io::Result<bool> {
    Ok(std::fs::canonicalize(left)? == std::fs::canonicalize(right)?)
}

fn default_assets_path() -> String {
    "assets".to_string()
}

fn is_default_assets_path(path: &str) -> bool {
    path == "assets"
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if predicate signature is fixed as &bool"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}

#[cfg(test)]
mod managed_backends_tests {
    use super::{ManagedBackends, TargetBackend, TargetPlatform};

    /// A macOS-only open scaffolds the Apple project; Android, whose
    /// backends are generated on demand, selects nothing.
    #[test]
    fn a_platform_selects_only_the_backend_it_builds_with() {
        for platform in [
            TargetPlatform::MacOS,
            TargetPlatform::IOS,
            TargetPlatform::IOSSimulator,
        ] {
            let selected = ManagedBackends::for_platform(platform);
            assert!(selected.apple(), "{platform:?} builds with Apple");
        }
        assert_eq!(
            ManagedBackends::for_platform(TargetPlatform::Android),
            ManagedBackends::NONE
        );
    }

    /// The backends generated on demand (GTK4, hydrolysis, `WinUI`) are not
    /// initialised by `Project::open`, so their platforms select nothing.
    #[test]
    fn platforms_without_a_managed_native_backend_select_none() {
        for platform in [
            TargetPlatform::Linux,
            TargetPlatform::Windows,
            TargetPlatform::Web,
        ] {
            assert_eq!(
                ManagedBackends::for_platform(platform),
                ManagedBackends::NONE,
                "{platform:?}"
            );
        }
    }

    #[test]
    fn several_platforms_select_the_union_of_their_backends() {
        assert_eq!(
            ManagedBackends::for_platforms(&[TargetPlatform::IOS, TargetPlatform::IOSSimulator]),
            ManagedBackends::for_platform(TargetPlatform::MacOS)
        );
        assert_eq!(
            ManagedBackends::for_platforms(&[TargetPlatform::MacOS, TargetPlatform::Android]),
            ManagedBackends::ALL
        );
        assert_eq!(ManagedBackends::for_platforms(&[]), ManagedBackends::NONE);
    }

    #[test]
    fn a_backend_selects_itself_when_it_is_managed_natively() {
        assert!(ManagedBackends::for_backend(TargetBackend::Apple).apple());
        for backend in [
            TargetBackend::Gtk4,
            TargetBackend::Hydrolysis,
            TargetBackend::WinUi,
        ] {
            assert_eq!(
                ManagedBackends::for_backend(backend),
                ManagedBackends::NONE,
                "{backend:?}"
            );
        }
    }
}

#[cfg(test)]
mod channel_tests {
    use super::*;

    #[test]
    fn local_framework_requirement_is_checked_before_project_io() {
        smol::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let framework_root = directory.path().join("framework");
            let project_root = directory.path().join("consumer");
            smol::fs::create_dir(&framework_root).await.unwrap();
            let mut minimum: cargo_toml::SemVer = env!("CARGO_PKG_VERSION").parse().unwrap();
            minimum.major += 1;
            let mut metadata = toml::toml! {
                [package.metadata.waterui]
                minimum-cli-version = "0.1.4"
                backend-contract = 2
                android-min-api-level = 33
                android-gradle-version = "9.7.1"
            };
            metadata["package"]["metadata"]["waterui"]["minimum-cli-version"] =
                toml::Value::String(minimum.to_string());
            smol::fs::write(
                framework_root.join("Cargo.toml"),
                toml::to_string(&metadata).unwrap(),
            )
            .await
            .unwrap();
            let bundle_identifier =
                BundleIdentifier::try_from("dev.waterui.compatibility").unwrap();
            let options = CreateOptions {
                name: "Compatibility".into(),
                bundle_identifier: bundle_identifier.clone(),
                waterui_path: Some(framework_root),
                channel: None,
                framework_manifest: None,
                framework: None,
                framework_lock: None,
                author: String::new(),
                web: None,
            };
            let machine = crate::toolchain::testing::TestMachine::new();
            let error = Project::create(&real_toolchain_host(&machine), &project_root, options)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(&format!("requires waterui-cli >= {minimum}")));
            assert!(error.contains(&format!(
                "cargo install waterui-cli --git {} --locked",
                env!("CARGO_PKG_REPOSITORY")
            )));
            assert!(!project_root.exists());

            smol::fs::create_dir(&project_root).await.unwrap();
            let mut manifest = Manifest::new(Package {
                name: "Compatibility".into(),
                bundle_identifier,
                assets_path: default_assets_path(),
                accessory: false,
                embedded: false,
            });
            manifest.waterui_path = Some("../framework".into());
            manifest.save(&project_root).await.unwrap();
            let error =
                Project::open_for_preview_build(&crate::toolchain::Host::current(), &project_root)
                    .await
                    .unwrap_err()
                    .to_string();
            assert!(error.contains(&format!("requires waterui-cli >= {minimum}")));
            assert!(!project_root.join("Cargo.lock").exists());
        });
    }

    #[test]
    fn backend_contract_gate_rejects_old_frameworks_before_generating() {
        use crate::framework::BACKEND_CONTRACT;
        use crate::toolchain::testing::TestMachine;

        smol::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let framework_root = directory.path().join("framework");
            let project_root = directory.path().join("consumer");
            smol::fs::create_dir(&framework_root).await.unwrap();
            let checkout = toml::toml! {
                [package]
                name = "waterui"
                version = "0.5.9"
                edition = "2024"

                [package.metadata.waterui]
                minimum-cli-version = "0.1.0"
                android-min-api-level = 33
                android-gradle-version = "9.7.1"
                apple-backend-path = "backends/apple"
                hydrolysis-path = "backends/hydrolysis"
            };
            smol::fs::write(
                framework_root.join("Cargo.toml"),
                toml::to_string(&checkout).unwrap(),
            )
            .await
            .unwrap();
            let bundle_identifier =
                BundleIdentifier::try_from("dev.waterui.backendContract").unwrap();
            let options = CreateOptions {
                name: "BackendContract".into(),
                bundle_identifier: bundle_identifier.clone(),
                waterui_path: Some(framework_root.clone()),
                channel: None,
                framework_manifest: None,
                framework: None,
                framework_lock: None,
                author: String::new(),
                web: None,
            };
            let machine = TestMachine::new();
            let error = Project::create(&real_toolchain_host(&machine), &project_root, options)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("none (older than contract 1)"), "{error}");
            assert!(
                error.contains(&format!("backend-contract {BACKEND_CONTRACT}")),
                "{error}"
            );
            assert!(!project_root.exists());

            smol::fs::create_dir(&project_root).await.unwrap();
            let mut manifest = Manifest::new(Package {
                name: "BackendContract".into(),
                bundle_identifier,
                assets_path: default_assets_path(),
                accessory: false,
                embedded: false,
            });
            manifest.waterui_path = Some("../framework".into());
            manifest.save(&project_root).await.unwrap();
            let preview_error = Project::open_for_preview_build(&Host::current(), &project_root)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                preview_error.contains("none (older than contract 1)"),
                "{preview_error}"
            );
            assert!(!project_root.join("Cargo.lock").exists());
        });
    }

    #[test]
    fn failed_channel_selection_preserves_project_files() {
        smol::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let originals = [
                ("Cargo.toml", b"original manifest".as_slice()),
                ("Cargo.lock", b"original dependency lock".as_slice()),
                ("Water.toml", b"original project configuration".as_slice()),
            ];
            for (name, contents) in originals {
                smol::fs::write(root.join(name), contents).await.unwrap();
            }
            let updates = ["Cargo.toml", "Cargo.lock", "Water.toml", "Water.lock"]
                .into_iter()
                .map(|name| (root.join(name), Some(b"invalid selected manifest".to_vec())))
                .collect();
            assert!(
                apply_channel_selection(
                    &Host::current(),
                    root,
                    crate::framework::test_fixtures::stable_framework(),
                    &AppleDeploymentTargets::default(),
                    updates
                )
                .await
                .is_err()
            );
            for (name, contents) in originals {
                assert_eq!(smol::fs::read(root.join(name)).await.unwrap(), contents);
            }
            assert!(!root.join("Water.lock").exists());
        });
    }
}

#[cfg(test)]
mod webview_backend_tests {
    use crate::toolchain::Host;

    use super::{
        ResolvedWebViewBackend, TargetBackend, TargetPlatform, package_enables_feature_in_tree,
        resolve_enabled_features, resolve_linked_runtime_packages, validate_hydrolysis_map_engine,
    };

    /// An application that links no engine crate uses whatever the platform
    /// bridges, and the bridge is not everywhere: Linux outside GTK has none, so
    /// such a build is refused with an explanation instead of producing a
    /// contentless web view at runtime.
    #[test]
    fn the_platform_bridge_is_the_selection_without_an_engine_crate() {
        assert_eq!(
            ResolvedWebViewBackend::System
                .validate(TargetPlatform::MacOS, TargetBackend::Hydrolysis)
                .expect("macOS Hydrolysis bridges WKWebView"),
            ResolvedWebViewBackend::System
        );
        assert_eq!(
            ResolvedWebViewBackend::System
                .validate(TargetPlatform::Linux, TargetBackend::Gtk4)
                .expect("GTK bridges WebKitGTK"),
            ResolvedWebViewBackend::System
        );
        assert_eq!(
            ResolvedWebViewBackend::System
                .validate(TargetPlatform::Android, TargetBackend::Hydrolysis)
                .expect("Hydrolysis on Android bridges the system WebView"),
            ResolvedWebViewBackend::System
        );
        assert!(
            ResolvedWebViewBackend::System
                .validate(TargetPlatform::Linux, TargetBackend::Hydrolysis)
                .is_err()
        );
        assert!(
            ResolvedWebViewBackend::System
                .validate(TargetPlatform::Windows, TargetBackend::Hydrolysis)
                .is_err()
        );
    }

    #[test]
    fn bundled_engines_do_not_stand_in_for_the_android_bridge() {
        assert!(
            ResolvedWebViewBackend::Cef
                .validate(TargetPlatform::Android, TargetBackend::Hydrolysis)
                .is_err()
        );
        assert!(
            ResolvedWebViewBackend::Wpe
                .validate(TargetPlatform::Android, TargetBackend::Hydrolysis)
                .is_err()
        );
    }

    #[test]
    fn unsupported_engine_combinations_fail_before_build() {
        assert!(
            ResolvedWebViewBackend::Wpe
                .validate(TargetPlatform::MacOS, TargetBackend::Hydrolysis)
                .is_err()
        );
        assert!(
            ResolvedWebViewBackend::Cef
                .validate(TargetPlatform::Android, TargetBackend::Hydrolysis)
                .is_err()
        );
        assert_eq!(
            ResolvedWebViewBackend::Cef
                .validate(TargetPlatform::MacOS, TargetBackend::Apple)
                .expect("CEF must compose with the native Apple renderer on macOS"),
            ResolvedWebViewBackend::Cef
        );
    }

    #[test]
    fn hydrolysis_map_capability_gate_requires_map_gpu_when_map_is_enabled() {
        for platform in [
            TargetPlatform::MacOS,
            TargetPlatform::Linux,
            TargetPlatform::Windows,
            TargetPlatform::Android,
            TargetPlatform::Web,
            TargetPlatform::IOS,
        ] {
            let err = validate_hydrolysis_map_engine(true, false, platform)
                .expect_err("waterui/map without waterui-map-gpu must fail before build");
            let message = err.to_string();
            assert!(
                message.contains("waterui/map-gpu")
                    && message.contains("waterui-map-gpu")
                    && message.contains("hydrolysis/map-gpu"),
                "missing-map diagnostic should name the facade feature, crate, and backend feature: {message}"
            );
            assert!(validate_hydrolysis_map_engine(true, true, platform).is_ok());
            assert!(validate_hydrolysis_map_engine(false, false, platform).is_ok());
        }
    }

    #[test]
    fn package_enables_feature_in_tree_matches_only_target_package() {
        let tree_unrelated =
            "app v0.1.0\nserde_json feature \"map\"\nwaterui feature \"map-extra\"\n";
        assert!(!package_enables_feature_in_tree(
            tree_unrelated,
            "waterui",
            "map"
        ));

        let tree_direct = "app v0.1.0\nwaterui feature \"map\"\n";
        assert!(package_enables_feature_in_tree(
            tree_direct,
            "waterui",
            "map"
        ));

        let tree_deduped = "app v0.1.0\nwaterui feature \"map\" (*)\n";
        assert!(package_enables_feature_in_tree(
            tree_deduped,
            "waterui",
            "map"
        ));

        let tree_tabular = "waterui-catalog v0.5.1 (/repo/catalog)\tdefault,full,media\nwaterui v0.5.2 (/repo)\tassets,map,map-gpu,video-gpu (*)\n";
        assert!(package_enables_feature_in_tree(
            tree_tabular,
            "waterui",
            "map"
        ));
        assert!(package_enables_feature_in_tree(
            tree_tabular,
            "waterui",
            "map-gpu"
        ));
        assert!(!package_enables_feature_in_tree(
            tree_tabular,
            "waterui-catalog",
            "map"
        ));
        let features = super::enabled_features_from_tree(tree_tabular);
        assert!(features.contains("map-gpu"));
        assert!(features.contains("video-gpu"));
    }

    #[test]
    fn cef_is_available_to_every_backend_on_desktop_platforms() {
        for backend in [
            TargetBackend::Apple,
            TargetBackend::Gtk4,
            TargetBackend::Hydrolysis,
        ] {
            for platform in [
                TargetPlatform::MacOS,
                TargetPlatform::Linux,
                TargetPlatform::Windows,
            ] {
                assert_eq!(
                    ResolvedWebViewBackend::Cef
                        .validate(platform, backend)
                        .expect("CEF availability must not depend on the WaterUI backend"),
                    ResolvedWebViewBackend::Cef
                );
            }
        }
    }

    #[test]
    fn cef_rejects_platforms_without_cef_distributions() {
        for (platform, backend) in [
            (TargetPlatform::Android, TargetBackend::Hydrolysis),
            (TargetPlatform::IOS, TargetBackend::Apple),
            (TargetPlatform::Web, TargetBackend::Hydrolysis),
        ] {
            assert!(
                ResolvedWebViewBackend::Cef
                    .validate(platform, backend)
                    .is_err()
            );
        }
    }

    /// The engine is read out of the application's own graph, so the examples
    /// are the test: the CEF `WebView` example links `waterui-browser-cef` and
    /// the shared system-`WebView` example links no engine at all. The
    /// examples live in the framework repository — this crate builds against a
    /// enclosing workspace — the test resolves and builds it, so it stays
    /// nightly.
    #[test]
    #[ignore = "reads the enclosing workspace checkout"]
    fn runtime_graph_is_scoped_to_the_selected_application() {
        let repository = crate::pinned_framework::checkout();
        // Pinned, not `Triple::host()`: the answers must be the same on
        // every machine the test runs on, and the `webview` example's
        // `waterui-browser-wpe` link — the `#[target]` table bug from the
        // issue — exists only in the Linux graph, making it the
        // regression's own triple.
        let target: target_lexicon::Triple = "x86_64-unknown-linux-gnu"
            .parse()
            .expect("linux triple parses");
        let chromium = smol::block_on(resolve_linked_runtime_packages(
            &Host::current(),
            repository.join("examples/chromium"),
            &target,
            true,
        ))
        .expect("Chromium example runtime graph must resolve");
        assert!(
            chromium.contains_key("waterui-chromium"),
            "Chromium example graph: {chromium:#?}"
        );
        // The Chromium example links the engine it draws through, and nothing
        // else: no second engine, and no `waterui` facade `webview` feature.
        assert!(
            chromium.contains_key("waterui-browser-cef"),
            "Chromium example graph: {chromium:#?}"
        );
        assert!(
            !chromium.contains_key("waterui-browser-wpe"),
            "Chromium example graph: {chromium:#?}"
        );
        // A Chromium-only application shows no standard `WebView`, so
        // `webview_enabled` must be false for it: the Apple scaffold reads this
        // graph to decide whether to link the `WaterUICefWebView` framework.
        // The `waterui-webview` package is present — `waterui-chromium` links
        // it for the shared asset-server types — so the signal is the `webview`
        // feature, which nothing in this subtree turns on.
        assert!(
            chromium.contains_key("waterui-webview"),
            "waterui-chromium shares the webview asset-server types: {chromium:#?}"
        );
        let chromium_features = smol::block_on(resolve_enabled_features(
            &Host::current(),
            repository.join("examples/chromium"),
            &target,
            true,
        ))
        .expect("Chromium example feature graph must resolve");
        assert!(
            !chromium_features.contains("webview"),
            "a Chromium-only application must not enable the standard WebView \
             component: {chromium_features:#?}"
        );

        let webview = smol::block_on(resolve_linked_runtime_packages(
            &Host::current(),
            repository.join("examples/webview"),
            &target,
            true,
        ))
        .expect("WebView example runtime graph must resolve");
        assert!(
            webview.contains_key("waterui-webview"),
            "WebView example graph: {webview:#?}"
        );
        let webview_features = smol::block_on(resolve_enabled_features(
            &Host::current(),
            repository.join("examples/webview"),
            &target,
            true,
        ))
        .expect("WebView example feature graph must resolve");
        assert!(
            webview_features.contains("webview"),
            "the WebView example enables the facade `webview` feature: {webview_features:#?}"
        );
        assert!(
            !webview.contains_key("waterui-browser-cef"),
            "WebView example graph: {webview:#?}"
        );
        assert!(
            !webview.contains_key("waterui-chromium"),
            "WebView example graph: {webview:#?}"
        );
        // The issue's own case: the `wpe` link lives behind
        // `cfg(target_os = "linux")` in the example's manifest, so only a
        // graph resolved for the Linux triple can carry it.
        assert!(
            webview.contains_key("waterui-browser-wpe"),
            "WebView example Linux graph links wpe — the issue's own case: {webview:#?}"
        );

        let cef_webview = smol::block_on(resolve_linked_runtime_packages(
            &Host::current(),
            repository.join("examples/webview-cef"),
            &target,
            true,
        ))
        .expect("CEF WebView example runtime graph must resolve");
        assert!(
            cef_webview.contains_key("waterui-browser-cef"),
            "CEF WebView example graph: {cef_webview:#?}"
        );
        assert!(
            !cef_webview.contains_key("waterui-browser-wpe"),
            "CEF WebView example graph: {cef_webview:#?}"
        );
    }

    /// The `map` capability — the Apple `MapKit` bridge's `-DWATERUI_MAP`, and
    /// the companion's `map` feature — is read off the application's own graph, the
    /// same way the browser engine is. `waterui-map` is a component crate an
    /// application depends on directly; no facade feature announces it any
    /// more, so linking it is what the capability has to see. The examples
    /// live in this repository — the test resolves them off the enclosing
    /// workspace checkout and builds them, so it stays nightly.
    #[test]
    #[ignore = "reads the enclosing workspace checkout"]
    fn the_map_capability_is_read_from_the_application_graph() {
        let repository = crate::pinned_framework::checkout();
        // Pinned, not `Triple::host()`: an Android triple also exercises
        // the serving set the generated Android table renders for.
        let target: target_lexicon::Triple = "aarch64-linux-android"
            .parse()
            .expect("android triple parses");

        let map = smol::block_on(resolve_linked_runtime_packages(
            &Host::current(),
            repository.join("examples/map"),
            &target,
            true,
        ))
        .expect("map example runtime graph must resolve");
        assert!(
            map.contains_key("waterui-map"),
            "map example graph: {map:#?}"
        );

        let webview = smol::block_on(resolve_linked_runtime_packages(
            &Host::current(),
            repository.join("examples/webview"),
            &target,
            true,
        ))
        .expect("WebView example runtime graph must resolve");
        assert!(
            !webview.contains_key("waterui-map"),
            "an application that shows no map must not carry the map stack: {webview:#?}"
        );
    }
}

/// A host that runs the real toolchain but whose Water home is
/// `machine`'s — a project opened or created for a real-cargo test writes
/// nothing under `~/.water`.
#[cfg(test)]
fn real_toolchain_host(machine: &crate::toolchain::testing::TestMachine) -> Host {
    crate::toolchain::testing::real_toolchain_host(machine.home())
}

#[cfg(test)]
mod target_graph_tests {
    use std::path::{Path, PathBuf};
    use std::str::FromStr as _;

    use target_lexicon::Triple;

    use crate::platform::{TargetBackend, TargetPlatform};
    use crate::project::ResolvedWebViewBackend;
    use crate::toolchain::testing::TestMachine;

    use super::{ManagedBackends, Manifest, Project};

    const LINUX: &str = "x86_64-unknown-linux-gnu";
    const WINDOWS: &str = "x86_64-pc-windows-msvc";

    /// A `cargo metadata` response for the one-package fixture at `root`,
    /// shaped the way `cargo metadata --no-deps` prints it: the layout
    /// `resolve_cargo_layout` needs plus the root-package row `cargo_tree`
    /// matches by manifest path.
    fn cargo_metadata_json(root: &Path, workspace_root: &Path) -> String {
        let canonicalize = |path: &Path| {
            dunce::canonicalize(path).unwrap_or_else(|_| {
                dunce::canonicalize(path.parent().unwrap())
                    .unwrap()
                    .join(path.file_name().unwrap())
            })
        };
        let canonical = canonicalize(root);
        let workspace_root = canonicalize(workspace_root);
        let manifest_path = canonical.join("Cargo.toml");
        let package_id = format!(
            "path+file:///{}#demo_app@0.1.0",
            canonical.display().to_string().replace('\\', "/")
        );
        serde_json::json!({
            "packages": [{
                "name": "demo_app",
                "version": "0.1.0",
                "id": package_id,
                "license": null,
                "license_file": null,
                "description": null,
                "source": null,
                "dependencies": [],
                "manifest_path": manifest_path.to_string_lossy(),
                "categories": [],
                "keywords": [],
                "readme": null,
                "repository": null,
                "homepage": null,
                "documentation": null,
                "edition": "2021",
                "links": null,
                "default_run": null,
                "rust_version": null,
                "metadata": null,
                "features": {},
                "targets": [{
                    "kind": ["lib"],
                    "crate_types": ["lib"],
                    "name": "demo_app",
                    "src_path": canonical.join("src/lib.rs").to_string_lossy(),
                    "edition": "2021",
                    "doc": true,
                    "doctest": true,
                    "test": true
                }],
                "publish": null,
                "authors": []
            }],
            "workspace_members": [package_id],
            "workspace_default_members": [package_id],
            "resolve": null,
            "target_directory": workspace_root.join("target").to_string_lossy(),
            "version": 1,
            "workspace_root": workspace_root.to_string_lossy(),
            "metadata": null
        })
        .to_string()
    }

    #[test]
    fn a_web_frontend_scaffold_declares_the_web_deployment_targets() {
        smol::block_on(async {
            let machine = TestMachine::new();
            machine.install("cargo");
            machine.install("git");
            let root = machine.root().join("app");
            machine.respond("CARGO_METADATA", &cargo_metadata_json(&root, &root));
            let host = machine.host(std::iter::empty::<(&str, &str)>());
            let options = super::CreateOptions::new(
                "Demo App".into(),
                "dev.waterui.demo".try_into().unwrap(),
                "Test".into(),
            );
            let options = super::CreateOptions {
                framework: Some(crate::framework::test_fixtures::stable_framework()),
                ..options
            }
            .with_web(Some(super::WebScaffold::new(
                crate::web::PackageManager::Bun,
                "web",
            )));
            Project::create(&host, &root, options).await.unwrap();

            let water: Manifest =
                Manifest::parse(&std::fs::read_to_string(root.join("Water.toml")).unwrap())
                    .unwrap();
            for platform in crate::apple_targets::APPLE_PLATFORMS {
                assert_eq!(
                    water
                        .apple()
                        .deployment_targets()
                        .declared(platform)
                        .map(crate::apple_targets::AppleVersion::as_str),
                    Some("27.0"),
                    "{platform}"
                );
            }
            let config: toml::Value =
                toml::from_str(&std::fs::read_to_string(root.join(".cargo/config.toml")).unwrap())
                    .unwrap();
            for variable in ["MACOSX_DEPLOYMENT_TARGET", "IPHONEOS_DEPLOYMENT_TARGET"] {
                assert_eq!(config["env"][variable].as_str(), Some("27.0"));
            }
        });
    }

    #[test]
    fn create_writes_apple_deployment_env_and_channel_updates_preserve_user_config() {
        smol::block_on(async {
            let machine = TestMachine::new();
            machine.install("cargo");
            machine.install("git");
            let root = machine.root().join("app");
            machine.respond("CARGO_METADATA", &cargo_metadata_json(&root, &root));
            let host = machine.host(std::iter::empty::<(&str, &str)>());
            let framework = crate::framework::test_fixtures::stable_framework();
            Project::create(
                &host,
                &root,
                super::CreateOptions {
                    name: "Demo App".into(),
                    bundle_identifier: "dev.waterui.demo".try_into().unwrap(),
                    waterui_path: None,
                    channel: None,
                    framework_manifest: None,
                    framework: Some(framework.clone()),
                    framework_lock: None,
                    author: "Test".into(),
                    web: None,
                },
            )
            .await
            .unwrap();
            let config_path = root.join(".cargo/config.toml");
            let contents = std::fs::read_to_string(&config_path).unwrap();
            let mut config: toml_edit::DocumentMut = contents.parse().unwrap();
            for variable in ["MACOSX_DEPLOYMENT_TARGET", "IPHONEOS_DEPLOYMENT_TARGET"] {
                assert_eq!(config["env"][variable].as_str(), Some("26.0"));
            }
            config["env"]["USER_SETTING"] = toml_edit::value("keep me");
            config["build"] = toml_edit::Item::Table(toml_edit::Table::new());
            config["build"]["jobs"] = toml_edit::value(3);
            config["build"]
                .as_table_mut()
                .unwrap()
                .decor_mut()
                .set_prefix("# user comment\n");
            std::fs::write(&config_path, config.to_string()).unwrap();
            let mut selection = toml::Value::try_from(framework).unwrap();
            selection["metadata"]["apple-deployment-targets"]["macos"] =
                toml::Value::String("27.0".into());
            selection["metadata"]["apple-deployment-targets"]["ios"] =
                toml::Value::String("28.0".into());
            super::apply_channel_selection(
                &host,
                &root,
                selection.try_into().unwrap(),
                &crate::apple_targets::AppleDeploymentTargets::default(),
                Vec::new(),
            )
            .await
            .unwrap();
            let updated = std::fs::read_to_string(&config_path).unwrap();
            assert!(updated.contains("# user comment"));
            let config: toml::Value = toml::from_str(&updated).unwrap();
            assert_eq!(
                config["env"]["MACOSX_DEPLOYMENT_TARGET"].as_str(),
                Some("27.0")
            );
            assert_eq!(
                config["env"]["IPHONEOS_DEPLOYMENT_TARGET"].as_str(),
                Some("28.0")
            );
            assert_eq!(config["env"]["USER_SETTING"].as_str(), Some("keep me"));
            assert_eq!(config["build"]["jobs"].as_integer(), Some(3));
        });
    }

    /// A project `Project::open` accepts — real manifests on the scratch
    /// filesystem — with the fake `cargo` installed and `cargo metadata`
    /// answered. `cargo tree --target <triple>` answers are the caller's to
    /// stage, one `CARGO_TREE_<triple>` response per triple.
    fn fixture(machine: &TestMachine) -> PathBuf {
        let root = machine.root().join("app");
        std::fs::create_dir_all(root.join("src")).expect("fixture dirs");
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("fixture Cargo.toml");
        std::fs::write(root.join("src/lib.rs"), "").expect("fixture lib");
        let mut manifest = Manifest::parse(
            "[package]\nname = \"Demo App\"\nbundle_identifier = \"dev.waterui.demo\"\n",
        )
        .expect("fixture Water.toml parses");
        manifest.framework = Some(crate::framework::test_fixtures::stable_framework());
        smol::block_on(manifest.save(&root)).expect("fixture Water.toml");

        machine.install("cargo");
        machine.install("rustc");
        machine.respond(
            "RUSTC_VERBOSE",
            "rustc 1.99.0 (waterui-test)\n\
             binary: rustc\n\
             host: x86_64-unknown-linux-gnu\n\
             release: 1.99.0\n\
             LLVM version: 20.1.0\n",
        );
        machine.respond("CARGO_METADATA", &cargo_metadata_json(&root, &root));
        root
    }

    #[test]
    fn explicit_cargo_target_directory_is_used_by_application_builds() {
        for variable in ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"] {
            let machine = TestMachine::new();
            let root = fixture(&machine);
            let target = machine.root().join("external-target");
            let mut metadata: serde_json::Value =
                serde_json::from_str(&cargo_metadata_json(&root, &root)).unwrap();
            metadata["target_directory"] = serde_json::json!(target);
            machine.respond("CARGO_METADATA", &metadata.to_string());
            let host = machine.host([(variable, target.as_os_str())]);
            smol::block_on(async {
                let project = Project::open_for_build(&host, &root, ManagedBackends::NONE)
                    .await
                    .unwrap();
                for linkage in [
                    crate::build::RustLinkage::Static,
                    crate::build::RustLinkage::SharedRuntime,
                ] {
                    assert_eq!(project.water_target_dir(linkage).await.unwrap(), target);
                }
                assert!(
                    !crate::water_dir::shared_target_dir_path(&host)
                        .await
                        .unwrap()
                        .exists()
                );
            });
        }
    }

    /// An online open would fetch the font instead of failing, so the strict
    /// rejection is exercised the way a command's `--offline` binds it.
    #[test]
    fn offline_build_open_rejects_missing_manifest_fonts_before_any_cargo_invocation() {
        let machine = TestMachine::new();
        let root = fixture(&machine);
        let log = machine.file("invocations.log", "");
        let host = machine
            .host([("WATERUI_FAKE_LOG", log.as_os_str())])
            .with_offline(true);
        let cache = super::super::assets::cache_dir(&host).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        smol::block_on(async {
            let mut manifest = Manifest::open(root.join("Water.toml")).await.unwrap();
            manifest.assets = Some(super::AssetsConfig {
                font: vec![super::FontConfig {
                    name: "Inter".into(),
                    local_path: None,
                    remote_path: Some("https://example.com/inter.ttf".into()),
                    platforms: None,
                }],
            });
            manifest.save(&root).await.unwrap();
            let error = Project::open_for_build(&host, &root, ManagedBackends::NONE)
                .await
                .expect_err("uncached manifest font must fail before cargo");
            assert!(matches!(error, super::FailToOpenProject::Fonts(_)));
            let message = error.to_string();
            assert!(
                message.contains("font 'Inter' is declared remote (https://example.com/inter.ttf)"),
                "{message}"
            );
            assert!(message.contains(&cache.display().to_string()), "{message}");
            assert!(message.contains("run `water fetch`"), "{message}");
            assert_eq!(std::fs::read_to_string(&log).unwrap(), "");

            Project::open(&host, &root, ManagedBackends::NONE)
                .await
                .expect("fetch must still be able to open a project with missing fonts");
            assert!(std::fs::read_to_string(&log).unwrap().contains("cargo "));
        });
    }

    #[test]
    fn build_open_accepts_cached_manifest_fonts_and_no_declarations() {
        use sha2::{Digest as _, Sha256};

        for cached_font in [false, true] {
            let machine = TestMachine::new();
            let root = fixture(&machine);
            let host = machine.host(std::iter::empty::<(&str, &str)>());
            smol::block_on(async {
                if cached_font {
                    let url = "https://example.com/inter.ttf";
                    let cache = super::super::assets::cache_dir(&host).unwrap();
                    std::fs::create_dir_all(&cache).unwrap();
                    let hash = hex::encode(Sha256::digest(url.as_bytes()));
                    std::fs::write(cache.join(format!("{hash}.ttf")), b"cached font").unwrap();
                    let mut manifest = Manifest::open(root.join("Water.toml")).await.unwrap();
                    manifest.assets = Some(super::AssetsConfig {
                        font: vec![super::FontConfig {
                            name: "Inter".into(),
                            local_path: None,
                            remote_path: Some(url.into()),
                            platforms: None,
                        }],
                    });
                    manifest.save(&root).await.unwrap();
                }
                Project::open_for_build(&host, &root, ManagedBackends::NONE)
                    .await
                    .expect("available declared fonts do not prevent building");
            });
        }
    }

    /// A workspace fixture: `ws/Cargo.toml` carries `[workspace]` over the
    /// `app` and `dep` members, so the persisted entry's key records three
    /// manifests — the project's own, the path package's, and the
    /// workspace root's — each in its own file an edit can touch alone.
    fn workspace_fixture(machine: &TestMachine) -> (PathBuf, PathBuf, PathBuf) {
        let ws = machine.root().join("ws");
        let app = ws.join("app");
        let dep = ws.join("dep");
        for dir in [app.join("src"), dep.join("src")] {
            std::fs::create_dir_all(&dir).expect("fixture dirs");
            std::fs::write(dir.join("lib.rs"), "").expect("fixture lib");
        }
        std::fs::write(
            app.join("Cargo.toml"),
            "[package]\nname = \"demo_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("app manifest");
        std::fs::write(
            dep.join("Cargo.toml"),
            "[package]\nname = \"pathdep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("dep manifest");
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\", \"dep\"]\nresolver = \"2\"\n",
        )
        .expect("workspace manifest");
        std::fs::write(ws.join("Cargo.lock"), "# this file is @generated\n")
            .expect("workspace lockfile");
        let mut manifest = Manifest::parse(
            "[package]\nname = \"Demo App\"\nbundle_identifier = \"dev.waterui.demo\"\n",
        )
        .expect("fixture Water.toml parses");
        manifest.framework = Some(crate::framework::test_fixtures::stable_framework());
        smol::block_on(manifest.save(&app)).expect("fixture Water.toml");

        machine.install("cargo");
        machine.install("rustc");
        machine.respond(
            "RUSTC_VERBOSE",
            "rustc 1.99.0 (waterui-test)\n\
             binary: rustc\n\
             host: x86_64-unknown-linux-gnu\n\
             release: 1.99.0\n\
             LLVM version: 20.1.0\n",
        );
        machine.respond("CARGO_METADATA", &cargo_metadata_json(&app, &ws));
        (ws, app, dep)
    }

    /// Set every file under `dir` to one fixed time in the past.
    fn settle(dir: &Path) {
        let time = filetime::FileTime::from_unix_time(1_700_000_000, 0);
        let mut pending = vec![dir.to_path_buf()];
        while let Some(path) = pending.pop() {
            if path.is_dir() {
                pending.extend(
                    std::fs::read_dir(&path)
                        .expect("fixture dir lists")
                        .map(|entry| entry.expect("fixture entry").path()),
                );
            } else {
                filetime::set_file_mtime(&path, time).expect("fixture mtime");
            }
        }
    }

    /// Open the fixture project on `host` and ask its linux graph for the
    /// linked browser engine — the one-call resolve the persisted-layer
    /// test counts `cargo tree` invocations through.
    async fn resolve_graph_answer(host: &crate::toolchain::Host, app_root: &Path, linux: &Triple) {
        Project::open(host, app_root, ManagedBackends::NONE)
            .await
            .expect("the project opens on the fixture machine")
            .linked_browser_engine(linux)
            .await
            .expect("the linux graph resolves");
    }

    /// One project, two build targets, one question: the graph a build is
    /// planned from is the graph `cargo tree --target <triple>` resolves
    /// for the build's own target — and each triple's resolve is cached
    /// under its own triple, so a repeat asks nothing and one target's
    /// answer never serves another.
    #[test]
    fn the_runtime_graph_resolves_per_build_target() {
        smol::block_on(async {
            let machine = TestMachine::new();
            let root = fixture(&machine);

            let linux = Triple::from_str(LINUX).expect("linux triple");
            let windows = Triple::from_str(WINDOWS).expect("windows triple");
            // The tree's path rows name real files — the persisted entry
            // hashes every one, so an unreadable one is an error now.
            let app = dunce::canonicalize(&root).expect("fixture root canonicalizes");
            machine.respond(
                &format!("CARGO_TREE_{LINUX}"),
                &format!(
                    "demo_app v0.1.0 ({})\n\
                     waterui-browser-wpe v0.4.1 \
                     (registry+https://github.com/rust-lang/crates.io-index)\n",
                    app.display()
                ),
            );
            machine.respond(
                &format!("CARGO_TREE_{WINDOWS}"),
                &format!("demo_app v0.1.0 ({})\n", app.display()),
            );

            let log = machine.file("invocations.log", "");
            let host = machine.host([("WATERUI_FAKE_LOG", log.as_os_str())]);
            let project = Project::open(&host, &root, ManagedBackends::NONE)
                .await
                .expect("the project opens on the fixture machine");

            assert_eq!(
                project
                    .linked_browser_engine(&linux)
                    .await
                    .expect("linux graph resolves"),
                Some(ResolvedWebViewBackend::Wpe),
            );
            assert_eq!(
                project
                    .linked_browser_engine(&windows)
                    .await
                    .expect("windows graph resolves"),
                None,
            );
            // The cache is per triple: re-asking for the same target
            // resolves nothing again.
            project
                .linked_browser_engine(&linux)
                .await
                .expect("the cached linux graph still answers");

            let invocations = std::fs::read_to_string(&log).expect("invocation log");
            for target in [&linux, &windows] {
                assert_eq!(
                    invocations
                        .lines()
                        .filter(|line| line.starts_with("cargo tree"))
                        .filter(|line| line.contains(&format!("--target {target}")))
                        .count(),
                    1,
                    "exactly one `cargo tree --target` for {target}: {invocations}"
                );
            }
        });
    }

    /// Each OS's section reads its own serving set's graphs: the Hydrolysis
    /// manifest's per-OS tables take Linux's `wpe` answer where macOS's
    /// takes none — the per-target split the disagreement error names.
    #[test]
    fn native_browser_answers_resolve_per_os() {
        smol::block_on(async {
            let machine = TestMachine::new();
            let root = fixture(&machine);

            let macos = TargetPlatform::MacOS.triple();
            let app = dunce::canonicalize(&root).expect("fixture root canonicalizes");
            for target in crate::platform::NativeOs::Linux.serving_triples() {
                machine.respond(
                    &format!("CARGO_TREE_{target}"),
                    &format!(
                        "demo_app v0.1.0 ({})\n\
                         waterui-webview v0.4.1 \
                         (registry+https://github.com/rust-lang/crates.io-index)\n\
                         waterui-browser-wpe v0.4.1 \
                         (registry+https://github.com/rust-lang/crates.io-index)\n\
                         waterui-webview feature \"webview\"\n",
                        app.display()
                    ),
                );
            }
            machine.respond(
                &format!("CARGO_TREE_{macos}"),
                &format!(
                    "demo_app v0.1.0 ({})\n\
                     waterui-webview v0.4.1 \
                     (registry+https://github.com/rust-lang/crates.io-index)\n\
                     waterui-webview feature \"webview\"\n",
                    app.display()
                ),
            );

            let host = machine.host::<&'static str, &'static str>([]);
            let project = Project::open(&host, &root, ManagedBackends::NONE)
                .await
                .expect("the project opens on the fixture machine");

            let section = |os: crate::platform::NativeOs| super::GraphSection {
                manifest: "the generated Hydrolysis launcher manifest",
                table: os.cfg(),
                remedy: "the dependency graph answers differently per target, so that \
                         section needs a per-target split inside its own OS",
            };
            let linux = project
                .native_browser_answers(
                    crate::platform::NativeOs::Linux,
                    section(crate::platform::NativeOs::Linux),
                )
                .await
                .expect("linux answers resolve");
            assert_eq!(linux.engine, Some(ResolvedWebViewBackend::Wpe));
            assert!(linux.webview_enabled);

            let macos_answers = project
                .native_browser_answers(
                    crate::platform::NativeOs::MacOs,
                    section(crate::platform::NativeOs::MacOs),
                )
                .await
                .expect("macOS answers resolve");
            assert_eq!(macos_answers.engine, None);
            assert!(macos_answers.webview_enabled);
        });
    }

    #[test]
    fn ios_answers_resolve_video_gpu_and_map_gpu_across_device_and_simulator() {
        smol::block_on(async {
            let machine = TestMachine::new();
            let root = fixture(&machine);
            let app = dunce::canonicalize(&root).expect("fixture root canonicalizes");
            for target in crate::platform::ios_target_triples() {
                machine.respond(
                    &format!("CARGO_TREE_{target}"),
                    &format!(
                        "demo_app v0.1.0 ({})\n\
                         waterui v0.4.1 \
                         (registry+https://github.com/rust-lang/crates.io-index)\n\
                         waterui feature \"map-gpu\"\n\
                         waterui-map-gpu v0.1.0 \
                         (registry+https://github.com/rust-lang/crates.io-index)\n",
                        app.display()
                    ),
                );
            }

            let host = machine.host::<&'static str, &'static str>([]);
            let project = Project::open(&host, &root, ManagedBackends::NONE)
                .await
                .expect("the project opens on the fixture machine");

            let ios = project
                .ios_answers(super::GraphSection {
                    manifest: "the generated Hydrolysis launcher manifest",
                    table: "cfg(target_os = \"ios\")",
                    remedy: "the dependency graph answers differently per target",
                })
                .await
                .expect("iOS answers resolve");
            assert!(ios.map_gpu);
            assert!(!ios.video_gpu);
        });
    }

    /// A generated manifest's serving set must answer every triple it
    /// serves the same — the section cannot express a per-target
    /// difference — so a graph that resolves two ways fails, naming the
    /// triples and the differing answers.
    #[test]
    fn a_serving_set_whose_graphs_disagree_fails_naming_the_targets() {
        smol::block_on(async {
            let machine = TestMachine::new();
            let root = fixture(&machine);

            let linux = Triple::from_str(LINUX).expect("linux triple");
            let windows = Triple::from_str(WINDOWS).expect("windows triple");
            // The tree's path rows name real files — the persisted entry
            // hashes every one, so an unreadable one is an error now.
            let app = dunce::canonicalize(&root).expect("fixture root canonicalizes");
            machine.respond(
                &format!("CARGO_TREE_{LINUX}"),
                &format!(
                    "demo_app v0.1.0 ({})\n\
                     waterui-browser-wpe v0.4.1 \
                     (registry+https://github.com/rust-lang/crates.io-index)\n",
                    app.display()
                ),
            );
            machine.respond(
                &format!("CARGO_TREE_{WINDOWS}"),
                &format!("demo_app v0.1.0 ({})\n", app.display()),
            );

            let host = machine.host::<&'static str, &'static str>([]);
            let project = Project::open(&host, &root, ManagedBackends::NONE)
                .await
                .expect("the project opens on the fixture machine");

            let error = project
                .linked_browser_engine_for(
                    &[linux, windows],
                    super::GraphSection {
                        manifest: "the generated Hydrolysis manifest",
                        table: crate::platform::NativeOs::Linux.cfg(),
                        remedy: "the dependency graph answers differently per target, so \
                                 that section needs a per-target split inside its own OS",
                    },
                )
                .await
                .expect_err("the serving set's graphs disagree")
                .to_string();
            assert!(error.contains(LINUX), "{error}");
            assert!(error.contains(WINDOWS), "{error}");
            assert!(error.contains("wpe"), "{error}");
            assert!(
                error.contains("the generated Hydrolysis manifest"),
                "the error names the generated manifest: {error}"
            );
            assert!(
                error.contains("cfg(target_os = \"linux\")"),
                "the error names the table: {error}"
            );
            assert!(
                error.contains("per-target split"),
                "the error states the remedy: {error}"
            );
        });
    }

    /// The open `water clean` performs — `Project::open` under
    /// managed-backend selection — resolves no dependency graph: rendering
    /// target-derived scaffolds is the build's step, never the open's.
    #[test]
    fn opening_with_managed_backends_resolves_no_dependency_graph() {
        smol::block_on(async {
            let machine = TestMachine::new();
            let root = fixture(&machine);

            let log = machine.file("invocations.log", "");
            let host = machine.host([("WATERUI_FAKE_LOG", log.as_os_str())]);

            // `water clean --backend apple` opens exactly this way.
            Project::open(
                &host,
                &root,
                ManagedBackends::for_backend(TargetBackend::Apple),
            )
            .await
            .expect("a backend-selected open succeeds on the fixture machine");

            let invocations = std::fs::read_to_string(&log).expect("invocation log");
            assert!(
                invocations
                    .lines()
                    .any(|line| line.starts_with("cargo metadata")),
                "the open did run `cargo metadata`: {invocations}"
            );
            assert!(
                invocations
                    .lines()
                    .all(|line| !line.starts_with("cargo tree")),
                "opening with managed backends must not run `cargo tree`: {invocations}"
            );
        });
    }

    /// The persisted layer: a second `Project::open` on the same project
    /// replays the recorded answer without one `cargo tree` invocation —
    /// asserted through the fake tool's invocation log — and every input
    /// the key records re-resolves when it changes: the project manifest,
    /// the lockfile, a path package's manifest, the workspace root
    /// manifest, the `.cargo/config.toml` rustflags and `RUSTFLAGS` in the
    /// host's environment.
    #[test]
    fn a_second_open_replays_the_recorded_answer_and_edits_re_resolve() {
        smol::block_on(async {
            let machine = TestMachine::new();
            let (ws, app_root, dep) = workspace_fixture(&machine);
            let linux = Triple::from_str(LINUX).expect("linux triple");
            let app = dunce::canonicalize(&app_root).expect("app canonicalizes");
            let dep = dunce::canonicalize(&dep).expect("dep canonicalizes");
            machine.respond(
                &format!("CARGO_TREE_{LINUX}"),
                &format!(
                    "demo_app v0.1.0 ({})\npathdep v0.1.0 ({})\n",
                    app.display(),
                    dep.display()
                ),
            );

            let log = machine.file("tree-invocations.log", "");
            let host = machine.host([("WATERUI_FAKE_LOG", log.as_os_str())]);
            let tree_calls = |log: &Path| {
                std::fs::read_to_string(log)
                    .expect("invocation log")
                    .lines()
                    .filter(|line| line.starts_with("cargo tree"))
                    .count()
            };

            // Inputs written moments before a resolve are never recorded —
            // Cargo may have read them mid-write — so every fixture write
            // is settled into the past before the resolve that records it.
            settle(&ws);
            resolve_graph_answer(&host, &app_root, &linux).await;
            let mut expected = 1;
            // The second open answers from the recorded entry alone.
            resolve_graph_answer(&host, &app_root, &linux).await;
            assert_eq!(
                tree_calls(&log),
                expected,
                "the persisted answer replays without a resolve"
            );

            for edited in [
                app.join("Cargo.toml"), // the project manifest
                ws.join("Cargo.lock"),  // the lockfile
                dep.join("Cargo.toml"), // a path package's manifest
                ws.join("Cargo.toml"),  // the workspace root manifest
            ] {
                let text = std::fs::read_to_string(&edited).expect("the input reads");
                std::fs::write(&edited, format!("{text}\n# edited\n")).expect("the input writes");
                settle(&ws);
                expected += 1;
                resolve_graph_answer(&host, &app_root, &linux).await;
                assert_eq!(
                    tree_calls(&log),
                    expected,
                    "{} changed: the resolve re-ran",
                    edited.display()
                );
            }

            // The `.cargo` rustflags chain enters the key too — a config
            // file appearing in it is a new input.
            std::fs::create_dir_all(ws.join(".cargo")).expect("cargo config dir");
            std::fs::write(
                ws.join(".cargo/config.toml"),
                "[build]\nrustflags = [\"--cfg\", \"fixture_flag\"]\n",
            )
            .expect("cargo config");
            settle(&ws);
            expected += 1;
            resolve_graph_answer(&host, &app_root, &linux).await;
            assert_eq!(tree_calls(&log), expected, "cargo config rustflags");

            // And `RUSTFLAGS` the host environment declares.
            let rustflags_host = machine.host([
                ("WATERUI_FAKE_LOG", log.as_os_str()),
                ("RUSTFLAGS", std::ffi::OsStr::new("--cfg fixture_env")),
            ]);
            expected += 1;
            resolve_graph_answer(&rustflags_host, &app_root, &linux).await;
            assert_eq!(tree_calls(&log), expected, "RUSTFLAGS in the host env");
        });
    }

    /// Updating a lockfile that carries multiple `[[patch.unused]]` entries
    /// runs an offline stabilization pass so Cargo < 1.102 rewrites them in
    /// warm-cache order rather than cold-cache `FuturesUnordered` completion
    /// order (rust-lang/cargo#17375). Lockfiles with zero or one unused patch
    /// skip the extra pass.
    #[test]
    fn resolve_cargo_layout_update_stabilizes_only_multiple_unused_patches() {
        smol::block_on(async {
            let machine = TestMachine::new();
            let root = fixture(&machine);
            let log = machine.file("invocations.log", "");
            let host = machine.host([("WATERUI_FAKE_LOG", log.as_os_str())]);

            let metadata_calls = |log: &Path| -> Vec<String> {
                std::fs::read_to_string(log)
                    .expect("read invocation log")
                    .lines()
                    .filter(|line| line.starts_with("cargo metadata"))
                    .map(str::to_owned)
                    .collect()
            };

            // Zero unused patches -> single pass.
            std::fs::write(
                root.join("Cargo.lock"),
                "version = 4\n\n[[package]]\nname = \"demo_app\"\nversion = \"0.1.0\"\n",
            )
            .expect("write baseline lockfile");
            super::resolve_cargo_layout(&host, &root, None, super::CargoResolution::Update)
                .await
                .expect("resolve with zero unused patches");
            let calls = metadata_calls(&log);
            assert_eq!(calls.len(), 1, "unexpected calls: {calls:?}");
            assert!(!calls[0].contains("--offline"), "{calls:?}");

            // One unused patch -> single pass.
            std::fs::write(&log, "").expect("clear log");
            std::fs::write(
                root.join("Cargo.lock"),
                "version = 4\n\n[[package]]\nname = \"demo_app\"\nversion = \"0.1.0\"\n\n[[patch.unused]]\nname = \"alpha\"\nversion = \"0.1.0\"\n",
            )
            .expect("write single-unused lockfile");
            super::resolve_cargo_layout(&host, &root, None, super::CargoResolution::Update)
                .await
                .expect("resolve with one unused patch");
            let calls = metadata_calls(&log);
            assert_eq!(calls.len(), 1, "unexpected calls: {calls:?}");

            // Multiple unused patches -> initial pass + offline stabilization pass.
            std::fs::write(&log, "").expect("clear log");
            std::fs::write(
                root.join("Cargo.lock"),
                "version = 4\n\n[[package]]\nname = \"demo_app\"\nversion = \"0.1.0\"\n\n[[patch.unused]]\nname = \"zeta\"\nversion = \"0.1.0\"\n\n[[patch.unused]]\nname = \"alpha\"\nversion = \"0.1.0\"\n",
            )
            .expect("write multi-unused lockfile");
            super::resolve_cargo_layout(&host, &root, None, super::CargoResolution::Update)
                .await
                .expect("resolve with multiple unused patches");
            let calls = metadata_calls(&log);
            assert_eq!(calls.len(), 2, "expected stabilization pass: {calls:?}");
            assert!(!calls[0].contains("--offline"), "{calls:?}");
            assert!(calls[1].contains("--offline"), "{calls:?}");
        });
    }

    /// Real offline Cargo check: a lockfile with out-of-order `[[patch.unused]]`
    /// entries is rejected by `cargo metadata --locked`, and
    /// `resolve_cargo_layout(..., CargoResolution::Update)` repairs it so
    /// `--locked` succeeds immediately afterwards.
    #[test]
    fn resolve_cargo_layout_update_repairs_unsorted_unused_patches_for_locked_metadata() {
        smol::block_on(async {
            let temp = tempfile::tempdir().expect("tempdir");
            let root = temp.path();
            std::fs::create_dir_all(root.join("src")).expect("src dir");
            std::fs::write(root.join("src/lib.rs"), "").expect("lib.rs");
            for (dir, name) in [("a", "zeta"), ("b", "alpha")] {
                let crate_dir = root.join(dir);
                std::fs::create_dir_all(crate_dir.join("src")).expect("patch crate src dir");
                std::fs::write(crate_dir.join("src/lib.rs"), "").expect("patch lib.rs");
                std::fs::write(
                    crate_dir.join("Cargo.toml"),
                    format!(
                        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"
                    ),
                )
                .expect("patch Cargo.toml");
            }
            std::fs::write(
                root.join("Cargo.toml"),
                r#"[package]
name = "demo_unused_patches"
version = "0.1.0"
edition = "2021"

[patch.crates-io]
zeta = { path = "a" }
alpha = { path = "b" }
"#,
            )
            .expect("root Cargo.toml");
            // Seed the lockfile with unsorted `[[patch.unused]]` entries — the
            // exact failure mode Cargo < 1.102 leaves behind on a cold cache.
            std::fs::write(
                root.join("Cargo.lock"),
                r#"# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = "demo_unused_patches"
version = "0.1.0"

[[patch.unused]]
name = "zeta"
version = "0.1.0"

[[patch.unused]]
name = "alpha"
version = "0.1.0"
"#,
            )
            .expect("unsorted Cargo.lock");

            let host = crate::toolchain::Host::current();
            // Confirm Cargo actually rejects the unsorted lockfile under --locked.
            let error =
                super::resolve_cargo_layout(&host, root, None, super::CargoResolution::Locked)
                    .await
                    .expect_err("unsorted [[patch.unused]] must fail --locked");
            assert!(
                error.to_string().contains("cannot update the lock file"),
                "unexpected --locked error: {error}"
            );

            // `CargoResolution::Update` resolves and stabilizes `[[patch.unused]]`.
            super::resolve_cargo_layout(&host, root, None, super::CargoResolution::Update)
                .await
                .expect("update resolution must succeed");

            // Now `--locked` succeeds against the stabilized lockfile.
            super::resolve_cargo_layout(&host, root, None, super::CargoResolution::Locked)
                .await
                .expect("stabilized lockfile must pass --locked");

            let lock: cargo_lock::Lockfile = std::fs::read_to_string(root.join("Cargo.lock"))
                .expect("read Cargo.lock")
                .parse()
                .expect("parse Cargo.lock");
            let names: Vec<&str> = lock
                .patch
                .unused
                .iter()
                .map(|dep| dep.name.as_str())
                .collect();
            assert_eq!(names, vec!["alpha", "zeta"]);
        });
    }
}

#[cfg(test)]
mod scaffold_tests {
    use std::path::Path;

    use super::{BundleIdentifier, CreateOptions, ManagedBackends, Project, real_toolchain_host};

    /// `water create "1573 App"` derives `1573_app` — a name Cargo rejects
    /// as a package name because it cannot start with a digit. The
    /// derivation refuses it before any scaffold output, naming the derived
    /// name and the rule rather than inventing a mangled name.
    #[test]
    fn a_digit_led_display_name_derives_no_crate_name() {
        let options = CreateOptions {
            name: "1573 App".to_string(),
            bundle_identifier: BundleIdentifier::try_from("dev.waterui.app1573")
                .expect("bundle identifier"),
            waterui_path: None,
            channel: None,
            framework_manifest: None,
            framework: None,
            framework_lock: None,
            author: "water test".to_string(),
            web: None,
        };
        let error = options
            .crate_name()
            .expect_err("the derived name is rejected");
        let message = error.to_string();
        assert!(
            message.contains("1573_app") && message.contains("digit"),
            "the error names the derived name and Cargo's rule: {message}"
        );
    }

    /// The documented `assets!` workflow requires the assets root to exist: the
    /// planner walks it recursively, so a missing directory fails the first
    /// `assets!` call. `water create` must therefore produce it, tracked, and at
    /// exactly the path the generated `Water.toml` declares.
    #[test]
    fn create_scaffolds_the_assets_directory_declared_by_the_manifest() {
        let machine = crate::toolchain::testing::TestMachine::new();
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().join("water-example");

        let checkout = dir.path().join("waterui");
        crate::framework::test_fixtures::write_local_checkout_workspace(&checkout)
            .expect("local checkout");
        let project = smol::block_on(Project::create(
            &real_toolchain_host(&machine),
            &root,
            CreateOptions {
                name: "Water Example".to_string(),
                bundle_identifier: BundleIdentifier::try_from("dev.waterui.waterexample")
                    .expect("bundle identifier"),
                waterui_path: Some(checkout),
                channel: None,
                framework_manifest: None,
                framework: None,
                framework_lock: None,
                author: "Lexo Liu".to_string(),
                web: None,
            },
        ))
        .expect("project creation must succeed");

        let assets = project.assets_dir();
        assert!(
            assets.is_dir(),
            "the assets root {} must exist after `water create`",
            assets.display()
        );
        assert_eq!(
            assets,
            root.join(project.assets_path()),
            "the scaffolded directory must be the one the manifest declares"
        );
        assert!(
            assets.join("README.md").is_file(),
            "a tracked file keeps the assets directory present in git"
        );
    }

    /// Generated crate names carry the project-root tag that keeps a shared
    /// Cargo target directory unambiguous; the names packaged binaries ship
    /// under drop it — a checkout path must never appear in a shipped
    /// executable name.
    #[test]
    fn shipped_binary_names_drop_the_project_root_tag() {
        let machine = crate::toolchain::testing::TestMachine::new();
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().join("water-example");
        let checkout = dir.path().join("waterui");
        crate::framework::test_fixtures::write_local_checkout_workspace(&checkout)
            .expect("local checkout");
        let project = smol::block_on(Project::create(
            &real_toolchain_host(&machine),
            &root,
            CreateOptions {
                name: "Water Example".to_string(),
                bundle_identifier: BundleIdentifier::try_from("dev.waterui.waterexample")
                    .expect("bundle identifier"),
                waterui_path: Some(checkout),
                channel: None,
                framework_manifest: None,
                framework: None,
                framework_lock: None,
                author: "Lexo Liu".to_string(),
                web: None,
            },
        ))
        .expect("project creation must succeed");

        for (shipped, tagged) in [
            (project.gtk4_binary_name(), project.gtk_backend_crate_name()),
            (
                project.hydrolysis_binary_name(),
                project.hydrolysis_backend_crate_name(),
            ),
            (
                project.winui_binary_name(),
                project.winui_backend_crate_name(),
            ),
        ] {
            assert!(
                tagged.as_str().starts_with(&format!("{shipped}-")),
                "the build name must be the shipped name plus the tag: {tagged}"
            );
            assert_eq!(
                tagged.as_str().len() - shipped.as_str().len(),
                9,
                "the tag is a dash plus eight hex digits: {tagged}"
            );
        }
    }

    /// Creates a scaffold project backed by a local checkout workspace so
    /// tests run offline against the current `backend-contract` without
    /// fetching from GitHub or crates.io.
    fn create_project(host: &crate::toolchain::Host, root: &Path, vendor_dir: &Path) -> Project {
        let checkout = vendor_dir.join("waterui-checkout");
        crate::framework::test_fixtures::write_local_checkout_workspace(&checkout)
            .expect("local checkout");
        smol::block_on(Project::create(
            host,
            root,
            CreateOptions {
                name: "Water Example".to_string(),
                bundle_identifier: BundleIdentifier::try_from("dev.waterui.waterexample")
                    .expect("bundle identifier"),
                waterui_path: Some(checkout),
                channel: None,
                framework_manifest: None,
                framework: None,
                framework_lock: None,
                author: "Lexo Liu".to_string(),
                web: None,
            },
        ))
        .expect("project creation must succeed")
    }

    /// Opening a project for a platform the CLI manages a native backend
    /// for scaffolds that backend and nothing else: an Android open — whose
    /// backends are generated on demand by the command that runs them —
    /// must leave no Apple project behind.
    #[test]
    fn opening_a_project_scaffolds_only_the_platforms_managed_backend() {
        use crate::apple::backend::AppleBackend;
        use crate::platform::TargetPlatform;

        let machine = crate::toolchain::testing::TestMachine::new();

        for (platform, apple_expected) in [
            (TargetPlatform::MacOS, true),
            (TargetPlatform::Android, false),
        ] {
            let dir = tempfile::tempdir().expect("temp dir");
            let root = dir.path().join("water-example");
            create_project(&real_toolchain_host(&machine), &root, dir.path());

            let project = smol::block_on(Project::open(
                &real_toolchain_host(&machine),
                &root,
                ManagedBackends::for_platform(platform),
            ))
            .expect("opening the project must succeed");

            let apple_path = project.backend_path::<AppleBackend>();
            assert_eq!(
                project.apple_backend().is_some(),
                apple_expected,
                "{platform:?}: apple backend"
            );
            assert_eq!(
                apple_path.exists(),
                apple_expected,
                "{platform:?}: {}",
                apple_path.display()
            );
        }
    }

    /// An Apple companion a previous render left behind — a manifest naming a
    /// `waterui-apple` path dependency that no longer resolves plus the
    /// entry-owning bin file — is not touched by `Project::open`: rendering
    /// target-derived scaffolds is no open's job. The build path's render
    /// replaces it wholesale before anything reads the manifest, and the
    /// open itself must not fail on the stale manifest.
    #[test]
    fn open_leaves_a_stale_apple_companion_for_the_builds_render() {
        use crate::platform::TargetPlatform;

        let machine = crate::toolchain::testing::TestMachine::new();
        let dir = tempfile::tempdir().expect("temp dir");
        let base = dunce::canonicalize(dir.path()).expect("canonical temp dir");
        let root = base.join("water-example");
        create_project(&real_toolchain_host(&machine), &root, &base);

        // A `waterui_path` checkout carrying the pieces the render
        // resolves: `waterui` at the root and the `backends/apple` member
        // slot `waterui-apple` resolves through.
        let waterui_root = base.join("waterui-checkout");
        // The stale companion's `waterui-apple` dependency names a slot that
        // does not exist — nothing may resolve the stale manifest at all.
        let missing_apple = waterui_root.join("backends/old-apple");
        let water_toml = root.join("Water.toml");
        let mut document: toml_edit::DocumentMut = std::fs::read_to_string(&water_toml)
            .expect("Water.toml exists")
            .parse()
            .expect("Water.toml parses");
        document["waterui_path"] = toml_edit::value(waterui_root.to_string_lossy().as_ref());
        std::fs::write(&water_toml, document.to_string()).expect("name the framework checkout");

        // Shape the build cache before seeding, on the machine the open
        // runs on: `ensure_project_build_cache` records the project root
        // and this CLI's commit in its metadata and wipes any cache
        // directory whose metadata does not match, so only a companion
        // left inside a shaped cache survives to the open.
        let companion_dir = smol::block_on(crate::water_dir::ensure_project_build_cache(
            &real_toolchain_host(&machine),
            &root,
        ))
        .expect("build cache dir")
        .join("apple-companion");

        // The stale companion: a manifest carrying a `waterui-apple` path
        // dependency that no longer resolves plus the entry file, so a
        // `cargo metadata` on it would fail.
        std::fs::create_dir_all(companion_dir.join("src/bin")).expect("stale companion dir");
        let mut stale = toml_edit::DocumentMut::new();
        stale["package"]["name"] = toml_edit::value("water-example-apple");
        stale["package"]["version"] = toml_edit::value("0.1.0");
        stale["package"]["edition"] = toml_edit::value("2021");
        stale["dependencies"]["waterui-apple"]["path"] =
            toml_edit::value(missing_apple.to_string_lossy().as_ref());
        let stale_manifest = stale.to_string();
        std::fs::write(companion_dir.join("Cargo.toml"), &stale_manifest)
            .expect("seed the stale companion manifest");
        std::fs::write(companion_dir.join("src/lib.rs"), "").expect("seed the stale companion lib");
        std::fs::write(companion_dir.join("src/bin/waterui-apple-main.rs"), "")
            .expect("seed the stale apple entry file");

        let project = smol::block_on(Project::open(
            &real_toolchain_host(&machine),
            &root,
            ManagedBackends::for_platform(TargetPlatform::Android),
        ))
        .expect("the open must not read the stale companion's unresolvable manifest");

        // The open leaves the companion as it found it — the render is the
        // build path's step.
        let on_disk = std::fs::read_to_string(project.apple_crate_path().join("Cargo.toml"))
            .expect("the companion manifest still reads");
        assert_eq!(
            on_disk, stale_manifest,
            "the open must leave the stale companion alone"
        );

        smol::block_on(project.scaffold_apple_companion())
            .expect("the build path's render rewrites the stale companion");

        let rendered = std::fs::read_to_string(project.apple_crate_path().join("Cargo.toml"))
            .expect("the re-rendered companion manifest");
        let manifest = rendered
            .parse::<toml::Table>()
            .expect("the re-rendered manifest parses");
        let entry_file = project
            .apple_crate_path()
            .join("src/bin/waterui-apple-main.rs");
        if cfg!(target_os = "macos") {
            // A host that can produce an Apple build renders the Apple
            // pieces — the manifest is a function of the project, not of
            // the invocation that rendered it.
            assert!(rendered.contains("waterui-apple"), "{rendered}");
            assert!(entry_file.exists(), "the Apple entry file is rendered");
        } else {
            assert!(!rendered.contains("waterui-apple"), "{rendered}");
            assert!(
                manifest
                    .get("bin")
                    .and_then(toml::Value::as_array)
                    .is_none_or(Vec::is_empty),
                "a companion rendered off macOS declares no entry-owning bin"
            );
            assert!(
                !entry_file.exists(),
                "a companion rendered off macOS removes the stale entry file"
            );
        }
    }

    /// The companion's Apple pieces exist only where an Apple build can
    /// run: a render on a host that cannot produce one emits no
    /// `waterui-apple`, even for a project whose checkout carries the Apple
    /// backend — the manifest it writes must resolve on the host that
    /// rendered it.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn companion_carries_no_apple_pieces_off_macos() {
        let machine = crate::toolchain::testing::TestMachine::new();
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().join("water-example");
        let project = create_project(&real_toolchain_host(&machine), &root, dir.path());

        smol::block_on(project.scaffold_apple_companion())
            .expect("a scaffold off macOS must succeed");

        let rendered = std::fs::read_to_string(project.apple_crate_path().join("Cargo.toml"))
            .expect("the rendered companion manifest");
        assert!(!rendered.contains("waterui-apple"), "{rendered}");
        assert!(
            !project
                .apple_crate_path()
                .join("src/bin/waterui-apple-main.rs")
                .exists(),
            "a companion rendered off macOS renders no apple entry file"
        );
    }

    /// Packaged executables stage under the project's own managed backend
    /// directory — `dist/<platform>/<profile>` below `backend_path` — so
    /// two projects sharing a crate name, most often two worktrees of one
    /// project, never write the same shipped path the way the shared Cargo
    /// profile directory made them.
    #[test]
    fn same_named_projects_stage_packaged_binaries_under_their_own_backends() {
        let machine = crate::toolchain::testing::TestMachine::new();
        let host = real_toolchain_host(&machine);
        let dir = tempfile::tempdir().expect("temp dir");
        let checkout = dir.path().join("waterui");
        crate::framework::test_fixtures::write_local_checkout_workspace(&checkout)
            .expect("local checkout");
        let create = |root: &Path| {
            smol::block_on(Project::create(
                &host,
                root,
                CreateOptions {
                    name: "Water Example".to_string(),
                    bundle_identifier: BundleIdentifier::try_from("dev.waterui.waterexample")
                        .expect("bundle identifier"),
                    waterui_path: Some(checkout.clone()),
                    channel: None,
                    framework_manifest: None,
                    framework: None,
                    framework_lock: None,
                    author: "Lexo Liu".to_string(),
                    web: None,
                },
            ))
            .expect("project creation must succeed")
        };
        let first = create(&dir.path().join("one/demo"));
        let second = create(&dir.path().join("two/demo"));

        let staged = |project: &Project| {
            crate::platforming::packaging::dist_dir(
                &project.backend_path::<crate::hydrolysis::backend::HydrolysisBackend>(),
                "linux",
                Some("release"),
            )
            .join(project.hydrolysis_binary_name().as_str())
        };
        let first_staged = staged(&first);
        let second_staged = staged(&second);

        assert_ne!(
            first_staged, second_staged,
            "same-named projects must not stage the same shipped path"
        );
        for (project, staged) in [(&first, &first_staged), (&second, &second_staged)] {
            assert!(
                staged.starts_with(
                    project.backend_path::<crate::hydrolysis::backend::HydrolysisBackend>()
                ),
                "{} must live under the project's own managed backend directory",
                staged.display()
            );
        }
    }
}

#[cfg(test)]
mod local_patch_tests {
    use std::path::{Path, PathBuf};

    use super::{BundleIdentifier, CreateOptions, FailToCreateProject, Project, ProjectDraft};
    use crate::{framework::test_fixtures::write_local_checkout, toolchain::testing::TestMachine};

    const WATER_TOML: &str = "waterui_path = \"../waterui\"\n\n[package]\nname = \"App\"\nbundle_identifier = \"dev.waterui.app\"\n";

    /// [`Project::refresh_local_patches`] with the checkout's members read
    /// from disk.
    async fn refresh_from_disk(
        app: &Path,
        waterui_path: &Path,
        written: &cargo_toml::PatchSet,
    ) -> eyre::Result<()> {
        let members = crate::framework::checkout_member_packages(&app.join(waterui_path))?;
        Project::refresh_local_patches(app, waterui_path, written, &members).await
    }

    /// A checkout beside a project directory `app`, returning the project.
    fn checkout_and_project(directory: &Path) -> std::path::PathBuf {
        let checkout = directory.join("waterui");
        std::fs::create_dir_all(&checkout).expect("checkout dir");
        std::fs::write(
            checkout.join("Cargo.toml"),
            include_str!("../../tests/fixtures/local_checkout_patches.toml"),
        )
        .expect("checkout manifest");
        let app = directory.join("app");
        std::fs::create_dir_all(&app).expect("project dir");
        app
    }

    /// A project on a `waterui_path` keeps the checkout's entries in its
    /// `[patch]` tables current every time it opens — the entries recorded as
    /// copied earlier are replaced, so a dropped one disappears and a moved one
    /// follows — while the project's own entries stay as written, and a
    /// project already in line is left byte-for-byte alone.
    #[test]
    fn a_local_checkout_project_follows_the_checkout_and_keeps_its_own_patches() {
        let directory = tempfile::tempdir().expect("temp dir");
        let app = checkout_and_project(directory.path());
        let cargo_path = app.join("Cargo.toml");
        std::fs::write(
            &cargo_path,
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nwaterui = { path = \"../waterui\" }\n\n[patch.crates-io]\nwaterui-core = { path = \"../elsewhere/core\" }\nstale = { path = \"../elsewhere/stale\" }\nnami-derive = { git = \"https://github.com/water-rs/nami\", rev = \"1ffe641ad7e18d341a7cb6d8bcb326d76fb7cf03\" }\n",
        )
        .expect("project manifest");
        let water_path = app.join("Water.toml");
        std::fs::write(
            &water_path,
            format!(
                "{WATER_TOML}\n[waterui_patches.crates-io.waterui-core]\npath = \"../elsewhere/core\"\n\n[waterui_patches.crates-io.stale]\npath = \"../elsewhere/stale\"\n"
            ),
        )
        .expect("water manifest");
        let written = super::Manifest::open(&water_path);
        let written = smol::block_on(written)
            .expect("water manifest parses")
            .waterui_patches;

        smol::block_on(refresh_from_disk(&app, Path::new("../waterui"), &written))
            .expect("tables refresh");
        let refreshed = std::fs::read_to_string(&cargo_path).expect("refreshed manifest");
        let manifest = cargo_toml::Manifest::from_str(&refreshed).expect("manifest parses");
        let crates_io = &manifest.patch["crates-io"];
        let cargo_toml::Dependency::Detailed(core) = &crates_io["waterui-core"] else {
            panic!("the core patch is a path dependency");
        };
        assert_eq!(core.path.as_deref(), Some("../waterui/core"));
        assert!(!crates_io.contains_key("stale"));
        assert!(crates_io.contains_key("vello"));
        assert!(
            refreshed.contains(
                "nami-derive = { git = \"https://github.com/water-rs/nami\", rev = \"1ffe641ad7e18d341a7cb6d8bcb326d76fb7cf03\" }"
            ),
            "the project's own entry keeps its spelling:\n{refreshed}"
        );
        assert!(refreshed.starts_with("[package]"));
        let recorded = smol::block_on(super::Manifest::open(&water_path))
            .expect("water manifest parses")
            .waterui_patches;
        assert_eq!(
            recorded,
            crate::templates::local_framework_patches(
                &app,
                Path::new("../waterui"),
                &crate::framework::checkout_member_packages(&app.join("../waterui"))
                    .expect("checkout members"),
            )
            .expect("checkout tables"),
            "Water.toml records exactly the checkout's copy"
        );
        let recorded_text = std::fs::read_to_string(&water_path).expect("water manifest");
        assert!(
            recorded_text.starts_with(WATER_TOML)
                && recorded_text.contains("\n[waterui_patches.crates-io.waterui-core]\npath = "),
            "the record is spliced in as one table per entry:\n{recorded_text}"
        );

        smol::block_on(refresh_from_disk(&app, Path::new("../waterui"), &recorded))
            .expect("second refresh");
        assert_eq!(
            std::fs::read_to_string(&cargo_path).expect("manifest after the second refresh"),
            refreshed
        );
        assert_eq!(
            std::fs::read_to_string(&water_path).expect("water manifest after the second refresh"),
            recorded_text
        );
    }

    /// A project entry for a crate the checkout patches to somewhere else
    /// overrides the checkout's: it stays as written, the checkout's entry is
    /// not copied beside it nor recorded, and dropping the override later
    /// brings the checkout's entry back.
    #[test]
    fn a_project_entry_overrides_the_checkouts_for_the_same_crate() {
        let directory = tempfile::tempdir().expect("temp dir");
        let app = checkout_and_project(directory.path());
        let cargo_path = app.join("Cargo.toml");
        let header = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n";
        let manifest = format!(
            "{header}\n[patch.crates-io]\nvello = {{ git = \"https://github.com/linebender/vello\", rev = \"project-rev\" }}\n"
        );
        std::fs::write(&cargo_path, &manifest).expect("project manifest");
        let water_path = app.join("Water.toml");
        std::fs::write(&water_path, WATER_TOML).expect("water manifest");

        smol::block_on(refresh_from_disk(
            &app,
            Path::new("../waterui"),
            &cargo_toml::PatchSet::new(),
        ))
        .expect("an override refreshes");

        let refreshed = std::fs::read_to_string(&cargo_path).expect("refreshed manifest");
        let crates_io = &cargo_toml::Manifest::from_str(&refreshed)
            .expect("manifest parses")
            .patch["crates-io"];
        let cargo_toml::Dependency::Detailed(vello) = &crates_io["vello"] else {
            panic!("the vello patch is a git dependency");
        };
        assert_eq!(vello.rev.as_deref(), Some("project-rev"));
        assert!(crates_io.contains_key("waterui-core"), "the rest is copied");
        let recorded = smol::block_on(super::Manifest::open(&water_path))
            .expect("water manifest parses")
            .waterui_patches;
        assert!(
            !recorded["crates-io"].contains_key("vello"),
            "the overridden entry was not copied, so it is not recorded"
        );

        // Dropping the override hands the crate back to the checkout.
        let mut document: toml_edit::DocumentMut = refreshed.parse().expect("manifest parses");
        document["patch"]["crates-io"]
            .as_table_like_mut()
            .expect("crates-io table")
            .remove("vello");
        std::fs::write(&cargo_path, document.to_string()).expect("override dropped");
        smol::block_on(refresh_from_disk(&app, Path::new("../waterui"), &recorded))
            .expect("second refresh");
        let crates_io = cargo_toml::Manifest::from_path(&cargo_path)
            .expect("manifest parses")
            .patch
            .remove("crates-io")
            .expect("crates-io table");
        let cargo_toml::Dependency::Detailed(vello) = &crates_io["vello"] else {
            panic!("the vello patch is a git dependency");
        };
        assert_eq!(
            vello.git.as_deref(),
            Some("https://github.com/testerliu/vello")
        );
    }

    /// A project inside the checkout's own workspace — every example in this
    /// repository — is already governed by the checkout's tables, so nothing is
    /// copied into the member manifest, where Cargo would ignore it and warn on
    /// every build.
    #[test]
    fn a_member_of_the_checkouts_workspace_keeps_its_manifest() {
        let directory = tempfile::tempdir().expect("temp dir");
        let checkout = directory.path().join("waterui");
        let app = checkout.join("examples/app");
        std::fs::create_dir_all(&app).expect("project dir");
        std::fs::write(
            checkout.join("Cargo.toml"),
            include_str!("../../tests/fixtures/local_checkout_patches.toml"),
        )
        .expect("checkout manifest");
        let manifest = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nwaterui = { path = \"../..\" }\n";
        let cargo_path = app.join("Cargo.toml");
        std::fs::write(&cargo_path, manifest).expect("project manifest");

        smol::block_on(refresh_from_disk(
            &app,
            Path::new("../.."),
            &cargo_toml::PatchSet::new(),
        ))
        .expect("tables refresh");

        assert_eq!(
            std::fs::read_to_string(&cargo_path).expect("manifest after the refresh"),
            manifest
        );
    }

    /// A project inside someone else's workspace cannot carry the tables at all:
    /// Cargo reads them from that workspace root. Saying which manifest they
    /// belong in beats writing a copy that is read by nobody.
    #[test]
    fn a_member_of_a_foreign_workspace_is_told_where_the_tables_belong() {
        let directory = tempfile::tempdir().expect("temp dir");
        let checkout = directory.path().join("waterui");
        std::fs::create_dir_all(&checkout).expect("checkout dir");
        std::fs::write(
            checkout.join("Cargo.toml"),
            include_str!("../../tests/fixtures/local_checkout_patches.toml"),
        )
        .expect("checkout manifest");
        let workspace = directory.path().join("their-workspace");
        let app = workspace.join("app");
        std::fs::create_dir_all(&app).expect("project dir");
        std::fs::write(
            workspace.join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\"]\n",
        )
        .expect("workspace manifest");
        let manifest = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nwaterui = { path = \"../../waterui\" }\n";
        let cargo_path = app.join("Cargo.toml");
        std::fs::write(&cargo_path, manifest).expect("project manifest");

        let error = smol::block_on(refresh_from_disk(
            &app,
            Path::new("../../waterui"),
            &cargo_toml::PatchSet::new(),
        ))
        .expect_err("a copy here would be ignored");

        let message = error.to_string();
        assert!(message.contains("their-workspace"), "{message}");
        assert_eq!(
            std::fs::read_to_string(&cargo_path).expect("manifest after the refusal"),
            manifest
        );
    }

    fn local_create_options(waterui_path: PathBuf) -> CreateOptions {
        CreateOptions {
            name: "Water Example".to_string(),
            bundle_identifier: BundleIdentifier::try_from("dev.waterui.waterexample")
                .expect("bundle identifier"),
            waterui_path: Some(waterui_path),
            channel: None,
            framework_manifest: None,
            framework: None,
            framework_lock: None,
            author: "water test".to_string(),
            web: None,
        }
    }

    fn local_checkout(machine: &TestMachine) -> std::io::Result<PathBuf> {
        let checkout = machine.root().join("waterui");
        write_local_checkout(&checkout)?;
        Ok(checkout)
    }

    #[test]
    fn create_removes_what_it_wrote_when_a_later_step_fails() -> std::io::Result<()> {
        let machine = TestMachine::new();
        machine.install("cargo");
        machine.install("git");
        let host = machine.host::<&str, &str>([]);
        let checkout = local_checkout(&machine)?;
        let root = machine.root().join("water-example");
        std::fs::write(machine.home().join(".water"), "not a directory")
            .expect("block the Water home directory");

        let error = smol::block_on(ProjectDraft::create(
            &host,
            &root,
            local_create_options(checkout),
        ))
        .expect_err("the build-cache setup must fail");
        assert!(
            matches!(error, FailToCreateProject::BuildCache(_)),
            "{error}"
        );
        assert!(
            !root.exists(),
            "partial project root remains: {}",
            root.display()
        );
        Ok(())
    }

    #[test]
    fn discarding_a_draft_removes_the_project_and_returns_the_error() -> std::io::Result<()> {
        let machine = TestMachine::new();
        machine.install("cargo");
        machine.install("git");
        let log = machine.file("draft-tools.log", "");
        let host = machine.host([("WATERUI_FAKE_LOG", log.as_os_str())]);
        let checkout = local_checkout(&machine)?;
        let root = machine.root().join("water-example");

        let draft = smol::block_on(ProjectDraft::create(
            &host,
            &root,
            local_create_options(checkout),
        ))
        .expect("project draft creation");
        let cache = crate::water_dir::build_cache_container_for_on(&host, &root)
            .expect("cache container path");
        let error = smol::block_on(draft.discard(eyre::eyre!("frontend failed")));
        assert_eq!(error.to_string(), "frontend failed");
        assert!(
            !root.exists(),
            "discarded project root remains: {}",
            root.display()
        );
        assert!(
            !cache.exists(),
            "discarded project cache remains: {}",
            cache.display()
        );
        let calls = std::fs::read_to_string(&log)?;
        assert!(
            !calls.lines().any(|line| line.starts_with("cargo metadata")),
            "unexpected metadata before a layout request: {calls}"
        );
        Ok(())
    }
}

#[cfg(test)]
mod embedded_declaration_tests {
    use super::Manifest;

    fn parse(toml: &str) -> Manifest {
        toml::from_str(toml).expect("manifest parses")
    }

    /// `[package] embedded = true` declares the crate a library a host app
    /// embeds (water-rs/cli#223); absent the key the crate owns the app
    /// entry as before.
    #[test]
    fn embedded_defaults_to_the_entry_owning_mode() {
        let manifest = parse(
            r#"
                [package]
                name = "Demo"
                bundle_identifier = "dev.waterui.demo"
            "#,
        );
        assert!(!manifest.package.embedded);

        let embedded = parse(
            r#"
                [package]
                name = "Demo"
                bundle_identifier = "dev.waterui.demo"
                embedded = true
            "#,
        );
        assert!(embedded.package.embedded);
    }

    /// `embedded` serializes back out only when set — `Water.toml` stays
    /// quiet about the default.
    #[test]
    fn embedded_serializes_only_when_true() {
        let manifest = parse(
            r#"
                [package]
                name = "Demo"
                bundle_identifier = "dev.waterui.demo"
            "#,
        );
        assert!(
            !toml::to_string(&manifest.package)
                .expect("package serializes")
                .contains("embedded")
        );

        let embedded = parse(
            r#"
                [package]
                name = "Demo"
                bundle_identifier = "dev.waterui.demo"
                embedded = true
            "#,
        );
        assert!(
            toml::to_string(&embedded.package)
                .expect("package serializes")
                .contains("embedded = true")
        );
    }
}

#[cfg(test)]
mod wpe_metadata_tests {
    use cargo_metadata::{Metadata, MetadataCommand};
    use serde_json::{Value, json};

    use super::{normal_dependency_packages, select_wpe_package};

    fn package(id: &str, name: &str, version: &str) -> Value {
        json!({
            "id": id,
            "name": name,
            "version": version,
            "source": null,
            "license": null,
            "license_file": null,
            "description": null,
            "dependencies": [],
            "targets": [],
            "features": {},
            "manifest_path": format!("/workspace/{id}/Cargo.toml"),
            "metadata": {},
            "publish": null,
            "authors": [],
            "categories": [],
            "keywords": [],
            "edition": "2024",
            "rust_version": null,
            "readme": null,
            "repository": null,
            "homepage": null,
            "documentation": null,
            "links": null,
            "default_run": null
        })
    }

    fn node(id: &str, edges: &[(&str, Option<&str>)]) -> Value {
        let dependencies: Vec<_> = edges.iter().map(|(package, _)| *package).collect();
        let deps: Vec<_> = edges
            .iter()
            .map(|(package, kind)| {
                json!({
                    "name": package,
                    "pkg": package,
                    "dep_kinds": [{"kind": kind, "target": null}]
                })
            })
            .collect();
        json!({
            "id": id,
            "dependencies": dependencies,
            "deps": deps,
            "features": []
        })
    }

    fn graph(nodes: &[Value]) -> Metadata {
        let document = json!({
            "packages": [
                package("app", "app", "0.1.0"),
                package("left", "left", "0.1.0"),
                package("right", "right", "0.1.0"),
                package("wpe-one", "waterui-browser-wpe", "0.5.1"),
                package("wpe-two", "waterui-browser-wpe", "0.6.0")
            ],
            "workspace_members": ["app"],
            "workspace_default_members": ["app"],
            "resolve": {"root": "app", "nodes": nodes},
            "target_directory": "/workspace/target",
            "build_directory": "/workspace/target",
            "workspace_root": "/workspace",
            "metadata": {},
            "version": 1
        });
        MetadataCommand::parse(serde_json::to_string(&document).unwrap())
            .expect("the synthetic Cargo metadata graph must decode")
    }

    #[test]
    fn resolved_features_exclude_build_and_test_only_packages() {
        let mut enabled = node("left", &[]);
        enabled["features"] = json!(["list"]);
        let metadata = graph(&[
            node(
                "app",
                &[
                    ("left", None),
                    ("right", Some("dev")),
                    ("wpe-one", Some("build")),
                ],
            ),
            enabled,
            node("right", &[]),
            node("wpe-one", &[]),
        ]);
        let features = super::resolved_manifest_features(&metadata).expect("runtime feature graph");
        assert_eq!(
            features
                .enabled
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["app", "left"]
        );
        assert!(features.enabled["left"].contains("list"));
    }

    #[test]
    fn resolved_features_merge_declarations_of_runtime_package_versions() {
        let mut metadata = graph(&[
            node("app", &[("wpe-one", None), ("wpe-two", None)]),
            node("wpe-one", &[]),
            node("wpe-two", &[]),
        ]);
        metadata.packages[3]
            .features
            .insert("first".into(), Vec::new());
        metadata.packages[4]
            .features
            .insert("second".into(), Vec::new());
        let features = super::resolved_manifest_features(&metadata).expect("runtime feature graph");
        assert_eq!(
            features.declared["waterui-browser-wpe"],
            std::collections::BTreeSet::from(["first".to_owned(), "second".to_owned()])
        );
        assert!(!features.declared.contains_key("left"));
    }

    #[test]
    fn manifest_feature_cache_distinguishes_cargo_selections() {
        use super::super::facts::Fact as _;
        let mut query = super::ManifestFeatures {
            manifest: "/workspace/Cargo.toml".into(),
            target: "aarch64-linux-android".into(),
            features: Vec::new(),
            permits: std::sync::Arc::new(async_lock::Semaphore::new(1)),
        };
        let defaults = query.question();
        query.features.push("app/extra-controls".into());
        assert_ne!(defaults, query.question());
    }

    #[test]
    fn wpe_package_reached_through_a_diamond_is_selected_once() {
        let metadata = graph(&[
            node("app", &[("left", None), ("right", None)]),
            node("left", &[("wpe-one", None)]),
            node("right", &[("wpe-one", None)]),
            node("wpe-one", &[]),
        ]);
        let selected = select_wpe_package(&metadata, "app", "x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(selected.id.repr, "wpe-one");
        assert_eq!(selected.version.to_string(), "0.5.1");
    }

    #[test]
    fn distinct_reachable_wpe_versions_are_ambiguous() {
        let metadata = graph(&[
            node("app", &[("wpe-one", None), ("wpe-two", None)]),
            node("wpe-one", &[]),
            node("wpe-two", &[]),
        ]);
        let error = select_wpe_package(&metadata, "app", "x86_64-unknown-linux-gnu")
            .unwrap_err()
            .to_string();
        assert!(error.contains("2 distinct waterui-browser-wpe versions"));
    }

    #[test]
    fn dev_and_build_wpe_versions_do_not_make_the_runtime_ambiguous() {
        let metadata = graph(&[
            node(
                "app",
                &[
                    ("wpe-one", None),
                    ("wpe-two", Some("dev")),
                    ("wpe-two", Some("build")),
                ],
            ),
            node("wpe-one", &[]),
            node("wpe-two", &[]),
        ]);
        let selected = select_wpe_package(&metadata, "app", "x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(selected.id.repr, "wpe-one");
    }

    #[test]
    fn dev_and_build_only_wpe_packages_are_not_application_runtimes() {
        let metadata = graph(&[
            node(
                "app",
                &[("wpe-one", Some("dev")), ("wpe-two", Some("build"))],
            ),
            node("wpe-one", &[]),
            node("wpe-two", &[]),
        ]);
        let error = select_wpe_package(&metadata, "app", "aarch64-unknown-linux-gnu")
            .unwrap_err()
            .to_string();
        assert!(error.contains("reaches no waterui-browser-wpe"));
    }

    #[test]
    fn a_missing_reachable_resolve_node_is_an_error() {
        let metadata = graph(&[node("app", &[("wpe-one", None)])]);
        let error = select_wpe_package(&metadata, "app", "x86_64-unknown-linux-gnu")
            .unwrap_err()
            .to_string();
        assert!(error.contains("references a node wpe-one it omits"));
    }

    #[test]
    fn a_missing_reachable_package_is_an_error() {
        let metadata = graph(&[
            node("app", &[("unlisted-package", None)]),
            node("unlisted-package", &[]),
        ]);
        let error = select_wpe_package(&metadata, "app", "x86_64-unknown-linux-gnu")
            .unwrap_err()
            .to_string();
        assert!(error.contains("references a package unlisted-package that metadata omits"));
    }

    #[test]
    fn normal_dependency_packages_exclude_the_root_dev_edges_and_unreachable_nodes() {
        // `right` is a resolved node no edge from the root reaches, `wpe-two`
        // hangs off a dev edge, and `wpe-one` is reached through a diamond.
        let metadata = graph(&[
            node(
                "app",
                &[("left", None), ("wpe-one", None), ("wpe-two", Some("dev"))],
            ),
            node("left", &[("wpe-one", None)]),
            node("right", &[("wpe-one", None)]),
            node("wpe-one", &[]),
            node("wpe-two", &[]),
        ]);
        let ids: Vec<_> = normal_dependency_packages(&metadata, "app")
            .unwrap()
            .iter()
            .map(|package| package.id.repr.clone())
            .collect();
        assert_eq!(ids, ["left", "wpe-one"]);
    }

    #[test]
    fn wpe_runtime_metadata_rejects_an_out_of_range_abi() {
        let declared: Result<super::WpeRuntimeMetadata, _> =
            serde_json::from_value(serde_json::json!({
                "version": "2.52.5",
                "identity": "d6117ebfbc001792",
                "bridge-abi": 4_294_967_300_u64,
                "native-source": "native"
            }));
        assert!(
            declared.is_err(),
            "an ABI outside u32 must fail decoding, never truncate"
        );
        let valid: super::WpeRuntimeMetadata = serde_json::from_value(serde_json::json!({
            "version": "2.52.5",
            "identity": "d6117ebfbc001792",
            "bridge-abi": 5,
            "native-source": "native"
        }))
        .expect("a valid producer contract must decode");
        assert_eq!(valid.bridge_abi, 5);
        assert_eq!(valid.native_source, std::path::Path::new("native"));
    }

    #[test]
    fn wpe_runtime_metadata_rejects_a_missing_identity() {
        let declared: Result<super::WpeRuntimeMetadata, _> =
            serde_json::from_value(serde_json::json!({
                "version": "2.52.5",
                "bridge-abi": 5,
                "native-source": "native"
            }));
        let error = declared
            .expect_err("a package predating the published-runtime contract is an error")
            .to_string();
        assert!(
            error.contains("identity"),
            "the error must name the missing key: {error}"
        );
    }
}

#[cfg(test)]
mod workspace_channel_tests {
    use std::path::{Path, PathBuf};

    use sha2::{Digest as _, Sha256};

    use crate::framework::ResolvedFramework;
    use crate::toolchain::Host;
    use crate::toolchain::testing::TestMachine;

    use super::{Project, resolve_channel_workspace};

    fn canonicalize(path: &Path) -> PathBuf {
        dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }

    fn metadata_package_json(name: &str, dir: &Path, id: &str) -> serde_json::Value {
        let dir = canonicalize(dir);
        serde_json::json!({
            "name": name,
            "version": "0.1.0",
            "id": id,
            "license": null,
            "license_file": null,
            "description": null,
            "source": null,
            "dependencies": [],
            "manifest_path": dir.join("Cargo.toml").to_string_lossy(),
            "categories": [],
            "keywords": [],
            "readme": null,
            "repository": null,
            "homepage": null,
            "documentation": null,
            "edition": "2024",
            "links": null,
            "default_run": null,
            "rust_version": null,
            "metadata": null,
            "features": {},
            "targets": [{
                "kind": ["lib"],
                "crate_types": ["lib"],
                "name": name,
                "src_path": dir.join("src/lib.rs").to_string_lossy(),
                "edition": "2024",
                "doc": true,
                "doctest": true,
                "test": true
            }],
            "publish": null,
            "authors": []
        })
    }

    fn metadata_dev_framework_package(
        workspace_root: &Path,
        repository: &str,
        revision: &str,
    ) -> serde_json::Value {
        let source = format!("git+{repository}?branch=main#{revision}");
        let id = format!("git+{repository}?branch=main#waterui@0.2.0");
        serde_json::json!({
            "name": "waterui",
            "version": "0.2.0",
            "id": id,
            "license": null,
            "license_file": null,
            "description": null,
            "source": source,
            "dependencies": [],
            "manifest_path": workspace_root.join("target/fake/waterui/Cargo.toml").to_string_lossy(),
            "categories": [],
            "keywords": [],
            "readme": null,
            "repository": null,
            "homepage": null,
            "documentation": null,
            "edition": "2024",
            "links": null,
            "default_run": null,
            "rust_version": null,
            "metadata": {
                "waterui": {
                    "backend-contract": crate::framework::BACKEND_CONTRACT
                }
            },
            "features": {},
            "targets": [{
                "kind": ["lib"],
                "crate_types": ["lib"],
                "name": "waterui",
                "src_path": workspace_root.join("target/fake/waterui/src/lib.rs").to_string_lossy(),
                "edition": "2024",
                "doc": true,
                "doctest": true,
                "test": true
            }],
            "publish": null,
            "authors": []
        })
    }

    fn workspace_metadata_json(
        workspace_root: &Path,
        members: &[(&str, &Path)],
        include_dev_framework_package: Option<(&str, &str)>,
    ) -> String {
        let workspace_root = canonicalize(workspace_root);
        let mut packages = Vec::new();
        let mut workspace_members = Vec::new();
        let mut resolve_nodes = Vec::new();

        for (name, dir) in members {
            let dir = canonicalize(dir);
            let id = format!(
                "path+file:///{}#{name}@0.1.0",
                dir.display().to_string().replace('\\', "/")
            );
            workspace_members.push(serde_json::Value::String(id.clone()));
            packages.push(metadata_package_json(name, &dir, &id));
            resolve_nodes.push(serde_json::json!({
                "id": id,
                "dependencies": [],
                "deps": [],
                "features": []
            }));
        }

        if let Some((repository, revision)) = include_dev_framework_package {
            let id = format!("git+{repository}?branch=main#waterui@0.2.0");
            packages.push(metadata_dev_framework_package(
                &workspace_root,
                repository,
                revision,
            ));
            resolve_nodes.push(serde_json::json!({
                "id": id,
                "dependencies": [],
                "deps": [],
                "features": []
            }));
        }

        serde_json::json!({
            "packages": packages,
            "workspace_members": workspace_members,
            "workspace_default_members": workspace_members,
            "resolve": {
                "nodes": resolve_nodes,
                "root": null
            },
            "target_directory": workspace_root.join("target").to_string_lossy(),
            "version": 1,
            "workspace_root": workspace_root.to_string_lossy(),
            "metadata": null
        })
        .to_string()
    }

    fn dev_framework_with_lock_and_patch() -> (ResolvedFramework, Vec<u8>) {
        let lock_bytes =
            b"version = 4\n\n[[package]]\nname = \"waterui\"\nversion = \"0.2.0\"\n".to_vec();
        let sha256 = hex::encode(Sha256::digest(&lock_bytes));
        let mut value = toml::Value::try_from(crate::framework::test_fixtures::dev_framework())
            .expect("serialize dev fixture");
        let table = value.as_table_mut().expect("dev fixture table");
        table.insert("lock_sha256".into(), toml::Value::String(sha256));
        let mut patches = toml::map::Map::new();
        let mut crates_io = toml::map::Map::new();
        let mut patch_entry = toml::map::Map::new();
        patch_entry.insert(
            "git".into(),
            toml::Value::String("https://github.com/water-rs/waterui".into()),
        );
        patch_entry.insert("rev".into(), toml::Value::String("a".repeat(40)));
        crates_io.insert("waterui-core".into(), toml::Value::Table(patch_entry));
        patches.insert("crates-io".into(), toml::Value::Table(crates_io));
        table.insert("patches".into(), toml::Value::Table(patches));
        let framework: ResolvedFramework = value.try_into().expect("deserialize dev fixture");
        (framework, lock_bytes)
    }

    struct WorkspaceFixture {
        ws: PathBuf,
        shared: PathBuf,
        host: PathBuf,
        client: PathBuf,
    }

    fn create_workspace_fixture(
        root: &Path,
        host_cargo: &str,
        client_cargo: &str,
    ) -> WorkspaceFixture {
        let ws = root.join("workspace");
        let shared = ws.join("shared");
        let host = ws.join("host");
        let client = ws.join("client");
        for dir in [&shared, &host, &client] {
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(dir.join("src/lib.rs"), "").unwrap();
        }
        std::fs::write(
            ws.join("Cargo.toml"),
            r#"[workspace]
members = ["shared", "host", "client"]
resolver = "3"

[workspace.dependencies]
waterui = "0.2.0"
serde = { version = "1", features = ["derive"] }

[patch.crates-io]
user-custom = { path = "../custom" }
"#,
        )
        .unwrap();
        std::fs::write(
            shared.join("Cargo.toml"),
            r#"[package]
name = "shared"
version = "0.1.0"
edition = "2024"

[dependencies]
waterui = { workspace = true }
"#,
        )
        .unwrap();
        std::fs::write(host.join("Cargo.toml"), host_cargo).unwrap();
        std::fs::write(client.join("Cargo.toml"), client_cargo).unwrap();
        std::fs::write(
            host.join("Water.toml"),
            r#"[package]
name = "Host"
bundle_identifier = "dev.waterui.host"

[apple.deployment-targets]
macos = "26.5"
"#,
        )
        .unwrap();
        std::fs::write(
            client.join("Water.toml"),
            r#"[package]
name = "Client"
bundle_identifier = "dev.waterui.client"

[apple.deployment-targets]
ios = "27.0"
"#,
        )
        .unwrap();

        WorkspaceFixture {
            ws,
            shared,
            host,
            client,
        }
    }

    fn stage_fake_toolchain(machine: &TestMachine, metadata_json: &str) -> Host {
        machine.install("cargo");
        machine.install("rustc");
        machine.respond(
            "RUSTC_VERBOSE",
            "rustc 1.99.0 (waterui-test)\n\
             binary: rustc\n\
             host: x86_64-unknown-linux-gnu\n\
             release: 1.99.0\n\
             LLVM version: 20.1.0\n",
        );
        machine.respond("CARGO_METADATA", metadata_json);
        machine.host(std::iter::empty::<(&str, &str)>())
    }

    fn assert_dev_workspace_state(
        fixture: &WorkspaceFixture,
        shared_cargo_before: &str,
        host_cargo: &str,
        client_cargo: &str,
        lock_bytes: &[u8],
    ) {
        // Workspace root Cargo.toml carries updated [workspace.dependencies] and [patch.crates-io].
        let root_cargo: toml::Value =
            toml::from_str(&std::fs::read_to_string(fixture.ws.join("Cargo.toml")).unwrap())
                .unwrap();
        assert_eq!(
            root_cargo["workspace"]["dependencies"]["waterui"]["git"].as_str(),
            Some("https://github.com/water-rs/waterui")
        );
        assert_eq!(
            root_cargo["workspace"]["dependencies"]["waterui"]["branch"].as_str(),
            Some("main")
        );
        assert_eq!(
            root_cargo["workspace"]["dependencies"]["serde"]["version"].as_str(),
            Some("1")
        );
        assert_eq!(
            root_cargo["patch"]["crates-io"]["waterui-core"]["git"].as_str(),
            Some("https://github.com/water-rs/waterui")
        );
        assert_eq!(
            root_cargo["patch"]["crates-io"]["user-custom"]["path"].as_str(),
            Some("../custom")
        );

        // Member Cargo.toml files keep `{ workspace = true }` untouched and receive no [patch].
        assert_eq!(
            std::fs::read_to_string(fixture.shared.join("Cargo.toml")).unwrap(),
            shared_cargo_before
        );
        assert_eq!(
            std::fs::read_to_string(fixture.host.join("Cargo.toml")).unwrap(),
            host_cargo
        );
        assert_eq!(
            std::fs::read_to_string(fixture.client.join("Cargo.toml")).unwrap(),
            client_cargo
        );

        // Only workspace root receives Cargo.lock; no stray member Cargo.lock is written.
        assert!(fixture.ws.join("Cargo.lock").is_file());
        assert!(!fixture.host.join("Cargo.lock").exists());
        assert!(!fixture.client.join("Cargo.lock").exists());
        assert!(!fixture.shared.join("Cargo.lock").exists());

        // Both WaterUI members receive identical [framework] and certified Water.lock; shared does not.
        assert_eq!(
            std::fs::read(fixture.host.join("Water.lock")).unwrap(),
            lock_bytes
        );
        assert_eq!(
            std::fs::read(fixture.client.join("Water.lock")).unwrap(),
            lock_bytes
        );
        assert!(!fixture.shared.join("Water.toml").exists());
        assert!(!fixture.shared.join("Water.lock").exists());

        let host_water: toml::Value =
            toml::from_str(&std::fs::read_to_string(fixture.host.join("Water.toml")).unwrap())
                .unwrap();
        let client_water: toml::Value =
            toml::from_str(&std::fs::read_to_string(fixture.client.join("Water.toml")).unwrap())
                .unwrap();
        assert_eq!(host_water["framework"], client_water["framework"]);
        assert_eq!(host_water["framework"]["channel"].as_str(), Some("dev"));

        // Each WaterUI member keeps its own effective Apple deployment targets in .cargo/config.toml.
        let host_cfg: toml::Value = toml::from_str(
            &std::fs::read_to_string(fixture.host.join(".cargo/config.toml")).unwrap(),
        )
        .unwrap();
        let client_cfg: toml::Value = toml::from_str(
            &std::fs::read_to_string(fixture.client.join(".cargo/config.toml")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            host_cfg["env"]["MACOSX_DEPLOYMENT_TARGET"].as_str(),
            Some("26.5")
        );
        assert_eq!(
            client_cfg["env"]["IPHONEOS_DEPLOYMENT_TARGET"].as_str(),
            Some("27.0")
        );
    }

    #[test]
    fn select_channel_from_workspace_member_updates_root_manifest_lock_and_all_waterui_members() {
        let machine = TestMachine::new();
        let host_cargo = r#"[package]
name = "host"
version = "0.1.0"
edition = "2024"

[dependencies]
waterui = { workspace = true }
"#;
        let client_cargo = r#"[package]
name = "client"
version = "0.1.0"
edition = "2024"

[dependencies]
waterui = { workspace = true, features = ["graphics"] }
"#;
        let fixture = create_workspace_fixture(machine.root(), host_cargo, client_cargo);
        let shared_cargo_before =
            std::fs::read_to_string(fixture.shared.join("Cargo.toml")).unwrap();
        let revision = "a".repeat(40);
        let metadata = workspace_metadata_json(
            &fixture.ws,
            &[
                ("shared", &fixture.shared),
                ("host", &fixture.host),
                ("client", &fixture.client),
            ],
            Some(("https://github.com/water-rs/waterui", &revision)),
        );
        let host = stage_fake_toolchain(&machine, &metadata);
        let (dev_framework, lock_bytes) = dev_framework_with_lock_and_patch();

        smol::block_on(async {
            let project = Project::apply_resolved_channel(
                &host,
                &fixture.host,
                dev_framework,
                Some(lock_bytes.clone()),
            )
            .await
            .expect("channel selection from workspace member must succeed");

            assert_eq!(project.root(), canonicalize(&fixture.host));

            assert_dev_workspace_state(
                &fixture,
                &shared_cargo_before,
                host_cargo,
                client_cargo,
                &lock_bytes,
            );

            // Switching back to stable clears old dev patches from root while preserving user patches.
            Project::apply_resolved_channel(
                &host,
                &fixture.host,
                crate::framework::test_fixtures::stable_framework(),
                None,
            )
            .await
            .expect("switching workspace back to stable must succeed");
            let root_cargo_after: toml::Value =
                toml::from_str(&std::fs::read_to_string(fixture.ws.join("Cargo.toml")).unwrap())
                    .unwrap();
            assert!(
                root_cargo_after["workspace"]["dependencies"]["waterui"]["version"]
                    .as_str()
                    .is_some()
            );
            assert!(
                root_cargo_after["workspace"]["dependencies"]["waterui"]
                    .get("git")
                    .is_none()
            );
            assert!(
                root_cargo_after["patch"]["crates-io"]
                    .get("waterui-core")
                    .is_none()
            );
            assert_eq!(
                root_cargo_after["patch"]["crates-io"]["user-custom"]["path"].as_str(),
                Some("../custom")
            );
        });
    }

    #[test]
    fn select_channel_from_workspace_root_discovers_and_syncs_all_waterui_members() {
        let machine = TestMachine::new();
        let host_cargo = r#"[package]
name = "host"
version = "0.1.0"
edition = "2024"

[dependencies]
waterui = "0.2.0"

[patch.crates-io]
waterui-core = { git = "https://github.com/water-rs/waterui", branch = "main" }
"#;
        let client_cargo = r#"[package]
name = "client"
version = "0.1.0"
edition = "2024"

[dependencies]
waterui = { workspace = true }
"#;
        let fixture = create_workspace_fixture(machine.root(), host_cargo, client_cargo);
        let revision = "a".repeat(40);
        let metadata = workspace_metadata_json(
            &fixture.ws,
            &[
                ("shared", &fixture.shared),
                ("host", &fixture.host),
                ("client", &fixture.client),
            ],
            Some(("https://github.com/water-rs/waterui", &revision)),
        );
        let host = stage_fake_toolchain(&machine, &metadata);
        let (dev_framework, lock_bytes) = dev_framework_with_lock_and_patch();

        // Pre-populate host/Water.toml with a previous dev framework so its stale member patch is stripped.
        let mut host_water: toml_edit::DocumentMut =
            std::fs::read_to_string(fixture.host.join("Water.toml"))
                .unwrap()
                .parse()
                .unwrap();
        host_water["framework"] = toml_edit::Item::Table(
            toml_edit::ser::to_document(&dev_framework)
                .unwrap()
                .into_table(),
        );
        std::fs::write(fixture.host.join("Water.toml"), host_water.to_string()).unwrap();

        smol::block_on(async {
            let project = Project::apply_resolved_channel(
                &host,
                &fixture.ws,
                dev_framework,
                Some(lock_bytes.clone()),
            )
            .await
            .expect("channel selection at workspace root must succeed");

            // Sorted WaterUI members are [client, host], so primary_member is client.
            assert_eq!(project.root(), canonicalize(&fixture.client));
            assert!(!fixture.ws.join("Water.toml").exists());
            assert!(fixture.ws.join("Cargo.lock").is_file());
            assert!(!fixture.client.join("Cargo.lock").exists());
            assert!(!fixture.host.join("Cargo.lock").exists());

            // client keeps `{ workspace = true }`; host's direct dependency is updated and stale patch removed.
            assert_eq!(
                std::fs::read_to_string(fixture.client.join("Cargo.toml")).unwrap(),
                client_cargo
            );
            let host_cargo_after: toml::Value =
                toml::from_str(&std::fs::read_to_string(fixture.host.join("Cargo.toml")).unwrap())
                    .unwrap();
            assert_eq!(
                host_cargo_after["dependencies"]["waterui"]["git"].as_str(),
                Some("https://github.com/water-rs/waterui")
            );
            assert!(host_cargo_after.get("patch").is_none());

            // Inspecting channel from workspace root succeeds when members agree, and fails on drift.
            let inspected = Project::inspect_channel_manifest(&host, &fixture.ws)
                .await
                .expect("workspace root inspection must succeed when members agree");
            assert_eq!(
                inspected.framework().and_then(ResolvedFramework::channel),
                Some(crate::framework::FrameworkChannel::Dev)
            );

            // Drift client to stable and verify inspection rejects disagreement.
            let mut drifted: toml_edit::DocumentMut =
                std::fs::read_to_string(fixture.client.join("Water.toml"))
                    .unwrap()
                    .parse()
                    .unwrap();
            drifted["framework"] = toml_edit::Item::Table(
                toml_edit::ser::to_document(&crate::framework::test_fixtures::stable_framework())
                    .unwrap()
                    .into_table(),
            );
            std::fs::write(fixture.client.join("Water.toml"), drifted.to_string()).unwrap();
            let error = Project::inspect_channel_manifest(&host, &fixture.ws)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("client") && error.contains("host"),
                "{error}"
            );
        });
    }

    #[test]
    fn failed_workspace_channel_selection_restores_root_and_member_files() {
        let machine = TestMachine::new();
        let member_cargo = r#"[package]
name = "host"
version = "0.1.0"
edition = "2024"

[dependencies]
waterui = { workspace = true }
"#;
        let client_cargo = r#"[package]
name = "client"
version = "0.1.0"
edition = "2024"

[dependencies]
waterui = { workspace = true }
"#;
        let fixture = create_workspace_fixture(machine.root(), member_cargo, client_cargo);
        let original_root_cargo = std::fs::read(fixture.ws.join("Cargo.toml")).unwrap();
        let original_root_lock = b"original workspace lock".to_vec();
        std::fs::write(fixture.ws.join("Cargo.lock"), &original_root_lock).unwrap();
        let original_host_water = std::fs::read(fixture.host.join("Water.toml")).unwrap();
        let original_client_water = std::fs::read(fixture.client.join("Water.toml")).unwrap();

        // Metadata omits the expected dev framework revision so validate_dependencies fails.
        let metadata = workspace_metadata_json(
            &fixture.ws,
            &[
                ("shared", &fixture.shared),
                ("host", &fixture.host),
                ("client", &fixture.client),
            ],
            None,
        );
        let host = stage_fake_toolchain(&machine, &metadata);
        let (dev_framework, lock_bytes) = dev_framework_with_lock_and_patch();

        smol::block_on(async {
            let error = Project::apply_resolved_channel(
                &host,
                &fixture.host,
                dev_framework,
                Some(lock_bytes),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                error.contains("does not resolve its selected framework revision"),
                "{error}"
            );

            assert_eq!(
                std::fs::read(fixture.ws.join("Cargo.toml")).unwrap(),
                original_root_cargo
            );
            assert_eq!(
                std::fs::read(fixture.ws.join("Cargo.lock")).unwrap(),
                original_root_lock
            );
            assert_eq!(
                std::fs::read(fixture.host.join("Water.toml")).unwrap(),
                original_host_water
            );
            assert_eq!(
                std::fs::read(fixture.client.join("Water.toml")).unwrap(),
                original_client_water
            );
            assert!(!fixture.host.join("Water.lock").exists());
            assert!(!fixture.client.join("Water.lock").exists());
            assert!(!fixture.host.join(".cargo/config.toml").exists());
            assert!(!fixture.client.join(".cargo/config.toml").exists());
        });
    }

    #[test]
    fn select_channel_rejects_non_waterui_member_and_workspace_without_waterui_members() {
        let machine = TestMachine::new();
        let cargo_template = |name: &str| {
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nwaterui = {{ workspace = true }}\n"
            )
        };
        let fixture = create_workspace_fixture(
            machine.root(),
            &cargo_template("host"),
            &cargo_template("client"),
        );
        let metadata = workspace_metadata_json(
            &fixture.ws,
            &[
                ("shared", &fixture.shared),
                ("host", &fixture.host),
                ("client", &fixture.client),
            ],
            None,
        );
        let host = stage_fake_toolchain(&machine, &metadata);

        smol::block_on(async {
            let member_error = Project::apply_resolved_channel(
                &host,
                &fixture.shared,
                crate::framework::test_fixtures::stable_framework(),
                None,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                member_error.contains("does not contain Water.toml"),
                "{member_error}"
            );

            std::fs::remove_file(fixture.host.join("Water.toml")).unwrap();
            std::fs::remove_file(fixture.client.join("Water.toml")).unwrap();
            let root_error = Project::apply_resolved_channel(
                &host,
                &fixture.ws,
                crate::framework::test_fixtures::stable_framework(),
                None,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                root_error.contains("no Water.toml found in Cargo workspace"),
                "{root_error}"
            );
        });
    }

    #[test]
    fn real_cargo_metadata_resolves_workspace_layout_offline() {
        let temp = tempfile::tempdir().unwrap();
        let ws = temp.path().join("ws");
        let shared = ws.join("shared");
        let host_app = ws.join("host");
        let client_app = ws.join("client");
        for dir in [&shared, &host_app, &client_app] {
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(dir.join("src/lib.rs"), "").unwrap();
        }
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"shared\", \"host\", \"client\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        for (name, dir) in [
            ("shared", &shared),
            ("host", &host_app),
            ("client", &client_app),
        ] {
            std::fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            )
            .unwrap();
        }
        std::fs::write(
            host_app.join("Water.toml"),
            "[package]\nname = \"Host\"\nbundle_identifier = \"dev.waterui.host\"\n",
        )
        .unwrap();
        std::fs::write(
            client_app.join("Water.toml"),
            "[package]\nname = \"Client\"\nbundle_identifier = \"dev.waterui.client\"\n",
        )
        .unwrap();

        let host = Host::current();
        smol::block_on(async {
            let from_member = resolve_channel_workspace(&host, &host_app)
                .await
                .expect("member workspace resolution");
            assert!(from_member.is_workspace);
            assert_eq!(from_member.workspace_root, canonicalize(&ws));
            assert_eq!(from_member.primary_member, canonicalize(&host_app));
            assert_eq!(
                from_member.waterui_members,
                vec![canonicalize(&client_app), canonicalize(&host_app)]
            );
            assert_eq!(
                from_member.all_members,
                vec![
                    canonicalize(&client_app),
                    canonicalize(&host_app),
                    canonicalize(&shared),
                ]
            );

            let from_root = resolve_channel_workspace(&host, &ws)
                .await
                .expect("root workspace resolution");
            assert!(from_root.is_workspace);
            assert_eq!(from_root.workspace_root, canonicalize(&ws));
            assert_eq!(from_root.primary_member, canonicalize(&client_app));
            assert_eq!(
                from_root.waterui_members,
                vec![canonicalize(&client_app), canonicalize(&host_app)]
            );
        });
    }

    #[test]
    fn signing_apple_parses_valid_team_and_marks_non_empty() {
        use super::{AppleSigningConfig, Manifest};

        let manifest = Manifest::parse(
            r#"
[package]
name = "Demo"
bundle_identifier = "dev.waterui.demo"

[signing.apple]
team_id = "4AZ53N9R83"
"#,
        )
        .expect("manifest with [signing.apple] parses");
        assert!(!manifest.signing().is_empty());
        assert_eq!(manifest.signing().apple_team_id(), Some("4AZ53N9R83"));
        assert_eq!(
            manifest.signing().apple().map(AppleSigningConfig::team_id),
            Some("4AZ53N9R83")
        );
        assert!(manifest.signing().macos().is_none());
    }

    #[test]
    fn signing_macos_inherits_apple_team_and_allows_override() {
        use super::{MacosSigningConfig, Manifest};

        let inherited = Manifest::parse(
            r#"
[package]
name = "Demo"
bundle_identifier = "dev.waterui.demo"

[signing.apple]
team_id = "4AZ53N9R83"

[signing.macos]
notary_profile = "waterui-notary"
"#,
        )
        .expect("manifest inheriting [signing.apple].team_id parses");
        assert_eq!(
            inherited
                .signing()
                .macos()
                .and_then(MacosSigningConfig::team_id),
            None
        );
        assert_eq!(
            inherited.signing().macos_distribution_team_id(),
            Some("4AZ53N9R83")
        );

        let overridden = Manifest::parse(
            r#"
[package]
name = "Demo"
bundle_identifier = "dev.waterui.demo"

[signing.apple]
team_id = "4AZ53N9R83"

[signing.macos]
team_id = "DISTTEAM99"
notary_profile = "waterui-notary"
"#,
        )
        .expect("manifest overriding [signing.macos].team_id parses");
        assert_eq!(
            overridden.signing().macos_distribution_team_id(),
            Some("DISTTEAM99")
        );
        assert_eq!(overridden.signing().apple_team_id(), Some("4AZ53N9R83"));

        let missing_team = Manifest::parse(
            r#"
[package]
name = "Demo"
bundle_identifier = "dev.waterui.demo"

[signing.macos]
notary_profile = "waterui-notary"
"#,
        )
        .expect("[signing.macos] without team_id parses; resolved lazily");
        assert_eq!(missing_team.signing().macos_distribution_team_id(), None);
    }

    #[test]
    fn signing_apple_and_macos_reject_invalid_team_and_unknown_fields() {
        use super::Manifest;

        for invalid in ["", "4az53n9r83", "TEAM ID123", "TEAM-12345", "TEAM\n1234"] {
            let toml = format!(
                "[package]\nname = \"Demo\"\nbundle_identifier = \"dev.waterui.demo\"\n\n[signing.apple]\nteam_id = {invalid:?}\n"
            );
            assert!(
                Manifest::parse(&toml).is_err(),
                "invalid [signing.apple].team_id `{invalid:?}` must fail"
            );
            let macos_toml = format!(
                "[package]\nname = \"Demo\"\nbundle_identifier = \"dev.waterui.demo\"\n\n[signing.macos]\nteam_id = {invalid:?}\nnotary_profile = \"p\"\n"
            );
            assert!(
                Manifest::parse(&macos_toml).is_err(),
                "invalid [signing.macos].team_id `{invalid:?}` must fail"
            );
        }

        let unknown_apple = r#"
[package]
name = "Demo"
bundle_identifier = "dev.waterui.demo"

[signing.apple]
team_id = "4AZ53N9R83"
extra = "nope"
"#;
        assert!(Manifest::parse(unknown_apple).is_err());

        let unknown_macos = r#"
[package]
name = "Demo"
bundle_identifier = "dev.waterui.demo"

[signing.macos]
notary_profile = "p"
extra = "nope"
"#;
        assert!(Manifest::parse(unknown_macos).is_err());

        let unknown_signing = r#"
[package]
name = "Demo"
bundle_identifier = "dev.waterui.demo"

[signing.ios]
team_id = "4AZ53N9R83"
"#;
        assert!(Manifest::parse(unknown_signing).is_err());
    }
}
