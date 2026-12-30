//! The GPU-free semantic runtime: it builds and patches the retained widget
//! tree and emits the AccessKit tree — no device, no style, no layout, no
//! encode.
//!
//! Where [`HeadlessRuntime`](crate::HeadlessRuntime) is the presentation
//! runtime — a [`HydrolysisRenderer`](crate::HydrolysisRenderer) behind an
//! offscreen surface — `SemanticRuntime` holds only [`SemanticCore`], which by
//! type cannot reach GPU or theme state. Semantic test sessions
//! (`waterui-testing`'s `SemanticApp`) drive this type; pointer, hover and
//! drag interactions do not exist here because they dispatch through laid-out
//! bounds, so the only inputs are keyboard and IME events to the focused node
//! and accessibility actions addressed to nodes directly.

use super::executor::{DrainExecutorOnDrop, HeadlessMainThreadExecutor};
use super::window::{RootWindow, root_window};
use super::*;
use crate::animation::PerpetualAnimation;
#[cfg(feature = "accessibility")]
use crate::renderer::accessibility::{
    AccessibilityContentTypes, MergedAccessibilityUpdate, WINDOW_ID_STRIDE,
};
use crate::renderer::{SemanticCore, WindowId};
use std::rc::Rc;
use std::sync::Arc;
use waterui_backend_core::window::Window;
use waterui_core::contract_violation;
use waterui_structural_transition::ReduceMotion;

/// What one semantic pump produced.
///
/// Reports whether the retained tree was (re)built or re-emitted this pump,
/// the phase timings, and the resulting accessibility tree update plus
/// focused node when the `accessibility` feature is on.
#[derive(Debug)]
#[non_exhaustive]
pub struct SemanticPumpResult {
    /// Whether the pump rebuilt the view tree.
    rebuilt: bool,
    /// The frame's CPU/GPU stage profile.
    profile: FrameProfile,
    #[cfg(feature = "accessibility")]
    /// The accessibility tree update the frame produced.
    tree_update: Option<AccessibilityTreeUpdate>,
    #[cfg(feature = "accessibility")]
    /// The content types the emitted tree's text fields declared — the map
    /// the update publishes beside it.
    content_types: AccessibilityContentTypes,
    #[cfg(feature = "accessibility")]
    /// The accessibility node holding UI focus.
    ui_focus: Option<accesskit::NodeId>,
}

impl SemanticPumpResult {
    /// Whether the pump rebuilt the view tree.
    #[must_use]
    pub const fn rebuilt(&self) -> bool {
        self.rebuilt
    }

    /// The frame's CPU/GPU stage profile.
    #[must_use]
    pub const fn profile(&self) -> FrameProfile {
        self.profile
    }

    /// The accessibility tree update the frame produced.
    #[cfg(feature = "accessibility")]
    #[must_use]
    pub const fn tree_update(&self) -> Option<&AccessibilityTreeUpdate> {
        self.tree_update.as_ref()
    }

    /// Takes the accessibility tree update the frame produced.
    #[cfg(feature = "accessibility")]
    #[must_use]
    pub fn into_tree_update(self) -> Option<AccessibilityTreeUpdate> {
        self.tree_update
    }

    /// The content types the emitted tree's text fields declared — the map
    /// the update publishes beside it.
    #[cfg(feature = "accessibility")]
    #[must_use]
    pub const fn content_types(&self) -> &AccessibilityContentTypes {
        &self.content_types
    }

    /// The accessibility node holding UI focus.
    #[cfg(feature = "accessibility")]
    #[must_use]
    pub const fn ui_focus(&self) -> Option<accesskit::NodeId> {
        self.ui_focus
    }

    /// Takes the accessibility tree update out of the result, leaving none.
    #[cfg(feature = "accessibility")]
    pub const fn take_tree_update(&mut self) -> Option<AccessibilityTreeUpdate> {
        self.tree_update.take()
    }

    /// Takes the content types out of the result, leaving the map empty.
    #[cfg(feature = "accessibility")]
    pub fn take_content_types(&mut self) -> AccessibilityContentTypes {
        core::mem::take(&mut self.content_types)
    }
}

/// One window in a [`SemanticRuntime`]: the platform [`Window`] (title,
/// state, content builder), the [`SemanticCore`] owning its retained tree,
/// and the input events queued for the next pump.
struct SemanticWindow {
    window: RootWindow<crate::text::ParleyEngine>,
    core: SemanticCore<crate::text::ParleyEngine>,
    pending_events: VecDeque<InputEvent>,
    /// Set when state changed outside a pump (an accessibility action, a
    /// signal write from an event) so the next pump re-emits even when no
    /// reactive request reached the core.
    refresh_requested: bool,
    /// Subscriptions on every reactive input of the window declaration,
    /// installed once by `new` through `subscribe_window_declaration_signals`
    /// and held for the window's lifetime: `title`, `frame`, `state`,
    /// `level`, `attention`, `style`, `background`, and `resize_increments`,
    /// `min_size` and `max_size` when present. A write while the pump is
    /// parked requests a refresh through the core's frame signals, so the
    /// next pump re-emits.
    ///
    /// Declared last so the guards drop after `core` — the subscriptions
    /// outlive every frame-scoped watch the core's `signal_watches` holds,
    /// the same tail position the frame-level `lifecycle` teardown takes
    /// inside a flush (water-rs/waterui#1213). Never read again — the
    /// `Retain`s exist only to keep the subscriptions alive.
    _declaration_watches: Vec<Retain>,
}

impl SemanticWindow {
    fn new(
        window: RootWindow<crate::text::ParleyEngine>,
        fonts: &FontCollection,
        window_id: WindowId,
        family_resolution: FontFamilyResolution,
        opener: Rc<dyn Fn(RootWindow<crate::text::ParleyEngine>)>,
        env: &Environment,
    ) -> Self {
        let mut core = SemanticCore::new(
            Instant::now(),
            ParleyEngine::from_collection(fonts, family_resolution),
        );
        core.set_window_id(window_id);
        core.set_window_closable(window.is_closable());
        install_core_window_openers(&mut core, opener);
        // The semantic pump is driven explicitly by the harness — a request
        // recorded on the frame signals is consumed by the next `pump` the
        // test calls, so the host wake does nothing.
        core.install_host_wake(Rc::new(|| {}));
        #[cfg(feature = "accessibility")]
        {
            core.set_window_frame(kurbo_frame(window.frame().snapshot()));
            core.use_semantic_keyboard_activation();
            core.use_semantic_walk();
        }
        let declaration_watches = subscribe_window_declaration_signals(&window, env, &core);
        Self {
            window,
            core,
            pending_events: VecDeque::new(),
            refresh_requested: true,
            _declaration_watches: declaration_watches,
        }
    }

    fn push_event(&mut self, event: InputEvent) {
        self.pending_events.push_back(event);
    }

    fn has_pending_events(&self) -> bool {
        !self.pending_events.is_empty()
    }
}

/// A pump-based runtime with no presentation: it keeps every window's
/// retained widget tree current — dispatch, reactive patching — and emits the
/// accessibility tree from it.
///
/// Construct with [`Self::new`]; pump with [`Self::pump`] or
/// [`Self::pump_at`]. A pump that finds no pending work is cheap and returns
/// `rebuilt: false` with no tree update.
pub struct SemanticRuntime {
    env: Environment,
    window: SemanticWindow,
    pending_window_queue: Rc<RefCell<Vec<RootWindow<crate::text::ParleyEngine>>>>,
    popup_windows: Vec<SemanticWindow>,
    /// The application's font collection: popup windows' cores are seeded
    /// from it so they shape with the same faces as the main window.
    fonts: FontCollection,
    /// The family-resolution mode the constructor seeded every window's core
    /// with — popup windows' cores are created under the same mode.
    family_resolution: FontFamilyResolution,
    local_executor: HeadlessMainThreadExecutor,
    /// Declared last so it drops after the runtime state above: consumes any
    /// still-queued spawned work while this thread's locals are intact, so no
    /// runnable is ever dropped during thread-local teardown.
    _executor_teardown: DrainExecutorOnDrop,
    /// Declared after `_executor_teardown` so drained tasks still observe the
    /// main-thread runtime context while shutting down.
    _main_thread_context: waterui_backend_core::task::MainThreadContextGuard,
}

impl std::fmt::Debug for SemanticRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SemanticRuntime").finish_non_exhaustive()
    }
}

impl SemanticRuntime {
    /// Creates a semantic runtime over `content` mounted in `env`.
    ///
    /// `width`/`height` set the window's declared frame — window state is
    /// semantic (a view can read `window.frame`), but the emitted tree never
    /// carries geometry, so the size affects no accessibility output.
    #[must_use]
    pub fn new(
        env: Environment,
        content: impl ViewBuilder,
        width: u32,
        height: u32,
        family_resolution: FontFamilyResolution,
    ) -> Self {
        let window = root_window(Window::new("", content), &env);
        Self::with_root_window(env, window, width, height, family_resolution)
    }

    fn with_root_window(
        env: Environment,
        window: RootWindow<crate::text::ParleyEngine>,
        width: u32,
        height: u32,
        family_resolution: FontFamilyResolution,
    ) -> Self {
        // A native app loads the fonts its `ResourceContext` stages; a browser
        // page has no synchronous resource directory to scan, so the semantic
        // runtime there shapes with the default collection alone.
        #[cfg(not(target_arch = "wasm32"))]
        return Self::on_env(
            env,
            window,
            width,
            height,
            family_resolution,
            crate::text::fonts::native_collection,
        );
        #[cfg(target_arch = "wasm32")]
        Self::on_env(env, window, width, height, family_resolution, |_| {
            crate::text::fonts::system_collection()
        })
    }

    fn on_env(
        env: Environment,
        window: RootWindow<crate::text::ParleyEngine>,
        width: u32,
        height: u32,
        family_resolution: FontFamilyResolution,
        build_fonts: fn(&Environment) -> FontCollection,
    ) -> Self {
        // The inspector endpoint is opt-in and unavailable on wasm32 —
        // without it the executor installs alone, with no probe to report to.
        #[cfg(hydrolysis_inspector)]
        let (main_thread_context, inspector) = init_main_thread_executors();
        #[cfg(hydrolysis_inspector)]
        let inspector_probe = inspector.as_ref().map(|inspector| {
            inspector.task_probe() as Arc<dyn waterui_backend_core::task::RuntimeProbe>
        });
        #[cfg(not(hydrolysis_inspector))]
        let (main_thread_context, inspector_probe): (
            waterui_backend_core::task::MainThreadContextGuard,
            Option<Arc<dyn waterui_backend_core::task::RuntimeProbe>>,
        ) = (init_global_executor(), None);
        let mut env = env;
        #[cfg(not(target_arch = "wasm32"))]
        waterui_backend_core::install_application_resources(&mut env);
        #[cfg(hydrolysis_inspector)]
        waterui_backend_core::inspector::install(&mut env, inspector);
        let pending_window_queue = Rc::new(RefCell::new(Vec::new()));
        #[cfg(any(test, hydrolysis_platform_services))]
        install_platform_services(&mut env);
        install_window_registries::<crate::text::ParleyEngine>(&mut env);
        #[cfg(feature = "menu")]
        env.insert(HydrolysisTextContextMenuMode::Overlay);
        // Framework tokens only: the semantic runtime has no `Style`, so no
        // style-package tokens ever install — widget structure, roles, labels
        // and actions do not depend on one. No platform appearance either: the
        // scheme is Light unless the application installs its own.
        let _ = env.get_or_insert_with::<ReduceMotion, _>(Default::default);
        let appearance = waterui_controls::theme::installed_system_color_scheme(&env)
            .unwrap_or_else(|| {
                nami::Computed::constant(waterui_controls::theme::ColorScheme::Light)
            });
        crate::theme::install_theme_tokens(&mut env, None, appearance);
        let fonts = build_fonts(&env);
        fonts.clone().install(&mut env);

        // Semantic test binaries have no platform runner to install a tracing
        // subscriber; honor `RUST_LOG` and `WATERUI_LOG` here so they stay
        // debuggable.
        let _ = tracing_subscriber::fmt()
            .with_env_filter(waterui_backend_core::log::env_filter())
            .with_writer(std::io::stderr)
            .try_init();
        let local_executor = HeadlessMainThreadExecutor::thread_shared();
        // A semantic host paces frames itself, so the executor budgets at the
        // headless rate.
        let _ = try_init_local_executor(
            waterui_backend_core::task::monitored_local_executor_with_probes(
                local_executor.clone(),
                waterui_backend_core::task::RefreshRate::HEADLESS,
                inspector_probe,
            ),
        );

        window.frame().set(waterui_core::layout::Rect::new(
            waterui_core::layout::Point::zero(),
            waterui_core::layout::Size::new(
                crate::num_cast::u32_as_f32(width.max(1)),
                crate::num_cast::u32_as_f32(height.max(1)),
            ),
        ));

        let window_id = env
            .get::<crate::renderer::WindowIdentities>()
            .expect("install_window_registries seeds WindowIdentities")
            .mint_window_id();
        window.arm_close_requests(&env);
        let semantic_window = SemanticWindow::new(
            window,
            &fonts,
            window_id,
            family_resolution,
            queue_window_opener(&pending_window_queue),
            &env,
        );
        Self {
            env,
            window: semantic_window,
            pending_window_queue,
            popup_windows: Vec::new(),
            fonts,
            family_resolution,
            _executor_teardown: DrainExecutorOnDrop::new(local_executor.clone()),
            _main_thread_context: main_thread_context,
            local_executor,
        }
    }

    /// Queues an input event for the next pump.
    ///
    /// Only keyboard and IME input has a semantic target — the focused node —
    /// so those dispatch on the pump; pointer, scroll and gesture events are
    /// geometry-routed and are dropped by the semantic pump (a test that
    /// needs them drives the rendered [`crate::HeadlessRuntime`]).
    pub fn push_input_event(&mut self, event: InputEvent) {
        self.window.push_event(event);
    }

    /// Requests a re-emit on the next pump, as a platform's redraw request
    /// would.
    pub const fn request_redraw(&mut self) {
        self.window.refresh_requested = true;
    }

    /// Performs an accessibility action against the merged tree.
    ///
    /// Popup-window node ids are shifted into their own stride in the merged
    /// update (see `Self::take_merged_accessibility_tree_update`), so a
    /// request whose target lands in a popup's range demuxes back to that
    /// window's core — the action targets (a menu item's activation, a picker
    /// row's selection) live there. Returns whether the action changed state,
    /// in which case the next pump re-emits.
    ///
    /// A request that targets the node of a popup window that is already
    /// closed is a contract violation by the caller: the action is declined.
    #[cfg(feature = "accessibility")]
    pub fn perform_accessibility_action(&mut self, request: AccessibilityActionRequest) -> bool {
        // Popup ranges are the shared `WINDOW_ID_STRIDE` the merge assigns.
        let target = request.target_node.0;
        let (window, request) = if target >= WINDOW_ID_STRIDE {
            let index = target / WINDOW_ID_STRIDE - 1;
            let Some(popup) = self
                .popup_windows
                .get_mut(crate::num_cast::u64_as_usize(index))
            else {
                contract_violation!(
                    "hydrolysis semantic runtime: accessibility action {:?} targets closed popup \
                     node {target}; the action is declined",
                    request.action
                );
                return false;
            };
            let mut request = request;
            request.target_node = accesskit::NodeId(target % WINDOW_ID_STRIDE);
            (popup, request)
        } else {
            (&mut self.window, request)
        };
        #[cfg(any(feature = "menu", feature = "color-picker"))]
        let action_env = &self.env.extending(semantic_window_origin(window));
        #[cfg(not(any(feature = "menu", feature = "color-picker")))]
        let action_env = &self.env;
        let changed = window.core.handle_accessibility_action(request, action_env);
        if changed {
            window.refresh_requested = true;
        }
        changed
    }

    /// Whether the runtime is quiescent: no queued input, no spawned work
    /// awaiting a drain, no pending popup mounts, no re-emit request, and no
    /// core-scheduled semantic work (patches, rebuilds, animations, gesture
    /// deadlines, gliding scrolls) in this window or any popup.
    ///
    /// Visual-only repaint requests (caret blink) do not count: they never
    /// move semantic state.
    #[must_use]
    pub fn is_settled(&self) -> bool {
        self.is_quiescent(PerpetualAnimation::Counts)
    }

    /// [`Self::is_settled`] except that repeat-forever animations do not
    /// count: whether any work remains that will finish on its own.
    #[must_use]
    pub fn is_settled_except_perpetual(&self) -> bool {
        self.is_quiescent(PerpetualAnimation::Ignored)
    }

    fn is_quiescent(&self, perpetual: PerpetualAnimation) -> bool {
        let scheduled = |core: &SemanticCore<crate::text::ParleyEngine>| match perpetual {
            PerpetualAnimation::Counts => core.has_scheduled_semantic_work(),
            PerpetualAnimation::Ignored => core.has_finite_semantic_work(),
        };
        !self.window.has_pending_events()
            && !self.window.refresh_requested
            && !self.local_executor.has_pending()
            && self.pending_window_queue.borrow().is_empty()
            && !scheduled(&self.window.core)
            && self.popup_windows.iter().all(|popup| {
                !popup.has_pending_events() && !popup.refresh_requested && !scheduled(&popup.core)
            })
    }

    /// Blocks until work parked outside the runtime — a timer, a fetch, a
    /// decode on a worker thread — re-queues a task on this runtime's local
    /// executor, returning whether one arrived within `timeout`.
    ///
    /// The event-driven wait for a host that is settled but still waiting on
    /// such work: the next pump drains what arrived.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn wait_for_local_work(&self, timeout: core::time::Duration) -> bool {
        self.local_executor.wait_queued(timeout)
    }

    /// Whether a state change has been requested but not yet emitted, so the
    /// accessibility tree the last pump produced is stale.
    #[must_use]
    pub fn has_pending_semantic_update(&self) -> bool {
        self.window.refresh_requested
            || self.window.core.has_pending_semantic_update()
            || self
                .popup_windows
                .iter()
                .any(|popup| popup.refresh_requested || popup.core.has_pending_semantic_update())
    }

    /// Drops UI focus, if any text input holds it.
    #[cfg(feature = "accessibility")]
    pub fn clear_ui_focus(&mut self) -> bool {
        let changed = self.window.core.clear_ui_focus();
        if changed {
            self.window.refresh_requested = true;
        }
        changed
    }

    /// The accessibility node id of the focused text input, if one is focused.
    #[cfg(feature = "accessibility")]
    #[must_use]
    pub fn focused_ui_node(&self) -> Option<accesskit::NodeId> {
        self.window.core.focused_ui_node()
    }

    /// Pumps one semantic frame at the current instant.
    pub fn pump(&mut self) -> SemanticPumpResult {
        self.pump_at(Instant::now())
    }

    /// Pumps one semantic frame at `at`.
    ///
    /// Drains spawned work, applies queued input, advances animations and
    /// gesture deadlines to `at`, mounts pending popup windows, then — per
    /// window — builds the retained tree on the first pump or patches and
    /// re-emits it on later ones. The returned [`SemanticPumpResult`] carries
    /// the merged accessibility tree update of every open window.
    pub fn pump_at(&mut self, at: Instant) -> SemanticPumpResult {
        let frame_started_at = Instant::now();
        let executor_before_started_at = Instant::now();
        let drained_before = self.local_executor.drain();
        let executor_before = executor_before_started_at.elapsed();
        let input_started_at = Instant::now();
        let _ = handle_semantic_input_events(&mut self.window, &self.env);
        let input = input_started_at.elapsed();
        let animation_started_at = Instant::now();
        advance_semantic_window(&mut self.window, &self.env, at);
        let animation = animation_started_at.elapsed();
        self.mount_pending_popup_windows();
        for popup in &mut self.popup_windows {
            let _ = handle_semantic_input_events(popup, &self.env);
            advance_semantic_window(popup, &self.env, at);
        }
        // A popup whose state flipped `Closed` — its menu group dismissed it
        // — leaves the tree. Flag the main window so the merged update
        // re-emits without it.
        if self.popup_windows.iter().any(|popup| {
            popup.window.state().snapshot() == waterui_backend_core::window::WindowState::Closed
        }) {
            self.popup_windows.retain(|popup| {
                popup.window.state().snapshot() != waterui_backend_core::window::WindowState::Closed
            });
            self.window.refresh_requested = true;
        }
        let rebuilt = pump_semantic_window(&mut self.window, &self.env);
        for popup in &mut self.popup_windows {
            let _ = pump_semantic_window(popup, &self.env);
        }
        let executor_after_started_at = Instant::now();
        let drained_after = self.local_executor.drain();
        let executor_after = executor_after_started_at.elapsed();

        #[cfg(feature = "accessibility")]
        let merged = self.take_merged_accessibility_tree_update();
        #[cfg(feature = "accessibility")]
        let (tree_update, content_types) = merged
            .map_or((None, AccessibilityContentTypes::new()), |merged| {
                (Some(merged.tree_update), merged.content_types)
            });

        SemanticPumpResult {
            rebuilt: rebuilt || drained_before || drained_after,
            profile: {
                let mut literal = FrameProfile::default();
                literal.set_phases({
                    let mut literal = FramePhases::default();
                    literal.set_executor_before(executor_before);
                    literal.set_input(input);
                    literal.set_animation(animation);
                    literal.set_executor_after(executor_after);
                    literal
                });
                literal
            }
            .with_total(frame_started_at.elapsed()),
            #[cfg(feature = "accessibility")]
            tree_update,
            #[cfg(feature = "accessibility")]
            content_types,
            #[cfg(feature = "accessibility")]
            ui_focus: self.window.core.focused_ui_node(),
        }
    }

    fn mount_pending_popup_windows(&mut self) {
        let pending = self
            .pending_window_queue
            .borrow_mut()
            .drain(..)
            .collect::<Vec<_>>();
        for window in pending {
            let fonts = self.fonts.clone();
            let window_id = self
                .env
                .get::<crate::renderer::WindowIdentities>()
                .expect("install_window_registries seeds WindowIdentities")
                .mint_window_id();
            window.arm_close_requests(&self.env);
            self.popup_windows.push(SemanticWindow::new(
                window,
                &fonts,
                window_id,
                self.family_resolution,
                queue_window_opener(&self.pending_window_queue),
                &self.env,
            ));
        }
    }

    /// The accessibility tree of every window this application has open,
    /// merged by [`SemanticCore::take_merged_accessibility_tree_update`]:
    /// each popup's ids are shifted into their own range and its root attached
    /// to the main root so the result is one tree — the same merge the
    /// rendered [`HeadlessRuntime`](crate::HeadlessRuntime) applies.
    #[cfg(feature = "accessibility")]
    fn take_merged_accessibility_tree_update(&mut self) -> Option<MergedAccessibilityUpdate> {
        self.window.core.take_merged_accessibility_tree_update(
            self.popup_windows.iter_mut().map(|popup| &mut popup.core),
        )
    }

    /// The merged tree as of now — a read-only query: pending per-window
    /// updates are included but stay pending, so the pump's publish channel
    /// is untouched. Popups keep the id stride the published merge assigns.
    /// `None` when no window has ever produced a tree.
    #[cfg(feature = "accessibility")]
    pub fn accessibility_tree(&mut self) -> Option<AccessibilityTreeUpdate> {
        self.window
            .core
            .accessibility_tree(self.popup_windows.iter_mut().map(|popup| &mut popup.core))
            .map(|merged| merged.tree_update)
    }
}

/// The window's declared logical frame in `SemanticCore`'s kurbo space — the
/// one geometry fact the semantic walk keeps so emit paths can resolve
/// viewport-dependent decisions a layout would have made.
#[cfg(feature = "accessibility")]
fn kurbo_frame(frame: waterui_core::layout::Rect) -> kurbo::Rect {
    kurbo::Rect::new(
        f64::from(frame.x()),
        f64::from(frame.y()),
        f64::from(frame.x() + frame.width()),
        f64::from(frame.y() + frame.height()),
    )
}

/// The window's origin as an environment value — the `input_env` the rendered
/// runner builds around each event. Kept identical so key dispatch resolves
/// the same environment in both runtimes.
#[cfg(any(feature = "menu", feature = "color-picker"))]
fn semantic_window_origin(window: &SemanticWindow) -> HydrolysisWindowOrigin {
    HydrolysisWindowOrigin {
        x: window.window.frame().snapshot().x(),
        y: window.window.frame().snapshot().y(),
    }
}

/// Applies one window's queued input events. Keyboard and IME events dispatch
/// to the focused node through the core's key/text paths; geometry-routed
/// events have no semantic target and are dropped.
#[expect(
    clippy::too_many_lines,
    reason = "the function drives one continuous scenario through the renderer; splitting it would obscure the sequence"
)]
fn handle_semantic_input_events(window: &mut SemanticWindow, env: &Environment) -> bool {
    let mut should_close =
        window.window.state().snapshot() == waterui_backend_core::window::WindowState::Closed;
    let events: Vec<InputEvent> = window.pending_events.drain(..).collect();
    // Same ordered IME keystroke ownership as the rendered runner
    // (`ime::ime_owned_events` tracks the composition through the batch).
    let ime_owned = ime::ime_owned_events(&events, window.core.ime_composition_active());
    // Same consumed-press suppression as the rendered runner: the press
    // precedes its paired `TextInput`, so this flag set at the press is read
    // by the very next `TextInput` event.
    let mut suppress_key_text = false;
    for (event, ime_owned) in events.into_iter().zip(ime_owned) {
        let key_consumed = suppress_key_text;
        suppress_key_text = false;
        let changed = match event {
            InputEvent::CloseRequested => {
                // The rendered runner's close gate (`handle_input_events`):
                // a non-closable window ignores every close request, and a
                // closable one files it through the close-request machine —
                // an `on_close_request` handler answers it on the local
                // executor.
                if window.window.is_closable() {
                    window.window.request_close(env);
                    should_close = window.window.state().snapshot()
                        == waterui_backend_core::window::WindowState::Closed;
                }
                true
            }
            InputEvent::Moved { x, y } => {
                let frame = window.window.frame().snapshot();
                let frame = waterui_core::layout::Rect::new(
                    waterui_core::layout::Point::new(x, y),
                    *frame.size(),
                );
                window.window.frame().set(frame);
                #[cfg(feature = "accessibility")]
                window.core.set_window_frame(kurbo_frame(frame));
                false
            }
            InputEvent::Resize { width, height } => {
                let frame = window.window.frame().snapshot();
                let frame = waterui_core::layout::Rect::new(
                    frame.origin(),
                    waterui_core::layout::Size::new(
                        crate::num_cast::u32_as_f32(width),
                        crate::num_cast::u32_as_f32(height),
                    ),
                );
                window.window.frame().set(frame);
                #[cfg(feature = "accessibility")]
                window.core.set_window_frame(kurbo_frame(frame));
                false
            }
            InputEvent::TextInput { text } => {
                !ime_owned && window.core.handle_text_input(text.as_str())
            }
            InputEvent::KeyText { text } => {
                !ime_owned && !key_consumed && window.core.handle_text_input(text.as_str())
            }
            InputEvent::Key {
                key,
                logical_key,
                physical_code,
                repeat,
                state: KeyState::Pressed,
                modifiers,
            } => {
                if ime_owned {
                    // Same swallowed-press tracking as the rendered runner:
                    // the release can arrive in a later batch, after the
                    // commit that ended the composition.
                    window.core.swallow_ime_key_press(physical_code);
                    false
                } else {
                    #[cfg(any(feature = "menu", feature = "color-picker"))]
                    let key_env = &env.extending(semantic_window_origin(window));
                    #[cfg(not(any(feature = "menu", feature = "color-picker")))]
                    let key_env = &env;
                    let press = KeyPress::new(logical_key, physical_code, modifiers.into(), repeat);
                    let outcome = window
                        .core
                        .handle_key_press(&key, modifiers, key_env, &press);
                    suppress_key_text = outcome == KeyPressOutcome::Consumed;
                    outcome != KeyPressOutcome::Ignored
                }
            }
            InputEvent::Key {
                key,
                logical_key,
                physical_code,
                repeat,
                state: KeyState::Released,
                modifiers,
            } => {
                #[cfg(any(feature = "menu", feature = "color-picker"))]
                let key_env = &env.extending(semantic_window_origin(window));
                #[cfg(not(any(feature = "menu", feature = "color-picker")))]
                let key_env = &env;
                !window.core.take_ime_swallowed_release(physical_code)
                    && !ime_owned
                    && (window.core.handle_bubbled_key_release(&KeyDelivery {
                        pressed: false,
                        logical: &logical_key,
                        code: physical_code,
                        repeat,
                        modifiers,
                    }) || window.core.handle_key_release_with_env(&key, key_env))
            }
            InputEvent::ImePreedit { text, caret } => {
                window.core.handle_ime_preedit(text.as_str(), caret)
            }
            InputEvent::ImeCommit { text } => window.core.handle_ime_commit(text.as_str()),
            InputEvent::ImeDisabled => window.core.handle_ime_disabled(),
            InputEvent::Focused(focused) => window.core.handle_window_focused(focused),
            InputEvent::KeyboardCancel => window.core.cancel_keyboard_press(),
            InputEvent::Paste { text } => window.core.paste_text(&text),
            InputEvent::ModifiersChanged(modifiers) => {
                // Modifier state is input context, not geometry: keep it so
                // semantic actions (e.g. a row's Select click) observe the
                // same held modifiers a rendered pump would.
                window.core.update_embedded_modifiers(modifiers);
                false
            }
            // Drop destinations resolve through laid-out hit-test bounds,
            // which the semantic runtime does not track.
            InputEvent::FileHovered { .. }
            | InputEvent::FileDropped { .. }
            | InputEvent::FileHoverCancelled => false,
            #[cfg(not(feature = "navigation"))]
            InputEvent::BackNavigation(_) => false,
            #[cfg(feature = "navigation")]
            InputEvent::BackNavigation(navigation) => {
                #[cfg(any(feature = "menu", feature = "color-picker"))]
                let event_env = &env.extending(semantic_window_origin(window));
                #[cfg(not(any(feature = "menu", feature = "color-picker")))]
                let event_env = &env;
                window.core.handle_back_navigation(navigation, event_env)
            }
            geometric => {
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = ?geometric,
                    "semantic pump dropped geometry-routed input event"
                );
                false
            }
        };
        if changed {
            window.refresh_requested = true;
        }
    }
    should_close
}

/// Advances one window's time-driven state to `now`: the frame clock, armed
/// gesture deadlines, smoothed scrolls and animations — everything a rendered
/// advance does that does not need a scene. Reactive patch and rebuild
/// requests raised along the way become the window's refresh flag.
fn advance_semantic_window(window: &mut SemanticWindow, env: &Environment, now: Instant) {
    window.core.set_frame_instant(now);
    window.core.tick_animation_frames();
    // A recognizer's action fired on its deadline marks what it changed
    // itself; the marks below raise the refresh flag.
    let _fired = window.core.handle_gesture_tick(now, env);
    if window.core.tick_smooth_scrolls(now) {
        window.refresh_requested = true;
    }
    let _animations_active = window.core.advance_animations();
    window.core.drain_producer_wakes();
    // Any mark — a reactive update, a structural patch, a rebuild-worthy
    // change — lands on the root cell through the owner chain and arms the
    // patch flag; structural marks persist until the emit clears them.
    if window.core.take_patch_request() || window.core.has_structure_marks() {
        window.refresh_requested = true;
    }
}

/// One pump of a window's semantic pass: builds the retained tree from the
/// window's `body()` when none exists, otherwise patches and re-emits it when
/// work is pending. Returns whether the tree was emitted this pump.
fn pump_semantic_window(window: &mut SemanticWindow, env: &Environment) -> bool {
    // The declaration's reactive inputs are subscribed once on the
    // `SemanticWindow` and held for its lifetime through
    // `subscribe_window_declaration_signals` — the same shared
    // subscription the rendered `RuntimeWindow` installs — so a write while
    // the pump is parked arms `core`'s refresh flag and this pump re-emits.
    // The guards drop with the window after `core` has released every
    // frame-scoped subscription, so the teardown order the renderer
    // releases watch guards in (water-rs/waterui#1213) is unchanged.
    #[cfg(feature = "accessibility")]
    window
        .core
        .set_accessibility_root_label(window.window.title().snapshot().as_str());

    if window.core.has_structure_marks() {
        window.refresh_requested = true;
    }
    let work_pending = window.refresh_requested
        || window.core.has_patch_request()
        || window.core.take_redraw_request();
    if !work_pending {
        return false;
    }
    if window.core.has_render_tree() {
        if !window.core.flush_window_semantics(env) {
            contract_violation!(
                "hydrolysis semantic runtime: retained window tree vanished during pump; the pump publishes nothing"
            );
            window.refresh_requested = false;
            return false;
        }
        window.refresh_requested = false;
        return true;
    }
    window
        .window
        .content()
        .capture_semantics(&mut window.core, env);
    window.refresh_requested = false;
    true
}
#[cfg(all(test, feature = "accessibility"))]
mod tests {
    //! End-to-end semantic-runtime tests: the retained tree emits the
    //! accesskit tree with no GPU, no style, no layout and no encode, and
    //! accessibility actions drive widget state directly.
    //!
    //! They run without `waterui-testing` — Hydrolysis's own tests stay on
    //! its own API (water-rs/waterui#1673).

    use super::*;
    use accesskit::{Action, ActionRequest, Node as AccessibilityNode, NodeId, Role, TreeId};
    use nami::Binding;
    use waterui::ViewExt as _;
    use waterui_controls::button::button;
    use waterui_controls::menu::{CommandExt, Menu, MenuItem};
    use waterui_core::AnyView;
    use waterui_core::handler::AnyViewBuilder;
    use waterui_layout::stack::{hstack, vstack};
    use waterui_text::text;

    fn semantic_environment() -> Environment {
        let mut env = Environment::new();
        crate::testing::install_theme(&mut env);
        crate::localization::install(&mut env);
        env
    }

    fn find_by_label<'a>(
        update: &'a AccessibilityTreeUpdate,
        role: Role,
        label: &str,
    ) -> Option<(NodeId, &'a AccessibilityNode)> {
        update.nodes.iter().find_map(|(id, node)| {
            (node.role() == role && node.label().is_some_and(|text| text == label))
                .then_some((*id, node))
        })
    }

    fn click(runtime: &mut SemanticRuntime, target: NodeId) -> bool {
        runtime.perform_accessibility_action(ActionRequest {
            action: Action::Click,
            target_node: target,
            target_tree: TreeId::ROOT,
            data: None,
        })
    }

    /// Pumps until the runtime settles and returns the last tree update it
    /// emitted — `None` when nothing changed since the previous emit (a
    /// settled pump produces no update).
    fn pump_until_settled(runtime: &mut SemanticRuntime) -> Option<AccessibilityTreeUpdate> {
        let mut last = None;
        for _ in 0..64 {
            let result = runtime.pump();
            if let Some(update) = result.tree_update {
                last = Some(update);
            }
            if runtime.is_settled() {
                break;
            }
        }
        assert!(
            !runtime.has_pending_semantic_update(),
            "semantic runtime never settled"
        );
        last
    }

    #[test]
    fn semantic_pump_emits_widgets_and_click_activates() {
        let fired = Binding::container(false);
        let fired_for_button = fired.clone();
        let builder = AnyViewBuilder::<AnyView>::new(move || {
            let fired = fired_for_button.clone();
            AnyView::new(vstack((
                text("hello semantic"),
                button("Tap").action(move || fired.set(true)),
            )))
        });
        let mut runtime = SemanticRuntime::new(
            semantic_environment(),
            builder,
            800,
            600,
            FontFamilyResolution::Strict,
        );

        let update =
            pump_until_settled(&mut runtime).expect("the initial pump emitted no tree update");
        let (tap, tap_node) = find_by_label(&update, Role::Button, "Tap")
            .expect("Tap button missing from the semantic tree");
        assert!(
            tap_node.supports_action(Action::Click),
            "the Tap button must advertise Click"
        );
        assert!(
            update.nodes.iter().any(|(_, node)| {
                node.role() == Role::Label && node.label().is_some_and(|v| v == "hello semantic")
            }),
            "the text view must emit a Label node"
        );

        assert!(click(&mut runtime, tap), "Tap click changed nothing");
        assert!(fired.snapshot(), "the button action did not fire");
    }

    #[test]
    fn semantic_menu_popup_emits_items_and_dismisses() {
        let fired = Binding::container(String::new());
        let fired_for_menu = fired.clone();
        let builder = AnyViewBuilder::<AnyView>::new(move || {
            let save = fired_for_menu.clone();
            AnyView::new(vstack((Menu::new(
                "File",
                vec![
                    MenuItem::Command("Save".action(move || save.set("save".to_string()))),
                    MenuItem::Divider,
                    MenuItem::Command("Quit".action(|| {})),
                ],
            ),)))
        });
        let mut runtime = SemanticRuntime::new(
            semantic_environment(),
            builder,
            800,
            600,
            FontFamilyResolution::Strict,
        );

        let update =
            pump_until_settled(&mut runtime).expect("the initial pump emitted no tree update");
        let (menu, menu_node) = find_by_label(&update, Role::Button, "File")
            .expect("the File menu trigger is missing from the semantic tree");
        assert!(menu_node.supports_action(Action::Click));
        assert!(
            find_by_label(&update, Role::Button, "Save").is_none(),
            "menu items must not appear before the menu opens"
        );

        // Activation mounts the popup as a semantic window: its items land in
        // the merged tree at root level.
        assert!(click(&mut runtime, menu), "menu activation changed nothing");
        let update =
            pump_until_settled(&mut runtime).expect("opening the menu emitted no tree update");
        let (save, _) = find_by_label(&update, Role::Button, "Save")
            .expect("Save menu item missing after the menu opened");
        assert!(
            find_by_label(&update, Role::Button, "Quit").is_some(),
            "Quit menu item missing after the menu opened"
        );

        // The item's action lives in the popup window's own core — the merged
        // id demuxes to it — and its `close_all` dismisses the whole group.
        assert!(click(&mut runtime, save), "Save click changed nothing");
        assert_eq!(
            fired.snapshot().as_str(),
            "save",
            "menu item action did not fire"
        );
        let update =
            pump_until_settled(&mut runtime).expect("dismissing the menu emitted no tree update");
        assert!(
            find_by_label(&update, Role::Button, "Save").is_none(),
            "a dismissed menu must leave the merged tree"
        );
    }

    /// water-rs/hydrolysis#140: a popup runs in the environment of the view
    /// that opened it, so `.state(&store)` on an ancestor reaches the item
    /// action's extractors.
    #[test]
    fn semantic_menu_item_action_reads_state_inherited_from_the_opening_view() {
        #[waterui::prelude::state]
        #[derive(Clone)]
        struct Store {
            hits: Binding<u32>,
        }

        let store = Store {
            hits: Binding::container(0),
        };
        let store_for_view = store.clone();
        let builder = AnyViewBuilder::<AnyView>::new(move || {
            let store = store_for_view.clone();
            AnyView::new(
                vstack((Menu::new(
                    "File",
                    vec![MenuItem::Command("Bump".action(|store: Store| {
                        store.hits.set(store.hits.snapshot() + 1);
                    }))],
                ),))
                .state(&store),
            )
        });
        let mut runtime = SemanticRuntime::new(
            semantic_environment(),
            builder,
            800,
            600,
            FontFamilyResolution::Strict,
        );

        let update =
            pump_until_settled(&mut runtime).expect("the initial pump emitted no tree update");
        let (menu, _) = find_by_label(&update, Role::Button, "File")
            .expect("the File menu trigger is missing from the semantic tree");
        assert!(click(&mut runtime, menu), "menu activation changed nothing");

        let update =
            pump_until_settled(&mut runtime).expect("opening the menu emitted no tree update");
        let (bump, _) = find_by_label(&update, Role::Button, "Bump")
            .expect("Bump menu item missing after the menu opened");
        assert!(click(&mut runtime, bump), "Bump click changed nothing");
        assert_eq!(
            store.hits.snapshot(),
            1,
            "the item action did not reach the injected store"
        );
    }

    /// The semantic runner's close path is gated like the rendered one: a
    /// close request leaves a non-closable window open and closes a
    /// closable one.
    #[test]
    fn a_close_request_closes_only_a_closable_window() {
        let builder = AnyViewBuilder::<AnyView>::new(|| AnyView::new(vstack(((),))));
        let env = semantic_environment();
        let non_closable = root_window(Window::new("", builder).closable(false), &env);
        let mut runtime = SemanticRuntime::with_root_window(
            env,
            non_closable,
            800,
            600,
            FontFamilyResolution::Strict,
        );
        runtime.push_input_event(InputEvent::CloseRequested);
        runtime.pump();
        assert_eq!(
            runtime.window.window.state().snapshot(),
            waterui_backend_core::window::WindowState::Normal,
            "a non-closable window must ignore a close request"
        );

        let builder = AnyViewBuilder::<AnyView>::new(|| AnyView::new(vstack(((),))));
        let mut runtime = SemanticRuntime::new(
            semantic_environment(),
            builder,
            800,
            600,
            FontFamilyResolution::Strict,
        );
        runtime.push_input_event(InputEvent::CloseRequested);
        runtime.pump();
        assert_eq!(
            runtime.window.window.state().snapshot(),
            waterui_backend_core::window::WindowState::Closed,
            "a closable window must close on a close request"
        );
    }

    #[test]
    fn semantic_text_field_focuses_and_edits() {
        let value = Binding::container(waterui_core::Str::default());
        let value_for_field = value.clone();
        let builder = AnyViewBuilder::<AnyView>::new(move || {
            AnyView::new(vstack((waterui_controls::text_field::field(
                "Name",
                &value_for_field,
            ),)))
        });
        let mut runtime = SemanticRuntime::new(
            semantic_environment(),
            builder,
            800,
            600,
            FontFamilyResolution::Strict,
        );

        let update =
            pump_until_settled(&mut runtime).expect("the initial pump emitted no tree update");
        let (field, _) = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::TextInput)
            .map(|(id, node)| (*id, node))
            .expect("the text field is missing from the semantic tree");

        // Focus routes the input target; key events then edit through it —
        // all with zero geometry.
        assert!(
            runtime.perform_accessibility_action(ActionRequest {
                action: Action::Focus,
                target_node: field,
                target_tree: TreeId::ROOT,
                data: None,
            }),
            "focusing the text field changed nothing"
        );
        let _ = pump_until_settled(&mut runtime).expect("focusing emitted no tree update");
        assert_eq!(
            runtime.focused_ui_node(),
            Some(field),
            "the text field did not take UI focus"
        );

        for ch in "Jo".chars() {
            runtime.push_input_event(InputEvent::TextInput {
                text: ch.to_string(),
            });
        }
        let _ = pump_until_settled(&mut runtime).expect("text input emitted no tree update");
        assert_eq!(
            value.snapshot().to_string().as_str(),
            "Jo",
            "text input did not edit the field"
        );
    }

    // -- Key bubbling: water-rs/waterui#1265 ------------------------------

    use crate::platform::{KeyCode, Modifiers};
    use keyboard_types::Code;
    use waterui_core::handler::EventHandler;
    use waterui_interaction::key::{Key, KeyHandling, KeyPress, NamedKey};

    /// A synthetic press of a named key, carrying both the legacy `KeyCode`
    /// the editor matches on and the W3C pair the bubble handlers read.
    fn press_named(name: &str, code: Code) -> InputEvent {
        InputEvent::Key {
            key: KeyCode::Named(name.to_string()),
            logical_key: name
                .parse::<Key>()
                .unwrap_or(Key::Named(NamedKey::Unidentified)),
            physical_code: code,
            repeat: false,
            state: KeyState::Pressed,
            modifiers: Modifiers::default(),
        }
    }

    /// A synthetic press that types a character — the keys a field owns.
    fn press_character(ch: &str, code: Code) -> InputEvent {
        InputEvent::Key {
            key: KeyCode::Character(ch.to_string()),
            logical_key: Key::Character(ch.to_string()),
            physical_code: code,
            repeat: false,
            state: KeyState::Pressed,
            modifiers: Modifiers::default(),
        }
    }

    /// Builds the runtime, focuses the single text field, and returns both.
    fn focused_field_runtime(builder: AnyViewBuilder<AnyView>) -> (SemanticRuntime, NodeId) {
        let mut runtime = SemanticRuntime::new(
            semantic_environment(),
            builder,
            800,
            600,
            FontFamilyResolution::Strict,
        );
        let update =
            pump_until_settled(&mut runtime).expect("the initial pump emitted no tree update");
        let (field, _) = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::TextInput)
            .map(|(id, node)| (*id, node))
            .expect("the text field is missing from the semantic tree");
        assert!(
            runtime.perform_accessibility_action(ActionRequest {
                action: Action::Focus,
                target_node: field,
                target_tree: TreeId::ROOT,
                data: None,
            }),
            "focusing the text field changed nothing"
        );
        let _ = pump_until_settled(&mut runtime);
        assert_eq!(runtime.focused_ui_node(), Some(field));
        (runtime, field)
    }

    /// A counting `OnKeyPress` handler that records the `Key` it saw and
    /// answers with the given disposition.
    fn counting_handler(
        hits: Binding<Vec<String>>,
        disposition: KeyHandling,
    ) -> impl EventHandler<KeyPress, (), KeyHandling> {
        move |press: KeyPress| {
            let mut seen = hits.snapshot();
            seen.push(format!("{:?}", press.key()));
            hits.set(seen);
            disposition
        }
    }

    #[test]
    fn unconsumed_escape_bubbles_to_ancestor_on_key_press() {
        let hits = Binding::container(Vec::<String>::new());
        let hits_for_view = hits.clone();
        let value = Binding::container(waterui_core::Str::default());
        let builder = AnyViewBuilder::<AnyView>::new(move || {
            let value = value.clone();
            let hits = hits_for_view.clone();
            AnyView::new(
                vstack((waterui_controls::text_field::field("Search", &value),))
                    .on_key_press(counting_handler(hits, KeyHandling::Handled)),
            )
        });
        let (mut runtime, _field) = focused_field_runtime(builder);

        runtime.push_input_event(press_named("Escape", Code::Escape));
        runtime.pump();
        assert_eq!(
            hits.snapshot().as_slice(),
            &[String::from("Named(Escape)")],
            "Escape did not reach the ancestor handler"
        );
    }

    #[test]
    fn handled_stops_the_bubble_before_outer_handlers() {
        let inner_hits = Binding::container(Vec::<String>::new());
        let outer_hits = Binding::container(Vec::<String>::new());
        let inner_for_view = inner_hits.clone();
        let outer_for_view = outer_hits.clone();
        let value = Binding::container(waterui_core::Str::default());
        let builder = AnyViewBuilder::<AnyView>::new(move || {
            let value = value.clone();
            AnyView::new(
                vstack((waterui_controls::text_field::field("Search", &value),))
                    .on_key_press(counting_handler(
                        inner_for_view.clone(),
                        KeyHandling::Handled,
                    ))
                    .on_key_press(counting_handler(
                        outer_for_view.clone(),
                        KeyHandling::Handled,
                    )),
            )
        });
        let (mut runtime, _field) = focused_field_runtime(builder);

        runtime.push_input_event(press_named("Escape", Code::Escape));
        runtime.pump();
        assert_eq!(
            inner_hits.snapshot().len(),
            1,
            "inner handler missed Escape"
        );
        assert!(
            outer_hits.snapshot().is_empty(),
            "a Handled answer must stop the bubble before the outer handler"
        );

        // With the nearer handler ignoring, the same key reaches the outer one.
        inner_hits.set(Vec::new());
        let inner_ignores = Binding::container(Vec::<String>::new());
        let outer_ignores = outer_hits.clone();
        let inner_for_second = inner_ignores.clone();
        let value = Binding::container(waterui_core::Str::default());
        let builder = AnyViewBuilder::<AnyView>::new(move || {
            let value = value.clone();
            let outer = outer_ignores.clone();
            AnyView::new(
                vstack((waterui_controls::text_field::field("Search", &value),))
                    .on_key_press(counting_handler(
                        inner_for_second.clone(),
                        KeyHandling::Ignored,
                    ))
                    .on_key_press(counting_handler(outer, KeyHandling::Handled)),
            )
        });
        let (mut runtime, _field) = focused_field_runtime(builder);
        runtime.push_input_event(press_named("Escape", Code::Escape));
        runtime.pump();
        assert_eq!(
            inner_ignores.snapshot().len(),
            1,
            "inner handler missed Escape"
        );
        assert_eq!(
            outer_hits.snapshot().len(),
            1,
            "an Ignored answer must let the bubble reach the outer handler"
        );
    }

    #[test]
    fn return_submits_a_line_limited_field_with_on_submit() {
        let submitted = Binding::container(0u32);
        let submitted_for_view = submitted.clone();
        let value = Binding::container(waterui_core::Str::default());
        let builder = AnyViewBuilder::<AnyView>::new(move || {
            let value = value.clone();
            let submitted = submitted_for_view.clone();
            AnyView::new(vstack((waterui_controls::text_field::field(
                "Search", &value,
            )
            .on_submit(move || submitted.set(submitted.snapshot() + 1)),)))
        });
        let (mut runtime, _field) = focused_field_runtime(builder);

        runtime.push_input_event(press_named("Enter", Code::Enter));
        runtime.pump();
        assert_eq!(submitted.snapshot(), 1, "on_submit did not fire on Return");
    }

    #[test]
    fn return_without_on_submit_bubbles() {
        let hits = Binding::container(Vec::<String>::new());
        let hits_for_view = hits.clone();
        let value = Binding::container(waterui_core::Str::default());
        let builder = AnyViewBuilder::<AnyView>::new(move || {
            let value = value.clone();
            let hits = hits_for_view.clone();
            AnyView::new(
                vstack((waterui_controls::text_field::field("Search", &value),))
                    .on_key_press(counting_handler(hits, KeyHandling::Handled)),
            )
        });
        let (mut runtime, _field) = focused_field_runtime(builder);

        runtime.push_input_event(press_named("Enter", Code::Enter));
        runtime.pump();
        assert_eq!(
            hits.snapshot().as_slice(),
            &[String::from("Named(Enter)")],
            "Return without on_submit did not bubble"
        );
    }

    #[test]
    fn arrow_up_and_down_bubble_from_a_single_line_field() {
        let hits = Binding::container(Vec::<String>::new());
        let hits_for_view = hits.clone();
        let value = Binding::container(waterui_core::Str::default());
        let builder = AnyViewBuilder::<AnyView>::new(move || {
            let value = value.clone();
            let hits = hits_for_view.clone();
            AnyView::new(
                vstack((waterui_controls::text_field::field("Search", &value),))
                    .on_key_press(counting_handler(hits, KeyHandling::Handled)),
            )
        });
        let (mut runtime, _field) = focused_field_runtime(builder);

        runtime.push_input_event(press_named("ArrowUp", Code::ArrowUp));
        runtime.push_input_event(press_named("ArrowDown", Code::ArrowDown));
        runtime.pump();
        assert_eq!(
            hits.snapshot().as_slice(),
            &[
                String::from("Named(ArrowUp)"),
                String::from("Named(ArrowDown)")
            ],
            "Up/Down did not bubble out of the single-line field"
        );
    }

    #[test]
    fn characters_never_bubble() {
        let hits = Binding::container(Vec::<String>::new());
        let hits_for_view = hits.clone();
        let value = Binding::container(waterui_core::Str::default());
        let value_for_assert = value.clone();
        let builder = AnyViewBuilder::<AnyView>::new(move || {
            let value = value.clone();
            let hits = hits_for_view.clone();
            AnyView::new(
                vstack((waterui_controls::text_field::field("Search", &value),))
                    .on_key_press(counting_handler(hits, KeyHandling::Handled)),
            )
        });
        let (mut runtime, _field) = focused_field_runtime(builder);

        runtime.push_input_event(press_character("x", Code::KeyX));
        runtime.pump();
        assert!(
            hits.snapshot().is_empty(),
            "a consumed character bubbled to an ancestor handler"
        );
        assert_eq!(
            value_for_assert.snapshot().to_string().as_str(),
            "x",
            "the character did not edit the field"
        );
    }

    /// A keystroke that carries text arrives press-then-text — the web's
    /// `keydown` → `beforeinput` order — and a handler that consumes the
    /// press suppresses the paired `KeyText` (the web's `preventDefault` on
    /// `keydown`). This is the shape winit delivers for a text-producing
    /// key: the logical key identifies the character while `key` stays
    /// `Unidentified`, so the field's own editing never sees it twice.
    /// Text-first delivery was the bound-but-printable key echo an
    /// embedded-surface application reported against this backend.
    #[test]
    fn a_consumed_key_press_suppresses_its_paired_text() {
        // The ancestor consumes 'x' only; 'y' falls through to the field.
        let hits = Binding::container(Vec::<String>::new());
        let hits_for_view = hits.clone();
        let value = Binding::container(waterui_core::Str::default());
        let value_for_assert = value.clone();
        let builder = AnyViewBuilder::<AnyView>::new(move || {
            let value = value.clone();
            let hits = hits_for_view.clone();
            AnyView::new(
                vstack((waterui_controls::text_field::field("Search", &value),)).on_key_press(
                    move |press: KeyPress| {
                        let mut seen = hits.snapshot();
                        seen.push(format!("{:?}", press.key()));
                        hits.set(seen);
                        if matches!(&press.key(), Key::Character(c) if c.as_str() == "x") {
                            KeyHandling::Handled
                        } else {
                            KeyHandling::Ignored
                        }
                    },
                ),
            )
        });
        let (mut runtime, _field) = focused_field_runtime(builder);

        let press_of = |ch: &str, code: Code| InputEvent::Key {
            key: KeyCode::Unidentified,
            logical_key: Key::Character(ch.to_string()),
            physical_code: code,
            repeat: false,
            state: KeyState::Pressed,
            modifiers: Modifiers::default(),
        };

        runtime.push_input_event(press_of("x", Code::KeyX));
        runtime.push_input_event(InputEvent::KeyText {
            text: "x".to_owned(),
        });
        runtime.push_input_event(press_of("y", Code::KeyY));
        runtime.push_input_event(InputEvent::KeyText {
            text: "y".to_owned(),
        });
        runtime.pump();
        assert_eq!(
            hits.snapshot().as_slice(),
            &[
                String::from("Character(\"x\")"),
                String::from("Character(\"y\")")
            ],
            "the presses did not both reach the ancestor handler"
        );
        assert_eq!(
            value_for_assert.snapshot().to_string().as_str(),
            "y",
            "the consumed press still typed its text, or the free one lost it"
        );
    }

    #[test]
    fn escape_bubbles_from_a_focused_button_to_the_overlay_handler() {
        // water-rs/waterui#1265: the bubble starts at whatever node holds
        // keyboard focus, not only at text inputs — a focused button inside
        // an `on_key_press` overlay hands Escape to the overlay's handler.
        let hits = Binding::container(Vec::<String>::new());
        let hits_for_view = hits.clone();
        let builder = AnyViewBuilder::<AnyView>::new(move || {
            let hits = hits_for_view.clone();
            AnyView::new(
                vstack((button("Dismiss").action(|| ()),))
                    .on_key_press(counting_handler(hits, KeyHandling::Handled)),
            )
        });
        let mut runtime = SemanticRuntime::new(
            semantic_environment(),
            builder,
            800,
            600,
            FontFamilyResolution::Strict,
        );
        let update =
            pump_until_settled(&mut runtime).expect("the initial pump emitted no tree update");
        let (button_node, _) = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Button)
            .map(|(id, node)| (*id, node))
            .expect("the button is missing from the semantic tree");
        assert!(
            runtime.perform_accessibility_action(ActionRequest {
                action: Action::Focus,
                target_node: button_node,
                target_tree: TreeId::ROOT,
                data: None,
            }),
            "focusing the button changed nothing"
        );
        let update = pump_until_settled(&mut runtime).expect("focusing emitted no tree update");
        assert_eq!(
            update.focus, button_node,
            "keyboard focus did not land on the button"
        );

        runtime.push_input_event(press_named("Escape", Code::Escape));
        runtime.pump();
        assert_eq!(
            hits.snapshot().as_slice(),
            &[String::from("Named(Escape)")],
            "Escape did not bubble from the focused button to the overlay handler"
        );
    }

    #[test]
    fn an_unfocused_key_bubbles_only_through_the_shared_ancestor() {
        // water-rs/waterui#1265: with nothing focused a key bubbles through
        // the scopes enclosing every registration — sibling `on_key_press`
        // handlers are not ancestors of one another, so only the shared root
        // handler hears the key.
        let root_hits = Binding::container(Vec::<String>::new());
        let a_hits = Binding::container(Vec::<String>::new());
        let b_hits = Binding::container(Vec::<String>::new());
        let root_for_view = root_hits.clone();
        let a_for_view = a_hits.clone();
        let b_for_view = b_hits.clone();
        let builder = AnyViewBuilder::<AnyView>::new(move || {
            let root = root_for_view.clone();
            let a = a_for_view.clone();
            let b = b_for_view.clone();
            AnyView::new(
                hstack((
                    button("A")
                        .action(|| ())
                        .on_key_press(counting_handler(a, KeyHandling::Handled)),
                    button("B")
                        .action(|| ())
                        .on_key_press(counting_handler(b, KeyHandling::Handled)),
                ))
                .on_key_press(counting_handler(root, KeyHandling::Handled)),
            )
        });
        let mut runtime = SemanticRuntime::new(
            semantic_environment(),
            builder,
            800,
            600,
            FontFamilyResolution::Strict,
        );
        let _ = pump_until_settled(&mut runtime).expect("the initial pump emitted no tree update");
        assert_eq!(
            runtime.focused_ui_node(),
            None,
            "the test needs nothing focused"
        );

        runtime.push_input_event(press_named("Escape", Code::Escape));
        runtime.pump();
        assert_eq!(
            root_hits.snapshot().as_slice(),
            &[String::from("Named(Escape)")],
            "Escape did not reach the shared root handler"
        );
        assert!(
            a_hits.snapshot().is_empty() && b_hits.snapshot().is_empty(),
            "a sibling's on_key_press heard a key that does not bubble through it"
        );
    }

    /// The semantic-window counterpart of the rendered idle-repaint test:
    /// `SemanticWindow` holds a subscription on every reactive input of the
    /// window declaration for its lifetime, so a `set_background` — or a
    /// `title` change — on a settled window arms the core's refresh flag and
    /// the next pump re-emits (water-rs/waterui#2131).
    #[test]
    fn a_settled_window_repumps_when_a_declaration_input_changes() {
        let builder = AnyViewBuilder::<AnyView>::new(move || AnyView::new(text("probe")));
        let mut runtime = SemanticRuntime::new(
            semantic_environment(),
            builder,
            800,
            600,
            FontFamilyResolution::Strict,
        );
        let _ = pump_until_settled(&mut runtime).expect("the initial pump emitted no tree update");
        assert!(runtime.is_settled(), "the window never went idle");

        runtime
            .window
            .window
            .handle()
            .set_background(waterui_graphics::Color::srgb(255, 0, 0));
        assert!(
            runtime.has_pending_semantic_update(),
            "a write to the window's background binding must request a pump"
        );
        let result = runtime.pump();
        assert!(
            result.tree_update.is_some(),
            "the pump after a declaration write must re-emit the tree"
        );
        let _ = pump_until_settled(&mut runtime);
        assert!(
            runtime.is_settled(),
            "the window never went idle after the background repaint"
        );
    }
}
