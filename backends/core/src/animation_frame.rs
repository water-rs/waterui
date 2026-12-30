//! A view-scoped animation callback, independent of render submission.

use std::cell::{Cell, RefCell};
use std::time::Duration;

use nami::{Computed, Signal, signal::IntoSignal};
use waterui_core::{
    Environment,
    handler::{BoxedEventAction, EventHandler, ReportExtraction, boxed_event_handler},
    metadata::MetadataKey,
};

use crate::time::Instant;

/// The time of a window update, before the backend acquires a render target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnimationFrame {
    delta: Duration,
    presentation_time: Option<Instant>,
}

impl AnimationFrame {
    /// Time since the previous update. Zero on startup and after suspension.
    #[must_use]
    pub const fn delta(self) -> Duration {
        self.delta
    }

    /// The platform's predicted presentation instant, when available.
    /// Delivery does not imply that a frame was drawn or presented.
    #[must_use]
    pub const fn presentation_time(self) -> Option<Instant> {
        self.presentation_time
    }
}

/// Metadata for a view that observes its window's animation clock.
pub struct OnAnimationFrame {
    active: Computed<bool>,
    handler: RefCell<BoxedEventAction<AnimationFrame>>,
    previous: Cell<Option<Instant>>,
}

impl MetadataKey for OnAnimationFrame {}

impl std::fmt::Debug for OnAnimationFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnAnimationFrame")
            .field("previous", &self.previous)
            .finish_non_exhaustive()
    }
}

impl OnAnimationFrame {
    /// Registers an event handler with reactive demand.
    #[must_use]
    pub fn new<Args>(
        active: impl IntoSignal<bool>,
        handler: impl EventHandler<AnimationFrame, Args>,
    ) -> Self {
        Self {
            active: active.into_computed(),
            handler: RefCell::new(boxed_event_handler(handler)),
            previous: Cell::new(None),
        }
    }

    /// Demand to observe while the view is mounted and visible.
    #[must_use]
    pub const fn active(&self) -> &Computed<bool> {
        &self.active
    }

    /// Ends the current run when the view is hidden, detached or disabled.
    pub fn suspend(&self) {
        self.previous.set(None);
    }

    /// Delivers a clock sample to a visible view. Use the same clock axis
    /// throughout a run, including frames without a presentation estimate.
    pub fn tick(&self, at: Instant, presentation_time: Option<Instant>, env: &Environment) {
        if !self.active.snapshot() {
            self.suspend();
            return;
        }
        let delta = if let Some(previous) = self.previous.get() {
            if at <= previous {
                return;
            }
            at.duration_since(previous)
        } else {
            Duration::ZERO
        };
        self.previous.set(Some(at));
        let frame = AnimationFrame {
            delta,
            presentation_time,
        };
        let _ = (self.handler.borrow_mut())(frame, env).report_extraction();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nami::Binding;
    use std::rc::Rc;

    #[test]
    fn clock_coalesces_and_resets_across_disabled_and_hidden_intervals() {
        let active = Binding::bool(true);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let events = Rc::clone(&seen);
        let hook = OnAnimationFrame::new(active.clone(), move |frame: AnimationFrame| {
            events
                .borrow_mut()
                .push((frame.delta(), frame.presentation_time()));
        });
        let env = Environment::new();
        let start = Instant::now();
        let step = Duration::from_millis(17);
        let at = |n| start + step * n;
        hook.tick(start, Some(start), &env);
        hook.tick(start, Some(start), &env);
        hook.tick(at(3), Some(at(3)), &env);
        active.set(false);
        hook.tick(at(4), None, &env);
        active.set(true);
        hook.tick(at(12), None, &env);
        hook.suspend();
        hook.tick(at(20), Some(at(20)), &env);
        assert_eq!(
            *seen.borrow(),
            [
                (Duration::ZERO, Some(start)),
                (step * 3, Some(at(3))),
                (Duration::ZERO, None),
                (Duration::ZERO, Some(at(20))),
            ]
        );
    }
}
