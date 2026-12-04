//! The accessibility tree publish and action routing of an Apple view.
//!
//! One platform `SubclassingAdapter` (`accesskit_ios` on iOS, `accesskit_macos`
//! on macOS) per window serves the view's accessibility elements from the
//! renderer's tree. The adapter's handlers only stash: the initial tree is the
//! last published update, and an action joins a queue the next frame
//! transaction performs, so no handler enters the session while a transaction
//! runs. The module exists only under the `accessibility` feature.

#[cfg(feature = "accessibility")]
pub(super) use enabled::AccessibilityBridge;

#[cfg(feature = "accessibility")]
mod enabled {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    #[cfg(target_os = "ios")]
    use accesskit::DeactivationHandler;
    use accesskit::{ActionHandler, ActionRequest, ActivationHandler, TreeUpdate};
    #[cfg(target_os = "ios")]
    use accesskit_ios::SubclassingAdapter;
    #[cfg(target_os = "macos")]
    use accesskit_macos::SubclassingAdapter;
    use cocoa_ui::PlatformView;
    use waterui_core::Environment;

    use crate::platform::PlatformWindow;
    use crate::runner::window::RuntimeWindow;
    #[cfg(any(feature = "menu", feature = "color-picker"))]
    use crate::runner::window::runtime_window_origin;
    use crate::text::ParleyEngine;

    /// What the adapter's handlers share with the bridge.
    #[derive(Default)]
    struct Mailbox {
        /// The update last offered to the adapter, replayed to an assistive
        /// technology that attaches later.
        last: RefCell<Option<TreeUpdate>>,
        actions: RefCell<Vec<ActionRequest>>,
    }

    struct Activation {
        mailbox: Rc<Mailbox>,
        request_frame: Rc<dyn Fn()>,
        active: Option<Rc<Cell<bool>>>,
    }

    impl ActivationHandler for Activation {
        fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
            if let Some(active) = &self.active {
                active.set(true);
            }
            let cached = self.mailbox.last.borrow().clone();
            if cached.is_none() {
                // No frame has produced a tree yet: schedule one, whose
                // publish reaches the adapter as a full update.
                (self.request_frame)();
            }
            cached
        }
    }

    struct Actions {
        mailbox: Rc<Mailbox>,
        request_frame: Rc<dyn Fn()>,
    }

    impl ActionHandler for Actions {
        fn do_action(&mut self, request: ActionRequest) {
            self.mailbox.actions.borrow_mut().push(request);
            (self.request_frame)();
        }
    }

    #[cfg(target_os = "ios")]
    struct Deactivation;

    #[cfg(target_os = "ios")]
    impl DeactivationHandler for Deactivation {
        fn deactivate_accessibility(&mut self) {}
    }

    /// The window's adapter and the mailbox its handlers fill.
    pub(in crate::runner::apple) struct AccessibilityBridge {
        #[cfg(target_os = "ios")]
        adapter: SubclassingAdapter,
        #[cfg(target_os = "macos")]
        adapter: RefCell<SubclassingAdapter>,
        mailbox: Rc<Mailbox>,
    }

    impl AccessibilityBridge {
        /// Attaches an adapter to `view`; `request_frame` schedules the frame
        /// an attach or an action needs.
        ///
        /// Must run before the view is first shown.
        pub(in crate::runner::apple) fn new(
            view: &PlatformView,
            request_frame: &Rc<dyn Fn()>,
            active: Option<Rc<Cell<bool>>>,
        ) -> Self {
            let mailbox = Rc::new(Mailbox::default());
            let pointer = std::ptr::from_ref(view).cast_mut().cast();
            let activation = Activation {
                mailbox: Rc::clone(&mailbox),
                request_frame: Rc::clone(request_frame),
                active,
            };
            let actions = Actions {
                mailbox: Rc::clone(&mailbox),
                request_frame: Rc::clone(request_frame),
            };
            #[cfg(target_os = "ios")]
            // SAFETY: `pointer` names the live view the caller borrows, and
            // the adapter retains it.
            let adapter =
                unsafe { SubclassingAdapter::new(pointer, activation, actions, Deactivation) };
            #[cfg(target_os = "macos")]
            // SAFETY: `pointer` names the live view the caller borrows, and
            // the adapter retains it.
            let adapter =
                RefCell::new(unsafe { SubclassingAdapter::new(pointer, activation, actions) });
            Self { adapter, mailbox }
        }

        /// Updates the adapter's view focus state on macOS and raises any
        /// resulting accessibility focus events.
        #[cfg(target_os = "macos")]
        pub(in crate::runner::apple) fn update_focus_state(&self, focused: bool) {
            let events = self.adapter.borrow_mut().update_view_focus_state(focused);
            if let Some(events) = events {
                events.raise();
            }
        }

        /// Performs the actions assistive technologies queued since the last
        /// frame against the renderer, scheduling a frame for each one it
        /// handled.
        pub(in crate::runner::apple) fn perform_actions<P: PlatformWindow>(
            &self,
            runtime: &mut RuntimeWindow<P, ParleyEngine>,
            env: &Environment,
        ) {
            let queued = std::mem::take(&mut *self.mailbox.actions.borrow_mut());
            for request in queued {
                tracing::trace!(
                    target: "waterui::hydrolysis::a11y",
                    action = ?request.action,
                    node = ?request.target_node,
                    "accessibility action requested"
                );
                #[cfg(any(feature = "menu", feature = "color-picker"))]
                let env = &env.extending(runtime_window_origin(runtime));
                if runtime.renderer.handle_accessibility_action(request, env) {
                    runtime.request_refresh();
                    runtime.request_redraw();
                }
            }
        }

        /// Offers the renderer's latest tree update, if the frame produced
        /// one, to the adapter and raises the events it queues.
        pub(in crate::runner::apple) fn publish<P: PlatformWindow>(
            &self,
            runtime: &mut RuntimeWindow<P, ParleyEngine>,
        ) {
            let Some(update) = runtime.renderer.take_accessibility_tree_update() else {
                return;
            };
            self.mailbox.last.replace(Some(update.clone()));
            // The events are raised with no session state held by the
            // adapter, as its contract requires.
            #[cfg(target_os = "ios")]
            let events = self.adapter.update_if_active(|| update);
            #[cfg(target_os = "macos")]
            let events = self.adapter.borrow_mut().update_if_active(|| update);
            if let Some(events) = events {
                events.raise();
            }
        }
    }
}
