//! Replayable interaction state layers.
//!
//! Hover, press, and focus visuals are captured once per structural rebuild as
//! retained fragments wrapped in [`DynamicOpacityDraw`]/[`DynamicTransformDraw`]
//! nodes whose scalars are renderer-local animation handles. Pointer
//! interactions then *replay* the retained window frame (re-sampling those
//! handles) instead of re-dispatching the view tree, which keeps hover/press
//! feedback on the cheap window-refresh path.

// glob import of the module vocabulary — the renderer internals are designed to be used wholesale
#[allow(clippy::wildcard_imports)]
use super::*;
use crate::renderer::chrome::LiveChrome;
#[cfg(feature = "picker")]
use crate::renderer::live_segmented::LiveSegmented;
#[cfg(feature = "navigation")]
use crate::renderer::live_tabs::LiveTabs;
#[cfg(any(feature = "toggle", feature = "picker", feature = "list"))]
use crate::renderer::live_toggle::LiveToggle;
use crate::theme::InteractionMotion;
use kurbo::Point;
use waterui_interaction::interaction::InteractionState;

/// Maximum number of overlapping press ripple waves tracked per widget.
pub const MAX_PRESS_WAVES: usize = 4;

/// A sampled press ripple wave for interaction unit tests.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SampledWave {
    pub origin: Option<kurbo::Point>,
    pub progress: f32,
    pub opacity: f32,
}

/// One press ripple wave slot: every press spawns its own wave (Material/the M3 reference
/// semantics), so rapid re-presses overlap while older waves fade out.
#[derive(Debug)]
pub struct WaveLayer {
    alpha: AnimatedScalarHandle,
    progress: AnimatedScalarHandle,
    /// Origin of this wave's press in WINDOW coordinates (the raw pointer-down
    /// point). Widgets map it into their own local frame at draw time via
    /// the live hit transform, so it stays correct under arbitrary nesting
    /// and scroll offsets.
    origin: Cell<Option<kurbo::Point>>,
    pressing: Cell<bool>,
    pressed_at: Cell<Option<Instant>>,
    released_at: Cell<Option<Instant>>,
    /// When an engine-realized wave's fade-out ends. The engine animates
    /// that fade, so the slot stays claimed until then.
    fading_until: Cell<Option<Instant>>,
    /// Monotonic press sequence, used to order sampled waves oldest-to-newest
    /// and to pick the recycle victim when every slot is still visible.
    seq: Cell<u64>,
}

impl WaveLayer {
    pub(crate) const fn new(alpha: AnimatedScalarHandle, progress: AnimatedScalarHandle) -> Self {
        Self {
            alpha,
            progress,
            origin: Cell::new(None),
            pressing: Cell::new(false),
            pressed_at: Cell::new(None),
            released_at: Cell::new(None),
            fading_until: Cell::new(None),
            seq: Cell::new(0),
        }
    }

    /// Whether this wave should currently read as pressed: an active press, or
    /// a released press still inside the Material minimum press duration.
    pub(crate) fn visually_pressed(&self, minimum_press_duration: Duration, now: Instant) -> bool {
        if self.pressing.get() {
            return true;
        }
        if self.released_at.get().is_none() {
            return false;
        }
        self.pressed_at
            .get()
            .is_some_and(|pressed_at| now.duration_since(pressed_at) < minimum_press_duration)
    }

    fn visible(&self, now: Instant) -> bool {
        self.pressing.get()
            || self.alpha.sample(now) > 0.0
            || self.fading_until.get().is_some_and(|until| now < until)
    }

    /// When this wave's deferred fade-out is due, if a release is pending.
    fn release_due(&self, minimum_press_duration: Duration) -> Option<Instant> {
        if self.pressing.get() || self.released_at.get().is_none() {
            return None;
        }
        self.pressed_at
            .get()
            .map(|pressed_at| pressed_at + minimum_press_duration)
    }

    fn copy_state_from(&self, previous: &Self) {
        self.origin.set(previous.origin.get());
        self.pressing.set(previous.pressing.get());
        self.pressed_at.set(previous.pressed_at.get());
        self.released_at.set(previous.released_at.get());
        self.fading_until.set(previous.fading_until.get());
        self.seq.set(previous.seq.get());
    }

    fn clear(&self) {
        self.origin.set(None);
        self.pressing.set(false);
        self.pressed_at.set(None);
        self.released_at.set(None);
        self.fading_until.set(None);
    }
}

/// Shared handle bundle for one interactive widget's state layers.
///
/// Cloned into the widget's pointer/hover targets (and therefore into retained
/// subtrees), so input events occurring between structural rebuilds can apply
/// new animation targets directly without re-running `bind_widget_state`.
#[derive(Debug)]
pub struct InteractionLayerHandles {
    hover_alpha: AnimatedScalarHandle,
    /// Physical-press morph progress — tracked like the waves, so pointer
    /// events between rebuilds steer it without waiting for the next bind.
    press_progress: AnimatedScalarHandle,
    waves: [WaveLayer; MAX_PRESS_WAVES],
    /// Next press sequence number handed to a spawned wave.
    next_wave_seq: Cell<u64>,
    hovering: Cell<bool>,
    /// Widget chrome (not just the state layer) samples interaction state, so
    /// hover/press changes must re-render the widget instead of replaying.
    chrome_state_dependent: Cell<bool>,
    /// The widget's engine-realized chrome or toggle control
    /// (water-rs/waterui#1433, #1434): hover, press and focus changes steer
    /// its live operands directly, so they need no re-render and no repaint
    /// of the widget.
    live: RefCell<Option<Steered>>,
    motion: InteractionMotion,
}

/// What the interaction changes of one widget steer.
#[derive(Debug)]
enum Steered {
    /// A button-like control's chrome.
    Chrome(Rc<LiveChrome>),
    /// A toggle's control.
    #[cfg(any(feature = "toggle", feature = "picker", feature = "list"))]
    Toggle(Rc<LiveToggle>),
    /// One segment of a segmented picker, by its index.
    #[cfg(feature = "picker")]
    Segment(Rc<LiveSegmented>, usize),
    /// One item of a tab container, by its index.
    #[cfg(feature = "navigation")]
    Tab(Rc<LiveTabs>, usize),
}

impl Steered {
    fn set_flag(&self, flag: InteractionState, on: bool) {
        match self {
            Self::Chrome(chrome) => chrome.set_flag(flag, on),
            #[cfg(any(feature = "toggle", feature = "picker", feature = "list"))]
            Self::Toggle(toggle) => toggle.set_flag(flag, on),
            #[cfg(feature = "picker")]
            Self::Segment(picker, index) => picker.set_flag(*index, flag, on),
            #[cfg(feature = "navigation")]
            Self::Tab(tabs, index) => tabs.set_flag(*index, flag, on),
        }
    }

    fn begin_press(&self, index: usize, origin: Option<Point>, at: Instant) {
        match self {
            Self::Chrome(chrome) => {
                chrome.begin_wave(index, origin, at);
                chrome.set_flag(InteractionState::PRESSED, true);
            }
            #[cfg(any(feature = "toggle", feature = "picker", feature = "list"))]
            Self::Toggle(toggle) => {
                toggle.begin_wave(origin);
                toggle.set_flag(InteractionState::PRESSED, true);
            }
            #[cfg(feature = "picker")]
            Self::Segment(picker, segment) => picker.begin_press(*segment, index, origin, at),
            #[cfg(feature = "navigation")]
            Self::Tab(tabs, item) => tabs.begin_press(*item, index, origin, at),
        }
    }

    fn end_press(&self) {
        match self {
            Self::Chrome(chrome) => chrome.end_press(),
            #[cfg(any(feature = "toggle", feature = "picker", feature = "list"))]
            Self::Toggle(toggle) => toggle.set_flag(InteractionState::PRESSED, false),
            #[cfg(feature = "picker")]
            Self::Segment(picker, index) => {
                picker.set_flag(*index, InteractionState::PRESSED, false);
            }
            #[cfg(feature = "navigation")]
            Self::Tab(tabs, index) => tabs.set_flag(*index, InteractionState::PRESSED, false),
        }
    }

    fn end_drag(&self) {
        if let Self::Chrome(chrome) = self {
            chrome.set_flag(InteractionState::DRAGGED, false);
        }
    }

    fn move_press(&self, point: Point, at: Instant) {
        match self {
            Self::Chrome(chrome) => chrome.move_press(point, at),
            #[cfg(feature = "picker")]
            Self::Segment(picker, segment) => picker.move_press(*segment, point, at),
            #[cfg(feature = "navigation")]
            Self::Tab(tabs, item) => tabs.move_press(*item, point, at),
            // A toggle's parts follow the pressed flag and its drag.
            #[cfg(any(feature = "toggle", feature = "picker", feature = "list"))]
            Self::Toggle(_) => {}
        }
    }

    fn fade_wave(&self, index: usize) {
        match self {
            Self::Chrome(chrome) => chrome.fade_wave(index),
            #[cfg(feature = "picker")]
            Self::Segment(picker, segment) => picker.fade_wave(*segment, index),
            #[cfg(feature = "navigation")]
            Self::Tab(tabs, item) => tabs.fade_wave(*item, index),
            // A toggle's parts draw their own press feedback from the
            // pressed flag.
            #[cfg(any(feature = "toggle", feature = "picker", feature = "list"))]
            Self::Toggle(_) => {}
        }
    }

    fn clear_waves(&self) {
        match self {
            Self::Chrome(chrome) => chrome.clear_waves(),
            #[cfg(feature = "picker")]
            Self::Segment(picker, segment) => picker.clear_waves(*segment),
            #[cfg(feature = "navigation")]
            Self::Tab(tabs, item) => tabs.clear_waves(*item),
            #[cfg(any(feature = "toggle", feature = "picker", feature = "list"))]
            Self::Toggle(_) => {}
        }
    }
}

impl InteractionLayerHandles {
    pub(crate) const fn new(
        hover_alpha: AnimatedScalarHandle,
        press_progress: AnimatedScalarHandle,
        waves: [WaveLayer; MAX_PRESS_WAVES],
        motion: InteractionMotion,
    ) -> Self {
        Self {
            hover_alpha,
            press_progress,
            waves,
            next_wave_seq: Cell::new(1),
            hovering: Cell::new(false),
            chrome_state_dependent: Cell::new(false),
            live: RefCell::new(None),
            motion,
        }
    }

    pub(crate) const fn wave(&self, index: usize) -> &WaveLayer {
        &self.waves[index]
    }

    /// Marks this widget's chrome as sampling interaction state directly, so
    /// hover/press changes escalate to a re-render instead of a replay.
    pub(crate) fn mark_chrome_state_dependent(&self) {
        self.chrome_state_dependent.set(true);
    }

    /// Steers `chrome` from this widget's interaction changes.
    pub(crate) fn attach_live(&self, chrome: Rc<LiveChrome>) {
        *self.live.borrow_mut() = Some(Steered::Chrome(chrome));
    }

    /// Steers the toggle control `toggle` from this widget's interaction
    /// changes.
    #[cfg(any(feature = "toggle", feature = "picker", feature = "list"))]
    pub(crate) fn attach_live_toggle(&self, toggle: Rc<LiveToggle>) {
        *self.live.borrow_mut() = Some(Steered::Toggle(toggle));
    }

    /// Steers segment `index` of the segmented picker `picker` from this
    /// widget's interaction changes.
    #[cfg(feature = "picker")]
    pub(crate) fn attach_live_segment(&self, picker: Rc<LiveSegmented>, index: usize) {
        *self.live.borrow_mut() = Some(Steered::Segment(picker, index));
    }

    /// Steers item `index` of the tab container `tabs` from this widget's
    /// interaction changes.
    #[cfg(feature = "navigation")]
    pub(crate) fn attach_live_tab(&self, tabs: Rc<LiveTabs>, index: usize) {
        *self.live.borrow_mut() = Some(Steered::Tab(tabs, index));
    }

    /// What an interaction change of this widget marks its owner with:
    /// a re-render when its chrome samples interaction state, nothing when
    /// its chrome is engine-realized (the change moved live operands),
    /// otherwise a repaint.
    pub(crate) fn repaint(&self) -> Option<Dirty> {
        if self.chrome_state_dependent.get() {
            Some(Dirty::LAYOUT)
        } else if self.live.borrow().is_some() {
            None
        } else {
            Some(Dirty::PAINT)
        }
    }

    /// The attached live chrome, if any.
    #[cfg(test)]
    pub(crate) fn live_chrome(&self) -> Option<Rc<LiveChrome>> {
        match self.live.borrow().as_ref()? {
            Steered::Chrome(chrome) => Some(Rc::clone(chrome)),
            #[cfg(feature = "navigation")]
            Steered::Tab(..) => None,
            #[cfg(any(feature = "toggle", feature = "picker", feature = "list"))]
            Steered::Toggle(_) => None,
            #[cfg(feature = "picker")]
            Steered::Segment(..) => None,
        }
    }

    /// The attached live toggle control, if any.
    #[cfg(test)]
    #[cfg(any(feature = "toggle", feature = "picker", feature = "list"))]
    pub(crate) fn live_toggle(&self) -> Option<Rc<LiveToggle>> {
        match self.live.borrow().as_ref()? {
            Steered::Toggle(toggle) => Some(Rc::clone(toggle)),
            Steered::Chrome(_) => None,
            #[cfg(feature = "navigation")]
            Steered::Tab(..) => None,
            #[cfg(feature = "picker")]
            Steered::Segment(..) => None,
        }
    }

    /// The attached live segmented picker, if any.
    #[cfg(test)]
    #[cfg(feature = "picker")]
    pub(crate) fn live_segmented(&self) -> Option<Rc<LiveSegmented>> {
        match self.live.borrow().as_ref()? {
            Steered::Segment(picker, _) => Some(Rc::clone(picker)),
            Steered::Chrome(_) => None,
            #[cfg(feature = "navigation")]
            Steered::Tab(..) => None,
            #[cfg(any(feature = "toggle", feature = "picker", feature = "list"))]
            Steered::Toggle(_) => None,
        }
    }

    /// The attached live tab container, if any.
    #[cfg(test)]
    #[cfg(feature = "navigation")]
    pub(crate) fn live_tabs(&self) -> Option<Rc<LiveTabs>> {
        match self.live.borrow().as_ref()? {
            Steered::Tab(tabs, _) => Some(Rc::clone(tabs)),
            Steered::Chrome(_) => None,
            #[cfg(any(feature = "toggle", feature = "picker", feature = "list"))]
            Steered::Toggle(_) => None,
            #[cfg(feature = "picker")]
            Steered::Segment(..) => None,
        }
    }

    fn is_live(&self) -> bool {
        self.live.borrow().is_some()
    }

    /// The animation a renderer-local scalar follows `animation` with. An
    /// engine-realized chrome is animated by the engine, so its scalars only
    /// carry the state the bookkeeping reads and snap: an animating scalar
    /// would keep the frame pump refreshing the tree.
    fn scalar(&self, animation: &Animation) -> Option<Animation> {
        (!self.is_live()).then(|| animation.clone())
    }

    /// When the next deferred fade-out of an engine-realized chrome is due.
    /// Such a release waits on this deadline instead of animation frames.
    pub(crate) fn live_release_deadline(&self) -> Option<Instant> {
        if !self.is_live() {
            return None;
        }
        self.waves
            .iter()
            .filter_map(|wave| wave.release_due(self.motion.minimum_press_duration()))
            .min()
    }

    fn with_live(&self, steer: impl FnOnce(&Steered)) {
        if let Some(live) = self.live.borrow().as_ref() {
            steer(live);
        }
    }

    /// Shows or hides keyboard focus on the engine-realized chrome.
    pub(crate) fn set_focus_visible(&self, visible: bool) {
        self.with_live(|live| live.set_flag(InteractionState::FOCUSED, visible));
    }

    pub(crate) const fn hovering(&self) -> bool {
        self.hovering.get()
    }

    pub(crate) fn pressing(&self) -> bool {
        self.waves.iter().any(|wave| wave.pressing.get())
    }

    pub(crate) const fn touch_delay(&self) -> Duration {
        self.motion.touch_delay()
    }

    /// Whether any wave's press layer should currently read as pressed: an
    /// active press, or a released press still inside the Material minimum
    /// press duration. This gates the RIPPLE only — pressed chrome follows
    /// [`Self::pressing`], the physical pointer state.
    #[cfg(test)]
    pub(crate) fn visually_pressed(&self, now: Instant) -> bool {
        self.waves
            .iter()
            .any(|wave| wave.visually_pressed(self.motion.minimum_press_duration(), now))
    }

    /// Seeds the hover flag for a freshly created handle bundle.
    pub(crate) fn set_initial_hovering(&self, hovering: bool) {
        self.hovering.set(hovering);
    }

    /// Carries interaction state across a structural rebuild from the handle
    /// bundle the previous capture used for the same widget slot.
    pub(crate) fn copy_interaction_state_from(&self, previous: &Self) {
        for (wave, previous_wave) in self.waves.iter().zip(&previous.waves) {
            wave.copy_state_from(previous_wave);
        }
        self.next_wave_seq.set(previous.next_wave_seq.get());
        self.hovering.set(previous.hovering.get());
    }

    /// Drops every wave whose press origin does not satisfy `retain`: a press
    /// must not migrate to a different widget that inherits this slot across a
    /// rebuild.
    pub(crate) fn retain_waves_with_origin(&self, mut retain: impl FnMut(kurbo::Point) -> bool) {
        for wave in &self.waves {
            if !wave.origin.get().is_some_and(&mut retain) {
                wave.clear();
            }
        }
    }

    pub(crate) fn set_hovering(&self, hovering: bool, now: Instant) -> bool {
        if self.hovering.replace(hovering) == hovering {
            return false;
        }
        let (target, animation) = if hovering {
            (
                self.motion.hover_opacity(),
                self.motion.hover_enter().clone(),
            )
        } else {
            (0.0, self.motion.hover_exit().clone())
        };
        self.hover_alpha
            .apply_target(target, self.scalar(&animation), now);
        self.with_live(|live| live.set_flag(InteractionState::HOVERED, hovering));
        true
    }

    /// Starts a press at a window-space origin by spawning a fresh wave: it
    /// grows from the origin while its layer fades in. Waves still fading from
    /// earlier presses keep fading independently (Material semantics); when every
    /// slot is still visible the oldest wave is recycled. `local_origin` is
    /// the press point in the widget's own space — `None` for a keyboard or
    /// synthetic press, which an engine-realized ripple starts at its
    /// frame's centre.
    pub(crate) fn begin_press(
        &self,
        origin: kurbo::Point,
        local_origin: Option<kurbo::Point>,
        now: Instant,
    ) {
        let index = self.spawn_wave(now);
        let wave = &self.waves[index];
        let seq = self.next_wave_seq.get();
        self.next_wave_seq
            .set(seq.checked_add(1).expect("press wave sequence overflow"));
        wave.seq.set(seq);
        wave.origin.set(Some(origin));
        wave.pressing.set(true);
        wave.pressed_at.set(Some(now));
        wave.released_at.set(None);
        wave.fading_until.set(None);
        wave.progress
            .apply_target(0.0, Some(Animation::linear(Duration::ZERO)), now);
        wave.progress
            .apply_target(1.0, self.scalar(self.motion.press_grow()), now);
        wave.alpha.apply_target(
            self.motion.pressed_opacity(),
            self.scalar(self.motion.press_fade_in()),
            now,
        );
        // The shape morph tracks the physical press directly — unlike the
        // ripple's fade it is not gated by the minimum press duration.
        self.press_progress
            .apply_target(1.0, self.scalar(self.motion.press_shape()), now);
        self.with_live(|live| live.begin_press(index, local_origin, now));
    }

    /// Moves the press point of the active press to `local`, in the widget's
    /// own space, so the look's values that read it follow the pointer.
    pub(crate) fn move_press(&self, local: Point, at: Instant) {
        self.with_live(|live| live.move_press(local, at));
    }

    /// The slot a new press claims: the first invisible wave, or the oldest
    /// visible one when every slot is still fading.
    fn spawn_wave(&self, now: Instant) -> usize {
        self.waves
            .iter()
            .position(|wave| !wave.visible(now))
            .unwrap_or_else(|| {
                (0..MAX_PRESS_WAVES)
                    .min_by_key(|index| self.waves[*index].seq.get())
                    .expect("interaction handles hold at least one wave slot")
            })
    }

    /// Ends the active press. Each wave's fade-out is deferred until its
    /// Material minimum press duration has elapsed; [`Self::flush_release`]
    /// applies it from the animation tick.
    pub(crate) fn release(&self, now: Instant) -> bool {
        let mut changed = false;
        for wave in &self.waves {
            if wave.pressing.replace(false) {
                wave.released_at.set(Some(now));
                changed = true;
            }
        }
        if changed {
            // The morph plays `press_shape` backwards from the release
            // instant, not from the next bind.
            self.press_progress
                .apply_target(0.0, self.scalar(self.motion.press_shape()), now);
            self.with_live(Steered::end_press);
            self.flush_release(now);
        }
        changed
    }

    /// Clears a lingering drag flag on an engine-realized chrome whose
    /// pointer drag ended without an active press wave.
    pub(crate) fn end_drag(&self) {
        self.with_live(Steered::end_drag);
    }

    /// Applies deferred press fade-outs once each wave's minimum press
    /// duration has elapsed. Returns `true` while a release is still pending
    /// on animation frames, so the frame pump keeps scheduling them until
    /// every fade-out has started. An engine-realized chrome never pends on
    /// frames: its release is due at [`Self::live_release_deadline`].
    pub(crate) fn flush_release(&self, now: Instant) -> bool {
        let mut pending = false;
        for (index, wave) in self.waves.iter().enumerate() {
            if wave.pressing.get() || wave.released_at.get().is_none() {
                continue;
            }
            let minimum_elapsed = wave.pressed_at.get().is_none_or(|pressed_at| {
                now.duration_since(pressed_at) >= self.motion.minimum_press_duration()
            });
            if !minimum_elapsed {
                pending |= !self.is_live();
                continue;
            }
            wave.released_at.set(None);
            wave.pressed_at.set(None);
            wave.alpha
                .apply_target(0.0, self.scalar(self.motion.press_fade_out()), now);
            if self.is_live() {
                wave.fading_until
                    .set(Some(now + self.motion.press_fade_out().duration()));
            }
            self.with_live(|live| live.fade_wave(index));
        }
        pending
    }

    /// Drops all press state without animating (slot reuse by an unrelated
    /// widget across a rebuild).
    pub(crate) fn clear_press_state(&self) {
        for wave in &self.waves {
            wave.clear();
        }
        self.with_live(Steered::clear_waves);
    }

    /// Whether a released press is still waiting for its deferred fade-out
    /// (without applying it).
    pub(crate) fn has_pending_release(&self, now: Instant) -> bool {
        !self.is_live()
            && self.waves.iter().any(|wave| {
                !wave.pressing.get()
                    && wave.released_at.get().is_some()
                    && wave.pressed_at.get().is_some_and(|pressed_at| {
                        now.duration_since(pressed_at) < self.motion.minimum_press_duration()
                    })
            })
    }

    /// Samples the currently visible waves, ordered oldest to newest, with
    /// origins in window coordinates.
    #[cfg(test)]
    pub(crate) fn sample_waves(&self, now: Instant) -> Vec<SampledWave> {
        let mut order: [usize; MAX_PRESS_WAVES] = core::array::from_fn(|index| index);
        order.sort_unstable_by_key(|index| self.waves[*index].seq.get());
        let mut sampled = Vec::new();
        for index in order {
            let wave = &self.waves[index];
            if !wave.visible(now) {
                continue;
            }
            sampled.push(SampledWave {
                origin: wave.origin.get(),
                progress: wave.progress.sample(now),
                opacity: wave.alpha.sample(now),
            });
        }
        sampled
    }

    #[cfg(test)]
    pub(crate) fn press_progress_at(&self, now: Instant) -> f32 {
        self.press_progress.sample(now)
    }
}

impl<E: crate::text::TextEngine> SemanticCore<E> {
    /// Applies any deferred press fade-outs and reports whether more
    /// animation frames are needed for pending releases.
    pub(crate) fn flush_interaction_releases(&mut self, now: Instant) -> bool {
        let pending_press_ready = self
            .hit_test
            .pending_pointer_press
            .as_ref()
            .is_some_and(|press| now >= press.starts_at);
        if pending_press_ready {
            let press = self
                .hit_test
                .pending_pointer_press
                .take()
                .expect("pending pointer press was checked above");
            self.hit_test.interaction.begin_press(
                &press.slot,
                press.origin,
                Some(press.local_origin),
                now,
            );
            if let Some(bits) = press.repaint {
                if bits == Dirty::LAYOUT {
                    self.context_mark_layout();
                } else {
                    self.context_mark_paint();
                }
            }
        }
        let mut pending = self.hit_test.pending_pointer_press.is_some();
        for target in &self.hit_test.pointer_targets {
            if let Some(handles) = &target.interaction {
                pending |= handles.flush_release(now);
            }
        }
        pending
    }

    /// The earliest instant a deferred fade-out of an engine-realized chrome
    /// is due; it rides the engine deadline channel.
    pub(crate) fn next_live_release_deadline(&self) -> Option<Instant> {
        self.hit_test
            .pointer_targets
            .iter()
            .filter_map(|target| target.interaction.as_ref()?.live_release_deadline())
            .min()
    }

    /// Whether any released press is still waiting for its deferred fade-out.
    pub(crate) fn has_pending_interaction_releases(&self, now: Instant) -> bool {
        self.hit_test.pending_pointer_press.is_some()
            || self.hit_test.pointer_targets.iter().any(|target| {
                target
                    .interaction
                    .as_ref()
                    .is_some_and(|handles| handles.has_pending_release(now))
            })
    }
}
