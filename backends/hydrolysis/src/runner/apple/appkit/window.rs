//! One `AppKit` desktop window: its `cocoa-ui` `Window`, `InputView`,
//! `FrameClock`, `AppleViewSurface`, `ImeShared`, and `AccessibilityBridge`.
//!
//! [`WindowShared`] is interior-mutable state shared between `AppKit`
//! callbacks (`InputView`, `NSWindow` delegate, notification observers,
//! `FrameClock`) and the frame transaction. Callbacks never borrow
//! `DesktopState` re-entrantly: they stash events or state flags and wake
//! the window's `FrameClock` (or post a main-queue pump for desktop-level
//! actions such as focus, close, or popup dismissal).

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::renderer::material::BehindWindowLevel;
use cocoa_ui::appkit::input_view::InputView;
use cocoa_ui::appkit::{
    Application, AttentionRequest, AttentionRequestToken, Cursor, TitleVisibility,
    TitlebarSeparatorStyle, Window as KitWindow, WindowLevel as KitWindowLevel,
    WindowStyle as KitWindowStyle, is_visible, main_screen_scale, watch_occlusion,
};
use cocoa_ui::display_link::FrameClock;
use cocoa_ui::dynamic_range::{DynamicRange, apply_to_view};
use cocoa_ui::main_queue::{MainQueueWake, MainThreadBound, enqueue_after_local};
use cocoa_ui::notification::{NotificationName, NotificationObserver, observe_object};
use cocoa_ui::objc2_app_kit::{
    NSAutoresizingMaskOptions, NSView, NSVisualEffectView,
    NSWindowDidChangeBackingPropertiesNotification, NSWindowDidChangeScreenNotification,
    NSWindowStyleMask,
};
use cocoa_ui::{ColorScheme as KitColorScheme, MainThreadMarker, Retained, Rgba};
use nami::{Binding, Signal as _};
use waterui_backend_core::window::{
    Activation, PresentMode, TitlebarSeparator, UserAttention, WindowColorRange, WindowColorSpace,
    WindowLevel, WindowParts, WindowState, WindowStyle as WuiStyle, WindowTitleVisibility,
};
use waterui_controls::theme::installed_color_scheme;
use waterui_core::Environment;
use waterui_core::layout::{Rect, Size};
use waterui_frame_rate::FrameRate;
use waterui_interaction::cursor::CursorStyle;
use waterui_layout::layout_direction;
use waterui_layout::padding::EdgeInsets;

#[cfg(feature = "accessibility")]
use super::super::accessibility::AccessibilityBridge;
use super::super::cocoa_scheme;
use super::super::input::InputTranslator;
use super::super::surface::{AppleViewHandle, AppleViewSurface};
use super::super::text_input::{DocumentClient, ImeShared};
use super::placement::{
    cocoa_rect_to_top_left, full_size_content_safe_area, primary_screen_height, screen_number_id,
    top_left_rect_to_cocoa,
};
use crate::num_cast::{f64_as_f32, f64_as_u32};
use crate::platform::{
    EngineGpuContext, InputConventions, InputEvent, PaintedWindow, PlatformWindow,
    PresentationSurface as _, ScrollPlatform, TextInputState, TouchScrollConfig,
    WindowPresentation, WindowSafeArea, validated_window_frame,
};
#[cfg(any(feature = "menu", feature = "color-picker"))]
use crate::renderer::HydrolysisWindowOrigin;
use crate::runner::host_executor::{UiThreadPoster, redraw_wake};
use crate::runner::window::{FrameOutcome, FrameTransaction, RootWindow, SurfaceBackground};
use crate::time::Instant;

/// Maps a `WaterUI` [`WuiStyle`] + `closable` + `resizable` into the `cocoa-ui`
/// [`KitWindowStyle`] flags.
#[must_use]
pub(super) fn kit_style_mask(style: WuiStyle, closable: bool, resizable: bool) -> KitWindowStyle {
    let mut mask = match style {
        WuiStyle::Titled => KitWindowStyle::TITLED | KitWindowStyle::MINIATURIZABLE,
        WuiStyle::Borderless => KitWindowStyle::empty(),
        WuiStyle::FullSizeContentView => {
            KitWindowStyle::TITLED
                | KitWindowStyle::MINIATURIZABLE
                | KitWindowStyle::FULL_SIZE_CONTENT_VIEW
        }
    };
    if closable && mask.contains(KitWindowStyle::TITLED) {
        mask |= KitWindowStyle::CLOSABLE;
    }
    if resizable {
        mask |= KitWindowStyle::RESIZABLE;
    }
    mask
}

/// Maps `WaterUI`'s [`WindowTitleVisibility`] onto `cocoa-ui`'s [`TitleVisibility`].
#[must_use]
pub(super) const fn kit_title_visibility(visibility: WindowTitleVisibility) -> TitleVisibility {
    match visibility {
        WindowTitleVisibility::Visible => TitleVisibility::Visible,
        WindowTitleVisibility::Hidden => TitleVisibility::Hidden,
    }
}

/// Maps `WaterUI`'s [`TitlebarSeparator`] onto `cocoa-ui`'s [`TitlebarSeparatorStyle`].
#[must_use]
pub(super) const fn kit_titlebar_separator_style(
    separator: TitlebarSeparator,
) -> TitlebarSeparatorStyle {
    match separator {
        TitlebarSeparator::Automatic => TitlebarSeparatorStyle::Automatic,
        TitlebarSeparator::None => TitlebarSeparatorStyle::None,
        TitlebarSeparator::Line => TitlebarSeparatorStyle::Line,
    }
}

/// Maps `WaterUI`'s [`CursorStyle`] onto `cocoa-ui`'s `AppKit` [`Cursor`].
#[must_use]
pub(super) const fn appkit_cursor(style: CursorStyle) -> Cursor {
    match style {
        CursorStyle::PointingHand => Cursor::PointingHand,
        CursorStyle::IBeam => Cursor::IBeam,
        CursorStyle::Crosshair => Cursor::Crosshair,
        CursorStyle::OpenHand => Cursor::OpenHand,
        CursorStyle::ClosedHand => Cursor::ClosedHand,
        CursorStyle::NotAllowed => Cursor::NotAllowed,
        CursorStyle::ResizeLeft => Cursor::ResizeLeft,
        CursorStyle::ResizeRight => Cursor::ResizeRight,
        CursorStyle::ResizeUp => Cursor::ResizeUp,
        CursorStyle::ResizeDown => Cursor::ResizeDown,
        CursorStyle::ResizeLeftRight => Cursor::ResizeLeftRight,
        CursorStyle::ResizeUpDown => Cursor::ResizeUpDown,
        CursorStyle::Move => Cursor::Move,
        CursorStyle::Wait => Cursor::Wait,
        CursorStyle::Copy => Cursor::Copy,
        CursorStyle::Hidden => Cursor::Hidden,
        _ => Cursor::Arrow,
    }
}

/// State shared between `AppKit` callbacks and the window's frame transaction.
pub(super) struct WindowShared {
    mtm: MainThreadMarker,
    this: Weak<Self>,
    pub(super) view: Retained<InputView>,
    clock: FrameClock,
    tick: RefCell<Option<Rc<dyn Fn()>>>,
    transaction: FrameTransaction,
    redraw_pending: Arc<AtomicBool>,
    events: RefCell<Vec<InputEvent>>,
    translator: RefCell<InputTranslator>,
    deadline_generation: Cell<u64>,
    screen_id: Cell<Option<u32>>,
    max_frames_per_second: Cell<u32>,
    screen_dirty: Cell<bool>,
}

impl WindowShared {
    fn new(mtm: MainThreadMarker, view: Retained<InputView>, initial_max_fps: u32) -> Rc<Self> {
        Rc::new_cyclic(|this: &Weak<Self>| Self {
            mtm,
            this: this.clone(),
            view,
            clock: FrameClock::new(mtm, {
                let this = this.clone();
                move || {
                    let tick = this
                        .upgrade()
                        .and_then(|shared| shared.tick.borrow().clone());
                    if let Some(tick) = tick {
                        tick();
                    }
                }
            }),
            tick: RefCell::new(None),
            transaction: FrameTransaction::default(),
            redraw_pending: Arc::new(AtomicBool::new(false)),
            events: RefCell::new(Vec::new()),
            translator: RefCell::new(InputTranslator::default()),
            deadline_generation: Cell::new(0),
            screen_id: Cell::new(None),
            max_frames_per_second: Cell::new(initial_max_fps.max(1)),
            screen_dirty: Cell::new(false),
        })
    }

    pub(super) fn start(&self, tick: Rc<dyn Fn()>) {
        self.tick.replace(Some(tick));
        self.clock.set_paused(true);
        self.clock.start(&self.view);
    }

    pub(super) fn stop(&self) {
        self.clock.stop();
        self.tick.replace(None);
        self.deadline_generation
            .set(self.deadline_generation.get() + 1);
    }

    pub(super) fn request_frame(&self) {
        if !self.clock.is_running() {
            self.clock.reselect(&self.view);
        }
        self.clock.set_paused(false);
    }

    pub(super) fn request_redraw(&self) {
        self.redraw_pending.store(true, Ordering::Release);
        if self.transaction.may_post() {
            self.request_frame();
        }
    }

    pub(super) fn push_surface_event(&self, event: cocoa_ui::input::SurfaceEvent) -> bool {
        let is_press = matches!(
            event,
            cocoa_ui::input::SurfaceEvent::PointerButton { pressed: true, .. }
        );
        if let Some(event) = self.translator.borrow_mut().translate(event) {
            self.push_event(event);
        }
        is_press
    }

    pub(super) fn queue_event(&self, event: InputEvent) {
        self.events.borrow_mut().push(event);
    }

    pub(super) fn push_event(&self, event: InputEvent) {
        self.queue_event(event);
        self.request_frame();
    }

    pub(super) fn mark_screen_dirty(&self) {
        self.screen_dirty.set(true);
        self.request_frame();
    }

    pub(super) fn set_frame_rate_vote(&self, vote: Option<FrameRate>) {
        let resolved = vote.unwrap_or(FrameRate::FAST);
        self.clock.set_frame_rate(resolved);
    }

    /// Updates the display link's pause state, refresh-rate vote, and fallback
    /// deadline timer after a frame transaction settles.
    pub(super) fn frame_done(&self, outcome: &FrameOutcome) {
        if outcome.wants_next_frame {
            self.set_frame_rate_vote(outcome.frame_rate_vote);
        } else {
            self.clock.set_paused(true);
            // Release any slow/fixed vote once idle so the next active wake
            // starts clean.
            self.clock.set_frame_rate(FrameRate::FAST);
        }
        self.schedule_deadline(outcome.deadline);
    }

    fn schedule_deadline(&self, deadline: Option<Instant>) {
        let generation = self.deadline_generation.get() + 1;
        self.deadline_generation.set(generation);
        let Some(deadline) = deadline else {
            return;
        };
        let delay = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_default();
        let this = self.this.clone();
        enqueue_after_local(self.mtm, delay, move |_| {
            if let Some(shared) = this.upgrade()
                && shared.deadline_generation.get() == generation
            {
                shared.request_redraw();
            }
        });
    }

    pub(super) const fn transaction(&self) -> &FrameTransaction {
        &self.transaction
    }

    pub(super) fn take_redraw_pending(&self) -> bool {
        self.redraw_pending.swap(false, Ordering::AcqRel)
    }

    pub(super) const fn max_frames_per_second(&self) -> u32 {
        self.max_frames_per_second.get()
    }
}

/// Callbacks an [`AppKitHostWindow`] forwards to the desktop controller.
pub(super) struct WindowCallbacks {
    pub(super) focus_changed: Rc<dyn Fn(bool)>,
    pub(super) occlusion_changed: Rc<dyn Fn()>,
    pub(super) pointer_press: Rc<dyn Fn()>,
    pub(super) pointer_move: Rc<dyn Fn()>,
    pub(super) close_requested: Rc<dyn Fn()>,
    pub(super) zoom_changed: Rc<dyn Fn(WindowState)>,
    pub(super) state_changed: Rc<dyn Fn(WindowState)>,
}

/// Resolves the `AppKit` window appearance from the active `ColorScheme` in `env`.
///
/// Returns `None` (system default) only when no `ColorScheme` signal is installed in `env`.
#[must_use]
pub(super) fn resolve_window_appearance(env: &Environment) -> Option<KitColorScheme> {
    installed_color_scheme(env).map(|scheme| cocoa_scheme(scheme.snapshot()))
}

/// Maps a window's transparency flag and resolved sRGB clear colour into the
/// `NSWindow.backgroundColor` backing colour.
///
/// Transparent windows (translucent `WindowBackground::Color` or behind-window
/// `WindowBackground::Material`) keep a clear backing colour so `AppKit` does
/// not double-blend behind the transparent Metal surface; opaque windows
/// (`WindowBackground::Opaque`, opaque `WindowBackground::Color`, and
/// within-window `WindowBackground::Material`) sync their opaque sRGB colour
/// so live resize and titlebar transitions match the surface without light
/// system flashes.
#[must_use]
pub(super) fn resolve_window_background_color(
    transparent: bool,
    clear_color: peniko::Color,
) -> Rgba {
    if transparent {
        return Rgba::new(0.0, 0.0, 0.0, 0.0);
    }
    let [red, green, blue, _] = clear_color.components;
    Rgba::new(f64::from(red), f64::from(green), f64::from(blue), 1.0)
}

/// Resolves the initial transparency flag and `NSWindow.backgroundColor` for
/// `window` in `env`.
#[must_use]
pub(super) fn resolve_initial_window_background<C, T>(
    window: &WindowParts<C, T>,
    env: &Environment,
) -> (bool, Rgba) {
    let background = SurfaceBackground::of(window, env);
    let transparent = background.transparent();
    let clear_color = background.clear(env);
    (
        transparent,
        resolve_window_background_color(transparent, clear_color),
    )
}

/// Tracks whether a window property has been applied to `AppKit` yet.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Applied<T> {
    Unset,
    Value(T),
}

impl<T: Copy + PartialEq> Applied<T> {
    fn update(&mut self, next: T) -> bool {
        if *self == Self::Value(next) {
            return false;
        }
        *self = Self::Value(next);
        true
    }
}

struct InitialKitWindow {
    window: Rc<KitWindow>,
    view: Retained<InputView>,
    frame: Rect,
    style: WuiStyle,
    title_visibility: WindowTitleVisibility,
    titlebar_separator: TitlebarSeparator,
    nonactivating: bool,
}

struct WindowObservers {
    occlusion: NotificationObserver,
    screen: NotificationObserver,
    backing: NotificationObserver,
}

struct CreatedSurface {
    surface: AppleViewSurface,
    display_moved: Rc<Cell<bool>>,
    size_px: (u32, u32),
    scale: f64,
    transparent: bool,
    background_color: Rgba,
}

/// One macOS `AppKit` window owned by Hydrolysis.
pub(super) struct AppKitHostWindow {
    mtm: MainThreadMarker,
    window: Rc<KitWindow>,
    shared: Rc<WindowShared>,
    surface: AppleViewSurface,
    safe_area: Binding<EdgeInsets>,
    display_moved: Rc<Cell<bool>>,
    poster: UiThreadPoster<MainQueueWake>,
    ime: Rc<ImeShared>,
    #[cfg(feature = "accessibility")]
    accessibility: Rc<AccessibilityBridge>,
    blur_effect_view: Option<Retained<NSVisualEffectView>>,
    attention_token: Option<AttentionRequestToken>,
    color_space: Option<WindowColorSpace>,
    nonactivating: bool,
    size_px: (u32, u32),
    scale: f64,
    applying_frame: Rc<Cell<bool>>,
    applying_state: Rc<Cell<bool>>,
    applied_title: Option<String>,
    applied_frame: Option<Rect>,
    applied_style: Option<WuiStyle>,
    applied_title_visibility: Option<WindowTitleVisibility>,
    applied_titlebar_separator: Option<TitlebarSeparator>,
    applied_state: Option<WindowState>,
    applied_level: Option<WindowLevel>,
    applied_attention: Applied<Option<UserAttention>>,
    applied_resize_increments: Applied<Option<Size>>,
    applied_size_limits: Option<(Option<Size>, Option<Size>)>,
    applied_appearance: Applied<Option<KitColorScheme>>,
    applied_transparent: Option<bool>,
    applied_background_color: Applied<Rgba>,
    applied_cursor: Option<CursorStyle>,
    occlusion_observer: Option<NotificationObserver>,
    screen_observer: Option<NotificationObserver>,
    backing_observer: Option<NotificationObserver>,
}

fn create_kit_window(
    mtm: MainThreadMarker,
    declaration: &RootWindow<crate::text::ParleyEngine>,
    activates: bool,
) -> InitialKitWindow {
    let initial_frame = validated_window_frame(declaration.frame().snapshot());
    let primary_height = primary_screen_height(mtm).unwrap_or(0.0);
    let content_rect = top_left_rect_to_cocoa(
        (
            f64::from(initial_frame.x()),
            f64::from(initial_frame.y()),
            f64::from(initial_frame.width()),
            f64::from(initial_frame.height()),
        ),
        primary_height,
    );
    let initial_style = declaration.style().snapshot();
    let style = kit_style_mask(
        initial_style,
        declaration.is_closable(),
        declaration.is_resizable(),
    );
    let window = Rc::new(KitWindow::new(mtm, content_rect, style));
    let nonactivating = !activates || declaration.activation() != Activation::OnShow;
    if nonactivating {
        let mask = window.native().styleMask() | NSWindowStyleMask::NonactivatingPanel;
        window.native().setStyleMask(mask);
    }
    window
        .native()
        .setTitlebarAppearsTransparent(initial_style == WuiStyle::FullSizeContentView);
    let initial_title_visibility = declaration.title_visibility().snapshot();
    window.set_title_visibility(kit_title_visibility(initial_title_visibility));
    let initial_titlebar_separator = declaration.titlebar_separator().snapshot();
    window.set_titlebar_separator_style(kit_titlebar_separator_style(initial_titlebar_separator));
    window.set_accepts_mouse_moved_events(true);

    let view = InputView::new(mtm);
    view.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    let bounds = window.content_rect();
    view.setFrame(cocoa_ui::objc2_foundation::NSRect::new(
        cocoa_ui::objc2_foundation::NSPoint::ZERO,
        cocoa_ui::objc2_foundation::NSSize::new(bounds.size.width, bounds.size.height),
    ));
    window.set_content_view(&view);

    InitialKitWindow {
        window,
        view,
        frame: initial_frame,
        style: initial_style,
        title_visibility: initial_title_visibility,
        titlebar_separator: initial_titlebar_separator,
        nonactivating,
    }
}

fn install_view_input(view: &InputView, shared: &Rc<WindowShared>, callbacks: &WindowCallbacks) {
    view.set_event_handler({
        let shared = Rc::downgrade(shared);
        let pointer_press = Rc::clone(&callbacks.pointer_press);
        let pointer_move = Rc::clone(&callbacks.pointer_move);
        move |event| {
            let is_move = matches!(event, cocoa_ui::input::SurfaceEvent::PointerMove { .. });
            let is_press = shared
                .upgrade()
                .is_some_and(|shared| shared.push_surface_event(event));
            if is_move {
                pointer_move();
            }
            if is_press {
                pointer_press();
            }
        }
    });
}

fn install_window_lifecycle_delegates(
    mtm: MainThreadMarker,
    window: &Rc<KitWindow>,
    shared: &Rc<WindowShared>,
    applying_frame: &Rc<Cell<bool>>,
    applying_state: &Rc<Cell<bool>>,
    callbacks: &WindowCallbacks,
) {
    window.on_should_close({
        let shared = Rc::downgrade(shared);
        let close_requested = Rc::clone(&callbacks.close_requested);
        move || {
            if let Some(shared) = shared.upgrade() {
                shared.push_event(InputEvent::CloseRequested);
            }
            close_requested();
            // The shared close path owns `closable` and `on_close_request`
            // and tears down the window when approved.
            false
        }
    });

    window.on_resize({
        let shared = Rc::downgrade(shared);
        let window_ref = Rc::downgrade(window);
        let applying_state = Rc::clone(applying_state);
        let zoom_changed = Rc::clone(&callbacks.zoom_changed);
        move || {
            if let Some(shared) = shared.upgrade() {
                shared.request_frame();
            }
            if !applying_state.get()
                && let Some(window) = window_ref.upgrade()
                && !window.is_miniaturized()
                && !window.is_fullscreen()
            {
                zoom_changed(if window.is_zoomed() {
                    WindowState::Maximized
                } else {
                    WindowState::Normal
                });
            }
        }
    });

    window.on_move({
        let shared = Rc::downgrade(shared);
        let window_ref = Rc::downgrade(window);
        let applying_frame = Rc::clone(applying_frame);
        move || {
            if applying_frame.get() {
                return;
            }
            if let (Some(shared), Some(window)) = (shared.upgrade(), window_ref.upgrade())
                && let Some(primary_height) = primary_screen_height(mtm)
            {
                let rect = window.content_rect();
                let (x, y, _, _) = cocoa_rect_to_top_left(
                    (
                        rect.origin.x,
                        rect.origin.y,
                        rect.size.width,
                        rect.size.height,
                    ),
                    primary_height,
                );
                shared.push_event(InputEvent::Moved {
                    x: f64_as_f32(x),
                    y: f64_as_f32(y),
                });
            }
        }
    });

    window.on_became_key({
        let shared = Rc::downgrade(shared);
        let focus_changed = Rc::clone(&callbacks.focus_changed);
        move || {
            if let Some(shared) = shared.upgrade() {
                shared.push_event(InputEvent::Focused(true));
            }
            focus_changed(true);
        }
    });

    window.on_resigned_key({
        let shared = Rc::downgrade(shared);
        let focus_changed = Rc::clone(&callbacks.focus_changed);
        move || {
            if let Some(shared) = shared.upgrade() {
                shared.push_event(InputEvent::Focused(false));
            }
            focus_changed(false);
        }
    });
}

fn install_window_state_delegates(
    window: &Rc<KitWindow>,
    applying_state: &Rc<Cell<bool>>,
    callbacks: &WindowCallbacks,
) {
    let make_restored_handler = || {
        let applying_state = Rc::clone(applying_state);
        let state_changed = Rc::clone(&callbacks.state_changed);
        let window_ref = Rc::downgrade(window);
        move || {
            if !applying_state.get() {
                let state = window_ref.upgrade().map_or(WindowState::Normal, |window| {
                    if window.is_zoomed() {
                        WindowState::Maximized
                    } else {
                        WindowState::Normal
                    }
                });
                state_changed(state);
            }
        }
    };

    window.on_miniaturized({
        let applying_state = Rc::clone(applying_state);
        let state_changed = Rc::clone(&callbacks.state_changed);
        move || {
            if !applying_state.get() {
                state_changed(WindowState::Minimized);
            }
        }
    });

    window.on_deminiaturized(make_restored_handler());

    window.on_entered_fullscreen({
        let applying_state = Rc::clone(applying_state);
        let state_changed = Rc::clone(&callbacks.state_changed);
        move || {
            if !applying_state.get() {
                state_changed(WindowState::Fullscreen);
            }
        }
    });

    window.on_exited_fullscreen(make_restored_handler());
}

fn install_window_observers(
    mtm: MainThreadMarker,
    window: &KitWindow,
    shared: &Rc<WindowShared>,
    callbacks: &WindowCallbacks,
) -> WindowObservers {
    let occlusion = watch_occlusion(mtm, window.native(), {
        let occlusion_changed = Rc::clone(&callbacks.occlusion_changed);
        move || occlusion_changed()
    });

    let screen = observe_object(
        mtm,
        &NotificationName::framework(
            // SAFETY: `NSWindowDidChangeScreenNotification` is a system constant.
            unsafe { NSWindowDidChangeScreenNotification },
        ),
        window.native().as_ref(),
        {
            let shared = Rc::downgrade(shared);
            move || {
                if let Some(shared) = shared.upgrade() {
                    shared.mark_screen_dirty();
                }
            }
        },
    );

    let backing = observe_object(
        mtm,
        &NotificationName::framework(
            // SAFETY: `NSWindowDidChangeBackingPropertiesNotification` is a system constant.
            unsafe { NSWindowDidChangeBackingPropertiesNotification },
        ),
        window.native().as_ref(),
        {
            let shared = Rc::downgrade(shared);
            move || {
                if let Some(shared) = shared.upgrade() {
                    shared.mark_screen_dirty();
                }
            }
        },
    );

    WindowObservers {
        occlusion,
        screen,
        backing,
    }
}

fn arm_window_focus_requests(
    mtm: MainThreadMarker,
    window: &Rc<KitWindow>,
    declaration: &RootWindow<crate::text::ParleyEngine>,
) {
    // Arm `WindowHandle::focus` with a weak reference to this window so a
    // post-teardown focus request is a no-op.
    declaration.arm_focus_requests({
        let window = Rc::downgrade(window);
        let application = Application::shared(mtm);
        move || {
            let Some(window) = window.upgrade() else {
                return;
            };
            if window.is_miniaturized() {
                window.deminiaturize();
            }
            window.make_key_and_order_front();
            application.activate();
        }
    });
}

fn create_window_surface(
    gpu: EngineGpuContext,
    view: &Retained<InputView>,
    window: &KitWindow,
    declaration: &RootWindow<crate::text::ParleyEngine>,
    env: &Environment,
    initial_max_fps: u32,
) -> CreatedSurface {
    let display_moved = Rc::new(Cell::new(false));
    let view_handle =
        AppleViewHandle::new(Retained::into_super(Retained::clone(view)), initial_max_fps);
    let bounds = window.content_rect();
    let scale = window.native().backingScaleFactor().max(1.0);
    let size_px = (
        f64_as_u32((bounds.size.width * scale).round()).max(1),
        f64_as_u32((bounds.size.height * scale).round()).max(1),
    );
    let mut surface = AppleViewSurface::new(
        gpu,
        view_handle,
        size_px,
        WindowPresentation::from_parts(declaration),
        Rc::clone(&display_moved),
    );
    let (transparent, background_color) = resolve_initial_window_background(declaration, env);
    surface.set_transparent(transparent);
    window.set_opaque(!transparent);
    window.set_background_color(background_color);
    apply_appkit_color_space(window, view, declaration.color_space());
    CreatedSurface {
        surface,
        display_moved,
        size_px,
        scale,
        transparent,
        background_color,
    }
}

fn create_window_shared(
    mtm: MainThreadMarker,
    window: &KitWindow,
    view: &Retained<InputView>,
) -> (Rc<WindowShared>, u32, Rc<dyn Fn()>) {
    let initial_max_fps = window
        .native()
        .screen()
        .and_then(|screen| u32::try_from(screen.maximumFramesPerSecond()).ok())
        .filter(|fps| *fps > 0)
        .unwrap_or(60);
    let shared = WindowShared::new(mtm, Retained::clone(view), initial_max_fps);
    if let Some(screen) = window.native().screen() {
        shared.screen_id.set(screen_number_id(&screen));
    }
    let request_frame: Rc<dyn Fn()> = {
        let shared = Rc::downgrade(&shared);
        Rc::new(move || {
            if let Some(shared) = shared.upgrade() {
                shared.request_frame();
            }
        })
    };
    (shared, initial_max_fps, request_frame)
}

impl AppKitHostWindow {
    /// Creates a hidden `AppKit` window and its `InputView`, `AccessibilityBridge`,
    /// `ImeShared`, and `AppleViewSurface`.
    #[expect(
        clippy::too_many_arguments,
        reason = "window creation wires the platform objects and desktop callbacks in one place"
    )]
    pub(super) fn create(
        mtm: MainThreadMarker,
        gpu: EngineGpuContext,
        declaration: &RootWindow<crate::text::ParleyEngine>,
        env: &Environment,
        activates: bool,
        poster: UiThreadPoster<MainQueueWake>,
        #[cfg(feature = "accessibility")] accessibility_active: Rc<Cell<bool>>,
        callbacks: &WindowCallbacks,
    ) -> Self {
        assert_eq!(
            declaration.present_mode(),
            PresentMode::DisplaySynchronized,
            "unsatisfiable window present_mode {:?}: AppKit Core Animation offers only DisplaySynchronized",
            declaration.present_mode()
        );

        let InitialKitWindow {
            window,
            view,
            frame: initial_frame,
            style: initial_style,
            title_visibility: initial_title_visibility,
            titlebar_separator: initial_titlebar_separator,
            nonactivating,
        } = create_kit_window(mtm, declaration, activates);
        let initial_appearance = resolve_window_appearance(env);
        window.set_appearance(initial_appearance);

        let (shared, initial_max_fps, request_frame) = create_window_shared(mtm, &window, &view);

        let ime = {
            let deliver = {
                let shared = Rc::downgrade(&shared);
                Rc::new(move |event| {
                    if let Some(shared) = shared.upgrade() {
                        let _ = shared.push_surface_event(event);
                    }
                })
            };
            let ime = ImeShared::new(&view, deliver, Rc::clone(&request_frame));
            view.set_text_input_client(Rc::new(DocumentClient(Rc::clone(&ime))));
            ime
        };

        #[cfg(feature = "accessibility")]
        let accessibility = Rc::new(AccessibilityBridge::new(
            &view,
            &request_frame,
            Some(accessibility_active),
        ));

        install_view_input(&view, &shared, callbacks);

        let applying_frame = Rc::new(Cell::new(false));
        let applying_state = Rc::new(Cell::new(false));
        install_window_lifecycle_delegates(
            mtm,
            &window,
            &shared,
            &applying_frame,
            &applying_state,
            callbacks,
        );
        install_window_state_delegates(&window, &applying_state, callbacks);
        let observers = install_window_observers(mtm, &window, &shared, callbacks);
        arm_window_focus_requests(mtm, &window, declaration);

        let CreatedSurface {
            surface,
            display_moved,
            size_px,
            scale,
            transparent,
            background_color,
        } = create_window_surface(gpu, &view, &window, declaration, env, initial_max_fps);

        let safe_area = nami::binding(EdgeInsets::default());
        let host_window = Self {
            mtm,
            window,
            shared,
            surface,
            safe_area,
            display_moved,
            poster,
            ime,
            #[cfg(feature = "accessibility")]
            accessibility,
            blur_effect_view: None,
            attention_token: None,
            color_space: declaration.color_space(),
            nonactivating,
            size_px,
            scale,
            applying_frame,
            applying_state,
            applied_title: None,
            applied_frame: Some(initial_frame),
            applied_style: Some(initial_style),
            applied_title_visibility: Some(initial_title_visibility),
            applied_titlebar_separator: Some(initial_titlebar_separator),
            applied_state: None,
            applied_level: None,
            applied_attention: Applied::Unset,
            applied_resize_increments: Applied::Unset,
            applied_size_limits: None,
            applied_appearance: Applied::Value(initial_appearance),
            applied_transparent: Some(transparent),
            applied_background_color: Applied::Value(background_color),
            applied_cursor: None,
            occlusion_observer: Some(observers.occlusion),
            screen_observer: Some(observers.screen),
            backing_observer: Some(observers.backing),
        };
        host_window.sync_safe_area(env);
        host_window
    }

    pub(super) fn window_env(&self, base: &Environment) -> Environment {
        base.extending(WindowSafeArea(self.safe_area.clone()))
    }

    pub(super) const fn shared(&self) -> &Rc<WindowShared> {
        &self.shared
    }

    pub(super) const fn ime(&self) -> &Rc<ImeShared> {
        &self.ime
    }

    #[cfg(feature = "accessibility")]
    pub(super) const fn accessibility(&self) -> &Rc<AccessibilityBridge> {
        &self.accessibility
    }

    pub(super) fn current_screen_id(&self) -> Option<u32> {
        self.window
            .native()
            .screen()
            .and_then(|screen| screen_number_id(&screen))
    }

    /// Shows the window after initial mount according to its activation policy
    /// and starts its `FrameClock`.
    pub(super) fn show_at_mount(
        &self,
        activates: bool,
        activation: Activation,
        tick: Rc<dyn Fn()>,
    ) {
        if activates && activation == Activation::OnShow {
            self.window.make_key_and_order_front();
        } else {
            self.window.order_front();
        }
        let view: &NSView = &self.shared.view;
        let _ = self.window.native().makeFirstResponder(Some(view));
        self.shared.start(tick);
        self.shared.request_frame();
    }

    /// Focuses an already-mounted window.
    pub(super) fn focus(&self) {
        if self.window.is_miniaturized() {
            self.window.deminiaturize();
        }
        self.window.make_key_and_order_front();
        Application::shared(self.mtm).activate();
    }

    /// Detaches `AppKit` delegates, observers, view handlers, and the display
    /// link before the underlying `NSWindow` is closed or dropped.
    pub(super) fn teardown(&mut self) {
        self.shared.stop();
        self.window.clear_handlers();
        self.occlusion_observer.take();
        self.screen_observer.take();
        self.backing_observer.take();
        self.shared.view.clear_text_input_client();
        self.shared.view.set_event_handler(|_| {});
        if let Some(token) = self.attention_token.take() {
            Application::shared(self.mtm).cancel_user_attention_request(token);
        }
        if let Some(effect_view) = self.blur_effect_view.take() {
            effect_view.removeFromSuperview();
        }
    }
}

impl Drop for AppKitHostWindow {
    fn drop(&mut self) {
        self.teardown();
    }
}

impl AppKitHostWindow {
    pub(super) fn presentation_attached(&self) -> bool {
        self.size_px.0 > 0 && self.size_px.1 > 0 && self.shared.view.window().is_some()
    }

    /// Reads appearance, screen, backing scale, content size, and titlebar safe
    /// area at the head of a frame transaction.
    pub(super) fn begin_frame(&mut self, env: &Environment) {
        self.sync_appearance(env);
        if self.follow_screen() {
            self.display_moved.set(true);
            apply_appkit_color_space(&self.window, &self.shared.view, self.color_space);
        }
        if self.read_metrics() {
            let (width, height) = self.size_px;
            self.shared
                .queue_event(InputEvent::Resize { width, height });
        }
        self.sync_safe_area(env);
    }

    /// Syncs `NSWindow.appearance` to the active `ColorScheme` in `env` when it
    /// has changed since the last update.
    pub(super) fn sync_appearance(&mut self, env: &Environment) {
        let appearance = resolve_window_appearance(env);
        if self.applied_appearance.update(appearance) {
            self.window.set_appearance(appearance);
        }
    }

    fn apply_background_color(&mut self, color: Rgba) {
        if self.applied_background_color.update(color) {
            self.window.set_background_color(color);
        }
    }

    /// The window's top-left logical screen origin for positioning child popups.
    #[cfg(any(feature = "menu", feature = "color-picker"))]
    pub(super) fn screen_origin(&self) -> Option<HydrolysisWindowOrigin> {
        let primary_height = primary_screen_height(self.mtm)?;
        let rect = self.window.content_rect();
        let (x, y, _, _) = cocoa_rect_to_top_left(
            (
                rect.origin.x,
                rect.origin.y,
                rect.size.width,
                rect.size.height,
            ),
            primary_height,
        );
        Some(HydrolysisWindowOrigin {
            x: f64_as_f32(x),
            y: f64_as_f32(y),
        })
    }

    fn follow_screen(&self) -> bool {
        let dirty = self.shared.screen_dirty.replace(false);
        let screen = self.window.native().screen();
        let id = screen.as_deref().and_then(screen_number_id);
        let previous = self.shared.screen_id.replace(id);
        let changed = previous.is_some() && id != previous;
        if dirty || changed {
            if let Some(screen) = screen.as_deref()
                && let Ok(rate) = u32::try_from(screen.maximumFramesPerSecond())
                && rate > 0
            {
                self.shared.max_frames_per_second.set(rate);
            }
            self.shared.clock.reselect(&self.shared.view);
        }
        changed
    }

    fn read_metrics(&mut self) -> bool {
        let scale = self.window.native().backingScaleFactor();
        let scale = if scale > 0.0 {
            scale
        } else {
            main_screen_scale().max(1.0)
        };
        let bounds = self.shared.view.bounds().size;
        let size = (
            f64_as_u32((bounds.width * scale).round()),
            f64_as_u32((bounds.height * scale).round()),
        );
        if size == self.size_px && scale.to_bits() == self.scale.to_bits() {
            return false;
        }
        if scale.to_bits() != self.scale.to_bits() && self.scale != 0.0 {
            self.display_moved.set(true);
        }
        self.size_px = size;
        self.scale = scale;
        if size.0 > 0 && size.1 > 0 {
            self.surface.resize(size.0, size.1);
        }
        true
    }

    fn sync_safe_area(&self, env: &Environment) {
        let bounds = self.shared.view.bounds().size;
        let layout_rect = self.window.native().contentLayoutRect();
        let direction = layout_direction(env).snapshot();
        let insets = full_size_content_safe_area(
            (bounds.width, bounds.height),
            (
                layout_rect.origin.x,
                layout_rect.origin.y,
                layout_rect.size.width,
                layout_rect.size.height,
            ),
            direction,
        );
        if self.safe_area.snapshot() != insets {
            self.safe_area.set(insets);
        }
    }

    fn content_redraw_wake(&self) -> impl Fn() + Send + Sync + 'static {
        let shared = MainThreadBound::new(Rc::downgrade(&self.shared), self.mtm);
        redraw_wake(
            self.poster.clone(),
            Arc::clone(&self.shared.redraw_pending),
            self.shared.transaction.ui_thread_wake(move || {
                let mtm = MainThreadMarker::new()
                    .expect("a post queued on the main-thread executor runs on the main thread");
                if let Some(shared) = shared.get(mtm).upgrade() {
                    shared.request_frame();
                }
            }),
        )
    }

    fn apply_window_state(&self, target: WindowState) {
        self.applying_state.set(true);
        match target {
            WindowState::Normal => {
                if self.window.is_fullscreen() {
                    self.window.toggle_fullscreen();
                }
                if self.window.is_miniaturized() {
                    self.window.deminiaturize();
                }
                if self.window.is_zoomed() {
                    self.window.zoom();
                }
                if !self.window.is_visible() {
                    if self.nonactivating {
                        self.window.order_front();
                    } else {
                        self.window.make_key_and_order_front();
                    }
                }
            }
            WindowState::Minimized => {
                if self.window.is_fullscreen() {
                    self.window.toggle_fullscreen();
                }
                if !self.window.is_miniaturized() {
                    self.window.miniaturize();
                }
            }
            WindowState::Maximized => {
                if self.window.is_fullscreen() {
                    self.window.toggle_fullscreen();
                }
                if self.window.is_miniaturized() {
                    self.window.deminiaturize();
                }
                if !self.window.is_zoomed() {
                    self.window.zoom();
                }
            }
            WindowState::Fullscreen => {
                if self.window.is_miniaturized() {
                    self.window.deminiaturize();
                }
                if !self.window.is_fullscreen() {
                    self.window.toggle_fullscreen();
                }
            }
            WindowState::Closed => {}
        }
        self.applying_state.set(false);
    }

    fn apply_window_style(&self, style: WuiStyle, closable: bool, resizable: bool) {
        let mut mask = kit_style_mask(style, closable, resizable);
        if self
            .window
            .style_mask()
            .contains(KitWindowStyle::FULL_SCREEN)
        {
            mask |= KitWindowStyle::FULL_SCREEN;
        }
        self.window.set_style_mask(mask);
        if self.nonactivating {
            let native = self.window.native().styleMask() | NSWindowStyleMask::NonactivatingPanel;
            self.window.native().setStyleMask(native);
        }
        self.window
            .native()
            .setTitlebarAppearsTransparent(style == WuiStyle::FullSizeContentView);
    }
}

fn apply_appkit_color_space(
    window: &KitWindow,
    view: &cocoa_ui::PlatformView,
    color_space: Option<WindowColorSpace>,
) {
    let Some(request) = color_space else {
        return;
    };
    let p3 = window.screen_supports_display_p3();
    let headroom = window.screen_potential_edr_headroom();
    match request {
        WindowColorSpace::Preferred(WindowColorRange::Standard)
        | WindowColorSpace::Required(WindowColorRange::Standard) => {
            window.set_srgb_color_space();
            apply_to_view(DynamicRange::Standard, view);
        }
        WindowColorSpace::Preferred(WindowColorRange::WideGamut) => {
            if p3 {
                window.set_display_p3_color_space();
            } else {
                window.set_srgb_color_space();
            }
            apply_to_view(DynamicRange::Standard, view);
        }
        WindowColorSpace::Required(WindowColorRange::WideGamut) => {
            if p3 {
                window.set_display_p3_color_space();
            } else {
                tracing::warn!(
                    "hydrolysis appkit: window requires WideGamut, but display lacks Display P3; keeping sRGB"
                );
                window.set_srgb_color_space();
            }
            apply_to_view(DynamicRange::Standard, view);
        }
        WindowColorSpace::Preferred(WindowColorRange::HighDynamicRange)
        | WindowColorSpace::Required(WindowColorRange::HighDynamicRange) => {
            if p3 {
                window.set_display_p3_color_space();
            }
            if headroom > 1.0 {
                apply_to_view(DynamicRange::High, view);
            } else {
                apply_to_view(DynamicRange::Standard, view);
            }
        }
    }
}

impl PlatformWindow for AppKitHostWindow {
    fn content_size(&self) -> (u32, u32) {
        self.size_px
    }

    fn apply_properties<C, T>(&mut self, window: &WindowParts<C, T>) {
        let state = window.state().snapshot();
        if state == WindowState::Closed {
            return;
        }

        let title = window.display_title().snapshot();
        if self.applied_title.as_deref() != Some(title.as_str()) {
            self.window.set_title(title.as_str());
            self.applied_title = Some(title.as_str().to_owned());
        }

        let style = window.style().snapshot();
        if self.applied_style != Some(style) {
            self.apply_window_style(style, window.is_closable(), window.is_resizable());
            self.applied_style = Some(style);
        }

        let title_visibility = window.title_visibility().snapshot();
        if self.applied_title_visibility != Some(title_visibility) {
            self.window
                .set_title_visibility(kit_title_visibility(title_visibility));
            self.applied_title_visibility = Some(title_visibility);
        }

        let titlebar_separator = window.titlebar_separator().snapshot();
        if self.applied_titlebar_separator != Some(titlebar_separator) {
            self.window
                .set_titlebar_separator_style(kit_titlebar_separator_style(titlebar_separator));
            self.applied_titlebar_separator = Some(titlebar_separator);
        }

        let frame = validated_window_frame(window.frame().snapshot());
        if self.applied_frame != Some(frame) {
            if let Some(primary_height) = primary_screen_height(self.mtm) {
                self.applying_frame.set(true);
                let cocoa_rect = top_left_rect_to_cocoa(
                    (
                        f64::from(frame.x()),
                        f64::from(frame.y()),
                        f64::from(frame.width()),
                        f64::from(frame.height()),
                    ),
                    primary_height,
                );
                self.window.set_content_rect(cocoa_rect, false);
                self.applying_frame.set(false);
            }
            self.applied_frame = Some(frame);
        }

        if self.applied_state != Some(state) {
            self.apply_window_state(state);
            self.applied_state = Some(state);
        }

        let level = window.level().snapshot();
        if self.applied_level != Some(level) {
            self.window.set_level(match level {
                WindowLevel::Normal => KitWindowLevel::Normal,
                WindowLevel::AlwaysOnTop => KitWindowLevel::Floating,
            });
            self.applied_level = Some(level);
        }

        let attention = window.attention().snapshot();
        if self.applied_attention != Applied::Value(attention) {
            let application = Application::shared(self.mtm);
            if let Some(token) = self.attention_token.take() {
                application.cancel_user_attention_request(token);
            }
            if let Some(urgency) = attention {
                let kind = match urgency {
                    UserAttention::Informational => AttentionRequest::Informational,
                    UserAttention::Critical => AttentionRequest::Critical,
                };
                self.attention_token = Some(application.request_user_attention(kind));
            }
            self.applied_attention = Applied::Value(attention);
        }

        let increments = window.resize_increments().map(nami::Signal::snapshot);
        if self.applied_resize_increments != Applied::Value(increments) {
            let size = increments.map_or(cocoa_ui::Size::new(1.0, 1.0), |inc| {
                cocoa_ui::Size::new(
                    f64::from(inc.width.max(1.0)),
                    f64::from(inc.height.max(1.0)),
                )
            });
            self.window.set_content_resize_increments(size);
            self.applied_resize_increments = Applied::Value(increments);
        }
    }

    fn set_size_limits(&mut self, min: Option<Size>, max: Option<Size>) {
        if self.applied_size_limits == Some((min, max)) {
            return;
        }
        let min_size = min.map_or(cocoa_ui::Size::ZERO, |size| {
            cocoa_ui::Size::new(
                f64::from(size.width.max(0.0)),
                f64::from(size.height.max(0.0)),
            )
        });
        let extent = |value: f32| {
            if value.is_finite() {
                f64::from(value.max(1.0))
            } else {
                f64::from(f32::MAX)
            }
        };
        let max_size = max.map_or_else(
            || cocoa_ui::Size::new(f64::from(f32::MAX), f64::from(f32::MAX)),
            |size| cocoa_ui::Size::new(extent(size.width), extent(size.height)),
        );
        self.window.set_content_min_size(min_size);
        self.window.set_content_max_size(max_size);
        self.applied_size_limits = Some((min, max));
    }

    fn drain_events(&mut self) -> Vec<InputEvent> {
        std::mem::take(&mut *self.shared.events.borrow_mut())
    }

    fn is_occluded(&self) -> bool {
        !is_visible(self.window.native())
    }

    fn set_transparent(&mut self, transparent: bool) {
        if self.applied_transparent == Some(transparent) {
            return;
        }
        self.applied_transparent = Some(transparent);
        self.surface.set_transparent(transparent);
        self.window.set_opaque(!transparent);
        if transparent {
            self.apply_background_color(Rgba::new(0.0, 0.0, 0.0, 0.0));
        }
    }

    fn request_redraw(&self) {
        self.shared.request_redraw();
    }

    fn set_frame_rate_vote(&self, vote: Option<FrameRate>) {
        self.shared.set_frame_rate_vote(vote);
    }

    fn frame_wake(&self) -> Rc<dyn Fn()> {
        let shared = Rc::clone(&self.shared);
        self.shared
            .transaction
            .frame_wake(Rc::new(move || shared.request_frame()))
    }

    fn scale_factor(&self) -> f64 {
        self.scale
    }

    fn touch_scroll_config(&self) -> Option<TouchScrollConfig> {
        Some(TouchScrollConfig::for_platform(ScrollPlatform::Apple))
    }

    fn input_conventions(&self) -> InputConventions {
        InputConventions::for_platform(ScrollPlatform::Apple)
    }

    fn refresh_rate_hz(&self) -> Option<f64> {
        Some(f64::from(self.shared.max_frames_per_second()))
    }

    fn sync_text_input_state(&mut self, _state: Option<TextInputState>) {
        // `AppKit` `InputView` is document-backed through `TextInputClient`;
        // `ImeShared::sync_from_renderer` already notifies `NSTextInputContext`
        // when focus, text, or selection changes.
    }

    fn set_cursor_style(&mut self, style: CursorStyle) {
        if self.applied_cursor == Some(style) {
            return;
        }
        self.applied_cursor = Some(style);
        appkit_cursor(style).set();
    }

    fn start_window_drag(&mut self) {
        self.shared.view.perform_window_drag();
    }
}

impl PaintedWindow for AppKitHostWindow {
    type Presentation = AppleViewSurface;

    fn surface(&mut self) -> &mut AppleViewSurface {
        &mut self.surface
    }

    fn host_redraw_handle(&self) -> Option<crate::renderer::HostRedraw> {
        Some(crate::renderer::HostRedraw::new(self.content_redraw_wake()))
    }

    fn set_background_color(&mut self, transparent: bool, clear_color: peniko::Color) {
        self.apply_background_color(resolve_window_background_color(transparent, clear_color));
    }

    fn set_blur_behind(&mut self, level: Option<BehindWindowLevel>) {
        if level.is_none() {
            if let Some(effect_view) = self.blur_effect_view.take() {
                effect_view.removeFromSuperview();
            }
            return;
        }
        if self.blur_effect_view.is_some() {
            return;
        }
        let content_view: &NSView = &self.shared.view;
        self.blur_effect_view = Some(crate::platform::macos_blur_behind::install(
            content_view,
            self.mtm,
        ));
    }
}

#[cfg(test)]
mod tests {
    use cocoa_ui::appkit::WindowStyle as KitWindowStyle;
    use cocoa_ui::{ColorScheme as KitColorScheme, Rgba};
    use nami::{Signal as _, binding, signal::IntoSignal};
    use waterui_backend_core::window::{Window, WindowBackground, WindowStyle as WuiStyle};
    use waterui_controls::theme::{ColorScheme, Theme, color::Background};
    use waterui_core::{Environment, plugin::Plugin as _};
    use waterui_graphics::{Color, color::working::to_srgb};
    use waterui_shape::background::Material;

    use super::{
        Applied, kit_style_mask, resolve_initial_window_background, resolve_window_appearance,
        resolve_window_background_color,
    };

    fn assert_rgba_approx(actual: Rgba, expected: Rgba) {
        let eps = 1e-4;
        assert!(
            (actual.red - expected.red).abs() <= eps
                && (actual.green - expected.green).abs() <= eps
                && (actual.blue - expected.blue).abs() <= eps
                && (actual.alpha - expected.alpha).abs() <= eps,
            "expected {expected:?}, got {actual:?}"
        );
    }

    fn themed_env(scheme: impl IntoSignal<ColorScheme>) -> Environment {
        let mut env = Environment::new();
        crate::theme::install_theme_tokens(&mut env, None, scheme);
        env
    }

    #[test]
    fn style_mask_maps_titled_borderless_and_full_size_content_view() {
        assert_eq!(
            kit_style_mask(WuiStyle::Titled, true, true),
            KitWindowStyle::TITLED
                | KitWindowStyle::MINIATURIZABLE
                | KitWindowStyle::CLOSABLE
                | KitWindowStyle::RESIZABLE
        );
        assert_eq!(
            kit_style_mask(WuiStyle::FullSizeContentView, true, false),
            KitWindowStyle::TITLED
                | KitWindowStyle::MINIATURIZABLE
                | KitWindowStyle::FULL_SIZE_CONTENT_VIEW
                | KitWindowStyle::CLOSABLE
        );
        assert_eq!(
            kit_style_mask(WuiStyle::Titled, false, false),
            KitWindowStyle::TITLED | KitWindowStyle::MINIATURIZABLE
        );
        assert_eq!(
            kit_style_mask(WuiStyle::Borderless, true, false),
            KitWindowStyle::empty()
        );
    }

    #[test]
    fn appearance_resolves_installed_scheme_and_follows_reactive_changes() {
        assert_eq!(resolve_window_appearance(&Environment::new()), None);

        let scheme = binding(ColorScheme::Light);
        let mut env = themed_env(scheme.clone());
        assert_eq!(resolve_window_appearance(&env), Some(KitColorScheme::Light));

        scheme.set(ColorScheme::Dark);
        assert_eq!(resolve_window_appearance(&env), Some(KitColorScheme::Dark));

        Theme::new()
            .color_scheme(ColorScheme::Light)
            .install(&mut env);
        assert_eq!(resolve_window_appearance(&env), Some(KitColorScheme::Light));
    }

    #[test]
    fn background_color_syncs_opaque_color_opaque_theme_and_transparent_transitions() {
        let scheme = binding(ColorScheme::Dark);
        let env = themed_env(scheme.clone());
        let dark_bg = to_srgb(Color::new(Background).resolve(&env).snapshot());
        let dark_rgba = Rgba::new(
            f64::from(dark_bg.red),
            f64::from(dark_bg.green),
            f64::from(dark_bg.blue),
            1.0,
        );

        let bg = binding(WindowBackground::Opaque);
        let parts = Window::new("", || ())
            .background(bg.clone())
            .into_parts(&env);

        // Opaque uses the active theme's Background colour.
        let (transparent, color) = resolve_initial_window_background(&parts, &env);
        assert!(!transparent);
        assert_rgba_approx(color, dark_rgba);

        // Explicit opaque WindowBackground::Color syncs to that exact sRGB colour.
        bg.set(WindowBackground::Color(Color::srgb(0x1d, 0x1f, 0x21)));
        let (transparent, color) = resolve_initial_window_background(&parts, &env);
        assert!(!transparent);
        assert_rgba_approx(
            color,
            Rgba::new(
                f64::from(0x1d_u8) / 255.0,
                f64::from(0x1f_u8) / 255.0,
                f64::from(0x21_u8) / 255.0,
                1.0,
            ),
        );

        // Translucent WindowBackground::Color switches to transparent clear so AppKit
        // does not double-blend behind the transparent Metal surface.
        bg.set(WindowBackground::Color(
            Color::srgb(0x1d, 0x1f, 0x21).with_opacity(0.5),
        ));
        let (transparent, color) = resolve_initial_window_background(&parts, &env);
        assert!(transparent);
        assert_eq!(color, Rgba::new(0.0, 0.0, 0.0, 0.0));

        // Behind-window material also resolves to transparent clear.
        bg.set(WindowBackground::Material(Material::Thin));
        let (transparent, color) = resolve_initial_window_background(&parts, &env);
        assert!(transparent);
        assert_eq!(color, Rgba::new(0.0, 0.0, 0.0, 0.0));

        // Within-window material stays opaque and syncs the theme background colour.
        bg.set(WindowBackground::Material(Material::Regular));
        let (transparent, color) = resolve_initial_window_background(&parts, &env);
        assert!(!transparent);
        assert_rgba_approx(color, dark_rgba);

        // Switching back to Opaque restores the theme's Background colour rather
        // than leaving a stale custom colour or transparent clear.
        bg.set(WindowBackground::Opaque);
        let (transparent, color) = resolve_initial_window_background(&parts, &env);
        assert!(!transparent);
        assert_rgba_approx(color, dark_rgba);

        // Flipping the theme from Dark to Light re-resolves Opaque to the light
        // theme's Background colour.
        scheme.set(ColorScheme::Light);
        let light_bg = to_srgb(Color::new(Background).resolve(&env).snapshot());
        let light_rgba = Rgba::new(
            f64::from(light_bg.red),
            f64::from(light_bg.green),
            f64::from(light_bg.blue),
            1.0,
        );
        let (transparent, color) = resolve_initial_window_background(&parts, &env);
        assert!(!transparent);
        assert_rgba_approx(color, light_rgba);
        assert_ne!(dark_rgba, light_rgba);
    }

    #[test]
    fn applied_cache_diffs_appearance_and_background_updates() {
        let mut appearance = Applied::Unset;
        assert!(appearance.update(Some(KitColorScheme::Dark)));
        assert!(!appearance.update(Some(KitColorScheme::Dark)));
        assert!(appearance.update(Some(KitColorScheme::Light)));
        assert!(!appearance.update(Some(KitColorScheme::Light)));
        assert!(appearance.update(None));
        assert!(!appearance.update(None));

        let opaque =
            resolve_window_background_color(false, peniko::Color::new([0.1, 0.2, 0.3, 1.0]));
        let clear = resolve_window_background_color(true, peniko::Color::new([0.1, 0.2, 0.3, 0.4]));
        assert_eq!(clear, Rgba::new(0.0, 0.0, 0.0, 0.0));

        let mut background = Applied::Unset;
        assert!(background.update(opaque));
        assert!(!background.update(opaque));
        assert!(background.update(clear));
        assert!(!background.update(clear));
        assert!(background.update(opaque));
        assert!(!background.update(opaque));
    }
}
