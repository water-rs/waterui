//! The `AppKit` host: Hydrolysis desktop windows on macOS via `cocoa-ui`.
//!
//! [`run`] installs tracing, executors, and the inspector, builds the
//! application environment and shared [`DesktopState`], installs the standard
//! macOS menu bar and `AppKit` termination gate (#1831), and runs
//! `NSApplication::run`. Each window owns a `cocoa-ui` [`Window`] +
//! [`InputView`] + [`FrameClock`] driving [`run_frame_transaction`].
//!
//! [`Window`]: cocoa_ui::appkit::Window
//! [`InputView`]: cocoa_ui::appkit::input_view::InputView
//! [`FrameClock`]: cocoa_ui::display_link::FrameClock

mod menu;
mod placement;
mod termination;
mod window;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use cocoa_ui::MainThreadMarker;
use cocoa_ui::appkit::{ActivationPolicy, Application, ApplicationHandlers, TerminateReply};
use cocoa_ui::locale::observe_changes as observe_locale_changes;
use cocoa_ui::main_queue::{MainQueueWake, enqueue_local};
use cocoa_ui::notification::{NotificationName, NotificationObserver, observe};
use cocoa_ui::objc2_app_kit::NSApplicationDidResignActiveNotification;
use cocoa_ui::reduce_motion::{
    observe_changes as observe_reduce_motion_changes, system_reduce_motion,
};
use nami::{Binding, Signal as _};
use waterui_backend_core::app::{App, AppMenuBar, Windows};
use waterui_backend_core::window::{Activation, Monitor, MonitorSelector, WindowState};
use waterui_core::Environment;
use waterui_locale::regional::refresh_system_locale;
use waterui_structural_transition::ReduceMotion;

use super::{AppleExecutor, framework_scheme};
use crate::platform::{EngineGpuContext, PlatformWindow as _};
#[cfg(any(feature = "menu", feature = "color-picker"))]
use crate::renderer::HydrolysisWindowOrigin;
use crate::runner::desktop::{
    AssembledDesktop, DeclaredWindowId, DesktopAssembly, DesktopHost, DesktopSignals, DesktopState,
    prepare_desktop_environment, should_activate_at_launch,
};
#[cfg(not(hydrolysis_inspector))]
use crate::runner::init_global_executor;
#[cfg(hydrolysis_inspector)]
use crate::runner::init_main_thread_executors;
use crate::runner::termination::TerminationSignals;
#[cfg(any(feature = "menu", feature = "color-picker"))]
use crate::runner::window::runtime_window_origin;
use crate::runner::window::{
    FrameHost, FrameTransaction, RootWindow, RootWindows, RuntimeWindow, WindowFrame,
    handle_input_events_with, render_window, reports_ui_idle, run_frame_transaction,
};
use crate::text::ParleyEngine;
use termination::{AppKitTerminationHost, QuitGate};
use window::{AppKitHostWindow, WindowCallbacks};

/// Per-host state held alongside [`DesktopState`] inside [`AppKitController`].
struct AppKitHostState {
    mtm: MainThreadMarker,
    executor: AppleExecutor,
    gpu: Option<EngineGpuContext>,
    next_window_id: u64,
    presented_once: HashMap<u64, bool>,
    ready_logged: HashMap<u64, bool>,
    controller: Weak<AppKitController>,
}

/// Adapts [`AppKitHostState`] to [`DesktopHost`] for one mutable borrow.
struct AppKitHost<'a> {
    state: &'a mut AppKitHostState,
}

fn make_window_callbacks(
    mtm: MainThreadMarker,
    controller_weak: &Weak<AppKitController>,
    id: u64,
) -> WindowCallbacks {
    let notify = |action: fn(&AppKitController, u64)| -> Rc<dyn Fn()> {
        let controller = controller_weak.clone();
        Rc::new(move || {
            let controller = controller.clone();
            enqueue_local(mtm, move |_| {
                if let Some(controller) = controller.upgrade() {
                    action(&controller, id);
                }
            });
        })
    };
    let on_platform_state = || -> Rc<dyn Fn(WindowState)> {
        let controller = controller_weak.clone();
        Rc::new(move |state| {
            let controller = controller.clone();
            enqueue_local(mtm, move |_| {
                if let Some(controller) = controller.upgrade() {
                    controller.on_window_platform_state(id, state);
                }
            });
        })
    };
    WindowCallbacks {
        focus_changed: {
            let controller = controller_weak.clone();
            Rc::new(move |focused| {
                let controller = controller.clone();
                enqueue_local(mtm, move |_| {
                    if let Some(controller) = controller.upgrade() {
                        controller.on_window_focus_changed(id, focused);
                    }
                });
            })
        },
        occlusion_changed: notify(AppKitController::on_window_occlusion_changed),
        pointer_press: notify(AppKitController::on_window_pointer_press),
        pointer_move: notify(AppKitController::on_window_pointer_move),
        close_requested: notify(AppKitController::tick_window),
        zoom_changed: on_platform_state(),
        state_changed: on_platform_state(),
    }
}

impl DesktopHost for AppKitHost<'_> {
    type WindowId = u64;
    type PlatformWindow = AppKitHostWindow;

    fn before_mount(&mut self, _env: &Environment) -> bool {
        self.state.gpu.is_some()
    }

    fn resolve_placement_monitor(
        &self,
        selector: MonitorSelector,
        focused_window: Option<Self::WindowId>,
        _last_pointer_window: Option<Self::WindowId>,
        windows: &HashMap<Self::WindowId, RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) -> Option<Monitor> {
        let focused_screen_id = focused_window
            .and_then(|id| windows.get(&id))
            .and_then(|runtime| runtime.platform.current_screen_id());
        placement::resolve_placement_monitor(self.state.mtm, selector, focused_screen_id)
    }

    fn create_platform_window(
        &mut self,
        window: &RootWindow<ParleyEngine>,
        env: &Environment,
        activates: bool,
        _theme: &Rc<dyn crate::theme::WidgetTheme>,
    ) -> Option<(Self::WindowId, Self::PlatformWindow)> {
        let gpu = self.state.gpu.clone()?;
        let id = self.state.next_window_id;
        self.state.next_window_id += 1;

        #[cfg(feature = "accessibility")]
        let accessibility_active = self
            .state
            .controller
            .upgrade()
            .map(|controller| Rc::clone(controller.accessibility_active()))
            .expect("controller outlives window creation");

        let callbacks = make_window_callbacks(self.state.mtm, &self.state.controller, id);
        let platform = AppKitHostWindow::create(
            self.state.mtm,
            gpu,
            window,
            env,
            activates,
            self.state.executor.poster(),
            #[cfg(feature = "accessibility")]
            accessibility_active,
            &callbacks,
        );
        self.state.presented_once.insert(id, false);
        self.state.ready_logged.insert(id, false);
        Some((id, platform))
    }

    fn window_env(&self, platform: &Self::PlatformWindow, base: &Environment) -> Environment {
        platform.window_env(base)
    }

    fn renderer_window_id(&self, id: Self::WindowId) -> crate::renderer::WindowId {
        crate::renderer::WindowId::Runner(id)
    }

    #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
    fn host_window_id(&self, id: crate::renderer::WindowId) -> Option<Self::WindowId> {
        #[cfg(feature = "menu")]
        {
            id.as_runner()
        }
        #[cfg(not(feature = "menu"))]
        {
            let _ = id;
            None
        }
    }

    fn finish_window_mount(
        &mut self,
        id: Self::WindowId,
        runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
        activates: bool,
        activation: Activation,
    ) {
        let controller = self.state.controller.clone();
        let tick: Rc<dyn Fn()> = Rc::new(move || {
            if let Some(controller) = controller.upgrade() {
                controller.tick_window(id);
            }
        });
        if runtime.window.state().snapshot() != WindowState::Closed {
            runtime.platform.show_at_mount(activates, activation, tick);
        }
        let occluded = runtime.platform.is_occluded();
        runtime.set_hidden(occluded);
        runtime
            .platform
            .shared()
            .transaction()
            .sync_occlusion(occluded);
    }

    #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
    fn request_window_close(
        &mut self,
        runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
    ) {
        runtime
            .platform
            .shared()
            .push_event(crate::platform::InputEvent::CloseRequested);
    }

    fn focus_window(
        &mut self,
        _id: Self::WindowId,
        runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
    ) {
        runtime.platform.focus();
    }

    #[cfg(any(feature = "menu", feature = "color-picker"))]
    fn window_origin(
        &self,
        runtime: &RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
    ) -> HydrolysisWindowOrigin {
        runtime
            .platform
            .screen_origin()
            .unwrap_or_else(|| runtime_window_origin(runtime))
    }

    fn on_window_removing(
        &mut self,
        id: Self::WindowId,
        _runtime: Option<&RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) {
        self.state.presented_once.remove(&id);
        self.state.ready_logged.remove(&id);
    }

    fn on_windows_changed(
        &mut self,
        _windows: &HashMap<Self::WindowId, RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) {
    }
}

/// Shared mutable core owned by [`AppKitController`].
struct ControllerState {
    desktop: DesktopState<u64, AppKitHostWindow>,
    host: AppKitHostState,
}

/// Process-wide `AppKit` desktop controller.
struct AppKitController {
    mtm: MainThreadMarker,
    application: Application,
    activate_at_launch: bool,
    gate: Rc<QuitGate<Application>>,
    #[cfg(feature = "accessibility")]
    accessibility_active: Rc<Cell<bool>>,
    state: RefCell<ControllerState>,
    terminating: Cell<bool>,
}

impl AppKitController {
    #[cfg(feature = "accessibility")]
    const fn accessibility_active(&self) -> &Rc<Cell<bool>> {
        &self.accessibility_active
    }

    fn did_finish_launching(&self) {
        let gpu = pollster::block_on(EngineGpuContext::request("hydrolysis appkit"))
            .unwrap_or_else(|error| crate::runner::exit_without_gpu(error));
        {
            let mut state = self.state.borrow_mut();
            let ControllerState { desktop, host } = &mut *state;
            host.gpu = Some(gpu);
            let mut adapter = AppKitHost { state: host };
            desktop.mount_pending_windows(&mut adapter);
            desktop.sync_app_phase();
            desktop.exit_if_last_window_closed();
        }
        if self.activate_at_launch {
            self.application.activate();
        }
    }

    fn should_terminate(&self) -> TerminateReply {
        let state = self.state.borrow();
        self.gate
            .should_terminate(|| state.desktop.request_cancellable_termination())
    }

    fn on_last_window_closed(&self) {
        if self.terminating.get() {
            return;
        }
        let state = self.state.borrow();
        state.desktop.exit_if_last_window_closed();
    }

    fn will_terminate(&self) {
        self.terminating.set(true);
        let mut state = self.state.borrow_mut();
        for runtime in state.desktop.windows_mut().values_mut() {
            runtime.platform.teardown();
        }
        state.desktop.windows_mut().clear();
        waterui_locale::shutdown_current_thread_runtime_locale_state();
        state.host.executor.drain();
    }

    fn mount_pending_windows(&self) {
        if self.terminating.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, host } = &mut *state;
        let mut adapter = AppKitHost { state: host };
        desktop.mount_pending_windows(&mut adapter);
    }

    fn reconcile_declared_window(&self, id: DeclaredWindowId) {
        if self.terminating.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, host } = &mut *state;
        let mut adapter = AppKitHost { state: host };
        desktop.reconcile_declared_window(&mut adapter, id);
    }

    #[cfg(feature = "menu")]
    fn close_window(&self, source: crate::renderer::WindowId) {
        if self.terminating.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, host } = &mut *state;
        let mut adapter = AppKitHost { state: host };
        desktop.close_window(&mut adapter, source);
    }

    fn request_required_termination(&self) {
        let state = self.state.borrow();
        state.desktop.request_required_termination();
    }

    fn dismiss_all_popups(&self) {
        if self.terminating.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, host } = &mut *state;
        if !desktop.has_open_popups() {
            return;
        }
        desktop.dismiss_all_popups();
        let mut adapter = AppKitHost { state: host };
        desktop.remove_closed_windows(&mut adapter);
    }

    fn on_window_focus_changed(&self, id: u64, focused: bool) {
        if self.terminating.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        state.desktop.note_window_focus(id, focused);
        #[cfg(feature = "accessibility")]
        if let Some(runtime) = state.desktop.windows().get(&id) {
            runtime.platform.accessibility().update_focus_state(focused);
        }
        state.desktop.sync_app_phase();
    }

    fn on_window_occlusion_changed(&self, id: u64) {
        if self.terminating.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        if let Some(runtime) = state.desktop.windows_mut().get_mut(&id) {
            let occluded = runtime.platform.is_occluded();
            runtime
                .platform
                .shared()
                .transaction()
                .sync_occlusion(occluded);
            runtime.sync_occlusion_and_post_restore();
        }
        state.desktop.sync_app_phase();
    }

    fn on_window_pointer_press(&self, id: u64) {
        if self.terminating.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, host } = &mut *state;
        desktop.note_pointer_window(id);
        if !desktop.is_popup(id) && desktop.has_open_popups() {
            desktop.dismiss_all_popups();
            let mut adapter = AppKitHost { state: host };
            desktop.remove_closed_windows(&mut adapter);
        }
    }

    fn on_window_pointer_move(&self, id: u64) {
        if self.terminating.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        state.desktop.note_pointer_window(id);
    }

    fn on_window_platform_state(&self, id: u64, target: WindowState) {
        if self.terminating.get() {
            return;
        }
        let state = self.state.borrow();
        if let Some(runtime) = state.desktop.windows().get(&id) {
            runtime.write_window_state_from_platform(target);
        }
    }

    /// Runs one `run_frame_transaction` for window `id` on its `FrameClock`
    /// tick, then reconciles pending windows, cross-window rebuilds, and
    /// closures.
    fn tick_window(&self, id: u64) {
        if self.terminating.get() {
            return;
        }
        let (outcome, shared, failed_error) = {
            let Ok(mut state) = self.state.try_borrow_mut() else {
                // Re-entrant tick while desktop state is borrowed (for example
                // during synchronous window creation): reschedule on next turn.
                let mtm = self.mtm;
                let controller = self
                    .state
                    .try_borrow()
                    .ok()
                    .and_then(|s| s.host.controller.upgrade());
                if let Some(controller) = controller {
                    enqueue_local(mtm, move |_| controller.tick_window(id));
                }
                return;
            };
            let ControllerState { desktop, host } = &mut *state;
            let base_env = desktop.env().clone();
            let Some(runtime) = desktop.windows_mut().get_mut(&id) else {
                return;
            };
            let window_env = runtime.platform.window_env(&base_env);
            let shared = Rc::clone(runtime.platform.shared());
            let presented_once = host.presented_once.get(&id).copied().unwrap_or(false);
            let ready_logged = host.ready_logged.get(&id).copied().unwrap_or(false);
            let mut frame_host = AppKitFrameHost {
                runtime,
                env: window_env,
                executor: host.executor.clone(),
                presented_once,
                ready_logged,
                failed: None,
            };
            let outcome = run_frame_transaction(&mut frame_host, None);
            let failed_error = frame_host.failed;
            host.presented_once.insert(id, frame_host.presented_once);
            host.ready_logged.insert(id, frame_host.ready_logged);
            (outcome, shared, failed_error)
        };

        shared.frame_done(&outcome);

        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, host } = &mut *state;
        if let Some(error) = failed_error {
            if let Some(runtime) = desktop.windows_mut().get_mut(&id) {
                runtime.platform.teardown();
            }
            let mut adapter = AppKitHost { state: host };
            desktop.end_failed_window(&mut adapter, id, error);
            return;
        }

        desktop.flush_cross_window_rebuild_requests();
        let mut adapter = AppKitHost { state: host };
        if outcome.should_close {
            if let Some(runtime) = desktop.windows_mut().get_mut(&id) {
                runtime.platform.teardown();
            }
            desktop.reap_closed_window(&mut adapter, id);
        }
        if desktop.has_pending_windows() {
            desktop.mount_pending_windows(&mut adapter);
        }
        desktop.remove_closed_windows(&mut adapter);
    }
}

/// Adapts one mounted `AppKit` window into [`FrameHost`] for
/// [`run_frame_transaction`].
struct AppKitFrameHost<'a> {
    runtime: &'a mut RuntimeWindow<AppKitHostWindow, ParleyEngine>,
    env: Environment,
    executor: AppleExecutor,
    presented_once: bool,
    ready_logged: bool,
    failed: Option<crate::renderer::FrameError>,
}

impl FrameHost for AppKitFrameHost<'_> {
    type Platform = AppKitHostWindow;
    type Engine = ParleyEngine;

    fn parts(
        &mut self,
    ) -> (
        &mut RuntimeWindow<AppKitHostWindow, ParleyEngine>,
        &Environment,
    ) {
        (self.runtime, &self.env)
    }

    fn frame_transaction(&self) -> &FrameTransaction {
        self.runtime.platform.shared().transaction()
    }

    fn drain_executor(&self) {
        self.executor.drain();
    }

    fn before_input(&mut self) {
        self.runtime.platform.begin_frame(&self.env);
        self.runtime.sync_occlusion_and_post_restore();
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        self.runtime
            .platform
            .ime()
            .flush(&mut self.runtime.renderer);
        #[cfg(feature = "accessibility")]
        {
            let bridge = Rc::clone(self.runtime.platform.accessibility());
            bridge.perform_actions(self.runtime, &self.env);
        }
    }

    fn dispatch_input(&mut self) -> bool {
        handle_input_events_with(self.runtime, &self.env, |runtime, env| {
            #[cfg(any(feature = "menu", feature = "color-picker"))]
            {
                let origin = runtime
                    .platform
                    .screen_origin()
                    .unwrap_or_else(|| runtime_window_origin(runtime));
                env.extending(origin)
            }
            #[cfg(not(any(feature = "menu", feature = "color-picker")))]
            {
                let _ = runtime;
                env.clone()
            }
        })
    }

    fn rendering_ended(&self) -> bool {
        self.failed.is_some()
    }

    fn should_close(&self) -> bool {
        self.runtime.window.state().snapshot() == WindowState::Closed
    }

    fn presentation_attached(&self) -> bool {
        self.runtime.platform.presentation_attached()
    }

    fn take_redraw_pending(platform: &AppKitHostWindow) -> bool {
        platform.shared().take_redraw_pending()
    }

    fn render(&mut self) -> bool {
        let executor = self.executor.clone();
        match render_window(self.runtime, &self.env, &mut || executor.drain()) {
            WindowFrame::Failed(error) => {
                self.failed = Some(error);
                false
            }
            frame => frame.presented(),
        }
    }

    fn after_render(&mut self, presented: bool) {
        if presented {
            self.presented_once = true;
        }
    }

    fn notify_close(&mut self) {}

    fn publish(&mut self, _flushed: bool) {
        #[cfg(feature = "accessibility")]
        {
            let bridge = Rc::clone(self.runtime.platform.accessibility());
            bridge.publish(self.runtime);
        }
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        {
            let snapshot = self.runtime.renderer.focused_editor_snapshot();
            self.runtime.platform.ime().sync_from_renderer(snapshot);
        }
    }

    fn finished(&mut self, pending: bool) {
        if reports_ui_idle(
            self.presented_once,
            pending || matches!(self.runtime.engine_next, crate::renderer::Next::At { .. }),
            self.runtime.is_hidden(),
        ) && !self.ready_logged
        {
            tracing::info!(
                target: "waterui::hydrolysis::apple",
                "hydrolysis appkit: first frame presented; ui idle"
            );
            self.ready_logged = true;
        }
    }
}

fn setup_apple_executor(
    mtm: MainThreadMarker,
    inspector_probe: Option<std::sync::Arc<dyn waterui_backend_core::task::RuntimeProbe>>,
) -> AppleExecutor {
    let wake = MainQueueWake::new(mtm);
    let executor = AppleExecutor::new(wake.clone());
    wake.set_callback(mtm, {
        let executor = executor.clone();
        move || {
            executor.drain();
        }
    });
    let _ = executor_core::try_init_local_executor(
        waterui_backend_core::task::monitored_local_executor_with_probes(
            executor.clone(),
            placement::max_screen_refresh_rate(mtm),
            inspector_probe,
        ),
    );
    executor
}

fn build_desktop_signals(
    mtm: MainThreadMarker,
    controller_slot: &Rc<RefCell<Option<Weak<AppKitController>>>>,
) -> DesktopSignals {
    DesktopSignals {
        pending_window: {
            let slot = Rc::clone(controller_slot);
            Rc::new(move || {
                let slot = Rc::clone(&slot);
                enqueue_local(mtm, move |_| {
                    if let Some(controller) = slot.borrow().as_ref().and_then(Weak::upgrade) {
                        controller.mount_pending_windows();
                    }
                });
            })
        },
        declared_state_changed: {
            let slot = Rc::clone(controller_slot);
            Rc::new(move |id| {
                let slot = Rc::clone(&slot);
                enqueue_local(mtm, move |_| {
                    if let Some(controller) = slot.borrow().as_ref().and_then(Weak::upgrade) {
                        controller.reconcile_declared_window(id);
                    }
                });
            })
        },
        #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
        close_window: {
            let slot = Rc::clone(controller_slot);
            Rc::new(move |window| {
                #[cfg(feature = "menu")]
                {
                    let slot = Rc::clone(&slot);
                    enqueue_local(mtm, move |_| {
                        if let Some(controller) = slot.borrow().as_ref().and_then(Weak::upgrade) {
                            controller.close_window(window);
                        }
                    });
                }
                #[cfg(not(feature = "menu"))]
                let _ = (&slot, window);
            })
        },
    }
}

fn create_appkit_controller(
    mtm: MainThreadMarker,
    application: &Application,
    executor: &AppleExecutor,
    activate_at_launch: bool,
    gate: Rc<QuitGate<Application>>,
    desktop: DesktopState<u64, AppKitHostWindow>,
    controller_slot: &Rc<RefCell<Option<Weak<AppKitController>>>>,
) -> Rc<AppKitController> {
    #[cfg(feature = "accessibility")]
    let accessibility_active = Rc::clone(desktop.accessibility_active());

    let controller = Rc::new_cyclic(|weak: &Weak<AppKitController>| {
        let host = AppKitHostState {
            mtm,
            executor: executor.clone(),
            gpu: None,
            next_window_id: 1,
            presented_once: HashMap::new(),
            ready_logged: HashMap::new(),
            controller: weak.clone(),
        };
        AppKitController {
            mtm,
            application: application.clone(),
            activate_at_launch,
            gate,
            #[cfg(feature = "accessibility")]
            accessibility_active,
            state: RefCell::new(ControllerState { desktop, host }),
            terminating: Cell::new(false),
        }
    });
    controller_slot
        .borrow_mut()
        .replace(Rc::downgrade(&controller));
    controller
}

fn install_resign_active_observer(
    mtm: MainThreadMarker,
    controller: &Rc<AppKitController>,
) -> NotificationObserver {
    observe(
        mtm,
        &NotificationName::framework(
            // SAFETY: `NSApplicationDidResignActiveNotification` is a system constant.
            unsafe { NSApplicationDidResignActiveNotification },
        ),
        {
            let controller = Rc::downgrade(controller);
            move || {
                if let Some(controller) = controller.upgrade() {
                    controller.dismiss_all_popups();
                }
            }
        },
    )
}

fn install_termination_signals(
    mtm: MainThreadMarker,
    executor: &AppleExecutor,
    controller: &Rc<AppKitController>,
) -> Option<TerminationSignals> {
    // SIGINT/SIGTERM/SIGHUP keep `runner/termination.rs`, delivered as a
    // main-queue post.
    let poster = executor.poster();
    let bound_controller =
        cocoa_ui::main_queue::MainThreadBound::new(Rc::downgrade(controller), mtm);
    TerminationSignals::install(move |signal| {
        tracing::info!(
            ?signal,
            "hydrolysis appkit: termination signal received; requesting termination"
        );
        poster.post(move || {
            let mtm = MainThreadMarker::new()
                .expect("a post queued on the main-thread executor runs on the main thread");
            if let Some(controller) = bound_controller.get(mtm).upgrade() {
                controller.request_required_termination();
            }
        });
    })
    .inspect_err(|error| {
        tracing::error!(
            "hydrolysis appkit: failed to watch termination signals: {error}; they keep their default action"
        );
    })
    .ok()
}

fn build_application_handlers(controller: &Rc<AppKitController>) -> ApplicationHandlers {
    ApplicationHandlers::new()
        .did_finish_launching({
            let controller = Rc::clone(controller);
            move |_| controller.did_finish_launching()
        })
        .should_terminate({
            let controller = Rc::clone(controller);
            move |_| controller.should_terminate()
        })
        .should_terminate_after_last_window_closed({
            let controller = Rc::clone(controller);
            move |_| {
                controller.on_last_window_closed();
                // `AppKit`'s own `terminate:` would arrive as a cancellable
                // quit; `DesktopState` files a required request under
                // `LastWindowPolicy::Quit` instead.
                false
            }
        })
        .will_terminate({
            let controller = Rc::clone(controller);
            move |_| controller.will_terminate()
        })
}

struct MacosSystemObservers {
    color_scheme: Binding<waterui_controls::theme::ColorScheme>,
    reduce_motion: ReduceMotion,
    _appearance: cocoa_ui::appkit::ColorSchemeObservation,
    _reduce_motion: NotificationObserver,
}

fn observe_macos_signals(mtm: MainThreadMarker, application: &Application) -> MacosSystemObservers {
    let color_scheme = Binding::container(framework_scheme(application.color_scheme()));
    let appearance = application.observe_color_scheme({
        let color_scheme = color_scheme.clone();
        move |scheme| {
            let resolved = framework_scheme(scheme);
            crate::theme::sync_color_scheme(&color_scheme, resolved);
        }
    });
    let reduce_motion_binding = Binding::container(system_reduce_motion());
    let reduce_motion = ReduceMotion::new(reduce_motion_binding.clone());
    let reduce_motion_observer = observe_reduce_motion_changes(mtm, move |reduced| {
        if reduce_motion_binding.snapshot() != reduced {
            reduce_motion_binding.set(reduced);
        }
    });
    MacosSystemObservers {
        color_scheme,
        reduce_motion,
        _appearance: appearance,
        _reduce_motion: reduce_motion_observer,
    }
}

/// Runs `app` on the macOS `AppKit` host via `cocoa-ui`.
///
/// # Panics
/// When called off the main thread.
pub(in crate::runner) fn run<W: Windows, M: AppMenuBar>(
    app: impl FnOnce(Environment) -> App<W, M>,
    env: &Environment,
    style: impl crate::Style,
) {
    let mtm = MainThreadMarker::new().expect("hydrolysis::run must be called on the main thread");
    crate::runner::init_tracing();
    #[cfg(hydrolysis_inspector)]
    let (_main_thread_context, inspector) = init_main_thread_executors();
    #[cfg(not(hydrolysis_inspector))]
    let _main_thread_context = init_global_executor();

    #[cfg(hydrolysis_inspector)]
    let inspector_probe = inspector.as_ref().map(|inspector| {
        inspector.task_probe() as std::sync::Arc<dyn waterui_backend_core::task::RuntimeProbe>
    });
    #[cfg(not(hydrolysis_inspector))]
    let inspector_probe = None;

    let executor = setup_apple_executor(mtm, inspector_probe);

    waterui_locale::start_system_locale_listener();
    let _locale_observer = observe_locale_changes(mtm, || {
        let _ = refresh_system_locale();
    });

    let application = Application::shared(mtm);
    let _ = application.set_activation_policy(ActivationPolicy::Regular);
    menu::install_default(mtm, &application);

    let observers = observe_macos_signals(mtm, &application);
    let prepared = prepare_desktop_environment(
        env,
        &style,
        observers.color_scheme.clone(),
        observers.reduce_motion,
        #[cfg(hydrolysis_inspector)]
        inspector,
    );
    let (windows, mut parts) = app(prepared.env).into_parts().take_windows();
    let env = parts.take_env();
    let last_window = parts.last_window();
    let termination = parts.take_termination();
    let phase = parts.take_phase();
    #[cfg(feature = "menu")]
    let menu_bar = parts.into_menu_bar();

    let windows = RootWindows::collect(windows, &env);
    let activate_at_launch = should_activate_at_launch(&windows.initial);

    let gate = Rc::new(QuitGate::new(application.clone()));
    let termination_host = AppKitTerminationHost(Rc::clone(&gate));

    let controller_slot: Rc<RefCell<Option<Weak<AppKitController>>>> = Rc::new(RefCell::new(None));
    let signals = build_desktop_signals(mtm, &controller_slot);

    let AssembledDesktop {
        state: desktop,
        #[cfg(feature = "menu")]
        menu_items,
    } = DesktopState::assemble(
        DesktopAssembly {
            env,
            #[cfg(feature = "accessibility")]
            accessibility_active: prepared.accessibility_active,
            windows,
            #[cfg(feature = "menu")]
            menu_bar,
            #[cfg(not(feature = "menu"))]
            _menu_bar: std::marker::PhantomData::<M>,
            last_window,
            termination,
            termination_host,
            phase,
            signals,
        },
        style,
    );

    #[cfg(feature = "menu")]
    let _installed_menu_bar = M::HAS_DECLARED
        .then(|| menu::install_declared(mtm, &application, &menu_items, desktop.env()));

    let controller = create_appkit_controller(
        mtm,
        &application,
        &executor,
        activate_at_launch,
        gate,
        desktop,
        &controller_slot,
    );

    let _resign_active = install_resign_active_observer(mtm, &controller);
    let _termination_signals = install_termination_signals(mtm, &executor, &controller);
    let handlers = build_application_handlers(&controller);

    application.run(handlers);
    waterui_locale::shutdown_current_thread_runtime_locale_state();
    executor.drain();
}
