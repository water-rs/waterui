//! [`OffscreenSession`] for the Apple backend on `AppKit`.
//!
//! A session mounts a view in a never-ordered capture window and owns that
//! window's timeline: the host's root layer runs at `speed = 0` with its
//! `timeOffset` set to the pumped instant, and the window carries a
//! [`VirtualTimeline`] its frame clocks tick from, so every pump samples
//! Core Animation and the frame clocks at the instant asked for. Semantics
//! come from the window's `NSAccessibility` hierarchy, what `VoiceOver`
//! reads.

mod accessibility;
mod animations;
mod input;
mod run_loop;

use alloc::collections::{BTreeMap, VecDeque};
#[cfg(feature = "gpu_surface")]
use alloc::rc::Rc;
use std::time::{Duration, Instant};

use accesskit::ActionRequest;
use cocoa_ui::Retained;
use cocoa_ui::display_link::VirtualTimeline;
use cocoa_ui::objc2_app_kit::{NSView, NSWindow};
use objc2_quartz_core::CAMediaTiming as _;
use waterui_backend_core::input::InputEvent;
use waterui_backend_core::offscreen::{HdrFrame, OffscreenSession, PumpOutcome};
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
    window: Retained<NSWindow>,
    #[cfg(feature = "gpu_surface")]
    drive: Rc<crate::capture_image::CaptureDrive>,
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
    elements: accessibility::Elements,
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
    /// Mounts `view` under `env` in a `width × height` offscreen window and
    /// returns the session driving it. `hdr` makes captures high dynamic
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
        width: u32,
        height: u32,
        hdr: bool,
    ) -> Result<AppleOffscreenSession, RenderError> {
        let mtm = self.main_thread();
        let ledger = ContentLedger::new();
        let leaf = crate::dispatch::render(With::new(view, ledger.clone()), env, mtm);
        #[expect(
            clippy::cast_precision_loss,
            reason = "window sizes are far below f32's exact-integer range"
        )]
        let size = Size::new(width as f32, height as f32);
        let platform_view = leaf.view();
        cocoa_ui::view::set_frame(
            platform_view,
            cocoa_ui::Rect::new(0.0, 0.0, f64::from(width), f64::from(height)),
        );
        let host = CaptureHost::attach(
            platform_view,
            cocoa_ui::Size::new(f64::from(width), f64::from(height)),
            mtm,
        )?;
        let window = cocoa_ui::view::window(platform_view)
            .expect("the capture host attaches the leaf to a window");
        let timeline = VirtualTimeline::install(mtm, &window);
        if let Some(layer) = window.contentView().and_then(|content| content.layer()) {
            layer.setSpeed(0.0);
            layer.setTimeOffset(0.0);
        }
        apply_env_color_scheme(platform_view, env);
        if hdr {
            cocoa_ui::dynamic_range::apply_to_view(
                cocoa_ui::dynamic_range::DynamicRange::High,
                platform_view,
            );
        }
        lay_out(platform_view, size);
        #[cfg(feature = "gpu_surface")]
        let drive = crate::capture_image::CaptureDrive::begin(platform_view, env, mtm);
        Ok(AppleOffscreenSession {
            leaf,
            window,
            #[cfg(feature = "gpu_surface")]
            drive,
            _host: host,
            ledger,
            timeline,
            size,
            hdr,
            epoch: None,
            input: VecDeque::new(),
            pointer: input::PointerState::default(),
            redraw: false,
            elements: accessibility::Elements::new(),
        })
    }
}

/// `AppKit`'s `NSView` behind the platform view alias.
const fn ns_view(view: &cocoa_ui::PlatformView) -> &NSView {
    view
}

impl AppleOffscreenSession {
    fn capture_sdr(&self) -> RenderResult {
        let view = self.leaf.view();
        #[cfg(feature = "gpu_surface")]
        let captured = run_loop::block_on(self.drive.capture_rgba())
            .map(|captured| RenderResult::new(captured.pixels, captured.width, captured.height))
            .map_err(|failure| format!("{failure}"));
        #[cfg(not(feature = "gpu_surface"))]
        let captured = run_loop::block_on(crate::capture::capture_presented(view))
            .map_err(|error| format!("{error}"));
        let _ = view;
        captured.unwrap_or_else(|error| {
            panic!("the Apple offscreen session failed to capture its frame: {error}")
        })
    }

    fn capture_hdr(&self) -> HdrFrame {
        let view = self.leaf.view();
        #[cfg(feature = "gpu_surface")]
        let captured =
            run_loop::block_on(self.drive.capture_hdr()).map_err(|failure| format!("{failure}"));
        #[cfg(not(feature = "gpu_surface"))]
        let captured = run_loop::block_on(crate::capture::capture_presented_hdr(view))
            .map_err(|error| format!("{error}"));
        let _ = view;
        let raster = captured.unwrap_or_else(|error| {
            panic!("the Apple offscreen session failed to capture its HDR frame: {error}")
        });
        let headroom = self.window.screen().map_or(1.0, |screen| {
            screen.maximumExtendedDynamicRangeColorComponentValue()
        });
        #[expect(
            clippy::cast_possible_truncation,
            reason = "display headroom is a small ratio"
        )]
        HdrFrame::new(raster.width, raster.height, raster.pixels, headroom as f32)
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
        self.window
            .contentView()
            .and_then(|content| content.layer())
            .map_or_default(|layer| animations::in_flight(&layer))
    }
}

impl OffscreenSession for AppleOffscreenSession {
    type Profile = Duration;

    fn pump_at(&mut self, at: Instant, capture: bool) -> PumpOutcome<Duration> {
        let started = Instant::now();
        let (epoch, media_base) = *self
            .epoch
            .get_or_insert_with(|| (at, objc2_quartz_core::CACurrentMediaTime()));
        let offset = at.saturating_duration_since(epoch).as_secs_f64();
        let view = ns_view(self.leaf.view());
        let had_input = !self.input.is_empty();
        for event in core::mem::take(&mut self.input) {
            input::deliver(&self.window, view, &mut self.pointer, event, offset);
        }
        if let Some(layer) = self
            .window
            .contentView()
            .and_then(|content| content.layer())
        {
            layer.setTimeOffset(offset);
        }
        self.timeline.tick(media_base + offset);
        run_loop::drain();
        if core::mem::take(&mut self.redraw) {
            view.setNeedsDisplay(true);
        }
        cocoa_ui::view::layout_immediately(self.leaf.view());
        cocoa_ui::view::display_immediately(self.leaf.view());
        cocoa_ui::core_animation::flush_transaction();
        let (frame, hdr_frame) = match (capture, self.hdr) {
            (false, _) => (None, None),
            (true, false) => (Some(self.capture_sdr()), None),
            (true, true) => (None, Some(self.capture_hdr())),
        };
        let snapshot = accessibility::snapshot(&self.window, view);
        self.elements = snapshot.elements;
        PumpOutcome {
            rebuilt: had_input,
            profile: started.elapsed(),
            tree_update: Some(snapshot.update),
            content_types: BTreeMap::new(),
            frame,
            hdr_frame,
            device_lost: false,
            ui_focus: snapshot.focus,
        }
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
        let held = self.window.firstResponder().is_some_and(|responder| {
            !core::ptr::eq::<cocoa_ui::objc2::runtime::AnyObject>(
                responder.as_ref(),
                self.window.as_ref(),
            )
        });
        self.window.makeFirstResponder(None);
        held
    }

    fn wait_for_local_work(&self, timeout: Duration) -> bool {
        run_loop::wait(timeout)
    }
}
