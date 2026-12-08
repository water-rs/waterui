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
use waterui_capture::view_renderer::RenderError;
use waterui_controls::input::ContentType;
use waterui_core::Environment;
use waterui_core::handler::ViewBuilder;
use waterui_core::layout::Size;

use crate::input::InputEvent;

/// What an [`OffscreenMount::mount`] mounts its tree into.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MountRequest {
    size: Size,
    scale: f32,
    hdr: bool,
}

impl MountRequest {
    /// An SDR surface `size` points large, rasterized at `scale` pixels per
    /// point.
    #[must_use]
    pub const fn new(size: Size, scale: f32) -> Self {
        Self {
            size,
            scale,
            hdr: false,
        }
    }

    /// Makes the session's captures high dynamic range when `hdr` is set.
    #[must_use]
    pub const fn with_hdr(mut self, hdr: bool) -> Self {
        self.hdr = hdr;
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

    /// Whether the session's captures are high dynamic range.
    #[must_use]
    pub const fn hdr(&self) -> bool {
        self.hdr
    }
}

/// An offscreen renderer that mounts a live view tree as an
/// [`OffscreenSession`] — what a preview host or test drives beyond one
/// still frame.
pub trait OffscreenMount {
    /// The session a mount returns.
    type Session: OffscreenSession;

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

    /// Splits the frame into width, height, pixels and headroom.
    #[must_use]
    pub fn into_parts(self) -> (u32, u32, Vec<f32>, f32) {
        (self.width, self.height, self.rgba, self.headroom)
    }
}
