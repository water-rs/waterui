//! `AppKit` termination gate for Hydrolysis on macOS (#1831).
//!
//! Every user and system quit on macOS — the Quit menu item and its ⌘Q, Quit
//! in the Dock menu, a quit Apple event, a logout, restart or shutdown —
//! arrives as `applicationShouldTerminate:`. The delegate files a
//! [`Cancellable`](waterui_backend_core::app::TerminationKind::Cancellable)
//! request with the termination machine. When the machine decides while the
//! request is being filed (for instance an application with no quit hooks),
//! the delegate answers `NSTerminateNow` or `NSTerminateCancel` directly.
//! Otherwise it answers `NSTerminateLater`, and the machine's decision comes
//! back through [`AppKitTerminationHost`] as
//! `replyToApplicationShouldTerminate:`.
//!
//! Required quits — a termination signal (`SIGINT`/`SIGTERM`/`SIGHUP`), the
//! last window closing under `LastWindowPolicy::Quit`, or a programmatic
//! `Quit` service call — open no `AppKit` question; once `on_terminate`
//! completes, the gate transitions to `Exiting` and calls
//! `NSApplication::terminate:`, which re-enters `applicationShouldTerminate:`
//! and is answered `NSTerminateNow` immediately without filing a second
//! request.

use std::cell::Cell;
use std::rc::Rc;

use cocoa_ui::MainThreadMarker;
use cocoa_ui::appkit::{Application, TerminateReply};
use cocoa_ui::main_queue::enqueue_local;
use waterui_backend_core::app::TerminationHost;
use waterui_core::contract_violation;

/// The `AppKit` calls the gate answers through.
pub(super) trait QuitTarget: 'static {
    /// `replyToApplicationShouldTerminate:`.
    fn reply(&self, terminate: bool);
    /// `terminate:` — which asks `applicationShouldTerminate:` again.
    fn terminate(&self);
}

/// Dispatches `AppKit` termination calls onto the next turn of the main queue
/// so synchronous `applicationShouldTerminate:` and `applicationWillTerminate:`
/// delivery never re-enters while a caller holds controller state (for example
/// from a `Quit` command inside a frame transaction or an async termination
/// future polled during `drain_executor`).
pub(super) struct DeferredApplicationQuit {
    mtm: MainThreadMarker,
    application: Application,
}

impl DeferredApplicationQuit {
    pub(super) const fn new(mtm: MainThreadMarker, application: Application) -> Self {
        Self { mtm, application }
    }
}

impl QuitTarget for DeferredApplicationQuit {
    fn reply(&self, terminate: bool) {
        let application = self.application.clone();
        enqueue_local(self.mtm, move |_| {
            application.reply_to_should_terminate(terminate);
        });
    }

    fn terminate(&self) {
        let application = self.application.clone();
        enqueue_local(self.mtm, move |_| {
            application.terminate();
        });
    }
}

/// Where `AppKit`'s quit question stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// No question is open.
    Idle,
    /// `applicationShouldTerminate:` is filing its request; the machine has
    /// not answered yet.
    Deciding,
    /// The machine answered while `applicationShouldTerminate:` was still
    /// filing — the delegate returns the answer directly.
    Decided(bool),
    /// `applicationShouldTerminate:` answered `NSTerminateLater`; `AppKit`
    /// waits for the reply.
    Pending,
    /// Termination proceeds: the next `applicationShouldTerminate:` is the
    /// host's own `terminate:` and quits.
    Exiting,
}

/// Matches the termination machine's answers to `AppKit`'s quit question.
///
/// A `terminate:` answered `NSTerminateLater` must never originate inside a
/// main-queue block: `AppKit` waits for the reply in a run loop that does not
/// serve the main queue re-entrantly. The gate preserves that invariant by
/// construction — every `terminate:` sent from a main-queue block is the
/// host's own, which reaches the gate in [`Phase::Exiting`] and is answered
/// `NSTerminateNow`.
pub(super) struct QuitGate<T> {
    target: T,
    phase: Cell<Phase>,
}

impl<T: QuitTarget> QuitGate<T> {
    pub(super) const fn new(target: T) -> Self {
        Self {
            target,
            phase: Cell::new(Phase::Idle),
        }
    }

    /// `applicationShouldTerminate:`: files the quit through `request`, unless
    /// termination already proceeds or a question is already open.
    pub(super) fn should_terminate(&self, request: impl FnOnce()) -> TerminateReply {
        match self.phase.get() {
            Phase::Exiting => return TerminateReply::Now,
            // `AppKit` is already waiting for the open question's reply.
            Phase::Pending => return TerminateReply::Later,
            Phase::Idle => {}
            // A synchronous quit hook reached `AppKit`'s terminate again
            // before answering: the question in flight decides.
            phase @ (Phase::Deciding | Phase::Decided(_)) => {
                contract_violation!(
                    "applicationShouldTerminate: re-entered while {phase:?}; \
                     the re-entrant request is cancelled and the question in flight decides"
                );
                return TerminateReply::Cancel;
            }
        }
        self.phase.set(Phase::Deciding);
        request();
        match self.phase.get() {
            Phase::Deciding => {
                self.phase.set(Phase::Pending);
                TerminateReply::Later
            }
            Phase::Decided(true) => {
                self.phase.set(Phase::Exiting);
                TerminateReply::Now
            }
            Phase::Decided(false) => {
                self.phase.set(Phase::Idle);
                TerminateReply::Cancel
            }
            phase @ (Phase::Idle | Phase::Pending | Phase::Exiting) => {
                unreachable!("the machine left the quit question {phase:?} while it was filed")
            }
        }
    }

    /// The machine's `terminate`.
    pub(super) fn terminate(&self) {
        match self.phase.replace(Phase::Exiting) {
            Phase::Idle => self.target.terminate(),
            Phase::Deciding => self.phase.set(Phase::Decided(true)),
            Phase::Pending => self.target.reply(true),
            phase @ (Phase::Decided(_) | Phase::Exiting) => {
                unreachable!("the machine reported terminate while the quit question was {phase:?}")
            }
        }
    }

    /// The machine's `refuse`. A refused programmatic `Quit` opened no
    /// question, so nothing answers it.
    pub(super) fn refuse(&self) {
        match self.phase.get() {
            Phase::Idle => {}
            Phase::Deciding => self.phase.set(Phase::Decided(false)),
            Phase::Pending => {
                self.phase.set(Phase::Idle);
                self.target.reply(false);
            }
            phase @ (Phase::Decided(_) | Phase::Exiting) => {
                unreachable!("the machine reported refuse while the quit question was {phase:?}")
            }
        }
    }
}

/// The termination machine's [`TerminationHost`] on macOS.
pub(super) struct AppKitTerminationHost<T>(pub(super) Rc<QuitGate<T>>);

impl<T: QuitTarget> TerminationHost for AppKitTerminationHost<T> {
    fn terminate(&self) {
        self.0.terminate();
    }

    fn refuse(&self) {
        self.0.refuse();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::future::Future;
    use std::rc::Rc;
    use std::sync::mpsc;

    use cocoa_ui::appkit::TerminateReply;
    use executor_core::LocalExecutor;
    use executor_core::async_task::{self, AsyncTask, Runnable};
    use waterui_backend_core::Environment;
    use waterui_backend_core::app::{App, QuitReply, TerminationKind};

    use super::{AppKitTerminationHost, QuitGate, QuitTarget};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Sent {
        Reply(bool),
        Terminate,
    }

    #[derive(Clone, Default)]
    struct FakeApp(Rc<RefCell<Vec<Sent>>>);

    impl FakeApp {
        fn sent(&self) -> Vec<Sent> {
            self.0.borrow().clone()
        }
    }

    impl QuitTarget for FakeApp {
        fn reply(&self, terminate: bool) {
            self.0.borrow_mut().push(Sent::Reply(terminate));
        }

        fn terminate(&self) {
            self.0.borrow_mut().push(Sent::Terminate);
        }
    }

    fn new_gate() -> (Rc<QuitGate<FakeApp>>, FakeApp) {
        let app = FakeApp::default();
        (Rc::new(QuitGate::new(app.clone())), app)
    }

    #[test]
    fn quit_gate_answers_a_synchronous_decision_directly() {
        let (gate, app) = new_gate();
        assert_eq!(
            gate.should_terminate(|| gate.terminate()),
            TerminateReply::Now
        );
        assert_eq!(app.sent(), []);

        let (gate, app) = new_gate();
        assert_eq!(
            gate.should_terminate(|| gate.refuse()),
            TerminateReply::Cancel
        );
        assert_eq!(app.sent(), []);
    }

    #[test]
    fn quit_gate_replies_to_a_deferred_decision() {
        let (gate, app) = new_gate();
        assert_eq!(gate.should_terminate(|| {}), TerminateReply::Later);
        assert_eq!(
            gate.should_terminate(|| panic!("filed twice")),
            TerminateReply::Later
        );
        gate.refuse();
        assert_eq!(app.sent(), [Sent::Reply(false)]);

        assert_eq!(gate.should_terminate(|| {}), TerminateReply::Later);
        gate.terminate();
        assert_eq!(app.sent(), [Sent::Reply(false), Sent::Reply(true)]);
    }

    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "re-entered while Deciding"))]
    fn quit_gate_cancels_a_request_that_re_enters_while_deciding() {
        let (gate, app) = new_gate();
        let inner = Cell::new(None);
        assert_eq!(
            gate.should_terminate(|| {
                inner.set(Some(gate.should_terminate(|| panic!("filed twice"))));
                gate.terminate();
            }),
            TerminateReply::Now
        );
        assert_eq!(inner.get(), Some(TerminateReply::Cancel));
        assert_eq!(app.sent(), []);
    }

    #[test]
    fn quit_gate_does_not_file_its_own_terminate() {
        let (gate, app) = new_gate();
        gate.terminate();
        assert_eq!(app.sent(), [Sent::Terminate]);
        assert_eq!(
            gate.should_terminate(|| panic!("the host's own terminate: was filed")),
            TerminateReply::Now
        );
    }

    struct ParkedExecutor;

    thread_local! {
        static PARKED: (mpsc::Sender<Runnable>, mpsc::Receiver<Runnable>) = mpsc::channel();
    }

    impl LocalExecutor for ParkedExecutor {
        type Task<T: 'static> = AsyncTask<T>;

        fn spawn_local<Fut>(&self, fut: Fut) -> Self::Task<Fut::Output>
        where
            Fut: Future + 'static,
        {
            let (runnable, task) = async_task::spawn_local(fut, |runnable| {
                PARKED.with(|(sender, _)| {
                    if let Err(unsent) = sender.send(runnable) {
                        std::mem::forget(unsent.0);
                    }
                });
            });
            runnable.schedule();
            task
        }
    }

    fn drain() {
        PARKED.with(|(_, receiver)| {
            while let Ok(runnable) = receiver.try_recv() {
                runnable.run();
            }
        });
    }

    #[test]
    fn termination_runs_on_terminate_and_replies_through_gate() {
        let _ = executor_core::try_init_local_executor(ParkedExecutor);

        // No hooks: synchronous TerminateNow.
        let (gate, app) = new_gate();
        let machine = App::new(Environment::new())
            .into_parts()
            .into_termination()
            .start(
                &mut Environment::new(),
                AppKitTerminationHost(Rc::clone(&gate)),
            );
        assert_eq!(
            gate.should_terminate(|| machine.request(TerminationKind::Cancellable)),
            TerminateReply::Now
        );
        assert_eq!(app.sent(), []);

        // Async `on_terminate` hook (#1831): `Later`, runs hook, then replies `true`.
        let (gate, app) = new_gate();
        let terminated = Rc::new(Cell::new(0_u32));
        let counter = Rc::clone(&terminated);
        let machine = App::new(Environment::new())
            .on_terminate(move || async move { counter.set(counter.get() + 1) })
            .into_parts()
            .into_termination()
            .start(
                &mut Environment::new(),
                AppKitTerminationHost(Rc::clone(&gate)),
            );
        assert_eq!(
            gate.should_terminate(|| machine.request(TerminationKind::Cancellable)),
            TerminateReply::Later
        );
        drain();
        assert_eq!(terminated.get(), 1);
        assert_eq!(app.sent(), [Sent::Reply(true)]);

        // Vetoed `on_quit_request`: `Later`, replies `false`, `on_terminate` does not run.
        let (gate, app) = new_gate();
        let terminated = Rc::new(Cell::new(0_u32));
        let counter = Rc::clone(&terminated);
        let machine = App::new(Environment::new())
            .on_quit_request(|| async { QuitReply::Cancel })
            .on_terminate(move || async move { counter.set(counter.get() + 1) })
            .into_parts()
            .into_termination()
            .start(
                &mut Environment::new(),
                AppKitTerminationHost(Rc::clone(&gate)),
            );
        assert_eq!(
            gate.should_terminate(|| machine.request(TerminationKind::Cancellable)),
            TerminateReply::Later
        );
        drain();
        assert_eq!(terminated.get(), 0);
        assert_eq!(app.sent(), [Sent::Reply(false)]);
    }
}
