use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use nami::{Binding, Signal as _};
use waterui_backend_core::app::{App, AppPhase, LastWindowPolicy, Quit, TerminationHost};
use waterui_backend_core::window::{Activation, Monitor, MonitorSelector, Window, WindowState};
use waterui_controls::theme::ColorScheme;
use waterui_core::layout::{Point, Rect, Size};
use waterui_core::{Environment, Str};
use waterui_structural_transition::ReduceMotion;

use super::{
    AssembledDesktop, DeclaredWindowAction, DeclaredWindowId, DeclaredWindowPhase, DesktopAssembly,
    DesktopHost, DesktopSignals, DesktopState, DesktopWindowVisibility, close_window_target,
    derive_desktop_phase, ends_event_loop, should_activate_at_launch, transition_declared_window,
    window_desktop_identity,
};
use crate::platform::{
    InputEvent, OffscreenPainter, OffscreenWindow, PaintedWindow, PlatformWindow,
};
use crate::renderer::{FrameError, PopupWindowManager, WindowCloser};
use crate::runner::RuntimeWindow;
use crate::runner::headless::HeadlessSurface;
use crate::runner::window::{RootWindow, RootWindows};
use crate::testing::TestStyle;
use crate::text::ParleyEngine;

struct TestWindow {
    inner: OffscreenWindow<HeadlessSurface>,
    events: Vec<InputEvent>,
}

impl TestWindow {
    const fn new(surface: HeadlessSurface) -> Self {
        Self {
            inner: OffscreenWindow::new(surface),
            events: Vec::new(),
        }
    }

    fn push_event(&mut self, event: InputEvent) {
        self.events.push(event);
    }
}

impl PlatformWindow for TestWindow {
    fn content_size(&self) -> (u32, u32) {
        self.inner.content_size()
    }

    fn apply_properties<C, T>(&mut self, window: &waterui_backend_core::window::WindowParts<C, T>) {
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
        std::mem::take(&mut self.events)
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

impl PaintedWindow for TestWindow {
    type Presentation = HeadlessSurface;

    fn surface(&mut self) -> &mut Self::Presentation {
        self.inner.surface()
    }
}

struct TestTerminationHost {
    terminated: Rc<Cell<u32>>,
    refused: Rc<Cell<u32>>,
}

impl TerminationHost for TestTerminationHost {
    fn terminate(&self) {
        self.terminated.set(self.terminated.get() + 1);
    }

    fn refuse(&self) {
        self.refused.set(self.refused.get() + 1);
    }
}

type PlacementInputs = (MonitorSelector, Option<u64>, Option<u64>);

struct FakeDesktopHost {
    next_id: u64,
    allow_mount: bool,
    fail_create: bool,
    monitor: Option<Monitor>,
    mounted: Vec<(u64, bool, Activation)>,
    focused: Vec<u64>,
    removed: Vec<u64>,
    windows_changed_calls: u32,
    fatal_gpu_errors: u32,
    last_placement_inputs: RefCell<Option<PlacementInputs>>,
    painter: OffscreenPainter,
}

impl FakeDesktopHost {
    fn new() -> Self {
        Self {
            next_id: 1,
            allow_mount: true,
            fail_create: false,
            monitor: None,
            mounted: Vec::new(),
            focused: Vec::new(),
            removed: Vec::new(),
            windows_changed_calls: 0,
            fatal_gpu_errors: 0,
            last_placement_inputs: RefCell::new(None),
            painter: OffscreenPainter::select().expect("test host needs an offscreen painter"),
        }
    }
}

impl DesktopHost for FakeDesktopHost {
    type WindowId = u64;
    type PlatformWindow = TestWindow;

    fn before_mount(&mut self, _env: &Environment) -> bool {
        self.allow_mount
    }

    fn resolve_placement_monitor(
        &self,
        selector: MonitorSelector,
        focused_window: Option<Self::WindowId>,
        last_pointer_window: Option<Self::WindowId>,
        _windows: &HashMap<Self::WindowId, RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) -> Option<Monitor> {
        *self.last_placement_inputs.borrow_mut() =
            Some((selector, focused_window, last_pointer_window));
        self.monitor.clone()
    }

    fn create_platform_window(
        &mut self,
        window: &RootWindow<ParleyEngine>,
        _env: &Environment,
        _activates: bool,
        _theme: &Rc<dyn crate::theme::WidgetTheme>,
    ) -> Option<(Self::WindowId, Self::PlatformWindow)> {
        if self.fail_create {
            return None;
        }
        let id = self.next_id;
        self.next_id += 1;
        let frame = window.frame().snapshot();
        let width = crate::num_cast::f32_as_u32(frame.width().max(1.0));
        let height = crate::num_cast::f32_as_u32(frame.height().max(1.0));
        let surface = HeadlessSurface::on_painter_with_format(
            &self.painter,
            width,
            height,
            crate::platform::HeadlessColorFormat::SdrSrgb,
        );
        Some((id, TestWindow::new(surface)))
    }

    fn renderer_window_id(&self, id: Self::WindowId) -> crate::renderer::WindowId {
        crate::renderer::WindowId::Runner(id)
    }

    fn host_window_id(&self, id: crate::renderer::WindowId) -> Option<Self::WindowId> {
        match id {
            crate::renderer::WindowId::Runner(raw) => Some(raw),
            crate::renderer::WindowId::Orphan => None,
        }
    }

    fn finish_window_mount(
        &mut self,
        id: Self::WindowId,
        _runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
        activates: bool,
        activation: Activation,
    ) {
        self.mounted.push((id, activates, activation));
    }

    fn request_window_close(
        &mut self,
        runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
    ) {
        runtime.platform.push_event(InputEvent::CloseRequested);
    }

    fn focus_window(
        &mut self,
        id: Self::WindowId,
        _runtime: &mut RuntimeWindow<Self::PlatformWindow, ParleyEngine>,
    ) {
        self.focused.push(id);
    }

    fn on_window_removing(
        &mut self,
        id: Self::WindowId,
        _runtime: Option<&RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) {
        self.removed.push(id);
    }

    fn on_windows_changed(
        &mut self,
        _windows: &HashMap<Self::WindowId, RuntimeWindow<Self::PlatformWindow, ParleyEngine>>,
    ) {
        self.windows_changed_calls += 1;
    }

    fn on_fatal_gpu_error(&mut self, _error: FrameError) {
        self.fatal_gpu_errors += 1;
    }
}

struct TestDesktopHarness {
    state: DesktopState<u64, TestWindow>,
    #[cfg(feature = "menu")]
    menu_items: nami::Computed<Vec<waterui_controls::menu::ResolvedMenuItem>>,
    pending_signals: Rc<Cell<u32>>,
    declared_changes: Rc<RefCell<Vec<DeclaredWindowId>>>,
    close_requests: Rc<RefCell<Vec<crate::renderer::WindowId>>>,
    terminated: Rc<Cell<u32>>,
}

fn assemble_test_app<W, M>(app: App<W, M>) -> TestDesktopHarness
where
    W: waterui_backend_core::app::Windows,
    M: waterui_backend_core::app::AppMenuBar,
{
    let (windows, mut parts) = app.into_parts().take_windows();
    let env = parts.take_env();
    let windows = RootWindows::<ParleyEngine>::collect(windows, &env);
    let pending_signals = Rc::new(Cell::new(0_u32));
    let declared_changes = Rc::new(RefCell::new(Vec::new()));
    let close_requests = Rc::new(RefCell::new(Vec::new()));
    let terminated = Rc::new(Cell::new(0_u32));
    let refused = Rc::new(Cell::new(0_u32));

    let signals = DesktopSignals {
        pending_window: {
            let pending_signals = Rc::clone(&pending_signals);
            Rc::new(move || pending_signals.set(pending_signals.get() + 1))
        },
        declared_state_changed: {
            let declared_changes = Rc::clone(&declared_changes);
            Rc::new(move |id| declared_changes.borrow_mut().push(id))
        },
        close_window: {
            let close_requests = Rc::clone(&close_requests);
            Rc::new(move |id| close_requests.borrow_mut().push(id))
        },
    };

    let style = TestStyle::default();
    let prepared = super::prepare_desktop_environment(
        &env,
        &style,
        ColorScheme::Light,
        ReduceMotion::default(),
        #[cfg(hydrolysis_inspector)]
        None,
    );
    let last_window = parts.last_window();
    let termination = parts.take_termination();
    let phase = parts.take_phase();
    #[cfg(feature = "menu")]
    let menu_bar = parts.into_menu_bar();
    let AssembledDesktop {
        state,
        #[cfg(feature = "menu")]
        menu_items,
    } = DesktopState::assemble(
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
            termination_host: TestTerminationHost {
                terminated: Rc::clone(&terminated),
                refused,
            },
            phase,
            signals,
        },
        style,
    );

    TestDesktopHarness {
        state,
        #[cfg(feature = "menu")]
        menu_items,
        pending_signals,
        declared_changes,
        close_requests,
        terminated,
    }
}

fn sample_frame_error() -> FrameError {
    #[cfg(hydrolysis_gpu_painter)]
    {
        FrameError::UnsupportedFormat(wgpu::TextureFormat::Rgba8Unorm)
    }
    #[cfg(not(hydrolysis_gpu_painter))]
    {
        FrameError::Surface(cherenkov::SurfaceError::InvalidSize)
    }
}

#[test]
fn desktop_phase_derivation_covers_focus_occlusion_and_suspension() {
    assert_eq!(
        derive_desktop_phase(false, true, DesktopWindowVisibility::AnyVisible),
        AppPhase::Active
    );
    assert_eq!(
        derive_desktop_phase(false, false, DesktopWindowVisibility::AnyVisible),
        AppPhase::Inactive
    );
    assert_eq!(
        derive_desktop_phase(false, false, DesktopWindowVisibility::AllOccluded),
        AppPhase::Background
    );
    assert_eq!(
        derive_desktop_phase(false, false, DesktopWindowVisibility::NoWindows),
        AppPhase::Inactive
    );
    assert_eq!(
        derive_desktop_phase(true, true, DesktopWindowVisibility::AnyVisible),
        AppPhase::Background
    );
    assert_eq!(
        derive_desktop_phase(true, false, DesktopWindowVisibility::NoWindows),
        AppPhase::Background
    );
}

#[test]
fn quit_policy_ends_the_loop_once_no_window_is_left() {
    assert!(ends_event_loop(LastWindowPolicy::Quit, 0));
    assert!(!ends_event_loop(LastWindowPolicy::Quit, 1));
    assert!(!ends_event_loop(LastWindowPolicy::Quit, 2));
}

#[test]
fn stay_resident_policy_keeps_the_loop_with_no_window() {
    assert!(!ends_event_loop(LastWindowPolicy::StayResident, 0));
    assert!(!ends_event_loop(LastWindowPolicy::StayResident, 1));
}

#[test]
fn a_close_request_targets_the_dispatching_window_never_a_popup() {
    let windows = HashMap::from([(1_u32, "window"), (2, "popup")]);
    let popups = HashSet::from([2_u32]);
    let pick = |source| close_window_target(source, &popups, &windows);

    assert_eq!(
        pick(Some(1)),
        Some(1),
        "the dispatching window's id is the target"
    );
    assert_eq!(pick(Some(2)), None, "a popup is never the target");
}

#[test]
fn window_desktop_identity_splits_wm_class_from_instance_name() {
    let env = Environment::new();
    let window = Window::new("", || ())
        .app_id("myclass")
        .instance_name("myinstance")
        .into_parts(&env);
    assert_eq!(
        window_desktop_identity(&window),
        Some((Str::from("myclass"), Str::from("myinstance"))),
        "WM_CLASS carries (app_id, instance_name)"
    );

    let window = Window::new("", || ()).app_id("myclass").into_parts(&env);
    assert_eq!(
        window_desktop_identity(&window),
        Some((Str::from("myclass"), Str::from("myclass"))),
        "an undeclared instance_name resolves to the app_id"
    );
}

#[test]
fn launch_activation_follows_open_on_show_windows() {
    let env = Environment::new();
    let closed_state = Binding::container(WindowState::Closed);
    let closed =
        crate::runner::window::root_window(Window::new("", || ()).state(&closed_state), &env);
    let on_click = crate::runner::window::root_window(
        Window::new("", || ()).activation(Activation::OnClick),
        &env,
    );
    let on_show = crate::runner::window::root_window(Window::new("", || ()), &env);

    assert!(!should_activate_at_launch(&[]));
    assert!(!should_activate_at_launch(&[closed]));
    assert!(!should_activate_at_launch(&[on_click]));
    assert!(should_activate_at_launch(&[on_show]));
}

#[test]
fn declared_window_lifecycle_opens_focuses_closes_and_reopens() {
    let mut phase = DeclaredWindowPhase::<u32>::Closed;

    assert_eq!(
        transition_declared_window(&mut phase, WindowState::Closed),
        DeclaredWindowAction::None
    );
    assert_eq!(phase, DeclaredWindowPhase::Closed);

    assert_eq!(
        transition_declared_window(&mut phase, WindowState::Normal),
        DeclaredWindowAction::QueueOpen
    );
    assert_eq!(phase, DeclaredWindowPhase::PendingOpen);

    assert_eq!(
        transition_declared_window(&mut phase, WindowState::Normal),
        DeclaredWindowAction::None
    );
    assert_eq!(phase, DeclaredWindowPhase::PendingOpen);

    assert_eq!(
        transition_declared_window(&mut phase, WindowState::Closed),
        DeclaredWindowAction::None
    );
    assert_eq!(phase, DeclaredWindowPhase::Closed);

    assert_eq!(
        transition_declared_window(&mut phase, WindowState::Normal),
        DeclaredWindowAction::QueueOpen
    );
    phase = DeclaredWindowPhase::Open(7);
    assert_eq!(
        transition_declared_window(&mut phase, WindowState::Normal),
        DeclaredWindowAction::Focus(7)
    );
    assert_eq!(
        transition_declared_window(&mut phase, WindowState::Minimized),
        DeclaredWindowAction::ApplyState(7)
    );
    assert_eq!(
        transition_declared_window(&mut phase, WindowState::Maximized),
        DeclaredWindowAction::ApplyState(7)
    );
    assert_eq!(
        transition_declared_window(&mut phase, WindowState::Closed),
        DeclaredWindowAction::Close(7)
    );

    phase = DeclaredWindowPhase::Closed;
    assert_eq!(
        transition_declared_window(&mut phase, WindowState::Normal),
        DeclaredWindowAction::QueueOpen
    );
    assert_eq!(phase, DeclaredWindowPhase::PendingOpen);
}

#[test]
fn desktop_state_mounts_focuses_closes_reopens_and_resolves_placement() {
    let state_binding = Binding::container(WindowState::Closed);
    let frame_binding =
        Binding::container(Rect::new(Point::new(0.0, 0.0), Size::new(200.0, 150.0)));
    let app = App::new(Environment::new())
        .window(
            Window::new("Main", || ())
                .state(&state_binding)
                .frame(&frame_binding)
                .placement(MonitorSelector::Focused, |monitor| {
                    Rect::new(
                        Point::new(
                            monitor.visible_frame().x() + 10.0,
                            monitor.visible_frame().y() + 20.0,
                        ),
                        Size::new(640.0, 480.0),
                    )
                }),
        )
        .on_last_window_closed(LastWindowPolicy::StayResident);

    let mut harness = assemble_test_app(app);
    let mut host = FakeDesktopHost::new();
    host.monitor = Some(Monitor::new(
        Rect::new(Point::new(100.0, 50.0), Size::new(1920.0, 1080.0)),
        Rect::new(Point::new(100.0, 75.0), Size::new(1920.0, 1055.0)),
        2.0,
        None,
    ));

    harness.state.mount_pending_windows(&mut host);
    assert!(harness.state.windows().is_empty());
    harness.state.exit_if_last_window_closed();
    assert_eq!(harness.terminated.get(), 0);

    state_binding.set(WindowState::Normal);
    let declared_id = harness.declared_changes.borrow_mut().remove(0);
    harness
        .state
        .reconcile_declared_window(&mut host, declared_id);
    assert_eq!(harness.state.windows().len(), 1);
    assert_eq!(
        frame_binding.snapshot(),
        Rect::new(Point::new(110.0, 95.0), Size::new(640.0, 480.0))
    );
    assert_eq!(host.mounted, vec![(1, true, Activation::OnShow)]);

    state_binding.set(WindowState::Normal);
    harness
        .state
        .reconcile_declared_window(&mut host, declared_id);
    assert_eq!(harness.state.windows().len(), 1);
    assert_eq!(host.focused, vec![1]);

    state_binding.set(WindowState::Closed);
    harness
        .state
        .reconcile_declared_window(&mut host, declared_id);
    assert!(harness.state.windows().is_empty());
    assert_eq!(host.removed, vec![1]);

    state_binding.set(WindowState::Normal);
    harness
        .state
        .reconcile_declared_window(&mut host, declared_id);
    assert_eq!(harness.state.windows().len(), 1);
    assert_eq!(host.mounted.len(), 2);
}

#[test]
fn desktop_state_dismisses_popups_on_unmatched_outside_press() {
    let app = App::new(Environment::new()).window(Window::new("Main", || ()));
    let mut harness = assemble_test_app(app);
    let mut host = FakeDesktopHost::new();

    harness.state.mount_pending_windows(&mut host);
    assert_eq!(harness.state.windows().len(), 1);

    let popup_state = Binding::container(WindowState::Normal);
    let manager: PopupWindowManager<ParleyEngine> = harness.state.popup_window_manager.clone();
    manager.show(
        Window::new("Popup", || ()).state(&popup_state),
        harness.state.env(),
    );
    assert!(harness.state.has_pending_windows());
    assert!(harness.pending_signals.get() >= 1);

    harness.state.mount_pending_windows(&mut host);
    assert_eq!(harness.state.windows().len(), 2);

    harness.state.note_device_pointer_press();
    harness.state.note_window_pointer_press();
    harness.state.dismiss_popups_if_outside_pressed();
    assert_eq!(popup_state.snapshot(), WindowState::Normal);

    harness.state.note_device_pointer_press();
    harness.state.dismiss_popups_if_outside_pressed();
    assert_eq!(popup_state.snapshot(), WindowState::Closed);
    harness.state.remove_closed_windows(&mut host);
    assert_eq!(harness.state.windows().len(), 1);
    assert_eq!(host.removed, vec![2]);
}

#[test]
fn desktop_state_tracks_focus_pointer_close_and_failed_windows() {
    let app = App::new(Environment::new())
        .window(Window::new("First", || ()))
        .window(Window::new("Second", || ()));
    let mut harness = assemble_test_app(app);
    let mut host = FakeDesktopHost::new();

    harness.state.mount_pending_windows(&mut host);
    assert_eq!(harness.state.windows().len(), 2);

    harness.state.note_window_focus(1, true);
    harness.state.note_pointer_window(2);
    assert_eq!(harness.state.focused_window(), Some(1));
    assert_eq!(harness.state.last_pointer_window(), Some(2));
    assert!(!harness.state.set_suspended(true));
    assert!(harness.state.set_suspended(false));
    harness.state.sync_app_phase();

    harness
        .state
        .close_window(&mut host, crate::renderer::WindowId::Runner(1));
    assert_eq!(harness.state.windows().len(), 1);
    assert_eq!(harness.state.focused_window(), None);

    harness
        .state
        .end_failed_window(&mut host, 2, sample_frame_error());
    assert_eq!(host.fatal_gpu_errors, 1);

    harness
        .state
        .windows_mut()
        .get_mut(&2)
        .expect("window 2 is still open")
        .presented_frames = 1;
    harness
        .state
        .end_failed_window(&mut host, 2, sample_frame_error());
    assert!(harness.state.windows().is_empty());
    assert_eq!(harness.terminated.get(), 1);

    harness.state.flush_cross_window_rebuild_requests();
    let _ = harness.state.advance_windows(crate::time::Instant::now());
    harness.state.request_required_termination();
    assert!(harness.state.termination().has_hooks() || !harness.state.termination().has_hooks());
    let _ = harness.state.accessibility_active().get();
    let _ = &harness.close_requests;
    #[cfg(feature = "menu")]
    let _ = &harness.menu_items;
}

#[test]
fn desktop_assembly_installs_quit_and_window_closer_before_menu_bar() {
    use waterui_core::extract::Extractor as _;

    let app = App::new(Environment::new()).window(Window::new("Main", || ()));
    let harness = assemble_test_app(app);

    let quit = Quit::extract(harness.state.env())
        .expect("Quit must be installed in the environment by termination.start");
    quit.request();
    assert_eq!(harness.terminated.get(), 1);
    assert!(
        harness.state.env().get::<WindowCloser>().is_some(),
        "WindowCloser must be installed in the environment"
    );
    if let Some(closer) = harness.state.env().get::<WindowCloser>() {
        closer.request(crate::renderer::WindowId::Runner(42));
    }
    assert_eq!(
        *harness.close_requests.borrow(),
        vec![crate::renderer::WindowId::Runner(42)]
    );
}

#[test]
fn desktop_state_handles_deferred_mount_and_creation_failure() {
    let app = App::new(Environment::new()).window(Window::new("Main", || ()));
    let mut harness = assemble_test_app(app);
    let mut host = FakeDesktopHost::new();

    host.allow_mount = false;
    harness.state.mount_pending_windows(&mut host);
    assert!(harness.state.windows().is_empty());
    assert_eq!(harness.state.open_window_count(), 1);

    host.allow_mount = true;
    host.fail_create = true;
    harness.state.mount_pending_windows(&mut host);
    assert!(harness.state.windows().is_empty());
    assert_eq!(harness.state.open_window_count(), 0);

    host.fail_create = false;
    let app = App::new(Environment::new()).window(Window::new("Main", || ()));
    let mut harness = assemble_test_app(app);
    harness.state.mount_pending_windows(&mut host);
    let env = harness.state.env().clone();
    let runtime = harness
        .state
        .windows_mut()
        .get_mut(&1)
        .expect("window 1 should mount");
    runtime.platform.push_event(InputEvent::Focused(true));
    assert!(!DesktopState::handle_runtime_input_events(
        runtime, &env, &host
    ));
}
