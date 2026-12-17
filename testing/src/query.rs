use core::borrow::Borrow;
use core::marker::PhantomData;
use core::time::Duration;

use accesskit::{Action as AccessibilityAction, ActionData as AccessibilityActionData};
#[cfg(feature = "harness")]
use hydrolysis::HeadlessRuntime;
use waterui_controls::input::ContentType;

#[cfg(feature = "harness")]
use crate::app::DragOptions;
use crate::app::SemanticApp;
use crate::selector::{ElementRef, ElementSet, Selector, define_selector_filters};
use crate::semantics::{NodeId, Role};
use crate::wait::{Expectation, WaitOptions, WaitResult};
use waterui_backend_core::offscreen::OffscreenSession;

/// Dispatch mode that settles pending runtime work immediately after each
/// interaction terminal on [`Query`].
#[derive(Debug, Clone, Copy)]
pub struct Settled;

/// Dispatch mode that queues interactions for the next measured frame without
/// settling, returned by [`PerfRun::query`](crate::PerfRun::query).
#[derive(Debug, Clone, Copy)]
pub struct Queued;

mod sealed {
    use super::{Queued, Settled};

    pub trait Sealed {}
    impl Sealed for Settled {}
    impl Sealed for Queued {}
}

/// Controls whether a [`Query`] syncs before resolving and settles after
/// dispatching an interaction.
pub trait QueryMode: sealed::Sealed {
    #[doc(hidden)]
    #[track_caller]
    fn resolve_elements<R: OffscreenSession>(
        app: &mut SemanticApp<R>,
        selector: &Selector,
    ) -> ElementSet<R>;
    #[doc(hidden)]
    #[track_caller]
    fn resolve_single<R: OffscreenSession>(
        app: &mut SemanticApp<R>,
        selector: &Selector,
    ) -> ElementRef<R>;
    #[doc(hidden)]
    #[track_caller]
    fn assert_exists<R: OffscreenSession>(app: &mut SemanticApp<R>, selector: &Selector);
    #[doc(hidden)]
    #[track_caller]
    fn assert_not_exists<R: OffscreenSession>(app: &mut SemanticApp<R>, selector: &Selector);
    #[doc(hidden)]
    #[track_caller]
    fn assert_ui_focus<R: OffscreenSession>(app: &mut SemanticApp<R>, selector: &Selector);
    #[doc(hidden)]
    #[track_caller]
    fn dispatch_action<R: OffscreenSession>(
        app: &mut SemanticApp<R>,
        node_id: NodeId,
        action: AccessibilityAction,
        data: Option<AccessibilityActionData>,
    );
}

impl QueryMode for Settled {
    #[track_caller]
    fn resolve_elements<R: OffscreenSession>(
        app: &mut SemanticApp<R>,
        selector: &Selector,
    ) -> ElementSet<R> {
        app.resolve_elements(selector)
    }

    #[track_caller]
    fn resolve_single<R: OffscreenSession>(
        app: &mut SemanticApp<R>,
        selector: &Selector,
    ) -> ElementRef<R> {
        app.resolve_single(selector)
    }

    #[track_caller]
    fn assert_exists<R: OffscreenSession>(app: &mut SemanticApp<R>, selector: &Selector) {
        app.assert_exists(selector);
    }

    #[track_caller]
    fn assert_not_exists<R: OffscreenSession>(app: &mut SemanticApp<R>, selector: &Selector) {
        app.assert_not_exists(selector);
    }

    #[track_caller]
    fn assert_ui_focus<R: OffscreenSession>(app: &mut SemanticApp<R>, selector: &Selector) {
        app.assert_ui_focus(selector);
    }

    #[track_caller]
    fn dispatch_action<R: OffscreenSession>(
        app: &mut SemanticApp<R>,
        node_id: NodeId,
        action: AccessibilityAction,
        data: Option<AccessibilityActionData>,
    ) {
        app.perform_action_expect(node_id, action, data);
    }
}

impl QueryMode for Queued {
    #[track_caller]
    fn resolve_elements<R: OffscreenSession>(
        app: &mut SemanticApp<R>,
        selector: &Selector,
    ) -> ElementSet<R> {
        app.resolve_elements_unsynced(selector)
    }

    #[track_caller]
    fn resolve_single<R: OffscreenSession>(
        app: &mut SemanticApp<R>,
        selector: &Selector,
    ) -> ElementRef<R> {
        app.resolve_single_unsynced(selector)
    }

    #[track_caller]
    fn assert_exists<R: OffscreenSession>(app: &mut SemanticApp<R>, selector: &Selector) {
        app.assert_exists_unsynced(selector);
    }

    #[track_caller]
    fn assert_not_exists<R: OffscreenSession>(app: &mut SemanticApp<R>, selector: &Selector) {
        app.assert_not_exists_unsynced(selector);
    }

    #[track_caller]
    fn assert_ui_focus<R: OffscreenSession>(app: &mut SemanticApp<R>, selector: &Selector) {
        app.assert_ui_focus_unsynced(selector);
    }

    #[track_caller]
    fn dispatch_action<R: OffscreenSession>(
        app: &mut SemanticApp<R>,
        node_id: NodeId,
        action: AccessibilityAction,
        data: Option<AccessibilityActionData>,
    ) {
        app.queue_action_expect(node_id, action, data);
    }
}

/// Geometry dispatch behavior for [`Query<'_, HeadlessRuntime, M>`].
#[cfg(feature = "harness")]
pub trait RenderedQueryMode: QueryMode {
    #[doc(hidden)]
    #[track_caller]
    fn pointer_point(
        element: &ElementRef<HeadlessRuntime>,
        app: &SemanticApp<HeadlessRuntime>,
        op: &str,
        normalized_x: f32,
        normalized_y: f32,
    ) -> (f32, f32);
    #[doc(hidden)]
    fn hover_at(app: &mut SemanticApp<HeadlessRuntime>, x: f32, y: f32);
    #[doc(hidden)]
    fn tap_at(app: &mut SemanticApp<HeadlessRuntime>, x: f32, y: f32);
    #[doc(hidden)]
    fn secondary_click_at(app: &mut SemanticApp<HeadlessRuntime>, x: f32, y: f32);
    #[doc(hidden)]
    #[track_caller]
    fn drag_from_to_with(
        app: &mut SemanticApp<HeadlessRuntime>,
        from_x: f32,
        from_y: f32,
        to_x: f32,
        to_y: f32,
        options: DragOptions,
    );
    #[doc(hidden)]
    fn magnify_at(app: &mut SemanticApp<HeadlessRuntime>, x: f32, y: f32, factor: f32);
    #[doc(hidden)]
    fn scroll_at(
        app: &mut SemanticApp<HeadlessRuntime>,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        is_line_delta: bool,
    );
}

#[cfg(feature = "harness")]
impl RenderedQueryMode for Settled {
    #[track_caller]
    fn pointer_point(
        element: &ElementRef<HeadlessRuntime>,
        app: &SemanticApp<HeadlessRuntime>,
        op: &str,
        normalized_x: f32,
        normalized_y: f32,
    ) -> (f32, f32) {
        element.pointer_point(app, op, normalized_x, normalized_y)
    }

    fn hover_at(app: &mut SemanticApp<HeadlessRuntime>, x: f32, y: f32) {
        app.hover_at(x, y);
    }

    fn tap_at(app: &mut SemanticApp<HeadlessRuntime>, x: f32, y: f32) {
        app.tap_at(x, y);
    }

    fn secondary_click_at(app: &mut SemanticApp<HeadlessRuntime>, x: f32, y: f32) {
        app.secondary_click_at(x, y);
    }

    #[track_caller]
    fn drag_from_to_with(
        app: &mut SemanticApp<HeadlessRuntime>,
        from_x: f32,
        from_y: f32,
        to_x: f32,
        to_y: f32,
        options: DragOptions,
    ) {
        app.drag_from_to_with(from_x, from_y, to_x, to_y, options);
    }

    fn magnify_at(app: &mut SemanticApp<HeadlessRuntime>, x: f32, y: f32, factor: f32) {
        app.magnify_at(x, y, factor);
    }

    fn scroll_at(
        app: &mut SemanticApp<HeadlessRuntime>,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        is_line_delta: bool,
    ) {
        app.scroll_at(x, y, dx, dy, is_line_delta);
    }
}

#[cfg(feature = "harness")]
impl RenderedQueryMode for Queued {
    #[track_caller]
    fn pointer_point(
        element: &ElementRef<HeadlessRuntime>,
        app: &SemanticApp<HeadlessRuntime>,
        op: &str,
        normalized_x: f32,
        normalized_y: f32,
    ) -> (f32, f32) {
        element.pointer_point(app, op, normalized_x, normalized_y)
    }

    fn hover_at(app: &mut SemanticApp<HeadlessRuntime>, x: f32, y: f32) {
        app.queue_hover_at(x, y);
    }

    fn tap_at(app: &mut SemanticApp<HeadlessRuntime>, x: f32, y: f32) {
        app.queue_tap_at(x, y);
    }

    fn secondary_click_at(app: &mut SemanticApp<HeadlessRuntime>, x: f32, y: f32) {
        app.queue_secondary_click(x, y);
    }

    #[track_caller]
    fn drag_from_to_with(
        app: &mut SemanticApp<HeadlessRuntime>,
        from_x: f32,
        from_y: f32,
        to_x: f32,
        to_y: f32,
        options: DragOptions,
    ) {
        assert!(
            !options.frame_per_step(),
            "waterui-testing queued perf drags must not pump intermediate frames (`frame_per_step = true`)"
        );
        app.queue_drag_from_to_with(from_x, from_y, to_x, to_y, options);
    }

    fn magnify_at(app: &mut SemanticApp<HeadlessRuntime>, x: f32, y: f32, factor: f32) {
        app.queue_magnify_at(x, y, factor);
    }

    fn scroll_at(
        app: &mut SemanticApp<HeadlessRuntime>,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        is_line_delta: bool,
    ) {
        app.queue_scroll_at(x, y, dx, dy, is_line_delta);
    }
}

/// Chainable query builder bound to a mounted app session.
///
/// `R` is the session's runtime — `SemanticRuntime` on a style-free
/// [`SemanticApp`], `HeadlessRuntime` on a rendered one. `M` selects whether
/// interaction terminals settle immediately ([`Settled`], the default for tests)
/// or queue for the next measured frame ([`Queued`], returned by
/// [`PerfRun::query`](crate::PerfRun::query)). The semantic terminals exist on
/// every query; the geometry terminals — `hover`, `tap_at`, `drag_by`,
/// `magnify` — exist only on `Query<'_, HeadlessRuntime, M>`, so a semantic
/// query has no way to reach for pixels.
#[derive(Debug)]
#[must_use = "a query does nothing until a terminal call such as `tap`, `assert_exists`, or `wait_for_existence`"]
pub struct SessionQuery<'a, R, M = Settled> {
    pub(crate) app: &'a mut SemanticApp<R>,
    pub(crate) selector: Selector,
    _mode: PhantomData<fn() -> M>,
}

/// Chainable query builder bound to a mounted app session.
#[cfg(feature = "harness")]
pub type Query<'a, R = hydrolysis::SemanticRuntime, M = Settled> = SessionQuery<'a, R, M>;
/// Chainable query builder bound to a mounted app session.
#[cfg(not(feature = "harness"))]
pub type Query<'a, R, M = Settled> = SessionQuery<'a, R, M>;

impl<'a, R> SessionQuery<'a, R, Settled> {
    pub(crate) fn settled(app: &'a mut SemanticApp<R>) -> Self {
        Self {
            app,
            selector: Selector::new(),
            _mode: PhantomData,
        }
    }
}

#[cfg(feature = "harness")]
impl<'a, R> Query<'a, R, Queued> {
    pub(crate) fn queued(app: &'a mut SemanticApp<R>) -> Self {
        Self {
            app,
            selector: Selector::new(),
            _mode: PhantomData,
        }
    }
}

impl<R: OffscreenSession, M: QueryMode> Query<'_, R, M> {
    define_selector_filters!(@query self);

    /// Resolves all matching elements.
    #[must_use]
    #[track_caller]
    pub fn all(self) -> ElementSet<R> {
        M::resolve_elements(self.app, &self.selector)
    }

    /// Resolves zero or one matching element.
    ///
    /// # Panics
    ///
    /// Panics if the selector resolves more than one element.
    #[must_use]
    #[track_caller]
    pub fn optional(self) -> Option<ElementRef<R>> {
        let all = M::resolve_elements(self.app, &self.selector);
        if all.is_empty() {
            return None;
        }
        assert!(
            all.len() <= 1,
            "waterui-testing selector {} resolved {} nodes, expected at most 1; candidates: {}",
            self.selector.describe(),
            all.len(),
            all.debug_summary(3)
        );
        Some(all[0].clone())
    }

    /// Resolves exactly one matching element.
    #[must_use]
    #[track_caller]
    pub fn single(self) -> ElementRef<R> {
        M::resolve_single(self.app, &self.selector)
    }

    /// Returns whether at least one matching element exists.
    #[must_use]
    #[track_caller]
    pub fn exists(self) -> bool {
        !self.all().is_empty()
    }

    /// Asserts that at least one matching element exists.
    #[track_caller]
    pub fn assert_exists(self) {
        M::assert_exists(self.app, &self.selector);
    }

    /// Asserts that no matching element exists.
    #[track_caller]
    pub fn assert_not_exists(self) {
        M::assert_not_exists(self.app, &self.selector);
    }

    /// Asserts that the matching element owns `WaterUI` UI focus.
    #[track_caller]
    pub fn assert_ui_focus(self) {
        M::assert_ui_focus(self.app, &self.selector);
    }

    #[track_caller]
    fn dispatch_simple_action(self, action: AccessibilityAction) {
        let element = M::resolve_single(self.app, &self.selector);
        M::dispatch_action(self.app, element.id(), action, None);
    }

    /// Performs a tap on the matching element.
    ///
    /// # Panics
    ///
    /// Panics if the element does not handle the click action.
    #[track_caller]
    pub fn tap(self) {
        self.dispatch_simple_action(AccessibilityAction::Click);
    }

    /// Requests accessibility focus on the matching element.
    ///
    /// # Panics
    ///
    /// Panics if the element does not handle the focus action.
    #[track_caller]
    pub fn focus(self) {
        self.dispatch_simple_action(AccessibilityAction::Focus);
    }

    /// Sets text on the matching editable element.
    ///
    /// # Panics
    ///
    /// Panics if the element does not handle the set-value action.
    #[track_caller]
    pub fn set_text(self, value: impl Into<String>) {
        let element = M::resolve_single(self.app, &self.selector);
        M::dispatch_action(
            self.app,
            element.id(),
            AccessibilityAction::SetValue,
            Some(AccessibilityActionData::Value(
                value.into().into_boxed_str(),
            )),
        );
    }

    /// Performs an increment action on the matching element.
    ///
    /// # Panics
    ///
    /// Panics if the element does not handle the increment action.
    #[track_caller]
    pub fn increment(self) {
        self.dispatch_simple_action(AccessibilityAction::Increment);
    }

    /// Performs a decrement action on the matching element.
    ///
    /// # Panics
    ///
    /// Panics if the element does not handle the decrement action.
    #[track_caller]
    pub fn decrement(self) {
        self.dispatch_simple_action(AccessibilityAction::Decrement);
    }

    /// Performs a scroll-down action on the matching element.
    ///
    /// # Panics
    ///
    /// Panics if the element does not handle the scroll-down action.
    #[track_caller]
    pub fn scroll_down(self) {
        self.dispatch_simple_action(AccessibilityAction::ScrollDown);
    }

    /// Performs a scroll-up action on the matching element.
    ///
    /// # Panics
    ///
    /// Panics if the element does not handle the scroll-up action.
    #[track_caller]
    pub fn scroll_up(self) {
        self.dispatch_simple_action(AccessibilityAction::ScrollUp);
    }

    /// Performs a scroll-left action on the matching element.
    ///
    /// # Panics
    ///
    /// Panics if the element does not handle the scroll-left action.
    #[track_caller]
    pub fn scroll_left(self) {
        self.dispatch_simple_action(AccessibilityAction::ScrollLeft);
    }

    /// Performs a scroll-right action on the matching element.
    ///
    /// # Panics
    ///
    /// Panics if the element does not handle the scroll-right action.
    #[track_caller]
    pub fn scroll_right(self) {
        self.dispatch_simple_action(AccessibilityAction::ScrollRight);
    }

    /// Scrolls enclosing scrollable containers to bring the matching element
    /// into view.
    ///
    /// # Panics
    ///
    /// Panics if the element does not handle the scroll-into-view action.
    #[track_caller]
    pub fn scroll_into_view(self) {
        self.dispatch_simple_action(AccessibilityAction::ScrollIntoView);
    }

    /// Expands the matching collapsible element.
    ///
    /// # Panics
    ///
    /// Panics if the element does not handle the expand action.
    #[track_caller]
    pub fn expand(self) {
        self.dispatch_simple_action(AccessibilityAction::Expand);
    }

    /// Collapses the matching expanded element.
    ///
    /// # Panics
    ///
    /// Panics if the element does not handle the collapse action.
    #[track_caller]
    pub fn collapse(self) {
        self.dispatch_simple_action(AccessibilityAction::Collapse);
    }
}

/// Expectation and wait terminals available only on settled test queries.
impl<R: OffscreenSession> Query<'_, R, Settled> {
    #[track_caller]
    fn wait_expectation_within(
        self,
        make: impl FnOnce(Selector) -> Expectation,
        timeout: Duration,
    ) -> bool {
        let expectation = make(self.selector);
        self.app.wait_for(&[expectation], WaitOptions::new(timeout)) == WaitResult::Completed
    }

    #[track_caller]
    fn wait_expectation_within_frames(
        self,
        make: impl FnOnce(Selector) -> Expectation,
        frame_budget: usize,
    ) -> bool {
        let expectation = make(self.selector);
        self.app.wait_for_frames(&[expectation], frame_budget) == WaitResult::Completed
    }

    #[track_caller]
    fn assert_expectation_within(
        self,
        make: impl FnOnce(Selector) -> Expectation,
        diagnostic_selector: &Selector,
        what: &str,
        timeout: Duration,
    ) {
        let description = diagnostic_selector.describe();
        let expectation = make(self.selector);
        let stats = self
            .app
            .wait_for_with_stats(&[expectation], WaitOptions::new(timeout));
        if stats.result != WaitResult::Completed {
            let nearest = self.app.tree.closest_candidates(diagnostic_selector, 3);
            panic!(
                "waterui-testing expected {what} for selector {description} within {timeout:?}, got {:?}; nearest: {nearest}; waited {} frames ({:?})",
                stats.result, stats.frames, stats.elapsed
            );
        }
    }

    #[track_caller]
    fn assert_expectation_within_frames(
        self,
        make: impl FnOnce(Selector) -> Expectation,
        diagnostic_selector: &Selector,
        what: &str,
        frame_budget: usize,
    ) {
        let description = diagnostic_selector.describe();
        let expectation = make(self.selector);
        let stats = self
            .app
            .wait_for_frames_with_stats(&[expectation], frame_budget);
        if stats.result != WaitResult::Completed {
            let nearest = self.app.tree.closest_candidates(diagnostic_selector, 3);
            panic!(
                "waterui-testing expected {what} for selector {description} within {frame_budget} frames, got {:?}; nearest: {nearest}; waited {} frames ({:?})",
                stats.result, stats.frames, stats.elapsed
            );
        }
    }

    /// Turns this query into an existence [`Expectation`].
    #[must_use]
    #[track_caller]
    pub fn expect_exists(self) -> Expectation {
        Expectation::exists(self.selector)
    }

    /// Turns this query into a non-existence [`Expectation`].
    #[must_use]
    #[track_caller]
    pub fn expect_not_exists(self) -> Expectation {
        Expectation::not_exists(self.selector)
    }

    /// Turns this query into a value-equality [`Expectation`].
    #[must_use]
    #[track_caller]
    pub fn expect_value_eq(self, value: impl Into<String>) -> Expectation {
        Expectation::value_eq(self.selector, value)
    }

    /// Turns this query into a UI-focus [`Expectation`].
    #[must_use]
    #[track_caller]
    pub fn expect_ui_focus(self) -> Expectation {
        Expectation::ui_focus(self.selector)
    }

    /// Waits until at least one matching element exists.
    #[must_use]
    #[track_caller]
    pub fn wait_for_existence(self, timeout: Duration) -> bool {
        self.wait_expectation_within(Expectation::exists, timeout)
    }

    /// Waits until no matching element exists.
    #[must_use]
    #[track_caller]
    pub fn wait_for_nonexistence(self, timeout: Duration) -> bool {
        self.wait_expectation_within(Expectation::not_exists, timeout)
    }

    /// Waits until one matching element has the expected value.
    #[must_use]
    #[track_caller]
    pub fn wait_for_value_eq(self, value: impl Into<String>, timeout: Duration) -> bool {
        let value = value.into();
        self.wait_expectation_within(|s| Expectation::value_eq(s, value), timeout)
    }

    /// Waits until the matching element owns `WaterUI` UI focus.
    #[must_use]
    #[track_caller]
    pub fn wait_for_ui_focus(self, timeout: Duration) -> bool {
        self.wait_expectation_within(Expectation::ui_focus, timeout)
    }

    /// Waits within `frame_budget` pumped frames until at least one matching
    /// element exists.
    #[must_use]
    #[track_caller]
    pub fn wait_for_existence_within_frames(self, frame_budget: usize) -> bool {
        self.wait_expectation_within_frames(Expectation::exists, frame_budget)
    }

    /// Waits within `frame_budget` pumped frames until no matching element
    /// exists.
    #[must_use]
    #[track_caller]
    pub fn wait_for_nonexistence_within_frames(self, frame_budget: usize) -> bool {
        self.wait_expectation_within_frames(Expectation::not_exists, frame_budget)
    }

    /// Waits within `frame_budget` pumped frames until one matching element has
    /// the expected value.
    #[must_use]
    #[track_caller]
    pub fn wait_for_value_eq_within_frames(
        self,
        value: impl Into<String>,
        frame_budget: usize,
    ) -> bool {
        let value = value.into();
        self.wait_expectation_within_frames(|s| Expectation::value_eq(s, value), frame_budget)
    }

    /// Waits within `frame_budget` pumped frames until the matching element
    /// owns `WaterUI` UI focus.
    #[must_use]
    #[track_caller]
    pub fn wait_for_ui_focus_within_frames(self, frame_budget: usize) -> bool {
        self.wait_expectation_within_frames(Expectation::ui_focus, frame_budget)
    }

    /// Asserts that at least one matching element exists within `timeout`.
    #[track_caller]
    pub fn assert_exists_within(self, timeout: Duration) {
        let diag = self.selector.clone();
        self.assert_expectation_within(Expectation::exists, &diag, "existence", timeout);
    }

    /// Asserts that no matching element exists within `timeout`.
    #[track_caller]
    pub fn assert_not_exists_within(self, timeout: Duration) {
        let diag = self.selector.clone();
        self.assert_expectation_within(Expectation::not_exists, &diag, "nonexistence", timeout);
    }

    /// Asserts that one matching element reaches `value` within `timeout`.
    #[track_caller]
    pub fn assert_value_eq_within(self, value: impl Into<String>, timeout: Duration) {
        let value = value.into();
        let diag = self.selector.clone().with_expected_value(value.clone());
        self.assert_expectation_within(
            |s| Expectation::value_eq(s, value),
            &diag,
            "value equality",
            timeout,
        );
    }

    /// Asserts that the matching element owns `WaterUI` UI focus within
    /// `timeout`.
    #[track_caller]
    pub fn assert_ui_focus_within(self, timeout: Duration) {
        let diag = self.selector.clone();
        self.assert_expectation_within(Expectation::ui_focus, &diag, "UI focus", timeout);
    }

    /// Asserts that at least one matching element exists within `frame_budget`
    /// pumped frames.
    #[track_caller]
    pub fn assert_exists_within_frames(self, frame_budget: usize) {
        let diag = self.selector.clone();
        self.assert_expectation_within_frames(
            Expectation::exists,
            &diag,
            "existence",
            frame_budget,
        );
    }

    /// Asserts that no matching element exists within `frame_budget` pumped
    /// frames.
    #[track_caller]
    pub fn assert_not_exists_within_frames(self, frame_budget: usize) {
        let diag = self.selector.clone();
        self.assert_expectation_within_frames(
            Expectation::not_exists,
            &diag,
            "nonexistence",
            frame_budget,
        );
    }

    /// Asserts that one matching element reaches `value` within `frame_budget`
    /// pumped frames.
    #[track_caller]
    pub fn assert_value_eq_within_frames(self, value: impl Into<String>, frame_budget: usize) {
        let value = value.into();
        let diag = self.selector.clone().with_expected_value(value.clone());
        self.assert_expectation_within_frames(
            |s| Expectation::value_eq(s, value),
            &diag,
            "value equality",
            frame_budget,
        );
    }

    /// Asserts that the matching element owns `WaterUI` UI focus within
    /// `frame_budget` pumped frames.
    #[track_caller]
    pub fn assert_ui_focus_within_frames(self, frame_budget: usize) {
        let diag = self.selector.clone();
        self.assert_expectation_within_frames(
            Expectation::ui_focus,
            &diag,
            "UI focus",
            frame_budget,
        );
    }
}

/// The geometry terminals a query reaches only on the rendered runtime.
#[cfg(feature = "harness")]
impl<M: RenderedQueryMode> Query<'_, HeadlessRuntime, M> {
    /// Moves hover to the matching element center.
    #[track_caller]
    pub fn hover(self) {
        let element = M::resolve_single(self.app, &self.selector);
        let (x, y) = M::pointer_point(&element, self.app, "hover", 0.5, 0.5);
        M::hover_at(self.app, x, y);
    }

    /// Moves hover to a normalized point inside the matching element.
    #[track_caller]
    pub fn hover_at(self, normalized_x: f32, normalized_y: f32) {
        let element = M::resolve_single(self.app, &self.selector);
        let (x, y) = M::pointer_point(&element, self.app, "hover_at", normalized_x, normalized_y);
        M::hover_at(self.app, x, y);
    }

    /// Performs a tap at a normalized point inside the matching element.
    ///
    /// # Panics
    ///
    /// Panics when the element has no visible fragment a pointer can reach —
    /// a fully clipped element reports not visible rather than tapping into
    /// whatever lies under the clip.
    #[track_caller]
    pub fn tap_at(self, normalized_x: f32, normalized_y: f32) {
        let element = M::resolve_single(self.app, &self.selector);
        let (x, y) = M::pointer_point(&element, self.app, "tap_at", normalized_x, normalized_y);
        M::tap_at(self.app, x, y);
    }

    /// Performs a secondary (right-button) click at the matching element's
    /// reachable center.
    ///
    /// # Panics
    ///
    /// Panics when the element has no visible fragment a pointer can reach —
    /// a fully clipped element reports not visible rather than clicking into
    /// whatever lies under the clip.
    #[track_caller]
    pub fn secondary_click(self) {
        let element = M::resolve_single(self.app, &self.selector);
        let (x, y) = M::pointer_point(&element, self.app, "secondary_click", 0.5, 0.5);
        M::secondary_click_at(self.app, x, y);
    }

    /// Performs a secondary (right-button) click at a normalized point inside
    /// the matching element's visible fragment.
    ///
    /// # Panics
    ///
    /// Panics if either coordinate is non-finite or outside `[0, 1]`, or
    /// when the element has no visible fragment a pointer can reach.
    #[track_caller]
    pub fn secondary_click_at(self, normalized_x: f32, normalized_y: f32) {
        let element = M::resolve_single(self.app, &self.selector);
        let (x, y) = M::pointer_point(
            &element,
            self.app,
            "secondary_click_at",
            normalized_x,
            normalized_y,
        );
        M::secondary_click_at(self.app, x, y);
    }

    /// Drags from the matching element center by a delta.
    #[track_caller]
    pub fn drag_by(self, dx: f32, dy: f32) {
        self.drag_by_with(dx, dy, DragOptions::default());
    }

    /// Drags from the matching element center by a delta with step/timing control.
    #[track_caller]
    pub fn drag_by_with(self, dx: f32, dy: f32, options: DragOptions) {
        let element = M::resolve_single(self.app, &self.selector);
        let (x, y) = M::pointer_point(&element, self.app, "drag_by", 0.5, 0.5);
        M::drag_from_to_with(self.app, x, y, x + dx, y + dy, options);
    }

    /// Drags between normalized points inside the matching element.
    #[track_caller]
    pub fn drag_between(self, from_x: f32, from_y: f32, to_x: f32, to_y: f32) {
        let element = M::resolve_single(self.app, &self.selector);
        let (start_x, start_y) =
            M::pointer_point(&element, self.app, "drag_between", from_x, from_y);
        let (end_x, end_y) = M::pointer_point(&element, self.app, "drag_between", to_x, to_y);
        M::drag_from_to_with(
            self.app,
            start_x,
            start_y,
            end_x,
            end_y,
            DragOptions::default(),
        );
    }

    /// Applies a magnification gesture to the matching element.
    #[track_caller]
    pub fn magnify(self, factor: f32) {
        let element = M::resolve_single(self.app, &self.selector);
        let (x, y) = M::pointer_point(&element, self.app, "magnify", 0.5, 0.5);
        M::magnify_at(self.app, x, y, factor);
    }

    /// Scrolls the matching element at its reachable center along `axis` by
    /// `delta` logical points (positive scrolls forward along the axis;
    /// negative scrolls backward).
    ///
    /// # Panics
    ///
    /// Panics if `delta` is non-finite, `axis` is [`Axis::All`](waterui::layout::scroll::Axis::All),
    /// or the element has no pointer-reachable visible fragment.
    #[track_caller]
    pub fn scroll_by(self, axis: waterui::layout::scroll::Axis, delta: f32) {
        let (dx, dy) = crate::selector::scroll_delta_for_axis(axis, delta);
        let element = M::resolve_single(self.app, &self.selector);
        let (x, y) = M::pointer_point(&element, self.app, "scroll_by", 0.5, 0.5);
        M::scroll_at(self.app, x, y, dx, dy, false);
    }
}

/// Settled geometry terminals that advance the virtual clock across multiple
/// frames and therefore exist only on [`Settled`] rendered queries.
#[cfg(feature = "harness")]
impl Query<'_, HeadlessRuntime, Settled> {
    /// Performs a long press held for `duration` at the matching element's
    /// reachable center.
    ///
    /// # Panics
    ///
    /// Panics when the element has no visible fragment a pointer can reach —
    /// a fully clipped element reports not visible rather than pressing into
    /// whatever lies under the clip.
    #[track_caller]
    pub fn long_press(self, duration: Duration) {
        let element = Settled::resolve_single(self.app, &self.selector);
        let (x, y) = Settled::pointer_point(&element, self.app, "long_press", 0.5, 0.5);
        self.app.long_press_at(x, y, duration);
    }

    /// Performs a long press held for `duration` at a normalized point inside
    /// the matching element's visible fragment.
    ///
    /// # Panics
    ///
    /// Panics if either coordinate is non-finite or outside `[0, 1]`, or
    /// when the element has no visible fragment a pointer can reach.
    #[track_caller]
    pub fn long_press_at(self, normalized_x: f32, normalized_y: f32, duration: Duration) {
        let element = Settled::resolve_single(self.app, &self.selector);
        let (x, y) = Settled::pointer_point(
            &element,
            self.app,
            "long_press_at",
            normalized_x,
            normalized_y,
        );
        self.app.long_press_at(x, y, duration);
    }
}
