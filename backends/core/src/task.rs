//! Task utilities and runtime guardrails for async execution.
//!
//! # When the executors exist
//!
//! Each backend installs the thread-local executor inside its run loop at the
//! moment it mounts the app's view — after `main` has run and after stores and
//! the view tree have been constructed. [`spawn_local`] called earlier, while
//! the app or its stores are still being built, panics with "Local executor
//! not set". Run startup async work from a point that executes after mount:
//! `.task(..)` on a view, `.on_appear`, or a handler body.

pub use executor_core::spawn;
/// Spawns a future on the thread-local executor the backend installed.
///
/// The local executor exists from the moment the backend mounts the app's
/// view; it is not available while the app or its stores are still being
/// constructed (`fn main`, a `Store::new`), and calling this then panics with
/// "Local executor not set". Move startup async work into `.task(..)`,
/// `.on_appear`, or a handler body instead.
///
/// Unlike [`spawn`], the future does not need to be `Send`.
///
/// # Panics
///
/// Panics if the local executor has not been installed on this thread yet.
pub use executor_core::spawn_local;
pub use native_executor::sleep;

/// Yields once to the executor driving the current task.
///
/// The task is rescheduled behind the work already queued — the tasks a
/// lifecycle hook or a layout pass just spawned run before it resumes.
pub async fn yield_now() {
    let mut yielded = false;
    core::future::poll_fn(|cx| {
        if yielded {
            core::task::Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            core::task::Poll::Pending
        }
    })
    .await;
}

#[cfg(all(feature = "tokio", target_arch = "wasm32"))]
compile_error!(
    "the `tokio` feature is not supported on wasm32 targets; enable it only for native targets via `[target.'cfg(not(target_arch = \"wasm32\"))'.dependencies]`"
);

mod runtime_guard;
#[cfg(all(feature = "tokio", not(target_arch = "wasm32")))]
mod tokio_runtime;

pub use runtime_guard::{
    MainThreadStallProbeConfig, MonitoredLocalExecutor, RefreshRate, RuntimeProbe, TaskPollSample,
    monitored_local_executor, monitored_local_executor_with_config,
    monitored_local_executor_with_probes,
};
#[cfg(all(feature = "tokio", not(target_arch = "wasm32")))]
pub use tokio_runtime::{TokioRuntimeAlreadyInitialized, set_tokio_handle, tokio_handle};

/// Guard keeping the runtime context entered on a backend's main thread.
///
/// When the `tokio` feature is enabled, holding this guard keeps the active
/// Tokio runtime entered on the calling thread so both synchronous main-thread
/// callbacks and local async tasks can use Tokio APIs without re-entering on
/// every poll. When `tokio` is disabled, this guard is a zero-sized no-op.
#[derive(Debug)]
#[must_use = "dropping the guard exits the main-thread runtime context"]
pub struct MainThreadContextGuard {
    #[cfg(all(feature = "tokio", not(target_arch = "wasm32")))]
    _tokio: tokio_runtime::TokioThreadGuard,
}

/// Installs the process global executor if one has not been installed yet.
///
/// With the `tokio` feature enabled, this installs the active Tokio runtime
/// handle (creating the default multi-thread runtime if [`set_tokio_handle`]
/// was not called). Otherwise, it installs [`native_executor::NativeExecutor`].
pub fn init_global_executor() {
    #[cfg(all(feature = "tokio", not(target_arch = "wasm32")))]
    {
        let _ = executor_core::try_init_global_executor(
            tokio_runtime::TokioHandleExecutor::from_active_runtime(),
        );
    }
    #[cfg(not(all(feature = "tokio", not(target_arch = "wasm32"))))]
    {
        let _ = executor_core::try_init_global_executor(native_executor::NativeExecutor::new());
    }
}

/// Enters the runtime context on the calling main thread and returns a guard
/// that exits it when dropped.
#[cfg_attr(
    not(all(feature = "tokio", not(target_arch = "wasm32"))),
    expect(
        clippy::missing_const_for_fn,
        reason = "cannot be const when the `tokio` feature enters the Tokio runtime at run time"
    )
)]
pub fn enter_main_thread_context() -> MainThreadContextGuard {
    MainThreadContextGuard {
        #[cfg(all(feature = "tokio", not(target_arch = "wasm32")))]
        _tokio: tokio_runtime::TokioThreadGuard::enter(),
    }
}

/// Installs the global executor and enters the main-thread runtime context.
pub fn init_main_thread_runtime() -> MainThreadContextGuard {
    init_global_executor();
    enter_main_thread_context()
}
