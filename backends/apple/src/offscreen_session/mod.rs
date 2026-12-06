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
#[cfg(target_os = "macos")]
mod input;
#[cfg(target_os = "ios")]
#[path = "uikit_input.rs"]
mod input;
mod run_loop;
mod semantics;

use alloc::collections::{BTreeMap, VecDeque};
#[cfg(feature = "gpu_surface")]
use alloc::rc::Rc;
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
use waterui_backend_core::input::InputEvent;
#[cfg(any(
    all(feature = "gpu_surface", macos_drive_capture),
    render_server_capture
))]
use waterui_backend_core::offscreen::HdrFrame;
use waterui_backend_core::offscreen::{OffscreenSession, PumpOutcome};
use waterui_backend_core::{Environment, View};
use waterui_capture::ContentLedger;
use waterui_capture::view_renderer::{RenderError, RenderResult};
use waterui_core::env::With;
use waterui_core::layout::Size;

use crate::components::view_renderer::{
    AppleOffscreenRenderer, CaptureHost, apply_env_color_scheme, lay_out,
};
use crate::contract::NativeLeaf;

/// A view mounted offscreen on `AppKit` and driven one frame at a time.
pub struct AppleOffscreenSession {
    leaf: NativeLeaf,
    window: Retained<Window>,
    #[cfg(feature = "gpu_surface")]
    drive: Rc<crate::capture_image::CaptureDrive>,
    #[cfg(target_os = "ios")]
    _controllers: crate::components::view_renderer::AdoptedControllers,
    _host: CaptureHost,
    ledger: ContentLedger,
    timeline: VirtualTimeline,
    size: Size,
    hdr: bool,
    /// The first pump's instant and the media time it maps to.
    epoch: Option<(Instant, f64)>,
    input: VecDeque<InputEvent>,
    pointer: input::PointerState,
    redraw: bool,
    elements: semantics::Elements,
}

impl core::fmt::Debug for AppleOffscreenSession {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AppleOffscreenSession")
            .field("size", &self.size)
            .field("hdr", &self.hdr)
            .finish_non_exhaustive()
    }
}

impl AppleOffscreenRenderer {
    /// Mounts `view` under `env` in an offscreen window `size` points large
    /// and returns the session driving it. `hdr` makes captures high dynamic
    /// range.
    ///
    /// # Errors
    /// [`RenderError`] when the capture window cannot be created.
    ///
    /// # Panics
    /// If the capture host attaches the leaf without a window, which the host
    /// never does.
    pub fn mount<V: View>(
        &self,
        view: V,
        env: &Environment,
        size: Size,
        hdr: bool,
    ) -> Result<AppleOffscreenSession, RenderError> {
        #[cfg(not(any(
            all(feature = "gpu_surface", macos_drive_capture),
            render_server_capture
        )))]
        if hdr {
            return Err(RenderError::Capture(Box::new(HdrCaptureUnavailable)));
        }
        let mtm = self.main_thread();
        let ledger = ContentLedger::new();
        let leaf = crate::dispatch::render(With::new(view, ledger.clone()), env, mtm);
        let points = cocoa_ui::Size::new(f64::from(size.width), f64::from(size.height));
        let platform_view = leaf.view();
        cocoa_ui::view::set_frame(
            platform_view,
            cocoa_ui::Rect::new(0.0, 0.0, points.width, points.height),
        );
        let host = CaptureHost::attach(platform_view, points, mtm)?;
        let window = cocoa_ui::view::window(platform_view)
            .expect("the capture host attaches the leaf to a window");
        let timeline = VirtualTimeline::install(mtm, &window);
        #[cfg(target_os = "ios")]
        let controllers =
            crate::components::view_renderer::AdoptedControllers::adopt(platform_view);
        if let Some(layer) = content_layer(&window) {
            layer.setSpeed(0.0);
            layer.setTimeOffset(0.0);
        }
        apply_env_color_scheme(platform_view, env);
        if hdr {
            cocoa_ui::core_animation::without_animation(|| {
                cocoa_ui::dynamic_range::apply_to_view(
                    cocoa_ui::dynamic_range::DynamicRange::High,
                    platform_view,
                );
            });
        }
        lay_out(platform_view, size);
        #[cfg(feature = "gpu_surface")]
        let drive = crate::capture_image::CaptureDrive::begin(platform_view, env, mtm);
        Ok(AppleOffscreenSession {
            leaf,
            window,
            #[cfg(feature = "gpu_surface")]
            drive,
            #[cfg(target_os = "ios")]
            _controllers: controllers,
            _host: host,
            ledger,
            timeline,
            size,
            hdr,
            epoch: None,
            input: VecDeque::new(),
            pointer: input::PointerState::new(),
            redraw: false,
            elements: semantics::Elements::new(),
        })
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

/// Why a session capture failed: the capture drive's failure with
/// `gpu_surface`, the bitmap readback's without it.
#[cfg(feature = "gpu_surface")]
pub type CaptureFailure = crate::capture_image::CaptureFailure;
/// See the `gpu_surface` alias.
#[cfg(not(feature = "gpu_surface"))]
pub type CaptureFailure = crate::capture::CaptureError;

/// An HDR session asked of a build that has neither the macOS GPU capture
/// drive (`gpu_surface`) nor the render-server capture an HDR readback
/// needs.
#[cfg(not(any(
    all(feature = "gpu_surface", macos_drive_capture),
    render_server_capture
)))]
#[derive(Debug, thiserror::Error)]
#[error("this build of waterui-apple has no HDR capture for its offscreen session")]
pub struct HdrCaptureUnavailable;

impl AppleOffscreenSession {
    /// Whether the mounted tree holds a GPU surface, which only the capture
    /// drive composites.
    #[cfg(all(feature = "gpu_surface", render_server_capture))]
    fn has_capturable(&self) -> bool {
        let mut has_capturable = false;
        cocoa_ui::capture::collect_capturables(self.leaf.view(), &mut |_| has_capturable = true);
        has_capturable
    }

    /// The frame `pump_at` returns: the same readback as
    /// [`AppleOffscreenRenderer`]'s `render_to_rgba`.
    fn capture_sdr(&self) -> Result<RenderResult, CaptureFailure> {
        #[cfg(all(feature = "gpu_surface", render_server_capture))]
        if !self.has_capturable() {
            return run_loop::block_on(crate::capture::capture_presented(self.leaf.view()))
                .map_err(CaptureFailure::NativeCapture);
        }
        #[cfg(feature = "gpu_surface")]
        return run_loop::block_on(self.drive.capture_rgba())
            .map(|captured| RenderResult::new(captured.pixels, captured.width, captured.height));
        #[cfg(not(feature = "gpu_surface"))]
        return run_loop::block_on(crate::capture::capture_presented(self.leaf.view()));
    }

    /// The current frame in Display P3, what `water preview` encodes.
    ///
    /// # Errors
    /// [`CaptureFailure`] when the frame cannot be read back.
    #[cfg(all(feature = "preview", target_os = "macos"))]
    pub(crate) fn capture_display_p3(&self) -> Result<RenderResult, CaptureFailure> {
        #[cfg(all(feature = "gpu_surface", render_server_capture))]
        if !self.has_capturable() {
            return run_loop::block_on(crate::capture::capture_presented(self.leaf.view()))
                .map_err(CaptureFailure::NativeCapture);
        }
        #[cfg(feature = "gpu_surface")]
        return run_loop::block_on(self.drive.capture_display_p3_rgba())
            .map(|captured| RenderResult::new(captured.pixels, captured.width, captured.height));
        #[cfg(not(feature = "gpu_surface"))]
        return run_loop::block_on(crate::capture::capture_presented(self.leaf.view()));
    }

    #[cfg(any(
        all(feature = "gpu_surface", macos_drive_capture),
        render_server_capture
    ))]
    fn capture_hdr(&self) -> Result<HdrFrame, CaptureFailure> {
        #[cfg(all(feature = "gpu_surface", macos_drive_capture, render_server_capture))]
        let raster = if self.has_capturable() {
            run_loop::block_on(self.drive.capture_hdr())?
        } else {
            run_loop::block_on(crate::capture::capture_presented_hdr(self.leaf.view()))
                .map_err(CaptureFailure::NativeCapture)?
        };
        #[cfg(all(
            feature = "gpu_surface",
            macos_drive_capture,
            not(render_server_capture)
        ))]
        let raster = run_loop::block_on(self.drive.capture_hdr())?;
        #[cfg(all(
            feature = "gpu_surface",
            not(macos_drive_capture),
            render_server_capture
        ))]
        let raster = run_loop::block_on(crate::capture::capture_presented_hdr(self.leaf.view()))
            .map_err(CaptureFailure::NativeCapture)?;
        #[cfg(all(not(feature = "gpu_surface"), render_server_capture))]
        let raster = run_loop::block_on(crate::capture::capture_presented_hdr(self.leaf.view()))?;
        // The capture reads the composited layers back unclamped: no
        // display tone-maps them, so no headroom bounds the frame.
        Ok(HdrFrame::new(
            raster.width,
            raster.height,
            raster.pixels,
            f32::INFINITY,
        ))
    }

    /// Waits up to `deadline` for the content the mounted views owe — a
    /// decoded photo, a loaded font — without advancing the timeline.
    ///
    /// # Errors
    /// [`ContentError`] naming the views still owing content at the
    /// deadline, or the load that failed.
    #[cfg(all(feature = "preview", target_os = "macos"))]
    pub(crate) fn await_content(
        &self,
        deadline: Duration,
    ) -> Result<(), waterui_capture::content_ledger::ContentError> {
        run_loop::block_on(crate::content::await_content(
            &self.ledger,
            self.leaf.view(),
            deadline,
        ))
    }

    /// [`OffscreenSession::pump_at`], reporting a failed capture instead of
    /// panicking on it.
    ///
    /// # Errors
    /// [`CaptureFailure`] when `capture` asks for a frame the capture could
    /// not read back.
    pub(crate) fn pump(
        &mut self,
        at: Instant,
        capture: bool,
    ) -> Result<PumpOutcome<Duration>, CaptureFailure> {
        let started = Instant::now();
        let (epoch, media_base) = *self
            .epoch
            .get_or_insert_with(|| (at, objc2_quartz_core::CACurrentMediaTime()));
        let offset = at.saturating_duration_since(epoch).as_secs_f64();
        let view = self.leaf.view();
        let had_input = !self.input.is_empty();
        for event in core::mem::take(&mut self.input) {
            input::deliver(&self.window, view, &mut self.pointer, event, offset);
        }
        if let Some(layer) = content_layer(&self.window) {
            layer.setTimeOffset(offset);
        }
        self.timeline.tick(media_base + offset);
        run_loop::drain();
        if core::mem::take(&mut self.redraw) {
            #[cfg(target_os = "macos")]
            view.setNeedsDisplay(true);
            #[cfg(target_os = "ios")]
            view.setNeedsDisplay();
        }
        cocoa_ui::view::layout_immediately(self.leaf.view());
        cocoa_ui::view::display_immediately(self.leaf.view());
        cocoa_ui::core_animation::flush_transaction();
        let (frame, hdr_frame) = match (capture, self.hdr) {
            (false, _) => (None, None),
            (true, false) => (Some(self.capture_sdr()?), None),
            #[cfg(any(
                all(feature = "gpu_surface", macos_drive_capture),
                render_server_capture
            ))]
            (true, true) => (None, Some(self.capture_hdr()?)),
            #[cfg(not(any(
                all(feature = "gpu_surface", macos_drive_capture),
                render_server_capture
            )))]
            (true, true) => unreachable!("`mount` refuses an HDR session without an HDR capture"),
        };
        let snapshot = accessibility::snapshot(&self.window, view);
        self.elements = snapshot.elements;
        Ok(PumpOutcome {
            rebuilt: had_input,
            profile: started.elapsed(),
            tree_update: Some(snapshot.update),
            content_types: BTreeMap::new(),
            frame,
            hdr_frame,
            device_lost: false,
            ui_focus: snapshot.focus,
        })
    }
}

impl AppleOffscreenSession {
    /// Whether no input, redraw, frame-clock tick or owed content is pending.
    fn is_quiet(&self) -> bool {
        self.input.is_empty()
            && !self.redraw
            && !self.timeline.has_running_clocks()
            && self.ledger.outstanding().is_empty()
    }

    /// The Core Animation animations still running under the host.
    fn in_flight(&self) -> animations::InFlight {
        content_layer(&self.window).map_or_default(|layer| animations::in_flight(&layer))
    }
}

impl OffscreenSession for AppleOffscreenSession {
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
        input::clear_focus(&self.window)
    }

    fn wait_for_local_work(&self, timeout: Duration) -> bool {
        run_loop::wait(timeout)
    }
}
