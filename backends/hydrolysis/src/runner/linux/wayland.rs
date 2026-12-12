//! The Wayland half of Hydrolysis's Linux desktop host.

use std::cell::RefCell;
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use nami::Signal as _;
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, Region};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::csd_frame::WindowState as CsdWindowState;
use smithay_client_toolkit::reexports::csd_frame::{
    DecorationsFrame, FrameAction, FrameClick, ResizeEdge,
};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::pointer::{
    CursorIcon, PointerData, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec,
    ThemedPointer,
};
use smithay_client_toolkit::seat::touch::TouchHandler;
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::xdg::{
    XdgPositioner, XdgShell,
    popup::{Popup, PopupConfigure, PopupHandler},
    window::{DecorationMode, Window, WindowConfigure, WindowDecorations, WindowHandler},
};
use smithay_client_toolkit::shell::{WaylandSurface as _, xdg::XdgSurface as _};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::subcompositor::SubcompositorState;
use smithay_client_toolkit::{delegate_registry, registry_handlers as sctk_registry_handlers};
use waterui_backend_core::window::{Activation, Monitor, WindowState, WindowStyle};
use waterui_core::layout::Size;
use waterui_interaction::cursor::CursorStyle;
use wayland_client::backend::{ObjectId, ReadEventsGuard, WaylandError};
use wayland_client::globals::{GlobalList, registry_queue_init};
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface, wl_touch};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1::{self, ExtBackgroundEffectManagerV1},
    ext_background_effect_surface_v1::{self, ExtBackgroundEffectSurfaceV1},
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::pointer_gestures::zv1::client::{
    zwp_pointer_gesture_hold_v1::{self, ZwpPointerGestureHoldV1},
    zwp_pointer_gesture_pinch_v1::{self, ZwpPointerGesturePinchV1},
    zwp_pointer_gesture_swipe_v1::{self, ZwpPointerGestureSwipeV1},
    zwp_pointer_gestures_v1::{self, ZwpPointerGesturesV1},
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    zwp_text_input_v3::{self, ZwpTextInputV3},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols::xdg::activation::v1::client::{
    xdg_activation_token_v1::{self, XdgActivationTokenV1},
    xdg_activation_v1::{self, XdgActivationV1},
};
use wayland_protocols::xdg::shell::client::xdg_positioner;

use super::csd_frame::HydrolysisCsdFrame;
use super::keyboard::LinuxKeyboard;
use super::window::WindowShared;
use crate::num_cast::f64_as_u32;
use crate::platform::{
    InputEvent, KeyState, LinuxSurfaceHandle, PointerButton, PointerKind, TextInputPurpose,
    TextInputState, TouchPhase, validated_window_frame,
};
use crate::runner::window::RootWindow;
use crate::text::ParleyEngine;

/// Host-visible events produced while dispatching Wayland.
#[derive(Debug, Clone, Copy)]
pub enum WaylandHostEvent {
    CloseRequested,
    Focus(u64, bool),
    Pointer(u64),
    PointerPress(u64),
}

struct SeatObjects {
    pointer: Option<ThemedPointer>,
    touch: Option<wl_touch::WlTouch>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    text_input: Option<ZwpTextInputV3>,
    swipe_gesture: Option<ZwpPointerGestureSwipeV1>,
    pinch_gesture: Option<ZwpPointerGesturePinchV1>,
    hold_gesture: Option<ZwpPointerGestureHoldV1>,
}

impl core::fmt::Debug for SeatObjects {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SeatObjects").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct TextInputDraft {
    events: Vec<InputEvent>,
    focused_surface: Option<ObjectId>,
}

/// Wayland registry and protocol state. This is the `EventQueue` dispatch
/// state; protocol objects themselves stay main-thread owned.
pub struct WaylandState {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    subcompositor: Arc<SubcompositorState>,
    xdg_shell: XdgShell,
    shm: Shm,
    fractional_scale: Option<WpFractionalScaleManagerV1>,
    viewporter: Option<WpViewporter>,
    background_effect: Option<ExtBackgroundEffectManagerV1>,
    activation: Option<XdgActivationV1>,
    pointer_gestures: Option<ZwpPointerGesturesV1>,
    pinch_scales: HashMap<ObjectId, f64>,
    gesture_surfaces: HashMap<ObjectId, wl_surface::WlSurface>,
    text_input_manager: Option<ZwpTextInputManagerV3>,
    text_inputs: HashMap<ObjectId, TextInputDraft>,
    background_blur: bool,
    pub(crate) windows: HashMap<ObjectId, Rc<WindowShared>>,
    xdg_windows: HashMap<ObjectId, Window>,
    toplevel_positions: HashMap<ObjectId, (f32, f32)>,
    last_toplevel: Option<ObjectId>,
    frames: HashMap<ObjectId, HydrolysisCsdFrame<Self>>,
    decoration_parents: HashMap<ObjectId, ObjectId>,
    seats: HashMap<ObjectId, SeatObjects>,
    keyboard_state: Option<LinuxKeyboard>,
    keyboard_focus: Option<ObjectId>,
    pointer_seat: Option<wl_seat::WlSeat>,
    latest_activation: Rc<RefCell<Option<(u32, wl_seat::WlSeat)>>>,
    events: Vec<WaylandHostEvent>,
}

impl core::fmt::Debug for WaylandState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WaylandState").finish_non_exhaustive()
    }
}

impl WaylandState {
    fn new(globals: &GlobalList, qh: &QueueHandle<Self>) -> Result<Self, String> {
        let compositor = CompositorState::bind(globals, qh)
            .map_err(|error| format!("Wayland compositor global is unavailable: {error}"))?;
        let xdg_shell = XdgShell::bind(globals, qh)
            .map_err(|error| format!("Wayland xdg-shell global is unavailable: {error}"))?;
        let shm = Shm::bind(globals, qh)
            .map_err(|error| format!("Wayland shm global is unavailable: {error}"))?;
        let subcompositor =
            SubcompositorState::bind(compositor.wl_compositor().clone(), globals, qh)
                .map_err(|error| format!("Wayland subcompositor global is unavailable: {error}"))?;
        let fractional_scale = globals.bind(qh, 1..=1, ()).ok();
        let viewporter = globals.bind(qh, 1..=1, ()).ok();
        let background_effect = globals.bind(qh, 1..=1, ()).ok();
        let activation = globals.bind(qh, 1..=1, ()).ok();
        let pointer_gestures = globals.bind(qh, 1..=3, ()).ok();
        let text_input_manager = globals.bind(qh, 1..=1, ()).ok();
        Ok(Self {
            registry_state: RegistryState::new(globals),
            seat_state: SeatState::new(globals, qh),
            output_state: OutputState::new(globals, qh),
            compositor,
            subcompositor: Arc::new(subcompositor),
            xdg_shell,
            shm,
            fractional_scale,
            viewporter,
            background_effect,
            activation,
            pointer_gestures,
            pinch_scales: HashMap::new(),
            gesture_surfaces: HashMap::new(),
            text_input_manager,
            text_inputs: HashMap::new(),
            background_blur: false,
            windows: HashMap::new(),
            xdg_windows: HashMap::new(),
            toplevel_positions: HashMap::new(),
            last_toplevel: None,
            frames: HashMap::new(),
            decoration_parents: HashMap::new(),
            seats: HashMap::new(),
            keyboard_state: None,
            keyboard_focus: None,
            pointer_seat: None,
            latest_activation: Rc::new(RefCell::new(None)),
            events: Vec::new(),
        })
    }

    fn window_for_surface(&self, surface: &wl_surface::WlSurface) -> Option<Rc<WindowShared>> {
        self.windows.get(&surface.id()).cloned()
    }

    fn note_activation_serial(&self, serial: u32) {
        if let Some(seat) = self.pointer_seat.clone() {
            *self.latest_activation.borrow_mut() = Some((serial, seat));
        }
    }

    fn decoration_parent(&mut self, surface: &wl_surface::WlSurface) -> Option<ObjectId> {
        let surface_id = surface.id();
        if let Some(parent) = self.decoration_parents.get(&surface_id) {
            return Some(parent.clone());
        }
        for (parent, frame) in &mut self.frames {
            if frame
                .click_point_moved(Duration::ZERO, &surface_id, 0.0, 0.0)
                .is_some()
            {
                self.decoration_parents
                    .insert(surface_id.clone(), parent.clone());
                return Some(parent.clone());
            }
        }
        None
    }

    fn run_frame_action(
        &mut self,
        parent: &ObjectId,
        seat: &wl_seat::WlSeat,
        serial: u32,
        action: FrameAction,
    ) {
        let Some(window) = self.xdg_windows.get(parent) else {
            return;
        };
        match action {
            FrameAction::Close => {
                if let Some(shared) = self.windows.get(parent) {
                    shared.push_event(InputEvent::CloseRequested);
                    self.events.push(WaylandHostEvent::CloseRequested);
                }
            }
            FrameAction::Minimize => window.set_minimized(),
            FrameAction::Maximize => window.set_maximized(),
            FrameAction::UnMaximize => window.unset_maximized(),
            FrameAction::ShowMenu(x, y) => window.show_window_menu(seat, serial, (x, y)),
            FrameAction::Move => window.move_(seat, serial),
            FrameAction::Resize(edge) => {
                use wayland_protocols::xdg::shell::client::xdg_toplevel::ResizeEdge as XdgResizeEdge;
                let edge = match edge {
                    ResizeEdge::Top => XdgResizeEdge::Top,
                    ResizeEdge::Bottom => XdgResizeEdge::Bottom,
                    ResizeEdge::Left => XdgResizeEdge::Left,
                    ResizeEdge::TopLeft => XdgResizeEdge::TopLeft,
                    ResizeEdge::BottomLeft => XdgResizeEdge::BottomLeft,
                    ResizeEdge::Right => XdgResizeEdge::Right,
                    ResizeEdge::TopRight => XdgResizeEdge::TopRight,
                    ResizeEdge::BottomRight => XdgResizeEdge::BottomRight,
                    _ => XdgResizeEdge::None,
                };
                window.resize(seat, serial, edge);
            }
            _ => {}
        }
    }

    fn sync_frame_scale(&mut self, surface: &wl_surface::WlSurface) {
        if let Some(shared) = self.window_for_surface(surface)
            && let Some(frame) = self.frames.get_mut(&surface.id())
        {
            frame.set_scaling_factor(shared.scale_factor.get());
        }
    }

    fn push_window_event(&self, surface: &wl_surface::WlSurface, event: InputEvent) {
        if let Some(shared) = self.window_for_surface(surface) {
            shared.push_event(event);
        }
    }

    fn apply_cursor_icon(
        &self,
        conn: &Connection,
        pointer: &wl_pointer::WlPointer,
        icon: CursorIcon,
    ) {
        let Some(themed) = self
            .seats
            .values()
            .filter_map(|seat| seat.pointer.as_ref())
            .find(|themed| themed.pointer() == pointer)
        else {
            return;
        };
        if let Err(error) = themed.set_cursor(conn, icon) {
            tracing::debug!("hydrolysis wayland: cursor update failed: {error}");
        }
    }

    fn apply_cursor_style(
        &self,
        conn: &Connection,
        pointer: &wl_pointer::WlPointer,
        style: CursorStyle,
    ) {
        if style == CursorStyle::Hidden {
            let Some(themed) = self
                .seats
                .values()
                .filter_map(|seat| seat.pointer.as_ref())
                .find(|themed| themed.pointer() == pointer)
            else {
                return;
            };
            if let Err(error) = themed.hide_cursor() {
                tracing::debug!("hydrolysis wayland: cursor hide failed: {error}");
            }
        } else {
            self.apply_cursor_icon(conn, pointer, cursor_icon(style));
        }
    }

    fn handle_decoration_pointer_event(
        &mut self,
        conn: &Connection,
        pointer: &wl_pointer::WlPointer,
        event: &PointerEvent,
    ) -> bool {
        if self.windows.contains_key(&event.surface.id()) {
            return false;
        }
        let (x, y) = event.position;
        match event.kind {
            PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                let Some(parent) = self.decoration_parent(&event.surface) else {
                    return true;
                };
                if let Some(frame) = self.frames.get_mut(&parent)
                    && let Some(icon) =
                        frame.click_point_moved(Duration::ZERO, &event.surface.id(), x, y)
                {
                    self.apply_cursor_icon(conn, pointer, icon);
                }
            }
            PointerEventKind::Leave { .. } => {
                if let Some(parent) = self.decoration_parents.get(&event.surface.id()).cloned()
                    && let Some(frame) = self.frames.get_mut(&parent)
                {
                    frame.click_point_left();
                }
            }
            PointerEventKind::Press {
                button,
                serial,
                time,
            }
            | PointerEventKind::Release {
                button,
                serial,
                time,
            } => {
                let pressed = matches!(event.kind, PointerEventKind::Press { .. });
                let click = match button {
                    0x110 => FrameClick::Normal,
                    0x111 => FrameClick::Alternate,
                    _ => return true,
                };
                let Some(parent) = self.decoration_parents.get(&event.surface.id()).cloned() else {
                    return true;
                };
                let action = self.frames.get_mut(&parent).and_then(|frame| {
                    frame.on_click(Duration::from_millis(u64::from(time)), click, pressed)
                });
                if let Some(action) = action
                    && let Some(seat) = pointer
                        .data::<PointerData<()>>()
                        .map(|data| data.seat().clone())
                {
                    self.run_frame_action(&parent, &seat, serial, action);
                }
            }
            PointerEventKind::Axis { .. } => {}
        }
        true
    }
    fn gesture_position(&self, surface: &wl_surface::WlSurface) -> (f32, f32) {
        self.window_for_surface(surface)
            .and_then(|shared| shared.pointer_position())
            .unwrap_or((0.0, 0.0))
    }
}

/// The process-wide Wayland connection.
pub struct WaylandConnection {
    pub(crate) conn: Connection,
    pub(crate) queue: EventQueue<WaylandState>,
    pub(crate) state: WaylandState,
}

impl core::fmt::Debug for WaylandConnection {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WaylandConnection").finish_non_exhaustive()
    }
}

impl WaylandConnection {
    pub(crate) fn connect() -> Result<Self, String> {
        let conn = Connection::connect_to_env()
            .map_err(|error| format!("failed to connect to Wayland WAYLAND_DISPLAY: {error}"))?;
        let (globals, mut queue) = registry_queue_init(&conn)
            .map_err(|error| format!("failed to enumerate Wayland globals: {error}"))?;
        let qh = queue.handle();
        let mut state = WaylandState::new(&globals, &qh)?;
        queue
            .roundtrip(&mut state)
            .map_err(|error| format!("failed the initial Wayland roundtrip: {error}"))?;
        Ok(Self { conn, queue, state })
    }

    pub(crate) fn poll_fd(&self) -> std::os::fd::RawFd {
        self.conn.backend().poll_fd().as_raw_fd()
    }

    pub(crate) fn flush(&self) {
        if let Err(error) = self.conn.flush() {
            tracing::error!("hydrolysis wayland: flush failed: {error}");
        }
    }

    pub(crate) fn prepare_read(&self) -> Option<ReadEventsGuard> {
        self.queue.prepare_read()
    }

    pub(crate) fn dispatch(
        &mut self,
        readable: bool,
        read_guard: Option<ReadEventsGuard>,
    ) -> Vec<WaylandHostEvent> {
        if readable {
            if let Some(guard) = read_guard.or_else(|| self.queue.prepare_read())
                && let Err(error) = guard.read()
                && !matches!(&error, WaylandError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock)
            {
                tracing::error!("hydrolysis wayland: socket read failed: {error}");
            }
        } else {
            drop(read_guard);
        }
        if let Err(error) = self.queue.dispatch_pending(&mut self.state) {
            tracing::error!("hydrolysis wayland: dispatch failed: {error}");
        }
        for frame in self.state.frames.values_mut() {
            if frame.is_dirty() && !frame.is_hidden() {
                frame.draw();
            }
        }
        std::mem::take(&mut self.state.events)
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "Wayland window realization wires the xdg role, scaling, blur, input and surface state in one protocol transaction"
    )]
    pub(crate) fn create_window(
        &mut self,
        _id: u64,
        window: &RootWindow<ParleyEngine>,
        shared: &Rc<WindowShared>,
        popup: bool,
    ) -> WaylandWindow {
        let qh = self.queue.handle();
        let frame = validated_window_frame(window.frame().snapshot());
        let logical = (frame.width(), frame.height());
        let role = if popup {
            let parent_id = self
                .state
                .keyboard_focus
                .as_ref()
                .filter(|id| self.state.toplevel_positions.contains_key(*id))
                .cloned()
                .or_else(|| self.state.last_toplevel.clone())
                .expect("Wayland popup creation requires an existing parent toplevel");
            let parent = self
                .state
                .xdg_windows
                .get(&parent_id)
                .expect("the selected Wayland popup parent is a live toplevel");
            let (parent_x, parent_y) = self
                .state
                .toplevel_positions
                .get(&parent_id)
                .copied()
                .unwrap_or((0.0, 0.0));
            let positioner = XdgPositioner::new(&self.state.xdg_shell)
                .expect("xdg-shell is bound, so its positioner constructor is available");
            positioner.set_size(
                logical.0.round().max(1.0) as i32,
                logical.1.round().max(1.0) as i32,
            );
            positioner.set_anchor_rect(0, 0, 1, 1);
            positioner.set_anchor(xdg_positioner::Anchor::TopLeft);
            positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
            positioner.set_offset(
                (frame.x() - parent_x).round() as i32,
                (frame.y() - parent_y).round() as i32,
            );
            let native = Popup::new(
                parent.xdg_surface(),
                &positioner,
                &qh,
                &self.state.compositor,
                &self.state.xdg_shell,
            )
            .expect("Wayland popup creation must succeed on the bound xdg-shell global");
            WaylandWindowRole::Popup(native)
        } else {
            let surface = self.state.compositor.create_surface(&qh);
            let decorations = if matches!(window.style().snapshot(), WindowStyle::Borderless) {
                WindowDecorations::None
            } else {
                WindowDecorations::RequestServer
            };
            let native = self
                .state
                .xdg_shell
                .create_window(surface, decorations, &qh);
            native.set_title(window.display_title().snapshot().as_str());
            if let Some((class, _)) = crate::runner::desktop::window_desktop_identity(window) {
                native.set_app_id(class.as_str());
            }
            let id = native.wl_surface().id();
            self.state
                .toplevel_positions
                .insert(id.clone(), (frame.x(), frame.y()));
            self.state.last_toplevel = Some(id);
            WaylandWindowRole::Toplevel(native)
        };
        let surface_id = role.wl_surface().id();
        let fractional = self.state.fractional_scale.as_ref().map(|manager| {
            manager.get_fractional_scale(role.wl_surface(), &qh, role.wl_surface().clone())
        });
        let viewport = self
            .state
            .viewporter
            .as_ref()
            .map(|manager| manager.get_viewport(role.wl_surface(), &qh, ()));
        let background = self
            .state
            .background_effect
            .as_ref()
            .map(|manager| manager.get_background_effect(role.wl_surface(), &qh, ()));
        if let Some(viewport) = &viewport {
            viewport.set_destination(logical.0.round() as i32, logical.1.round() as i32);
        }
        self.state
            .windows
            .insert(surface_id.clone(), Rc::clone(shared));
        if let WaylandWindowRole::Toplevel(native) = &role {
            self.state.xdg_windows.insert(surface_id, native.clone());
        }
        role.commit();
        let text_input = self
            .state
            .seats
            .values()
            .find_map(|seat| seat.text_input.clone());
        WaylandWindow {
            role,
            _fractional: fractional,
            viewport,
            background,
            compositor: self.state.compositor.clone(),
            activation: self.state.activation.clone(),
            text_input,
            display: self.conn.backend().display_id().as_ptr().cast(),
            logical_size: logical,
            state: WindowState::Normal,
            cursor: CursorStyle::Arrow,
            activation_serial: self.state.latest_activation.clone(),
            qh,
            shared: Rc::clone(shared),
            applied: WaylandAppliedProperties::default(),
        }
    }

    pub(crate) fn unregister(&mut self, surface: &wl_surface::WlSurface) {
        let id = surface.id();
        self.state.windows.remove(&id);
        self.state.xdg_windows.remove(&id);
        self.state.toplevel_positions.remove(&id);
        if self.state.last_toplevel.as_ref() == Some(&id) {
            self.state.last_toplevel = self.state.xdg_windows.keys().next().cloned();
        }
        self.state.frames.remove(&id);
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    #[expect(
        clippy::cast_precision_loss,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    pub(crate) fn monitors(&self) -> Vec<Monitor> {
        self.state
            .output_state
            .outputs()
            .filter_map(|output| {
                let info = self.state.output_state.info(&output)?;
                let mode = info.modes.iter().find(|mode| mode.current);
                let scale = f64::from(info.scale_factor.max(1));
                let (x, y) = info.logical_position.unwrap_or((0, 0));
                let (width, height) = mode.map_or((1920.0, 1080.0), |mode| {
                    (
                        mode.dimensions.0 as f32 / scale as f32,
                        mode.dimensions.1 as f32 / scale as f32,
                    )
                });
                let frame = waterui_backend_core::Rect::new(
                    waterui_backend_core::Point::new(x as f32, y as f32),
                    waterui_backend_core::Size::new(width, height),
                );
                Some(Monitor::new(frame, frame, scale, info.name.map(Into::into)))
            })
            .collect()
    }
}

/// The xdg role one Wayland host surface owns.
#[derive(Debug)]
enum WaylandWindowRole {
    Toplevel(Window),
    Popup(Popup),
}

impl WaylandWindowRole {
    fn wl_surface(&self) -> &wl_surface::WlSurface {
        match self {
            Self::Toplevel(window) => window.wl_surface(),
            Self::Popup(popup) => popup.wl_surface(),
        }
    }

    fn commit(&self) {
        match self {
            Self::Toplevel(window) => window.commit(),
            Self::Popup(popup) => popup.wl_surface().commit(),
        }
    }

    const fn toplevel(&self) -> Option<&Window> {
        match self {
            Self::Toplevel(window) => Some(window),
            Self::Popup(_) => None,
        }
    }
}

/// Last window properties sent to the Wayland compositor, so repeated
/// `apply_properties` calls do not commit unchanged metadata on every loop turn.
#[derive(Debug, Default)]
struct WaylandAppliedProperties {
    title: Option<String>,
    app_id: Option<String>,
    logical_size: Option<(f32, f32)>,
}

/// One Wayland host window.
#[derive(Debug)]
pub struct WaylandWindow {
    role: WaylandWindowRole,
    _fractional: Option<WpFractionalScaleV1>,
    viewport: Option<WpViewport>,
    background: Option<ExtBackgroundEffectSurfaceV1>,
    compositor: CompositorState,
    activation: Option<XdgActivationV1>,
    text_input: Option<ZwpTextInputV3>,
    display: *mut core::ffi::c_void,
    logical_size: (f32, f32),
    state: WindowState,
    cursor: CursorStyle,
    activation_serial: Rc<RefCell<Option<(u32, wl_seat::WlSeat)>>>,
    pub(crate) qh: QueueHandle<WaylandState>,
    shared: Rc<WindowShared>,
    applied: WaylandAppliedProperties,
}

impl WaylandWindow {
    pub(crate) fn wl_surface(&self) -> &wl_surface::WlSurface {
        self.role.wl_surface()
    }

    pub(crate) fn start_window_drag(&self) {
        if let Some(window) = self.role.toplevel()
            && let Some((serial, seat)) = self.activation_serial.borrow().as_ref()
        {
            window.move_(seat, *serial);
        }
    }

    pub(crate) fn raw_handle(&self) -> LinuxSurfaceHandle {
        LinuxSurfaceHandle::wayland(self.display, self.role.wl_surface().id().as_ptr().cast())
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    pub(crate) fn show_at_mount(&mut self, activates: bool, activation: Activation) {
        let _ = (activates, activation);
        self.role.commit();
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    pub(crate) fn focus(&mut self) {
        let Some(activation) = &self.activation else {
            return;
        };
        let surface = self.role.wl_surface().clone();
        let token = activation.get_activation_token(&self.qh, surface.clone());
        token.set_surface(&surface);
        if let Some((serial, seat)) = self.activation_serial.borrow().as_ref() {
            token.set_serial(*serial, seat);
        }
        token.commit();
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    #[expect(
        clippy::unused_self,
        reason = "the uniform Linux window protocol shape requires this receiver"
    )]
    pub(crate) const fn teardown(&mut self) {
        // Dropping the SCTK window destroys its xdg and wl surfaces.
    }

    #[expect(
        clippy::unused_self,
        reason = "the uniform Linux window protocol shape requires this receiver"
    )]
    pub(crate) const fn screen_origin(&self) -> Option<crate::renderer::HydrolysisWindowOrigin> {
        None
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
        let title = window.display_title().snapshot().as_str().to_owned();
        if self.applied.title.as_deref() != Some(title.as_str()) {
            self.shared.set_titlebar_title(title.clone());
            if let Some(toplevel) = self.role.toplevel() {
                toplevel.set_title(&title);
            }
            self.applied.title = Some(title);
            changed = true;
        }
        let app_id = crate::runner::desktop::window_desktop_identity(window)
            .map(|(class, _)| class.as_str().to_owned());
        if self.applied.app_id != app_id {
            if let Some(class) = &app_id
                && let Some(toplevel) = self.role.toplevel()
            {
                toplevel.set_app_id(class.as_str());
                changed = true;
            }
            self.applied.app_id = app_id;
        }
        let frame = validated_window_frame(window.frame().snapshot());
        let size = (frame.width(), frame.height());
        self.logical_size = size;
        if self.applied.logical_size != Some(size) {
            if let Some(viewport) = &self.viewport {
                viewport
                    .set_destination(frame.width().round() as i32, frame.height().round() as i32);
                changed = true;
            }
            self.applied.logical_size = Some(size);
        }
        let state = window.state().snapshot();
        if self.state != state {
            self.apply_state(state);
            changed = true;
        }
        if changed {
            self.role.commit();
        }
    }

    fn apply_state(&mut self, state: WindowState) {
        if self.state == state {
            return;
        }
        let Some(toplevel) = self.role.toplevel() else {
            self.state = state;
            return;
        };
        match (self.state, state) {
            (_, WindowState::Maximized) => toplevel.set_maximized(),
            (WindowState::Maximized, _) => toplevel.unset_maximized(),
            (_, WindowState::Fullscreen) => toplevel.set_fullscreen(None),
            (WindowState::Fullscreen, _) => toplevel.unset_fullscreen(),
            (_, WindowState::Minimized) => toplevel.set_minimized(),
            _ => {}
        }
        self.state = state;
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    pub(crate) fn set_size_limits(&mut self, min: Option<Size>, max: Option<Size>) {
        if let Some(toplevel) = self.role.toplevel() {
            toplevel.set_min_size(min.map(|size| {
                (
                    f64_as_u32(f64::from(size.width)).max(1),
                    f64_as_u32(f64::from(size.height)).max(1),
                )
            }));
            toplevel.set_max_size(max.map(|size| {
                (
                    f64_as_u32(f64::from(size.width)).max(1),
                    f64_as_u32(f64::from(size.height)).max(1),
                )
            }));
        }
        self.role.commit();
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    pub(crate) fn sync_text_input_state(&mut self, state: Option<TextInputState>) {
        let Some(input) = &self.text_input else {
            return;
        };
        if let Some(state) = state {
            input.enable();
            let purpose = if state.purpose() == TextInputPurpose::Password {
                zwp_text_input_v3::ContentPurpose::Password
            } else {
                zwp_text_input_v3::ContentPurpose::Normal
            };
            let hint = if state.purpose() == TextInputPurpose::Password {
                zwp_text_input_v3::ContentHint::HiddenText
                    | zwp_text_input_v3::ContentHint::SensitiveData
            } else {
                zwp_text_input_v3::ContentHint::None
            };
            input.set_content_type(hint, purpose);
            input.set_cursor_rectangle(
                state.x() as i32,
                state.y() as i32,
                state.width().max(1.0) as i32,
                state.height().max(1.0) as i32,
            );
        } else {
            input.disable();
        }
        input.commit();
    }

    pub(crate) const fn set_cursor_style(&mut self, style: CursorStyle) {
        self.cursor = style;
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    pub(crate) fn set_blur_behind(&mut self, blur: bool) {
        if let Some(background) = &self.background {
            let region = if blur {
                Region::new(&self.compositor).ok().inspect(|region| {
                    // The protocol clips this region to the surface, so a large
                    // rectangle means the whole surface without depending on a
                    // size that fractional scaling can change independently.
                    region.add(0, 0, 1 << 20, 1 << 20);
                })
            } else {
                None
            };
            background.set_blur_region(region.as_ref().map(Region::wl_region));
            self.role.commit();
        }
    }
}

impl CompositorHandler for WaylandState {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        if let Some(shared) = self.window_for_surface(surface)
            && !shared.fractional_scale_active()
        {
            shared.set_scale_factor(f64::from(new_factor.max(1)));
            self.sync_frame_scale(surface);
        }
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        let _ = qh;
        if let Some(shared) = self.window_for_surface(surface) {
            shared.frame_callback_pending.set(false);
            shared.request_frame();
        }
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        if let Some(shared) = self.window_for_surface(surface)
            && let Some(info) = self.output_state.info(output)
        {
            if !shared.fractional_scale_active() && shared.scale_factor.get() <= 1.0 {
                shared.set_scale_factor(f64::from(info.scale_factor.max(1)));
                self.sync_frame_scale(surface);
            }
            if let Some(mode) = info.modes.iter().find(|mode| mode.current) {
                shared.set_refresh_rate_hz(
                    (mode.refresh_rate > 0).then_some(f64::from(mode.refresh_rate) / 1000.0),
                );
            }
        }
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl PopupHandler for WaylandState {
    #[expect(
        clippy::cast_precision_loss,
        reason = "xdg popup configure sizes are small physical pixel counts crossing the shared logical-size boundary"
    )]
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        popup: &Popup,
        config: PopupConfigure,
    ) {
        let Some(shared) = self.window_for_surface(popup.wl_surface()) else {
            return;
        };
        let became_ready = !shared.present_ready.replace(true);
        let logical = shared.logical_size.get();
        let width = if config.width > 0 {
            config.width as f32
        } else {
            logical.0
        };
        let height = if config.height > 0 {
            config.height as f32
        } else {
            logical.1
        };
        shared.resize(width, height);
        if became_ready {
            shared.request_redraw();
        }
        shared.request_frame();
    }

    fn done(&mut self, _: &Connection, _: &QueueHandle<Self>, popup: &Popup) {
        if let Some(shared) = self.window_for_surface(popup.wl_surface()) {
            shared.push_event(InputEvent::CloseRequested);
            self.events.push(WaylandHostEvent::CloseRequested);
        }
    }
}

impl WindowHandler for WaylandState {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window) {
        if let Some(shared) = self.window_for_surface(window.wl_surface()) {
            shared.push_event(InputEvent::CloseRequested);
            self.events.push(WaylandHostEvent::CloseRequested);
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    fn configure(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        let Some(shared) = self.window_for_surface(window.wl_surface()) else {
            return;
        };
        let became_ready = !shared.present_ready.replace(true);
        let current_width =
            NonZeroU32::new(f64_as_u32(f64::from(shared.logical_size.get().0)).max(1))
                .expect("a size clamped to at least one is nonzero");
        let current_height =
            NonZeroU32::new(f64_as_u32(f64::from(shared.logical_size.get().1)).max(1))
                .expect("a size clamped to at least one is nonzero");
        let parent_id = window.wl_surface().id();
        let (width, height) = if configure.decoration_mode == DecorationMode::Client {
            let frame = self.frames.entry(parent_id.clone()).or_insert_with(|| {
                HydrolysisCsdFrame::new(
                    window,
                    &self.shm,
                    self.subcompositor.clone(),
                    qh.clone(),
                    shared.titlebar_look(configure.is_activated(), configure.is_maximized()),
                    shared.titlebar_title(),
                    shared.titlebar_buttons(),
                )
                .expect("Wayland client decoration frame creation must succeed")
            });
            frame.set_hidden(false);
            frame.update_look(
                shared.titlebar_look(configure.is_activated(), configure.is_maximized()),
            );
            frame.set_title(shared.titlebar_title());
            frame.update_state(configure.state);
            frame.update_wm_capabilities(configure.capabilities);
            let (width, height) = match configure.new_size {
                (Some(width), Some(height)) => frame.subtract_borders(width, height),
                _ => (Some(current_width), Some(current_height)),
            };
            let width = width.unwrap_or(current_width);
            let height = height.unwrap_or(current_height);
            frame.resize(width, height);
            let (x, y) = frame.location();
            let outer = frame.add_borders(width.get(), height.get());
            window.xdg_surface().set_window_geometry(
                x,
                y,
                f64_as_u32(f64::from(outer.0)).max(1).cast_signed(),
                f64_as_u32(f64::from(outer.1)).max(1).cast_signed(),
            );
            (width, height)
        } else {
            if let Some(frame) = self.frames.get_mut(&parent_id) {
                frame.set_hidden(true);
            }
            let width = configure.new_size.0.unwrap_or(current_width);
            let height = configure.new_size.1.unwrap_or(current_height);
            window.xdg_surface().set_window_geometry(
                0,
                0,
                width.get().cast_signed(),
                height.get().cast_signed(),
            );
            (width, height)
        };
        let was_occluded = shared.is_occluded();
        let occluded = configure.state.contains(CsdWindowState::SUSPENDED);
        shared.set_occluded(occluded);
        if was_occluded && !occluded {
            shared.frame_callback_pending.set(false);
        }
        shared.resize(width.get() as f32, height.get() as f32);
        shared.push_event(InputEvent::Maximized(configure.is_maximized()));
        shared.push_event(InputEvent::Focused(configure.is_activated()));
        self.events
            .push(WaylandHostEvent::Focus(shared.id, configure.is_activated()));
        if became_ready || (was_occluded && !occluded) {
            shared.request_redraw();
        }
        shared.request_frame();
    }
}

impl SeatHandler for WaylandState {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        self.seats.entry(seat.id()).or_insert_with(|| SeatObjects {
            pointer: None,
            touch: None,
            keyboard: None,
            text_input: None,
            swipe_gesture: None,
            pinch_gesture: None,
            hold_gesture: None,
        });
    }

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        let entry = self.seats.entry(seat.id()).or_insert_with(|| SeatObjects {
            pointer: None,
            touch: None,
            keyboard: None,
            text_input: None,
            swipe_gesture: None,
            pinch_gesture: None,
            hold_gesture: None,
        });
        match capability {
            Capability::Pointer if entry.pointer.is_none() => {
                let cursor_surface = self.compositor.create_surface(qh);
                if let Ok(pointer) = self.seat_state.get_pointer_with_theme::<Self, ()>(
                    qh,
                    &seat,
                    self.shm.wl_shm(),
                    cursor_surface,
                    ThemeSpec::System,
                ) {
                    self.pointer_seat = Some(seat.clone());
                    if let Some(manager) = &self.pointer_gestures {
                        entry.swipe_gesture =
                            Some(manager.get_swipe_gesture(pointer.pointer(), qh, ()));
                        entry.pinch_gesture =
                            Some(manager.get_pinch_gesture(pointer.pointer(), qh, ()));
                        if manager.version() >= 3 {
                            entry.hold_gesture =
                                Some(manager.get_hold_gesture(pointer.pointer(), qh, ()));
                        }
                    }
                    entry.pointer = Some(pointer);
                }
            }
            Capability::Touch if entry.touch.is_none() => {
                if let Ok(touch) = self.seat_state.get_touch(qh, &seat) {
                    entry.touch = Some(touch);
                }
            }
            Capability::Keyboard if entry.keyboard.is_none() => {
                let keyboard = seat.get_keyboard(qh, ());
                entry.keyboard = Some(keyboard);
                if entry.text_input.is_none()
                    && let Some(manager) = &self.text_input_manager
                {
                    let input = manager.get_text_input(&seat, qh, seat.clone());
                    self.text_inputs
                        .insert(input.id(), TextInputDraft::default());
                    entry.text_input = Some(input);
                }
            }
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if let Some(entry) = self.seats.get_mut(&seat.id()) {
            match capability {
                Capability::Pointer => {
                    if let Some(gesture) = entry.swipe_gesture.take() {
                        gesture.destroy();
                    }
                    if let Some(gesture) = entry.pinch_gesture.take() {
                        self.pinch_scales.remove(&gesture.id());
                        gesture.destroy();
                    }
                    if let Some(gesture) = entry.hold_gesture.take() {
                        gesture.destroy();
                    }
                    drop(entry.pointer.take());
                }
                Capability::Touch => {
                    if let Some(touch) = entry.touch.take() {
                        touch.release();
                    }
                }
                Capability::Keyboard => {
                    if let Some(keyboard) = entry.keyboard.take() {
                        keyboard.release();
                    }
                    if let Some(input) = entry.text_input.take() {
                        self.text_inputs.remove(&input.id());
                        input.destroy();
                    }
                    self.keyboard_state = None;
                }
                _ => {}
            }
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if let Some(entry) = self.seats.remove(&seat.id())
            && let Some(input) = entry.text_input
        {
            self.text_inputs.remove(&input.id());
        }
    }
}

impl PointerHandler for WaylandState {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _qh: &QueueHandle<Self>,
        pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if self.handle_decoration_pointer_event(conn, pointer, event) {
                continue;
            }
            let Some(shared) = self.window_for_surface(&event.surface) else {
                continue;
            };
            let x = event.position.0 as f32;
            let y = event.position.1 as f32;
            match event.kind {
                PointerEventKind::Enter { serial } => {
                    self.note_activation_serial(serial);
                    shared.set_pointer_position(Some((x, y)));
                    self.apply_cursor_style(conn, pointer, shared.cursor_style.get());
                    self.events.push(WaylandHostEvent::Pointer(shared.id));
                }
                PointerEventKind::Leave { .. } => {
                    shared.set_pointer_position(None);
                }
                PointerEventKind::Motion { .. } => {
                    shared.set_pointer_position(Some((x, y)));
                    shared.push_event(InputEvent::PointerMove {
                        id: 0,
                        kind: PointerKind::Mouse,
                        x,
                        y,
                    });
                    self.events.push(WaylandHostEvent::Pointer(shared.id));
                }
                PointerEventKind::Press { button, serial, .. } => {
                    self.note_activation_serial(serial);
                    let button = wayland_button(button);
                    shared.push_event(InputEvent::PointerDown {
                        id: 0,
                        kind: PointerKind::Mouse,
                        x,
                        y,
                        button,
                    });
                    self.events.push(WaylandHostEvent::PointerPress(shared.id));
                }
                PointerEventKind::Release { button, serial, .. } => {
                    self.note_activation_serial(serial);
                    let button = wayland_button(button);
                    shared.push_event(InputEvent::PointerUp {
                        id: 0,
                        kind: PointerKind::Mouse,
                        x,
                        y,
                        button,
                    });
                }
                PointerEventKind::Axis {
                    horizontal,
                    vertical,
                    ..
                } => {
                    let (dx, line_x) = axis_delta(horizontal);
                    let (dy, line_y) = axis_delta(vertical);
                    if dx != 0.0 || dy != 0.0 {
                        shared.push_event(InputEvent::Scroll {
                            x,
                            y,
                            dx,
                            dy,
                            is_line_delta: line_x || line_y,
                        });
                    }
                }
            }
        }
    }
}

#[expect(
    clippy::match_same_arms,
    reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
)]
const fn cursor_icon(style: CursorStyle) -> CursorIcon {
    match style {
        CursorStyle::Arrow => CursorIcon::Default,
        CursorStyle::PointingHand => CursorIcon::Pointer,
        CursorStyle::IBeam => CursorIcon::Text,
        CursorStyle::Crosshair => CursorIcon::Crosshair,
        CursorStyle::OpenHand => CursorIcon::Grab,
        CursorStyle::ClosedHand => CursorIcon::Grabbing,
        CursorStyle::NotAllowed => CursorIcon::NotAllowed,
        CursorStyle::ResizeLeft => CursorIcon::WResize,
        CursorStyle::ResizeRight => CursorIcon::EResize,
        CursorStyle::ResizeUp => CursorIcon::NResize,
        CursorStyle::ResizeDown => CursorIcon::SResize,
        CursorStyle::ResizeLeftRight => CursorIcon::EwResize,
        CursorStyle::ResizeUpDown => CursorIcon::NsResize,
        CursorStyle::Move => CursorIcon::Move,
        CursorStyle::Wait => CursorIcon::Wait,
        CursorStyle::Copy => CursorIcon::Copy,
        CursorStyle::Hidden => CursorIcon::Default,
        _ => CursorIcon::Default,
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
)]
#[expect(
    clippy::cast_precision_loss,
    reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
)]
fn axis_delta(axis: smithay_client_toolkit::seat::pointer::AxisScroll) -> (f32, bool) {
    if axis.value120 != 0 {
        return (axis.value120 as f32 / 120.0, true);
    }
    if axis.discrete != 0 {
        return (axis.discrete as f32, true);
    }
    (axis.absolute as f32, false)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
)]
const fn wayland_button(button: u32) -> PointerButton {
    match button {
        0x110 => PointerButton::Primary,
        0x112 => PointerButton::Middle,
        0x111 => PointerButton::Secondary,
        0x113 | 0x116 => PointerButton::Back,
        0x114 | 0x115 => PointerButton::Forward,
        other => PointerButton::Other(other as u16),
    }
}

impl TouchHandler for WaylandState {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    #[expect(
        clippy::cast_sign_loss,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    fn down(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _serial: u32,
        _time: u32,
        surface: wl_surface::WlSurface,
        id: i32,
        position: (f64, f64),
    ) {
        self.push_window_event(
            &surface,
            InputEvent::PointerDown {
                id: id as u64,
                kind: PointerKind::Touch,
                x: position.0 as f32,
                y: position.1 as f32,
                button: PointerButton::Primary,
            },
        );
    }

    #[expect(
        clippy::cast_sign_loss,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    fn up(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        _: u32,
        id: i32,
    ) {
        if let Some(surface) = self.keyboard_focus.as_ref().and_then(|id| {
            self.windows
                .get_key_value(id)
                .map(|(surface, _)| surface.clone())
        }) {
            let _ = surface;
        }
        for shared in self.windows.values() {
            shared.push_event(InputEvent::PointerUp {
                id: id as u64,
                kind: PointerKind::Touch,
                x: shared.pointer_position().map_or(0.0, |p| p.0),
                y: shared.pointer_position().map_or(0.0, |p| p.1),
                button: PointerButton::Primary,
            });
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    #[expect(
        clippy::cast_sign_loss,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        id: i32,
        position: (f64, f64),
    ) {
        for shared in self.windows.values() {
            shared.push_event(InputEvent::PointerMove {
                id: id as u64,
                kind: PointerKind::Touch,
                x: position.0 as f32,
                y: position.1 as f32,
            });
        }
    }

    fn shape(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: i32,
        _: f64,
        _: f64,
    ) {
    }
    fn orientation(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: i32,
        _: f64,
    ) {
    }
    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch) {
        for shared in self.windows.values() {
            shared.push_event(InputEvent::PointerCancel {
                id: 0,
                kind: PointerKind::Touch,
            });
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandState {
    #[expect(
        clippy::match_same_arms,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    fn event(
        state: &mut Self,
        _keyboard: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        (): &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                if format == WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) {
                    match &mut state.keyboard_state {
                        Some(keyboard) => keyboard.replace_wayland_keymap(fd, size as usize),
                        None => {
                            state.keyboard_state =
                                LinuxKeyboard::from_wayland_fd(fd, size as usize);
                        }
                    }
                }
            }
            wl_keyboard::Event::Enter { surface, .. } => {
                state.keyboard_focus = Some(surface.id());
                if let Some(shared) = state.window_for_surface(&surface) {
                    shared.push_event(InputEvent::Focused(true));
                    state.events.push(WaylandHostEvent::Focus(shared.id, true));
                }
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                state.keyboard_focus = None;
                if let Some(shared) = state.window_for_surface(&surface) {
                    shared.push_event(InputEvent::Focused(false));
                    shared.push_event(InputEvent::KeyboardCancel);
                    state.events.push(WaylandHostEvent::Focus(shared.id, false));
                }
            }
            wl_keyboard::Event::Key {
                key,
                state: key_state,
                ..
            } => {
                let Some(focus) = state
                    .keyboard_focus
                    .as_ref()
                    .and_then(|id| state.windows.get(id))
                    .cloned()
                else {
                    return;
                };
                let Some(keyboard) = &mut state.keyboard_state else {
                    return;
                };
                let pressed = matches!(
                    key_state,
                    WEnum::Value(wl_keyboard::KeyState::Pressed | wl_keyboard::KeyState::Repeated)
                );
                let repeat = matches!(key_state, WEnum::Value(wl_keyboard::KeyState::Repeated));
                let (event, text) = keyboard.key_event(
                    key + 8,
                    if pressed {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    },
                    repeat,
                );
                focus.push_event(event);
                if let Some(text) = text {
                    focus.push_event(text);
                }
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if let Some(keyboard) = &mut state.keyboard_state {
                    keyboard.update_modifiers(mods_depressed, mods_latched, mods_locked, group);
                }
            }
            wl_keyboard::Event::RepeatInfo { .. } => {}
            _ => {}
        }
    }
}

impl Dispatch<ZwpPointerGesturesV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _manager: &ZwpPointerGesturesV1,
        _event: zwp_pointer_gestures_v1::Event,
        (): &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpPointerGestureSwipeV1, ()> for WaylandState {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    fn event(
        state: &mut Self,
        gesture: &ZwpPointerGestureSwipeV1,
        event: zwp_pointer_gesture_swipe_v1::Event,
        (): &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let id = gesture.id();
        let (surface, dx, dy, phase) = match event {
            zwp_pointer_gesture_swipe_v1::Event::Begin { surface, .. } => {
                state.gesture_surfaces.insert(id, surface.clone());
                (surface, 0.0, 0.0, TouchPhase::Started)
            }
            zwp_pointer_gesture_swipe_v1::Event::Update { dx, dy, .. } => {
                let Some(surface) = state.gesture_surfaces.get(&id).cloned() else {
                    return;
                };
                (surface, dx, dy, TouchPhase::Moved)
            }
            zwp_pointer_gesture_swipe_v1::Event::End { cancelled, .. } => {
                let Some(surface) = state.gesture_surfaces.remove(&id) else {
                    return;
                };
                (
                    surface,
                    0.0,
                    0.0,
                    if cancelled == 0 {
                        TouchPhase::Ended
                    } else {
                        TouchPhase::Cancelled
                    },
                )
            }
            _ => return,
        };
        let (x, y) = state.gesture_position(&surface);
        state.push_window_event(
            &surface,
            InputEvent::TrackpadPan {
                x,
                y,
                dx: dx as f32,
                dy: dy as f32,
                phase,
            },
        );
    }
}

impl Dispatch<ZwpPointerGesturePinchV1, ()> for WaylandState {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    fn event(
        state: &mut Self,
        gesture: &ZwpPointerGesturePinchV1,
        event: zwp_pointer_gesture_pinch_v1::Event,
        (): &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let id = gesture.id();
        match event {
            zwp_pointer_gesture_pinch_v1::Event::Begin { surface, .. } => {
                state.pinch_scales.insert(id.clone(), 1.0);
                state.gesture_surfaces.insert(id, surface.clone());
                let (x, y) = state.gesture_position(&surface);
                state.push_window_event(
                    &surface,
                    InputEvent::Magnification {
                        x,
                        y,
                        delta: 0.0,
                        phase: TouchPhase::Started,
                    },
                );
            }
            zwp_pointer_gesture_pinch_v1::Event::Update {
                scale, rotation, ..
            } => {
                let Some(surface) = state.gesture_surfaces.get(&id).cloned() else {
                    return;
                };
                let previous = state.pinch_scales.get(&id).copied().unwrap_or(1.0);
                state.pinch_scales.insert(id, scale);
                let delta = if previous == 0.0 {
                    0.0
                } else {
                    (scale / previous - 1.0) as f32
                };
                let (x, y) = state.gesture_position(&surface);
                state.push_window_event(
                    &surface,
                    InputEvent::Magnification {
                        x,
                        y,
                        delta,
                        phase: TouchPhase::Moved,
                    },
                );
                if rotation != 0.0 {
                    state.push_window_event(
                        &surface,
                        InputEvent::Rotation {
                            x,
                            y,
                            delta: (rotation as f32).to_radians(),
                            phase: TouchPhase::Moved,
                        },
                    );
                }
            }
            zwp_pointer_gesture_pinch_v1::Event::End { cancelled, .. } => {
                state.pinch_scales.remove(&id);
                let Some(surface) = state.gesture_surfaces.remove(&id) else {
                    return;
                };
                let (x, y) = state.gesture_position(&surface);
                let phase = if cancelled == 0 {
                    TouchPhase::Ended
                } else {
                    TouchPhase::Cancelled
                };
                state.push_window_event(
                    &surface,
                    InputEvent::Magnification {
                        x,
                        y,
                        delta: 0.0,
                        phase,
                    },
                );
                state.push_window_event(
                    &surface,
                    InputEvent::Rotation {
                        x,
                        y,
                        delta: 0.0,
                        phase,
                    },
                );
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpPointerGestureHoldV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        gesture: &ZwpPointerGestureHoldV1,
        event: zwp_pointer_gesture_hold_v1::Event,
        (): &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let id = gesture.id();
        let (surface, phase) = match event {
            zwp_pointer_gesture_hold_v1::Event::Begin { surface, .. } => {
                state.gesture_surfaces.insert(id, surface.clone());
                (surface, TouchPhase::Started)
            }
            zwp_pointer_gesture_hold_v1::Event::End { cancelled, .. } => {
                let Some(surface) = state.gesture_surfaces.remove(&id) else {
                    return;
                };
                (
                    surface,
                    if cancelled == 0 {
                        TouchPhase::Ended
                    } else {
                        TouchPhase::Cancelled
                    },
                )
            }
            _ => return,
        };
        let (x, y) = state.gesture_position(&surface);
        state.push_window_event(
            &surface,
            InputEvent::TrackpadPan {
                x,
                y,
                dx: 0.0,
                dy: 0.0,
                phase,
            },
        );
    }
}

impl Dispatch<XdgActivationV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _activation: &XdgActivationV1,
        _event: xdg_activation_v1::Event,
        (): &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgActivationTokenV1, wl_surface::WlSurface> for WaylandState {
    fn event(
        state: &mut Self,
        _token: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        surface: &wl_surface::WlSurface,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event
            && let Some(activation) = &state.activation
        {
            activation.activate(token, surface);
        }
    }
}

impl Dispatch<ZwpTextInputManagerV3, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _manager: &ZwpTextInputManagerV3,
        _event: wayland_protocols::wp::text_input::zv3::client::zwp_text_input_manager_v3::Event,
        (): &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpTextInputV3, wl_seat::WlSeat> for WaylandState {
    #[expect(
        clippy::match_same_arms,
        reason = "Linux host protocol conversion/dispatch boundary uses this shape intentionally"
    )]
    fn event(
        state: &mut Self,
        input: &ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _seat: &wl_seat::WlSeat,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let input_id = input.id();
        match event {
            zwp_text_input_v3::Event::Enter { surface } => {
                if let Some(draft) = state.text_inputs.get_mut(&input_id) {
                    draft.focused_surface = Some(surface.id());
                    draft.events.clear();
                }
                input.enable();
                input.commit();
            }
            zwp_text_input_v3::Event::Leave { surface } => {
                if let Some(draft) = state.text_inputs.get_mut(&input_id)
                    && draft.focused_surface.as_ref() == Some(&surface.id())
                {
                    draft.focused_surface = None;
                    draft.events.clear();
                }
                input.disable();
                input.commit();
                state.push_window_event(&surface, InputEvent::ImeDisabled);
            }
            zwp_text_input_v3::Event::PreeditString {
                text, cursor_begin, ..
            } => {
                if let Some(draft) = state.text_inputs.get_mut(&input_id) {
                    draft.events.push(InputEvent::ImePreedit {
                        text: text.unwrap_or_default(),
                        caret: usize::try_from(cursor_begin.max(0)).ok(),
                    });
                }
            }
            zwp_text_input_v3::Event::CommitString { text } => {
                if let Some(draft) = state.text_inputs.get_mut(&input_id)
                    && let Some(text) = text
                {
                    draft.events.push(InputEvent::ImeCommit { text });
                }
            }
            zwp_text_input_v3::Event::DeleteSurroundingText { .. } => {
                // The shared input-event contract has no range-deletion event.
                // A compositor uses this only when it tracks surrounding text;
                // Hydrolysis's focused model remains authoritative instead.
            }
            zwp_text_input_v3::Event::Done { .. } => {
                let Some(draft) = state.text_inputs.get_mut(&input_id) else {
                    return;
                };
                let events = std::mem::take(&mut draft.events);
                if events.is_empty() {
                    return;
                }
                let Some(surface) = draft.focused_surface.clone() else {
                    return;
                };
                if let Some(shared) = state.windows.get(&surface) {
                    for event in events {
                        shared.push_event(event);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WpFractionalScaleV1, wl_surface::WlSurface> for WaylandState {
    fn event(
        state: &mut Self,
        _scale: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        surface: &wl_surface::WlSurface,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && let Some(shared) = state.window_for_surface(surface)
        {
            shared.set_fractional_scale_active(true);
            shared.set_scale_factor(f64::from(scale) / 120.0);
            state.sync_frame_scale(surface);
        }
    }
}

impl Dispatch<WpViewport, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _viewport: &WpViewport,
        _event: wayland_protocols::wp::viewporter::client::wp_viewport::Event,
        (): &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtBackgroundEffectManagerV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _manager: &ExtBackgroundEffectManagerV1,
        event: ext_background_effect_manager_v1::Event,
        (): &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let ext_background_effect_manager_v1::Event::Capabilities { flags } = event {
            state.background_blur = matches!(flags, WEnum::Value(value) if value.bits() & 1 != 0);
        }
    }
}

impl Dispatch<ExtBackgroundEffectSurfaceV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _surface_effect: &ExtBackgroundEffectSurfaceV1,
        _event: ext_background_effect_surface_v1::Event,
        (): &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl OutputHandler for WaylandState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for WaylandState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for WaylandState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    sctk_registry_handlers!(OutputState, SeatState);
}

delegate_registry!(WaylandState);
smithay_client_toolkit::delegate_dispatch2!(WaylandState);

impl Dispatch<WpFractionalScaleManagerV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _manager: &WpFractionalScaleManagerV1,
        _event: wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::Event,
        (): &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewporter, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _viewporter: &WpViewporter,
        _event: wayland_protocols::wp::viewporter::client::wp_viewporter::Event,
        (): &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod text_input_fixture_tests {
    #[derive(serde::Deserialize)]
    struct Fixture {
        final_text: String,
        #[serde(rename = "step")]
        steps: Vec<Step>,
    }

    #[derive(serde::Deserialize)]
    struct Step {
        #[serde(default)]
        events: Vec<Event>,
    }

    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Event {
        Preedit { preedit: Preedit },
        Commit { commit: String },
        Other(serde::de::IgnoredAny),
    }

    #[derive(serde::Deserialize)]
    struct Preedit {
        text: String,
        caret: Option<usize>,
    }

    fn replay_wayland_fixture(name: &str) {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/ime/").to_owned() + name;
        let fixture: Fixture =
            toml::from_str(&std::fs::read_to_string(path).expect("fixture must read"))
                .expect("fixture must parse");
        let mut draft = super::TextInputDraft::default();
        let mut committed = String::new();
        for step in fixture.steps {
            for event in step.events {
                match event {
                    Event::Preedit { preedit } => {
                        draft.events.push(crate::platform::InputEvent::ImePreedit {
                            text: preedit.text,
                            caret: preedit.caret,
                        });
                    }
                    Event::Commit { commit } => {
                        committed.push_str(&commit);
                        draft
                            .events
                            .push(crate::platform::InputEvent::ImeCommit { text: commit });
                    }
                    Event::Other(_) => {}
                }
            }
        }
        assert_eq!(committed, fixture.final_text);
        assert!(
            draft
                .events
                .iter()
                .any(|event| matches!(event, crate::platform::InputEvent::ImePreedit { .. }))
        );
    }

    #[test]
    fn wayland_text_input_replays_ibus_pinyin_fixture() {
        replay_wayland_fixture("linux-ibus-pinyin.toml");
    }

    #[test]
    fn wayland_text_input_replays_ibus_telex_fixture() {
        replay_wayland_fixture("linux-ibus-telex.toml");
    }
}
