//! In-process `AppKit` preview runner for `water preview --platform macos`.
//!
//! The view mounts in an [`AppleOffscreenSession`]: a scenario's input and
//! captures run on the session's timeline at the instants the scenario
//! names, so a capture shows the frame at its instant however long the
//! machine took to get there.

#[cfg(feature = "gpu_surface")]
use std::cell::Cell;
#[cfg(feature = "gpu_surface")]
use std::rc::Rc;
use std::time::{Duration, Instant};

use cocoa_ui::appkit::{ActivationPolicy, Application};
use cocoa_ui::bitmap::HdrRaster;
#[cfg(feature = "gpu_surface")]
use cocoa_ui::objc2_core_foundation::CFRunLoop;
use cocoa_ui::{ColorScheme, MainThreadMarker};
use waterui_backend_core::Environment;
#[cfg(feature = "inspector")]
use waterui_backend_core::inspector::{InspectorRuntime, install as install_inspector};
use waterui_backend_core::offscreen::{
    CapturedFrame, MountRequest, MountedSession as _, OffscreenMount as _,
};
use waterui_preview_protocol::run::{PreviewColorScheme, PreviewRunConfig};
use waterui_resources::ResourceContext;
use waterui_text::install_system_font_collection;

use crate::components::view_renderer::AppleOffscreenRenderer;
use crate::contract::KeepAlive;
use crate::dispatch::install as install_dispatch;
use crate::fonts::FontRegistrations;
#[cfg(feature = "gpu_surface")]
use crate::gpu_runtime::prepare as prepare_gpu;
use crate::locale::install as install_locale;
use crate::offscreen_session::AppleOffscreenSession;
use crate::preview::{ComposeFn, PreviewError, ViewFn, raster};
use crate::reduce_motion::install as install_reduce_motion;
use crate::resources::install_application;
use crate::startup::initialize_for_preview;
use crate::theme;

/// The preview's composed environment, the native state it keeps alive,
/// and the main thread it runs on.
struct Launched {
    env: Environment,
    _keepers: KeepAlive,
    mtm: MainThreadMarker,
}

impl Launched {
    /// Mounts `view` in a session shaped by `request`.
    fn mount(
        &self,
        view: ViewFn,
        request: MountRequest,
    ) -> Result<AppleOffscreenSession, PreviewError> {
        Ok(AppleOffscreenRenderer::new(self.mtm).mount(view, &self.env, request)?)
    }
}

const fn color_scheme(scheme: PreviewColorScheme) -> ColorScheme {
    match scheme {
        PreviewColorScheme::Light => ColorScheme::Light,
        PreviewColorScheme::Dark => ColorScheme::Dark,
    }
}

/// Prepares the process and its environment and composes the preview's
/// environment once the GPU runtime, if any, is installed.
///
/// The GPU runtime arrives on the main run loop; the run loop stops as soon
/// as it does, so the session the caller mounts drives the run loop itself
/// from the top of the main thread, outside any main-queue callout.
fn launch(
    compose: ComposeFn,
    resources: ResourceContext,
    color_scheme: Option<ColorScheme>,
) -> Result<Launched, PreviewError> {
    let mtm = MainThreadMarker::new().ok_or(PreviewError::NotMainThread)?;
    #[cfg(feature = "inspector")]
    let inspector = initialize_for_preview();
    #[cfg(not(feature = "inspector"))]
    initialize_for_preview();
    let mut keepers = KeepAlive::default();
    #[cfg_attr(
        not(feature = "gpu_surface"),
        expect(
            unused_mut,
            reason = "only the GPU runtime is installed into the prepared environment"
        )
    )]
    let mut env = prepare(
        mtm,
        resources,
        color_scheme,
        &mut keepers,
        #[cfg(feature = "inspector")]
        inspector,
    )?;
    #[cfg(feature = "gpu_surface")]
    {
        let ready = Rc::new(Cell::new(false));
        let signal = Rc::clone(&ready);
        // SAFETY: `env` outlives the run loop below, which returns only once
        // the installation stopped it.
        unsafe {
            prepare_gpu(&raw mut env, move || {
                signal.set(true);
                CFRunLoop::current()
                    .expect("the GPU runtime installs on the main thread's run loop")
                    .stop();
            });
        }
        CFRunLoop::run();
        if !ready.get() {
            return Err(PreviewError::RunLoopExited);
        }
    }
    Ok(Launched {
        env: compose(env),
        _keepers: keepers,
        mtm,
    })
}

pub(super) fn drive_hdr(
    compose: ComposeFn,
    view: ViewFn,
    resources: ResourceContext,
    request: MountRequest,
    scheme: Option<PreviewColorScheme>,
    content_deadline: Duration,
) -> Result<HdrRaster, PreviewError> {
    let launched = launch(compose, resources, scheme.map(color_scheme))?;
    let mut session = launched.mount(view, request)?;
    let at = Instant::now();
    session.await_content(at, content_deadline)?;
    match session.capture_at(at)?.frame {
        CapturedFrame::Hdr(frame) => Ok(raster(frame)),
        CapturedFrame::Sdr(_) => unreachable!("an HDR session captures HDR frames"),
    }
}

pub(super) fn drive(
    compose: ComposeFn,
    view: ViewFn,
    resources: ResourceContext,
    config: PreviewRunConfig,
) -> Result<(), PreviewError> {
    let load_started = Instant::now();
    let launched = launch(compose, resources, config.color_scheme().map(color_scheme))?;
    tracing::info!(
        phase = "load",
        elapsed_ms = load_started.elapsed().as_millis(),
        "Apple preview phase"
    );
    let request = waterui_preview_host::mount_request(&config);
    let content_deadline = config.content_deadline();
    let mode = config.into_mode();
    let mut session = launched.mount(view, request)?;
    Ok(waterui_preview_host::drive(
        &mut session,
        &mode,
        content_deadline,
    )?)
}

fn prepare(
    mtm: MainThreadMarker,
    resources: ResourceContext,
    color_scheme: Option<ColorScheme>,
    keepers: &mut KeepAlive,
    #[cfg(feature = "inspector")] inspector: Option<InspectorRuntime>,
) -> Result<Environment, PreviewError> {
    let mut env = Environment::new();
    #[cfg(feature = "inspector")]
    install_inspector(&mut env, inspector);
    install_system_font_collection(&mut env);
    let mut fonts = FontRegistrations::default();
    env.insert(resources);
    install_application(&mut env, &mut fonts);
    install_dispatch(&mut env);

    let application = Application::shared(mtm);
    if application.activation_policy() != ActivationPolicy::Prohibited
        && !application.set_activation_policy(ActivationPolicy::Prohibited)
    {
        return Err(PreviewError::ActivationPolicyRefused);
    }
    let initial = color_scheme.unwrap_or_else(|| application.color_scheme());
    let installed_theme = std::rc::Rc::new(theme::install(&mut env, initial));
    if color_scheme.is_none() {
        let appearance = application.observe_color_scheme({
            let installed_theme = std::rc::Rc::clone(&installed_theme);
            move |scheme| theme::refresh(&installed_theme, scheme)
        });
        keepers.keep(appearance);
    }
    keepers.keep(installed_theme);

    let locale = install_locale(&mut env, mtm);
    keepers.keep(locale);
    keepers.keep(install_reduce_motion(&mut env, mtm));
    crate::accessibility_announcer::install(&mut env);
    keepers.keep(fonts);
    Ok(env)
}
