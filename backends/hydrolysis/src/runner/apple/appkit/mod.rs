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
use waterui_backend_core::app::{App, AppMenuBar, TerminationHandle, TerminationKind, Windows};
use waterui_backend_core::window::{Activation, Monitor, MonitorSelector, WindowState};
use waterui_core::Environment;
use waterui_locale::regional::refresh_system_locale;
use waterui_structural_transition::ReduceMotion;

use super::{AppleExecutor, framework_scheme};
use crate::platform::{EngineGpuContext, PaintedWindow, PlatformWindow as _};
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
use termination::{AppKitTerminationHost, DeferredApplicationQuit, QuitGate, QuitTarget};
use window::{AppKitHostWindow, WindowCallbacks};

/// A painted window that detaches platform callbacks and display links before
/// being dropped.
trait TeardownWindow: PaintedWindow {
    fn teardown(&mut self);
}

impl TeardownWindow for AppKitHostWindow {
    fn teardown(&mut self) {
        Self::teardown(self);
    }
}

/// Side effects accumulated during a [`DesktopState`] mutation that must run
/// after the controller's `RefCell` borrow has been released.
struct DeferredHostEffects<W: PaintedWindow> {
    retired: Vec<RuntimeWindow<W, ParleyEngine>>,
    exit_requested: bool,
}

impl<W: PaintedWindow> Default for DeferredHostEffects<W> {
    fn default() -> Self {
        Self {
            retired: Vec::new(),
            exit_requested: false,
        }
    }
}

fn teardown_retired_windows<W: TeardownWindow>(retired: Vec<RuntimeWindow<W, ParleyEngine>>) {
    for mut runtime in retired {
        runtime.platform.teardown();
        drop(runtime);
    }
}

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
    effects: &'a mut DeferredHostEffects<AppKitHostWindow>,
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
        runtime: Option<RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) {
        self.state.presented_once.remove(&id);
        self.state.ready_logged.remove(&id);
        if let Some(runtime) = runtime {
            self.effects.retired.push(runtime);
        }
    }

    fn on_windows_changed(
        &mut self,
        _windows: &HashMap<Self::WindowId, RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) {
    }

    fn request_last_window_exit(&mut self, _termination: &TerminationHandle) {
        self.effects.exit_requested = true;
    }
}

/// Shared mutable core owned by [`AppKitLifecycle`].
struct ControllerState<W: PaintedWindow, H> {
    desktop: DesktopState<u64, W>,
    host: H,
}

/// Re-entrancy-safe lifecycle coordinator shared by [`AppKitController`] and
/// headless controller tests.
///
/// `RefCell` borrows of [`ControllerState`] never span window teardown/drop or
/// termination dispatch, because closing an `NSWindow` or calling
/// `NSApplication::terminate:` synchronously re-enters `AppKit` delegate
/// callbacks.
struct AppKitLifecycle<W: TeardownWindow, H, T: QuitTarget> {
    termination: TerminationHandle,
    gate: Rc<QuitGate<T>>,
    state: RefCell<ControllerState<W, H>>,
    terminating: Cell<bool>,
}

impl<W: TeardownWindow, H, T: QuitTarget> AppKitLifecycle<W, H, T> {
    fn new(desktop: DesktopState<u64, W>, host: H, gate: Rc<QuitGate<T>>) -> Self {
        let termination = desktop.termination().clone();
        Self {
            termination,
            gate,
            state: RefCell::new(ControllerState { desktop, host }),
            terminating: Cell::new(false),
        }
    }

    const fn is_terminating(&self) -> bool {
        self.terminating.get()
    }

    fn borrow_state(&self) -> std::cell::Ref<'_, ControllerState<W, H>> {
        self.state.borrow()
    }

    fn borrow_state_mut(&self) -> std::cell::RefMut<'_, ControllerState<W, H>> {
        self.state.borrow_mut()
    }

    fn try_borrow_state_mut(
        &self,
    ) -> Result<std::cell::RefMut<'_, ControllerState<W, H>>, std::cell::BorrowMutError> {
        self.state.try_borrow_mut()
    }

    fn should_terminate(&self) -> TerminateReply {
        self.gate
            .should_terminate(|| self.termination.request(TerminationKind::Cancellable))
    }

    fn request_required_termination(&self) {
        self.termination.request(TerminationKind::Required);
    }

    fn on_last_window_closed(&self) {
        if self.terminating.get() {
            return;
        }
        let should_exit = self
            .state
            .borrow()
            .desktop
            .should_exit_after_last_window_closed();
        if should_exit {
            self.termination.request(TerminationKind::Required);
        }
    }

    fn will_terminate<R>(&self, clear_host: impl FnOnce(&mut H) -> R) -> R {
        self.terminating.set(true);
        let (windows, extra) = {
            let mut state = self.state.borrow_mut();
            let windows: Vec<_> = state
                .desktop
                .windows_mut()
                .drain()
                .map(|(_, runtime)| runtime)
                .collect();
            let extra = clear_host(&mut state.host);
            (windows, extra)
        };
        teardown_retired_windows(windows);
        extra
    }

    fn run_host_mutation<R>(
        &self,
        f: impl FnOnce(&mut DesktopState<u64, W>, &mut H, &mut DeferredHostEffects<W>) -> R,
    ) -> R {
        let mut effects = DeferredHostEffects::default();
        let result = {
            let mut state = self.state.borrow_mut();
            let ControllerState { desktop, host } = &mut *state;
            f(desktop, host, &mut effects)
        };
        teardown_retired_windows(effects.retired);
        if effects.exit_requested && !self.terminating.get() {
            self.termination.request(TerminationKind::Required);
        }
        result
    }

    fn on_window_focus_changed_with<R>(
        &self,
        id: u64,
        focused: bool,
        extract: impl FnOnce(Option<&RuntimeWindow<W, ParleyEngine>>) -> R,
    ) -> Option<R> {
        if self.terminating.get() {
            return None;
        }
        let mut state = self.state.borrow_mut();
        state.desktop.note_window_focus(id, focused);
        let extracted = extract(state.desktop.windows().get(&id));
        state.desktop.sync_app_phase();
        Some(extracted)
    }
}

/// Process-wide `AppKit` desktop controller.
struct AppKitController {
    mtm: MainThreadMarker,
    application: Application,
    activate_at_launch: bool,
    self_weak: Weak<Self>,
    #[cfg(feature = "accessibility")]
    accessibility_active: Rc<Cell<bool>>,
    lifecycle: AppKitLifecycle<AppKitHostWindow, AppKitHostState, DeferredApplicationQuit>,
}

impl AppKitController {
    #[cfg(feature = "accessibility")]
    const fn accessibility_active(&self) -> &Rc<Cell<bool>> {
        &self.accessibility_active
    }

    fn did_finish_launching(&self) {
        let gpu = pollster::block_on(EngineGpuContext::request("hydrolysis appkit"))
            .unwrap_or_else(|error| crate::runner::exit_without_gpu(error));
        let exiting = self.lifecycle.run_host_mutation(|desktop, host, effects| {
            host.gpu = Some(gpu);
            let mut adapter = AppKitHost {
                state: host,
                effects,
            };
            desktop.mount_pending_windows(&mut adapter);
            desktop.sync_app_phase();
            if desktop.should_exit_after_last_window_closed() {
                adapter.effects.exit_requested = true;
                true
            } else {
                false
            }
        });
        if !exiting && self.activate_at_launch {
            self.application.activate();
        }
    }

    fn should_terminate(&self) -> TerminateReply {
        self.lifecycle.should_terminate()
    }

    fn on_last_window_closed(&self) {
        self.lifecycle.on_last_window_closed();
    }

    fn will_terminate(&self) {
        let executor = self.lifecycle.will_terminate(|host| {
            host.presented_once.clear();
            host.ready_logged.clear();
            host.executor.clone()
        });
        waterui_locale::shutdown_current_thread_runtime_locale_state();
        executor.drain();
    }

    fn mount_pending_windows(&self) {
        if self.lifecycle.is_terminating() {
            return;
        }
        self.lifecycle.run_host_mutation(|desktop, host, effects| {
            let mut adapter = AppKitHost {
                state: host,
                effects,
            };
            desktop.mount_pending_windows(&mut adapter);
        });
    }

    fn reconcile_declared_window(&self, id: DeclaredWindowId) {
        if self.lifecycle.is_terminating() {
            return;
        }
        self.lifecycle.run_host_mutation(|desktop, host, effects| {
            let mut adapter = AppKitHost {
                state: host,
                effects,
            };
            desktop.reconcile_declared_window(&mut adapter, id);
        });
    }

    #[cfg(feature = "menu")]
    fn close_window(&self, source: crate::renderer::WindowId) {
        if self.lifecycle.is_terminating() {
            return;
        }
        self.lifecycle.run_host_mutation(|desktop, host, effects| {
            let mut adapter = AppKitHost {
                state: host,
                effects,
            };
            desktop.close_window(&mut adapter, source);
        });
    }

    fn request_required_termination(&self) {
        self.lifecycle.request_required_termination();
    }

    fn dismiss_all_popups(&self) {
        if self.lifecycle.is_terminating() {
            return;
        }
        self.lifecycle.run_host_mutation(|desktop, host, effects| {
            if !desktop.has_open_popups() {
                return;
            }
            desktop.dismiss_all_popups();
            let mut adapter = AppKitHost {
                state: host,
                effects,
            };
            desktop.remove_closed_windows(&mut adapter);
        });
    }

    fn on_window_focus_changed(&self, id: u64, focused: bool) {
        #[cfg(feature = "accessibility")]
        {
            if let Some(Some(accessibility)) =
                self.lifecycle
                    .on_window_focus_changed_with(id, focused, |runtime| {
                        runtime.map(|runtime| Rc::clone(runtime.platform.accessibility()))
                    })
            {
                accessibility.update_focus_state(focused);
            }
        }
        #[cfg(not(feature = "accessibility"))]
        {
            let _ = self
                .lifecycle
                .on_window_focus_changed_with(id, focused, |_| ());
        }
    }

    fn on_window_occlusion_changed(&self, id: u64) {
        if self.lifecycle.is_terminating() {
            return;
        }
        let mut state = self.lifecycle.borrow_state_mut();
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
        if self.lifecycle.is_terminating() {
            return;
        }
        self.lifecycle.run_host_mutation(|desktop, host, effects| {
            desktop.note_pointer_window(id);
            if !desktop.is_popup(id) && desktop.has_open_popups() {
                desktop.dismiss_all_popups();
                let mut adapter = AppKitHost {
                    state: host,
                    effects,
                };
                desktop.remove_closed_windows(&mut adapter);
            }
        });
    }

    fn on_window_pointer_move(&self, id: u64) {
        if self.lifecycle.is_terminating() {
            return;
        }
        let mut state = self.lifecycle.borrow_state_mut();
        state.desktop.note_pointer_window(id);
    }

    fn on_window_platform_state(&self, id: u64, target: WindowState) {
        if self.lifecycle.is_terminating() {
            return;
        }
        let writer = self
            .lifecycle
            .borrow_state()
            .desktop
            .windows()
            .get(&id)
            .map(RuntimeWindow::platform_state_writer);
        if let Some(writer) = writer {
            writer.write(target);
        }
    }

    /// Runs one `run_frame_transaction` for window `id` on its `FrameClock`
    /// tick, then reconciles pending windows, cross-window rebuilds, and
    /// closures.
    fn tick_window(&self, id: u64) {
        if self.lifecycle.is_terminating() {
            return;
        }
        let (outcome, shared, failed_error) = {
            let Ok(mut state) = self.lifecycle.try_borrow_state_mut() else {
                // Re-entrant tick while desktop state is borrowed (for example
                // during synchronous window creation): reschedule on next turn.
                if let Some(controller) = self.self_weak.upgrade() {
                    enqueue_local(self.mtm, move |_| controller.tick_window(id));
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
        if self.lifecycle.is_terminating() {
            return;
        }

        self.lifecycle.run_host_mutation(|desktop, host, effects| {
            let mut adapter = AppKitHost {
                state: host,
                effects,
            };
            if let Some(error) = failed_error {
                desktop.end_failed_window(&mut adapter, id, error);
                return;
            }

            desktop.flush_cross_window_rebuild_requests();
            if outcome.should_close {
                desktop.reap_closed_window(&mut adapter, id);
            }
            if desktop.has_pending_windows() {
                desktop.mount_pending_windows(&mut adapter);
            }
            desktop.remove_closed_windows(&mut adapter);
        });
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
        self.runtime.platform.sync_appearance(&self.env);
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
        self.runtime
            .platform
            .ime()
            .sync_from_renderer(&self.runtime.renderer);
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
    gate: Rc<QuitGate<DeferredApplicationQuit>>,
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
            self_weak: weak.clone(),
            #[cfg(feature = "accessibility")]
            accessibility_active,
            lifecycle: AppKitLifecycle::new(desktop, host, gate),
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
                let controller = controller.clone();
                enqueue_local(mtm, move |_| {
                    if let Some(controller) = controller.upgrade() {
                        controller.dismiss_all_popups();
                    }
                });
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

    let gate = Rc::new(QuitGate::new(DeferredApplicationQuit::new(
        mtm,
        application.clone(),
    )));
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

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::rc::{Rc, Weak};

    use cocoa_ui::appkit::TerminateReply;
    use nami::Signal as _;
    use waterui_backend_core::app::{App, LastWindowPolicy, TerminationHandle};
    use waterui_backend_core::window::{Activation, Monitor, MonitorSelector, Window, WindowState};
    use waterui_controls::theme::ColorScheme;
    use waterui_core::Environment;
    use waterui_structural_transition::ReduceMotion;

    use super::{
        AppKitLifecycle, AppKitTerminationHost, AssembledDesktop, DeferredHostEffects,
        DesktopAssembly, DesktopHost, DesktopSignals, DesktopState, QuitGate, QuitTarget,
        RootWindow, RootWindows, RuntimeWindow, TeardownWindow, prepare_desktop_environment,
    };
    use crate::platform::{
        HeadlessColorFormat, InputEvent, OffscreenPainter, OffscreenWindow, PaintedWindow,
        PlatformWindow,
    };
    use crate::runner::headless::HeadlessSurface;
    use crate::testing::TestStyle;
    use crate::text::ParleyEngine;

    type TestLifecycle = AppKitLifecycle<ReentrantWindow, ReentrantHostState, ReentrantQuitTarget>;

    #[derive(Default)]
    struct EventLog {
        events: RefCell<Vec<String>>,
    }

    impl EventLog {
        fn push(&self, entry: impl Into<String>) {
            self.events.borrow_mut().push(entry.into());
        }

        fn snapshot(&self) -> Vec<String> {
            self.events.borrow().clone()
        }
    }

    /// Headless window whose `teardown()` and `Drop::drop()` synchronously
    /// re-enter [`AppKitLifecycle`] callbacks to simulate `NSWindow.close()`.
    struct ReentrantWindow {
        id: u64,
        inner: OffscreenWindow<HeadlessSurface>,
        lifecycle: Weak<TestLifecycle>,
        log: Rc<EventLog>,
        torn_down: bool,
    }

    impl ReentrantWindow {
        fn fire_reentrant_callbacks(&self, phase: &str) {
            self.log.push(format!("{phase}:{}", self.id));
            if let Some(lifecycle) = self.lifecycle.upgrade() {
                assert!(
                    lifecycle.try_borrow_state_mut().is_ok(),
                    "controller state must not be borrowed during window {phase}"
                );
                let _ = lifecycle.on_window_focus_changed_with(self.id, false, |_| ());
                lifecycle.on_last_window_closed();
            }
        }
    }

    impl TeardownWindow for ReentrantWindow {
        fn teardown(&mut self) {
            if self.torn_down {
                return;
            }
            self.torn_down = true;
            self.fire_reentrant_callbacks("teardown");
        }
    }

    impl Drop for ReentrantWindow {
        fn drop(&mut self) {
            self.teardown();
            self.fire_reentrant_callbacks("drop");
        }
    }

    impl PlatformWindow for ReentrantWindow {
        fn content_size(&self) -> (u32, u32) {
            self.inner.content_size()
        }

        fn apply_properties<C, T>(
            &mut self,
            window: &waterui_backend_core::window::WindowParts<C, T>,
        ) {
            self.inner.apply_properties(window);
        }

        fn set_size_limits(
            &mut self,
            min: Option<waterui_core::layout::Size>,
            max: Option<waterui_core::layout::Size>,
        ) {
            self.inner.set_size_limits(min, max);
        }

        fn applies_size_limits(&self) -> bool {
            self.inner.applies_size_limits()
        }

        fn drain_events(&mut self) -> Vec<InputEvent> {
            Vec::new()
        }

        fn request_redraw(&self) {
            self.inner.request_redraw();
        }

        fn frame_wake(&self) -> Rc<dyn Fn()> {
            self.inner.frame_wake()
        }

        fn scale_factor(&self) -> f64 {
            self.inner.scale_factor()
        }

        fn touch_scroll_config(&self) -> Option<crate::platform::TouchScrollConfig> {
            self.inner.touch_scroll_config()
        }

        fn input_conventions(&self) -> crate::platform::InputConventions {
            self.inner.input_conventions()
        }

        fn sync_text_input_state(&mut self, state: Option<crate::platform::TextInputState>) {
            self.inner.sync_text_input_state(state);
        }

        fn set_cursor_style(&mut self, style: waterui_interaction::cursor::CursorStyle) {
            self.inner.set_cursor_style(style);
        }
    }

    impl PaintedWindow for ReentrantWindow {
        type Presentation = HeadlessSurface;

        fn surface(&mut self) -> &mut Self::Presentation {
            self.inner.surface()
        }
    }

    /// Mimics `NSApplication::terminate:` / `replyToApplicationShouldTerminate:`,
    /// synchronously invoking any queued `reconcile_declared_window` callbacks,
    /// `should_terminate()`, and `will_terminate()`.
    struct ReentrantQuitTarget {
        lifecycle: Rc<RefCell<Option<Weak<TestLifecycle>>>>,
        queued_declared: Rc<RefCell<Vec<super::DeclaredWindowId>>>,
        log: Rc<EventLog>,
        replies: Rc<RefCell<Vec<TerminateReply>>>,
    }

    impl QuitTarget for ReentrantQuitTarget {
        fn reply(&self, terminate: bool) {
            self.log.push(format!("reply:{terminate}"));
            if terminate
                && let Some(lifecycle) = self.lifecycle.borrow().as_ref().and_then(Weak::upgrade)
            {
                lifecycle
                    .will_terminate(|host| host.cleared_count.set(host.cleared_count.get() + 1));
            }
        }

        fn terminate(&self) {
            self.log.push("app.terminate".to_owned());
            if let Some(lifecycle) = self.lifecycle.borrow().as_ref().and_then(Weak::upgrade) {
                // Simulate AppKit pumping queued `reconcile_declared_window`
                // main-queue blocks synchronously inside `NSApplication::terminate:`.
                let pending: Vec<_> = self.queued_declared.borrow_mut().drain(..).collect();
                for id in pending {
                    self.log.push("reconcile_declared_window".to_owned());
                    lifecycle.run_host_mutation(|desktop, host, effects| {
                        let mut adapter = ReentrantHost {
                            state: host,
                            effects,
                        };
                        desktop.reconcile_declared_window(&mut adapter, id);
                    });
                }
                let reply = lifecycle.should_terminate();
                self.replies.borrow_mut().push(reply);
                if reply == TerminateReply::Now {
                    lifecycle.will_terminate(|host| {
                        host.cleared_count.set(host.cleared_count.get() + 1);
                    });
                }
            }
        }
    }

    struct ReentrantHostState {
        next_id: u64,
        painter: Rc<OffscreenPainter>,
        lifecycle: Weak<TestLifecycle>,
        log: Rc<EventLog>,
        cleared_count: Cell<u32>,
    }

    struct ReentrantHost<'a> {
        state: &'a mut ReentrantHostState,
        effects: &'a mut DeferredHostEffects<ReentrantWindow>,
    }

    impl DesktopHost for ReentrantHost<'_> {
        type WindowId = u64;
        type PlatformWindow = ReentrantWindow;

        fn before_mount(&mut self, _env: &Environment) -> bool {
            true
        }

        fn resolve_placement_monitor(
            &self,
            _selector: MonitorSelector,
            _focused_window: Option<Self::WindowId>,
            _last_pointer_window: Option<Self::WindowId>,
            _windows: &HashMap<Self::WindowId, RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
        ) -> Option<Monitor> {
            None
        }

        fn create_platform_window(
            &mut self,
            window: &RootWindow<ParleyEngine>,
            _env: &Environment,
            _activates: bool,
            _theme: &Rc<dyn crate::theme::WidgetTheme>,
        ) -> Option<(Self::WindowId, Self::PlatformWindow)> {
            let id = self.state.next_id;
            self.state.next_id += 1;
            let frame = window.frame().snapshot();
            let width = crate::num_cast::f32_as_u32(frame.width().max(1.0));
            let height = crate::num_cast::f32_as_u32(frame.height().max(1.0));
            let surface = HeadlessSurface::on_painter_with_format(
                &self.state.painter,
                width,
                height,
                HeadlessColorFormat::SdrSrgb,
            );
            Some((
                id,
                ReentrantWindow {
                    id,
                    inner: OffscreenWindow::new(surface),
                    lifecycle: self.state.lifecycle.clone(),
                    log: Rc::clone(&self.state.log),
                    torn_down: false,
                },
            ))
        }

        fn renderer_window_id(&self, id: Self::WindowId) -> crate::renderer::WindowId {
            crate::renderer::WindowId::Runner(id)
        }

        fn host_window_id(&self, id: crate::renderer::WindowId) -> Option<Self::WindowId> {
            id.as_runner()
        }

        fn finish_window_mount(
            &mut self,
            _id: Self::WindowId,
            _runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
            _activates: bool,
            _activation: Activation,
        ) {
        }

        fn request_window_close(
            &mut self,
            _runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
        ) {
        }

        fn focus_window(
            &mut self,
            _id: Self::WindowId,
            _runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
        ) {
        }

        fn on_window_removing(
            &mut self,
            _id: Self::WindowId,
            runtime: Option<RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
        ) {
            if let Some(runtime) = runtime {
                self.effects.retired.push(runtime);
            }
        }

        fn on_windows_changed(
            &mut self,
            _windows: &HashMap<Self::WindowId, RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
        ) {
        }

        fn request_last_window_exit(&mut self, _termination: &TerminationHandle) {
            self.effects.exit_requested = true;
        }
    }

    struct LifecycleHarness {
        lifecycle: Rc<TestLifecycle>,
        queued_declared: Rc<RefCell<Vec<super::DeclaredWindowId>>>,
        log: Rc<EventLog>,
        replies: Rc<RefCell<Vec<TerminateReply>>>,
    }

    fn assemble_lifecycle_with_painter<W, M>(
        app: App<W, M>,
        painter: Rc<OffscreenPainter>,
    ) -> LifecycleHarness
    where
        W: waterui_backend_core::app::Windows,
        M: waterui_backend_core::app::AppMenuBar,
    {
        let (windows, mut parts) = app.into_parts().take_windows();
        let env = parts.take_env();
        let windows = RootWindows::<ParleyEngine>::collect(windows, &env);
        let style = TestStyle::default();
        let prepared = prepare_desktop_environment(
            &env,
            &style,
            ColorScheme::Light,
            ReduceMotion::default(),
            #[cfg(hydrolysis_inspector)]
            None,
        );
        let log = Rc::new(EventLog::default());
        let replies = Rc::new(RefCell::new(Vec::new()));
        let queued_declared: Rc<RefCell<Vec<super::DeclaredWindowId>>> =
            Rc::new(RefCell::new(Vec::new()));
        let lifecycle_slot: Rc<RefCell<Option<Weak<TestLifecycle>>>> = Rc::new(RefCell::new(None));
        let gate = Rc::new(QuitGate::new(ReentrantQuitTarget {
            lifecycle: Rc::clone(&lifecycle_slot),
            queued_declared: Rc::clone(&queued_declared),
            log: Rc::clone(&log),
            replies: Rc::clone(&replies),
        }));
        let last_window = parts.last_window();
        let termination = parts.take_termination();
        let phase = parts.take_phase();
        #[cfg(feature = "menu")]
        let menu_bar = parts.into_menu_bar();

        let signals = DesktopSignals {
            pending_window: Rc::new(|| {}),
            declared_state_changed: {
                let queued_declared = Rc::clone(&queued_declared);
                Rc::new(move |id| queued_declared.borrow_mut().push(id))
            },
            close_window: Rc::new(|_| {}),
        };

        let AssembledDesktop { state: desktop, .. } = DesktopState::assemble(
            DesktopAssembly {
                env: prepared.env,
                #[cfg(feature = "accessibility")]
                accessibility_active: prepared.accessibility_active,
                windows,
                #[cfg(feature = "menu")]
                menu_bar,
                #[cfg(not(feature = "menu"))]
                _menu_bar: std::marker::PhantomData::<M>,
                last_window,
                termination,
                termination_host: AppKitTerminationHost(Rc::clone(&gate)),
                phase,
                signals,
            },
            style,
        );

        let lifecycle = Rc::new_cyclic(|weak| {
            let host = ReentrantHostState {
                next_id: 1,
                painter,
                lifecycle: weak.clone(),
                log: Rc::clone(&log),
                cleared_count: Cell::new(0),
            };
            AppKitLifecycle::new(desktop, host, gate)
        });
        lifecycle_slot
            .borrow_mut()
            .replace(Rc::downgrade(&lifecycle));

        LifecycleHarness {
            lifecycle,
            queued_declared,
            log,
            replies,
        }
    }

    fn assemble_lifecycle<W, M>(app: App<W, M>) -> LifecycleHarness
    where
        W: waterui_backend_core::app::Windows,
        M: waterui_backend_core::app::AppMenuBar,
    {
        let painter =
            Rc::new(OffscreenPainter::select().expect("headless tests need an offscreen painter"));
        assemble_lifecycle_with_painter(app, painter)
    }

    fn mount_all(lifecycle: &TestLifecycle) {
        lifecycle.run_host_mutation(|desktop, host, effects| {
            let mut adapter = ReentrantHost {
                state: host,
                effects,
            };
            desktop.mount_pending_windows(&mut adapter);
        });
    }

    #[test]
    fn reap_closed_window_tears_down_and_terminates_without_reentrant_borrow_panic() {
        let app = App::new(Environment::new())
            .window(Window::new("Main", || ()))
            .on_last_window_closed(LastWindowPolicy::Quit);
        let harness = assemble_lifecycle(app);
        mount_all(&harness.lifecycle);
        assert_eq!(harness.lifecycle.borrow_state().desktop.windows().len(), 1);

        harness
            .lifecycle
            .run_host_mutation(|desktop, host, effects| {
                let mut adapter = ReentrantHost {
                    state: host,
                    effects,
                };
                desktop.reap_closed_window(&mut adapter, 1);
            });

        assert!(harness.lifecycle.is_terminating());
        assert!(
            harness
                .lifecycle
                .borrow_state()
                .desktop
                .windows()
                .is_empty()
        );
        assert_eq!(*harness.replies.borrow(), vec![TerminateReply::Now]);
        assert_eq!(
            harness.log.snapshot(),
            vec![
                "teardown:1".to_owned(),
                "app.terminate".to_owned(),
                "drop:1".to_owned(),
            ]
        );
    }

    #[test]
    fn remove_closed_windows_defers_drop_and_exit_past_state_borrow() {
        let state = nami::binding(WindowState::Normal);
        let app = App::new(Environment::new())
            .window(Window::new("Main", || ()).state(&state))
            .on_last_window_closed(LastWindowPolicy::Quit);
        let harness = assemble_lifecycle(app);
        mount_all(&harness.lifecycle);

        state.set(WindowState::Closed);
        harness
            .lifecycle
            .run_host_mutation(|desktop, host, effects| {
                let mut adapter = ReentrantHost {
                    state: host,
                    effects,
                };
                desktop.remove_closed_windows(&mut adapter);
            });

        assert!(harness.lifecycle.is_terminating());
        assert!(
            harness
                .lifecycle
                .borrow_state()
                .desktop
                .windows()
                .is_empty()
        );
        assert_eq!(*harness.replies.borrow(), vec![TerminateReply::Now]);
        assert!(
            harness
                .log
                .snapshot()
                .starts_with(&["teardown:1".to_owned()])
        );
    }

    #[test]
    fn will_terminate_drains_windows_outside_state_borrow() {
        let app = App::new(Environment::new())
            .window(Window::new("First", || ()))
            .window(Window::new("Second", || ()))
            .on_last_window_closed(LastWindowPolicy::StayResident);
        let harness = assemble_lifecycle(app);
        mount_all(&harness.lifecycle);
        assert_eq!(harness.lifecycle.borrow_state().desktop.windows().len(), 2);

        let cleared = harness.lifecycle.will_terminate(|host| {
            host.cleared_count.set(host.cleared_count.get() + 1);
            host.cleared_count.get()
        });

        assert_eq!(cleared, 1);
        assert!(harness.lifecycle.is_terminating());
        assert!(
            harness
                .lifecycle
                .borrow_state()
                .desktop
                .windows()
                .is_empty()
        );
        let events = harness.log.snapshot();
        assert_eq!(events.len(), 4);
        assert!(events.iter().any(|e| e == "teardown:1"));
        assert!(events.iter().any(|e| e == "drop:1"));
        assert!(events.iter().any(|e| e == "teardown:2"));
        assert!(events.iter().any(|e| e == "drop:2"));
    }

    #[test]
    fn request_required_termination_and_on_last_window_closed_do_not_hold_borrow() {
        let painter =
            Rc::new(OffscreenPainter::select().expect("headless tests need an offscreen painter"));
        // Required termination while a window is open synchronously enters
        // `should_terminate()` and `will_terminate()` (mutably borrowing state).
        let app = App::new(Environment::new())
            .window(Window::new("Main", || ()))
            .on_last_window_closed(LastWindowPolicy::StayResident);
        let harness = assemble_lifecycle_with_painter(app, Rc::clone(&painter));
        mount_all(&harness.lifecycle);

        harness.lifecycle.request_required_termination();
        assert!(harness.lifecycle.is_terminating());
        assert!(
            harness
                .lifecycle
                .borrow_state()
                .desktop
                .windows()
                .is_empty()
        );
        assert_eq!(*harness.replies.borrow(), vec![TerminateReply::Now]);

        // `on_last_window_closed` with no open windows under `LastWindowPolicy::Quit`
        // releases its immutable borrow before requesting required termination.
        let empty_app = App::new(Environment::new()).on_last_window_closed(LastWindowPolicy::Quit);
        let empty_harness = assemble_lifecycle_with_painter(empty_app, painter);
        empty_harness.lifecycle.on_last_window_closed();
        assert!(empty_harness.lifecycle.is_terminating());
        assert_eq!(*empty_harness.replies.borrow(), vec![TerminateReply::Now]);
    }

    #[test]
    fn reentrant_reconcile_declared_window_during_close_and_termination_never_panics() {
        let painter =
            Rc::new(OffscreenPainter::select().expect("headless tests need an offscreen painter"));
        // Reproduces the live `form-example-hydrolysis` panic (#5889): closing
        // the window writes `WindowState::Closed` (enqueueing
        // `reconcile_declared_window`), and `NSWindow.close()` /
        // `NSApplication::terminate:` synchronously enters
        // `on_last_window_closed`, `reconcile_declared_window`,
        // `should_terminate`, and `will_terminate`.
        let window_state = nami::binding(WindowState::Normal);
        let app = App::new(Environment::new())
            .window(Window::new("Form", || ()).state(&window_state))
            .on_last_window_closed(LastWindowPolicy::Quit);
        let harness = assemble_lifecycle_with_painter(app, Rc::clone(&painter));
        mount_all(&harness.lifecycle);

        window_state.set(WindowState::Closed);
        assert_eq!(harness.queued_declared.borrow().len(), 1);

        // 1. `tick_window` reaps the closed window; teardown/drop re-enters
        // `on_last_window_closed`, which fires `app.terminate`, which
        // synchronously runs the queued `reconcile_declared_window`,
        // `should_terminate`, and `will_terminate`.
        harness
            .lifecycle
            .run_host_mutation(|desktop, host, effects| {
                let mut adapter = ReentrantHost {
                    state: host,
                    effects,
                };
                desktop.reap_closed_window(&mut adapter, 1);
            });
        assert!(harness.lifecycle.is_terminating());
        assert!(harness.queued_declared.borrow().is_empty());
        assert_eq!(*harness.replies.borrow(), vec![TerminateReply::Now]);
        assert_eq!(
            harness.log.snapshot(),
            vec![
                "teardown:1".to_owned(),
                "app.terminate".to_owned(),
                "reconcile_declared_window".to_owned(),
                "drop:1".to_owned(),
            ]
        );

        // 2. Direct `request_required_termination` while a declared window
        // close is queued runs `reconcile_declared_window` synchronously
        // inside `app.terminate` without holding an immutable state borrow.
        let window_state = nami::binding(WindowState::Normal);
        let app = App::new(Environment::new())
            .window(Window::new("Form", || ()).state(&window_state))
            .on_last_window_closed(LastWindowPolicy::StayResident);
        let harness = assemble_lifecycle_with_painter(app, Rc::clone(&painter));
        mount_all(&harness.lifecycle);
        window_state.set(WindowState::Closed);
        assert_eq!(harness.queued_declared.borrow().len(), 1);

        harness.lifecycle.request_required_termination();
        assert!(harness.lifecycle.is_terminating());
        assert!(harness.queued_declared.borrow().is_empty());
        assert!(
            harness
                .lifecycle
                .borrow_state()
                .desktop
                .windows()
                .is_empty()
        );
        assert_eq!(*harness.replies.borrow(), vec![TerminateReply::Now]);
        assert!(
            harness
                .log
                .snapshot()
                .contains(&"reconcile_declared_window".to_owned())
        );

        // 3. `should_terminate` (Cmd+Q) holds no state borrow either, so a
        // queued `reconcile_declared_window` runs cleanly around it.
        let window_state = nami::binding(WindowState::Normal);
        let app = App::new(Environment::new())
            .window(Window::new("Form", || ()).state(&window_state))
            .on_last_window_closed(LastWindowPolicy::StayResident);
        let harness = assemble_lifecycle_with_painter(app, painter);
        mount_all(&harness.lifecycle);
        window_state.set(WindowState::Closed);
        assert_eq!(harness.lifecycle.should_terminate(), TerminateReply::Now);
        let pending: Vec<_> = harness.queued_declared.borrow_mut().drain(..).collect();
        for id in pending {
            harness
                .lifecycle
                .run_host_mutation(|desktop, host, effects| {
                    let mut adapter = ReentrantHost {
                        state: host,
                        effects,
                    };
                    desktop.reconcile_declared_window(&mut adapter, id);
                });
        }
        assert!(
            harness
                .lifecycle
                .borrow_state()
                .desktop
                .windows()
                .is_empty()
        );
    }

    #[test]
    fn reentrant_tick_can_reschedule_without_borrowing_controller_state() {
        let app = App::new(Environment::new()).window(Window::new("Main", || ()));
        let harness = assemble_lifecycle(app);
        let weak_self = Rc::downgrade(&harness.lifecycle);

        let _active_borrow = harness.lifecycle.borrow_state_mut();
        assert!(harness.lifecycle.try_borrow_state_mut().is_err());
        assert!(
            weak_self.upgrade().is_some(),
            "weak self-reference upgrades while state is mutably borrowed"
        );
    }
}
