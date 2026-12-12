//! The X11 half of Hydrolysis's Linux desktop host.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::CStr;
use std::rc::Rc;

use nami::Signal as _;
use std::os::fd::AsRawFd as _;
use waterui_backend_core::window::{Activation, Monitor, WindowLevel, WindowState, WindowStyle};
use waterui_core::layout::Size;
use waterui_interaction::cursor::CursorStyle;
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::present::{self, ConnectionExt as PresentConnectionExt};
use x11rb::protocol::randr::ConnectionExt as RandrConnectionExt;
use x11rb::protocol::xinput::{self, ConnectionExt as XInputConnectionExt};
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConfigureWindowAux,
    ConnectionExt as _, CreateWindowAux, EventMask, PropMode, WindowClass,
};
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;
use x11rb::xcb_ffi::XCBConnection;

use super::window::WindowShared;
use super::x11_scale::scale_factor;
use crate::num_cast::{f32_as_u32, f64_as_u32};
use crate::platform::{
    InputEvent, KeyState, LinuxSurfaceHandle, PointerButton, PointerKind, TextInputState,
    validated_window_frame,
};
use crate::runner::window::RootWindow;
use crate::text::ParleyEngine;

#[derive(Debug)]
pub struct X11Atoms {
    wm_protocols: Atom,
    wm_delete_window: Atom,
    wm_class: Atom,
    net_wm_name: Atom,
    utf8_string: Atom,
    net_wm_state: Atom,
    net_wm_state_hidden: Atom,
    net_wm_state_maximized_horz: Atom,
    net_wm_state_maximized_vert: Atom,
    net_wm_state_fullscreen: Atom,
    net_wm_state_above: Atom,
    net_wm_state_demands_attention: Atom,
    net_active_window: Atom,
    net_wm_moveresize: Atom,
    net_wm_icon: Atom,
    net_workarea: Atom,
    motif_wm_hints: Atom,
    kde_net_wm_blur_behind_region: Atom,
    wm_state: Atom,
    wm_change_state: Atom,
    resource_manager: Atom,
    xsettings_owner: Atom,
    xsettings_settings: Atom,
}

impl X11Atoms {
    fn intern(conn: &XCBConnection) -> Result<Self, x11rb::errors::ReplyOrIdError> {
        let get = |name: &str| {
            conn.intern_atom(false, name.as_bytes())?
                .reply()
                .map(|reply| reply.atom)
        };
        let xsettings_owner = "_XSETTINGS_S0".to_owned();
        Ok(Self {
            wm_protocols: get("WM_PROTOCOLS")?,
            wm_delete_window: get("WM_DELETE_WINDOW")?,
            wm_class: get("WM_CLASS")?,
            net_wm_name: get("_NET_WM_NAME")?,
            utf8_string: get("UTF8_STRING")?,
            net_wm_state: get("_NET_WM_STATE")?,
            net_wm_state_hidden: get("_NET_WM_STATE_HIDDEN")?,
            net_wm_state_maximized_horz: get("_NET_WM_STATE_MAXIMIZED_HORZ")?,
            net_wm_state_maximized_vert: get("_NET_WM_STATE_MAXIMIZED_VERT")?,
            net_wm_state_fullscreen: get("_NET_WM_STATE_FULLSCREEN")?,
            net_wm_state_above: get("_NET_WM_STATE_ABOVE")?,
            net_wm_state_demands_attention: get("_NET_WM_STATE_DEMANDS_ATTENTION")?,
            net_active_window: get("_NET_ACTIVE_WINDOW")?,
            net_wm_moveresize: get("_NET_WM_MOVERESIZE")?,
            net_wm_icon: get("_NET_WM_ICON")?,
            net_workarea: get("_NET_WORKAREA")?,
            motif_wm_hints: get("_MOTIF_WM_HINTS")?,
            kde_net_wm_blur_behind_region: get("_KDE_NET_WM_BLUR_BEHIND_REGION")?,
            wm_state: get("WM_STATE")?,
            wm_change_state: get("WM_CHANGE_STATE")?,
            resource_manager: AtomEnum::RESOURCE_MANAGER.into(),
            xsettings_owner: get(&xsettings_owner).unwrap_or(0),
            xsettings_settings: get("_XSETTINGS_SETTINGS").unwrap_or(0),
        })
    }
}

/// The process-wide X11 connection.
pub struct X11Connection {
    pub(crate) conn: Rc<XCBConnection>,
    pub(crate) atoms: Rc<X11Atoms>,
    pub(crate) screen_num: usize,
    pub(crate) root: xproto::Window,
    scale: f64,
    resource_manager: Option<String>,
    xsettings: Option<Vec<u8>>,
    xsettings_owner: Option<xproto::Window>,
    present: bool,
    xinput2: bool,
    windows: HashMap<xproto::Window, Rc<WindowShared>>,
    pub(crate) keyboard: Option<super::keyboard::LinuxKeyboard>,
    ime: Option<Rc<RefCell<super::x11_ime::X11Ime>>>,
    modifiers: crate::platform::Modifiers,
}

impl core::fmt::Debug for X11Connection {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("X11Connection").finish_non_exhaustive()
    }
}

impl X11Connection {
    pub(crate) fn connect() -> Result<Self, String> {
        Self::connect_display(None)
    }

    fn connect_display(display: Option<&CStr>) -> Result<Self, String> {
        let (conn, screen_num) = XCBConnection::connect(display)
            .map_err(|error| format!("failed to connect to X11 DISPLAY: {error}"))?;
        let conn = Rc::new(conn);
        let atoms = Rc::new(
            X11Atoms::intern(&conn)
                .map_err(|error| format!("failed to intern X11 atoms: {error}"))?,
        );
        let root = conn
            .setup()
            .roots
            .get(screen_num)
            .expect("XCBConnection::connect returns a valid screen")
            .root;
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .map_err(|error| format!("failed to select X11 root PropertyChange events: {error}"))?;
        let resource_manager = read_string_property(&conn, root, atoms.resource_manager);
        let (xsettings, xsettings_owner) =
            read_xsettings(&conn, root, atoms.xsettings_owner, atoms.xsettings_settings);
        if let Some(owner) = xsettings_owner {
            let _ = conn.change_window_attributes(
                owner,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            );
        }
        let scale = scale_factor(resource_manager.as_deref(), xsettings.as_deref());
        let present = conn
            .present_query_version(1, 0)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some();
        let xinput2 = conn
            .xinput_xi_query_version(2, 2)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some();
        let keyboard = super::keyboard::LinuxKeyboard::from_x11(conn.get_raw_xcb_connection());
        conn.flush()
            .map_err(|error| format!("failed to flush X11 connection: {error}"))?;
        Ok(Self {
            conn,
            atoms,
            screen_num,
            root,
            scale,
            resource_manager,
            xsettings,
            xsettings_owner,
            present,
            xinput2,
            windows: HashMap::new(),
            keyboard,
            ime: None,
            modifiers: crate::platform::Modifiers::default(),
        })
    }

    pub(crate) const fn scale(&self) -> f64 {
        self.scale
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    pub(crate) fn create_window(
        &mut self,
        _id: u64,
        window: &RootWindow<ParleyEngine>,
        shared: Rc<WindowShared>,
        popup: bool,
    ) -> Result<X11Window, String> {
        let screen = self
            .conn
            .setup()
            .roots
            .get(self.screen_num)
            .expect("XCBConnection::connect returns a valid screen")
            .clone();
        let frame = validated_window_frame(window.frame().snapshot());
        let scale = self.scale;
        let width = f64_as_u32(f64::from(frame.width()) * scale).max(1);
        let height = f64_as_u32(f64::from(frame.height()) * scale).max(1);
        let x = (frame.x() * scale as f32).round() as i16;
        let y = (frame.y() * scale as f32).round() as i16;
        let native = self
            .conn
            .generate_id()
            .map_err(|error| format!("failed to allocate X11 window id: {error}"))?;
        let events = EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::PROPERTY_CHANGE
            | EventMask::KEY_PRESS
            | EventMask::KEY_RELEASE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::ENTER_WINDOW
            | EventMask::LEAVE_WINDOW
            | EventMask::FOCUS_CHANGE;
        self.conn
            .create_window(
                screen.root_depth,
                native,
                screen.root,
                x,
                y,
                width as u16,
                height as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                screen.root_visual,
                &CreateWindowAux::new()
                    .event_mask(events)
                    .override_redirect(u32::from(popup))
                    .background_pixel(screen.black_pixel),
            )
            .map_err(|error| format!("failed to create X11 window {native}: {error}"))?;
        let wm_delete = [self.atoms.wm_delete_window];
        self.conn
            .change_property32(
                PropMode::REPLACE,
                native,
                self.atoms.wm_protocols,
                AtomEnum::ATOM,
                &wm_delete,
            )
            .map_err(|error| format!("failed to install WM_DELETE_WINDOW on {native}: {error}"))?;
        if self.xinput2 {
            // XIAllMasterDevices is 1. Touch streams stay distinct through
            // their XI2 detail id; mouse and keyboard continue through the
            // core events so grabbing and legacy-window-manager behaviour do
            // not change.
            let mask = xinput::XIEventMask::TOUCH_BEGIN
                | xinput::XIEventMask::TOUCH_UPDATE
                | xinput::XIEventMask::TOUCH_END;
            let _ = self.conn.xinput_xi_select_events(
                native,
                &[xinput::EventMask {
                    deviceid: 1,
                    mask: vec![mask],
                }],
            );
        }
        if self.ime.is_none() {
            match super::x11_ime::X11Ime::connect(&self.conn, self.screen_num, native) {
                Ok(ime) => self.ime = Some(Rc::new(RefCell::new(ime))),
                Err(error) => {
                    tracing::debug!("hydrolysis x11: XIM server unavailable: {error}");
                }
            }
        }
        shared.present_ready.set(true);
        self.windows.insert(native, shared);
        let ime = self.ime.clone();
        self.conn
            .flush()
            .map_err(|error| format!("failed to flush X11 connection: {error}"))?;
        Ok(X11Window {
            conn: Rc::clone(&self.conn),
            atoms: Rc::clone(&self.atoms),
            window: native,
            root: screen.root,
            scale,
            logical_frame: (frame.x(), frame.y(), frame.width(), frame.height()),
            state: WindowState::Normal,
            level: WindowLevel::Normal,
            resize_increments: None,
            cursor: CursorStyle::Arrow,
            next_cursor: 0,
            mapped: false,
            blur_behind: false,
            present: self.present,
            ime,
            applied: X11AppliedProperties::default(),
        })
    }

    pub(crate) fn unregister(&mut self, window: xproto::Window) {
        self.windows.remove(&window);
    }

    pub(crate) fn poll_fd(&self) -> std::os::fd::RawFd {
        self.conn.as_raw_fd()
    }

    pub(crate) fn flush(&self) {
        if let Err(error) = self.conn.flush() {
            tracing::error!("hydrolysis x11: flush failed: {error}");
        }
    }

    /// Dispatches every queued X11 event into per-window input queues and
    /// protocol state. Returns focus/state changes the desktop controller
    /// must consume.
    pub(crate) fn dispatch(&mut self) -> Vec<X11HostEvent> {
        let mut host_events = Vec::new();
        while let Ok(Some(event)) = self.conn.poll_for_event() {
            self.dispatch_one(event, &mut host_events);
        }
        host_events
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "the X11 protocol dispatcher is one exhaustive event match in wire order"
    )]
    fn dispatch_one(&mut self, event: Event, host_events: &mut Vec<X11HostEvent>) {
        let ime_result = self
            .ime
            .as_ref()
            .map(|ime| ime.borrow_mut().filter_event(&event));
        if let Some(result) = ime_result {
            match result {
                Ok(true) => {
                    self.drain_ime();
                    return;
                }
                Ok(false) => self.drain_ime(),
                Err(error) => {
                    tracing::warn!("hydrolysis x11: XIM event handling failed: {error}");
                }
            }
        }
        match event {
            Event::PresentCompleteNotify(event) => {
                if let Err(error) = self.conn.present_select_input(
                    event.window,
                    event.window,
                    present::EventMask::NO_EVENT,
                ) {
                    tracing::warn!("hydrolysis x11: disarming Present completion failed: {error}");
                }
                if let Some(shared) = self.windows.get(&event.window) {
                    shared.request_frame();
                }
            }
            Event::XinputTouchBegin(event) => {
                self.touch(
                    event.event,
                    event.detail,
                    event.event_x,
                    event.event_y,
                    true,
                );
            }
            Event::XinputTouchUpdate(event) => {
                self.touch_update(event.event, event.detail, event.event_x, event.event_y);
            }
            Event::XinputTouchEnd(event) => {
                self.touch(
                    event.event,
                    event.detail,
                    event.event_x,
                    event.event_y,
                    false,
                );
            }
            Event::Expose(event) => {
                if let Some(shared) = self.windows.get(&event.window) {
                    shared.request_redraw();
                }
            }
            Event::ConfigureNotify(event) => {
                if let Some(shared) = self.windows.get(&event.window) {
                    let scale = shared.scale_factor.get();
                    shared.resize(
                        (f64::from(event.width) / scale) as f32,
                        (f64::from(event.height) / scale) as f32,
                    );
                }
            }
            Event::DestroyNotify(event) => {
                self.windows.remove(&event.window);
            }
            Event::ClientMessage(event) => {
                if event.type_ == self.atoms.wm_protocols
                    && event.data.as_data32().first().copied() == Some(self.atoms.wm_delete_window)
                    && let Some(shared) = self.windows.get(&event.window)
                {
                    shared.push_event(InputEvent::CloseRequested);
                    host_events.push(X11HostEvent::CloseRequested);
                }
            }
            Event::FocusIn(event) => {
                if let Some(ime) = &self.ime {
                    ime.borrow_mut().focus(true);
                }
                if let Some(shared) = self.windows.get(&event.event) {
                    shared.push_event(InputEvent::Focused(true));
                    host_events.push(X11HostEvent::Focus(shared.id, true));
                }
            }
            Event::FocusOut(event) => {
                if let Some(ime) = &self.ime {
                    ime.borrow_mut().focus(false);
                }
                if let Some(shared) = self.windows.get(&event.event) {
                    shared.push_event(InputEvent::Focused(false));
                    shared.push_event(InputEvent::KeyboardCancel);
                    host_events.push(X11HostEvent::Focus(shared.id, false));
                }
            }
            Event::MotionNotify(event) => {
                if let Some(shared) = self.windows.get(&event.event) {
                    let scale = shared.scale_factor.get();
                    let x = (f64::from(event.event_x) / scale) as f32;
                    let y = (f64::from(event.event_y) / scale) as f32;
                    shared.set_pointer_position(Some((x, y)));
                    shared.push_event(InputEvent::PointerMove {
                        id: 0,
                        kind: PointerKind::Mouse,
                        x,
                        y,
                    });
                    host_events.push(X11HostEvent::Pointer(shared.id));
                }
            }
            Event::ButtonPress(event) => self.button(event, true, host_events),
            Event::ButtonRelease(event) => self.button(event, false, host_events),
            Event::KeyPress(event) => {
                let forwarded = self.ime.as_mut().is_some_and(|ime| {
                    let mut ime = ime.borrow_mut();
                    ime.connected() && ime.forward_key(&event).is_ok()
                });
                if !forwarded {
                    self.key(event.detail.into(), KeyState::Pressed, host_events);
                }
            }
            Event::KeyRelease(event) => {
                self.key(event.detail.into(), KeyState::Released, host_events);
            }
            Event::PropertyNotify(event) => self.property_notify(event, host_events),
            _ => {}
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    fn touch(&mut self, window: xproto::Window, detail: u32, x: i32, y: i32, pressed: bool) {
        let Some(shared) = self.windows.get(&window) else {
            return;
        };
        let scale = shared.scale_factor.get();
        let x = (f64::from(x) / 65536.0 / scale) as f32;
        let y = (f64::from(y) / 65536.0 / scale) as f32;
        shared.set_pointer_position(Some((x, y)));
        let id = u64::from(detail);
        let event = if pressed {
            InputEvent::PointerDown {
                id,
                kind: PointerKind::Touch,
                x,
                y,
                button: PointerButton::Primary,
            }
        } else {
            InputEvent::PointerUp {
                id,
                kind: PointerKind::Touch,
                x,
                y,
                button: PointerButton::Primary,
            }
        };
        shared.push_event(event);
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    fn touch_update(&mut self, window: xproto::Window, detail: u32, x: i32, y: i32) {
        let Some(shared) = self.windows.get(&window) else {
            return;
        };
        let scale = shared.scale_factor.get();
        let x = (f64::from(x) / 65536.0 / scale) as f32;
        let y = (f64::from(y) / 65536.0 / scale) as f32;
        shared.set_pointer_position(Some((x, y)));
        shared.push_event(InputEvent::PointerMove {
            id: u64::from(detail),
            kind: PointerKind::Touch,
            x,
            y,
        });
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    fn button(
        &mut self,
        event: xproto::ButtonPressEvent,
        pressed: bool,
        host_events: &mut Vec<X11HostEvent>,
    ) {
        let Some(shared) = self.windows.get(&event.event) else {
            return;
        };
        let scale = shared.scale_factor.get();
        let x = (f64::from(event.event_x) / scale) as f32;
        let y = (f64::from(event.event_y) / scale) as f32;
        shared.set_pointer_position(Some((x, y)));
        let input = match event.detail {
            4 if pressed => InputEvent::Scroll {
                x,
                y,
                dx: 0.0,
                dy: 1.0,
                is_line_delta: true,
            },
            5 if pressed => InputEvent::Scroll {
                x,
                y,
                dx: 0.0,
                dy: -1.0,
                is_line_delta: true,
            },
            6 if pressed => InputEvent::Scroll {
                x,
                y,
                dx: -1.0,
                dy: 0.0,
                is_line_delta: true,
            },
            7 if pressed => InputEvent::Scroll {
                x,
                y,
                dx: 1.0,
                dy: 0.0,
                is_line_delta: true,
            },
            4..=7 => return,
            detail => {
                let button = match detail {
                    1 => PointerButton::Primary,
                    2 => PointerButton::Middle,
                    3 => PointerButton::Secondary,
                    8 => PointerButton::Back,
                    9 => PointerButton::Forward,
                    other => PointerButton::Other(u16::from(other)),
                };
                if pressed {
                    host_events.push(X11HostEvent::PointerPress(shared.id));
                    InputEvent::PointerDown {
                        id: 0,
                        kind: PointerKind::Mouse,
                        x,
                        y,
                        button,
                    }
                } else {
                    InputEvent::PointerUp {
                        id: 0,
                        kind: PointerKind::Mouse,
                        x,
                        y,
                        button,
                    }
                }
            }
        };
        shared.push_event(input);
    }

    fn drain_ime(&mut self) {
        let Some(ime) = &self.ime else {
            return;
        };
        let (input_events, forwarded) = {
            let mut ime = ime.borrow_mut();
            (ime.take_input_events(), ime.take_forwarded())
        };
        if input_events.is_empty() && forwarded.is_empty() {
            return;
        }
        let windows: Vec<_> = self.windows.values().cloned().collect();
        let Some(shared) = windows.first() else {
            return;
        };
        for event in input_events {
            shared.push_event(event);
        }
        for event in forwarded {
            let state = if event.response_type == x11rb::protocol::xproto::KEY_RELEASE_EVENT {
                KeyState::Released
            } else {
                KeyState::Pressed
            };
            if let Some(keyboard) = &mut self.keyboard {
                let (key, text) = keyboard.key_event(event.detail.into(), state, false);
                self.modifiers = keyboard.modifiers();
                shared.push_event(key);
                if let Some(text) = text {
                    shared.push_event(text);
                }
            }
        }
    }

    fn key(&mut self, detail: u32, state: KeyState, _host_events: &mut [X11HostEvent]) {
        let windows: Vec<_> = self.windows.values().cloned().collect();
        let Some(shared) = windows.first() else {
            return;
        };
        if let Some(keyboard) = &mut self.keyboard {
            let (event, text) = keyboard.key_event(detail, state, false);
            self.modifiers = keyboard.modifiers();
            shared.push_event(event);
            if let Some(text) = text {
                shared.push_event(text);
            }
        }
    }

    fn property_notify(
        &mut self,
        event: xproto::PropertyNotifyEvent,
        _host_events: &mut [X11HostEvent],
    ) {
        if event.window == self.root && event.atom == self.atoms.resource_manager {
            self.resource_manager =
                read_string_property(&self.conn, self.root, self.atoms.resource_manager);
            self.update_scale();
        } else if Some(event.window) == self.xsettings_owner
            && event.atom == self.atoms.xsettings_settings
        {
            self.xsettings = read_xsettings(
                &self.conn,
                self.root,
                self.atoms.xsettings_owner,
                self.atoms.xsettings_settings,
            )
            .0;
            self.update_scale();
        } else if event.window == self.root && event.atom == self.atoms.xsettings_owner {
            let (xsettings, owner) = read_xsettings(
                &self.conn,
                self.root,
                self.atoms.xsettings_owner,
                self.atoms.xsettings_settings,
            );
            self.xsettings = xsettings;
            self.xsettings_owner = owner;
            if let Some(owner) = owner {
                let _ = self.conn.change_window_attributes(
                    owner,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                );
            }
            self.update_scale();
        } else if event.atom == self.atoms.net_wm_state || event.atom == self.atoms.wm_state {
            self.sync_window_state(event.window);
        }
    }

    fn update_scale(&mut self) {
        let scale = scale_factor(self.resource_manager.as_deref(), self.xsettings.as_deref());
        if (scale - self.scale).abs() < f64::EPSILON {
            return;
        }
        self.scale = scale;
        for shared in self.windows.values() {
            shared.set_scale_factor(scale);
        }
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    fn sync_window_state(&mut self, window: xproto::Window) {
        let Some(shared) = self.windows.get(&window) else {
            return;
        };
        let states = read_atom_list(&self.conn, window, self.atoms.net_wm_state);
        let maximized = states.contains(&self.atoms.net_wm_state_maximized_horz)
            && states.contains(&self.atoms.net_wm_state_maximized_vert);
        let fullscreen = states.contains(&self.atoms.net_wm_state_fullscreen);
        let hidden = states.contains(&self.atoms.net_wm_state_hidden);
        shared.set_occluded(hidden);
        shared.push_event(InputEvent::Maximized(maximized));
        if fullscreen {
            shared.push_event(InputEvent::Resize {
                width: f32_as_u32(shared.logical_size.get().0),
                height: f32_as_u32(shared.logical_size.get().1),
            });
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    pub(crate) fn monitors(&self) -> Vec<Monitor> {
        let Some(screen) = self.conn.setup().roots.get(self.screen_num) else {
            return Vec::new();
        };
        let scale = self.scale;
        let width = f64::from(screen.width_in_pixels) / scale;
        let height = f64::from(screen.height_in_pixels) / scale;
        let frame = waterui_backend_core::Rect::new(
            waterui_backend_core::Point::new(0.0, 0.0),
            waterui_backend_core::Size::new(width as f32, height as f32),
        );
        // `_NET_WORKAREA` is physical-pixel x/y/width/height quadruples. The
        // primary output's first quadruple is the placement area; panels and
        // docks never disappear from `frame` itself.
        let visible_frame = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms.net_workarea,
                AtomEnum::CARDINAL,
                0,
                4,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| reply.value32().map(std::iter::Iterator::collect::<Vec<_>>))
            .filter(|values| values.len() >= 4)
            .map_or(frame, |values| {
                waterui_backend_core::Rect::new(
                    waterui_backend_core::Point::new(
                        (f64::from(values[0]) / scale) as f32,
                        (f64::from(values[1]) / scale) as f32,
                    ),
                    waterui_backend_core::Size::new(
                        (f64::from(values[2]) / scale) as f32,
                        (f64::from(values[3]) / scale) as f32,
                    ),
                )
            });
        let randr_monitors = self
            .conn
            .randr_get_screen_resources_current(self.root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map_or_else(Vec::new, |resources| {
                resources
                    .crtcs
                    .iter()
                    .filter_map(|crtc| {
                        let crtc = self
                            .conn
                            .randr_get_crtc_info(*crtc, resources.config_timestamp)
                            .ok()?
                            .reply()
                            .ok()?;
                        if crtc.width == 0 || crtc.height == 0 {
                            return None;
                        }
                        let output = crtc.outputs.first().and_then(|output| {
                            self.conn
                                .randr_get_output_info(*output, resources.config_timestamp)
                                .ok()?
                                .reply()
                                .ok()
                        });
                        let frame = waterui_backend_core::Rect::new(
                            waterui_backend_core::Point::new(
                                (f64::from(crtc.x) / scale) as f32,
                                (f64::from(crtc.y) / scale) as f32,
                            ),
                            waterui_backend_core::Size::new(
                                (f64::from(crtc.width) / scale) as f32,
                                (f64::from(crtc.height) / scale) as f32,
                            ),
                        );
                        let name = output
                            .and_then(|output| String::from_utf8(output.name).ok().map(Into::into));
                        Some(Monitor::new(frame, frame, scale, name))
                    })
                    .collect::<Vec<_>>()
            });
        if randr_monitors.is_empty() {
            vec![Monitor::new(frame, visible_frame, scale, None)]
        } else {
            randr_monitors
        }
    }

    pub(crate) fn pointer_position_root(&self) -> Option<(f64, f64)> {
        let reply = self.conn.query_pointer(self.root).ok()?.reply().ok()?;
        let scale = self.scale;
        Some((
            f64::from(reply.root_x) / scale,
            f64::from(reply.root_y) / scale,
        ))
    }
}

#[derive(Debug, Clone, Copy)]
pub enum X11HostEvent {
    CloseRequested,
    Focus(u64, bool),
    Pointer(u64),
    PointerPress(u64),
}

fn read_string_property(
    conn: &XCBConnection,
    window: xproto::Window,
    atom: Atom,
) -> Option<String> {
    let reply = conn
        .get_property(false, window, atom, AtomEnum::STRING, 0, u32::MAX)
        .ok()?
        .reply()
        .ok()?;
    String::from_utf8(reply.value).ok()
}

fn read_xsettings(
    conn: &XCBConnection,
    root: xproto::Window,
    owner_atom: Atom,
    settings_atom: Atom,
) -> (Option<Vec<u8>>, Option<xproto::Window>) {
    let _ = root;
    if owner_atom == 0 || settings_atom == 0 {
        return (None, None);
    }
    let owner = conn
        .get_selection_owner(owner_atom)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.owner)
        .filter(|owner| *owner != x11rb::NONE as xproto::Window);
    let settings = owner.and_then(|owner| {
        conn.get_property(false, owner, settings_atom, settings_atom, 0, u32::MAX)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.value)
    });
    (settings, owner)
}

fn read_atom_list(conn: &XCBConnection, window: xproto::Window, atom: Atom) -> Vec<Atom> {
    conn.get_property(false, window, atom, AtomEnum::ATOM, 0, u32::MAX)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .and_then(|reply| reply.value32().map(std::iter::Iterator::collect))
        .unwrap_or_default()
}

/// Last window properties sent to the X11 server, so repeated
/// `apply_properties` calls do not re-emit `ChangeProperty` /
/// `ConfigureWindow` and trigger a `PropertyNotify` wake loop.
#[derive(Debug, Default)]
struct X11AppliedProperties {
    title: Option<String>,
    identity: Option<(String, String)>,
    icon: Option<(u32, u32, Vec<u8>)>,
    attention: Option<bool>,
    frame: Option<(f32, f32, f32, f32)>,
    style: Option<WindowStyle>,
}

/// One X11 host window.
#[derive(Debug)]
pub struct X11Window {
    conn: Rc<XCBConnection>,
    atoms: Rc<X11Atoms>,
    pub(crate) window: xproto::Window,
    root: xproto::Window,
    scale: f64,
    logical_frame: (f32, f32, f32, f32),
    state: WindowState,
    level: WindowLevel,
    resize_increments: Option<(u32, u32)>,
    cursor: CursorStyle,
    next_cursor: xproto::Cursor,
    mapped: bool,
    blur_behind: bool,
    present: bool,
    ime: Option<Rc<RefCell<super::x11_ime::X11Ime>>>,
    applied: X11AppliedProperties,
}

impl X11Window {
    pub(crate) fn raw_handle(&self) -> LinuxSurfaceHandle {
        LinuxSurfaceHandle::xcb_connection(
            self.conn.get_raw_xcb_connection(),
            self.conn
                .setup()
                .roots
                .iter()
                .position(|screen| screen.root == self.root)
                .and_then(|index| i32::try_from(index).ok())
                .unwrap_or(0),
            self.window,
        )
    }

    pub(crate) fn present_callback(&self) -> Rc<dyn Fn()> {
        let conn = Rc::clone(&self.conn);
        let window = self.window;
        let present = self.present;
        Rc::new(move || {
            if present
                && let Err(error) =
                    conn.present_select_input(window, window, present::EventMask::COMPLETE_NOTIFY)
            {
                tracing::warn!("hydrolysis x11: selecting Present completion failed: {error}");
            }
        })
    }

    pub(crate) fn show_at_mount(&mut self, activates: bool, activation: Activation) {
        if self.state != WindowState::Minimized {
            let _ = self.conn.map_window(self.window);
            self.mapped = true;
        }
        if activates && activation == Activation::OnShow {
            self.focus();
        }
        let _ = self.conn.flush();
    }

    pub(crate) fn focus(&mut self) {
        let data = xproto::ClientMessageData::from([self.window, 2, 0, 0, 0]);
        let event = ClientMessageEvent::new(32, self.root, self.atoms.net_active_window, data);
        let _ = self
            .conn
            .send_event(false, self.root, EventMask::SUBSTRUCTURE_NOTIFY, event);
        let _ = self.conn.set_input_focus(
            xproto::InputFocus::POINTER_ROOT,
            self.window,
            x11rb::CURRENT_TIME,
        );
        self.set_attention(false);
        self.applied.attention = Some(false);
        let _ = self.conn.flush();
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    pub(crate) fn teardown(&mut self) {
        let _ = self.conn.destroy_window(self.window);
        let _ = self.conn.flush();
    }

    pub(crate) fn start_window_drag(&self) {
        let Ok(cookie) = self.conn.query_pointer(self.root) else {
            return;
        };
        let Ok(reply) = cookie.reply() else {
            return;
        };
        let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        // EWMH `_NET_WM_MOVERESIZE`: direction 8 = `_NET_WM_MOVERESIZE_MOVE`,
        // button 1 = primary mouse button, source 1 = normal application.
        let data = xproto::ClientMessageData::from([
            u32::from(reply.root_x.max(0).cast_unsigned()),
            u32::from(reply.root_y.max(0).cast_unsigned()),
            8,
            1,
            1,
        ]);
        let event = ClientMessageEvent::new(32, self.window, self.atoms.net_wm_moveresize, data);
        let _ = self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        );
        let _ = self.conn.flush();
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    pub(crate) fn pointer_position(&self) -> Option<(f32, f32)> {
        let reply = self.conn.query_pointer(self.root).ok()?.reply().ok()?;
        let translated = self
            .conn
            .translate_coordinates(self.root, self.window, reply.root_x, reply.root_y)
            .ok()?
            .reply()
            .ok()?;
        let scale = self.scale;
        Some((
            (f64::from(translated.dst_x) / scale) as f32,
            (f64::from(translated.dst_y) / scale) as f32,
        ))
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "Wayland sibling windows cannot expose a screen origin, so the shared shape stays optional"
    )]
    pub(crate) const fn screen_origin(&self) -> Option<crate::renderer::HydrolysisWindowOrigin> {
        Some(crate::renderer::HydrolysisWindowOrigin {
            x: self.logical_frame.0,
            y: self.logical_frame.1,
        })
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    pub(crate) fn apply_properties<C, T>(
        &mut self,
        window: &waterui_backend_core::window::WindowParts<C, T>,
    ) {
        let mut changed = false;
        let title = window.display_title().snapshot();
        if self.applied.title.as_deref() != Some(title.as_str()) {
            let _ = self.conn.change_property8(
                PropMode::REPLACE,
                self.window,
                self.atoms.net_wm_name,
                self.atoms.utf8_string,
                title.as_str().as_bytes(),
            );
            self.applied.title = Some(title.as_str().to_owned());
            changed = true;
        }
        let identity = crate::runner::desktop::window_desktop_identity(window)
            .map(|(class, instance)| (class.as_str().to_owned(), instance.as_str().to_owned()));
        if self.applied.identity != identity {
            if let Some((class, instance)) = &identity {
                let mut bytes = instance.as_bytes().to_vec();
                bytes.push(0);
                bytes.extend(class.as_bytes());
                bytes.push(0);
                let _ = self.conn.change_property8(
                    PropMode::REPLACE,
                    self.window,
                    self.atoms.wm_class,
                    AtomEnum::STRING,
                    &bytes,
                );
                changed = true;
            }
            self.applied.identity = identity;
        }
        let icon = window.icon().snapshot();
        let icon_key = icon
            .as_ref()
            .map(|icon| (icon.width(), icon.height(), icon.rgba().to_vec()));
        if self.applied.icon != icon_key {
            if let Some(icon) = &icon {
                self.apply_icon(icon);
                changed = true;
            }
            self.applied.icon = icon_key;
        }
        let attention = window.attention().snapshot().is_some();
        if self.applied.attention != Some(attention) {
            self.set_attention(attention);
            self.applied.attention = Some(attention);
            changed = true;
        }
        let increments = window
            .resize_increments()
            .map(nami::Signal::snapshot)
            .map(|size| {
                let scale = self.scale;
                (
                    f64_as_u32(f64::from(size.width) * scale).max(1),
                    f64_as_u32(f64::from(size.height) * scale).max(1),
                )
            });
        self.resize_increments = increments;
        let frame = validated_window_frame(window.frame().snapshot());
        let frame_tuple = (frame.x(), frame.y(), frame.width(), frame.height());
        self.logical_frame = frame_tuple;
        if self.applied.frame != Some(frame_tuple) {
            let scale = self.scale;
            let _ = self.conn.configure_window(
                self.window,
                &ConfigureWindowAux::new()
                    .x((frame.x() * scale as f32).round() as i32)
                    .y((frame.y() * scale as f32).round() as i32)
                    .width(f64_as_u32(f64::from(frame.width()) * scale).max(1))
                    .height(f64_as_u32(f64::from(frame.height()) * scale).max(1)),
            );
            self.applied.frame = Some(frame_tuple);
            changed = true;
        }
        let state = window.state().snapshot();
        if self.state != state {
            self.apply_state(state);
            changed = true;
        }
        let style = window.style().snapshot();
        if self.applied.style != Some(style) {
            self.apply_style(style);
            self.applied.style = Some(style);
            changed = true;
        }
        let level = window.level().snapshot();
        if self.level != level {
            self.apply_level(level);
            changed = true;
        }
        if changed {
            let _ = self.conn.flush();
        }
    }

    fn apply_state(&mut self, state: WindowState) {
        if self.state == state {
            return;
        }
        self.state = state;
        match state {
            WindowState::Normal => {
                if self.mapped {
                    let _ = self.conn.map_window(self.window);
                }
                self.send_state_update(0, self.atoms.net_wm_state_hidden, 0);
                self.send_state_update(
                    0,
                    self.atoms.net_wm_state_maximized_horz,
                    self.atoms.net_wm_state_maximized_vert,
                );
                self.send_state_update(0, self.atoms.net_wm_state_fullscreen, 0);
            }
            WindowState::Minimized => {
                // ICCCM WM_CHANGE_STATE IconicState is 3.
                let data = xproto::ClientMessageData::from([3, 0, 0, 0, 0]);
                let event =
                    ClientMessageEvent::new(32, self.window, self.atoms.wm_change_state, data);
                let _ =
                    self.conn
                        .send_event(false, self.root, EventMask::SUBSTRUCTURE_NOTIFY, event);
                self.send_state_update(1, self.atoms.net_wm_state_hidden, 0);
            }
            WindowState::Maximized => {
                if self.mapped {
                    let _ = self.conn.map_window(self.window);
                }
                self.send_state_update(
                    1,
                    self.atoms.net_wm_state_maximized_horz,
                    self.atoms.net_wm_state_maximized_vert,
                );
            }
            WindowState::Fullscreen => {
                if self.mapped {
                    let _ = self.conn.map_window(self.window);
                }
                self.send_state_update(1, self.atoms.net_wm_state_fullscreen, 0);
            }
            WindowState::Closed => {}
        }
    }

    /// `_NET_WM_STATE` client-message action: 0 remove, 1 add, 2 toggle.
    fn send_state_update(&self, action: u32, first: Atom, second: Atom) {
        if first == 0 {
            return;
        }
        let data = xproto::ClientMessageData::from([action, first, second, 2, 0]);
        let event = ClientMessageEvent::new(32, self.window, self.atoms.net_wm_state, data);
        let _ = self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        );
    }

    fn set_attention(&self, attention: bool) {
        self.send_state_update(
            u32::from(attention),
            self.atoms.net_wm_state_demands_attention,
            0,
        );
    }

    fn apply_style(&self, style: WindowStyle) {
        // Motif hints: flags, functions, decorations, input_mode, status.
        let borderless = matches!(
            style,
            WindowStyle::Borderless | WindowStyle::FullSizeContentView
        );
        let hints = if borderless {
            [2, 0, 0, 0, 0]
        } else {
            [2, 0, 1, 0, 0]
        };
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.window,
            self.atoms.motif_wm_hints,
            self.atoms.motif_wm_hints,
            &hints,
        );
    }

    fn apply_level(&mut self, level: WindowLevel) {
        if self.level == level {
            return;
        }
        self.level = level;
        self.send_state_update(
            u32::from(matches!(level, WindowLevel::AlwaysOnTop)),
            self.atoms.net_wm_state_above,
            0,
        );
    }

    fn apply_icon(&self, icon: &waterui_backend_core::window::WindowIcon) {
        let mut data =
            Vec::with_capacity(2 + usize::try_from(icon.width() * icon.height()).unwrap_or(0));
        data.push(icon.width());
        data.push(icon.height());
        for pixel in icon.rgba().as_chunks::<4>().0 {
            let red = u32::from(pixel[0]);
            let green = u32::from(pixel[1]);
            let blue = u32::from(pixel[2]);
            let alpha = u32::from(pixel[3]);
            data.push((alpha << 24) | (red << 16) | (green << 8) | blue);
        }
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.window,
            self.atoms.net_wm_icon,
            AtomEnum::CARDINAL,
            &data,
        );
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    pub(crate) fn set_size_limits(&mut self, min: Option<Size>, max: Option<Size>) {
        let scale = self.scale;
        let min_w = min.map_or(1, |size| f64_as_u32(f64::from(size.width) * scale).max(1));
        let min_h = min.map_or(1, |size| f64_as_u32(f64::from(size.height) * scale).max(1));
        let max_w = max.map_or(0, |size| f64_as_u32(f64::from(size.width) * scale).max(1));
        let max_h = max.map_or(0, |size| f64_as_u32(f64::from(size.height) * scale).max(1));
        // ICCCM XSizeHints: flags then geometry fields. PMinSize=0x10,
        // PMaxSize=0x20, PResizeInc=0x40.
        let mut hints = [0u32; 18];
        hints[0] = 0x10
            | if max.is_some() { 0x20 } else { 0 }
            | if self.resize_increments.is_some() {
                0x40
            } else {
                0
            };
        hints[5] = min_w;
        hints[6] = min_h;
        hints[7] = max_w;
        hints[8] = max_h;
        let increments = self.resize_increments.unwrap_or((1, 1));
        hints[9] = increments.0;
        hints[10] = increments.1;
        let _ = self.conn.change_property32(
            PropMode::REPLACE,
            self.window,
            AtomEnum::WM_NORMAL_HINTS,
            AtomEnum::WM_SIZE_HINTS,
            &hints,
        );
        let _ = self.conn.flush();
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "XIM spot coordinates are screen pixels inside one window and fit i16"
    )]
    pub(crate) fn sync_text_input_state(&mut self, state: Option<TextInputState>) {
        let (Some(state), Some(ime)) = (state, &self.ime) else {
            return;
        };
        let scale = self.scale;
        let x = ((state.x() + state.width() / 2.0) * scale).round() as i16;
        let y = ((state.y() + state.height()) * scale).round() as i16;
        ime.borrow_mut().set_spot(x, y);
    }

    pub(crate) fn set_cursor_style(&mut self, style: CursorStyle) {
        if self.cursor == style {
            return;
        }
        self.cursor = style;
        // Xcursor themes carry the modern names. The handle loads one
        // lazily; failure means the server default stays visible.
        if self.next_cursor != 0 {
            let _ = self.conn.free_cursor(self.next_cursor);
            self.next_cursor = 0;
        }
        if style != CursorStyle::Hidden {
            let name = match style {
                CursorStyle::PointingHand => "pointer",
                CursorStyle::IBeam => "text",
                CursorStyle::Crosshair => "crosshair",
                CursorStyle::OpenHand => "openhand",
                CursorStyle::ClosedHand => "closedhand",
                CursorStyle::NotAllowed => "not-allowed",
                CursorStyle::ResizeLeft => "w-resize",
                CursorStyle::ResizeRight => "e-resize",
                CursorStyle::ResizeUp => "n-resize",
                CursorStyle::ResizeDown => "s-resize",
                CursorStyle::ResizeLeftRight => "ew-resize",
                CursorStyle::ResizeUpDown => "ns-resize",
                CursorStyle::Move => "move",
                CursorStyle::Wait => "wait",
                CursorStyle::Copy => "copy",
                _ => "default",
            };
            if let Ok(database) = x11rb::resource_manager::new_from_default(&*self.conn)
                && let Ok(cookie) = x11rb::cursor::Handle::new(&*self.conn, 0, &database)
                && let Ok(handle) = cookie.reply()
                && let Ok(cursor) = handle.load_cursor(&*self.conn, name)
            {
                self.next_cursor = cursor;
                let _ = self.conn.change_window_attributes(
                    self.window,
                    &ChangeWindowAttributesAux::new().cursor(cursor),
                );
            }
        }
        let _ = self.conn.flush();
    }

    /// Sets or clears `_KDE_NET_WM_BLUR_BEHIND_REGION` on the window so
    /// compositors honouring the KDE blur-behind convention (such as `KWin`)
    /// blur what lies behind a translucent behind-window `Material` window.
    /// An empty `CARDINAL[32]` list requests blur across the entire window;
    /// deleting the property disables it. Compositors that ignore the atom
    /// leave the window translucent and unblurred.
    pub(crate) fn set_blur_behind(&mut self, blur: bool) {
        if self.blur_behind == blur {
            return;
        }
        self.blur_behind = blur;
        let result = if blur {
            self.conn.change_property32(
                PropMode::REPLACE,
                self.window,
                self.atoms.kde_net_wm_blur_behind_region,
                AtomEnum::CARDINAL,
                &[],
            )
        } else {
            self.conn
                .delete_property(self.window, self.atoms.kde_net_wm_blur_behind_region)
        };
        if let Err(error) = result {
            tracing::warn!(
                "hydrolysis x11: updating _KDE_NET_WM_BLUR_BEHIND_REGION failed: {error}"
            );
            return;
        }
        if let Err(error) = self.conn.flush() {
            tracing::warn!(
                "hydrolysis x11: flushing _KDE_NET_WM_BLUR_BEHIND_REGION failed: {error}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::io::Write as _;
    use std::os::fd::FromRawFd as _;
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::runner::host_executor::EventFdWake;
    use crate::runner::linux::window::FrameQueue;

    struct Xvfb {
        child: std::process::Child,
        display: String,
    }

    impl Drop for Xvfb {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn spawn_xvfb() -> Xvfb {
        for offset in 0..20 {
            let display = format!(":{}", 120 + (std::process::id() as usize + offset) % 100);
            let child = Command::new("Xvfb")
                .args([&display, "-screen", "0", "640x480x24"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            let Ok(mut child) = child else {
                continue;
            };
            thread::sleep(Duration::from_millis(100));
            if child.try_wait().ok().flatten().is_none() {
                return Xvfb { child, display };
            }
        }
        panic!("failed to start Xvfb for the live Xft.dpi test");
    }

    fn xrdb_merge(display: &str, dpi: u32) {
        let mut child = Command::new("xrdb")
            .args(["-display", display, "-merge"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("xrdb is available for the live Xft.dpi test");
        child
            .stdin
            .as_mut()
            .expect("xrdb stdin is piped")
            .write_all(format!("Xft.dpi: {dpi}\n").as_bytes())
            .expect("xrdb accepts the resource database");
        assert!(child.wait().expect("xrdb runs").success());
    }

    fn wait_for_scale(conn: &mut X11Connection, scale: f64) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let _ = conn.dispatch();
            if (conn.scale() - scale).abs() < f64::EPSILON {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("X11 scale did not become {scale}; it is {}", conn.scale());
    }

    /// Live #1600 regression: root `RESOURCE_MANAGER` changes delivered to
    /// the host's own XCB connection update its scale factor 96 -> 192 -> 96.
    #[test]
    fn xrdb_merge_updates_scale_factor_live() {
        if Command::new("Xvfb")
            .arg("-help")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
            || Command::new("xrdb")
                .arg("-help")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_err()
        {
            return;
        }
        let xvfb = spawn_xvfb();
        let display = CString::new(xvfb.display.clone()).expect("display string is ASCII");
        let mut conn = X11Connection::connect_display(Some(display.as_c_str()))
            .expect("the test Xvfb accepts an XCB connection");
        // A shared window entry is enough for the host-wide propagation loop;
        // the scale is a display resource before it is a window property.
        // SAFETY: the fd is nonnegative and owned by this test wake.
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        assert!(raw >= 0);
        // SAFETY: `raw` was just returned by a successful `libc::pipe` call and
        // ownership of this end moves into `OwnedFd` exactly once.
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
        let wake = Arc::new(EventFdWake::new(fd));
        let shared = WindowShared::new(1, FrameQueue::new(wake), (100.0, 100.0), conn.scale());
        conn.windows.insert(1, shared);
        assert_eq!(conn.scale(), 1.0);
        xrdb_merge(&xvfb.display, 192);
        wait_for_scale(&mut conn, 2.0);
        xrdb_merge(&xvfb.display, 96);
        wait_for_scale(&mut conn, 1.0);
    }

    #[test]
    fn repeated_apply_properties_does_not_reemit_property_notify_live() {
        if Command::new("Xvfb")
            .arg("-help")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return;
        }
        let xvfb = spawn_xvfb();
        let display = CString::new(xvfb.display.clone()).expect("display string is ASCII");
        let mut conn = X11Connection::connect_display(Some(display.as_c_str()))
            .expect("the test Xvfb accepts an XCB connection");
        // SAFETY: creating a private non-blocking close-on-exec eventfd owned by this test.
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        assert!(raw >= 0);
        // SAFETY: `raw` is a newly created valid fd owned exclusively here.
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
        let wake = Arc::new(EventFdWake::new(fd));
        let shared = WindowShared::new(1, FrameQueue::new(wake), (320.0, 240.0), conn.scale());
        let root_window = waterui_backend_core::window::Window::new("apply-props-test", || ());
        let env = waterui_core::Environment::new();
        let root = crate::runner::window::root_window(root_window, &env);
        let mut window = conn
            .create_window(1, &root, shared, false)
            .expect("X11 window creation succeeds on Xvfb");
        window.apply_properties(&root);
        let _ = conn
            .conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok());
        while let Ok(Some(_)) = conn.conn.poll_for_event() {}

        // A second apply_properties with identical values must emit zero X11 property changes.
        window.apply_properties(&root);
        let _ = conn
            .conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok());
        let mut property_notifies = 0usize;
        while let Ok(Some(event)) = conn.conn.poll_for_event() {
            if matches!(event, Event::PropertyNotify(_)) {
                property_notifies += 1;
            }
        }
        assert_eq!(
            property_notifies, 0,
            "unchanged apply_properties must not re-emit X11 ChangeProperty / PropertyNotify"
        );
    }

    /// Live #1853/#1856 check: toggling behind-window blur sets an empty
    /// `CARDINAL[32]` `_KDE_NET_WM_BLUR_BEHIND_REGION` property and deletes it
    /// when cleared.
    #[test]
    fn set_blur_behind_toggles_kde_blur_behind_property() {
        if Command::new("Xvfb")
            .arg("-help")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return;
        }
        let xvfb = spawn_xvfb();
        let display = CString::new(xvfb.display.clone()).expect("display string is ASCII");
        let conn = X11Connection::connect_display(Some(display.as_c_str()))
            .expect("the test Xvfb accepts an XCB connection");
        let window_id = conn
            .conn
            .generate_id()
            .expect("XCB generates a test window id");
        let screen = &conn.conn.setup().roots[conn.screen_num];
        conn.conn
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window_id,
                screen.root,
                0,
                0,
                100,
                100,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .expect("create test window")
            .check()
            .expect("test window created");
        let mut window = X11Window {
            conn: Rc::clone(&conn.conn),
            atoms: Rc::clone(&conn.atoms),
            window: window_id,
            root: screen.root,
            scale: 1.0,
            logical_frame: (0.0, 0.0, 100.0, 100.0),
            state: WindowState::Normal,
            level: WindowLevel::Normal,
            resize_increments: None,
            cursor: CursorStyle::Arrow,
            next_cursor: 0,
            mapped: false,
            blur_behind: false,
            present: false,
            ime: None,
            applied: X11AppliedProperties::default(),
        };

        window.set_blur_behind(true);
        let reply = conn
            .conn
            .get_property(
                false,
                window_id,
                conn.atoms.kde_net_wm_blur_behind_region,
                AtomEnum::ANY,
                0,
                4,
            )
            .expect("get_property request")
            .reply()
            .expect("get_property reply");
        assert_eq!(reply.type_, Atom::from(AtomEnum::CARDINAL));
        assert_eq!(reply.format, 32);
        assert_eq!(reply.value, [] as [u8; 0]);

        window.set_blur_behind(false);
        let cleared = conn
            .conn
            .get_property(
                false,
                window_id,
                conn.atoms.kde_net_wm_blur_behind_region,
                AtomEnum::ANY,
                0,
                4,
            )
            .expect("get_property request after clear")
            .reply()
            .expect("get_property reply after clear");
        assert_eq!(cleared.type_, Atom::from(AtomEnum::NONE));
    }
}
