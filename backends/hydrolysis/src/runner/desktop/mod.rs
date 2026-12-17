//! Desktop window management shared across desktop hosts (`AppKit`, Wayland/X11,
//! Win32, and winit during migration).
//!
//! Owns every part of a desktop runner's window lifecycle that does not belong
//! to a specific windowing library:
//! - environment assembly before the event loop starts, including the
//!   registration order of `Quit`, `WindowCloser`, and the menu bar;
//! - pending windows, declared-window open/focus/close/reopen reconciliation,
//!   and placement resolution before mount;
//! - transient popup tracking and outside-press dismissal;
//! - focus, last-pointer, suspension, and [`AppPhase`] derivation;
//! - close, reap, failed-window teardown, and last-window termination policy.

pub mod placement;
#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::Hash;
use std::mem;
use std::rc::Rc;

use nami::Signal as _;
use nami::signal::IntoSignal;
use waterui_backend_core::app::{
    AppMenuBar, AppPhase, LastWindowPolicy, Phase, PhaseHandle, Termination, TerminationHandle,
    TerminationHost, TerminationKind,
};
#[cfg(any(hydrolysis_wayland_platform, test))]
use waterui_backend_core::window::WindowParts;
use waterui_backend_core::window::{Activation, Monitor, MonitorSelector, WindowState};
use waterui_controls::theme::ColorScheme;
#[cfg(any(hydrolysis_wayland_platform, test))]
use waterui_core::Str;
use waterui_core::{Environment, Retain};
use waterui_structural_transition::ReduceMotion;
use waterui_text::FontCollection;

#[cfg(any(feature = "menu", feature = "color-picker"))]
use super::window::runtime_window_origin;
use super::window::{RootWindow, RootWindows};
use crate::platform::PaintedWindow;
#[cfg(feature = "menu")]
use crate::renderer::HydrolysisTextContextMenuMode;
#[cfg(any(feature = "menu", feature = "color-picker"))]
use crate::renderer::HydrolysisWindowOrigin;
use crate::renderer::MenuShortcutRegistry;
#[cfg(any(feature = "menu", feature = "color-picker"))]
use crate::renderer::PopupWindowManager;
use crate::renderer::{FontFamilyResolution, HydrolysisRenderer};
#[cfg(test)]
use crate::runner::advance_runtime;
use crate::runner::{
    RenderDiagnosticsConfig, RuntimeWindow, handle_input_events_with, pump_window_semantics,
};
use crate::text::ParleyEngine;
#[cfg(test)]
use crate::time::Instant;

/// Index of an app-declared window retained across close/reopen cycles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DeclaredWindowId(usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeclaredWindowPhase<Id> {
    Closed,
    PendingOpen,
    Open(Id),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeclaredWindowAction<Id> {
    None,
    QueueOpen,
    Focus(Id),
    ApplyState(Id),
    Close(Id),
}

/// Reconciles an app-declared window's lifecycle phase against a write to its
/// [`WindowState`] binding.
pub const fn transition_declared_window<Id: Copy>(
    phase: &mut DeclaredWindowPhase<Id>,
    target: WindowState,
) -> DeclaredWindowAction<Id> {
    match (*phase, target) {
        (DeclaredWindowPhase::Closed, WindowState::Closed) => DeclaredWindowAction::None,
        (DeclaredWindowPhase::Closed, _) => {
            *phase = DeclaredWindowPhase::PendingOpen;
            DeclaredWindowAction::QueueOpen
        }
        (DeclaredWindowPhase::PendingOpen, WindowState::Closed) => {
            *phase = DeclaredWindowPhase::Closed;
            DeclaredWindowAction::None
        }
        (DeclaredWindowPhase::PendingOpen, _) => DeclaredWindowAction::None,
        (DeclaredWindowPhase::Open(id), WindowState::Closed) => DeclaredWindowAction::Close(id),
        (DeclaredWindowPhase::Open(id), WindowState::Normal) => DeclaredWindowAction::Focus(id),
        (DeclaredWindowPhase::Open(id), _) => DeclaredWindowAction::ApplyState(id),
    }
}

struct DeclaredWindow<Id> {
    window: Rc<RootWindow<ParleyEngine>>,
    phase: DeclaredWindowPhase<Id>,
    suppress_state_echo: Rc<Cell<bool>>,
    _state_watch: Retain,
}

pub struct PendingWindow {
    window: Rc<RootWindow<ParleyEngine>>,
    activates: bool,
    declared: Option<DeclaredWindowId>,
}

impl PendingWindow {
    fn application(window: RootWindow<ParleyEngine>) -> Self {
        Self {
            window: Rc::new(window),
            activates: true,
            declared: None,
        }
    }

    fn declared(id: DeclaredWindowId, window: Rc<RootWindow<ParleyEngine>>) -> Self {
        Self {
            window,
            activates: true,
            declared: Some(id),
        }
    }

    #[cfg(any(feature = "menu", feature = "color-picker"))]
    fn popup(window: RootWindow<ParleyEngine>) -> Self {
        Self {
            window: Rc::new(window),
            activates: false,
            declared: None,
        }
    }
}

/// Whether the event loop ends, given the application's last-window policy
/// and how many windows it still owns, mounted or waiting to be mounted.
///
/// Asked at startup, where an application that declares no window and quits
/// after its last one has nothing to run, and again whenever a window closes.
pub const fn ends_event_loop(policy: LastWindowPolicy, open_windows: usize) -> bool {
    match policy {
        LastWindowPolicy::Quit => open_windows == 0,
        LastWindowPolicy::StayResident => false,
    }
}

/// Whether a desktop application should activate at launch.
///
/// Launch activation belongs to a window that is actually shown with
/// [`Activation::OnShow`] at startup. A resident app that mounts no window, or
/// only windows that defer focus (`OnClick`/`Never`), must not pull focus when
/// it launches — a drop-down terminal started at login or by a hotkey daemon is
/// the case this protects.
#[cfg(any(target_os = "macos", test))]
pub fn should_activate_at_launch(windows: &[RootWindow<ParleyEngine>]) -> bool {
    windows.iter().any(|window| {
        window.activation() == Activation::OnShow
            && window.state().snapshot() != WindowState::Closed
    })
}

/// The window's desktop identity as a `(class, instance)` pair.
///
/// `class` is the window's resolved `app_id` — the X11 `WM_CLASS` class part
/// and the Wayland `app_id`; `instance` is the window's `instance_name`,
/// resolving to the `app_id` when undeclared so a window that does not opt in
/// keeps the historical one-name behaviour. `None` when the window and the
/// application both leave the identity unset, so the host's default (the
/// executable name) applies.
#[cfg(any(hydrolysis_wayland_platform, test))]
pub fn window_desktop_identity<C, T>(window: &WindowParts<C, T>) -> Option<(Str, Str)> {
    let class = window.display_app_id();
    (!class.is_empty()).then(|| (class, window.display_instance_name()))
}

/// The window a `MenuItem::CloseWindow` request acts on: the window the
/// dispatch invoked it for — a chord's dispatching window, a popup row's
/// owner — resolved to its host id, provided it still lives. `None` when no
/// window may take the request: the source named no window (`None` in), it is
/// a popup (which owns no close button), or it is already gone. Whether the
/// window may close is the shared close path's check, not this one's.
#[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
pub fn close_window_target<K, W>(
    source: Option<K>,
    popup_ids: &HashSet<K>,
    windows: &HashMap<K, W>,
) -> Option<K>
where
    K: Copy + Eq + Hash,
{
    let native = source?;
    (!popup_ids.contains(&native) && windows.contains_key(&native)).then_some(native)
}

/// Aggregate visibility of the runner's open windows for [`derive_desktop_phase`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopWindowVisibility {
    NoWindows,
    AnyVisible,
    AllOccluded,
}

/// Derives the desktop [`AppPhase`] from suspension, focus, and window
/// occlusion state.
pub const fn derive_desktop_phase(
    suspended: bool,
    has_focused_window: bool,
    visibility: DesktopWindowVisibility,
) -> AppPhase {
    if suspended {
        AppPhase::Background
    } else if has_focused_window {
        AppPhase::Active
    } else if matches!(visibility, DesktopWindowVisibility::AllOccluded) {
        AppPhase::Background
    } else {
        AppPhase::Inactive
    }
}

/// Event-loop wakeups the shared desktop state installs into the environment
/// and declared-window watchers before the loop starts.
pub struct DesktopSignals {
    pub pending_window: Rc<dyn Fn()>,
    pub declared_state_changed: Rc<dyn Fn(DeclaredWindowId)>,
    #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
    pub close_window: Rc<dyn Fn(crate::renderer::WindowId)>,
}

/// Platform host operations called by [`DesktopState`].
pub trait DesktopHost {
    type WindowId: Copy + Eq + Hash + fmt::Debug;
    type PlatformWindow: PaintedWindow;

    /// Runs host startup hooks before pending windows mount. Returning `false`
    /// defers mounting (for example, while Linux waits for the portal's initial
    /// colour-scheme read).
    fn before_mount(&mut self, env: &Environment) -> bool;

    /// Resolves `selector` against the host's current monitors.
    fn resolve_placement_monitor(
        &self,
        selector: MonitorSelector,
        focused_window: Option<Self::WindowId>,
        last_pointer_window: Option<Self::WindowId>,
        windows: &HashMap<Self::WindowId, RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) -> Option<Monitor>;

    /// Creates the host's platform window for `window`. Returning `None` skips
    /// mounting this window (and resets a declared slot back to `Closed`).
    fn create_platform_window(
        &mut self,
        window: &RootWindow<ParleyEngine>,
        env: &Environment,
        activates: bool,
        theme: &Rc<dyn crate::theme::WidgetTheme>,
    ) -> Option<(Self::WindowId, Self::PlatformWindow)>;

    /// Returns the environment a mounted window's content runs under, layering
    /// per-window bindings (such as `WindowSafeArea`) over `base`.
    fn window_env(&self, platform: &Self::PlatformWindow, base: &Environment) -> Environment {
        let _ = platform;
        base.clone()
    }

    /// Maps a host window id to the renderer's [`crate::renderer::WindowId`].
    fn renderer_window_id(&self, id: Self::WindowId) -> crate::renderer::WindowId;

    /// Maps a renderer [`crate::renderer::WindowId`] back to this host's id.
    #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
    fn host_window_id(&self, id: crate::renderer::WindowId) -> Option<Self::WindowId>;

    /// Completes window mounting after the initial semantic rebuild: installs
    /// accessibility adapters, applies activation attributes, and shows/focuses
    /// the window when its initial state is not `Closed`.
    fn finish_window_mount(
        &mut self,
        id: Self::WindowId,
        runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
        activates: bool,
        activation: Activation,
    );

    /// Enqueues a platform close request on `runtime` (matching the title-bar
    /// close button path).
    #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
    fn request_window_close(
        &mut self,
        runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
    );

    /// Focuses an already-mounted window when a declared window's state becomes
    /// `Normal` and its activation policy allows focus.
    fn focus_window(
        &mut self,
        id: Self::WindowId,
        runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
    );

    /// The window's logical screen origin for positioning child popups.
    #[cfg(any(feature = "menu", feature = "color-picker"))]
    fn window_origin(
        &self,
        runtime: &RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
    ) -> HydrolysisWindowOrigin {
        runtime_window_origin(runtime)
    }

    /// Runs host teardown for `id` after its [`RuntimeWindow`] has been removed
    /// from [`DesktopState`]. Taking ownership lets a host defer dropping the
    /// native window handle until after any surrounding state borrow ends.
    fn on_window_removing(
        &mut self,
        id: Self::WindowId,
        runtime: Option<RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    );

    /// Synchronizes host-level aggregate state after windows are reaped or
    /// closed.
    fn on_windows_changed(
        &mut self,
        windows: &HashMap<Self::WindowId, RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    );

    /// Files a required termination when the last-window policy ends the event
    /// loop. Hosts whose termination call synchronously re-enters controller
    /// callbacks override this to defer the request until after the
    /// surrounding state borrow ends.
    fn request_last_window_exit(&mut self, termination: &TerminationHandle) {
        termination.request(TerminationKind::Required);
    }

    /// Handles a permanent surface failure before any window has presented a
    /// frame. Defaults to logging and exiting the process via
    /// [`super::exit_without_gpu`].
    fn on_fatal_gpu_error(&mut self, error: crate::renderer::FrameError) {
        super::exit_without_gpu(error);
    }
}

/// Result of [`DesktopState::assemble`]: the shared desktop state plus the
/// resolved menu-bar signal (for hosts that project a native menu bar).
pub struct AssembledDesktop<Id, W: PaintedWindow> {
    pub state: DesktopState<Id, W>,
    #[cfg(feature = "menu")]
    #[cfg_attr(
        all(hydrolysis_linux, not(test)),
        expect(
            dead_code,
            reason = "hosts that project a native menu bar consume this signal; Linux keeps it assembled for parity"
        )
    )]
    pub menu_items: nami::Computed<Vec<waterui_controls::menu::ResolvedMenuItem>>,
}

/// Shared desktop window management state, independent of the host windowing
/// library.
pub struct DesktopState<Id, W: PaintedWindow> {
    env: Environment,
    theme: Rc<dyn crate::theme::WidgetTheme>,
    fonts: FontCollection,
    declared_windows: Vec<DeclaredWindow<Id>>,
    pending_windows: Vec<PendingWindow>,
    last_window: LastWindowPolicy,
    pending_window_queue: Rc<RefCell<Vec<PendingWindow>>>,
    #[cfg(any(feature = "menu", feature = "color-picker"))]
    popup_window_manager: PopupWindowManager<ParleyEngine>,
    windows: HashMap<Id, RuntimeWindow<W, ParleyEngine>>,
    popup_window_ids: HashSet<Id>,
    #[cfg(feature = "accessibility")]
    accessibility_active: Rc<Cell<bool>>,
    render_diagnostics_config: RenderDiagnosticsConfig,
    #[cfg(test)]
    outside_pointer_presses: u32,
    focused_window: Option<Id>,
    last_pointer_window: Option<Id>,
    termination: TerminationHandle,
    phase: PhaseHandle,
    suspended: bool,
}

/// Inputs to [`DesktopState::assemble`].
pub struct DesktopAssembly<M, T> {
    pub env: Environment,
    #[cfg(feature = "accessibility")]
    pub accessibility_active: Rc<Cell<bool>>,
    pub windows: RootWindows<ParleyEngine>,
    #[cfg(feature = "menu")]
    pub menu_bar: M,
    #[cfg(not(feature = "menu"))]
    pub _menu_bar: std::marker::PhantomData<M>,
    pub last_window: LastWindowPolicy,
    pub termination: Termination,
    pub termination_host: T,
    pub phase: Phase,
    pub signals: DesktopSignals,
}

fn arm_declared_windows<Id>(
    initial: Vec<RootWindow<ParleyEngine>>,
    on_changed: &Rc<dyn Fn(DeclaredWindowId)>,
) -> (Vec<DeclaredWindow<Id>>, Vec<PendingWindow>) {
    let mut declared_windows = Vec::with_capacity(initial.len());
    let mut pending_windows = Vec::new();
    for (index, window) in initial.into_iter().enumerate() {
        let id = DeclaredWindowId(index);
        let window = Rc::new(window);
        let suppress_state_echo = Rc::new(Cell::new(false));
        let on_changed = Rc::clone(on_changed);
        let watch_suppress = Rc::clone(&suppress_state_echo);
        let state_watch = Retain::new(window.state().watch(move |_| {
            if !watch_suppress.get() {
                on_changed(id);
            }
        }));
        let phase = if window.state().snapshot() == WindowState::Closed {
            DeclaredWindowPhase::Closed
        } else {
            pending_windows.push(PendingWindow::declared(id, Rc::clone(&window)));
            DeclaredWindowPhase::PendingOpen
        };
        declared_windows.push(DeclaredWindow {
            window,
            phase,
            suppress_state_echo,
            _state_watch: state_watch,
        });
    }
    (declared_windows, pending_windows)
}

struct ConnectedOpeners {
    pending_window_queue: Rc<RefCell<Vec<PendingWindow>>>,
    #[cfg(any(feature = "menu", feature = "color-picker"))]
    popup_window_manager: PopupWindowManager<ParleyEngine>,
}

fn connect_window_openers(
    channels: Vec<super::window::RootChannelConnector<ParleyEngine>>,
    pending_window: &Rc<dyn Fn()>,
) -> ConnectedOpeners {
    let pending_window_queue = Rc::new(RefCell::new(Vec::new()));
    let app_window_opener: Rc<dyn Fn(RootWindow<ParleyEngine>)> = Rc::new({
        let pending_window_queue = Rc::clone(&pending_window_queue);
        let pending_window = Rc::clone(pending_window);
        move |window| {
            pending_window_queue
                .borrow_mut()
                .push(PendingWindow::application(window));
            pending_window();
        }
    });
    RootWindows::connect_channels(channels, &app_window_opener);

    #[cfg(any(feature = "menu", feature = "color-picker"))]
    let popup_window_manager = PopupWindowManager::from_opener(Rc::new({
        let pending_window_queue = Rc::clone(&pending_window_queue);
        let pending_window = Rc::clone(pending_window);
        move |window| {
            pending_window_queue
                .borrow_mut()
                .push(PendingWindow::popup(window));
            pending_window();
        }
    }));
    ConnectedOpeners {
        pending_window_queue,
        #[cfg(any(feature = "menu", feature = "color-picker"))]
        popup_window_manager,
    }
}

/// Host environment assembled before invoking the application factory.
pub struct PreparedDesktopEnvironment {
    pub env: Environment,
    #[cfg(feature = "accessibility")]
    pub accessibility_active: Rc<Cell<bool>>,
}

/// Assembles platform signals, host services, framework baseline derivations,
/// `style`'s tokens, and `caller_env` overlays BEFORE invoking `app(env)`.
pub fn prepare_desktop_environment<A: IntoSignal<ColorScheme>>(
    caller_env: &Environment,
    style: &impl crate::Style,
    appearance: A,
    reduce_motion: ReduceMotion,
    #[cfg(hydrolysis_inspector)] inspector: Option<
        waterui_backend_core::inspector::InspectorRuntime,
    >,
) -> PreparedDesktopEnvironment {
    let mut host_env = Environment::new();
    #[cfg(hydrolysis_inspector)]
    waterui_backend_core::inspector::install(&mut host_env, inspector);
    #[cfg(any(test, hydrolysis_platform_services))]
    super::install_platform_services(&mut host_env);
    #[cfg(feature = "menu")]
    host_env.insert(HydrolysisTextContextMenuMode::Overlay);

    // Every window of the app resolves menu chords through the shared
    // registry: a compositor that hands a popup window keyboard focus routes
    // the menu's chords to that window's dispatch, which must resolve them
    // while the menu is open (water-rs/hydrolysis#247).
    let _ = host_env.get_or_insert_with::<crate::renderer::WindowIdentities, _>(
        crate::renderer::WindowIdentities::default,
    );
    #[cfg(feature = "accessibility")]
    let accessibility_active = Rc::new(Cell::new(false));
    #[cfg(feature = "accessibility")]
    let _ = {
        let active = Rc::clone(&accessibility_active);
        super::install_accessibility_announcer(
            &mut host_env,
            false,
            Some(Rc::new(move || active.get())),
        )
    };
    let _ = host_env
        .get_or_insert_with::<MenuShortcutRegistry<ParleyEngine>, _>(MenuShortcutRegistry::default);
    host_env.insert(reduce_motion);

    let mut env =
        crate::theme::assemble_app_environment(host_env, caller_env, Some(style), appearance);
    waterui_backend_core::install_application_resources(&mut env);
    PreparedDesktopEnvironment {
        env,
        #[cfg(feature = "accessibility")]
        accessibility_active,
    }
}

impl<Id, W> DesktopState<Id, W>
where
    Id: Copy + Eq + Hash + fmt::Debug,
    W: PaintedWindow,
{
    /// Completes desktop state assembly from `parts.env` returned by `app(env)`,
    /// registers window channels, installs termination (`Quit`), `WindowCloser`,
    /// and the menu bar in the required order, and arms declared-window state
    /// watches before the event loop starts.
    pub fn assemble<M, T>(
        assembly: DesktopAssembly<M, T>,
        style: impl crate::Style,
    ) -> AssembledDesktop<Id, W>
    where
        M: AppMenuBar,
        T: TerminationHost + 'static,
    {
        let DesktopAssembly {
            mut env,
            #[cfg(feature = "accessibility")]
            accessibility_active,
            windows: RootWindows { initial, channels },
            #[cfg(feature = "menu")]
            menu_bar,
            #[cfg(not(feature = "menu"))]
                _menu_bar: _,
            last_window,
            termination,
            termination_host,
            phase,
            signals,
        } = assembly;

        let render_diagnostics_config = RenderDiagnosticsConfig::from_env();
        let ConnectedOpeners {
            pending_window_queue,
            #[cfg(any(feature = "menu", feature = "color-picker"))]
            popup_window_manager,
        } = connect_window_openers(channels, &signals.pending_window);

        waterui_backend_core::install_application_resources(&mut env);
        // The application's fonts, discovered once. Every window's renderer is
        // seeded from this collection, and a self-drawn component that typesets
        // text itself reads it out of the environment instead of enumerating the
        // system's fonts for itself.
        let fonts = crate::text::fonts::native_collection(&env);
        fonts.clone().install(&mut env);
        let theme: Rc<dyn crate::theme::WidgetTheme> =
            crate::theme::resolve_runtime_style(&mut env, Rc::new(style));

        // The termination machine installs `Quit` into the composition-root
        // environment and hands its hooks that environment as it stands now.
        let termination = termination.start(&mut env, termination_host);
        let phase = phase.start(&env);

        // A declared `MenuItem::CloseWindow` closes the window it was invoked
        // for through the runner, which owns the windows: the primitive only
        // posts the target's identity to the event loop.
        #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
        env.insert(crate::renderer::WindowCloser::new({
            let close_window = Rc::clone(&signals.close_window);
            move |window| {
                close_window(window);
            }
        }));

        // The app's menu bar resolves after the machine installed `Quit` and
        // the close primitive went in, so a declared `MenuItem::Quit` or
        // `MenuItem::CloseWindow` and `|quit: Quit|` command actions find them.
        #[cfg(feature = "menu")]
        let menu_items = if M::HAS_DECLARED {
            menu_bar.declared().map_or_else(
                || nami::Computed::constant(Vec::new()),
                |menu_bar| super::menu_bar::register_menu_bar::<ParleyEngine>(menu_bar, &env),
            )
        } else {
            nami::Computed::constant(Vec::new())
        };

        let (declared_windows, pending_windows) =
            arm_declared_windows(initial, &signals.declared_state_changed);

        let state = Self {
            env,
            theme,
            fonts,
            declared_windows,
            pending_windows,
            last_window,
            pending_window_queue,
            #[cfg(any(feature = "menu", feature = "color-picker"))]
            popup_window_manager,
            windows: HashMap::new(),
            popup_window_ids: HashSet::new(),
            #[cfg(feature = "accessibility")]
            accessibility_active,
            render_diagnostics_config,
            #[cfg(test)]
            outside_pointer_presses: 0,
            focused_window: None,
            last_pointer_window: None,
            termination,
            phase,
            suspended: false,
        };

        AssembledDesktop {
            state,
            #[cfg(feature = "menu")]
            menu_items,
        }
    }

    pub const fn env(&self) -> &Environment {
        &self.env
    }

    #[cfg(feature = "accessibility")]
    pub const fn accessibility_active(&self) -> &Rc<Cell<bool>> {
        &self.accessibility_active
    }

    #[cfg(any(hydrolysis_appkit, target_os = "windows", test))]
    pub const fn termination(&self) -> &TerminationHandle {
        &self.termination
    }

    #[cfg(any(hydrolysis_linux, test))]
    pub fn request_required_termination(&self) {
        self.termination.request(TerminationKind::Required);
    }

    pub const fn windows(&self) -> &HashMap<Id, RuntimeWindow<W, ParleyEngine>> {
        &self.windows
    }

    pub const fn windows_mut(&mut self) -> &mut HashMap<Id, RuntimeWindow<W, ParleyEngine>> {
        &mut self.windows
    }

    #[cfg(any(hydrolysis_appkit, hydrolysis_win32))]
    pub fn is_popup(&self, id: Id) -> bool {
        self.popup_window_ids.contains(&id)
    }

    #[cfg(any(hydrolysis_appkit, hydrolysis_win32))]
    pub fn has_open_popups(&self) -> bool {
        !self.popup_window_ids.is_empty()
    }

    #[cfg(test)]
    pub const fn focused_window(&self) -> Option<Id> {
        self.focused_window
    }

    #[cfg(test)]
    pub const fn last_pointer_window(&self) -> Option<Id> {
        self.last_pointer_window
    }

    pub fn has_pending_windows(&self) -> bool {
        !self.pending_window_queue.borrow().is_empty() || !self.pending_windows.is_empty()
    }

    pub fn open_window_count(&self) -> usize {
        let pending_declared = self
            .declared_windows
            .iter()
            .filter(|declared| matches!(declared.phase, DeclaredWindowPhase::PendingOpen))
            .count();
        let pending_imperative = self
            .pending_windows
            .iter()
            .filter(|pending| pending.declared.is_none())
            .count()
            + self
                .pending_window_queue
                .borrow()
                .iter()
                .filter(|pending| pending.declared.is_none())
                .count();
        self.windows.len() + pending_declared + pending_imperative
    }

    /// Whether the application's last-window policy says a runner with no
    /// window left should stop now.
    pub fn should_exit_after_last_window_closed(&self) -> bool {
        ends_event_loop(self.last_window, self.open_window_count())
    }

    /// Files a required termination when the application's last-window policy
    /// says a runner with no window left stops.
    #[cfg(any(target_os = "windows", test))]
    pub fn exit_if_last_window_closed(&self) {
        if self.should_exit_after_last_window_closed() {
            self.termination.request(TerminationKind::Required);
        }
    }

    fn exit_if_last_window_closed_with<H: DesktopHost<WindowId = Id, PlatformWindow = W>>(
        &self,
        host: &mut H,
    ) {
        if self.should_exit_after_last_window_closed() {
            host.request_last_window_exit(&self.termination);
        }
    }

    fn create_window_renderer(&self) -> HydrolysisRenderer<ParleyEngine> {
        let text = ParleyEngine::from_collection(&self.fonts, FontFamilyResolution::Lenient);
        #[cfg_attr(
            not(any(feature = "menu", feature = "color-picker")),
            expect(
                unused_mut,
                reason = "renderer is only mutated when menu or color-picker attaches popup_window_manager"
            )
        )]
        let mut renderer = HydrolysisRenderer::with_engine(Rc::clone(&self.theme), text);
        #[cfg(any(feature = "menu", feature = "color-picker"))]
        renderer.set_popup_window_manager(self.popup_window_manager.clone());
        renderer
    }

    fn create_runtime_window<H: DesktopHost<WindowId = Id, PlatformWindow = W>>(
        &mut self,
        host: &mut H,
        pending: PendingWindow,
    ) -> Option<(Id, RuntimeWindow<W, ParleyEngine>)> {
        let PendingWindow {
            window, activates, ..
        } = pending;
        let activation = window.activation();
        // `Window::placement` resolves each time the window is shown —
        // including when a closed declared window reopens — so the resolved
        // rect is written into `frame` here, before host window creation reads
        // it.
        if let Some(placement) = window.placement()
            && let Some(monitor) = host.resolve_placement_monitor(
                placement.monitor(),
                self.focused_window,
                self.last_pointer_window,
                &self.windows,
            )
        {
            window.frame().set((placement.place())(&monitor));
        }

        let (id, mut platform) =
            host.create_platform_window(&window, &self.env, activates, &self.theme)?;
        let window_env = host.window_env(&platform, &self.env);
        platform.apply_properties(&window);
        let renderer = self.create_window_renderer();
        let closable = window.is_closable();
        window.arm_close_requests(&window_env);
        let mut runtime = RuntimeWindow::new_painted(
            window,
            platform,
            renderer,
            self.render_diagnostics_config,
            &window_env,
        );
        runtime.renderer.set_window_id(host.renderer_window_id(id));
        runtime.renderer.set_window_closable(closable);
        if !activates {
            self.popup_window_ids.insert(id);
        }
        let _ = pump_window_semantics(&mut runtime, &window_env);
        host.finish_window_mount(id, &mut runtime, activates, activation);
        Some((id, runtime))
    }

    /// Mounts every queued pending window (declared, imperative, and popup).
    pub fn mount_pending_windows<H: DesktopHost<WindowId = Id, PlatformWindow = W>>(
        &mut self,
        host: &mut H,
    ) {
        if !host.before_mount(&self.env) {
            return;
        }
        let mut pending = mem::take(&mut self.pending_windows);
        pending.extend(self.pending_window_queue.borrow_mut().drain(..));
        for pending in pending {
            let declared = pending.declared;
            if let Some(declared_id) = declared {
                let entry = &mut self.declared_windows[declared_id.0];
                if !matches!(entry.phase, DeclaredWindowPhase::PendingOpen)
                    || entry.window.state().snapshot() == WindowState::Closed
                {
                    if matches!(entry.phase, DeclaredWindowPhase::PendingOpen) {
                        entry.phase = DeclaredWindowPhase::Closed;
                    }
                    continue;
                }
            }
            let Some((id, mut runtime)) = self.create_runtime_window(host, pending) else {
                if let Some(declared_id) = declared {
                    self.declared_windows[declared_id.0].phase = DeclaredWindowPhase::Closed;
                }
                continue;
            };
            if let Some(declared_id) = declared {
                let entry = &mut self.declared_windows[declared_id.0];
                runtime.set_suppress_state_echo(Rc::clone(&entry.suppress_state_echo));
                entry.phase = DeclaredWindowPhase::Open(id);
            }
            self.windows.insert(id, runtime);
        }
    }

    /// Reconciles an app-declared window against its current [`WindowState`]:
    /// creates a fresh platform window on `Closed -> open`, restores and
    /// focuses an already-open window on `Normal`, applies non-closing state
    /// changes immediately, and reaps the platform window on `Closed` while
    /// keeping the declaration armed.
    pub fn reconcile_declared_window<H: DesktopHost<WindowId = Id, PlatformWindow = W>>(
        &mut self,
        host: &mut H,
        declared_id: DeclaredWindowId,
    ) {
        let target = self.declared_windows[declared_id.0]
            .window
            .state()
            .snapshot();
        let action =
            transition_declared_window(&mut self.declared_windows[declared_id.0].phase, target);
        match action {
            DeclaredWindowAction::None => {
                if target == WindowState::Closed {
                    self.exit_if_last_window_closed_with(host);
                }
            }
            DeclaredWindowAction::QueueOpen => {
                let window = Rc::clone(&self.declared_windows[declared_id.0].window);
                self.pending_windows
                    .push(PendingWindow::declared(declared_id, window));
                self.mount_pending_windows(host);
            }
            DeclaredWindowAction::Focus(window_id) => {
                if let Some(runtime) = self.windows.get_mut(&window_id) {
                    runtime.platform.apply_properties(&runtime.window);
                    if runtime.window.activation() != Activation::Never {
                        host.focus_window(window_id, runtime);
                    }
                }
            }
            DeclaredWindowAction::ApplyState(window_id) => {
                if let Some(runtime) = self.windows.get_mut(&window_id) {
                    runtime.platform.apply_properties(&runtime.window);
                }
            }
            DeclaredWindowAction::Close(window_id) => {
                self.reap_closed_window(host, window_id);
            }
        }
    }

    /// Dispatches queued platform input events for `runtime` with the host's
    /// popup-origin environment.
    pub fn handle_runtime_input_events<H: DesktopHost<WindowId = Id, PlatformWindow = W>>(
        runtime: &mut RuntimeWindow<W, ParleyEngine>,
        env: &Environment,
        host: &H,
    ) -> bool {
        handle_input_events_with(runtime, env, |runtime, env| {
            #[cfg(any(feature = "menu", feature = "color-picker"))]
            {
                env.extending(host.window_origin(runtime))
            }
            #[cfg(not(any(feature = "menu", feature = "color-picker")))]
            {
                let _ = (runtime, host);
                env.clone()
            }
        })
    }

    /// A declared `MenuItem::CloseWindow` asks `source` to close through the
    /// window's ordinary close path, so closing the last one still follows the
    /// [`LastWindowPolicy`].
    #[cfg(any(test, all(hydrolysis_closable_windows, feature = "menu")))]
    pub fn close_window<H: DesktopHost<WindowId = Id, PlatformWindow = W>>(
        &mut self,
        host: &mut H,
        source: crate::renderer::WindowId,
    ) {
        let Some(window_id) = close_window_target(
            host.host_window_id(source),
            &self.popup_window_ids,
            &self.windows,
        ) else {
            return;
        };
        let runtime = self
            .windows
            .get_mut(&window_id)
            .expect("close_window_target only names a window in `self.windows`");
        let window_env = host.window_env(&runtime.platform, &self.env);
        // The request lands in the window's own event queue, so it takes the
        // identical path the title-bar close button takes — its `closable`
        // check lives there, in the one close path.
        host.request_window_close(runtime);
        if Self::handle_runtime_input_events(runtime, &window_env, host) {
            self.reap_closed_window(host, window_id);
        }
    }

    /// Applies reactive window properties and removes any window whose state
    /// became [`WindowState::Closed`].
    pub fn remove_closed_windows<H: DesktopHost<WindowId = Id, PlatformWindow = W>>(
        &mut self,
        host: &mut H,
    ) {
        let mut close_ids = Vec::new();
        for (id, runtime) in &mut self.windows {
            runtime.platform.apply_properties(&runtime.window);
            if runtime.window.state().snapshot() == WindowState::Closed {
                close_ids.push(*id);
            }
        }

        for id in close_ids {
            self.remove_window_entry(host, id);
        }

        host.on_windows_changed(&self.windows);
        self.exit_if_last_window_closed_with(host);
    }

    fn remove_window_entry<H: DesktopHost<WindowId = Id, PlatformWindow = W>>(
        &mut self,
        host: &mut H,
        window_id: Id,
    ) {
        let removed = self.windows.remove(&window_id);
        if self.focused_window == Some(window_id) {
            self.focused_window = None;
        }
        if self.last_pointer_window == Some(window_id) {
            self.last_pointer_window = None;
        }
        self.popup_window_ids.remove(&window_id);
        for declared in &mut self.declared_windows {
            if matches!(declared.phase, DeclaredWindowPhase::Open(open_id) if open_id == window_id)
            {
                declared.phase = DeclaredWindowPhase::Closed;
            }
        }
        host.on_window_removing(window_id, removed);
        self.sync_app_phase();
    }

    /// Removes a window whose close ran, returns any matching app-declared slot
    /// to `Closed` ready to reopen, and applies the last-window policy.
    pub fn reap_closed_window<H: DesktopHost<WindowId = Id, PlatformWindow = W>>(
        &mut self,
        host: &mut H,
        window_id: Id,
    ) {
        self.remove_window_entry(host, window_id);
        host.on_windows_changed(&self.windows);
        self.exit_if_last_window_closed_with(host);
    }

    /// Ends a window whose surface failed for good. When no window on the
    /// runner's GPU context ever presented a frame, delegates to
    /// [`DesktopHost::on_fatal_gpu_error`].
    pub fn end_failed_window<H: DesktopHost<WindowId = Id, PlatformWindow = W>>(
        &mut self,
        host: &mut H,
        window_id: Id,
        error: crate::renderer::FrameError,
    ) {
        if self
            .windows
            .values()
            .all(|runtime| runtime.presented_frames == 0)
        {
            host.on_fatal_gpu_error(error);
            return;
        }
        tracing::error!(
            "{:#}; the window cannot render and is closed",
            waterui_core::Error::from(error)
        );
        self.reap_closed_window(host, window_id);
    }

    /// Records a raw device-level pointer press (for hosts that detect presses
    /// outside every app window by balancing device presses against window
    /// presses).
    #[cfg(test)]
    pub const fn note_device_pointer_press(&mut self) {
        self.outside_pointer_presses += 1;
    }

    /// Records a pointer press that landed on one of the application's windows,
    /// cancelling one raw device-level press.
    #[cfg(test)]
    pub const fn note_window_pointer_press(&mut self) {
        self.outside_pointer_presses = self.outside_pointer_presses.saturating_sub(1);
    }

    /// Dismisses every open popup window if any raw device-level pointer press
    /// went unmatched by a window-level press.
    #[cfg(test)]
    pub fn dismiss_popups_if_outside_pressed(&mut self) {
        if self.outside_pointer_presses > 0 {
            self.outside_pointer_presses = 0;
            self.dismiss_all_popups();
        }
    }

    /// Closes every currently open popup window.
    pub fn dismiss_all_popups(&self) {
        for id in &self.popup_window_ids {
            if let Some(runtime) = self.windows.get(id) {
                runtime.window.state().set(WindowState::Closed);
            }
        }
    }

    /// Records a window focus change.
    pub fn note_window_focus(&mut self, window_id: Id, focused: bool) {
        if focused {
            self.focused_window = Some(window_id);
        } else if self.focused_window == Some(window_id) {
            self.focused_window = None;
        }
    }

    /// Records the window a pointer event last arrived on.
    pub const fn note_pointer_window(&mut self, window_id: Id) {
        self.last_pointer_window = Some(window_id);
    }

    /// Updates suspension state and returns the previous value.
    #[cfg(test)]
    pub const fn set_suspended(&mut self, suspended: bool) -> bool {
        mem::replace(&mut self.suspended, suspended)
    }

    /// Recomputes and reports the current desktop [`AppPhase`] from suspension,
    /// focus, and window occlusion state.
    pub fn sync_app_phase(&self) {
        let visibility = if self.windows.is_empty() {
            DesktopWindowVisibility::NoWindows
        } else if self
            .windows
            .values()
            .all(|runtime| runtime.platform.is_occluded())
        {
            DesktopWindowVisibility::AllOccluded
        } else {
            DesktopWindowVisibility::AnyVisible
        };
        let next = derive_desktop_phase(self.suspended, self.focused_window.is_some(), visibility);
        self.phase.set_phase(next);
    }

    /// Schedules refreshes for any mounted window whose renderer accumulated
    /// cross-window structure marks.
    pub fn flush_cross_window_rebuild_requests(&mut self) {
        for runtime in self.windows.values_mut() {
            if runtime.renderer.has_structure_marks() {
                runtime.request_refresh();
                runtime.request_redraw();
                runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
            }
        }
    }

    /// Advances gestures and scheduled work across all mounted windows and
    /// returns the earliest deadline to wake for.
    #[cfg(test)]
    pub fn advance_windows(&mut self, now: Instant) -> Option<Instant> {
        let mut next_deadline: Option<Instant> = None;
        for runtime in self.windows.values_mut() {
            if let Some(deadline) = advance_runtime(runtime, &self.env, now) {
                next_deadline =
                    Some(next_deadline.map_or(deadline, |existing| existing.min(deadline)));
            }
        }
        next_deadline
    }
}
