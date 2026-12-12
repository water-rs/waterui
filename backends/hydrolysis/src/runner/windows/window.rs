//! One Win32 desktop window and its window procedure.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nami::Signal as _;
use waterui_backend_core::app::TerminationKind;
use waterui_backend_core::window::{
    Activation, UserAttention, WindowIcon, WindowLevel, WindowParts, WindowState,
    WindowStyle as WuiStyle,
};
use waterui_core::Environment;
use waterui_core::layout::{Rect, Size};
use waterui_frame_rate::FrameRate;
use waterui_interaction::cursor::CursorStyle;
use waterui_layout::padding::EdgeInsets;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DwmExtendFrameIntoClientArea, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MonitorFromWindow, RGBQUAD,
};
use windows::Win32::System::Shutdown::ShutdownBlockReasonCreate;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, SetFocus};
use windows::Win32::UI::Input::Pointer::{GetPointerInfo, POINTER_INFO};
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateIconIndirect, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow,
    FLASHW_ALL, FLASHW_TIMERNOFG, FLASHWINFO, FlashWindowEx, GWL_EXSTYLE, GWL_STYLE, GWLP_USERDATA,
    GetClientRect, GetMenu, GetWindowLongPtrW, GetWindowRect, HICON, HTCAPTION, HTCLIENT, ICON_BIG,
    ICON_SMALL, ICONINFO, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_IBEAM, IDC_NO, IDC_SIZEALL,
    IDC_SIZENS, IDC_SIZEWE, IDC_WAIT, IsIconic, IsWindowVisible, LoadCursorW, MINMAXINFO,
    PostMessageW, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetCursor, SetWindowLongPtrW, SetWindowPos,
    SetWindowTextW, ShowWindow, USER_DEFAULT_SCREEN_DPI, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_ACTIVATEAPP, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_ENDSESSION, WM_ERASEBKGND,
    WM_GETDPISCALEDSIZE, WM_GETMINMAXINFO, WM_GETOBJECT, WM_IME_CHAR, WM_IME_COMPOSITION,
    WM_IME_ENDCOMPOSITION, WM_IME_STARTCOMPOSITION, WM_INPUTLANGCHANGE, WM_KEYDOWN, WM_KEYUP,
    WM_KILLFOCUS, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WM_NCCALCSIZE, WM_NCCREATE,
    WM_NCDESTROY, WM_NCLBUTTONDOWN, WM_POINTERCAPTURECHANGED, WM_POINTERDOWN, WM_POINTERENTER,
    WM_POINTERHWHEEL, WM_POINTERLEAVE, WM_POINTERUP, WM_POINTERUPDATE, WM_POINTERWHEEL,
    WM_QUERYENDSESSION, WM_RBUTTONDOWN, WM_SETCURSOR, WM_SETFOCUS, WM_SETICON, WM_SETTINGCHANGE,
    WM_SHOWWINDOW, WM_SIZE, WM_SIZING, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN,
    WS_EX_NOACTIVATE, WS_EX_TOPMOST, WS_MAXIMIZEBOX, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SYSMENU,
    WS_THICKFRAME,
};
use windows::core::{PCWSTR, w};

use super::input;
use super::pacing::CompositorPacer;
use super::surface::{Win32Painter, Win32Presentation};
use super::{HostNotification, Notifications, post_host_notification};
use crate::num_cast::{
    f64_as_f32, f64_as_i32, f64_as_u32, i32_as_f32, isize_as_u32, u32_as_isize, usize_as_f64,
    usize_as_u32,
};
use crate::platform::{
    InputConventions, InputEvent, KeyState, PaintedWindow, PlatformWindow, PointerButton,
    PointerKind, ScrollPlatform, TextInputState, TouchScrollConfig, WindowPresentation,
    WindowSafeArea, validated_window_frame,
};
use crate::runner::host_executor::{UiThreadPoster, redraw_wake};
use crate::runner::window::{FrameOutcome, FrameTransaction, RootWindow};
use crate::time::Instant;

/// Shared mutable window state reached by the window procedure, the frame
/// transaction, and the owning [`Win32HostWindow`]. Callbacks only queue input
/// and host notifications; they never borrow the desktop controller directly.
pub(super) struct WindowShared {
    pub(super) id: u64,
    hwnd: Cell<HWND>,
    pub(super) transaction: FrameTransaction,
    redraw_pending: Arc<AtomicBool>,
    events: RefCell<Vec<InputEvent>>,
    notifications: Notifications,
    message_hwnd: HWND,
    pacer: Arc<CompositorPacer>,
    pacer_active: Cell<bool>,
    frame_due: Cell<Option<Instant>>,
    frame_rate_vote: Cell<Option<FrameRate>>,
    pointer_position: Cell<Option<(f32, f32)>>,
    scale: Cell<f64>,
    physical_size: Cell<(u32, u32)>,
    logical_size: Cell<(u32, u32)>,
    focused: Cell<bool>,
    min_size: Cell<Option<(u32, u32)>>,
    max_size: Cell<Option<(u32, u32)>>,
    resize_increments: Cell<Option<(u32, u32)>>,
    cursor: RefCell<Option<windows::Win32::UI::WindowsAndMessaging::HCURSOR>>,
    full_size: Cell<bool>,
    nonactivating: Cell<bool>,
    #[cfg(feature = "accessibility")]
    accessibility: RefCell<Option<Rc<super::accessibility::AccessibilityBridge>>>,
    closed: Cell<bool>,
}

impl WindowShared {
    fn new(
        id: u64,
        notifications: Notifications,
        message_hwnd: HWND,
        pacer: Arc<CompositorPacer>,
    ) -> Rc<Self> {
        Rc::new(Self {
            id,
            hwnd: Cell::new(HWND::default()),
            transaction: FrameTransaction::default(),
            redraw_pending: Arc::new(AtomicBool::new(false)),
            events: RefCell::new(Vec::new()),
            notifications,
            message_hwnd,
            pacer,
            pacer_active: Cell::new(false),
            frame_due: Cell::new(None),
            frame_rate_vote: Cell::new(None),
            pointer_position: Cell::new(None),
            scale: Cell::new(1.0),
            physical_size: Cell::new((1, 1)),
            logical_size: Cell::new((1, 1)),
            focused: Cell::new(false),
            min_size: Cell::new(None),
            max_size: Cell::new(None),
            resize_increments: Cell::new(None),
            cursor: RefCell::new(None),
            full_size: Cell::new(false),
            nonactivating: Cell::new(false),
            #[cfg(feature = "accessibility")]
            accessibility: RefCell::new(None),
            closed: Cell::new(false),
        })
    }

    pub(super) const fn transaction(&self) -> &FrameTransaction {
        &self.transaction
    }

    pub(super) const fn next_frame_deadline(&self) -> Option<Instant> {
        self.frame_due.get()
    }

    pub(super) const fn hwnd(&self) -> HWND {
        self.hwnd.get()
    }

    fn set_hwnd(&self, hwnd: HWND) {
        self.hwnd.set(hwnd);
        self.refresh_metrics();
    }

    pub(super) fn push_event(&self, event: InputEvent) {
        self.events.borrow_mut().push(event);
        self.request_redraw();
    }

    pub(super) fn queue_event(&self, event: InputEvent) {
        self.events.borrow_mut().push(event);
    }

    pub(super) fn request_redraw(&self) {
        self.redraw_pending.store(true, Ordering::Release);
        if self.transaction.may_post() {
            self.request_frame();
        }
    }

    pub(super) fn request_frame(&self) {
        self.frame_due.set(Some(Instant::now()));
        self.set_pacer_active(true);
    }

    pub(super) fn take_redraw_pending(&self) -> bool {
        self.redraw_pending.swap(false, Ordering::AcqRel)
    }

    pub(super) fn frame_due_at(&self, now: Instant) -> bool {
        self.frame_due.get().is_some_and(|deadline| deadline <= now)
    }

    pub(super) fn frame_done(&self, outcome: &FrameOutcome) {
        if outcome.wants_next_frame {
            self.frame_rate_vote.set(outcome.frame_rate_vote);
            self.frame_due
                .set(outcome.deadline.or_else(|| Some(Instant::now())));
            self.set_pacer_active(true);
        } else {
            self.frame_rate_vote.set(None);
            self.frame_due.set(None);
            self.set_pacer_active(false);
        }
    }

    pub(super) fn set_pacer_active(&self, active: bool) {
        if self.pacer_active.get() == active {
            return;
        }
        self.pacer_active.set(active);
        if active {
            self.pacer.activate_window();
        } else {
            self.pacer.deactivate_window();
        }
    }

    pub(super) fn stop_pacing(&self) {
        self.frame_due.set(None);
        self.set_pacer_active(false);
    }

    pub(super) fn refresh_metrics(&self) {
        let hwnd = self.hwnd();
        if hwnd.is_invalid() {
            return;
        }
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            self.scale
                .set(f64::from(GetDpiForWindow(hwnd)) / f64::from(USER_DEFAULT_SCREEN_DPI));
            let mut rect = RECT::default();
            if GetClientRect(hwnd, &raw mut rect).is_ok() {
                let width = (rect.right - rect.left).max(1).cast_unsigned();
                let height = (rect.bottom - rect.top).max(1).cast_unsigned();
                self.physical_size.set((width, height));
                let scale = self.scale.get();
                self.logical_size.set((
                    f64_as_u32((f64::from(width) / scale).round().max(1.0)),
                    f64_as_u32((f64::from(height) / scale).round().max(1.0)),
                ));
            }
        }
    }

    pub(super) const fn scale(&self) -> f64 {
        self.scale.get()
    }

    pub(super) const fn logical_size(&self) -> (u32, u32) {
        self.logical_size.get()
    }

    pub(super) const fn physical_size(&self) -> (u32, u32) {
        self.physical_size.get()
    }

    pub(super) fn set_pointer_position(&self, x: f32, y: f32) {
        self.pointer_position.set(Some((x, y)));
    }

    pub(super) fn clear_pointer_position(&self) {
        self.pointer_position.set(None);
    }

    pub(super) fn set_size_limits(&self, min: Option<(u32, u32)>, max: Option<(u32, u32)>) {
        self.min_size.set(min);
        self.max_size.set(max);
    }

    pub(super) fn set_resize_increments(&self, increments: Option<(u32, u32)>) {
        self.resize_increments.set(increments);
    }
}

impl Drop for WindowShared {
    fn drop(&mut self) {
        self.set_pacer_active(false);
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn signed_loword(value: isize) -> i32 {
    let low = i32::try_from(value & 0xffff).expect("the low Win32 word fits i32");
    if low & 0x8000 == 0 {
        low
    } else {
        low - 0x1_0000
    }
}

fn signed_hiword(value: isize) -> i32 {
    signed_loword(value >> 16)
}

fn signed_hiword_usize(value: usize) -> i32 {
    signed_loword(isize::try_from(value >> 16).unwrap_or(0))
}

fn client_position(hwnd: HWND, lparam: LPARAM, scale: f64) -> (f32, f32) {
    let value = lparam.0;
    let mut point = POINT {
        x: signed_loword(value),
        y: signed_hiword(value),
    };
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &raw mut point);
    }
    (
        f64_as_f32(f64::from(point.x) / scale),
        f64_as_f32(f64::from(point.y) / scale),
    )
}

const fn pointer_kind(info: &POINTER_INFO) -> PointerKind {
    use windows::Win32::UI::WindowsAndMessaging::{PT_PEN, PT_TOUCH};
    match info.pointerType {
        PT_TOUCH => PointerKind::Touch,
        PT_PEN => PointerKind::Pen,
        _ => PointerKind::Mouse,
    }
}

fn pointer_info(wparam: WPARAM) -> Option<POINTER_INFO> {
    let id = u32::try_from(wparam.0 & 0xffff).unwrap_or(u32::MAX);
    let mut info = POINTER_INFO::default();
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    unsafe { GetPointerInfo(id, &raw mut info).ok()? };
    Some(info)
}

const fn pointer_button(msg: u32, info: &POINTER_INFO) -> PointerButton {
    use windows::Win32::UI::Input::Pointer::{
        POINTER_CHANGE_FIFTHBUTTON_DOWN, POINTER_CHANGE_FIFTHBUTTON_UP,
        POINTER_CHANGE_FIRSTBUTTON_DOWN, POINTER_CHANGE_FIRSTBUTTON_UP,
        POINTER_CHANGE_FOURTHBUTTON_DOWN, POINTER_CHANGE_FOURTHBUTTON_UP,
        POINTER_CHANGE_SECONDBUTTON_DOWN, POINTER_CHANGE_SECONDBUTTON_UP,
        POINTER_CHANGE_THIRDBUTTON_DOWN, POINTER_CHANGE_THIRDBUTTON_UP,
    };
    match info.ButtonChangeType {
        POINTER_CHANGE_SECONDBUTTON_DOWN | POINTER_CHANGE_SECONDBUTTON_UP => {
            PointerButton::Secondary
        }
        POINTER_CHANGE_THIRDBUTTON_DOWN | POINTER_CHANGE_THIRDBUTTON_UP => PointerButton::Middle,
        POINTER_CHANGE_FOURTHBUTTON_DOWN | POINTER_CHANGE_FOURTHBUTTON_UP => PointerButton::Back,
        POINTER_CHANGE_FIFTHBUTTON_DOWN | POINTER_CHANGE_FIFTHBUTTON_UP => PointerButton::Forward,
        POINTER_CHANGE_FIRSTBUTTON_DOWN | POINTER_CHANGE_FIRSTBUTTON_UP => PointerButton::Primary,
        _ => match msg {
            WM_RBUTTONDOWN => PointerButton::Secondary,
            WM_MBUTTONDOWN => PointerButton::Middle,
            WM_XBUTTONDOWN => PointerButton::Back,
            _ => PointerButton::Primary,
        },
    }
}

fn shared_from(hwnd: HWND, msg: u32, _lparam: LPARAM) -> Option<&'static WindowShared> {
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    unsafe {
        if msg == WM_NCCREATE {
            return None;
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WindowShared;
        ptr.as_ref()
    }
}

fn enqueue_resize(shared: &WindowShared, maximized: bool) {
    shared.refresh_metrics();
    let (width, height) = shared.logical_size();
    shared.queue_event(InputEvent::Resize { width, height });
    shared.queue_event(InputEvent::Maximized(maximized));
    shared.request_redraw();
}

fn process_pointer(shared: &WindowShared, msg: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
    let Some(info) = pointer_info(wparam) else {
        return false;
    };
    let scale = shared.scale();
    let (x, y) = client_position(shared.hwnd(), lparam, scale);
    let kind = pointer_kind(&info);
    let id = u64::from(info.pointerId);
    match msg {
        WM_POINTERDOWN => {
            shared.set_pointer_position(x, y);
            // SAFETY: capture and focus target the live window that received this pointer message.
            unsafe {
                let _ = SetCapture(shared.hwnd());
                if !shared.nonactivating.get() && !shared.focused.get() {
                    let _ = SetFocus(Some(shared.hwnd()));
                }
            }
            shared.push_event(InputEvent::PointerDown {
                id,
                kind,
                x,
                y,
                button: pointer_button(msg, &info),
            });
            post_host_notification(
                &shared.notifications,
                shared.message_hwnd,
                HostNotification::PointerPress(shared.id),
            );
        }
        WM_POINTERUP => {
            shared.set_pointer_position(x, y);
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe {
                let _ = ReleaseCapture();
            }
            shared.push_event(InputEvent::PointerUp {
                id,
                kind,
                x,
                y,
                button: pointer_button(msg, &info),
            });
        }
        WM_POINTERUPDATE => {
            shared.set_pointer_position(x, y);
            shared.push_event(InputEvent::PointerMove { id, kind, x, y });
            post_host_notification(
                &shared.notifications,
                shared.message_hwnd,
                HostNotification::PointerMove(shared.id),
            );
        }
        WM_POINTERENTER => {
            shared.set_pointer_position(x, y);
            shared.push_event(InputEvent::PointerMove { id, kind, x, y });
        }
        WM_POINTERLEAVE => {
            shared.clear_pointer_position();
            shared.push_event(InputEvent::PointerCancel { id, kind });
        }
        WM_POINTERCAPTURECHANGED => {
            shared.push_event(InputEvent::PointerCancel { id, kind });
        }
        WM_POINTERWHEEL | WM_POINTERHWHEEL => {
            let vertical = msg == WM_POINTERWHEEL;
            let delta = signed_hiword_usize(wparam.0);
            let amount = f64_as_f32(f64::from(delta) / 120.0);
            shared.push_event(InputEvent::Scroll {
                x,
                y,
                dx: if vertical { 0.0 } else { amount },
                dy: if vertical { amount } else { 0.0 },
                is_line_delta: true,
            });
        }
        _ => return false,
    }
    true
}

// Resize increments snap the proposed frame rectangle during `WM_SIZING`.
fn adjust_resize_increments(shared: &WindowShared, edge: WPARAM, lp: LPARAM) {
    let Some((step_x, step_y)) = shared.resize_increments.get() else {
        return;
    };
    let rect = lp.0 as *mut RECT;
    if rect.is_null() {
        return;
    }
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    unsafe {
        let current = *rect;
        let style = isize_as_u32(GetWindowLongPtrW(shared.hwnd(), GWL_STYLE));
        let ex_style = isize_as_u32(GetWindowLongPtrW(shared.hwnd(), GWL_EXSTYLE));
        let menu = !GetMenu(shared.hwnd()).is_invalid();
        let mut frame = RECT {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        };
        if AdjustWindowRectExForDpi(
            &raw mut frame,
            WINDOW_STYLE(style),
            menu,
            WINDOW_EX_STYLE(ex_style),
            GetDpiForWindow(shared.hwnd()),
        )
        .is_err()
        {
            return;
        }
        let frame_width = frame.right - frame.left - 1;
        let frame_height = frame.bottom - frame.top - 1;
        let width = current.right - current.left - frame_width;
        let height = current.bottom - current.top - frame_height;
        let snapped_width = ((width.max(1) + step_x.cast_signed() / 2) / step_x.cast_signed())
            * step_x.cast_signed();
        let snapped_height = ((height.max(1) + step_y.cast_signed() / 2) / step_y.cast_signed())
            * step_y.cast_signed();
        let width_delta = snapped_width - width;
        let height_delta = snapped_height - height;
        match edge.0 {
            1 | 4 | 7 => (*rect).left -= width_delta,
            _ => (*rect).right += width_delta,
        }
        match edge.0 {
            1..=3 => (*rect).top -= height_delta,
            _ => (*rect).bottom += height_delta,
        }
    }
}

/// The application window class procedure. It owns the close/dismiss/IME/DPI
/// contract directly; no subclass is grafted onto another toolkit's HWND.
#[expect(
    clippy::too_many_lines,
    reason = "a flat Win32 protocol dispatch table; splitting it would obscure the message mapping"
)]
pub(super) unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    unsafe {
        if msg == WM_NCCREATE {
            let create = lparam.0 as *const windows::Win32::UI::WindowsAndMessaging::CREATESTRUCTW;
            if let Some(create) = create.as_ref() {
                let ptr = create.lpCreateParams as *const WindowShared;
                if let Some(shared) = ptr.as_ref() {
                    shared.set_hwnd(hwnd);
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
                }
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let Some(shared) = shared_from(hwnd, msg, lparam) else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };
        if msg == super::WM_APP_WINDOW_REDRAW {
            shared.request_frame();
            return LRESULT(0);
        }
        match msg {
            WM_GETOBJECT => {
                #[cfg(feature = "accessibility")]
                {
                    let bridge = shared.accessibility.borrow().clone();
                    if let Some(result) = bridge
                        .as_ref()
                        .and_then(|bridge| bridge.handle_wm_getobject(wparam, lparam))
                    {
                        return result;
                    }
                }
            }
            WM_ERASEBKGND => return LRESULT(1),
            WM_CLOSE => {
                shared.queue_event(InputEvent::CloseRequested);
                shared.request_frame();
                return LRESULT(0);
            }
            WM_SIZING => {
                adjust_resize_increments(shared, wparam, lparam);
                return LRESULT(1);
            }
            WM_SIZE => {
                let minimized = wparam.0 == 1;
                let maximized = wparam.0 == 2;
                if !minimized {
                    enqueue_resize(shared, maximized);
                }
                let state = if minimized {
                    WindowState::Minimized
                } else if maximized {
                    WindowState::Maximized
                } else {
                    WindowState::Normal
                };
                post_host_notification(
                    &shared.notifications,
                    shared.message_hwnd,
                    HostNotification::PlatformState(shared.id, state),
                );
                post_host_notification(
                    &shared.notifications,
                    shared.message_hwnd,
                    HostNotification::VisibilityChanged(shared.id),
                );
                return LRESULT(0);
            }
            WM_SHOWWINDOW => {
                post_host_notification(
                    &shared.notifications,
                    shared.message_hwnd,
                    HostNotification::VisibilityChanged(shared.id),
                );
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            WM_SETFOCUS => {
                shared.focused.set(true);
                shared.push_event(InputEvent::Focused(true));
                post_host_notification(
                    &shared.notifications,
                    shared.message_hwnd,
                    HostNotification::FocusChanged(shared.id, true),
                );
                return LRESULT(0);
            }
            WM_KILLFOCUS => {
                shared.focused.set(false);
                shared.push_event(InputEvent::Focused(false));
                shared.push_event(InputEvent::KeyboardCancel);
                post_host_notification(
                    &shared.notifications,
                    shared.message_hwnd,
                    HostNotification::FocusChanged(shared.id, false),
                );
                return LRESULT(0);
            }
            WM_ACTIVATEAPP => {
                if wparam.0 == 0 {
                    post_host_notification(
                        &shared.notifications,
                        shared.message_hwnd,
                        HostNotification::ApplicationDeactivated,
                    );
                }
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            WM_DPICHANGED => {
                shared.refresh_metrics();
                let suggested = lparam.0 as *const RECT;
                if let Some(rect) = suggested.as_ref() {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        rect.left,
                        rect.top,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                enqueue_resize(shared, false);
                return LRESULT(0);
            }
            WM_GETDPISCALEDSIZE => {
                let scale = (usize_as_f64(wparam.0) / f64::from(USER_DEFAULT_SCREEN_DPI)).max(0.01);
                let (width, height) = shared.logical_size();
                let out = lparam.0 as *mut windows::Win32::Foundation::SIZE;
                if let Some(out) = out.as_mut() {
                    out.cx = f64_as_i32((f64::from(width) * scale).round());
                    out.cy = f64_as_i32((f64::from(height) * scale).round());
                }
                return LRESULT(1);
            }
            WM_GETMINMAXINFO => {
                let info = &mut *(lparam.0 as *mut MINMAXINFO);
                let scale = shared.scale();
                if let Some((width, height)) = shared.min_size.get() {
                    info.ptMinTrackSize.x = f64_as_i32((f64::from(width) * scale).ceil());
                    info.ptMinTrackSize.y = f64_as_i32((f64::from(height) * scale).ceil());
                }
                if let Some((width, height)) = shared.max_size.get() {
                    info.ptMaxTrackSize.x = f64_as_i32((f64::from(width) * scale).ceil());
                    info.ptMaxTrackSize.y = f64_as_i32((f64::from(height) * scale).ceil());
                }
                return LRESULT(0);
            }
            WM_POINTERDOWN
            | WM_POINTERUP
            | WM_POINTERUPDATE
            | WM_POINTERENTER
            | WM_POINTERLEAVE
            | WM_POINTERCAPTURECHANGED
            | WM_POINTERWHEEL
            | WM_POINTERHWHEEL => {
                if process_pointer(shared, msg, wparam, lparam) {
                    return LRESULT(0);
                }
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let vertical = msg == WM_MOUSEWHEEL;
                let amount = i32_as_f32(signed_hiword_usize(wparam.0)) / 120.0;
                let (x, y) = shared.pointer_position.get().unwrap_or((0.0, 0.0));
                shared.push_event(InputEvent::Scroll {
                    x,
                    y,
                    dx: if vertical { 0.0 } else { amount },
                    dy: if vertical { amount } else { 0.0 },
                    is_line_delta: true,
                });
                return LRESULT(0);
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                shared.push_event(input::key_event(
                    usize_as_u32(wparam.0),
                    lparam,
                    KeyState::Pressed,
                ));
                return LRESULT(0);
            }
            WM_KEYUP | WM_SYSKEYUP => {
                shared.push_event(input::key_event(
                    usize_as_u32(wparam.0),
                    lparam,
                    KeyState::Released,
                ));
                return LRESULT(0);
            }
            WM_INPUTLANGCHANGE => return LRESULT(0),
            WM_SETTINGCHANGE => {
                post_host_notification(
                    &shared.notifications,
                    shared.message_hwnd,
                    HostNotification::SettingsChanged,
                );
                return LRESULT(0);
            }
            WM_IME_STARTCOMPOSITION | WM_IME_COMPOSITION | WM_IME_ENDCOMPOSITION | WM_IME_CHAR => {
                return super::ime::handle_imm_message(shared, msg, wparam, lparam);
            }
            WM_NCCALCSIZE => {
                if wparam.0 != 0 && shared.full_size.get() {
                    return LRESULT(0);
                }
            }
            WM_SETCURSOR => {
                if u32::try_from(signed_loword(lparam.0)).unwrap_or(u32::MAX) == HTCLIENT
                    && let Some(cursor) = *shared.cursor.borrow()
                {
                    SetCursor(Some(cursor));
                    return LRESULT(1);
                }
            }
            WM_QUERYENDSESSION => {
                let Some(termination) = super::session_termination() else {
                    return DefWindowProcW(hwnd, msg, wparam, lparam);
                };
                if termination.has_hooks() {
                    let _ = ShutdownBlockReasonCreate(hwnd, w!("The application is finishing up"));
                    if let Some(session) = super::session_end() {
                        session.add_block_reason(hwnd);
                    }
                    termination.request(TerminationKind::Cancellable);
                    return LRESULT(0);
                }
                return LRESULT(1);
            }
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    if let Some(termination) = super::session_termination() {
                        termination.request(TerminationKind::Required);
                    }
                    super::run_until_session_terminated();
                }
                return LRESULT(0);
            }
            WM_DESTROY => {
                shared.closed.set(true);
                shared.stop_pacing();
            }
            WM_NCDESTROY => {
                #[cfg(feature = "accessibility")]
                shared.accessibility.borrow_mut().take();
                #[cfg(any(feature = "text-field", feature = "secure-field"))]
                super::ime::destroy_window(hwnd);
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WindowShared;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                if !ptr.is_null() {
                    drop(Rc::from_raw(ptr));
                }
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

/// Builds a Win32 icon handle from straight-alpha RGBA pixels. The DIB is
/// top-down BGRA; its bitmaps are temporary GDI objects and are destroyed as
/// soon as `CreateIconIndirect` has copied them into the icon.
fn create_hicon(icon: &WindowIcon) -> HICON {
    let width = i32::try_from(icon.width()).expect("a window icon width fits Win32");
    let height = i32::try_from(icon.height()).expect("a window icon height fits Win32");
    let mut bgra = Vec::with_capacity(icon.rgba().len());
    for pixel in icon.rgba().as_chunks::<4>().0 {
        bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
    }
    let bitmap_info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(size_of::<BITMAPINFOHEADER>())
                .expect("BITMAPINFOHEADER size fits u32"),
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        bmiColors: [RGBQUAD::default()],
    };
    let mut bits = std::ptr::null_mut();
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    let color = unsafe {
        CreateDIBSection(
            None,
            &raw const bitmap_info,
            DIB_RGB_COLORS,
            &raw mut bits,
            None,
            0,
        )
    }
    .expect("hydrolysis Win32 window-icon color bitmap creation failed");
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    unsafe {
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast(), bgra.len());
    }
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    let mask = unsafe { CreateBitmap(width, height, 1, 1, None) };
    let info = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color,
    };
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    let handle = unsafe { CreateIconIndirect(&raw const info) }
        .expect("hydrolysis Win32 window-icon creation failed");
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    unsafe {
        let _ = DeleteObject(mask.into());
        let _ = DeleteObject(color.into());
    }
    handle
}

fn same_icon(left: Option<&WindowIcon>, right: Option<&WindowIcon>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.width() == right.width()
                && left.height() == right.height()
                && left.rgba() == right.rgba()
        }
        _ => false,
    }
}

/// Tracks whether a nullable window property has been applied to Win32 yet.
#[derive(Clone, Copy, PartialEq)]
enum Applied<T> {
    Unset,
    Value(T),
}

/// One Hydrolysis desktop window hosted by a top-level Win32 `HWND` and a
/// `DirectComposition` visual surface.
pub(super) struct Win32HostWindow {
    hwnd: HWND,
    #[cfg(feature = "accessibility")]
    accessibility: Rc<super::accessibility::AccessibilityBridge>,
    shared: Rc<WindowShared>,
    surface: Win32Presentation,
    surface_size: (u32, u32),
    safe_area: nami::Binding<EdgeInsets>,
    poster: UiThreadPoster<super::Win32Wake>,
    nonactivating: bool,
    applying_frame: Rc<Cell<bool>>,
    applied_title: Option<String>,
    applied_frame: Option<Rect>,
    applied_style: Option<WuiStyle>,
    applied_state: Option<WindowState>,
    applied_level: Option<WindowLevel>,
    applied_attention: Applied<Option<UserAttention>>,
    applied_size_limits: Option<(Option<Size>, Option<Size>)>,
    applied_resize_increments: Applied<Option<Size>>,
    applied_transparent: Option<bool>,
    applied_cursor: Option<CursorStyle>,
    applied_icon: Applied<Option<WindowIcon>>,
    icon_handle: Option<HICON>,
    full_size: bool,
    blur_behind: bool,
}

fn create_window_styles(
    initial_style: WuiStyle,
    closable: bool,
    resizable: bool,
    level: WindowLevel,
    nonactivating: bool,
) -> (WINDOW_STYLE, WINDOW_EX_STYLE) {
    let mut style = if initial_style == WuiStyle::Borderless {
        WS_POPUP
    } else {
        WS_OVERLAPPEDWINDOW
    };
    if !closable {
        style &= !WS_SYSMENU;
    }
    if !resizable {
        style &= !(WS_THICKFRAME | WS_MAXIMIZEBOX);
    }
    let ex_style = if level == WindowLevel::AlwaysOnTop {
        WS_EX_TOPMOST
    } else {
        WINDOW_EX_STYLE::default()
    } | if nonactivating {
        WS_EX_NOACTIVATE
    } else {
        WINDOW_EX_STYLE::default()
    };
    (style, ex_style)
}

impl Win32HostWindow {
    #[expect(
        clippy::too_many_arguments,
        reason = "window construction joins the host context"
    )]
    pub(super) fn create(
        id: u64,
        painter: Win32Painter,
        declaration: &RootWindow<crate::text::ParleyEngine>,
        env: &Environment,
        activates: bool,
        poster: UiThreadPoster<super::Win32Wake>,
        notifications: Notifications,
        message_hwnd: HWND,
        pacer: Arc<CompositorPacer>,
        class_name: PCWSTR,
        instance: HINSTANCE,
        #[cfg(feature = "accessibility")] accessibility_active: Option<Rc<Cell<bool>>>,
    ) -> Self {
        let frame = validated_window_frame(declaration.frame().snapshot());
        let initial_style = declaration.style().snapshot();
        let transparent = crate::runner::window_requires_transparency(declaration, env);
        let presentation = WindowPresentation::from_parts(declaration);
        let shared = WindowShared::new(id, notifications, message_hwnd, pacer);
        let nonactivating = !activates || declaration.activation() != Activation::OnShow;
        shared.nonactivating.set(nonactivating);
        let title = wide(&declaration.display_title().snapshot());
        let (style, ex_style) = create_window_styles(
            initial_style,
            declaration.is_closable(),
            declaration.is_resizable(),
            declaration.level().snapshot(),
            nonactivating,
        );
        let raw = Rc::into_raw(Rc::clone(&shared));
        let width = f64_as_i32((f64::from(frame.width()) * shared.scale()).round().max(1.0));
        let height = f64_as_i32(
            (f64::from(frame.height()) * shared.scale())
                .round()
                .max(1.0),
        );
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                class_name,
                PCWSTR(title.as_ptr()),
                style,
                if frame.x() == 0.0 && frame.y() == 0.0 {
                    CW_USEDEFAULT
                } else {
                    f64_as_i32(f64::from(frame.x()))
                },
                if frame.x() == 0.0 && frame.y() == 0.0 {
                    CW_USEDEFAULT
                } else {
                    f64_as_i32(f64::from(frame.y()))
                },
                width,
                height,
                None,
                None,
                Some(instance),
                Some(raw.cast::<core::ffi::c_void>()),
            )
            .expect("hydrolysis Win32 window creation failed")
        };
        if hwnd.is_invalid() {
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe {
                drop(Rc::from_raw(raw));
            }
            panic!("hydrolysis Win32 window creation failed");
        }
        shared.set_hwnd(hwnd);
        let physical = shared.physical_size();
        let surface = Win32Presentation::new(
            hwnd,
            physical.0,
            physical.1,
            painter,
            transparent,
            presentation,
        );
        #[cfg(feature = "accessibility")]
        let accessibility =
            super::accessibility::AccessibilityBridge::new(hwnd, false, accessibility_active);
        let host = Self {
            hwnd,
            #[cfg(feature = "accessibility")]
            accessibility,
            shared,
            surface,
            surface_size: physical,
            safe_area: nami::Binding::container(EdgeInsets::all(0.0)),
            poster,
            nonactivating,
            applying_frame: Rc::new(Cell::new(false)),
            applied_title: None,
            applied_frame: None,
            applied_style: None,
            applied_state: None,
            applied_level: None,
            applied_attention: Applied::Unset,
            applied_size_limits: None,
            applied_resize_increments: Applied::Unset,
            applied_transparent: None,
            applied_cursor: None,
            applied_icon: Applied::Unset,
            icon_handle: None,
            full_size: initial_style == WuiStyle::FullSizeContentView,
            blur_behind: false,
        };
        #[cfg(feature = "accessibility")]
        host.shared
            .accessibility
            .borrow_mut()
            .replace(Rc::clone(&host.accessibility));
        host.set_full_size(host.full_size);
        host
    }

    pub(super) const fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub(super) const fn shared(&self) -> &Rc<WindowShared> {
        &self.shared
    }

    #[cfg(feature = "accessibility")]
    pub(super) const fn accessibility(&self) -> &Rc<super::accessibility::AccessibilityBridge> {
        &self.accessibility
    }

    pub(super) fn window_env(&self, base: &Environment) -> Environment {
        base.extending(WindowSafeArea(self.safe_area.clone()))
    }

    pub(super) fn sync_surface_size(&mut self) {
        let size = self.shared.physical_size();
        if size != self.surface_size {
            self.surface.resize(size.0, size.1);
            self.surface_size = size;
        }
    }

    pub(super) fn show_at_mount(&self, activates: bool, activation: Activation) {
        self.shared.request_frame();
        self.show(activates && activation == Activation::OnShow);
    }

    fn show(&self, activate: bool) {
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let _ = ShowWindow(
                self.hwnd,
                if activate { SW_SHOW } else { SW_SHOWNOACTIVATE },
            );
        }
    }

    pub(super) fn focus(&self) {
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            if self.nonactivating {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            } else {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(self.hwnd));
                let _ = ShowWindow(self.hwnd, SW_SHOW);
            }
        }
    }

    pub(super) fn teardown(&mut self) {
        self.shared.stop_pacing();
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            if let Some(icon) = self.icon_handle.take() {
                let _ = DestroyIcon(icon);
            }
        }
    }

    pub(super) fn presentation_attached(&self) -> bool {
        !self.hwnd.is_invalid()
    }

    pub(super) fn is_occluded(&self) -> bool {
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            if IsIconic(self.hwnd).as_bool() || !IsWindowVisible(self.hwnd).as_bool() {
                return true;
            }
            let mut cloaked = 0u32;
            DwmGetWindowAttribute(
                self.hwnd,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast::<core::ffi::c_void>(),
                u32::try_from(size_of::<u32>()).expect("u32 size fits u32"),
            )
            .is_ok()
                && cloaked != 0
        }
    }

    pub(super) fn screen_origin(&self) -> Option<crate::renderer::HydrolysisWindowOrigin> {
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let mut rect = RECT::default();
            GetWindowRect(self.hwnd, &raw mut rect).ok()?;
            let scale = self.shared.scale();
            Some(crate::renderer::HydrolysisWindowOrigin {
                x: f64_as_f32(f64::from(rect.left) / scale),
                y: f64_as_f32(f64::from(rect.top) / scale),
            })
        }
    }

    fn set_full_size(&self, enabled: bool) {
        self.shared.full_size.set(enabled);
        if !self.blur_behind {
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe {
                let margins = MARGINS {
                    cxLeftWidth: 0,
                    cxRightWidth: 0,
                    cyTopHeight: i32::from(enabled),
                    cyBottomHeight: 0,
                };
                if let Err(error) = DwmExtendFrameIntoClientArea(self.hwnd, &raw const margins) {
                    tracing::debug!(
                        "hydrolysis Win32 DwmExtendFrameIntoClientArea failed: {error}"
                    );
                }
            }
        }
        let top = if enabled {
            f64_as_f32(
                // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
                f64::from(unsafe {
                    windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
                        windows::Win32::UI::WindowsAndMessaging::SM_CYCAPTION,
                    )
                }) / self.shared.scale(),
            )
        } else {
            0.0
        };
        self.safe_area.set(EdgeInsets::new(top, 0.0, 0.0, 0.0));
    }

    fn apply_window_state(&self, state: WindowState) {
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            match state {
                WindowState::Normal => {
                    let _ = ShowWindow(
                        self.hwnd,
                        if self.nonactivating {
                            SW_SHOWNOACTIVATE
                        } else {
                            SW_RESTORE
                        },
                    );
                }
                WindowState::Minimized => {
                    let _ = ShowWindow(self.hwnd, SW_MINIMIZE);
                }
                WindowState::Maximized | WindowState::Fullscreen => {
                    let _ = ShowWindow(self.hwnd, SW_MAXIMIZE);
                }
                WindowState::Closed => {}
            }
        }
    }

    fn apply_style(&mut self, style: WuiStyle, closable: bool, resizable: bool) {
        let mut value = if style == WuiStyle::Borderless {
            WS_POPUP
        } else {
            WS_OVERLAPPEDWINDOW
        };
        if !closable {
            value &= !WS_SYSMENU;
        }
        if !resizable {
            value &= !(WS_THICKFRAME | WS_MAXIMIZEBOX);
        }
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let _ = SetWindowLongPtrW(self.hwnd, GWL_STYLE, u32_as_isize(value.0));
            let _ = SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE
                    | SWP_NOSIZE
                    | SWP_NOZORDER
                    | SWP_NOACTIVATE
                    | windows::Win32::UI::WindowsAndMessaging::SWP_FRAMECHANGED,
            );
        }
        self.full_size = style == WuiStyle::FullSizeContentView;
        self.set_full_size(self.full_size);
    }

    fn content_redraw_wake(&self) -> impl Fn() + Send + Sync + 'static {
        let hwnd = self.hwnd.0.addr();
        redraw_wake(
            self.poster.clone(),
            Arc::clone(&self.shared.redraw_pending),
            self.shared.transaction.ui_thread_wake(move || {
                // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
                let _ = unsafe {
                    PostMessageW(
                        Some(super::hwnd_from_usize(hwnd)),
                        super::WM_APP_WINDOW_REDRAW,
                        super::wparam(0),
                        super::lparam(0),
                    )
                };
            }),
        )
    }
}

impl PlatformWindow for Win32HostWindow {
    fn content_size(&self) -> (u32, u32) {
        self.shared.physical_size()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "window property application is one dependency-ordered synchronization sequence"
    )]
    fn apply_properties<C, T>(&mut self, window: &WindowParts<C, T>) {
        let state = window.state().snapshot();
        if state == WindowState::Closed {
            return;
        }
        let title = window.display_title().snapshot();
        if self.applied_title.as_deref() != Some(title.as_str()) {
            let text = wide(title.as_str());
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe {
                let _ = SetWindowTextW(self.hwnd, PCWSTR(text.as_ptr()));
            }
            self.applied_title = Some(title.as_str().to_owned());
        }
        let style = window.style().snapshot();
        if self.applied_style != Some(style) {
            self.apply_style(style, window.is_closable(), window.is_resizable());
            self.applied_style = Some(style);
        }
        let frame = validated_window_frame(window.frame().snapshot());
        if self.applied_frame != Some(frame) && !self.applying_frame.get() {
            self.applying_frame.set(true);
            let scale = self.shared.scale();
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    f64_as_i32(f64::from(frame.x())),
                    f64_as_i32(f64::from(frame.y())),
                    f64_as_i32((f64::from(frame.width()) * scale).round()),
                    f64_as_i32((f64::from(frame.height()) * scale).round()),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            self.applying_frame.set(false);
            self.applied_frame = Some(frame);
        }
        if self.applied_state != Some(state) {
            self.apply_window_state(state);
            self.applied_state = Some(state);
        }
        let level = window.level().snapshot();
        if self.applied_level != Some(level) {
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe {
                let insert = if level == WindowLevel::AlwaysOnTop {
                    windows::Win32::UI::WindowsAndMessaging::HWND_TOPMOST
                } else {
                    windows::Win32::UI::WindowsAndMessaging::HWND_NOTOPMOST
                };
                let _ = SetWindowPos(self.hwnd, Some(insert), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            }
            self.applied_level = Some(level);
        }
        let increments = window.resize_increments().map(nami::Signal::snapshot);
        if self.applied_resize_increments != Applied::Value(increments) {
            let scale = self.shared.scale();
            self.shared.set_resize_increments(increments.map(|size| {
                (
                    f64_as_u32((f64::from(size.width.max(1.0)) * scale).round().max(1.0)),
                    f64_as_u32((f64::from(size.height.max(1.0)) * scale).round().max(1.0)),
                )
            }));
            self.applied_resize_increments = Applied::Value(increments);
        }
        let icon = window.icon().snapshot();
        let icon_changed = match &self.applied_icon {
            Applied::Unset => true,
            Applied::Value(applied) => !same_icon(applied.as_ref(), icon.as_ref()),
        };
        if icon_changed {
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe {
                if let Some(icon_pixels) = &icon {
                    let handle = create_hicon(icon_pixels);
                    for kind in [ICON_SMALL, ICON_BIG] {
                        let _ = SendMessageW(
                            self.hwnd,
                            WM_SETICON,
                            Some(WPARAM(kind as usize)),
                            Some(LPARAM(handle.0 as isize)),
                        );
                    }
                    if let Some(old) = self.icon_handle.replace(handle) {
                        let _ = DestroyIcon(old);
                    }
                } else {
                    for kind in [ICON_SMALL, ICON_BIG] {
                        let _ = SendMessageW(
                            self.hwnd,
                            WM_SETICON,
                            Some(WPARAM(kind as usize)),
                            Some(LPARAM(0)),
                        );
                    }
                    if let Some(old) = self.icon_handle.take() {
                        let _ = DestroyIcon(old);
                    }
                }
            }
            self.applied_icon = Applied::Value(icon);
        }
        let attention = window.attention().snapshot();
        if self.applied_attention != Applied::Value(attention) {
            if let Some(_urgency) = attention {
                let info = FLASHWINFO {
                    cbSize: u32::try_from(size_of::<FLASHWINFO>())
                        .expect("FLASHWINFO size fits u32"),
                    hwnd: self.hwnd,
                    dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG,
                    uCount: 0,
                    dwTimeout: 0,
                };
                // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
                unsafe {
                    let _ = FlashWindowEx(&raw const info);
                }
            }
            self.applied_attention = Applied::Value(attention);
        }
    }

    fn set_size_limits(&mut self, min: Option<Size>, max: Option<Size>) {
        if self.applied_size_limits == Some((min, max)) {
            return;
        }
        let convert = |size: Size| {
            (
                f64_as_u32(f64::from(size.width.max(1.0))),
                f64_as_u32(f64::from(size.height.max(1.0))),
            )
        };
        self.shared
            .set_size_limits(min.map(convert), max.map(convert));
        self.applied_size_limits = Some((min, max));
    }

    fn applies_size_limits(&self) -> bool {
        true
    }

    fn set_transparent(&mut self, transparent: bool) {
        if self.applied_transparent == Some(transparent) {
            return;
        }
        self.surface.set_transparent(transparent);
        self.applied_transparent = Some(transparent);
    }

    fn drain_events(&mut self) -> Vec<InputEvent> {
        std::mem::take(&mut *self.shared.events.borrow_mut())
    }

    fn request_redraw(&self) {
        self.shared.request_redraw();
    }

    fn set_frame_rate_vote(&self, vote: Option<FrameRate>) {
        self.shared.frame_rate_vote.set(vote);
    }

    fn frame_wake(&self) -> Rc<dyn Fn()> {
        let shared = Rc::clone(&self.shared);
        self.shared
            .transaction
            .frame_wake(Rc::new(move || shared.request_frame()))
    }

    fn scale_factor(&self) -> f64 {
        self.shared.scale()
    }

    fn refresh_rate_hz(&self) -> Option<f64> {
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
            let mut info = windows::Win32::Graphics::Gdi::MONITORINFOEXW::default();
            info.monitorInfo.cbSize =
                u32::try_from(size_of::<windows::Win32::Graphics::Gdi::MONITORINFOEXW>())
                    .expect("MONITORINFOEXW size fits u32");
            if !GetMonitorInfoW(monitor, &raw mut info.monitorInfo).as_bool() {
                return None;
            }
            let mut mode = windows::Win32::Graphics::Gdi::DEVMODEW {
                dmSize: u16::try_from(size_of::<windows::Win32::Graphics::Gdi::DEVMODEW>())
                    .expect("DEVMODEW size fits u16"),
                ..Default::default()
            };
            if windows::Win32::Graphics::Gdi::EnumDisplaySettingsW(
                PCWSTR(info.szDevice.as_ptr()),
                windows::Win32::Graphics::Gdi::ENUM_CURRENT_SETTINGS,
                &raw mut mode,
            )
            .as_bool()
                && mode.dmDisplayFrequency != 0
            {
                Some(f64::from(mode.dmDisplayFrequency))
            } else {
                None
            }
        }
    }

    fn pointer_position(&self) -> Option<(f32, f32)> {
        self.shared.pointer_position.get()
    }

    fn is_occluded(&self) -> bool {
        Self::is_occluded(self)
    }

    fn touch_scroll_config(&self) -> Option<TouchScrollConfig> {
        Some(TouchScrollConfig::for_platform(ScrollPlatform::Other))
    }

    fn input_conventions(&self) -> InputConventions {
        InputConventions::for_platform(ScrollPlatform::Other)
    }

    fn sync_text_input_state(&mut self, state: Option<TextInputState>) {
        super::ime::sync_text_input_state(self.hwnd, state);
    }

    fn set_cursor_style(&mut self, style: CursorStyle) {
        if self.applied_cursor == Some(style) {
            return;
        }
        self.applied_cursor = Some(style);
        let name = match style {
            CursorStyle::Crosshair => Some(IDC_CROSS),
            CursorStyle::PointingHand | CursorStyle::OpenHand | CursorStyle::ClosedHand => {
                Some(IDC_HAND)
            }
            CursorStyle::Move => Some(IDC_SIZEALL),
            CursorStyle::IBeam => Some(IDC_IBEAM),
            CursorStyle::Wait => Some(IDC_WAIT),
            CursorStyle::NotAllowed => Some(IDC_NO),
            CursorStyle::ResizeLeft | CursorStyle::ResizeRight | CursorStyle::ResizeLeftRight => {
                Some(IDC_SIZEWE)
            }
            CursorStyle::ResizeUp | CursorStyle::ResizeDown | CursorStyle::ResizeUpDown => {
                Some(IDC_SIZENS)
            }
            CursorStyle::Hidden => None,
            _ => Some(IDC_ARROW),
        };
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let cursor = name.and_then(|name| LoadCursorW(None, name).ok());
            *self.shared.cursor.borrow_mut() = cursor;
            SetCursor(cursor);
        }
    }

    fn start_window_drag(&mut self) {
        // SAFETY: `self.hwnd` is a live top-level Win32 window owned by this host.
        // Releasing pointer capture before sending `WM_NCLBUTTONDOWN` with `HTCAPTION`
        // hands the active press to the native window move loop.
        unsafe {
            let _ = ReleaseCapture();
            let _ = SendMessageW(
                self.hwnd,
                WM_NCLBUTTONDOWN,
                Some(WPARAM(HTCAPTION as usize)),
                Some(LPARAM(0)),
            );
        }
    }
}

impl PaintedWindow for Win32HostWindow {
    type Presentation = Win32Presentation;

    fn surface(&mut self) -> &mut Self::Presentation {
        &mut self.surface
    }

    fn host_redraw_handle(&self) -> Option<crate::renderer::HostRedraw> {
        Some(crate::renderer::HostRedraw::new(self.content_redraw_wake()))
    }

    fn set_blur_behind(&mut self, level: Option<crate::renderer::material::BehindWindowLevel>) {
        let blur = level.is_some();
        if self.blur_behind == blur {
            return;
        }
        self.blur_behind = blur;
        super::set_backdrop(self.hwnd, blur, self.full_size);
    }
}

impl Drop for Win32HostWindow {
    fn drop(&mut self) {
        self.shared.stop_pacing();
    }
}
