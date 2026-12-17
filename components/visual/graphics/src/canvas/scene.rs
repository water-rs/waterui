//! The scene leaf a canvas renders through: it records the canvas once into
//! the recording its host installs, as one region per part, and edits that
//! recording in place when a part's structure changes — owning resource
//! registration and engine-generation recovery.

use alloc::rc::{Rc, Weak};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::fmt;
use std::collections::{HashMap, HashSet};

#[cfg(feature = "text")]
use nami::SignalExt as _;
use nami::watcher::{BoxWatcherGuard, Context, Metadata};
use nami::{Computed, Signal};
use waterui_animation::animation::Animation;
use waterui_core::layout::Size;
use waterui_core::{Environment, Str};
use waterui_layout::Affine2;
#[cfg(feature = "text")]
use waterui_text::styled::StyledStr;

use crate::animation::engine_animation;
use crate::canvas::Canvas;
use crate::canvas::accessibility::CanvasAccessibilityElement;
use crate::canvas::cx::{Cx, Node, Part, Recording, Shared, Stale};
use crate::canvas::drawing::{Drawing, WeakDrawing};
use crate::canvas::geometry::lower_rect;
use crate::canvas::names::Names;
use crate::canvas::paint::{Paint, affine};
use crate::canvas::resource::{Font, ImageSource, ImageStatus, Pixels};
use crate::canvas::size::Claim;
#[cfg(feature = "text")]
use crate::canvas::text::TextPlacement;
use crate::draw::{
    self, Draw as _, FontId, ImageId, Instant, Recorder, ResourceError, ShapeData, kurbo,
};
use crate::host::{NextFrame, RedrawHandle, SceneFrame, SceneUpdate};
#[cfg(feature = "text")]
use crate::scene::resources::RegisteredText;
use crate::scene::resources::{HeldResources, RecordingResources, SceneResources};

/// A change's metadata as the recorder reads it: an app animation the
/// change was made under becomes the engine animation that animates the
/// operand.
fn engine_metadata(metadata: Metadata) -> Metadata {
    match (
        metadata.try_get::<draw::Animation>(),
        metadata.try_get::<Animation>(),
    ) {
        (None, Some(animation)) => metadata.with(engine_animation(&animation)),
        _ => metadata,
    }
}

/// A live operand lowered to its recorded form against the ids of the
/// part it is recorded in.
///
/// A change whose value names a resource that part has no id for cannot
/// update in place: it records the part again instead.
struct Gate<T: 'static, U> {
    source: Computed<T>,
    lower: fn(&T, &Names) -> Option<U>,
    names: Rc<RefCell<Names>>,
    shared: Weak<Shared>,
    part: Weak<Part>,
}

impl<T: 'static, U> Clone for Gate<T, U> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            lower: self.lower,
            names: Rc::clone(&self.names),
            shared: Weak::clone(&self.shared),
            part: Weak::clone(&self.part),
        }
    }
}

impl<T: 'static, U: 'static> Signal for Gate<T, U> {
    type Output = U;
    type Guard = BoxWatcherGuard;

    fn snapshot(&self) -> U {
        let value = self.source.snapshot();
        (self.lower)(&value, &self.names.borrow())
            .expect("a gate is read as its operand is recorded, right after `Replay::paint` registered the image its value names")
    }

    fn watch(&self, watcher: impl Fn(Context<U>) + 'static) -> BoxWatcherGuard {
        let lower = self.lower;
        let names = Rc::clone(&self.names);
        let shared = Weak::clone(&self.shared);
        let part = Weak::clone(&self.part);
        self.source.watch(move |change| {
            let (value, metadata) = change.into_parts();
            let lowered = lower(&value, &names.borrow());
            match lowered {
                Some(lowered) => watcher(Context::new(lowered, engine_metadata(metadata))),
                None => {
                    if let (Some(shared), Some(part)) = (shared.upgrade(), part.upgrade()) {
                        part.mark_stale(&shared);
                    }
                }
            }
        })
    }
}

/// A drawing recorded for the current target, with the registrations its
/// recorded form names.
struct Cached {
    drawing: WeakDrawing,
    picture: draw::Picture,
    held: HeldResources,
}

/// What every part recorded in one host call shares.
struct Session<'s> {
    resources: &'s SceneResources,
    shared: Weak<Shared>,
    drawings: &'s RefCell<HashMap<usize, Cached>>,
    /// Statuses to publish once the call's recording is done: a status
    /// watcher may set a signal the canvas records from.
    statuses: RefCell<Vec<(ImageSource, ImageStatus)>>,
}

impl Session<'_> {
    /// Records `part`'s commands into `recorder`: the recorder of its
    /// region, which holds the registrations they name.
    fn record(&self, part: &Rc<Part>, recorder: &mut Recorder) {
        let mut cx = Replay {
            session: self,
            resources: self.resources.recording(),
            names: Rc::default(),
            part: Rc::downgrade(part),
        };
        replay(&part.recording.borrow(), recorder, &mut cx);
        let held = cx.resources.finish();
        recorder.keep(held);
    }

    /// `drawing` recorded for this target, from the cache when it was
    /// recorded already, and the registrations it names; `None` when the
    /// render thread is gone.
    fn drawing(&self, drawing: &Drawing) -> Option<(draw::Picture, HeldResources)> {
        if let Some(cached) = self.drawings.borrow().get(&drawing.key())
            && cached.drawing.is_alive()
        {
            return Some((cached.picture.clone(), cached.held.clone()));
        }
        let mut resources = self.resources.recording();
        let mut names = Names::default();
        for image in drawing.images() {
            let _ = register_image(&mut resources, &mut names, image, &self.statuses);
        }
        for font in drawing.fonts() {
            register_font(&mut resources, &mut names, font).ok()?;
        }
        let picture = drawing.lower(&names, &mut |nested| {
            // `None` only when the render thread went away since the fonts
            // above registered: the nested drawing is not drawn.
            let (picture, held) = self.drawing(nested)?;
            resources.hold(&held);
            Some(picture)
        });
        let held = resources.finish();
        self.drawings.borrow_mut().insert(
            drawing.key(),
            Cached {
                drawing: drawing.downgrade(),
                picture: picture.clone(),
                held: held.clone(),
            },
        );
        Some((picture, held))
    }

    fn publish_statuses(&self) {
        for (image, status) in self.statuses.take() {
            image.set_status(&status);
        }
    }
}

/// `drawing` recorded for the target `resources` belongs to, outside any
/// canvas: its recorded form and the registrations it names, which the
/// caller holds while the picture draws. Image statuses are published as
/// they are for a canvas. A font the target refuses is logged and its glyph
/// runs are not drawn.
///
/// # Panics
///
/// When the target's render thread is gone, which `resources`' owner, the
/// engine that renders the drawing, rules out while it lives.
#[cfg(any(feature = "gpu", feature = "cpu"))]
pub fn lower_drawing(
    drawing: &Drawing,
    resources: &SceneResources,
) -> (draw::Picture, HeldResources) {
    let drawings = RefCell::new(HashMap::new());
    let session = Session {
        resources,
        shared: Weak::new(),
        drawings: &drawings,
        statuses: RefCell::default(),
    };
    let lowered = session
        .drawing(drawing)
        .expect("the engine rendering a drawing outlives its recording");
    session.publish_statuses();
    lowered
}

/// Registers `image` and names it in one recording; `None` when the target
/// refused it, which its status reports.
fn register_image(
    resources: &mut RecordingResources<'_>,
    names: &mut Names,
    image: &ImageSource,
    statuses: &RefCell<Vec<(ImageSource, ImageStatus)>>,
) -> Option<ImageId> {
    if let Some(id) = names.image(image) {
        return Some(id);
    }
    let registered = match image.pixels() {
        Pixels::Rgba8(data) => resources.image(data.clone()),
        Pixels::Rgba16F(data) => resources.image16f(data.clone()),
    }
    .map_err(Arc::new);
    let status = match &registered {
        Ok(_) => ImageStatus::Ready,
        Err(error) => ImageStatus::Refused(Arc::clone(error)),
    };
    statuses.borrow_mut().push((image.clone(), status));
    let id = resources.name(&registered.ok()?)?;
    names.insert_image(image, id);
    Some(id)
}

/// The render thread is gone: nothing more can be registered on its target.
struct RenderThreadGone;

/// Registers `font` and names it in one recording; `Ok(None)` when the
/// target refuses the font — unreadable bytes, or a system family on a target
/// with no platform font stack — which is logged and leaves the glyph runs
/// that use it undrawn.
fn register_font(
    resources: &mut RecordingResources<'_>,
    names: &mut Names,
    font: &Font,
) -> Result<Option<FontId>, RenderThreadGone> {
    if let Some(id) = names.font(font) {
        return Ok(Some(id));
    }
    let registered = match resources.font(font.source()) {
        Ok(registered) => registered,
        Err(ResourceError::Lost) => return Err(RenderThreadGone),
        Err(error) => {
            tracing::error!(
                "a canvas glyph run's font was refused; its glyph runs are not drawn: {error}"
            );
            return Ok(None);
        }
    };
    // A font registered on another target has no id here: the glyph runs
    // that use it are not drawn.
    let Some(id) = resources.name(&registered) else {
        return Ok(None);
    };
    names.insert_font(font, id);
    Ok(Some(id))
}

/// What replaying one part into the recorder of its region needs.
struct Replay<'r, 's> {
    session: &'r Session<'s>,
    resources: RecordingResources<'s>,
    names: Rc<RefCell<Names>>,
    part: Weak<Part>,
}

impl Replay<'_, '_> {
    fn gate<T: 'static, U: 'static>(
        &self,
        source: &Computed<T>,
        lower: fn(&T, &Names) -> Option<U>,
    ) -> Gate<T, U> {
        Gate {
            source: source.clone(),
            lower,
            names: Rc::clone(&self.names),
            shared: Weak::clone(&self.session.shared),
            part: Weak::clone(&self.part),
        }
    }

    fn shape(&self, shape: &Computed<ShapeData>) -> Gate<ShapeData, ShapeData> {
        self.gate(shape, |shape, _| Some(shape.clone()))
    }

    fn transform(&self, transform: &Computed<Affine2>) -> Gate<Affine2, kurbo::Affine> {
        self.gate(transform, |transform, _| Some(affine(*transform)))
    }

    fn image(&mut self, image: &ImageSource) -> Option<ImageId> {
        register_image(
            &mut self.resources,
            &mut self.names.borrow_mut(),
            image,
            &self.session.statuses,
        )
    }

    fn font(&mut self, font: &Font) -> Option<FontId> {
        register_font(&mut self.resources, &mut self.names.borrow_mut(), font)
            .ok()
            .flatten()
    }

    /// The paint operand as a live recorded paint; `None` when it samples
    /// an image the target refused.
    fn paint(&mut self, paint: &Computed<Paint>) -> Option<Gate<Paint, draw::Paint>> {
        if let Some(image) = paint.snapshot().image() {
            self.image(image)?;
        }
        Some(self.gate(paint, Paint::lower))
    }

    /// A watcher that records this part again when `changed` holds for a
    /// new value of the operand.
    #[cfg(feature = "text")]
    fn restale_if<T: 'static>(
        &self,
        changed: impl Fn(&T) -> bool + 'static,
    ) -> impl Fn(Context<T>) + 'static {
        let shared = Weak::clone(&self.session.shared);
        let part = Weak::clone(&self.part);
        move |change| {
            if changed(change.value())
                && let (Some(shared), Some(part)) = (shared.upgrade(), part.upgrade())
            {
                part.mark_stale(&shared);
            }
        }
    }

    /// `text` laid out in `placement` by the target and registered, in the
    /// canvas's environment; `None` when the render thread is gone, the
    /// text has nothing to draw, or the target cannot lay the text out (it
    /// has no text stack, or a font of the text is refused), which is
    /// logged.
    #[cfg(feature = "text")]
    fn text(&self, text: StyledStr, placement: TextPlacement) -> Option<RegisteredText> {
        let env = self.session.shared.upgrade()?.env.clone();
        match self.resources.text(text, placement, env) {
            Ok(registered) => registered,
            Err(ResourceError::Lost) => None,
            Err(error) => {
                tracing::error!("canvas text was refused; it is not drawn: {error}");
                None
            }
        }
    }

    /// Records a text command: the target's layout of the current text,
    /// placed by a live transform.
    ///
    /// A new text or a new way to lay it out is a new registration, so the
    /// part records again rather than update a slot. The watches live as
    /// long as this recording of the part; a moved origin alone follows the
    /// transform.
    #[cfg(feature = "text")]
    fn record_text(
        &mut self,
        recorder: &mut Recorder,
        text: &Computed<StyledStr>,
        placement: &Computed<TextPlacement>,
    ) {
        let current = text.snapshot();
        let laid_out = placement.snapshot();
        // Every new text is a new layout.
        let text_guard: BoxWatcherGuard = text.watch(self.restale_if(|_: &StyledStr| true));
        let placement_guard: BoxWatcherGuard = placement.watch(
            self.restale_if(move |placement: &TextPlacement| !placement.same_layout(&laid_out)),
        );
        recorder.keep(text_guard);
        recorder.keep(placement_guard);
        let Some(registered) = self.text(current, laid_out) else {
            return;
        };
        let width = registered.size().width;
        let corner = placement
            .map(move |placement: TextPlacement| {
                let corner = placement.corner(width);
                Affine2::translate(corner.x, corner.y)
            })
            .computed();
        // A layout registered on another target has no id here: the text
        // is not drawn.
        let Some(layout) = self.resources.name(registered.layout()) else {
            return;
        };
        recorder.text(layout, self.transform(&corner));
    }

    fn drawing(&mut self, drawing: &Drawing) -> Option<draw::Picture> {
        let (picture, held) = self.session.drawing(drawing)?;
        self.resources.hold(&held);
        Some(picture)
    }
}

fn replay(recording: &Recording, recorder: &mut Recorder, cx: &mut Replay<'_, '_>) {
    for node in &recording.nodes {
        match node {
            Node::Fill { shape, paint } => {
                if let Some(paint) = cx.paint(paint) {
                    recorder.fill(cx.shape(shape), paint);
                }
            }
            Node::Stroke {
                shape,
                style,
                paint,
            } => {
                if let Some(paint) = cx.paint(paint) {
                    let style = cx.gate(style, |style, _| Some(style.lower()));
                    recorder.stroke(cx.shape(shape), style, paint);
                }
            }
            Node::Shadow { shape, shadow } => {
                let shadow = cx.gate(shadow, |shadow, _| Some(shadow.lower()));
                recorder.shadow(cx.shape(shape), shadow);
            }
            Node::Image {
                image,
                dst,
                sampling,
            } => {
                let current = image.snapshot();
                // A new image is a new registration: the part records
                // again rather than update a slot. The watch lives as long
                // as this recording of the part.
                let shared = Weak::clone(&cx.session.shared);
                let part = Weak::clone(&cx.part);
                let swapped = current.clone();
                let guard: BoxWatcherGuard = image.watch(move |change| {
                    if *change.value() != swapped
                        && let (Some(shared), Some(part)) = (shared.upgrade(), part.upgrade())
                    {
                        part.mark_stale(&shared);
                    }
                });
                recorder.keep(guard);
                if let Some(id) = cx.image(&current) {
                    let dst = cx.gate(dst, |dst, _| Some(lower_rect(*dst)));
                    recorder.image(id, dst, sampling.lower());
                }
            }
            Node::Glyphs { run, paint } => {
                if cx.font(&run.snapshot().font).is_none() {
                    continue;
                }
                let Some(paint) = cx.paint(paint) else {
                    continue;
                };
                let run = cx.gate(run, |run, names| {
                    names.font(&run.font).map(|font| run.lower(font))
                });
                recorder.glyphs(run, paint);
            }
            #[cfg(feature = "text")]
            Node::Text { text, placement } => cx.record_text(recorder, text, placement),
            Node::Draw { drawing, transform } => {
                if let Some(picture) = cx.drawing(drawing) {
                    recorder.picture(&picture, cx.transform(transform));
                }
            }
            Node::Clip { shape, body } => {
                let shape = cx.shape(shape);
                recorder.clip(shape, |recorder| replay(body, recorder, cx));
            }
            Node::Transform { transform, body } => {
                let transform = cx.transform(transform);
                recorder.transform(transform, |recorder| replay(body, recorder, cx));
            }
            Node::Layer { layer, body } => {
                let group = cx.gate(layer, |layer, _| Some(layer.lower()));
                recorder.group(group, |recorder| replay(body, recorder, cx));
            }
            Node::Part(part) => {
                let session = cx.session;
                part.install(recorder, &mut |part, recorder| {
                    session.record(part, recorder);
                });
            }
            Node::Each(list) => {
                let session = cx.session;
                list.install(recorder, &mut |part, recorder| {
                    session.record(part, recorder);
                });
            }
            Node::Accessibility(_) => {}
        }
    }
}

/// Engine-generation state for a mounted [`CanvasView`](super::CanvasView).
///
/// Bound to the [`SceneResources`] instance it last recorded against; dropping
/// it or binding it to a replacement [`SceneResources`] resets cached drawings
/// and region handles while preserving the canvas's mounted signals, clocks,
/// and invalidator.
#[derive(Default)]
pub struct CanvasSession {
    drawings: RefCell<HashMap<usize, Cached>>,
    target: Option<usize>,
}

impl fmt::Debug for CanvasSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CanvasSession").finish_non_exhaustive()
    }
}

impl CanvasSession {
    /// Creates an uninstalled session ready for its first target.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// A mounted canvas: its retained recording, installed as one region per
/// part, and its semantic attributes and input hooks.
pub struct CanvasScene {
    shared: Rc<Shared>,
    root: Rc<Part>,
    /// The first presented frame's instant: what [`Cx::time`] counts from.
    mounted: Option<Instant>,
    intrinsic: Computed<Option<Size>>,
    label: Computed<Option<Str>>,
    value: Computed<Option<Str>>,
    #[cfg(feature = "input")]
    input: Option<super::CanvasInputHandler>,
    #[cfg(feature = "input")]
    caret: Option<super::CanvasCaretQuery>,
    #[cfg(feature = "input")]
    cursor: Option<super::CanvasCursorQuery>,
    /// Holds the canvas's [`CanvasSize`] until the canvas unmounts.
    _size_claim: Claim,
}

impl CanvasScene {
    /// Runs the canvas's closure — once, for this mount — and keeps what it
    /// recorded.
    pub(crate) fn mount(canvas: Canvas, env: &Environment) -> Self {
        let Canvas {
            body,
            intrinsic,
            label,
            value,
            #[cfg(feature = "input")]
            input,
            #[cfg(feature = "input")]
            caret,
            #[cfg(feature = "input")]
            cursor,
            size,
        } = canvas;
        let size_claim = size.claim();
        let shared = Shared::new(env.clone(), size.cell());
        let mut cx = Cx::new(Rc::clone(&shared));
        body(&mut cx);
        let root = Part::new(cx.finish());
        Self {
            shared,
            root,
            mounted: None,
            intrinsic,
            label,
            value,
            #[cfg(feature = "input")]
            input,
            #[cfg(feature = "input")]
            caret,
            #[cfg(feature = "input")]
            cursor,
            _size_claim: size_claim,
        }
    }

    /// Follows the box, scale factor, and frame clock while something observes it.
    fn follow(&mut self, frame: SceneFrame) {
        let time = frame.time();
        let mounted = *self.mounted.get_or_insert(time);
        self.shared.advance_clocks(time, mounted);
        let size = frame.size();
        if self.shared.size.snapshot() != size {
            self.shared.size.set(&Context::from(size));
        }
        let scale_factor = frame.scale_factor();
        if self.shared.scale_factor.snapshot().to_bits() != scale_factor.to_bits() {
            self.shared.scale_factor.set(&Context::from(scale_factor));
        }
    }

    fn bind_session<'s>(
        &'s self,
        state: &'s mut CanvasSession,
        resources: &'s SceneResources,
    ) -> Session<'s> {
        let id = resources.table_id();
        if state.target == Some(id) {
            // A drawing nothing holds any more cannot be drawn again.
            state
                .drawings
                .borrow_mut()
                .retain(|_, cached| cached.drawing.is_alive());
        } else {
            state.drawings.borrow_mut().clear();
            drop(self.root.handle.borrow_mut().take());
            state.target = Some(id);
        }
        Session {
            resources,
            shared: Rc::downgrade(&self.shared),
            drawings: &state.drawings,
            statuses: RefCell::new(Vec::new()),
        }
    }

    pub(crate) fn prepare(
        &mut self,
        state: &mut CanvasSession,
        resources: &SceneResources,
        frame: SceneFrame,
    ) -> SceneUpdate {
        self.follow(frame);
        if state.target != Some(resources.table_id()) {
            state.drawings.borrow_mut().clear();
            drop(self.root.handle.borrow_mut().take());
            state.target = None;
            return SceneUpdate::Record;
        }
        let installed = self
            .root
            .handle
            .borrow()
            .as_ref()
            .is_some_and(draw::Region::is_recorded);
        if !installed {
            return SceneUpdate::Record;
        }
        self.shared.flush_structure();
        let session = self.bind_session(state, resources);
        // Each stale region records again in the order it changed; one
        // inside a region recorded again since is already current.
        for stale in self.shared.take_stale() {
            match stale {
                Stale::Part(part) => {
                    if let Some(part) = part.upgrade() {
                        part.rerecord(&mut |part, recorder| session.record(part, recorder));
                    }
                }
                Stale::Each(list) => {
                    if let Some(list) = list.upgrade() {
                        list.apply(&mut |part, recorder| session.record(part, recorder));
                    }
                }
            }
        }
        session.publish_statuses();
        SceneUpdate::Retained {
            next: self.shared.frame_request(frame.time()),
        }
    }

    pub(crate) fn record(
        &mut self,
        state: &mut CanvasSession,
        recorder: &mut Recorder,
        resources: &SceneResources,
        frame: SceneFrame,
    ) -> NextFrame {
        self.follow(frame);
        self.shared.flush_structure();
        // A fresh recording installs every part anew.
        self.shared.clear_stale();
        let session = self.bind_session(state, resources);
        self.root.install(recorder, &mut |part, recorder| {
            session.record(part, recorder);
        });
        session.publish_statuses();
        self.shared.frame_request(frame.time())
    }

    pub(crate) fn set_invalidator(&self, invalidator: Option<RedrawHandle>) {
        self.shared.set_invalidator(invalidator);
    }

    pub(crate) const fn intrinsic_size(&self) -> &Computed<Option<Size>> {
        &self.intrinsic
    }

    pub(crate) const fn label(&self) -> &Computed<Option<Str>> {
        &self.label
    }

    pub(crate) const fn value(&self) -> &Computed<Option<Str>> {
        &self.value
    }

    pub(crate) fn set_size(&self, size: Size) {
        if self.shared.size.snapshot() != size {
            self.shared.size.set(&Context::from(size));
        }
    }

    pub(crate) fn accessibility_revision(&self) -> Computed<u64> {
        Computed::new(self.shared.accessibility_revision.clone())
    }

    pub(crate) fn accessibility_children(&self) -> Vec<CanvasAccessibilityElement> {
        self.shared.flush_structure();
        if !self.shared.has_accessibility() {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        self.root.recording.borrow().collect_accessibility(
            kurbo::Affine::IDENTITY,
            &mut seen,
            &mut out,
        );
        out
    }

    #[cfg(feature = "input")]
    pub(crate) const fn wants_input_events(&self) -> bool {
        self.input.is_some()
    }

    #[cfg(feature = "input")]
    pub(crate) fn input(
        &self,
        event: &crate::input::SurfaceInputEvent,
    ) -> crate::input::SurfaceInputHandling {
        self.input
            .as_ref()
            .map_or(crate::input::SurfaceInputHandling::Ignored, |handler| {
                handler(event)
            })
    }

    #[cfg(feature = "input")]
    pub(crate) fn ime_caret(&self) -> Option<crate::draw::kurbo::Rect> {
        self.caret
            .as_ref()
            .and_then(|query| query())
            .map(super::geometry::lower_rect)
    }

    #[cfg(feature = "input")]
    pub(crate) fn cursor_style(&self) -> Option<waterui_interaction::cursor::CursorStyle> {
        self.cursor.as_ref().and_then(|query| query())
    }
}
