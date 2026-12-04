//! Cooperative application termination.
//!
//! One [`Termination`] rides inside [`AppParts`](crate::app::AppParts) to the
//! runner that hosts the application. [`Termination::start`] wires it to the
//! runner's answer channel — a [`TerminationHost`] —, installs the [`Quit`]
//! service into the runner's environment, and hands back a
//! [`TerminationHandle`] every quit path reports through: a termination
//! signal, the last window closing, a window-system shutdown query, a
//! [`Quit`] request.
//!
//! The machine allows one termination in flight. A
//! [`Cancellable`](TerminationKind::Cancellable) request asks the
//! application's `on_quit_request` handler; [`QuitReply::Quit`] runs
//! `on_terminate` and then `host.terminate()`, [`QuitReply::Cancel`] reports
//! `host.refuse()`. A [`Required`](TerminationKind::Required) request skips
//! the question and runs `on_terminate`; arriving while the question is open
//! it supersedes it. A request arriving while another is already in flight is
//! dropped. With neither hook set, a request terminates immediately. The
//! hook futures run on the runner's local executor, so `start` belongs after
//! that executor exists.
//!
//! iOS, Android and web never call either hook — those platforms kill the
//! process without notice, so their runners never start the machine and no
//! [`Quit`] is installed there.

use alloc::boxed::Box;
use alloc::rc::{Rc, Weak};
use core::cell::RefCell;
use core::fmt;
use core::future::Future;
use core::pin::Pin;

use executor_core::AnyLocalExecutorTask;
#[cfg(feature = "menu")]
use waterui_controls::menu::{CommandExt as _, ResolvedCommand, Shortcut};
#[cfg(feature = "menu")]
use waterui_core::backend::ChildSlot;
use waterui_core::{Environment, extract::State as EnvState};

use crate::app::QuitReply;
use crate::task::spawn_local;

/// What kind of termination the platform is asking for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TerminationKind {
    /// The user or the system asked the application to quit, and the
    /// application may still say no — `on_quit_request` runs first.
    Cancellable,
    /// The process is ending on the system's terms — a termination signal,
    /// the last window closing under
    /// [`LastWindowPolicy::Quit`](crate::app::LastWindowPolicy), a session
    /// ending whatever the application answered — or by [`Quit::terminate`].
    /// The question is skipped; only `on_terminate` runs.
    Required,
}

/// How a runner hears the machine's decision.
///
/// `terminate` is called once termination proceeds — after `on_terminate`
/// finishes, or immediately when no hook stands in the way. `refuse` is
/// called when `on_quit_request` answers [`QuitReply::Cancel`], so the
/// runner can undo whatever it did to hold the quit open — a Windows
/// `ShutdownBlockReason`, a paused logout.
pub trait TerminationHost: 'static {
    /// The application is allowed to end: finish teardown.
    fn terminate(&self);
    /// The application declined to quit: release any shutdown veto.
    fn refuse(&self);
}

/// The runner's end of the machine. Cloning shares it, so every quit path —
/// a signal's event, a window subclass proc, the [`Quit`] installed in the
/// environment — reports into the same machine.
#[derive(Clone)]
pub struct TerminationHandle {
    inner: Rc<RefCell<Shared>>,
}

impl fmt::Debug for TerminationHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TerminationHandle")
            .field("state", &self.inner.borrow().state)
            .finish_non_exhaustive()
    }
}

impl TerminationHandle {
    /// Ask for termination.
    ///
    /// A `Cancellable` request while the machine is idle asks
    /// `on_quit_request`; the machine is `Asking` until the handler answers.
    /// A `Required` request while `Asking` supersedes the open question —
    /// its task is dropped, cancelling it — and termination proceeds. Any
    /// request while a termination is already in flight, and a repeated
    /// cancellable request while the question is open, is dropped.
    pub fn request(&self, kind: TerminationKind) {
        match self.step(kind) {
            Step::Ask(question) => self.ask(question),
            Step::Finish => self.finish(),
            Step::Ignore => {}
        }
    }

    /// Moves the machine for one request and decides what follows. No
    /// application code runs while the machine is borrowed: the question's
    /// future is built from the hook after the borrow ends, and a superseded
    /// question is cancelled after it ends too, so a hook — or a future's
    /// drop — may report into this handle itself. A hook that does so
    /// synchronously, with a `Required` request that moves the machine on,
    /// leaves its question stale: it is dropped unasked and the request is
    /// ignored.
    fn step(&self, kind: TerminationKind) -> Step {
        let (mut hook, env) = {
            let mut shared = self.inner.borrow_mut();
            match (shared.state, kind) {
                (State::Idle, TerminationKind::Cancellable) => {
                    let Some(hook) = shared.on_quit_request.take() else {
                        shared.state = State::Terminating;
                        return Step::Finish;
                    };
                    shared.state = State::Asking;
                    (hook, shared.env.clone())
                }
                (State::Idle, TerminationKind::Required) => {
                    shared.state = State::Terminating;
                    return Step::Finish;
                }
                (State::Asking, TerminationKind::Required) => {
                    shared.state = State::Terminating;
                    let superseded = shared.asking.take();
                    drop(shared);
                    // Dropping the task cancels the question's future.
                    drop(superseded);
                    return Step::Finish;
                }
                (State::Asking, TerminationKind::Cancellable) | (State::Terminating, _) => {
                    return Step::Ignore;
                }
            }
        };
        let question = hook(&env);
        let still_asking = {
            let mut shared = self.inner.borrow_mut();
            shared.on_quit_request = Some(hook);
            shared.state == State::Asking
        };
        if still_asking {
            Step::Ask(question)
        } else {
            // Dropped after the borrow ends: the future is application code.
            drop(question);
            Step::Ignore
        }
    }

    /// Whether the application declared either termination hook.
    ///
    /// A runner reads it to decide whether a system quit query is worth
    /// vetoing at all — `WM_QUERYENDSESSION` returns `TRUE` outright when
    /// no hook could refuse the shutdown anyway.
    #[must_use]
    pub fn has_hooks(&self) -> bool {
        self.inner.borrow().has_hooks
    }

    /// Runs the open question: the answer reaches [`answer`](Self::answer)
    /// through a local-executor task, kept in `Shared::asking` so a
    /// superseding `Required` request can cancel it.
    fn ask(&self, question: Question) {
        let inner = Rc::clone(&self.inner);
        let task = spawn_local(async move {
            let reply = question.await;
            Self { inner }.answer(reply);
        });
        self.inner.borrow_mut().asking = Some(task);
    }

    /// Applies the answered question. A late answer to a question a
    /// `Required` request already superseded is dropped.
    fn answer(&self, reply: QuitReply) {
        enum Next {
            Finish,
            Refuse(Rc<dyn TerminationHost>),
            Nothing,
        }
        let (asking, next) = {
            let mut shared = self.inner.borrow_mut();
            let asking = shared.asking.take();
            let next = match (shared.state, reply) {
                (State::Asking, QuitReply::Quit) => {
                    shared.state = State::Terminating;
                    Next::Finish
                }
                (State::Asking, QuitReply::Cancel) => {
                    shared.state = State::Idle;
                    Next::Refuse(Rc::clone(&shared.host))
                }
                _ => Next::Nothing,
            };
            (asking, next)
        };
        // The handle is this running task's own: detached, it finishes.
        if let Some(asking) = asking {
            asking.detach();
        }
        match next {
            Next::Finish => self.finish(),
            Next::Refuse(host) => host.refuse(),
            Next::Nothing => {}
        }
    }

    /// Runs `on_terminate` and then `host.terminate()`, or terminates
    /// immediately when no shutdown work was declared.
    fn finish(&self) {
        let (on_terminate, env, host) = {
            let mut shared = self.inner.borrow_mut();
            (
                shared.on_terminate.take(),
                shared.env.clone(),
                Rc::clone(&shared.host),
            )
        };
        match on_terminate {
            Some(hook) => {
                spawn_local(async move {
                    hook(&env).await;
                    host.terminate();
                })
                .detach();
            }
            None => host.terminate(),
        }
    }
}

/// The machine's one-at-a-time state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// No termination in flight; the next request starts one.
    Idle,
    /// `on_quit_request` is deciding a cancellable request.
    Asking,
    /// `on_terminate` is running, or `host.terminate()` was already
    /// reported and the runner is tearing down.
    Terminating,
}

/// What a single request decides to do next.
enum Step {
    /// Ask `on_quit_request`: the question its hook returned.
    Ask(Question),
    /// Go straight to `on_terminate`/`host.terminate()`.
    Finish,
    /// The request was redundant.
    Ignore,
}

/// The future an `on_quit_request` hook returns: the open question.
type Question = Pin<Box<dyn Future<Output = QuitReply>>>;

/// A quit-request hook erased together with the future it returns.
type QuitRequestHook = Box<dyn FnMut(&Environment) -> Question>;

/// A termination hook erased together with the future it returns.
type TerminateHook = Box<dyn FnOnce(&Environment) -> Pin<Box<dyn Future<Output = ()>>>>;

/// Everything `start` shares between the handle and the futures it drives.
struct Shared {
    state: State,
    /// Whether the application declared either hook — fixed at `start`.
    has_hooks: bool,
    /// The composition-root environment the hooks extract from.
    env: Environment,
    /// The runner's answer channel.
    host: Rc<dyn TerminationHost>,
    on_quit_request: Option<QuitRequestHook>,
    on_terminate: Option<TerminateHook>,
    /// The in-flight question's task, kept because dropping it cancels the
    /// future — how a `Required` request supersedes an open question.
    asking: Option<AnyLocalExecutorTask<()>>,
}

/// The application's termination hooks, carried to a runner inside
/// [`AppParts`](crate::app::AppParts) and started there.
///
/// Built by [`App::on_quit_request`](crate::app::App::on_quit_request) and
/// [`App::on_terminate`](crate::app::App::on_terminate); see the module
/// documentation for the machine it drives.
#[derive(Default)]
pub struct Termination {
    pub(crate) on_quit_request: Option<QuitRequestHook>,
    pub(crate) on_terminate: Option<TerminateHook>,
}

impl Termination {
    /// Hand the machine to a runner.
    ///
    /// `env` is the runner's composition-root environment — pass it fully
    /// assembled. `start` installs the [`Quit`] service into it, so the
    /// windows and the menu bar the runner builds from `env` afterwards can
    /// file quit requests, and the hooks' extractors read `env` as it stands
    /// then. `host` is the runner's answer channel. The returned handle is
    /// what every other quit path reports through. Requires the runner's
    /// local executor if a hook is set: their futures spawn on it.
    pub fn start(self, env: &mut Environment, host: impl TerminationHost) -> TerminationHandle {
        let has_hooks = self.on_quit_request.is_some() || self.on_terminate.is_some();
        let inner = Rc::new_cyclic(|machine| {
            env.insert(EnvState(Quit(machine.clone())));
            RefCell::new(Shared {
                state: State::Idle,
                has_hooks,
                env: env.clone(),
                host: Rc::new(host),
                on_quit_request: self.on_quit_request,
                on_terminate: self.on_terminate,
                asking: None,
            })
        });
        TerminationHandle { inner }
    }
}

impl fmt::Debug for Termination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Termination")
            .field("on_quit_request", &self.on_quit_request.is_some())
            .field("on_terminate", &self.on_terminate.is_some())
            .finish()
    }
}

/// Requests or forces application termination.
///
/// A runner that hosts a desktop application installs `Quit` into the
/// application environment when it starts the termination machine, so
/// anything that extracts from the environment — a handler's `Quit`
/// parameter, a menu command's action — can quit the application:
///
/// ```ignore
/// "Close Shop".action(|quit: Quit| quit.request())
/// ```
///
/// [`Quit::request`] files a [`Cancellable`](TerminationKind::Cancellable)
/// termination, so [`App::on_quit_request`](crate::app::App::on_quit_request)
/// still gets its say before `on_terminate` runs. [`Quit::terminate`] files a
/// [`Required`](TerminationKind::Required) termination that skips
/// `on_quit_request` (superseding an open question) and runs `on_terminate`,
/// for a confirmation dialog's destructive action. iOS, Android, web and the
/// headless hosts never install `Quit` — those hosts end the process on
/// their own terms — so extracting it there fails.
#[waterui_macros::state]
#[derive(Clone)]
pub struct Quit(Weak<RefCell<Shared>>);

impl fmt::Debug for Quit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Quit").finish_non_exhaustive()
    }
}

impl Quit {
    /// Files a cancellable termination request with the runner.
    ///
    /// # Contract
    ///
    /// A runner that has already dropped its termination machine — the
    /// application is gone, and nothing is left to quit — breaks the
    /// contract: a debug build panics, and a release build logs the error and
    /// ignores the request.
    pub fn request(&self) {
        self.send(TerminationKind::Cancellable, "Quit::request");
    }

    /// Terminates the application without asking [`App::on_quit_request`](crate::app::App::on_quit_request).
    ///
    /// Files a [`Required`](TerminationKind::Required) termination with the
    /// runner: any open `on_quit_request` question is superseded, `on_terminate`
    /// runs (when set), and the runner tears down. Use this from a
    /// confirmation dialog's destructive action after `on_quit_request` asked
    /// the user, where calling [`Quit::request`] would loop back into
    /// `on_quit_request`.
    ///
    /// # Contract
    ///
    /// A runner that has already dropped its termination machine — the
    /// application is gone, and nothing is left to quit — breaks the
    /// contract: a debug build panics, and a release build logs the error and
    /// ignores the request.
    pub fn terminate(&self) {
        self.send(TerminationKind::Required, "Quit::terminate");
    }

    fn send(&self, kind: TerminationKind, method: &str) {
        let Some(inner) = self.0.upgrade() else {
            waterui_core::contract_violation!(
                "{method} called after the runner's termination machine ended, so it is ignored"
            );
            return;
        };
        TerminationHandle { inner }.request(kind);
    }

    /// The command a declared `MenuItem::Quit` stands for — how a backend
    /// that draws it as an ordinary command row (a popup-menu row, a chord in
    /// its shortcut table, a native menu-bar item) builds that row: the
    /// platform's word for quitting, the quit chord (⌘Q on macOS, Ctrl+Q
    /// where the backend maps the command modifier to control) and an action
    /// that files a cancellable [`request`](Self::request), so
    /// [`App::on_quit_request`](crate::app::App::on_quit_request) still
    /// decides.
    ///
    /// A backend reaches it through `env.extract::<Quit>()`, which is absent when
    /// the host has no application quit — only a runner that starts the
    /// termination machine installs one — and the item is then omitted.
    #[doc(hidden)]
    #[must_use]
    #[cfg(feature = "menu")]
    pub fn command<S: ChildSlot>(&self, env: &Environment) -> ResolvedCommand<S> {
        let quit = self.clone();
        // "Exit" is the Windows menu convention; "Quit" is macOS's and what
        // Linux desktops (GTK/Qt) use.
        let label = if cfg!(target_os = "windows") {
            "Exit"
        } else {
            "Quit"
        };
        label
            .action(move || quit.request())
            .shortcut(Shortcut::new('q').command())
            .resolve::<S>(env)
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::String;
    use alloc::vec::Vec;

    #[cfg(feature = "menu")]
    use nami::Signal as _;

    use super::super::parked_executor::{drain, install as install_executor};
    use super::*;
    use crate::app::{App, AppMenuBar, QuitReply, Windows};

    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "termination machine ended"))]
    fn a_quit_request_after_the_machine_ended_is_ignored() {
        Quit(Weak::new()).request();
    }

    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "Quit::terminate"))]
    fn a_quit_terminate_after_the_machine_ended_is_ignored() {
        Quit(Weak::new()).terminate();
    }

    /// A `TerminationHost` that records the machine's decisions.
    #[derive(Clone, Default)]
    struct Log {
        calls: Rc<RefCell<Vec<String>>>,
    }

    impl Log {
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl TerminationHost for Log {
        fn terminate(&self) {
            self.calls.borrow_mut().push("terminate".into());
        }
        fn refuse(&self) {
            self.calls.borrow_mut().push("refuse".into());
        }
    }

    /// The app's end of the test: a `Termination` built through the real
    /// `App` hooks, started against `log`, and the environment it installed
    /// its `Quit` into.
    fn start<W: Windows, M: AppMenuBar>(
        app: App<W, M>,
        log: &Log,
    ) -> (TerminationHandle, Environment) {
        let mut env = Environment::new();
        let handle = app
            .into_parts()
            .into_termination()
            .start(&mut env, log.clone());
        (handle, env)
    }

    #[test]
    fn a_cancel_refuses_and_rearms_the_question() {
        install_executor();
        let log = Log::default();
        let app = App::new(Environment::new()).on_quit_request(|| async { QuitReply::Cancel });
        let (handle, env) = start(app, &log);

        handle.request(TerminationKind::Cancellable);
        drain();
        assert_eq!(log.calls(), ["refuse"]);

        // A refused quit leaves the machine idle: the next request asks
        // again — here filed through the `Quit` the machine installed.
        env.extract::<Quit>()
            .expect("start installs Quit into the runner's environment")
            .request();
        drain();
        assert_eq!(log.calls(), ["refuse", "refuse"]);
    }

    #[test]
    #[cfg(feature = "menu")]
    fn the_quit_command_files_a_cancellable_request() {
        use waterui_controls::NoopSlot;

        install_executor();
        let log = Log::default();
        let asked = log.clone();
        let app = App::new(Environment::new()).on_quit_request(move || {
            asked.calls.borrow_mut().push("asked".into());
            async { QuitReply::Cancel }
        });
        let (_handle, env) = start(app, &log);
        let command = env
            .extract::<Quit>()
            .expect("start installs Quit into the runner's environment")
            .command::<NoopSlot>(&env);

        let label = if cfg!(target_os = "windows") {
            "Exit"
        } else {
            "Quit"
        };
        assert_eq!(
            command.label().content().snapshot().to_plain().as_str(),
            label
        );
        assert_eq!(command.shortcut(), Some(&Shortcut::new('q').command()));

        command.action().run(&env);
        drain();
        // Only a cancellable request asks `on_quit_request`; a required one
        // would skip straight to terminating.
        assert_eq!(log.calls(), ["asked", "refuse"]);
    }

    #[test]
    fn a_quit_runs_on_terminate_then_terminates() {
        install_executor();
        let log = Log::default();
        let hook_log = log.clone();
        let app = App::new(Environment::new())
            .on_quit_request(|| async { QuitReply::Quit })
            .on_terminate(move || {
                let hook_log = hook_log.clone();
                async move {
                    hook_log.calls.borrow_mut().push("shutdown".into());
                }
            });
        let (handle, _) = start(app, &log);

        handle.request(TerminationKind::Cancellable);
        drain();
        assert_eq!(log.calls(), ["shutdown", "terminate"]);
    }

    #[test]
    fn a_required_request_skips_the_question() {
        install_executor();
        let log = Log::default();
        let asked = log.clone();
        let shutdown = log.clone();
        let app = App::new(Environment::new())
            .on_quit_request(move || {
                asked.calls.borrow_mut().push("asked".into());
                async { QuitReply::Cancel }
            })
            .on_terminate(move || {
                let shutdown = shutdown.clone();
                async move {
                    shutdown.calls.borrow_mut().push("shutdown".into());
                }
            });
        let (handle, _) = start(app, &log);

        handle.request(TerminationKind::Required);
        drain();
        assert_eq!(log.calls(), ["shutdown", "terminate"]);
    }

    #[test]
    fn a_required_request_supersedes_an_open_question() {
        install_executor();
        let log = Log::default();
        let asked = log.clone();
        let shutdown = log.clone();
        let app = App::new(Environment::new())
            .on_quit_request(move || {
                asked.calls.borrow_mut().push("asked".into());
                // The question stays open — its future never answers.
                core::future::pending::<QuitReply>()
            })
            .on_terminate(move || {
                let shutdown = shutdown.clone();
                async move {
                    shutdown.calls.borrow_mut().push("shutdown".into());
                }
            });
        let (handle, _) = start(app, &log);

        handle.request(TerminationKind::Cancellable);
        drain();
        assert_eq!(log.calls(), ["asked"]);

        // The required request cancels the in-flight question and proceeds.
        handle.request(TerminationKind::Required);
        drain();
        assert_eq!(log.calls(), ["asked", "shutdown", "terminate"]);
    }

    #[test]
    fn a_repeated_request_while_in_flight_is_dropped() {
        install_executor();
        let log = Log::default();
        let asked = log.clone();
        let app = App::new(Environment::new()).on_quit_request(move || {
            asked.calls.borrow_mut().push("asked".into());
            core::future::pending::<QuitReply>()
        });
        let (handle, _) = start(app, &log);

        handle.request(TerminationKind::Cancellable);
        handle.request(TerminationKind::Cancellable);
        drain();
        // The question was asked once, not twice.
        assert_eq!(log.calls(), ["asked"]);

        // Once terminating, further requests are dropped as well.
        handle.request(TerminationKind::Required);
        handle.request(TerminationKind::Required);
        handle.request(TerminationKind::Cancellable);
        drain();
        assert_eq!(log.calls(), ["asked", "terminate"]);
    }

    #[test]
    fn a_request_without_hooks_terminates_immediately() {
        install_executor();
        let log = Log::default();
        let app = App::new(Environment::new());
        let (handle, _) = start(app, &log);

        handle.request(TerminationKind::Cancellable);
        // Synchronous — nothing was parked on the executor at all.
        assert_eq!(log.calls(), ["terminate"]);
    }

    #[test]
    fn quit_terminate_skips_on_quit_request_and_runs_on_terminate() {
        install_executor();
        let log = Log::default();
        let asked = log.clone();
        let shutdown = log.clone();
        let app = App::new(Environment::new())
            .on_quit_request(move || {
                asked.calls.borrow_mut().push("asked".into());
                async { QuitReply::Cancel }
            })
            .on_terminate(move || {
                let shutdown = shutdown.clone();
                async move {
                    shutdown.calls.borrow_mut().push("shutdown".into());
                }
            });
        let (_handle, env) = start(app, &log);

        env.extract::<Quit>()
            .expect("start installs Quit into the runner's environment")
            .terminate();
        drain();
        assert_eq!(log.calls(), ["shutdown", "terminate"]);
    }

    #[test]
    fn quit_terminate_after_cancel_quits_without_reasking() {
        use core::cell::Cell;

        install_executor();
        let log = Log::default();
        let asked = log.clone();
        let shutdown = log.clone();
        let confirm = Rc::new(Cell::new(false));
        let confirm_hook = Rc::clone(&confirm);
        let app = App::new(Environment::new())
            .on_quit_request(move || {
                asked.calls.borrow_mut().push("asked".into());
                confirm_hook.set(true);
                async { QuitReply::Cancel }
            })
            .on_terminate(move || {
                let shutdown = shutdown.clone();
                async move {
                    shutdown.calls.borrow_mut().push("shutdown".into());
                }
            });
        let (_handle, env) = start(app, &log);
        let quit = env
            .extract::<Quit>()
            .expect("start installs Quit into the runner's environment");

        quit.request();
        drain();
        assert!(confirm.get());
        assert_eq!(log.calls(), ["asked", "refuse"]);

        // The confirmation dialog's destructive action calls `terminate()` and
        // must not re-enter `on_quit_request`.
        quit.terminate();
        drain();
        assert_eq!(log.calls(), ["asked", "refuse", "shutdown", "terminate"]);
    }

    #[test]
    fn quit_terminate_supersedes_an_open_question() {
        install_executor();
        let log = Log::default();
        let asked = log.clone();
        let shutdown = log.clone();
        let app = App::new(Environment::new())
            .on_quit_request(move || {
                asked.calls.borrow_mut().push("asked".into());
                core::future::pending::<QuitReply>()
            })
            .on_terminate(move || {
                let shutdown = shutdown.clone();
                async move {
                    shutdown.calls.borrow_mut().push("shutdown".into());
                }
            });
        let (_handle, env) = start(app, &log);
        let quit = env
            .extract::<Quit>()
            .expect("start installs Quit into the runner's environment");

        quit.request();
        drain();
        assert_eq!(log.calls(), ["asked"]);

        quit.terminate();
        drain();
        assert_eq!(log.calls(), ["asked", "shutdown", "terminate"]);
    }
}
