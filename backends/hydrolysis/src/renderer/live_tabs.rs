//! Hydrolysis's realization of a tab container's [`TabsLook`]: its bar,
//! divider, item chromes and highlights recorded once, with every
//! [`Driven`](crate::theme::Driven) value a live operand.
//!
//! A [`LiveTabs`] keeps the bar's inputs — the selected item, each item's
//! interaction state and the press point — and retargets the parts'
//! operands when one changes, each under the motion its change runs with:
//! the look's [`Motion`](crate::theme::Motion) for an interaction change,
//! its value motion for a selection change (read through the change's
//! [`ChangeAnimation`]). The engine animates the recorded commands in
//! place, so a selection change, a hover or a press records nothing and
//! marks no node.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use kurbo::{Point, Rect, Vec2};
use nami::{Binding, Computed, Signal, SignalExt as _};
use waterui_animation::animation::{Animation, ChangeAnimation};
use waterui_core::Environment;
use waterui_core::id::Id;
use waterui_interaction::interaction::InteractionState;

use crate::renderer::chrome::{DragVelocity, LiveChrome, PartRuns, PartStep};
use crate::renderer::{HydrolysisRenderer, RenderContext};
use crate::text::TextEngine;
use crate::theme::{
    Change, Chrome, Inputs, RealizedCustom, Retarget, TabItem, TabItemGeometry, TabsLook, TabsValue,
};
use crate::time::Instant;

/// The interaction flags an item's own pointer and keyboard state set.
const LIVE: InteractionState = InteractionState::HOVERED
    .union(InteractionState::PRESSED)
    .union(InteractionState::FOCUSED);

/// Where a tab container's parts lie, in the widget's record space.
#[derive(Debug, Clone, PartialEq)]
pub struct TabsFrames {
    /// The bar's surface, extended through the safe-area regions of every
    /// edge it touches.
    pub surface: Rect,
    /// The bar's inner edge.
    pub divider: Rect,
    /// Each item's geometry, leading first.
    pub items: Vec<TabItemGeometry>,
}

/// One tab container's parts, recorded once with live operands.
///
/// The container keeps it across renders while its look, its frames and its
/// items stay the same; the interaction handles bound to each item steer it
/// between renders through [`Self::set_flag`] and [`Self::begin_press`], and
/// the selection steers it through its subscription.
pub struct LiveTabs {
    look: TabsLook,
    frames: TabsFrames,
    /// Shared item geometry slice passed to bar-level selection indicators.
    items: Rc<[TabItemGeometry]>,
    /// Each item's tag, leading first.
    tags: Vec<Id>,
    /// The index of the selected item; `None` while the selection names no
    /// item.
    selected: Cell<Option<usize>>,
    /// Continuous indicator position in item indices: `selected as f64` at
    /// rest, fractional while dragging, `None` when nothing is selected.
    position: Cell<Option<f64>>,
    press_point: Cell<Option<Point>>,
    drag: Cell<Option<Vec2>>,
    overscroll: Cell<Vec2>,
    dragged: Cell<bool>,
    velocity: RefCell<DragVelocity>,
    /// Live foreground preview selection: follows the committed `selection`
    /// at rest and tracks the tab currently beneath a dragged lens so icons
    /// and labels switch to the selected foreground colour live during drag.
    preview_selection: Binding<Id>,
    /// Each item's own hover, press and focus.
    states: Vec<Cell<InteractionState>>,
    bar: RealizedCustom<()>,
    divider: RealizedCustom<()>,
    /// Bar-level selection indicator beneath the items' icons and labels.
    indicator: Option<RealizedCustom<TabsValue>>,
    /// Bar-level selection indicator over the items' icons and labels.
    indicator_over_labels: Option<RealizedCustom<TabsValue>>,
    /// Each item's highlight, leading item first; `None` where the look
    /// draws none.
    highlights: Vec<Option<RealizedCustom<TabItem>>>,
    /// Each item's chrome as the look gave it, leading item first.
    specs: Vec<Chrome>,
    chromes: Vec<Rc<LiveChrome>>,
    /// The subscriptions to the selection and to the signals the parts'
    /// values follow.
    guards: RefCell<Vec<Box<dyn Any>>>,
    /// How many times the mount recorded the parts.
    #[cfg(test)]
    recordings: Cell<u32>,
}

impl std::fmt::Debug for LiveTabs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveTabs")
            .field("frames", &self.frames)
            .field("selected", &self.selected.get())
            .finish_non_exhaustive()
    }
}

/// What a signal one of the highlights' values follow does to the container
/// when it changes, under the animation the change carries.
type Retargeting = dyn Fn(&LiveTabs, Option<&Animation>);

impl LiveTabs {
    /// The look realized on `frames` for the items `tags`, at rest with the
    /// item at `selected` selected, each item wearing the chrome the look
    /// gives it for its flag of `flags`, resolving the colours in `env`.
    fn new(
        look: TabsLook,
        frames: TabsFrames,
        tags: Vec<Id>,
        selected: Option<usize>,
        preview_selection: Binding<Id>,
        flags: &[Computed<bool>],
        env: &Environment,
    ) -> Self {
        let count = tags.len();
        let item = |index: usize| TabItem {
            index,
            count,
            selected: selected == Some(index),
            geometry: frames.items[index],
        };
        let state = |index: usize| {
            if selected == Some(index) {
                InteractionState::SELECTED
            } else {
                InteractionState::empty()
            }
        };
        let items: Rc<[TabItemGeometry]> = Rc::from(frames.items.as_slice());
        let initial_position = selected.map(tab_position);
        let tabs_value = TabsValue {
            selected,
            position: initial_position,
            items: Rc::clone(&items),
        };
        let indicator_state = if selected.is_some() {
            InteractionState::SELECTED
        } else {
            InteractionState::empty()
        };
        let indicator_inputs = Inputs::at_rest(frames.surface, indicator_state, &tabs_value);
        let indicator = look
            .get_selection_indicator()
            .map(|part| part.realize(&indicator_inputs));
        let indicator_over_labels = look
            .get_selection_indicator_over_labels()
            .map(|part| part.realize(&indicator_inputs));
        let bar = look.bar().realize(&Inputs::at_rest(
            frames.surface,
            InteractionState::empty(),
            &(),
        ));
        let divider = look.divider().realize(&Inputs::at_rest(
            frames.divider,
            InteractionState::empty(),
            &(),
        ));
        let highlights = (0..count)
            .map(|index| {
                let item = item(index);
                look.item_highlight(&item).map(|part| {
                    part.realize(&Inputs::at_rest(item.geometry.bounds, state(index), &item))
                })
            })
            .collect();
        let specs: Vec<Chrome> = (0..count)
            .map(|index| look.item_chrome(&item(index), flags[index].clone()))
            .collect();
        let chromes = specs
            .iter()
            .enumerate()
            .map(|(index, spec)| {
                LiveChrome::realize(spec.clone(), frames.items[index].bounds, state(index), env)
            })
            .collect();
        Self {
            states: (0..count)
                .map(|_| Cell::new(InteractionState::empty()))
                .collect(),
            look,
            frames,
            items,
            tags,
            selected: Cell::new(selected),
            position: Cell::new(initial_position),
            press_point: Cell::new(None),
            drag: Cell::new(None),
            overscroll: Cell::new(Vec2::ZERO),
            dragged: Cell::new(false),
            velocity: RefCell::new(DragVelocity::new()),
            preview_selection,
            bar,
            divider,
            indicator,
            indicator_over_labels,
            highlights,
            specs,
            chromes,
            guards: RefCell::new(Vec::new()),
            #[cfg(test)]
            recordings: Cell::new(0),
        }
    }

    /// Subscribes the container to `selection` and to every signal the
    /// parts' values follow, so a change retargets the operands under
    /// the animation the change carries.
    fn subscribe(this: &Rc<Self>, selection: &Binding<Id>) {
        let mut guards: Vec<Box<dyn Any>> = Vec::new();
        let weak: Weak<Self> = Rc::downgrade(this);
        guards.push(Box::new(selection.watch(move |context| {
            if let Some(tabs) = weak.upgrade() {
                // A tag the realization does not know belongs to a
                // membership change the next render realizes afresh.
                if let Some(index) = tabs.tags.iter().position(|tag| tag == context.value()) {
                    tabs.change_selection(index, &ChangeAnimation::of(context.metadata()));
                }
            }
        })));
        for driven in this.indicator_drivens() {
            let weak_driven = Rc::downgrade(&driven);
            let target: Rc<Retargeting> = Rc::new(move |tabs, animation| {
                if let Some(driven) = weak_driven.upgrade() {
                    tabs.with_indicator_inputs(|inputs| {
                        driven.retarget(inputs, Change::Animated(animation));
                    });
                }
            });
            let weak: Weak<Self> = Rc::downgrade(this);
            let notify = Rc::new(move |animation: Option<Animation>| {
                if let Some(tabs) = weak.upgrade() {
                    target(&tabs, animation.as_ref());
                }
            }) as Rc<dyn Fn(Option<Animation>)>;
            guards.extend(driven.subscribe(notify));
        }
        for index in 0..this.tags.len() {
            let Some(highlight) = &this.highlights[index] else {
                continue;
            };
            for driven in &highlight.drivens {
                let weak_driven = Rc::downgrade(driven);
                let target: Rc<Retargeting> = Rc::new(move |tabs, animation| {
                    if let Some(driven) = weak_driven.upgrade() {
                        tabs.with_item_inputs(index, |inputs| {
                            driven.retarget(inputs, Change::Animated(animation));
                        });
                    }
                });
                let weak: Weak<Self> = Rc::downgrade(this);
                let notify = Rc::new(move |animation: Option<Animation>| {
                    if let Some(tabs) = weak.upgrade() {
                        target(&tabs, animation.as_ref());
                    }
                }) as Rc<dyn Fn(Option<Animation>)>;
                guards.extend(driven.subscribe(notify));
            }
        }
        *this.guards.borrow_mut() = guards;
    }

    fn indicator_drivens(&self) -> impl Iterator<Item = Rc<dyn Retarget<TabsValue>>> + '_ {
        self.indicator
            .iter()
            .chain(&self.indicator_over_labels)
            .flat_map(|part| part.drivens.iter().cloned())
    }

    /// The bar-level indicator's state: the selected item's hover, press and
    /// focus, `SELECTED` when a tab is selected, and `DRAGGED` while dragging.
    fn control_state(&self) -> InteractionState {
        let mut state = self
            .selected
            .get()
            .map_or_else(InteractionState::empty, |selected| {
                (self.states[selected].get() & LIVE) | InteractionState::SELECTED
            });
        state.set(InteractionState::DRAGGED, self.dragged.get());
        state
    }

    fn with_indicator_inputs<R>(&self, f: impl FnOnce(&Inputs<'_, TabsValue>) -> R) -> R {
        let value = TabsValue {
            selected: self.selected.get(),
            position: self.position.get(),
            items: Rc::clone(&self.items),
        };
        f(&Inputs {
            frame: self.frames.surface,
            state: self.control_state(),
            value: &value,
            drag: self.drag.get(),
            press_point: self.press_point.get(),
            velocity: self.velocity.borrow().current(),
            overscroll: self.overscroll.get(),
        })
    }

    fn retarget_indicators(&self, change: Change<'_>) {
        if self.indicator.is_none() && self.indicator_over_labels.is_none() {
            return;
        }
        self.with_indicator_inputs(|inputs| {
            for driven in self.indicator_drivens() {
                driven.retarget(inputs, change);
            }
        });
    }

    /// Item `index`'s state: its own hover, press and focus, and selected
    /// while it is the selected item.
    fn item_state(&self, index: usize) -> InteractionState {
        let mut state = self.states[index].get() & LIVE;
        state.set(
            InteractionState::SELECTED,
            self.selected.get() == Some(index),
        );
        state
    }

    /// Item `index` as the look's parts see it.
    fn item(&self, index: usize) -> TabItem {
        TabItem {
            index,
            count: self.tags.len(),
            selected: self.selected.get() == Some(index),
            geometry: self.frames.items[index],
        }
    }

    fn with_item_inputs<R>(&self, index: usize, f: impl FnOnce(&Inputs<'_, TabItem>) -> R) -> R {
        let state = self.item_state(index);
        let item = self.item(index);
        f(&Inputs {
            frame: item.geometry.bounds,
            state,
            value: &item,
            drag: None,
            press_point: self
                .press_point
                .get()
                .filter(|_| state.contains(InteractionState::PRESSED)),
            velocity: None,
            overscroll: Vec2::ZERO,
        })
    }

    /// Moves item `index`'s highlight to its current inputs under `change`,
    /// and its chrome to its current state under the chrome's own motion.
    fn retarget_item(&self, index: usize, change: Change<'_>) {
        if let Some(highlight) = &self.highlights[index] {
            self.with_item_inputs(index, |inputs| {
                for driven in &highlight.drivens {
                    driven.retarget(inputs, change);
                }
            });
        }
        self.chromes[index].sync(self.item_state(index));
    }

    /// Sets item `index`'s own interaction flags to `state`'s hover, press
    /// and focus, retargeting under the look's motion.
    fn set_states(&self, index: usize, state: InteractionState) {
        let state = state & LIVE;
        if self.states[index].get() == state {
            return;
        }
        let old = self.item_state(index);
        let old_control = self.control_state();
        self.states[index].set(state);
        if !self
            .states
            .iter()
            .any(|state| state.get().contains(InteractionState::PRESSED))
        {
            self.press_point.set(None);
        }
        self.retarget_item(
            index,
            Change::Interaction {
                old,
                motion: self.look.motion(),
            },
        );
        if self.selected.get() == Some(index) {
            self.retarget_indicators(Change::Interaction {
                old: old_control,
                motion: self.look.motion(),
            });
        }
    }

    /// Moves item `index`'s operands to the interaction state its handles
    /// reported for this render.
    pub(crate) fn sync(&self, index: usize, state: InteractionState) {
        self.set_states(index, state);
    }

    /// Sets or clears one live interaction flag (hover, press or focus) of
    /// item `index`.
    pub(crate) fn set_flag(&self, index: usize, flag: InteractionState, on: bool) {
        let mut state = self.states[index].get();
        state.set(flag, on);
        self.set_states(index, state);
    }

    /// Starts a press of item `index` at `origin`, in the widget's record
    /// space (`None` for a keyboard or synthetic press): the press point the
    /// highlight reads is `origin`, and the item's chrome starts ripple wave
    /// `wave` there.
    pub(crate) fn begin_press(
        &self,
        index: usize,
        wave: usize,
        origin: Option<Point>,
        at: Instant,
    ) {
        self.press_point.set(origin);
        self.chromes[index].begin_wave(wave, origin, at);
        self.set_flag(index, InteractionState::PRESSED, true);
    }

    /// Moves item `index`'s active press point to `point`: its chrome's
    /// values that read it follow the pointer.
    pub(crate) fn move_press(&self, index: usize, point: Point, at: Instant) {
        self.chromes[index].move_press(point, at);
    }

    /// Fades ripple wave `wave` of item `index`'s chrome out.
    pub(crate) fn fade_wave(&self, index: usize, wave: usize) {
        self.chromes[index].fade_wave(wave);
    }

    /// Drops every wave of item `index`'s chrome without animating.
    pub(crate) fn clear_waves(&self, index: usize) {
        self.chromes[index].clear_waves();
    }

    /// The selection became item `index` under `change`: the two items it
    /// touches move their highlights under the look's value motion, their
    /// chromes move to their new selected state, and any bar-level indicator
    /// glides to `index`.
    pub(crate) fn change_selection(&self, index: usize, change: &ChangeAnimation) {
        let previous = self.selected.replace(Some(index));
        let target_pos = Some(tab_position(index));
        let prev_pos = self.position.replace(target_pos);
        if let Some(&tag) = self.tags.get(index)
            && self.preview_selection.snapshot() != tag
        {
            self.preview_selection.set(tag);
        }
        if previous == Some(index) && prev_pos == target_pos {
            return;
        }
        let motion = self.look.motion();
        let change = Change::Value { change, motion };
        if let Some(previous) = previous
            && previous != index
        {
            self.retarget_item(previous, change);
        }
        self.retarget_item(index, change);
        self.retarget_indicators(change);
    }

    /// Whether the bar's selection indicator follows a drag.
    pub(crate) const fn drags(&self) -> bool {
        self.look.get_drag().is_some()
    }

    /// Whether a drag is currently active on the bar's selection indicator.
    pub(crate) const fn is_dragging(&self) -> bool {
        self.dragged.get()
    }

    /// The index of the selected item the operands show.
    pub(crate) const fn selected(&self) -> Option<usize> {
        self.selected.get()
    }

    /// Starts a drag of the bar-level selection indicator.
    pub(crate) fn begin_drag(&self, at: Instant) {
        if self.dragged.get() {
            return;
        }
        let old = self.control_state();
        self.dragged.set(true);
        self.velocity.borrow_mut().start(Vec2::ZERO, at);
        self.retarget_indicators(Change::Interaction {
            old,
            motion: self.look.motion(),
        });
    }

    /// Moves the drag to `offset` from where the press landed, updating the
    /// continuous indicator position and smoothed velocity with no animation.
    pub(crate) fn drag_to(&self, offset: Vec2, at: Instant) {
        let Some(drag) = self.look.get_drag() else {
            return;
        };
        let Some(selected) = self.selected.get() else {
            return;
        };
        self.drag.set(Some(offset));
        self.overscroll
            .set(drag.overscroll(selected, Some(offset), &self.items));
        self.velocity.borrow_mut().sample(offset, at);
        let pos = drag.position(selected, Some(offset), &self.items);
        self.position.set(Some(pos));
        if !self.tags.is_empty() {
            let hovered = drag.settles_on(pos, self.tags.len());
            let hovered_tag = self.tags[hovered];
            if self.preview_selection.snapshot() != hovered_tag {
                self.preview_selection.set(hovered_tag);
            }
        }
        self.retarget_indicators(Change::Animated(None));
    }

    /// Ends the drag, settling on the nearest tab item.
    pub(crate) fn end_drag(&self, selection: &Binding<Id>) {
        let Some(drag) = self.look.get_drag() else {
            return;
        };
        let Some(pos) = self.position.get() else {
            self.cancel_drag();
            return;
        };
        if self.tags.is_empty() {
            self.cancel_drag();
            return;
        }
        let settled = drag.settles_on(pos, self.tags.len());
        let tag = self.tags[settled];
        if selection.snapshot() == tag {
            self.cancel_drag();
        } else {
            let old = self.control_state();
            self.drag.set(None);
            self.overscroll.set(Vec2::ZERO);
            self.dragged.set(false);
            self.velocity.borrow_mut().reset();
            if self.preview_selection.snapshot() != tag {
                self.preview_selection.set(tag);
            }
            selection.set(tag);
            self.retarget_indicators(Change::Interaction {
                old,
                motion: self.look.motion(),
            });
        }
    }

    /// Cancels an active drag and returns the indicator to the selected item
    /// under the look's value motion.
    pub(crate) fn cancel_drag(&self) {
        let old = self.control_state();
        self.drag.set(None);
        self.overscroll.set(Vec2::ZERO);
        self.dragged.set(false);
        self.velocity.borrow_mut().reset();
        let selected = self.selected.get();
        self.position.set(selected.map(tab_position));
        if let Some(index) = selected
            && let Some(&tag) = self.tags.get(index)
            && self.preview_selection.snapshot() != tag
        {
            self.preview_selection.set(tag);
        }
        self.retarget_indicators(Change::Value {
            change: &ChangeAnimation::Unspecified,
            motion: self.look.motion(),
        });
        self.retarget_indicators(Change::Interaction {
            old,
            motion: self.look.motion(),
        });
    }

    /// The chrome item `index` wears, as the look gave it.
    pub(crate) fn chrome(&self, index: usize) -> &Chrome {
        &self.specs[index]
    }

    /// Whether this realizes `frames` for `tags`.
    fn realizes(&self, frames: &TabsFrames, tags: &[Id]) -> bool {
        self.frames == *frames && self.tags == tags
    }

    /// The steps beneath the items' icons and labels: the bar, the divider,
    /// any bar-level selection indicator, then each item's highlight and
    /// chrome.
    fn steps(tabs: &Rc<Self>) -> Vec<PartStep> {
        let mut steps: Vec<PartStep> = Self::counted(tabs).collect();
        steps.push(PartStep::part(
            tabs,
            0,
            |tabs: &Self| core::slice::from_ref(&tabs.bar),
            |tabs: &Self| tabs.frames.surface,
        ));
        steps.push(PartStep::part(
            tabs,
            0,
            |tabs: &Self| core::slice::from_ref(&tabs.divider),
            |tabs: &Self| tabs.frames.divider,
        ));
        steps.extend(PartStep::parts(
            tabs,
            |tabs: &Self| tabs.indicator.as_slice(),
            |tabs: &Self| tabs.frames.surface,
        ));
        for index in 0..tabs.frames.items.len() {
            steps.extend(PartStep::parts(
                tabs,
                move |tabs: &Self| tabs.highlights[index].as_slice(),
                move |tabs: &Self| tabs.frames.items[index].bounds,
            ));
            steps.extend(LiveChrome::layer_steps(&tabs.chromes[index]));
        }
        steps
    }

    /// The steps over the items' icons and labels: any bar-level indicator
    /// declared with [`TabsLook::selection_indicator_over_labels`].
    fn steps_over_labels(tabs: &Rc<Self>) -> Vec<PartStep> {
        PartStep::parts(
            tabs,
            |tabs: &Self| tabs.indicator_over_labels.as_slice(),
            |tabs: &Self| tabs.frames.surface,
        )
        .collect()
    }

    /// A step that draws nothing and counts the recordings of the run it
    /// opens.
    #[cfg(test)]
    fn counted(tabs: &Rc<Self>) -> impl Iterator<Item = PartStep> {
        let tabs = Rc::clone(tabs);
        core::iter::once(PartStep::content(move |_| {
            tabs.recordings.set(tabs.recordings.get() + 1);
        }))
    }

    /// No step: only a test build counts recordings.
    #[cfg(not(test))]
    fn counted(_tabs: &Rc<Self>) -> impl Iterator<Item = PartStep> {
        core::iter::empty()
    }

    /// How many times the mount recorded the parts.
    #[cfg(test)]
    pub(crate) const fn recordings(&self) -> u32 {
        self.recordings.get()
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "tab indices are small integers far below 2^53"
)]
const fn tab_position(index: usize) -> f64 {
    index as f64
}

/// A tab container's live parts and the recording its program lists: the
/// identity the mount keeps them by.
#[derive(Clone)]
pub struct LiveTabsParts {
    tabs: Rc<LiveTabs>,
    layers: Rc<RefCell<Option<PartRuns>>>,
    over_labels: Rc<RefCell<Option<PartRuns>>>,
}

impl LiveTabsParts {
    /// The look `look` on `frames` for the items `tags`, following
    /// `selection`: the parts in `slot` when they already realize them,
    /// otherwise fresh parts at rest with the item at `selected` selected,
    /// replacing them. `slot` is emptied by the caller whenever the look is
    /// requested again.
    pub(crate) fn ensure<'a>(
        slot: &'a mut Option<Self>,
        look: &TabsLook,
        frames: TabsFrames,
        tags: &[Id],
        selected: Option<usize>,
        (selection, preview_selection): (&Binding<Id>, &Binding<Id>),
        env: &Environment,
    ) -> &'a Self {
        if !slot
            .as_ref()
            .is_some_and(|parts| parts.tabs.realizes(&frames, tags))
        {
            let flags: Vec<Computed<bool>> = tags
                .iter()
                .map(|tag| {
                    let tag = *tag;
                    selection
                        .clone()
                        .map(move |current: Id| current == tag)
                        .distinct()
                        .computed()
                })
                .collect();
            let live = Rc::new(LiveTabs::new(
                look.clone(),
                frames,
                tags.to_vec(),
                selected,
                preview_selection.clone(),
                &flags,
                env,
            ));
            LiveTabs::subscribe(&live, selection);
            *slot = Some(Self {
                tabs: live,
                layers: Rc::default(),
                over_labels: Rc::default(),
            });
        }
        slot.as_ref().expect("the tabs parts were just ensured")
    }

    pub(crate) const fn tabs(&self) -> &Rc<LiveTabs> {
        &self.tabs
    }

    /// Lists the parts beneath the items' icons and labels in `ctx`: the
    /// bar, the divider, any bar-level selection indicator, then each item's
    /// highlight and chrome.
    pub(crate) fn push<E: TextEngine>(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
    ) {
        let scope = renderer.material_scope();
        let mut layers = self.layers.borrow_mut();
        PartRuns::ensure(&mut layers, scope, || LiveTabs::steps(&self.tabs)).push(
            renderer,
            ctx,
            "tabs-part",
        );
    }

    /// Lists any bar-level selection indicator declared over the items'
    /// icons and labels in `ctx`.
    pub(crate) fn push_over_labels<E: TextEngine>(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
    ) {
        if self.tabs.indicator_over_labels.is_none() {
            return;
        }
        let scope = renderer.material_scope();
        let mut layers = self.over_labels.borrow_mut();
        PartRuns::ensure(&mut layers, scope, || {
            LiveTabs::steps_over_labels(&self.tabs)
        })
        .push(renderer, ctx, "tabs-over-labels");
    }
}
