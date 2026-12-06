//! Driving the main run loop from a synchronous session call.

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};
use std::time::Duration;

use cocoa_ui::objc2_core_foundation::{CFRunLoop, CFRunLoopRunResult, kCFRunLoopDefaultMode};

/// How long one run-loop turn may wait while a future is pending; the future
/// is polled again after every turn.
const TURN: f64 = 0.005;

/// Runs one turn of the main run loop for up to `seconds`, returning whether
/// it handled a source.
fn turn(seconds: f64) -> bool {
    // SAFETY: `kCFRunLoopDefaultMode` is a CoreFoundation constant.
    let mode = unsafe { kCFRunLoopDefaultMode };
    CFRunLoop::run_in_mode(mode, seconds, true) == CFRunLoopRunResult::HandledSource
}

/// Services every source the main run loop has ready — dispatched main-queue
/// work, timers that are due, posted events — without waiting for more.
pub(super) fn drain() {
    while turn(0.0) {}
}

/// Waits up to `timeout` for a source to fire, returning whether one did.
pub(super) fn wait(timeout: Duration) -> bool {
    turn(timeout.as_secs_f64())
}

/// Runs the main run loop until `future` completes, and returns its output.
pub(super) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        turn(TURN);
    }
}
