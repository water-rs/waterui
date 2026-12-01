//! Windows UI Automation publication and action routing for one Win32 window.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use accesskit::{ActionHandler, ActionRequest, ActivationHandler, TreeUpdate};
use accesskit_windows::Adapter;
use waterui_core::Environment;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::platform::PlatformWindow;
use crate::runner::window::{RuntimeWindow, runtime_window_origin};
use crate::text::ParleyEngine;

#[derive(Default)]
struct Mailbox {
    last: Mutex<Option<TreeUpdate>>,
    actions: Mutex<Vec<ActionRequest>>,
}

fn post_redraw(hwnd: usize) {
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    let _ = unsafe {
        PostMessageW(
            Some(super::hwnd_from_usize(hwnd)),
            super::WM_APP_WINDOW_REDRAW,
            super::wparam(0),
            super::lparam(0),
        )
    };
}

struct Activation {
    mailbox: Arc<Mailbox>,
    hwnd: usize,
    active: Option<Rc<Cell<bool>>>,
}

impl ActivationHandler for Activation {
    fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
        if let Some(active) = &self.active {
            active.set(true);
        }
        let cached = self
            .mailbox
            .last
            .lock()
            .expect("hydrolysis Win32 accessibility tree mailbox poisoned")
            .clone();
        if cached.is_none() {
            post_redraw(self.hwnd);
        }
        cached
    }
}

struct Actions {
    mailbox: Arc<Mailbox>,
    hwnd: usize,
}

impl ActionHandler for Actions {
    fn do_action(&mut self, request: ActionRequest) {
        self.mailbox
            .actions
            .lock()
            .expect("hydrolysis Win32 accessibility action mailbox poisoned")
            .push(request);
        post_redraw(self.hwnd);
    }
}

/// The window's adapter and the cross-thread mailbox its handlers fill.
pub(super) struct AccessibilityBridge {
    adapter: RefCell<Adapter>,
    mailbox: Arc<Mailbox>,
    activation: RefCell<Activation>,
}

impl AccessibilityBridge {
    /// Attaches UI Automation to `hwnd`. `WM_GETOBJECT` is answered through
    /// [`Self::handle_wm_getobject`] by the window procedure itself.
    pub(super) fn new(hwnd: HWND, focused: bool, active: Option<Rc<Cell<bool>>>) -> Rc<Self> {
        let mailbox = Arc::new(Mailbox::default());
        let key = hwnd.0 as usize;
        let actions = Actions {
            mailbox: Arc::clone(&mailbox),
            hwnd: key,
        };
        let activation = Activation {
            mailbox: Arc::clone(&mailbox),
            hwnd: key,
            active,
        };
        Rc::new(Self {
            adapter: RefCell::new(Adapter::new(hwnd, focused, actions)),
            mailbox,
            activation: RefCell::new(activation),
        })
    }

    /// Answers the window's `WM_GETOBJECT`; `None` means the object id belongs
    /// to `DefWindowProcW`.
    pub(super) fn handle_wm_getobject(&self, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let result = self.adapter.borrow_mut().handle_wm_getobject(
            wparam,
            lparam,
            &mut *self.activation.borrow_mut(),
        )?;
        Some(result.into())
    }

    /// Performs actions queued by assistive technologies since the last frame.
    pub(super) fn perform_actions<P: PlatformWindow>(
        &self,
        runtime: &mut RuntimeWindow<P, ParleyEngine>,
        env: &Environment,
    ) {
        let queued = std::mem::take(
            &mut *self
                .mailbox
                .actions
                .lock()
                .expect("hydrolysis Win32 accessibility action mailbox poisoned"),
        );
        for request in queued {
            #[cfg(any(feature = "menu", feature = "color-picker"))]
            let env = &env.extending(runtime_window_origin(runtime));
            if runtime.renderer.handle_accessibility_action(request, env) {
                runtime.request_refresh();
                runtime.request_redraw();
            }
        }
    }

    /// Publishes the renderer's latest tree update and raises its events.
    pub(super) fn publish<P: PlatformWindow>(&self, runtime: &mut RuntimeWindow<P, ParleyEngine>) {
        let Some(update) = runtime.renderer.take_accessibility_tree_update() else {
            return;
        };
        self.mailbox
            .last
            .lock()
            .expect("hydrolysis Win32 accessibility tree mailbox poisoned")
            .replace(update.clone());
        if let Some(events) = self.adapter.borrow_mut().update_if_active(|| update) {
            events.raise();
        }
    }
}
