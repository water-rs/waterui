//! Hydrolysis's native Windows host: Win32 windows and message loop,
//! `DirectComposition` presentation, compositor-clock pacing, keyboard/pointer
//! input, IME and accessibility.

#[cfg(feature = "accessibility")]
mod accessibility;
mod clock_api;
mod ime;
mod input;
mod pacing;
mod surface;
mod window;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use nami::{Binding, Signal as _};
use waterui_backend_core::app::{App, AppMenuBar, TerminationHost, Windows};
use waterui_backend_core::window::{Activation, Monitor, MonitorSelector, WindowState};
use waterui_core::Environment;
use waterui_structural_transition::ReduceMotion;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, NTSTATUS, WPARAM};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Shutdown::ShutdownBlockReasonDestroy;
use windows::Win32::System::Threading::{GetCurrentProcessId, INFINITE};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::Pointer::EnableMouseInPointer;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EVENT_OBJECT_CLOAKED,
    EVENT_OBJECT_UNCLOAKED, GWLP_USERDATA, GetWindowLongPtrW, HCURSOR, HICON, HWND_MESSAGE, MSG,
    MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, OBJID_WINDOW, PM_REMOVE, PeekMessageW,
    PostMessageW, PostQuitMessage, QS_ALLINPUT, RegisterClassExW, SetWindowLongPtrW,
    TranslateAcceleratorW, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WINEVENT_OUTOFCONTEXT,
    WM_NCDESTROY, WNDCLASSEXW,
};
use windows::core::{PCWSTR, w};

use self::clock_api::Win11ClockApi;
use self::pacing::CompositorPacer;
use self::surface::Win32Painter;
use self::window::Win32HostWindow;
use super::desktop::{
    AssembledDesktop, DeclaredWindowId, DesktopAssembly, DesktopHost, DesktopSignals, DesktopState,
    prepare_desktop_environment,
};
use super::host_executor::{HostMainThreadExecutor, HostWake};
#[cfg(any(feature = "menu", feature = "color-picker"))]
use super::window::runtime_window_origin;
use super::window::{
    FrameHost, FrameTransaction, RootWindows, RuntimeWindow, WindowFrame, handle_input_events_with,
    render_window, reports_ui_idle, run_frame_transaction,
};
use crate::text::ParleyEngine;

pub(super) const WM_APP_WAKE: u32 = 0x0400 + 0x100;
pub(super) const WM_APP_FRAME: u32 = 0x0400 + 0x101;
const WM_APP_HOST_NOTIFICATION: u32 = 0x0400 + 0x102;
pub(super) const WM_APP_WINDOW_REDRAW: u32 = 0x0400 + 0x103;
const WM_APP_VISIBILITY_CHANGED: u32 = 0x0400 + 0x104;

pub(super) const fn hwnd_from_usize(value: usize) -> HWND {
    HWND(value as *mut core::ffi::c_void)
}

pub(super) fn dpi_scale(dpi: u32) -> f64 {
    f64::from(dpi) / 96.0
}

pub(super) const fn wparam(value: usize) -> WPARAM {
    WPARAM(value)
}

pub(super) const fn lparam(value: isize) -> LPARAM {
    LPARAM(value)
}

/// The cross-thread executor wake: a coalesced posted window message. Because
/// it is a posted window message, the modal loops Windows runs during move,
/// resize and menu tracking continue to dispatch it.
#[derive(Debug)]
pub(super) struct Win32Wake {
    hwnd: usize,
    posted: AtomicBool,
}

impl Win32Wake {
    fn new(hwnd: HWND) -> Self {
        Self {
            hwnd: hwnd.0 as usize,
            posted: AtomicBool::new(false),
        }
    }

    fn note_dispatched(&self) {
        self.posted.store(false, Ordering::Release);
    }
}

impl HostWake for Win32Wake {
    fn wake(&self) {
        if self.posted.swap(true, Ordering::AcqRel) {
            return;
        }
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        let _ = unsafe {
            PostMessageW(
                Some(hwnd_from_usize(self.hwnd)),
                WM_APP_WAKE,
                wparam(0),
                lparam(0),
            )
        };
    }
}

type Win32Executor = HostMainThreadExecutor<Win32Wake>;

pub(super) type Notifications = Rc<Mutex<Vec<HostNotification>>>;

#[derive(Debug, Clone, Copy)]
pub(super) enum HostNotification {
    PointerPress(u64),
    PointerMove(u64),
    ApplicationDeactivated,
    FocusChanged(u64, bool),
    PlatformState(u64, WindowState),
    VisibilityChanged(u64),
    SettingsChanged,
}

pub(super) fn post_host_notification(
    notifications: &Notifications,
    message_hwnd: HWND,
    notification: HostNotification,
) {
    notifications
        .lock()
        .expect("hydrolysis Win32 host notification queue poisoned")
        .push(notification);
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    let _ = unsafe {
        PostMessageW(
            Some(message_hwnd),
            WM_APP_HOST_NOTIFICATION,
            wparam(0),
            lparam(0),
        )
    };
}

fn drain_notifications(notifications: &Notifications) -> Vec<HostNotification> {
    std::mem::take(
        &mut *notifications
            .lock()
            .expect("hydrolysis Win32 host notification queue poisoned"),
    )
}

/// The Windows build on which `DWMWA_SYSTEMBACKDROP_TYPE` exists: Windows 11 22H2.
const SYSTEM_BACKDROP_BUILD: u32 = 22621;

fn os_version() -> (u32, u32) {
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: u32::try_from(size_of::<OSVERSIONINFOW>()).unwrap_or(u32::MAX),
        ..Default::default()
    };
    // SAFETY: `info` is a live `OSVERSIONINFOW` whose `dwOSVersionInfoSize` is set.
    let status = unsafe { RtlGetVersion(&raw mut info) };
    assert_eq!(
        status,
        NTSTATUS(0),
        "hydrolysis Win32 could not determine the Windows version"
    );
    (info.dwMajorVersion, info.dwBuildNumber)
}

/// Applies or clears the DWM acrylic system backdrop (`DWMSBT_TRANSIENTWINDOW`)
/// that blurs what lies behind a translucent behind-window `Material` window on
/// Windows 11 22H2 and later, extending the frame across the whole client area
/// while active and restoring `full_size` margins when cleared. Older builds
/// keep the translucent, unblurred window.
pub(super) fn set_backdrop(hwnd: HWND, blur: bool, full_size: bool) {
    use windows::Win32::Graphics::Dwm::{
        DWMSBT_NONE, DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
        DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
    };
    use windows::Win32::UI::Controls::MARGINS;

    let (major, build) = os_version();
    if major < 10 || (major == 10 && build < SYSTEM_BACKDROP_BUILD) {
        return;
    }

    let value = if blur {
        DWMSBT_TRANSIENTWINDOW
    } else {
        DWMSBT_NONE
    };
    // SAFETY: `hwnd` is owned by the live `Win32HostWindow`, and `value` is a
    // valid `DWM_SYSTEMBACKDROP_TYPE` of size `size_of_val(&value)`.
    unsafe {
        if let Err(error) = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            std::ptr::from_ref(&value).cast::<c_void>(),
            u32::try_from(size_of_val(&value)).unwrap_or(u32::MAX),
        ) {
            tracing::debug!("hydrolysis Win32 backdrop update failed: {error}");
            return;
        }
        let margins = if blur {
            MARGINS {
                cxLeftWidth: -1,
                cxRightWidth: -1,
                cyTopHeight: -1,
                cyBottomHeight: -1,
            }
        } else {
            MARGINS {
                cxLeftWidth: 0,
                cxRightWidth: 0,
                cyTopHeight: i32::from(full_size),
                cyBottomHeight: 0,
            }
        };
        if let Err(error) = DwmExtendFrameIntoClientArea(hwnd, &raw const margins) {
            tracing::debug!("hydrolysis Win32 DwmExtendFrameIntoClientArea failed: {error}");
        }
    }
}

/// Per-host state held beside [`DesktopState`].
struct Win32HostState {
    executor: Win32Executor,
    painter: Option<Win32Painter>,
    next_window_id: u64,
    notifications: Notifications,
    message_hwnd: HWND,
    pacer: Arc<CompositorPacer>,
    class_name: PCWSTR,
    instance: HINSTANCE,
    presented_once: HashMap<u64, bool>,
    ready_logged: HashMap<u64, bool>,
    hwnds: HashMap<u64, isize>,
    windows_boosted: bool,
    clock_api: Arc<Win11ClockApi>,
    appearance: Binding<waterui_controls::theme::ColorScheme>,
    reduce_motion: Binding<bool>,
    #[cfg(feature = "accessibility")]
    accessibility_active: Option<Rc<Cell<bool>>>,
    #[cfg(feature = "menu")]
    native_menu_bar: crate::platform::native_menu_bar::NativeMenuBar,
}

/// Adapts [`Win32HostState`] to [`DesktopHost`] for one mutable borrow.
struct Win32Host<'a> {
    state: &'a mut Win32HostState,
}

impl DesktopHost for Win32Host<'_> {
    type WindowId = u64;
    type PlatformWindow = Win32HostWindow;

    fn before_mount(&mut self, _env: &Environment) -> bool {
        self.state.painter.is_some()
    }

    fn resolve_placement_monitor(
        &self,
        selector: MonitorSelector,
        focused_window: Option<Self::WindowId>,
        last_pointer_window: Option<Self::WindowId>,
        windows: &HashMap<Self::WindowId, RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) -> Option<Monitor> {
        placement::resolve_placement_monitor(selector, focused_window, last_pointer_window, windows)
    }

    fn create_platform_window(
        &mut self,
        window: &super::window::RootWindow<ParleyEngine>,
        env: &Environment,
        activates: bool,
        _theme: &Rc<dyn crate::theme::WidgetTheme>,
    ) -> Option<(Self::WindowId, Self::PlatformWindow)> {
        let painter = self.state.painter.clone()?;
        let id = self.state.next_window_id;
        self.state.next_window_id += 1;
        let platform = Win32HostWindow::create(
            id,
            painter,
            window,
            env,
            activates,
            self.state.executor.poster(),
            Rc::clone(&self.state.notifications),
            self.state.message_hwnd,
            Arc::clone(&self.state.pacer),
            self.state.class_name,
            self.state.instance,
            #[cfg(feature = "accessibility")]
            self.state.accessibility_active.clone(),
        );
        self.state.presented_once.insert(id, false);
        self.state.ready_logged.insert(id, false);
        self.state.hwnds.insert(id, platform.hwnd().0 as isize);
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
        #[cfg(feature = "menu")]
        self.state.native_menu_bar.attach_hwnd(
            runtime.platform.hwnd().0 as isize,
            crate::renderer::WindowId::Runner(id),
        );
        if runtime.window.state().snapshot() != WindowState::Closed {
            runtime.platform.show_at_mount(activates, activation);
        }
        let occluded = runtime.platform.is_occluded();
        runtime.set_hidden(occluded);
        runtime
            .platform
            .shared()
            .transaction()
            .sync_occlusion(occluded);
        if occluded {
            runtime.platform.shared().stop_pacing();
        }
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
    ) -> crate::renderer::HydrolysisWindowOrigin {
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
        #[cfg(feature = "menu")]
        if let Some(hwnd) = self.state.hwnds.get(&id) {
            self.state.native_menu_bar.detach_hwnd(*hwnd);
        }
        self.state.hwnds.remove(&id);
        self.state.presented_once.remove(&id);
        self.state.ready_logged.remove(&id);
    }

    fn on_windows_changed(
        &mut self,
        _windows: &HashMap<Self::WindowId, RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) {
    }
}

fn request_painter() -> Win32Painter {
    #[cfg(all(hydrolysis_gpu_painter, not(hydrolysis_cpu_painter)))]
    let gpu = pollster::block_on(crate::platform::EngineGpuContext::request(
        "hydrolysis win32",
    ));
    #[cfg(hydrolysis_both_painters)]
    let gpu = pollster::block_on(crate::platform::EngineGpuContext::request_hardware(
        "hydrolysis win32",
    ));
    #[cfg(all(hydrolysis_gpu_painter, not(hydrolysis_cpu_painter)))]
    match gpu {
        Ok(gpu) => Win32Painter::Gpu(gpu),
        Err(error) => crate::runner::exit_without_gpu(error),
    }
    #[cfg(hydrolysis_cpu_painter)]
    {
        #[cfg(hydrolysis_both_painters)]
        match gpu {
            Ok(Some(gpu)) => return Win32Painter::Gpu(gpu),
            Ok(None) => {
                tracing::info!(
                    "hydrolysis Win32 has no hardware GPU adapter; using the Cherenkov CPU painter"
                );
            }
            Err(error) => {
                tracing::warn!(%error, "hydrolysis Win32 GPU unavailable; using the Cherenkov CPU painter");
            }
        }
        let engine = crate::engine::RasterEngineState::new().unwrap_or_else(|error| {
            panic!("hydrolysis Win32 could not start the Cherenkov CPU engine: {error}")
        });
        Win32Painter::Cpu(engine)
    }
}

struct ControllerState {
    desktop: DesktopState<u64, Win32HostWindow>,
    host: Win32HostState,
}

#[derive(Default)]
struct ControlQueues {
    pending_windows: bool,
    declared: Vec<DeclaredWindowId>,
    #[cfg(feature = "menu")]
    close: Vec<crate::renderer::WindowId>,
}

/// Process-wide Win32 desktop controller.
struct Win32Controller {
    state: RefCell<ControllerState>,
    queues: Rc<RefCell<ControlQueues>>,
    terminating: Cell<bool>,
}

impl Win32Controller {
    fn start(&self) {
        let painter = request_painter();
        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, host } = &mut *state;
        host.painter = Some(painter);
        let mut adapter = Win32Host { state: host };
        desktop.mount_pending_windows(&mut adapter);
        desktop.sync_app_phase();
        desktop.exit_if_last_window_closed();
    }

    fn drain_control_queues(&self) {
        if self.terminating.get() || self.state.try_borrow().is_err() {
            return;
        }
        let (pending_windows, declared) = {
            let mut queues = self.queues.borrow_mut();
            let pending_windows = std::mem::take(&mut queues.pending_windows);
            let declared = std::mem::take(&mut queues.declared);
            (pending_windows, declared)
        };
        if pending_windows {
            self.mount_pending_windows();
        }
        for id in declared {
            self.reconcile_declared_window(id);
        }
        #[cfg(feature = "menu")]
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

    fn mount_pending_windows(&self) {
        if self.terminating.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, host } = &mut *state;
        let mut adapter = Win32Host { state: host };
        desktop.mount_pending_windows(&mut adapter);
    }

    fn reconcile_declared_window(&self, id: DeclaredWindowId) {
        if self.terminating.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, host } = &mut *state;
        let mut adapter = Win32Host { state: host };
        desktop.reconcile_declared_window(&mut adapter, id);
    }

    #[cfg(feature = "menu")]
    fn close_window(&self, source: crate::renderer::WindowId) {
        if self.terminating.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, host } = &mut *state;
        let mut adapter = Win32Host { state: host };
        desktop.close_window(&mut adapter, source);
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
        let mut adapter = Win32Host { state: host };
        desktop.remove_closed_windows(&mut adapter);
    }

    fn on_window_focus_changed(&self, id: u64, focused: bool) {
        if self.terminating.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        state.desktop.note_window_focus(id, focused);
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
            let mut adapter = Win32Host { state: host };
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

    fn on_hwnd_visibility_changed(&self, hwnd: isize) {
        if self.terminating.get() {
            return;
        }
        let id = {
            let state = self.state.borrow();
            state
                .host
                .hwnds
                .iter()
                .find_map(|(&id, &candidate)| (candidate == hwnd).then_some(id))
        };
        if let Some(id) = id {
            self.on_window_visibility_changed(id);
        }
    }

    fn on_window_visibility_changed(&self, id: u64) {
        if self.terminating.get() {
            return;
        }
        let mut state = self.state.borrow_mut();
        let Some(runtime) = state.desktop.windows_mut().get_mut(&id) else {
            return;
        };
        let occluded = runtime.platform.is_occluded();
        if occluded {
            runtime.set_hidden(true);
            let shared = runtime.platform.shared();
            shared.transaction().sync_occlusion(true);
            shared.stop_pacing();
        } else {
            let was_hidden = runtime.is_hidden();
            runtime.set_hidden(false);
            let shared = runtime.platform.shared();
            shared.transaction().sync_occlusion(false);
            if was_hidden {
                shared.request_redraw();
            }
        }
    }

    #[cfg(feature = "menu")]
    fn menu_accelerator_table(
        &self,
        hwnd: HWND,
    ) -> Option<windows::Win32::UI::WindowsAndMessaging::HACCEL> {
        self.state
            .borrow()
            .host
            .native_menu_bar
            .accelerator_table(hwnd.0 as isize)
    }

    #[cfg(feature = "menu")]
    fn pump_menu_events(&self) {
        self.state.borrow().host.native_menu_bar.pump_menu_events();
    }

    fn drain_host_notifications(&self) {
        let notifications = self.state.borrow().host.notifications.clone();
        for notification in drain_notifications(&notifications) {
            match notification {
                HostNotification::PointerPress(id) => self.on_window_pointer_press(id),
                HostNotification::PointerMove(id) => self.on_window_pointer_move(id),
                HostNotification::ApplicationDeactivated => self.dismiss_all_popups(),
                HostNotification::FocusChanged(id, focused) => {
                    self.on_window_focus_changed(id, focused);
                }
                HostNotification::PlatformState(id, target) => {
                    self.on_window_platform_state(id, target);
                }
                HostNotification::VisibilityChanged(id) => {
                    self.on_window_visibility_changed(id);
                }
                HostNotification::SettingsChanged => self.refresh_system_settings(),
            }
        }
    }

    /// Runs one frame transaction for `id`, then reconciles pending windows,
    /// cross-window rebuilds and closures, exactly as the other desktop hosts.
    fn tick_window(&self, id: u64) {
        if self.terminating.get() {
            return;
        }
        let (outcome, shared, failed_error) = {
            let Ok(mut state) = self.state.try_borrow_mut() else {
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
            let mut frame_host = Win32FrameHost {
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
            #[cfg(feature = "menu")]
            if let Some(hwnd) = host.hwnds.get(&id) {
                host.native_menu_bar.detach_hwnd(*hwnd);
            }
            if let Some(runtime) = desktop.windows_mut().get_mut(&id) {
                runtime.platform.teardown();
            }
            let mut adapter = Win32Host { state: host };
            desktop.end_failed_window(&mut adapter, id, error);
            return;
        }

        desktop.flush_cross_window_rebuild_requests();
        if outcome.should_close {
            #[cfg(feature = "menu")]
            if let Some(hwnd) = host.hwnds.get(&id) {
                host.native_menu_bar.detach_hwnd(*hwnd);
            }
            if let Some(runtime) = desktop.windows_mut().get_mut(&id) {
                runtime.platform.teardown();
            }
        }
        let mut adapter = Win32Host { state: host };
        if outcome.should_close {
            desktop.reap_closed_window(&mut adapter, id);
        }
        if desktop.has_pending_windows() {
            desktop.mount_pending_windows(&mut adapter);
        }
        desktop.remove_closed_windows(&mut adapter);
    }

    fn tick_due_windows(&self) {
        self.drain_host_notifications();
        let now = crate::time::Instant::now();
        let ids: Vec<u64> = {
            let state = self.state.borrow();
            state
                .desktop
                .windows()
                .iter()
                .filter_map(|(id, runtime)| {
                    runtime.platform.shared().frame_due_at(now).then_some(*id)
                })
                .collect()
        };
        for id in ids {
            self.tick_window(id);
        }
    }

    fn next_frame_wait_ms(&self) -> u32 {
        let now = crate::time::Instant::now();
        let state = self.state.borrow();
        let Some(deadline) = state
            .desktop
            .windows()
            .values()
            .filter_map(|runtime| runtime.platform.shared().next_frame_deadline())
            .min()
        else {
            return INFINITE;
        };
        if deadline <= now {
            0
        } else {
            let millis = deadline.duration_since(now).as_millis();
            u32::try_from(millis.min(1_000)).unwrap_or(1_000)
        }
    }

    fn sync_compositor_boost(&self) {
        let (want_boost, boosted) = {
            let state = self.state.borrow();
            let want = state.desktop.windows().values().any(|runtime| {
                let peak = runtime
                    .refresh_rate_hz
                    .map_or(60.0, crate::num_cast::f64_as_f32);
                super::window::should_boost_windows_clock(runtime.effective_frame_rate_vote(), peak)
            });
            (want, state.host.windows_boosted)
        };
        if want_boost == boosted {
            return;
        }
        let api = Arc::clone(&self.state.borrow().host.clock_api);
        match api.boost_compositor_clock(want_boost) {
            Ok(()) => {
                self.state.borrow_mut().host.windows_boosted = want_boost;
            }
            Err(error) => tracing::warn!(
                want_boost,
                "hydrolysis Win32 DCompositionBoostCompositorClock failed: {error}"
            ),
        }
    }

    fn refresh_system_settings(&self) {
        let (appearance, reduce_motion) = {
            let state = self.state.borrow();
            (
                state.host.appearance.clone(),
                state.host.reduce_motion.clone(),
            )
        };
        crate::theme::sync_color_scheme(&appearance, query_system_appearance());
        let reduced = query_reduce_motion();
        if reduce_motion.snapshot() != reduced {
            reduce_motion.set(reduced);
        }
    }

    fn shutdown(&self) {
        self.terminating.set(true);
        let mut state = self.state.borrow_mut();
        let ControllerState { desktop, host } = &mut *state;
        for runtime in desktop.windows_mut().values_mut() {
            #[cfg(feature = "menu")]
            host.native_menu_bar
                .detach_hwnd(runtime.platform.hwnd().0 as isize);
            runtime.platform.teardown();
        }
        desktop.windows_mut().clear();
        host.executor.drain();
    }
}

/// Adapts one mounted Win32 window into [`FrameHost`].
struct Win32FrameHost<'a> {
    runtime: &'a mut RuntimeWindow<Win32HostWindow, ParleyEngine>,
    env: Environment,
    executor: Win32Executor,
    presented_once: bool,
    ready_logged: bool,
    failed: Option<crate::renderer::FrameError>,
}

impl FrameHost for Win32FrameHost<'_> {
    type Platform = Win32HostWindow;
    type Engine = ParleyEngine;

    fn parts(
        &mut self,
    ) -> (
        &mut RuntimeWindow<Win32HostWindow, ParleyEngine>,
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
        self.runtime.sync_occlusion_and_post_restore();
        #[cfg(any(feature = "text-field", feature = "secure-field"))]
        ime::flush_pending_ops(self.runtime);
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

    fn take_redraw_pending(platform: &Self::Platform) -> bool {
        platform.shared().take_redraw_pending()
    }

    fn render(&mut self) -> bool {
        self.runtime.platform.sync_surface_size();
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
            ime::publish_editing_snapshot(self.runtime.platform.hwnd(), snapshot);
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
                target: "waterui::hydrolysis::windows",
                "hydrolysis Win32: first frame presented; ui idle"
            );
            self.ready_logged = true;
        }
    }
}

mod placement {
    use std::collections::HashMap;

    use waterui_backend_core::window::{Monitor, MonitorSelector};
    use waterui_core::layout::Rect;
    use windows::Win32::Foundation::{LPARAM, POINT, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
        MonitorFromWindow,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    use super::window::Win32HostWindow;
    use crate::runner::desktop::placement::{FrameSpec, resolve_selector};
    use crate::runner::window::RuntimeWindow;
    use crate::text::ParleyEngine;

    fn monitor_info(handle: HMONITOR) -> Monitor {
        let mut info = MONITORINFO {
            cbSize: u32::try_from(size_of::<MONITORINFO>()).expect("MONITORINFO size fits u32"),
            ..Default::default()
        };
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let _ = GetMonitorInfoW(handle, &raw mut info);
        }
        let mut dpi_x = 96;
        let mut dpi_y = 96;
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let _ = windows::Win32::UI::HiDpi::GetDpiForMonitor(
                handle,
                windows::Win32::UI::HiDpi::MDT_EFFECTIVE_DPI,
                &raw mut dpi_x,
                &raw mut dpi_y,
            );
        }
        let scale = super::dpi_scale(dpi_x);
        let logical = |physical: i32| crate::num_cast::f64_as_f32(f64::from(physical) / scale);
        Monitor::new(
            Rect::new(
                waterui_core::layout::Point::new(
                    logical(info.rcMonitor.left),
                    logical(info.rcMonitor.top),
                ),
                waterui_core::layout::Size::new(
                    logical(info.rcMonitor.right - info.rcMonitor.left),
                    logical(info.rcMonitor.bottom - info.rcMonitor.top),
                ),
            ),
            Rect::new(
                waterui_core::layout::Point::new(
                    logical(info.rcWork.left),
                    logical(info.rcWork.top),
                ),
                waterui_core::layout::Size::new(
                    logical(info.rcWork.right - info.rcWork.left),
                    logical(info.rcWork.bottom - info.rcWork.top),
                ),
            ),
            scale,
            None,
        )
    }

    fn is_primary(handle: HMONITOR) -> bool {
        let mut info = MONITORINFO {
            cbSize: u32::try_from(size_of::<MONITORINFO>()).expect("MONITORINFO size fits u32"),
            ..Default::default()
        };
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let _ = GetMonitorInfoW(handle, &raw mut info);
        }
        info.dwFlags & 1 != 0
    }

    unsafe extern "system" fn enum_monitor(
        monitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> windows::core::BOOL {
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        let monitors = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
        monitors.push(monitor);
        true.into()
    }

    fn monitors() -> Vec<HMONITOR> {
        let mut monitors = Vec::new();
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(enum_monitor),
                LPARAM(std::ptr::from_mut::<Vec<HMONITOR>>(&mut monitors) as isize),
            );
        }
        monitors
    }

    fn frame_spec(monitor: &Monitor) -> FrameSpec {
        let frame = monitor.frame();
        (
            f64::from(frame.x()),
            f64::from(frame.y()),
            f64::from(frame.width()),
            f64::from(frame.height()),
        )
    }

    pub(super) fn resolve_placement_monitor(
        selector: MonitorSelector,
        focused_window: Option<u64>,
        _last_pointer_window: Option<u64>,
        windows: &HashMap<u64, RuntimeWindow<Win32HostWindow, ParleyEngine>>,
    ) -> Option<Monitor> {
        let handles = monitors();
        let infos: Vec<Monitor> = handles.iter().copied().map(monitor_info).collect();
        let frames: Vec<FrameSpec> = infos.iter().map(frame_spec).collect();
        let primary = handles.iter().position(|handle| is_primary(*handle));
        let focused = focused_window
            .and_then(|id| windows.get(&id))
            .and_then(|runtime| {
                let handle =
                    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
                    unsafe { MonitorFromWindow(runtime.platform.hwnd(), MONITOR_DEFAULTTONEAREST) };
                handles.iter().position(|candidate| *candidate == handle)
            });
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        let pointer = unsafe {
            let mut point = POINT::default();
            GetCursorPos(&raw mut point).ok().map(|()| {
                let pointed = windows::Win32::Graphics::Gdi::MonitorFromPoint(
                    point,
                    windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
                );
                let scale = handles
                    .iter()
                    .position(|candidate| *candidate == pointed)
                    .and_then(|index| infos.get(index))
                    .map_or(1.0, Monitor::scale_factor);
                (f64::from(point.x) / scale, f64::from(point.y) / scale)
            })
        };
        resolve_selector(selector, &frames, primary, pointer, focused, false)
            .and_then(|index| infos.get(index).cloned())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The placement source itself: `EnumDisplayMonitors` yields at least
        /// one monitor on every Windows session, whose effective DPI scale and
        /// frame survive the physical-to-logical conversion unchanged in
        /// shape. This covers the Win32 monitor plumbing without inventing a
        /// mock monitor topology.
        #[test]
        fn enumerated_monitors_have_positive_logical_frames_and_scales() {
            let handles = monitors();
            assert!(!handles.is_empty(), "EnumDisplayMonitors yields no monitor");
            for handle in handles {
                let monitor = monitor_info(handle);
                let frame = monitor.frame();
                assert!(frame.width() > 0.0 && frame.height() > 0.0);
                assert!(monitor.scale_factor() > 0.0);
                let work = monitor.visible_frame();
                assert!(work.width() > 0.0 && work.height() > 0.0);
            }
        }

        /// A monitor's `FrameSpec` is the logical frame the shared desktop
        /// selector consumes, in x/y/width/height order.
        #[test]
        fn frame_spec_preserves_logical_monitor_frame() {
            let handle = monitors().into_iter().next().expect("a monitor exists");
            let monitor = monitor_info(handle);
            let frame = monitor.frame();
            assert_eq!(
                frame_spec(&monitor),
                (
                    f64::from(frame.x()),
                    f64::from(frame.y()),
                    f64::from(frame.width()),
                    f64::from(frame.height()),
                )
            );
        }
    }
}

struct MessageWindowContext {
    controller: Weak<Win32Controller>,
    executor: Win32Executor,
    pacer: Arc<CompositorPacer>,
}

unsafe extern "system" fn message_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `GWLP_USERDATA` owns one boxed context from installation until
    // `WM_NCDESTROY`; borrowed use below happens while that box is alive.
    unsafe {
        if msg == WM_NCDESTROY {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut MessageWindowContext;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            if !ptr.is_null() {
                drop(Box::from_raw(ptr));
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const MessageWindowContext;
        if let Some(context) = ptr.as_ref() {
            match msg {
                WM_APP_WAKE => {
                    context.executor.wake().note_dispatched();
                    context.executor.drain();
                    if let Some(controller) = context.controller.upgrade() {
                        controller.drain_control_queues();
                    }
                    return LRESULT(0);
                }
                WM_APP_FRAME => {
                    context.pacer.note_tick_dispatched();
                    if let Some(controller) = context.controller.upgrade() {
                        controller.tick_due_windows();
                    }
                    return LRESULT(0);
                }
                WM_APP_HOST_NOTIFICATION => {
                    if let Some(controller) = context.controller.upgrade() {
                        controller.drain_host_notifications();
                    }
                    return LRESULT(0);
                }
                WM_APP_VISIBILITY_CHANGED => {
                    if let Some(controller) = context.controller.upgrade() {
                        controller.on_hwnd_visibility_changed(wparam.0.cast_signed());
                    }
                    return LRESULT(0);
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

fn register_class(
    instance: HINSTANCE,
    name: PCWSTR,
    proc: windows::Win32::UI::WindowsAndMessaging::WNDPROC,
) {
    let class = WNDCLASSEXW {
        cbSize: u32::try_from(size_of::<WNDCLASSEXW>()).unwrap_or(u32::MAX),
        style: windows::Win32::UI::WindowsAndMessaging::CS_HREDRAW
            | windows::Win32::UI::WindowsAndMessaging::CS_VREDRAW,
        lpfnWndProc: proc,
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: HICON::default(),
        hCursor: HCURSOR::default(),
        hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: name,
        hIconSm: HICON::default(),
    };
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    unsafe {
        assert_ne!(
            RegisterClassExW(&raw const class),
            0,
            "hydrolysis Win32 failed to register its window class"
        );
    }
}

fn check_os_floor() {
    let (major, build) = os_version();
    assert!(
        major > 10 || (major == 10 && build >= 22502),
        "hydrolysis requires Windows 11 build 22502 or newer on Windows; this system reports build {build}"
    );
}

fn query_system_appearance() -> waterui_controls::theme::ColorScheme {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };

    let mut key = HKEY::default();
    // SAFETY: the opened key is closed on every path after a successful open;
    // the value buffer is a DWORD-sized local outlived by the query call.
    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            None,
            KEY_READ,
            &raw mut key,
        )
        .0 != 0
        {
            return waterui_controls::theme::ColorScheme::Light;
        }
        let mut value = 1_u32;
        let mut len = u32::try_from(size_of::<u32>()).unwrap_or(u32::MAX);
        let mut value_type = REG_VALUE_TYPE(0);
        let status = RegQueryValueExW(
            key,
            w!("AppsUseLightTheme"),
            None,
            Some(&raw mut value_type),
            Some((&raw mut value).cast::<u8>()),
            Some(&raw mut len),
        );
        let _ = RegCloseKey(key);
        if status.0 == 0 && value_type == REG_DWORD && value == 0 {
            waterui_controls::theme::ColorScheme::Dark
        } else {
            waterui_controls::theme::ColorScheme::Light
        }
    }
}

fn query_reduce_motion() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };
    let mut enabled = windows::core::BOOL(1);
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast()),
            windows::Win32::UI::WindowsAndMessaging::SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
            && !enabled.as_bool()
    }
}

pub(super) struct SessionEnd {
    terminated: Cell<bool>,
    block_reasons: RefCell<HashSet<usize>>,
}

impl SessionEnd {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            terminated: Cell::new(false),
            block_reasons: RefCell::new(HashSet::new()),
        })
    }

    pub(super) const fn terminated(&self) -> bool {
        self.terminated.get()
    }

    pub(super) fn add_block_reason(&self, hwnd: HWND) {
        self.block_reasons.borrow_mut().insert(hwnd.0 as usize);
    }

    fn destroy_block_reasons(&self) {
        for hwnd in self.block_reasons.borrow_mut().drain() {
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe {
                let _ = ShutdownBlockReasonDestroy(hwnd_from_usize(hwnd));
            }
        }
    }

    fn terminated_now(&self) {
        self.destroy_block_reasons();
        self.terminated.set(true);
    }
}

thread_local! {
    static SESSION_END: RefCell<Option<Rc<SessionEnd>>> = const { RefCell::new(None) };
    static TERMINATION: RefCell<Option<waterui_backend_core::app::TerminationHandle>> = const { RefCell::new(None) };
    static SESSION_EXECUTOR: RefCell<Option<Win32Executor>> = const { RefCell::new(None) };
    static CLOAK_MESSAGE_HWND: Cell<usize> = const { Cell::new(0) };
}

/// Out-of-context `WinEvent` subscription for `EVENT_OBJECT_CLOAKED` and
/// `EVENT_OBJECT_UNCLOAKED` scoped to the current process, so DWM cloaking
/// (virtual desktop switches and `DwmSetWindowAttribute(DWMWA_CLOAK)`) parks
/// and wakes the frame pump without polling.
struct CloakEventHook {
    hook: HWINEVENTHOOK,
}

impl CloakEventHook {
    fn install(message_hwnd: HWND) -> Self {
        CLOAK_MESSAGE_HWND.with(|slot| slot.set(message_hwnd.0 as usize));
        // SAFETY: `cloak_event_proc` matches `WINEVENTPROC` and runs out-of-context
        // on this UI thread while `message_hwnd` is alive; `Drop` unhooks before
        // `message_hwnd` is destroyed.
        let hook = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_CLOAKED,
                EVENT_OBJECT_UNCLOAKED,
                None,
                Some(cloak_event_proc),
                GetCurrentProcessId(),
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        if hook.is_invalid() {
            tracing::warn!(
                "hydrolysis Win32 SetWinEventHook(EVENT_OBJECT_CLOAKED..EVENT_OBJECT_UNCLOAKED) failed"
            );
        }
        Self { hook }
    }
}

impl Drop for CloakEventHook {
    fn drop(&mut self) {
        if !self.hook.is_invalid() {
            // SAFETY: `self.hook` is a valid hook handle returned by `SetWinEventHook`.
            unsafe {
                let _ = UnhookWinEvent(self.hook);
            }
        }
        CLOAK_MESSAGE_HWND.with(|slot| slot.set(0));
    }
}

unsafe extern "system" fn cloak_event_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _id_event_thread: u32,
    _dwms_event_time: u32,
) {
    if id_object != OBJID_WINDOW.0 || id_child != 0 || hwnd.is_invalid() {
        return;
    }
    let target = CLOAK_MESSAGE_HWND.with(Cell::get);
    if target == 0 {
        return;
    }
    // SAFETY: `target` is the live message-only window owned by this UI thread
    // while `CloakEventHook` is installed.
    unsafe {
        let _ = PostMessageW(
            Some(hwnd_from_usize(target)),
            WM_APP_VISIBILITY_CHANGED,
            wparam(hwnd.0 as usize),
            lparam(0),
        );
    }
}

pub(super) fn session_termination() -> Option<waterui_backend_core::app::TerminationHandle> {
    TERMINATION.with(|slot| slot.borrow().clone())
}

pub(super) fn session_end() -> Option<Rc<SessionEnd>> {
    SESSION_END.with(|slot| slot.borrow().clone())
}

/// Runs the executor and message queue while a synchronous `WM_ENDSESSION`
/// waits for `on_terminate`, matching the shared termination contract.
pub(super) fn run_until_session_terminated() {
    loop {
        SESSION_EXECUTOR.with(|slot| {
            if let Some(executor) = slot.borrow().as_ref() {
                executor.drain();
            }
        });
        if session_end().is_none_or(|session| session.terminated()) {
            return;
        }
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let _ = MsgWaitForMultipleObjectsEx(None, u32::MAX, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            let mut msg = MSG::default();
            while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
        }
    }
}

struct Win32TerminationHost {
    quit: Arc<AtomicBool>,
    session_end: Rc<SessionEnd>,
}

impl TerminationHost for Win32TerminationHost {
    fn terminate(&self) {
        self.session_end.terminated_now();
        self.quit.store(true, Ordering::Release);
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            PostQuitMessage(0);
        }
    }

    fn refuse(&self) {
        self.session_end.destroy_block_reasons();
    }
}

fn build_desktop_signals(
    queues: &Rc<RefCell<ControlQueues>>,
    poster: &super::host_executor::UiThreadPoster<Win32Wake>,
) -> DesktopSignals {
    DesktopSignals {
        pending_window: {
            let queues = Rc::clone(queues);
            let poster = poster.clone();
            Rc::new(move || {
                queues.borrow_mut().pending_windows = true;
                poster.post(|| {});
            })
        },
        declared_state_changed: {
            let queues = Rc::clone(queues);
            let poster = poster.clone();
            Rc::new(move |id| {
                queues.borrow_mut().declared.push(id);
                poster.post(|| {});
            })
        },
        #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
        close_window: {
            let queues = Rc::clone(queues);
            let poster = poster.clone();
            Rc::new(move |window| {
                #[cfg(feature = "menu")]
                {
                    queues.borrow_mut().close.push(window);
                    poster.post(|| {});
                }
                #[cfg(not(feature = "menu"))]
                let _ = (&queues, &poster, window);
            })
        },
    }
}

/// Runs `app` on the native Win32 host.
#[expect(
    clippy::too_many_lines,
    reason = "runner startup is one linear ownership and shutdown sequence; splitting it would obscure resource order"
)]
pub(in crate::runner) fn run<W: Windows, M: AppMenuBar>(
    app: impl FnOnce(Environment) -> App<W, M>,
    env: &Environment,
    style: impl crate::Style,
) {
    check_os_floor();
    let clock_api = Arc::new(Win11ClockApi::load());
    // SAFETY: process DPI awareness and mouse-in-pointer are process setup calls made before any window is created.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if let Err(error) = EnableMouseInPointer(true) {
            tracing::warn!("hydrolysis Win32 EnableMouseInPointer failed: {error}");
        }
        if let Err(error) = clock_api.disable_vblank_virtualization() {
            tracing::warn!("hydrolysis Win32 DXGIDisableVBlankVirtualization failed: {error}");
        }
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        assert!(
            hr.is_ok(),
            "hydrolysis Win32 COM initialization failed: {hr:?}"
        );
    }
    super::init_tracing();
    #[cfg(hydrolysis_inspector)]
    let (_main_thread_context, inspector) = super::init_main_thread_executors();
    #[cfg(not(hydrolysis_inspector))]
    let _main_thread_context = super::init_global_executor();

    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    let instance = unsafe {
        GetModuleHandleW(None).map_or_else(|_| HINSTANCE::default(), |module| HINSTANCE(module.0))
    };
    register_class(
        instance,
        w!("WaterUIHydrolysisWindow"),
        Some(window::window_proc),
    );
    register_class(instance, w!("WaterUIHydrolysisMessage"), Some(message_proc));
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    let message_hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("WaterUIHydrolysisMessage"),
            PCWSTR::null(),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        )
        .expect("hydrolysis Win32 message-only window creation failed")
    };

    let wake = Win32Wake::new(message_hwnd);
    let executor = Win32Executor::new(wake);
    let poster = executor.poster();
    #[cfg(hydrolysis_inspector)]
    let inspector_probe = inspector.as_ref().map(|inspector| {
        inspector.task_probe() as std::sync::Arc<dyn waterui_backend_core::task::RuntimeProbe>
    });
    #[cfg(not(hydrolysis_inspector))]
    let inspector_probe = None;
    let _ = executor_core::try_init_local_executor(
        waterui_backend_core::task::monitored_local_executor_with_probes(
            executor.clone(),
            waterui_backend_core::task::RefreshRate::HEADLESS,
            inspector_probe,
        ),
    );
    waterui_locale::start_system_locale_listener();

    let notifications: Notifications = Rc::new(Mutex::new(Vec::new()));
    let pacer = CompositorPacer::new(message_hwnd.0 as usize, Arc::clone(&clock_api));
    pacer.start();

    let appearance = Binding::container(query_system_appearance());
    let reduce_motion_binding = Binding::container(query_reduce_motion());
    let reduce_motion = ReduceMotion::new(reduce_motion_binding.clone());
    let prepared = prepare_desktop_environment(
        env,
        &style,
        appearance.clone(),
        reduce_motion,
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
    let quit = Arc::new(AtomicBool::new(false));
    let session_end = SessionEnd::new();
    let termination_host = Win32TerminationHost {
        quit: Arc::clone(&quit),
        session_end: Rc::clone(&session_end),
    };
    let queues = Rc::new(RefCell::new(ControlQueues::default()));
    let signals = build_desktop_signals(&queues, &poster);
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
    #[cfg(feature = "accessibility")]
    let accessibility_active = Some(Rc::clone(desktop.accessibility_active()));
    SESSION_END.with(|slot| slot.borrow_mut().replace(Rc::clone(&session_end)));
    TERMINATION.with(|slot| slot.borrow_mut().replace(desktop.termination().clone()));
    SESSION_EXECUTOR.with(|slot| slot.borrow_mut().replace(executor.clone()));

    #[cfg(feature = "menu")]
    let native_menu_bar =
        crate::platform::native_menu_bar::NativeMenuBar::install(&menu_items, desktop.env());

    let host = Win32HostState {
        executor: executor.clone(),
        painter: None,
        next_window_id: 1,
        notifications: Rc::clone(&notifications),
        message_hwnd,
        pacer: Arc::clone(&pacer),
        class_name: w!("WaterUIHydrolysisWindow"),
        instance,
        presented_once: HashMap::new(),
        ready_logged: HashMap::new(),
        hwnds: HashMap::new(),
        windows_boosted: false,
        clock_api: Arc::clone(&clock_api),
        appearance,
        reduce_motion: reduce_motion_binding,
        #[cfg(feature = "accessibility")]
        accessibility_active,
        #[cfg(feature = "menu")]
        native_menu_bar,
    };
    let controller = Rc::new(Win32Controller {
        state: RefCell::new(ControllerState { desktop, host }),
        queues,
        terminating: Cell::new(false),
    });
    let message_context = Box::new(MessageWindowContext {
        controller: Rc::downgrade(&controller),
        executor: executor.clone(),
        pacer: Arc::clone(&pacer),
    });
    // SAFETY: the message window owns this boxed context until its
    // `WM_NCDESTROY`, which releases exactly the pointer installed here.
    unsafe {
        SetWindowLongPtrW(
            message_hwnd,
            GWLP_USERDATA,
            Box::into_raw(message_context) as isize,
        );
    }
    let _cloak_hook = CloakEventHook::install(message_hwnd);
    controller.start();

    let mut msg = MSG::default();
    while !quit.load(Ordering::Acquire) {
        controller.sync_compositor_boost();
        let timeout = controller.next_frame_wait_ms();
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let _ = MsgWaitForMultipleObjectsEx(None, timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                #[cfg(feature = "menu")]
                let accelerated =
                    controller
                        .menu_accelerator_table(msg.hwnd)
                        .is_some_and(|table| {
                            TranslateAcceleratorW(msg.hwnd, table, &raw const msg) != 0
                        });
                #[cfg(not(feature = "menu"))]
                let accelerated = false;
                if !accelerated {
                    let _ = TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
            }
        }
        #[cfg(feature = "menu")]
        controller.pump_menu_events();
        controller.drain_control_queues();
        if controller.next_frame_wait_ms() == 0 {
            controller.tick_due_windows();
        }
    }
    controller.shutdown();
    waterui_locale::shutdown_current_thread_runtime_locale_state();
    executor.drain();
    if controller.state.borrow().host.windows_boosted {
        let _ = clock_api.boost_compositor_clock(false);
    }
    pacer.shutdown();
    // SAFETY: the message window is still owned by this UI thread; destroying it runs `WM_NCDESTROY`, which releases its dispatch context.
    unsafe {
        let _ = DestroyWindow(message_hwnd);
        CoUninitialize();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn dpi_scale_converts_win32_dpi() {
        assert_eq!(super::dpi_scale(96), 1.0);
        assert_eq!(super::dpi_scale(144), 1.5);
        assert_eq!(super::dpi_scale(192), 2.0);
    }

    #[test]
    fn placement_monitor_selector_variants_are_total() {
        fn assert_selector(_: waterui_backend_core::window::MonitorSelector) {}
        assert_selector(waterui_backend_core::window::MonitorSelector::Primary);
        assert_selector(waterui_backend_core::window::MonitorSelector::Focused);
        assert_selector(waterui_backend_core::window::MonitorSelector::Pointer);
    }

    #[test]
    fn visibility_restore_reopens_closed_frame_transaction_gate() {
        let transaction = super::FrameTransaction::default();
        // Simulates a hidden transaction closing the wake gate while occluded.
        transaction.sync_occlusion(true);
        assert!(!transaction.may_post());

        // Visibility returning reopens the gate so the restore frame can post.
        transaction.sync_occlusion(false);
        assert!(transaction.may_post());
    }

    #[test]
    fn desktop_signals_queue_work_and_post_wake_asynchronously() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::sync::atomic::Ordering;

        let queues = Rc::new(RefCell::new(super::ControlQueues::default()));
        let executor = super::Win32Executor::new(super::Win32Wake::new(super::HWND::default()));
        let poster = executor.poster();
        let signals = super::build_desktop_signals(&queues, &poster);

        (signals.pending_window)();
        assert!(queues.borrow().pending_windows);
        assert!(executor.wake().posted.load(Ordering::Acquire));
    }

    fn drain_visibility_messages(message_hwnd: super::HWND, expected_hwnd: super::HWND) -> usize {
        use std::time::{Duration, Instant};
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
        };

        let deadline = Instant::now() + Duration::from_millis(500);
        let mut count = 0usize;
        let mut msg = MSG::default();
        while Instant::now() < deadline {
            // SAFETY: `msg` is a valid local message buffer, and the test-owned windows it
            // dispatches to remain alive for the duration of the drain.
            unsafe {
                while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.hwnd == message_hwnd
                        && msg.message == super::WM_APP_VISIBILITY_CHANGED
                        && msg.wParam.0 == expected_hwnd.0 as usize
                    {
                        count += 1;
                    }
                    let _ = TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
            }
            if count > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        count
    }

    #[test]
    fn cloak_event_hook_posts_visibility_message_for_dwm_cloak_and_uncloak() {
        use windows::Win32::Graphics::Dwm::{
            DWMWA_CLOAK, DWMWA_CLOAKED, DwmGetWindowAttribute, DwmSetWindowAttribute,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_MESSAGE, SW_SHOW, ShowWindow, WINDOW_EX_STYLE,
            WINDOW_STYLE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        };
        use windows::core::{PCWSTR, w};

        // SAFETY: creating and destroying test-owned Win32 windows and querying DWM attributes
        // on the current UI thread keeps all handles valid for the duration of this test.
        unsafe {
            let message_hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                PCWSTR::null(),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
            .expect("test message-only window creation failed");
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("hydrolysis-cloak-test"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                100,
                100,
                200,
                150,
                None,
                None,
                None,
                None,
            )
            .expect("test top-level window creation failed");
            let _ = ShowWindow(hwnd, SW_SHOW);

            let hook = super::CloakEventHook::install(message_hwnd);

            let drain_matching =
                |expected_hwnd: super::HWND| drain_visibility_messages(message_hwnd, expected_hwnd);

            let cloak_on: u32 = 1;
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_CLOAK,
                std::ptr::from_ref(&cloak_on).cast(),
                u32::try_from(size_of::<u32>()).expect("u32 size fits u32"),
            )
            .expect("DwmSetWindowAttribute(DWMWA_CLOAK=1) failed");
            let mut cloaked: u32 = 0;
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                std::ptr::from_mut(&mut cloaked).cast(),
                u32::try_from(size_of::<u32>()).expect("u32 size fits u32"),
            )
            .expect("DwmGetWindowAttribute(DWMWA_CLOAKED) failed");
            assert_ne!(
                cloaked, 0,
                "window must report DWMWA_CLOAKED after cloaking"
            );
            assert!(
                drain_matching(hwnd) >= 1,
                "CloakEventHook must post WM_APP_VISIBILITY_CHANGED on DWM cloak"
            );

            let cloak_off: u32 = 0;
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_CLOAK,
                std::ptr::from_ref(&cloak_off).cast(),
                u32::try_from(size_of::<u32>()).expect("u32 size fits u32"),
            )
            .expect("DwmSetWindowAttribute(DWMWA_CLOAK=0) failed");
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                std::ptr::from_mut(&mut cloaked).cast(),
                u32::try_from(size_of::<u32>()).expect("u32 size fits u32"),
            )
            .expect("DwmGetWindowAttribute(DWMWA_CLOAKED) failed");
            assert_eq!(
                cloaked, 0,
                "window must clear DWMWA_CLOAKED after uncloaking"
            );
            assert!(
                drain_matching(hwnd) >= 1,
                "CloakEventHook must post WM_APP_VISIBILITY_CHANGED on DWM uncloak"
            );

            drop(hook);
            let _ = DestroyWindow(hwnd);
            let _ = DestroyWindow(message_hwnd);
        }
    }

    #[cfg(all(feature = "testing", feature = "gpu"))]
    fn is_supported_win11_build() -> Option<u32> {
        use windows::Wdk::System::SystemServices::RtlGetVersion;
        use windows::Win32::System::SystemInformation::OSVERSIONINFOW;

        let mut info = OSVERSIONINFOW {
            dwOSVersionInfoSize: u32::try_from(size_of::<OSVERSIONINFOW>()).unwrap_or(u32::MAX),
            ..Default::default()
        };
        // SAFETY: `info` is initialized with its struct size for `RtlGetVersion`.
        let status = unsafe { RtlGetVersion(&raw mut info) };
        if status != super::NTSTATUS(0) {
            return None;
        }
        let supported =
            info.dwMajorVersion > 10 || (info.dwMajorVersion == 10 && info.dwBuildNumber >= 22502);
        supported.then_some(info.dwBuildNumber)
    }

    #[cfg(all(feature = "testing", feature = "gpu"))]
    fn process_cpu_ms() -> u64 {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: all four `FILETIME` pointers are valid writable locals for the current process handle.
        unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &raw mut creation,
                &raw mut exit,
                &raw mut kernel,
                &raw mut user,
            )
            .expect("GetProcessTimes failed");
        }
        let to_100ns =
            |ft: FILETIME| (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
        (to_100ns(kernel).saturating_add(to_100ns(user))) / 10_000
    }

    #[cfg(all(feature = "testing", feature = "gpu"))]
    struct Win32VisProbe {
        renders: std::sync::Arc<std::sync::atomic::AtomicU64>,
        last_elapsed_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
        start: std::time::Instant,
    }

    #[cfg(all(feature = "testing", feature = "gpu"))]
    impl waterui::graphics::GpuContent for Win32VisProbe {
        type Params = ();

        fn setup(&mut self, _gpu: &waterui::graphics::Context<'_>) {}

        fn render(&mut self, frame: &mut waterui::graphics::Frame<'_>) {
            use std::sync::atomic::Ordering;
            use waterui::graphics::gpu::wgpu;

            let elapsed_ms = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
            self.last_elapsed_ms.store(elapsed_ms, Ordering::Release);
            self.renders.fetch_add(1, Ordering::AcqRel);

            let mut encoder =
                frame
                    .device()
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("win32_vis_probe_clear"),
                    });
            {
                let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("win32_vis_probe_pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: frame.view(),
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: 0.2,
                                g: 0.4,
                                b: 0.8,
                                a: 1.0,
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    occlusion_query_set: None,
                    timestamp_writes: None,
                    multiview_mask: None,
                });
            }
            frame.queue().submit(Some(encoder.finish()));
            frame.request_redraw();
        }
    }

    #[cfg(all(feature = "testing", feature = "gpu"))]
    fn wait_for_frames(
        counter: &std::sync::atomic::AtomicU64,
        target: u64,
        timeout: std::time::Duration,
    ) -> Result<u64, String> {
        use std::sync::atomic::Ordering;

        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            let current = counter.load(Ordering::Acquire);
            if current >= target {
                return Ok(current);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Err(format!(
            "timed out waiting for frame count {target} (got {})",
            counter.load(Ordering::Acquire)
        ))
    }

    #[cfg(all(feature = "testing", feature = "gpu"))]
    fn find_probe_hwnd(timeout: std::time::Duration) -> Result<super::HWND, String> {
        use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
        use windows::core::{PCWSTR, w};

        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if let Ok(hwnd) = unsafe {
                // SAFETY: querying the top-level window created by this test process by exact title.
                FindWindowW(PCWSTR::null(), w!("hydrolysis-win32-vis-acceptance"))
            } && !hwnd.is_invalid()
            {
                return Ok(hwnd);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Err("timed out waiting for hydrolysis-win32-vis-acceptance HWND".to_owned())
    }

    #[cfg(all(feature = "testing", feature = "gpu"))]
    fn set_dwm_cloak(hwnd: super::HWND, cloak: bool) -> Result<(), String> {
        use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};

        let value = u32::from(cloak);
        // SAFETY: `hwnd` is the live window owned by this test and `value` is a `u32` `BOOL`.
        unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_CLOAK,
                std::ptr::from_ref(&value).cast(),
                u32::try_from(size_of::<u32>()).unwrap_or(u32::MAX),
            )
            .map_err(|error| format!("DwmSetWindowAttribute(DWMWA_CLOAK={value}) failed: {error}"))
        }
    }

    #[cfg(all(feature = "testing", feature = "gpu"))]
    fn run_hidden_phase(
        renders: &std::sync::atomic::AtomicU64,
        last_elapsed_ms: &std::sync::atomic::AtomicU64,
        label: &str,
        hide: impl FnOnce() -> Result<(), String>,
        show: impl FnOnce() -> Result<(), String>,
    ) -> Result<String, String> {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        hide()?;
        std::thread::sleep(Duration::from_millis(400));
        let frames_before = renders.load(Ordering::Acquire);
        let elapsed_before = last_elapsed_ms.load(Ordering::Acquire);
        let cpu_before = process_cpu_ms();
        let hidden_start = Instant::now();
        std::thread::sleep(Duration::from_millis(10_500));
        let hidden_ms = u64::try_from(hidden_start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let cpu_after = process_cpu_ms();
        let frames_after = renders.load(Ordering::Acquire);
        let frame_delta = frames_after.saturating_sub(frames_before);
        let cpu_delta_ms = cpu_after.saturating_sub(cpu_before);

        let resume_start = Instant::now();
        show()?;
        let resumed_frames = wait_for_frames(renders, frames_after + 1, Duration::from_secs(3))?;
        let resume_ms = u64::try_from(resume_start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let elapsed_after = last_elapsed_ms.load(Ordering::Acquire);
        let wall_jump_ms = elapsed_after.saturating_sub(elapsed_before);

        let report = format!(
            "{label}: hidden_ms={hidden_ms} frames={frames_before}->{frames_after} (delta={frame_delta}) \
             cpu_delta_ms={cpu_delta_ms} resume_ms={resume_ms} resumed_frames={resumed_frames} \
             wall_jump_ms={wall_jump_ms}"
        );
        if frame_delta != 0 {
            return Err(format!("rendered frames while {label}: {report}"));
        }
        if cpu_delta_ms > 500 {
            return Err(format!("excessive CPU while {label}: {report}"));
        }
        if wall_jump_ms < 9_500 {
            return Err(format!(
                "resume did not advance wall time after {label}: {report}"
            ));
        }
        Ok(report)
    }

    #[cfg(all(feature = "testing", feature = "gpu"))]
    fn drive_win32_visibility_probe(
        build: u32,
        renders: &std::sync::atomic::AtomicU64,
        last_elapsed_ms: &std::sync::atomic::AtomicU64,
    ) -> Result<String, String> {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        use windows::Win32::UI::WindowsAndMessaging::{
            PostMessageW, SW_MINIMIZE, SW_RESTORE, ShowWindow, WM_CLOSE,
        };

        let hwnd = find_probe_hwnd(Duration::from_secs(15))?;
        let result = (|| -> Result<String, String> {
            let visible_frames = wait_for_frames(renders, 10, Duration::from_secs(15))?;
            let min_report = run_hidden_phase(
                renders,
                last_elapsed_ms,
                "minimized",
                || {
                    // SAFETY: `hwnd` is the live top-level window created by this test.
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_MINIMIZE);
                    }
                    Ok(())
                },
                || {
                    // SAFETY: `hwnd` is the live top-level window created by this test.
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                    }
                    Ok(())
                },
            )?;
            let after_min = renders.load(Ordering::Acquire);
            let _ = wait_for_frames(renders, after_min + 10, Duration::from_secs(5))?;
            let cloak_report = run_hidden_phase(
                renders,
                last_elapsed_ms,
                "dwm_cloaked",
                || set_dwm_cloak(hwnd, true),
                || set_dwm_cloak(hwnd, false),
            )?;
            let full_report = format!(
                "windows_build={build} visible_frames={visible_frames}\n{min_report}\n{cloak_report}\n"
            );
            if let Ok(dir) = std::env::var("WATERUI_TEST_ARTIFACTS_DIR") {
                let _ = std::fs::create_dir_all(&dir);
                let path = std::path::Path::new(&dir).join("win32-visibility-report.txt");
                let _ = std::fs::write(path, &full_report);
            }
            tracing::info!(target: "waterui::hydrolysis::win32_vis", "{full_report}");
            Ok(full_report)
        })();
        // SAFETY: `hwnd` is the live window owned by this test process.
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, super::wparam(0), super::lparam(0));
        }
        result
    }

    #[cfg(all(feature = "testing", feature = "gpu"))]
    #[test]
    #[ignore = "requires an interactive Windows 11+ desktop session with DirectComposition"]
    fn minimized_and_cloaked_window_renders_nothing_and_resumes_promptly() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicU64;
        use std::time::Instant;

        use waterui::ViewExt as _;
        use waterui::graphics::GpuView;

        let Some(build) = is_supported_win11_build() else {
            return;
        };

        let renders = Arc::new(AtomicU64::new(0));
        let last_elapsed_ms = Arc::new(AtomicU64::new(0));
        let driver_renders = Arc::clone(&renders);
        let driver_elapsed = Arc::clone(&last_elapsed_ms);

        let driver = std::thread::spawn(move || {
            drive_win32_visibility_probe(build, &driver_renders, &driver_elapsed)
        });

        let start = Instant::now();
        let view_renders = Arc::clone(&renders);
        let view_elapsed = Arc::clone(&last_elapsed_ms);
        super::run(
            move |env| {
                waterui_backend_core::app::App::new(env).window(
                    waterui_backend_core::window::Window::new(
                        "hydrolysis-win32-vis-acceptance",
                        move || {
                            GpuView::new(Win32VisProbe {
                                renders: Arc::clone(&view_renders),
                                last_elapsed_ms: Arc::clone(&view_elapsed),
                                start,
                            })
                            .size(240.0, 180.0)
                        },
                    ),
                )
            },
            &waterui_core::Environment::new(),
            crate::testing::TestStyle::new(),
        );

        let report = driver
            .join()
            .expect("win32 visibility driver thread panicked")
            .expect("win32 visibility acceptance failed");
        assert!(report.contains("delta=0"), "unexpected report: {report}");
    }
}
