//! Desktop event loop on winit, including AccessKit integration.

use async_task::spawn_local as spawn_local_task;
use std::collections::HashMap;
use std::future::Future;
#[cfg(target_os = "windows")]
use std::io::Error as IoError;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::time::Instant;

#[cfg(feature = "accessibility")]
use accesskit::ActivationHandler;
#[cfg(feature = "accessibility")]
use accesskit_winit::{
    Adapter as AccessKitAdapter, Event as AccessKitEvent, WindowEvent as AccessKitWindowEvent,
};
use executor_core::{
    LocalExecutor,
    async_task::{AsyncTask, Runnable},
    try_init_local_executor,
};
#[cfg(any(target_os = "windows", test))]
use nami::Binding;
use nami::Signal;
use waterui_backend_core::app::{App, AppMenuBar, AppParts, TerminationHost, Windows};
#[cfg(target_os = "windows")]
use waterui_backend_core::app::{TerminationHandle, TerminationKind};
use waterui_backend_core::window::{
    Activation, Monitor, MonitorSelector, WindowParts, WindowState,
};
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
use waterui_controls::theme::ColorScheme;
use waterui_core::Environment;
#[cfg(target_os = "windows")]
use waterui_core::contract_violation;
#[cfg(target_os = "windows")]
use waterui_locale::regional::refresh_system_locale;
use waterui_structural_transition::ReduceMotion;

#[cfg(target_os = "windows")]
use super::window::should_boost_windows_clock;
#[cfg(target_os = "windows")]
use crate::num_cast::f64_as_f32;
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::{
    DirectComposition::DCompositionBoostCompositorClock, Dxgi::DXGIDisableVBlankVirtualization,
};
#[cfg(target_os = "windows")]
use windows_sys::Win32::Foundation::LPARAM;
#[cfg(target_os = "windows")]
use windows_sys::Win32::UI::WindowsAndMessaging::SPI_SETCLIENTAREAANIMATION;
#[cfg(target_os = "windows")]
use windows_sys::core::BOOL;
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, ElementState, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, DeviceEvents, EventLoop};
#[cfg(target_os = "macos")]
use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
use winit::window::{Window as NativeWindow, WindowId};

#[cfg(target_os = "macos")]
use super::desktop::should_activate_at_launch;
#[cfg(hydrolysis_wayland_platform)]
use super::desktop::window_desktop_identity;
use super::desktop::{
    AssembledDesktop, DeclaredWindowId, DesktopAssembly, DesktopHost, DesktopSignals, DesktopState,
};
#[cfg(any(feature = "menu", feature = "color-picker"))]
use super::window::runtime_window_origin;
use super::window::{RootWindow, RootWindows};
#[cfg(target_os = "linux")]
use crate::platform::linux_appearance::SystemAppearance as LinuxSystemAppearance;
#[cfg(target_os = "linux")]
use crate::platform::linux_locale::SystemLocale as LinuxSystemLocale;
use crate::platform::{WinitPainter, WinitWindow};
use crate::renderer::HostRedraw;
#[cfg(any(feature = "menu", feature = "color-picker"))]
use crate::renderer::HydrolysisWindowOrigin;
#[cfg(hydrolysis_wayland_platform)]
use crate::runner::x11_state_watch::{self, X11StateWatch};
use crate::runner::{RuntimeWindow, WindowFrame, render_window};
use crate::text::ParleyEngine;

#[derive(Debug)]
pub(super) enum RunnerEvent {
    PollLocalTasks,
    MountPendingWindows,
    DeclaredWindowStateChanged(DeclaredWindowId),
    RedrawWindow(WindowId),
    #[cfg(feature = "accessibility")]
    AccessKit(AccessKitEvent),
    #[cfg(hydrolysis_wayland_platform)]
    X11VisibilitySignal,
    #[cfg(any(unix, windows))]
    Terminate,
    #[cfg(hydrolysis_closable_windows)]
    #[cfg(feature = "menu")]
    CloseWindow(crate::renderer::WindowId),
    TerminationFinished,
    #[cfg(target_os = "windows")]
    ConsoleClose(mpsc::Sender<()>),
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminationAction {
    RequestExit,
    ForceExit,
}

#[cfg(windows)]
#[derive(Debug, Default)]
struct TerminationRequests {
    requested: std::sync::atomic::AtomicBool,
}

#[cfg(windows)]
impl TerminationRequests {
    fn record(&self) -> TerminationAction {
        if self
            .requested
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            TerminationAction::ForceExit
        } else {
            TerminationAction::RequestExit
        }
    }
}

#[cfg(windows)]
const FORCED_TERMINATION_EXIT_CODE: i32 = 130;

#[cfg(unix)]
fn install_termination_handler(
    event_proxy: &winit::event_loop::EventLoopProxy<RunnerEvent>,
) -> Option<super::termination::TerminationSignals> {
    let signal_proxy = event_proxy.clone();
    super::termination::TerminationSignals::install(move |_signal| {
        let _ = signal_proxy.send_event(RunnerEvent::Terminate);
    })
    .inspect_err(|error| {
        tracing::error!(
            "hydrolysis runner: failed to watch the termination signals: {error}; they keep their default action"
        );
    })
    .ok()
}

#[cfg(windows)]
fn install_termination_handler(event_proxy: &winit::event_loop::EventLoopProxy<RunnerEvent>) {
    let requests = TerminationRequests::default();
    let signal_proxy = event_proxy.clone();
    let installed = ctrlc::set_handler(move || match requests.record() {
        TerminationAction::RequestExit => {
            let _ = signal_proxy.send_event(RunnerEvent::Terminate);
        }
        TerminationAction::ForceExit => {
            tracing::warn!(
                "hydrolysis runner: termination signal repeated, exiting without runtime teardown"
            );
            std::process::exit(FORCED_TERMINATION_EXIT_CODE);
        }
    });
    if let Err(error) = installed {
        tracing::error!(
            "hydrolysis runner: failed to install the termination handler: {error}; Ctrl+C keeps its default action"
        );
    }
    install_console_close_handler(event_proxy);
}

#[cfg(any(target_os = "windows", test))]
fn sync_system_color_scheme(
    scheme: &nami::Binding<waterui_controls::theme::ColorScheme>,
    theme: winit::window::Theme,
) {
    let resolved = match theme {
        winit::window::Theme::Dark => waterui_controls::theme::ColorScheme::Dark,
        winit::window::Theme::Light => waterui_controls::theme::ColorScheme::Light,
    };
    crate::theme::sync_color_scheme(scheme, resolved);
}

struct WinitTerminationHost {
    event_proxy: winit::event_loop::EventLoopProxy<RunnerEvent>,
    #[cfg(target_os = "windows")]
    session_end: Rc<SessionEnd>,
}

impl TerminationHost for WinitTerminationHost {
    fn terminate(&self) {
        #[cfg(target_os = "windows")]
        self.session_end.terminated();
        let _ = self
            .event_proxy
            .send_event(RunnerEvent::TerminationFinished);
    }

    fn refuse(&self) {
        #[cfg(target_os = "windows")]
        self.session_end.destroy_block_reasons();
    }
}

#[cfg(target_os = "windows")]
#[derive(Default)]
struct SessionEnd {
    block_reasons:
        std::cell::RefCell<std::collections::HashSet<windows_sys::Win32::Foundation::HWND>>,
    terminated: std::cell::Cell<bool>,
    console_waiters: std::cell::RefCell<Vec<mpsc::Sender<()>>>,
}

#[cfg(target_os = "windows")]
impl SessionEnd {
    fn destroy_block_reasons(&self) {
        for hwnd in self.block_reasons.borrow_mut().drain() {
            // SAFETY: each hwnd is an application window this process owns
            // and the reason it holds was created by `session_end_proc`.
            unsafe {
                windows_sys::Win32::System::Shutdown::ShutdownBlockReasonDestroy(hwnd);
            }
        }
    }

    fn terminated(&self) {
        self.destroy_block_reasons();
        self.terminated.set(true);
        for waiter in self.console_waiters.borrow_mut().drain(..) {
            let _ = waiter.send(());
        }
    }

    fn release_console_on_terminate(&self, waiter: mpsc::Sender<()>) {
        if self.terminated.get() {
            let _ = waiter.send(());
        } else {
            self.console_waiters.borrow_mut().push(waiter);
        }
    }
}

#[cfg(target_os = "windows")]
struct TerminationSubclass {
    termination: TerminationHandle,
    session_end: Rc<SessionEnd>,
    runnables: Rc<mpsc::Receiver<Runnable>>,
    reduce_motion: Binding<bool>,
}

#[cfg(target_os = "windows")]
impl TerminationSubclass {
    fn run_until_terminated(&self) {
        use windows_sys::Win32::Foundation::WAIT_FAILED;
        use windows_sys::Win32::System::Threading::INFINITE;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
            PeekMessageW, QS_ALLINPUT, TranslateMessage,
        };
        loop {
            while let Ok(runnable) = self.runnables.try_recv() {
                runnable.run();
            }
            if self.session_end.terminated.get() {
                return;
            }
            // SAFETY: no handles are passed, so the wait is on this thread's
            // message queue alone.
            let woke = unsafe {
                MsgWaitForMultipleObjectsEx(
                    0,
                    std::ptr::null(),
                    INFINITE,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if woke == WAIT_FAILED {
                tracing::error!(
                    "hydrolysis runner: waiting for on_terminate at session end failed: {}; the session end proceeds without it",
                    std::io::Error::last_os_error()
                );
                return;
            }
            // SAFETY: `MSG` is plain data, and the all-zero value is valid.
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            // SAFETY: `msg` is a writable `MSG`; a null HWND takes every
            // message of this thread.
            while unsafe { PeekMessageW(&raw mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0
            {
                // SAFETY: `msg` was just filled by `PeekMessageW`.
                unsafe {
                    TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
const TERMINATION_SUBCLASS_ID: usize = 1;

#[cfg(target_os = "windows")]
unsafe extern "system" fn session_end_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
    _uidsubclass: usize,
    refdata: usize,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::System::Shutdown::ShutdownBlockReasonCreate;
    use windows_sys::Win32::UI::Shell::DefSubclassProc;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        WM_ENDSESSION, WM_QUERYENDSESSION, WM_SETTINGCHANGE,
    };
    // SAFETY: `refdata` is the `TerminationSubclass` box installed by
    // `install_termination_subclass`, alive until
    // `remove_termination_subclass` reclaims it at window teardown.
    let subclass = unsafe { &*(refdata as *const TerminationSubclass) };
    match msg {
        WM_QUERYENDSESSION if subclass.termination.has_hooks() => {
            // SAFETY: `hwnd` is the window the message arrived on.
            unsafe {
                ShutdownBlockReasonCreate(hwnd, windows_sys::w!("The application is finishing up"));
            }
            subclass.session_end.block_reasons.borrow_mut().insert(hwnd);
            subclass.termination.request(TerminationKind::Cancellable);
            0
        }
        WM_ENDSESSION if wparam != 0 => {
            subclass.termination.request(TerminationKind::Required);
            subclass.run_until_terminated();
            0
        }
        WM_SETTINGCHANGE => {
            // SAFETY: `lparam` comes directly from `WM_SETTINGCHANGE`.
            if unsafe { is_locale_setting_change(lparam) } {
                let _ = refresh_system_locale();
            }
            if wparam == 0 || wparam == SPI_SETCLIENTAREAANIMATION as usize {
                sync_reduce_motion(&subclass.reduce_motion, query_windows_reduce_motion());
            }
            // SAFETY: forwarding `WM_SETTINGCHANGE` to the previous proc so winit also sees it.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
        // SAFETY: forwarding every unclaimed message to the previous proc.
        _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(target_os = "windows")]
unsafe fn is_locale_setting_change(lparam: LPARAM) -> bool {
    if lparam == 0 {
        return true;
    }
    // SAFETY: Windows passes a NUL-terminated UTF-16 string pointer in `lParam`
    // for `WM_SETTINGCHANGE` whenever `lParam != 0`.
    let mut ptr = lparam as *const u16;
    let mut buf = [0u16; 5];
    for slot in &mut buf {
        // SAFETY: `ptr` points into the NUL-terminated UTF-16 string passed in
        // `WM_SETTINGCHANGE`'s `lParam`, and the loop stops on the NUL terminator.
        let ch = unsafe { *ptr };
        if ch == 0 {
            break;
        }
        *slot = ch;
        // SAFETY: advancing inside the NUL-terminated UTF-16 string.
        ptr = unsafe { ptr.add(1) };
    }
    buf[0].eq_ignore_ascii_case_u16(b'i')
        && buf[1].eq_ignore_ascii_case_u16(b'n')
        && buf[2].eq_ignore_ascii_case_u16(b't')
        && buf[3].eq_ignore_ascii_case_u16(b'l')
        && buf[4] == 0
}

#[cfg(any(target_os = "windows", test))]
fn sync_reduce_motion(reduce_motion: &Binding<bool>, reduced: bool) {
    if reduce_motion.snapshot() != reduced {
        reduce_motion.set(reduced);
    }
}

#[cfg(target_os = "windows")]
fn query_windows_reduce_motion() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };
    let mut enabled: BOOL = 1;
    // SAFETY: `enabled` is a writable `BOOL` stack slot valid for the call.
    if unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&raw mut enabled).cast(), 0) }
        == 0
    {
        tracing::error!(
            "hydrolysis runner: SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION) failed: {}; \
             keeping false",
            IoError::last_os_error()
        );
        return false;
    }
    enabled == 0
}

#[cfg(target_os = "windows")]
trait U16AsciiExt {
    fn eq_ignore_ascii_case_u16(self, ascii: u8) -> bool;
}

#[cfg(target_os = "windows")]
impl U16AsciiExt for u16 {
    fn eq_ignore_ascii_case_u16(self, ascii: u8) -> bool {
        u8::try_from(self).is_ok_and(|byte| byte.eq_ignore_ascii_case(&ascii))
    }
}

#[cfg(target_os = "windows")]
fn install_termination_subclass(
    hwnd: windows_sys::Win32::Foundation::HWND,
    subclass: TerminationSubclass,
) {
    use windows_sys::Win32::UI::Shell::SetWindowSubclass;
    let subclass = Box::into_raw(Box::new(subclass));
    // SAFETY: `hwnd` is a live application window this process owns; the
    // `TerminationSubclass` allocation is reclaimed by
    // `remove_termination_subclass` before the window is destroyed.
    let installed = unsafe {
        SetWindowSubclass(
            hwnd,
            Some(session_end_proc),
            TERMINATION_SUBCLASS_ID,
            subclass as usize,
        )
    };
    if installed == 0 {
        let error = std::io::Error::last_os_error();
        // SAFETY: the subclass was not installed, so nothing else holds the
        // allocation `Box::into_raw` produced above.
        drop(unsafe { Box::from_raw(subclass) });
        tracing::error!(
            "hydrolysis runner: SetWindowSubclass failed on an application window, so its \
             session end skips on_terminate: {error}"
        );
    }
}

#[cfg(target_os = "windows")]
fn remove_termination_subclass(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::Shell::{GetWindowSubclass, RemoveWindowSubclass};
    // SAFETY: `hwnd` is still a live application window (this runs before
    // the winit window is dropped).
    unsafe {
        let mut refdata = 0usize;
        if GetWindowSubclass(
            hwnd,
            Some(session_end_proc),
            TERMINATION_SUBCLASS_ID,
            &raw mut refdata,
        ) != 0
            && RemoveWindowSubclass(hwnd, Some(session_end_proc), TERMINATION_SUBCLASS_ID) != 0
            && refdata != 0
        {
            let subclass = Box::from_raw(refdata as *mut TerminationSubclass);
            subclass
                .session_end
                .block_reasons
                .borrow_mut()
                .remove(&hwnd);
        }
    }
}

#[cfg(target_os = "windows")]
static CONSOLE_CLOSE: std::sync::OnceLock<winit::event_loop::EventLoopProxy<RunnerEvent>> =
    std::sync::OnceLock::new();

#[cfg(target_os = "windows")]
unsafe extern "system" fn console_close_handler(ctrl_type: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::CTRL_CLOSE_EVENT;
    if ctrl_type != CTRL_CLOSE_EVENT {
        return 0;
    }
    let event_proxy = CONSOLE_CLOSE.get().expect(
        "the console handler is registered only after its event loop is recorded in CONSOLE_CLOSE",
    );
    let (released, release) = mpsc::channel();
    let _ = event_proxy.send_event(RunnerEvent::ConsoleClose(released));
    let _ = release.recv();
    1
}

#[cfg(target_os = "windows")]
fn install_console_close_handler(event_proxy: &winit::event_loop::EventLoopProxy<RunnerEvent>) {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    if CONSOLE_CLOSE.set(event_proxy.clone()).is_err() {
        contract_violation!(
            "hydrolysis runner: the console close handler is installed once per process; the second install is ignored"
        );
        return;
    }
    // SAFETY: `console_close_handler` matches `PHANDLER_ROUTINE` and lives
    // for the whole process.
    let installed = unsafe { SetConsoleCtrlHandler(Some(console_close_handler), 1) };
    if installed == 0 {
        tracing::error!(
            "hydrolysis runner: failed to install the console close handler: {}; closing the console takes its default action",
            std::io::Error::last_os_error()
        );
    }
}

#[cfg(feature = "accessibility")]
impl From<AccessKitEvent> for RunnerEvent {
    fn from(value: AccessKitEvent) -> Self {
        Self::AccessKit(value)
    }
}

#[cfg(feature = "accessibility")]
#[derive(Clone)]
struct InitialAccessibilityTree {
    tree_update: accesskit::TreeUpdate,
}

#[cfg(feature = "accessibility")]
impl ActivationHandler for InitialAccessibilityTree {
    fn request_initial_tree(&mut self) -> Option<accesskit::TreeUpdate> {
        Some(self.tree_update.clone())
    }
}

#[derive(Clone)]
struct WinitMainThreadExecutor {
    runnable_tx: mpsc::Sender<Runnable>,
    event_proxy: winit::event_loop::EventLoopProxy<RunnerEvent>,
}

impl LocalExecutor for WinitMainThreadExecutor {
    type Task<T: 'static> = AsyncTask<T>;

    fn spawn_local<Fut>(&self, fut: Fut) -> Self::Task<Fut::Output>
    where
        Fut: Future + 'static,
    {
        let runnable_tx = self.runnable_tx.clone();
        let event_proxy = self.event_proxy.clone();
        let (runnable, task) = spawn_local_task(fut, move |runnable: Runnable| {
            if let Err(unsent) = runnable_tx.send(runnable) {
                std::mem::forget(unsent);
                return;
            }
            let _ = event_proxy.send_event(RunnerEvent::PollLocalTasks);
        });
        runnable.schedule();
        AsyncTask::from(task)
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "startup wires the event loop, the first windows and the executor in one ordered sequence; splitting it would obscure the setup order"
)]
pub fn run<W: Windows, M: AppMenuBar>(
    app: App<W, M>,
    style: impl crate::Style,
    #[cfg(hydrolysis_inspector)] inspector: Option<
        waterui_backend_core::inspector::InspectorRuntime,
    >,
) {
    let AppParts {
        windows,
        #[cfg(feature = "menu")]
        menu_bar,
        #[cfg(not(feature = "menu"))]
            menu_bar: _,
        env,
        last_window,
        termination,
        phase,
    } = app.into_parts();
    let windows = RootWindows::<ParleyEngine>::collect(windows, &env);
    let mut event_loop_builder = EventLoop::<RunnerEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        let activate_at_launch = should_activate_at_launch(&windows.initial);
        event_loop_builder
            .with_activation_policy(ActivationPolicy::Regular)
            .with_default_menu(false)
            .with_activate_ignoring_other_apps(activate_at_launch);
    }
    let event_loop = match event_loop_builder.build() {
        Ok(event_loop) => event_loop,
        Err(error) => {
            tracing::error!(
                "hydrolysis runner: failed to create the event loop: {error}; the app does not start"
            );
            return;
        }
    };
    let event_proxy = event_loop.create_proxy();
    let (local_runnable_tx, local_runnable_rx) = mpsc::channel::<Runnable>();
    let local_runnable_rx = Rc::new(local_runnable_rx);
    let local_executor = WinitMainThreadExecutor {
        runnable_tx: local_runnable_tx,
        event_proxy: event_proxy.clone(),
    };

    #[cfg(all(hydrolysis_inspector, feature = "inspector-signals"))]
    let _signal_scope = inspector
        .as_ref()
        .map(waterui_backend_core::inspector::InspectorRuntime::observe_signals);

    #[cfg(unix)]
    let _termination_signals = install_termination_handler(&event_proxy);
    #[cfg(windows)]
    install_termination_handler(&event_proxy);

    #[cfg(target_os = "windows")]
    let system_color_scheme = nami::binding(ColorScheme::Light);
    #[cfg(target_os = "windows")]
    let system_reduce_motion = Binding::new(query_windows_reduce_motion());
    #[cfg(target_os = "windows")]
    let (appearance, reduce_motion) = (
        system_color_scheme.clone(),
        ReduceMotion::new(system_reduce_motion.clone()),
    );
    #[cfg(target_os = "linux")]
    let linux_appearance = LinuxSystemAppearance::observe(&local_executor, {
        let event_proxy = event_proxy.clone();
        move || {
            let _ = event_proxy.send_event(RunnerEvent::MountPendingWindows);
        }
    });
    #[cfg(target_os = "linux")]
    let (appearance, reduce_motion) = (
        linux_appearance.scheme(),
        ReduceMotion::new(linux_appearance.reduce_motion()),
    );
    #[cfg(target_os = "linux")]
    let linux_locale = LinuxSystemLocale::observe(&local_executor);
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    let (appearance, reduce_motion) = (ColorScheme::Light, ReduceMotion::default());

    #[cfg(target_os = "windows")]
    let session_end = Rc::new(SessionEnd::default());
    let termination_host = WinitTerminationHost {
        event_proxy: event_proxy.clone(),
        #[cfg(target_os = "windows")]
        session_end: Rc::clone(&session_end),
    };

    let signals = DesktopSignals {
        pending_window: {
            let event_proxy = event_proxy.clone();
            Rc::new(move || {
                let _ = event_proxy.send_event(RunnerEvent::MountPendingWindows);
            })
        },
        declared_state_changed: {
            let event_proxy = event_proxy.clone();
            Rc::new(move |id| {
                let _ = event_proxy.send_event(RunnerEvent::DeclaredWindowStateChanged(id));
            })
        },
        #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
        close_window: {
            let event_proxy = event_proxy.clone();
            Rc::new(move |window| {
                #[cfg(all(hydrolysis_closable_windows, feature = "menu"))]
                let _ = event_proxy.send_event(RunnerEvent::CloseWindow(window));
                #[cfg(not(all(hydrolysis_closable_windows, feature = "menu")))]
                let _ = (&event_proxy, window);
            })
        },
    };

    let AssembledDesktop {
        state: desktop,
        #[cfg(feature = "menu")]
        menu_items,
    } = DesktopState::assemble(
        DesktopAssembly {
            env,
            windows,
            #[cfg(feature = "menu")]
            menu_bar,
            #[cfg(not(feature = "menu"))]
            _menu_bar: std::marker::PhantomData,
            appearance,
            reduce_motion,
            last_window,
            termination,
            termination_host,
            phase,
            #[cfg(hydrolysis_inspector)]
            inspector,
            signals,
        },
        style,
    );

    let window_icon = waterui_backend_core::ResourceContext::from_environment(desktop.env())
        .and_then(load_staged_window_icon);

    #[cfg(target_os = "windows")]
    #[cfg(feature = "menu")]
    let native_menu_bar =
        crate::platform::native_menu_bar::NativeMenuBar::install(&menu_items, desktop.env());
    #[cfg(not(target_os = "windows"))]
    #[cfg(feature = "menu")]
    let _ = menu_items;

    #[cfg(target_os = "windows")]
    let termination = desktop.termination().clone();

    let host = WinitHostState {
        window_icon,
        #[cfg(target_os = "windows")]
        #[cfg(feature = "menu")]
        native_menu_bar,
        painter: None,
        #[cfg(feature = "accessibility")]
        accesskit_adapters: HashMap::new(),
        #[cfg(feature = "accessibility")]
        last_accessibility_updates: HashMap::new(),
        local_executor: Some(local_executor),
        local_runnable_rx,
        event_proxy,
        #[cfg(target_os = "windows")]
        system_color_scheme,
        #[cfg(target_os = "windows")]
        system_reduce_motion,
        #[cfg(target_os = "linux")]
        linux_appearance,
        #[cfg(target_os = "linux")]
        _linux_locale: linux_locale,
        #[cfg(target_os = "windows")]
        termination,
        #[cfg(target_os = "windows")]
        session_end,
        #[cfg(target_os = "windows")]
        windows_boosted: false,
        #[cfg(hydrolysis_wayland_platform)]
        x11_state_watch: None,
    };

    let mut runner = WinitRunner { desktop, host };

    #[cfg(target_os = "windows")]
    // SAFETY: process-wide DXGI opt-out so VRR/high-refresh swaps are not virtualized to 60Hz.
    if let Err(error) = unsafe { DXGIDisableVBlankVirtualization() } {
        tracing::warn!("hydrolysis runner: DXGIDisableVBlankVirtualization failed: {error}");
    }

    event_loop.set_control_flow(ControlFlow::Wait);
    event_loop.listen_device_events(DeviceEvents::Always);
    let run_result = event_loop.run_app(&mut runner);
    #[cfg(target_os = "windows")]
    if runner.host.windows_boosted {
        // SAFETY: restore DirectComposition compositor clock boost on loop exit.
        let _ = unsafe { DCompositionBoostCompositorClock(false) };
        runner.host.windows_boosted = false;
    }
    waterui_locale::shutdown_current_thread_runtime_locale_state();
    let _ = runner.host.drain_local_executor_queue();
    if let Err(error) = run_result {
        tracing::error!("hydrolysis runner: event loop failed: {error}; the app exits");
    }
}

struct WinitHostState {
    window_icon: Option<winit::window::Icon>,
    #[cfg(target_os = "windows")]
    #[cfg(feature = "menu")]
    native_menu_bar: crate::platform::native_menu_bar::NativeMenuBar,
    painter: Option<WinitPainter>,
    #[cfg(feature = "accessibility")]
    accesskit_adapters: HashMap<WindowId, AccessKitAdapter>,
    #[cfg(feature = "accessibility")]
    last_accessibility_updates: HashMap<WindowId, accesskit::TreeUpdate>,
    local_executor: Option<WinitMainThreadExecutor>,
    local_runnable_rx: Rc<mpsc::Receiver<Runnable>>,
    event_proxy: winit::event_loop::EventLoopProxy<RunnerEvent>,
    #[cfg(target_os = "windows")]
    system_color_scheme: nami::Binding<waterui_controls::theme::ColorScheme>,
    #[cfg(target_os = "windows")]
    system_reduce_motion: Binding<bool>,
    #[cfg(target_os = "linux")]
    linux_appearance: crate::platform::linux_appearance::SystemAppearance,
    #[cfg(target_os = "linux")]
    _linux_locale: LinuxSystemLocale,
    #[cfg(target_os = "windows")]
    termination: TerminationHandle,
    #[cfg(target_os = "windows")]
    session_end: Rc<SessionEnd>,
    #[cfg(target_os = "windows")]
    windows_boosted: bool,
    #[cfg(hydrolysis_wayland_platform)]
    x11_state_watch: Option<X11StateWatch>,
}

struct WinitHost<'a> {
    event_loop: &'a ActiveEventLoop,
    state: &'a mut WinitHostState,
}

struct WinitRunner {
    desktop: DesktopState<WindowId, WinitWindow>,
    host: WinitHostState,
}

fn load_staged_window_icon(
    resources: &waterui_backend_core::ResourceContext,
) -> Option<winit::window::Icon> {
    let root = waterui_assets::bundle_root(resources);
    let path = root.join(waterui_assets::WINDOW_ICON_FILE);
    let file = std::fs::File::open(&path).ok()?;
    let decoder = png::Decoder::new(std::io::BufReader::new(file));
    let mut reader = match decoder.read_info() {
        Ok(reader) => reader,
        Err(error) => {
            tracing::warn!(
                "staged window icon {} is not decodable: {error}",
                path.display()
            );
            return None;
        }
    };
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let info = match reader.next_frame(&mut pixels) {
        Ok(info) => info,
        Err(error) => {
            tracing::warn!(
                "staged window icon {} is not decodable: {error}",
                path.display()
            );
            return None;
        }
    };
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        tracing::warn!(
            "staged window icon {} must be 8-bit RGBA, got {:?}/{:?}",
            path.display(),
            info.color_type,
            info.bit_depth
        );
        return None;
    }
    pixels.truncate(info.buffer_size());
    match winit::window::Icon::from_rgba(pixels, info.width, info.height) {
        Ok(icon) => Some(icon),
        Err(error) => {
            tracing::warn!("staged window icon {} is unusable: {error}", path.display());
            None
        }
    }
}

fn arm_window_focus_requests<C, T>(window: &WindowParts<C, T>, native_window: &Arc<NativeWindow>) {
    let native = Arc::downgrade(native_window);
    window.arm_focus_requests(move || {
        if let Some(native) = native.upgrade() {
            native.focus_window();
        }
    });
}

fn native_window_attributes<C, T>(
    window: &WindowParts<C, T>,
    env: &Environment,
    activates: bool,
    icon: Option<winit::window::Icon>,
) -> winit::window::WindowAttributes {
    let frame = crate::platform::validated_window_frame(window.frame.snapshot());
    let state = window.state.snapshot();
    let fullscreen = matches!(state, WindowState::Fullscreen);
    let maximized = matches!(state, WindowState::Maximized);
    #[cfg(target_os = "windows")]
    let defaults = {
        use winit::platform::windows::WindowAttributesExtWindows as _;
        NativeWindow::default_attributes().with_taskbar_icon(icon.clone())
    };
    #[cfg(not(target_os = "windows"))]
    let defaults = NativeWindow::default_attributes();
    let attributes = defaults
        .with_window_icon(icon)
        .with_title(window.display_title().snapshot().as_str())
        .with_resizable(window.resizable)
        .with_enabled_buttons(crate::platform::enabled_window_buttons(window.closable))
        .with_visible(false)
        .with_fullscreen(fullscreen.then_some(winit::window::Fullscreen::Borderless(None)))
        .with_maximized(maximized)
        .with_window_level(match window.level.snapshot() {
            waterui_backend_core::window::WindowLevel::Normal => winit::window::WindowLevel::Normal,
            waterui_backend_core::window::WindowLevel::AlwaysOnTop => {
                winit::window::WindowLevel::AlwaysOnTop
            }
        })
        .with_active(activates && window.activation == Activation::OnShow)
        .with_transparent(super::window_requires_transparency(window, env))
        .with_decorations(!matches!(
            window.style.snapshot(),
            waterui_backend_core::window::WindowStyle::Borderless
        ))
        .with_inner_size(winit::dpi::LogicalSize::new(
            f64::from(frame.width()),
            f64::from(frame.height()),
        ))
        .with_position(winit::dpi::LogicalPosition::new(
            f64::from(frame.x()),
            f64::from(frame.y()),
        ));

    #[cfg(hydrolysis_wayland_platform)]
    let attributes = {
        use winit::platform::{wayland::WindowAttributesExtWayland, x11::WindowAttributesExtX11};
        match window_desktop_identity(window) {
            Some((class, instance)) => WindowAttributesExtWayland::with_name(
                WindowAttributesExtX11::with_name(attributes, class.as_str(), instance.as_str()),
                class.as_str(),
                instance.as_str(),
            ),
            None => attributes,
        }
    };
    match window.resize_increments.as_ref() {
        Some(signal) => {
            let size = signal.snapshot();
            attributes.with_resize_increments(winit::dpi::LogicalSize::new(
                f64::from(size.width),
                f64::from(size.height),
            ))
        }
        None => attributes,
    }
}

impl WinitHostState {
    fn drain_runnable_queue(local_runnable_rx: &mpsc::Receiver<Runnable>) -> bool {
        let mut drained = false;
        while let Ok(runnable) = local_runnable_rx.try_recv() {
            drained = true;
            runnable.run();
        }
        drained
    }

    fn drain_local_executor_queue(&self) -> bool {
        Self::drain_runnable_queue(&self.local_runnable_rx)
    }

    fn exit_after_runtime_cleanup(&self, event_loop: &ActiveEventLoop) {
        waterui_locale::shutdown_current_thread_runtime_locale_state();
        let _ = self.drain_local_executor_queue();
        event_loop.exit();
    }

    #[cfg(any(feature = "menu", feature = "color-picker"))]
    fn current_window_origin<E: crate::text::TextEngine>(
        runtime: &RuntimeWindow<WinitWindow, E>,
    ) -> HydrolysisWindowOrigin {
        let native_window = runtime.platform.native_window();
        if let Ok(position) = native_window.outer_position() {
            let logical = position.to_logical::<f64>(native_window.scale_factor());
            return HydrolysisWindowOrigin {
                x: crate::num_cast::f64_as_f32(logical.x),
                y: crate::num_cast::f64_as_f32(logical.y),
            };
        }
        runtime_window_origin(runtime)
    }

    #[cfg(target_os = "windows")]
    fn attach_windows_chrome(&self, native_window: &NativeWindow) {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(handle) = native_window.window_handle()
            && let RawWindowHandle::Win32(win) = handle.as_raw()
        {
            #[cfg(feature = "menu")]
            self.native_menu_bar.attach_hwnd(
                win.hwnd.get(),
                crate::renderer::WindowId::Winit(native_window.id()),
            );
            install_termination_subclass(
                win.hwnd.get() as windows_sys::Win32::Foundation::HWND,
                TerminationSubclass {
                    termination: self.termination.clone(),
                    session_end: Rc::clone(&self.session_end),
                    runnables: Rc::clone(&self.local_runnable_rx),
                    reduce_motion: self.system_reduce_motion.clone(),
                },
            );
        }
    }

    #[cfg(target_os = "windows")]
    fn detach_menu_bar_hwnd<E: crate::text::TextEngine>(
        &self,
        runtime: &RuntimeWindow<WinitWindow, E>,
    ) {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(handle) = runtime.platform.native_window().window_handle()
            && let RawWindowHandle::Win32(win) = handle.as_raw()
        {
            #[cfg(feature = "menu")]
            self.native_menu_bar.detach_hwnd(win.hwnd.get());
            remove_termination_subclass(win.hwnd.get() as windows_sys::Win32::Foundation::HWND);
        }
    }

    #[cfg(target_os = "windows")]
    fn sync_windows_compositor_boost(
        &mut self,
        windows: &HashMap<WindowId, RuntimeWindow<WinitWindow, ParleyEngine>>,
    ) {
        let want_boost = windows.values().any(|runtime| {
            let peak = runtime.refresh_rate_hz.map_or(60.0, f64_as_f32);
            should_boost_windows_clock(runtime.effective_frame_rate_vote(), peak)
        });
        if want_boost == self.windows_boosted {
            return;
        }
        // SAFETY: main-thread DirectComposition compositor clock boost toggle.
        match unsafe { DCompositionBoostCompositorClock(want_boost) } {
            Ok(()) => {
                self.windows_boosted = want_boost;
            }
            Err(error) => {
                tracing::warn!(
                    want_boost,
                    "hydrolysis runner: DCompositionBoostCompositorClock failed: {error}"
                );
            }
        }
    }

    fn start_main_thread_executor(&mut self, event_loop: &ActiveEventLoop, env: &Environment) {
        let Some(local_executor) = self.local_executor.take() else {
            return;
        };
        let refresh_rate = event_loop
            .available_monitors()
            .filter_map(|monitor| monitor.refresh_rate_millihertz())
            .max()
            .and_then(NonZeroU32::new)
            .map_or_else(
                || {
                    tracing::debug!(
                        "hydrolysis runner: no monitor reported a refresh rate, executor paced at the headless rate"
                    );
                    waterui_backend_core::task::RefreshRate::HEADLESS
                },
                waterui_backend_core::task::RefreshRate::from_millihertz,
            );
        #[cfg(hydrolysis_inspector)]
        let inspector_probe = env
            .get::<waterui_backend_core::inspector::InspectorRuntime>()
            .map(|inspector| {
                inspector.task_probe() as Arc<dyn waterui_backend_core::task::RuntimeProbe>
            });
        #[cfg(not(hydrolysis_inspector))]
        let inspector_probe: Option<Arc<dyn waterui_backend_core::task::RuntimeProbe>> = {
            let _ = env;
            None
        };
        let _ = try_init_local_executor(
            waterui_backend_core::task::monitored_local_executor_with_probes(
                local_executor,
                refresh_rate,
                inspector_probe,
            ),
        );
        waterui_locale::start_system_locale_listener();
    }

    fn open_platform_window<C, T>(
        &mut self,
        native_window: Arc<NativeWindow>,
        window: &WindowParts<C, T>,
        env: &Environment,
    ) -> Option<WinitWindow> {
        let wake = {
            let event_proxy = self.event_proxy.clone();
            let window_id = native_window.id();
            HostRedraw::new(move || {
                let _ = event_proxy.send_event(RunnerEvent::RedrawWindow(window_id));
            })
        };
        let created = WinitWindow::open_with_painter(
            native_window,
            wake,
            self.painter.as_ref(),
            super::window_requires_transparency(window, env),
            crate::platform::WindowPresentation::from_parts(window),
            self.window_icon.clone(),
        );
        let (platform, painter) = match created {
            Ok(created) => created,
            Err(error) if self.painter.is_some() => {
                tracing::error!(
                    "{:#}; the window is not mounted",
                    waterui_core::Error::from(error)
                );
                return None;
            }
            Err(error) => super::exit_without_gpu(error),
        };
        if self.painter.is_none() {
            self.painter = Some(painter);
        }
        Some(platform)
    }
}

impl DesktopHost for WinitHost<'_> {
    type WindowId = WindowId;
    type PlatformWindow = WinitWindow;

    fn before_mount(&mut self, env: &Environment) -> bool {
        self.state.start_main_thread_executor(self.event_loop, env);
        #[cfg(target_os = "windows")]
        if let Some(theme) = self.event_loop.system_theme() {
            sync_system_color_scheme(&self.state.system_color_scheme, theme);
        } else {
            contract_violation!(
                "winit reports the system theme on Windows, but reported none; the color scheme keeps its placeholder"
            );
        }
        #[cfg(target_os = "linux")]
        {
            self.state.linux_appearance.initial_read_done()
        }
        #[cfg(not(target_os = "linux"))]
        {
            true
        }
    }

    fn resolve_placement_monitor(
        &self,
        selector: MonitorSelector,
        focused_window: Option<Self::WindowId>,
        last_pointer_window: Option<Self::WindowId>,
        windows: &HashMap<Self::WindowId, RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) -> Option<Monitor> {
        crate::runner::placement::resolve_placement_monitor(
            &crate::runner::placement::PlacementContext {
                event_loop: self.event_loop,
                focused_window: focused_window
                    .and_then(|id| windows.get(&id))
                    .map(|runtime| runtime.platform.native_window()),
                pointer_window: last_pointer_window
                    .and_then(|id| windows.get(&id))
                    .map(|runtime| runtime.platform.native_window()),
            },
            selector,
        )
    }

    fn create_platform_window(
        &mut self,
        window: &RootWindow<ParleyEngine>,
        env: &Environment,
        activates: bool,
        _theme: &Rc<dyn crate::theme::WidgetTheme>,
    ) -> Option<(Self::WindowId, Self::PlatformWindow)> {
        let attributes =
            native_window_attributes(window, env, activates, self.state.window_icon.clone());
        let native_window = match self.event_loop.create_window(attributes) {
            Ok(native_window) => Arc::new(native_window),
            Err(error) => {
                tracing::error!(
                    "hydrolysis runner: failed to create the winit window: {error}; the window is not mounted"
                );
                return None;
            }
        };
        arm_window_focus_requests(window, &native_window);
        #[cfg(hydrolysis_wayland_platform)]
        if let Some(xid) = x11_state_watch::x11_window_id(&native_window) {
            if self.state.x11_state_watch.is_none() {
                match X11StateWatch::connect(self.state.event_proxy.clone()) {
                    Ok(watch) => self.state.x11_state_watch = Some(watch),
                    Err(error) => tracing::error!(
                        "hydrolysis runner: failed to start the X11 state watch: {error}; minimize goes undetected"
                    ),
                }
            }
            if let Some(watch) = self.state.x11_state_watch.as_ref()
                && let Err(error) = watch.select(xid)
            {
                tracing::error!(
                    "hydrolysis runner: failed to subscribe to X11 window state events: {error}; minimize goes undetected for this window"
                );
            }
        }
        #[cfg(target_os = "windows")]
        if activates {
            self.state.attach_windows_chrome(&native_window);
        }
        let platform = self
            .state
            .open_platform_window(native_window, window, env)?;
        Some((platform.id(), platform))
    }

    fn renderer_window_id(&self, id: Self::WindowId) -> crate::renderer::WindowId {
        crate::renderer::WindowId::Winit(id)
    }

    #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
    fn host_window_id(&self, id: crate::renderer::WindowId) -> Option<Self::WindowId> {
        #[cfg(all(hydrolysis_closable_windows, feature = "menu"))]
        {
            id.as_winit()
        }
        #[cfg(not(all(hydrolysis_closable_windows, feature = "menu")))]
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
        #[cfg(feature = "accessibility")]
        {
            let initial_tree_update = runtime.renderer.take_accessibility_tree_update().expect(
                "hydrolysis winit accessibility: initial tree update missing after initial semantic rebuild",
            );
            let last_tree_update = initial_tree_update.clone();
            let adapter = AccessKitAdapter::with_mixed_handlers(
                self.event_loop,
                runtime.platform.native_window(),
                InitialAccessibilityTree {
                    tree_update: initial_tree_update,
                },
                self.state.event_proxy.clone(),
            );
            tracing::trace!(
                target: "waterui::hydrolysis::a11y",
                window_id = ?id,
                title = runtime.window.title.snapshot().as_str(),
                "created accesskit adapter for window"
            );
            self.state
                .last_accessibility_updates
                .insert(id, last_tree_update);
            self.state.accesskit_adapters.insert(id, adapter);
        }
        #[cfg(not(feature = "accessibility"))]
        let _ = id;

        #[cfg(hydrolysis_desktop_queries)]
        crate::runner::placement::apply_activation(
            self.event_loop,
            runtime.platform.native_window(),
            activation,
        );
        if runtime.window.state.snapshot() != WindowState::Closed {
            crate::runner::placement::show_at_mount(runtime.platform.native_window(), activation);
            if activates && activation == Activation::OnShow {
                runtime.platform.native_window().focus_window();
            }
        }
    }

    #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
    fn request_window_close(
        &mut self,
        runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
    ) {
        #[cfg(all(hydrolysis_closable_windows, feature = "menu"))]
        runtime.platform.request_close();
        #[cfg(not(all(hydrolysis_closable_windows, feature = "menu")))]
        let _ = runtime;
    }

    fn focus_window(
        &mut self,
        _id: Self::WindowId,
        runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
    ) {
        runtime.platform.native_window().focus_window();
    }

    #[cfg(any(feature = "menu", feature = "color-picker"))]
    fn window_origin(
        &self,
        runtime: &RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
    ) -> HydrolysisWindowOrigin {
        WinitHostState::current_window_origin(runtime)
    }

    fn on_window_removing(
        &mut self,
        id: Self::WindowId,
        runtime: Option<&RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) {
        #[cfg(target_os = "windows")]
        if let Some(runtime) = runtime {
            self.state.detach_menu_bar_hwnd(runtime);
        }
        #[cfg(not(target_os = "windows"))]
        let _ = runtime;
        #[cfg(feature = "accessibility")]
        {
            self.state.accesskit_adapters.remove(&id);
            self.state.last_accessibility_updates.remove(&id);
        }
        #[cfg(not(feature = "accessibility"))]
        let _ = id;
    }

    fn on_windows_changed(
        &mut self,
        windows: &HashMap<Self::WindowId, RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) {
        #[cfg(target_os = "windows")]
        self.state.sync_windows_compositor_boost(windows);
        #[cfg(not(target_os = "windows"))]
        let _ = windows;
    }
}

impl WinitRunner {
    fn redraw_window(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId) {
        let env = self.desktop.env().clone();
        let Some(runtime) = self.desktop.windows_mut().get_mut(&window_id) else {
            return;
        };
        let frame = render_window(runtime, &env, &mut || {
            WinitHostState::drain_runnable_queue(&self.host.local_runnable_rx)
        });
        if let WindowFrame::Failed(error) = frame {
            let mut host = WinitHost {
                event_loop,
                state: &mut self.host,
            };
            self.desktop.end_failed_window(&mut host, window_id, error);
            #[cfg(target_os = "windows")]
            self.host
                .sync_windows_compositor_boost(self.desktop.windows());
            return;
        }
        #[cfg(target_os = "windows")]
        self.host
            .sync_windows_compositor_boost(self.desktop.windows());
        #[cfg(feature = "accessibility")]
        {
            let Some(runtime) = self.desktop.windows_mut().get_mut(&window_id) else {
                return;
            };
            if let Some(adapter) = self.host.accesskit_adapters.get_mut(&window_id) {
                if let Some(update) = runtime.renderer.take_accessibility_tree_update() {
                    self.host
                        .last_accessibility_updates
                        .insert(window_id, update.clone());
                    tracing::trace!(
                        target: "waterui::hydrolysis::a11y",
                        window_id = ?window_id,
                        "publishing accessibility tree update on redraw"
                    );
                    adapter.update_if_active(|| update);
                } else {
                    tracing::trace!(
                        target: "waterui::hydrolysis::a11y",
                        window_id = ?window_id,
                        "no accessibility tree update available on redraw"
                    );
                }
            }
        }
    }

    #[cfg(feature = "accessibility")]
    fn accesskit_event(&mut self, event: AccessKitEvent) {
        let accessibility_active = Rc::clone(self.desktop.accessibility_active());
        let Some(runtime) = self.desktop.windows_mut().get_mut(&event.window_id) else {
            return;
        };
        let Some(adapter) = self.host.accesskit_adapters.get_mut(&event.window_id) else {
            return;
        };
        match event.window_event {
            AccessKitWindowEvent::InitialTreeRequested => {
                accessibility_active.set(true);
                tracing::trace!(
                    target: "waterui::hydrolysis::a11y",
                    window_id = ?event.window_id,
                    "accesskit initial tree requested"
                );
                if let Some(update) = runtime.renderer.take_accessibility_tree_update() {
                    self.host
                        .last_accessibility_updates
                        .insert(event.window_id, update.clone());
                    tracing::trace!(
                        target: "waterui::hydrolysis::a11y",
                        window_id = ?event.window_id,
                        "publishing accessibility tree update for initial request"
                    );
                    adapter.update_if_active(|| update);
                } else if let Some(update) = self
                    .host
                    .last_accessibility_updates
                    .get(&event.window_id)
                    .cloned()
                {
                    tracing::trace!(
                        target: "waterui::hydrolysis::a11y",
                        window_id = ?event.window_id,
                        "replaying cached accessibility tree update for initial request"
                    );
                    adapter.update_if_active(|| update);
                } else {
                    tracing::trace!(
                        target: "waterui::hydrolysis::a11y",
                        window_id = ?event.window_id,
                        "missing accessibility tree update for initial request, scheduling rebuild"
                    );
                    runtime.request_refresh();
                    runtime.request_redraw();
                    runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
                }
            }
            AccessKitWindowEvent::ActionRequested(request) => {
                tracing::trace!(
                    target: "waterui::hydrolysis::a11y",
                    window_id = ?event.window_id,
                    action = ?request.action,
                    target = ?request.target_node,
                    "accesskit action requested"
                );
                let env = self.desktop.env().clone();
                let Some(runtime) = self.desktop.windows_mut().get_mut(&event.window_id) else {
                    return;
                };
                #[cfg(any(feature = "menu", feature = "color-picker"))]
                let action_env = &env.extending(WinitHostState::current_window_origin(runtime));
                #[cfg(not(any(feature = "menu", feature = "color-picker")))]
                let action_env = &env;
                if runtime
                    .renderer
                    .handle_accessibility_action(request, action_env)
                {
                    runtime.request_refresh();
                    runtime.request_redraw();
                    runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
                }
                self.desktop.flush_cross_window_rebuild_requests();
            }
            AccessKitWindowEvent::AccessibilityDeactivated => {
                accessibility_active.set(false);
            }
        }
    }
}

impl ApplicationHandler<RunnerEvent> for WinitRunner {
    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        let _ = self.desktop.set_suspended(true);
        self.desktop.sync_app_phase();
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let was_suspended = self.desktop.set_suspended(false);
        let _ = self.host.drain_local_executor_queue();
        {
            let mut host = WinitHost {
                event_loop,
                state: &mut self.host,
            };
            self.desktop.mount_pending_windows(&mut host);
        }
        for runtime in self.desktop.windows_mut().values_mut() {
            runtime.sync_occlusion();
            runtime.request_redraw();
            runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
        }
        if was_suspended {
            self.desktop.sync_app_phase();
        }
        self.desktop.exit_if_last_window_closed();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let _ = self.host.drain_local_executor_queue();
        let is_pointer_press = match &event {
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            } => true,
            WindowEvent::Touch(touch) => touch.phase == TouchPhase::Started,
            _ => false,
        };
        if is_pointer_press {
            self.desktop.note_window_pointer_press();
        }
        let mut phase_event = false;
        match &event {
            WindowEvent::Focused(focused) => {
                self.desktop.note_window_focus(window_id, *focused);
                phase_event = true;
            }
            WindowEvent::Occluded(_) => {
                phase_event = true;
            }
            #[cfg(target_os = "windows")]
            WindowEvent::ThemeChanged(theme) => {
                sync_system_color_scheme(&self.host.system_color_scheme, *theme);
            }
            WindowEvent::CursorMoved { .. }
            | WindowEvent::CursorEntered { .. }
            | WindowEvent::MouseInput { .. }
            | WindowEvent::Touch(_) => {
                self.desktop.note_pointer_window(window_id);
            }
            _ => {}
        }
        let should_close = {
            let env = self.desktop.env().clone();
            let Some(runtime) = self.desktop.windows_mut().get_mut(&window_id) else {
                return;
            };
            #[cfg(feature = "accessibility")]
            if let Some(adapter) = self.host.accesskit_adapters.get_mut(&window_id) {
                adapter.process_event(runtime.platform.native_window(), &event);
            }
            runtime.platform.handle_window_event(&event);
            runtime.sync_occlusion();
            let host = WinitHost {
                event_loop,
                state: &mut self.host,
            };
            DesktopState::handle_runtime_input_events(runtime, &env, &host)
        };
        if phase_event {
            self.desktop.sync_app_phase();
        }

        if self.desktop.has_pending_windows() {
            let mut host = WinitHost {
                event_loop,
                state: &mut self.host,
            };
            self.desktop.mount_pending_windows(&mut host);
        }

        self.desktop.flush_cross_window_rebuild_requests();

        if should_close {
            let mut host = WinitHost {
                event_loop,
                state: &mut self.host,
            };
            self.desktop.reap_closed_window(&mut host, window_id);
            return;
        }

        if event == WindowEvent::RedrawRequested {
            self.redraw_window(event_loop, window_id);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let _ = self.host.drain_local_executor_queue();
        #[cfg(target_os = "windows")]
        #[cfg(feature = "menu")]
        self.host.native_menu_bar.pump_menu_events();
        {
            let mut host = WinitHost {
                event_loop,
                state: &mut self.host,
            };
            self.desktop.mount_pending_windows(&mut host);
        }
        let next_gesture_deadline = self.desktop.advance_windows(Instant::now());
        #[cfg(target_os = "windows")]
        self.host
            .sync_windows_compositor_boost(self.desktop.windows());
        if let Some(deadline) = next_gesture_deadline {
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
        self.desktop.dismiss_popups_if_outside_pressed();
        {
            let mut host = WinitHost {
                event_loop,
                state: &mut self.host,
            };
            self.desktop.remove_closed_windows(&mut host);
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if let DeviceEvent::Button {
            state: ElementState::Pressed,
            ..
        } = event
        {
            self.desktop.note_device_pointer_press();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: RunnerEvent) {
        match event {
            RunnerEvent::PollLocalTasks => {
                let _ = self.host.drain_local_executor_queue();
            }
            RunnerEvent::MountPendingWindows => {
                let mut host = WinitHost {
                    event_loop,
                    state: &mut self.host,
                };
                self.desktop.mount_pending_windows(&mut host);
            }
            RunnerEvent::DeclaredWindowStateChanged(declared_id) => {
                let mut host = WinitHost {
                    event_loop,
                    state: &mut self.host,
                };
                self.desktop
                    .reconcile_declared_window(&mut host, declared_id);
            }
            RunnerEvent::RedrawWindow(window_id) => {
                if let Some(runtime) = self.desktop.windows().get(&window_id) {
                    runtime.platform.native_window().request_redraw();
                }
            }
            #[cfg(feature = "accessibility")]
            RunnerEvent::AccessKit(event) => self.accesskit_event(event),
            #[cfg(any(unix, windows))]
            RunnerEvent::Terminate => {
                self.desktop.request_required_termination();
            }
            #[cfg(target_os = "windows")]
            RunnerEvent::ConsoleClose(release) => {
                self.host.session_end.release_console_on_terminate(release);
                self.desktop.request_required_termination();
            }
            RunnerEvent::TerminationFinished => {
                self.host.exit_after_runtime_cleanup(event_loop);
            }
            #[cfg(hydrolysis_closable_windows)]
            #[cfg(feature = "menu")]
            RunnerEvent::CloseWindow(source) => {
                let mut host = WinitHost {
                    event_loop,
                    state: &mut self.host,
                };
                self.desktop.close_window(&mut host, source);
            }
            #[cfg(hydrolysis_wayland_platform)]
            RunnerEvent::X11VisibilitySignal => {
                for runtime in self.desktop.windows_mut().values_mut() {
                    runtime.platform.refresh_visibility_signals();
                    runtime.sync_occlusion();
                }
                self.desktop.sync_app_phase();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::native_window_attributes;
    #[cfg(windows)]
    use super::{TerminationAction, TerminationRequests};
    use waterui_backend_core::window::Window;
    use waterui_core::{Binding, binding};

    #[cfg(windows)]
    #[test]
    fn first_termination_signal_asks_the_loop_and_later_ones_do_not() {
        let requests = TerminationRequests::default();

        assert_eq!(requests.record(), TerminationAction::RequestExit);
        assert_eq!(requests.record(), TerminationAction::ForceExit);
        assert_eq!(requests.record(), TerminationAction::ForceExit);
    }

    #[test]
    fn popup_window_attributes_do_not_activate() {
        let env = crate::renderer::tests::test_environment();
        let window = Window::new("", || ()).into_parts(&env);

        assert!(native_window_attributes(&window, &env, true, None).active);
        assert!(!native_window_attributes(&window, &env, false, None).active);
    }

    #[test]
    fn window_attributes_carry_the_requested_frame() {
        use waterui_core::layout::{Point, Rect, Size};
        let frame = Binding::new(Rect::new(Point::new(12.0, 34.0), Size::new(800.0, 300.0)));
        let env = crate::renderer::tests::test_environment();
        let window = Window::new("", || ()).frame(&frame).into_parts(&env);

        let attributes = native_window_attributes(&window, &env, false, None);
        assert_eq!(
            attributes.position,
            Some(winit::dpi::Position::Logical(
                winit::dpi::LogicalPosition::new(12.0, 34.0)
            )),
            "the requested origin must travel with the window attributes: a position set while unmapped is dropped on X11"
        );
        assert_eq!(
            attributes.inner_size,
            Some(winit::dpi::Size::Logical(winit::dpi::LogicalSize::new(
                800.0, 300.0
            ))),
        );
    }

    #[test]
    fn window_attributes_disable_only_the_close_button_on_a_non_closable_window() {
        use winit::window::WindowButtons;

        let env = crate::renderer::tests::test_environment();
        let window = Window::new("", || ()).closable(false).into_parts(&env);

        assert_eq!(
            native_window_attributes(&window, &env, false, None).enabled_buttons,
            WindowButtons::MINIMIZE | WindowButtons::MAXIMIZE,
            "a non-closable window drops only the close button"
        );

        let window = Window::new("", || ()).into_parts(&env);
        assert_eq!(
            native_window_attributes(&window, &env, false, None).enabled_buttons,
            WindowButtons::all(),
            "a closable window keeps every title-bar button"
        );
    }

    #[test]
    fn theme_reports_write_the_scheme_only_on_a_move() {
        use nami::Signal as _;
        use std::cell::Cell;
        use std::rc::Rc;
        use waterui_controls::theme::ColorScheme;
        use winit::window::Theme;

        let scheme = binding(ColorScheme::Light);
        let notifications = Rc::new(Cell::new(0_u32));
        let _guard = scheme.watch({
            let notifications = Rc::clone(&notifications);
            move |_| notifications.set(notifications.get() + 1)
        });

        super::sync_system_color_scheme(&scheme, Theme::Light);
        assert_eq!(notifications.get(), 0);

        super::sync_system_color_scheme(&scheme, Theme::Dark);
        assert_eq!(scheme.snapshot(), ColorScheme::Dark);
        assert_eq!(notifications.get(), 1);

        super::sync_system_color_scheme(&scheme, Theme::Dark);
        assert_eq!(notifications.get(), 1, "a repeated report writes nothing");

        super::sync_system_color_scheme(&scheme, Theme::Light);
        assert_eq!(scheme.snapshot(), ColorScheme::Light);
        assert_eq!(notifications.get(), 2);
    }

    #[test]
    fn windows_reduce_motion_sync_writes_only_on_change() {
        use std::cell::Cell;
        use std::rc::Rc;

        use nami::Signal as _;

        use super::sync_reduce_motion;

        let reduce_motion = binding(false);
        let notifications = Rc::new(Cell::new(0_u32));
        let _guard = reduce_motion.watch({
            let notifications = Rc::clone(&notifications);
            move |_| notifications.set(notifications.get() + 1)
        });

        sync_reduce_motion(&reduce_motion, false);
        assert_eq!(notifications.get(), 0);

        sync_reduce_motion(&reduce_motion, true);
        assert!(reduce_motion.snapshot());
        assert_eq!(notifications.get(), 1);

        sync_reduce_motion(&reduce_motion, true);
        assert_eq!(notifications.get(), 1);

        sync_reduce_motion(&reduce_motion, false);
        assert!(!reduce_motion.snapshot());
        assert_eq!(notifications.get(), 2);
    }
}
