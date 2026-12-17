//! The platform-window half shared by the Wayland and X11 protocol hosts.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use hydrolysis_style::theme::{ResolvedTitlebarLook, TitlebarButtons, TitlebarSpec};
use waterui_backend_core::window::Activation;
use waterui_core::Environment;
use waterui_frame_rate::FrameRate;
use waterui_interaction::cursor::CursorStyle;

#[cfg(feature = "accessibility")]
use super::accessibility::LinuxAccessibility;
use super::{wayland::WaylandWindow, x11::X11Window};
use crate::num_cast::{f32_as_u32, f64_as_u32};
use crate::platform::{
    InputConventions, InputEvent, LinuxPresentation, PaintedWindow, PlatformWindow, ScrollPlatform,
    TextInputState, TouchScrollConfig,
};
use crate::runner::host_executor::{EventFdWake, HostWake as _, UiThreadPoster, redraw_wake};
use crate::runner::window::{FrameOutcome, FrameTransaction};
use crate::time::Instant;

/// Coalescing main-loop frame queue shared by every window and by
/// thread-safe producer wakes.
#[derive(Clone, Debug)]
pub struct FrameQueue {
    ids: Arc<Mutex<VecDeque<u64>>>,
    wake: Arc<EventFdWake>,
}

impl FrameQueue {
    pub(crate) fn new(wake: Arc<EventFdWake>) -> Self {
        Self {
            ids: Arc::new(Mutex::new(VecDeque::new())),
            wake,
        }
    }

    pub(crate) fn push(&self, id: u64) {
        let mut ids = self.ids.lock().expect("frame queue poisoned");
        if !ids.contains(&id) {
            ids.push_back(id);
            drop(ids);
            self.wake.wake();
        }
    }

    pub(crate) fn drain(&self) -> Vec<u64> {
        self.ids
            .lock()
            .expect("frame queue poisoned")
            .drain(..)
            .collect()
    }
}

type TitlebarThemeState = (
    Rc<dyn crate::theme::WidgetTheme>,
    Environment,
    String,
    TitlebarButtons,
);

/// Interior state shared by a platform window, protocol events and the
/// window's frame transaction.
pub struct WindowShared {
    pub(crate) id: u64,
    transaction: FrameTransaction,
    redraw_pending: Arc<AtomicBool>,
    events: RefCell<Vec<InputEvent>>,
    frame_queue: FrameQueue,
    queue_pending: Cell<bool>,
    pub(crate) logical_size: Cell<(f32, f32)>,
    physical_size: Cell<(u32, u32)>,
    pending_surface_size: Cell<Option<(u32, u32)>>,
    pub(crate) scale_factor: Cell<f64>,
    fractional_scale_active: Cell<bool>,
    refresh_rate_hz: Cell<Option<f64>>,
    occluded: Cell<bool>,
    pointer_position: Cell<Option<(f32, f32)>>,
    pub(crate) cursor_style: Cell<CursorStyle>,
    pub(crate) wants_next_frame: Cell<bool>,
    pub(crate) deadline: Cell<Option<Instant>>,
    pub(crate) frame_rate_vote: Cell<Option<FrameRate>>,
    pub(crate) last_frame: Cell<Option<Instant>>,
    pub(crate) present_ready: Cell<bool>,
    pub(crate) frame_callback_pending: Cell<bool>,
    titlebar_theme: RefCell<Option<TitlebarThemeState>>,
}

impl core::fmt::Debug for WindowShared {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WindowShared")
            .field("id", &self.id)
            .field("logical_size", &self.logical_size)
            .field("scale_factor", &self.scale_factor)
            .finish_non_exhaustive()
    }
}

impl WindowShared {
    pub(crate) fn new(
        id: u64,
        frame_queue: FrameQueue,
        logical_size: (f32, f32),
        scale: f64,
    ) -> Rc<Self> {
        let physical_size = (
            f64_as_u32(f64::from(logical_size.0) * scale).max(1),
            f64_as_u32(f64::from(logical_size.1) * scale).max(1),
        );
        let transaction = FrameTransaction::default();
        transaction.sync_occlusion(false);
        Rc::new(Self {
            id,
            transaction,
            redraw_pending: Arc::new(AtomicBool::new(false)),
            events: RefCell::new(Vec::new()),
            frame_queue,
            queue_pending: Cell::new(false),
            logical_size: Cell::new(logical_size),
            physical_size: Cell::new(physical_size),
            pending_surface_size: Cell::new(Some(physical_size)),
            scale_factor: Cell::new(scale),
            fractional_scale_active: Cell::new(false),
            refresh_rate_hz: Cell::new(None),
            occluded: Cell::new(false),
            pointer_position: Cell::new(None),
            cursor_style: Cell::new(CursorStyle::Arrow),
            wants_next_frame: Cell::new(false),
            deadline: Cell::new(None),
            frame_rate_vote: Cell::new(None),
            last_frame: Cell::new(None),
            present_ready: Cell::new(false),
            frame_callback_pending: Cell::new(false),
            titlebar_theme: RefCell::new(None),
        })
    }

    pub(in crate::runner) const fn transaction(&self) -> &FrameTransaction {
        &self.transaction
    }

    pub(crate) fn install_titlebar_theme(
        &self,
        theme: Rc<dyn crate::theme::WidgetTheme>,
        env: Environment,
        title: String,
        buttons: TitlebarButtons,
    ) {
        *self.titlebar_theme.borrow_mut() = Some((theme, env, title, buttons));
    }

    pub(crate) fn set_titlebar_title(&self, title: String) {
        if let Some((_, _, stored, _)) = self.titlebar_theme.borrow_mut().as_mut() {
            *stored = title;
        }
    }

    pub(crate) fn titlebar_look(&self, active: bool, maximized: bool) -> ResolvedTitlebarLook {
        let borrowed = self.titlebar_theme.borrow();
        let (theme, env, title, buttons) = borrowed
            .as_ref()
            .expect("Linux desktop windows install their titlebar theme before realization");
        let spec = TitlebarSpec {
            title: title.clone(),
            active,
            maximized,
            buttons: *buttons,
        };
        theme.titlebar(&spec, env).resolved(env)
    }

    pub(crate) fn titlebar_title(&self) -> String {
        self.titlebar_theme
            .borrow()
            .as_ref()
            .expect("Linux desktop windows install their titlebar theme before realization")
            .2
            .clone()
    }

    pub(crate) fn titlebar_buttons(&self) -> TitlebarButtons {
        self.titlebar_theme
            .borrow()
            .as_ref()
            .expect("Linux desktop windows install their titlebar theme before realization")
            .3
    }

    pub(crate) fn request_frame(&self) {
        if !self.queue_pending.replace(true) {
            self.frame_queue.push(self.id);
        }
    }

    pub(crate) fn note_frame_dequeued(&self) {
        self.queue_pending.set(false);
    }

    pub(crate) fn request_redraw(&self) {
        self.redraw_pending.store(true, Ordering::Release);
        if self.transaction.may_post() {
            self.request_frame();
        }
    }

    pub(crate) fn take_redraw_pending(&self) -> bool {
        self.redraw_pending.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn has_redraw_pending(&self) -> bool {
        self.redraw_pending.load(Ordering::Acquire)
    }

    pub(crate) fn redraw_latch(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.redraw_pending)
    }

    pub(crate) fn push_event(&self, event: InputEvent) {
        self.events.borrow_mut().push(event);
        self.request_frame();
    }

    pub(crate) fn queue_event(&self, event: InputEvent) {
        self.events.borrow_mut().push(event);
    }

    pub(crate) fn resize(&self, width: f32, height: f32) {
        let old = self.logical_size.get();
        self.logical_size.set((width, height));
        let scale = self.scale_factor.get();
        self.physical_size.set((
            f64_as_u32(f64::from(width) * scale).max(1),
            f64_as_u32(f64::from(height) * scale).max(1),
        ));
        self.pending_surface_size
            .set(Some(self.physical_size.get()));
        if old != (width, height) {
            self.queue_event(InputEvent::Resize {
                width: f32_as_u32(width.max(0.0)),
                height: f32_as_u32(height.max(0.0)),
            });
        }
        self.request_frame();
    }

    pub(crate) fn set_scale_factor(&self, scale: f64) {
        if (self.scale_factor.get() - scale).abs() < f64::EPSILON {
            return;
        }
        self.scale_factor.set(scale);
        // Re-emitting the logical size through Resize is the shared runner's
        // reflow signal for a scale-factor change (#1600).
        let (width, height) = self.logical_size.get();
        self.physical_size.set((
            f64_as_u32(f64::from(width) * scale).max(1),
            f64_as_u32(f64::from(height) * scale).max(1),
        ));
        self.pending_surface_size
            .set(Some(self.physical_size.get()));
        self.push_event(InputEvent::Resize {
            width: f32_as_u32(width.max(0.0)),
            height: f32_as_u32(height.max(0.0)),
        });
    }

    pub(crate) fn set_fractional_scale_active(&self, active: bool) {
        self.fractional_scale_active.set(active);
    }

    pub(crate) const fn fractional_scale_active(&self) -> bool {
        self.fractional_scale_active.get()
    }

    pub(crate) const fn physical_size(&self) -> (u32, u32) {
        self.physical_size.get()
    }

    pub(crate) fn take_pending_surface_size(&self) -> Option<(u32, u32)> {
        self.pending_surface_size.take()
    }

    pub(crate) fn set_occluded(&self, occluded: bool) {
        self.occluded.set(occluded);
        self.transaction.sync_occlusion(occluded);
    }

    pub(crate) const fn is_occluded(&self) -> bool {
        self.occluded.get()
    }

    pub(crate) fn set_pointer_position(&self, position: Option<(f32, f32)>) {
        self.pointer_position.set(position);
    }

    pub(crate) const fn pointer_position(&self) -> Option<(f32, f32)> {
        self.pointer_position.get()
    }

    pub(crate) fn set_refresh_rate_hz(&self, hz: Option<f64>) {
        self.refresh_rate_hz.set(hz);
    }

    pub(crate) const fn refresh_rate_hz(&self) -> Option<f64> {
        self.refresh_rate_hz.get()
    }

    pub(in crate::runner) fn frame_done(&self, outcome: &FrameOutcome) {
        self.wants_next_frame.set(outcome.wants_next_frame);
        self.deadline.set(outcome.deadline);
        self.frame_rate_vote.set(outcome.frame_rate_vote);
        self.last_frame.set(Some(Instant::now()));
    }

    pub(crate) fn frame_queue(&self) -> FrameQueue {
        self.frame_queue.clone()
    }

    pub(crate) fn frame_wake(self: &Rc<Self>) -> Rc<dyn Fn()> {
        let shared = Rc::clone(self);
        self.transaction
            .frame_wake(Rc::new(move || shared.request_frame()))
    }
}

/// The protocol-owned object of one Linux window.
#[derive(Debug)]
pub enum LinuxWindowKind {
    Wayland(Box<WaylandWindow>),
    X11(Box<X11Window>),
}

/// One Hydrolysis-owned Linux window.
#[derive(Debug)]
pub struct LinuxWindow {
    pub(crate) shared: Rc<WindowShared>,
    pub(crate) kind: LinuxWindowKind,
    surface: LinuxPresentation,
    current_cursor_style: CursorStyle,
    poster: UiThreadPoster<EventFdWake>,
    #[cfg(feature = "accessibility")]
    pub(crate) accessibility: Option<Rc<RefCell<LinuxAccessibility>>>,
}

impl LinuxWindow {
    pub(crate) const fn new(
        kind: LinuxWindowKind,
        shared: Rc<WindowShared>,
        surface: LinuxPresentation,
        poster: UiThreadPoster<EventFdWake>,
    ) -> Self {
        Self {
            shared,
            kind,
            surface,
            current_cursor_style: CursorStyle::Arrow,
            poster,
            #[cfg(feature = "accessibility")]
            accessibility: None,
        }
    }

    #[cfg(feature = "accessibility")]
    pub(crate) fn install_accessibility(&mut self, initial: accesskit::TreeUpdate) {
        self.accessibility = Some(Rc::new(RefCell::new(LinuxAccessibility::new(
            self.shared.id,
            initial,
            self.shared.frame_queue(),
        ))));
    }

    pub(crate) fn show_at_mount(&mut self, activates: bool, activation: Activation) {
        match &mut self.kind {
            LinuxWindowKind::Wayland(window) => window.show_at_mount(activates, activation),
            LinuxWindowKind::X11(window) => window.show_at_mount(activates, activation),
        }
        self.shared.request_redraw();
    }

    pub(crate) fn focus(&mut self) {
        match &mut self.kind {
            LinuxWindowKind::Wayland(window) => window.focus(),
            LinuxWindowKind::X11(window) => window.focus(),
        }
    }

    pub(crate) fn teardown(&mut self) {
        match &mut self.kind {
            LinuxWindowKind::Wayland(window) => window.teardown(),
            LinuxWindowKind::X11(window) => window.teardown(),
        }
    }

    pub(crate) fn screen_origin(&self) -> Option<crate::renderer::HydrolysisWindowOrigin> {
        match &self.kind {
            LinuxWindowKind::Wayland(window) => window.screen_origin(),
            LinuxWindowKind::X11(window) => window.screen_origin(),
        }
    }

    pub(crate) fn window_env(&self, base: &Environment) -> Environment {
        let _ = self;
        base.clone()
    }

    pub(crate) fn presentation_attached(&self) -> bool {
        !self.shared.is_occluded()
    }

    pub(crate) fn redraw_wake(&self) -> impl Fn() + Send + Sync + 'static {
        let queue = self.shared.frame_queue.clone();
        let id = self.shared.id;
        redraw_wake(
            self.poster.clone(),
            self.shared.redraw_latch(),
            self.shared.transaction().ui_thread_wake(move || {
                queue.push(id);
            }),
        )
    }
}

impl PlatformWindow for LinuxWindow {
    fn content_size(&self) -> (u32, u32) {
        self.shared.physical_size()
    }

    fn apply_properties<C, T>(&mut self, window: &waterui_backend_core::window::WindowParts<C, T>) {
        match &mut self.kind {
            LinuxWindowKind::Wayland(native) => native.apply_properties(window),
            LinuxWindowKind::X11(native) => native.apply_properties(window),
        }
    }

    fn set_size_limits(
        &mut self,
        min: Option<waterui_core::layout::Size>,
        max: Option<waterui_core::layout::Size>,
    ) {
        match &mut self.kind {
            LinuxWindowKind::Wayland(native) => native.set_size_limits(min, max),
            LinuxWindowKind::X11(native) => native.set_size_limits(min, max),
        }
    }

    fn applies_size_limits(&self) -> bool {
        true
    }

    fn set_transparent(&mut self, transparent: bool) {
        self.surface.set_transparent(transparent);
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
        self.shared.frame_wake()
    }

    fn scale_factor(&self) -> f64 {
        self.shared.scale_factor.get()
    }

    fn refresh_rate_hz(&self) -> Option<f64> {
        self.shared.refresh_rate_hz()
    }

    fn pointer_position(&self) -> Option<(f32, f32)> {
        match &self.kind {
            LinuxWindowKind::Wayland(_) => self.shared.pointer_position(),
            LinuxWindowKind::X11(native) => native
                .pointer_position()
                .or_else(|| self.shared.pointer_position()),
        }
    }

    fn is_occluded(&self) -> bool {
        self.shared.is_occluded()
    }

    fn touch_scroll_config(&self) -> Option<TouchScrollConfig> {
        Some(TouchScrollConfig::for_platform(ScrollPlatform::Other))
    }

    fn input_conventions(&self) -> InputConventions {
        InputConventions::for_platform(ScrollPlatform::Other)
    }

    fn sync_text_input_state(&mut self, state: Option<TextInputState>) {
        match &mut self.kind {
            LinuxWindowKind::Wayland(native) => native.sync_text_input_state(state),
            LinuxWindowKind::X11(native) => native.sync_text_input_state(state),
        }
    }

    fn set_cursor_style(&mut self, style: CursorStyle) {
        if self.current_cursor_style == style {
            return;
        }
        self.current_cursor_style = style;
        self.shared.cursor_style.set(style);
        match &mut self.kind {
            LinuxWindowKind::Wayland(native) => native.set_cursor_style(style),
            LinuxWindowKind::X11(native) => native.set_cursor_style(style),
        }
    }

    fn start_window_drag(&mut self) {
        match &mut self.kind {
            LinuxWindowKind::Wayland(native) => native.start_window_drag(),
            LinuxWindowKind::X11(native) => native.start_window_drag(),
        }
    }
}

impl PaintedWindow for LinuxWindow {
    type Presentation = LinuxPresentation;

    fn surface(&mut self) -> &mut Self::Presentation {
        if let Some((width, height)) = self.shared.take_pending_surface_size() {
            self.surface.resize(width, height);
        }
        &mut self.surface
    }

    fn host_redraw_handle(&self) -> Option<crate::renderer::HostRedraw> {
        Some(crate::renderer::HostRedraw::new(self.redraw_wake()))
    }

    fn set_blur_behind(&mut self, level: Option<crate::renderer::material::BehindWindowLevel>) {
        let blur = level.is_some();
        match &mut self.kind {
            LinuxWindowKind::Wayland(native) => native.set_blur_behind(blur),
            LinuxWindowKind::X11(native) => native.set_blur_behind(blur),
        }
    }
}
