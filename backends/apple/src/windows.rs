//! Window realization — `WuiWindowManager` ported to the kit.
//!
//! macOS: a declared [`Window`] becomes a kit [`cocoa_ui::appkit::Window`]
//! whose title, frame, state, size limits, background and toolbar are all
//! wired two-way — declared signals drive the platform, platform events
//! publish back — and whose content is a dispatched leaf laid out inside a
//! host view. iOS has no runtime multi-window surface: opening a window at
//! runtime reports the unsupported-feature contract violation.

use alloc::boxed::Box;
use alloc::vec::Vec;

use cocoa_ui::MainThreadMarker;
#[cfg(target_os = "macos")]
use cocoa_ui::geometry::{Rect, Size};
use waterui_backend_core::Environment;
use waterui_backend_core::app::{WindowSink, Windows};
use waterui_backend_core::window::{Window, WindowChannel, WindowParts, WindowToolbar};
use waterui_core::extract::State as EnvState;
use waterui_core::handler::ViewBuilder;

use crate::contract::NativeLeaf;
use crate::dispatch;
use crate::frame_rate::WindowFrameRateVotes;

/// A window's content as this backend holds it: the content builder's type
/// is erased behind the one call that renders the window's tree, so
/// everything below the window dispatches statically.
pub type Root = Box<dyn Fn(&Environment, MainThreadMarker) -> NativeLeaf>;

/// A window's toolbar as this backend holds it: the toolbar view's type is
/// erased behind the one call that renders it, so everything below the toolbar
/// dispatches statically.
pub type ToolbarRoot = Box<dyn FnOnce(&Environment, MainThreadMarker) -> NativeLeaf>;

/// A window as this backend holds it, see [`Root`] and [`ToolbarRoot`].
pub type RootWindow = WindowParts<Root, Option<ToolbarRoot>>;

/// `window` as this backend holds it.
pub fn root_window<C: ViewBuilder, T: WindowToolbar>(
    window: Window<C, T>,
    env: &Environment,
) -> RootWindow {
    let handle = window.handle();
    window.into_parts(env).map(
        |content| -> Root { Box::new(move |env, mtm| dispatch::render(content.build(), env, mtm)) },
        |toolbar| {
            toolbar.into_view().map(|view| -> ToolbarRoot {
                Box::new(move |env, mtm| {
                    let env = env.extending(EnvState(handle.clone()));
                    dispatch::render(view, &env, mtm)
                })
            })
        },
    )
}

/// Collects startup [`RootWindow`]s from `windows` and connects every
/// [`WindowChannel`] to this backend's runtime window presenter.
pub fn connect_windows(windows: impl Windows, env: &Environment) -> Vec<RootWindow> {
    struct Collect<'a> {
        initial: Vec<RootWindow>,
        env: &'a Environment,
    }
    impl WindowSink for Collect<'_> {
        fn window<C: ViewBuilder, T: WindowToolbar>(&mut self, window: Window<C, T>) {
            self.initial.push(root_window(window, self.env));
        }

        fn channel<C: ViewBuilder, T: WindowToolbar>(&mut self, channel: WindowChannel<C, T>) {
            #[cfg(target_os = "macos")]
            let queued = imp::connect_channel(channel, self.env);
            #[cfg(target_os = "ios")]
            let queued = {
                let _ = self.env;
                channel.connect(|_| imp::show_unsupported_on_ios())
            };
            self.initial.extend(
                queued
                    .into_iter()
                    .map(|window| root_window(window, self.env)),
            );
        }
    }
    let mut collect = Collect {
        initial: Vec::with_capacity(windows.len()),
        env,
    };
    windows.for_each(&mut collect);
    collect.initial
}
#[cfg(target_os = "macos")]
use waterui_core::layout::{Point as WPoint, Rect as WRect, Size as WSize};

#[cfg(target_os = "macos")]
mod imp {
    use alloc::rc::{Rc, Weak};
    use alloc::vec::Vec;
    use core::cell::{Cell, RefCell};
    use core::mem::{replace, take};

    use super::{RootWindow, ToolbarRoot, WindowFrameRateVotes};
    use super::{into_kit_rect, into_kit_size, into_layout_rect};
    use cocoa_ui::appkit::{
        Application, AttentionRequest, HostView, TitleVisibility as KitTitleVisibility,
        TitlebarSeparatorStyle as KitTitlebarSeparatorStyle, WindowLevel as KitLevel, WindowStyle,
    };
    use cocoa_ui::main_queue::enqueue_local;
    use cocoa_ui::{MainThreadMarker, Retained};
    use nami::{Binding, Computed, Signal};
    use waterui_animation::animation::ChangeAnimation;
    use waterui_backend_core::Environment;
    use waterui_backend_core::window::{
        Activation, PresentMode, ResolvedWindowBackground, TitlebarSeparator, UserAttention,
        Window, WindowColorRange, WindowColorSpace, WindowHandle, WindowLevel, WindowState,
        WindowStyle as WuiStyle, WindowTitleVisibility, WindowToolbar,
    };
    use waterui_core::handler::ViewBuilder;

    use crate::contract::KeepAlive;

    /// Installs `view` — the rendered window-toolbar host — as `window`'s
    /// toolbar items: lone-child wrappers are descended and the first
    /// multi-child view's children become the items, as
    /// `WuiWindowToolbar.setWindowContent` answered them.
    fn install_toolbar(
        window: &cocoa_ui::objc2_app_kit::NSWindow,
        view: &cocoa_ui::objc2_app_kit::NSView,
        env: &Environment,
        keepalive: &mut KeepAlive,
    ) {
        // The mounted jobs handle travels in the window's keep-alive:
        // closing or remounting the toolbar cancels every icon raster the
        // install started.
        keepalive.keep(crate::toolbar::install_toolbar_items(window, view, env));
    }

    /// What an open window owns: the platform object, its host view, and
    /// every subscription and child leaf the window keeps alive. Dropping a
    /// host clears the root host's handlers, closes the window and stops
    /// the watchers.
    pub struct WindowHost {
        window: Rc<cocoa_ui::appkit::Window>,
        host: Retained<HostView>,
        keepalive: KeepAlive,
    }

    impl WindowHost {
        /// The realized window — the trials asserting what a declaration
        /// installed drive the platform object through it.
        #[cfg(feature = "native-test")]
        pub fn window(&self) -> &cocoa_ui::appkit::Window {
            &self.window
        }
    }

    impl Drop for WindowHost {
        fn drop(&mut self) {
            // The content view outlives this host inside `AppKit`; clearing
            // its handlers first releases what they own with the keepalive.
            self.host.clear_handlers();
        }
    }

    enum DeclaredPhase {
        Closed,
        PendingOpen,
        Open(WindowHost),
    }

    /// An app-declared window retained across close/reopen cycles and driven
    /// by its [`WindowState`] binding.
    struct DeclaredWindow {
        declaration: waterui_backend_core::window::WindowParts<super::Root>,
        toolbar: RefCell<Option<ToolbarRoot>>,
        env: Environment,
        phase: RefCell<DeclaredPhase>,
        applying_state: Rc<Cell<bool>>,
        publishing_state: Rc<Cell<bool>>,
        state_watch: RefCell<Option<KeepAlive>>,
    }

    /// Owns an app-declared window registration; dropping it stops observing
    /// its state binding and tears down any open platform window.
    pub struct DeclaredHandle(Rc<DeclaredWindow>);

    impl Drop for DeclaredHandle {
        fn drop(&mut self) {
            self.0.state_watch.borrow_mut().take();
            let host = replace(&mut *self.0.phase.borrow_mut(), DeclaredPhase::Closed);
            drop(host);
        }
    }

    impl DeclaredWindow {
        fn take_open_host(&self) -> Option<WindowHost> {
            let mut phase = self.phase.borrow_mut();
            if matches!(*phase, DeclaredPhase::Open(_)) {
                match replace(&mut *phase, DeclaredPhase::Closed) {
                    DeclaredPhase::Open(host) => Some(host),
                    _ => None,
                }
            } else {
                None
            }
        }

        fn handle_state_write(self: &Rc<Self>, mtm: MainThreadMarker) {
            let target = self.declaration.state().snapshot();
            if target == WindowState::Closed {
                let closing_host = {
                    let mut phase = self.phase.borrow_mut();
                    match replace(&mut *phase, DeclaredPhase::Closed) {
                        DeclaredPhase::Open(host) => Some(host),
                        DeclaredPhase::Closed | DeclaredPhase::PendingOpen => None,
                    }
                };
                if let Some(host) = closing_host {
                    self.applying_state.set(true);
                    host.window.close();
                    self.applying_state.set(false);
                    // Defer dropping `host` past the current callback so a
                    // button inside this window closing itself never drops its
                    // own action closure while it is on the stack.
                    enqueue_local(mtm, move |_| drop(host));
                }
                return;
            }

            let open_window = {
                let mut phase = self.phase.borrow_mut();
                match &*phase {
                    DeclaredPhase::Closed => {
                        *phase = DeclaredPhase::PendingOpen;
                        None
                    }
                    DeclaredPhase::PendingOpen => return,
                    DeclaredPhase::Open(host) => Some(Rc::clone(&host.window)),
                }
            };

            if let Some(window) = open_window {
                self.applying_state.set(true);
                apply_state(&window, target);
                self.applying_state.set(false);
                if target == WindowState::Normal
                    && self.declaration.activation() != Activation::Never
                {
                    window.make_key_and_order_front();
                    Application::shared(mtm).activate();
                }
                return;
            }

            let weak = Rc::downgrade(self);
            enqueue_local(mtm, move |mtm| {
                let Some(declared) = weak.upgrade() else {
                    return;
                };
                {
                    let mut phase = declared.phase.borrow_mut();
                    if !matches!(*phase, DeclaredPhase::PendingOpen) {
                        return;
                    }
                    if declared.declaration.state().snapshot() == WindowState::Closed {
                        *phase = DeclaredPhase::Closed;
                        return;
                    }
                }
                let host = realize_declared(&declared, mtm);
                if declared.declaration.state().snapshot() == WindowState::Closed {
                    declared.applying_state.set(true);
                    host.window.close();
                    declared.applying_state.set(false);
                    *declared.phase.borrow_mut() = DeclaredPhase::Closed;
                    drop(host);
                } else {
                    *declared.phase.borrow_mut() = DeclaredPhase::Open(host);
                }
            });
        }
    }

    thread_local! {
        /// Every imperative window the manager has opened, by insertion order.
        static HOSTS: RefCell<Vec<WindowHost>> = const { RefCell::new(Vec::new()) };
        /// Every app-declared window, retained across close/reopen cycles.
        static DECLARED: RefCell<Vec<DeclaredHandle>> = const { RefCell::new(Vec::new()) };
    }

    /// Connects `channel` so each window shown through its manager realizes on
    /// a fresh platform window, deferred to the next main-queue turn.
    pub(super) fn connect_channel<C: ViewBuilder, T: WindowToolbar>(
        channel: super::WindowChannel<C, T>,
        env: &Environment,
    ) -> Vec<Window<C, T>> {
        let env = env.clone();
        channel.connect(move |window| {
            let declaration = super::root_window(window, &env);
            let env = env.clone();
            enqueue_local(mtm(), move |mtm| {
                track(realize_root(declaration, &env, mtm));
            });
        })
    }

    /// Registers an app-declared window under the macOS window manager,
    /// realizing it immediately when its initial state is not
    /// [`WindowState::Closed`]. Returns whether a platform window was opened.
    pub fn declare_root(declaration: RootWindow, env: &Environment, mtm: MainThreadMarker) -> bool {
        let (handle, opened) = declare_handle(declaration, env, mtm);
        DECLARED.with(|declared| declared.borrow_mut().push(handle));
        opened
    }

    /// Registers an app-declared window scoped to the returned handle's
    /// lifetime, for embedded macOS mounts.
    pub fn declare_embedded(
        declaration: RootWindow,
        env: &Environment,
        mtm: MainThreadMarker,
    ) -> DeclaredHandle {
        declare_handle(declaration, env, mtm).0
    }

    fn declare_handle(
        declaration: RootWindow,
        env: &Environment,
        mtm: MainThreadMarker,
    ) -> (DeclaredHandle, bool) {
        let (toolbar, declaration) = declaration.take_toolbar();
        let declared = Rc::new(DeclaredWindow {
            declaration,
            toolbar: RefCell::new(toolbar),
            env: env.clone(),
            phase: RefCell::new(DeclaredPhase::Closed),
            applying_state: Rc::new(Cell::new(false)),
            publishing_state: Rc::new(Cell::new(false)),
            state_watch: RefCell::new(None),
        });
        let mut watch = KeepAlive::default();
        watch.watch(declared.declaration.state(), {
            let weak = Rc::downgrade(&declared);
            move |_| {
                let Some(declared) = weak.upgrade() else {
                    return;
                };
                if declared.publishing_state.get() {
                    return;
                }
                declared.handle_state_write(self::mtm());
            }
        });
        *declared.state_watch.borrow_mut() = Some(watch);
        let opened = if declared.declaration.state().snapshot() == WindowState::Closed {
            false
        } else {
            let host = realize_declared(&declared, mtm);
            *declared.phase.borrow_mut() = DeclaredPhase::Open(host);
            true
        };
        (DeclaredHandle(declared), opened)
    }

    /// Keeps `host` — an imperative window realized through a channel — in the
    /// open set.
    fn track(host: WindowHost) {
        HOSTS.with(|hosts| hosts.borrow_mut().push(host));
    }

    /// Releases every open window and the view tree it owns. The quit path
    /// calls it from `applicationWillTerminate:`, while the main thread is
    /// still alive: the process exit that follows would otherwise drop the
    /// windows in thread-local teardown, where the GPU objects they own
    /// can no longer reach their own thread-locals.
    pub fn close_all() {
        let hosts = HOSTS.with(|hosts| take(&mut *hosts.borrow_mut()));
        let declared = DECLARED.with(|declared| take(&mut *declared.borrow_mut()));
        drop(declared);
        drop(hosts);
    }

    /// Realizes `declaration` as a platform window and returns its host, see
    /// [`realize_root`].
    #[cfg(feature = "native-test")]
    pub fn realize<C: ViewBuilder, T: WindowToolbar>(
        declaration: Window<C, T>,
        env: &Environment,
        mtm: MainThreadMarker,
    ) -> WindowHost {
        realize_root(super::root_window(declaration, env), env, mtm)
    }

    enum StateWiring {
        OneShot,
        Declared(Weak<DeclaredWindow>),
    }

    fn realize_declared(declared: &Rc<DeclaredWindow>, mtm: MainThreadMarker) -> WindowHost {
        let toolbar = declared.toolbar.borrow_mut().take();
        realize_window(
            &declared.declaration,
            toolbar,
            &declared.env,
            mtm,
            StateWiring::Declared(Rc::downgrade(declared)),
        )
    }

    /// Realizes `declaration` as a platform window and returns its host. The
    /// window is ordered front at full transparency and revealed when its
    /// content reports ready — the same path the Swift host took, so a GPU
    /// surface never shows before its first frame.
    fn realize_root(
        declaration: RootWindow,
        env: &Environment,
        mtm: MainThreadMarker,
    ) -> WindowHost {
        let (toolbar, declaration) = declaration.take_toolbar();
        let mut host = realize_window(&declaration, toolbar, env, mtm, StateWiring::OneShot);
        // `close_gate` holds only a `WeakCloseRequest` to `declaration`'s close
        // machine, so `declaration` must live as long as the realized window host.
        host.keepalive.keep(declaration);
        host
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one sequential realization: order is the point, splitting it obscures the wiring"
    )]
    fn realize_window(
        declaration: &waterui_backend_core::window::WindowParts<super::Root>,
        toolbar: Option<ToolbarRoot>,
        env: &Environment,
        mtm: MainThreadMarker,
        state_wiring: StateWiring,
    ) -> WindowHost {
        let mut keepalive = KeepAlive::default();

        declaration.arm_close_requests(env);
        assert_eq!(
            declaration.present_mode(),
            PresentMode::DisplaySynchronized,
            "unsatisfiable window present_mode {:?}: AppKit Core Animation offers only DisplaySynchronized",
            declaration.present_mode()
        );

        let style = style_mask(
            declaration.style().snapshot(),
            declaration.is_closable(),
            declaration.is_resizable(),
        );
        // `Window.frame` is the content rect — every other backend treats
        // the binding as content-space (winit `inner_size`, GTK
        // `set_default_size`), and the twin scaffold pins `contentRect`
        // unconditionally.
        let frame = declaration.frame().snapshot();
        let window = Rc::new(cocoa_ui::appkit::Window::new(
            mtm,
            into_kit_rect(frame),
            style,
        ));
        wire_focus_requests(declaration, &window, mtm);
        window.set_accepts_mouse_moved_events(true);
        window.set_alpha_value(0.0);

        // Title: declared, or the application name when empty — the
        // resolution `display_title` performs for every backend. The env
        // channel reports nothing for a bundle launched directly, so the
        // bundle's own display name is the fallback — `WuiMain` showed the
        // application name the same way.
        let title = declaration.display_title();
        window.set_title(&display_or_app_title(&title.snapshot()));
        keepalive.watch(&title, {
            let window = window.clone();
            move |context| window.set_title(&display_or_app_title(context.value()))
        });

        // Frame, two-way: declared changes apply to the window (animated
        // when the change carries an `Animation`), platform moves and
        // resizes publish back. The `applying` flag is what stops each side
        // from echoing the other's write.
        let applying_frame = Rc::new(Cell::new(false));
        keepalive.watch(declaration.frame(), {
            let window = window.clone();
            let applying = applying_frame.clone();
            move |context| {
                applying.set(true);
                window.set_content_rect(
                    into_kit_rect(*context.value()),
                    ChangeAnimation::of(context.metadata())
                        .animation()
                        .is_some(),
                );
                applying.set(false);
            }
        });
        let publish_frame = {
            let window = window.clone();
            let frame = declaration.frame().clone();
            let applying = applying_frame;
            move || {
                if !applying.get() {
                    frame.set(into_layout_rect(window.content_rect()));
                }
            }
        };
        // State, two-way the same way; a chrome zoom arrives as a resize,
        // so the state publish joins the frame publish on that hook.
        let (publish_state, declared_for_close) = match state_wiring {
            StateWiring::OneShot => {
                let (applying_state, publish_state) = state_publisher(declaration.state());
                keepalive.watch(declaration.state(), {
                    let window = window.clone();
                    move |context| {
                        applying_state.set(true);
                        apply_state(&window, *context.value());
                        applying_state.set(false);
                    }
                });
                (publish_state, None)
            }
            StateWiring::Declared(declared) => {
                let publish_state = {
                    let declared_ref = declared
                        .upgrade()
                        .expect("DeclaredWindow outlives its realization call");
                    let state = declaration.state().clone();
                    let applying = Rc::clone(&declared_ref.applying_state);
                    let publishing = Rc::clone(&declared_ref.publishing_state);
                    Rc::new(move |to: WindowState| {
                        if !applying.get() && state.snapshot() != to {
                            publishing.set(true);
                            state.set(to);
                            publishing.set(false);
                        }
                    }) as Rc<dyn Fn(WindowState)>
                };
                (publish_state, Some(declared))
            }
        };
        window.on_resize({
            let publish = publish_frame.clone();
            let publish_state = publish_state.clone();
            let window = window.clone();
            move || {
                publish();
                publish_zoom_state(&window, &*publish_state);
            }
        });
        window.on_move(publish_frame);

        window.on_close({
            let publish = publish_state.clone();
            move || {
                if let Some(declared) = declared_for_close.as_ref().and_then(Weak::upgrade)
                    && let Some(old_host) = declared.take_open_host()
                {
                    enqueue_local(mtm, move |_| drop(old_host));
                }
                publish(WindowState::Closed);
            }
        });
        if declaration.has_close_handler() {
            window.on_should_close(close_gate(declaration.handle()));
        }
        window.on_miniaturized({
            let publish = publish_state.clone();
            move || publish(WindowState::Minimized)
        });
        window.on_deminiaturized({
            let publish = publish_state.clone();
            move || publish(WindowState::Normal)
        });
        window.on_entered_fullscreen({
            let publish = publish_state.clone();
            move || publish(WindowState::Fullscreen)
        });
        window.on_exited_fullscreen(move || publish_state(WindowState::Normal));

        // Size limits apply only while declared; an undeclared axis keeps
        // AppKit's defaults.
        if let Some(min_size) = declaration.min_size() {
            window.set_content_min_size(into_kit_size(min_size.snapshot()));
            keepalive.watch(min_size, {
                let window = window.clone();
                move |context| window.set_content_min_size(into_kit_size(*context.value()))
            });
        }
        if let Some(max_size) = declaration.max_size() {
            window.set_content_max_size(into_kit_size(max_size.snapshot()));
            keepalive.watch(max_size, {
                let window = window.clone();
                move |context| window.set_content_max_size(into_kit_size(*context.value()))
            });
        }

        // Level: where the window stacks relative to other applications'
        // windows — a change after the window is shown is re-applied.
        wire_level(&window, &mut keepalive, declaration.level());

        // Attention: a write asks for the dock-icon bounce; the window
        // gaining focus settles the binding back to `None`.
        wire_attention(&window, &mut keepalive, declaration.attention(), mtm);

        // Resize increments: the steps the content size moves in while the
        // user resizes.
        wire_resize_increments(&window, &mut keepalive, declaration.resize_increments());

        // Style: the window started with the declared mask; every later
        // change is re-applied — `observeStyle`'s half of the port.
        wire_style(
            &window,
            &mut keepalive,
            declaration.style(),
            declaration.is_closable(),
            declaration.is_resizable(),
        );

        wire_titlebar_chrome(
            &window,
            &mut keepalive,
            declaration.title_visibility(),
            declaration.titlebar_separator(),
        );

        // Content: the declared tree becomes one leaf whose view fills the
        // host each layout pass, at the safe-area-aware frame `content_frame`
        // resolves.
        let mut window_env = env.clone();
        window_env.insert(WindowFrameRateVotes::default());
        let env = &window_env;
        let leaf = (declaration.content())(env, mtm);

        let host = HostView::new(mtm, window.content_rect());
        apply_appkit_color_space(&window, &host, declaration.color_space());
        host.add_subview(leaf.view());
        let leaf_view = cocoa_ui::view::retain_base(leaf.view());
        let leaf_content = leaf_view.clone();
        #[cfg(feature = "gpu_surface")]
        let reveal_view = leaf_view.clone();

        // First-paint marking happens on the leaf the fallback produced.
        crate::first_paint::mark(&leaf_view, env);

        #[cfg(feature = "inspector")]
        crate::inspector::install(&host, env, &mut keepalive);
        host.set_layout_handler(move |host| {
            let host_view: &cocoa_ui::PlatformView = host;
            // SAFETY: `content_frame` borrows the views for the call;
            // `leaf_view` holds the retain for the host's lifetime.
            let frame =
                crate::native_layout::LayoutContext::of(host_view).content_frame(&leaf_view);
            // The window's content rect is platform geometry on the
            // device-pixel grid; the content negotiates no proposal.
            crate::proposal::place(
                &leaf_view,
                frame,
                None,
                cocoa_ui::view::SubpixelOffset::ZERO,
            );
        });
        window.set_content_view(&host);
        keepalive.keep(leaf);
        keepalive.keep(host.clone());

        // Background: the framework resolves the reactive background to a
        // colour — the theme background for opaque, the declared colour
        // otherwise — or the window's material, following a change of
        // background and of colour alike. A material fills the host — the
        // window's content view, which WaterUI owns here — behind the
        // content.
        let background = declaration.resolved_background(env);
        wire_background(
            &window,
            &host,
            &leaf_content,
            &mut keepalive,
            &background,
            env,
            mtm,
        );

        // The declared toolbar goes through the window's one `NSToolbar`:
        // each child becomes an `NSToolbarItem`, which is what gives it the
        // system's capsule, spacing and overflow.
        if let Some(toolbar) = toolbar {
            let toolbar_env = crate::toolbar_chrome::toolbar_environment(env);
            let toolbar_leaf = toolbar(&toolbar_env, mtm);
            install_toolbar(
                window.native(),
                toolbar_leaf.view(),
                &toolbar_env,
                &mut keepalive,
            );
            keepalive.keep(toolbar_leaf);
        }

        // Reveal: the window is ordered in at `alphaValue` 0 — still
        // onscreen to AppKit, still effectively visible to the presenter,
        // so its link delivers while invisible — and the first
        // `PresentedFrame` receipt turns the alpha up. No timer, no
        // force-reveal: a window that never presents simply never appears,
        // which is the failure the acceptance asks to see.
        apply_state(&window, declaration.state().snapshot());
        // `alphaValue` is already 0 from construction — ordering in stays
        // invisible until the first presented frame says otherwise.
        // Ordering in builds the window's key-view loop from the geometry
        // of its views and makes the first key view first responder, so the
        // tree is laid out at the content size first, as a window whose
        // content exists when it is shown always is. Unplaced views all sit
        // at the origin, which leaves both the initial focus and the Tab
        // order to an arbitrary tie-break.
        host.layout_if_needed();
        window.make_key_and_order_front();
        window.display_if_needed();
        #[cfg(feature = "gpu_surface")]
        {
            // The reveal task is owned by the window's `KeepAlive` — dropping
            // the handle cancels it — and holds the window weakly: a task
            // must never retain the window that owns it.
            let window = Rc::downgrade(&window);
            keepalive.keep(executor_core::spawn_local(async move {
                crate::components::gpu_surface::wait_for_first_frames(&reveal_view).await;
                if let Some(window) = window.upgrade() {
                    window.fade_in(0.12);
                }
            }));
        }
        #[cfg(not(feature = "gpu_surface"))]
        window.fade_in(0.12);

        WindowHost {
            window,
            host,
            keepalive,
        }
    }

    /// The `AppKit` style mask a declared window asks for —
    /// `windowStyleMask`'s table.
    fn style_mask(style: WuiStyle, closable: bool, resizable: bool) -> WindowStyle {
        let mut mask = match style {
            WuiStyle::Titled => WindowStyle::TITLED | WindowStyle::CLOSABLE,
            WuiStyle::Borderless => WindowStyle::empty(),
            WuiStyle::FullSizeContentView => {
                WindowStyle::TITLED | WindowStyle::CLOSABLE | WindowStyle::FULL_SIZE_CONTENT_VIEW
            }
        };
        // Miniaturizable accompanies titled styles, matching the mask the
        // Swift side produced.
        if mask.contains(WindowStyle::TITLED) {
            mask |= WindowStyle::MINIATURIZABLE;
        }
        if resizable {
            mask |= WindowStyle::RESIZABLE;
        }
        if !closable {
            mask -= WindowStyle::CLOSABLE;
        }
        mask
    }

    /// The `applying` guard and the binding publish a window's state wiring
    /// shares between its watcher and its delegate hooks.
    type StatePublish = (Rc<Cell<bool>>, Rc<dyn Fn(WindowState)>);

    /// The two halves of the state bridge: the `applying` guard both
    /// directions share, and the closure platform events call to write the
    /// binding back — deduplicated, as `publishState` was.
    fn state_publisher(state: &Binding<WindowState>) -> StatePublish {
        let applying = Rc::new(Cell::new(false));
        let publish = {
            let state = state.clone();
            let applying = applying.clone();
            move |to: WindowState| {
                if !applying.get() && state.snapshot() != to {
                    state.set(to);
                }
            }
        };
        (applying, Rc::new(publish))
    }

    /// A zoom or unzoom through the window chrome arrives as a resize:
    /// publishes `Maximized`/`Normal` so the binding tracks the real
    /// window — `windowDidResize`'s second half. Fullscreen and
    /// miniaturization own their own notifications.
    fn publish_zoom_state(
        window: &cocoa_ui::appkit::Window,
        publish: &(dyn Fn(WindowState) + 'static),
    ) {
        if !window.is_miniaturized() && !window.is_fullscreen() {
            publish(if window.is_zoomed() {
                WindowState::Maximized
            } else {
                WindowState::Normal
            });
        }
    }

    /// The `windowShouldClose:` answer of a window with an `on_close_request`
    /// handler: file the request through the armed window's handle and
    /// veto the platform close. The handler answers on the runner's
    /// executor; a `Close` reply writes `Closed`, and the state wiring
    /// turns it into `NSWindow.close`, which does not ask again. Without a
    /// handler no gate is installed and `AppKit` closes outright.
    fn close_gate(handle: WindowHandle) -> impl Fn() -> bool + 'static {
        move || {
            handle.request_close();
            false
        }
    }

    /// `WindowHandle::focus`: the armed hook `realize` installs.
    /// Focus restores a miniaturized window first, makes it key and asks
    /// for app activation — the cooperative `activate` the system may
    /// still decline, as the handle's docs say. The hook holds the window
    /// weakly: the machine outlives teardown in a `WindowHandle`, and a
    /// request filed there must no-op rather than order a closed window
    /// back on screen — the same post-teardown answer the winit hook's
    /// weak reference gives.
    pub fn wire_focus_requests(
        declaration: &waterui_backend_core::window::WindowParts<super::Root>,
        window: &Rc<cocoa_ui::appkit::Window>,
        mtm: MainThreadMarker,
    ) {
        declaration.arm_focus_requests({
            let window = Rc::downgrade(window);
            let application = cocoa_ui::appkit::Application::shared(mtm);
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

    /// Applies `color_space` to `window` and its `host` view per `#2446`:
    /// `Standard` / `WideGamut` configure `NSWindow.colorSpace` (`sRGB` /
    /// `Display P3`) and clamp the host view's dynamic range to `Standard`;
    /// `HighDynamicRange` tags the host view `DynamicRange::High` when the
    /// screen's potential EDR headroom exceeds `1.0`.
    fn apply_appkit_color_space(
        window: &cocoa_ui::appkit::Window,
        host: &cocoa_ui::PlatformView,
        color_space: Option<WindowColorSpace>,
    ) {
        use cocoa_ui::dynamic_range::{DynamicRange, apply_to_view};

        let Some(request) = color_space else {
            return;
        };
        let p3 = window.screen_supports_display_p3();
        let headroom = window.screen_potential_edr_headroom();
        match request {
            WindowColorSpace::Preferred(WindowColorRange::Standard)
            | WindowColorSpace::Required(WindowColorRange::Standard) => {
                window.set_srgb_color_space();
                apply_to_view(DynamicRange::Standard, host);
            }
            WindowColorSpace::Preferred(WindowColorRange::WideGamut) => {
                if p3 {
                    window.set_display_p3_color_space();
                } else {
                    window.set_srgb_color_space();
                }
                apply_to_view(DynamicRange::Standard, host);
            }
            WindowColorSpace::Required(WindowColorRange::WideGamut) => {
                assert!(
                    p3,
                    "unsatisfiable window color_space {request:?}: screen offers only Standard (sRGB)"
                );
                window.set_display_p3_color_space();
                apply_to_view(DynamicRange::Standard, host);
            }
            WindowColorSpace::Preferred(WindowColorRange::HighDynamicRange) => {
                if headroom > 1.0 {
                    apply_to_view(DynamicRange::High, host);
                } else {
                    if p3 {
                        window.set_display_p3_color_space();
                    } else {
                        window.set_srgb_color_space();
                    }
                    apply_to_view(DynamicRange::Standard, host);
                }
            }
            WindowColorSpace::Required(WindowColorRange::HighDynamicRange) => {
                assert!(
                    headroom > 1.0,
                    "unsatisfiable window color_space {request:?}: screen potential EDR headroom is {headroom} (<= 1.0, SDR only)"
                );
                apply_to_view(DynamicRange::High, host);
            }
        }
    }

    /// Applies `state` to the platform window — `applyState`'s switch.
    fn apply_state(window: &cocoa_ui::appkit::Window, state: WindowState) {
        match state {
            WindowState::Normal => {
                // Restore unwinds every other state the window may be in —
                // an `else if` chain would leave the rest standing.
                if window.is_miniaturized() {
                    window.deminiaturize();
                }
                if window.is_fullscreen() {
                    window.toggle_fullscreen();
                }
                if window.is_zoomed() {
                    window.zoom();
                }
            }
            WindowState::Closed => window.close(),
            WindowState::Minimized => {
                // A fullscreen window cannot miniaturize — leave it first.
                // Zoom survives minimization and stays so the window comes
                // back zoomed.
                if window.is_fullscreen() {
                    window.toggle_fullscreen();
                }
                if !window.is_miniaturized() {
                    window.miniaturize();
                }
            }
            WindowState::Maximized => {
                // `zoom` is the macOS maximize: the window fills its
                // screen's visible frame, keeping the menu bar and Dock. It
                // is a no-op on a miniaturized or full-screen window, so
                // unwind both first.
                if window.is_miniaturized() {
                    window.deminiaturize();
                }
                if window.is_fullscreen() {
                    window.toggle_fullscreen();
                }
                if !window.is_zoomed() {
                    window.zoom();
                }
            }
            WindowState::Fullscreen => {
                // Fullscreen is ignored on a miniaturized window.
                if window.is_miniaturized() {
                    window.deminiaturize();
                }
                if !window.is_fullscreen() {
                    window.toggle_fullscreen();
                }
            }
        }
    }

    /// The style mask to give a window that is already on screen —
    /// `effectiveStyleMask`'s port. On top of the declared style it keeps
    /// what the window's chrome and live state own: the full-size-content
    /// bit a toolbar coordinator installs, and full screen.
    fn apply_style(
        window: &cocoa_ui::appkit::Window,
        style: WuiStyle,
        closable: bool,
        resizable: bool,
    ) {
        let owned = WindowStyle::FULL_SIZE_CONTENT_VIEW | WindowStyle::FULL_SCREEN;
        let mask = style_mask(style, closable, resizable) | (window.style_mask() & owned);
        window.set_style_mask(mask);
    }

    /// `observeStyle`'s subscription: every change after the window is
    /// shown re-applies the declared style.
    fn wire_style<S>(
        window: &Rc<cocoa_ui::appkit::Window>,
        keepalive: &mut KeepAlive,
        style: &S,
        closable: bool,
        resizable: bool,
    ) where
        S: Signal<Output = WuiStyle>,
    {
        keepalive.watch(style, {
            let window = window.clone();
            move |context| apply_style(&window, *context.value(), closable, resizable)
        });
    }

    /// `Window::title_visibility` and `Window::titlebar_separator`'s wiring:
    /// applied immediately and re-applied reactively whenever either changes.
    fn wire_titlebar_chrome(
        window: &Rc<cocoa_ui::appkit::Window>,
        keepalive: &mut KeepAlive,
        title_visibility: &Binding<WindowTitleVisibility>,
        titlebar_separator: &Binding<TitlebarSeparator>,
    ) {
        keepalive.bind(title_visibility, {
            let window = window.clone();
            move |visibility| {
                window.set_title_visibility(match visibility {
                    WindowTitleVisibility::Visible => KitTitleVisibility::Visible,
                    WindowTitleVisibility::Hidden => KitTitleVisibility::Hidden,
                });
            }
        });
        keepalive.bind(titlebar_separator, {
            let window = window.clone();
            move |separator| {
                window.set_titlebar_separator_style(match separator {
                    TitlebarSeparator::Automatic => KitTitlebarSeparatorStyle::Automatic,
                    TitlebarSeparator::None => KitTitlebarSeparatorStyle::None,
                    TitlebarSeparator::Line => KitTitlebarSeparatorStyle::Line,
                });
            }
        });
    }

    /// `Window::level`'s wiring: the declared stacking level applies now
    /// and re-applies on change.
    fn wire_level(
        window: &Rc<cocoa_ui::appkit::Window>,
        keepalive: &mut KeepAlive,
        level: &Computed<WindowLevel>,
    ) {
        keepalive.bind(level, {
            let window = window.clone();
            move |level| {
                window.set_level(match level {
                    WindowLevel::Normal => KitLevel::Normal,
                    WindowLevel::AlwaysOnTop => KitLevel::Floating,
                });
            }
        });
    }

    /// `Window::attention`'s wiring: a write asks for the dock-icon bounce
    /// at the matching urgency — a `None` withdraws an outstanding request —
    /// and the window gaining focus settles the binding back to `None`, the
    /// contract `settleAttention` implemented.
    fn wire_attention(
        window: &Rc<cocoa_ui::appkit::Window>,
        keepalive: &mut KeepAlive,
        attention: &Binding<Option<UserAttention>>,
        mtm: MainThreadMarker,
    ) {
        let app = cocoa_ui::appkit::Application::shared(mtm);
        // The outstanding request's token, kept so the request can be
        // cancelled when it is spent or withdrawn.
        let outstanding = Rc::new(Cell::new(None));
        let apply = {
            let app = app.clone();
            let outstanding = outstanding.clone();
            move |request: Option<UserAttention>| {
                if let Some(token) = outstanding.take() {
                    app.cancel_user_attention_request(token);
                }
                if let Some(kind) = request {
                    let kind = match kind {
                        UserAttention::Informational => AttentionRequest::Informational,
                        UserAttention::Critical => AttentionRequest::Critical,
                    };
                    outstanding.set(Some(app.request_user_attention(kind)));
                }
            }
        };
        apply(attention.snapshot());
        keepalive.watch(attention, move |context| apply(*context.value()));

        window.on_became_key({
            let attention = attention.clone();
            move || {
                if let Some(token) = outstanding.take() {
                    app.cancel_user_attention_request(token);
                }
                if attention.snapshot().is_some() {
                    attention.set(None);
                }
            }
        });
    }

    /// `Window::resize_increments`'s wiring: while declared, the content
    /// size moves in its steps — applied now and re-applied on change.
    fn wire_resize_increments(
        window: &Rc<cocoa_ui::appkit::Window>,
        keepalive: &mut KeepAlive,
        increments: Option<&Computed<super::WSize>>,
    ) {
        if let Some(increments) = increments {
            keepalive.bind(increments, {
                let window = window.clone();
                move |size| window.set_content_resize_increments(into_kit_size(size))
            });
        }
    }

    /// `observeWindowBackground`'s wiring: the resolved background applies
    /// now and follows every change — a colour to the window, a material as
    /// the effect view filling `container`, the WaterUI-owned view holding
    /// the window's content, with `content` mounted inside it.
    fn wire_background(
        window: &Rc<cocoa_ui::appkit::Window>,
        container: &cocoa_ui::PlatformView,
        content: &cocoa_ui::PlatformView,
        keepalive: &mut KeepAlive,
        resolved: &Computed<ResolvedWindowBackground>,
        env: &Environment,
        mtm: MainThreadMarker,
    ) {
        crate::window_background::bind(keepalive, container, content, resolved, env, mtm, {
            let window = window.clone();
            move |color| apply_background(&window, color)
        });
    }

    /// `applyWindowBackground`'s write: the resolved color, the opacity
    /// answer, and the shadow the window always keeps.
    /// The window title a declaration resolves to: the declared string when
    /// present, otherwise the bundle's display name, then the bundle name,
    /// then the process name — `WaterUIMainMenu.appName`'s order, and what
    /// the Swift host's window showed when the env channel reported nothing.
    fn display_or_app_title(title: &str) -> alloc::string::String {
        if !title.is_empty() {
            return title.into();
        }
        cocoa_ui::bundle::info_string("CFBundleDisplayName")
            .or_else(|| cocoa_ui::bundle::info_string("CFBundleName"))
            .unwrap_or_else(cocoa_ui::process::name)
    }

    fn apply_background(
        window: &cocoa_ui::appkit::Window,
        color: waterui_graphics::color::WorkingColor,
    ) {
        let srgb = waterui_graphics::color::working::to_srgb(color);
        let alpha = color.components[3];
        window.set_background_color(cocoa_ui::Rgba {
            red: f64::from(srgb.red),
            green: f64::from(srgb.green),
            blue: f64::from(srgb.blue),
            alpha: f64::from(alpha),
        });
        window.set_opaque(alpha >= 1.0);
        window.set_has_shadow(true);
    }

    /// `bindWindowBackground` for an embedded root: `resolved` paints the
    /// host-provided view's own layer background — the embedder owns the
    /// window, so no window property is touched — while a material still
    /// gets its effect view behind the root's content, `content` mounted in it.
    pub fn bind_background(
        keepalive: &mut KeepAlive,
        host: &cocoa_ui::PlatformView,
        content: &cocoa_ui::PlatformView,
        resolved: &Computed<ResolvedWindowBackground>,
        env: &Environment,
        mtm: MainThreadMarker,
    ) {
        let painted = cocoa_ui::view::retain_base(host);
        painted.setWantsLayer(true);
        crate::window_background::bind(
            keepalive,
            host,
            content,
            resolved,
            env,
            mtm,
            move |color| {
                let [red, green, blue, alpha] = color.components;
                let rgba = cocoa_ui::appkit::colors::extended_linear_display_p3(
                    f64::from(red),
                    f64::from(green),
                    f64::from(blue),
                    f64::from(alpha),
                );
                let layer = painted
                    .layer()
                    .expect("`setWantsLayer(true)` above made the view layer-backed");
                // SAFETY: `layer` is the view's live backing layer; the `CGColor`
                // `color.CGColor` produces outlives the call.
                unsafe {
                    let _: () = objc2::msg_send![
                        &*layer,
                        setBackgroundColor: core::ptr::NonNull::from(&*rgba.CGColor())
                    ];
                }
            },
        );
    }

    fn mtm() -> MainThreadMarker {
        MainThreadMarker::new()
            .expect("the `WindowManager` is an `Rc` built on the main thread, so `show` runs on it")
    }
}

#[cfg(target_os = "ios")]
mod imp {
    use alloc::collections::vec_deque::VecDeque;
    use alloc::rc::Rc;
    use alloc::vec::Vec;
    use core::cell::{Cell, RefCell};

    use super::RootWindow;
    use super::WindowFrameRateVotes;
    use cocoa_ui::objc2_ui_kit::{NSObjectUIAccessibility as _, UIView, UIWindow};
    use cocoa_ui::uikit::{
        ColorSchemeObservation, HostView, ViewController, WindowScene, window_root,
    };
    use cocoa_ui::{MainThreadMarker, Retained, view};
    use nami::{Computed, Signal};
    use waterui_backend_core::Environment;
    use waterui_backend_core::window::WindowState;
    use waterui_controls::theme::color::Background;
    use waterui_graphics::Color;
    use waterui_graphics::color::WorkingColor;

    use crate::contract::KeepAlive;
    use crate::theme::ThemeSignals;

    /// What a connected scene owns: its root controller and every
    /// subscription and leaf the window keeps alive. The platform window
    /// itself is retained by the kit's scene delegate. Dropping a host
    /// clears the root host's handlers before the watchers stop.
    pub struct WindowHost {
        controller: Retained<ViewController>,
        _keepalive: KeepAlive,
    }

    impl Drop for WindowHost {
        fn drop(&mut self) {
            // The controller's host view outlives this host inside `UIKit`;
            // clearing its handlers first releases what they own with the
            // keepalive.
            self.controller.host_view().clear_handlers();
        }
    }

    /// What a scene window shows until its content has painted: an opaque
    /// cover over the whole window in the theme background, the colour the
    /// launch screen draws. The launch screen gives way to that colour and
    /// it to the content, never to the black behind a window with nothing
    /// painted. The default status bar style takes its glyph colour from
    /// what lies beneath it, so a black interval left light glyphs over a
    /// light header (water-rs/waterui#3608).
    ///
    /// The cover is the window's topmost subview, a sibling of the root
    /// view rather than an ancestor of the content, so the content stays
    /// visible to the GPU surfaces' visibility gate and presents its first
    /// frames underneath. It is modal to accessibility, so no content is
    /// reachable before it shows. Dropping the veil lifts it.
    pub struct Veil {
        view: Retained<UIView>,
        _background: KeepAlive,
    }

    impl Veil {
        /// Covers `window`, which must already be visible with its root view
        /// installed, in `background` and every later value of it.
        #[must_use]
        pub fn cover(window: &UIWindow, background: &Computed<WorkingColor>) -> Self {
            use objc2::MainThreadOnly as _;
            let mtm = window.mtm();
            let veil = UIView::new(mtm);
            view::set_frame(&veil, view::bounds(window));
            view::set_autoresizing_flexible_size(&veil);
            veil.setAccessibilityViewIsModal(true, mtm);
            let mut binding = KeepAlive::default();
            let painted = veil.clone();
            binding.bind(background, move |color| {
                view::set_background_color(&painted, Some(&crate::theme::platform_color(&color)));
            });
            view::add_subview(window, &veil);
            Self {
                view: veil,
                _background: binding,
            }
        }
    }

    impl Drop for Veil {
        fn drop(&mut self) {
            view::remove_from_superview(&self.view);
        }
    }

    /// A scene connected before its declaration landed: `UIKit` asks for a
    /// window eagerly at connection, so the platform objects exist already,
    /// shown under their [`Veil`], and the content arrives when [`declare`]
    /// runs.
    pub struct Pending {
        pub session_id: String,
        pub window: Retained<UIWindow>,
        pub controller: Retained<ViewController>,
        pub observation: ColorSchemeObservation,
        pub veil: Veil,
    }

    /// All declarations, observations and scene content belonging to one mount.
    #[derive(Default)]
    pub struct Scenes {
        hosts: RefCell<std::collections::BTreeMap<String, WindowHost>>,
        pending: RefCell<VecDeque<Pending>>,
        declared: RefCell<Vec<Rc<RootWindow>>>,
        dormant_watches: RefCell<Vec<KeepAlive>>,
        claimed: Cell<usize>,
        env: RefCell<Option<Environment>>,
    }

    impl Scenes {
        fn claim(&self) -> Option<Rc<RootWindow>> {
            let declared = self.declared.borrow();
            if declared.is_empty() {
                return None;
            }
            let index = self.claimed.get();
            if index < declared.len() {
                self.claimed.set(index + 1);
                Some(declared[index].clone())
            } else {
                Some(declared[0].clone())
            }
        }

        fn receive(&self, pending: Pending, mtm: MainThreadMarker) {
            if let Some(declaration) = self.claim() {
                let env = self
                    .env
                    .borrow()
                    .clone()
                    .expect("`declare` stores the environment before it declares any scene");
                let id = pending.session_id.clone();
                let host = realize(&declaration, pending, &env, mtm);
                self.hosts.borrow_mut().insert(id, host);
            } else {
                self.pending.borrow_mut().push_back(pending);
            }
        }

        pub(crate) fn disconnect(&self, id: &str) {
            self.hosts.borrow_mut().remove(id);
            self.pending
                .borrow_mut()
                .retain(|pending| pending.session_id != id);
        }
    }

    fn scene_id(window: &cocoa_ui::objc2_ui_kit::UIWindow) -> String {
        window
            .windowScene()
            .expect("every window here is created from the scene being connected")
            .session()
            .persistentIdentifier()
            .to_string()
    }

    /// Reports that opening a secondary window at run time is unsupported on
    /// iOS.
    pub fn show_unsupported_on_ios() {
        waterui_core::contract_violation!(
            "WaterUI multi-window is unsupported on iOS; the window is not shown"
        );
    }

    /// Connects `scene`: the platform window must exist at connection time,
    /// so it is built eagerly — with an empty root under a [`Veil`] in
    /// `background`, the theme background — and its declaration fills it;
    /// with no declarations landed yet, the scene queues in its owner's
    /// pending list until [`declare`] runs.
    pub fn connect(
        scenes: &Scenes,
        scene: &WindowScene,
        theme: Rc<ThemeSignals>,
        background: &Computed<WorkingColor>,
        _mtm: MainThreadMarker,
    ) -> cocoa_ui::uikit::Window {
        let mtm = scene.main_thread();
        let window = cocoa_ui::uikit::Window::new(scene);
        let controller = ViewController::new(mtm, window_root(mtm));
        window.set_root_view_controller(&controller);
        window.make_key_and_visible();

        // The scene's own appearance drives the theme refresh: a scene can
        // carry an overridden trait the application-level collection lacks.
        let observation = controller.observe_color_scheme(move |scheme| {
            crate::theme::refresh(&theme, scheme);
        });

        let native_window = cocoa_ui::uikit::window_of(controller.host_view())
            .expect("the controller was made the root of the visible window just above");
        let veil = Veil::cover(&native_window, background);
        let pending = Pending {
            session_id: scene_id(&native_window),
            window: native_window,
            controller,
            observation,
            veil,
        };
        scenes.receive(pending, mtm);
        window
    }

    /// Connects a scene forwarded by an existing embedding application delegate.
    pub fn connect_embedded(
        scenes: &Scenes,
        scene: &cocoa_ui::objc2_ui_kit::UIWindowScene,
        mtm: MainThreadMarker,
    ) -> Retained<UIWindow> {
        use objc2::MainThreadOnly;
        let window = UIWindow::initWithWindowScene(UIWindow::alloc(mtm), scene);
        let controller = ViewController::new(mtm, window_root(mtm));
        window.setRootViewController(Some(&controller));
        let mut env = scenes.env.borrow().clone().expect(
            "`mount` declares its windows before it returns the scene id the host connects by",
        );
        let theme = Rc::new(crate::theme::install(&mut env, controller.color_scheme()));
        let observation =
            controller.observe_color_scheme(move |scheme| crate::theme::refresh(&theme, scheme));
        // The window shows as `connect` shows it, under its veil, and the
        // content fills it the way a late declaration fills a shown scene.
        window.makeKeyAndVisible();
        let veil = Veil::cover(&window, &Color::new(Background).resolve(&env));
        // Scene-local appearance overlays the mount's resources and services.
        let declaration = scenes
            .claim()
            .expect("`mount` declares at least the root window before the host connects a scene");
        let session_id = scene.session().persistentIdentifier().to_string();
        let host = realize(
            &declaration,
            Pending {
                session_id: session_id.clone(),
                window: window.clone(),
                controller,
                observation,
                veil,
            },
            &env,
            mtm,
        );
        scenes.hosts.borrow_mut().insert(session_id, host);
        window
    }

    /// Stores the application's declared windows — `AppParts::windows` — and
    /// fills every scene waiting on one: scene *i* claims declaration *i*
    /// while they last, and the overflow each gets a fresh instance of the
    /// main window. `env` is the env `app` returned; it is stored so
    /// `connect` realizes declarations under the same env.
    pub fn declare(
        scenes: &Scenes,
        windows: Vec<RootWindow>,
        env: &Environment,
        claimed: usize,
        mtm: MainThreadMarker,
    ) {
        *scenes.env.borrow_mut() = Some(env.clone());
        let mut open = Vec::new();
        let mut dormant_watches = Vec::new();
        for window in windows {
            if window.state().snapshot() == WindowState::Closed {
                let mut watch = KeepAlive::default();
                watch.watch(window.state(), |ctx| {
                    if *ctx.value() != WindowState::Closed {
                        show_unsupported_on_ios();
                    }
                });
                dormant_watches.push(watch);
            } else {
                open.push(Rc::new(window));
            }
        }
        *scenes.declared.borrow_mut() = open;
        *scenes.dormant_watches.borrow_mut() = dormant_watches;
        scenes.claimed.set(claimed);
        loop {
            let pending = scenes.pending.borrow_mut().pop_front();
            let Some(pending) = pending else { break };
            scenes.receive(pending, mtm);
        }
        if claimed == 0 {
            open_second_scene_when_flagged();
        }
    }

    /// E2E hook for the overflow-scene path: launched with
    /// `--waterui-e2e-second-scene`, the app asks `UIKit` for a second scene a
    /// few seconds after its windows land — the only way to exercise
    /// multi-scene realization without driving the simulator's multitasking
    /// UI. Shipping apps never pass the flag.
    fn open_second_scene_when_flagged() {
        const FLAG: &str = "--waterui-e2e-second-scene";
        if !std::env::args().any(|arg| arg == FLAG) {
            return;
        }
        let Ok(when) = dispatch2::DispatchTime::try_from(std::time::Duration::from_secs(3)) else {
            return;
        };
        let _ = dispatch2::DispatchQueue::main().after(when, || {
            let mtm =
                MainThreadMarker::new().expect("the main queue's work runs on the main thread");
            let application = cocoa_ui::objc2_ui_kit::UIApplication::sharedApplication(mtm);
            // A nil activation request yields a fresh scene session; the
            // replacement API wants the session object first.
            #[allow(deprecated)]
            application.requestSceneSessionActivation_userActivity_options_errorHandler(
                None, None, None, None,
            );
        });
        let Ok(later) = dispatch2::DispatchTime::try_from(std::time::Duration::from_secs(10))
        else {
            return;
        };
        let _ = dispatch2::DispatchQueue::main().after(later, || {
            let mtm =
                MainThreadMarker::new().expect("the main queue's work runs on the main thread");
            let application = cocoa_ui::objc2_ui_kit::UIApplication::sharedApplication(mtm);
            // Bring the backgrounded scene back to the foreground so a capture
            // of each window proves both render and hold independent state.
            for session in application.openSessions() {
                let Some(scene) = session.scene() else {
                    continue;
                };
                if scene.activationState()
                    != cocoa_ui::objc2_ui_kit::UISceneActivationState::ForegroundActive
                {
                    #[allow(deprecated)]
                    application.requestSceneSessionActivation_userActivity_options_errorHandler(
                        Some(&session),
                        None,
                        None,
                        None,
                    );
                    break;
                }
            }
        });
    }

    fn apply_uikit_presentation(declaration: &RootWindow, headroom: f64, host: &HostView) {
        use cocoa_ui::dynamic_range::{DynamicRange, apply_to_view};
        use waterui_backend_core::window::{PresentMode, WindowColorRange, WindowColorSpace};

        assert_eq!(
            declaration.present_mode(),
            PresentMode::DisplaySynchronized,
            "unsatisfiable window present_mode {:?}: UIKit Core Animation offers only DisplaySynchronized",
            declaration.present_mode()
        );
        let Some(request) = declaration.color_space() else {
            return;
        };
        match request {
            WindowColorSpace::Preferred(
                WindowColorRange::Standard | WindowColorRange::WideGamut,
            )
            | WindowColorSpace::Required(
                WindowColorRange::Standard | WindowColorRange::WideGamut,
            ) => {
                apply_to_view(DynamicRange::Standard, host);
            }
            WindowColorSpace::Preferred(WindowColorRange::HighDynamicRange) => {
                apply_to_view(
                    if headroom > 1.0 {
                        DynamicRange::High
                    } else {
                        DynamicRange::Standard
                    },
                    host,
                );
            }
            WindowColorSpace::Required(WindowColorRange::HighDynamicRange) => {
                assert!(
                    headroom > 1.0,
                    "unsatisfiable window color_space {request:?}: screen potential EDR headroom is {headroom} (<= 1.0)"
                );
                apply_to_view(DynamicRange::High, host);
            }
        }
    }

    /// Fills a connected scene's window with `declaration`'s content: the
    /// tree becomes one leaf laid out inside the controller's host view, at
    /// the safe-area-aware frame `content_frame` resolves.
    pub fn realize(
        declaration: &RootWindow,
        pending: Pending,
        env: &Environment,
        mtm: MainThreadMarker,
    ) -> WindowHost {
        let mut keepalive = KeepAlive::default();
        // `WindowHandle::focus`: `UIKit` keeps one primitive —
        // `makeKeyAndVisible` orders the window front and makes it key.
        // The hook holds the window weakly: a request filed through a
        // handle that outlived its scene finds nothing to act on.
        declaration.arm_focus_requests({
            let window = cocoa_ui::objc2::rc::Weak::from_retained(&pending.window);
            move || {
                if let Some(window) = window.load() {
                    window.makeKeyAndVisible();
                }
            }
        });
        let host: Retained<HostView> = Retained::from(pending.controller.host_view());
        let headroom = pending
            .window
            .windowScene()
            .map_or(1.0, |scene| scene.screen().potentialEDRHeadroom());
        apply_uikit_presentation(declaration, headroom, &host);

        // Background: the framework resolves the reactive background to a
        // colour — the theme background for opaque, the declared colour
        // otherwise — or the window's material, following a change of
        // background and of colour alike. A material fills the host behind
        // the content.
        bind_background(
            &mut keepalive,
            &host,
            &declaration.resolved_background(env),
            env,
            mtm,
        );

        let mut window_env = env.clone();
        window_env.insert(WindowFrameRateVotes::default());
        let env = &window_env;
        let leaf = (declaration.content())(env, mtm);
        let leaf_view = cocoa_ui::view::retain_base(leaf.view());
        #[cfg(feature = "gpu_surface")]
        let reveal_view = leaf_view.clone();

        // The root host places the content before the content joins the live
        // window and before any of its controllers is adopted
        // (water-rs/waterui#3744).
        #[cfg(feature = "inspector")]
        crate::inspector::install(&host, env, &mut keepalive);
        crate::embedding::place_then_join(
            &host,
            {
                let leaf_view = leaf_view.clone();
                move |host| {
                    let host_view: &cocoa_ui::PlatformView = host;
                    // SAFETY: `content_frame` borrows the views for the call;
                    // `leaf_view` holds the retain for the host's lifetime.
                    let frame = crate::native_layout::LayoutContext::of(host_view)
                        .content_frame(&leaf_view);
                    // The window's content rect is platform geometry on the
                    // device-pixel grid; the content negotiates no proposal.
                    crate::proposal::place(
                        &leaf_view,
                        frame,
                        None,
                        cocoa_ui::view::SubpixelOffset::ZERO,
                    );
                }
            },
            || {
                host.add_subview(leaf.view());
                // The declared root can carry view controllers — a tab bar or
                // a navigation stack, often under a `HostView` wrapper.
                // Without real containment `UIKit` never delivers
                // `viewWillLayoutSubviews` or the appearance callbacks to
                // them, so chrome that integrates in them (a
                // `UISearchController`'s bar) collapses.
                for controller in crate::contract::adopt_controllers(leaf.view()) {
                    cocoa_ui::uikit::view_controller::did_move_to_parent(&controller);
                }
            },
        );

        crate::first_paint::mark(&leaf_view, env);

        // Reveal: the veil lifts once every GPU surface in the content has
        // presented its first frame, so none shows before it has painted.
        // The task is owned by the scene `KeepAlive`: dropping the scene
        // cancels it and drops the veil with it.
        let veil = pending.veil;
        #[cfg(feature = "gpu_surface")]
        keepalive.keep(executor_core::spawn_local(async move {
            crate::components::gpu_surface::wait_for_first_frames(&reveal_view).await;
            drop(veil);
        }));
        #[cfg(not(feature = "gpu_surface"))]
        drop(veil);

        keepalive.keep(leaf);
        keepalive.keep(pending.observation);
        keepalive.keep(SceneWindow(pending.window));
        keepalive.keep(env.clone());

        WindowHost {
            controller: pending.controller,
            _keepalive: keepalive,
        }
    }

    struct SceneWindow(Retained<cocoa_ui::objc2_ui_kit::UIWindow>);

    impl Drop for SceneWindow {
        fn drop(&mut self) {
            self.0.setHidden(true);
            self.0.setRootViewController(None);
        }
    }

    /// `applyWindowBackground` on `UIKit`: the resolved colour as the host
    /// view's `backgroundColor`, matching the Swift controller, and a
    /// material as the effect view filling the host behind its content.
    pub fn bind_background(
        keepalive: &mut KeepAlive,
        host: &cocoa_ui::PlatformView,
        resolved: &nami::Computed<waterui_backend_core::window::ResolvedWindowBackground>,
        env: &Environment,
        mtm: MainThreadMarker,
    ) {
        let painted = cocoa_ui::view::retain_base(host);
        crate::window_background::bind(keepalive, host, resolved, env, mtm, move |color| {
            let [red, green, blue, alpha] = color.components;
            let rgba = cocoa_ui::uikit::colors::extended_linear_display_p3(
                f64::from(red),
                f64::from(green),
                f64::from(blue),
                f64::from(alpha),
            );
            cocoa_ui::view::set_background_color(&painted, Some(&rgba));
        });
    }
}

#[cfg(all(target_os = "macos", feature = "native-test"))]
pub use imp::realize;
#[cfg(all(target_os = "ios", feature = "native-test"))]
pub use imp::{Pending, Veil, WindowHost, realize};
#[cfg(target_os = "ios")]
pub use imp::{Scenes, bind_background, connect, connect_embedded, declare};
#[cfg(target_os = "macos")]
pub use imp::{bind_background, close_all, declare_embedded, declare_root};

/// A waterui layout rect, as the kit sees it.
#[cfg(target_os = "macos")]
fn into_kit_rect(rect: WRect) -> Rect {
    Rect {
        origin: cocoa_ui::geometry::Point {
            x: f64::from(rect.origin().x),
            y: f64::from(rect.origin().y),
        },
        size: Size {
            width: f64::from(rect.size().width),
            height: f64::from(rect.size().height),
        },
    }
}

/// A kit rect, in the layout engine's units.
#[cfg(target_os = "macos")]
#[expect(
    clippy::cast_possible_truncation,
    reason = "the layout contract is f32; window geometry always fits"
)]
const fn into_layout_rect(rect: Rect) -> WRect {
    WRect::new(
        WPoint::new(rect.origin.x as f32, rect.origin.y as f32),
        WSize::new(rect.size.width as f32, rect.size.height as f32),
    )
}

/// A waterui size, as the kit sees it.
#[cfg(target_os = "macos")]
fn into_kit_size(size: WSize) -> Size {
    Size {
        width: f64::from(size.width),
        height: f64::from(size.height),
    }
}

#[cfg(test)]
mod tests {
    use super::root_window;
    use waterui_backend_core::window::Window;
    use waterui_controls::Divider;
    use waterui_core::Environment;

    #[test]
    fn root_window_preserves_absent_and_present_toolbars() {
        let env = Environment::new();
        let plain = root_window(Window::new("Plain", || ()), &env);
        assert!(plain.toolbar().is_none());

        let with_toolbar = root_window(Window::new("Toolbar", || ()).toolbar(Divider), &env);
        assert!(with_toolbar.toolbar().is_some());
    }
}
