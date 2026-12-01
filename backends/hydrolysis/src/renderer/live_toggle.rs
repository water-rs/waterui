//! Hydrolysis's realization of a toggle's [`ToggleControl`]: its parts
//! recorded once, with every [`Driven`](crate::theme::Driven) value a live
//! operand.
//!
//! A [`LiveToggle`] keeps the toggle's inputs — the value, the interaction
//! state, the press point and the drag — and retargets the parts' operands
//! when one changes, each under the motion its change runs with: the
//! control's [`Motion`](crate::theme::Motion) for an interaction change, the
//! operand's [`ValueMotion`](crate::theme::ValueMotion) for a value change
//! (read through the change's
//! [`ChangeAnimation`](waterui_animation::animation::ChangeAnimation)), none for
//! a drag that tracks the finger. The engine animates the recorded commands
//! in place, so a toggle, hover, press or drag records nothing, walks no
//! tree and runs no layout pass.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::{Rc, Weak};

use cherenkov_record::{MaterialEffect, Recorder, ShapeData};
use kurbo::{Point, Rect, Vec2};
#[cfg(feature = "toggle")]
use nami::Binding;
use nami::Signal;
use waterui_animation::animation::{Animation, ChangeAnimation};
use waterui_interaction::interaction::InteractionState;

#[cfg(feature = "toggle")]
use crate::renderer::chrome::varies_live;
use crate::renderer::chrome::{DragVelocity, LiveSource, opacity_runs};
use crate::renderer::recording::{LoweredResources, SceneResources};
use crate::renderer::{HydrolysisRenderer, RenderContext};
use crate::theme::live::Operand;
use crate::theme::{
    Backdrop, Change, Inputs, InteractionMotion, LiveDriven, RealizedCustom, Retarget,
    ToggleControl,
};
#[cfg(feature = "toggle")]
use crate::time::Instant;

/// A backdrop shape, which clips a backdrop member (so it accepts a single
/// shaped animation rather than a keyframe track).
struct BackdropShapeOperand(Rc<LiveDriven<ShapeData, bool>>);

impl Retarget<bool> for BackdropShapeOperand {
    fn retarget(&self, inputs: &Inputs<'_, bool>, change: Change<'_>) {
        self.0.retarget_shaped(inputs, change);
    }

    fn subscribe(&self, notify: Rc<dyn Fn(Option<Animation>)>) -> Option<Box<dyn Any>> {
        self.0.subscribe(notify)
    }
}

/// A backdrop effect, which reads the interaction state alone, retargeted
/// with a toggle's inputs.
struct EffectOperand(Rc<LiveDriven<MaterialEffect, ()>>);

impl Retarget<bool> for EffectOperand {
    fn retarget(&self, inputs: &Inputs<'_, bool>, change: Change<'_>) {
        self.0.retarget_shaped(
            &Inputs {
                frame: inputs.frame,
                state: inputs.state,
                value: &(),
                drag: inputs.drag,
                press_point: inputs.press_point,
                velocity: inputs.velocity,
            },
            change,
        );
    }

    fn subscribe(&self, notify: Rc<dyn Fn(Option<Animation>)>) -> Option<Box<dyn Any>> {
        self.0.subscribe(notify)
    }
}

/// The control's backdrop stage, realized.
struct RealizedBackdrop {
    shape: Rc<LiveDriven<ShapeData, bool>>,
    effect: Rc<LiveDriven<MaterialEffect, ()>>,
    material: Backdrop,
}

/// One toggle control's parts, recorded once with live operands.
///
/// The toggle keeps it across renders while its [`ToggleControl`] and frame
/// stay the same; the interaction handles bound to the toggle steer it
/// between renders through [`Self::set_flag`] and [`Self::begin_wave`], and
/// the toggle's drag through [`Self::begin_drag`], [`Self::drag_to`] and
/// [`Self::end_drag`].
pub struct LiveToggle {
    control: ToggleControl,
    /// The control's frame in the widget's record space.
    frame: Rect,
    value: Cell<bool>,
    state: Cell<InteractionState>,
    press_point: Cell<Option<Point>>,
    drag: Cell<Option<Vec2>>,
    velocity: RefCell<DragVelocity>,
    /// The parts below the backdrop, bottom first.
    below: Vec<RealizedCustom<bool>>,
    backdrop: Option<RealizedBackdrop>,
    /// The parts above the backdrop, bottom first.
    above: Vec<RealizedCustom<bool>>,
    #[cfg(feature = "toggle")]
    group_opacity: Rc<LiveDriven<f32, bool>>,
    /// Every operand of the control, for retargeting.
    drivens: Vec<Rc<dyn Retarget<bool>>>,
    /// The subscriptions to the value and to the signals the parts' values
    /// follow.
    guards: RefCell<Vec<Box<dyn Any>>>,
    /// How many times the mount recorded the parts.
    #[cfg(test)]
    recordings: Cell<u32>,
}

impl std::fmt::Debug for LiveToggle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveToggle")
            .field("frame", &self.frame)
            .field("value", &self.value.get())
            .field("state", &self.state.get())
            .finish_non_exhaustive()
    }
}

impl LiveToggle {
    /// The control realized on `frame`, at rest in `state` showing `value`.
    fn new(control: ToggleControl, frame: Rect, state: InteractionState, value: bool) -> Self {
        let inputs = Inputs::at_rest(frame, state, &value);
        let below = control.realize_below(&inputs);
        let above = control.realize_above(&inputs);
        let backdrop = control.get_backdrop().map(|backdrop| RealizedBackdrop {
            shape: Rc::new(LiveDriven::new(backdrop.shape().clone(), &inputs)),
            effect: Rc::new(LiveDriven::new(
                backdrop.material().effect().clone(),
                &Inputs::at_rest(frame, state, &()),
            )),
            material: backdrop.material().clone(),
        });
        #[cfg(feature = "toggle")]
        let group_opacity = Rc::new(LiveDriven::new(
            control.get_group_opacity().clone(),
            &inputs,
        ));
        let mut drivens: Vec<Rc<dyn Retarget<bool>>> = below
            .iter()
            .flat_map(|part| part.drivens.iter().cloned())
            .collect();
        if let Some(backdrop) = &backdrop {
            drivens.push(Rc::new(BackdropShapeOperand(Rc::clone(&backdrop.shape))));
            drivens.push(Rc::new(EffectOperand(Rc::clone(&backdrop.effect))));
        }
        drivens.extend(above.iter().flat_map(|part| part.drivens.iter().cloned()));
        #[cfg(feature = "toggle")]
        drivens.push(Rc::clone(&group_opacity) as Rc<dyn Retarget<bool>>);
        Self {
            control,
            frame,
            value: Cell::new(value),
            state: Cell::new(state),
            press_point: Cell::new(None),
            drag: Cell::new(None),
            velocity: RefCell::new(DragVelocity::new()),
            below,
            backdrop,
            above,
            #[cfg(feature = "toggle")]
            group_opacity,
            drivens,
            guards: RefCell::new(Vec::new()),
            #[cfg(test)]
            recordings: Cell::new(0),
        }
    }

    /// Subscribes the toggle to `binding` and to every signal its parts'
    /// values follow, so a change retargets the operands under the
    /// animation the change carries.
    fn subscribe<S>(this: &Rc<Self>, binding: &S)
    where
        S: Signal<Output = bool>,
        S::Guard: 'static,
    {
        let mut guards: Vec<Box<dyn Any>> = Vec::new();
        let weak: Weak<Self> = Rc::downgrade(this);
        guards.push(Box::new(binding.watch(move |context| {
            if let Some(toggle) = weak.upgrade() {
                toggle.change_value(*context.value(), &ChangeAnimation::of(context.metadata()));
            }
        })));
        for driven in this.drivens() {
            let weak: Weak<Self> = Rc::downgrade(this);
            let target = Rc::downgrade(&driven);
            let notify: Rc<dyn Fn(Option<Animation>)> =
                Rc::new(move |animation: Option<Animation>| {
                    if let (Some(toggle), Some(target)) = (weak.upgrade(), target.upgrade()) {
                        toggle.retarget_one(&*target, Change::Animated(animation.as_ref()));
                    }
                });
            if let Some(guard) = driven.subscribe(notify) {
                guards.push(guard);
            }
        }
        *this.guards.borrow_mut() = guards;
    }

    fn drivens(&self) -> impl Iterator<Item = Rc<dyn Retarget<bool>>> + '_ {
        self.drivens.iter().cloned()
    }

    /// The group opacity operand, when the control's group opacity varies
    /// between renders in `state`: with a signal, with hover, press, focus
    /// or the value. A fixed opacity is [`Self::fixed_group_opacity`].
    #[cfg(feature = "toggle")]
    pub(crate) fn live_group_opacity(&self, state: InteractionState) -> Option<Operand<f32>> {
        varies_live(
            self.control.get_group_opacity(),
            self.frame,
            state,
            &[false, true],
        )
        .then(|| self.group_opacity.operand().clone())
    }

    /// The group opacity of the control at rest in `state`.
    #[cfg(feature = "toggle")]
    pub(crate) fn fixed_group_opacity(&self, state: InteractionState) -> f32 {
        self.control.get_group_opacity().target(&Inputs::at_rest(
            self.frame,
            state,
            &self.value.get(),
        ))
    }

    /// The space the control's group composites in.
    #[cfg(feature = "toggle")]
    pub(crate) fn group_blend_space(&self) -> Option<cherenkov_record::BlendSpace> {
        self.control.get_group_blend_space()
    }

    /// The area the control's parts draw in: its frame and its reach.
    pub(crate) fn visual_bounds(&self) -> Rect {
        let reach = f64::from(self.control.get_reach());
        self.frame.inflate(reach, reach)
    }

    fn with_inputs<R>(&self, f: impl FnOnce(&Inputs<'_, bool>) -> R) -> R {
        let value = self.value.get();
        f(&Inputs {
            frame: self.frame,
            state: self.state.get(),
            value: &value,
            drag: self.drag.get(),
            press_point: self.press_point.get(),
            velocity: self.velocity.borrow().current(),
        })
    }

    fn retarget_one(&self, driven: &dyn Retarget<bool>, change: Change<'_>) {
        self.with_inputs(|inputs| driven.retarget(inputs, change));
    }

    /// Moves every operand to the toggle's current inputs under `change`.
    fn retarget(&self, change: Change<'_>) {
        self.with_inputs(|inputs| {
            for driven in self.drivens() {
                driven.retarget(inputs, change);
            }
        });
    }

    /// The toggle's value became `value` under `change`: its operands move
    /// under their value motion.
    pub(crate) fn change_value(&self, value: bool, change: &ChangeAnimation) {
        if self.value.replace(value) == value {
            return;
        }
        self.retarget(Change::Value {
            change,
            motion: self.control.motion(),
        });
    }

    /// Moves every operand to `state`, each under its motion's transition
    /// for the change; a change of the disabled or selected state is applied
    /// by a render and snaps.
    pub(crate) fn sync(&self, state: InteractionState) {
        let old = self.state.replace(state);
        if old == state {
            return;
        }
        if !state.contains(InteractionState::PRESSED) {
            self.press_point.set(None);
            self.velocity.borrow_mut().reset();
        }
        self.retarget(Change::Interaction {
            old,
            motion: self.control.motion(),
        });
    }

    /// Sets or clears one live interaction flag (hover, press, focus or
    /// drag).
    pub(crate) fn set_flag(&self, flag: InteractionState, on: bool) {
        let mut state = self.state.get();
        if state.contains(InteractionState::DISABLED) {
            return;
        }
        state.set(flag, on);
        self.sync(state);
    }

    /// Starts a press at `origin`, in the widget's record space (`None`
    /// presses at the frame's centre): the press point the parts read moves
    /// there.
    pub(crate) fn begin_wave(&self, origin: Option<Point>) {
        self.press_point.set(origin);
    }

    /// Starts a drag of the knob: the toggle reads as dragged.
    #[cfg(feature = "toggle")]
    pub(crate) fn begin_drag(&self, at: Instant) {
        self.velocity.borrow_mut().start(Vec2::ZERO, at);
        self.set_flag(InteractionState::DRAGGED, true);
    }

    /// Moves the drag to `offset` from where the press landed. The operands
    /// track it with no animation, so they follow the finger.
    #[cfg(feature = "toggle")]
    pub(crate) fn drag_to(&self, offset: Vec2, at: Instant) {
        self.drag.set(Some(offset));
        self.velocity.borrow_mut().sample(offset, at);
        self.retarget(Change::Animated(None));
    }

    /// Ends the drag with the toggle settling on `settled`: the value is set
    /// on `binding` when it differs, and the operands settle there under
    /// their value motion from the position and velocity the drag left them
    /// at.
    #[cfg(feature = "toggle")]
    pub(crate) fn end_drag(&self, settled: bool, binding: &Binding<bool>) {
        self.drag.set(None);
        self.velocity.borrow_mut().reset();
        if binding.snapshot() == settled {
            self.retarget(Change::Value {
                change: &ChangeAnimation::Unspecified,
                motion: self.control.motion(),
            });
        } else {
            // The value's change reaches the operands through the
            // subscription, with the drag already gone.
            binding.set(settled);
        }
        self.set_flag(InteractionState::DRAGGED, false);
    }

    /// The interaction motion the toggle's interaction handles run with:
    /// the engine animates the parts, so the handles' scalars snap and only
    /// the hit region's press delay matters.
    pub(crate) fn handle_motion(control: &ToggleControl) -> InteractionMotion {
        let snap = Animation::linear(core::time::Duration::ZERO);
        InteractionMotion {
            hover_opacity: 0.0,
            focus_opacity: 0.0,
            pressed_opacity: 0.0,
            dragged_opacity: 0.0,
            hover_enter: snap.clone(),
            hover_exit: snap.clone(),
            focus_enter: snap.clone(),
            focus_exit: snap.clone(),
            press_fade_in: snap.clone(),
            press_fade_out: snap.clone(),
            press_grow: snap,
            press_shape: control.motion().press.enter.clone(),
            minimum_press_duration: core::time::Duration::ZERO,
            touch_delay: control.get_hit().get_press_delay(),
        }
    }

    /// Whether this toggle realizes `control` on `frame`.
    fn realizes(&self, control: &ToggleControl, frame: Rect) -> bool {
        self.control.same(control) && self.frame == frame
    }

    /// How many times the mount recorded the parts.
    #[cfg(test)]
    pub(crate) const fn recordings(&self) -> u32 {
        self.recordings.get()
    }

    /// The interaction state the operands show.
    #[cfg(test)]
    pub(crate) const fn state(&self) -> InteractionState {
        self.state.get()
    }
}

/// Which side of the backdrop a source records.
#[derive(Clone, Copy)]
enum Layer {
    Below,
    Above,
}

/// The source that records a run of one layer of a toggle's parts.
struct ToggleSource {
    toggle: Rc<LiveToggle>,
    layer: Layer,
    /// The parts of the layer the run records.
    parts: Range<usize>,
}

impl LiveSource for ToggleSource {
    fn record(
        &self,
        recorder: &mut Recorder,
        _resources: &SceneResources,
    ) -> Option<LoweredResources> {
        #[cfg(test)]
        self.toggle.recordings.set(self.toggle.recordings.get() + 1);
        let parts = match self.layer {
            Layer::Below => &self.toggle.below,
            Layer::Above => &self.toggle.above,
        };
        for part in &parts[self.parts.clone()] {
            part.record(recorder, self.toggle.frame);
        }
        None
    }
}

/// One run of a layer of a toggle's parts: the source that records it, and
/// the operand its layer opacity follows when it is one part with an
/// opacity of its own.
type ToggleRun = (Option<Operand<f32>>, Rc<dyn LiveSource>);

/// A toggle's live control and the sources its program lists: the identity
/// the mount keeps the recordings by. The parts of each layer drawn whole
/// record together; a part with an opacity of its own records alone.
#[derive(Clone)]
pub struct LiveToggleParts {
    toggle: Rc<LiveToggle>,
    below: Vec<ToggleRun>,
    above: Vec<ToggleRun>,
}

impl LiveToggleParts {
    fn new<S>(toggle: LiveToggle, binding: &S) -> Self
    where
        S: Signal<Output = bool>,
        S::Guard: 'static,
    {
        let toggle = Rc::new(toggle);
        LiveToggle::subscribe(&toggle, binding);
        let runs = |layer, parts: &[RealizedCustom<bool>]| -> Vec<ToggleRun> {
            opacity_runs(parts.iter().map(|part| part.opacity().cloned()))
                .into_iter()
                .map(|(opacity, parts)| -> ToggleRun {
                    let source: Rc<dyn LiveSource> = Rc::new(ToggleSource {
                        toggle: Rc::clone(&toggle),
                        layer,
                        parts,
                    });
                    (opacity, source)
                })
                .collect()
        };
        Self {
            below: runs(Layer::Below, &toggle.below),
            above: runs(Layer::Above, &toggle.above),
            toggle,
        }
    }

    /// The control `control` on `frame` showing `binding`: the parts in
    /// `slot` when they already realize it — moved to `state` — otherwise
    /// fresh parts recorded at `state`, replacing them.
    pub(crate) fn ensure<'a, S>(
        slot: &'a mut Option<Self>,
        control: &ToggleControl,
        frame: Rect,
        state: InteractionState,
        binding: &S,
    ) -> &'a Self
    where
        S: Signal<Output = bool>,
        S::Guard: 'static,
    {
        match slot {
            Some(parts) if parts.toggle.realizes(control, frame) => parts.toggle.sync(state),
            _ => {
                *slot = Some(Self::new(
                    LiveToggle::new(control.clone(), frame, state, binding.snapshot()),
                    binding,
                ));
            }
        }
        slot.as_ref().expect("the toggle parts were just ensured")
    }

    pub(crate) const fn toggle(&self) -> &Rc<LiveToggle> {
        &self.toggle
    }

    /// Lists the control's parts in `ctx`: those below the backdrop, the
    /// backdrop material over them, then those above it.
    pub(crate) fn push<E: crate::text::TextEngine>(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
    ) {
        self.push_keyed(renderer, ctx, 0);
    }

    /// Lists the control's parts in `ctx` under a caller-supplied `item_prefix`
    /// so one widget can mount multiple live toggles in the same record without
    /// colliding on scope keys.
    pub(crate) fn push_keyed<E: crate::text::TextEngine>(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
        item_prefix: u64,
    ) {
        push_runs(renderer, ctx, &self.below, "toggle-below-part", item_prefix);
        if let Some(backdrop) = &self.toggle.backdrop {
            renderer.draw_context(ctx, |recorder| {
                recorder.backdrop_material(
                    backdrop.shape.live(),
                    backdrop.material.shader(),
                    backdrop.material.capture(),
                    backdrop.effect.live(),
                );
            });
        }
        push_runs(renderer, ctx, &self.above, "toggle-above-part", item_prefix);
    }
}

/// Lists `runs` in `ctx`, in paint order, a run with an opacity in a live
/// scope keyed `role` and its index (shifted under `item_prefix`).
fn push_runs<E: crate::text::TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    ctx: RenderContext,
    runs: &[ToggleRun],
    role: &'static str,
    item_prefix: u64,
) {
    for (index, (opacity, source)) in runs.iter().enumerate() {
        let key = crate::renderer::mount::ScopeKey {
            role,
            item: (item_prefix << 8) | (index as u64),
        };
        renderer.with_part_opacity(key, opacity.as_ref(), ctx, |renderer| {
            renderer.push_live(ctx, source);
        });
    }
}
