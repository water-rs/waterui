//! Linux desktop controller: one polling loop around the Wayland/X11
//! connection, Hydrolysis's shared executor, and `DesktopState`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::{AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hydrolysis_style::theme::TitlebarButtons;
use nami::Signal as _;
use polling::{Event, Events, Poller};
use waterui_backend_core::app::{App, AppMenuBar, TerminationHost, Windows};
use waterui_backend_core::task::{RefreshRate, RuntimeProbe, monitored_local_executor_with_probes};
use waterui_backend_core::window::{Activation, Monitor, MonitorSelector, WindowState};
use waterui_core::Environment;

use super::wayland::{WaylandConnection, WaylandHostEvent};
use super::window::{FrameQueue, LinuxWindow, LinuxWindowKind, WindowShared};
use super::x11::{X11Connection, X11HostEvent};
use crate::num_cast::f64_as_f32;
use crate::platform::linux_appearance::SystemAppearance as LinuxSystemAppearance;
use crate::platform::linux_locale::SystemLocale as LinuxSystemLocale;
use crate::platform::{
    LinuxPainter, LinuxPresentation, WindowPresentation, validated_window_frame,
};
use crate::renderer::HydrolysisWindowOrigin;
use crate::runner::desktop::placement;
use crate::runner::desktop::{
    AssembledDesktop, DeclaredWindowId, DesktopAssembly, DesktopHost, DesktopSignals, DesktopState,
    prepare_desktop_environment,
};
use crate::runner::host_executor::{EventFdWake, HostMainThreadExecutor, HostWake as _};
use crate::runner::termination::TerminationSignals;
use crate::runner::window::{
    FrameHost, FrameTransaction, RootWindow, RootWindows, RuntimeWindow, WindowFrame,
    handle_input_events_with, render_window, reports_ui_idle, run_frame_transaction,
    self_pace_interval, window_requires_transparency,
};
use crate::text::ParleyEngine;
use crate::time::Instant;

type LinuxExecutor = HostMainThreadExecutor<EventFdWake>;

/// One connected display protocol.
enum LinuxDisplay {
    Wayland(Box<WaylandConnection>),
    X11(Box<X11Connection>),
}

impl core::fmt::Debug for LinuxDisplay {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LinuxDisplay").finish_non_exhaustive()
    }
}

enum DisplayReadGuard {
    None,
    Wayland(wayland_client::backend::ReadEventsGuard),
    PendingEvents,
}

impl LinuxDisplay {
    fn prepare_read(&self) -> DisplayReadGuard {
        match self {
            Self::Wayland(conn) => conn
                .prepare_read()
                .map_or(DisplayReadGuard::PendingEvents, DisplayReadGuard::Wayland),
            Self::X11(_) => DisplayReadGuard::None,
        }
    }

    fn connect() -> Result<Self, String> {
        if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty()) {
            return WaylandConnection::connect().map(|conn| Self::Wayland(Box::new(conn)));
        }
        if std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty()) {
            return X11Connection::connect().map(|conn| Self::X11(Box::new(conn)));
        }
        Err(
            "hydrolysis Linux host requires a display connection: neither WAYLAND_DISPLAY nor DISPLAY is set"
                .to_owned(),
        )
    }

    fn poll_fd(&self) -> std::os::fd::RawFd {
        match self {
            Self::Wayland(conn) => conn.poll_fd(),
            Self::X11(conn) => conn.poll_fd(),
        }
    }

    fn flush(&self) {
        match self {
            Self::Wayland(conn) => conn.flush(),
            Self::X11(conn) => conn.flush(),
        }
    }

    fn scale_factor(&self) -> f64 {
        match self {
            Self::Wayland(_) => 1.0,
            Self::X11(conn) => conn.scale(),
        }
    }

    fn create_window(
        &mut self,
        id: u64,
        window: &RootWindow<ParleyEngine>,
        shared: Rc<WindowShared>,
        popup: bool,
    ) -> Result<LinuxWindowKind, String> {
        match self {
            Self::Wayland(conn) => Ok(LinuxWindowKind::Wayland(Box::new(
                conn.create_window(id, window, &shared, popup),
            ))),
            Self::X11(conn) => conn
                .create_window(id, window, shared, popup)
                .map(|window| LinuxWindowKind::X11(Box::new(window))),
        }
    }

    fn unregister(&mut self, kind: &LinuxWindowKind) {
        match (self, kind) {
            (Self::Wayland(conn), LinuxWindowKind::Wayland(window)) => {
                conn.unregister(window.wl_surface());
            }
            (Self::X11(conn), LinuxWindowKind::X11(window)) => conn.unregister(window.window),
            _ => {}
        }
    }

    fn pointer_position_root(&self) -> Option<(f64, f64)> {
        match self {
            Self::Wayland(_) => None,
            Self::X11(conn) => conn.pointer_position_root(),
        }
    }

    const fn is_wayland(&self) -> bool {
        matches!(self, Self::Wayland(_))
    }

    fn dispatch(
        &mut self,
        readable: bool,
        read_guard: DisplayReadGuard,
    ) -> Vec<LinuxProtocolEvent> {
        let wl_guard = match read_guard {
            DisplayReadGuard::Wayland(guard) => Some(guard),
            DisplayReadGuard::None | DisplayReadGuard::PendingEvents => None,
        };
        match self {
            Self::Wayland(conn) => conn
                .dispatch(readable, wl_guard)
                .into_iter()
                .map(|event| match event {
                    WaylandHostEvent::CloseRequested => LinuxProtocolEvent::CloseRequested,
                    WaylandHostEvent::Focus(id, focused) => LinuxProtocolEvent::Focus(id, focused),
                    WaylandHostEvent::Pointer(id) => LinuxProtocolEvent::Pointer(id),
                    WaylandHostEvent::PointerPress(id) => LinuxProtocolEvent::PointerPress(id),
                })
                .collect(),
            Self::X11(conn) => conn
                .dispatch()
                .into_iter()
                .map(|event| match event {
                    X11HostEvent::CloseRequested => LinuxProtocolEvent::CloseRequested,
                    X11HostEvent::Focus(id, focused) => LinuxProtocolEvent::Focus(id, focused),
                    X11HostEvent::Pointer(id) => LinuxProtocolEvent::Pointer(id),
                    X11HostEvent::PointerPress(id) => LinuxProtocolEvent::PointerPress(id),
                })
                .collect(),
        }
    }

    fn monitors(&self) -> Vec<Monitor> {
        match self {
            Self::Wayland(conn) => conn.monitors(),
            Self::X11(conn) => conn.monitors(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum LinuxProtocolEvent {
    CloseRequested,
    Focus(u64, bool),
    Pointer(u64),
    PointerPress(u64),
}

struct LinuxTerminationHost {
    terminating: Arc<AtomicBool>,
    wake: Arc<EventFdWake>,
}

impl TerminationHost for LinuxTerminationHost {
    fn terminate(&self) {
        self.terminating.store(true, Ordering::Release);
        self.wake.wake();
    }

    fn refuse(&self) {}
}

#[derive(Default)]
struct ControlQueues {
    declared: Vec<DeclaredWindowId>,
    #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
    close: Vec<crate::renderer::WindowId>,
}

struct LinuxHostState {
    display: LinuxDisplay,
    executor: LinuxExecutor,
    frame_queue: FrameQueue,
    painter: Option<LinuxPainter>,
    next_window_id: u64,
    presented_once: HashMap<u64, bool>,
    ready_logged: HashMap<u64, bool>,
    appearance: LinuxSystemAppearance,
    _locale: LinuxSystemLocale,
}

struct LinuxHost<'a> {
    state: &'a mut LinuxHostState,
}

impl DesktopHost for LinuxHost<'_> {
    type WindowId = u64;
    type PlatformWindow = LinuxWindow;

    fn before_mount(&mut self, _env: &Environment) -> bool {
        true
    }

    fn resolve_placement_monitor(
        &self,
        selector: MonitorSelector,
        focused_window: Option<Self::WindowId>,
        _last_pointer_window: Option<Self::WindowId>,
        windows: &HashMap<Self::WindowId, RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) -> Option<Monitor> {
        let monitors = self.state.display.monitors();
        let frames = monitors
            .iter()
            .map(|monitor| {
                let frame = monitor.frame();
                (
                    f64::from(frame.x()),
                    f64::from(frame.y()),
                    f64::from(frame.width()),
                    f64::from(frame.height()),
                )
            })
            .collect::<Vec<_>>();
        let pointer = self.state.display.pointer_position_root();
        let focused = focused_window
            .and_then(|id| windows.get(&id))
            .and_then(|runtime| runtime.platform.screen_origin())
            .and_then(|origin| {
                frames.iter().position(|frame| {
                    placement::frame_contains(*frame, (f64::from(origin.x), f64::from(origin.y)))
                })
            });
        let index = placement::resolve_selector(
            selector,
            &frames,
            (!frames.is_empty()).then_some(0),
            pointer,
            focused,
            self.state.display.is_wayland(),
        )?;
        monitors.get(index).cloned()
    }

    fn create_platform_window(
        &mut self,
        window: &RootWindow<ParleyEngine>,
        env: &Environment,
        activates: bool,
        theme: &Rc<dyn crate::theme::WidgetTheme>,
    ) -> Option<(Self::WindowId, Self::PlatformWindow)> {
        let id = self.state.next_window_id;
        self.state.next_window_id += 1;
        let frame = validated_window_frame(window.frame().snapshot());
        let logical = (frame.width(), frame.height());
        let scale = self.state.display.scale_factor();
        let shared = WindowShared::new(id, self.state.frame_queue.clone(), logical, scale);
        shared.install_titlebar_theme(
            Rc::clone(theme),
            env.clone(),
            window.display_title().snapshot().as_str().to_owned(),
            TitlebarButtons {
                minimize: true,
                maximize: window.is_resizable(),
                close: window.is_closable(),
            },
        );
        let kind =
            match self
                .state
                .display
                .create_window(id, window, Rc::clone(&shared), !activates)
            {
                Ok(kind) => kind,
                Err(error) => {
                    tracing::error!("hydrolysis linux: failed to create window: {error}");
                    return None;
                }
            };
        let handle = match &kind {
            LinuxWindowKind::Wayland(native) => native.raw_handle(),
            LinuxWindowKind::X11(native) => native.raw_handle(),
        };
        let before_present: Rc<dyn Fn()> = match &kind {
            LinuxWindowKind::Wayland(native) => {
                let surface = native.wl_surface().clone();
                let qh = native.qh.clone();
                let shared = Rc::clone(&shared);
                Rc::new(move || {
                    shared.frame_callback_pending.set(true);
                    surface.frame(
                        &qh,
                        smithay_client_toolkit::compositor::FrameCallbackData(surface.clone()),
                    );
                })
            }
            LinuxWindowKind::X11(native) => native.present_callback(),
        };
        let physical = shared.physical_size();
        let transparent = window_requires_transparency(window, env);
        let presentation = LinuxPresentation::open(
            handle,
            self.state.painter.as_ref(),
            physical,
            transparent,
            WindowPresentation::from_parts(window),
            before_present,
        );
        let (surface, painter) = match presentation {
            Ok(parts) => parts,
            Err(error) => {
                tracing::error!("hydrolysis linux: failed to open window presentation: {error}");
                self.state.display.unregister(&kind);
                return None;
            }
        };
        self.state.painter.get_or_insert(painter);
        self.state.presented_once.insert(id, false);
        self.state.ready_logged.insert(id, false);
        Some((
            id,
            LinuxWindow::new(kind, shared, surface, self.state.executor.poster()),
        ))
    }

    fn window_env(&self, platform: &Self::PlatformWindow, base: &Environment) -> Environment {
        platform.window_env(base)
    }

    fn renderer_window_id(&self, id: Self::WindowId) -> crate::renderer::WindowId {
        crate::renderer::WindowId::Runner(id)
    }

    #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
    fn host_window_id(&self, id: crate::renderer::WindowId) -> Option<Self::WindowId> {
        match id {
            crate::renderer::WindowId::Runner(id) => Some(id),
            crate::renderer::WindowId::Orphan => None,
        }
    }

    fn finish_window_mount(
        &mut self,
        _id: Self::WindowId,
        runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
        activates: bool,
        activation: Activation,
    ) {
        #[cfg(feature = "accessibility")]
        {
            let initial = runtime.renderer.take_accessibility_tree_update().expect(
                "hydrolysis linux accessibility: initial tree update missing after initial semantic rebuild",
            );
            runtime.platform.install_accessibility(initial);
        }
        runtime.platform.show_at_mount(activates, activation);
    }

    #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
    fn request_window_close(
        &mut self,
        runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
    ) {
        runtime
            .platform
            .shared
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
            .unwrap_or_else(|| crate::runner::window::runtime_window_origin(runtime))
    }

    fn on_window_removing(
        &mut self,
        _id: Self::WindowId,
        runtime: Option<&RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) {
        if let Some(runtime) = runtime {
            self.state.display.unregister(&runtime.platform.kind);
        }
    }

    fn on_windows_changed(
        &mut self,
        _windows: &HashMap<Self::WindowId, RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) {
    }

    fn on_fatal_gpu_error(&mut self, error: crate::renderer::FrameError) {
        crate::runner::exit_without_gpu(error);
    }
}

struct ControllerState {
    desktop: DesktopState<u64, LinuxWindow>,
    host: LinuxHostState,
}

struct LinuxController {
    state: RefCell<ControllerState>,
    queues: Rc<RefCell<ControlQueues>>,
    signal_pending: Arc<AtomicBool>,
    terminating: Arc<AtomicBool>,
}

impl LinuxController {
    fn mount_pending_windows(&self) {
        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, host } = &mut *state;
        if desktop.windows().is_empty() && !host.appearance.initial_read_done() {
            return;
        }
        let mut adapter = LinuxHost { state: host };
        desktop.mount_pending_windows(&mut adapter);
    }

    fn reconcile_declared_window(&self, id: DeclaredWindowId) {
        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, host } = &mut *state;
        let mut adapter = LinuxHost { state: host };
        desktop.reconcile_declared_window(&mut adapter, id);
    }

    #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
    fn close_window(&self, window: crate::renderer::WindowId) {
        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, host } = &mut *state;
        let mut adapter = LinuxHost { state: host };
        desktop.close_window(&mut adapter, window);
    }

    fn note_protocol_event(&self, event: LinuxProtocolEvent) {
        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, .. } = &mut *state;
        match event {
            LinuxProtocolEvent::CloseRequested => {}
            LinuxProtocolEvent::Focus(id, focused) => {
                desktop.note_window_focus(id, focused);
                #[cfg(feature = "accessibility")]
                if let Some(runtime) = desktop.windows_mut().get_mut(&id)
                    && let Some(accessibility) = &runtime.platform.accessibility
                {
                    accessibility
                        .borrow_mut()
                        .update_window_focus_state(focused);
                }
            }
            LinuxProtocolEvent::Pointer(id) | LinuxProtocolEvent::PointerPress(id) => {
                desktop.note_pointer_window(id);
                if matches!(event, LinuxProtocolEvent::PointerPress(_)) {
                    desktop.dismiss_all_popups();
                }
            }
        }
        desktop.sync_app_phase();
    }

    fn tick_window(&self, id: u64) {
        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, host } = &mut *state;
        let env = desktop.env().clone();
        let executor = host.executor.clone();
        let presented_once = host.presented_once.get(&id).copied().unwrap_or(false);
        let ready_logged = host.ready_logged.get(&id).copied().unwrap_or(false);
        let Some(runtime) = desktop.windows_mut().get_mut(&id) else {
            return;
        };
        runtime.platform.shared.note_frame_dequeued();
        if !runtime.platform.shared.present_ready.get() {
            return;
        }
        let mut frame_host = LinuxFrameHost {
            runtime,
            env,
            executor,
            presented_once,
            ready_logged,
            failed: None,
        };
        let outcome = run_frame_transaction(&mut frame_host, None);
        let frame_done_shared = Rc::clone(&frame_host.runtime.platform.shared);
        host.presented_once.insert(id, frame_host.presented_once);
        host.ready_logged.insert(id, frame_host.ready_logged);
        let failed_error = frame_host.failed.take();
        frame_done_shared.frame_done(&outcome);
        drop(frame_host);

        desktop.flush_cross_window_rebuild_requests();
        let mut adapter = LinuxHost { state: host };
        if let Some(error) = failed_error {
            if let Some(runtime) = desktop.windows_mut().get_mut(&id) {
                runtime.platform.teardown();
            }
            desktop.end_failed_window(&mut adapter, id, error);
            return;
        }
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

    fn drain_control_queues(&self) {
        let declared = {
            let mut queues = self.queues.borrow_mut();
            std::mem::take(&mut queues.declared)
        };
        for id in declared {
            self.reconcile_declared_window(id);
        }
        #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
        {
            let close = {
                let mut queues = self.queues.borrow_mut();
                std::mem::take(&mut queues.close)
            };
            for window in close {
                self.close_window(window);
            }
        }
    }

    fn run_frames(&self) {
        let ids = {
            let state = self.state.borrow();
            state.host.frame_queue.drain()
        };
        for id in ids {
            self.tick_window(id);
        }
        // Deadline and slow-vote pacing. Wayland frame callbacks and X11
        // presentation wake the same queue; this deadline is the floor that
        // gestures, engine `Next::At` values, and X11 software presenters
        // without Present completion events need while visible and animating.
        let now = Instant::now();
        let due = {
            let state = self.state.borrow();
            let is_wayland = state.host.display.is_wayland();
            state
                .desktop
                .windows()
                .iter()
                .filter_map(|(id, runtime)| {
                    let shared = &runtime.platform.shared;
                    let interval = window_pace_interval(shared, is_wayland);
                    let pace_due = interval.is_some_and(|interval| {
                        shared
                            .last_frame
                            .get()
                            .is_none_or(|last| last.elapsed() >= interval)
                    });
                    let deadline_due = shared
                        .deadline
                        .get()
                        .is_some_and(|deadline| deadline <= now);
                    (pace_due || deadline_due).then_some(*id)
                })
                .collect::<Vec<_>>()
        };
        for id in due {
            self.tick_window(id);
        }
    }

    fn next_timeout(&self) -> Option<Duration> {
        let now = Instant::now();
        let state = self.state.borrow();
        let is_wayland = state.host.display.is_wayland();
        state
            .desktop
            .windows()
            .values()
            .filter_map(|runtime| {
                let shared = &runtime.platform.shared;
                let deadline = shared.deadline.get();
                let pace = window_pace_interval(shared, is_wayland).and_then(|interval| {
                    shared
                        .last_frame
                        .get()
                        .and_then(|last| last.checked_add(interval))
                });
                match (deadline, pace) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                }
            })
            .min()
            .map(|instant| instant.checked_duration_since(now).unwrap_or_default())
    }

    #[cfg(feature = "accessibility")]
    fn sync_accessibility_activation(&self) {
        let mut state = self.state.borrow_mut();
        let active = std::rc::Rc::clone(state.desktop.accessibility_active());
        for runtime in state.desktop.windows_mut().values_mut() {
            let Some(accessibility) = &runtime.platform.accessibility else {
                continue;
            };
            for value in accessibility.borrow_mut().take_activation_events() {
                active.set(value);
            }
        }
    }

    fn iteration(&self, display_readable: bool, read_guard: DisplayReadGuard) {
        if self.signal_pending.swap(false, Ordering::AcqRel) {
            let state = self.state.borrow();
            state.desktop.request_required_termination();
        }
        self.drain_control_queues();
        #[cfg(feature = "accessibility")]
        self.sync_accessibility_activation();
        let events = {
            let mut state = self.state.borrow_mut();
            state.host.display.dispatch(display_readable, read_guard)
        };
        for event in events {
            self.note_protocol_event(event);
        }
        {
            let state = self.state.borrow();
            state.host.executor.drain();
        }
        self.run_frames();
        self.mount_pending_windows();
        {
            let mut state = self.state.borrow_mut();
            let ControllerState { desktop, host } = &mut *state;
            let mut adapter = LinuxHost { state: host };
            desktop.remove_closed_windows(&mut adapter);
            host.display.flush();
        }
    }
}

fn window_pace_interval(shared: &WindowShared, is_wayland: bool) -> Option<Duration> {
    if !shared.wants_next_frame.get() {
        return None;
    }
    let refresh_hz = shared.refresh_rate_hz().unwrap_or(60.0).max(1.0);
    if let Some(interval) = self_pace_interval(shared.frame_rate_vote.get(), f64_as_f32(refresh_hz))
    {
        return Some(interval);
    }
    (!is_wayland).then(|| Duration::from_secs_f64(1.0 / refresh_hz))
}

struct LinuxFrameHost<'a> {
    runtime: &'a mut RuntimeWindow<LinuxWindow, ParleyEngine>,
    env: Environment,
    executor: LinuxExecutor,
    presented_once: bool,
    ready_logged: bool,
    failed: Option<crate::renderer::FrameError>,
}

impl FrameHost for LinuxFrameHost<'_> {
    type Platform = LinuxWindow;
    type Engine = ParleyEngine;

    fn parts(&mut self) -> (&mut RuntimeWindow<LinuxWindow, ParleyEngine>, &Environment) {
        (self.runtime, &self.env)
    }

    fn frame_transaction(&self) -> &FrameTransaction {
        self.runtime.platform.shared.transaction()
    }

    fn drain_executor(&self) {
        self.executor.drain();
    }

    fn before_input(&mut self) {
        self.runtime.sync_occlusion_and_post_restore();
        #[cfg(feature = "accessibility")]
        if let Some(accessibility) = self.runtime.platform.accessibility.clone() {
            accessibility
                .borrow_mut()
                .perform_actions(self.runtime, &self.env);
        }
    }

    fn dispatch_input(&mut self) -> bool {
        handle_input_events_with(self.runtime, &self.env, |runtime, env| {
            #[cfg(any(feature = "menu", feature = "color-picker"))]
            {
                let origin = runtime
                    .platform
                    .screen_origin()
                    .unwrap_or_else(|| crate::runner::window::runtime_window_origin(runtime));
                env.extending(origin)
            }
            #[cfg(not(any(feature = "menu", feature = "color-picker")))]
            {
                let _ = runtime;
                env.clone()
            }
        })
    }

    fn frame_in_flight(&self) -> bool {
        self.runtime.platform.shared.frame_callback_pending.get()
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

    fn take_redraw_pending(platform: &LinuxWindow) -> bool {
        platform.shared.take_redraw_pending()
    }

    fn closing_redraw_pending(&mut self) -> bool {
        if self.frame_in_flight() {
            return self.runtime.platform.shared.has_redraw_pending();
        }
        self.runtime.platform.shared.take_redraw_pending()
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
        } else {
            self.runtime
                .platform
                .shared
                .frame_callback_pending
                .set(false);
        }
    }

    fn notify_close(&mut self) {}

    fn publish(&mut self, _flushed: bool) {
        #[cfg(feature = "accessibility")]
        if let Some(accessibility) = self.runtime.platform.accessibility.clone() {
            accessibility.borrow_mut().publish(self.runtime);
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
                target: "waterui::hydrolysis::linux",
                "hydrolysis linux: first frame presented; ui idle"
            );
            self.ready_logged = true;
        }
    }
}

fn make_executor(
    inspector_probe: Option<Arc<dyn RuntimeProbe>>,
) -> (LinuxExecutor, Arc<EventFdWake>) {
    // SAFETY: a non-blocking close-on-exec eventfd cannot stall the writer
    // and does not leak into child processes.
    let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    assert!(
        raw >= 0,
        "eventfd failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `raw` is nonnegative and therefore owned here.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let executor = LinuxExecutor::new(EventFdWake::new(fd));
    let wake = Arc::clone(executor.wake());
    let _ = executor_core::try_init_local_executor(monitored_local_executor_with_probes(
        executor.clone(),
        RefreshRate::HEADLESS,
        inspector_probe,
    ));
    (executor, wake)
}

fn drain_eventfd(fd: std::os::fd::RawFd) {
    let mut value = 0u64;
    loop {
        // SAFETY: fd is the live executor eventfd and `value` is writable.
        let result = unsafe { libc::eventfd_read(fd, &raw mut value) };
        if result != 0 {
            break;
        }
    }
}

/// Runs `app` on the Linux Wayland or X11 host.
#[expect(
    clippy::too_many_lines,
    reason = "the host entry point wires the executor, display, termination and poll loop in ownership order"
)]
pub fn run<W: Windows, M: AppMenuBar>(
    app: impl FnOnce(Environment) -> App<W, M>,
    env: &Environment,
    style: impl crate::Style,
) {
    crate::runner::init_tracing();
    #[cfg(hydrolysis_inspector)]
    let (_main_thread_context, inspector) = crate::runner::init_main_thread_executors();
    #[cfg(not(hydrolysis_inspector))]
    let _main_thread_context = crate::runner::init_global_executor();
    #[cfg(hydrolysis_inspector)]
    let inspector_probe = inspector
        .as_ref()
        .map(|inspector| inspector.task_probe() as Arc<dyn RuntimeProbe>);
    #[cfg(not(hydrolysis_inspector))]
    let inspector_probe = None;
    let (executor, wake) = make_executor(inspector_probe);

    let display = match LinuxDisplay::connect() {
        Ok(display) => display,
        Err(error) => {
            tracing::error!("{error}");
            std::process::exit(1);
        }
    };

    let appearance_wake = executor.poster();
    let appearance = LinuxSystemAppearance::observe(&executor, move || {
        appearance_wake.post(|| {});
    });
    let locale = LinuxSystemLocale::observe(&executor);
    waterui_locale::start_system_locale_listener();

    let prepared = prepare_desktop_environment(
        env,
        &style,
        appearance.scheme(),
        waterui_structural_transition::ReduceMotion::new(appearance.reduce_motion()),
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

    let queues = Rc::new(RefCell::new(ControlQueues::default()));
    let signals = DesktopSignals {
        pending_window: {
            let poster = executor.poster();
            Rc::new(move || poster.post(|| {}))
        },
        declared_state_changed: {
            let poster = executor.poster();
            let queues = Rc::clone(&queues);
            Rc::new(move |id| {
                queues.borrow_mut().declared.push(id);
                poster.post(|| {});
            })
        },
        #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
        close_window: {
            let poster = executor.poster();
            let queues = Rc::clone(&queues);
            Rc::new(move |window| {
                #[cfg(all(hydrolysis_closable_windows, feature = "menu"))]
                {
                    queues.borrow_mut().close.push(window);
                    poster.post(|| {});
                }
                #[cfg(not(all(hydrolysis_closable_windows, feature = "menu")))]
                let _ = window;
            })
        },
    };

    let terminating = Arc::new(AtomicBool::new(false));
    let termination_host = LinuxTerminationHost {
        terminating: Arc::clone(&terminating),
        wake: Arc::clone(&wake),
    };

    let AssembledDesktop {
        state: desktop,
        #[cfg(feature = "menu")]
            menu_items: _,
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

    let host = LinuxHostState {
        display,
        executor,
        frame_queue: FrameQueue::new(Arc::clone(&wake)),
        painter: None,
        next_window_id: 1,
        presented_once: HashMap::new(),
        ready_logged: HashMap::new(),
        appearance,
        _locale: locale,
    };
    let controller = Rc::new(LinuxController {
        state: RefCell::new(ControllerState { desktop, host }),
        queues,
        signal_pending: Arc::new(AtomicBool::new(false)),
        terminating: Arc::clone(&terminating),
    });

    let poster = {
        let state = controller.state.borrow();
        state.host.executor.poster()
    };
    let signal_pending = Arc::clone(&controller.signal_pending);
    let signal_wake = Arc::clone(&wake);
    let _termination_signals = TerminationSignals::install(move |signal| {
        tracing::info!(?signal, "hydrolysis linux: termination signal received");
        signal_pending.store(true, Ordering::Release);
        signal_wake.wake();
    })
    .inspect_err(|error| {
        tracing::error!("hydrolysis linux: failed to watch termination signals: {error}");
    })
    .ok();
    let _ = poster;

    controller.mount_pending_windows();

    let poller = Poller::new().expect("hydrolysis linux: failed to create the display poller");
    let wake_fd = wake.fd().as_raw_fd();
    let display_fd = {
        let state = controller.state.borrow();
        state.host.display.poll_fd()
    };
    let wake_borrowed = wake.fd();
    // SAFETY: both raw descriptors are owned by live controller state for the
    // whole loop registration lifetime.
    let display_borrowed = unsafe { BorrowedFd::borrow_raw(display_fd) };
    // SAFETY: the raw protocol object, connection and output pointers used
    // by this call remain live for its duration.
    unsafe {
        poller
            .add(&wake_borrowed, Event::readable(0))
            .expect("hydrolysis linux: failed to poll the executor wake fd");
        poller
            .add(&display_borrowed, Event::readable(1))
            .expect("hydrolysis linux: failed to poll the display fd");
    }
    let mut events = Events::new();
    while !controller.terminating.load(Ordering::Acquire) {
        events.clear();
        let read_guard = {
            let state = controller.state.borrow();
            state.host.display.flush();
            state.host.display.prepare_read()
        };
        let mut display_readable = false;
        let mut wake_readable = false;
        if !matches!(read_guard, DisplayReadGuard::PendingEvents) {
            let timeout = controller.next_timeout();
            let wait_result = poller.wait(&mut events, timeout);
            if let Err(error) = wait_result
                && error.kind() != std::io::ErrorKind::Interrupted
            {
                tracing::error!("hydrolysis linux: display poll failed: {error}");
                break;
            }
            for event in events.iter() {
                match event.key {
                    0 => wake_readable = true,
                    1 => display_readable = true,
                    _ => {}
                }
            }
            if wake_readable {
                drain_eventfd(wake_fd);
            }
        }
        controller.iteration(display_readable, read_guard);
        let _ = poller.modify(wake_borrowed, Event::readable(0));
        let _ = poller.modify(display_borrowed, Event::readable(1));
    }
    waterui_locale::shutdown_current_thread_runtime_locale_state();
}

#[cfg(test)]
mod tests {
    use std::os::fd::FromRawFd as _;
    use std::sync::Arc;
    use std::time::Duration;

    use waterui_frame_rate::FrameRate;

    use super::window_pace_interval;
    use crate::runner::host_executor::EventFdWake;
    use crate::runner::linux::window::{FrameQueue, WindowShared};

    fn test_window_shared() -> std::rc::Rc<WindowShared> {
        // SAFETY: creating a private non-blocking close-on-exec eventfd owned by this test.
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        assert!(raw >= 0, "eventfd failed");
        // SAFETY: `raw` is a newly created valid fd owned exclusively here.
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
        let wake = Arc::new(EventFdWake::new(fd));
        WindowShared::new(1, FrameQueue::new(wake), (400.0, 300.0), 1.0)
    }

    #[test]
    fn window_shared_starts_with_open_wake_gate_and_tracks_occlusion() {
        let shared = test_window_shared();
        assert!(
            shared.transaction().may_post(),
            "new Linux windows must start with an open wake gate before the first transaction"
        );
        shared.set_occluded(true);
        assert!(!shared.transaction().may_post());
        shared.set_occluded(false);
        assert!(shared.transaction().may_post());
    }

    #[test]
    fn window_pace_interval_stops_when_idle_and_respects_wayland_frame_callbacks() {
        let shared = test_window_shared();
        shared.set_refresh_rate_hz(Some(60.0));
        shared.frame_rate_vote.set(Some(FrameRate::fixed(30.0)));
        shared.wants_next_frame.set(false);
        assert_eq!(window_pace_interval(&shared, false), None);
        assert_eq!(window_pace_interval(&shared, true), None);

        shared.wants_next_frame.set(true);
        let slow_x11 = window_pace_interval(&shared, false);
        let slow_wayland = window_pace_interval(&shared, true);
        assert!(slow_x11.is_some_and(|d| d >= Duration::from_millis(30)));
        assert_eq!(slow_x11, slow_wayland);

        shared.frame_rate_vote.set(None);
        assert_eq!(
            window_pace_interval(&shared, true),
            None,
            "Wayland relies on wl_surface::frame callbacks rather than timer self-pacing"
        );
        assert!(
            window_pace_interval(&shared, false)
                .is_some_and(|d| d >= Duration::from_millis(15) && d <= Duration::from_millis(18)),
            "X11 paces visible continuous frames at the display refresh interval"
        );
    }
}
