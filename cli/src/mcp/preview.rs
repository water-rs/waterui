//! The `preview` tool: renders a `#[preview]` function or `WaterUI`
//! expression and returns the PNG straight to the model.
//!
//! This tool is served by the `water mcp` front itself — it is never
//! forwarded to the app child, so it answers even while the app's first build
//! is still compiling (the preview build and the app build serialize on
//! Cargo's lock).

use std::borrow::Cow;
use std::path::PathBuf;

use aither_core::llm::tool::{Tool, ToolContext, ToolResult};
use eyre::{Context as _, Result, bail};
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::info;

use crate::framework::PreviewBackendCoordinates;
use crate::preview::request::{
    self, CliHydrolysisPreviewTheme, CliPreviewBackend, CliPreviewColorScheme, CliPreviewPlatform,
    DEFAULT_FRAME, PreviewRequest,
};
use crate::preview::{
    ApplePreviewRequest, GenericPreviewRequest, HydrolysisPreviewRequest,
    render_preview_with_apple, render_preview_with_generic, render_preview_with_hydrolysis,
};
use crate::project::{Manifest, Project, read_project_crate_name};

/// Render a `#[preview]` function or `WaterUI` expression to a PNG image.
///
/// Returns the rendered image directly; the PNG is also written under the
/// project's managed `.water` build-cache directory.
///
/// The arguments mirror `water preview`: a function path such as
/// `views::home`, or — with `expr` — an inline expression such as
/// `text("hello")`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PreviewArgs {
    /// Preview target: a `#[preview]` function path (e.g. `views::home`) or,
    /// with `expr`, a `WaterUI` expression returning `impl View`.
    pub target: String,

    /// Treat `target` as a `WaterUI` expression returning `impl View`
    /// (default `false`). Expression targets require the `hydrolysis`
    /// backend or, on macOS and iOS, the default `apple` backend.
    #[serde(default)]
    pub expr: bool,

    /// Frame size `WIDTHxHEIGHT` (default `375x667`).
    #[serde(default)]
    pub frame: Option<String>,

    /// Rendering backend: `apple` or `hydrolysis`. Uses the project's
    /// platform declaration, then the platform default. A conflicting
    /// override or a backend without preview support is an error.
    #[serde(default)]
    pub backend: Option<CliPreviewBackend>,

    /// Theme package for the `hydrolysis` backend (`material3` or `glass`;
    /// defaults to `material3`); rejected for other backends.
    #[serde(default)]
    pub theme: Option<CliHydrolysisPreviewTheme>,

    /// Color scheme override (`light` or `dark`); defaults to host appearance.
    #[serde(default)]
    pub color_scheme: Option<CliPreviewColorScheme>,

    /// BCP 47 locale tag override (for example `en-US`, `ar`, `ja-JP`).
    #[serde(default)]
    pub locale: Option<String>,

    /// Display scale factor applied to the captured image (default `2.0`).
    #[serde(default)]
    pub scale: Option<f32>,

    /// Window safe-area inset override as `all`, `vertical,horizontal`, or
    /// `top,leading,bottom,trailing` logical points.
    #[serde(default)]
    pub safe_area: Option<String>,

    /// Target platform: `ios`, `macos`, `android`, `linux`, or `windows`.
    /// Defaults to this host's native preview platform.
    #[serde(default)]
    pub platform: Option<CliPreviewPlatform>,

    /// Android device serial or AVD name — only with `platform: "android"`.
    /// Without it the remembered last-used device wins, then an unambiguous
    /// single candidate; several candidates are an error naming every one.
    #[serde(default)]
    pub device: Option<String>,

    /// Seconds the capture waits for content its views still owe — a
    /// decoding image, a `Suspense` future — before the preview fails
    /// naming them (default `10`).
    #[serde(default)]
    pub content_timeout: Option<f64>,

    /// Capture extended-dynamic-range HDR output (16-bit Display P3 PQ PNGs
    /// and 10-bit PQ HEVC video when recording).
    #[serde(default)]
    pub hdr: bool,
}

impl PreviewArgs {
    /// Resolves the shared [`PreviewRequest`] using the built-in default
    /// preview backend coordinates.
    ///
    /// # Errors
    /// Returns an error for a malformed frame or content timeout, or an
    /// unsupported platform/backend/theme combination.
    pub fn resolve(&self, project: &Manifest, crate_name: &str) -> Result<PreviewRequest> {
        self.resolve_with_backends(
            project,
            crate_name,
            &crate::framework::default_preview_backends(),
        )
    }

    /// Resolves the shared [`PreviewRequest`] against `backends` read from
    /// `[package.metadata.waterui.preview-backends]`.
    ///
    /// # Errors
    /// Returns an error for a malformed frame or content timeout, or an
    /// unsupported platform/backend/theme combination.
    pub fn resolve_with_backends(
        &self,
        project: &Manifest,
        crate_name: &str,
        backends: &std::collections::BTreeMap<String, PreviewBackendCoordinates>,
    ) -> Result<PreviewRequest> {
        let explicit_frame = self.frame.is_some();
        let frame = self.frame.as_deref().unwrap_or(DEFAULT_FRAME);
        let (width, height) = request::parse_frame(frame)?;
        let content_deadline = request::parse_content_timeout(self.content_timeout)?;
        let scale = request::parse_scale(self.scale)?;
        let locale = request::parse_locale(self.locale.as_deref())?;
        let safe_area = request::parse_safe_area(self.safe_area.as_deref())?;
        let platform = request::resolve_preview_platform(self.platform)?;
        let backend = request::resolve_preview_backend_with(
            project,
            platform,
            self.backend.as_ref(),
            backends,
        )?;
        let hydrolysis_theme = request::resolve_hydrolysis_preview_theme(&backend, self.theme)?;
        let target = request::resolve_preview_target(crate_name, &self.target, self.expr);
        Ok(PreviewRequest::new(
            platform,
            backend,
            hydrolysis_theme,
            target,
            width,
            height,
            content_deadline,
            self.color_scheme.map(Into::into),
            scale,
        )
        .with_optional_locale(locale)
        .with_optional_safe_area(safe_area)
        .with_explicit_frame(explicit_frame)
        .with_hdr(self.hdr))
    }
}

/// Collapse `target` to a file-name-safe form: `[A-Za-z0-9_.-]` characters are
/// kept, every other run collapses to a single `_`.
fn sanitize_target_name(target: &str) -> String {
    let mut name = String::with_capacity(target.len());
    for ch in target.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-') {
            name.push(ch);
        } else if !name.ends_with('_') {
            name.push('_');
        }
    }
    name
}

/// The CLI-served `preview` tool.
#[derive(Debug)]
pub struct PreviewTool {
    host: crate::toolchain::Host,
    project_path: PathBuf,
    stow_path: Option<PathBuf>,
}

impl PreviewTool {
    /// Binds the tool to a project directory.
    #[must_use]
    pub const fn new(
        host: crate::toolchain::Host,
        project_path: PathBuf,
        stow_path: Option<PathBuf>,
    ) -> Self {
        Self {
            host,
            project_path,
            stow_path,
        }
    }

    /// Renders the requested preview, writes the PNG under the project's
    /// managed build cache, and returns it as image content.
    async fn render(&self, args: PreviewArgs) -> ToolResult {
        match Box::pin(self.run(&args)).await {
            Ok((output_path, bytes)) => {
                info!(path = %output_path.display(), "preview rendered");
                ToolResult::image(bytes, "image/png")
            }
            Err(error) => ToolResult::error(format!("{error:#}")),
        }
    }

    /// The deterministic output path for a request:
    /// `<build-cache container>/mcp/preview/<sanitized target>-<W>x<H>.png`.
    async fn output_path(&self, request: &PreviewRequest) -> Result<PathBuf> {
        let dir = crate::water_dir::build_cache_container_for(&self.host, &self.project_path)
            .await?
            .join("mcp")
            .join("preview");
        smol::fs::create_dir_all(&dir)
            .await
            .wrap_err_with(|| format!("failed to create {}", dir.display()))?;
        Ok(dir.join(format!(
            "{}-{}x{}.png",
            sanitize_target_name(request.target().display_name()),
            request.width(),
            request.height()
        )))
    }

    async fn render_backend_preview(
        &self,
        request: &PreviewRequest,
        output_path: &std::path::Path,
        kotlin_toolchain: Option<&crate::android::KotlinToolchain>,
        android: Option<crate::android::device::AndroidTarget>,
    ) -> Result<()> {
        let backend = request.backend();
        if backend.is_hydrolysis() {
            Box::pin(render_preview_with_hydrolysis(
                HydrolysisPreviewRequest {
                    host: &self.host,
                    project_path: &self.project_path,
                    source: request.target().source(),
                    theme: request
                        .hydrolysis_theme()
                        .expect("resolve guarantees a theme for hydrolysis"),
                    platform: backend.platform(),
                    width: request.width(),
                    height: request.height(),
                    explicit_frame: request.explicit_frame(),
                    content_deadline: request.content_deadline(),
                    color_scheme: request.color_scheme(),
                    locale: request.locale().map(str::to_owned),
                    scale: request.scale(),
                    safe_area: request.safe_area(),
                    hdr: request.hdr(),
                    stow_path: self.stow_path.clone(),
                    // MCP serves JSON-RPC over stdio — there is no
                    // terminal sink to render compile progress into.
                    progress: None,
                },
                output_path,
                None,
                kotlin_toolchain,
                android,
            ))
            .await?;
        } else if backend.is_apple() {
            render_preview_with_apple(
                ApplePreviewRequest {
                    host: &self.host,
                    project_path: &self.project_path,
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
                    stow_path: self.stow_path.clone(),
                    // MCP serves JSON-RPC over stdio — there is no
                    // terminal sink to render compile progress into.
                    progress: None,
                },
                output_path,
                None,
            )
            .await?;
        } else {
            Box::pin(render_preview_with_generic(
                GenericPreviewRequest {
                    host: &self.host,
                    project_path: &self.project_path,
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
                    stow_path: self.stow_path.clone(),
                    progress: None,
                },
                output_path,
                None,
            ))
            .await?;
        }
        Ok(())
    }

    async fn run(&self, args: &PreviewArgs) -> Result<(PathBuf, Vec<u8>)> {
        let project = Project::open_for_preview_build(&self.host, &self.project_path).await?;
        let backends = project.resolved_framework().await?.preview_backends()?;
        let manifest = project.manifest();
        let crate_name = read_project_crate_name(&self.project_path).await?;
        let request = args.resolve_with_backends(manifest, &crate_name, &backends)?;
        let kotlin_toolchain =
            request::check_toolchain_for_backend(&self.host, &self.project_path, request.backend())
                .await?;
        let output_path = self.output_path(&request).await?;

        let android = if request.backend().is_hydrolysis_android() {
            Some(
                crate::android::device::AndroidTarget::resolve(
                    &self.host,
                    args.device.as_deref(),
                    crate::water_dir::device_memory_key(
                        crate::platform::TargetBackend::Hydrolysis,
                        crate::platform::TargetPlatform::Android,
                    ),
                )
                .await?,
            )
        } else {
            if args.device.is_some() {
                bail!("`device` applies only with `platform: \"android\"`.");
            }
            None
        };

        Box::pin(self.render_backend_preview(
            &request,
            &output_path,
            kotlin_toolchain.as_ref(),
            android,
        ))
        .await?;

        let bytes = smol::fs::read(&output_path).await?;
        Ok((output_path, bytes))
    }
}

impl Tool for PreviewTool {
    type Arguments = PreviewArgs;
    type Res = ToolResult;

    fn name(&self) -> Cow<'static, str> {
        "preview".into()
    }

    async fn call(
        &self,
        args: Self::Arguments,
        _cx: ToolContext,
    ) -> aither_core::Result<Self::Res> {
        Ok(Box::pin(self.render(args)).await)
    }
}

#[cfg(test)]
mod tests {
    use crate::preview::request::PreviewTarget;

    fn project_manifest() -> Manifest {
        Manifest::parse("[package]\nname = 'Demo'\nbundle_identifier = 'dev.example.demo'\n[platforms.linux]\nbackend = 'hydrolysis'").unwrap()
    }

    use super::*;

    #[test]
    fn args_default_to_water_preview_defaults() {
        let args: PreviewArgs =
            serde_json::from_str(r#"{"target": "views::home"}"#).expect("minimal args parse");
        assert_eq!(args.target, "views::home");
        assert!(!args.expr);
        assert_eq!(args.frame, None);
        assert_eq!(args.backend, None);
        assert_eq!(args.theme, None);
        assert_eq!(args.platform, None);
        assert_eq!(args.device, None);
    }

    #[test]
    fn args_parse_all_fields() {
        let args: PreviewArgs = serde_json::from_str(
            r#"{
                "target": "text(\"hi\")",
                "expr": true,
                "frame": "800x600",
                "backend": "hydrolysis",
                "theme": "material3",
                "platform": "android",
                "device": "emulator-5554"
            }"#,
        )
        .expect("full args parse");
        assert!(args.expr);
        assert_eq!(args.frame.as_deref(), Some("800x600"));
        assert_eq!(
            args.backend.as_ref().map(CliPreviewBackend::as_str),
            Some("hydrolysis")
        );
        assert_eq!(args.theme, Some(CliHydrolysisPreviewTheme::Material3));
        assert_eq!(args.platform, Some(CliPreviewPlatform::Android));
        assert_eq!(args.device.as_deref(), Some("emulator-5554"));
    }

    #[test]
    fn sanitize_collapses_unsafe_runs() {
        assert_eq!(sanitize_target_name("views::home"), "views_home");
        assert_eq!(sanitize_target_name("text(\"hello\")"), "text_hello_");
        assert_eq!(sanitize_target_name("a.b-c_d"), "a.b-c_d");
        assert_eq!(sanitize_target_name("**"), "_");
    }

    /// The MCP tool follows `water preview`'s resolution: `platform: "ios"`
    /// renders through the headless `aarch64-apple-ios-sim` preview binary.
    #[test]
    fn ios_resolves_to_the_ios_simulator_preview_binary() {
        use serde_json::{from_value, json};

        use crate::platform::TargetPlatform;

        let args: PreviewArgs =
            from_value(json!({"target": "home", "platform": "ios"})).expect("args parse");
        let request = args
            .resolve(&project_manifest(), "demo_app")
            .expect("resolve");
        assert!(request.backend().is_apple());
        assert_eq!(request.backend().platform(), TargetPlatform::IOSSimulator);
        assert_eq!(request.hydrolysis_theme(), None);
    }

    #[test]
    fn resolves_to_the_same_request_as_water_preview() {
        use crate::preview::request::DEFAULT_PREVIEW_SCALE;

        // `water preview --expr --frame 800x600 --backend hydrolysis --theme
        // material3 --platform <host> 'text("hi")'` — the platform must name
        // the host OS, so derive it.
        let (platform_name, platform, target) = match std::env::consts::OS {
            "macos" => (
                "macos",
                CliPreviewPlatform::Macos,
                crate::platform::TargetPlatform::MacOS,
            ),
            "linux" => (
                "linux",
                CliPreviewPlatform::Linux,
                crate::platform::TargetPlatform::Linux,
            ),
            "windows" => (
                "windows",
                CliPreviewPlatform::Windows,
                crate::platform::TargetPlatform::Windows,
            ),
            other => panic!("test host {other} has no native preview platform"),
        };
        let args: PreviewArgs = serde_json::from_value(serde_json::json!({
            "target": "text(\"hi\")",
            "expr": true,
            "frame": "800x600",
            "backend": "hydrolysis",
            "theme": "material3",
            "platform": platform_name,
            "content_timeout": 2.5,
        }))
        .expect("args parse");
        let request = args
            .resolve(&project_manifest(), "demo_app")
            .expect("resolve");
        let expected_backend = crate::preview::request::ResolvedPreviewBackend::new(
            crate::framework::default_preview_backends()["hydrolysis"].clone(),
            target,
        );
        assert_eq!(
            request,
            PreviewRequest::new(
                platform,
                expected_backend,
                Some(crate::preview::HydrolysisPreviewTheme::Material3),
                PreviewTarget::Expression {
                    expression: "text(\"hi\")".to_string(),
                },
                800.0,
                600.0,
                std::time::Duration::from_millis(2500),
                None,
                DEFAULT_PREVIEW_SCALE,
            )
            .with_explicit_frame(true)
        );
    }
}
