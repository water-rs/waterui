//! Tokio runtime integration for [`crate::task`].
//!
//! When the `tokio` feature is enabled on non-`wasm32` targets, `WaterUI`
//! installs a Tokio runtime as the process global executor and enters its
//! context on each backend's main thread for the lifetime of the runner.

use alloc::boxed::Box;
use core::cell::RefCell;
use core::fmt;
use core::future::Future;
use core::marker::PhantomData;
use core::pin::Pin;
use core::task::{Context, Poll};
use std::sync::OnceLock;

use executor_core::{Executor, Task};

/// Error returned by [`set_tokio_handle`] when a Tokio runtime or handle has
/// already been initialized for this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokioRuntimeAlreadyInitialized;

impl fmt::Display for TokioRuntimeAlreadyInitialized {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a Tokio runtime or handle has already been initialized for WaterUI")
    }
}

impl std::error::Error for TokioRuntimeAlreadyInitialized {}

enum TokioRuntimeState {
    Owned(tokio::runtime::Runtime),
    External(tokio::runtime::Handle),
}

impl TokioRuntimeState {
    fn handle(&self) -> &tokio::runtime::Handle {
        match self {
            Self::Owned(runtime) => runtime.handle(),
            Self::External(handle) => handle,
        }
    }
}

static TOKIO_RUNTIME: OnceLock<TokioRuntimeState> = OnceLock::new();

/// Installs a caller-owned Tokio runtime [`Handle`](tokio::runtime::Handle) for
/// `WaterUI` to use as its global executor and main-thread context.
///
/// Call this before launching a `WaterUI` backend if your application builds
/// its own Tokio runtime. Otherwise, `WaterUI` creates a default multi-thread
/// Tokio runtime with I/O and timer drivers enabled on first use.
///
/// # Errors
///
/// Returns [`TokioRuntimeAlreadyInitialized`] if a Tokio runtime or handle was
/// already installed or lazily created.
pub fn set_tokio_handle(
    handle: tokio::runtime::Handle,
) -> Result<(), TokioRuntimeAlreadyInitialized> {
    TOKIO_RUNTIME
        .set(TokioRuntimeState::External(handle))
        .map_err(|_| TokioRuntimeAlreadyInitialized)
}

/// Returns the active Tokio runtime [`Handle`](tokio::runtime::Handle).
///
/// If no handle was installed with [`set_tokio_handle`], this lazily creates
/// the default multi-thread Tokio runtime with I/O and timer drivers enabled.
///
/// # Panics
///
/// Panics if constructing the default Tokio runtime fails.
#[must_use]
pub fn tokio_handle() -> &'static tokio::runtime::Handle {
    TOKIO_RUNTIME
        .get_or_init(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("failed to build default Tokio runtime for WaterUI");
            TokioRuntimeState::Owned(runtime)
        })
        .handle()
}

/// Global [`Executor`] backed by a Tokio [`Handle`](tokio::runtime::Handle).
#[derive(Debug, Clone)]
pub(super) struct TokioHandleExecutor(tokio::runtime::Handle);

impl TokioHandleExecutor {
    pub(super) fn from_active_runtime() -> Self {
        Self(tokio_handle().clone())
    }
}

impl Executor for TokioHandleExecutor {
    type Task<T: Send + 'static> = TokioTask<T>;

    fn spawn<Fut>(&self, fut: Fut) -> Self::Task<Fut::Output>
    where
        Fut: Future<Output: Send> + Send + 'static,
    {
        TokioTask {
            handle: self.0.spawn(fut),
        }
    }
}

/// Task wrapper around [`tokio::task::JoinHandle`] implementing [`Task`].
pub(super) struct TokioTask<T> {
    handle: tokio::task::JoinHandle<T>,
}

impl<T> fmt::Debug for TokioTask<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokioTask").finish_non_exhaustive()
    }
}

impl<T: Send + 'static> Future for TokioTask<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match Pin::new(&mut self.handle).poll(cx) {
            Poll::Ready(Ok(value)) => Poll::Ready(value),
            Poll::Ready(Err(error)) => {
                if error.is_panic() {
                    std::panic::resume_unwind(error.into_panic());
                }
                std::panic::panic_any("Task was cancelled");
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T: Send + 'static> Task<T> for TokioTask<T> {
    fn poll_result(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<T, Box<dyn core::any::Any + Send>>> {
        match Pin::new(&mut self.handle).poll(cx) {
            Poll::Ready(Ok(value)) => Poll::Ready(Ok(value)),
            Poll::Ready(Err(error)) => {
                let payload: Box<dyn core::any::Any + Send> = if error.is_panic() {
                    error.into_panic()
                } else {
                    Box::new("Task was cancelled")
                };
                Poll::Ready(Err(payload))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T> Drop for TokioTask<T> {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

struct ThreadEnterSlot {
    depth: usize,
    guard: Option<tokio::runtime::EnterGuard<'static>>,
}

thread_local! {
    // Ref-count the single `EnterGuard` per thread so overlapping hosts on the
    // same thread (such as sequential/nested headless test runtimes) can drop
    // their guards in any order without tripping Tokio's strict LIFO check.
    static THREAD_ENTER_SLOT: RefCell<ThreadEnterSlot> = const {
        RefCell::new(ThreadEnterSlot {
            depth: 0,
            guard: None,
        })
    };
}

/// Keeps the active Tokio runtime context entered on the current thread until
/// dropped.
pub(super) struct TokioThreadGuard {
    _not_send: PhantomData<*const ()>,
}

impl TokioThreadGuard {
    pub(super) fn enter() -> Self {
        let handle = tokio_handle();
        THREAD_ENTER_SLOT.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.depth == 0 {
                slot.guard = Some(handle.enter());
            }
            slot.depth += 1;
        });
        Self {
            _not_send: PhantomData,
        }
    }
}

impl Drop for TokioThreadGuard {
    fn drop(&mut self) {
        let _ = THREAD_ENTER_SLOT.try_with(|slot| {
            let mut slot = slot.borrow_mut();
            slot.depth = slot.depth.saturating_sub(1);
            if slot.depth == 0 {
                slot.guard = None;
            }
        });
    }
}

impl fmt::Debug for TokioThreadGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokioThreadGuard").finish_non_exhaustive()
    }
}
