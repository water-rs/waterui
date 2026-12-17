//! Canvas: target-neutral vector drawing.
//!
//! A [`Canvas`] is a view whose content is drawn by commands — fills,
//! strokes, shadows, images, glyph runs, styled text (`Cx::text`) and
//! reusable [`Drawing`]s, under
//! clips, transforms and compositing layers. Whichever renderer draws the
//! screen around it draws it, in the same retained recording.
//!
//! ```
//! use waterui_core::layout::{Point, Rect, Size};
//! use waterui_graphics::canvas::{Canvas, Circle, Layer, StrokeStyle, Cap};
//! use waterui_graphics::color::WorkingColor;
//! use waterui_core::reactive::{SignalExt as _, binding};
//!
//! let progress = binding::<f32>(0.25);
//! let canvas = Canvas::new(move |cx| {
//!     let size = cx.size();
//!     cx.fill(size.map(Rect::from_size), WorkingColor::BLACK);
//!     // A live operand: moving the binding updates this one circle.
//!     cx.fill(
//!         progress.map(|t| Circle::new(Point::new(20.0 + 80.0 * t, 20.0), 8.0)),
//!         WorkingColor::WHITE,
//!     );
//!     cx.layer(Layer::opacity(0.5), |cx| {
//!         cx.stroke(
//!             Circle::new(Point::new(60.0, 60.0), 30.0),
//!             StrokeStyle::new(4.0).cap(Cap::Round),
//!             WorkingColor::WHITE,
//!         );
//!     });
//! })
//! .intrinsic_size(Size::new(120.0, 120.0));
//! # let _ = canvas;
//! ```
//!
//! # The closure runs once
//!
//! [`Canvas::new`] runs its closure once per mounted instance, and what it
//! records lives until the canvas unmounts. Every operand takes a value or a
//! signal; a signal stays bound, so its change updates that one operand in
//! place, animated when the change carries an animation. Structure that
//! depends on a value re-records locally, through [`Cx::each`] and
//! [`Cx::scope`]; nothing else ever records again.
//!
//! # Resources are semantic
//!
//! Images ([`ImageSource`]) and fonts ([`Font`]) are described, never
//! registered: the target that draws the canvas registers each on first
//! use, holds it while the canvas draws it, and registers it again after
//! its engine is replaced. What it made of an image is the image's
//! [`status`](ImageSource::status).
//!
//! Text (`Cx::text`) is semantic too: the canvas names styled text and a
//! [`TextPlacement`], and the target lays it out with the text stack every
//! other `Text` on the screen uses. The canvas never measures it.

pub(crate) mod accessibility;
mod cell;
mod cx;
mod drawing;
mod geometry;
mod names;
mod operand;
mod paint;
mod resource;
mod scene;
mod size;
mod text;
pub(crate) mod view;

use alloc::boxed::Box;
#[cfg(feature = "input")]
use alloc::rc::Rc;
use core::fmt;

use nami::{Computed, SignalExt as _};
pub use waterui_animation::Angle;
#[cfg(feature = "input")]
use waterui_core::layout::Rect;
use waterui_core::layout::Size;
use waterui_core::reactive::signal::IntoSignal;
use waterui_core::{Environment, Str, View};
use waterui_layout::Affine2;

#[cfg(feature = "input")]
use crate::input::{SurfaceInputEvent, SurfaceInputHandling};

#[cfg(any(feature = "gpu", feature = "cpu"))]
pub(crate) use scene::lower_drawing;

pub use accessibility::{AccessibilityActionCallback, AccessibilityElement, IntoAccessibilityText};
pub use cx::Cx;
pub use drawing::{Drawing, DrawingCx};
pub use geometry::{Circle, Ellipse, FillRule, Line, Path, PathBuilder, RoundedRect, Shape};
pub use operand::Operand;
pub use paint::{
    BlendMode, BlendSpace, Cap, ColorStop, ConicGradient, Extend, ImagePattern, Interpolation,
    IntoPaint, Join, Layer, LinearGradient, MeshGradient, Paint, RadialGradient, Sampling, Shadow,
    StrokeStyle, TransformedPaint,
};
#[cfg(feature = "image-decode")]
pub use resource::ImageDecodeError;
pub use resource::{
    Font, Glyph, GlyphRun, GlyphStyle, ImageColorSpace, ImageSource, ImageStatus, PixelBuffer,
    PixelFormat,
};

pub use size::CanvasSize;
pub use text::TextPlacement;
use view::CanvasView;

#[cfg(feature = "input")]
pub(crate) type CanvasInputHandler = Rc<dyn Fn(&SurfaceInputEvent) -> SurfaceInputHandling>;
#[cfg(feature = "input")]
pub(crate) type CanvasCaretQuery = Rc<dyn Fn() -> Option<Rect>>;
#[cfg(feature = "input")]
pub(crate) type CanvasCursorQuery =
    Rc<dyn Fn() -> Option<waterui_interaction::cursor::CursorStyle>>;

/// A view drawn by vector commands.
///
/// See the [module documentation](self) for the model. A canvas with no
/// [`intrinsic_size`](Self::intrinsic_size) stretches on both axes and
/// draws into whatever box layout gives it, which [`Cx::size`] reports.
pub struct Canvas {
    body: Box<dyn FnOnce(&mut Cx)>,
    intrinsic: Computed<Option<Size>>,
    label: Computed<Option<Str>>,
    value: Computed<Option<Str>>,
    #[cfg(feature = "input")]
    input: Option<CanvasInputHandler>,
    #[cfg(feature = "input")]
    caret: Option<CanvasCaretQuery>,
    #[cfg(feature = "input")]
    cursor: Option<CanvasCursorQuery>,
    /// The box in points, set by the mounted canvas as layout moves it.
    size: CanvasSize,
}

impl fmt::Debug for Canvas {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Canvas").finish_non_exhaustive()
    }
}

impl Canvas {
    /// A canvas drawn by `body`, which runs once per mounted instance.
    pub fn new(body: impl FnOnce(&mut Cx) + 'static) -> Self {
        Self {
            body: Box::new(body),
            intrinsic: Computed::constant(None),
            label: Computed::constant(None),
            value: Computed::constant(None),
            #[cfg(feature = "input")]
            input: None,
            #[cfg(feature = "input")]
            caret: None,
            #[cfg(feature = "input")]
            cursor: None,
            size: CanvasSize::new(),
        }
    }

    /// Receives pointer, keyboard, scroll and IME events the backend routes to
    /// this canvas.
    ///
    /// Return [`SurfaceInputHandling::Handled`] to consume platform menu
    /// shortcuts (such as `Cmd+W` on macOS) instead of letting the host menu
    /// handle them, or `()` / [`SurfaceInputHandling::Ignored`] to keep
    /// default platform dispatch.
    #[cfg(feature = "input")]
    #[must_use]
    pub fn on_input<R: Into<SurfaceInputHandling>>(
        mut self,
        handler: impl Fn(&SurfaceInputEvent) -> R + 'static,
    ) -> Self {
        self.input = Some(Rc::new(move |event| handler(event).into()));
        self
    }

    /// Answers where the canvas's text caret is, in canvas-local logical
    /// points, for input-method candidate panels.
    #[cfg(feature = "input")]
    #[must_use]
    pub fn on_ime_caret(mut self, query: impl Fn() -> Option<Rect> + 'static) -> Self {
        self.caret = Some(Rc::new(query));
        self
    }

    /// Answers which pointer cursor style the canvas wants while hovered.
    #[cfg(feature = "input")]
    #[must_use]
    pub fn on_cursor_style(
        mut self,
        query: impl Fn() -> Option<waterui_interaction::cursor::CursorStyle> + 'static,
    ) -> Self {
        self.cursor = Some(Rc::new(query));
        self
    }

    /// Lays the canvas out into `size`, which then follows its box and is
    /// the signal [`Cx::size`] returns inside the drawing.
    ///
    /// Give one [`CanvasSize`] to one mounted canvas at a time; a second
    /// concurrent mount is a contract violation.
    #[must_use]
    pub fn sized_by(mut self, size: CanvasSize) -> Self {
        self.size = size;
        self
    }

    /// The size the drawing naturally is, in points: an image's pixel size,
    /// a formula's typeset box. Layout measures again when it changes. With
    /// a size the canvas is content-sized and keeps its aspect ratio when a
    /// container names only one axis; with `None`, the default, it stretches
    /// on both axes.
    ///
    /// # Panics
    ///
    /// Layout panics on a size that is not finite and positive on both axes.
    #[must_use]
    pub fn intrinsic_size(mut self, size: impl IntoSignal<Option<Size>>) -> Self {
        self.intrinsic = size.into_computed();
        self
    }

    /// The accessible name the drawing offers — an SVG's title, a chart's
    /// caption. An app's own `.a11y_label(…)` overrides it.
    #[must_use]
    pub fn offered_label(mut self, label: impl IntoSignal<Option<Str>>) -> Self {
        self.label = label.into_computed();
        self
    }

    /// The accessible value the drawing offers — a formula's spoken
    /// mathematics. An app's own `.a11y_value(…)` overrides it.
    #[must_use]
    pub fn offered_value(mut self, value: impl IntoSignal<Option<Str>>) -> Self {
        self.value = value.into_computed();
        self
    }
}

impl From<Drawing> for Canvas {
    /// The drawing as a view of its own size, scaled to fill whatever box
    /// layout gives it.
    fn from(drawing: Drawing) -> Self {
        let natural = drawing.size();
        Self::new(move |cx| {
            let scale = cx.size().map(move |size: Size| {
                Affine2::scale(size.width / natural.width, size.height / natural.height)
            });
            cx.draw(&drawing, scale);
        })
        .intrinsic_size(Computed::constant(Some(natural)))
    }
}

impl View for Canvas {
    fn body(self, env: &Environment) -> impl View {
        CanvasView::mount(self, env)
    }
}

#[cfg(test)]
mod tests;
