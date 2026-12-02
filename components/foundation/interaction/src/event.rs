//! Event handling components and utilities.
//!
//! This module provides two types of event handling:
//! - [`LifeCycleHook`] - One-time handlers for lifecycle events (appear/disappear)
//! - [`OnEvent`] - Repeatable handlers for interaction events (hover enter/move/exit)
//! - [`OnChange`] - Repeatable handlers for a signal's value changes

use alloc::{boxed::Box, rc::Rc};
use core::{
    cell::RefCell,
    fmt,
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};
use nami::Signal;
use nami::watcher::BoxWatcherGuard;
use waterui_core::{
    Environment, Metadata, Retain, View,
    extract::State,
    handler::{
        BoxedAction, BoxedActionOnce, BoxedEventAction, EventHandler, Handler, HandlerOnce,
        ReportExtraction, boxed_action, boxed_action_once, boxed_event_handler,
    },
    layout::Point,
    metadata::MetadataKey,
};
use waterui_watcher_set::LatestDispatch;

/// Lifecycle events that occur once per view attachment/detachment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LifeCycle {
    /// The event representing when a component appears (attached to view hierarchy).
    Appear,
    /// The event representing when a component disappears (detached from view hierarchy).
    Disappear,
}

/// A one-time lifecycle hook that triggers when a component appears or disappears.
///
/// This handler is consumed after being called once, suitable for lifecycle events
/// that only fire once per view attachment.
pub struct LifeCycleHook {
    lifecycle: LifeCycle,
    handler: BoxedActionOnce<()>,
}

impl MetadataKey for LifeCycleHook {}

impl LifeCycleHook {
    /// Creates a new lifecycle hook for the specified lifecycle event.
    ///
    /// # Arguments
    ///
    /// * `lifecycle` - The lifecycle event to listen for.
    /// * `handler` - The action to execute when the event occurs (called once).
    #[must_use]
    pub fn new<Args>(lifecycle: LifeCycle, handler: impl HandlerOnce<Args, ()>) -> Self {
        Self {
            lifecycle,
            handler: boxed_action_once(handler),
        }
    }

    /// Returns the lifecycle event associated with this hook.
    #[must_use]
    pub const fn lifecycle(&self) -> LifeCycle {
        self.lifecycle
    }

    /// Consumes the hook and returns the boxed handler.
    #[must_use = "the hook is consumed, so dropping the handler discards the callback"]
    pub fn into_handler(self) -> BoxedActionOnce<()> {
        self.handler
    }

    /// Handles the lifecycle event by invoking the stored handler.
    /// This consumes the hook since the handler is one-time.
    pub fn handle(self, env: &Environment) {
        (self.handler)(env).report_extraction();
    }
}

impl fmt::Debug for LifeCycleHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LifeCycleHook")
            .field("lifecycle", &self.lifecycle)
            .finish_non_exhaustive()
    }
}

/// A boxed local future produced by a [`TaskHook`] when its view appears.
pub type BoxedTaskFuture = Pin<Box<dyn Future<Output = ()> + 'static>>;

/// A view-scoped asynchronous task descriptor started when the view appears
/// and cancelled when it disappears.
pub struct TaskHook {
    factory: BoxedActionOnce<BoxedTaskFuture>,
}

impl MetadataKey for TaskHook {}

impl TaskHook {
    /// Creates a task hook from a one-shot handler that extracts arguments from
    /// the view's environment and returns the future to run while mounted.
    #[must_use]
    pub fn new<H, Args, Fut>(task: H) -> Self
    where
        H: HandlerOnce<Args, Fut>,
        Fut: Future<Output = ()> + 'static,
    {
        Self {
            factory: Box::new(move |env| {
                task.call_once(env)
                    .map(|future| Box::pin(future) as BoxedTaskFuture)
            }),
        }
    }

    /// Creates a keyed task hook that starts when mounted, cancels the running
    /// future whenever `key` changes, and then starts the next one.
    #[must_use]
    pub fn for_signal<C, H, Args, Fut>(key: &C, task: H) -> Self
    where
        C: Signal,
        C::Output: PartialEq + Clone,
        H: EventHandler<C::Output, Args, Fut>,
        Fut: Future<Output = ()> + 'static,
    {
        let source = key.clone();
        let mut raw = boxed_event_handler(task);
        let factory: Rc<RefCell<BoxedEventAction<C::Output, BoxedTaskFuture>>> =
            Rc::new(RefCell::new(Box::new(move |value, env| {
                raw(value, env).map(|future| Box::pin(future) as BoxedTaskFuture)
            })));
        Self {
            factory: Box::new(move |env| {
                let initial_key = source.snapshot();
                let shared = Rc::new(RefCell::new(KeyedTaskState {
                    last_seen: initial_key.clone(),
                    pending: None,
                    generation: 0,
                    waker: None,
                }));
                let guard = source.watch({
                    let shared = Rc::clone(&shared);
                    move |context| {
                        let next = context.into_value();
                        let waker = {
                            let mut state = shared.borrow_mut();
                            if state.last_seen == next {
                                None
                            } else {
                                state.last_seen = next.clone();
                                state.generation = state.generation.wrapping_add(1);
                                state.pending = Some((state.generation, next));
                                state.waker.take()
                            }
                        };
                        if let Some(waker) = waker {
                            waker.wake();
                        }
                    }
                });
                let initial_future = (factory.borrow_mut())(initial_key, env)?;
                Ok(Box::pin(KeyedTaskFuture {
                    active_future: Some(initial_future),
                    active_generation: 0,
                    factory: Rc::clone(&factory),
                    env: env.clone(),
                    shared,
                    _guard: Box::new(guard),
                }))
            }),
        }
    }

    /// Invokes the handler against `env` to build the task future.
    ///
    /// Extraction failures are reported through the standard contract violation
    /// path and yield `None` so no task is spawned.
    #[must_use]
    pub fn build_future(self, env: &Environment) -> Option<BoxedTaskFuture> {
        match (self.factory)(env) {
            Ok(future) => Some(future),
            Err(error) => {
                Err::<(), _>(error).report_extraction();
                None
            }
        }
    }
}

impl fmt::Debug for TaskHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskHook").finish_non_exhaustive()
    }
}

struct KeyedTaskState<K> {
    last_seen: K,
    pending: Option<(u64, K)>,
    generation: u64,
    waker: Option<Waker>,
}

struct KeyedTaskFuture<K> {
    // Dropped before `_guard`, `factory`, and `env` so in-flight work cancels
    // cleanly on teardown.
    active_future: Option<BoxedTaskFuture>,
    active_generation: u64,
    factory: Rc<RefCell<BoxedEventAction<K, BoxedTaskFuture>>>,
    env: Environment,
    shared: Rc<RefCell<KeyedTaskState<K>>>,
    _guard: BoxWatcherGuard,
}

impl<K: 'static> Future for KeyedTaskFuture<K> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        loop {
            let next_change = {
                let mut state = this.shared.borrow_mut();
                state.waker = Some(cx.waker().clone());
                state.pending.take()
            };

            if let Some((generation, key)) = next_change
                && generation != this.active_generation
            {
                // Drop the previous future before starting the next one.
                this.active_future = None;
                this.active_generation = generation;
                if let Some(future) =
                    (this.factory.borrow_mut())(key, &this.env).report_extraction()
                {
                    this.active_future = Some(future);
                }
            }

            if let Some(future) = this.active_future.as_mut()
                && future.as_mut().poll(cx).is_ready()
            {
                this.active_future = None;
            }

            if this.shared.borrow().pending.is_none() {
                return Poll::Pending;
            }
        }
    }
}

/// Pointer hover event carrying the current local pointer location.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct HoverEvent {
    /// Current local pointer location in logical points.
    location: Point,
}

impl HoverEvent {
    /// Current local pointer location in logical points.
    #[must_use]
    pub const fn location(&self) -> Point {
        self.location
    }
}

impl HoverEvent {
    /// Creates a new hover event payload.
    #[must_use]
    pub const fn new(location: Point) -> Self {
        Self { location }
    }
}

/// Interaction events that can occur multiple times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Event {
    /// The event representing when the cursor enters a component's bounds.
    HoverEnter,
    /// The event representing pointer motion within a component's bounds.
    HoverMove,
    /// The event representing when the cursor exits a component's bounds.
    HoverExit,
}

/// Pointer entered a view's bounds. Carries no payload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HoverEnter;

/// Pointer moved inside a view's bounds, delivering [`HoverEvent`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HoverMove;

/// Pointer exited a view's bounds. Carries no payload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HoverExit;

/// Associates an interaction event target with the handler signature it accepts.
pub trait EventTarget<H, Args> {
    /// Builds an [`OnEvent`] descriptor for this target and `handler`.
    #[doc(hidden)]
    fn into_on_event(self, handler: H) -> OnEvent;
}

impl<H, Args> EventTarget<H, Args> for HoverEnter
where
    H: Handler<Args, ()>,
{
    fn into_on_event(self, handler: H) -> OnEvent {
        OnEvent::hover_enter(handler)
    }
}

impl<H, Args> EventTarget<H, Args> for HoverExit
where
    H: Handler<Args, ()>,
{
    fn into_on_event(self, handler: H) -> OnEvent {
        OnEvent::hover_exit(handler)
    }
}

impl<H, Args> EventTarget<H, Args> for HoverMove
where
    H: EventHandler<HoverEvent, Args>,
{
    fn into_on_event(self, handler: H) -> OnEvent {
        OnEvent::hover_move(handler)
    }
}

/// An event handler for repeatable interaction events.
///
/// This handler can be called multiple times, suitable for events like
/// hover enter/move/exit that may occur repeatedly during user interaction.
pub struct OnEvent {
    event: Event,
    handler: BoxedAction<()>,
}

impl MetadataKey for OnEvent {}

impl OnEvent {
    /// Creates a repeatable event handler for `event`, typing the handler's
    /// signature through [`EventTarget`].
    #[must_use]
    pub fn new<E, H, Args>(event: E, handler: H) -> Self
    where
        E: EventTarget<H, Args>,
    {
        event.into_on_event(handler)
    }

    /// Creates a pair of hover enter (`true`) and exit (`false`) handlers
    /// backed by one shared [`EventHandler<bool, Args>`].
    #[must_use]
    pub fn hover<Args>(handler: impl EventHandler<bool, Args>) -> (Self, Self) {
        let shared = Rc::new(RefCell::new(boxed_event_handler(handler)));
        let on_enter = {
            let shared = Rc::clone(&shared);
            Self {
                event: Event::HoverEnter,
                handler: Box::new(move |env: &Environment| (shared.borrow_mut())(true, env)),
            }
        };
        let on_exit = Self {
            event: Event::HoverExit,
            handler: Box::new(move |env: &Environment| (shared.borrow_mut())(false, env)),
        };
        (on_enter, on_exit)
    }

    /// Creates a repeatable handler for pointer enter events (carries no payload).
    #[must_use]
    pub fn hover_enter<Args>(handler: impl Handler<Args, ()>) -> Self {
        Self {
            event: Event::HoverEnter,
            handler: boxed_action(handler),
        }
    }

    /// Creates a repeatable handler for pointer exit events (carries no payload).
    #[must_use]
    pub fn hover_exit<Args>(handler: impl Handler<Args, ()>) -> Self {
        Self {
            event: Event::HoverExit,
            handler: boxed_action(handler),
        }
    }

    /// Creates a repeatable handler for pointer move events delivering [`HoverEvent`].
    #[must_use]
    pub fn hover_move<Args>(handler: impl EventHandler<HoverEvent, Args>) -> Self {
        let mut handler = boxed_event_handler(handler);
        Self {
            event: Event::HoverMove,
            handler: Box::new(move |env: &Environment| {
                let State(hover) = Handler::call(&mut |s: State<HoverEvent>| s, env)?;
                handler(hover, env)
            }),
        }
    }

    /// Returns the event associated with this handler.
    #[must_use]
    pub const fn event(&self) -> Event {
        self.event
    }

    /// Handles the event by invoking the stored handler.
    pub fn handle(&mut self, env: &Environment) {
        (self.handler)(env).report_extraction();
    }
}

impl fmt::Debug for OnEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnEvent")
            .field("event", &self.event)
            .finish_non_exhaustive()
    }
}

/// A handler that runs whenever a signal's value changes.
///
/// The handler receives the new value first and any extractor arguments after
/// it — `State<T>`, `Environment`, … — resolved from the environment its
/// modified view resolves in, exactly as an [`OnEvent`] handler is: a
/// `.state(..)` install on either side of the handler in the same modifier
/// chain reaches it. It is a composite: its content is kept under a
/// [`Retain`] whose subscription is built from that environment, so the
/// handler runs exactly as long as the view is mounted and no backend knows
/// the modifier.
///
/// Consecutive equal values are collapsed: the handler runs only when the
/// value differs from the last one it saw.
pub struct OnChange<V> {
    content: V,
    subscribe: Box<dyn FnOnce(&Environment) -> BoxWatcherGuard>,
}

impl<V: View> OnChange<V> {
    /// Wraps `content` with a handler that runs `handler` whenever
    /// `source`'s value changes.
    ///
    /// # Arguments
    ///
    /// * `content` - The view whose lifetime bounds the subscription.
    /// * `source` - The signal to watch for changes.
    /// * `handler` - The [`EventHandler`] to run with each new value.
    #[must_use]
    pub fn new<C, H, A>(content: V, source: &C, handler: H) -> Self
    where
        C: Signal,
        C::Output: PartialEq + Clone,
        H: EventHandler<C::Output, A>,
    {
        let source = source.clone();
        let handler = boxed_event_handler(handler);
        Self {
            content,
            subscribe: Box::new(move |env: &Environment| {
                let env = env.clone();
                let handler = RefCell::new(handler);
                let cache = Rc::new(RefCell::new(None));
                // A write the handler is making right now lands here
                // re-entrantly; keep the latest value and let the dispatch in
                // flight drain it once the handler returns.
                let serial = LatestDispatch::new();
                let guard = source.watch({
                    let cache = Rc::clone(&cache);
                    move |context| {
                        serial.deliver(context.into_value(), |next| {
                            let changed = cache
                                .borrow_mut()
                                .replace(next.clone())
                                .is_none_or(|cached| cached != next);
                            if changed {
                                handler.borrow_mut()(next, &env).report_extraction();
                            }
                        });
                    }
                });
                if cache.borrow().is_none() {
                    cache.borrow_mut().replace(source.snapshot());
                }
                Box::new(guard)
            }),
        }
    }

    /// Subscribes the handler to its signal, resolving the handler's
    /// extractor arguments in `env`.
    ///
    /// Nothing runs before this call. The subscription lasts as long as the
    /// returned guard does.
    #[cfg(test)]
    #[must_use = "dropping the guard ends the subscription"]
    fn subscribe(self, env: &Environment) -> BoxWatcherGuard {
        (self.subscribe)(env)
    }
}

impl<V: View> View for OnChange<V> {
    fn body(self, _env: &Environment) -> impl View {
        let subscribe = self.subscribe;
        Metadata::new(self.content, Retain::resolved(subscribe))
    }
}

impl<V> fmt::Debug for OnChange<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnChange").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use alloc::rc::Rc;
    use alloc::vec::Vec;
    use core::cell::RefCell;

    use nami::{Binding, Signal, binding};

    use super::OnChange;
    use waterui_core::Environment;
    use waterui_core::extract::State;

    #[derive(Clone)]
    struct ChangesBeforeWatch {
        source: Binding<i32>,
        replacement: i32,
    }

    impl Signal for ChangesBeforeWatch {
        type Output = i32;
        type Guard = <Binding<i32> as Signal>::Guard;

        fn snapshot(&self) -> Self::Output {
            self.source.snapshot()
        }

        fn watch(
            &self,
            watcher: impl Fn(nami::watcher::Context<Self::Output>) + 'static,
        ) -> Self::Guard {
            self.source.set(self.replacement);
            self.source.watch(watcher)
        }
    }

    #[test]
    fn fires_on_first_update() {
        let source = Binding::i32(0);
        let seen = Rc::new(RefCell::new(Vec::new()));

        let _guard = OnChange::new((), &source, {
            let seen = Rc::clone(&seen);
            move |value: i32| seen.borrow_mut().push(value)
        })
        .subscribe(&Environment::new());

        source.set(1);
        assert_eq!(&*seen.borrow(), &[1]);

        source.set(1);
        assert_eq!(&*seen.borrow(), &[1]);

        source.set(2);
        assert_eq!(&*seen.borrow(), &[1, 2]);
    }

    #[test]
    fn establishes_initial_cache_after_subscribing() {
        let source = Binding::i32(0);
        let changes_before_watch = ChangesBeforeWatch {
            source: source.clone(),
            replacement: 1,
        };
        let seen = Rc::new(RefCell::new(Vec::new()));

        let _guard = OnChange::new((), &changes_before_watch, {
            let seen = Rc::clone(&seen);
            move |value: i32| seen.borrow_mut().push(value)
        })
        .subscribe(&Environment::new());

        source.set(1);
        source.set(2);

        assert_eq!(&*seen.borrow(), &[2]);
    }

    #[test]
    fn handler_extracts_injected_state() {
        let source = binding(0_i32);
        let total = Binding::i32(0);
        let mut env = Environment::new();
        env.insert(State(total.clone()));

        let _guard = OnChange::new(
            (),
            &source,
            |value: i32, State(total): State<Binding<i32>>| {
                total.add_assign(value);
            },
        )
        .subscribe(&env);

        source.set(2);
        source.set(3);

        assert_eq!(total.snapshot(), 5);
    }

    /// A handler that writes its own watched binding must not panic on the
    /// nested notification: the write is delivered after the handler returns,
    /// and the handler stops once the value settles.
    #[test]
    fn handler_writing_watched_binding_runs_again_then_settles() {
        let source = Binding::i32(0);
        let seen = Rc::new(RefCell::new(Vec::new()));

        let _guard = OnChange::new((), &source, {
            let seen = Rc::clone(&seen);
            let source = source.clone();
            move |value: i32| {
                seen.borrow_mut().push(value);
                if value == 1 {
                    source.set(7);
                } else if value == 7 {
                    // Rewriting the value the handler already saw must not
                    // run it again.
                    source.set(7);
                }
            }
        })
        .subscribe(&Environment::new());

        source.set(1);
        assert_eq!(&*seen.borrow(), &[1, 7]);
        assert_eq!(source.snapshot(), 7);
    }

    /// Each write the handler makes is delivered back to it, so a handler that
    /// keeps moving the value forward converges instead of panicking.
    #[test]
    fn self_writes_chain_until_the_value_settles() {
        let source = Binding::i32(0);
        let seen = Rc::new(RefCell::new(Vec::new()));

        let _guard = OnChange::new((), &source, {
            let seen = Rc::clone(&seen);
            let source = source.clone();
            move |value: i32| {
                seen.borrow_mut().push(value);
                if value < 3 {
                    source.set(value + 1);
                }
            }
        })
        .subscribe(&Environment::new());

        source.set(1);
        assert_eq!(&*seen.borrow(), &[1, 2, 3]);
        assert_eq!(source.snapshot(), 3);
    }

    #[test]
    fn nothing_fires_before_subscribing() {
        let source = Binding::i32(0);
        let seen = Rc::new(RefCell::new(Vec::new()));

        let on_change = OnChange::new((), &source, {
            let seen = Rc::clone(&seen);
            move |value: i32| seen.borrow_mut().push(value)
        });
        source.set(1);
        assert_eq!(*seen.borrow(), Vec::<i32>::new());

        let _guard = on_change.subscribe(&Environment::new());
        source.set(2);
        assert_eq!(&*seen.borrow(), &[2]);
    }

    #[test]
    fn hover_move_handler_receives_typed_event_and_state() {
        use super::{HoverEvent, OnEvent};
        use waterui_core::layout::Point;

        let seen = Rc::new(RefCell::new(None));
        let total = Binding::i32(0);
        let mut handler = OnEvent::hover_move({
            let seen = Rc::clone(&seen);
            move |hover: HoverEvent, State(total): State<Binding<i32>>| {
                *seen.borrow_mut() = Some(hover.location());
                *total.get_mut() += 1;
            }
        });
        let env = Environment::new()
            .extending(State(total.clone()))
            .extending(State(HoverEvent::new(Point::new(12.0, 34.0))));

        handler.handle(&env);

        assert_eq!(*seen.borrow(), Some(Point::new(12.0, 34.0)));
        assert_eq!(total.snapshot(), 1);
    }

    #[test]
    fn hover_handler_emits_true_on_enter_and_false_on_exit() {
        use super::{Event, OnEvent};

        let transitions = Rc::new(RefCell::new(Vec::new()));
        let count = Binding::i32(0);
        let (mut on_enter, mut on_exit) = OnEvent::hover({
            let transitions = Rc::clone(&transitions);
            move |hovered: bool, State(count): State<Binding<i32>>| {
                transitions.borrow_mut().push(hovered);
                *count.get_mut() += 1;
            }
        });
        assert_eq!(on_enter.event(), Event::HoverEnter);
        assert_eq!(on_exit.event(), Event::HoverExit);

        let env = Environment::new().extending(State(count.clone()));
        on_enter.handle(&env);
        on_exit.handle(&env);

        assert_eq!(&*transitions.borrow(), &[true, false]);
        assert_eq!(count.snapshot(), 2);
    }

    #[test]
    fn keyed_task_cancels_prior_future_before_starting_next_and_survives_completion() {
        use super::TaskHook;
        use alloc::{format, string::String, vec};
        use core::future::pending;
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

        unsafe fn clone(_: *const ()) -> RawWaker {
            RawWaker::new(core::ptr::null(), &VTABLE)
        }
        unsafe fn noop(_: *const ()) {}
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);

        struct CancelLog(i32, Rc<RefCell<Vec<String>>>);
        impl Drop for CancelLog {
            fn drop(&mut self) {
                self.1.borrow_mut().push(format!("drop:{}", self.0));
            }
        }

        // SAFETY: `VTABLE` functions ignore the null data pointer and perform no allocations or aliases.
        let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);

        let key = Binding::i32(1);
        let output = Binding::i32(0);
        let events = Rc::new(RefCell::new(Vec::new()));

        let hook = TaskHook::for_signal(&key, {
            let events = Rc::clone(&events);
            move |k: i32, State(output): State<Binding<i32>>| {
                let events = Rc::clone(&events);
                events.borrow_mut().push(format!("build:{k}"));
                async move {
                    let _drop = CancelLog(k, Rc::clone(&events));
                    events.borrow_mut().push(format!("poll:{k}"));
                    output.set(k * 10);
                    if k != 3 {
                        pending::<()>().await;
                    }
                }
            }
        });

        assert!(
            events.borrow().is_empty(),
            "TaskHook::for_signal must not build before appear"
        );

        let env = Environment::new().extending(State(output.clone()));
        let mut task = hook.build_future(&env).expect("extraction succeeds");
        assert_eq!(*events.borrow(), vec!["build:1"]);

        assert_eq!(task.as_mut().poll(&mut cx), Poll::Pending);
        assert_eq!(*events.borrow(), vec!["build:1", "poll:1"]);
        assert_eq!(output.snapshot(), 10);

        // Redundant write with the same value must not cancel or restart.
        key.set(1);
        assert_eq!(task.as_mut().poll(&mut cx), Poll::Pending);
        assert_eq!(*events.borrow(), vec!["build:1", "poll:1"]);

        // Key change must drop future 1 BEFORE building or polling future 2.
        key.set(2);
        assert_eq!(task.as_mut().poll(&mut cx), Poll::Pending);
        assert_eq!(
            *events.borrow(),
            vec!["build:1", "poll:1", "drop:1", "build:2", "poll:2"]
        );
        assert_eq!(output.snapshot(), 20);

        // Completing a keyed future leaves the watcher active for later changes.
        key.set(3);
        assert_eq!(task.as_mut().poll(&mut cx), Poll::Pending);
        assert_eq!(
            *events.borrow(),
            vec![
                "build:1", "poll:1", "drop:1", "build:2", "poll:2", "drop:2", "build:3", "poll:3",
                "drop:3"
            ]
        );
        assert_eq!(output.snapshot(), 30);

        // A subsequent transition A -> B -> A restarts even if the settled value matches.
        key.set(4);
        assert_eq!(task.as_mut().poll(&mut cx), Poll::Pending);
        key.set(5);
        key.set(4);
        assert_eq!(task.as_mut().poll(&mut cx), Poll::Pending);
        assert_eq!(output.snapshot(), 40);

        drop(task);
        assert_eq!(events.borrow().last().map(String::as_str), Some("drop:4"));
    }
}
