//! Harness-only reach into the embedding contract.
//!
//! Compiled into the crate only behind the non-default
//! `native-test` feature and pulled in through
//! `#[path]` in `lib.rs`, so `native` test binaries can assert the
//! private window lifecycle without widening the public API. Each entry
//! takes the harness's real `MainThreadMarker` — the cases build real
//! `NSWindow`s, which only the process's true main thread may.

#[cfg(any(target_os = "macos", catalyst))]
use cocoa_ui::ColorScheme;
use cocoa_ui::MainThreadMarker;
#[cfg(target_os = "macos")]
use cocoa_ui::appkit::Application;
use waterui_backend_core::Environment;
use waterui_backend_core::scroll::ANIMATED_ROW_SCROLL_APPROACH;
use waterui_backend_core::window::WindowManager;

#[cfg(any(target_os = "macos", catalyst))]
use crate::theme::{ThemeSignals, install as install_theme, refresh as refresh_theme_signals};

/// `pump_main_until` for the `AppKit` harnesses.
#[cfg(target_os = "macos")]
pub use cocoa_ui::native_test::pump_main_until;
/// The pump a case inside the harness application waits on: on iOS it is
/// `uikit::native_test`'s — under Catalyst that is a real `AppKit`
/// `nextEvent:`/`sendEvent:` turn, the only dispatch route `UIKit` has
/// (water-rs/waterui#3358) — while `AppKit` keeps the bare run-loop turn.
#[cfg(target_os = "ios")]
pub use cocoa_ui::uikit::native_test::pump_main_until;

/// The bound a case gives deferred main-queue work before it fails.
///
/// Reached only when the awaited work never arrives; a healthy queue
/// answers within a few run-loop turns.
pub const MAIN_QUEUE_DEADLINE: f64 = 5.0;

/// Drives a `!Send` future to completion on the main thread while
/// pumping the run loop.
///
/// A bare `block_on` parks the thread it polls on; the central
/// capture's completions and wakes land on `DispatchQueue::main()`,
/// which only a turning run loop services — so the future's polls
/// interleave with short `pump_main_until` turns, re-polling on the
/// wake flag as soon as a callback delivers. Bounded at `seconds`
/// overall: a future that never settles panics naming the bound
/// instead of hanging the case.
///
/// # Panics
///
/// When `future` is not ready within `seconds`.
pub fn block_on_main<F: core::future::Future>(seconds: f64, future: F) -> F::Output {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::Instant;

    struct Flag(Arc<AtomicBool>);
    impl Wake for Flag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    let woken = Arc::new(AtomicBool::new(false));
    let waker = Waker::from(Arc::new(Flag(Arc::clone(&woken))));
    let mut cx = Context::from_waker(&waker);
    let mut future = core::pin::pin!(future);
    let start = Instant::now();
    loop {
        woken.store(false, Ordering::Release);
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        assert!(
            start.elapsed().as_secs_f64() < seconds,
            "a main-thread future did not settle within {seconds}s"
        );
        pump_main_until(0.05, || woken.load(Ordering::Acquire));
    }
}

/// The least wall-clock time a native `Animation::DEFAULT` scroll takes.
///
/// Measured from the request to the landing, it is well under `AppKit`'s
/// 0.25 s group and `UIKit`'s own scroll animation. A jump lands at once;
/// a starved main thread only lengthens a native animation.
pub const NATIVE_SCROLL_MIN_DURATION: std::time::Duration = std::time::Duration::from_millis(150);

/// Rows in the list the approach cases scroll — well over the
/// [`ANIMATED_ROW_SCROLL_APPROACH`] bound.
pub const APPROACH_LIST_ROWS: usize = 400;

/// The row the approach cases animate to from the top — further than
/// the bound, so the request first jumps to [`APPROACH_ROW`].
pub const APPROACH_TARGET_ROW: usize = 180;

/// The row an animated request toward [`APPROACH_TARGET_ROW`] from the
/// top jumps to before it animates.
pub const APPROACH_ROW: usize = APPROACH_TARGET_ROW - ANIMATED_ROW_SCROLL_APPROACH;

/// Asserts that `request` starts a platform-timed scroll, not a jump.
///
/// [`assert_native_scroll_from`] with the offset before the request as
/// the start: the request itself must not move it.
pub fn assert_native_scroll(
    what: &str,
    request: impl FnOnce(),
    offset: impl Fn() -> cocoa_ui::Point,
    landing: impl Fn() -> cocoa_ui::Point,
) {
    let start = offset();
    assert_native_scroll_from(what, request, || start, offset, landing);
}

/// Asserts that `request` starts a platform-timed scroll from `from`.
///
/// Right after `request` returns, before any run-loop turn, `offset`
/// reads `from` exactly — the start itself, or where a list's approach
/// jump put it. Pumping the main run loop then lands it within one device
/// pixel of `landing` — read on every pass, so a target the layout
/// resolves during the scroll is compared as it stands when the offset
/// lands — no sooner than [`NATIVE_SCROLL_MIN_DURATION`] after the
/// request. The platform runs the animation on its wall clock, so no
/// intermediate sample is required: a starved main thread may see none,
/// and can only lengthen the measured duration.
pub fn assert_native_scroll_from(
    what: &str,
    request: impl FnOnce(),
    from: impl Fn() -> cocoa_ui::Point,
    offset: impl Fn() -> cocoa_ui::Point,
    landing: impl Fn() -> cocoa_ui::Point,
) {
    #[cfg(target_os = "macos")]
    let pixel = 1.0 / cocoa_ui::appkit::main_screen_scale();
    #[cfg(target_os = "ios")]
    let pixel = 1.0 / cocoa_ui::uikit::main_screen_scale();
    let distance =
        |a: cocoa_ui::Point, b: cocoa_ui::Point| (a.x - b.x).abs().max((a.y - b.y).abs());
    let requested = std::time::Instant::now();
    request();
    let after_request = offset();
    let start = from();
    assert!(
        after_request.x.to_bits() == start.x.to_bits()
            && after_request.y.to_bits() == start.y.to_bits(),
        "{what}: the request left the offset at {after_request:?} before any run-loop turn, not at the start {start:?}"
    );
    assert!(
        distance(start, landing()) >= pixel,
        "{what}: the start {start:?} is already at the landing {:?}",
        landing()
    );
    let landed = pump_main_until(MAIN_QUEUE_DEADLINE, || {
        distance(offset(), landing()) < pixel
    });
    let took = requested.elapsed();
    assert!(
        landed,
        "{what}: the offset never reached {:?} from {start:?}; it stayed at {:?}",
        landing(),
        offset()
    );
    assert!(
        took >= NATIVE_SCROLL_MIN_DURATION,
        "{what}: landed {took:?} after the request, under the {NATIVE_SCROLL_MIN_DURATION:?} a native animation takes"
    );
}

/// Pumps the main run loop until every block already on the main queue has run.
///
/// The backend applies a list emission as a block on the main dispatch
/// queue, so a case asserting that the newest state is never overwritten
/// cannot stop the moment that state first appears: an older emission
/// still queued would land in a later turn. This enqueues a sentinel
/// block and pumps until it runs; the main queue is FIFO, so every block
/// enqueued before it has run too. Answers whether the sentinel ran
/// within [`MAIN_QUEUE_DEADLINE`].
#[must_use = "a queue that never drains must fail the case"]
pub fn drain_main_queue(mtm: MainThreadMarker) -> bool {
    let drained = alloc::rc::Rc::new(core::cell::Cell::new(false));
    cocoa_ui::main_queue::enqueue_local(mtm, {
        let drained = alloc::rc::Rc::clone(&drained);
        move |_mtm| drained.set(true)
    });
    pump_main_until(MAIN_QUEUE_DEADLINE, || drained.get())
}

/// A real controller/window lifetime around the production mounting path.
#[cfg(target_os = "ios")]
#[derive(Debug)]
pub struct UIKitMount {
    pub host: cocoa_ui::Retained<cocoa_ui::uikit::HostView>,
    pub content: alloc::rc::Rc<crate::contract::Mounted>,
    pub window: cocoa_ui::Retained<cocoa_ui::objc2_ui_kit::UIWindow>,
    controller: cocoa_ui::Retained<cocoa_ui::uikit::ViewController>,
    _keepalive: crate::contract::KeepAlive,
}

#[cfg(target_os = "ios")]
impl Drop for UIKitMount {
    fn drop(&mut self) {
        self.host.clear_handlers();
        // Whether the window shows in a window scene — the same read
        // `mount_uikit_window` gated its appearance wait on, taken before
        // the window hides. A scene-less window releases its root at once,
        // as it always has.
        let scene_bound = self.window.windowScene().is_some();
        self.window.setHidden(true);
        // Hiding alone delivers no disappearance; releasing the root does,
        // ending on a later run-loop turn. The mount still owns the
        // controller, so it lives until that disappearance has ended.
        self.window.setRootViewController(None);
        if scene_bound {
            assert!(
                pump_main_until(MAIN_QUEUE_DEADLINE, || {
                    let counts = self.controller.appearance_counts();
                    counts.did_disappear >= counts.did_appear
                }),
                "the root controller's viewDidDisappear: did not run within \
                 {MAIN_QUEUE_DEADLINE}s of releasing it: {:?}",
                self.controller.appearance_counts()
            );
        }
    }
}

/// The scene-less `UIWindow` the spawned test process mounts into.
///
/// `initWithFrame:` is the only construction outside a window scene —
/// the spawned test binary owns no scene — so this is the one site the
/// deprecation is expected at. The window takes the screen's bounds, so
/// its ambient `safeAreaInsets` — the notch band above, the
/// home-indicator band below — are the real ones a `WaterUI` app sees.
#[cfg(target_os = "ios")]
#[expect(
    deprecated,
    reason = "the native test process supplies its own window without a scene"
)]
#[must_use]
pub fn spawned_window(
    mtm: MainThreadMarker,
) -> cocoa_ui::Retained<cocoa_ui::objc2_ui_kit::UIWindow> {
    use objc2::MainThreadOnly;
    let window = cocoa_ui::objc2_ui_kit::UIWindow::initWithFrame(
        cocoa_ui::objc2_ui_kit::UIWindow::alloc(mtm),
        cocoa_ui::objc2_core_foundation::CGRect::ZERO,
    );
    window.setFrame(window.screen().bounds());
    window
}

/// Hosts real content through embedding's shared mount/primary-content/layout path.
#[cfg(target_os = "ios")]
#[must_use]
pub fn mount_uikit(
    mtm: MainThreadMarker,
    view: waterui_core::AnyView,
    env: &Environment,
) -> UIKitMount {
    mount_uikit_window(mtm, view, env, spawned_window(mtm))
}

/// `mount_uikit` into a window the caller already owns — a trial that
/// must reach the window before the first mount (the keyboard can be
/// up first) uses this.
#[cfg(target_os = "ios")]
#[must_use]
pub fn mount_uikit_window(
    mtm: MainThreadMarker,
    view: waterui_core::AnyView,
    env: &Environment,
    window: cocoa_ui::Retained<cocoa_ui::objc2_ui_kit::UIWindow>,
) -> UIKitMount {
    use objc2::Message;
    let controller = cocoa_ui::uikit::ViewController::new(mtm, cocoa_ui::uikit::window_root(mtm));
    let host = controller.host_view().retain();
    window.setRootViewController(Some(&controller));
    cocoa_ui::view::set_frame(&host, cocoa_ui::view::bounds(&window));
    let mut keepalive = crate::contract::KeepAlive::default();
    let mut env = env.clone();
    crate::theme::install_controller(&mut env, &controller, &mut keepalive);
    let content = crate::embedding::mount_content(&host, view, &env, &mut keepalive, mtm);
    window.makeKeyAndVisible();
    window.layoutIfNeeded();
    // A scene window opens an appearance transition only the run loop
    // closes: `viewWillAppear:` lands inside `makeKeyAndVisible`, but
    // `viewDidAppear:` waits for a later turn. Returning before it runs
    // hands the case a mid-transition controller whose drop would cut
    // the transition short. A scene-less window — the bare harness's
    // spawned window — keeps the immediate return.
    if window.windowScene().is_some() {
        assert!(
            pump_main_until(MAIN_QUEUE_DEADLINE, || {
                controller.appearance_counts().did_appear >= 1
            }),
            "the root controller's viewDidAppear: did not run within \
             {MAIN_QUEUE_DEADLINE}s of showing its scene window"
        );
    }
    UIKitMount {
        host,
        content,
        window,
        controller,
        _keepalive: keepalive,
    }
}

/// Performs the application entry's once-per-process `startup::initialize`.
///
/// It installs the executors a realized window's tasks run on. Called once
/// from the `Tests/native_app.rs` harness's main thread before any trial
/// runs.
#[cfg(all(target_os = "ios", feature = "native-test"))]
pub fn initialize_process() {
    let _ = crate::startup::initialize();
}

/// A scene window filled by the production `windows::realize`.
#[cfg(all(target_os = "ios", feature = "native-test"))]
pub struct RealizedScene {
    /// The scene's root host, which places the window content.
    pub root: cocoa_ui::Retained<cocoa_ui::uikit::HostView>,
    /// The scene window.
    pub window: cocoa_ui::Retained<cocoa_ui::objc2_ui_kit::UIWindow>,
    _host: crate::windows::WindowHost,
}

#[cfg(all(target_os = "ios", feature = "native-test"))]
impl core::fmt::Debug for RealizedScene {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RealizedScene")
            .field("root", &self.root)
            .field("window", &self.window)
            .finish_non_exhaustive()
    }
}

/// Fills an already shown scene window through the production `windows::realize`.
///
/// The window has appeared before `declaration`'s content arrives, and the
/// theme is installed from the root controller's scheme as
/// `windows::connect` installs it.
///
/// This is the order a launch takes when the declaration lands after the
/// scene's window displayed: the window is key and visible with the empty
/// root and the veil `windows::connect` gives it, and `realize` then adds
/// the content.
/// The wait is on the root controller's `viewDidAppear:`, the signal the
/// window displayed.
///
/// # Panics
/// Panics when the root controller does not appear within
/// [`MAIN_QUEUE_DEADLINE`].
#[cfg(all(target_os = "ios", feature = "native-test"))]
#[must_use]
pub fn realize_into_shown_scene(
    mtm: MainThreadMarker,
    declaration: waterui_backend_core::window::Window<impl waterui_core::handler::ViewBuilder>,
    env: &Environment,
    window: cocoa_ui::Retained<cocoa_ui::objc2_ui_kit::UIWindow>,
) -> RealizedScene {
    let declaration = crate::windows::root_window(declaration, env);
    let controller = cocoa_ui::uikit::ViewController::new(mtm, cocoa_ui::uikit::window_root(mtm));
    window.setRootViewController(Some(&controller));
    window.makeKeyAndVisible();
    assert!(
        pump_main_until(MAIN_QUEUE_DEADLINE, || {
            controller.appearance_counts().did_appear >= 1
        }),
        "the root controller's viewDidAppear: did not run within \
         {MAIN_QUEUE_DEADLINE}s of showing its scene window"
    );
    let root = objc2::Message::retain(controller.host_view());
    let mut env = env.clone();
    env.insert(crate::first_paint::FirstPaint::default());
    let theme = alloc::rc::Rc::new(crate::theme::install(&mut env, controller.color_scheme()));
    let observation =
        controller.observe_color_scheme(move |scheme| crate::theme::refresh(&theme, scheme));
    let veil = crate::windows::Veil::cover(
        &window,
        &waterui_graphics::Color::new(waterui_controls::theme::color::Background).resolve(&env),
    );
    let host = crate::windows::realize(
        &declaration,
        crate::windows::Pending {
            session_id: String::new(),
            window: window.clone(),
            controller,
            observation,
            veil,
        },
        &env,
        mtm,
    );
    RealizedScene {
        root,
        window,
        _host: host,
    }
}

/// The frame `root` resolves for `content` — what its placement handler
/// gives the content.
#[cfg(all(target_os = "ios", feature = "native-test"))]
#[must_use]
pub fn content_frame(
    root: &cocoa_ui::uikit::HostView,
    content: &cocoa_ui::PlatformView,
) -> cocoa_ui::Rect {
    crate::native_layout::LayoutContext::of(root).content_frame(content)
}

/// `mount_uikit` at a fixed window frame — trials that assert geometry
/// inside a window sized for the case rather than the screen's.
#[cfg(target_os = "ios")]
#[must_use]
pub fn mount_uikit_in(
    mtm: MainThreadMarker,
    view: waterui_core::AnyView,
    env: &Environment,
    frame: cocoa_ui::Rect,
) -> UIKitMount {
    let mount = mount_uikit(mtm, view, env);
    mount.window.setFrame(frame.into());
    cocoa_ui::view::set_frame(&mount.host, frame);
    mount.window.layoutIfNeeded();
    mount
}

/// A kit subtree embedded under a foreign window root.
///
/// The window's root view controller is a plain `UIViewController` and
/// the `HostView` sits inside a plain `UIView` container — every host
/// in the window shares the window's own keyboard region regardless.
#[cfg(target_os = "ios")]
#[derive(Debug)]
pub struct EmbeddedMount {
    /// The embedded host.
    pub host: cocoa_ui::Retained<cocoa_ui::uikit::HostView>,
    /// The foreign-rooted window holding the subtree.
    pub window: cocoa_ui::Retained<cocoa_ui::objc2_ui_kit::UIWindow>,
    /// The mounted content inside `host`.
    pub content: alloc::rc::Rc<crate::contract::Mounted>,
    _keepalive: crate::contract::KeepAlive,
}

#[cfg(target_os = "ios")]
impl Drop for EmbeddedMount {
    fn drop(&mut self) {
        self.window.setHidden(true);
        self.window.setRootViewController(None);
    }
}

/// Mounts `view` into an embedded `HostView` under a foreign window
/// root in either content-mount order.
///
/// `content_first` mounts the content while the host is still detached
/// and only then reaches the window; otherwise the host joins the
/// already-windowed container first and mounts after — proving the
/// window's keyboard region answers the same either way.
#[cfg(target_os = "ios")]
#[must_use]
pub fn mount_uikit_embedded(
    mtm: MainThreadMarker,
    view: waterui_core::AnyView,
    env: &Environment,
    content_first: bool,
) -> EmbeddedMount {
    use cocoa_ui::objc2_ui_kit::{UIView, UIViewController};
    use cocoa_ui::uikit::HostView;
    use objc2::{MainThreadOnly, msg_send};

    // SAFETY: `init` is `UIViewController`'s plain designated initializer.
    let foreign: cocoa_ui::Retained<UIViewController> =
        unsafe { msg_send![UIViewController::alloc(mtm), init] };
    let window = spawned_window(mtm);
    let container = UIView::initWithFrame(UIView::alloc(mtm), window.screen().bounds());
    let host = HostView::new(mtm, cocoa_ui::Rect::ZERO);
    let mut view = Some(view);
    let mut keepalive = crate::contract::KeepAlive::default();
    let mut mount = |host: &_, env: &_, keepalive: &mut _| {
        crate::embedding::mount_content(
            host,
            view.take().expect("the view mounts once"),
            env,
            keepalive,
            mtm,
        )
    };
    let content = content_first.then(|| mount(&host, env, &mut keepalive));
    window.setRootViewController(Some(&foreign));
    foreign
        .view()
        .expect("a root view controller creates its view")
        .addSubview(&container);
    container.addSubview(&host);
    cocoa_ui::view::set_frame(&host, cocoa_ui::view::bounds(&container));
    let content = content.unwrap_or_else(|| mount(&host, env, &mut keepalive));
    window.makeKeyAndVisible();
    window.layoutIfNeeded();
    EmbeddedMount {
        host,
        window,
        content,
        _keepalive: keepalive,
    }
}

#[cfg(target_os = "macos")]
use nami::Signal;
#[cfg(target_os = "macos")]
use nami::{Binding, binding};
#[cfg(target_os = "macos")]
use waterui_backend_core::window::{WindowBackground, WindowState, WindowStyle};
#[cfg(target_os = "macos")]
use waterui_core::layout::Size;
#[cfg(target_os = "macos")]
use waterui_graphics::color::Color;

/// Checks that connecting a `WindowChannel` drains pre-queued windows as
/// typed `RootWindow` declarations without erasing through `Environment`.
///
/// # Panics
/// Panics if the queued window declaration is lost or altered.
pub fn channel_connects_typed_declarations(_mtm: MainThreadMarker) {
    use waterui_backend_core::window::Window;

    let mut env = Environment::new();
    crate::dispatch::install(&mut env);
    let (manager, channel) = WindowManager::new();
    Window::new("Queued Root", || ()).show(&manager);
    let declarations = crate::windows::connect_windows(channel, &env);
    assert_eq!(declarations.len(), 1);
    assert_eq!(
        nami::Signal::snapshot(declarations[0].title()).as_str(),
        "Queued Root"
    );
}

/// The environment `embedding` prepares for a window's mount on macOS or
/// Mac Catalyst.
///
/// `create_root` installs the dispatcher and the embedding services and
/// then the platform theme — a window background resolves the theme's
/// `Background` token through the environment, so a bare
/// `Environment::new()` cannot drive a window binding. Answers the
/// environment plus the theme signals: keep them alive for the window's
/// lifetime, the way a real mount's keepalive does.
#[cfg(any(target_os = "macos", catalyst))]
#[must_use]
pub fn window_environment(
    #[cfg_attr(
        catalyst,
        expect(
            unused_variables,
            reason = "Catalyst initializes theme with Light without NSApplication"
        )
    )]
    mtm: MainThreadMarker,
) -> (Environment, ThemeSignals) {
    use crate::dispatch::install as install_dispatch;

    let mut env = Environment::new();
    install_dispatch(&mut env);
    #[cfg(target_os = "macos")]
    let initial = Application::shared(mtm).color_scheme();
    #[cfg(catalyst)]
    let initial = ColorScheme::Light;
    let theme = install_theme(&mut env, initial);
    (env, theme)
}

/// Re-reads every theme slot for `scheme`, as an appearance change does.
#[cfg(any(target_os = "macos", catalyst))]
pub fn refresh_theme(theme: &ThemeSignals, scheme: ColorScheme) {
    refresh_theme_signals(theme, scheme);
}

/// A real fixture window, already presentable when `content` joins it.
///
/// The window orders in empty and the run loop turns until the window
/// server reports it visible; only then is `content` installed. Its
/// move-to-window handler meets a presentable window and attaches
/// synchronously inside that call, so the caller samples the attached
/// state before any run-loop turn can deliver a display-link update.
/// Installing first and pumping afterwards lets the occlusion edge attach
/// mid-pump, and the rest of that turn hands the link its first update.
///
/// # Panics
///
/// When the window does not become presentable within
/// [`MAIN_QUEUE_DEADLINE`].
#[cfg(target_os = "macos")]
#[must_use]
pub fn presentable_fixture_window(
    mtm: MainThreadMarker,
    content: &cocoa_ui::PlatformView,
) -> cocoa_ui::appkit::Window {
    let window = cocoa_ui::appkit::Window::new(
        mtm,
        cocoa_ui::Rect::new(0.0, 0.0, 64.0, 64.0),
        cocoa_ui::appkit::WindowStyle::TITLED,
    );
    window.make_key_and_order_front();
    assert!(
        pump_main_until(MAIN_QUEUE_DEADLINE, || {
            cocoa_ui::visibility::window_presentable(window.native())
        }),
        "the fixture window becomes presentable"
    );
    window.set_content_view(content);
    window
}

/// Binds a window background without a window.
///
/// `container` stands for the window's content view and `content` for its
/// content, as `windows::realize` wires them. Returns the keepalive holding
/// the binding and the colour most recently painted behind the content.
#[cfg(target_os = "macos")]
pub fn bind_window_background(
    container: &cocoa_ui::PlatformView,
    content: &cocoa_ui::PlatformView,
    resolved: &nami::Computed<waterui_backend_core::window::ResolvedWindowBackground>,
    env: &Environment,
    mtm: MainThreadMarker,
) -> (
    crate::contract::KeepAlive,
    std::rc::Rc<core::cell::Cell<Option<waterui_graphics::color::WorkingColor>>>,
) {
    let painted = std::rc::Rc::new(core::cell::Cell::new(None));
    let mut keepalive = crate::contract::KeepAlive::default();
    crate::window_background::bind(&mut keepalive, container, content, resolved, env, mtm, {
        let painted = painted.clone();
        move |color| painted.set(Some(color))
    });
    (keepalive, painted)
}

/// Checks two-way bindings on a real native root window.
///
/// `windows::realize` turns a declaration into a live window: the
/// declared style and title land on it, the declared frame seeds the
/// window's content rect, platform close publishes `Closed` through the
/// state binding, and the armed `on_close_request` gate fires.
///
/// `realize` orders the window in — this trial opens and closes a real
/// window, so it runs only on a host where a window may appear on a
/// display.
///
/// # Panics
/// Panics if the window cannot be realized or an assertion fails.
#[cfg(target_os = "macos")]
pub fn a_declared_window_realizes_its_declaration(mtm: MainThreadMarker) {
    use waterui_backend_core::window::Window;
    use waterui_text::Text;

    let (mut env, _theme) = window_environment(mtm);
    env.insert(crate::first_paint::FirstPaint::default());
    let state: Binding<WindowState> = binding(WindowState::Normal);
    let closed = alloc::rc::Rc::new(core::cell::RefCell::new(false));
    let declaration = Window::new("Bind Root", || Text::new("x"))
        .state(&state)
        .style(WindowStyle::Titled)
        .background(WindowBackground::Color(Color::srgb(255, 255, 255)))
        .default_size(Size::new(640.0, 480.0))
        .on_close_request({
            let closed = alloc::rc::Rc::clone(&closed);
            move || {
                let closed = alloc::rc::Rc::clone(&closed);
                async move {
                    *closed.borrow_mut() = true;
                    waterui_backend_core::window::CloseReply::Close
                }
            }
        });

    let host = crate::windows::realize(declaration, &env, mtm);
    let window = host.window();
    let native = window.native();

    // The declared style lands on the window's mask.
    let mask = window.style_mask();
    assert!(mask.contains(
        cocoa_ui::appkit::WindowStyle::TITLED
            | cocoa_ui::appkit::WindowStyle::CLOSABLE
            | cocoa_ui::appkit::WindowStyle::MINIATURIZABLE
            | cocoa_ui::appkit::WindowStyle::RESIZABLE
    ));

    // The declared title lands on the window.
    assert_eq!(native.title().to_string(), "Bind Root");

    // The declared frame seeds the window's content size — the platform
    // positions the chrome around it.
    let content = native.contentRectForFrameRect(native.frame());
    assert_eq!(
        cocoa_ui::Size::new(content.size.width, content.size.height),
        cocoa_ui::Size::new(640.0, 480.0)
    );

    // The armed close gate intercepts the platform close — `AppKit` does
    // not close outright — and the handler's `Close` reply publishes
    // `Closed` through the state binding.
    window.native().performClose(None);
    assert!(drain_main_queue(mtm));
    assert!(*closed.borrow());
    assert_eq!(state.snapshot(), WindowState::Closed);

    drop(host);
}

/// §7.1 on a real window root: a navigation page's scroll surface runs
/// under the window toolbar, its other content stays below the titlebar.
///
/// A navigation page touches the edge the window-drawn bar sits on, so on
/// a titled window — unified toolbar, full-size content view — a scroll
/// surface on it reaches the window's top edge, while non-scrolling
/// content in the same position stays clear of the titlebar.
///
/// Every case realizes its content through `windows::realize`, the
/// production window root, so each link the safe-area answer passes —
/// the root's `content_frame`, the tab host, the tab's `NavigationView`
/// pane, the stack, the page — is the one an application gets. Each case
/// orders a window in.
#[cfg(target_os = "macos")]
pub mod toolbar_reach {
    use cocoa_ui::objc2_app_kit::{
        NSScrollView, NSTextField, NSView, NSWindowStyleMask, NSWindowToolbarStyle,
    };
    use cocoa_ui::{MainThreadMarker, Retained};
    use nami::binding;
    use waterui_backend_core::navigation::{
        NavigationLink, NavigationPath, NavigationStack, NavigationTitleDisplayMode,
        NavigationView, Tab, TabStyle, Tabs,
    };
    use waterui_backend_core::window::WindowStyle;
    use waterui_controls::list::List;
    use waterui_core::id::SelfId;
    use waterui_core::layout::Size;
    use waterui_layout::frame::Frame;
    use waterui_layout::scroll::scroll;
    use waterui_layout::stack::{vstack, zstack};
    use waterui_text::text;

    use super::{
        ListSurface, MAIN_QUEUE_DEADLINE, ScrollSurface, pump_main_until, row_item,
        window_environment,
    };

    /// The text the non-scrolling fixtures show — the label the case
    /// finds in the window.
    const MARKER: &str = "toolbar-reach-marker";

    /// Half a point: the distance at which an edge counts as reaching a
    /// boundary at any backing scale.
    const TOLERANCE: f64 = 0.5;

    /// The gap `SwiftUI` leaves between the safe-area top and a list's
    /// first row.
    const LIST_GAP: f64 = 10.0;

    /// How far the first row may stray from [`LIST_GAP`] below the
    /// titlebar.
    const LIST_GAP_TOLERANCE: f64 = 2.0;

    /// The window-coordinate tops a case measures against.
    struct Edges {
        /// The top of the window, which a full-size content view reaches.
        window: f64,
        /// The top of the content view's safe-area rect — the bottom of
        /// the titlebar, its toolbar and any accessory row.
        safe: f64,
    }

    /// The top edge of `rect`, a rect in `view`'s coordinates, in window
    /// coordinates.
    fn top_in_window(view: &NSView, rect: cocoa_ui::objc2_foundation::NSRect) -> f64 {
        let frame = view.convertRect_toView(rect, None);
        frame.origin.y + frame.size.height
    }

    /// The first view under `root`, depth-first, that `matches` accepts.
    fn find<T: objc2::DowncastTarget>(
        root: &NSView,
        matches: &impl Fn(&T) -> bool,
    ) -> Option<Retained<T>> {
        for sub in root.subviews() {
            if let Ok(found) = sub.clone().downcast::<T>()
                && matches(&found)
            {
                return Some(found);
            }
            if let Some(found) = find(&sub, matches) {
                return Some(found);
            }
        }
        None
    }

    /// Realizes `content` as a titled window through the production root,
    /// waits until the window carries its unified toolbar over a full-size
    /// content view — and the search row when `searchable` — then lays the
    /// tree out and hands `check` the content view and its edges.
    fn realized<V: waterui_core::View>(
        mtm: MainThreadMarker,
        content: impl Fn() -> V + 'static,
        searchable: bool,
        check: impl FnOnce(&NSView, &Edges),
    ) {
        use waterui_backend_core::window::Window;

        let (mut env, _theme) = window_environment(mtm);
        env.insert(crate::first_paint::FirstPaint::default());
        let declaration = Window::new("Toolbar Reach", content)
            .style(WindowStyle::Titled)
            .default_size(Size::new(700.0, 520.0));
        let host = crate::windows::realize(declaration, &env, mtm);
        let native = host.window().native();
        assert!(
            pump_main_until(MAIN_QUEUE_DEADLINE, || {
                native.toolbar().is_some()
                    && native.toolbarStyle() == NSWindowToolbarStyle::Unified
                    && native.styleMask().contains(
                        NSWindowStyleMask::Titled | NSWindowStyleMask::FullSizeContentView,
                    )
                    && (!searchable || native.titlebarAccessoryViewControllers().count() == 1)
            }),
            "the window must carry a unified toolbar over a full-size content view{}",
            if searchable {
                " and the search row"
            } else {
                ""
            }
        );
        let root = native
            .contentView()
            .expect("the realized window has a content view");
        root.layoutSubtreeIfNeeded();
        let edges = Edges {
            window: native.frame().size.height,
            safe: top_in_window(&root, root.safeAreaRect()),
        };
        let root_top = top_in_window(&root, root.bounds());
        assert!(
            (root_top - edges.window).abs() <= TOLERANCE,
            "a full-size content view reaches the window top {}, got {root_top}",
            edges.window
        );
        assert!(
            edges.safe < edges.window - 1.0,
            "the titlebar must cover a band of the content view: safe-area top {}, window top {}",
            edges.safe,
            edges.window
        );
        check(&root, &edges);
        native.close();
        drop(host);
    }

    /// Asserts the list's scroll view runs under the toolbar to the
    /// window's top edge, and its first row rests [`LIST_GAP`] below the
    /// titlebar's bottom.
    fn assert_list_reaches_the_top(root: &NSView, edges: &Edges) {
        let list = find::<ListSurface>(root, &|_| true).expect("the window hosts the list");
        let top = top_in_window(&list, list.bounds());
        assert!(
            top >= edges.window - TOLERANCE,
            "the list's scroll view must reach the window top {} under the toolbar \
             (safe-area top {}), but its top is {top}",
            edges.window,
            edges.safe
        );
        let first_row = top_in_window(&list.table_view(), list.rect_of_row(0));
        assert!(
            first_row <= edges.safe + TOLERANCE,
            "the list's first row must sit below the titlebar's bottom {}, but its top is \
             {first_row}",
            edges.safe
        );
        let expected = edges.safe - LIST_GAP;
        assert!(
            (first_row - expected).abs() <= LIST_GAP_TOLERANCE,
            "the list's first row must rest {LIST_GAP}pt below the titlebar's bottom {}, at \
             {expected}, but its top is {first_row}",
            edges.safe
        );
    }

    /// Asserts the marker text stays below the titlebar.
    fn assert_text_stays_clear(root: &NSView, edges: &Edges) {
        let label = find::<NSTextField>(root, &|field| field.stringValue().to_string() == MARKER)
            .expect("the window hosts the marker text");
        let top = top_in_window(&label, label.bounds());
        assert!(
            top <= edges.safe + TOLERANCE,
            "non-scrolling content must stay below the titlebar at {}, but its top is {top}",
            edges.safe
        );
    }

    /// Asserts `scroll`'s vertical scroller starts at the titlebar's
    /// bottom: it follows the toolbar band, as `SwiftUI`'s does, rather
    /// than running under the toolbar or moving down with a list's gap.
    fn assert_scroller_starts_below_the_titlebar(scroll: &NSScrollView, edges: &Edges) {
        let scroller = scroll
            .verticalScroller()
            .expect("the scroll surface has a vertical scroller");
        let top = top_in_window(&scroller, scroller.bounds());
        assert!(
            (top - edges.safe).abs() <= TOLERANCE,
            "the vertical scroller must start at the titlebar's bottom {}, but its top is {top}",
            edges.safe
        );
    }

    /// Asserts the scroll view runs under the toolbar to the window's top
    /// edge, its first content row rests at the titlebar's bottom, and its
    /// scroller starts there.
    fn assert_scroll_reaches_the_top(root: &NSView, edges: &Edges) {
        let surface = find::<ScrollSurface>(root, &|_| true).expect("the window hosts the scroll");
        let top = top_in_window(&surface, surface.bounds());
        assert!(
            top >= edges.window - TOLERANCE,
            "the scroll view must reach the window top {} under the toolbar (safe-area top {}), \
             but its top is {top}",
            edges.window,
            edges.safe
        );
        let first_row =
            find::<NSTextField>(&surface, &|field| field.stringValue().to_string() == MARKER)
                .expect("the scroll hosts the marker text");
        let first_row = top_in_window(&first_row, first_row.bounds());
        assert!(
            (first_row - edges.safe).abs() <= TOLERANCE,
            "the scroll's first row must rest at the titlebar's bottom {}, but its top is \
             {first_row}",
            edges.safe
        );
        assert_scroller_starts_below_the_titlebar(&surface, edges);
    }

    /// The fixtures' scrolling content: the marker over a column tall
    /// enough to overflow the window, so the scroller is tiled.
    fn tall_scroll() -> impl waterui_core::View {
        scroll(vstack((
            text(MARKER),
            Frame::new(text("rest")).height(2000.0),
        )))
    }

    /// `liquid_glass`'s page shape: a backdrop behind the scroll.
    fn backdrop_scroll() -> impl waterui_core::View {
        zstack((text("backdrop"), tall_scroll()))
    }

    /// The fixtures' list: three plain rows.
    fn rows() -> impl waterui_core::View {
        List::content(vec![row_item as fn() -> waterui_text::Text; 3])
    }

    /// Window → `NavigationStack` → page whose content is a `List`.
    pub fn a_stack_page_list_runs_under_the_toolbar(mtm: MainThreadMarker) {
        realized(
            mtm,
            || NavigationStack::new(NavigationView::new("Inbox", rows())),
            false,
            assert_list_reaches_the_top,
        );
    }

    /// A row scrolled to the top sits below the titlebar.
    ///
    /// Window → `NavigationStack` → page whose content is a `List` taller
    /// than the window: the row lands at the inset content edge — where
    /// the first row rests — instead of under the toolbar.
    pub fn a_row_scrolled_to_the_top_sits_below_the_titlebar(mtm: MainThreadMarker) {
        realized(
            mtm,
            || {
                NavigationStack::new(NavigationView::new(
                    "Inbox",
                    List::content(vec![row_item as fn() -> waterui_text::Text; 60]),
                ))
            },
            false,
            |root, edges| {
                let list = find::<ListSurface>(root, &|_| true).expect("the window hosts the list");
                list.scroll_row_to_top(20);
                let row = top_in_window(&list.table_view(), list.rect_of_row(20));
                assert!(
                    row <= edges.safe + TOLERANCE,
                    "a row scrolled to the top must sit below the titlebar's bottom {}, but its \
                     top is {row}",
                    edges.safe
                );
                let expected = edges.safe - LIST_GAP;
                assert!(
                    (row - expected).abs() <= LIST_GAP_TOLERANCE,
                    "a row scrolled to the top must rest at the inset content edge {expected}, \
                     but its top is {row}"
                );
                assert_scroller_starts_below_the_titlebar(&list, edges);
            },
        );
    }

    /// Window → `NavigationStack` → page whose content is text.
    pub fn a_stack_page_text_stays_clear_of_the_toolbar(mtm: MainThreadMarker) {
        realized(
            mtm,
            || NavigationStack::new(NavigationView::new("Inbox", text(MARKER))),
            false,
            assert_text_stays_clear,
        );
    }

    /// Window → `NavigationStack` → page whose content is a `ScrollView`.
    pub fn a_stack_page_scroll_runs_under_the_toolbar(mtm: MainThreadMarker) {
        realized(
            mtm,
            || NavigationStack::new(NavigationView::new("Surfaces", tall_scroll())),
            false,
            assert_scroll_reaches_the_top,
        );
    }

    /// `Tabs` whose first tab is a `NavigationStack` over `inbox` —
    /// the picker sits in the window toolbar.
    fn tabbed<V: waterui_core::View>(
        inbox: impl Fn() -> NavigationView<V> + 'static,
    ) -> impl waterui_core::View {
        Tabs::new(
            &binding(0usize),
            (
                Tab::new("Inbox", move || NavigationStack::new(inbox())),
                Tab::new("Settings", || {
                    NavigationStack::new(NavigationView::new("Settings", text("settings")))
                }),
            ),
        )
    }

    /// Window → `Tabs` (its picker in the toolbar) → `NavigationStack` →
    /// page whose content is a `List`.
    pub fn a_tabbed_stack_page_list_runs_under_the_toolbar(mtm: MainThreadMarker) {
        realized(
            mtm,
            || tabbed(|| NavigationView::new("Inbox", rows())),
            false,
            assert_list_reaches_the_top,
        );
    }

    /// `liquid_glass`'s Surfaces structure: Window → `Tabs` (its picker in
    /// the toolbar) → `NavigationStack` → page whose content is a
    /// `ScrollView` over a backdrop.
    pub fn a_tabbed_stack_page_scroll_runs_under_the_toolbar(mtm: MainThreadMarker) {
        realized(
            mtm,
            || tabbed(|| NavigationView::new("Surfaces", backdrop_scroll())),
            false,
            assert_scroll_reaches_the_top,
        );
    }

    /// Window → `Tabs` (its picker in the toolbar) → `NavigationStack` →
    /// page whose content is text.
    pub fn a_tabbed_stack_page_text_stays_clear_of_the_toolbar(mtm: MainThreadMarker) {
        realized(
            mtm,
            || tabbed(|| NavigationView::new("Inbox", text(MARKER))),
            false,
            assert_text_stays_clear,
        );
    }

    /// The navigation example's structure: automatic-style `Tabs` whose
    /// Inbox tab is a path-backed `NavigationStack` whose root page carries a
    /// large title, a subtitle and a search field in the bar around `content`.
    fn inbox_tabs<V: waterui_core::View>(
        content: impl Fn() -> V + 'static,
    ) -> impl waterui_core::View {
        let content = std::rc::Rc::new(content);
        Tabs::new(
            &binding(0usize),
            (
                Tab::new("Inbox", move || {
                    NavigationStack::with_path(
                        NavigationPath::<u64>::new(),
                        NavigationView::new("Inbox", content())
                            .navigation_title_display_mode(NavigationTitleDisplayMode::Large)
                            .navigation_subtitle("3 unread")
                            .searchable(&binding(""))
                            .search_prompt("Search mail"),
                    )
                    .destination(|id: u64| {
                        NavigationView::new("Message", text(format!("message {id}")))
                    })
                }),
                Tab::new("Settings", || {
                    NavigationStack::new(NavigationView::new("Settings", text("settings")))
                }),
            ),
        )
        .style(TabStyle::Automatic)
    }

    /// The navigation example's Inbox: its `List` of navigation-link rows
    /// runs under the toolbar and the search row.
    pub fn the_example_inbox_list_runs_under_the_toolbar(mtm: MainThreadMarker) {
        realized(
            mtm,
            || {
                inbox_tabs(|| {
                    List::for_each(
                        vec![SelfId::new(1_u64), SelfId::new(2), SelfId::new(3)],
                        |id: SelfId<u64>| NavigationLink::value(text("message"), id.into_inner()),
                    )
                    .editing(binding::<bool>(false))
                })
            },
            true,
            assert_list_reaches_the_top,
        );
    }

    /// The same structure with text for content: it stays below the
    /// titlebar and the search row.
    pub fn the_example_inbox_text_stays_clear_of_the_toolbar(mtm: MainThreadMarker) {
        realized(
            mtm,
            || inbox_tabs(|| text(MARKER)),
            true,
            assert_text_stays_clear,
        );
    }
}

/// Re-exports the GPU-surface mounted-scene fixtures.
///
/// The `native_test` module inside `components::gpu_surface` builds a real
/// `GpuView` mount and drives the production failure drain and
/// completion settlement paths on it.
#[cfg(all(target_os = "macos", feature = "gpu_surface"))]
pub mod gpu_surface {
    pub use crate::components::gpu_surface::native_test::{
        MountedGpuSurface, WakeProbe, fixture_env, fixture_failed_gpu_view, fixture_gpu_view,
    };
    pub use crate::gpu_completion::{SubmissionFailed, submit_with_completion};

    /// Performs the once-per-process `startup::initialize` — called
    /// once from the `Tests/native.rs` harness's true main thread
    /// before any trial runs; fixture mounts rely on that explicit
    /// harness setup.
    pub fn initialize_process() {
        let _ = crate::startup::initialize();
    }
}

/// Re-exports the capture content waiter for native trials.
pub use crate::content::await_content;

/// Re-exports the transition clock a trial drives by hand.
pub mod transition {
    pub use crate::transition::clock::ManualTransitionClock;
}

/// Re-exports the pieces a [`ViewRenderer`](waterui_capture::ViewRenderer) trial needs.
#[cfg(all(any(target_os = "macos", catalyst), feature = "gpu_surface"))]
pub mod view_renderer {
    pub use crate::backend::AppleBackend;
    pub use crate::components::view_renderer::AppleOffscreenRenderer;
    pub use waterui_graphics::gpu::GpuRuntime;
    pub use waterui_graphics::gpu::runtime::HostedLayerError;

    /// Performs the once-per-process `startup::initialize` on the main thread.
    pub fn initialize_process() {
        use crate::startup::initialize;

        let _ = initialize();
    }
}

/// Re-exports the filtered mounted-surface fixtures.
///
/// The `native_test` module inside `components::filtered` mounts a filtered
/// leaf over a real `GpuView` GPU-surface child through the production
/// `build_filtered_parts` construction, for the settle-contract trials.
#[cfg(all(target_os = "macos", feature = "gpu_surface"))]
pub mod filtered {
    pub use crate::components::filtered::native_test::{
        MountedFilteredSurface, ParentCapture, WakeProbe,
    };
}

/// The web view leaf's harness reach.
///
/// Opens a real `WKWebView` through the backend's [`AppleWebViewController`]
/// so a case can drive the engine without mounting a view tree.
#[cfg(feature = "webview")]
pub mod webview {
    use cocoa_ui::MainThreadMarker;

    /// The Apple backend's [`WebViewController`](waterui_webview::WebViewController).
    ///
    /// `mtm` is the proof the call happened on the real main thread, which
    /// `WKWebView` requires.
    #[must_use]
    pub fn controller(_mtm: MainThreadMarker) -> impl waterui_webview::WebViewController {
        crate::components::webview::AppleWebViewController
    }

    /// A fresh `WebView` backed by the backend's own `WKWebView`, never
    /// mounted. `mtm` is the proof the call happened on the real main
    /// thread, which `WKWebView` requires.
    #[must_use]
    pub fn open(mtm: MainThreadMarker) -> waterui_webview::WebView {
        waterui_webview::open_webview(&controller(mtm))
    }

    /// An iOS [`WebViewController`](waterui_webview::WebViewController) that
    /// hosts every opened `WKWebView` inside a visible `UIWindow` in the
    /// `native_app` harness application's active `UIWindowScene`.
    ///
    /// On iOS, `WebKit`'s out-of-process `WebContent` and `Networking` helpers
    /// receive foreground `RunningBoard` assertions only while the host is a
    /// live foreground `UIApplication` and the `WKWebView` sits in an active
    /// window hierarchy; mounting each opened view with a non-zero frame keeps
    /// multi-origin navigations and back/forward-cache restores from stalling
    /// under background suspension.
    #[cfg(target_os = "ios")]
    #[derive(Debug)]
    pub struct HostedController {
        window: cocoa_ui::Retained<cocoa_ui::objc2_ui_kit::UIWindow>,
        mounted: core::cell::RefCell<alloc::vec::Vec<cocoa_ui::Retained<cocoa_ui::PlatformView>>>,
    }

    #[cfg(target_os = "ios")]
    impl HostedController {
        fn new(mtm: MainThreadMarker) -> Self {
            let window = cocoa_ui::uikit::native_test::window(
                mtm,
                cocoa_ui::Rect::new(0.0, 0.0, 390.0, 844.0),
            );
            window.makeKeyAndVisible();
            window.layoutIfNeeded();
            Self {
                window,
                mounted: core::cell::RefCell::new(alloc::vec::Vec::new()),
            }
        }

        fn attach(&self, webview: &cocoa_ui::PlatformView) {
            let mut mounted = self.mounted.borrow_mut();
            self.window.addSubview(webview);
            mounted.push(objc2::Message::retain(webview));
            let bounds = cocoa_ui::view::bounds(&self.window);
            #[expect(
                clippy::cast_precision_loss,
                reason = "a webview test opens only a handful of views"
            )]
            let slice_height = bounds.size.height / mounted.len() as f64;
            for (index, subview) in mounted.iter().enumerate() {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "a webview test opens only a handful of views"
                )]
                let y = slice_height * index as f64;
                cocoa_ui::view::set_frame(
                    subview,
                    cocoa_ui::Rect::new(
                        bounds.origin.x,
                        bounds.origin.y + y,
                        bounds.size.width,
                        slice_height,
                    ),
                );
            }
            self.window.layoutIfNeeded();
        }
    }

    #[cfg(target_os = "ios")]
    impl Drop for HostedController {
        fn drop(&mut self) {
            for subview in self.mounted.get_mut().drain(..) {
                subview.removeFromSuperview();
            }
            self.window.setHidden(true);
        }
    }

    #[cfg(target_os = "ios")]
    impl waterui_webview::WebViewController for HostedController {
        type Handle = crate::components::webview::WkWebViewHandle;

        fn open(
            &self,
            config: waterui_webview::WebViewConfig,
        ) -> Result<Self::Handle, waterui_webview::WebViewOpenError> {
            let handle = crate::components::webview::AppleWebViewController.open(config)?;
            self.attach(handle.controller().view());
            Ok(handle)
        }

        fn asset_origin(&self) -> Option<waterui_webview::Url> {
            crate::components::webview::AppleWebViewController.asset_origin()
        }
    }

    /// Creates a [`HostedController`] attached to the harness application's
    /// active `UIWindowScene`.
    #[cfg(target_os = "ios")]
    #[must_use]
    pub fn hosted_controller(mtm: MainThreadMarker) -> HostedController {
        HostedController::new(mtm)
    }
}

/// Counts `tracing` ERROR events one module emits — a settle contract
/// that must log exactly once per failure asserts on the count.
///
/// Used as a `tracing::Subscriber` inside `with_default`, so only the
/// events the wrapped closure raises are observed.
#[cfg(all(target_os = "macos", feature = "gpu_surface"))]
#[derive(Debug)]
pub struct ErrorLog {
    target: &'static str,
    count: alloc::sync::Arc<core::sync::atomic::AtomicU32>,
}

#[cfg(all(target_os = "macos", feature = "gpu_surface"))]
impl ErrorLog {
    /// An ERROR counter for events whose target is `target` (the
    /// emitting module path, e.g.
    /// `"waterui_apple::components::gpu_surface"`).
    #[must_use]
    pub fn new(target: &'static str) -> (Self, alloc::sync::Arc<core::sync::atomic::AtomicU32>) {
        let count = alloc::sync::Arc::new(core::sync::atomic::AtomicU32::new(0));
        (
            Self {
                target,
                count: count.clone(),
            },
            count,
        )
    }
}

#[cfg(all(target_os = "macos", feature = "gpu_surface"))]
impl tracing::Subscriber for ErrorLog {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::ERROR && metadata.target() == self.target
    }
    fn new_span(&self, _attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
    fn register_callsite(
        &self,
        _meta: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::always()
    }
    fn event(&self, _event: &tracing::Event<'_>) {
        self.count
            .fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    }
    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

/// The minimum environment a real render needs.
///
/// `dispatch::install` performs the backend's half of the embedding
/// contract (dispatcher, window manager, realizations); the theme slots
/// text resolves through are the framework's. Shared by the `native` and
/// `native_app` harnesses.
#[must_use]
pub fn render_environment() -> Environment {
    use nami::{SignalExt, binding};
    use waterui_graphics::color::WorkingColor;
    use waterui_text::font::{Body, Caption, FontSlot, Subheadline};

    let mut env = Environment::new();
    crate::dispatch::install(&mut env);
    let scheme = binding(waterui_controls::theme::ColorScheme::Light).computed();
    env.insert(waterui_controls::theme::SystemColorScheme::new(
        scheme.clone(),
    ));
    waterui_controls::theme::install_color_scheme(&mut env, scheme);
    let black = || binding(WorkingColor::BLACK).computed();
    waterui_controls::theme::install_color_signal::<waterui_controls::theme::color::Foreground>(
        &mut env,
        black(),
    );
    // The richer fixtures (list rows, stacked text) resolve muted and
    // accent roles plus the caption/subheadline slots — install them so
    // a theme miss can't masquerade as a render failure.
    waterui_controls::theme::install_color_signal::<waterui_controls::theme::color::SurfaceVariant>(
        &mut env,
        black(),
    );
    waterui_controls::theme::install_color_signal::<waterui_controls::theme::color::MutedForeground>(
        &mut env,
        black(),
    );
    waterui_controls::theme::install_color_signal::<
        waterui_controls::theme::color::TertiaryForeground,
    >(&mut env, black());
    waterui_controls::theme::install_color_signal::<
        waterui_controls::theme::color::DisabledForeground,
    >(&mut env, black());
    waterui_controls::theme::install_color_signal::<
        waterui_controls::theme::color::UnemphasizedSelection,
    >(&mut env, black());
    waterui_controls::theme::install_color_signal::<waterui_controls::theme::color::Accent>(
        &mut env,
        black(),
    );
    // A selectable list's rows re-theme onto the selection role.
    waterui_controls::theme::install_color_signal::<
        waterui_controls::theme::color::SelectionForeground,
    >(&mut env, black());
    waterui_controls::theme::install_color_signal::<
        waterui_controls::theme::color::SelectionContainer,
    >(&mut env, black());
    waterui_controls::theme::install_color_signal::<waterui_controls::theme::color::Border>(
        &mut env,
        black(),
    );
    waterui_controls::theme::install_font_signal::<Body>(
        &mut env,
        binding(Body::DEFAULT).computed(),
    );
    waterui_controls::theme::install_font_signal::<Caption>(
        &mut env,
        binding(Caption::DEFAULT).computed(),
    );
    waterui_controls::theme::install_font_signal::<Subheadline>(
        &mut env,
        binding(Subheadline::DEFAULT).computed(),
    );
    // Text resolves its colour against the label slots the Apple theme
    // installs beside the colour slots.
    #[cfg(target_os = "macos")]
    env.insert(crate::theme::SystemLabelSlots::installed(&env));
    env
}
/// The view's current pixels through the production
/// [`capture_rgba`](crate::capture_image::capture_rgba) path — the same
/// capture every visual-review export drives.
#[cfg(feature = "gpu_surface")]
pub fn capture_view_rgba(view: &cocoa_ui::PlatformView) -> crate::capture_image::CapturedRgba {
    let mut env = render_environment();
    let runtime = block_on_main(30.0, waterui_graphics::gpu::GpuRuntime::new())
        .expect("the harness provides a GPU runtime");
    install_gpu(&mut env, runtime);
    let mtm = MainThreadMarker::new().expect("captures run on the main thread");
    block_on_main(30.0, crate::capture_image::capture_rgba(view, &env, mtm))
        .expect("the window capture completes")
}

/// The view rasterized through the production
/// [`template_image`](crate::capture_image::template_image) path, capped at
/// `max_side` points.
#[cfg(all(feature = "gpu_surface", target_os = "ios"))]
pub fn capture_template_image(
    view: &cocoa_ui::PlatformView,
    max_side: f64,
) -> cocoa_ui::Retained<cocoa_ui::objc2_ui_kit::UIImage> {
    let mut env = render_environment();
    let runtime = block_on_main(30.0, waterui_graphics::gpu::GpuRuntime::new())
        .expect("the harness provides a GPU runtime");
    install_gpu(&mut env, runtime);
    block_on_main(
        30.0,
        crate::capture_image::template_image(view, &env, max_side),
    )
}

/// Installs the GPU owners onto an existing environment.
///
/// The runtime plus the owners `gpu_runtime::install_owners` puts beside
/// it — the set a `captures_content` transition and the filtered handler
/// resolve, exactly as `gpu_runtime::prepare` installs it in production;
/// trials that render `FilteredView` through the dispatcher need it on
/// the env they hand `dispatch::render`.
///
/// # Panics
///
/// Off the main thread.
#[cfg(feature = "gpu_surface")]
pub fn install_gpu(
    env: &mut waterui_backend_core::Environment,
    runtime: waterui_graphics::gpu::GpuRuntime,
) {
    env.insert(runtime);
    crate::gpu_runtime::install_owners(
        env,
        objc2::MainThreadMarker::new().expect("GPU owners install on the main thread"),
    );
    // The dispatcher captures the environment at install time — re-run
    // the install so its root env sees the GPU services just inserted
    // (`handler.set`-driven remounts render through it).
    crate::dispatch::install(env);
}

/// Gates the suite on one real trip through the simulator's Metal path:
/// runtime, pipeline creation, submission, completion.
///
/// A host display asleep when the run starts leaves these calls stalled
/// inside the process while the simulator resumes presenting — the
/// runner's `caffeinate` wakes the display but cannot observe the
/// in-process stall, and `simctl io screenshot` answers regardless
/// (#3529). The only honest readiness signal is a completed GPU trip:
/// this blocks the suite until one lands, bounded at `seconds` so a
/// truly dead device fails naming the bound instead of hanging a case.
/// Kept off the main thread where `wgpu` compiles Metal state the same
/// way `filtrate`'s `compile::validated` does.
#[cfg(all(target_os = "ios", not(catalyst), feature = "gpu_surface"))]
pub fn await_gpu(seconds: f64) {
    let _ = executor_core::try_init_local_executor(
        native_executor::NativeMainExecutor::new()
            .expect("the native suite runs on the process's main thread"),
    );
    // The stage the run is waiting on, for the timeout panic's name.
    let stage = std::cell::Cell::new("GPU runtime");
    // One absolute deadline bounds the whole gate — the pool witness and
    // every stage inside every trip spend from the same clock, never a
    // fresh `seconds` each.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(seconds);
    await_gpu_stage(seconds, &stage, gpu_readiness_trip(&stage, 0, deadline));
    // One landed trip proves the first stall unstuck — not that the
    // cold-boot window passed: it recurs per call site until it closes
    // (#3798). A repeat trip landing inside a fast bound is the warmth
    // signal — each probes a fresh pipeline (`salt` varies the shader)
    // so warmth covers call sites the first trip never walked; retry
    // until one lands within the same total budget.
    stage.set("warmth");
    let mut salt = 0u32;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(
            !left.is_zero(),
            "the GPU readiness warmth stage did not settle within {seconds}s"
        );
        salt += 1;
        // The probe's own deadline — inside `poll()` the trip's pool
        // witness pumps and joins on this bound, so a stalled drawable
        // pool cannot stretch the "fast" probe to the gate's clock.
        let probe_deadline =
            std::time::Instant::now() + left.min(std::time::Duration::from_secs(5));
        let trip = poll_gpu_stage(
            probe_deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_secs_f64(),
            &stage,
            gpu_readiness_trip(&stage, salt, probe_deadline),
        );
        match trip {
            // A hard error the trip modelled — not a warmup miss: the
            // suite sees the real failure, never a retry (#3812).
            ProbeOutcome::Failed(reason) => panic!("{reason}"),
            ProbeOutcome::TimedOut => continue,
            ProbeOutcome::Ready => {}
        }
        let fresh = poll_gpu_stage(
            probe_deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_secs_f64(),
            &stage,
            // Instance-level warmth: the gate's own runtime proves
            // nothing about a *fresh* one — a test still stalls inside
            // its own `GpuRuntime::new` if instance startup is cold
            // (#3798). A new instance landing inside the bound is the
            // honest signal for that path; its `Err` is a real failure,
            // not warmth.
            async {
                waterui_graphics::gpu::GpuRuntime::new()
                    .await
                    .map(|_| ())
                    .map_err(|error| TripFail::Failed(error.to_string()))
            },
        );
        match fresh {
            ProbeOutcome::Failed(reason) => panic!("{reason}"),
            ProbeOutcome::TimedOut => {}
            ProbeOutcome::Ready => return,
        }
    }
}

/// The trip `await_gpu` blocks on: runtime → pipeline compile → one real
/// presented frame → queue completion.
#[cfg(all(target_os = "ios", not(catalyst), feature = "gpu_surface"))]
#[expect(
    clippy::future_not_send,
    reason = "the gate polls the future by hand on the main thread; the MetalPresenter it holds across the wait is single-threaded"
)]
async fn gpu_readiness_trip(
    stage: &std::cell::Cell<&'static str>,
    salt: u32,
    deadline: std::time::Instant,
) -> Result<(), TripFail> {
    use waterui_graphics::gpu::wgpu;
    {
        let runtime = waterui_graphics::gpu::GpuRuntime::new()
            .await
            .expect("the harness provides a GPU runtime");
        let context = runtime.context();
        let device = context.device().clone();
        let queue = context.queue().clone();
        // Pipeline creation compiles Metal shader state on the calling
        // thread — the same `blocking::unblock` trip `filtrate`'s
        // `compile::validated` takes, so the gate warms exactly the path
        // the suites' effect setup stalls on (#3529).
        stage.set("pipeline compile");
        let compile_device = device.clone();
        blocking::unblock(move || {
            // `filtrate`'s `compile::validated` wraps pipeline creation in a
            // validation error scope; the gate takes the same trip so the
            // warmed path matches what effect setup walks.
            let error_scope = compile_device.push_error_scope(wgpu::ErrorFilter::Validation);
            // `salt` varies the fragment's constant so every probe
            // compiles a pipeline Metal has never seen — a fast compile
            // then proves the service is warm for any new shader, not
            // that the cache hit this one again (#3798).
            let module = compile_device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("native-test readiness"),
                source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Owned(format!(
                    "@vertex fn vs() -> @builtin(position) vec4f {{ return vec4f(); }}
                     @fragment fn fs() -> @location(0) vec4f {{ return vec4f({salt}.0); }}",
                ))),
            });
            let _pipeline =
                compile_device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("native-test readiness"),
                    layout: None,
                    vertex: wgpu::VertexState {
                        module: &module,
                        entry_point: Some("vs"),
                        buffers: &[],
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &module,
                        entry_point: Some("fs"),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            blend: None,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                    }),
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    multiview_mask: None,
                    cache: None,
                });
            assert!(
                futures::executor::block_on(error_scope.pop()).is_none(),
                "the readiness pipeline compiles without validation errors"
            );
        })
        .await;
        // A queue submission alone is not presenting (#3529): the stall the
        // issue describes keeps `CAMetalDisplayLink` from ever delivering a
        // drawable — `present_readiness_frame` drives the real
        // render → present → completion loop against a visible layer.
        stage.set("frame presentation");
        present_readiness_frame(&context, deadline).await?;
        // One queue-completion trip proves the GPU side of the frame
        // settled too — `submit_with_completion` carries the error a dead
        // device would surface instead of letting the case discover it.
        stage.set("submission completion");
        let mtm = MainThreadMarker::new().expect("the readiness gate polls on the main thread");
        let (done, submitted) = futures::channel::oneshot::channel();
        crate::gpu_completion::submit_with_completion(
            mtm,
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("native-test readiness"),
            }),
            &context,
            move |result| {
                let _ = done.send(result);
            },
        );
        let result = submitted
            .await
            .expect("the readiness submission reports its completion");
        result.map_err(|failure| {
            TripFail::Failed(format!("the readiness submission failed: {failure}"))
        })?;
        let _ = queue;
        Ok(())
    }
}

/// The readiness gate's window: scene-attached when the host connects a
/// scene — `drawViewHierarchy` only captures composited content under a
/// real `UIWindowScene`; the scene-less spawn answers `false` forever.
#[cfg(all(target_os = "ios", not(catalyst), feature = "gpu_surface"))]
fn readiness_window(mtm: MainThreadMarker) -> cocoa_ui::Retained<cocoa_ui::objc2_ui_kit::UIWindow> {
    cocoa_ui::bitmap::any_window_scene().map_or_else(
        || spawned_window(mtm),
        |scene| {
            use cocoa_ui::objc2::MainThreadOnly as _;
            let window = cocoa_ui::objc2_ui_kit::UIWindow::initWithWindowScene(
                cocoa_ui::objc2_ui_kit::UIWindow::alloc(mtm),
                &scene,
            );
            window.setFrame(window.screen().bounds());
            window
        },
    )
}

/// Presents one real frame end to end: a `CAMetalLayer` in a visible
/// window, one clear encoded into the `CAMetalDisplayLink`-delivered
/// drawable's texture, `presentDrawable` on that same command buffer,
/// and the buffer's completed handler — so a wedged display path holds
/// the suite here instead of inside a case.
#[cfg(all(target_os = "ios", not(catalyst), feature = "gpu_surface"))]
#[expect(
    clippy::future_not_send,
    reason = "the gate polls the future by hand on the main thread; the MetalPresenter and UIWindow it holds across the wait are single-threaded"
)]
async fn present_readiness_frame(
    context: &waterui_graphics::gpu::SharedGpuContext,
    deadline: std::time::Instant,
) -> Result<(), TripFail> {
    use cocoa_ui::objc2::Message;
    use cocoa_ui::objc2_metal::{
        MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLDevice,
        MTLLoadAction, MTLRenderPassDescriptor, MTLStoreAction,
    };
    let (present_tx, present_rx) = futures::channel::oneshot::channel::<Result<(), String>>();
    let present_tx = std::cell::RefCell::new(Some(present_tx));
    let armed = std::rc::Rc::new(std::cell::Cell::new(false));
    let mtm = MainThreadMarker::new().expect("the readiness gate polls on the main thread");
    let present_window = readiness_window(mtm);
    let controller = cocoa_ui::uikit::ViewController::new(mtm, cocoa_ui::uikit::window_root(mtm));
    let host = controller.host_view().retain();
    present_window.setRootViewController(Some(&controller));
    present_window.makeKeyAndVisible();
    cocoa_ui::view::set_frame(&host, cocoa_ui::view::bounds(&present_window));
    present_window.layoutIfNeeded();
    let layer = cocoa_ui::objc2_quartz_core::CAMetalLayer::new();
    let probe_layer = layer.clone();
    host.layer().addSublayer(&layer);
    let bounds = cocoa_ui::view::bounds(&host);
    assert!(
        bounds.size.width > 0.0 && bounds.size.height > 0.0,
        "the readiness host lays out before the metal layer mounts"
    );
    layer.setFrame(bounds.into());
    let render_queue = crate::gpu_runtime::raw_metal_device(context)
        .newCommandQueue()
        .expect("the readiness device creates a command queue");
    let armed_slot = armed.clone();
    let pool_queue = render_queue.clone();
    let presenter = cocoa_ui::metal_presenter::MetalPresenter::new(
        &host,
        layer,
        std::rc::Rc::new(move |frame| {
            // The probe fires exactly once: the first frame encodes,
            // commits, and presents; every later update returns before
            // touching a drawable, queue, or buffer.
            if armed_slot.get() {
                return;
            }
            let drawable = cocoa_ui::objc2::runtime::ProtocolObject::<
                dyn cocoa_ui::objc2_metal::MTLDrawable,
            >::from_retained(frame.drawable());
            let texture = frame.texture();
            if let Some(tx) = present_tx.borrow_mut().take() {
                armed_slot.set(true);
                let buffer = render_queue
                    .commandBuffer()
                    .expect("the readiness queue hands a command buffer");
                let pass = MTLRenderPassDescriptor::renderPassDescriptor();
                let attachment = unsafe {
                    // SAFETY: index 0 is the first color attachment every
                    // render pass descriptor answers.
                    pass.colorAttachments().objectAtIndexedSubscript(0)
                };
                attachment.setTexture(Some(&texture));
                attachment.setLoadAction(MTLLoadAction::Clear);
                attachment.setStoreAction(MTLStoreAction::Store);
                attachment.setClearColor(MTLClearColor {
                    red: 0.0,
                    green: 0.0,
                    blue: 1.0,
                    alpha: 1.0,
                });
                let render = buffer
                    .renderCommandEncoderWithDescriptor(&pass)
                    .expect("the readiness pass opens a render encoder");
                render.endEncoding();
                arm_present_witness(&buffer, drawable, tx);
                buffer.commit();
            }
            // (water-rs/waterui#3529).
        }),
        false,
    );
    presenter.set_device(&crate::gpu_runtime::raw_metal_device(context));
    presenter.set_drawable_size(cocoa_ui::objc2_core_foundation::CGSize::new(64.0, 64.0));
    presenter.set_paused(false);
    // `MetalPresenter` reconfigures the layer for its own cadence —
    // including resetting `presentsWithTransaction` — so the flag is
    // asserted only after the presenter settles. With it, this frame's
    // drawable presentation rides the CoreAnimation commit the callback
    // ends, and that commit's completion is the display-side witness for
    // the frame (the documented stand-in for the `addPresentedHandler`/
    // `presentedTime` APIs `CAMetalDrawable` lacks on iOS).
    probe_layer.setPresentsWithTransaction(true);
    present_rx
        .await
        .expect("the readiness present delivers its frame or the sender drops")
        .unwrap_or_else(|reason| panic!("the readiness frame failed: {reason}"));
    pool_display_witness(
        context,
        probe_layer.frame(),
        &host.layer(),
        &pool_queue,
        deadline,
    )
    .await?;
    drop(presenter);
    drop(present_window);
    Ok(())
}
/// The display-side witness `CATransaction` completion cannot give: a
/// bounded drawable pool recycles a slot only when Core Animation has
/// finished displaying it, so blocking on `nextDrawable` resolves exactly
/// when a frame went on screen. Runs on a sibling layer:
/// `CAMetalDisplayLink`-driven layers forbid `nextDrawable` outright
/// (water-rs/waterui#3529).
#[cfg(all(target_os = "ios", not(catalyst), feature = "gpu_surface"))]
#[expect(
    clippy::future_not_send,
    reason = "the gate polls the future by hand on the main thread; the ObjC objects it holds across the wait are single-threaded"
)]
async fn pool_display_witness(
    context: &waterui_graphics::gpu::SharedGpuContext,
    frame: cocoa_ui::objc2_core_foundation::CGRect,
    host_layer: &cocoa_ui::objc2_quartz_core::CALayer,
    queue: &cocoa_ui::Retained<
        cocoa_ui::objc2::runtime::ProtocolObject<dyn cocoa_ui::objc2_metal::MTLCommandQueue>,
    >,
    deadline: std::time::Instant,
) -> Result<(), TripFail> {
    use cocoa_ui::objc2_metal::{
        MTLClearColor, MTLCommandBuffer as _, MTLCommandEncoder as _, MTLCommandQueue as _,
        MTLLoadAction, MTLRenderPassDescriptor, MTLStoreAction,
    };
    use cocoa_ui::objc2_quartz_core::CAMetalDrawable as _;
    // The display-side witness `CATransaction` completion cannot give:
    // a one-slot drawable pool recycles its drawable only when Core
    // Animation has finished displaying it, so blocking on
    // `nextDrawable` resolves exactly when a frame went on screen — a
    // submitted, scheduled, transaction-committed frame that never
    // displayed keeps the pool held and times the probe out. The probe
    // runs on a sibling layer: `CAMetalDisplayLink`-driven layers forbid
    // `nextDrawable` outright (water-rs/waterui#3529).
    let pool_layer = cocoa_ui::objc2_quartz_core::CAMetalLayer::new();
    pool_layer.setDevice(Some(&crate::gpu_runtime::raw_metal_device(context)));
    pool_layer.setMaximumDrawableCount(2);
    pool_layer.setPresentsWithTransaction(true);
    pool_layer.setFrame(frame);
    pool_layer.setDrawableSize(cocoa_ui::objc2_core_foundation::CGSize::new(
        frame.size.width,
        frame.size.height,
    ));
    host_layer.addSublayer(&pool_layer);
    let pool_drawable = pool_layer
        .nextDrawable()
        .expect("a fresh pool hands its drawable");
    // The second slot is held too: with every drawable outstanding, the
    // probe's `nextDrawable` below unblocks only when this one presents.
    let pool_spare = pool_layer
        .nextDrawable()
        .expect("a fresh pool hands its spare drawable");
    // Negative control: unpresented drawables never hold the pool —
    // `nextDrawable` vends a fresh one while both stay outstanding, so a
    // block can come only from drawables the compositor took to display
    // (water-rs/waterui#3529).
    assert!(
        pool_layer.nextDrawable().is_some(),
        "an unpresented pool must still vend — the control isolates presented-outstanding as the blocker"
    );
    let spare_buffer = queue
        .commandBuffer()
        .expect("the readiness queue hands the spare buffer");
    arm_present_witness(
        &spare_buffer,
        cocoa_ui::objc2::runtime::ProtocolObject::<
            dyn cocoa_ui::objc2_metal::MTLDrawable,
        >::from_retained(pool_spare.clone()),
        futures::channel::oneshot::channel::<Result<(), String>>().0,
    );
    spare_buffer.commit();
    let pool_buffer = queue
        .commandBuffer()
        .expect("the readiness queue hands the pool buffer");
    let pool_pass = MTLRenderPassDescriptor::renderPassDescriptor();
    let pool_attachment = unsafe {
        // SAFETY: index 0 is the first color attachment every render
        // pass descriptor answers.
        pool_pass.colorAttachments().objectAtIndexedSubscript(0)
    };
    pool_attachment.setTexture(Some(&pool_drawable.texture()));
    pool_attachment.setLoadAction(MTLLoadAction::Clear);
    pool_attachment.setStoreAction(MTLStoreAction::Store);
    pool_attachment.setClearColor(MTLClearColor {
        red: 0.0,
        green: 1.0,
        blue: 0.0,
        alpha: 1.0,
    });
    let pool_render = pool_buffer
        .renderCommandEncoderWithDescriptor(&pool_pass)
        .expect("the pool pass opens a render encoder");
    pool_render.endEncoding();
    let (pool_tx, pool_rx) = futures::channel::oneshot::channel::<Result<(), String>>();
    arm_present_witness(
        &pool_buffer,
        cocoa_ui::objc2::runtime::ProtocolObject::<
            dyn cocoa_ui::objc2_metal::MTLDrawable,
        >::from_retained(pool_drawable.clone()),
        pool_tx,
    );
    pool_buffer.commit();
    pool_rx
        .await
        .expect("the pool present delivers or the sender drops")
        .unwrap_or_else(|reason| panic!("the pool frame failed: {reason}"));
    // `allowsNextDrawableTimeout` bounds every single `nextDrawable`
    // call to about a second, so the worker retries until the gate's
    // shared deadline while the main thread keeps its run loop turning —
    // presentation needs main-thread transactions committed.
    let layer_ptr = cocoa_ui::Retained::as_ptr(&pool_layer) as usize;
    let worker = std::thread::spawn(move || {
        let layer = unsafe {
            // SAFETY: `pool_layer` is retained by this test and released
            // only after the worker joins; `nextDrawable` is the
            // documented render-thread entry point.
            &*(layer_ptr as *const cocoa_ui::objc2_quartz_core::CAMetalLayer)
        };
        while std::time::Instant::now() < deadline {
            if layer.nextDrawable().is_some() {
                return true;
            }
        }
        false
    });
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let _ = pump_main_until(remaining.as_secs_f64(), || worker.is_finished());
    let pool_presented = worker
        .join()
        .expect("the readiness pool worker always exits at the deadline");
    if !pool_presented {
        return Err(TripFail::TimedOut);
    }
    Ok(())
}

/// The witness tally the two completion paths share — the Metal buffer
/// handler may run on any driver thread while the transaction
/// completion lands on the main one, so it rides a mutex.
#[cfg(all(target_os = "ios", not(catalyst), feature = "gpu_surface"))]
type WitnessState = std::sync::Mutex<(
    Option<futures::channel::oneshot::Sender<Result<(), String>>>,
    u8,
)>;

/// Arms the frame's two witnesses: the buffer carrying the clear must
/// report `MTLCommandBufferStatusCompleted` — an error propagates its
/// reason — and the transaction carrying the present must complete.
///
/// Transaction-synchronized presentation forbids the convenience
/// `presentDrawable`: once the buffer is scheduled the drawable
/// presents at the commit carrying it. The schedule witness fires on a
/// driver thread, so the present hops back to the main transaction that
/// claims the completion block.
#[cfg(all(target_os = "ios", not(catalyst), feature = "gpu_surface"))]
fn arm_present_witness(
    buffer: &cocoa_ui::objc2::runtime::ProtocolObject<dyn cocoa_ui::objc2_metal::MTLCommandBuffer>,
    drawable: cocoa_ui::Retained<
        cocoa_ui::objc2::runtime::ProtocolObject<dyn cocoa_ui::objc2_metal::MTLDrawable>,
    >,
    tx: futures::channel::oneshot::Sender<Result<(), String>>,
) {
    use cocoa_ui::objc2_metal::{MTLCommandBuffer, MTLDrawable};

    let state = std::sync::Arc::new(WitnessState::new((Some(tx), 0u8)));
    let complete = {
        let state = state.clone();
        block2::RcBlock::new(
            move |buf: core::ptr::NonNull<
                cocoa_ui::objc2::runtime::ProtocolObject<
                    dyn cocoa_ui::objc2_metal::MTLCommandBuffer,
                >,
            >| {
                // SAFETY: Metal delivers the handler a valid buffer.
                let buf = unsafe { buf.as_ref() };
                witness_signal(
                    &state,
                    if buf.status() == cocoa_ui::objc2_metal::MTLCommandBufferStatus::Completed {
                        Ok(())
                    } else {
                        Err(format!(
                            "command buffer status {:?}: {:?}",
                            buf.status(),
                            buf.error()
                        ))
                    },
                );
            },
        )
    };
    let scheduled = block2::RcBlock::new(
        move |_buf: core::ptr::NonNull<
            cocoa_ui::objc2::runtime::ProtocolObject<dyn cocoa_ui::objc2_metal::MTLCommandBuffer>,
        >| {
            let state = state.clone();
            let drawable = drawable.clone();
            let on_main = block2::RcBlock::new(move || {
                drawable.present();
                // The completion block rides the transaction this
                // present is bound to — its fire marks the commit that
                // put the frame on screen.
                let state = state.clone();
                let committed = block2::RcBlock::new(move || {
                    witness_signal(&state, Ok(()));
                });
                unsafe {
                    // SAFETY: the block matches the documented signature
                    // and is set on the implicit transaction the next
                    // line commits.
                    cocoa_ui::objc2_quartz_core::CATransaction::setCompletionBlock(Some(
                        &committed,
                    ));
                }
                cocoa_ui::objc2_quartz_core::CATransaction::commit();
            });
            unsafe {
                // SAFETY: `on_main` outlives the call — `performBlock`
                // copies the block.
                cocoa_ui::objc2_foundation::NSRunLoop::mainRunLoop().performBlock(&on_main);
            }
        },
    );
    unsafe {
        // SAFETY: the blocks match their documented signatures, attached
        // before `commit` as the API requires.
        buffer
            .addCompletedHandler(block2::RcBlock::as_ptr(&complete)
                as cocoa_ui::objc2_metal::MTLCommandBufferHandler);
        buffer
            .addScheduledHandler(block2::RcBlock::as_ptr(&scheduled)
                as cocoa_ui::objc2_metal::MTLCommandBufferHandler);
    }
}

/// One witness event — the buffer's completion or the present's
/// transaction completion — tallied into the gate's release. Two `Ok`s
/// release it; the first error propagates its reason.
#[cfg(all(target_os = "ios", not(catalyst), feature = "gpu_surface"))]
fn witness_signal(state: &WitnessState, outcome: Result<(), String>) {
    let mut state = state
        .lock()
        .expect("the readiness witness state is never poisoned");
    if let Err(reason) = outcome {
        if let Some(tx) = state.0.take() {
            let _ = tx.send(Err(reason));
        }
    } else {
        state.1 += 1;
        if state.1 == 2
            && let Some(tx) = state.0.take()
        {
            let _ = tx.send(Ok(()));
        }
    }
}

/// What a readiness trip answers — the probe retries only `TimedOut`;
/// `Failed` carries a real error the suite must see, never a warmup
/// state (#3812).
#[cfg(all(target_os = "ios", not(catalyst), feature = "gpu_surface"))]
enum TripFail {
    TimedOut,
    Failed(String),
}

/// What a bounded probe reports.
#[cfg(all(target_os = "ios", not(catalyst), feature = "gpu_surface"))]
enum ProbeOutcome {
    Ready,
    TimedOut,
    Failed(String),
}

#[cfg(all(target_os = "ios", not(catalyst), feature = "gpu_surface"))]
fn await_gpu_stage(
    seconds: f64,
    stage: &std::cell::Cell<&'static str>,
    future: impl core::future::Future<Output = Result<(), TripFail>>,
) {
    match poll_gpu_stage(seconds, stage, future) {
        ProbeOutcome::Ready => {}
        ProbeOutcome::TimedOut => {
            panic!(
                "the GPU readiness {} stage did not settle within {seconds}s",
                stage.get(),
            );
        }
        ProbeOutcome::Failed(reason) => panic!("{reason}"),
    }
}

/// The hand-rolled poll `await_gpu_stage` panics through: `false` at the
/// deadline so the warmth probe can retry a stalled trip instead of
/// failing the suite on it.
#[cfg(all(target_os = "ios", not(catalyst), feature = "gpu_surface"))]
fn poll_gpu_stage(
    seconds: f64,
    stage: &std::cell::Cell<&'static str>,
    future: impl core::future::Future<Output = Result<(), TripFail>>,
) -> ProbeOutcome {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::Instant;
    struct Flag(Arc<AtomicBool>);
    impl Wake for Flag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }
    let woken = Arc::new(AtomicBool::new(false));
    let waker = Waker::from(Arc::new(Flag(Arc::clone(&woken))));
    let mut cx = Context::from_waker(&waker);
    let mut gate = core::pin::pin!(future);
    let start = Instant::now();
    let _ = stage;
    loop {
        woken.store(false, Ordering::Release);
        // `catch_unwind` only catches errors the trip did not model —
        // its own timeout path returns `Err(TimedOut)` so the warmth
        // loop retries; every real failure lands in `Failed` and
        // propagates with its message (#3812).
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| gate.as_mut().poll(&mut cx)));
        match outcome {
            Ok(Poll::Ready(Ok(()))) => {
                // A `poll` that blocked past the bound and still resolved
                // is a slow trip, not a warm one — the warmth probe
                // counts only completion inside the bound (#3798).
                return if start.elapsed().as_secs_f64() < seconds {
                    ProbeOutcome::Ready
                } else {
                    ProbeOutcome::TimedOut
                };
            }
            Ok(Poll::Ready(Err(TripFail::TimedOut))) => return ProbeOutcome::TimedOut,
            Ok(Poll::Ready(Err(TripFail::Failed(reason)))) => {
                return ProbeOutcome::Failed(reason);
            }
            Ok(Poll::Pending) => {}
            Err(payload) => {
                let reason = payload
                    .downcast_ref::<&str>()
                    .map(|m| (*m).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "the readiness trip panicked".to_string());
                return ProbeOutcome::Failed(reason);
            }
        }
        if start.elapsed().as_secs_f64() >= seconds {
            return ProbeOutcome::TimedOut;
        }
        pump_main_until(0.05, || woken.load(Ordering::Acquire));
    }
}

/// Rehosts the detached `view` the way `capture_rgba` does.
///
/// The view goes into the offscreen capture window and is laid out
/// immediately; `inspect` then runs with the rect
/// `LayoutContext::of(view).safe_rect()` answers, while the view is still
/// rehosted. The view is restored afterwards.
///
/// `device_band` is added to the capture root's safe area before the
/// layout pass. Whether `UIKit` propagates the scene's device bands into a
/// capture window depends on the runtime, so the band is supplied
/// explicitly and every runtime lays the view out under it.
///
/// # Panics
///
/// When no window scene can host the capture window, or `view` already
/// has a window.
#[cfg(target_os = "ios")]
pub fn with_capture_rehost<R>(
    mtm: MainThreadMarker,
    view: &cocoa_ui::Retained<cocoa_ui::PlatformView>,
    device_band: cocoa_ui::objc2_ui_kit::UIEdgeInsets,
    inspect: impl FnOnce(cocoa_ui::Rect) -> R,
) -> R {
    let _host = crate::capture_image::WindowHost::attach_if_windowless(view, None, mtm)
        .expect("the harness application owns a window scene")
        .expect("a detached view has no window to begin with");
    cocoa_ui::view::window(view)
        .and_then(|window| window.rootViewController())
        .expect("a capture window is mounted through its root controller")
        .setAdditionalSafeAreaInsets(device_band);
    cocoa_ui::view::layout_immediately(view);
    inspect(crate::native_layout::LayoutContext::of(view).safe_rect())
}

/// Renders `view` against [`render_environment`] through the typed
/// dispatch entry point.
#[must_use]
pub fn render(view: impl waterui_backend_core::View) -> crate::contract::NativeLeaf {
    crate::dispatch::render(
        waterui_backend_core::AnyView::new(view),
        &render_environment(),
        MainThreadMarker::new().expect("rendering runs on the main thread"),
    )
}

/// The kit view a `ScrollView` renders into.
#[cfg(target_os = "macos")]
pub type ScrollSurface = cocoa_ui::appkit::ScrollView;
/// The kit view a `ScrollView` renders into.
#[cfg(target_os = "ios")]
pub type ScrollSurface = cocoa_ui::uikit::ScrollView;
/// The kit view a `List` renders into.
#[cfg(target_os = "macos")]
pub type ListSurface = cocoa_ui::appkit::ListTableView;
/// The kit view a `List` renders into.
#[cfg(target_os = "ios")]
pub type ListSurface = cocoa_ui::uikit::TableView;

/// The offset that puts `row`'s top edge at the viewport's top.
///
/// Read before any clamp: `rectOfRow`'s origin minus the top content inset
/// on `AppKit`; `rectForRowAtIndexPath`'s origin in section 0 minus the
/// adjusted top inset on `UIKit`, read as the table stands now, since
/// `UIKit` sizes unseen rows by estimate.
#[must_use]
pub fn list_row_top(table: &ListSurface, row: usize) -> cocoa_ui::Point {
    #[cfg(target_os = "macos")]
    {
        cocoa_ui::Point::new(
            0.0,
            table.rect_of_row(row).origin.y - table.contentInsets().top,
        )
    }
    #[cfg(target_os = "ios")]
    {
        use cocoa_ui::objc2_ui_kit::NSIndexPathUIKitAdditions;
        let index = cocoa_ui::objc2_foundation::NSIndexPath::indexPathForRow_inSection(
            isize::try_from(row).expect("the row fits an NSInteger"),
            0,
        );
        cocoa_ui::Point::new(
            0.0,
            table.rectForRowAtIndexPath(&index).origin.y - table.adjustedContentInset().top,
        )
    }
}

/// The scroll suites' surface, rendered but not mounted: a vertical
/// scroll over a 2000pt document, driven by `controller` and reporting its
/// offset into `offset` — with the leaf that owns its watchers.
#[must_use]
pub fn scroll_surface(
    controller: &waterui_layout::scroll::ScrollController<waterui_core::layout::Point>,
    offset: &nami::Binding<waterui_core::layout::Point>,
) -> (
    crate::contract::NativeLeaf,
    cocoa_ui::Retained<ScrollSurface>,
) {
    use objc2::Message;
    use waterui_layout::frame::Frame;
    use waterui_layout::scroll::scroll;
    use waterui_text::text;

    let leaf = render(
        scroll(Frame::new(text("document")).height(2000.0))
            .scroll_controller(controller)
            .report_offset(offset),
    );
    let surface = leaf
        .view()
        .downcast_ref::<ScrollSurface>()
        .expect("a ScrollView renders the kit's scroll surface")
        .retain();
    (leaf, surface)
}

/// The list suites' row body — identical one-line rows; the cases assert
/// positions, not labels.
pub fn row_item() -> waterui_text::Text {
    waterui_text::text("row")
}

/// The list suites' table, rendered but not mounted: `rows` in a list
/// driven by `controller`, with the leaf that owns its wiring.
#[must_use]
pub fn row_list<V: waterui_core::View>(
    rows: Vec<fn() -> V>,
    controller: &waterui_layout::scroll::ScrollController<usize>,
) -> (crate::contract::NativeLeaf, cocoa_ui::Retained<ListSurface>) {
    use objc2::Message;
    use waterui_controls::list::List;
    use waterui_core::id::SelfId;

    let ids: Vec<SelfId<usize>> = (0..rows.len()).map(SelfId::new).collect();
    let leaf = render(
        List::for_each(ids, move |id| rows[id.into_inner()]()).scroll_controller(controller),
    );
    let table = leaf
        .view()
        .downcast_ref::<ListSurface>()
        .expect("a List renders the kit's table surface")
        .retain();
    (leaf, table)
}

/// A sectioned list's table, rendered but not mounted: "A" with two rows
/// and "B" with one, each under a header.
#[must_use]
pub fn sectioned_row_list() -> (crate::contract::NativeLeaf, cocoa_ui::Retained<ListSurface>) {
    use objc2::Message;
    use waterui_controls::list::{List, Section};
    use waterui_core::views::ForEach;

    let leaf = render(List::content((
        Section::new("A").content(ForEach::new(["a1", "a2"], |_| row_item())),
        Section::new("B").content(ForEach::new(["b1"], |_| row_item())),
    )));
    let table = leaf
        .view()
        .downcast_ref::<ListSurface>()
        .expect("a List renders the kit's table surface")
        .retain();
    (leaf, table)
}

/// Reads the standard menu bar as `menus::install_default_with_close_window`
/// builds it — for the native suite to assert the standard items' rows without
/// an `AppKit` handle of its own.
#[cfg(target_os = "macos")]
pub mod menus {
    use cocoa_ui::MainThreadMarker;
    use cocoa_ui::appkit::Application;
    use cocoa_ui::objc2_app_kit::{NSApplication, NSEventModifierFlags};
    use cocoa_ui::objc2_foundation::NSString;
    use waterui_controls::menu::{CloseWindowPlacement, Shortcut};

    /// One row of a built menu — what a case asserts without touching
    /// `NSMenuItem`.
    #[derive(Debug)]
    #[non_exhaustive]
    pub struct MenuRow {
        /// The row's title.
        title: String,
        /// Its key equivalent — `""` for none.
        key_equivalent: String,
        /// The modifiers its key equivalent takes.
        modifiers: NSEventModifierFlags,
        /// The name of the selector the row sends, when it sends one —
        /// `performClose:` on the standard Close item.
        action: Option<String>,
        /// Whether the row reports enabled after a validation pass.
        enabled: bool,
        /// Whether the row is a separator.
        separator: bool,
    }

    impl MenuRow {
        /// The row's title.
        #[must_use]
        pub const fn title(&self) -> &str {
            self.title.as_str()
        }

        /// Its key equivalent — `""` for none.
        #[must_use]
        pub const fn key_equivalent(&self) -> &str {
            self.key_equivalent.as_str()
        }

        /// The modifiers its key equivalent takes.
        #[must_use]
        pub const fn modifiers(&self) -> NSEventModifierFlags {
            self.modifiers
        }

        /// The name of the selector the row sends, when it sends one —
        /// `performClose:` on the standard Close item.
        #[must_use]
        pub fn action(&self) -> Option<&str> {
            self.action.as_deref()
        }

        /// Whether the row reports enabled after a validation pass.
        #[must_use]
        pub const fn enabled(&self) -> bool {
            self.enabled
        }

        /// Whether the row is a separator.
        #[must_use]
        pub const fn separator(&self) -> bool {
            self.separator
        }
    }

    /// The Window menu's rows in the standard bar `menus::install_default_with_close_window` builds.
    ///
    /// Installs that bar — the default menus plus nothing declared, with
    /// `close_chord` the chord its Close item carries — then runs an
    /// `update()` validation pass on the Window menu, so `enabled`
    /// answers what the responder chain can take.
    #[must_use]
    pub fn window_menu_rows(
        mtm: MainThreadMarker,
        close_window: CloseWindowPlacement,
        close_chord: Option<&Shortcut>,
    ) -> Vec<MenuRow> {
        let application = Application::shared(mtm);
        crate::menus::install_default_with_close_window(
            mtm,
            &application,
            close_window,
            close_chord,
        );
        let main = NSApplication::sharedApplication(mtm)
            .mainMenu()
            .expect("install sets the main menu");
        let window_menu = main
            .itemWithTitle(&NSString::from_str("Window"))
            .and_then(|item| item.submenu())
            .expect("the standard bar's Window item opens a submenu");
        window_menu.update();
        window_menu
            .itemArray()
            .iter()
            .map(|item| MenuRow {
                title: item.title().to_string(),
                key_equivalent: item.keyEquivalent().to_string(),
                modifiers: item.keyEquivalentModifierMask(),
                action: item.action().map(|sel| {
                    sel.name()
                        .to_str()
                        .expect("selector names are ASCII")
                        .into()
                }),
                enabled: item.isEnabled(),
                separator: item.isSeparatorItem(),
            })
            .collect()
    }
}

/// The inspector tree `walk` produces over `root` — a trial's read of
/// the published hierarchy without driving the inspect gesture.
pub fn inspector_tree(
    root: &cocoa_ui::PlatformView,
) -> Vec<waterui_backend_core::inspector::protocol::TreeNode> {
    crate::inspector::recordable_tree(root)
}

/// Navigation chrome drawn in content sits at the top of its host.
///
/// A borderless window has no toolbar to take the chrome, so a page's
/// header and a tab host's strip are drawn in content. `HostView` is
/// flipped, so both must dock at the smallest y of the host, the top, with
/// the content below them.
#[cfg(target_os = "macos")]
pub mod chrome_top {
    use cocoa_ui::objc2_app_kit::{NSSegmentedControl, NSTextField, NSView};
    use cocoa_ui::{MainThreadMarker, Retained};
    use nami::binding;
    use waterui_backend_core::navigation::{NavigationView, Tab, TabStyle, Tabs};
    use waterui_backend_core::window::WindowStyle;
    use waterui_core::layout::Size;
    use waterui_text::text;

    use super::{MAIN_QUEUE_DEADLINE, pump_main_until, window_environment};

    /// The text the fixtures show as their content.
    const MARKER: &str = "chrome-top-marker";

    /// The gap the tab host leaves between the page top and its strip.
    const STRIP_INSET: f64 = 8.0;

    /// The title the page's in-content header shows.
    const TITLE: &str = "chrome-top-title";

    /// Half a point: the distance at which an edge counts as reaching a
    /// boundary at any backing scale.
    const TOLERANCE: f64 = 0.5;

    /// `rect`, a rect in `view`'s coordinates, in window coordinates —
    /// where y grows upward whatever the view's own orientation.
    fn in_window(view: &NSView, rect: cocoa_ui::objc2_foundation::NSRect) -> (f64, f64) {
        let frame = view.convertRect_toView(rect, None);
        (frame.origin.y, frame.origin.y + frame.size.height)
    }

    /// The first text field under `root` showing `string`.
    fn label(root: &NSView, string: &str) -> Option<Retained<NSTextField>> {
        for sub in root.subviews() {
            if let Ok(field) = sub.clone().downcast::<NSTextField>()
                && field.stringValue().to_string() == string
            {
                return Some(field);
            }
            if let Some(found) = label(&sub, string) {
                return Some(found);
            }
        }
        None
    }

    /// The first segmented control under `root`.
    fn strip(root: &NSView) -> Option<Retained<NSSegmentedControl>> {
        for sub in root.subviews() {
            if let Ok(control) = sub.clone().downcast::<NSSegmentedControl>() {
                return Some(control);
            }
            if let Some(found) = strip(&sub) {
                return Some(found);
            }
        }
        None
    }

    /// Realizes `content` as a borderless window through the production
    /// root, lays it out and hands `check` the content view.
    fn realized<V: waterui_core::View>(
        mtm: MainThreadMarker,
        content: impl Fn() -> V + 'static,
        check: impl FnOnce(&NSView),
    ) {
        use waterui_backend_core::window::Window;

        let (mut env, _theme) = window_environment(mtm);
        env.insert(crate::first_paint::FirstPaint::default());
        let declaration = Window::new("Chrome Top", content)
            .style(WindowStyle::Borderless)
            .default_size(Size::new(700.0, 520.0));
        let host = crate::windows::realize(declaration, &env, mtm);
        let native = host.window().native();
        let root = native
            .contentView()
            .expect("the realized window has a content view");
        assert!(
            pump_main_until(MAIN_QUEUE_DEADLINE, || {
                root.layoutSubtreeIfNeeded();
                label(&root, MARKER).is_some()
            }),
            "the window must realize the fixture"
        );
        root.layoutSubtreeIfNeeded();
        check(&root);
        native.close();
        drop(host);
    }

    /// Window → standalone `NavigationView`: its in-content header sits at
    /// the top of the page and the content below it.
    pub fn a_standalone_page_header_sits_above_its_content(mtm: MainThreadMarker) {
        realized(
            mtm,
            || NavigationView::new(TITLE, text(MARKER)),
            |root| {
                let (_, window_top) = in_window(root, root.bounds());
                let title = label(root, TITLE).expect("the in-content header shows the title");
                let header =
                    cocoa_ui::view::superview(&title).expect("the title sits in the header");
                let (header_bottom, header_top) = in_window(&header, header.bounds());
                let content = label(root, MARKER).expect("the page shows its content");
                let (_, content_top) = in_window(&content, content.bounds());
                assert!(
                    (header_top - window_top).abs() <= TOLERANCE,
                    "the header must dock at the page top {window_top}, but its top is \
                     {header_top}"
                );
                assert!(
                    content_top <= header_bottom + TOLERANCE,
                    "the content must start below the header's bottom {header_bottom}, but \
                     its top is {content_top}"
                );
            },
        );
    }

    /// Window → `Tabs` with the segmented strip: the strip sits at the top
    /// of the page and the selected pane below it.
    pub fn a_tab_strip_sits_above_its_panes(mtm: MainThreadMarker) {
        realized(
            mtm,
            || {
                Tabs::new(
                    &binding(0usize),
                    (
                        Tab::new("First", || text(MARKER)),
                        Tab::new("Second", || text("second")),
                    ),
                )
                .style(TabStyle::Automatic)
            },
            |root| {
                let (_, window_top) = in_window(root, root.bounds());
                let strip = strip(root).expect("the host draws the segmented strip");
                let (strip_bottom, strip_top) = in_window(&strip, strip.bounds());
                let content = label(root, MARKER).expect("the selected pane shows its content");
                let (_, content_top) = in_window(&content, content.bounds());
                assert!(
                    (window_top - strip_top - STRIP_INSET).abs() <= TOLERANCE,
                    "the strip must sit {STRIP_INSET}pt below the page top {window_top}, but \
                     its top is {strip_top}"
                );
                assert!(
                    content_top <= strip_bottom + TOLERANCE,
                    "the pane must start below the strip's bottom {strip_bottom}, but its top \
                     is {content_top}"
                );
            },
        );
    }
}
