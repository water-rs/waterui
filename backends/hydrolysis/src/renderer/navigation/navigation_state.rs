// glob import of the module vocabulary — the renderer internals are designed to be used wholesale
#[allow(clippy::wildcard_imports)]
use super::*;
use crate::renderer::tree::transition::TransitionRun;
use crate::text::TextEngine;
use crate::theme::{ModalInteraction, NavigationMotion};
use std::collections::BTreeSet;
use waterui_backend_core::navigation::{
    AnyNavigationTransition, NavigationDestinationState, NavigationTransactionId,
    NavigationTransitionDirection, NavigationTransitionPair, ResolvedNavigationView,
};
use waterui_core::contract_violation;
use waterui_core::id::Id;
use waterui_core::layout::{LayoutDirection, Size as LayoutSize};
use waterui_layout::layout_direction;
use waterui_structural_transition::ReduceMotion;

pub const ROOT_NAVIGATION_IDENTITY: u64 = 0;

/// A page a navigation transition presents: the entry the stack's
/// `("page", identity)` scope lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NavigationPage {
    pub(crate) identity: u64,
}

/// A matched-geometry element as its page recorded it this frame.
pub struct NavigationMatchedElement<E: crate::text::TextEngine> {
    /// The element's bounds in its page's space.
    pub(crate) bounds: kurbo::Rect,
    /// The element's record space into its page's space.
    pub(crate) to_page: kurbo::Affine,
    /// The element's own placement transform, which its frame keeps under
    /// a matched scope.
    pub(crate) frame: kurbo::Affine,
    pub(crate) cell: Rc<crate::renderer::mount::NodeCell<E>>,
}

/// The matched elements one page record declared.
pub struct NavigationRecordedPage<E: crate::text::TextEngine> {
    pub(crate) sources: BTreeMap<Id, NavigationMatchedElement<E>>,
    pub(crate) destinations: BTreeMap<Id, NavigationMatchedElement<E>>,
}

impl<E: crate::text::TextEngine> NavigationRecordedPage<E> {
    pub(crate) fn element(&self, source: bool, id: Id) -> Option<&NavigationMatchedElement<E>> {
        if source {
            self.sources.get(&id)
        } else {
            self.destinations.get(&id)
        }
    }
}

/// A page being recorded: its scope's placement and the elements a matched
/// transition lists outside it.
pub struct NavigationPageRecord<E: crate::text::TextEngine> {
    base: Rc<crate::renderer::mount::Placement>,
    matched: Vec<(bool, Id)>,
    page: NavigationRecordedPage<E>,
}

/// One page of a navigation stack: its retained content and the
/// transition its root declares. The stack owns its page roots
/// (layout-spec.md §4.5): the declaration is claimed when the page is first
/// built, before anything can walk it.
pub struct StackPage<E: crate::text::TextEngine> {
    content: RetainedSubview<E>,
    transition: Option<waterui_structural_transition::TransitionSpec>,
}

impl<E: crate::text::TextEngine> StackPage<E> {
    pub(crate) fn new(view: impl View) -> Self {
        Self {
            content: RetainedSubview::new(view),
            transition: None,
        }
    }

    /// Builds the page once, claiming its root declaration.
    pub(crate) fn ensure_built(&mut self, renderer: &mut SemanticCore<E>, env: &Environment) {
        if self.content.node().is_some() {
            return;
        }
        self.content.ensure_built(renderer, env);
        self.transition = crate::renderer::tree::transition::claim_page_transition(
            self.content
                .node()
                .expect("Hydrolysis navigation page was just built"),
        );
    }

    /// The transition the page's root declares — its insertion on a push and
    /// its removal on a pop. Read after [`Self::ensure_built`].
    pub(crate) const fn transition(
        &self,
    ) -> Option<&waterui_structural_transition::TransitionSpec> {
        self.transition.as_ref()
    }

    pub(crate) fn record_built_page(
        &mut self,
        renderer: &mut HydrolysisRenderer<E>,
        env: &Environment,
        size: waterui_core::layout::Size,
        safe_area: Option<crate::renderer::tree::safe_area::SafeAreaLayout>,
    ) {
        self.ensure_built(renderer, env);
        self.content
            .record_built_page(renderer, env, size, safe_area);
    }

    /// Consume the page content's layout-dirty marks for an enclosing
    /// retained sub-view's layout decision — an unbuilt page has none
    /// (water-rs/waterui#1957).
    pub(crate) fn take_layout_dirty_if_built(&mut self) -> bool {
        self.content.take_layout_dirty_if_built()
    }

    #[cfg(feature = "accessibility")]
    #[cfg(hydrolysis_cherenkov)]
    pub(crate) fn emit_accessibility(&mut self, renderer: &mut SemanticCore<E>, env: &Environment) {
        self.ensure_built(renderer, env);
        self.content.emit_accessibility(renderer, env);
    }
}

pub struct HydroNavigationEntry<E: crate::text::TextEngine> {
    pub(crate) identity: u64,
    pub(crate) content: StackPage<E>,
    pub(crate) state: NavigationDestinationState,
    /// What this destination asked to arrive with, if it asked for anything.
    ///
    /// A matched transition names a pair that differs per destination, so the
    /// stack cannot name it once for all of them; the entry carries what its
    /// own destination declared, and the stack's style is the fallback.
    pub(crate) transition: Option<AnyNavigationTransition>,
    /// Dismiss handle popping this pushed entry.
    pub(crate) dismiss: Option<waterui_interaction::Dismiss>,
    /// Cached `(base_env.identity(), reserve_bits, extended_env)` so per-frame
    /// page builds/records keep a stable environment identity.
    cached_env: Option<(usize, Option<u64>, Environment)>,
}

impl<E: crate::text::TextEngine> HydroNavigationEntry<E> {
    fn new(
        identity: u64,
        mut view: ResolvedNavigationView<HeldChild<E>>,
        dismiss: Option<waterui_interaction::Dismiss>,
    ) -> Self {
        let state = view.take_state();
        let transition = view.take_transition();
        Self {
            identity,
            content: StackPage::new(waterui_core::Native::new(view)),
            state,
            transition,
            dismiss,
            cached_env: None,
        }
    }

    pub(crate) fn page_env(&mut self, base: &Environment, reserve: Option<f64>) -> Environment {
        let base_id = base.identity();
        let reserve_bits = reserve.map(f64::to_bits);
        if let Some((cached_id, cached_reserve, cached_env)) = &self.cached_env
            && *cached_id == base_id
            && *cached_reserve == reserve_bits
        {
            return cached_env.clone();
        }
        let mut env = base.clone();
        if let Some(reserve) = reserve {
            env.insert(crate::widgets::nav::navigation::NavigationLeadingReserve(
                reserve,
            ));
        }
        if let Some(dismiss) = &self.dismiss {
            env = env.extending(waterui_core::extract::State(dismiss.clone()));
        }
        self.cached_env = Some((base_id, reserve_bits, env.clone()));
        env
    }
}

pub struct HydroNavigationEvent<E: crate::text::TextEngine> {
    pub(crate) transaction_id: NavigationTransactionId,
    pub(crate) previous_identity: u64,
    pub(crate) current_identity: u64,
    pub removed: Vec<HydroNavigationEntry<E>>,
}

pub type NavigationEntries<E> = Rc<RefCell<Vec<HydroNavigationEntry<E>>>>;
pub type NavigationEvents<E> = Rc<RefCell<Vec<HydroNavigationEvent<E>>>>;

pub struct NavigationState<E: crate::text::TextEngine> {
    pub slots: BTreeMap<NavigationKey, NavigationSlot<E>>,
    pub(crate) page_records: Vec<NavigationPageRecord<E>>,
    /// Addresses bound this frame. Held as plain addresses rather than keys so
    /// the slot map holds the only strong lease on each retained stack, which
    /// is what [`NavigationKey::is_retained_elsewhere`] measures.
    active: BTreeSet<usize>,
}

/// Stable identity of one retained navigation stack.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NavigationKey(RetainedIdentity);

impl NavigationKey {
    pub(crate) fn for_rc<T: 'static>(owner: &Rc<T>) -> Self {
        Self(RetainedIdentity::for_rc(owner))
    }

    pub(crate) const fn address(&self) -> usize {
        self.0.address()
    }

    /// Whether the retained stack behind this key is still held by the render
    /// tree.
    pub(crate) fn is_retained_elsewhere(&self) -> bool {
        self.0.is_retained_elsewhere()
    }
}

pub struct NavigationSlot<E: crate::text::TextEngine> {
    pub entries: NavigationEntries<E>,
    pub(crate) events: NavigationEvents<E>,
    pub(crate) controller: NavigationController,
    /// The cell controller-side mutations mark — the owning stack widget's
    /// cell, bound at each `bind_navigation_entries`; shared with the
    /// controller's `HydroNavigationController::target`.
    pub(crate) target: Rc<RefCell<Weak<NodeCell<E>>>>,
    pub(crate) last_depth: usize,
    pub(crate) active_identity: u64,
    pub(crate) root_state: Option<NavigationDestinationState>,
    pub(crate) root_is_active: bool,
    pub(crate) last_page: Option<NavigationPage>,
    pub(crate) transition: Option<NavigationTransitionState<E>>,
    /// Entries that left the stack this transaction. Held behind the same
    /// `Rc<RefCell>` lease as `entries` because a departing page stays
    /// renderable until its transition completes — a stale cached scene is
    /// re-recorded from it even though it is no longer in `entries`.
    pub(crate) pending_removed: NavigationEntries<E>,
    pub(crate) pending_appearance: bool,
    pub(crate) pending_transaction_id: Option<NavigationTransactionId>,
    pub(crate) skip_next_pop_transition: bool,
    pub(crate) interactive_pop: Option<NavigationInteractivePop<E>>,
}

pub struct NavigationTransitionState<E: crate::text::TextEngine> {
    pub style: AnyNavigationTransition,
    pub(crate) direction: NavigationTransitionDirection,
    pub(crate) from_page: NavigationPage,
    pub(crate) to_page: NavigationPage,
    pub(crate) started_at: Instant,
    pub(crate) duration: Duration,
    /// The moving page's own transition, when its root declares one: it
    /// replaces `style` for this push or pop, and the transaction lasts as
    /// long as its clock.
    pub(crate) page: Option<Rc<RefCell<PageTransition<E>>>>,
    /// Core `(outgoing, incoming)` transition pair running when `style` uses
    /// `RetainedNavigationTransition::Transitions`, so each side follows its
    /// own `TransitionSpec` animation timing.
    pub(crate) pair: Option<Rc<RefCell<PagePairTransition<E>>>>,
}

/// Core `(outgoing, incoming)` transition runs for one navigation push or pop.
pub struct PagePairTransition<E: TextEngine> {
    outgoing: TransitionRun<E>,
    incoming: TransitionRun<E>,
    running: bool,
    direction: LayoutDirection,
}

impl<E: TextEngine> PagePairTransition<E> {
    pub(crate) fn start(pair: &NavigationTransitionPair, env: &Environment, now: Instant) -> Self {
        let reduce_motion = ReduceMotion::is_reduced(env);
        let outgoing = TransitionRun::removal(&pair.outgoing, reduce_motion, now);
        let incoming = TransitionRun::insertion(&pair.incoming, reduce_motion, now);
        Self {
            outgoing,
            incoming,
            running: true,
            direction: layout_direction(env).snapshot(),
        }
    }

    pub(crate) fn advance(&mut self, now: Instant) {
        let out_running = self.outgoing.advance(now);
        let in_running = self.incoming.advance(now);
        self.running = out_running || in_running;
    }

    pub(crate) fn paint_outgoing<'a>(
        &'a self,
        size: LayoutSize,
        hit: bool,
        owner: &'a Rc<NodeCell<E>>,
    ) -> TransitionPaint<'a, E> {
        TransitionPaint::sample(
            &self.outgoing.state,
            size,
            self.direction,
            hit,
            &self.outgoing.runtime,
            owner,
        )
    }

    pub(crate) fn paint_incoming<'a>(
        &'a self,
        size: LayoutSize,
        hit: bool,
        owner: &'a Rc<NodeCell<E>>,
    ) -> TransitionPaint<'a, E> {
        TransitionPaint::sample(
            &self.incoming.state,
            size,
            self.direction,
            hit,
            &self.incoming.runtime,
            owner,
        )
    }
}

/// A page-root declaration running for one push (its insertion) or pop (its
/// removal): the moving page animates under it above the stationary page,
/// which stays put.
pub struct PageTransition<E: crate::text::TextEngine> {
    /// The page that moves — arriving on a push, leaving on a pop.
    pub(crate) identity: u64,
    pub(crate) run: crate::renderer::tree::transition::TransitionRun<E>,
    /// Whether the run still needs frames.
    running: bool,
    /// Logical-edge resolution for the sampled properties.
    pub(crate) direction: waterui_core::layout::LayoutDirection,
}

impl<E: crate::text::TextEngine> PageTransition<E> {
    pub(crate) fn start(
        identity: u64,
        spec: &waterui_structural_transition::TransitionSpec,
        navigation: NavigationTransitionDirection,
        env: &Environment,
        now: Instant,
    ) -> Self {
        let reduce_motion = ReduceMotion::is_reduced(env);
        let run = match navigation {
            NavigationTransitionDirection::Push => {
                crate::renderer::tree::transition::TransitionRun::insertion(
                    spec,
                    reduce_motion,
                    now,
                )
            }
            NavigationTransitionDirection::Pop => {
                crate::renderer::tree::transition::TransitionRun::removal(spec, reduce_motion, now)
            }
        };
        Self {
            identity,
            run,
            running: true,
            direction: waterui_layout::layout_direction(env).snapshot(),
        }
    }

    /// Advances the run's clock to `now`.
    pub(crate) fn advance(&mut self, now: Instant) {
        self.running = self.run.advance(now);
    }
}

/// The moving page of a navigation transition its root's declaration drives:
/// on its clock for a push or programmatic pop ([`PageTransition`]), or by
/// gesture progress for an interactive pop ([`InteractivePageTransition`]).
pub trait PageMotion<E: crate::text::TextEngine> {
    /// The page that moves.
    fn identity(&self) -> u64;

    /// Samples the moving page for a page of `size`.
    fn paint<'a>(
        &'a self,
        size: waterui_core::layout::Size,
        hit: bool,
        owner: &'a Rc<crate::renderer::mount::NodeCell<E>>,
    ) -> crate::renderer::TransitionPaint<'a, E>;
}

impl<E: crate::text::TextEngine> PageMotion<E> for PageTransition<E> {
    fn identity(&self) -> u64 {
        self.identity
    }

    fn paint<'a>(
        &'a self,
        size: waterui_core::layout::Size,
        hit: bool,
        owner: &'a Rc<crate::renderer::mount::NodeCell<E>>,
    ) -> crate::renderer::TransitionPaint<'a, E> {
        crate::renderer::TransitionPaint::sample(
            &self.run.state,
            size,
            self.direction,
            hit,
            &self.run.runtime,
            owner,
        )
    }
}

/// The departing page's root declaration under an interactive pop: its
/// removal, sampled at the pop's progress — forward while the gesture drags
/// or commits, back toward presence when it is cancelled.
pub struct InteractivePageTransition<E: crate::text::TextEngine> {
    identity: u64,
    removal: crate::renderer::tree::transition::ScrubbedRemoval<E>,
    /// The pop's progress as of its last sample: the removal's absence.
    progress: f32,
    /// Logical-edge resolution for the sampled properties.
    direction: waterui_core::layout::LayoutDirection,
}

impl<E: crate::text::TextEngine> PageMotion<E> for InteractivePageTransition<E> {
    fn identity(&self) -> u64 {
        self.identity
    }

    fn paint<'a>(
        &'a self,
        size: waterui_core::layout::Size,
        hit: bool,
        owner: &'a Rc<crate::renderer::mount::NodeCell<E>>,
    ) -> crate::renderer::TransitionPaint<'a, E> {
        self.removal.paint(
            self.progress,
            waterui_structural_transition::TransitionGeometry::new(size, self.direction),
            hit,
            owner,
        )
    }
}

pub struct HydroNavigationController<E: crate::text::TextEngine> {
    pub entries: NavigationEntries<E>,
    pub(crate) events: NavigationEvents<E>,
    pub(crate) next_entry_identity: u64,
    /// The cell a controller-side mutation marks — the owning stack widget's
    /// cell once the slot is bound (see `NavigationSlot::target`).
    pub(crate) target: Rc<RefCell<Weak<NodeCell<E>>>>,
}

impl<E: crate::text::TextEngine> HydroNavigationController<E> {
    /// An entries mutation is layout-affecting: mark the stack's cell.
    fn mark_layout(&self) {
        if let Some(cell) = self.target.borrow().upgrade() {
            cell.mark_layout();
        }
    }
}

#[derive(Clone, Copy)]
pub enum NavigationInteractivePopPhase {
    Dragging,
    Completing {
        started_at: Instant,
        initial_progress: f64,
    },
    Cancelling {
        started_at: Instant,
        initial_progress: f64,
    },
}

/// How an interactive pop leaves the dragging phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationInteractivePopOutcome {
    /// Commit when progress is at least one half; otherwise cancel.
    ByProgress,
    /// Commit whatever the current progress.
    Commit,
    /// Cancel whatever the current progress.
    Cancel,
}

/// One navigation stack that can receive system back for this frame.
///
/// Registered while the stack renders at depth greater than zero, in the
/// same place as the edge-drag target. The last registration of the frame is
/// the frontmost stack.
pub struct NavigationBackTarget<E: crate::text::TextEngine> {
    /// The node cell that registered the target.
    pub(crate) owner: std::rc::Weak<crate::renderer::NodeCell<E>>,
    pub(crate) slot_key: NavigationKey,
    pub(crate) width: f64,
    pub(crate) from_page: NavigationPage,
    pub(crate) to_page: NavigationPage,
    pub(crate) controller: NavigationController,
}

/// The system-back gesture currently in flight.
///
/// Kept across frames, like the active pointer drag: the per-frame back-target
/// list is rebuilt, but a gesture that started against the previous frame's
/// frontmost target continues until that gesture ends.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SystemBackGesture {
    /// No system-back gesture is in flight.
    #[default]
    Idle,
    /// The gesture's `Started` was refused. Later phases of this gesture do
    /// nothing until the next `Started`.
    Ignored,
    /// A predictive pop is in flight on this stack.
    Active(NavigationKey),
}

pub struct NavigationInteractivePop<E: crate::text::TextEngine> {
    pub(crate) start_x: f64,
    pub width: f64,
    direction: LayoutDirection,
    pub(crate) progress: f64,
    pub(crate) phase: NavigationInteractivePopPhase,
    pub(crate) from_page: NavigationPage,
    pub(crate) to_page: NavigationPage,
    /// The departing page's root declaration, started on the first frame
    /// that presents the pop.
    page: Option<Rc<RefCell<InteractivePageTransition<E>>>>,
}

impl<E: crate::text::TextEngine> NavigationState<E> {
    pub(crate) fn begin_rebuild_frame(&mut self) {
        self.active.clear();
    }

    /// Drops the slots whose retained stack the render tree no longer holds.
    ///
    /// A stack keeps its slot — its pushed path, destination lifecycle state,
    /// and cached scenes — while it exists but is not being drawn. Tabs render
    /// only the selected tab, so pruning by "bound this frame" instead would
    /// destroy every background tab's navigation state and leave the retained
    /// stack unable to reinstall its root on return.
    pub(crate) fn finish_rebuild_frame(&mut self) {
        self.slots
            .retain(|key, _| self.active.contains(&key.address()) || key.is_retained_elsewhere());
    }
}

impl<E: crate::text::TextEngine> NavigationSlot<E> {
    pub(crate) fn new() -> Self {
        let entries = Rc::new(RefCell::new(Vec::new()));
        let events = Rc::new(RefCell::new(Vec::new()));
        let target = Rc::new(RefCell::new(Weak::new()));
        let controller = NavigationController::new(HydroNavigationController {
            entries: Rc::clone(&entries),
            events: Rc::clone(&events),
            next_entry_identity: 1,
            target: Rc::clone(&target),
        });

        Self {
            entries,
            events,
            controller,
            target,
            last_depth: 0,
            active_identity: ROOT_NAVIGATION_IDENTITY,
            root_state: None,
            root_is_active: false,
            last_page: None,
            transition: None,
            pending_removed: Rc::new(RefCell::new(Vec::new())),
            pending_appearance: false,
            pending_transaction_id: None,
            skip_next_pop_transition: false,
            interactive_pop: None,
        }
    }
}

impl<E: crate::text::TextEngine> NavigationInteractivePop<E> {
    pub(crate) fn new(
        start_x: f64,
        width: f64,
        direction: LayoutDirection,
        from_page: NavigationPage,
        to_page: NavigationPage,
    ) -> Self {
        assert!(width > 0.0, "interactive navigation width must be positive");
        Self {
            start_x,
            width,
            direction,
            progress: 0.0,
            phase: NavigationInteractivePopPhase::Dragging,
            from_page,
            to_page,
            page: None,
        }
    }

    /// The departing page's root declaration `spec` at the progress of the
    /// last [`Self::sample`]. The page owns the pop's motion in place of the
    /// stack style (layout-spec.md §4.5), as it does on a programmatic pop.
    pub(crate) fn page_motion(
        &mut self,
        spec: &waterui_structural_transition::TransitionSpec,
        env: &Environment,
        now: Instant,
    ) -> Rc<RefCell<InteractivePageTransition<E>>> {
        let identity = self.from_page.identity;
        let page = self.page.get_or_insert_with(|| {
            let reduce_motion = ReduceMotion::is_reduced(env);
            Rc::new(RefCell::new(InteractivePageTransition {
                identity,
                removal: crate::renderer::tree::transition::ScrubbedRemoval::new(
                    spec,
                    reduce_motion,
                    now,
                ),
                progress: 0.0,
                direction: waterui_layout::layout_direction(env).snapshot(),
            }))
        });
        page.borrow_mut().progress = crate::num_cast::f64_as_f32(self.progress);
        Rc::clone(page)
    }

    pub(crate) fn update(&mut self, x: f64) -> bool {
        if !matches!(self.phase, NavigationInteractivePopPhase::Dragging) {
            return false;
        }
        let delta = if self.direction.is_right_to_left() {
            self.start_x - x
        } else {
            x - self.start_x
        };
        let progress = (delta / self.width).clamp(0.0, 1.0);
        if (progress - self.progress).abs() <= f64::EPSILON {
            return false;
        }
        self.progress = progress;
        true
    }

    /// Sets the dragging progress directly, as a platform back gesture reports it.
    ///
    /// `progress` is clamped into `0..=1`. A non-finite value is a contract
    /// breach. Returns whether the stored progress changed. A pop that has
    /// already left the dragging phase ignores the report.
    pub(crate) fn set_progress(&mut self, progress: f64) -> bool {
        if !progress.is_finite() {
            contract_violation!(
                "interactive navigation progress must be finite; the report is ignored"
            );
            return false;
        }
        if !matches!(self.phase, NavigationInteractivePopPhase::Dragging) {
            return false;
        }
        let progress = progress.clamp(0.0, 1.0);
        if (progress - self.progress).abs() <= f64::EPSILON {
            return false;
        }
        self.progress = progress;
        true
    }

    pub(crate) fn finish(&mut self, now: Instant, outcome: NavigationInteractivePopOutcome) {
        let cancel = match outcome {
            NavigationInteractivePopOutcome::Cancel => true,
            NavigationInteractivePopOutcome::Commit => false,
            NavigationInteractivePopOutcome::ByProgress => self.progress < 0.5,
        };
        self.phase = if cancel {
            NavigationInteractivePopPhase::Cancelling {
                started_at: now,
                initial_progress: self.progress,
            }
        } else {
            NavigationInteractivePopPhase::Completing {
                started_at: now,
                initial_progress: self.progress,
            }
        };
    }

    pub(crate) fn sample(&mut self, now: Instant, motion: NavigationMotion) -> (f64, bool, bool) {
        match self.phase {
            NavigationInteractivePopPhase::Dragging => (self.progress, false, false),
            NavigationInteractivePopPhase::Completing {
                started_at,
                initial_progress,
            } => {
                let remaining = 1.0 - initial_progress;
                let elapsed = now.saturating_duration_since(started_at).as_secs_f64();
                let span = (motion.transition_duration.as_secs_f64() * remaining).max(f64::EPSILON);
                let cycle = (elapsed / span).clamp(0.0, 1.0);
                self.progress =
                    f64::mul_add(remaining, eased_progress(cycle, motion), initial_progress);
                (self.progress, self.progress >= 1.0, false)
            }
            NavigationInteractivePopPhase::Cancelling {
                started_at,
                initial_progress,
            } => {
                let elapsed = now.saturating_duration_since(started_at).as_secs_f64();
                let span =
                    (motion.transition_duration.as_secs_f64() * initial_progress).max(f64::EPSILON);
                let cycle = (elapsed / span).clamp(0.0, 1.0);
                self.progress = initial_progress * (1.0 - eased_progress(cycle, motion));
                (self.progress, false, self.progress <= 0.0)
            }
        }
    }

    pub(crate) const fn is_animating(&self) -> bool {
        !matches!(self.phase, NavigationInteractivePopPhase::Dragging)
    }
}

impl<E: crate::text::TextEngine> NavigationTransitionState<E> {
    pub(crate) const fn new(
        style: AnyNavigationTransition,
        direction: NavigationTransitionDirection,
        from_page: NavigationPage,
        to_page: NavigationPage,
        started_at: Instant,
        duration: Duration,
    ) -> Self {
        Self {
            style,
            direction,
            from_page,
            to_page,
            started_at,
            duration,
            page: None,
            pair: None,
        }
    }

    /// Runs the moving page's own declaration in place of the stack style.
    pub(crate) fn with_page(mut self, page: PageTransition<E>) -> Self {
        self.page = Some(Rc::new(RefCell::new(page)));
        self
    }

    /// Runs a core `(outgoing, incoming)` transition pair for `style`.
    pub(crate) fn with_pair(mut self, pair: PagePairTransition<E>) -> Self {
        self.pair = Some(Rc::new(RefCell::new(pair)));
        self
    }

    pub(crate) fn progress(&self, now: Instant) -> f64 {
        let elapsed = now.saturating_duration_since(self.started_at);
        (elapsed.as_secs_f64() / self.duration.as_secs_f64()).clamp(0.0, 1.0)
    }

    pub(crate) fn eased_progress(&self, now: Instant, motion: NavigationMotion) -> f64 {
        eased_progress(self.progress(now), motion)
    }

    pub(crate) fn is_active(&self, now: Instant) -> bool {
        if let Some(page) = &self.page {
            return page.borrow().running;
        }
        if let Some(pair) = &self.pair {
            return pair.borrow().running;
        }
        self.progress(now) < 1.0
    }
}

fn eased_progress(progress: f64, motion: NavigationMotion) -> f64 {
    motion.transition_easing.ease(progress).clamp(0.0, 1.0)
}

impl<E: crate::text::TextEngine> CustomNavigationController for HydroNavigationController<E> {
    type Slot = HeldChild<E>;

    fn apply(&mut self, transaction: NavigationTransaction<HeldChild<E>>) {
        let NavigationTransaction {
            id: transaction_id,
            retained_prefix,
            removed,
            inserted,
        } = transaction;
        let mut entries = self.entries.borrow_mut();
        assert_eq!(
            retained_prefix + removed,
            entries.len(),
            "Hydrolysis navigation transaction must replace the current suffix"
        );
        let previous_identity = entries
            .last()
            .map_or(ROOT_NAVIGATION_IDENTITY, |entry| entry.identity);
        let removed = entries.drain(retained_prefix..).collect();
        entries.extend(inserted.into_iter().map(|mut builder| {
            let identity = self.next_entry_identity;
            self.next_entry_identity = self
                .next_entry_identity
                .checked_add(1)
                .expect("Hydrolysis navigation entry identity overflowed");
            let dismiss = builder.take_dismiss();
            HydroNavigationEntry::new(identity, builder.build(), dismiss)
        }));
        let current_identity = entries
            .last()
            .map_or(ROOT_NAVIGATION_IDENTITY, |entry| entry.identity);
        drop(entries);
        self.events.borrow_mut().push(HydroNavigationEvent {
            transaction_id,
            previous_identity,
            current_identity,
            removed,
        });
        self.mark_layout();
    }
}

fn take_destination_state<E: crate::text::TextEngine>(
    slot: &mut NavigationSlot<E>,
    identity: u64,
) -> Option<NavigationDestinationState> {
    if identity == ROOT_NAVIGATION_IDENTITY {
        return slot.root_state.take();
    }
    if let Some(entry) = slot
        .entries
        .borrow_mut()
        .iter_mut()
        .find(|entry| entry.identity == identity)
    {
        return Some(core::mem::take(&mut entry.state));
    }
    if let Some(entry) = slot
        .pending_removed
        .borrow_mut()
        .iter_mut()
        .find(|entry| entry.identity == identity)
    {
        return Some(core::mem::take(&mut entry.state));
    }
    for event in slot.events.borrow_mut().iter_mut() {
        if let Some(entry) = event
            .removed
            .iter_mut()
            .find(|entry| entry.identity == identity)
        {
            return Some(core::mem::take(&mut entry.state));
        }
    }
    panic!("Hydrolysis navigation destination identity {identity} is not retained");
}

fn put_destination_state<E: crate::text::TextEngine>(
    slot: &mut NavigationSlot<E>,
    identity: u64,
    state: NavigationDestinationState,
) {
    if identity == ROOT_NAVIGATION_IDENTITY {
        assert!(
            slot.root_state.is_none(),
            "Hydrolysis navigation root state was returned twice"
        );
        slot.root_state = Some(state);
        return;
    }
    if let Some(entry) = slot
        .entries
        .borrow_mut()
        .iter_mut()
        .find(|entry| entry.identity == identity)
    {
        entry.state = state;
        return;
    }
    if let Some(entry) = slot
        .pending_removed
        .borrow_mut()
        .iter_mut()
        .find(|entry| entry.identity == identity)
    {
        entry.state = state;
        return;
    }
    for event in slot.events.borrow_mut().iter_mut() {
        if let Some(entry) = event
            .removed
            .iter_mut()
            .find(|entry| entry.identity == identity)
        {
            entry.state = state;
            return;
        }
    }
    panic!("Hydrolysis navigation destination identity {identity} was lost during its callback");
}

impl<E: crate::text::TextEngine> SemanticCore<E> {
    pub(crate) fn install_navigation_root_state(
        &mut self,
        slot_key: &NavigationKey,
        state: NavigationDestinationState,
    ) {
        let slot = self
            .navigation
            .slots
            .get_mut(slot_key)
            .expect("Hydrolysis navigation slot missing during root installation");
        assert!(
            slot.root_state.is_none(),
            "Hydrolysis navigation root state was installed more than once"
        );
        slot.root_state = Some(state);
    }

    pub(crate) fn activate_navigation_root_if_needed(
        &mut self,
        slot_key: &NavigationKey,
        env: &Environment,
    ) {
        let should_activate = {
            let slot = self
                .navigation
                .slots
                .get(slot_key)
                .expect("Hydrolysis navigation slot missing during root activation");
            slot.active_identity == ROOT_NAVIGATION_IDENTITY
                && slot.pending_transaction_id.is_none()
                && !slot.root_is_active
        };
        if !should_activate {
            return;
        }
        let slot = self
            .navigation
            .slots
            .get_mut(slot_key)
            .expect("Hydrolysis navigation slot missing during root activation");
        let mut state = slot
            .root_state
            .take()
            .expect("Hydrolysis navigation root state is not installed");
        state.appeared(env);
        slot.root_state = Some(state);
        slot.root_is_active = true;
    }

    pub(crate) fn bind_navigation_entries(&mut self, key: &NavigationKey) -> NavigationEntries<E> {
        self.navigation.active.insert(key.address());
        // A navigation controller marks the stack widget's cell (the spec's
        // 77-site mapping); the reading cell is it, or the root before a
        // reader exists.
        let cell = self.reader_cell().unwrap_or_else(|| Rc::clone(&self.root));
        let slot = self
            .navigation
            .slots
            .entry(key.clone())
            .or_insert_with(NavigationSlot::new);
        *slot.target.borrow_mut() = Rc::downgrade(&cell);
        Rc::clone(&slot.entries)
    }

    pub(crate) fn finish_interactive_navigation_pop(
        &mut self,
        outcome: NavigationInteractivePopOutcome,
    ) -> bool {
        let now = self.frame_instant();
        // A system-back gesture owns its stack's pop until the platform says
        // the gesture ended. A pointer release must not apply the drag
        // threshold to that pop.
        let system_back_slot = match &self.hit_test.system_back {
            SystemBackGesture::Active(key) => Some(key.clone()),
            SystemBackGesture::Idle | SystemBackGesture::Ignored => None,
        };
        let mut owners = Vec::new();
        for (key, slot) in &mut self.navigation.slots {
            if system_back_slot.as_ref() == Some(key) {
                continue;
            }
            if let Some(interactive) = slot.interactive_pop.as_mut()
                && matches!(interactive.phase, NavigationInteractivePopPhase::Dragging)
            {
                interactive.finish(now, outcome);
                owners.push(slot.target.borrow().clone());
            }
        }
        let changed = !owners.is_empty();
        for owner in owners {
            Self::mark_owner(&owner, crate::renderer::mount::Dirty::LAYOUT);
        }
        changed
    }

    /// Records one stack as a system-back target.
    ///
    /// The last materialized entry is the frontmost one — the retained list
    /// keeps paint order, the same sequence the per-frame pushes gave.
    pub(crate) fn register_back_target(&mut self, target: NavigationBackTarget<E>) {
        self.register_retained(target, kurbo::Rect::ZERO, |regs| &mut regs.back_targets);
    }

    /// Whether the frame that just rendered registered any system-back target.
    #[cfg_attr(
        not(any(target_os = "android", test)),
        expect(
            dead_code,
            reason = "the Android runner reports this after each frame, and the navigation-back tests read it"
        )
    )]
    #[must_use]
    pub(crate) fn has_back_navigation_target(&self) -> bool {
        !self.hit_test.back_targets.is_empty()
            || self
                .hit_test
                .modal_interaction
                .as_ref()
                .is_some_and(ModalInteraction::is_active)
    }

    /// Drives one system-back phase against the frontmost target.
    ///
    /// `Started` runs the pop-attempt policy. A refusal ignores the rest of
    /// that gesture. An allowed gesture begins an interactive pop the same
    /// way an edge drag does. `Invoked` with no preceding `Started` runs the
    /// policy and, when it allows the pop, requests the ordinary animated pop.
    pub(crate) fn handle_back_navigation(
        &mut self,
        event: crate::BackNavigation,
        env: &Environment,
    ) -> bool {
        // A modal scope owns system back while it is up: the gesture never
        // reaches a navigation stack beneath it, and only a committed back
        // runs the scope's escape action — the presented dialog's cancel path,
        // shared with Escape (water-rs/waterui#1210). A started, progressing
        // or cancelled gesture answers nothing, so a back swipe the user
        // abandons leaves the dialog up.
        if let Some(modal) = self
            .hit_test
            .modal_interaction
            .clone()
            .filter(|modal| modal.is_active() && modal.close_on_escape())
        {
            if matches!(event, crate::BackNavigation::Invoked) {
                modal.handle_escape(env);
            }
            return true;
        }
        match event {
            crate::BackNavigation::Started { .. } => self.begin_system_back(env),
            crate::BackNavigation::Progressed { progress } => self.progress_system_back(progress),
            crate::BackNavigation::Cancelled => {
                self.end_system_back(NavigationInteractivePopOutcome::Cancel)
            }
            crate::BackNavigation::Invoked => self.invoke_system_back(env),
        }
    }

    fn begin_system_back(&mut self, env: &Environment) -> bool {
        // A new gesture replaces one that was still running.
        if let SystemBackGesture::Active(key) = self.hit_test.system_back.clone() {
            if let Some(slot) = self.navigation.slots.get_mut(&key) {
                slot.interactive_pop = None;
            }
            self.hit_test.system_back = SystemBackGesture::Idle;
        }
        let Some(target) = self.hit_test.back_targets.last().cloned() else {
            self.hit_test.system_back = SystemBackGesture::Ignored;
            return false;
        };
        if !self.attempt_navigation_pop(&target.slot_key, env) {
            self.hit_test.system_back = SystemBackGesture::Ignored;
            return false;
        }
        let slot = self
            .navigation
            .slots
            .get_mut(&target.slot_key)
            .expect("Hydrolysis navigation slot missing");
        slot.transition = None;
        slot.interactive_pop = Some(NavigationInteractivePop::<E>::new(
            0.0,
            target.width,
            layout_direction(env).snapshot(),
            target.from_page,
            target.to_page,
        ));
        self.hit_test.system_back = SystemBackGesture::Active(target.slot_key);
        Self::mark_owner(&target.owner, crate::renderer::mount::Dirty::LAYOUT);
        true
    }

    fn progress_system_back(&mut self, progress: f64) -> bool {
        let SystemBackGesture::Active(key) = self.hit_test.system_back.clone() else {
            return false;
        };
        let changed = self
            .navigation
            .slots
            .get_mut(&key)
            .and_then(|slot| slot.interactive_pop.as_mut())
            .is_some_and(|pop| pop.set_progress(progress));
        if changed {
            let owner = self
                .navigation
                .slots
                .get(&key)
                .map_or_default(|slot| slot.target.borrow().clone());
            Self::mark_owner(&owner, crate::renderer::mount::Dirty::LAYOUT);
        }
        changed
    }

    fn end_system_back(&mut self, outcome: NavigationInteractivePopOutcome) -> bool {
        match self.hit_test.system_back.clone() {
            SystemBackGesture::Idle => false,
            SystemBackGesture::Ignored => {
                self.hit_test.system_back = SystemBackGesture::Idle;
                false
            }
            SystemBackGesture::Active(key) => {
                self.hit_test.system_back = SystemBackGesture::Idle;
                self.finish_system_back_slot(&key, outcome)
            }
        }
    }

    fn invoke_system_back(&mut self, env: &Environment) -> bool {
        match self.hit_test.system_back.clone() {
            SystemBackGesture::Active(key) => {
                self.hit_test.system_back = SystemBackGesture::Idle;
                self.finish_system_back_slot(&key, NavigationInteractivePopOutcome::Commit)
            }
            SystemBackGesture::Ignored => {
                self.hit_test.system_back = SystemBackGesture::Idle;
                false
            }
            SystemBackGesture::Idle => self.invoke_back_without_gesture(env),
        }
    }

    fn invoke_back_without_gesture(&mut self, env: &Environment) -> bool {
        let Some(target) = self.hit_test.back_targets.last().cloned() else {
            return false;
        };
        if !self.attempt_navigation_pop(&target.slot_key, env) {
            return false;
        }
        target.controller.request_pop(1);
        true
    }

    fn finish_system_back_slot(
        &mut self,
        key: &NavigationKey,
        outcome: NavigationInteractivePopOutcome,
    ) -> bool {
        let now = self.frame_instant();
        let slot = self
            .navigation
            .slots
            .get_mut(key)
            .expect("Hydrolysis navigation slot missing");
        let Some(interactive) = slot.interactive_pop.as_mut() else {
            return false;
        };
        if !matches!(interactive.phase, NavigationInteractivePopPhase::Dragging) {
            return false;
        }
        interactive.finish(now, outcome);
        let owner = slot.target.borrow().clone();
        Self::mark_owner(&owner, crate::renderer::mount::Dirty::LAYOUT);
        true
    }

    pub(crate) fn attempt_navigation_pop(
        &mut self,
        slot_key: &NavigationKey,
        env: &Environment,
    ) -> bool {
        let slot = self
            .navigation
            .slots
            .get_mut(slot_key)
            .expect("Hydrolysis navigation slot missing during pop attempt");
        let identity = slot.active_identity;
        let Some(mut state) = take_destination_state(slot, identity) else {
            return false;
        };
        let allowed = state.attempt_pop(env);
        put_destination_state(slot, identity, state);
        allowed
    }

    /// Applies one batch of pending navigation events — the record a
    /// push/pop/replace left behind when it mutated `entries` — folding the
    /// removals into `pending_removed`, marking the transaction pending, and
    /// firing `disappeared` on the destination that yielded the active
    /// position.
    ///
    /// This is the lifecycle point both pipelines share: the state change
    /// already happened on the retained tree, so the rendered walk and the
    /// semantic emit each call it once. The rendered path then animates the
    /// transition before [`Self::complete_navigation_transaction`] fires
    /// `appeared`/`popped`; the semantic emit completes it in place — there
    /// is no scene to animate.
    ///
    /// `active_identity` is the identity of the entry the mutated `entries`
    /// stack now shows; the batch's final `current_identity` is asserted
    /// against it. Returns the previous active identity and stack depth when
    /// a batch was applied — the rendered walk uses them to animate from the
    /// departed scene.
    pub(crate) fn apply_navigation_events(
        &mut self,
        slot_key: &NavigationKey,
        active_identity: u64,
        env: &Environment,
    ) -> Option<(u64, usize)> {
        let events = {
            let slot = self
                .navigation
                .slots
                .get_mut(slot_key)
                .expect("Hydrolysis navigation slot missing");
            slot.events.borrow_mut().drain(..).collect::<Vec<_>>()
        };
        if events.is_empty() {
            return None;
        }
        for pair in events.windows(2) {
            assert_eq!(
                pair[0].current_identity, pair[1].previous_identity,
                "Hydrolysis navigation events must form one atomic transaction chain"
            );
        }
        let final_identity = events
            .last()
            .expect("non-empty navigation event batch must have a last event")
            .current_identity;
        assert_eq!(
            final_identity, active_identity,
            "Hydrolysis navigation event result must match retained stack entries"
        );
        let final_transaction_id = events
            .last()
            .expect("non-empty navigation event batch must have a last event")
            .transaction_id;
        let (previous_identity, previous_depth) = {
            let slot = self
                .navigation
                .slots
                .get_mut(slot_key)
                .expect("Hydrolysis navigation slot missing");
            assert_eq!(
                events
                    .first()
                    .expect("non-empty navigation event batch must have a first event")
                    .previous_identity,
                slot.active_identity,
                "Hydrolysis navigation event must start from the rendered destination"
            );
            if let Some(previous_transaction_id) = slot.pending_transaction_id.take() {
                let _ = slot
                    .controller
                    .transition_cancelled(previous_transaction_id);
            }
            let previous_identity = slot.active_identity;
            let previous_depth = slot.last_depth;
            for event in events {
                slot.pending_removed.borrow_mut().extend(event.removed);
            }
            slot.transition = None;
            slot.interactive_pop = None;
            slot.pending_transaction_id = Some(final_transaction_id);
            slot.pending_appearance = previous_identity != final_identity;
            slot.active_identity = final_identity;
            (previous_identity, previous_depth)
        };
        if previous_identity != active_identity {
            self.navigation_destination_disappeared(slot_key, previous_identity, env);
        }
        Some((previous_identity, previous_depth))
    }

    pub(crate) fn navigation_destination_disappeared(
        &mut self,
        slot_key: &NavigationKey,
        identity: u64,
        env: &Environment,
    ) {
        let slot = self
            .navigation
            .slots
            .get_mut(slot_key)
            .expect("Hydrolysis navigation slot missing during disappear callback");
        if identity == ROOT_NAVIGATION_IDENTITY {
            if !slot.root_is_active {
                return;
            }
            slot.root_is_active = false;
        }
        if let Some(mut state) = take_destination_state(slot, identity) {
            state.disappeared(env);
            put_destination_state(slot, identity, state);
        }
    }

    pub(crate) fn complete_navigation_transaction(
        &mut self,
        slot_key: &NavigationKey,
        env: &Environment,
    ) {
        let (mut removed, appearance_identity, transaction_id, controller) = {
            let slot = self
                .navigation
                .slots
                .get_mut(slot_key)
                .expect("Hydrolysis navigation slot missing during transaction completion");
            let appearance_identity = slot.pending_appearance.then_some(slot.active_identity);
            slot.pending_appearance = false;
            (
                core::mem::take(&mut *slot.pending_removed.borrow_mut()),
                appearance_identity,
                slot.pending_transaction_id.take(),
                slot.controller.clone(),
            )
        };

        for entry in &mut removed {
            entry.state.popped(env);
        }

        if let Some(identity) = appearance_identity {
            let slot = self
                .navigation
                .slots
                .get_mut(slot_key)
                .expect("Hydrolysis navigation slot missing during appear callback");
            if let Some(mut state) = take_destination_state(slot, identity) {
                state.appeared(env);
                put_destination_state(slot, identity, state);
                if identity == ROOT_NAVIGATION_IDENTITY {
                    slot.root_is_active = true;
                }
            }
        }

        if let Some(transaction_id) = transaction_id {
            let _ = controller.transition_completed(transaction_id);
        }
    }
}

impl<E: crate::text::TextEngine> HydrolysisRenderer<E> {
    /// Starts recording a page inside its open `("page", identity)` scope.
    /// `matched` names the elements a matched transition lists in its own
    /// scopes instead of in their page.
    pub(crate) fn begin_navigation_page(&mut self, matched: Vec<(bool, Id)>) {
        let base = self.current_placement();
        self.navigation.page_records.push(NavigationPageRecord {
            base,
            matched,
            page: NavigationRecordedPage::default(),
        });
    }

    pub(crate) fn finish_navigation_page(&mut self) -> NavigationRecordedPage<E> {
        self.navigation
            .page_records
            .pop()
            .expect("navigation page record must be active")
            .page
    }

    /// Whether the page being recorded lists this element in a matched
    /// scope rather than under its parent.
    pub(crate) fn navigation_element_matched(&self, source: bool, id: Id) -> bool {
        self.navigation
            .page_records
            .last()
            .is_some_and(|record| record.matched.contains(&(source, id)))
    }

    /// Notes a matched-geometry element of the page being recorded; the
    /// element's own program is the recording one.
    pub(crate) fn note_navigation_element(&mut self, source: bool, id: Id, bounds: kurbo::Rect) {
        let cell = Rc::clone(self.program().cell());
        let world = self.record_world(kurbo::Affine::IDENTITY);
        let Some(record) = self.navigation.page_records.last_mut() else {
            return;
        };
        let to_page = record.base.resolved_transform(true).inverse() * world;
        let element = NavigationMatchedElement {
            bounds: to_page.transform_rect_bbox(bounds),
            to_page,
            frame: cell.placement().transform(),
            cell,
        };
        let elements = if source {
            &mut record.page.sources
        } else {
            &mut record.page.destinations
        };
        let previous = elements.insert(id, element);
        if previous.is_some() {
            contract_violation!(
                "navigation transition id {id:?} was declared more than once in one page; the later declaration is the one matched"
            );
        }
    }
}

impl<E: crate::text::TextEngine> Clone for NavigationBackTarget<E> {
    fn clone(&self) -> Self {
        Self {
            owner: self.owner.clone(),
            slot_key: self.slot_key.clone(),
            width: self.width,
            from_page: self.from_page.clone(),
            to_page: self.to_page.clone(),
            controller: self.controller.clone(),
        }
    }
}

impl<E: crate::text::TextEngine> Clone for NavigationTransitionState<E> {
    fn clone(&self) -> Self {
        Self {
            style: self.style.clone(),
            direction: self.direction,
            from_page: self.from_page.clone(),
            to_page: self.to_page.clone(),
            started_at: self.started_at,
            duration: self.duration,
            page: self.page.clone(),
            pair: self.pair.clone(),
        }
    }
}

impl<E: crate::text::TextEngine> Default for NavigationState<E> {
    fn default() -> Self {
        Self {
            slots: BTreeMap::default(),
            page_records: Vec::default(),
            active: BTreeSet::default(),
        }
    }
}

impl<E: crate::text::TextEngine> Default for NavigationRecordedPage<E> {
    fn default() -> Self {
        Self {
            sources: BTreeMap::default(),
            destinations: BTreeMap::default(),
        }
    }
}

impl<E: crate::text::TextEngine> Clone for NavigationMatchedElement<E> {
    fn clone(&self) -> Self {
        Self {
            bounds: self.bounds,
            to_page: self.to_page,
            frame: self.frame,
            cell: self.cell.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        NavigationInteractivePop, NavigationInteractivePopOutcome, NavigationInteractivePopPhase,
        NavigationPage,
    };
    use crate::text::ParleyEngine;
    use crate::theme::NavigationMotion;
    use std::time::{Duration, Instant};
    use waterui_animation::EasingCurve;
    use waterui_core::layout::LayoutDirection;

    fn material_navigation_motion() -> NavigationMotion {
        NavigationMotion {
            transition_duration: Duration::from_millis(450),
            transition_easing: EasingCurve::bezier(0.2, 0.0, 0.0, 1.0),
            shared_axis_slide_distance: 30.0,
            fade_through_threshold: 0.35,
        }
    }

    #[test]
    fn interactive_completion_uses_emphasized_easing_after_direct_manipulation() {
        let started_at = Instant::now();
        let mut pop = NavigationInteractivePop::<crate::text::ParleyEngine>::new(
            0.0,
            100.0,
            LayoutDirection::LeftToRight,
            NavigationPage::default(),
            NavigationPage::default(),
        );
        assert!(pop.update(60.0));
        pop.finish(started_at, NavigationInteractivePopOutcome::ByProgress);

        let (progress, completed, cancelled) = pop.sample(
            started_at + Duration::from_millis(90),
            material_navigation_motion(),
        );

        assert!(
            progress > 0.8,
            "emphasized easing must advance beyond linear progress"
        );
        assert!(!completed);
        assert!(!cancelled);
    }

    #[test]
    fn interactive_cancellation_uses_emphasized_easing_toward_origin() {
        let started_at = Instant::now();
        let mut pop = NavigationInteractivePop::<crate::text::ParleyEngine>::new(
            0.0,
            100.0,
            LayoutDirection::LeftToRight,
            NavigationPage::default(),
            NavigationPage::default(),
        );
        assert!(pop.update(40.0));
        pop.finish(started_at, NavigationInteractivePopOutcome::ByProgress);

        let (progress, completed, cancelled) = pop.sample(
            started_at + Duration::from_millis(90),
            material_navigation_motion(),
        );

        assert!(
            progress < 0.2,
            "emphasized easing must retreat beyond linear progress"
        );
        assert!(!completed);
        assert!(!cancelled);
    }

    #[test]
    fn explicit_commit_completes_below_the_drag_threshold() {
        let started_at = Instant::now();
        let mut pop = NavigationInteractivePop::<crate::text::ParleyEngine>::new(
            0.0,
            100.0,
            LayoutDirection::LeftToRight,
            NavigationPage::default(),
            NavigationPage::default(),
        );
        assert!(pop.set_progress(0.2));
        pop.finish(started_at, NavigationInteractivePopOutcome::Commit);
        assert!(matches!(
            pop.phase,
            NavigationInteractivePopPhase::Completing { .. }
        ));
    }

    #[test]
    fn explicit_cancel_retreats_above_the_drag_threshold() {
        let started_at = Instant::now();
        let mut pop = NavigationInteractivePop::<crate::text::ParleyEngine>::new(
            0.0,
            100.0,
            LayoutDirection::LeftToRight,
            NavigationPage::default(),
            NavigationPage::default(),
        );
        assert!(pop.set_progress(0.8));
        pop.finish(started_at, NavigationInteractivePopOutcome::Cancel);
        assert!(matches!(
            pop.phase,
            NavigationInteractivePopPhase::Cancelling { .. }
        ));
    }

    #[test]
    fn rtl_interactive_pop_advances_when_dragging_left_from_right_edge() {
        let mut pop = NavigationInteractivePop::<ParleyEngine>::new(
            100.0,
            100.0,
            LayoutDirection::RightToLeft,
            NavigationPage::default(),
            NavigationPage::default(),
        );
        assert!(pop.update(40.0));
        assert!((pop.progress - 0.6).abs() < 1e-9);
    }
}
