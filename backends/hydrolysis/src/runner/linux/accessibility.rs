//! AT-SPI accessibility publication for Linux windows.

use std::sync::{Arc, Mutex};

use accesskit::{ActionHandler, ActionRequest, ActivationHandler, DeactivationHandler, TreeUpdate};
use accesskit_unix::Adapter;
use waterui_core::Environment;

use super::window::FrameQueue;
use crate::platform::PlatformWindow;
use crate::runner::window::RuntimeWindow;
use crate::text::ParleyEngine;

#[derive(Clone)]
struct Handlers {
    queue: FrameQueue,
    window: u64,
    last: Arc<Mutex<Option<TreeUpdate>>>,
    actions: Arc<Mutex<Vec<ActionRequest>>>,
    activation: Arc<Mutex<Vec<bool>>>,
}

impl ActivationHandler for Handlers {
    fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
        self.activation
            .lock()
            .expect("accessibility activation queue poisoned")
            .push(true);
        self.queue.push(self.window);
        self.last
            .lock()
            .expect("accessibility tree cache poisoned")
            .clone()
    }
}

impl ActionHandler for Handlers {
    fn do_action(&mut self, request: ActionRequest) {
        self.actions
            .lock()
            .expect("accessibility action queue poisoned")
            .push(request);
        self.queue.push(self.window);
    }
}

impl DeactivationHandler for Handlers {
    fn deactivate_accessibility(&mut self) {
        self.activation
            .lock()
            .expect("accessibility activation queue poisoned")
            .push(false);
    }
}

/// One window's AT-SPI adapter and its thread-safe handler mailboxes.
pub struct LinuxAccessibility {
    adapter: Adapter,
    actions: Arc<Mutex<Vec<ActionRequest>>>,
    activation: Arc<Mutex<Vec<bool>>>,
    last: Arc<Mutex<Option<TreeUpdate>>>,
}

impl core::fmt::Debug for LinuxAccessibility {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LinuxAccessibility").finish_non_exhaustive()
    }
}

impl LinuxAccessibility {
    pub(crate) fn new(window: u64, initial: TreeUpdate, queue: FrameQueue) -> Self {
        let last = Arc::new(Mutex::new(Some(initial)));
        let actions = Arc::new(Mutex::new(Vec::new()));
        let activation = Arc::new(Mutex::new(Vec::new()));
        let handlers = Handlers {
            queue,
            window,
            last: Arc::clone(&last),
            actions: Arc::clone(&actions),
            activation: Arc::clone(&activation),
        };
        let adapter = Adapter::new(handlers.clone(), handlers.clone(), handlers);
        Self {
            adapter,
            actions,
            activation,
            last,
        }
    }

    /// Returns each activation-state transition an AT-SPI thread reported.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    pub(crate) fn take_activation_events(&mut self) -> Vec<bool> {
        std::mem::take(
            &mut *self
                .activation
                .lock()
                .expect("accessibility activation queue poisoned"),
        )
    }

    /// Performs queued accessibility actions inside the renderer's frame
    /// transaction.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    pub(in crate::runner) fn perform_actions<P: PlatformWindow>(
        &mut self,
        runtime: &mut RuntimeWindow<P, ParleyEngine>,
        env: &Environment,
    ) {
        let queued = std::mem::take(
            &mut *self
                .actions
                .lock()
                .expect("accessibility action queue poisoned"),
        );
        for request in queued {
            if runtime.renderer.handle_accessibility_action(request, env) {
                runtime.request_refresh();
                runtime.request_redraw();
            }
        }
    }

    /// Publishes the frame's accessibility tree update to AT-SPI.
    pub(in crate::runner) fn publish<P: PlatformWindow>(
        &mut self,
        runtime: &mut RuntimeWindow<P, ParleyEngine>,
    ) {
        let Some(update) = runtime.renderer.take_accessibility_tree_update() else {
            return;
        };
        *self.last.lock().expect("accessibility tree cache poisoned") = Some(update.clone());
        self.adapter.update_if_active(|| update);
    }

    /// Synchronizes AT-SPI window focus.
    pub(crate) fn update_window_focus_state(&mut self, focused: bool) {
        self.adapter.update_window_focus_state(focused);
    }
}
