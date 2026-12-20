//! Preview system for rendering and capturing `WaterUI` views.
//!
//! This module provides infrastructure for the `water preview` command:
//!
//! - `apple`: the in-process Apple preview binary (`AppKit` on macOS,
//!   headless `UIKit` on `aarch64-apple-ios-sim` for `--platform ios`)
//! - `ios_sim`: headless iOS Simulator preview host and helper cache
//! - `hydrolysis`: the desktop Hydrolysis preview binary, and
//!   `hydrolysis_android`: the Android preview host's instrumentation
//! - [`protocol`]: the `waterui_preview_*` export symbol naming
//! - `run`: the `WATERUI_PREVIEW_RUN_CONFIG` channel every generated
//!   preview binary reads
//! - [`request`]: Preview argument resolution shared by `water preview` and
//!   the `water mcp` `preview` tool

pub(crate) mod apple;
pub mod gallery;
pub(crate) mod generic;
pub(crate) mod hydrolysis;
pub(crate) mod hydrolysis_android;
pub(crate) mod ios_sim;
pub mod protocol;
pub mod request;
pub(crate) mod run;
pub mod video;

use std::path::{Path, PathBuf};

use askama::Template;
use eyre::{Result, bail};

pub use apple::{
    ApplePreviewBinary, ApplePreviewRenderOptions, ApplePreviewRequest, build_preview_with_apple,
    discover_apple_previews, prepare_apple_batch_preview, render_preview_with_apple,
    test_preview_with_apple,
};
pub use gallery::{
    BatchGalleryOptions, BatchGalleryOutcome, DEFAULT_BATCH_CASE_TIMEOUT, PreparedBatchPreview,
    ReferenceFlipLimits, render_gallery_batch,
};
pub use generic::{
    GenericPreviewRequest, discover_generic_previews, prepare_generic_batch_preview,
    render_preview_with_generic, test_preview_with_generic,
};
pub use hydrolysis::{
    HydrolysisPreviewRequest, HydrolysisPreviewTheme, discover_hydrolysis_previews,
    prepare_hydrolysis_batch_preview, render_preview_with_hydrolysis, test_preview_with_hydrolysis,
};

pub use request::{
    CliHydrolysisPreviewTheme, CliPreviewBackend, CliPreviewColorScheme, CliPreviewPlatform,
    PreviewColorScheme, PreviewEdgeInsets, PreviewRequest, PreviewTarget,
};
pub use video::{DEFAULT_VIDEO_FPS, HardwareVideoEncoder, encode_raw_frame_stream_to_mp4};
pub use waterui_preview_protocol::run::{
    ScenarioEvent as PreviewScenarioEvent, ScenarioEventKind as PreviewEventKind,
    ScenarioPointerButton as PreviewPointerButton,
};

/// Video recording output options (`--video` and `--fps`) shared by
/// `water preview --scenario` and `water preview test`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewVideoOptions {
    /// Destination `.mp4` path.
    output_path: PathBuf,
    /// Fixed sampling frame rate in frames per second (strictly positive).
    fps: u32,
}

impl PreviewVideoOptions {
    /// Validates and constructs video output options (`fps` defaults to [`DEFAULT_VIDEO_FPS`]).
    ///
    /// # Errors
    ///
    /// Returns an error if `fps` is zero.
    pub fn new(output_path: PathBuf, fps: u32) -> Result<Self> {
        if fps == 0 {
            bail!("`--fps` must be greater than zero.");
        }
        Ok(Self { output_path, fps })
    }

    /// Destination `.mp4` path.
    #[must_use]
    pub fn output_path(&self) -> &Path {
        &self.output_path
    }

    /// Fixed sampling frame rate in frames per second.
    #[must_use]
    pub const fn fps(&self) -> u32 {
        self.fps
    }
}

/// Interactive capture scenario shared by Hydrolysis and Apple previews.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewScenario {
    /// Capture timestamps in milliseconds from scenario start for PNG frames.
    captures_ms: Vec<u64>,
    /// Input events sorted by timestamp.
    events: Vec<PreviewScenarioEvent>,
    /// Directory receiving `frame-XXXXms.png` captures, when PNG output is requested.
    output_dir: Option<PathBuf>,
    /// Optional explicit timeline duration in milliseconds for video recording.
    duration_ms: Option<u64>,
    /// Optional hardware-encoded MP4 output configuration.
    video: Option<PreviewVideoOptions>,
}

impl PreviewScenario {
    /// Constructs a scenario replaying `events` and producing PNG frames in
    /// `output_dir` and/or a hardware-encoded MP4 video via `video`.
    #[must_use]
    pub const fn new(
        captures_ms: Vec<u64>,
        events: Vec<PreviewScenarioEvent>,
        output_dir: Option<PathBuf>,
        duration_ms: Option<u64>,
        video: Option<PreviewVideoOptions>,
    ) -> Self {
        Self {
            captures_ms,
            events,
            output_dir,
            duration_ms,
            video,
        }
    }

    /// Capture timestamps in milliseconds from scenario start.
    #[must_use]
    pub fn captures_ms(&self) -> &[u64] {
        &self.captures_ms
    }

    /// Input events sorted by timestamp.
    #[must_use]
    pub fn events(&self) -> &[PreviewScenarioEvent] {
        &self.events
    }

    /// Directory where PNG frames are written, if requested.
    #[must_use]
    pub fn output_dir(&self) -> Option<&Path> {
        self.output_dir.as_deref()
    }

    /// Explicit scenario duration in milliseconds for video recording, if set.
    #[must_use]
    pub const fn duration_ms(&self) -> Option<u64> {
        self.duration_ms
    }

    /// Hardware-encoded MP4 output options, if video recording is requested.
    #[must_use]
    pub const fn video(&self) -> Option<&PreviewVideoOptions> {
        self.video.as_ref()
    }
}

/// Environment variable naming which `#[preview]` export symbol a batch
/// preview binary should mount for the current invocation.
pub const PREVIEW_SYMBOL_ENV: &str = "WATERUI_PREVIEW_SYMBOL";

/// Source used to produce a preview view — an existing `#[preview]` export,
/// an inline `WaterUI` expression, or a batch of discovered `#[preview]`
/// exports selected per invocation via [`PREVIEW_SYMBOL_ENV`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PreviewSource<'a> {
    /// Existing `#[preview]` export symbol.
    Symbol(&'a str),
    /// Inline Rust expression returning `impl View`.
    Expression(&'a str),
    /// Multiple discovered `#[preview]` export symbols compiled into one binary.
    Batch(&'a [String]),
}

/// One extern binding entry inside a batch `preview_target.rs`.
pub(crate) struct BatchPreviewBinding {
    symbol: String,
    extern_fn_name: String,
}

/// Resolves the logical `(width, height)` frame to render at.
///
/// When the caller did not pass an explicit `--frame` override and `source`
/// names a `#[preview]` symbol whose `.wmeta` record declares a
/// `#[preview(width = ..., height = ...)]` frame size, that declared frame
/// size wins over the default fallback `(width, height)`.
pub(crate) fn effective_preview_frame(
    symbols: &crate::artifact_symbols::ArtifactSymbols,
    source: PreviewSource<'_>,
    explicit_frame: bool,
    width: f32,
    height: f32,
) -> Result<(f32, f32)> {
    if explicit_frame {
        return Ok((width, height));
    }
    let PreviewSource::Symbol(symbol) = source else {
        return Ok((width, height));
    };
    let records = symbols.preview_records()?;
    if let Some(frame) = records
        .iter()
        .find(|record| record.symbol() == symbol)
        .and_then(waterui_meta::PreviewMeta::frame_size)
    {
        return Ok(frame);
    }
    Ok((width, height))
}

/// The `preview_target.rs` template every generated preview binary's
/// target module renders from. The Apple preview package's module and the
/// Hydrolysis backend's preview bindings differ only in the extern symbol
/// symbol-mode loads through and in the Hydrolysis-only runtime helpers —
/// `preview_style`, `app_environment` and the semantic automation body —
/// which the Apple render leaves unset.
#[derive(Template)]
#[template(path = "src/templates/preview_target.rs.tpl", escape = "none")]
pub(crate) struct PreviewTargetTemplate<'a> {
    backend_label: &'a str,
    extern_fn_name: &'a str,
    expression_mode: bool,
    batch_mode: bool,
    batch_entries: Vec<BatchPreviewBinding>,
    preview_symbol: &'a str,
    preview_expression: &'a str,
    crate_name_ident: &'a str,
    has_app: bool,
    preview_theme_style: Option<&'a str>,
    semantic_automation_body: Option<&'a str>,
}

impl<'a> PreviewTargetTemplate<'a> {
    /// Preview target module for a standalone preview binary (`apple`, `gtk4`,
    /// `winui`, `tui`, or any metadata-declared backend).
    pub(crate) fn standalone(
        backend_label: &'a str,
        source: PreviewSource<'a>,
        crate_name_ident: &'a str,
        has_app: bool,
        automation_body: Option<&'a str>,
    ) -> Self {
        Self::new(
            backend_label,
            "waterui_preview_entry",
            source,
            crate_name_ident,
            has_app,
            None,
            automation_body,
        )
    }

    /// The Hydrolysis backend's preview bindings — `preview_symbol.rs`, or
    /// `preview_test.rs` when `automation_body` runs a semantic test.
    pub(crate) fn hydrolysis(
        source: PreviewSource<'a>,
        crate_name_ident: &'a str,
        has_app: bool,
        theme_style: &'a str,
        automation_body: Option<&'a str>,
    ) -> Self {
        Self::new(
            "Hydrolysis",
            "waterui_hydrolysis_preview_entry",
            source,
            crate_name_ident,
            has_app,
            Some(theme_style),
            automation_body,
        )
    }

    fn new(
        backend_label: &'a str,
        extern_fn_name: &'a str,
        source: PreviewSource<'a>,
        crate_name_ident: &'a str,
        has_app: bool,
        preview_theme_style: Option<&'a str>,
        semantic_automation_body: Option<&'a str>,
    ) -> Self {
        let (expression_mode, batch_mode, batch_entries, preview_symbol, preview_expression) =
            match source {
                PreviewSource::Symbol(symbol) => (false, false, Vec::new(), symbol, ""),
                PreviewSource::Expression(expression) => (true, false, Vec::new(), "", expression),
                PreviewSource::Batch(symbols) => {
                    let entries = symbols
                        .iter()
                        .enumerate()
                        .map(|(index, symbol)| BatchPreviewBinding {
                            symbol: symbol.clone(),
                            extern_fn_name: format!("{extern_fn_name}_{index}"),
                        })
                        .collect();
                    (false, true, entries, "", "")
                }
            };
        Self {
            backend_label,
            extern_fn_name,
            expression_mode,
            batch_mode,
            batch_entries,
            preview_symbol,
            preview_expression,
            crate_name_ident,
            has_app,
            preview_theme_style,
            semantic_automation_body,
        }
    }
}

#[cfg(test)]
mod tests {
    use askama::Template as _;

    use super::{PreviewSource, PreviewTargetTemplate};

    #[test]
    fn semantic_preview_target_template_is_generic_over_offscreen_session() {
        let rendered = PreviewTargetTemplate::standalone(
            "Apple",
            PreviewSource::Symbol("waterui_preview_demo"),
            "demo_app",
            true,
            Some("let _ = app.snapshot();"),
        )
        .render()
        .expect("render semantic preview target template");
        assert!(
            rendered.contains("fn run_semantic_automation<S: waterui_testing::OffscreenSession>")
        );
        assert!(rendered.contains("app: &mut waterui_testing::SemanticApp<S>"));
        assert!(!rendered.contains("RawFrameStreamWriter"));
    }

    #[test]
    fn hydrolysis_preview_target_template_extracts_env_via_into_parts() {
        let rendered = PreviewTargetTemplate::hydrolysis(
            PreviewSource::Symbol("waterui_preview_demo"),
            "demo_app",
            true,
            "hydrolysis_m3::Material3::defaults()",
            None,
        )
        .render()
        .expect("render hydrolysis preview target template");
        assert!(rendered.contains("demo_app::app(env).into_parts().into_env()"));
        assert!(!rendered.contains("demo_app::app(env).env"));

        let batch_symbols = vec![
            "waterui_preview_demo::first".to_string(),
            "waterui_preview_demo::second".to_string(),
        ];
        let batch = PreviewTargetTemplate::hydrolysis(
            PreviewSource::Batch(&batch_symbols),
            "demo_lib",
            false,
            "hydrolysis_m3::Material3::defaults()",
            None,
        )
        .render()
        .expect("render batch preview target template");
        assert!(batch.contains("WATERUI_PREVIEW_SYMBOL"));
        assert!(batch.contains("waterui_preview_demo::first"));
        assert!(batch.contains("waterui_preview_demo::second"));
        assert!(!batch.contains("demo_lib::app("));
    }
}
