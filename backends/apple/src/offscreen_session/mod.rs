//! [`OffscreenSession`] for the Apple backend on `AppKit`.
//!
//! A session mounts a view in a never-ordered capture window and owns that
//! window's timeline: the host's root layer runs at `speed = 0` with its
//! `timeOffset` set to the pumped instant, and the window carries a
//! [`VirtualTimeline`] its frame clocks tick from, so every pump samples
//! Core Animation and the frame clocks at the instant asked for. Semantics
//! come from the window's `NSAccessibility` hierarchy, what `VoiceOver`
//! reads.

#[cfg(target_os = "macos")]
mod accessibility;
#[cfg(target_os = "ios")]
#[path = "uikit_accessibility.rs"]
mod accessibility;
mod animations;
mod host;
#[cfg(target_os = "macos")]
mod input;
#[cfg(target_os = "ios")]
#[path = "uikit_input.rs"]
mod input;
mod run_loop;
mod semantics;

use alloc::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use accesskit::ActionRequest;
use cocoa_ui::Retained;
use cocoa_ui::display_link::VirtualTimeline;
#[cfg(target_os = "macos")]
use cocoa_ui::objc2_app_kit::NSWindow as Window;
#[cfg(target_os = "ios")]
use cocoa_ui::objc2_ui_kit::UIWindow as Window;
use objc2_quartz_core::CALayer;
use objc2_quartz_core::CAMediaTiming as _;
use waterui_backend_core::Environment;
use waterui_backend_core::input::InputEvent;
use waterui_backend_core::offscreen::{
    Capture, CaptureColor, CapturedFrame, FrameAlpha, MountRequest, MountedSession, OffscreenMount,
    OffscreenSession, PumpOutcome,
};
use waterui_capture::ContentLedger;
use waterui_capture::content_ledger::ContentError;
use waterui_capture::view_renderer::RenderError;
use waterui_core::env::With;
use waterui_core::handler::ViewBuilder;
use waterui_core::layout::Size;

#[cfg(not(any(
    all(feature = "gpu_surface", macos_drive_capture),
    render_server_capture
)))]
pub use host::HdrCaptureUnavailable;
pub use host::{CaptureFailure, OffscreenHost, ScaleUnavailable, SessionHost};

use crate::components::view_renderer::{
    AppleOffscreenRenderer, CaptureHost, apply_env_color_scheme, lay_out,
};

/// A view mounted in a [`SessionHost`] and driven one frame at a time.
pub struct AppleOffscreenSession<H: SessionHost = OffscreenHost> {
    host: H,
    ledger: ContentLedger,
    timeline: VirtualTimeline,
    size: Size,
    color: CaptureColor,
    /// The first pump's instant and the media time it maps to.
    epoch: Option<(Instant, f64)>,
    input: VecDeque<InputEvent>,
    pointer: input::PointerState,
    redraw: bool,
    elements: semantics::Elements,
}

impl<H: SessionHost> core::fmt::Debug for AppleOffscreenSession<H> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AppleOffscreenSession")
            .field("size", &self.size)
            .field("color", &self.color)
            .finish_non_exhaustive()
    }
}

/// Takes over the timeline of `window`, which shows `root`, and lays `root`
/// out at `size` under `env`'s appearance: the steps every host shares
/// between attaching the view and the first pump.
pub(crate) fn prepare(
    window: &Window,
    root: &cocoa_ui::PlatformView,
    env: &Environment,
    size: Size,
    hdr: bool,
    mtm: cocoa_ui::MainThreadMarker,
) -> VirtualTimeline {
    let timeline = VirtualTimeline::install(mtm, window);
    if let Some(layer) = content_layer(window) {
        layer.setSpeed(0.0);
        layer.setTimeOffset(0.0);
    }
    apply_env_color_scheme(root, env);
    if hdr {
        cocoa_ui::core_animation::without_animation(|| {
            cocoa_ui::dynamic_range::apply_to_view(
                cocoa_ui::dynamic_range::DynamicRange::High,
                root,
            );
        });
    }
    lay_out(root, size);
    timeline
}

impl<H: SessionHost> AppleOffscreenSession<H> {
    /// The session over `host`, whose view `prepare` readied and whose owed
    /// content `ledger` tracks.
    pub(crate) fn new(
        host: H,
        ledger: ContentLedger,
        timeline: VirtualTimeline,
        size: Size,
        color: CaptureColor,
    ) -> Self {
        Self {
            host,
            ledger,
            timeline,
            size,
            color,
            epoch: None,
            input: VecDeque::new(),
            pointer: input::PointerState::new(),
            redraw: false,
            elements: semantics::Elements::new(),
        }
    }

    /// The host the view is mounted in.
    pub const fn host(&self) -> &H {
        &self.host
    }
}

impl OffscreenMount for AppleOffscreenRenderer {
    type Session = AppleOffscreenSession;

    /// Mounts the tree `content` builds under `env` in an offscreen window
    /// shaped by `request` and returns the session driving it.
    ///
    /// # Errors
    /// [`RenderError`] when the capture window cannot be created, when this
    /// build has no HDR capture and `request` asks for one, or with
    /// [`ScaleUnavailable`] when the window cannot rasterize at the requested
    /// scale — a `UIWindow` takes its screen's.
    ///
    /// # Panics
    /// If the capture host attaches the leaf without a window, which the host
    /// never does.
    fn mount(
        &self,
        content: impl ViewBuilder,
        env: &Environment,
        request: MountRequest,
    ) -> Result<AppleOffscreenSession, RenderError> {
        let (size, hdr) = (request.size(), request.hdr());
        #[cfg(target_os = "ios")]
        if request.color() == CaptureColor::SdrDisplayP3 {
            return Err(RenderError::Capture(Box::new(host::DisplayP3Unavailable)));
        }
        #[cfg(not(any(
            all(feature = "gpu_surface", macos_drive_capture),
            render_server_capture
        )))]
        if hdr {
            return Err(RenderError::Capture(Box::new(HdrCaptureUnavailable)));
        }
        let mtm = self.main_thread();
        let ledger = ContentLedger::new();
        let leaf = crate::dispatch::render(With::new(content.build(), ledger.clone()), env, mtm);
        let points = cocoa_ui::Size::new(f64::from(size.width), f64::from(size.height));
        let platform_view = leaf.view();
        cocoa_ui::view::set_frame(
            platform_view,
            cocoa_ui::Rect::new(0.0, 0.0, points.width, points.height),
        );
        let capture_host =
            CaptureHost::attach(platform_view, points, Some(f64::from(request.scale())), mtm)?;
        let realized = cocoa_ui::view::backing_scale_factor(platform_view);
        if (realized - f64::from(request.scale())).abs() > f64::EPSILON {
            return Err(RenderError::Capture(Box::new(ScaleUnavailable {
                requested: request.scale(),
                realized,
            })));
        }
        let window = cocoa_ui::view::window(platform_view)
            .expect("the capture host attaches the leaf to a window");
        #[cfg(target_os = "ios")]
        let controllers =
            crate::components::view_renderer::AdoptedControllers::adopt(platform_view);
        let timeline = prepare(&window, platform_view, env, size, hdr, mtm);
        #[cfg(feature = "gpu_surface")]
        let drive = crate::capture_image::CaptureDrive::begin(platform_view, env, mtm);
        let host = OffscreenHost {
            leaf,
            window,
            #[cfg(feature = "gpu_surface")]
            drive,
            #[cfg(target_os = "ios")]
            _controllers: controllers,
            _host: capture_host,
        };
        Ok(AppleOffscreenSession::new(
            host,
            ledger,
            timeline,
            size,
            request.color(),
        ))
    }
}

/// The layer whose timing the session drives: everything the window shows
/// renders under it.
#[cfg(target_os = "macos")]
fn content_layer(window: &Window) -> Option<Retained<CALayer>> {
    window.contentView().and_then(|content| content.layer())
}

/// See the `AppKit` `content_layer`.
#[cfg(target_os = "ios")]
#[expect(
    clippy::unnecessary_wraps,
    reason = "an AppKit window may have no layer-backed content view"
)]
fn content_layer(window: &Window) -> Option<Retained<CALayer>> {
    Some(window.layer())
}

impl<H: SessionHost> AppleOffscreenSession<H> {
    /// [`OffscreenSession::pump_at`], reporting a failed capture instead of
    /// panicking on it.
    ///
    /// # Errors
    /// The host's failure when `capture` asks for a frame it could not read
    /// back.
    pub(crate) fn pump(
        &mut self,
        at: Instant,
        capture: bool,
    ) -> Result<PumpOutcome<Duration>, H::Failure> {
        self.pump_inner(at, capture, true)
    }

    /// Pumps the session for an image-only preview capture without walking the
    /// platform accessibility tree, since image-only captures never inspect
    /// `tree_update` or `ui_focus`.
    ///
    /// # Errors
    /// The host's failure when `capture` asks for a frame it could not read
    /// back.
    pub(crate) fn pump_visual(
        &mut self,
        at: Instant,
        capture: bool,
    ) -> Result<PumpOutcome<Duration>, H::Failure> {
        self.pump_inner(at, capture, false)
    }

    fn pump_inner(
        &mut self,
        at: Instant,
        capture: bool,
        collect_semantics: bool,
    ) -> Result<PumpOutcome<Duration>, H::Failure> {
        let started = Instant::now();
        let first_pump = self.epoch.is_none();
        let (epoch, media_base) = *self
            .epoch
            .get_or_insert_with(|| (at, objc2_quartz_core::CACurrentMediaTime()));
        let offset = at.saturating_duration_since(epoch).as_secs_f64();
        let window = self.host.window();
        let view = self.host.root();
        let had_input = !self.input.is_empty();
        for event in core::mem::take(&mut self.input) {
            input::deliver(window, view, &mut self.pointer, event, offset);
        }
        if let Some(layer) = content_layer(window) {
            layer.setTimeOffset(offset);
        }
        self.timeline.tick(media_base + offset);
        run_loop::drain();
        let had_redraw = core::mem::take(&mut self.redraw);
        if had_redraw {
            #[cfg(target_os = "macos")]
            view.setNeedsDisplay(true);
            #[cfg(target_os = "ios")]
            view.setNeedsDisplay();
        }
        cocoa_ui::view::layout_immediately(view);
        cocoa_ui::view::display_immediately(view);
        cocoa_ui::core_animation::flush_transaction();
        let (frame, hdr_frame) = match (capture, self.color) {
            (false, _) => (None, None),
            (true, CaptureColor::HdrDisplayP3) => (None, Some(self.host.capture_hdr()?)),
            (true, color) => (Some(self.host.capture_sdr(color)?), None),
        };
        let (tree_update, ui_focus) = if collect_semantics {
            let snapshot = accessibility::snapshot(window, view);
            self.elements = snapshot.elements;
            (Some(snapshot.update), snapshot.focus)
        } else {
            (None, None)
        };
        Ok(PumpOutcome {
            rebuilt: first_pump || had_input || had_redraw,
            profile: started.elapsed(),
            tree_update,
            content_types: BTreeMap::new(),
            frame,
            hdr_frame,
            device_lost: false,
            ui_focus,
        })
    }
}

impl<H: SessionHost> AppleOffscreenSession<H> {
    /// Whether no input, redraw, frame-clock tick or owed content is pending.
    fn is_quiet(&self) -> bool {
        self.input.is_empty()
            && !self.redraw
            && !self.timeline.has_running_clocks()
            && self.ledger.outstanding().is_empty()
    }

    /// The Core Animation animations still running under the host.
    fn in_flight(&self) -> animations::InFlight {
        content_layer(self.host.window()).map_or_default(|layer| animations::in_flight(&layer))
    }
}

impl<H: SessionHost> OffscreenSession for AppleOffscreenSession<H> {
    type Profile = Duration;

    fn pump_at(&mut self, at: Instant, capture: bool) -> PumpOutcome<Duration> {
        self.pump(at, capture).unwrap_or_else(|failure| {
            panic!("the Apple offscreen session failed to capture its frame: {failure}")
        })
    }

    fn is_settled(&self) -> bool {
        let in_flight = self.in_flight();
        self.is_quiet() && !in_flight.finite && !in_flight.perpetual
    }

    fn is_settled_except_perpetual(&self) -> bool {
        self.is_quiet() && !self.in_flight().finite
    }

    fn has_pending_semantic_update(&self) -> bool {
        !self.input.is_empty()
    }

    fn perform_accessibility_action(&mut self, request: ActionRequest) -> bool {
        accessibility::perform(&self.elements, &request)
    }

    fn push_input_event(&mut self, event: InputEvent) {
        self.input.push_back(event);
    }

    fn request_redraw(&mut self) {
        self.redraw = true;
    }

    fn clear_ui_focus(&mut self) -> bool {
        input::clear_focus(self.host.window())
    }

    fn wait_for_local_work(&self, timeout: Duration) -> bool {
        run_loop::wait(timeout)
    }
}

impl<H: SessionHost<Failure: 'static>> MountedSession for AppleOffscreenSession<H> {
    type Failure = H::Failure;

    fn frame_alpha(&self) -> FrameAlpha {
        FrameAlpha::Premultiplied
    }

    /// Lays the tree out at `at`, then waits up to `deadline` for the content
    /// the mounted views owe — a decoded photo, a loaded font — draining
    /// layout, display and the Core Animation transaction between polls.
    fn await_content(&mut self, at: Instant, deadline: Duration) -> Result<(), ContentError> {
        let _ = self.pump_visual(at, false);
        run_loop::block_on(crate::content::await_content_with(
            &self.ledger,
            self.host.root(),
            deadline,
            || self.host.on_content_drain(),
        ))
    }

    /// Every Apple readback is premultiplied.
    fn capture_at(&mut self, at: Instant) -> Result<Capture, H::Failure> {
        let outcome = self.pump_visual(at, true)?;
        let frame = match (outcome.frame, outcome.hdr_frame) {
            (_, Some(hdr)) => CapturedFrame::Hdr(hdr),
            (Some(sdr), None) => CapturedFrame::Sdr(sdr),
            (None, None) => unreachable!("a capture pump returns its frame"),
        };
        Ok(Capture {
            frame,
            alpha: FrameAlpha::Premultiplied,
        })
    }
}
