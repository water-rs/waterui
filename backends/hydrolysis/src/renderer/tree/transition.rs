//! Structural transition ownership in the retained tree (layout-spec.md §4.5).
//!
//! A `.transition(...)` declaration is built into a transparent
//! [`WrapperEffect::Transition`] node carrying a [`TransitionDeclaration`].
//! The structural site that swaps the content — a `Dynamic` host, a
//! collection entry, a lazy-stack row, an anchored-overlay presentation —
//! claims it from the root of the *built* instance ([`claim_transition`]).
//! Type erasure is gone by then, so a type-erased row is owned exactly like
//! a concrete one; no other node is looked through. A declaration must be
//! the outermost modifier of the content a site swaps: one beneath a layout
//! or paint modifier is never claimed, so no site inspects modifier or
//! parent types. A declaration placed directly over a conditional is
//! adopted by that `Dynamic` host ([`adopt_by_dynamic`]) and applies to each
//! content instance it swaps in and out. A declaration nobody owns fails at
//! the first pass that reaches it, naming the fix, and draws without a
//! transition.
//!
//! Every site drives its instances through the same pieces: a
//! [`TransitionClock`] per instance, a [`TransitionRuntime`] holding that
//! clock plus the blur realization, and [`flush_transitioned`], which paints
//! one instance under its sampled [`TransitionProperties`].

// glob import of the module vocabulary — the renderer internals are designed to be used wholesale
#[allow(clippy::wildcard_imports)]
use super::*;
use std::rc::Rc;
#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
use std::sync::Arc;
#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
use nami::SignalExt as _;
use waterui_core::contract_violation;
#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
use waterui_core::layout::{Point as CorePoint, Rect as CoreRect};
#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
use waterui_graphics::backend::FilteredView;
use waterui_graphics::backend::{AnyEffect, ParamGuards};
#[cfg(feature = "navigation")]
use waterui_structural_transition::{AnyTransition, Transition};
#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
use waterui_structural_transition::{EmptyBodySlot, EmptyBodyVisitor, TransitionFrame};
use waterui_structural_transition::{
    Ghost, GhostSlot, TransitionGeometry, TransitionPhase, TransitionProperties, TransitionSpec,
    TransitionState,
};

use crate::renderer::effects::FilteredRuntime;
use crate::text::TextEngine;

/// A `.transition(...)` declaration as the retained tree carries it: the
/// declared spec, whether a structural site took ownership of it, and whether
/// the missing owner was already reported.
pub struct TransitionDeclaration {
    spec: TransitionSpec,
    owned: Cell<bool>,
    reported: Cell<bool>,
}

impl TransitionDeclaration {
    pub const fn new(spec: TransitionSpec) -> Self {
        Self {
            spec,
            owned: Cell::new(false),
            reported: Cell::new(false),
        }
    }

    /// Hands the spec to the structural site that owns this declaration.
    fn take_ownership(&self) -> TransitionSpec {
        self.owned.set(true);
        self.spec.clone()
    }

    /// Reports, once, a declaration no structural site claimed: a transition
    /// with no owner has no clock, so the content draws through without it.
    pub fn report_unowned(&self) {
        if self.owned.get() || self.reported.replace(true) {
            return;
        }
        contract_violation!(
            "Hydrolysis: `.transition(...)` reached a view with no structural transition owner. \
             A transition declares how a view is inserted and removed, so it must be the \
             outermost modifier of the content a structural site swaps — of a `when`/`watch` \
             branch or the conditional itself, a `ForEach`/`List` row, a navigation page's \
             content, or an anchored-overlay body. A declaration beneath another modifier \
             (`.padding`, `.frame`, `.background`, `.alignment_guide`, …), a stack, a scroll \
             or a widget is never claimed: move `.transition(...)` outward so it is the \
             outermost modifier of that content (layout-spec.md §4.5); the content is drawn \
             without the transition"
        );
    }
}

/// The declaration a node carries when the node itself is a
/// `.transition(...)`.
fn declaration<E: crate::text::TextEngine>(node: &RenderNode<E>) -> Option<&TransitionDeclaration> {
    match node {
        RenderNode::Wrapper(wrapper) => match &wrapper.effect {
            WrapperEffect::Transition(declaration) => Some(declaration),
            _ => None,
        },
        _ => None,
    }
}

/// Claims the transition declared at a structural instance's root. Only the
/// root is looked at: a declaration beneath any other node stays unowned and
/// is reported by [`TransitionDeclaration::report_unowned`].
pub fn claim_transition<E: crate::text::TextEngine>(
    node: &RenderNode<E>,
) -> Option<TransitionSpec> {
    declaration(node).map(TransitionDeclaration::take_ownership)
}

/// Claims the transition declared on a navigation page's root: either on the
/// page itself, or — the page being a navigation view — on the root of its
/// content ([`WidgetBehavior::claim_page_transition`]). Only the stack calls
/// this — a navigation view anywhere else is not a structural instance, so a
/// declaration on its content stays unowned.
#[cfg(feature = "navigation")]
pub fn claim_page_transition<E: crate::text::TextEngine>(
    page: &RenderNode<E>,
) -> Option<TransitionSpec> {
    match page {
        RenderNode::Widget(widget) => widget.behavior.claim_page_transition(),
        _ => claim_transition(page),
    }
}

/// Hands a declaration built directly over a conditional to that `Dynamic`
/// host: its content instances transition with it whenever the host swaps
/// them. Only a conditional that is the declaration's direct child adopts
/// it; anything else leaves the declaration unowned. A watched conditional
/// is built as the host under the `Retain` node holding its watcher guard —
/// both are the conditional itself, not a modifier over it.
pub fn adopt_by_dynamic<E: crate::text::TextEngine>(
    child: &RenderNode<E>,
    declaration: &TransitionDeclaration,
) {
    let host = match child {
        RenderNode::Dynamic(host) => host,
        RenderNode::Retain(retain) => match &retain.child {
            RenderNode::Dynamic(host) => host,
            _ => return,
        },
        _ => return,
    };
    host.adopt(declaration.take_ownership());
}

/// Validates a transition whose resolved form needs pixel capture.
///
/// When Hydrolysis is built with GPU effects (`effects` + `hydrolysis_gpu_painter`),
/// pixel-capture transitions run through the window-level transition overlay.
#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
pub const fn checked_transition(state: TransitionState) -> TransitionState {
    state
}

/// Validates a transition whose resolved form needs pixel capture.
///
/// Without GPU effects, a capture-requiring transition reports a contract
/// violation and runs without its capture overlay.
#[cfg(not(all(waterui_feature = "effects", hydrolysis_gpu_painter)))]
pub fn checked_transition(state: TransitionState) -> TransitionState {
    report_capture_transition(state.captures_content());
    state
}

/// The capture report for sites or builds that cannot host a GPU capture overlay.
#[cfg(any(
    feature = "navigation",
    not(all(waterui_feature = "effects", hydrolysis_gpu_painter))
))]
fn report_capture_transition(captures_content: bool) {
    if captures_content {
        contract_violation!(
            "Hydrolysis: pixel-capture transitions (a `Transition` whose `captures_content` \
             is true, such as disintegrate or dissolve) require the GPU effects pipeline \
             and clock-driven transitions; use a property transition (opacity, scale, move, \
             blur, rotation) or declare a property `reduced()` form and enable Reduce Motion"
        );
    }
}

/// One filtered stage in a pixel-capture transition's window overlay.
#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
struct PixelStage<E: TextEngine> {
    core: NodeCore<E>,
    runtime: Rc<RefCell<FilteredRuntime>>,
}

/// The window-level overlay state of one `captures_content` transition instance:
/// its reactive [`TransitionFrame`] binding, its peeled [`FilteredView`] stages,
/// and — for removals — the atomic flag signaling that the single GPU capture
/// has been frozen.
#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
struct TransitionPixel<E: TextEngine> {
    frame: nami::Binding<TransitionFrame>,
    stages: Vec<PixelStage<E>>,
    frozen_captured: Option<Arc<AtomicBool>>,
    phase: TransitionPhase,
    invalid: bool,
}

#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
#[derive(Default)]
struct TransitionEffects {
    effects: Vec<(AnyEffect, ParamGuards)>,
}

#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
impl EmptyBodyVisitor for TransitionEffects {
    fn native(
        &mut self,
        mut native: waterui_core::backend::ErasedPayload<'_>,
        env: &Environment,
    ) -> bool {
        if let Some(FilteredView {
            content,
            effect,
            guards,
        }) = native.take::<FilteredView<EmptyBodySlot>>()
        {
            self.effects.push((effect, guards));
            return content.visit(self, env);
        }
        native.take::<()>().is_some()
    }
}

/// Peels the chain `state` forms over `()` into `(effect, guards)` pairs in
/// outermost-first order for a `captures_content` transition.
#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
fn effects_from_transition(
    state: &TransitionState,
    frame: nami::Computed<TransitionFrame>,
    env: &Environment,
) -> Option<Vec<(AnyEffect, ParamGuards)>> {
    let mut probe = TransitionEffects::default();
    if state.visit_empty_body(frame, &mut probe, env)? && !probe.effects.is_empty() {
        return Some(probe.effects);
    }
    contract_violation!(
        "Hydrolysis: a `captures_content` transition's body must expand to a \
         `FilteredView` chain over the empty content"
    );
    None
}

/// Starts a removal ghost after its semantic detachment, rejecting a
/// transition that still needs pixel capture.
pub fn start_ghost<T>(
    realization: T,
    slot: GhostSlot,
    spec: &TransitionSpec,
    reduce_motion: bool,
) -> Ghost<T> {
    let Ghost {
        realization,
        slot,
        transition,
    } = Ghost::new(realization, slot, spec, reduce_motion);
    Ghost {
        realization,
        slot,
        transition: checked_transition(transition),
    }
}

/// A slot's context with its bounds moved to the origin, and the placement
/// delta that puts it back: what [`flush_transitioned`] scopes an instance
/// that is already placed at `ctx`.
pub fn slot_context(ctx: RenderContext) -> (RenderContext, kurbo::Affine) {
    let delta = kurbo::Affine::translate((ctx.bounds().x0, ctx.bounds().y0));
    (
        RenderContext::new(
            ctx.local() * delta,
            kurbo::Rect::new(0.0, 0.0, ctx.bounds().width(), ctx.bounds().height()),
        ),
        delta,
    )
}

/// The frame instant a per-instance clock last advanced at — owned by the
/// clock itself, so an idle stretch between site frames never leaks into a
/// fresh clock's first delta.
pub struct TransitionClock {
    last_advanced_at: Instant,
}

impl TransitionClock {
    pub const fn new(now: Instant) -> Self {
        Self {
            last_advanced_at: now,
        }
    }

    /// Advances `state` by the time elapsed since this clock's last sample.
    pub fn advance(&mut self, state: &mut TransitionState, now: Instant) -> bool {
        let delta = now.saturating_duration_since(self.last_advanced_at);
        self.last_advanced_at = now;
        state.advance(delta)
    }
}

/// The blur realization of one transition or menu-presentation instance: a
/// filter layer host wrapping the content node, whose engine `Blur` reads
/// `radius` live.
pub struct TransitionBlur<E: TextEngine> {
    core: NodeCore<E>,
    radius: nami::Binding<f32>,
    runtime: Rc<RefCell<FilteredRuntime>>,
}

/// The per-instance machinery a structural site keeps beside a
/// [`TransitionState`]: its clock, the identity its paint scope is keyed by,
/// and — created on the first frame that samples a nonzero blur radius — the
/// blur filter host.
pub struct TransitionRuntime<E: crate::text::TextEngine> {
    clock: TransitionClock,
    #[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
    phase: TransitionPhase,
    /// Identity of this instance's paint scope: unique among every live
    /// instance, so two sites recording into one program never share a key.
    marker: Rc<()>,
    blur: RefCell<Option<TransitionBlur<E>>>,
    #[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
    pixel: RefCell<Option<TransitionPixel<E>>>,
}

impl<E: crate::text::TextEngine> TransitionRuntime<E> {
    /// Creates a removal-ghost runtime (the direct callers on collection and
    /// scrubbed removals are always removal instances).
    pub fn new(now: Instant) -> Self {
        Self::with_phase(TransitionPhase::Removal, now)
    }

    fn with_phase(phase: TransitionPhase, now: Instant) -> Self {
        let _ = phase;
        Self {
            clock: TransitionClock::new(now),
            #[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
            phase,
            marker: Rc::new(()),
            blur: RefCell::new(None),
            #[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
            pixel: RefCell::new(None),
        }
    }

    /// The paint-scope key item of this instance.
    fn scope_item(&self) -> u64 {
        u64::try_from(Rc::as_ptr(&self.marker).addr())
            .expect("hydrolysis transition: a marker address fits u64")
    }

    /// Advances `state` on this instance's own clock; returns whether another
    /// frame is needed.
    pub fn advance(&mut self, state: &mut TransitionState, now: Instant) -> bool {
        self.clock.advance(state, now)
    }
}

/// One instance's transition in flight: the state and the runtime that drives
/// it, so a state cannot exist without the clock that advances it.
pub struct TransitionRun<E: crate::text::TextEngine> {
    pub state: TransitionState,
    pub runtime: TransitionRuntime<E>,
}

impl<E: crate::text::TextEngine> TransitionRun<E> {
    /// Starts the insertion of a new instance — timestamped at the frame
    /// instant of the structural change, never a previous frame.
    pub fn insertion(spec: &TransitionSpec, reduce_motion: bool, now: Instant) -> Self {
        Self::start(spec, TransitionPhase::Insertion, reduce_motion, now)
    }

    /// Starts the removal of an instance that left its site at `now`.
    pub fn removal(spec: &TransitionSpec, reduce_motion: bool, now: Instant) -> Self {
        Self::start(spec, TransitionPhase::Removal, reduce_motion, now)
    }

    fn start(
        spec: &TransitionSpec,
        phase: TransitionPhase,
        reduce_motion: bool,
        now: Instant,
    ) -> Self {
        Self {
            state: checked_transition(spec.start(phase, reduce_motion)),
            runtime: TransitionRuntime::with_phase(phase, now),
        }
    }

    /// Advances the clock; `false` once the transition settled.
    pub fn advance(&mut self, now: Instant) -> bool {
        self.runtime.advance(&mut self.state, now)
    }
}

/// A removal whose absence an interactive gesture drives instead of a clock:
/// sampled at whatever progress the gesture reports, moving back toward
/// presence when the gesture is cancelled. Reduce Motion and the capture
/// rejection resolve exactly as [`TransitionSpec::start`] and
/// [`checked_transition`] resolve them for a clock-driven removal.
#[cfg(feature = "navigation")]
pub struct ScrubbedRemoval<E: crate::text::TextEngine> {
    transition: AnyTransition,
    runtime: TransitionRuntime<E>,
}

#[cfg(feature = "navigation")]
impl<E: crate::text::TextEngine> ScrubbedRemoval<E> {
    pub fn new(spec: &TransitionSpec, reduce_motion: bool, now: Instant) -> Self {
        let transition = if reduce_motion {
            AnyTransition::new(Transition::reduced(spec.transition()))
        } else {
            spec.transition().clone()
        };
        report_capture_transition(transition.captures_content(TransitionPhase::Removal));
        Self {
            transition,
            runtime: TransitionRuntime::new(now),
        }
    }

    /// Samples the removal at absence `progress` for a slot of `size`.
    pub fn paint<'a>(
        &'a self,
        progress: f32,
        geometry: TransitionGeometry,
        hit: bool,
        owner: &'a Rc<NodeCell<E>>,
    ) -> TransitionPaint<'a, E> {
        TransitionPaint {
            properties: self
                .transition
                .properties(TransitionPhase::Removal, progress, geometry),
            hit,
            runtime: &self.runtime,
            owner,
            #[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
            pixel: None,
        }
    }
}

/// Borrowed state needed to initialize and drive a pixel-capture transition.
#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
#[derive(Clone, Copy)]
pub struct PixelCapture<'a> {
    state: &'a TransitionState,
    direction: waterui_core::layout::LayoutDirection,
}

/// One instance painted under its sampled transition: the properties,
/// whether it takes input, and the runtime and owning cell its paint scope and
/// blur host belong to.
pub struct TransitionPaint<'a, E: crate::text::TextEngine> {
    pub properties: TransitionProperties,
    pub hit: bool,
    pub runtime: &'a TransitionRuntime<E>,
    pub owner: &'a Rc<NodeCell<E>>,
    #[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
    pixel: Option<PixelCapture<'a>>,
}

impl<'a, E: crate::text::TextEngine> TransitionPaint<'a, E> {
    /// Samples `state` for a slot of `size`.
    pub fn sample(
        state: &'a TransitionState,
        size: Size,
        direction: waterui_core::layout::LayoutDirection,
        hit: bool,
        runtime: &'a TransitionRuntime<E>,
        owner: &'a Rc<NodeCell<E>>,
    ) -> Self {
        Self {
            properties: state.properties(TransitionGeometry::new(size, direction)),
            hit,
            runtime,
            owner,
            #[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
            pixel: state
                .captures_content()
                .then_some(PixelCapture { state, direction }),
        }
    }
}

/// Paints one transition instance inside a scope carrying its sampled
/// properties: `opacity` as the scope alpha (and the hit fade), translation,
/// scale and rotation composed about the slot's centre in the documented
/// order, the slot as the clip, and — while the sampled radius is nonzero —
/// a Gaussian blur filter layer around the instance. `hit: false` (a ghost)
/// keeps the scope painted while nothing inside takes input.
///
/// `child_ctx` is the slot's context and `delta` its placement relative to
/// the recording node's own placement; `flush` records the instance's node
/// at the context it receives, with an identity placement delta.
///
/// The scope's layer sits where the slot's content records: runs record in
/// the program's space, so the layer is `child_ctx`'s paint transform
/// relative to the enclosing scope's origin, never `delta`. The two differ
/// for a site that records into its enclosing layer's program — a `Dynamic`
/// host placed at an offset inside a stack paints its instances at that
/// offset.
pub fn flush_transitioned<E: crate::text::TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    child_ctx: RenderContext,
    delta: kurbo::Affine,
    paint: &TransitionPaint<'_, E>,
    flush: impl FnOnce(&mut HydrolysisRenderer<E>, RenderContext),
) {
    #[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
    if let Some(pixel) = paint.pixel {
        flush_pixel_transition(renderer, child_ctx, paint, pixel, flush);
        return;
    }
    let properties = paint.properties;
    let bounds = child_ctx.bounds();
    let local = transition_transform(&properties, bounds);
    let paint_space = child_ctx.local() * local;
    let layer = renderer.program().origin().inverse() * paint_space;
    let scope = crate::renderer::ScopeDelta {
        transform: delta * local,
        hit_alpha: properties.opacity,
    };
    let key = crate::renderer::mount::ScopeKey {
        role: "transition",
        item: paint.runtime.scope_item(),
    };
    renderer.open_scope_with(
        key,
        layer,
        properties.opacity,
        Some(&crate::renderer::frame::ScopeClip::Rect(kurbo::Rect::new(
            0.0,
            0.0,
            bounds.width(),
            bounds.height(),
        ))),
        paint_space,
        scope,
        paint.hit,
    );
    record_blurred(renderer, child_ctx, paint, flush);
    renderer.close_scope();
}

#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
fn same_transition_frame(a: TransitionFrame, b: TransitionFrame) -> bool {
    let sa = a.source();
    let sb = b.source();
    sa.x().to_bits() == sb.x().to_bits()
        && sa.y().to_bits() == sb.y().to_bits()
        && sa.width().to_bits() == sb.width().to_bits()
        && sa.height().to_bits() == sb.height().to_bits()
        && a.window().width.to_bits() == b.window().width.to_bits()
        && a.window().height.to_bits() == b.window().height.to_bits()
        && a.scale_factor().to_bits() == b.scale_factor().to_bits()
        && a.direction() == b.direction()
}

/// Realizes a `captures_content` transition in Hydrolysis's window-level
/// pixel-transition overlay (`presentation_hosts.pixel_transitions`).
///
/// Insertion captures live content on every frame; removal captures the
/// outgoing subtree once into a private GPU texture and reuses that frozen
/// snapshot until the transition completes.
#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
#[expect(
    clippy::cast_possible_truncation,
    reason = "TransitionFrame carries f32 logical geometry and scale"
)]
fn flush_pixel_transition<E: TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    child_ctx: RenderContext,
    paint: &TransitionPaint<'_, E>,
    pixel: PixelCapture<'_>,
    flush: impl FnOnce(&mut HydrolysisRenderer<E>, RenderContext),
) {
    let bounds = child_ctx.bounds();
    let source_rect = child_ctx.local().transform_rect_bbox(bounds);
    let window_rect = if renderer.window_bounds.area() > 0.0 {
        renderer.window_bounds
    } else {
        source_rect
    };
    let overlay_bounds = kurbo::Rect::new(0.0, 0.0, window_rect.width(), window_rect.height());
    let current_frame = TransitionFrame::new(
        CoreRect::new(
            CorePoint::new(source_rect.x0 as f32, source_rect.y0 as f32),
            Size::new(source_rect.width() as f32, source_rect.height() as f32),
        ),
        Size::new(window_rect.width() as f32, window_rect.height() as f32),
        renderer.display_scale() as f32,
        pixel.direction,
    );

    let mut slot = paint.runtime.pixel.borrow_mut();
    let state = slot.get_or_insert_with(|| {
        let frame_binding = nami::Binding::container(current_frame);
        let phase = paint.runtime.phase;
        let Some(effects) =
            effects_from_transition(pixel.state, frame_binding.computed(), &Environment::new())
        else {
            return TransitionPixel {
                frame: frame_binding,
                stages: Vec::new(),
                frozen_captured: None,
                phase,
                invalid: true,
            };
        };
        let mut frozen_captured = None;
        let last_index = effects.len().saturating_sub(1);
        let parent_cell = Rc::clone(&renderer.core.presentation_hosts.pixel_transitions.cell);
        let stages = effects
            .into_iter()
            .enumerate()
            .map(|(index, (effect, guards))| {
                let core = renderer.new_core();
                core.cell.set_parent(&parent_cell);
                let runtime = if phase == TransitionPhase::Removal && index == last_index {
                    let (runtime, captured) = FilteredRuntime::new_frozen(effect, guards);
                    frozen_captured = Some(captured);
                    runtime
                } else {
                    FilteredRuntime::new(effect, guards)
                };
                PixelStage {
                    core,
                    runtime: Rc::new(RefCell::new(runtime)),
                }
            })
            .collect();
        TransitionPixel {
            frame: frame_binding,
            stages,
            frozen_captured,
            phase,
            invalid: false,
        }
    });

    if state.invalid || state.stages.is_empty() {
        drop(slot);
        flush(renderer, child_ctx);
        return;
    }

    if !same_transition_frame(nami::Signal::snapshot(&state.frame), current_frame) {
        state.frame.set(current_frame);
    }

    let should_flush_child = match state.phase {
        TransitionPhase::Insertion => true,
        TransitionPhase::Removal => state
            .frozen_captured
            .as_ref()
            .is_none_or(|captured| !captured.load(Ordering::Acquire)),
    };
    let outer_core = state.stages[0].core.clone();
    record_pixel_stages(
        renderer,
        &state.stages,
        0,
        overlay_bounds,
        child_ctx,
        paint,
        should_flush_child,
        flush,
    );
    renderer.pixel_transition_overlays.push(outer_core);
}

#[cfg(all(waterui_feature = "effects", hydrolysis_gpu_painter))]
#[expect(
    clippy::too_many_arguments,
    reason = "recursive stage recording forwards the single slot context and one-shot flush closure"
)]
fn record_pixel_stages<E: TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    stages: &[PixelStage<E>],
    index: usize,
    overlay_bounds: kurbo::Rect,
    child_ctx: RenderContext,
    paint: &TransitionPaint<'_, E>,
    should_flush_child: bool,
    flush: impl FnOnce(&mut HydrolysisRenderer<E>, RenderContext),
) {
    let stage = &stages[index];
    let listed = index > 0;
    let runtime = Rc::clone(&stage.runtime);
    renderer.record_layer_node_in(&stage.core, overlay_bounds, listed, |renderer, _local| {
        renderer.program().program_mut().filter = Some(runtime);
        if index + 1 < stages.len() {
            record_pixel_stages(
                renderer,
                stages,
                index + 1,
                overlay_bounds,
                child_ctx,
                paint,
                should_flush_child,
                flush,
            );
        } else {
            // Keep the filtered layer's scope covering the full window overlay
            // so particles/shards outside the slot are never clipped and a
            // frozen removal keeps running its effect after the child stops
            // flushing.
            renderer.program().run().fill_paint(
                peniko::Fill::NonZero,
                kurbo::Affine::IDENTITY,
                cherenkov_record::Paint::Solid(cherenkov_record::WorkingColor::TRANSPARENT),
                &overlay_bounds,
            );
            if should_flush_child {
                let bounds = child_ctx.bounds();
                let key = crate::renderer::mount::ScopeKey {
                    role: "pixel_transition",
                    item: paint.runtime.scope_item(),
                };
                let scope = crate::renderer::ScopeDelta {
                    transform: child_ctx.local(),
                    hit_alpha: 1.0,
                };
                renderer.open_scope_with(
                    key,
                    child_ctx.local(),
                    1.0,
                    None,
                    child_ctx.local(),
                    scope,
                    paint.hit,
                );
                flush(renderer, RenderContext::new(child_ctx.local(), bounds));
                renderer.close_scope();
            }
        }
    });
}

/// The sampled translation, scale and rotation of a slot with `bounds`:
/// scale and rotation resolve about the slot's centre, then translation —
/// `TransitionProperties`' documented compose order.
pub fn transition_transform(
    properties: &TransitionProperties,
    bounds: kurbo::Rect,
) -> kurbo::Affine {
    let centre = (
        bounds.x0 + bounds.width() / 2.0,
        bounds.y0 + bounds.height() / 2.0,
    );
    kurbo::Affine::translate((
        f64::from(properties.translation[0]),
        f64::from(properties.translation[1]),
    )) * kurbo::Affine::translate(centre)
        * kurbo::Affine::rotate(f64::from(properties.rotation.to_radians()))
        * kurbo::Affine::scale_non_uniform(
            f64::from(properties.scale[0]),
            f64::from(properties.scale[1]),
        )
        * kurbo::Affine::translate((-centre.0, -centre.1))
}

/// Records `flush` at `ctx`, wrapping it in a lazily allocated Gaussian blur
/// filter layer while `radius_sample > 0.0` and recording directly otherwise.
pub fn record_with_blur_radius<E: TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    ctx: RenderContext,
    radius_sample: f32,
    blur_slot: &RefCell<Option<TransitionBlur<E>>>,
    owner: &Rc<NodeCell<E>>,
    flush: impl FnOnce(&mut HydrolysisRenderer<E>, RenderContext),
) {
    if radius_sample > 0.0 {
        let mut slot = blur_slot.borrow_mut();
        let blur = slot.get_or_insert_with(|| {
            let radius = nami::Binding::container(radius_sample);
            let mut guards = ParamGuards::default();
            let filter =
                waterui_graphics::backend::filtrate::filters::Blur(guards.bind(radius.clone()));
            let core = renderer.new_core();
            core.cell.set_parent(owner);
            TransitionBlur {
                core,
                radius,
                runtime: Rc::new(RefCell::new(FilteredRuntime::new(
                    AnyEffect::filter(filter),
                    guards,
                ))),
            }
        });
        #[expect(
            clippy::float_cmp,
            reason = "an unchanged sample skips the parameter write; any change is written"
        )]
        if nami::Signal::snapshot(&blur.radius) != radius_sample {
            blur.radius.set(radius_sample);
        }
        // The filtered layer host records the instance exactly as a
        // `FilteredView` node records its child: the engine filter covers
        // the host's whole program.
        renderer.link_placement(&blur.core, kurbo::Affine::IDENTITY);
        let runtime = Rc::clone(&blur.runtime);
        renderer.record_layer_node(&blur.core, ctx.bounds(), |renderer, local| {
            renderer.program().program_mut().filter = Some(runtime);
            flush(renderer, local);
        });
    } else {
        flush(renderer, ctx);
    }
}

/// Records one instance at `ctx` — through a Gaussian blur filter layer
/// while the sampled radius is nonzero, directly otherwise. The caller has
/// already opened the scope carrying the instance's other properties.
pub fn record_blurred<E: TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    ctx: RenderContext,
    paint: &TransitionPaint<'_, E>,
    flush: impl FnOnce(&mut HydrolysisRenderer<E>, RenderContext),
) {
    let properties = paint.properties;
    let radius_sample = properties.blur;
    let radius_sample = if radius_sample.is_finite() && radius_sample >= 0.0 {
        radius_sample
    } else {
        contract_violation!(
            "Hydrolysis: a transition sampled the blur radius {radius_sample}, which is not a \
             finite non-negative logical-pixel radius; the instance is drawn without blur"
        );
        0.0
    };
    record_with_blur_radius(
        renderer,
        ctx,
        radius_sample,
        &paint.runtime.blur,
        paint.owner,
        flush,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use waterui_structural_transition::PropertyTransition;

    fn removal_spec(milliseconds: u64) -> TransitionSpec {
        TransitionSpec::new(PropertyTransition::opacity())
            .with_animation(Animation::linear(Duration::from_millis(milliseconds)))
    }

    /// A fresh clock records its creation instant: sampling it then reports
    /// zero elapsed, while an older clock over the same spec completes —
    /// an idle stretch between collection frames cannot leak into a new
    /// clock's first delta.
    #[test]
    fn a_clock_born_after_idle_carries_no_elapsed_time() {
        let t0 = Instant::now();
        let spec = removal_spec(1_000);
        let mut old_state = spec.start(TransitionPhase::Removal, false);
        let mut old_clock = TransitionClock::new(t0);
        let mut fresh_state = spec.start(TransitionPhase::Removal, false);
        let mut fresh_clock = TransitionClock::new(t0 + Duration::from_secs(10));

        // The older clock over a 1s removal is done by t0+10s; the fresh
        // clock sampled at the same instant advanced nothing.
        assert!(!old_clock.advance(&mut old_state, t0 + Duration::from_secs(10)));
        assert!(fresh_clock.advance(&mut fresh_state, t0 + Duration::from_secs(10)));

        // +500ms on the fresh clock: half progress for a linear 1s removal.
        assert!(fresh_clock.advance(
            &mut fresh_state,
            t0 + Duration::from_secs(10) + Duration::from_millis(500)
        ));
        let progress = fresh_state.progress();
        assert!((progress - 0.5).abs() < 0.02, "{progress}");
    }

    /// A zero-duration state completes on its first advance regardless of the
    /// clock's delta.
    #[test]
    fn zero_duration_state_completes_on_first_advance() {
        let t0 = Instant::now();
        let spec = removal_spec(0);
        let mut state = spec.start(TransitionPhase::Removal, false);
        let mut clock = TransitionClock::new(t0);
        assert!(!clock.advance(&mut state, t0));
        assert!(state.is_complete());
    }
}
