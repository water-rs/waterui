//! Hydrolysis's realization of the theme's chrome primitives
//! ([`Chrome`](crate::theme::Chrome)) and of the [`Driven`] values a look
//! hands out.
//!
//! A [`LiveChrome`] records a widget part's chrome once, as live sources
//! the node's program lists around the widget's content: the surface below
//! it (elevation, fill or backdrop material, border, custom parts) and the
//! interaction layers above it (state layer, ripple waves, wash, focus
//! ring). Every value that follows the widget's inputs is an [`Operand`] —
//! a signal the recording subscribes to — so a hover, press or focus change
//! retargets operands under the chrome's [`Motion`] and the engine animates
//! the recorded commands in place: nothing re-records, no node is marked
//! and no layout pass runs. A signal a [`Driven`] value follows — a theme
//! token, a colour that depends on the widget's selection — retargets the
//! same operands under the animation its change carries.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::{Rc, Weak};

use cherenkov_record::{
    BackdropMaterial, ColorStop, Content, ContentShader, Draw as _, Fixed, LayoutSize,
    MaterialEffect, MaterialScope, Paint, RadialGradient, Recorder, Shadow, ShapeData, Stroke,
    WorkingColor,
};
use kurbo::{Affine, Point, Rect, RoundedRectRadii, Vec2};
use nami::{Computed, Signal};
use waterui_animation::animation::{Animation, ChangeAnimation};
use waterui_core::Environment;
use waterui_interaction::interaction::InteractionState;

use crate::renderer::interaction_layers::MAX_PRESS_WAVES;
use crate::renderer::mount::ScopeKey;
use crate::renderer::recording::{LoweredResources, SceneResources};
use crate::renderer::{HydrolysisRenderer, RenderContext};
use crate::text::TextEngine;
use crate::theme::live::Operand;
use crate::theme::{
    Change, Chrome, Corners, CustomPart, DragDeformation, Driven, Elevation, Fill, FocusIndicator,
    Inputs, InteractionMotion, LayerRotation, LiveDriven, Motion, RealizedCustom, Retarget, Ripple,
    Surface, Wash, windowed_keyframes,
};
use crate::time::Instant;
use waterui_graphics::color::Color;

/// Content a node's program lists as a live item: recorded once into its
/// own engine layer and kept while the program lists the same source.
///
/// A source may contain fixed commands or operands read as signals. Signal
/// updates reach the engine without another recording. The mount re-records
/// only when the program lists a different source in its place, or when the
/// node mounts on a new engine surface.
pub trait LiveSource {
    /// Records the source's commands into `recorder`, in the record space of
    /// the item's transform. Returned registrations stay alive with the
    /// installed content, including while its retirement is pending.
    fn record(
        &self,
        recorder: &mut Recorder,
        resources: &SceneResources,
    ) -> Option<LoweredResources>;

    /// The source's content, recorded by the source itself rather than
    /// into the layer's recorder: a [`LayeredParts`] segment is one part of
    /// a layered recording ([`Content::record_layered`]), which a plain
    /// recorder cannot open. The mount installs it in place of calling
    /// [`Self::record`]; `None`, the default, records through it.
    fn content(&self) -> Option<Content> {
        None
    }

    /// Fixed content available to scene inspection, when this source owns a recording.
    fn recording(&self) -> Option<&crate::renderer::recording::Recording> {
        None
    }

    /// The rotations the engine runs on the source's layers, innermost
    /// first, each nested in the next. The mount binds each to a layer's
    /// rotation property each time it records the source.
    fn rotations(&self) -> Vec<LayerRotation> {
        Vec::new()
    }

    /// The point the rotation layers turn about, in the layer's own space.
    fn pivot(&self) -> Vec2 {
        Vec2::ZERO
    }
}

/// The focused editor's caret, retained across animation ticks.
#[cfg(any(feature = "text-field", feature = "secure-field"))]
pub(super) struct LiveCaret {
    rect: Operand<Rect>,
    clip: Operand<Rect>,
    paint: Operand<Paint>,
    group: Operand<cherenkov_record::Group>,
}

#[cfg(any(feature = "text-field", feature = "secure-field"))]
impl LiveCaret {
    pub(super) fn new(rect: Rect, clip: Rect, paint: Paint, alpha: f32) -> Self {
        Self {
            rect: Operand::new(rect),
            clip: Operand::new(clip),
            paint: Operand::new(paint),
            group: Operand::new(cherenkov_record::Group::new().opacity(alpha)),
        }
    }

    pub(super) fn update(&self, rect: Rect, clip: Rect, paint: Paint, alpha: f32) {
        self.rect.set(rect, None);
        self.clip.set(clip, None);
        self.paint.set(paint, None);
        self.group
            .set(cherenkov_record::Group::new().opacity(alpha), None);
    }
}

#[cfg(any(feature = "text-field", feature = "secure-field"))]
impl LiveSource for LiveCaret {
    fn record(
        &self,
        recorder: &mut Recorder,
        _resources: &SceneResources,
    ) -> Option<LoweredResources> {
        recorder.clip(self.clip.live(), |recorder| {
            recorder.group(self.group.live(), |recorder| {
                recorder.fill(self.rect.live(), self.paint.live());
            });
        });
        None
    }
}

/// A look's recording of its parts, which may declare backdrop materials.
pub type PartsBody = Rc<dyn Fn(&mut Recorder)>;

/// The paint a label's default-coloured text runs draw in, live: the text a
/// widget places as a retained sub-view under an environment carrying it
/// records its runs against this paint, so the label follows the widget's
/// label colour operand without recording again.
#[derive(Clone)]
pub struct LabelPaint(pub Computed<Paint>);

/// Look parts whose recording may declare backdrop materials
/// ([`Recorder::backdrop_material`]), recorded once with every operand
/// live: the recording splits at each material, the material becomes a
/// chrome member the program lists, and the content between two materials
/// becomes a live source of its own.
///
/// The widget keeps it, in a [`PartRuns`], while its parts stay the same,
/// so the program lists the same sources on every record, the mount keeps
/// their contents, and a value or interaction change reaches the engine
/// only through the parts' operands.
pub struct LayeredParts {
    /// The content below the first material, then the content above each
    /// material; `None` where the parts recorded nothing.
    segments: Vec<Option<Rc<dyn LiveSource>>>,
    /// The materials, in recording order.
    materials: Vec<BackdropMaterial>,
}

impl LayeredParts {
    /// `body` recorded under `scope`.
    fn new(scope: MaterialScope, body: &PartsBody) -> Self {
        let layered = Content::record_layered(&LayoutSize::new(), scope, |recorder| body(recorder));
        let segment = |index: usize, content: Content| -> Option<Rc<dyn LiveSource>> {
            (!content.is_empty()).then(|| -> Rc<dyn LiveSource> {
                Rc::new(Segment {
                    body: Rc::clone(body),
                    scope,
                    index,
                    recorded: RefCell::new(Some(content)),
                })
            })
        };
        let mut segments = Vec::with_capacity(layered.runs.len() + 1);
        let mut materials = Vec::with_capacity(layered.runs.len());
        segments.push(segment(0, layered.below));
        for (index, run) in layered.runs.into_iter().enumerate() {
            materials.push(run.material);
            segments.push(segment(index + 1, run.above));
        }
        Self {
            segments,
            materials,
        }
    }

    /// Lists the parts in `ctx`: the content below the first material, then
    /// each material as a chrome member with the content above it.
    pub(crate) fn push<E: crate::text::TextEngine>(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
    ) {
        // A member whose ancestry is fully transparent holds no membership:
        // the group belongs to its visible members.
        let visible = renderer.record_alpha() > 0.0;
        let (below, above) = self
            .segments
            .split_first()
            .expect("layered parts hold the content below their first material");
        if let Some(below) = below {
            renderer.push_live(ctx, below);
        }
        for (material, above) in self.materials.iter().zip(above) {
            renderer
                .program()
                .push_chrome(material.clone(), ctx.local(), visible);
            if let Some(above) = above {
                renderer.push_live(ctx, above);
            }
        }
    }
}

/// Splits a sequence of look parts, given by their opacities in paint
/// order, into the runs they record in: the parts drawn whole next to each
/// other record together, and a part with an opacity of its own records
/// alone, its run carrying the operand.
pub fn opacity_runs(
    opacities: impl IntoIterator<Item = Option<Operand<f32>>>,
) -> Vec<(Option<Operand<f32>>, Range<usize>)> {
    let mut runs: Vec<(Option<Operand<f32>>, Range<usize>)> = Vec::new();
    for (index, opacity) in opacities.into_iter().enumerate() {
        match (opacity, runs.last_mut()) {
            (None, Some((None, whole))) => whole.end = index + 1,
            (opacity, _) => runs.push((opacity, index..index + 1)),
        }
    }
    runs
}

/// One step of a widget's look parts, in paint order: content recorded
/// with the steps around it, or a part with an opacity of its own.
pub struct PartStep {
    opacity: Option<Operand<f32>>,
    record: PartsBody,
}

impl PartStep {
    /// Content drawn whole, recorded with the steps around it.
    #[cfg(any(feature = "picker", feature = "navigation"))]
    pub(crate) fn content(record: impl Fn(&mut Recorder) + 'static) -> Self {
        Self {
            opacity: None,
            record: Rc::new(record),
        }
    }

    /// Part `index` of the parts `parts` reads from `owner`, recorded on the
    /// frame `frame` reads from it.
    pub(crate) fn part<O: 'static, V: 'static>(
        owner: &Rc<O>,
        index: usize,
        parts: impl Fn(&O) -> &[RealizedCustom<V>] + 'static,
        frame: impl Fn(&O) -> Rect + 'static,
    ) -> Self {
        let opacity = parts(owner)[index].opacity().cloned();
        let owner = Rc::clone(owner);
        Self {
            opacity,
            record: Rc::new(move |recorder: &mut Recorder| {
                parts(&owner)[index].record(recorder, frame(&owner));
            }),
        }
    }

    /// Every part of the parts `parts` reads from `owner`, in paint order,
    /// recorded on the frame `frame` reads from it.
    pub(crate) fn parts<O: 'static, V: 'static>(
        owner: &Rc<O>,
        parts: impl Fn(&O) -> &[RealizedCustom<V>] + Clone + 'static,
        frame: impl Fn(&O) -> Rect + Clone + 'static,
    ) -> impl Iterator<Item = Self> {
        let count = parts(owner).len();
        let owner = Rc::clone(owner);
        (0..count).map(move |index| Self::part(&owner, index, parts.clone(), frame.clone()))
    }
}

/// A widget's look parts recorded in runs: the steps drawn whole record
/// together, as one [`LayeredParts`], and a part with an opacity of its own
/// records alone, listed in a live scope whose layer opacity follows the
/// part's. A part's opacity changing records nothing; at opacity 0 the
/// engine skips the part's layer, a backdrop material in it included.
///
/// Steps that are all drawn whole are one run, listed exactly as a
/// [`LayeredParts`] is.
pub struct PartRuns {
    scope: MaterialScope,
    runs: Vec<(Option<Operand<f32>>, LayeredParts)>,
}

impl PartRuns {
    /// The runs `steps` record under `scope`: those in `slot` when they
    /// recorded under it, otherwise `steps` recorded afresh, replacing
    /// them.
    pub(crate) fn ensure(
        slot: &mut Option<Self>,
        scope: MaterialScope,
        steps: impl FnOnce() -> Vec<PartStep>,
    ) -> &Self {
        if !slot.as_ref().is_some_and(|runs| runs.scope == scope) {
            *slot = Some(Self::new(scope, steps()));
        }
        slot.as_ref().expect("the part runs were just ensured")
    }

    fn new(scope: MaterialScope, steps: Vec<PartStep>) -> Self {
        let bodies: Rc<[PartsBody]> = steps.iter().map(|step| Rc::clone(&step.record)).collect();
        let runs = opacity_runs(steps.into_iter().map(|step| step.opacity))
            .into_iter()
            .map(|(opacity, range)| {
                let bodies = Rc::clone(&bodies);
                let body: PartsBody = Rc::new(move |recorder: &mut Recorder| {
                    for body in &bodies[range.clone()] {
                        body(recorder);
                    }
                });
                (opacity, LayeredParts::new(scope, &body))
            })
            .collect();
        Self { scope, runs }
    }

    /// Lists the runs in `ctx`, in paint order; the live scope of the run
    /// at `index` is keyed `role`, `index`.
    pub(crate) fn push<E: crate::text::TextEngine>(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
        role: &'static str,
    ) {
        for (index, (opacity, parts)) in self.runs.iter().enumerate() {
            let key = crate::renderer::mount::ScopeKey {
                role,
                item: index as u64,
            };
            renderer.with_part_opacity(key, opacity.as_ref(), ctx, |renderer| {
                parts.push(renderer, ctx);
            });
        }
    }
}

/// One content of a [`LayeredParts`] recording, between two of its
/// materials.
struct Segment {
    body: PartsBody,
    scope: MaterialScope,
    /// The segment's place: `0` below the first material, `n` above the
    /// `n`th.
    index: usize,
    /// The content the parts recorded when they were realized, until the
    /// mount installs it; a later install records the parts again.
    recorded: RefCell<Option<Content>>,
}

impl LiveSource for Segment {
    fn record(
        &self,
        _recorder: &mut Recorder,
        _resources: &SceneResources,
    ) -> Option<LoweredResources> {
        waterui_core::contract_violation!(
            "a layered look part's segment installs its own content; recording it into another \
             recorder drops it"
        );
        None
    }

    fn content(&self) -> Option<Content> {
        if let Some(content) = self.recorded.borrow_mut().take() {
            return Some(content);
        }
        let body = &self.body;
        let layered =
            Content::record_layered(&LayoutSize::new(), self.scope, |recorder| body(recorder));
        let Some(above) = self.index.checked_sub(1) else {
            return Some(layered.below);
        };
        let runs = layered.runs.len();
        let content = layered.runs.into_iter().nth(above).map(|run| run.above);
        if content.is_none() {
            waterui_core::contract_violation!(
                "a look's parts declared {runs} backdrop materials, fewer than the {} they \
                 declared when they were realized; the content above the missing one is not drawn",
                self.index
            );
        }
        Some(content.unwrap_or_else(|| Content::record(&LayoutSize::new(), |_| {})))
    }
}

struct BorderOperands {
    shape: Operand<ShapeData>,
    stroke: Operand<Stroke>,
    paint: Operand<Paint>,
}

struct WaveOperands {
    shape: Operand<ShapeData>,
    paint: Operand<Paint>,
    /// The opacity the wave's paint is heading to, so a colour change
    /// recolours it at the same opacity.
    opacity: Cell<f32>,
}

struct RingOperands {
    shape: Operand<ShapeData>,
    stroke: Stroke,
    paint: Operand<Paint>,
    color: Computed<WorkingColor>,
}

struct WashOperands {
    paint: Operand<Paint>,
    color: Computed<WorkingColor>,
    radius: f64,
    /// Where the current or last press landed, in the widget's space.
    center: Cell<Point>,
}

impl WashOperands {
    /// The wash at rest over `frame`, resolving its colour in `env`.
    fn new(wash: &Wash, frame: Rect, env: &Environment) -> Self {
        let color = wash.color.resolve(env);
        let center = frame.center();
        let radius = f64::from(wash.radius);
        Self {
            paint: Operand::new(wash_paint(center, radius, color.snapshot(), 0.0)),
            color,
            radius,
            center: Cell::new(center),
        }
    }
}

/// How the surface is filled.
enum FillOperands {
    Paint(Operand<Paint>),
    Backdrop(Operand<MaterialEffect>),
}

/// A [`Surface`]'s live operands: its silhouette, fill, border and
/// elevation, which a chrome retargets and a surface drawn at rest
/// ([`record_surface_at_rest`]) records once.
struct SurfaceOperands {
    shape: Operand<ShapeData>,
    fill: FillOperands,
    border: Option<BorderOperands>,
    /// The key and ambient shadows; `None` when the surface never elevates.
    elevation: Option<(Operand<Shadow>, Operand<Shadow>)>,
    /// The per-member content-effect uniforms; `None` when the surface applies
    /// no content effect.
    content_effect: Option<Operand<MaterialEffect>>,
}

impl SurfaceOperands {
    /// The operands of `surface` at `inputs`, over the `silhouette` of
    /// `corners`. `elevates` says whether the surface ever casts a shadow.
    fn new(
        surface: &Surface,
        inputs: &Inputs<'_, ()>,
        silhouette: Rect,
        corners: Corners,
        elevates: bool,
    ) -> Self {
        let shape = surface.shape();
        let border = surface.get_border().map(|border| {
            let resolved = border.target(inputs);
            BorderOperands {
                shape: Operand::new(shape.outset(silhouette, corners, -resolved.width / 2.0)),
                stroke: Operand::new(Stroke::new(f64::from(resolved.width))),
                paint: Operand::new(resolved.paint),
            }
        });
        let elevation = elevates.then(|| {
            let resolved = surface.get_elevation().target(inputs);
            (Operand::new(resolved.key), Operand::new(resolved.ambient))
        });
        let fill = match surface.fill() {
            Fill::Paint(paint) => FillOperands::Paint(Operand::new(paint.target(inputs))),
            Fill::Backdrop(backdrop) => {
                FillOperands::Backdrop(Operand::new(backdrop.effect().target(inputs)))
            }
        };
        let content_effect = surface
            .get_content_effect()
            .map(|effect| Operand::new(effect.effect().target(inputs)));
        Self {
            shape: Operand::new(shape.shape(silhouette, corners)),
            fill,
            border,
            elevation,
            content_effect,
        }
    }

    /// Records what lies beneath a backdrop material: the elevation's
    /// shadows, and a paint fill with its border.
    fn record_below(&self, recorder: &mut Recorder) {
        if let Some((key, ambient)) = &self.elevation {
            recorder.shadow(self.shape.live(), ambient.live());
            recorder.shadow(self.shape.live(), key.live());
        }
        if let FillOperands::Paint(paint) = &self.fill {
            recorder.fill(self.shape.live(), paint.live());
            self.record_border(recorder);
        }
    }

    fn record_border(&self, recorder: &mut Recorder) {
        if let Some(border) = &self.border {
            recorder.stroke(
                border.shape.live(),
                border.stroke.live(),
                border.paint.live(),
            );
        }
    }

    /// Records the backdrop material of `surface`'s fill; nothing for a
    /// paint fill.
    fn record_backdrop(&self, recorder: &mut Recorder, surface: &Surface) {
        if let (FillOperands::Backdrop(effect), Fill::Backdrop(backdrop)) =
            (&self.fill, surface.fill())
        {
            recorder.backdrop_material(
                self.shape.live(),
                backdrop.shader(),
                backdrop.capture(),
                effect.live(),
            );
        }
    }

    /// Records the whole surface: what lies beneath, the backdrop material
    /// and the border over it.
    fn record(&self, recorder: &mut Recorder, surface: &Surface) {
        self.record_below(recorder);
        if matches!(self.fill, FillOperands::Backdrop(_)) {
            self.record_backdrop(recorder, surface);
            self.record_border(recorder);
        }
    }
}

/// Records `surface` at rest over `frame`: its elevation, fill and border,
/// as a chrome records the surface of a widget at rest.
///
/// A [`Fill::Backdrop`] surface declares its material as a chrome's does,
/// which only a recording opened with
/// [`Content::record_layered`](cherenkov_record::Content::record_layered)
/// takes.
pub fn record_surface_at_rest(surface: &Surface, recorder: &mut Recorder, frame: Rect) {
    let inputs = Inputs::at_rest(frame, InteractionState::empty(), &());
    let corners = surface.shape().corners().target(&inputs);
    let elevates = !surface.get_elevation().target(&inputs).is_none();
    SurfaceOperands::new(surface, &inputs, frame, corners, elevates).record(recorder, surface);
}

/// What moved the chrome's inputs, deciding each operand's animation.
#[derive(Clone, Copy)]
enum Retargeting<'a> {
    /// The interaction state moved from `old`.
    Interaction(InteractionState),
    /// A signal a value follows, or the press point, changed under this
    /// animation.
    Animated(Option<&'a Animation>),
}

/// Exponentially smoothed pointer drag velocity tracker (in logical points per
/// second) using a frame-rate-independent time constant (`tau = 40 ms`).
#[derive(Debug, Default, Clone, Copy)]
pub struct DragVelocity {
    last: Option<(Vec2, Instant)>,
    velocity: Option<Vec2>,
}

impl DragVelocity {
    /// Smoothing time constant in seconds (40 ms).
    const TAU_SECS: f64 = 0.04;

    pub(crate) const fn new() -> Self {
        Self {
            last: None,
            velocity: None,
        }
    }

    /// Seeds the tracker at drag start with zero initial velocity.
    pub(crate) const fn start(&mut self, offset: Vec2, at: Instant) {
        self.last = Some((offset, at));
        self.velocity = Some(Vec2::ZERO);
    }

    /// Samples a new drag `offset` at timestamp `at` and returns the smoothed
    /// velocity in logical points per second.
    pub(crate) fn sample(&mut self, offset: Vec2, at: Instant) -> Vec2 {
        let Some((prev_offset, prev_at)) = self.last else {
            self.start(offset, at);
            return Vec2::ZERO;
        };
        let dt = at.saturating_duration_since(prev_at).as_secs_f64();
        if dt <= 1e-6 {
            return self.velocity.unwrap_or(Vec2::ZERO);
        }
        let instant = (offset - prev_offset) / dt;
        let alpha = 1.0 - (-dt / Self::TAU_SECS).exp();
        let next = self
            .velocity
            .map_or(instant, |prev| prev + (instant - prev) * alpha);
        self.last = Some((offset, at));
        self.velocity = Some(next);
        next
    }

    /// The current smoothed velocity, or `None` when not dragging.
    pub(crate) const fn current(&self) -> Option<Vec2> {
        self.velocity
    }

    /// Clears the tracked drag history and velocity.
    pub(crate) const fn reset(&mut self) {
        self.last = None;
        self.velocity = None;
    }
}

/// One widget part's chrome, recorded once with live operands.
///
/// The widget keeps it across renders while its [`Chrome`] and bounds stay
/// the same; the interaction handles bound to the widget steer it between
/// renders through [`Self::set_flag`], [`Self::begin_wave`] and
/// [`Self::fade_wave`].
pub struct LiveChrome {
    spec: Chrome,
    /// The widget's bounds in its record space. Fixed for a chrome with parts
    /// recorded against its frame; a [`Self::follow_bounds`] chrome moves
    /// with the widget's bounds.
    bounds: Cell<Rect>,
    /// The chrome's frame in the widget's record space.
    frame: Cell<Rect>,
    state: Cell<InteractionState>,
    press_origin: Cell<Option<Point>>,
    press_point: Cell<Option<Point>>,
    drag: Cell<Option<Vec2>>,
    velocity: RefCell<DragVelocity>,
    /// The widget's own reported-state binding, kept current between
    /// renders so content resolving per-state values follows the chrome;
    /// `None` for a chrome whose owner reports its state itself.
    report: Option<nami::Binding<InteractionState>>,
    layer_color: Computed<WorkingColor>,
    surface: SurfaceOperands,
    tint: Operand<Paint>,
    waves: Option<(Ripple, [WaveOperands; MAX_PRESS_WAVES])>,
    wash: Option<WashOperands>,
    ring: Option<RingOperands>,
    /// The press scale about the frame's centre, for content that follows
    /// it.
    content_scale: Operand<Affine>,
    customs: Vec<RealizedCustom<()>>,
    /// A slider's parts over its value.
    slider: Option<LiveSlider>,
    /// The content styling realized live: the group opacity and the label
    /// colour when they vary.
    content: LiveContent,
    /// The subscriptions to the signals the chrome's values follow.
    guards: RefCell<Vec<Box<dyn Any>>>,
    /// How many times the mount recorded any of its live sources.
    #[cfg(test)]
    recordings: Cell<u32>,
}

impl std::fmt::Debug for LiveChrome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveChrome")
            .field("frame", &self.frame.get())
            .field("state", &self.state.get())
            .finish_non_exhaustive()
    }
}

/// Every interaction state, for resolving which values a surface can take.
fn every_state() -> impl Iterator<Item = InteractionState> {
    (0..=InteractionState::all().bits()).map(InteractionState::from_bits_truncate)
}

/// What a look styles in the content its chrome wraps: the group opacity
/// the whole widget draws at and the colour its label takes.
#[derive(Clone, Default)]
pub struct ChromeContent {
    pub group_opacity: Option<Driven<f32>>,
    pub label_color: Option<Driven<Color>>,
    /// A slider's parts over its value; the chrome's bounds are the row
    /// between the two ends of the track.
    pub slider: Option<SliderContent>,
}

/// What a slider's chrome records beyond its own layers: the look's parts
/// over the normalized value, and the bubble of its value indicator.
#[derive(Clone)]
pub struct SliderContent {
    /// The look's parts in paint order.
    pub parts: Vec<Rc<dyn CustomPart<f64>>>,
    /// The value normalized to the range, `0..=1`. The chrome follows it and
    /// holds the slider's live value; one instance per slider, whose
    /// identity the chrome is kept by.
    pub value: Rc<Computed<f64>>,
    /// Whether the parts draw mirrored about the row, in a right-to-left
    /// layout.
    pub mirrored: bool,
    /// The value indicator's bubble, when the slider has one.
    pub indicator: Option<IndicatorContent>,
}

/// A slider's value indicator bubble: where it rests and how far it follows
/// the knob.
#[derive(Clone)]
pub struct IndicatorContent {
    /// The look's container part, recorded on [`Self::rest`].
    pub container: Rc<dyn CustomPart<f64>>,
    /// The bubble's frame centred on the value's start of the track.
    pub rest: Rect,
    /// The least and greatest x the bubble's centre reaches, so it stays in
    /// the slider's bounds.
    pub limits: (f64, f64),
}

impl SliderContent {
    /// Whether `other` is this content: the same parts, value and bubble.
    fn same(&self, other: &Self) -> bool {
        self.parts.len() == other.parts.len()
            && self
                .parts
                .iter()
                .zip(&other.parts)
                .all(|(a, b)| Rc::ptr_eq(a, b))
            && Rc::ptr_eq(&self.value, &other.value)
            && self.mirrored == other.mirrored
            && match (&self.indicator, &other.indicator) {
                (Some(a), Some(b)) => {
                    Rc::ptr_eq(&a.container, &b.container)
                        && a.rest == b.rest
                        && a.limits == b.limits
                }
                (None, None) => true,
                _ => false,
            }
    }
}

/// A [`SliderContent`] realized: the look's parts as live operands, and the
/// slider's value.
struct LiveSlider {
    source: SliderContent,
    /// The normalized value the parts show.
    value: Cell<f64>,
    /// The normalized value when the current press landed, for a drag that
    /// moves the value relative to it.
    press_value: Cell<f64>,
    /// The offset of an active drag from where it was pressed.
    drag: Cell<Option<Vec2>>,
    /// Signed drag travel (pt) past the slider's normalized `[0, 1]` ends.
    overscroll: Cell<Vec2>,
    /// Exponentially smoothed pointer drag velocity in logical points per
    /// second.
    velocity: RefCell<DragVelocity>,
    parts: Vec<RealizedCustom<f64>>,
    indicator: Option<LiveIndicator>,
}

/// The value indicator realized: its container, and the operands that show
/// it while the slider is held and move it along with the knob.
struct LiveIndicator {
    container: RealizedCustom<f64>,
    opacity: Operand<f32>,
    offset: Operand<Affine>,
}

impl LiveSlider {
    fn new(content: &SliderContent, frame: Rect, state: InteractionState) -> Self {
        let value = content.value.snapshot();
        let inputs = Inputs {
            frame,
            state,
            value: &value,
            drag: None,
            press_point: None,
            velocity: None,
            overscroll: Vec2::ZERO,
        };
        let parts = content
            .parts
            .iter()
            .map(|part| part.realize(&inputs))
            .collect();
        let indicator = content.indicator.as_ref().map(|indicator| LiveIndicator {
            container: indicator.container.realize(&Inputs {
                frame: indicator.rest,
                ..inputs
            }),
            opacity: Operand::new(Self::indicator_opacity(state)),
            offset: Operand::new(Self::indicator_offset(content, frame, value)),
        });
        Self {
            source: content.clone(),
            value: Cell::new(value),
            press_value: Cell::new(value),
            drag: Cell::new(None),
            overscroll: Cell::new(Vec2::ZERO),
            velocity: RefCell::new(DragVelocity::new()),
            parts,
            indicator,
        }
    }

    /// The indicator shows while the slider is held.
    const fn indicator_opacity(state: InteractionState) -> f32 {
        if state.contains(InteractionState::PRESSED) && !state.contains(InteractionState::DISABLED)
        {
            1.0
        } else {
            0.0
        }
    }

    /// The indicator's offset from its resting place for `value`: following
    /// the knob along the row `frame`, held inside its limits.
    fn indicator_offset(content: &SliderContent, frame: Rect, value: f64) -> Affine {
        let Some(indicator) = &content.indicator else {
            return Affine::IDENTITY;
        };
        let along = value * frame.width();
        let x = if content.mirrored {
            frame.x1 - along
        } else {
            frame.x0 + along
        };
        let (least, greatest) = indicator.limits;
        Affine::translate((x.clamp(least, greatest) - indicator.rest.center().x, 0.0))
    }

    /// Every look value the slider realizes as an operand, and whether it
    /// belongs to the value indicator's container, whose frame is the
    /// bubble.
    fn drivens(&self) -> impl Iterator<Item = (Rc<dyn Retarget<f64>>, bool)> + '_ {
        let parts = self
            .parts
            .iter()
            .flat_map(|part| part.drivens.iter().cloned().map(|driven| (driven, false)));
        let container = self
            .indicator
            .iter()
            .flat_map(|indicator| indicator.container.drivens.iter().cloned())
            .map(|driven| (driven, true));
        parts.chain(container)
    }
}

/// The states that change between renders: a content value varying with
/// them is realized live.
const LIVE_STATES: InteractionState = InteractionState::HOVERED
    .union(InteractionState::PRESSED)
    .union(InteractionState::FOCUSED);

/// The [`ChromeContent`] values that vary between renders — with hover,
/// press or focus over the widget's disabled and selected state, or with a
/// signal — realized as operands. A value that does not stays with the
/// widget's render.
struct LiveContent {
    /// The look's values this realizes.
    source: ChromeContent,
    /// The label paint in the chrome's colour space.
    resolved_color: Option<Driven<Paint>>,
    frame: Rect,
    group_opacity: Option<Rc<LiveDriven<f32, ()>>>,
    label_color: Option<Rc<LiveDriven<Paint, ()>>>,
}

/// Whether `driven` varies between renders over `state`'s disabled and
/// selected bits: with a signal, with hover, press or focus, or with any of
/// the widget's `values` (a value change is not a render).
pub fn varies_live<T: PartialEq + 'static, V: 'static>(
    driven: &Driven<T, V>,
    frame: Rect,
    state: InteractionState,
    values: &[V],
) -> bool {
    let base = state.difference(LIVE_STATES);
    let at = |live: InteractionState, value: &V| {
        driven.target(&Inputs::at_rest(frame, base.union(live), value))
    };
    let first = values.first().expect("a widget has at least one value");
    let rest = at(InteractionState::empty(), first);
    driven.follows_signal()
        || values.iter().any(|value| {
            every_state()
                .filter(|live| LIVE_STATES.contains(*live))
                .any(|live| at(live, value) != rest)
        })
}

impl LiveContent {
    fn new(
        content: &ChromeContent,
        frame: Rect,
        state: InteractionState,
        env: &Environment,
    ) -> Self {
        let inputs = Inputs::at_rest(frame, state, &());
        let resolved_color = content.label_color.as_ref().map(|color| {
            let env = env.clone();
            color.map(move |color| Paint::from(color.resolve(&env).snapshot()))
        });
        let group_opacity = content
            .group_opacity
            .as_ref()
            .filter(|opacity| varies_live(*opacity, frame, state, &[()]))
            .map(|opacity| Rc::new(LiveDriven::new(opacity.clone(), &inputs)));
        let label_color = resolved_color
            .as_ref()
            .filter(|color| varies_live(*color, frame, state, &[()]))
            .map(|color| Rc::new(LiveDriven::new(color.clone(), &inputs)));
        Self {
            source: content.clone(),
            resolved_color,
            frame,
            group_opacity,
            label_color,
        }
    }

    /// Whether this realizes `content`'s values in `state`: the same look
    /// values, live where they vary over `state`.
    fn realizes(&self, content: &ChromeContent, state: InteractionState) -> bool {
        fn same<T: 'static>(a: Option<&Driven<T>>, b: Option<&Driven<T>>) -> bool {
            match (a, b) {
                (Some(a), Some(b)) => a.same(b),
                (None, None) => true,
                _ => false,
            }
        }
        let opacity_live = self
            .source
            .group_opacity
            .as_ref()
            .is_some_and(|opacity| varies_live(opacity, self.frame, state, &[()]));
        let color_live = self
            .resolved_color
            .as_ref()
            .is_some_and(|color| varies_live(color, self.frame, state, &[()]));
        if opacity_live != self.group_opacity.is_some() || color_live != self.label_color.is_some()
        {
            return false;
        }
        same(
            self.source.group_opacity.as_ref(),
            content.group_opacity.as_ref(),
        ) && same(
            self.source.label_color.as_ref(),
            content.label_color.as_ref(),
        )
    }

    /// The operands' retargeting handles.
    fn drivens(&self) -> impl Iterator<Item = Rc<dyn Retarget<()>>> {
        let opacity = self
            .group_opacity
            .clone()
            .map(|live| live as Rc<dyn Retarget<()>>);
        let color = self
            .label_color
            .clone()
            .map(|live| live as Rc<dyn Retarget<()>>);
        opacity.into_iter().chain(color)
    }
}

fn set_windowed_operand<T: Clone + PartialEq + 'static>(
    operand: &Operand<T>,
    target: T,
    animation: Option<&Animation>,
    window: Option<(f64, f64)>,
    reverse: bool,
) {
    if let (Some(animation), Some(window)) = (animation, window) {
        let current = operand.snapshot();
        if current == target {
            return;
        }
        if let Some(track) = windowed_keyframes(current, target.clone(), animation, window, reverse)
        {
            operand.set_keyframed(target, track);
            return;
        }
    }
    operand.set(target, animation);
}

fn with_alpha(color: WorkingColor, opacity: f32) -> Paint {
    Paint::from(color.with_alpha(color.components[3] * opacity))
}

/// A radial falloff of `color` from `center` to transparent at `radius`.
fn wash_paint(center: Point, radius: f64, color: WorkingColor, opacity: f32) -> Paint {
    let mut gradient = RadialGradient::new(center, radius);
    gradient.stops = vec![
        ColorStop {
            offset: 0.0,
            color: color.with_alpha(color.components[3] * opacity),
        },
        ColorStop {
            offset: 1.0,
            color: color.with_alpha(0.0),
        },
    ];
    Paint::Radial(gradient)
}

impl LiveChrome {
    /// The chrome `spec` on `bounds` (the widget's record-space bounds), at
    /// rest in `state`, resolving its colours in `env`. `report` is the
    /// widget's reported-state binding.
    fn new(
        spec: Chrome,
        content: &ChromeContent,
        bounds: Rect,
        state: InteractionState,
        env: &Environment,
        report: Option<nami::Binding<InteractionState>>,
    ) -> Self {
        let frame = spec.frame(bounds);
        let slider = content
            .slider
            .as_ref()
            .map(|slider| LiveSlider::new(slider, frame, state));
        let content = LiveContent::new(content, frame, state, env);
        let inputs = Inputs::at_rest(frame, state, &());
        let surface = spec.surface();
        let (silhouette, corners) = Self::silhouette_of(&spec, &inputs);
        let shape = surface.shape();
        let elevation = surface.get_elevation();
        let elevates = elevation.follows_signal()
            || every_state().any(|state| {
                !elevation
                    .target(&Inputs::at_rest(frame, state, &()))
                    .is_none()
            });
        let operands = SurfaceOperands::new(surface, &inputs, silhouette, corners, elevates);
        let layer = spec.state_layer();
        let layer_color = layer.color.resolve(env);
        let color = layer_color.snapshot();
        let waves = spec.press().get_ripple().map(|ripple| {
            (
                ripple.clone(),
                core::array::from_fn(|_| WaveOperands {
                    shape: Operand::new(ShapeData::Circle(kurbo::Circle::new(frame.center(), 0.0))),
                    paint: Operand::new(with_alpha(color, 0.0)),
                    opacity: Cell::new(0.0),
                }),
            )
        });
        let wash = spec
            .press()
            .get_wash()
            .map(|wash| WashOperands::new(wash, frame, env));
        let ring = match spec.focus() {
            FocusIndicator::Ring {
                width,
                offset,
                color,
            } => {
                let color = color.resolve(env);
                Some(RingOperands {
                    shape: Operand::new(shape.outset(silhouette, corners, offset + width / 2.0)),
                    stroke: Stroke::new(f64::from(*width)),
                    paint: Operand::new(Self::ring_paint(color.snapshot(), state)),
                    color,
                })
            }
            FocusIndicator::Tint => None,
        };
        let customs = spec
            .customs()
            .iter()
            .map(|custom| custom.realize(&inputs))
            .collect();
        Self {
            surface: operands,
            tint: Operand::new(with_alpha(color, layer.opacity(state, spec.press()))),
            waves,
            wash,
            ring,
            content_scale: Operand::new(Self::content_transform(&spec, &inputs)),
            customs,
            slider,
            content,
            layer_color,
            guards: RefCell::new(Vec::new()),
            state: Cell::new(state),
            press_origin: Cell::new(None),
            press_point: Cell::new(None),
            drag: Cell::new(None),
            velocity: RefCell::new(DragVelocity::new()),
            report,
            spec,
            bounds: Cell::new(bounds),
            frame: Cell::new(frame),
            #[cfg(test)]
            recordings: Cell::new(0),
        }
    }

    /// Subscribes the chrome to every signal its values follow, so a change
    /// retargets its operands under the change's animation.
    fn subscribe(this: &Rc<Self>) {
        let notify: Rc<dyn Fn(Option<Animation>)> = {
            let weak: Weak<Self> = Rc::downgrade(this);
            Rc::new(move |animation: Option<Animation>| {
                if let Some(chrome) = weak.upgrade() {
                    chrome.retarget(Retargeting::Animated(animation.as_ref()));
                }
            })
        };
        let mut guards: Vec<Box<dyn Any>> = Vec::new();
        let surface = this.spec.surface();
        let drivens = [
            Some(surface.shape().corners().subscribe(Rc::clone(&notify))),
            surface
                .get_border()
                .map(|border| border.subscribe(Rc::clone(&notify))),
            Some(surface.get_elevation().subscribe(Rc::clone(&notify))),
            Some(match surface.fill() {
                Fill::Paint(paint) => paint.subscribe(Rc::clone(&notify)),
                Fill::Backdrop(backdrop) => backdrop.effect().subscribe(Rc::clone(&notify)),
            }),
            surface
                .get_content_effect()
                .map(|effect| effect.effect().subscribe(Rc::clone(&notify))),
        ];
        guards.extend(drivens.into_iter().flatten().flatten());
        let watch_color = |color: &Computed<WorkingColor>| -> Box<dyn Any> {
            let notify = Rc::clone(&notify);
            Box::new(color.watch(move |context| {
                notify(ChangeAnimation::of(context.metadata()).animation());
            }))
        };
        guards.push(watch_color(&this.layer_color));
        if let Some(ring) = &this.ring {
            guards.push(watch_color(&ring.color));
        }
        if let Some(wash) = &this.wash {
            guards.push(watch_color(&wash.color));
        }
        for driven in this.drivens() {
            let weak: Weak<Self> = Rc::downgrade(this);
            let target = Rc::downgrade(&driven);
            let notify: Rc<dyn Fn(Option<Animation>)> =
                Rc::new(move |animation: Option<Animation>| {
                    if let (Some(chrome), Some(target)) = (weak.upgrade(), target.upgrade()) {
                        target.retarget(&chrome.inputs(), Change::Animated(animation.as_ref()));
                    }
                });
            if let Some(guard) = driven.subscribe(notify) {
                guards.push(guard);
            }
        }
        if let Some(slider) = &this.slider {
            for (driven, in_indicator) in slider.drivens() {
                let weak: Weak<Self> = Rc::downgrade(this);
                let target = Rc::downgrade(&driven);
                let notify: Rc<dyn Fn(Option<Animation>)> =
                    Rc::new(move |animation: Option<Animation>| {
                        if let (Some(chrome), Some(target)) = (weak.upgrade(), target.upgrade()) {
                            chrome.retarget_slider_driven(
                                &*target,
                                in_indicator,
                                Change::Animated(animation.as_ref()),
                            );
                        }
                    });
                if let Some(guard) = driven.subscribe(notify) {
                    guards.push(guard);
                }
            }
            let weak: Weak<Self> = Rc::downgrade(this);
            guards.push(Box::new(slider.source.value.watch(move |context| {
                if let Some(chrome) = weak.upgrade() {
                    let (value, metadata) = context.into_parts();
                    chrome.set_value(value, ChangeAnimation::of(&metadata));
                }
            })));
        }
        *this.guards.borrow_mut() = guards;
    }

    fn inputs(&self) -> Inputs<'static, ()> {
        Inputs {
            frame: self.frame.get(),
            state: self.state.get(),
            value: &(),
            drag: self.drag.get(),
            press_point: self.press_point.get(),
            velocity: self.velocity.borrow().current(),
            overscroll: Vec2::ZERO,
        }
    }

    /// The effective uniform press scale factor in `state` on `frame`,
    /// honoring [`PressFeedback::max_growth`](crate::theme::PressFeedback::max_growth).
    fn scale_of(spec: &Chrome, frame: Rect, state: InteractionState) -> f64 {
        if state.contains(InteractionState::PRESSED) {
            spec.press().effective_scale(frame.size())
        } else {
            1.0
        }
    }

    /// Scaling by `scale` about `frame`'s centre.
    fn scale_about(frame: Rect, scale: f64) -> Affine {
        let center = frame.center().to_vec2();
        Affine::translate(center) * Affine::scale(scale) * Affine::translate(-center)
    }

    /// Combined content transform for `inputs`: capped press scale about the
    /// frame's centre composed with any active [`DragDeformation`] rubber-band
    /// lag and 2D area-preserving stretch.
    fn content_transform(spec: &Chrome, inputs: &Inputs<'_, ()>) -> Affine {
        let scale = Self::scale_of(spec, inputs.frame, inputs.state);
        let base = Self::scale_about(inputs.frame, scale);
        if let Some(deform) = spec.press().get_drag_deformation()
            && inputs.state.contains(InteractionState::PRESSED)
            && (inputs.drag.is_some() || inputs.velocity.is_some())
        {
            let drag = inputs.drag.unwrap_or(Vec2::ZERO);
            let velocity = inputs.velocity.unwrap_or(Vec2::ZERO);
            deform.transform(inputs.frame.center(), drag, velocity) * base
        } else {
            base
        }
    }

    /// The silhouette's rect and corners at `inputs`: the corners the
    /// shape drives, scaled with the frame by the capped press scale and
    /// deformed by any active [`DragDeformation`].
    fn silhouette_of(spec: &Chrome, inputs: &Inputs<'_, ()>) -> (Rect, Corners) {
        let corners = spec.surface().shape().corners().target(inputs);
        let scale = Self::scale_of(spec, inputs.frame, inputs.state);
        let frame = inputs.frame;
        let mut rect = if (scale - 1.0).abs() < f64::EPSILON {
            frame
        } else {
            Rect::from_center_size(frame.center(), frame.size() * scale)
        };
        let mut radii_scale = scale;
        if let Some(deform) = spec.press().get_drag_deformation()
            && inputs.state.contains(InteractionState::PRESSED)
            && (inputs.drag.is_some() || inputs.velocity.is_some())
        {
            let drag = inputs.drag.unwrap_or(Vec2::ZERO);
            let velocity = inputs.velocity.unwrap_or(Vec2::ZERO);
            let (sx, sy) = deform.axis_scales(drag, velocity);
            rect = deform.deformed_rect(rect, drag, velocity);
            radii_scale *= sx.min(sy);
        }
        if (radii_scale - 1.0).abs() < f64::EPSILON && rect == frame {
            return (frame, corners);
        }
        let radii = corners.radii_on(frame);
        let radii = RoundedRectRadii::new(
            radii.top_left * radii_scale,
            radii.top_right * radii_scale,
            radii.bottom_right * radii_scale,
            radii.bottom_left * radii_scale,
        );
        (rect, Corners::Radii(radii))
    }

    fn ring_paint(color: WorkingColor, state: InteractionState) -> Paint {
        let alpha = if state.contains(InteractionState::FOCUSED)
            && !state.contains(InteractionState::DISABLED)
        {
            color.components[3]
        } else {
            0.0
        };
        Paint::from(color.with_alpha(alpha))
    }

    /// The interaction state the chrome's operands show.
    #[cfg(test)]
    pub(crate) const fn state(&self) -> InteractionState {
        self.state.get()
    }

    /// How many times the mount recorded any of this chrome's live sources.
    #[cfg(test)]
    pub(crate) const fn recordings(&self) -> u32 {
        self.recordings.get()
    }

    /// The surface's live silhouette now.
    #[cfg(test)]
    pub(crate) fn shape(&self) -> ShapeData {
        nami::Signal::snapshot(&self.surface.shape)
    }

    /// Moves the chrome to the widget's `bounds`: the silhouette and every
    /// operand that follows the frame retarget with no animation and nothing
    /// re-records. Only a chrome with no parts recorded against its frame
    /// follows bounds ([`LiveChromeParts::ensure_following`]).
    fn follow_bounds(&self, bounds: Rect) {
        debug_assert!(
            self.customs.is_empty()
                && self.slider.is_none()
                && self.waves.is_none()
                && self.wash.is_none()
                && self.ring.is_none(),
            "a chrome with parts recorded against its frame cannot follow its bounds"
        );
        if self.bounds.replace(bounds) == bounds {
            return;
        }
        self.frame.set(self.spec.frame(bounds));
        self.retarget(Retargeting::Animated(None));
    }

    /// Whether this chrome realizes `spec` on `bounds`.
    fn realizes(
        &self,
        spec: &Chrome,
        content: &ChromeContent,
        bounds: Rect,
        state: InteractionState,
    ) -> bool {
        self.spec.same(spec)
            && self.content.realizes(content, state)
            && self.bounds.get() == bounds
            && match (&self.slider, &content.slider) {
                (Some(live), Some(slider)) => live.source.same(slider),
                (None, None) => true,
                _ => false,
            }
    }

    /// The animation `driven` retargets with under `retargeting`.
    fn animation<'a>(
        &'a self,
        motion: Option<&'a Motion>,
        retargeting: Retargeting<'a>,
    ) -> Option<&'a Animation> {
        match retargeting {
            Retargeting::Interaction(old) => motion
                .unwrap_or_else(|| self.spec.motion())
                .interaction(old, self.state.get()),
            Retargeting::Animated(animation) => animation,
        }
    }

    /// Moves every operand to the chrome's current inputs.
    fn retarget(&self, retargeting: Retargeting<'_>) {
        let inputs = self.inputs();
        let state = inputs.state;
        let change = self.change(retargeting);
        let surface = self.spec.surface();
        let shape = surface.shape();
        let (silhouette, corners) = Self::silhouette_of(&self.spec, &inputs);
        let (raw_shape_anim, shape_reverse) = shape.corners().resolve_change(&inputs, change);
        let shape_animation = shape
            .corners()
            .shape_animation(raw_shape_anim.as_ref(), shape_reverse);
        self.surface
            .shape
            .set(shape.shape(silhouette, corners), shape_animation.as_ref());
        self.content_scale.set(
            Self::content_transform(&self.spec, &inputs),
            self.animation(None, retargeting),
        );
        match (&self.surface.fill, surface.fill()) {
            (FillOperands::Paint(operand), Fill::Paint(paint)) => {
                paint.apply_to(operand, &inputs, change);
            }
            (FillOperands::Backdrop(operand), Fill::Backdrop(backdrop)) => {
                let (anim, reverse) = backdrop.effect().resolve_change(&inputs, change);
                let shaped = backdrop.effect().shape_animation(anim.as_ref(), reverse);
                operand.set(backdrop.effect().target(&inputs), shaped.as_ref());
            }
            _ => unreachable!("a live chrome's fill operands follow its surface's fill"),
        }
        if let (Some(operand), Some(content_effect)) =
            (&self.surface.content_effect, surface.get_content_effect())
        {
            let (anim, reverse) = content_effect.effect().resolve_change(&inputs, change);
            let shaped = content_effect
                .effect()
                .shape_animation(anim.as_ref(), reverse);
            operand.set(content_effect.effect().target(&inputs), shaped.as_ref());
        }
        if let (Some(operands), Some(border)) = (&self.surface.border, surface.get_border()) {
            let resolved = border.target(&inputs);
            let (anim, reverse) = border.resolve_change(&inputs, change);
            let window = border.get_smoothstep_window();
            operands.shape.set(
                shape.outset(silhouette, corners, -resolved.width / 2.0),
                shape_animation.as_ref(),
            );
            set_windowed_operand(
                &operands.stroke,
                Stroke::new(f64::from(resolved.width)),
                anim.as_ref(),
                window,
                reverse,
            );
            set_windowed_operand(
                &operands.paint,
                resolved.paint,
                anim.as_ref(),
                window,
                reverse,
            );
        }
        if let Some((key, ambient)) = &self.surface.elevation {
            let elevation = surface.get_elevation();
            let (anim, reverse) = elevation.resolve_change(&inputs, change);
            let window = elevation.get_smoothstep_window();
            let Elevation {
                key: key_shadow,
                ambient: ambient_shadow,
            } = elevation.target(&inputs);
            set_windowed_operand(key, key_shadow, anim.as_ref(), window, reverse);
            set_windowed_operand(ambient, ambient_shadow, anim.as_ref(), window, reverse);
        }
        self.retarget_layers(
            state,
            silhouette,
            corners,
            shape_animation.as_ref(),
            retargeting,
        );
        for driven in self.drivens() {
            driven.retarget(&inputs, change);
        }
        if let Some(slider) = &self.slider {
            for (driven, in_indicator) in slider.drivens() {
                self.retarget_slider_driven(&*driven, in_indicator, change);
            }
            if let Some(indicator) = &slider.indicator {
                indicator.opacity.set(
                    LiveSlider::indicator_opacity(state),
                    self.animation(None, retargeting),
                );
            }
        }
    }

    /// What retargets a look value under `retargeting`.
    fn change<'a>(&'a self, retargeting: Retargeting<'a>) -> Change<'a> {
        match retargeting {
            Retargeting::Interaction(old) => Change::Interaction {
                old,
                motion: self.spec.motion(),
            },
            Retargeting::Animated(animation) => Change::Animated(animation),
        }
    }

    /// Moves one of the slider's look values to the chrome's current inputs.
    fn retarget_slider_driven(
        &self,
        driven: &dyn Retarget<f64>,
        in_indicator: bool,
        change: Change<'_>,
    ) {
        let slider = self
            .slider
            .as_ref()
            .expect("only a slider chrome retargets slider values");
        let value = slider.value.get();
        let frame = if in_indicator {
            slider
                .source
                .indicator
                .as_ref()
                .expect("an indicator value belongs to a chrome with an indicator")
                .rest
        } else {
            self.frame.get()
        };
        driven.retarget(
            &Inputs {
                frame,
                state: self.state.get(),
                value: &value,
                drag: slider.drag.get(),
                press_point: self.press_point.get(),
                velocity: slider.velocity.borrow().current(),
                overscroll: slider.overscroll.get(),
            },
            change,
        );
    }

    /// Moves the slider's parts to `value`, normalized to the range, under
    /// `animation` (`None` snaps).
    fn move_value(&self, value: f64, animation: Option<&Animation>) {
        let Some(slider) = &self.slider else {
            return;
        };
        if slider.value.replace(value).to_bits() == value.to_bits() {
            return;
        }
        let change = Change::Animated(animation);
        for (driven, in_indicator) in slider.drivens() {
            self.retarget_slider_driven(&*driven, in_indicator, change);
        }
        if let Some(indicator) = &slider.indicator {
            // The bubble tracks the knob it is held by.
            indicator.offset.set(
                LiveSlider::indicator_offset(&slider.source, self.frame.get(), value),
                None,
            );
        }
    }

    /// The slider's value changed to `value`, normalized to the range, the
    /// way `change` asks to animate: the look's value motion decides.
    pub(crate) fn set_value(&self, value: f64, change: ChangeAnimation) {
        let animation = self.spec.motion().value.animation(change);
        self.move_value(value, animation.as_ref());
    }

    /// A drag moved the slider's value to `value`, normalized to the range:
    /// the parts follow the pointer, with no animation.
    #[cfg(feature = "slider")]
    pub(crate) fn track_value(&self, value: f64) {
        self.move_value(value, None);
    }

    /// The offset and end-travel overscroll of an active drag from where it was
    /// pressed (`None` / `Vec2::ZERO` between drags).
    #[cfg(feature = "slider")]
    pub(crate) fn set_drag(&self, drag: Option<Vec2>, overscroll: Vec2, at: Instant) {
        let Some(slider) = &self.slider else {
            return;
        };
        let prev = slider.drag.replace(drag);
        let prev_overscroll = slider.overscroll.replace(overscroll);
        match drag {
            Some(offset) => {
                slider.velocity.borrow_mut().sample(offset, at);
            }
            None => {
                slider.velocity.borrow_mut().reset();
            }
        }
        if prev != drag || prev_overscroll != overscroll {
            for (driven, in_indicator) in slider.drivens() {
                self.retarget_slider_driven(&*driven, in_indicator, Change::Animated(None));
            }
        }
    }

    /// The slider's value when the current press landed.
    #[cfg(feature = "slider")]
    pub(crate) const fn press_value(&self) -> f64 {
        self.slider
            .as_ref()
            .expect("only a slider chrome holds a value")
            .press_value
            .get()
    }

    /// The current press's point in the chrome's record space; `None`
    /// between presses and for a keyboard or synthetic press.
    #[cfg(feature = "slider")]
    pub(crate) const fn press_point(&self) -> Option<Point> {
        self.press_point.get()
    }

    /// Every look value the chrome realizes as an operand beyond its own:
    /// the custom parts' and the content's.
    fn drivens(&self) -> impl Iterator<Item = Rc<dyn Retarget<()>>> + '_ {
        self.customs
            .iter()
            .flat_map(|custom| custom.drivens.iter().cloned())
            .chain(self.content.drivens())
    }

    /// The group opacity operand, when the look's group opacity varies.
    pub(crate) fn group_opacity(&self) -> Option<Operand<f32>> {
        self.content
            .group_opacity
            .as_ref()
            .map(|live| live.operand().clone())
    }

    /// The label's paint, following the chrome's label colour operand, when
    /// the look's label colour varies between renders.
    pub(crate) fn label_paint(&self) -> Option<Computed<Paint>> {
        self.content
            .label_color
            .as_ref()
            .map(|live| Computed::new(live.operand().clone()))
    }

    /// The operands that show a slider's value indicator while it is held
    /// and carry it along with the knob; `None` without an indicator.
    #[cfg(feature = "slider")]
    pub(crate) fn indicator_operands(&self) -> Option<(Operand<f32>, Operand<Affine>)> {
        self.slider
            .as_ref()?
            .indicator
            .as_ref()
            .map(|indicator| (indicator.opacity.clone(), indicator.offset.clone()))
    }

    /// The press scale about the frame's centre, in the widget's record
    /// space.
    pub(crate) fn content_scale_operand(&self) -> Operand<Affine> {
        self.content_scale.clone()
    }

    /// Whether a press scales or deforms the chrome and the content that
    /// follows it.
    pub(crate) fn scales_content(&self) -> bool {
        self.spec.press().get_scale().is_some()
            || self.spec.press().get_drag_deformation().is_some()
    }

    /// The surface's live silhouette operand.
    pub(crate) fn surface_shape(&self) -> Operand<ShapeData> {
        self.surface.shape.clone()
    }

    /// The content-effect shader, uniform operand and live silhouette operand
    /// when the surface declares a content effect; `None` otherwise.
    pub(crate) fn content_effect_operands(
        &self,
    ) -> Option<(ContentShader, Operand<MaterialEffect>, Operand<ShapeData>)> {
        let effect = self.spec.surface().get_content_effect()?;
        let operand = self.surface.content_effect.as_ref()?;
        Some((effect.shader(), operand.clone(), self.surface.shape.clone()))
    }

    /// Moves the interaction layers over the content — the tint, the press
    /// waves, the wash and the focus ring — to `state`, the ring around
    /// the `silhouette` of `corners` under `shape_animation`.
    fn retarget_layers(
        &self,
        state: InteractionState,
        silhouette: Rect,
        corners: Corners,
        shape_animation: Option<&Animation>,
        retargeting: Retargeting<'_>,
    ) {
        let shape = self.spec.surface().shape();
        let layer = self.spec.state_layer();
        let color = self.layer_color.snapshot();
        let layer_animation = self.animation(None, retargeting);
        self.tint.set(
            with_alpha(color, layer.opacity(state, self.spec.press())),
            layer_animation,
        );
        if let (Retargeting::Animated(animation), Some((_, waves))) = (retargeting, &self.waves) {
            for wave in waves {
                wave.paint
                    .set(with_alpha(color, wave.opacity.get()), animation);
            }
        }
        if let Some(wash) = &self.wash {
            let opacity = if state.contains(InteractionState::PRESSED) {
                1.0
            } else {
                0.0
            };
            wash.paint.set(
                wash_paint(
                    wash.center.get(),
                    wash.radius,
                    wash.color.snapshot(),
                    opacity,
                ),
                layer_animation,
            );
        }
        if let (Some(ring), FocusIndicator::Ring { width, offset, .. }) =
            (&self.ring, self.spec.focus())
        {
            ring.shape.set(
                shape.outset(silhouette, corners, offset + width / 2.0),
                shape_animation,
            );
            ring.paint.set(
                Self::ring_paint(ring.color.snapshot(), state),
                layer_animation,
            );
        }
    }

    /// Moves every operand to `state`, each under its motion's transition
    /// for the change; a change of the disabled or selected state is
    /// applied by a render and snaps.
    pub(crate) fn sync(&self, state: InteractionState) {
        let old = self.state.replace(state);
        if old == state {
            return;
        }
        if !state.contains(InteractionState::PRESSED) {
            self.press_origin.set(None);
            self.press_point.set(None);
            self.drag.set(None);
            self.velocity.borrow_mut().reset();
            if let Some(slider) = &self.slider {
                slider.drag.set(None);
                slider.overscroll.set(Vec2::ZERO);
                slider.velocity.borrow_mut().reset();
            }
        }
        if let Some(report) = &self.report
            && report.snapshot() != state
        {
            report.set(state);
        }
        self.retarget(Retargeting::Interaction(old));
    }

    /// Sets or clears one live interaction flag (hover, press or focus).
    pub(crate) fn set_flag(&self, flag: InteractionState, on: bool) {
        let mut state = self.state.get();
        if state.contains(InteractionState::DISABLED) {
            return;
        }
        state.set(flag, on);
        self.sync(state);
    }

    /// Ends the active press and any pointer drag it owned in one sync so
    /// the press-exit transition drives the release and `DRAGGED` never
    /// lingers after pointer release.
    pub(crate) fn end_press(&self) {
        let state = self.state.get();
        if state.contains(InteractionState::DISABLED) {
            return;
        }
        self.sync(state.difference(InteractionState::PRESSED | InteractionState::DRAGGED));
    }

    /// Starts a press at `origin`, in the widget's record space (`None`
    /// presses at the frame's centre): the press point moves there, ripple
    /// wave `index` snaps to its starting circle and grows under the
    /// ripple's motion while it fades in, and the wash snaps to it.
    pub(crate) fn begin_wave(&self, index: usize, origin: Option<Point>, at: Instant) {
        self.press_origin.set(origin);
        self.press_point.set(origin);
        self.drag.set(None);
        if origin.is_some() {
            self.velocity.borrow_mut().start(Vec2::ZERO, at);
        } else {
            self.velocity.borrow_mut().reset();
        }
        if let Some(slider) = &self.slider {
            slider.press_value.set(slider.value.get());
            if origin.is_some() {
                slider.velocity.borrow_mut().start(Vec2::ZERO, at);
            } else {
                slider.velocity.borrow_mut().reset();
            }
        }
        if let Some(wash) = &self.wash {
            let center = origin.unwrap_or_else(|| self.frame.get().center());
            wash.center.set(center);
            wash.paint.set(
                wash_paint(center, wash.radius, wash.color.snapshot(), 0.0),
                None,
            );
        }
        let Some((ripple, waves)) = &self.waves else {
            return;
        };
        let (start, end) = ripple.wave(self.frame.get(), origin);
        let wave = &waves[index];
        wave.shape.set(ShapeData::Circle(start), None);
        wave.shape.set(ShapeData::Circle(end), Some(&ripple.grow));
        let opacity = self.spec.state_layer().pressed;
        wave.opacity.set(opacity);
        wave.paint.set(
            with_alpha(self.layer_color.snapshot(), opacity),
            Some(&ripple.fade_in),
        );
    }

    /// Moves the active press point to `point`, in the widget's record
    /// space: the look's values that read it (and any active
    /// [`DragDeformation`]) follow the pointer.
    pub(crate) fn move_press(&self, point: Point, at: Instant) {
        if self.press_point.replace(Some(point)) != Some(point) {
            if let Some(origin) = self.press_origin.get() {
                let offset = point - origin;
                self.drag.set(Some(offset));
                self.velocity.borrow_mut().sample(offset, at);
            }
            let active_motion = self
                .spec
                .press()
                .get_drag_deformation()
                .and_then(DragDeformation::get_active_motion);
            self.retarget(Retargeting::Animated(active_motion));
        }
    }

    /// Fades ripple wave `index` out under the ripple's fade-out; its
    /// geometry holds.
    pub(crate) fn fade_wave(&self, index: usize) {
        let Some((ripple, waves)) = &self.waves else {
            return;
        };
        waves[index].opacity.set(0.0);
        waves[index].paint.set(
            with_alpha(self.layer_color.snapshot(), 0.0),
            Some(&ripple.fade_out),
        );
    }

    /// Drops every wave without animating.
    pub(crate) fn clear_waves(&self) {
        let Some((_, waves)) = &self.waves else {
            return;
        };
        for wave in waves {
            wave.opacity.set(0.0);
            wave.paint
                .set(with_alpha(self.layer_color.snapshot(), 0.0), None);
        }
    }

    /// The press scale about the frame's centre, for content that grows
    /// with the chrome.
    pub(crate) fn content_scale(&self) -> cherenkov_record::Live<Affine> {
        self.content_scale.live()
    }

    fn record_above(&self, recorder: &mut Recorder) {
        recorder.fill(self.surface.shape.live(), self.tint.live());
        if self.waves.is_some() || self.wash.is_some() {
            recorder.clip(self.surface.shape.live(), |recorder| {
                if let Some((_, waves)) = &self.waves {
                    for wave in waves {
                        recorder.fill(wave.shape.live(), wave.paint.live());
                    }
                }
                if let Some(wash) = &self.wash {
                    recorder.fill(self.surface.shape.live(), wash.paint.live());
                }
            });
        }
        if let Some(ring) = &self.ring {
            recorder.stroke(
                ring.shape.live(),
                Fixed(ring.stroke.clone()),
                ring.paint.live(),
            );
        }
    }

    /// How far the chrome draws beyond its frame: the press scale, any drag
    /// deformation, the elevation's shadows and the focus ring.
    pub(crate) fn visual_bounds(&self) -> Rect {
        let frame = self.frame.get();
        let scale = Self::scale_of(&self.spec, frame, InteractionState::PRESSED);
        let scaled = Rect::from_center_size(frame.center(), frame.size() * scale);
        let shadow = every_state()
            .map(|state| {
                f64::from(
                    self.spec
                        .surface()
                        .get_elevation()
                        .target(&Inputs::at_rest(frame, state, &()))
                        .extent(),
                )
            })
            .fold(0.0_f64, f64::max);
        let ring = match self.spec.focus() {
            FocusIndicator::Ring { width, offset, .. } => f64::from(offset + width),
            FocusIndicator::Tint => 0.0,
        };
        let drag = self
            .spec
            .press()
            .get_drag_deformation()
            .map_or(0.0, |deform| f64::from(deform.extent(scaled.size())));
        let reach = shadow.max(ring) + drag;
        scaled
            .inflate(reach, reach)
            .union(self.spec.target(self.bounds.get()))
    }

    /// The motion the renderer's interaction bookkeeping runs with for this
    /// chrome. Its scalars snap — the engine animates the chrome — so only
    /// the ripple's hold and fade-out and the hit region's press delay
    /// matter to it.
    pub(crate) fn handle_motion(spec: &Chrome) -> InteractionMotion {
        let snap = Animation::linear(core::time::Duration::ZERO);
        let ripple = spec.press().get_ripple();
        InteractionMotion::new()
            .with_hover_opacity(spec.state_layer().hover)
            .with_focus_opacity(spec.state_layer().focus)
            .with_pressed_opacity(spec.state_layer().pressed)
            .with_dragged_opacity(spec.state_layer().dragged)
            .with_hover_enter(snap.clone())
            .with_hover_exit(snap.clone())
            .with_focus_enter(snap.clone())
            .with_focus_exit(snap.clone())
            .with_press_fade_in(
                ripple.map_or_else(|| snap.clone(), |ripple| ripple.fade_in.clone()),
            )
            .with_press_fade_out(
                ripple.map_or_else(|| snap.clone(), |ripple| ripple.fade_out.clone()),
            )
            .with_press_grow(ripple.map_or(snap, |ripple| ripple.grow.clone()))
            .with_press_shape(spec.motion().press.enter.clone())
            .with_minimum_press_duration(
                ripple.map_or(core::time::Duration::ZERO, |ripple| ripple.minimum_duration),
            )
            .with_touch_delay(spec.get_hit().get_press_delay())
    }

    /// The chrome `spec` on `bounds`, at rest in `state` and subscribed to
    /// the signals its values follow, for an owner that wraps no content in
    /// it and reports the state itself: the owner steers it through
    /// [`Self::sync`], [`Self::begin_wave`] and [`Self::fade_wave`], and
    /// records it through [`Self::layer_steps`].
    #[cfg(any(feature = "picker", feature = "navigation"))]
    pub(crate) fn realize(
        spec: Chrome,
        bounds: Rect,
        state: InteractionState,
        env: &Environment,
    ) -> Rc<Self> {
        let chrome = Rc::new(Self::new(
            spec,
            &ChromeContent::default(),
            bounds,
            state,
            env,
            None,
        ));
        Self::subscribe(&chrome);
        chrome
    }

    /// Every layer of a chrome that wraps no content, as the steps of a
    /// recording that may declare backdrop materials, in the order
    /// [`LiveChromeParts`] lists them around a widget's content: the
    /// surface, its backdrop material and the border over it, the custom
    /// parts, then the interaction layers.
    #[cfg(any(feature = "picker", feature = "navigation"))]
    pub(crate) fn layer_steps(chrome: &Rc<Self>) -> impl Iterator<Item = PartStep> {
        let surface = PartStep::content({
            let chrome = Rc::clone(chrome);
            move |recorder| chrome.surface.record(recorder, chrome.spec.surface())
        });
        let above = PartStep::content({
            let chrome = Rc::clone(chrome);
            move |recorder| chrome.record_above(recorder)
        });
        core::iter::once(surface)
            .chain(Self::custom_steps(chrome))
            .chain(core::iter::once(above))
    }

    /// The chrome's custom parts, as steps recorded on its frame.
    pub(crate) fn custom_steps(chrome: &Rc<Self>) -> impl Iterator<Item = PartStep> {
        PartStep::parts(
            chrome,
            |chrome: &Self| &chrome.customs,
            |chrome: &Self| chrome.frame.get(),
        )
    }
}

/// Content that grows with a chrome's press scale: `inner` recorded under
/// the chrome's live scale, re-expressed in the content's own space.
pub struct ScaledContent {
    inner: Rc<dyn LiveSource>,
    chrome: Rc<LiveChrome>,
    /// The content's space relative to the widget's record space.
    placement: Affine,
}

impl ScaledContent {
    /// `inner`, drawn at `placement` relative to the widget's record space,
    /// growing with `chrome`'s press scale.
    pub(crate) fn new(
        inner: Rc<dyn LiveSource>,
        chrome: Rc<LiveChrome>,
        placement: Affine,
    ) -> Self {
        Self {
            inner,
            chrome,
            placement,
        }
    }
}

impl LiveSource for ScaledContent {
    fn record(
        &self,
        recorder: &mut Recorder,
        resources: &SceneResources,
    ) -> Option<LoweredResources> {
        let placement = self.placement;
        let into_content = placement.inverse();
        let scale = self
            .chrome
            .content_scale()
            .map(move |scale| into_content * scale * placement);
        let mut lowered = None;
        recorder.transform(scale, |recorder| {
            lowered = self.inner.record(recorder, resources);
        });
        lowered
    }

    fn recording(&self) -> Option<&crate::renderer::recording::Recording> {
        self.inner.recording()
    }
}

/// Which live source of a [`LiveChrome`] a source records.
#[derive(Clone, Copy)]
enum Half {
    /// Elevation, a paint fill and its border: beneath the widget's content.
    Below,
    /// The border over a backdrop fill.
    Edge,
    /// State layer, ripple waves, wash and focus ring: above the content.
    Above,
}

struct ChromeSource {
    chrome: Rc<LiveChrome>,
    half: Half,
}

impl LiveSource for ChromeSource {
    fn record(
        &self,
        recorder: &mut Recorder,
        _resources: &SceneResources,
    ) -> Option<LoweredResources> {
        #[cfg(test)]
        self.chrome.recordings.set(self.chrome.recordings.get() + 1);
        match self.half {
            Half::Below => self.chrome.surface.record_below(recorder),
            Half::Edge => self.chrome.surface.record_border(recorder),
            Half::Above => self.chrome.record_above(recorder),
        }
        None
    }
}

/// The look parts a [`LiveChrome`] records beyond its own layers, each
/// realized the first time the chrome lists it.
#[derive(Default)]
struct ChromeLayers {
    customs: Option<PartRuns>,
    slider: Option<PartRuns>,
    #[cfg(feature = "slider")]
    indicator: Option<PartRuns>,
}

/// A widget part's live chrome and the sources its program lists: the
/// identity the mount keeps the recordings by.
#[derive(Clone)]
pub struct LiveChromeParts {
    chrome: Rc<LiveChrome>,
    below: Rc<dyn LiveSource>,
    edge: Option<Rc<dyn LiveSource>>,
    above: Rc<dyn LiveSource>,
    /// The custom parts, the slider's parts and its indicator's container.
    layers: Rc<RefCell<ChromeLayers>>,
}

impl LiveChromeParts {
    fn new(chrome: LiveChrome) -> Self {
        let chrome = Rc::new(chrome);
        LiveChrome::subscribe(&chrome);
        let source = |half| -> Rc<dyn LiveSource> {
            Rc::new(ChromeSource {
                chrome: Rc::clone(&chrome),
                half,
            })
        };
        let edge = (matches!(chrome.surface.fill, FillOperands::Backdrop(_))
            && chrome.surface.border.is_some())
        .then(|| source(Half::Edge));
        Self {
            below: source(Half::Below),
            edge,
            above: source(Half::Above),
            layers: Rc::default(),
            chrome,
        }
    }

    /// The chrome `spec` wrapping `content` on `bounds`: the parts in
    /// `slot` when they already realize it — moved to `state` — otherwise
    /// fresh parts recorded at `state`, replacing them.
    pub(crate) fn ensure<'a>(
        slot: &'a mut Option<Self>,
        spec: &Chrome,
        content: &ChromeContent,
        bounds: Rect,
        state: InteractionState,
        env: &Environment,
        report: &nami::Binding<InteractionState>,
    ) -> &'a Self {
        match slot {
            Some(parts) if parts.chrome.realizes(spec, content, bounds, state) => {
                parts.chrome.sync(state);
            }
            _ => {
                *slot = Some(Self::new(LiveChrome::new(
                    spec.clone(),
                    content,
                    bounds,
                    state,
                    env,
                    Some(report.clone()),
                )));
            }
        }
        slot.as_ref().expect("the chrome parts were just ensured")
    }

    /// The surface-only chrome `spec` behind a view of `bounds`: the parts
    /// in `slot` when they already realize it — moved to `bounds` through
    /// their live operands, with no re-recording — otherwise fresh parts
    /// replacing them. `spec` must carry no parts recorded against its
    /// frame (custom parts, press waves, a wash or a focus ring), which
    /// could not follow the bounds.
    pub(crate) fn ensure_following<'a>(
        slot: &'a mut Option<Self>,
        spec: &Chrome,
        bounds: Rect,
        state: InteractionState,
        env: &Environment,
        report: &nami::Binding<InteractionState>,
    ) -> &'a Self {
        match slot {
            Some(parts) if parts.chrome.spec.same(spec) => {
                parts.chrome.follow_bounds(bounds);
                parts.chrome.sync(state);
            }
            _ => {
                *slot = Some(Self::new(LiveChrome::new(
                    spec.clone(),
                    &ChromeContent::default(),
                    bounds,
                    state,
                    env,
                    Some(report.clone()),
                )));
            }
        }
        slot.as_ref().expect("the chrome parts were just ensured")
    }

    pub(crate) const fn chrome(&self) -> &Rc<LiveChrome> {
        &self.chrome
    }

    /// Lists the chrome's layers beneath the widget's content in `ctx`:
    /// the surface, the backdrop material over it, the border, then the
    /// custom parts.
    pub(crate) fn push_below<E: crate::text::TextEngine>(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
    ) {
        renderer.push_live(ctx, &self.below);
        let chrome = &self.chrome;
        if matches!(chrome.surface.fill, FillOperands::Backdrop(_)) {
            renderer.draw_context(ctx, |recorder| {
                chrome
                    .surface
                    .record_backdrop(recorder, chrome.spec.surface());
            });
        }
        if let Some(edge) = &self.edge {
            renderer.push_live(ctx, edge);
        }
        let scope = renderer.material_scope();
        let mut layers = self.layers.borrow_mut();
        if !chrome.customs.is_empty() {
            PartRuns::ensure(&mut layers.customs, scope, || {
                LiveChrome::custom_steps(chrome).collect()
            })
            .push(renderer, ctx, "chrome-part");
        }
        if let Some(slider) = &chrome.slider {
            // The look draws left to right; a right-to-left layout mirrors
            // it about the row. The mirror is the transform the parts'
            // items are listed at — their live segments and their
            // materials' members alike — not a scope inside their
            // recording, which a backdrop material cannot record in.
            let mut parts_ctx = ctx;
            if slider.source.mirrored {
                let frame = chrome.frame.get();
                parts_ctx.set_local(
                    ctx.local() * Affine::new([-1.0, 0.0, 0.0, 1.0, frame.x0 + frame.x1, 0.0]),
                );
            }
            PartRuns::ensure(&mut layers.slider, scope, || {
                PartStep::parts(
                    chrome,
                    |chrome: &LiveChrome| {
                        &chrome
                            .slider
                            .as_ref()
                            .expect("a slider chrome keeps its slider")
                            .parts
                    },
                    |chrome: &LiveChrome| chrome.frame.get(),
                )
                .collect()
            })
            .push(renderer, parts_ctx, "slider-part");
        }
    }

    /// Lists the slider's value indicator bubble in `ctx`, at rest: the
    /// caller opens it in a scope that follows [`Self::indicator_operands`].
    #[cfg(feature = "slider")]
    pub(crate) fn push_indicator<E: crate::text::TextEngine>(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
    ) {
        let has_indicator = self
            .chrome
            .slider
            .as_ref()
            .is_some_and(|slider| slider.indicator.is_some());
        if !has_indicator {
            return;
        }
        let scope = renderer.material_scope();
        let mut layers = self.layers.borrow_mut();
        PartRuns::ensure(&mut layers.indicator, scope, || {
            fn indicator(chrome: &LiveChrome) -> (&LiveIndicator, &IndicatorContent) {
                let slider = chrome
                    .slider
                    .as_ref()
                    .expect("a slider chrome keeps its slider");
                slider
                    .indicator
                    .as_ref()
                    .zip(slider.source.indicator.as_ref())
                    .expect("a realized indicator follows its slider's indicator")
            }
            vec![PartStep::part(
                &self.chrome,
                0,
                move |chrome: &LiveChrome| core::slice::from_ref(&indicator(chrome).0.container),
                move |chrome: &LiveChrome| indicator(chrome).1.rest,
            )]
        })
        .push(renderer, ctx, "slider-indicator-part");
    }

    /// Opens the isolated content-effect scope when this chrome's surface
    /// declares a [`ContentEffect`](crate::theme::ContentEffect); returns
    /// `true` when a scope was opened and must be closed with
    /// [`Self::close_content_effect`] before [`Self::push_above`].
    ///
    /// When the surface declares no content effect, opens nothing and returns
    /// `false` so zero extra layers or passes are emitted.
    pub(crate) fn open_content_effect<E: TextEngine>(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
    ) -> bool {
        let Some((shader, effect, shape)) = self.chrome.content_effect_operands() else {
            return false;
        };
        renderer.open_content_effect_scope(
            ScopeKey {
                role: "chrome-content-effect",
                item: Rc::as_ptr(&self.chrome) as usize as u64,
            },
            shape,
            shader,
            effect,
            ctx,
        );
        true
    }

    /// Closes the scope opened by [`Self::open_content_effect`] when `opened`
    /// is `true`.
    pub(crate) fn close_content_effect<E: TextEngine>(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        opened: bool,
    ) {
        let _ = self;
        if opened {
            renderer.close_scope();
        }
    }

    /// Runs `render_content` clipped to the chrome's live silhouette (and
    /// inside its content-effect scope when one is declared).
    pub(crate) fn wrap_clipped_content<E: TextEngine>(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
        render_content: impl FnOnce(&mut HydrolysisRenderer<E>),
    ) {
        let content_effect = self
            .chrome
            .content_effect_operands()
            .map(|(shader, effect, _)| (shader, effect));
        renderer.open_clipped_content_scope(
            ScopeKey {
                role: "chrome-floating-clip",
                item: Rc::as_ptr(&self.chrome) as usize as u64,
            },
            self.chrome.surface_shape(),
            content_effect,
            ctx,
        );
        render_content(renderer);
        renderer.close_scope();
    }

    /// Runs `render_content` inside the chrome's content-effect scope when one
    /// is declared, or directly with zero extra scope otherwise.
    pub(crate) fn wrap_content<E: TextEngine>(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
        render_content: impl FnOnce(&mut HydrolysisRenderer<E>),
    ) {
        let opened = self.open_content_effect(renderer, ctx);
        render_content(renderer);
        self.close_content_effect(renderer, opened);
    }

    /// Lists the chrome's interaction layers above the widget's content.
    pub(crate) fn push_above<E: crate::text::TextEngine>(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
    ) {
        renderer.push_live(ctx, &self.above);
    }
}
