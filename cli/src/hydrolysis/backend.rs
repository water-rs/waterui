//! Hydrolysis backend configuration and initialization.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    android::platform::AndroidAbi,
    backend::{Backend, reinit_backend},
    build::BuildOptions,
    device::Artifact,
    framework::ResolvedFramework,
    hydrolysis::platform::{
        build_hydrolysis, clean_hydrolysis, is_hydrolysis_platform, package_hydrolysis,
    },
    platform::{PackageOptions, TargetBackend, TargetPlatform},
    project::{ManagedBackends, Project},
    templates::{self, TemplateContext},
};

/// Every triple the generated launcher crate's manifest serves — the
/// desktop triples of its native table, iOS device and simulator, the
/// Android ABIs, and `wasm32`.
fn hydrolysis_targets() -> Vec<target_lexicon::Triple> {
    crate::platform::native_target_triples()
        .into_iter()
        .chain(crate::platform::ios_target_triples())
        .chain(crate::android::platform::android_target_triples())
        .chain(crate::platform::wasm_target_triples())
        .collect()
}

/// Configuration for the hydrolysis backend in a `WaterUI` project.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct HydrolysisBackend {
    #[serde(
        default = "default_hydrolysis_project_path",
        skip_serializing_if = "is_default_hydrolysis_project_path"
    )]
    project_path: PathBuf,
}

impl HydrolysisBackend {
    /// Create a new hydrolysis backend configuration with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            project_path: default_hydrolysis_project_path(),
        }
    }

    /// Set a custom project path (defaults to "hydrolysis").
    #[must_use]
    pub fn with_project_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.project_path = path.into();
        self
    }

    /// Get the path to the hydrolysis project within the `WaterUI` project.
    #[must_use]
    pub const fn project_path(&self) -> &PathBuf {
        &self.project_path
    }

    /// Check whether generated hydrolysis backend files should be regenerated.
    ///
    /// The backend crate is generated and managed by the CLI.
    ///
    /// # Errors
    ///
    /// Returns an error when backend `Cargo.toml` exists but cannot be parsed.
    pub async fn requires_regeneration(project: &Project) -> eyre::Result<bool> {
        let backend_dir = project.backend_path::<Self>();
        let ctx = Self::template_context(project, project.resolved_framework().await?).await?;
        let package_name = project.hydrolysis_backend_crate_name();
        let tables = templates::hydrolysis::resolved_painter_tables(
            project.facts(),
            &backend_dir,
            &ctx,
            &package_name,
        )
        .await?;
        let outputs = templates::hydrolysis::rendered_outputs(&ctx, &package_name, &tables)?;
        for (relative, expected) in outputs {
            let path = backend_dir.join(&relative);
            // Preview binding files are rewritten with target-specific
            // content on every preview invocation; only their presence is
            // managed here.
            let per_run_binding = relative == Path::new("src/preview_symbol.rs")
                || relative == Path::new("src/preview_test.rs");
            match std::fs::read(&path) {
                Ok(existing) if per_run_binding || existing == expected => {}
                Ok(_) | Err(_) => return Ok(true),
            }
        }
        Ok(false)
    }

    /// The template context the CLI manages this backend with; regeneration
    /// compares the backend on disk against exactly this rendering, and the
    /// Android app scaffold layers its parameters on top of it.
    pub(crate) async fn template_context(
        project: &Project,
        framework: &ResolvedFramework,
    ) -> eyre::Result<TemplateContext> {
        let manifest = project.manifest();
        let app_name = manifest
            .package()
            .name()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>();
        let remedy = "the dependency graph answers differently per target, so that section \
                      needs a per-target split inside its own OS — a narrower `cfg` \
                      separates the disagreeing targets";
        let section = |table: &'static str| crate::project::GraphSection {
            manifest: "the generated Hydrolysis launcher manifest",
            table,
            remedy,
        };
        // The native table's serving set spans three OSes whose graphs
        // legitimately differ — `waterui-browser-wpe` enters on Linux —
        // so each OS's answers resolve from its own serving set while the
        // engine-independent profile set resolves once for them all. The
        // `cfg(target_os = "android")` table is a fourth section of the
        // same manifest; its serving set is ABI triples rather than a
        // `NativeOs`, so it resolves beside the OS sections instead of
        // through `native_browser_answers`.
        let targets = hydrolysis_targets();
        let android_targets = crate::android::platform::android_target_triples();
        let web_section = crate::project::GraphSection {
            manifest: "the generated Hydrolysis launcher manifest",
            table: "cfg(target_arch = \"wasm32\")",
            remedy: "the wasm32 table serves every wasm32 target alike; a graph that \
                     enables video or the WebView on one of them must enable it on all",
        };
        let ((project_packages, macos, linux, windows, web), (android, ios)) =
            futures_util::future::try_join(
                futures_util::future::try_join5(
                    project.project_packages(framework, &targets),
                    project.native_browser_answers(
                        crate::platform::NativeOs::MacOs,
                        section(crate::platform::NativeOs::MacOs.cfg()),
                    ),
                    project.native_browser_answers(
                        crate::platform::NativeOs::Linux,
                        section(crate::platform::NativeOs::Linux.cfg()),
                    ),
                    project.native_browser_answers(
                        crate::platform::NativeOs::Windows,
                        section(crate::platform::NativeOs::Windows.cfg()),
                    ),
                    project.web_answers(web_section),
                ),
                futures_util::future::try_join(
                    project.browser_answers_for(
                        &android_targets,
                        section("cfg(target_os = \"android\")"),
                    ),
                    project.ios_answers(section("cfg(target_os = \"ios\")")),
                ),
            )
            .await?;
        Ok(TemplateContext::for_project_manifest(
            project.host(),
            manifest,
            project.crate_name().clone(),
            app_name,
            framework,
            project.local_sources(),
        )
        .with_backend_project_path(project.backend_path::<Self>())
        .with_project_root_path(project.root().to_path_buf())
        .with_project_packages(project_packages)
        .with_browser(crate::templates::BrowserTemplateContext::desktop(
            macos, linux, windows, android,
        ))
        .with_web(web)
        .with_ios(ios))
    }
}

impl Default for HydrolysisBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Backend for HydrolysisBackend {
    const DEFAULT_PATH: &'static str = "hydrolysis";

    // The build cache lives in the shared `~/.water/build_cache/target`,
    // not inside the backend; the lockfile is dependency state, not
    // generated content, and survives regeneration so resolved versions
    // stay stable across template updates. The `.seed` copy records which
    // application lockfile last seeded it, so it is preserved on the same
    // grounds.
    const CACHE_PATHS: &'static [&'static str] = &[
        "Cargo.lock",
        templates::LOCKFILE_SEED,
        // The generated Gradle app and the pinned host checkout survive
        // regeneration: the checkout is an expensive fetch and the app only
        // changes when the painter or project does, which re-scaffolds
        // directly rather than through `reinit_backend`.
        "android",
        "android-embedded",
        "android-host",
    ];

    fn path(&self) -> &Path {
        &self.project_path
    }

    async fn init(project: &Project) -> Result<Self, crate::backend::FailToInitBackend> {
        let project_path = default_hydrolysis_project_path();
        let framework = project
            .resolved_framework()
            .await
            .map_err(crate::backend::FailToInitBackend::Config)?;
        let ts_decls_dir = project.ts_declarations_dir();
        let (ctx, ts_meta) = futures_util::try_join!(
            Self::template_context(project, framework),
            crate::ts::prepare_project_ts_artifacts(project, &[], None, Some(&ts_decls_dir))
        )
        .map_err(crate::backend::FailToInitBackend::Config)?;
        let ctx = ctx.with_ts_enabled(ts_meta.uses_ts());

        let backend_dir = project.backend_path::<Self>();
        templates::hydrolysis::scaffold(
            project.facts(),
            &backend_dir,
            &ctx,
            &project.hydrolysis_backend_crate_name(),
        )
        .await
        .map_err(crate::backend::FailToInitBackend::Io)?;

        crate::ts::sync_leaf_ts_requirement_with_ota(
            &backend_dir,
            &ts_meta,
            project.manifest().ota(),
        )
        .await
        .map_err(crate::backend::FailToInitBackend::Config)?;

        Ok(Self { project_path })
    }

    fn supports(&self, platform: TargetPlatform) -> bool {
        // Android goes through `hydrolysis::android` — the launcher crate,
        // the managed host checkout and the generated Gradle app — rather
        // than the desktop `build_hydrolysis` path.
        is_hydrolysis_platform(platform) || platform == TargetPlatform::Android
    }

    async fn build(
        &self,
        project: &Project,
        platform: TargetPlatform,
        options: BuildOptions,
    ) -> eyre::Result<crate::build::BuiltTarget> {
        if platform == TargetPlatform::Android {
            let kotlin = crate::android::platform::require_kotlin(project.host()).await?;
            return crate::hydrolysis::android::build(
                project,
                AndroidAbi::Arm64V8a,
                crate::hydrolysis::android::resolve_painter(project, None),
                options,
                &kotlin,
            )
            .await;
        }
        project
            .validate_hydrolysis_capabilities(platform, &platform.triple())
            .await?;
        build_hydrolysis(project, platform, options).await
    }

    async fn package(
        &self,
        project: &Project,
        platform: TargetPlatform,
        options: PackageOptions,
        built: &crate::build::BuiltTarget,
    ) -> eyre::Result<Artifact> {
        if platform == TargetPlatform::Android {
            let prepared = crate::android::signing::PreparedSigning::resolve(project, &options)?;
            return crate::hydrolysis::android::package_with_abis(
                project,
                crate::hydrolysis::android::resolve_painter(project, None),
                &options,
                &[AndroidAbi::Arm64V8a],
                built,
                &prepared,
            )
            .await;
        }
        package_hydrolysis(project, platform, options, Some(built)).await
    }

    async fn clean(&self, project: &Project, _platform: TargetPlatform) -> eyre::Result<()> {
        clean_hydrolysis(project).await
    }
}

/// Open the project at `project_path` with its managed Hydrolysis backend
/// generated and matching the current templates.
///
/// Every flow that builds the managed launcher crate outside `water run` —
/// preview, the MCP child and the inspector support app — opens its project
/// through this.
///
/// # Errors
///
/// Returns an error when the project cannot be opened or the backend cannot
/// be regenerated.
pub async fn open_ready(
    host: &crate::toolchain::Host,
    project_path: &Path,
) -> eyre::Result<Project> {
    Box::pin(async move {
        let project = Project::open(
            host,
            project_path,
            ManagedBackends::for_backend(TargetBackend::Hydrolysis),
        )
        .await?;
        if HydrolysisBackend::requires_regeneration(&project).await? {
            reinit_backend::<HydrolysisBackend>(&project).await?;
        }
        Ok(project)
    })
    .await
}

/// Open a project or library crate for Hydrolysis preview rendering, creating
/// or refreshing the managed Hydrolysis backend when required.
///
/// Unlike [`open_ready`], this accepts library crates without a `Water.toml`
/// (such as `waterui-catalog`, component libraries, or Hydrolysis style
/// packages).
///
/// # Errors
/// Returns an error if the project cannot be opened or the Hydrolysis backend
/// cannot be generated.
pub async fn open_ready_for_preview(
    host: &crate::toolchain::Host,
    project_path: &Path,
) -> eyre::Result<Project> {
    Box::pin(async move {
        let project = Project::open_for_preview_build_with_backends(
            host,
            project_path,
            ManagedBackends::for_backend(TargetBackend::Hydrolysis),
        )
        .await?;
        if HydrolysisBackend::requires_regeneration(&project).await? {
            reinit_backend::<HydrolysisBackend>(&project).await?;
        }
        Ok(project)
    })
    .await
}

fn default_hydrolysis_project_path() -> PathBuf {
    PathBuf::from("hydrolysis")
}

fn is_default_hydrolysis_project_path(s: &Path) -> bool {
    s == Path::new("hydrolysis")
}
