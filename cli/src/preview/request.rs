//! Shared preview request resolution for `water preview` and the MCP
//! `preview` tool.
//!
//! Both entry points accept the same arguments — a `#[preview]` function path
//! or expression target, a frame size, and optional platform/backend/theme
//! overrides — and resolve them through the functions here, so the two can
//! never drift apart.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use clap::ValueEnum;
use eyre::{Result, bail};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::framework::{PreviewBackendCoordinates, default_preview_backends};
use crate::platform::{TargetBackend, TargetPlatform};
use crate::preview::protocol::function_path_to_symbol;
use crate::preview::{HydrolysisPreviewTheme, PreviewSource};
use crate::project::Manifest;
use crate::toolchain_checks;
pub use waterui_preview_protocol::run::{
    DEFAULT_CONTENT_DEADLINE, DEFAULT_PREVIEW_SCALE, PreviewColorScheme, PreviewEdgeInsets,
};

/// Default frame size shared by `water preview --frame` and the MCP `preview`
/// tool's `frame` argument.
pub const DEFAULT_FRAME: &str = "375x667";

/// Target platform for preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum CliPreviewPlatform {
    /// iOS — with the Apple backend, the `UIKit` realization rendered
    /// headlessly on `aarch64-apple-ios-sim` using the installed Xcode iOS
    /// Simulator runtime.
    Ios,
    /// macOS.
    Macos,
    /// Android device — Hydrolysis inside the preview host instrumentation.
    Android,
    /// Linux (Hydrolysis).
    Linux,
    /// Windows (Hydrolysis).
    Windows,
}

impl CliPreviewPlatform {
    /// The lowercase platform name matching `[package.metadata.waterui.preview-backends.*.platforms]`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ios => "ios",
            Self::Macos => "macos",
            Self::Android => "android",
            Self::Linux => "linux",
            Self::Windows => "windows",
        }
    }

    /// The target platform this CLI platform maps to before backend-specific
    /// refinement (e.g. Apple iOS preview builds for `IOSSimulator`).
    const fn target(self) -> TargetPlatform {
        match self {
            Self::Ios => TargetPlatform::IOS,
            Self::Macos => TargetPlatform::MacOS,
            Self::Android => TargetPlatform::Android,
            Self::Linux => TargetPlatform::Linux,
            Self::Windows => TargetPlatform::Windows,
        }
    }

    /// The desktop OS this platform renders on, if it is one. iOS and
    /// Android previews carry their own triples and return `None`.
    const fn desktop_os(self) -> Option<&'static str> {
        match self {
            Self::Macos => Some("macos"),
            Self::Linux => Some("linux"),
            Self::Windows => Some("windows"),
            Self::Ios | Self::Android => None,
        }
    }
}

/// Rendering backend identifier for preview.
///
/// Open-ended: any backend declared under
/// `[package.metadata.waterui.preview-backends]` (such as `apple`,
/// `hydrolysis`, `gtk4`, `winui`, `tui`, or a custom backend) is accepted
/// without changing the CLI.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct CliPreviewBackend(String);

impl CliPreviewBackend {
    /// Validates and constructs a preview backend name.
    ///
    /// # Errors
    /// Returns an error if the name is empty or contains characters outside
    /// ASCII alphanumerics, `-`, and `_`.
    pub fn new(name: impl AsRef<str>) -> Result<Self> {
        let normalized = name.as_ref().trim().to_ascii_lowercase();
        if normalized.is_empty()
            || !normalized
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            bail!(
                "Invalid preview backend name `{}`: expected lowercase ASCII letters, digits, `-`, or `_`",
                name.as_ref()
            );
        }
        Ok(Self(normalized))
    }

    /// The normalized lowercase backend name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CliPreviewBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for CliPreviewBackend {
    type Err = eyre::Report;

    fn from_str(s: &str) -> Result<Self> {
        Self::new(s)
    }
}

impl TryFrom<String> for CliPreviewBackend {
    type Error = eyre::Report;

    fn try_from(value: String) -> Result<Self> {
        Self::new(value)
    }
}

impl From<CliPreviewBackend> for String {
    fn from(value: CliPreviewBackend) -> Self {
        value.0
    }
}

/// The preview execution path `resolve_preview_backend` resolved from
/// `Water.toml`, `--backend`, and `[package.metadata.waterui.preview-backends]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPreviewBackend {
    coordinates: PreviewBackendCoordinates,
    platform: TargetPlatform,
}

impl ResolvedPreviewBackend {
    /// Constructs a resolved preview backend from its metadata coordinates and target platform.
    #[must_use]
    pub const fn new(coordinates: PreviewBackendCoordinates, platform: TargetPlatform) -> Self {
        Self {
            coordinates,
            platform,
        }
    }

    /// The backend's metadata name (e.g. `"apple"`, `"hydrolysis"`, `"gtk4"`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.coordinates.name
    }

    /// The resolved target platform.
    #[must_use]
    pub const fn platform(&self) -> TargetPlatform {
        self.platform
    }

    /// The backend's coordinates from `[package.metadata.waterui.preview-backends]`.
    #[must_use]
    pub const fn coordinates(&self) -> &PreviewBackendCoordinates {
        &self.coordinates
    }

    /// Whether this resolved backend is the Apple backend.
    #[must_use]
    pub fn is_apple(&self) -> bool {
        self.coordinates.name == "apple"
    }

    /// Whether this resolved backend is the Hydrolysis backend.
    #[must_use]
    pub fn is_hydrolysis(&self) -> bool {
        self.coordinates.name == "hydrolysis"
    }

    /// Whether this resolved backend is the Hydrolysis Android instrumentation path.
    #[must_use]
    pub fn is_hydrolysis_android(&self) -> bool {
        self.is_hydrolysis() && self.platform == TargetPlatform::Android
    }
}

/// Theme package for Hydrolysis preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum CliHydrolysisPreviewTheme {
    /// Material Design 3 theme package.
    Material3,
    /// Translucent glass theme package.
    Glass,
}

impl From<CliHydrolysisPreviewTheme> for HydrolysisPreviewTheme {
    fn from(value: CliHydrolysisPreviewTheme) -> Self {
        match value {
            CliHydrolysisPreviewTheme::Material3 => Self::Material3,
            CliHydrolysisPreviewTheme::Glass => Self::Glass,
        }
    }
}

/// Appearance override for preview rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum CliPreviewColorScheme {
    /// Light appearance.
    Light,
    /// Dark appearance.
    Dark,
}

impl From<CliPreviewColorScheme> for PreviewColorScheme {
    fn from(value: CliPreviewColorScheme) -> Self {
        match value {
            CliPreviewColorScheme::Light => Self::Light,
            CliPreviewColorScheme::Dark => Self::Dark,
        }
    }
}

/// What a preview render draws: a `#[preview]` function exported from the
/// project crate, or an inline `WaterUI` expression.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PreviewTarget {
    /// A `#[preview]` function: its crate-relative path and export symbol.
    Function {
        /// Function path as written, e.g. `views::home`.
        function_path: String,
        /// Export symbol the preview machinery looks up.
        symbol: String,
    },
    /// An inline `WaterUI` expression returning `impl View`.
    Expression {
        /// The expression source, e.g. `text("hello")`.
        expression: String,
    },
}

impl PreviewTarget {
    /// Human-readable target name for logs and output file names.
    #[must_use]
    pub fn display_name(&self) -> &str {
        match self {
            Self::Function { symbol, .. } => symbol,
            Self::Expression { expression } => expression,
        }
    }

    /// The [`PreviewSource`] for this target.
    #[must_use]
    pub fn source(&self) -> PreviewSource<'_> {
        match self {
            Self::Function { symbol, .. } => PreviewSource::Symbol(symbol),
            Self::Expression { expression } => PreviewSource::Expression(expression),
        }
    }
}

/// A fully resolved preview render, ready to hand to the Hydrolysis or
/// Apple execution path.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewRequest {
    /// Resolved target platform.
    platform: CliPreviewPlatform,
    /// Resolved rendering backend and the target it builds for or serves.
    backend: ResolvedPreviewBackend,
    /// Hydrolysis theme package — `Some` iff `backend` is
    /// [`ResolvedPreviewBackend::Hydrolysis`].
    hydrolysis_theme: Option<HydrolysisPreviewTheme>,
    /// What to render.
    target: PreviewTarget,
    /// Frame width in logical units.
    width: f32,
    /// Frame height in logical units.
    height: f32,
    /// Whether the caller explicitly provided `--frame` / `frame` (overriding
    /// any `#[preview(width = ..., height = ...)]` declaration).
    explicit_frame: bool,
    /// How long a capture waits for the content its views owe — a decoding
    /// image, a `Suspense` future — before the preview fails naming them.
    content_deadline: Duration,
    /// Optional color scheme override (`None` follows the host default).
    color_scheme: Option<PreviewColorScheme>,
    /// Display scale factor applied to the preview render.
    scale: f32,
    /// Whether extended-dynamic-range HDR capture is requested (`--hdr`).
    hdr: bool,
    /// Optional BCP-47 locale override (`None` follows the host default).
    locale: Option<String>,
    /// Optional logical safe-area insets override (`None` follows the host
    /// default).
    safe_area: Option<PreviewEdgeInsets>,
}
impl PreviewRequest {
    /// A `PreviewRequest` carrying each of its fields.
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "constructs the resolved preview request from every validated field"
    )]
    pub const fn new(
        platform: CliPreviewPlatform,
        backend: ResolvedPreviewBackend,
        hydrolysis_theme: Option<HydrolysisPreviewTheme>,
        target: PreviewTarget,
        width: f32,
        height: f32,
        content_deadline: Duration,
        color_scheme: Option<PreviewColorScheme>,
        scale: f32,
    ) -> Self {
        Self {
            platform,
            backend,
            hydrolysis_theme,
            target,
            width,
            height,
            explicit_frame: false,
            content_deadline,
            color_scheme,
            scale,
            hdr: false,
            locale: None,
            safe_area: None,
        }
    }

    /// Marks whether the caller explicitly supplied a frame override.
    #[must_use]
    pub const fn with_explicit_frame(mut self, explicit_frame: bool) -> Self {
        self.explicit_frame = explicit_frame;
        self
    }

    /// Enables or disables extended-dynamic-range HDR capture (`--hdr`).
    #[must_use]
    pub const fn with_hdr(mut self, hdr: bool) -> Self {
        self.hdr = hdr;
        self
    }

    /// Sets the BCP-47 locale override (`--locale`).
    #[must_use]
    pub fn with_locale(mut self, locale: impl Into<String>) -> Self {
        self.locale = Some(locale.into());
        self
    }

    /// Sets or clears the BCP-47 locale override (`--locale`).
    #[must_use]
    pub fn with_optional_locale(mut self, locale: Option<String>) -> Self {
        self.locale = locale;
        self
    }

    /// Sets the logical safe-area insets override (`--safe-area`).
    #[must_use]
    pub const fn with_safe_area(mut self, safe_area: PreviewEdgeInsets) -> Self {
        self.safe_area = Some(safe_area);
        self
    }

    /// Sets or clears the logical safe-area insets override (`--safe-area`).
    #[must_use]
    pub const fn with_optional_safe_area(mut self, safe_area: Option<PreviewEdgeInsets>) -> Self {
        self.safe_area = safe_area;
        self
    }

    /// Resolved target platform.
    #[must_use]
    pub const fn platform(&self) -> CliPreviewPlatform {
        self.platform
    }

    /// Resolved rendering backend and the target it builds for or serves.
    #[must_use]
    pub const fn backend(&self) -> &ResolvedPreviewBackend {
        &self.backend
    }

    /// Hydrolysis theme package — `Some` iff `backend` is
    /// [`ResolvedPreviewBackend::Hydrolysis`].
    #[must_use]
    pub const fn hydrolysis_theme(&self) -> Option<HydrolysisPreviewTheme> {
        self.hydrolysis_theme
    }

    /// What to render.
    #[must_use]
    pub const fn target(&self) -> &PreviewTarget {
        &self.target
    }

    /// Frame width in logical units.
    #[must_use]
    pub const fn width(&self) -> f32 {
        self.width
    }

    /// Frame height in logical units.
    #[must_use]
    pub const fn height(&self) -> f32 {
        self.height
    }

    /// Whether the caller explicitly provided a frame override.
    #[must_use]
    pub const fn explicit_frame(&self) -> bool {
        self.explicit_frame
    }

    /// How long a capture waits for the content its views owe — a decoding
    /// image, a `Suspense` future — before the preview fails naming them.
    #[must_use]
    pub const fn content_deadline(&self) -> Duration {
        self.content_deadline
    }

    /// Optional color scheme override (`None` follows the host default).
    #[must_use]
    pub const fn color_scheme(&self) -> Option<PreviewColorScheme> {
        self.color_scheme
    }

    /// Display scale factor applied to the preview render.
    #[must_use]
    pub const fn scale(&self) -> f32 {
        self.scale
    }

    /// Whether extended-dynamic-range HDR capture is requested (`--hdr`).
    #[must_use]
    pub const fn hdr(&self) -> bool {
        self.hdr
    }

    /// Optional BCP-47 locale override (`None` follows the host default).
    #[must_use]
    pub fn locale(&self) -> Option<&str> {
        self.locale.as_deref()
    }

    /// Optional logical safe-area insets override (`None` follows the host
    /// default).
    #[must_use]
    pub const fn safe_area(&self) -> Option<PreviewEdgeInsets> {
        self.safe_area
    }
}

/// Validate and normalize a BCP-47 locale override for preview rendering.
///
/// # Errors
/// Returns an error when `locale` is empty/whitespace or contains spaces or
/// characters outside ASCII alphanumeric/`-`/`_`.
pub fn parse_locale(locale: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = locale else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Invalid locale: expected a non-empty BCP-47 tag (e.g., en-US, ja-JP, ar-SA)");
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        bail!(
            "Invalid locale `{trimmed}`: expected a BCP-47 tag containing ASCII subtags separated by `-`"
        );
    }
    Ok(Some(trimmed.to_owned()))
}

/// Parse logical safe-area insets from `ALL`, `VERTICAL,HORIZONTAL`, or
/// `TOP,LEADING,BOTTOM,TRAILING`.
///
/// # Errors
/// Returns an error when any edge value is negative, non-finite, unparsable,
/// or the comma-separated part count is not 1, 2, or 4.
pub fn parse_safe_area(spec: Option<&str>) -> Result<Option<PreviewEdgeInsets>> {
    let Some(raw) = spec else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!(
            "Invalid safe area: expected INSET, VERTICAL,HORIZONTAL, or TOP,LEADING,BOTTOM,TRAILING"
        );
    }
    let parse_edge = |part: &str| -> Result<f32> {
        let value: f32 = part
            .trim()
            .parse()
            .map_err(|_| eyre::eyre!("Invalid safe-area inset `{}`", part.trim()))?;
        if !value.is_finite() || value < 0.0 {
            bail!("Invalid safe-area inset `{value}`: must be a finite non-negative number");
        }
        Ok(value)
    };
    let parts: Vec<&str> = trimmed.split(',').collect();
    let insets = match parts.as_slice() {
        [all] => PreviewEdgeInsets::all(parse_edge(all)?),
        [vertical, horizontal] => {
            PreviewEdgeInsets::symmetric(parse_edge(vertical)?, parse_edge(horizontal)?)
        }
        [top, leading, bottom, trailing] => PreviewEdgeInsets::new(
            parse_edge(top)?,
            parse_edge(leading)?,
            parse_edge(bottom)?,
            parse_edge(trailing)?,
        ),
        _ => bail!(
            "Invalid safe area `{trimmed}`: expected 1 (`all`), 2 (`vertical,horizontal`), or 4 (`top,leading,bottom,trailing`) numbers"
        ),
    };
    Ok(Some(insets))
}

/// Parse a display scale factor for preview captures (`DEFAULT_PREVIEW_SCALE`
/// when `None`).
///
/// # Errors
/// Returns an error if the scale is not a positive finite number.
pub fn parse_scale(scale: Option<f32>) -> Result<f32> {
    let Some(scale) = scale else {
        return Ok(DEFAULT_PREVIEW_SCALE);
    };
    if !scale.is_finite() || scale <= 0.0 {
        bail!("Invalid scale: must be a positive finite number");
    }
    Ok(scale)
}

/// Parse a content timeout given in seconds — how long a capture waits for
/// the content its views owe before the preview fails naming them. `None`
/// takes the protocol's default.
///
/// # Errors
/// Returns an error if the timeout is not a positive finite number of
/// seconds.
pub fn parse_content_timeout(seconds: Option<f64>) -> Result<Duration> {
    let Some(seconds) = seconds else {
        return Ok(DEFAULT_CONTENT_DEADLINE);
    };
    if !seconds.is_finite() || seconds <= 0.0 {
        bail!("Invalid content timeout: must be a positive finite number of seconds");
    }
    Duration::try_from_secs_f64(seconds)
        .map_err(|error| eyre::eyre!("Invalid content timeout of {seconds}s: {error}"))
}

/// Parse frame size from a `WIDTHxHEIGHT` string.
///
/// # Errors
/// Returns an error if the format is wrong or a dimension is not a positive
/// finite number.
pub fn parse_frame(s: &str) -> Result<(f32, f32)> {
    let parts: Vec<&str> = s.split('x').collect();
    if parts.len() != 2 {
        bail!("Invalid frame format: expected WIDTHxHEIGHT (e.g., 375x667)");
    }

    let width: f32 = parts[0]
        .parse()
        .map_err(|_| eyre::eyre!("Invalid frame width"))?;
    let height: f32 = parts[1]
        .parse()
        .map_err(|_| eyre::eyre!("Invalid frame height"))?;

    if !width.is_finite() || width <= 0.0 {
        bail!("Invalid frame width: must be a positive finite number");
    }
    if !height.is_finite() || height <= 0.0 {
        bail!("Invalid frame height: must be a positive finite number");
    }

    Ok((width, height))
}

/// Resolve the preview target: `expr` forces expression mode, and a target
/// that is not a Rust path is treated as an expression either way.
#[must_use]
pub fn resolve_preview_target(
    crate_name: &str,
    target: &str,
    force_expression: bool,
) -> PreviewTarget {
    if force_expression || !is_function_path(target) {
        return PreviewTarget::Expression {
            expression: target.to_string(),
        };
    }

    PreviewTarget::Function {
        function_path: target.to_string(),
        symbol: function_path_to_symbol(crate_name, target),
    }
}

fn is_function_path(target: &str) -> bool {
    let mut segments = target.split("::").peekable();
    if segments.peek().is_none() {
        return false;
    }

    segments.all(is_rust_ident)
}

fn is_rust_ident(segment: &str) -> bool {
    let mut chars = segment.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

const fn target_backend_name(backend: TargetBackend) -> &'static str {
    match backend {
        TargetBackend::Apple => "apple",
        TargetBackend::Gtk4 => "gtk4",
        TargetBackend::Hydrolysis => "hydrolysis",
        TargetBackend::WinUi => "winui",
    }
}

/// Resolve the rendering backend for a platform using the built-in default
/// preview backend coordinates.
///
/// # Errors
/// Returns an error for a conflicting project declaration or a backend
/// without preview support on this platform.
pub fn resolve_preview_backend(
    project: &Manifest,
    platform: CliPreviewPlatform,
    backend_override: Option<&CliPreviewBackend>,
) -> Result<ResolvedPreviewBackend> {
    resolve_preview_backend_with(
        project,
        platform,
        backend_override,
        &default_preview_backends(),
    )
}

/// Resolve the rendering backend for a platform against the framework's
/// `[package.metadata.waterui.preview-backends]` table, applying the override
/// when given.
///
/// # Errors
/// Returns an error for a conflicting project declaration, an undeclared
/// preview backend, or a backend that does not support `platform`.
pub fn resolve_preview_backend_with(
    project: &Manifest,
    platform: CliPreviewPlatform,
    backend_override: Option<&CliPreviewBackend>,
    registry: &BTreeMap<String, PreviewBackendCoordinates>,
) -> Result<ResolvedPreviewBackend> {
    let target = platform.target();
    let declared = project
        .platforms()
        .iter()
        .find(|(name, _)| name.target() == target)
        .map(|(_, config)| target_backend_name(*config.backend()));
    let explicit = backend_override.map(CliPreviewBackend::as_str);
    if let (Some(explicit), Some(declared)) = (explicit, declared)
        && explicit != declared
    {
        bail!(
            "Explicit backend `{explicit}` conflicts with Water.toml backend `{declared}` \
             for platform `{}`",
            platform.as_str()
        );
    }
    let backend_name = explicit
        .or(declared)
        .unwrap_or_else(|| target_backend_name(target.default_backend()));

    let Some(coordinates) = registry.get(backend_name) else {
        let valid: Vec<&str> = registry.keys().map(String::as_str).collect();
        bail!(
            "Preview backend `{backend_name}` is not declared in `[package.metadata.waterui.preview-backends]`. Available preview backends: {}",
            valid.join(", ")
        );
    };

    let platform_name = platform.as_str();
    if !coordinates
        .platforms
        .iter()
        .any(|supported| supported == platform_name)
    {
        bail!(
            "Preview backend `{backend_name}` does not support platform `{platform_name}`. Supported platforms for `{backend_name}`: {}",
            coordinates.platforms.join(", ")
        );
    }

    let resolved_target = if platform == CliPreviewPlatform::Ios && backend_name == "apple" {
        TargetPlatform::IOSSimulator
    } else {
        target
    };
    Ok(ResolvedPreviewBackend::new(
        coordinates.clone(),
        resolved_target,
    ))
}

/// Resolve the preview platform, defaulting to this host's native preview
/// platform.
///
/// # Errors
/// Returns an error on hosts with no native preview platform when no override
/// is given, or when the override names a desktop OS other than the host's.
pub fn resolve_preview_platform(
    platform_override: Option<CliPreviewPlatform>,
) -> Result<CliPreviewPlatform> {
    let platform = platform_override.map_or_else(native_preview_platform, Ok)?;
    crate::platform::ensure_desktop_platform_is_host(platform.desktop_os(), std::env::consts::OS)?;
    Ok(platform)
}

fn native_preview_platform() -> Result<CliPreviewPlatform> {
    native_preview_platform_for_os(std::env::consts::OS).ok_or_else(|| {
        eyre::eyre!(
            "No native preview platform is configured for this host. Pass `--platform` explicitly."
        )
    })
}

/// The preview platform for each supported desktop host OS.
fn native_preview_platform_for_os(os: &str) -> Option<CliPreviewPlatform> {
    match os {
        "macos" => Some(CliPreviewPlatform::Macos),
        "linux" => Some(CliPreviewPlatform::Linux),
        "windows" => Some(CliPreviewPlatform::Windows),
        _ => None,
    }
}

/// Resolve the preview backend for `water preview test`, requiring a backend
/// whose metadata declares a `session-entry` and rejecting Android
/// instrumentation targets.
///
/// # Errors
/// Returns an error when the resolved backend does not support semantic
/// preview tests on `platform`.
pub fn resolve_preview_test_backend_with(
    project: &Manifest,
    platform: CliPreviewPlatform,
    backend_override: Option<&CliPreviewBackend>,
    registry: &BTreeMap<String, PreviewBackendCoordinates>,
) -> Result<ResolvedPreviewBackend> {
    let resolved = resolve_preview_backend_with(project, platform, backend_override, registry)?;
    if resolved.platform() == TargetPlatform::Android {
        bail!(
            "`water preview test` does not run on `--platform android`; \
             Android renders through the preview host instrumentation"
        );
    }
    if resolved.coordinates().session_entry.is_none() {
        bail!(
            "Preview backend `{}` does not declare `session-entry` in \
             `[package.metadata.waterui.preview-backends]` and cannot run `water preview test`",
            resolved.name()
        );
    }
    Ok(resolved)
}

/// Resolve the preview backend for `water preview test` against the built-in
/// default backend coordinates.
///
/// # Errors
/// Returns an error when the resolved backend does not support semantic
/// preview tests on `platform`.
pub fn resolve_preview_test_backend(
    project: &Manifest,
    platform: CliPreviewPlatform,
    backend_override: Option<&CliPreviewBackend>,
) -> Result<ResolvedPreviewBackend> {
    resolve_preview_test_backend_with(
        project,
        platform,
        backend_override,
        &default_preview_backends(),
    )
}

/// Resolve the Hydrolysis theme: defaulted for the Hydrolysis backend,
/// rejected for the others.
///
/// Hydrolysis is the native preview platform on Linux and Windows, so its
/// theme cannot be a required flag there — `material3` is the only theme
/// package today and is the default until a second one exists.
///
/// # Errors
/// Returns an error if the theme is set for a non-Hydrolysis backend.
pub fn resolve_hydrolysis_preview_theme(
    backend: &ResolvedPreviewBackend,
    theme: Option<CliHydrolysisPreviewTheme>,
) -> Result<Option<HydrolysisPreviewTheme>> {
    if backend.is_hydrolysis() {
        Ok(Some(
            theme.unwrap_or(CliHydrolysisPreviewTheme::Material3).into(),
        ))
    } else if theme.is_some() {
        bail!("`--theme` is only supported with `--backend hydrolysis`.");
    } else {
        Ok(None)
    }
}

/// Check the host toolchain required by the resolved backend.
///
/// Returns the Kotlin toolchain an Android check resolved — the preview
/// build hands it to every consumer rather than probing `kotlinc` again for
/// the same invocation. `None` on every non-Android backend.
///
/// # Errors
/// Returns an error if a required toolchain component is missing.
pub async fn check_toolchain_for_backend(
    host: &crate::toolchain::Host,
    project_root: &Path,
    backend: &ResolvedPreviewBackend,
) -> Result<Option<crate::android::KotlinToolchain>> {
    if backend.is_hydrolysis_android() {
        return toolchain_checks::check_android_run(host).await.map(Some);
    }
    if backend.is_hydrolysis() {
        toolchain_checks::check_hydrolysis(host, project_root).await?;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    #[test]
    fn preview_declarations_conflicts_and_unsupported_backends() {
        let mut project = project_manifest();
        project.set_platforms(std::collections::BTreeMap::new());
        let linux_default =
            resolve_preview_backend(&project, CliPreviewPlatform::Linux, None).unwrap();
        assert!(linux_default.is_hydrolysis());
        assert_eq!(linux_default.platform(), TargetPlatform::Linux);
        project.set_platforms(std::collections::BTreeMap::from([(
            crate::project::PlatformName::Linux,
            crate::project::PlatformConfig::new(TargetBackend::Gtk4),
        )]));
        assert!(resolve_preview_backend(&project, CliPreviewPlatform::Linux, None).is_err());
        project.set_platforms(std::collections::BTreeMap::from([(
            crate::project::PlatformName::Macos,
            crate::project::PlatformConfig::new(TargetBackend::Hydrolysis),
        )]));
        let resolved = resolve_preview_backend(&project, CliPreviewPlatform::Macos, None).unwrap();
        assert!(resolved.is_hydrolysis());
        assert_eq!(resolved.platform(), TargetPlatform::MacOS);
        let apple = CliPreviewBackend::new("apple").unwrap();
        let error =
            resolve_preview_backend(&project, CliPreviewPlatform::Macos, Some(&apple)).unwrap_err();
        assert!(error.to_string().contains("conflicts"));
        let hydrolysis = CliPreviewBackend::new("hydrolysis").unwrap();
        assert!(
            resolve_preview_test_backend(
                &project_manifest_with_apple(),
                CliPreviewPlatform::Macos,
                Some(&hydrolysis),
            )
            .is_err()
        );
        // Apple supports `water preview test` through its `session-entry`.
        let apple_test = resolve_preview_test_backend(
            &project_manifest_with_apple(),
            CliPreviewPlatform::Macos,
            None,
        )
        .unwrap();
        assert!(apple_test.is_apple());
        assert_eq!(apple_test.platform(), TargetPlatform::MacOS);
    }

    #[test]
    fn metadata_declared_custom_preview_backend_resolves_without_enum_variant() {
        let mut registry = default_preview_backends();
        registry.insert(
            "tui".to_string(),
            PreviewBackendCoordinates {
                name: "tui".to_string(),
                crate_name: "waterui-tui".to_string(),
                feature: "preview".to_string(),
                entry: "waterui_tui::preview::run".to_string(),
                session_entry: Some("waterui_tui::preview::run_session".to_string()),
                preamble: None,
                platforms: vec!["linux".to_string(), "macos".to_string()],
            },
        );
        let plain =
            Manifest::parse("[package]\nname = 'Demo'\nbundle_identifier = 'dev.example.demo'\n")
                .unwrap();
        let tui = CliPreviewBackend::new("tui").unwrap();
        let resolved =
            resolve_preview_backend_with(&plain, CliPreviewPlatform::Linux, Some(&tui), &registry)
                .unwrap();
        assert_eq!(resolved.name(), "tui");
        assert_eq!(resolved.platform(), TargetPlatform::Linux);
        assert_eq!(resolved.coordinates().crate_name, "waterui-tui");
        assert!(
            resolve_preview_backend_with(
                &plain,
                CliPreviewPlatform::Windows,
                Some(&tui),
                &registry
            )
            .is_err()
        );
    }

    fn project_manifest_with_apple() -> Manifest {
        Manifest::parse("[package]\nname = 'Demo'\nbundle_identifier = 'dev.example.demo'\n[platforms.macos]\nbackend = 'apple'").unwrap()
    }

    fn project_manifest() -> Manifest {
        Manifest::parse("[package]\nname = 'Demo'\nbundle_identifier = 'dev.example.demo'\n[platforms.linux]\nbackend = 'hydrolysis'").unwrap()
    }

    use super::*;

    #[test]
    fn native_preview_platform_selects_the_host_platform() {
        assert_eq!(
            native_preview_platform_for_os("macos"),
            Some(CliPreviewPlatform::Macos)
        );
        assert_eq!(
            native_preview_platform_for_os("linux"),
            Some(CliPreviewPlatform::Linux)
        );
        assert_eq!(
            native_preview_platform_for_os("windows"),
            Some(CliPreviewPlatform::Windows)
        );
        assert_eq!(native_preview_platform_for_os("freebsd"), None);
    }

    #[test]
    fn native_preview_platform_matches_this_host() {
        let expected = match std::env::consts::OS {
            "macos" => Some(CliPreviewPlatform::Macos),
            "linux" => Some(CliPreviewPlatform::Linux),
            "windows" => Some(CliPreviewPlatform::Windows),
            _ => None,
        };
        match expected {
            Some(platform) => {
                assert_eq!(resolve_preview_platform(None).unwrap(), platform);
            }
            None => assert!(resolve_preview_platform(None).is_err()),
        }
    }

    #[test]
    fn linux_and_windows_defaults_use_hydrolysis() {
        let plain =
            Manifest::parse("[package]\nname = 'Demo'\nbundle_identifier = 'dev.example.demo'\n")
                .unwrap();
        for (platform, target) in [
            (CliPreviewPlatform::Linux, TargetPlatform::Linux),
            (CliPreviewPlatform::Windows, TargetPlatform::Windows),
        ] {
            let resolved = resolve_preview_backend(&plain, platform, None).unwrap();
            assert!(resolved.is_hydrolysis());
            assert_eq!(resolved.platform(), target);
        }
    }

    #[test]
    fn apple_platforms_resolve_to_the_in_process_preview_binary() {
        let macos =
            resolve_preview_backend(&project_manifest(), CliPreviewPlatform::Macos, None).unwrap();
        assert!(macos.is_apple());
        assert_eq!(macos.platform(), TargetPlatform::MacOS);
        let apple = CliPreviewBackend::new("apple").unwrap();
        let hydrolysis = CliPreviewBackend::new("hydrolysis").unwrap();
        // `--platform ios` renders the UIKit realization headlessly on
        // `aarch64-apple-ios-sim` — the default backend, an explicit `apple`,
        // and an `[platforms.ios]` declaration all resolve there.
        let ios_default =
            resolve_preview_backend(&project_manifest(), CliPreviewPlatform::Ios, None).unwrap();
        assert!(ios_default.is_apple());
        assert_eq!(ios_default.platform(), TargetPlatform::IOSSimulator);
        let ios_explicit =
            resolve_preview_backend(&project_manifest(), CliPreviewPlatform::Ios, Some(&apple))
                .unwrap();
        assert_eq!(ios_explicit, ios_default);
        let declared = Manifest::parse(
            "[package]\nname = 'Demo'\nbundle_identifier = 'dev.example.demo'\n[platforms.ios]\nbackend = 'apple'",
        )
        .unwrap();
        assert_eq!(
            resolve_preview_backend(&declared, CliPreviewPlatform::Ios, None).unwrap(),
            ios_default
        );
        assert!(
            resolve_preview_backend(
                &project_manifest(),
                CliPreviewPlatform::Ios,
                Some(&hydrolysis),
            )
            .is_err()
        );
    }

    #[test]
    fn android_resolves_to_the_hydrolysis_preview_host() {
        let hydrolysis = CliPreviewBackend::new("hydrolysis").unwrap();
        let resolved =
            resolve_preview_backend(&project_manifest(), CliPreviewPlatform::Android, None)
                .unwrap();
        assert!(resolved.is_hydrolysis_android());
        assert_eq!(
            resolve_preview_backend(
                &project_manifest(),
                CliPreviewPlatform::Android,
                Some(&hydrolysis),
            )
            .unwrap(),
            resolved
        );
    }

    #[test]
    fn desktop_platform_label_must_match_the_host() {
        // `--platform linux` builds host-native, so on a macOS host it would
        // produce a darwin binary — reject it instead.
        let err = crate::platform::ensure_desktop_platform_is_host(
            CliPreviewPlatform::Linux.desktop_os(),
            "macos",
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "`--platform linux` targets the host; this host is macos."
        );
        assert!(
            crate::platform::ensure_desktop_platform_is_host(
                CliPreviewPlatform::Linux.desktop_os(),
                "linux"
            )
            .is_ok()
        );
        // Device platforms carry their own triple and skip the host check.
        assert!(
            crate::platform::ensure_desktop_platform_is_host(
                CliPreviewPlatform::Android.desktop_os(),
                "linux"
            )
            .is_ok()
        );
    }

    #[test]
    fn preview_test_backend_rejects_android_and_allows_apple_and_hydrolysis() {
        let windows =
            resolve_preview_test_backend(&project_manifest(), CliPreviewPlatform::Windows, None)
                .unwrap();
        assert!(windows.is_hydrolysis());
        assert_eq!(windows.platform(), TargetPlatform::Windows);
        let ios = resolve_preview_test_backend(&project_manifest(), CliPreviewPlatform::Ios, None)
            .unwrap();
        assert!(ios.is_apple());
        assert_eq!(ios.platform(), TargetPlatform::IOSSimulator);
        assert!(
            resolve_preview_test_backend(&project_manifest(), CliPreviewPlatform::Android, None)
                .is_err()
        );
    }

    /// `water preview --platform android` probes `kotlinc -version` once: the
    /// launcher build's Android build context consumes the toolchain the
    /// preview's toolchain check resolved instead of probing again (every
    /// probe launches a JVM). The fake tools log each invocation to
    /// `WATERUI_FAKE_LOG`.
    #[test]
    #[cfg(unix)]
    fn android_preview_probes_kotlinc_once() {
        use crate::android::ndk_version::ANDROID_NDK_VERSION;
        use crate::android::platform::{AndroidAbi, resolve_android_build_context};
        use crate::toolchain::testing::TestMachine;
        use std::ffi::OsString;

        // The NDK host tag the build context resolves on the unix hosts the
        // CLI supports (Apple support is ARM64-only).
        const NDK_HOST_TAG: &str = if cfg!(target_os = "macos") {
            "darwin-arm64"
        } else {
            "linux-x86_64"
        };
        const API_LEVEL: u32 = 35;

        let machine = TestMachine::new();
        let sdk = machine.install_android_sdk();
        machine.install_adb();
        machine.install_android_platform("android-36");
        machine.install_android_build_tools("36.0.0");
        machine.install_android_ndk(ANDROID_NDK_VERSION);
        // The build context requires the API-level compiler wrappers under
        // the host tag's `prebuilt/<tag>/bin`.
        for tool in ["clang", "clang++"] {
            machine.executable(
                Path::new("sdk/ndk")
                    .join(ANDROID_NDK_VERSION)
                    .join("toolchains/llvm/prebuilt")
                    .join(NDK_HOST_TAG)
                    .join("bin")
                    .join(format!("aarch64-linux-android{API_LEVEL}-{tool}")),
            );
        }
        machine.install("java");
        machine.install("kotlinc");
        machine.install("cmake");
        machine.install("rustup");
        machine.respond(
            "RUSTUP_ACTIVE_TOOLCHAIN",
            "stable-aarch64-unknown-fake (default)",
        );
        machine.respond(
            "RUSTUP_INSTALLED_TARGETS",
            "aarch64-linux-android\narmv7-linux-androideabi\ni686-linux-android\nx86_64-linux-android",
        );

        let fake_log = machine.root().join("tools.log");
        let host = machine.host([
            (OsString::from("ANDROID_SDK_ROOT"), sdk.into_os_string()),
            (
                OsString::from("WATERUI_FAKE_KOTLINC_VERSION"),
                OsString::from(crate::build_info::ANDROID_KOTLIN_VERSION),
            ),
            (
                OsString::from("WATERUI_FAKE_LOG"),
                fake_log.clone().into_os_string(),
            ),
        ]);

        smol::block_on(async {
            // The gate `water preview` runs, then the build-context
            // resolution the launcher's cargo build performs.
            let backends = default_preview_backends();
            let android_backend = ResolvedPreviewBackend::new(
                backends["hydrolysis"].clone(),
                TargetPlatform::Android,
            );
            let kotlin = check_toolchain_for_backend(&host, machine.root(), &android_backend)
                .await
                .expect("the fake host satisfies the Android preview toolchain")
                .expect("the Android preview check resolves a Kotlin toolchain");
            let abi = AndroidAbi::Arm64V8a;
            resolve_android_build_context(&host, abi, &abi.triple(), API_LEVEL, &kotlin)
                .await
                .expect("the fake host satisfies the Android build context");
        });

        let log = std::fs::read_to_string(&fake_log).expect("read the fake tool log");
        let kotlinc_runs = log
            .lines()
            .filter(|line| line.split_whitespace().next() == Some("kotlinc"))
            .count();
        assert_eq!(
            kotlinc_runs, 1,
            "the Android preview's toolchain resolution must probe kotlinc exactly once:\n{log}"
        );
    }

    #[test]
    fn hydrolysis_preview_theme_defaults_to_material3() {
        let backends = default_preview_backends();
        let hyd_macos =
            ResolvedPreviewBackend::new(backends["hydrolysis"].clone(), TargetPlatform::MacOS);
        let hyd_android =
            ResolvedPreviewBackend::new(backends["hydrolysis"].clone(), TargetPlatform::Android);
        let apple_ios =
            ResolvedPreviewBackend::new(backends["apple"].clone(), TargetPlatform::IOSSimulator);
        assert_eq!(
            resolve_hydrolysis_preview_theme(&hyd_macos, None).unwrap(),
            Some(HydrolysisPreviewTheme::Material3)
        );
        assert_eq!(
            resolve_hydrolysis_preview_theme(&hyd_android, None).unwrap(),
            Some(HydrolysisPreviewTheme::Material3)
        );
        assert_eq!(
            resolve_hydrolysis_preview_theme(&hyd_android, Some(CliHydrolysisPreviewTheme::Glass))
                .unwrap(),
            Some(HydrolysisPreviewTheme::Glass)
        );
        assert!(
            resolve_hydrolysis_preview_theme(
                &apple_ios,
                Some(CliHydrolysisPreviewTheme::Material3)
            )
            .is_err()
        );
    }

    #[test]
    fn parse_scale_defaults_and_rejects_invalid_values() {
        assert!((parse_scale(None).unwrap() - DEFAULT_PREVIEW_SCALE).abs() < f32::EPSILON);
        assert!((parse_scale(Some(3.0)).unwrap() - 3.0).abs() < f32::EPSILON);
        assert!(parse_scale(Some(0.0)).is_err());
        assert!(parse_scale(Some(-1.0)).is_err());
        assert!(parse_scale(Some(f32::NAN)).is_err());
    }

    #[test]
    fn parse_locale_normalizes_and_rejects_invalid_tags() {
        assert_eq!(parse_locale(None).unwrap(), None);
        assert_eq!(
            parse_locale(Some(" ja-JP ")).unwrap(),
            Some("ja-JP".to_string())
        );
        assert!(parse_locale(Some("")).is_err());
        assert!(parse_locale(Some("en US")).is_err());
    }

    #[test]
    fn parse_safe_area_supports_one_two_and_four_components() {
        assert_eq!(parse_safe_area(None).unwrap(), None);
        assert_eq!(
            parse_safe_area(Some("16")).unwrap(),
            Some(PreviewEdgeInsets::all(16.0))
        );
        assert_eq!(
            parse_safe_area(Some("44, 12")).unwrap(),
            Some(PreviewEdgeInsets::symmetric(44.0, 12.0))
        );
        assert_eq!(
            parse_safe_area(Some("59, 0, 34, 0")).unwrap(),
            Some(PreviewEdgeInsets::new(59.0, 0.0, 34.0, 0.0))
        );
        assert!(parse_safe_area(Some("")).is_err());
        assert!(parse_safe_area(Some("1,2,3")).is_err());
        assert!(parse_safe_area(Some("-4")).is_err());
    }
}
