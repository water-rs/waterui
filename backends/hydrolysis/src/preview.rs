//! The entry a generated Hydrolysis preview binary calls.

use std::rc::Rc;

use waterui_backend_core::offscreen::OffscreenMount as _;
use waterui_capture::view_renderer::RenderError;
use waterui_core::Environment;
use waterui_core::handler::ViewBuilder;
use waterui_preview_host::PreviewHostError;
use waterui_preview_protocol::run::PreviewRunConfig;

use crate::offscreen_session::HydrolysisSession;
use crate::view_renderer::HydrolysisOffscreenRenderer;
use crate::{CaptureFailure, FontFamilyResolution, RuntimeStyle, Style};

/// The mounted offscreen session a Hydrolysis preview binary drives.
pub type PreviewSession = HydrolysisSession;

/// Why a Hydrolysis preview run failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PreviewError {
    /// The session could not mount the view.
    #[error(transparent)]
    Mount(#[from] RenderError),
    /// The preview host failed to settle, capture or write the run.
    #[error(transparent)]
    Host(#[from] PreviewHostError<CaptureFailure>),
}

/// Mounts the tree `view` builds under `env` and runs `config` on it.
///
/// The session draws with the `RuntimeStyle` the application installed in
/// `env`, or with `style` when it installed none. A preview host is an
/// application, so an uninstalled named font family resolves as it does under
/// `water run`.
///
/// # Errors
/// [`PreviewError`] when the view cannot be mounted, or the run cannot settle,
/// capture or write its output.
pub fn run(
    env: Environment,
    style: impl Style,
    view: impl ViewBuilder,
    config: &PreviewRunConfig,
) -> Result<(), PreviewError> {
    run_session(env, style, view, config, |mut session, config| {
        waterui_preview_host::drive(&mut session, config.mode(), config.content_deadline())
    })
}

/// Mounts the tree `view` builds under `env` and hands the live
/// [`PreviewSession`] to `drive`.
///
/// # Errors
/// [`PreviewError`] when the view cannot be mounted or `drive` fails.
pub fn run_session(
    mut env: Environment,
    style: impl Style,
    view: impl ViewBuilder,
    config: &PreviewRunConfig,
    drive: impl FnOnce(
        PreviewSession,
        &PreviewRunConfig,
    ) -> Result<(), PreviewHostError<CaptureFailure>>,
) -> Result<(), PreviewError> {
    let style: Rc<dyn Style> = Rc::new(style);
    if env.get::<RuntimeStyle>().is_none() {
        env.insert(RuntimeStyle::from_rc(Rc::clone(&style)));
    }
    let renderer = HydrolysisOffscreenRenderer::new(style, FontFamilyResolution::Lenient);
    let session = renderer.mount(view, &env, waterui_preview_host::mount_request(config))?;
    Ok(drive(session, config)?)
}
