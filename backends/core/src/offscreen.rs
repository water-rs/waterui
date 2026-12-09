//! Drivable offscreen sessions.
//!
//! A session is a mounted view tree a test or preview host pumps at virtual
//! instants: it delivers input, performs accessibility actions, reports the
//! accessibility tree each frame produced, and captures the composited frame
//! on request. Every backend whose offscreen renderer can host a live tree
//! implements [`OffscreenSession`] for it.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::fmt::Debug;
use std::time::{Duration, Instant};

use accesskit::{ActionRequest, NodeId, TreeUpdate};
use waterui_capture::RenderResult;
use waterui_capture::content_ledger::ContentError;
use waterui_capture::view_renderer::RenderError;
use waterui_controls::input::ContentType;
use waterui_core::Environment;
use waterui_core::handler::ViewBuilder;
use waterui_core::layout::Size;

use crate::input::InputEvent;

/// The pixels a session's captures produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "every backend maps each capture color to a readback; a new color must reach every backend, not a wildcard"
)]
pub enum CaptureColor {
    /// 8-bit sRGB.
    SdrSrgb,
    /// 8-bit Display P3.
    SdrDisplayP3,
    /// Extended linear Display P3 floats, with headroom above `1.0`.
    HdrDisplayP3,
}

/// What an [`OffscreenMount::mount`] mounts its tree into.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MountRequest {
    size: Size,
    scale: f32,
    color: CaptureColor,
}

impl MountRequest {
    /// An sRGB surface `size` points large, rasterized at `scale` pixels per
    /// point.
    #[must_use]
    pub const fn new(size: Size, scale: f32) -> Self {
        Self {
            size,
            scale,
            color: CaptureColor::SdrSrgb,
        }
    }

    /// Makes the session's captures `color`.
    #[must_use]
    pub const fn with_color(mut self, color: CaptureColor) -> Self {
        self.color = color;
        self
    }

    /// The surface's size, in points.
    #[must_use]
    pub const fn size(&self) -> Size {
        self.size
    }

    /// Pixels per point the session's captures rasterize at.
    #[must_use]
    pub const fn scale(&self) -> f32 {
        self.scale
    }

    /// The pixels the session's captures produce.
    #[must_use]
    pub const fn color(&self) -> CaptureColor {
        self.color
    }

    /// Whether the session's captures are high dynamic range.
    #[must_use]
    pub const fn hdr(&self) -> bool {
        matches!(self.color, CaptureColor::HdrDisplayP3)
    }
}

/// An offscreen renderer that mounts a live view tree as a
/// [`MountedSession`] — what a preview host or test drives beyond one still
/// frame.
pub trait OffscreenMount {
    /// The session a mount returns.
    type Session: MountedSession;

    /// Mounts the tree `content` builds under `env` in an offscreen surface
    /// shaped by `request`, and returns the session driving it.
    ///
    /// # Errors
    /// [`RenderError`] when the backend cannot create the surface `request`
    /// describes.
    fn mount(
        &self,
        content: impl ViewBuilder,
        env: &Environment,
        request: MountRequest,
    ) -> Result<Self::Session, RenderError>;
}

/// How a captured frame's color channels relate to its alpha.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "color is either multiplied by alpha or not; there is no third convention"
)]
pub enum FrameAlpha {
    /// Color channels are multiplied by alpha.
    Premultiplied,
    /// Color channels are independent of alpha.
    Straight,
}

/// A captured frame in the color its session was mounted for.
#[derive(Debug)]
#[expect(
    clippy::exhaustive_enums,
    reason = "a frame is 8-bit or float; every consumer encodes both and no other"
)]
pub enum CapturedFrame {
    /// An 8-bit frame, sRGB or Display P3 as mounted.
    Sdr(RenderResult),
    /// An extended linear Display P3 frame.
    Hdr(HdrFrame),
}

/// A frame [`MountedSession::capture_at`] read back.
#[derive(Debug)]
pub struct Capture {
    /// The pixels.
    pub frame: CapturedFrame,
    /// How the pixels' color relates to their alpha.
    pub alpha: FrameAlpha,
}

/// A session [`OffscreenMount::mount`] returns: a tree whose owed content it
/// tracks, and whose frame it reads back in the color it was mounted for.
pub trait MountedSession: OffscreenSession {
    /// Why a frame could not be read back.
    type Failure: core::error::Error + 'static;

    /// How pixels this session captures relate their color channels to alpha.
    fn frame_alpha(&self) -> FrameAlpha;

    /// Pumps at `at` until the tree stops changing and its views owe no
    /// content, without moving the instant.
    ///
    /// # Errors
    /// [`ContentError`] when content is still owed after `deadline`, or fails
    /// to load.
    fn await_content(&mut self, at: Instant, deadline: Duration) -> Result<(), ContentError>;

    /// Pumps one frame at `at` and reads back what it composited.
    ///
    /// # Errors
    /// [`Self::Failure`] when the frame cannot be read back.
    fn capture_at(&mut self, at: Instant) -> Result<Capture, Self::Failure>;
}

/// A mounted offscreen view tree driven one frame at a time.
pub trait OffscreenSession {
    /// The backend's per-frame timing breakdown.
    type Profile: Copy + Debug;

    /// Pumps one frame at the virtual instant `at`. `capture` requests the
    /// composited frame; a session that only builds semantics returns none.
    fn pump_at(&mut self, at: Instant, capture: bool) -> PumpOutcome<Self::Profile>;

    /// Whether the session is quiescent: no queued input, no spawned work
    /// awaiting a drain, and no scheduled semantic work.
    fn is_settled(&self) -> bool;

    /// [`Self::is_settled`] except that repeat-forever animations do not
    /// count: whether any work remains that finishes on its own.
    fn is_settled_except_perpetual(&self) -> bool;

    /// Whether a state change was requested but not yet flushed, so the tree
    /// the last pump reported no longer reflects the application's state.
    fn has_pending_semantic_update(&self) -> bool;

    /// Performs an accessibility action, returning whether it was handled.
    fn perform_accessibility_action(&mut self, request: ActionRequest) -> bool;

    /// Queues an input event for the next pump.
    fn push_input_event(&mut self, event: InputEvent);

    /// Requests a re-emit on the next pump, as a platform redraw request
    /// would.
    fn request_redraw(&mut self);

    /// Clears UI focus, returning whether anything held it.
    fn clear_ui_focus(&mut self) -> bool;

    /// Blocks until a task parked on an external wake re-queues on the
    /// session's local executor, returning whether one arrived within
    /// `timeout`.
    fn wait_for_local_work(&self, timeout: Duration) -> bool;
}

/// What one pump produced.
#[derive(Debug)]
#[expect(
    clippy::exhaustive_structs,
    reason = "a pump's whole report: every backend fills every field and every driver reads them"
)]
pub struct PumpOutcome<P> {
    /// Whether the pump rebuilt the tree.
    pub rebuilt: bool,
    /// The frame's timing breakdown.
    pub profile: P,
    /// The accessibility tree update the frame produced, if any.
    pub tree_update: Option<TreeUpdate>,
    /// The content type each updated node declared.
    pub content_types: BTreeMap<NodeId, ContentType>,
    /// The composited standard-dynamic-range frame, when one was requested.
    pub frame: Option<RenderResult>,
    /// The composited high-dynamic-range frame, when the session renders
    /// one and a capture was requested.
    pub hdr_frame: Option<HdrFrame>,
    /// Whether the GPU device was lost during the pump; the next pump
    /// recreates it.
    pub device_lost: bool,
    /// The node holding UI focus, when the session tracks one.
    pub ui_focus: Option<NodeId>,
}

/// A captured high-dynamic-range frame: linear extended-range RGBA.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct HdrFrame {
    width: u32,
    height: u32,
    rgba: Vec<f32>,
    headroom: f32,
}

impl HdrFrame {
    /// Creates a frame from `width × height` RGBA pixels and the display
    /// headroom it was rendered for.
    ///
    /// # Panics
    /// Panics when `rgba` does not hold exactly four channels per pixel.
    #[must_use]
    pub fn new(width: u32, height: u32, rgba: Vec<f32>, headroom: f32) -> Self {
        assert_eq!(
            rgba.len() as u64,
            u64::from(width) * u64::from(height) * 4,
            "an HDR frame holds four channels per pixel"
        );
        Self {
            width,
            height,
            rgba,
            headroom,
        }
    }

    /// The frame's width, in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// The frame's height, in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// The frame's RGBA pixels, four extended linear Display P3 channels
    /// each.
    #[must_use]
    pub fn rgba(&self) -> &[f32] {
        &self.rgba
    }

    /// Splits the frame into width, height, pixels and headroom.
    #[must_use]
    pub fn into_parts(self) -> (u32, u32, Vec<f32>, f32) {
        (self.width, self.height, self.rgba, self.headroom)
    }
}
