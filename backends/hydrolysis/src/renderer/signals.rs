//! Reactive inputs: signal watching and animated-value sampling that bind
//! `WaterUI` signals to frame triggers and the animation controller.

// glob import of the module vocabulary — the renderer internals are designed to be used wholesale
#[allow(clippy::wildcard_imports)]
use super::*;
use crate::renderer::input::TouchScrollGesture;
#[cfg(hydrolysis_cherenkov)]
use cherenkov::FrameTime;
use rustc_hash::FxHashMap;
use waterui_frame_rate::{FrameRate, combine, combine_all};

type SignalUpdateHandler<T> = Rc<dyn Fn(nami::watcher::Context<T>)>;

/// Subscribes `callback` to `signal`, returning the [`Retain`] that keeps the
/// subscription alive.
///
/// Some signals emit synchronously while `watch` registers — a collection's
/// populated emission reports the current contents as an insertion. That
/// registration-time emission echoes the value a `snapshot()` beside the call
/// reads, so it must not count as an update: the callback arms only after
/// `watch` returns.
fn subscribe_signal<S>(
    signal: &S,
    callback: impl Fn(nami::watcher::Context<S::Output>) + 'static,
) -> Retain
where
    S: Signal + Clone + 'static,
{
    let armed = Rc::new(Cell::new(false));
    let armed_for_watch = Rc::clone(&armed);
    let guard = signal.watch(move |update| {
        if armed_for_watch.get() {
            callback(update);
        }
    });
    armed.set(true);
    Retain::new(guard)
}

/// The dedup-and-sweep signal subscription store a [`LayoutDependencies`]
/// identity set is built on. A signal with a stable `SignalIdentity`
/// subscribes once on first sight and the subscription is reused as long as
/// every pass keeps reading it; an entry a whole sweep window leaves unread
/// is pruned at `finish_frame`.
///
/// A root signal's `SignalIdentity` derives from its shared allocation
/// address, so the entry holds a clone of the signal itself: that pins the
/// allocation, making address-reuse ABA (a pruned signal's address
/// resurfacing as a different live signal under the same key) impossible
/// while the entry exists. Derived signals (`map`/`zip`/`WithMetadata`) mix
/// a call-site discriminator into the address, so their keys are hashes
/// rather than pinned addresses; a cross-type collision would silently drop
/// a subscription, so `mark_seen` fast-fails when the key's recorded signal
/// type does not match.
#[derive(Default)]
pub(super) struct SignalWatchRegistry {
    entries: FxHashMap<usize, SignalWatchEntry>,
    generation: u64,
}

struct SignalWatchEntry {
    /// Clone of the watched signal; pins the identity allocation (see type docs).
    _signal: Box<dyn Any>,
    /// Concrete type of the subscribed signal, used to detect identity-key
    /// collisions between different signal types.
    signal_type: core::any::TypeId,
    /// The watcher subscription, cancelled on drop.
    _guard: Retain,
    last_seen: u64,
}

impl SignalWatchRegistry {
    /// Opens a sweep window: entries marked seen in it survive the matching
    /// [`Self::finish_frame`].
    const fn begin_frame(&mut self) {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("hydrolysis renderer: signal watch generation overflow");
    }

    /// Closes the sweep window, pruning every entry no `mark_seen` reached
    /// since [`Self::begin_frame`].
    fn finish_frame(&mut self) {
        let generation = self.generation;
        self.entries
            .retain(|_, entry| entry.last_seen == generation);
    }

    /// Marks an existing subscription for `identity` as read this frame.
    /// Returns `false` when no subscription exists yet.
    ///
    /// # Panics
    ///
    /// Panics when the identity key is already held by a *different* signal
    /// type — a derived-identity hash collision that would otherwise silently
    /// swallow the second signal's updates.
    fn mark_seen(&mut self, identity: usize, signal_type: core::any::TypeId) -> bool {
        self.entries.get_mut(&identity).is_some_and(|entry| {
            assert!(
                entry.signal_type == signal_type,
                "hydrolysis renderer: signal identity {identity:#x} is shared by two different signal types (derived-identity hash collision)"
            );
            entry.last_seen = self.generation;
            true
        })
    }

    /// Records a fresh subscription for `identity`, alive until it goes a
    /// whole sweep window — a `BuiltSubview`'s layout pass — without being
    /// read.
    fn insert(
        &mut self,
        identity: usize,
        signal_type: core::any::TypeId,
        signal: Box<dyn Any>,
        guard: Retain,
    ) {
        self.entries.insert(
            identity,
            SignalWatchEntry {
                _signal: signal,
                signal_type,
                _guard: guard,
                last_seen: self.generation,
            },
        );
    }
}

/// The signal dependencies of one `BuiltSubview`'s cached layout.
///
/// `BuiltSubview::layout_if_needed` runs `RenderNode::layout` only when the
/// inputs it caches against changed; once a pass is skipped, the frame watch
/// registry drops the pass's subscriptions after one unread frame, so a write
/// to a signal only that pass read never reaches the sub-view again — the
/// cached layout stays stale. The dependency set lives beside the layout it
/// describes: while a pass runs it is installed in
/// [`HydroState::layout_dependencies`], where [`SemanticCore::watch_signal`]
/// and [`HydroState::measure_signal`] record every read, and it keeps each
/// signal subscribed for as long as the cached layout lives. An update marks
/// `dirty` and requests one refresh, which the owning `BuiltSubview` folds
/// into `needs_layout` — the next flush re-runs exactly that sub-view's
/// layout.
///
/// `identities` is the same [`SignalWatchRegistry`] the frame pump uses: a
/// signal with a stable identity subscribes once and the subscription is
/// reused while every pass keeps reading it, so a steady-state pass allocates
/// and subscribes nothing. Identity-less signals have no key to reuse under —
/// each pass drops their previous subscriptions and re-subscribes.
pub(super) struct LayoutDependencies<E: crate::text::TextEngine> {
    /// Identity-stable dependencies: subscribed on first read and kept —
    /// pruned back to what the latest pass read by `finish_pass`.
    identities: SignalWatchRegistry,
    /// The identity-less dependencies of the latest pass: subscribed fresh
    /// every pass, so subscriptions are replaced wholesale rather than
    /// reused.
    anonymous: Vec<Retain>,
    /// Set by a dependency's subscription when the signal updates. The owning
    /// `BuiltSubview` reads it once per flush: `true` forces its layout pass
    /// to re-run, so the next flush's `begin_pass` clears it.
    dirty: Rc<Cell<bool>>,
    /// The sub-view's own cell — the node a dependency's update marks for
    /// re-layout (the `Layout::watch_invalidation` row of §B.1).
    cell: Weak<NodeCell<E>>,
}

impl<E: crate::text::TextEngine> LayoutDependencies<E> {
    /// An empty set for a sub-view whose layout has not run yet.
    pub(super) fn new(cell: Weak<NodeCell<E>>) -> Self {
        Self {
            identities: SignalWatchRegistry::default(),
            anonymous: Vec::new(),
            dirty: Rc::new(Cell::new(false)),
            cell,
        }
    }

    /// Whether a dependency delivered an update since the last pass — the
    /// invalidation mark `layout_if_needed` folds into `needs_layout`.
    pub(super) fn is_dirty(&self) -> bool {
        self.dirty.get()
    }

    /// Opens a collection pass: a clean dirty flag, a fresh sweep window for
    /// the identity set, and the previous pass's identity-less subscriptions
    /// dropped (the pass re-subscribes each one it still reads).
    pub(super) fn begin_pass(&mut self) {
        self.dirty.set(false);
        self.identities.begin_frame();
        self.anonymous.clear();
    }

    /// Closes the pass: identity subscriptions this pass did not read are
    /// swept — the layout they fed is gone.
    pub(super) fn finish_pass(&mut self) {
        self.identities.finish_frame();
    }

    /// Records one signal read as a dependency of the cached layout this set
    /// describes.
    fn watch<S>(&mut self, signal: &S)
    where
        S: Signal + Clone + 'static,
    {
        if let Some(identity) = signal.identity() {
            let key = identity.raw();
            let signal_type = core::any::TypeId::of::<S>();
            if self.identities.mark_seen(key, signal_type) {
                return;
            }
            let guard = self.subscribe(signal);
            self.identities
                .insert(key, signal_type, Box::new(signal.clone()), guard);
        } else {
            self.anonymous.push(self.subscribe(signal));
        }
    }

    /// One subscription marking the set dirty on an update. The owning cell
    /// is marked for re-layout only on the dirty edge — the owning
    /// `BuiltSubview` folds the flag into `needs_layout` on that frame, so a
    /// busy signal read by a sub-view whose layout stays cached (hidden
    /// off-screen, or yet to settle) requests one frame, not one per write.
    fn subscribe<S>(&self, signal: &S) -> Retain
    where
        S: Signal + Clone + 'static,
    {
        let dirty = Rc::clone(&self.dirty);
        let cell = self.cell.clone();
        subscribe_signal(signal, move |_| {
            if !dirty.replace(true)
                && let Some(cell) = cell.upgrade()
            {
                cell.mark_layout();
            }
        })
    }
}

impl<E: crate::text::TextEngine> HydroState<E> {
    /// Reads `signal` at measure time: a plain `snapshot()`, plus — while a
    /// `BuiltSubview` layout pass is collecting — a record in the pass's
    /// dependency set so an update invalidates the cached layout that read
    /// it. Measure paths hold `&mut HydroState`, not the renderer, so layout
    /// reads through `snapshot()` here would otherwise leave no watch
    /// anywhere once the layout result is cached.
    pub(crate) fn measure_signal<S>(&mut self, signal: &S) -> S::Output
    where
        S: Signal + Clone + 'static,
    {
        if let Some(dependencies) = &mut self.layout_dependencies {
            dependencies.watch(signal);
        }
        signal.snapshot()
    }
}

impl<E: crate::text::TextEngine> crate::text::TextSignalReader for HydroState<E> {
    fn read_layout<S>(&mut self, signal: &S) -> S::Output
    where
        S: Signal + Clone + 'static,
    {
        self.measure_signal(signal)
    }

    fn read_paint<S>(&mut self, signal: &S) -> S::Output
    where
        S: Signal + Clone + 'static,
    {
        signal.snapshot()
    }
}

impl<E: crate::text::TextEngine> crate::text::TextSignalReader for SemanticCore<E> {
    fn read_layout<S>(&mut self, signal: &S) -> S::Output
    where
        S: Signal + Clone + 'static,
    {
        self.read_signal(signal)
    }

    fn read_paint<S>(&mut self, signal: &S) -> S::Output
    where
        S: Signal + Clone + 'static,
    {
        self.read_signal(signal)
    }
}

impl<E: crate::text::TextEngine> crate::text::TextSignalReader for HydrolysisRenderer<E> {
    fn read_layout<S>(&mut self, signal: &S) -> S::Output
    where
        S: Signal + Clone + 'static,
    {
        self.core.read_signal(signal)
    }

    fn read_paint<S>(&mut self, signal: &S) -> S::Output
    where
        S: Signal + Clone + 'static,
    {
        self.core.read_signal(signal)
    }
}

struct SubscribedSnapshotState<T> {
    pending: Vec<nami::watcher::Context<T>>,
    handler: Option<SignalUpdateHandler<T>>,
}

pub(super) struct SubscribedSnapshot<T, G> {
    guard: G,
    state: Rc<RefCell<SubscribedSnapshotState<T>>>,
}

impl<T: 'static, G> SubscribedSnapshot<T, G> {
    pub(super) fn new<S>(signal: &S) -> (Self, T)
    where
        S: Signal<Output = T, Guard = G>,
    {
        let state = Rc::new(RefCell::new(SubscribedSnapshotState {
            pending: Vec::new(),
            handler: None,
        }));
        let guard = signal.watch({
            let state = Rc::clone(&state);
            move |update| {
                let handler = state.borrow().handler.clone();
                if let Some(handler) = handler {
                    handler(update);
                } else {
                    state.borrow_mut().pending.push(update);
                }
            }
        });
        let snapshot = signal.snapshot();
        (Self { guard, state }, snapshot)
    }

    pub(super) fn activate(self, handler: impl Fn(nami::watcher::Context<T>) + 'static) -> G {
        let handler: SignalUpdateHandler<T> = Rc::new(handler);
        let pending = {
            let mut state = self.state.borrow_mut();
            state.handler = Some(Rc::clone(&handler));
            core::mem::take(&mut state.pending)
        };
        for update in pending {
            handler(update);
        }
        self.guard
    }
}

impl<E: crate::text::TextEngine> SemanticCore<E> {
    /// The frame triggers, for a watcher that outlives the read and only
    /// needs to wake the pump without re-encoding the tree.
    #[cfg(any(feature = "picker", feature = "slider"))]
    pub(crate) fn frame_signals(&self) -> FrameSignals {
        self.signals.clone()
    }

    /// The cell an outside-reader watch marks, shared by the identity-less
    /// and identity-keyed paths below.
    fn root_weak(&self) -> Weak<NodeCell<E>> {
        Rc::downgrade(&self.root)
    }

    pub(super) fn watch_signal<S>(&mut self, signal: &S)
    where
        S: Signal + Clone + 'static,
    {
        // Inside a `BuiltSubview` layout pass the read is also a dependency of
        // the cached layout it produces: the dependency set keeps the signal
        // watched — and the sub-view's layout invalidated — for as long as
        // that layout stays cached.
        if let Some(dependencies) = &mut self.state.layout_dependencies {
            dependencies.watch(signal);
        }
        // A reactive *value* change marks the node that read it — `PAINT`
        // while it records, `mark_layout()` while it measures or lays out —
        // and the mark wakes the pump (the spec's commit-1 bridge: any mark
        // still runs the full flush). Reads made with no node reading mark
        // the root cell.
        // Some signals emit synchronously while `watch` registers — a
        // collection's populated emission reports the current contents as an
        // insertion. That registration-time emission echoes the value the
        // caller's `snapshot()` reads this frame, so it must not count as a new
        // update; only a callback invoked after `watch` returns may mark.
        let armed = Rc::new(Cell::new(false));
        let armed_for_watch = Rc::clone(&armed);
        if let Some(reader) = &self.reader {
            // Owner-attributed subscription: the guard lands in the store the
            // current phase selected (`subscriptions` while recording,
            // `layout_subscriptions` while measuring) and is replaced with it.
            let cell = Rc::downgrade(&reader.cell);
            let mark_layout = reader.phase == ReaderPhase::Layout;
            let guard = signal.watch(move |_| {
                if !armed_for_watch.get() {
                    return;
                }
                let Some(cell) = cell.upgrade() else {
                    return;
                };
                if mark_layout {
                    cell.mark_layout();
                } else {
                    cell.mark(Dirty::PAINT);
                }
            });
            armed.set(true);
            reader.store.borrow_mut().push(Retain::new(guard));
            return;
        }
        let Some(identity) = signal.identity() else {
            // Identity-less signal read with no owner: subscribe fresh each
            // flush, retained until the next one.
            let root = self.root_weak();
            let guard = signal.watch(move |_| {
                if armed_for_watch.get()
                    && let Some(root) = root.upgrade()
                {
                    root.mark_layout();
                }
            });
            armed.set(true);
            self.outside_frame_retains.push(Retain::new(guard));
            return;
        };
        // Outside-reader read of an identity-stable signal: one subscription
        // per signal for the renderer's lifetime, reused across flushes. The
        // clone pins the identity allocation, so its address cannot resurface
        // as a different signal under the same key.
        let key = identity.raw();
        let signal_type = core::any::TypeId::of::<S>();
        if let Some(existing) = self.outside_watches.get_mut(&key) {
            assert!(
                existing.signal_type == signal_type,
                "hydrolysis renderer: signal identity {key:#x} is shared by two different signal types (derived-identity hash collision)"
            );
            existing.last_seen = self.outside_watch_generation;
            return;
        }
        let root = self.root_weak();
        let guard = signal.watch(move |_| {
            if armed_for_watch.get()
                && let Some(root) = root.upgrade()
            {
                root.mark_layout();
            }
        });
        armed.set(true);
        self.outside_watches.insert(
            key,
            OutsideWatch {
                _signal: Box::new(signal.clone()),
                signal_type,
                _guard: Retain::new(guard),
                last_seen: self.outside_watch_generation,
            },
        );
    }

    /// Opens a flush for the outside-reader stores: the per-frame guards
    /// from the last flush are consumed, and the watch generation advances
    /// so entries the coming flush does not re-read go stale.
    pub(crate) fn begin_outside_read_frame(&mut self) {
        self.outside_frame_retains.clear();
        self.outside_watch_generation = self
            .outside_watch_generation
            .checked_add(1)
            .expect("hydrolysis renderer: outside watch generation overflow");
    }

    /// Closes a flush for the outside-reader watches: an entry the flush
    /// did not re-read is dropped, along with its signal clone.
    pub(crate) fn finish_outside_read_frame(&mut self) {
        let generation = self.outside_watch_generation;
        self.outside_watches
            .retain(|_, entry| entry.last_seen == generation);
    }

    /// Subscribes `signal` so every update marks the root cell for a
    /// re-layout — the same mark `watch_signal` puts on a signal read
    /// outside any node — and answers the [`Retain`] the caller keeps for
    /// as long as the signal must be observed.
    ///
    /// `watch_signal` ties each subscription to the store the read
    /// attributed it to — the reading node's guard slots, or the
    /// outside-read sweep — so a binding that must stay subscribed for as
    /// long as its watcher lives — the window declaration's own signals,
    /// which the runner observes for the window's whole lifetime — takes
    /// this path and holds the guard itself.
    pub(crate) fn refresh_watch<S>(&self, signal: &S) -> Retain
    where
        S: Signal + Clone + 'static,
    {
        // A signal read outside any node marks `mark_layout()` on the root
        // cell (§B.1): the mark is what `is_settled` and the pump poll for
        // pending work — `mark_layout` carries the `request_refresh` wake.
        let root = self.root_weak();
        subscribe_signal(signal, move |_| {
            if let Some(root) = root.upgrade() {
                root.mark_layout();
            }
        })
    }

    pub(crate) fn read_signal<S>(&mut self, signal: &S) -> S::Output
    where
        S: Signal + Clone + 'static,
    {
        self.watch_signal(signal);
        signal.snapshot()
    }

    #[cfg(any(feature = "picker", all(feature = "list", feature = "accessibility")))]
    pub(crate) fn read_resolved_text_styled(
        &mut self,
        text: &Text,
        env: &Environment,
    ) -> StyledStr {
        let resolved = text.resolve(env);
        self.read_signal(&resolved.content())
    }

    pub(super) fn mount_animation_observer(
        &mut self,
        hook: OnAnimationFrame,
    ) -> Rc<AnimationObserver> {
        let observer = Rc::new(AnimationObserver {
            hook,
            mounted: RefCell::new(None),
        });
        self.animation_observers.push(Rc::downgrade(&observer));
        observer
    }

    pub(super) fn update_animation_observer(
        &mut self,
        observer: &AnimationObserver,
        env: &Environment,
        geometry: Option<(Rc<Placement>, kurbo::Rect)>,
    ) {
        if self.is_frame_rate_vote_visible(env) && self.read_signal(observer.hook.active()) {
            observer.mounted.replace(Some(AnimationMount {
                env: env.clone(),
                geometry,
            }));
        } else {
            observer.mounted.take();
            observer.hook.suspend();
        }
    }

    pub(crate) fn wants_animation_frame(&self) -> bool {
        self.animation_observers
            .iter()
            .filter_map(Weak::upgrade)
            .any(|observer| {
                observer
                    .mounted
                    .borrow()
                    .as_ref()
                    .is_some_and(|mount| mount.visible(self.hit_test.window_bounds))
                    && observer.hook.active().snapshot()
            })
    }

    pub(crate) fn suspend_animation_frames(&self) {
        for observer in self.animation_observers.iter().filter_map(Weak::upgrade) {
            observer.hook.suspend();
        }
    }

    pub(crate) fn tick_animation_frames(&mut self) {
        let at = self.frame_instant;
        #[cfg(all(target_os = "android", not(hydrolysis_hwui)))]
        let target = self.presentation_target;
        #[cfg(not(all(target_os = "android", not(hydrolysis_hwui))))]
        let target = None;
        self.animation_observers.retain(|weak| {
            let Some(observer) = weak.upgrade() else {
                return false;
            };
            if let Some(mount) = observer.mounted.borrow().as_ref()
                && mount.visible(self.hit_test.window_bounds)
            {
                observer.hook.tick(at, target, &mount.env);
            } else {
                observer.hook.suspend();
            }
            true
        });
    }

    pub(crate) fn set_frame_instant(&mut self, at: Instant) {
        self.frame_instant = at;
        self.signals.set_frame_clock(at);
    }

    /// Records when the frame about to render will be presented, as the
    /// platform reported it, or clears it for a platform that reports none.
    #[cfg(all(target_os = "android", not(hydrolysis_hwui)))]
    pub(crate) const fn set_presentation_target(&mut self, target: Option<Instant>) {
        self.presentation_target = target;
    }

    /// Records Choreographer's active frame timeline vsync ID for the current
    /// vsync frame, or clears it outside a vsync callback.
    #[cfg(all(target_os = "android", not(hydrolysis_hwui)))]
    pub(crate) const fn set_frame_timeline(&mut self, vsync_id: Option<i64>) {
        self.frame_timeline_vsync_id = vsync_id;
    }

    /// The time the engine renders the next frame against: the platform's
    /// reported presentation time, else the frame's own instant — the clock
    /// every animation Hydrolysis samples reads, so an operand animated
    /// inside the engine advances with the presented frames rather than
    /// with the wall clock.
    #[cfg(hydrolysis_cherenkov)]
    pub(crate) const fn frame_time(&self) -> FrameTime {
        #[cfg(all(target_os = "android", not(hydrolysis_hwui)))]
        if let Some(target) = self.presentation_target {
            let time = FrameTime::presented_at(target);
            return match self.frame_timeline_vsync_id {
                Some(vsync_id) => time.with_vsync_id(vsync_id),
                None => time,
            };
        }
        FrameTime::unpresented_at(self.frame_instant)
    }

    pub(crate) const fn frame_instant(&self) -> Instant {
        self.frame_instant
    }

    /// The renderer-local scalar key for slot `slot` of the view retained as
    /// `owner`.
    ///
    /// Every per-view slot is keyed on the view that draws it, never on the
    /// signal that drives it: nami derives a mapped signal's identity from its
    /// source and call site, so views whose signals come from one call site
    /// would share a signal-keyed slot (water-rs/waterui#2232,
    /// water-rs/waterui#2240). `owner` must be the view's retained state —
    /// one allocation per view for the view's lifetime — and the key pins
    /// that allocation until the slot retires (see [`AnimationOwnerPins`]).
    pub(crate) fn owned_scalar_key<T: 'static>(
        &mut self,
        owner: &Rc<T>,
        slot: usize,
    ) -> AnimationKey {
        AnimationKey::renderer_local_scalar_with_discriminator(
            self.animation_owner_pins.pin(owner),
            slot,
        )
    }

    #[cfg(feature = "navigation")]
    fn navigation_animating(&self) -> bool {
        let now = self.frame_instant;
        self.navigation.slots.values().any(|slot| {
            slot.transition
                .as_ref()
                .is_some_and(|state| state.is_active(now))
                || slot
                    .interactive_pop
                    .as_ref()
                    .is_some_and(NavigationInteractivePop::is_animating)
        })
    }

    /// Records a mounted, visible `.frame_rate(...)` vote for the current flush.
    pub(crate) const fn record_app_frame_rate_vote(&mut self, vote: FrameRate) {
        self.app_frame_rate_vote = combine(self.app_frame_rate_vote, Some(vote));
    }

    /// Whether a `.frame_rate(...)` modifier inside `env` is currently active
    /// (not hidden by zero opacity or accessibility suppression).
    #[cfg_attr(
        not(feature = "accessibility"),
        expect(
            clippy::missing_const_for_fn,
            clippy::needless_pass_by_ref_mut,
            reason = "with `accessibility` enabled this queries `Environment::get` and reads a signal through `&mut self`"
        )
    )]
    pub(crate) fn is_frame_rate_vote_visible(&mut self, env: &Environment) -> bool {
        if self.zero_opacity_depth > 0 {
            return false;
        }
        #[cfg(feature = "accessibility")]
        if self.accessibility.suppression_depth > 0 {
            return false;
        }
        #[cfg(feature = "accessibility")]
        if self.is_accessibility_hidden(env) {
            return false;
        }
        #[cfg(not(feature = "accessibility"))]
        let _ = env;
        true
    }

    /// Combined refresh-rate vote across mounted visible `.frame_rate(...)`
    /// modifiers, classified widget scalar slots, fast framework motions, active
    /// pointer/touch down state, and the engine surface's latest vote.
    #[must_use]
    pub fn frame_rate_vote(&self) -> Option<FrameRate> {
        let now = self.frame_instant;
        let nav_animating = {
            #[cfg(feature = "navigation")]
            {
                self.navigation_animating()
            }
            #[cfg(not(feature = "navigation"))]
            {
                false
            }
        };
        let pointer_or_touch_down = self.hit_test.active_pointer.is_some()
            || !matches!(self.hit_test.touch_scroll, TouchScrollGesture::Idle);
        let fast = (self.has_pending_interaction_releases(now)
            || nav_animating
            || self.has_gliding_smooth_scrolls()
            || self.has_active_touch_fling()
            || pointer_or_touch_down)
            .then_some(FrameRate::FAST);
        let engine = {
            #[cfg(hydrolysis_cherenkov)]
            {
                self.engine_rate_vote
            }
            #[cfg(not(hydrolysis_cherenkov))]
            {
                None
            }
        };
        combine_all([
            self.app_frame_rate_vote,
            self.animation_controller.frame_rate_vote(),
            fast,
            engine,
        ])
    }

    pub fn advance_animations(&mut self) -> bool {
        let now = self.frame_instant;
        // A wrapper motion whose track ended re-records its owner once, at
        // rest; the engine sampled every step before it.
        self.animation_controller.settle_motions(now);
        let pending_releases = self.flush_interaction_releases(now);
        let ticked = self.animation_controller.tick(now);
        // Scene content that asked for this frame — continuously or via a
        // deadline that has now matured — presents in it.
        let scenes = self.scene_frames.mark_owners() | self.scene_frames.mark_due_owners(now);
        ticked || pending_releases || scenes || {
            #[cfg(feature = "navigation")]
            {
                self.navigation_animating()
            }
            #[cfg(not(feature = "navigation"))]
            {
                false
            }
        }
    }

    /// Whether scene content asked for the next frame at the last commit,
    /// perpetual content counting only when `perpetual` says it does.
    ///
    /// Like the animation tick, the request schedules its frame as
    /// continuation work rather than an unapplied change.
    pub(crate) fn scene_frames_requested(&self, perpetual: PerpetualAnimation) -> bool {
        self.scene_frames.has_finite()
            || (perpetual == PerpetualAnimation::Counts && self.scene_frames.has_perpetual())
    }

    /// Whether any mounted scene leaf's deadline has already matured at the
    /// current frame instant.
    pub(crate) fn has_due_scene_frames(&self) -> bool {
        self.scene_frames.has_due(self.frame_instant)
    }

    /// Whether an animation the engine runs — a layer track or an operand of
    /// a recording — is still running as of the last presented frame.
    ///
    /// The engine samples these itself, so they are work for the settle
    /// queries only and never schedule a host frame. A build without the
    /// engine never fills them, so they stay at rest.
    pub(crate) const fn engine_tracks_active(&self, perpetual: PerpetualAnimation) -> bool {
        match perpetual {
            PerpetualAnimation::Counts => self.engine_tracks.finite || self.engine_tracks.perpetual,
            PerpetualAnimation::Ignored => self.engine_tracks.finite,
        }
    }

    /// Whether a host-side animation is still running: a controller slot, an
    /// interaction release or a navigation transition. All of them finish,
    /// so the answer does not depend on whether perpetual work counts.
    pub fn animations_active(&self) -> bool {
        let now = self.frame_instant;
        self.animation_controller.has_active() || self.has_pending_interaction_releases(now) || {
            #[cfg(feature = "navigation")]
            {
                self.navigation_animating()
            }
            #[cfg(not(feature = "navigation"))]
            {
                false
            }
        }
    }

    /// Whether a wrapper's engine-run motion still runs at the frame clock.
    ///
    /// The engine samples these and asks for their frames itself, so they
    /// never schedule a host animation frame — they are work for the settle
    /// queries only, known from each track's end without evaluating it.
    pub(crate) fn motions_active(&self, perpetual: PerpetualAnimation) -> bool {
        self.animation_controller
            .motions_active(perpetual, self.frame_instant)
    }
}
