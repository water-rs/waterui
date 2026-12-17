//! The leaf a mounted [`Canvas`](super::Canvas) becomes.

use alloc::vec::Vec;
use core::fmt;

use nami::{Computed, Signal};
use waterui_core::layout::{Size, StretchAxis};
use waterui_core::{Environment, Native, NativeView, Str, View};

use super::Canvas;
use super::accessibility::CanvasAccessibilityElement;
use super::scene::CanvasScene;
pub use super::scene::CanvasSession;
use crate::draw::Recorder;
use crate::host::{NextFrame, RedrawHandle, SceneFrame, SceneUpdate, canvas_stretch_axis};
use crate::scene::resources::SceneResources;

/// A mounted canvas, as a backend receives it: the raw leaf
/// [`Canvas`](super::Canvas) composes to.
///
/// A backend realizes it with the renderer that draws the screen around it —
/// a Core Animation layer tree on Apple, the scene mount of Hydrolysis's own
/// engine elsewhere. Its recording is installed once per [`CanvasSession`] and
/// edited in place as operands move and regions re-record:
/// [`prepare`](Self::prepare) brings the installed recording up to date for a
/// [`SceneFrame`] and answers [`SceneUpdate::Record`] only when no recording
/// is installed for that target, and [`record`](Self::record) records it.
pub struct CanvasView {
    scene: CanvasScene,
}

impl fmt::Debug for CanvasView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CanvasView").finish_non_exhaustive()
    }
}

impl CanvasView {
    /// Runs `canvas`'s closure — once, for this mount.
    pub(crate) fn mount(canvas: Canvas, env: &Environment) -> Self {
        Self {
            scene: CanvasScene::mount(canvas, env),
        }
    }

    /// Brings the installed recording in `session` up to date for `frame`, in
    /// place, or asks the host to call [`record`](Self::record) when `session`
    /// has no recording installed for `resources`.
    pub fn prepare(
        &mut self,
        session: &mut CanvasSession,
        resources: &SceneResources,
        frame: SceneFrame,
    ) -> SceneUpdate {
        self.scene.prepare(session, resources, frame)
    }

    /// Records the canvas afresh into `recorder` for `frame`, registering its
    /// resources through `resources` and binding `session` to that target.
    pub fn record(
        &mut self,
        session: &mut CanvasSession,
        recorder: &mut Recorder,
        resources: &SceneResources,
        frame: SceneFrame,
    ) -> NextFrame {
        self.scene.record(session, recorder, resources, frame)
    }

    /// Installs the redraw handle a structural or clock change asks for a frame
    /// through, or clears it on unmount.
    pub fn set_invalidator(&self, invalidator: Option<RedrawHandle>) {
        self.scene.set_invalidator(invalidator);
    }

    /// The reactive natural-size signal of the canvas.
    #[must_use]
    pub const fn intrinsic_size(&self) -> &Computed<Option<Size>> {
        self.scene.intrinsic_size()
    }

    /// The reactive accessible name signal offered by the canvas.
    #[must_use]
    pub const fn label(&self) -> &Computed<Option<Str>> {
        self.scene.label()
    }

    /// The reactive accessible value signal offered by the canvas.
    #[must_use]
    pub const fn value(&self) -> &Computed<Option<Str>> {
        self.scene.value()
    }

    /// Updates the canvas's logical box signal immediately so layout-dependent
    /// queries (such as [`accessibility_children`](Self::accessibility_children))
    /// observe the current frame size before the render pass runs.
    pub fn set_size(&self, size: Size) {
        self.scene.set_size(size);
    }

    /// Reactive revision counter incremented whenever the canvas's child
    /// accessibility elements or any of their bound signals change.
    #[must_use]
    pub fn accessibility_revision(&self) -> Computed<u64> {
        self.scene.accessibility_revision()
    }

    /// Snapshot of the canvas's active child accessibility elements in
    /// recording order, with enclosing transforms applied to their logical
    /// bounds. Returns an empty vector when the canvas declares no children.
    #[must_use]
    pub fn accessibility_children(&self) -> Vec<CanvasAccessibilityElement> {
        self.scene.accessibility_children()
    }

    /// Whether this canvas registered an input handler via [`Canvas::on_input`].
    #[cfg(feature = "input")]
    #[must_use]
    pub const fn wants_input_events(&self) -> bool {
        self.scene.wants_input_events()
    }

    /// Delivers one input event to the canvas's input handler.
    #[cfg(feature = "input")]
    #[must_use]
    pub fn input(
        &self,
        event: &crate::input::SurfaceInputEvent,
    ) -> crate::input::SurfaceInputHandling {
        self.scene.input(event)
    }

    /// Answers where the canvas's text caret is, in logical canvas-local
    /// coordinates.
    #[cfg(feature = "input")]
    #[must_use]
    pub fn ime_caret(&self) -> Option<crate::draw::kurbo::Rect> {
        self.scene.ime_caret()
    }

    /// Answers which pointer cursor style the canvas currently requests, if any.
    #[cfg(feature = "input")]
    #[must_use]
    pub fn cursor_style(&self) -> Option<waterui_interaction::cursor::CursorStyle> {
        self.scene.cursor_style()
    }
}

impl NativeView for CanvasView {
    fn stretch_axis(&self) -> StretchAxis {
        canvas_stretch_axis(self.intrinsic_size().snapshot())
    }
}

impl View for CanvasView {
    fn body(self, _env: &Environment) -> impl View {
        Native::new(self)
    }
}
