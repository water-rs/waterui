//! Per-window frame driving: the `FrameMode` state machine, `RuntimeWindow`,
//! scene rebuild/refresh/render phases, and input-event dispatch.

use super::*;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(hydrolysis_cherenkov)]
use crate::animation::PerpetualAnimation;
use crate::num_cast::f64_as_f32;
#[cfg(hydrolysis_cherenkov)]
use crate::platform::PaintedWindow;
use crate::renderer::Next;
use waterui_frame_rate::{DisplayCapabilities, FrameRate, combine, resolve};
// Concrete `PresentationSurface` method calls — `WinitSurface::device_loss`
// and `BrowserSurface::device_loss` in the `PaintedFrame` impls below —
// exist only on these cfgs; everywhere else the trait is reached through
// `dyn SurfaceProvider`, which needs no import.
#[cfg(all(target_arch = "wasm32", feature = "web"))]
#[cfg(hydrolysis_cherenkov)]
use crate::platform::PresentationSurface as _;
#[cfg(hydrolysis_cpu_painter)]
use crate::platform::{DEFAULT_HDR_CAPTURE_HEADROOM, HeadlessColorFormat};
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_gpu_painter))]
use crate::platform::{SurfaceError, SurfaceProvider};
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_gpu_painter))]
use crate::readback::{ReadbackError, readback_surface_texture_rgba16f};
use crate::renderer::material::{BehindWindowLevel, Blending, WithinWindowLevel};
#[cfg(hydrolysis_cpu_painter)]
use crate::renderer::{FrameGeometry, working_color};
use crate::text::TextEngine;
#[cfg(hydrolysis_cherenkov)]
use cherenkov::OutputAlpha;
#[cfg(any(hydrolysis_frame_transaction, test))]
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use waterui_backend_core::window::{
    ResolvedWindowBackground, Window, WindowParts, WindowState, WindowToolbar,
};
use waterui_controls::theme::color::Background;
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_gpu_painter))]
use waterui_core::Error;
use waterui_core::contract_violation;
use waterui_graphics::{Color, color::WorkingColor};
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_gpu_painter))]
use wgpu::{Texture, TextureFormat};

/// The work scheduled for the next pump of a window.
///
/// Every awake frame runs the full pass — apply pending patches, re-read
/// reactive inputs, run layout, re-encode the retained tree — game-engine
/// style. There is no cheaper "skip layout" frame kind: layout runs every
/// frame so the presented scene can never be stale against it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum FrameMode {
    /// Nothing scheduled.
    Idle,
    /// Refresh the retained window tree on the next pump (building it first if this
    /// renderer has not built it yet).
    Refresh,
    /// Re-sample animated scalars on the next pump: the same full refresh pass
    /// as `Refresh`, but scheduled by the animation tick itself, so it marks
    /// the app busy rather than stale — the tree last emitted is current.
    Animate,
}

impl FrameMode {
    pub(super) const fn is_pending(self) -> bool {
        !matches!(self, Self::Idle)
    }

    /// [`Self::is_pending`] under a quiescence query that may ignore
    /// repeat-forever animations. `Animate` frames are scheduled only by an
    /// animation tick, and every animation other than a perpetual one is
    /// counted separately by the renderer's own scheduled-work query, so when
    /// perpetual animation is ignored only `Refresh` remains pending.
    #[cfg(all(not(target_arch = "wasm32"), hydrolysis_cherenkov))]
    pub(super) const fn is_pending_with(self, perpetual: PerpetualAnimation) -> bool {
        match perpetual {
            PerpetualAnimation::Counts => self.is_pending(),
            PerpetualAnimation::Ignored => self.is_unapplied_change(),
        }
    }

    /// Whether the scheduled frame exists to apply an unapplied semantic
    /// change. `Animate` is scheduled continuation work, not staleness.
    #[cfg(not(target_arch = "wasm32"))]
    #[cfg(hydrolysis_cherenkov)]
    pub(super) const fn is_unapplied_change(self) -> bool {
        matches!(self, Self::Refresh)
    }
}

/// A window's content as a runner holds it: the content builder's type is
/// erased behind the one call that builds the window's tree, so everything
/// below the window dispatches statically.
pub trait WindowRoot<E: crate::text::TextEngine> {
    /// Builds the window's content, calls `built`, then builds the window's
    /// tree from it into `renderer`, see
    /// [`HydrolysisRenderer::capture_window_tree`].
    fn capture_tree(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        env: &Environment,
        bounds: kurbo::Rect,
        transform: kurbo::Affine,
        hit_transform: kurbo::Affine,
        built: &mut dyn FnMut(),
    );

    /// Builds the window's content, calls `built`, then constructs the initial
    /// retained render tree without running layout or scene emission yet.
    #[cfg(all(target_arch = "wasm32", feature = "web"))]
    fn build_initial_tree(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        env: &Environment,
        bounds: kurbo::Rect,
        transform: kurbo::Affine,
        hit_transform: kurbo::Affine,
        built: &mut dyn FnMut(),
    ) -> crate::renderer::InitialWindowTree<E>;

    /// Builds the window's tree into `core` for its semantics only.
    #[cfg(hydrolysis_cherenkov)]
    fn capture_semantics(&self, core: &mut SemanticCore<E>, env: &Environment);
}

impl<E: crate::text::TextEngine, C: ViewBuilder> WindowRoot<E> for C {
    fn capture_tree(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        env: &Environment,
        bounds: kurbo::Rect,
        transform: kurbo::Affine,
        hit_transform: kurbo::Affine,
        built: &mut dyn FnMut(),
    ) {
        let content = self.build();
        built();
        renderer.capture_window_tree(content, env, bounds, transform, hit_transform);
    }

    #[cfg(all(target_arch = "wasm32", feature = "web"))]
    fn build_initial_tree(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        env: &Environment,
        bounds: kurbo::Rect,
        transform: kurbo::Affine,
        hit_transform: kurbo::Affine,
        built: &mut dyn FnMut(),
    ) -> crate::renderer::InitialWindowTree<E> {
        let content = self.build();
        built();
        renderer.build_initial_window_tree(content, env, bounds, transform, hit_transform)
    }

    #[cfg(hydrolysis_cherenkov)]
    fn capture_semantics(&self, core: &mut SemanticCore<E>, env: &Environment) {
        core.capture_window_semantics(self.build(), env);
    }
}

/// A window as a runner holds it, see [`WindowRoot`].
pub type RootWindow<E> = WindowParts<Box<dyn WindowRoot<E>>>;

/// `window` as a runner holds it.
pub fn root_window<E: TextEngine, C: ViewBuilder, T: WindowToolbar>(
    window: Window<C, T>,
    env: &Environment,
) -> RootWindow<E> {
    window.into_parts(env).map(
        |content| Box::new(content) as Box<dyn WindowRoot<E>>,
        |_| (),
    )
}

pub type RootChannelConnector<E> = Box<dyn FnOnce(Rc<dyn Fn(RootWindow<E>)>)>;

/// Collects an application's startup windows and runtime window channels as a
/// runner holds them.
pub struct RootWindows<E: crate::text::TextEngine> {
    pub(crate) initial: Vec<RootWindow<E>>,
    pub(crate) channels: Vec<RootChannelConnector<E>>,
}

impl<E: crate::text::TextEngine> RootWindows<E> {
    /// `windows` as a runner holds them, in declaration order.
    pub(crate) fn collect(windows: impl Windows, env: &Environment) -> Self {
        let mut sink = RootWindowSink {
            initial: Vec::with_capacity(windows.len()),
            channels: Vec::new(),
            env,
        };
        windows.for_each(&mut sink);
        Self {
            initial: sink.initial,
            channels: sink.channels,
        }
    }

    /// Connects every collected [`WindowChannel`](waterui_backend_core::window::WindowChannel)
    /// to `opener`.
    pub(crate) fn connect_channels(
        channels: Vec<RootChannelConnector<E>>,
        opener: &Rc<dyn Fn(RootWindow<E>)>,
    ) {
        for connect in channels {
            connect(Rc::clone(opener));
        }
    }
}

enum ChannelTarget<E: crate::text::TextEngine> {
    Pending(Vec<RootWindow<E>>),
    Connected(Rc<dyn Fn(RootWindow<E>)>),
}

struct RootWindowSink<'a, E: TextEngine> {
    initial: Vec<RootWindow<E>>,
    channels: Vec<RootChannelConnector<E>>,
    env: &'a Environment,
}

impl<E: TextEngine> WindowSink for RootWindowSink<'_, E> {
    fn window<C: ViewBuilder, T: waterui_backend_core::window::WindowToolbar>(
        &mut self,
        window: Window<C, T>,
    ) {
        self.initial.push(root_window(window, self.env));
    }

    fn channel<C: ViewBuilder, T: waterui_backend_core::window::WindowToolbar>(
        &mut self,
        channel: waterui_backend_core::window::WindowChannel<C, T>,
    ) {
        let target = Rc::new(RefCell::new(ChannelTarget::Pending(Vec::new())));
        let receiver_target = Rc::clone(&target);
        let channel_env = self.env.clone();
        let queued = channel.connect(move |window| {
            let root = root_window(window, &channel_env);
            let opener = match &mut *receiver_target.borrow_mut() {
                ChannelTarget::Pending(pending) => {
                    pending.push(root);
                    return;
                }
                ChannelTarget::Connected(opener) => Rc::clone(opener),
            };
            opener(root);
        });
        self.initial.extend(
            queued
                .into_iter()
                .map(|window| root_window(window, self.env)),
        );
        self.channels.push(Box::new(move |opener| {
            let pending = match &mut *target.borrow_mut() {
                ChannelTarget::Pending(pending) => core::mem::take(pending),
                ChannelTarget::Connected(_) => Vec::new(),
            };
            *target.borrow_mut() = ChannelTarget::Connected(Rc::clone(&opener));
            for window in pending {
                opener(window);
            }
        }));
    }
}

/// Partitions app-declared windows into initially open windows (`state != Closed`)
/// and dormant secondary declarations (`state == Closed`), watching each dormant
/// window's state so opening one on a single-window host reports `on_unsupported`.
#[cfg_attr(
    not(any(
        target_os = "android",
        target_os = "ios",
        all(target_arch = "wasm32", feature = "web")
    )),
    expect(
        dead_code,
        reason = "used by the single-window runners (Android, iOS UIKit, and Web)"
    )
)]
pub(super) fn split_open_and_watch_dormant<E: TextEngine>(
    windows: Vec<RootWindow<E>>,
    on_unsupported: impl Fn() + 'static,
) -> (Vec<RootWindow<E>>, Vec<Retain>) {
    let on_unsupported = Rc::new(on_unsupported);
    let mut open = Vec::new();
    let mut dormant_watches = Vec::new();
    for window in windows {
        if window.state().snapshot() == WindowState::Closed {
            let on_unsupported = Rc::clone(&on_unsupported);
            let guard = window.state().watch(move |ctx| {
                if *ctx.value() != WindowState::Closed {
                    on_unsupported();
                }
            });
            dormant_watches.push(Retain::new(guard));
        } else {
            open.push(window);
        }
    }
    (open, dormant_watches)
}

pub(super) struct RuntimeWindow<P: PlatformWindow, E: crate::text::TextEngine> {
    pub(super) window: Rc<RootWindow<E>>,
    /// True while platform chrome callbacks publish state back into
    /// `window.state`, suppressing echo into declared-window watchers.
    pub(super) suppress_state_echo: Rc<Cell<bool>>,
    pub(super) platform: P,
    pub(super) renderer: HydrolysisRenderer<E>,
    pub(super) mode: FrameMode,
    pub(super) engine_next: Next,
    /// Earliest instant the next self-paced continuous frame should draw when
    /// an active lower vote caps below the display's peak refresh rate.
    pub(super) next_paced_due: Option<Instant>,
    /// The pump is parked: the host reports the window cannot be seen
    /// (minimized, occluded, backgrounded or surface-less). While parked no
    /// frame is produced and no wake is posted — armed work stays armed for
    /// the frame `set_hidden(false)` schedules when visibility returns.
    pub(super) hidden: bool,
    /// Frames this window has presented, counted for the debug-level
    /// `frame presented` log a hidden-window verification reads: while the
    /// pump is parked that line must go quiet.
    pub(super) presented_frames: u64,
    pub(super) pointer_position: Option<(f32, f32)>,
    pub(super) render_diagnostics: RenderDiagnostics,
    /// Last display refresh rate (Hz) observed from the platform, used to detect changes
    /// and re-derive the diagnostics frame budget. `None` until first observed.
    pub(super) refresh_rate_hz: Option<f64>,
    /// The (min, max) inner-size limits most recently pushed to the platform
    /// window. Only a change in them may move the window — an unchanged
    /// re-measure leaves the user's size untouched — so `None` until the
    /// first apply has run.
    pub(super) applied_size_limits: Option<(
        Option<waterui_core::layout::Size>,
        Option<waterui_core::layout::Size>,
    )>,
    /// Subscriptions on every reactive input of the window declaration,
    /// installed once by `new` through `subscribe_window_declaration_signals`
    /// and held for the window's lifetime: `title`, `frame`, `state`,
    /// `level`, `attention`, `style`, `background`, and `resize_increments`,
    /// `min_size` and `max_size` when present. A write while the pump is
    /// parked requests a refresh through the renderer's frame signals, so
    /// the next pump applies it.
    ///
    /// Declared last so the guards drop after `renderer` — the subscriptions
    /// outlive every frame-scoped watch the core holds, the same tail
    /// position the frame-level `lifecycle` teardown takes inside a flush
    /// (water-rs/waterui#1213). Never read again — the `Retain`s exist only
    /// to keep the subscriptions alive.
    _declaration_watches: Vec<Retain>,
}

// `RuntimeWindow` is generic over the host-services contract, so this
// shared constructor sees only `PlatformWindow`; a GPU painter refines it
// with `new_gpu`, which installs the surface redraw handle before the
// window's first frame — the construction site of a GPU-pumped window is
// a compile-time painter boundary.
impl<P: PlatformWindow, E: crate::text::TextEngine> RuntimeWindow<P, E> {
    pub(super) fn new(
        window: impl Into<Rc<RootWindow<E>>>,
        platform: P,
        #[cfg_attr(
            not(feature = "accessibility"),
            expect(
                unused_mut,
                reason = "renderer is mutated only when attaching the accessibility announcement channel"
            )
        )]
        mut renderer: HydrolysisRenderer<E>,
        render_diagnostics_config: RenderDiagnosticsConfig,
        env: &Environment,
    ) -> Self {
        let window = window.into();
        // The window's host wake, installed before any subscription can
        // record a request: from here on, a `Binding::set` outside a frame
        // — an executor drain, a platform-view callback, an accessibility
        // action — fires it on the none→some edge and schedules the frame
        // the request needs, by construction.
        let frame_wake = platform.frame_wake();
        renderer.install_host_wake(Rc::clone(&frame_wake));
        #[cfg(feature = "accessibility")]
        if let Some(channel) = env
            .get::<crate::renderer::accessibility::AccessibilityAnnouncementChannel>()
            .cloned()
        {
            channel.attach_wake(frame_wake);
            renderer.set_accessibility_announcement_channel(channel);
        }
        let declaration_watches = subscribe_window_declaration_signals(&window, env, &renderer);
        Self {
            window,
            suppress_state_echo: Rc::new(Cell::new(false)),
            platform,
            renderer,
            mode: FrameMode::Refresh,
            engine_next: Next::Idle,
            next_paced_due: None,
            hidden: false,
            presented_frames: 0,
            pointer_position: None,
            render_diagnostics: RenderDiagnostics::new(render_diagnostics_config),
            refresh_rate_hz: None,
            applied_size_limits: None,
            _declaration_watches: declaration_watches,
        }
    }

    #[cfg(any(
        hydrolysis_desktop_host,
        all(test, not(target_arch = "wasm32"), hydrolysis_cherenkov)
    ))]
    pub(super) fn set_suppress_state_echo(&mut self, suppress_state_echo: Rc<Cell<bool>>) {
        self.suppress_state_echo = suppress_state_echo;
    }

    /// Writes a platform-driven window state transition (miniaturize, zoom,
    /// fullscreen) back into `Window::state` without echoing it to the
    /// declared-window state watcher.
    #[cfg(hydrolysis_win32)]
    pub(super) fn write_window_state_from_platform(
        &self,
        target: waterui_backend_core::window::WindowState,
    ) {
        PlatformStateWriter {
            state: self.window.state().clone(),
            suppress_state_echo: Rc::clone(&self.suppress_state_echo),
        }
        .write(target);
    }

    /// Captures a writer for platform-driven window state transitions so the
    /// caller can release its `RefCell` borrow before mutating `Window::state`.
    #[cfg(hydrolysis_appkit)]
    pub(super) fn platform_state_writer(&self) -> PlatformStateWriter {
        PlatformStateWriter {
            state: self.window.state().clone(),
            suppress_state_echo: Rc::clone(&self.suppress_state_echo),
        }
    }
}

/// Writes a platform-driven window state transition outside a controller borrow.
#[cfg(any(hydrolysis_appkit, hydrolysis_win32))]
pub(super) struct PlatformStateWriter {
    state: nami::Binding<waterui_backend_core::window::WindowState>,
    suppress_state_echo: Rc<Cell<bool>>,
}

#[cfg(any(hydrolysis_appkit, hydrolysis_win32))]
impl PlatformStateWriter {
    pub(super) fn write(self, target: waterui_backend_core::window::WindowState) {
        if self.state.snapshot() == target {
            return;
        }
        self.suppress_state_echo.set(true);
        self.state.set(target);
        self.suppress_state_echo.set(false);
    }
}

#[cfg(hydrolysis_cherenkov)]
impl<P: PaintedWindow> RuntimeWindow<P, crate::text::ParleyEngine> {
    /// A Cherenkov painter's window: the shared construction plus the host
    /// redraw handle, installed before the window's first frame.
    pub(super) fn new_painted(
        window: impl Into<Rc<RootWindow<crate::text::ParleyEngine>>>,
        platform: P,
        renderer: HydrolysisRenderer<crate::text::ParleyEngine>,
        config: RenderDiagnosticsConfig,
        env: &Environment,
    ) -> Self {
        let mut runtime = Self::new(window, platform, renderer, config, env);
        if let Some(handle) = runtime.platform.host_redraw_handle() {
            runtime.renderer.set_host_redraw_handle(handle);
        }
        runtime
    }
}

impl<P: PlatformWindow, E: crate::text::TextEngine> RuntimeWindow<P, E> {
    /// Schedules a refresh of the retained window tree on the next pump (the first
    /// pump builds the tree).
    pub(super) const fn request_refresh(&mut self) {
        self.mode = FrameMode::Refresh;
    }

    pub(super) const fn clear_frame_mode(&mut self) {
        self.mode = FrameMode::Idle;
    }

    /// Whether the pump is parked — the host reports the window cannot be
    /// seen (minimized, occluded, backgrounded or surface-less).
    ///
    /// Exercised by the web and Android runners, which gate their frame
    /// loops on it; feature-gated builds without them keep it for them.
    #[allow(dead_code)]
    pub(super) const fn is_hidden(&self) -> bool {
        self.hidden
    }

    /// Parks or unparks the pump. Un-hiding arms a refresh — the first
    /// visible frame is rendered from the current state and time — but
    /// posts nothing itself: the platform event that carried the
    /// visibility change wakes the loop, and the mode arm makes
    /// `advance_runtime` schedule the redraw. Posting one here too would
    /// double the restore frame on hosts that deliver a platform redraw
    /// alongside un-hide (X11 `Expose`, macOS `drawRect`, Windows
    /// `WM_PAINT`).
    #[allow(dead_code)] // see is_hidden
    pub(super) fn set_hidden(&mut self, hidden: bool) {
        if self.hidden == hidden {
            return;
        }
        self.hidden = hidden;
        if hidden {
            self.renderer.suspend_animation_frames();
        }
        tracing::debug!(hidden, "window pump visibility changed");
        if !hidden {
            self.request_refresh();
        }
    }

    /// Pulls the platform window's occlusion report into the pump state;
    /// hosts call it after delivering an event that may have moved
    /// visibility.
    #[allow(dead_code)] // see is_hidden
    pub(super) fn sync_occlusion(&mut self) {
        self.set_hidden(self.platform.is_occluded());
    }

    /// [`Self::sync_occlusion`] plus the wake the restore frame needs on
    /// hosts whose frame loop never notices an armed [`FrameMode`] on its
    /// own: Android's pump is only reached by a Choreographer post, so an
    /// un-hide there that only armed the mode would leave the last
    /// presented frame up until the next unrelated wake. Hosts whose
    /// platform posts its own restore frame (winit desktops: `WM_PAINT`,
    /// `drawRect`, `Expose`) use [`Self::sync_occlusion`], which arms
    /// without posting — posting there would double the restore frame.
    #[allow(dead_code)] // see is_hidden
    pub(super) fn sync_occlusion_and_post_restore(&mut self) {
        let was_hidden = self.hidden;
        self.sync_occlusion();
        if was_hidden && !self.hidden {
            self.request_redraw();
        }
    }

    /// Posts the host wake the next frame needs. A hidden window posts no
    /// wakes: the work the wake carried stays armed and applies to the
    /// frame visibility restores.
    pub(super) fn request_redraw(&self) {
        if !self.hidden {
            self.platform.request_redraw();
        }
    }

    /// Returns the window's effective refresh-rate vote, or `None` when
    /// hidden or idle.
    pub(super) fn effective_frame_rate_vote(&self) -> Option<FrameRate> {
        if self.hidden {
            return None;
        }
        let engine = match self.engine_next {
            Next::At { rate, .. } => Some(rate),
            Next::Idle => None,
        };
        combine(self.renderer.frame_rate_vote(), engine)
    }
}

/// Returns the self-pacing interval when `vote` resolves meaningfully below
/// the display's peak refresh rate on hosts that do not enforce lower caps in
/// their compositor (Windows, Wayland, X11, and Web).
pub(super) fn self_pace_interval(vote: Option<FrameRate>, peak_hz: f32) -> Option<Duration> {
    let vote = vote?;
    let display = DisplayCapabilities::continuous(peak_hz);
    let resolved = resolve(vote, display);
    (resolved + 0.5 < display.peak()).then(|| vote.interval(display))
}

/// Whether the Windows DWM compositor clock should be boosted for `vote` on a
/// display whose peak rate is `peak_hz`.
#[cfg(any(target_os = "windows", test))]
pub(super) fn should_boost_windows_clock(vote: Option<FrameRate>, peak_hz: f32) -> bool {
    let Some(vote) = vote else {
        return false;
    };
    vote.clamped(peak_hz.max(60.0)).preferred() > 60.5
}

/// Android's frame transaction and the gate shared with its installed wake.
/// Requests made during a transaction join its continuation; occluded requests
/// wait for the restore frame. Winit and web retain their own scheduling rules.
#[cfg(any(hydrolysis_frame_transaction, test))]
#[derive(Debug, Default)]
pub(super) struct FrameTransaction {
    open: Cell<bool>,
    /// Written only on the UI thread; atomic because the cross-thread wake's
    /// post carries a share of it onto the UI thread's queue.
    wake_gate: Arc<AtomicBool>,
}

#[cfg(any(hydrolysis_frame_transaction, test))]
impl FrameTransaction {
    /// A running engine animation consumes the host's display callback. Its
    /// requested rate is applied to the surface; comparing ideal frame periods
    /// with actual vsync timestamps can skip a refresh. Only timer wakes need
    /// the absolute deadline gate.
    pub(super) fn engine_frame_due(
        next: &crate::renderer::Next,
        now: Instant,
        presentation: Option<Instant>,
    ) -> bool {
        matches!(next, crate::renderer::Next::At { time, .. } if presentation.is_some() || *time <= now)
    }

    /// Wraps the host's frame post in the gate: the returned wake posts only
    /// while no transaction is open and the window is not occluded.
    pub(super) fn frame_wake(&self, post: Rc<dyn Fn()>) -> Rc<dyn Fn()> {
        let gate = Arc::clone(&self.wake_gate);
        Rc::new(move || {
            if gate.load(Ordering::Relaxed) {
                post();
            }
        })
    }

    /// [`Self::frame_wake`] for a wake a thread-safe handle queues onto the
    /// UI thread: the returned post may cross threads, but it must run on
    /// the UI thread, where it reads the gate as it stands when it runs — a
    /// post that lands inside a transaction joins its continuation instead
    /// of posting into the frame already running.
    pub(super) fn ui_thread_wake(
        &self,
        post: impl Fn() + Send + Sync + 'static,
    ) -> impl Fn() + Send + Sync + 'static {
        let gate = Arc::clone(&self.wake_gate);
        move || {
            if gate.load(Ordering::Relaxed) {
                post();
            }
        }
    }

    /// Re-derives the gate from the host's occlusion report; an open
    /// transaction keeps it closed.
    pub(super) fn sync_occlusion(&self, occluded: bool) {
        self.wake_gate
            .store(!self.open.get() && !occluded, Ordering::Relaxed);
    }

    /// Opens the transaction: requests raised until [`Self::finish`] post no
    /// wake and count toward its continuation instead.
    pub(super) fn begin(&self) {
        self.open.set(true);
        self.wake_gate.store(false, Ordering::Relaxed);
    }

    /// Whether a request raised now may post to the host's scheduler —
    /// `false` while a transaction is open (the request joins its
    /// continuation instead) and while the window is occluded (it stays
    /// armed for the restore frame).
    #[cfg_attr(
        not(hydrolysis_frame_transaction),
        allow(dead_code, reason = "read by a transaction host's request_redraw")
    )]
    pub(super) fn may_post(&self) -> bool {
        self.wake_gate.load(Ordering::Relaxed)
    }

    /// Whether this transaction renders: armed work, a host redraw request
    /// latched before the render, or a redraw-only engine request (a caret
    /// blink). Every one is demand the render itself serves, so the request
    /// flags are consumed here at the render boundary — a request that
    /// survived into the transaction's close would count work this frame
    /// already did toward its continuation (water-rs/waterui#2325). A window
    /// that cannot present consumes nothing — its requests stay armed for
    /// the restore frame.
    pub(super) fn take_render_request<P: PlatformWindow, E: crate::text::TextEngine>(
        runtime: &mut RuntimeWindow<P, E>,
        surface_attached: bool,
        take_redraw_pending: impl FnOnce(&P) -> bool,
    ) -> bool {
        if !surface_attached || runtime.is_hidden() {
            return false;
        }
        let redraw_pending = take_redraw_pending(&runtime.platform);
        let redraw_requested = runtime.renderer.take_redraw_request();
        redraw_pending || runtime.mode.is_pending() || redraw_requested
    }

    /// Closes the transaction, reopens the gate unless occluded, and returns
    /// whether another frame is owed.
    pub(super) fn finish(&self, occluded: bool, demand: FrameDemand) -> bool {
        let next = wants_next_frame(occluded, demand);
        self.open.set(false);
        self.sync_occlusion(occluded);
        next
    }
}

/// Work still pending when Android closes its frame transaction.
#[cfg(any(hydrolysis_frame_transaction, test))]
#[derive(Clone, Copy)]
pub(super) struct FrameDemand {
    pub(super) mode: FrameMode,
    pub(super) redraw_pending: bool,
    pub(super) signals_pending: bool,
}

/// A request raised after the pump drained the flags fired no wake while the
/// transaction was open, so it must count toward continuation. Hidden work waits
/// for the restore frame instead.
#[cfg(any(hydrolysis_frame_transaction, test))]
const fn wants_next_frame(hidden: bool, demand: FrameDemand) -> bool {
    !hidden && (demand.mode.is_pending() || demand.redraw_pending || demand.signals_pending)
}

/// The host-specific steps of [`run_frame_transaction`]: everything a
/// windowed host owns around the shared sequence — its executor, its render
/// call, the publishes (accessibility, editing, platform views) and its
/// readiness reporting. The sequence itself lives once, in
/// [`run_frame_transaction`], so hosts cannot drift apart.
#[cfg(hydrolysis_frame_transaction)]
pub(super) trait FrameHost {
    /// The host's platform window.
    type Platform: PlatformWindow;
    /// The host's text engine.
    type Engine: crate::text::TextEngine;

    /// The window's runtime and the process environment it runs in.
    fn parts(
        &mut self,
    ) -> (
        &mut RuntimeWindow<Self::Platform, Self::Engine>,
        &Environment,
    );

    /// The window's frame transaction.
    fn frame_transaction(&self) -> &FrameTransaction;

    /// Runs every local task and post queued on the host's UI-thread
    /// executor.
    fn drain_executor(&self);

    /// Work the host pulls in before this frame's input is dispatched; the
    /// frame reads this frame's answer.
    fn before_input(&mut self) {}

    /// Whether this frame's input may be dispatched. Startup input must
    /// target the first presented tree, not the empty renderer that exists
    /// while a painter whose frames complete asynchronously has not yet
    /// presented one.
    fn input_ready(&self) -> bool {
        true
    }

    /// Dispatches this frame's queued platform input events, returning whether
    /// the window's content asked to close. Desktop hosts override this to
    /// supply the window's live screen origin for popup positioning.
    fn dispatch_input(&mut self) -> bool {
        let (runtime, env) = self.parts();
        handle_input_events(runtime, env)
    }

    /// Collects the completion of a frame the painter submitted earlier, for
    /// a painter whose frames complete asynchronously.
    fn poll_submitted_frame(&mut self) {}

    /// Whether a submitted frame's completion is still outstanding: no new
    /// frame renders and no continuation is owed until it lands, since its
    /// completion wakes the host itself.
    fn frame_in_flight(&self) -> bool {
        false
    }

    /// Whether the window's rendering ended for good: it draws nothing
    /// again, so it owes no frame whatever work is armed.
    fn rendering_ended(&self) -> bool {
        false
    }

    /// Whether the window's content asked the host to close.
    fn should_close(&self) -> bool;

    /// Whether the host has something to present into.
    fn presentation_attached(&self) -> bool;

    /// Scene changes queued for the host's painter that no wake was posted
    /// for; the transaction counts them into its continuation.
    fn has_pending_scene_changes(&self) -> bool {
        false
    }

    /// Consumes the host's latched redraw request.
    fn take_redraw_pending(platform: &Self::Platform) -> bool;

    /// The redraw request latched when the transaction closes. A frame in
    /// flight leaves the latch armed for the frame its completion wakes, so
    /// such a host reads it without consuming it.
    fn closing_redraw_pending(&mut self) -> bool {
        Self::take_redraw_pending(&self.parts().0.platform)
    }

    /// Renders the frame through the host's painter, draining local tasks
    /// between its phases, and reports whether it was presented.
    fn render(&mut self) -> bool;

    /// Follows a frame that rendered, with whether it was presented.
    fn after_render(&mut self, presented: bool);

    /// Tells the host the window's content asked it to close.
    fn notify_close(&mut self);

    /// Publishes what the frame changed to the platform: accessibility,
    /// platform views, text-input state. `flushed` is whether this
    /// transaction rendered.
    fn publish(&mut self, flushed: bool);

    /// Follows the closed transaction with whether work is still pending:
    /// another frame is owed or a submitted frame is in flight.
    fn finished(&mut self, pending: bool);
}

/// What one frame transaction leaves for the host's scheduler.
#[cfg(hydrolysis_frame_transaction)]
#[derive(Clone, Copy, Debug)]
pub(super) struct FrameOutcome {
    /// Another frame is owed: animations, a pending refresh, or a redraw
    /// request raised inside the transaction. False means the window goes
    /// fully idle, with no callbacks and no CPU or GPU work.
    pub(super) wants_next_frame: bool,
    /// When the next gesture or engine deadline falls, if any: the host
    /// schedules a fallback frame then in case no other wake fires first.
    pub(super) deadline: Option<Instant>,
    /// The window's content asked to close.
    pub(super) should_close: bool,
    /// Active refresh-rate vote for this window, or `None` when idle or hidden.
    pub(super) frame_rate_vote: Option<FrameRate>,
}

/// The one coordinated frame transaction every windowed host shares.
/// Executor wakes and input dispatch run against the last presented
/// geometry; the pump renders only when the engine's `Next` says there is
/// work, and the outcome tells the host whether another frame is owed.
///
/// `presentation` is when the platform reports this frame will reach the
/// display, for a platform that reports one.
#[cfg(hydrolysis_frame_transaction)]
pub(super) fn run_frame_transaction<H: FrameHost>(
    host: &mut H,
    presentation: Option<Instant>,
) -> FrameOutcome {
    #[cfg(all(target_os = "android", not(hydrolysis_hwui)))]
    host.parts()
        .0
        .renderer
        .set_presentation_target(presentation);
    // Tasks and input callbacks can start animations. Publish this frame's
    // time before either runs so idle time is not charged to a new track.
    let now = Instant::now();
    host.parts().0.renderer.set_frame_instant(now);
    // The transaction is open: a frame request recorded from now on
    // fires no wake — its scheduling is counted into `wants_next_frame`
    // below instead of posting into a frame already running.
    host.frame_transaction().begin();
    host.drain_executor();
    host.before_input();
    let should_close = (host.input_ready() && host.dispatch_input()) || host.should_close();
    host.poll_submitted_frame();
    let attached = host.presentation_attached() && !host.rendering_ended();
    {
        let runtime = host.parts().0;
        if attached && !runtime.hidden && !runtime.platform.is_occluded() {
            runtime.renderer.tick_animation_frames();
        } else {
            runtime.renderer.suspend_animation_frames();
        }
    }
    let mut deadline = {
        let (runtime, env) = host.parts();
        let deadline = advance_runtime(runtime, env, now);
        if FrameTransaction::engine_frame_due(&runtime.engine_next, now, presentation)
            && !runtime.is_hidden()
        {
            runtime.platform.request_redraw();
        }
        deadline
    };
    let flushed = render_and_publish_frame(
        host,
        #[cfg(all(target_os = "android", hydrolysis_hwui, feature = "frame-profile"))]
        now,
        should_close,
    );

    // The redraw latch now holds only requests raised after this
    // frame's render — an animation asking for its next frame; the
    // requests before it were drained into the render demand above and
    // served. A hidden session reports no continuation either way: the
    // armed mode stays armed for the restore frame, but the scheduler
    // must not keep posting wakes into a parked pump.
    let frame_in_flight = host.frame_in_flight();
    let redraw_pending = host.closing_redraw_pending();
    // The signals' pending count covers a frame request raised inside
    // this transaction after the pump drained the flags: its wake was
    // suppressed by the gate, so this is its only path to the frame it
    // needs. One raised while hidden stays armed for the restore frame.
    let (occluded, demand, engine_next, hidden) = {
        let runtime = host.parts().0;
        (
            runtime.platform.is_occluded(),
            FrameDemand {
                mode: runtime.mode,
                redraw_pending,
                signals_pending: runtime.renderer.has_pending_frame_request(),
            },
            runtime.engine_next.clone(),
            runtime.is_hidden(),
        )
    };
    // A submitted frame wakes the renderer on completion. Animation observers
    // can keep the window clock running without queuing another submission.
    let render = host.frame_transaction().finish(occluded, demand) && !frame_in_flight;
    let observe = !hidden
        && !occluded
        && host.presentation_attached()
        && host.parts().0.renderer.wants_animation_frame();
    let wants_next_frame = !host.rendering_ended() && (render || observe);
    host.finished(wants_next_frame || frame_in_flight);
    // A rendered frame commits fresh scene deadlines (and may retire old
    // ones), so refresh the renderer wake deadline from post-render state
    // before folding the engine's own `Next::At`.
    if flushed && !hidden {
        deadline = host.parts().0.renderer.next_wake_deadline();
    }
    // A deadline already elapsed wakes the frame once: its tick then
    // runs at or after the deadline, which is when the recognizer that
    // armed it clears itself.
    if !hidden
        && !frame_in_flight
        && let Next::At { time, .. } = engine_next
    {
        deadline = Some(deadline.map_or(time, |other| other.min(time)));
    }
    let frame_rate_vote = host.parts().0.effective_frame_rate_vote();
    host.parts().0.platform.set_frame_rate_vote(frame_rate_vote);
    FrameOutcome {
        wants_next_frame,
        deadline,
        should_close,
        frame_rate_vote,
    }
}

/// Renders the frame when ready, delivers any close signal, publishes the
/// frame, and logs stage timings when HWUI frame profiling is enabled.
#[cfg(hydrolysis_frame_transaction)]
fn render_and_publish_frame<H: FrameHost>(
    host: &mut H,
    #[cfg(all(target_os = "android", hydrolysis_hwui, feature = "frame-profile"))] now: Instant,
    should_close: bool,
) -> bool {
    let mut flushed = false;
    #[cfg(all(target_os = "android", hydrolysis_hwui, feature = "frame-profile"))]
    let mut render_started = now;
    #[cfg(all(target_os = "android", hydrolysis_hwui, feature = "frame-profile"))]
    let mut render_time = Duration::ZERO;
    if !host.rendering_ended() && !host.frame_in_flight() {
        let surface_attached = host.presentation_attached();
        // A redraw request raised before this frame renders is served by
        // that render — it drains into the render demand here, so only a
        // request raised from this point on, an animation asking for its
        // next frame, still counts toward the transaction's continuation.
        if host.has_pending_scene_changes() {
            // Queued scene changes the host's callback posted no wake for —
            // the transaction counts them into its continuation; no frame
            // post runs inside the open transaction.
            host.parts().0.platform.request_redraw();
        }
        if FrameTransaction::take_render_request(
            host.parts().0,
            surface_attached,
            H::take_redraw_pending,
        ) {
            #[cfg(all(target_os = "android", hydrolysis_hwui, feature = "frame-profile"))]
            {
                render_started = Instant::now();
            }
            let presented = host.render();
            #[cfg(all(target_os = "android", hydrolysis_hwui, feature = "frame-profile"))]
            {
                render_time = render_started.elapsed();
            }
            flushed = true;
            host.after_render(presented);
        }
    }
    if should_close {
        host.notify_close();
    }
    #[cfg(all(target_os = "android", hydrolysis_hwui, feature = "frame-profile"))]
    let publication_started = Instant::now();
    host.publish(flushed);
    #[cfg(all(target_os = "android", hydrolysis_hwui, feature = "frame-profile"))]
    if flushed {
        let publication_time = publication_started.elapsed();
        let stages = host.parts().0.renderer.take_frame_stage_times();
        tracing::info!(
            target: "hydrolysis::frame_profile",
            total_ms = now.elapsed().as_secs_f64() * 1000.0,
            input_ms = render_started.duration_since(now).as_secs_f64() * 1000.0,
            render_ms = render_time.as_secs_f64() * 1000.0,
            publication_ms = publication_time.as_secs_f64() * 1000.0,
            update_ms = stages.update().as_secs_f64() * 1000.0,
            layout_ms = stages.layout().as_secs_f64() * 1000.0,
            encode_ms = stages.encode().as_secs_f64() * 1000.0,
            "hwui stages"
        );
    }
    flushed
}

/// Whether a frame transaction may report the pump's "first frame presented;
/// ui idle" readiness line: it has presented at least once, and this wake
/// leaves it idle — but never while hidden. A wake that arrives on a parked
/// pump presents nothing, and a present-named readiness line emitted there
/// reads as a frame presented while hidden.
#[allow(dead_code)] // see RuntimeWindow::is_hidden
pub(super) const fn reports_ui_idle(
    presented_once: bool,
    wants_next_frame: bool,
    hidden: bool,
) -> bool {
    presented_once && !wants_next_frame && !hidden
}

/// Applies the window's effective inner-size limits to the platform window:
/// the explicit `Window::min_size`/`max_size` signals when set (read by
/// snapshot — the declaration's lifetime subscriptions on the window are
/// what schedule the frame a change needs). The minimum defaults to the
/// content's measured minimum; the maximum stays unbounded unless the app
/// pins one — content never contributes one, since content that does not
/// stretch on an axis is laid out inside a larger offer per the layout spec
/// rather than capping the window.
///
/// The content probe costs a whole-tree measure pass, so it is only taken
/// when the answer will be used: never for a window that does not act on
/// limits at all, and never when the app pins the minimum itself.
pub(super) fn apply_window_size_limits<P: PlatformWindow, E: crate::text::TextEngine>(
    runtime: &mut RuntimeWindow<P, E>,
    env: &Environment,
) {
    if !runtime.platform.applies_size_limits() {
        return;
    }
    let explicit_min = runtime
        .window
        .min_size()
        .map(|signal| validated_min_size(signal.snapshot()));
    let explicit_max = runtime
        .window
        .max_size()
        .map(|signal| validated_max_size(signal.snapshot()));
    let min = match explicit_min {
        Some(min) => Some(min),
        None => runtime.renderer.measure_content_minimum(env),
    };
    let max = explicit_max;
    // A limit apply never moves the window onto the content's size — installing
    // or re-installing limits only constrains the sizes it can take. The size
    // the user settled on survives a re-measure: the window is clamped into
    // the new limits only on the axes whose applied limits themselves changed
    // and that fall outside them. The first apply installs limits on the
    // geometry the window was created with, untouched — with nothing applied
    // before, no axis has changed yet.
    let limits = (min, max);
    let moved = axes_whose_limits_changed(runtime.applied_size_limits.replace(limits), limits);
    runtime.platform.set_size_limits(min, max);
    if moved != (false, false) {
        let frame = crate::platform::validated_window_frame(runtime.window.frame().snapshot());
        let size = *frame.size();
        let clamped = clamp_window_size(size, min, max, moved);
        if clamped != size {
            runtime
                .window
                .frame()
                .set(waterui_core::layout::Rect::new(frame.origin(), clamped));
        }
    }
}

/// The axes whose applied limits differ between `previous` and `next` — the
/// only axes a re-apply may clamp, so a width-only move never snaps the
/// height. `None` means the first apply: limits install on the created
/// geometry untouched, so a launch frame below the content minimum keeps its
/// size until that axis's own limit changes, exactly as a re-apply with
/// unchanged limits leaves it.
pub(super) fn axes_whose_limits_changed(
    previous: Option<(
        Option<waterui_core::layout::Size>,
        Option<waterui_core::layout::Size>,
    )>,
    next: (
        Option<waterui_core::layout::Size>,
        Option<waterui_core::layout::Size>,
    ),
) -> (bool, bool) {
    let Some((previous_min, previous_max)) = previous else {
        return (false, false);
    };
    let (min, max) = next;
    (
        previous_min.map(|size| size.width) != min.map(|size| size.width)
            || previous_max.map(|size| size.width) != max.map(|size| size.width),
        previous_min.map(|size| size.height) != min.map(|size| size.height)
            || previous_max.map(|size| size.height) != max.map(|size| size.height),
    )
}

/// Checks an app-pinned `Window::min_size` is finite on both axes — a NaN
/// or infinite minimum is a contract violation by the app, not a bound to
/// repair: the axis then has no minimum (`0`).
fn validated_min_size(size: waterui_core::layout::Size) -> waterui_core::layout::Size {
    let finite = |axis: &str, value: f32| {
        if value.is_finite() {
            value
        } else {
            contract_violation!(
                "hydrolysis runner: Window::min_size.{axis} must be finite, got {value}; the axis has no minimum"
            );
            0.0
        }
    };
    waterui_core::layout::Size::new(finite("width", size.width), finite("height", size.height))
}

/// Checks an app-pinned `Window::max_size` component is finite or `+∞` —
/// the explicit per-axis "unbounded" an app writes to leave one side open.
/// Any other non-finite value is a contract violation by the app: the axis
/// is then unbounded.
fn validated_max_size(size: waterui_core::layout::Size) -> waterui_core::layout::Size {
    let bounded = |axis: &str, value: f32| {
        if value.is_finite() || value == f32::INFINITY {
            value
        } else {
            contract_violation!(
                "hydrolysis runner: Window::max_size.{axis} must be finite or +inf for an unbounded axis, got {value}; the axis is unbounded"
            );
            f32::INFINITY
        }
    };
    waterui_core::layout::Size::new(bounded("width", size.width), bounded("height", size.height))
}

/// Clamps a window size into the new limits, axis by axis — but only on
/// `moved`, the axes whose applied limits changed: an axis whose limits did
/// not move keeps its size even outside them, so a launch geometry below
/// the content minimum stays the user's until that axis's own limit moves.
/// A size inside the limits passes through untouched — a re-measure keeps
/// the size the user set — and an out-of-bounds axis moves to the nearer
/// bound.
pub(super) fn clamp_window_size(
    size: waterui_core::layout::Size,
    min: Option<waterui_core::layout::Size>,
    max: Option<waterui_core::layout::Size>,
    moved: (bool, bool),
) -> waterui_core::layout::Size {
    waterui_core::layout::Size::new(
        if moved.0 {
            clamp_axis(size.width, min.map(|s| s.width), max.map(|s| s.width))
        } else {
            size.width
        },
        if moved.1 {
            clamp_axis(size.height, min.map(|s| s.height), max.map(|s| s.height))
        } else {
            size.height
        },
    )
}

/// Every input is already validated by then: a `+∞` max component is the
/// app's explicit per-axis unbounded, passing through as the high bound and
/// leaving the axis uncapped.
fn clamp_axis(value: f32, min: Option<f32>, max: Option<f32>) -> f32 {
    let lo = min.unwrap_or(0.0);
    value.clamp(lo, max.unwrap_or(f32::INFINITY).max(lo))
}

pub(super) const fn schedule_animation_update<P: PlatformWindow, E: crate::text::TextEngine>(
    runtime: &mut RuntimeWindow<P, E>,
    animations_active: bool,
) {
    if !animations_active {
        return;
    }
    // Every animated scalar is re-sampled in the render tree's node flush; the
    // tick schedules a full frame like every other content change. It is
    // scheduled as `Animate` rather than `Refresh`: the frame continues work
    // already in flight, so it must not read as an unapplied semantic update.
    // A `Refresh` already armed by a patch or rebuild is never downgraded.
    if matches!(runtime.mode, FrameMode::Idle) {
        runtime.mode = FrameMode::Animate;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// A captured headless frame: raw pixels, the alpha convention the
#[cfg(hydrolysis_cherenkov)]
/// producing surface reports, plus dimensions.
#[non_exhaustive]
pub struct HeadlessSnapshot {
    /// Snapshot width in pixels.
    width: u32,
    /// Snapshot height in pixels.
    height: u32,
    /// Raw RGBA8 pixel data, `width * height * 4` bytes, top-left origin,
    /// in the alpha convention [`Self::output_alpha`] reports.
    rgba8: Vec<u8>,
    /// The alpha convention the producing surface presented with — the
    /// convention `rgba8` reads, not a comment's claim about it.
    output_alpha: cherenkov::OutputAlpha,
}

// The accessors are the public surface `runner` re-exports off wasm32; the
// browser runner only builds and drops a snapshot.
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_cherenkov))]
impl HeadlessSnapshot {
    /// Snapshot width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Snapshot height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Raw RGBA8 pixel data, `width * height * 4` bytes, top-left origin,
    /// in the alpha convention [`Self::output_alpha`] reports.
    #[must_use]
    pub const fn rgba8(&self) -> &[u8] {
        self.rgba8.as_slice()
    }

    /// The frame's pixels, for compositing into.
    pub const fn rgba8_mut(&mut self) -> &mut [u8] {
        self.rgba8.as_mut_slice()
    }

    /// The alpha convention the producing surface presented with — the
    /// convention `rgba8` reads, not a comment's claim about it.
    #[must_use]
    pub const fn output_alpha(&self) -> cherenkov::OutputAlpha {
        self.output_alpha
    }

    /// Takes the value apart into its fields, in declaration order.
    #[must_use]
    pub fn into_parts(self) -> (u32, u32, Vec<u8>, OutputAlpha) {
        (self.width, self.height, self.rgba8, self.output_alpha)
    }

    /// Reallocates the snapshot onto a larger `(width, height)` transparent
    /// canvas whose top-left sits at `(origin_x, origin_y)` in this snapshot's
    /// pixel coordinates (`origin_x <= 0`, `origin_y <= 0`).
    pub(crate) fn expand_canvas(&mut self, origin_x: i32, origin_y: i32, width: u32, height: u32) {
        debug_assert!(origin_x <= 0 && origin_y <= 0);
        let dst_x = usize::try_from(-origin_x).expect("canvas origin_x must be non-positive");
        let dst_y = usize::try_from(-origin_y).expect("canvas origin_y must be non-positive");
        let old_w = self.width as usize;
        let old_h = self.height as usize;
        let new_w = width as usize;
        let new_h = height as usize;
        debug_assert!(dst_x + old_w <= new_w && dst_y + old_h <= new_h);
        let mut rgba8 = vec![0_u8; new_w * new_h * 4];
        let row_bytes = old_w * 4;
        for row in 0..old_h {
            let src_start = row * row_bytes;
            let dst_start = ((dst_y + row) * new_w + dst_x) * 4;
            rgba8[dst_start..dst_start + row_bytes]
                .copy_from_slice(&self.rgba8[src_start..src_start + row_bytes]);
        }
        self.width = width;
        self.height = height;
        self.rgba8 = rgba8;
    }

    #[cfg(test)]
    pub(crate) const fn from_parts_for_test(
        width: u32,
        height: u32,
        rgba8: Vec<u8>,
        output_alpha: OutputAlpha,
    ) -> Self {
        Self {
            width,
            height,
            rgba8,
            output_alpha,
        }
    }
}

/// A captured extended dynamic range headless frame: unclamped linear Display
/// P3 `f32` RGBA pixels, headroom ceiling, alpha convention, and dimensions.
#[derive(Debug, Clone, PartialEq)]
#[cfg(hydrolysis_cherenkov)]
#[non_exhaustive]
pub struct HeadlessHdrSnapshot {
    /// Snapshot width in pixels.
    width: u32,
    /// Snapshot height in pixels.
    height: u32,
    /// Raw linear Display P3 `f32` RGBA pixel data, `width * height * 4` floats,
    /// top-left origin, in the alpha convention [`Self::output_alpha`] reports.
    rgba_f32: Vec<f32>,
    /// Capture headroom ceiling (`>= 1.0`) configured on the surface.
    headroom: f32,
    /// The alpha convention the producing surface presented with.
    output_alpha: OutputAlpha,
}

#[cfg(all(not(target_arch = "wasm32"), hydrolysis_cherenkov))]
impl HeadlessHdrSnapshot {
    /// Snapshot width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Snapshot height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Raw extended linear Display P3 `f32` RGBA pixels (`width * height * 4` floats).
    #[must_use]
    pub const fn rgba_f32(&self) -> &[f32] {
        self.rgba_f32.as_slice()
    }

    /// Mutable extended linear Display P3 `f32` RGBA pixels, for compositing into.
    pub const fn rgba_f32_mut(&mut self) -> &mut [f32] {
        self.rgba_f32.as_mut_slice()
    }

    /// Capture headroom ceiling (`>= 1.0`) configured on the surface.
    #[must_use]
    pub const fn headroom(&self) -> f32 {
        self.headroom
    }

    /// The alpha convention the producing surface presented with.
    #[must_use]
    pub const fn output_alpha(&self) -> OutputAlpha {
        self.output_alpha
    }

    /// Takes the value apart into `(width, height, rgba_f32, headroom, output_alpha)`.
    #[must_use]
    pub fn into_parts(self) -> (u32, u32, Vec<f32>, f32, OutputAlpha) {
        (
            self.width,
            self.height,
            self.rgba_f32,
            self.headroom,
            self.output_alpha,
        )
    }

    /// Reallocates the HDR snapshot onto a larger `(width, height)` transparent
    /// canvas whose top-left sits at `(origin_x, origin_y)` in this snapshot's
    /// pixel coordinates (`origin_x <= 0`, `origin_y <= 0`).
    pub(crate) fn expand_canvas(&mut self, origin_x: i32, origin_y: i32, width: u32, height: u32) {
        debug_assert!(origin_x <= 0 && origin_y <= 0);
        let dst_x = usize::try_from(-origin_x).expect("canvas origin_x must be non-positive");
        let dst_y = usize::try_from(-origin_y).expect("canvas origin_y must be non-positive");
        let old_w = self.width as usize;
        let old_h = self.height as usize;
        let new_w = width as usize;
        let new_h = height as usize;
        debug_assert!(dst_x + old_w <= new_w && dst_y + old_h <= new_h);
        let mut rgba_f32 = vec![0.0_f32; new_w * new_h * 4];
        let row_floats = old_w * 4;
        for row in 0..old_h {
            let src_start = row * row_floats;
            let dst_start = ((dst_y + row) * new_w + dst_x) * 4;
            rgba_f32[dst_start..dst_start + row_floats]
                .copy_from_slice(&self.rgba_f32[src_start..src_start + row_floats]);
        }
        self.width = width;
        self.height = height;
        self.rgba_f32 = rgba_f32;
    }

    #[cfg(test)]
    pub(crate) const fn from_parts_for_test(
        width: u32,
        height: u32,
        rgba_f32: Vec<f32>,
        headroom: f32,
        output_alpha: OutputAlpha,
    ) -> Self {
        Self {
            width,
            height,
            rgba_f32,
            headroom,
            output_alpha,
        }
    }
}

/// Captured headless pixels produced by one window render pass: SDR RGBA8 or
/// HDR extended linear Display P3 `f32` RGBA.
#[derive(Debug)]
#[cfg(hydrolysis_cherenkov)]
#[cfg_attr(
    target_arch = "wasm32",
    expect(
        dead_code,
        reason = "browser surfaces never read back headless snapshots"
    )
)]
pub(super) enum CapturedSnapshot {
    Sdr(HeadlessSnapshot),
    Hdr(HeadlessHdrSnapshot),
}

#[cfg(all(test, not(target_arch = "wasm32"), hydrolysis_cherenkov))]
impl CapturedSnapshot {
    pub(super) fn into_sdr(self) -> Option<HeadlessSnapshot> {
        match self {
            Self::Sdr(snapshot) => Some(snapshot),
            Self::Hdr(_) => None,
        }
    }
}

#[derive(Debug)]
#[cfg(hydrolysis_cherenkov)]
pub(super) struct RenderWindowResult {
    pub(super) rebuilt: bool,
    pub(super) snapshot: Option<CapturedSnapshot>,
    pub(super) profile: FrameProfile,
    /// The frame's CPU/GPU stage split under `frame-profile`.
    #[cfg(feature = "frame-profile")]
    pub(super) stages: crate::renderer::FrameStageTimes,
    /// The terminal failure that ended the window's rendering: the surface
    /// cannot render again, and the pump asked for no further frame.
    pub(super) failed: Option<crate::renderer::FrameError>,
}

/// What became of one frame a live window's pump ran.
#[derive(Debug)]
#[cfg(hydrolysis_cherenkov)]
pub(super) enum WindowFrame {
    /// The frame reached the surface.
    Presented,
    /// No frame reached the surface: the window is hidden, or a transient
    /// surface failure skipped it and the pump asked for another.
    Skipped,
    /// The surface can never render again: the pump asked for no further
    /// frame, and the runner ends the window.
    Failed(crate::renderer::FrameError),
}

// The runners that track their first presented frame — the browser page and
// the frame-transaction hosts — and the pump tests read it.
#[cfg(any(
    test,
    hydrolysis_frame_transaction,
    all(target_arch = "wasm32", feature = "web")
))]
#[cfg(hydrolysis_cherenkov)]
impl WindowFrame {
    /// Whether the frame reached the surface.
    #[must_use]
    pub(super) const fn presented(&self) -> bool {
        matches!(self, Self::Presented)
    }
}

/// Why a window's frame did not reach its surface.
#[derive(Debug)]
#[cfg(hydrolysis_cherenkov)]
pub enum FrameFailure {
    /// Transient: the frame is skipped and the pump asks for another.
    Skipped(crate::platform::SurfaceError),
    /// Terminal: the surface cannot render again, and no further frame is
    /// asked for.
    Failed(crate::renderer::FrameError),
}

#[cfg(hydrolysis_cherenkov)]
impl From<crate::platform::SurfaceError> for FrameFailure {
    fn from(error: crate::platform::SurfaceError) -> Self {
        Self::Skipped(error)
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl From<crate::platform::DeviceLostError> for FrameFailure {
    fn from(error: crate::platform::DeviceLostError) -> Self {
        Self::Failed(error.into())
    }
}

#[cfg(hydrolysis_cherenkov)]
impl From<crate::renderer::FrameError> for FrameFailure {
    /// A terminal frame error ends the surface; a render failure skips the
    /// frame and reports the surface lost, so the next frame retries — a
    /// lost device recovers there.
    fn from(error: crate::renderer::FrameError) -> Self {
        if error.is_terminal() {
            return Self::Failed(error);
        }
        tracing::error!(
            "hydrolysis renderer: engine render failed: {error:#}; the frame is skipped and the surface reports lost"
        );
        Self::Skipped(crate::platform::SurfaceError::Lost)
    }
}

/// Phase timing for one Hydrolysis frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FramePhases {
    /// Time spent draining local executor work before input dispatch.
    executor_before: Duration,
    /// Time spent dispatching pending input.
    input: Duration,
    /// Time spent advancing animations and invalidation clocks.
    animation: Duration,
    /// Time spent updating the retained scene, including refresh and re-encode work.
    rebuild: Duration,
    /// Time spent building the root `WaterUI` view value during scene rebuild.
    build_content: Duration,
    /// Time spent dispatching `WaterUI` views into Hydrolysis scene/layout state.
    scene_dispatch: Duration,
    /// Time spent finalizing layout, interaction, and accessibility state after dispatch.
    scene_finish: Duration,
    /// Time spent acquiring the target frame.
    acquire: Duration,
    /// Time spent submitting rendering work.
    render: Duration,
    /// Time spent presenting the frame.
    present: Duration,
    /// Time spent draining local executor work after rendering.
    executor_after: Duration,
}

impl FramePhases {
    /// Time spent draining local executor work before input dispatch.
    #[must_use]
    pub const fn executor_before(&self) -> Duration {
        self.executor_before
    }

    /// Sets the `executor_before`.
    pub const fn set_executor_before(&mut self, executor_before: Duration) {
        self.executor_before = executor_before;
    }

    /// Time spent dispatching pending input.
    #[must_use]
    pub const fn input(&self) -> Duration {
        self.input
    }

    /// Sets the `input`.
    pub const fn set_input(&mut self, input: Duration) {
        self.input = input;
    }

    /// Time spent advancing animations and invalidation clocks.
    #[must_use]
    pub const fn animation(&self) -> Duration {
        self.animation
    }

    /// Sets the `animation`.
    pub const fn set_animation(&mut self, animation: Duration) {
        self.animation = animation;
    }

    /// Time spent updating the retained scene, including refresh and re-encode work.
    #[must_use]
    pub const fn rebuild(&self) -> Duration {
        self.rebuild
    }

    /// Time spent building the root `WaterUI` view value during scene rebuild.
    #[must_use]
    pub const fn build_content(&self) -> Duration {
        self.build_content
    }

    /// Time spent dispatching `WaterUI` views into Hydrolysis scene/layout state.
    #[must_use]
    pub const fn scene_dispatch(&self) -> Duration {
        self.scene_dispatch
    }

    /// Time spent finalizing layout, interaction, and accessibility state after dispatch.
    #[must_use]
    pub const fn scene_finish(&self) -> Duration {
        self.scene_finish
    }

    /// Time spent acquiring the target frame.
    #[must_use]
    pub const fn acquire(&self) -> Duration {
        self.acquire
    }

    /// Time spent submitting rendering work.
    #[must_use]
    pub const fn render(&self) -> Duration {
        self.render
    }

    /// Time spent presenting the frame.
    #[must_use]
    pub const fn present(&self) -> Duration {
        self.present
    }

    /// Time spent draining local executor work after rendering.
    #[must_use]
    pub const fn executor_after(&self) -> Duration {
        self.executor_after
    }

    /// Sets the `executor_after`.
    pub const fn set_executor_after(&mut self, executor_after: Duration) {
        self.executor_after = executor_after;
    }
}

/// Counter snapshot for one Hydrolysis frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameCounters {
    /// Number of rebuild loop iterations in this frame.
    rebuild_iterations: u32,
    /// Measurement cache hits in this frame.
    measurement_cache_hits: u32,
    /// Measurement cache misses in this frame.
    measurement_cache_misses: u32,
    /// Number of compositor layers submitted for this frame.
    scene_layers: u32,
    /// Number of recorded scene segment layers submitted for this frame.
    scene_segment_layers: u32,
    /// Number of mounted `GpuView` layers submitted for this frame.
    gpu_content_layers: u32,
    /// Number of clip scopes pushed while building this frame.
    clip_layers: u32,
    /// Maximum nested clip depth while building this frame.
    max_clip_depth: u32,
    /// Number of `FilteredView` mounts submitted in this frame.
    filtered_layers: u32,
    /// Filter effects that encoded in this frame.
    applied_filter_count: u32,
    /// Filtered-subtree capture time in this frame, in microseconds: `0` —
    /// the engine captures inside the same render pass as the effect encode
    /// and reports no per-phase split.
    applied_filter_capture_us: u64,
    /// Filter effect encode time in this frame, in microseconds.
    applied_filter_effect_us: u64,
    /// Whether this frame rendered to the target.
    rendered: bool,
    /// Whether this frame captured a CPU snapshot.
    captured_snapshot: bool,
    /// Per-frame work counters for this frame (water-rs/hydrolysis#205):
    /// semantic builds, patches, layout/measure traffic, recorded content and
    /// GPU submissions — the numbers the fine-grained frame model is measured
    /// by.
    frame_work: crate::renderer::FrameWorkCounters,
}

impl FrameCounters {
    /// Number of rebuild loop iterations in this frame.
    #[must_use]
    pub const fn rebuild_iterations(&self) -> u32 {
        self.rebuild_iterations
    }

    /// Measurement cache hits in this frame.
    #[must_use]
    pub const fn measurement_cache_hits(&self) -> u32 {
        self.measurement_cache_hits
    }

    /// Measurement cache misses in this frame.
    #[must_use]
    pub const fn measurement_cache_misses(&self) -> u32 {
        self.measurement_cache_misses
    }

    /// Number of compositor layers submitted for this frame.
    #[must_use]
    pub const fn scene_layers(&self) -> u32 {
        self.scene_layers
    }

    /// Number of recorded scene segment layers submitted for this frame.
    #[must_use]
    pub const fn scene_segment_layers(&self) -> u32 {
        self.scene_segment_layers
    }

    /// Number of mounted `GpuView` layers submitted for this frame.
    #[must_use]
    pub const fn gpu_content_layers(&self) -> u32 {
        self.gpu_content_layers
    }

    /// Number of clip scopes pushed while building this frame.
    #[must_use]
    pub const fn clip_layers(&self) -> u32 {
        self.clip_layers
    }

    /// Maximum nested clip depth while building this frame.
    #[must_use]
    pub const fn max_clip_depth(&self) -> u32 {
        self.max_clip_depth
    }

    /// Number of `FilteredView` mounts submitted in this frame.
    #[must_use]
    pub const fn filtered_layers(&self) -> u32 {
        self.filtered_layers
    }

    /// Filter effects that encoded in this frame.
    #[must_use]
    pub const fn applied_filter_count(&self) -> u32 {
        self.applied_filter_count
    }

    /// Filtered-subtree capture time in this frame, in microseconds: `0` —
    /// the engine captures inside the same render pass as the effect encode
    /// and reports no per-phase split.
    #[must_use]
    pub const fn applied_filter_capture_us(&self) -> u64 {
        self.applied_filter_capture_us
    }

    /// Filter effect encode time in this frame, in microseconds.
    #[must_use]
    pub const fn applied_filter_effect_us(&self) -> u64 {
        self.applied_filter_effect_us
    }

    /// Whether this frame rendered to the target.
    #[must_use]
    pub const fn rendered(&self) -> bool {
        self.rendered
    }

    /// Whether this frame captured a CPU snapshot.
    #[must_use]
    pub const fn captured_snapshot(&self) -> bool {
        self.captured_snapshot
    }

    /// Per-frame work counters for this frame (water-rs/hydrolysis#205):
    /// semantic builds, patches, layout/measure traffic, recorded content and
    /// GPU submissions — the numbers the fine-grained frame model is measured
    /// by.
    #[must_use]
    pub const fn frame_work(&self) -> crate::renderer::FrameWorkCounters {
        self.frame_work
    }

    /// The frame-work counters, for accumulating into.
    pub const fn frame_work_mut(&mut self) -> &mut crate::renderer::FrameWorkCounters {
        &mut self.frame_work
    }
}

/// Detailed profile for one Hydrolysis frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameProfile {
    /// Total wall-clock duration for the frame pump.
    total: Duration,
    /// Phase timing breakdown.
    phases: FramePhases,
    /// Counter snapshot.
    counters: FrameCounters,
}

impl FrameProfile {
    /// Creates a `FrameProfile` from its parts.
    #[must_use]
    pub const fn new(total: Duration, phases: FramePhases, counters: FrameCounters) -> Self {
        Self {
            total,
            phases,
            counters,
        }
    }

    /// Total wall-clock duration for the frame pump.
    #[must_use]
    pub const fn total(&self) -> Duration {
        self.total
    }

    /// Phase timing breakdown.
    #[must_use]
    pub const fn phases(&self) -> FramePhases {
        self.phases
    }

    /// Sets the `phases`.
    pub const fn set_phases(&mut self, phases: FramePhases) {
        self.phases = phases;
    }

    /// Phase timing breakdown, for recording into.
    pub const fn phases_mut(&mut self) -> &mut FramePhases {
        &mut self.phases
    }

    /// Counter snapshot.
    #[must_use]
    pub const fn counters(&self) -> FrameCounters {
        self.counters
    }

    /// Counter snapshot, for accumulating into.
    pub const fn counters_mut(&mut self) -> &mut FrameCounters {
        &mut self.counters
    }
}

impl FrameProfile {
    #[cfg(hydrolysis_cherenkov)]
    pub(super) const fn with_total(mut self, total: Duration) -> Self {
        self.total = total;
        self
    }
}

/// Wakes the platform window after an input event: any content change —
/// structural rebuild, reactive patch, scroll offset, scrollbar drag — runs a
/// full refresh frame; only a no-op event falls through to a bare re-present.
pub(super) fn schedule_redraw_or_refresh<P: PlatformWindow, E: crate::text::TextEngine>(
    runtime: &mut RuntimeWindow<P, E>,
    changed: bool,
) {
    if !changed {
        return;
    }
    runtime.request_refresh();
    runtime.request_redraw();
    runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
}

/// The logical bounds of a `width` x `height` pixel surface. A platform that
/// reports a scale factor that is not finite and positive violates the host
/// contract: the report is logged and the surface is taken at scale `1`.
pub(super) fn create_bounds(width: u32, height: u32, scale_factor: f64) -> kurbo::Rect {
    let scale_factor = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        contract_violation!(
            "hydrolysis runner: invalid scale factor {scale_factor}; the surface is taken at scale 1"
        );
        1.0
    };
    kurbo::Rect::new(
        0.0,
        0.0,
        f64::from(width) / scale_factor,
        f64::from(height) / scale_factor,
    )
}

/// How the presentation path realizes a window's resolved background: whether
/// the window is transparent, the colour the surface clears to, and the
/// within-window material the root is mounted over.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct SurfaceBackground(ResolvedWindowBackground);

impl SurfaceBackground {
    /// `window`'s background as it resolves now.
    pub(super) fn of<C, T>(window: &WindowParts<C, T>, env: &Environment) -> Self {
        Self(window.resolved_background(env).snapshot())
    }

    /// Whether the window must be transparent: a colour with alpha, or a
    /// behind-window material, whatever its tint — the level's blending
    /// alone decides, so no colour scheme is consulted.
    #[cfg(hydrolysis_runtime)]
    pub(super) fn transparent(self) -> bool {
        match self.0 {
            ResolvedWindowBackground::Color(color) => color.components[3] < 1.0,
            ResolvedWindowBackground::Material(material) => {
                matches!(Blending::of(material), Blending::BehindWindow(_))
            }
        }
    }

    /// The behind-window material level asking for the compositor's blur —
    /// its measured σ resolves the platform's blur radius — or `None` for
    /// every colour and every within-window level.
    pub(super) const fn behind_level(self) -> Option<BehindWindowLevel> {
        match self.0 {
            ResolvedWindowBackground::Color(_) => None,
            ResolvedWindowBackground::Material(material) => match Blending::of(material) {
                Blending::BehindWindow(level) => Some(level),
                Blending::WithinWindow(_) => None,
            },
        }
    }

    /// The within-window material the window's root is mounted over.
    pub(super) const fn backdrop(self) -> Option<WithinWindowLevel> {
        match self.0 {
            ResolvedWindowBackground::Material(material) => match Blending::of(material) {
                Blending::WithinWindow(level) => Some(level),
                Blending::BehindWindow(_) => None,
            },
            ResolvedWindowBackground::Color(_) => None,
        }
    }

    /// The colour the surface clears to, straight alpha in encoded sRGB.
    ///
    /// - A colour is the clear colour; `Opaque` resolved it to the theme
    ///   background.
    /// - A within-window material keeps the surface opaque, cleared to the
    ///   theme background, which the material's backdrop treatment covers.
    /// - A behind-window material clears the transparent surface to the
    ///   level's [`Tint`](crate::renderer::material::Tint) in `env`'s colour
    ///   scheme under the content: clearing to the tint is compositing it
    ///   source-over onto a cleared-transparent surface, which leaves it
    ///   unchanged. The compositor then blends the window over the desktop
    ///   it blurs.
    pub(super) fn clear(self, env: &Environment) -> peniko::Color {
        let srgb = |color: WorkingColor| {
            let srgb = waterui_graphics::color::working::to_srgb(color);
            peniko::Color::new([srgb.red, srgb.green, srgb.blue, color.components[3]])
        };
        match self.0 {
            ResolvedWindowBackground::Color(color) => srgb(color),
            ResolvedWindowBackground::Material(material) => match Blending::of(material) {
                Blending::WithinWindow(_) => srgb(Color::new(Background).resolve(env).snapshot()),
                Blending::BehindWindow(level) => level
                    .tint(waterui_controls::theme::current_color_scheme(env).snapshot())
                    .srgb(),
            },
        }
    }
}

/// Realizes the window's reactive background for the frame about to be
/// flushed and painted: hands the platform whether the window must be
/// transparent — the composite alpha mode and the native window's
/// transparency follow a switch between opaque and translucent — hands the
/// renderer the within-window material the root mounts over, and returns the
/// clear colour. This is the one place the background reaches the
/// presentation path.
#[cfg(hydrolysis_cherenkov)]
pub(super) fn apply_window_background<P: PaintedWindow, E: crate::text::TextEngine>(
    runtime: &mut RuntimeWindow<P, E>,
    env: &Environment,
) -> peniko::Color {
    let background = SurfaceBackground::of(&runtime.window, env);
    let transparent = background.transparent();
    let clear_color = background.clear(env);
    runtime.platform.set_transparent(transparent);
    runtime
        .platform
        .set_background_color(transparent, clear_color);
    runtime.platform.set_blur_behind(background.behind_level());
    runtime.renderer.set_window_backdrop(background.backdrop());
    clear_color
}

#[cfg(any(hydrolysis_linux, hydrolysis_win32, all(test, hydrolysis_desktop_host)))]
pub fn window_requires_transparency<C, T>(window: &WindowParts<C, T>, env: &Environment) -> bool {
    SurfaceBackground::of(window, env).transparent()
}

#[cfg(hydrolysis_cherenkov)]
crate::engine::cfg_async_fn! {
    /// Runs one frame and reports what became of it: presented to the
    /// surface, skipped — an idle frame, or one whose surface had to be
    /// reconfigured — or failed for good, when the surface cannot render
    /// again. The frame renders through the window's presentation kind
    /// ([`PaintedFrame`]).
    ///
    /// Async on wasm32, where the engine render inside awaits the browser device.
    #[cfg(not(hydrolysis_hwui))]
    pub(super) fn render_window<P: PaintedWindow>(
        runtime: &mut RuntimeWindow<P, crate::text::ParleyEngine>,
        env: &Environment,
        drain_local_tasks: &mut dyn FnMut() -> bool,
    ) -> WindowFrame {

    // A hidden window produces no frame: nothing is encoded, submitted or
    // presented, and a redraw already in flight when it hid is stale —
    // dropped here rather than rendered.
    if runtime.hidden {
        return WindowFrame::Skipped;
    }

    let result = crate::engine::engine_await!(render_window_pumped(
        runtime,
        env,
        FrameReader::Display,
        drain_local_tasks,
        #[cfg(not(target_arch = "wasm32"))]
        PaintedFrame::render_frame,
        #[cfg(target_arch = "wasm32")]
        async |surface: &mut P::Presentation, renderer, clear_color, display_scale| {
            surface
                .render_frame(renderer, clear_color, display_scale)
                .await
        },
    ));
    // The rebuild flag and the snapshot belong to the headless harness; a live
    // window only asks whether the frame reached its surface.
    let _ = (result.rebuilt, result.snapshot);
    if let Some(error) = result.failed {
        return WindowFrame::Failed(error);
    }
    if !result.profile.counters.rendered {
        return WindowFrame::Skipped;
    }
    runtime.presented_frames += 1;
    tracing::debug!(frames = runtime.presented_frames, "frame presented");
    WindowFrame::Presented
    }
}

#[cfg(hydrolysis_gpu_painter)]
pub(super) const fn surface_error_requires_reconfigure(
    error: crate::platform::SurfaceError,
) -> bool {
    matches!(
        error,
        crate::platform::SurfaceError::Lost | crate::platform::SurfaceError::Outdated
    )
}

#[cfg(hydrolysis_gpu_painter)]
pub(super) fn acquire_surface_frame(
    surface: &mut dyn crate::platform::SurfaceProvider,
) -> Result<crate::platform::SurfaceFrame, crate::platform::SurfaceError> {
    match surface.acquire() {
        Err(error) if surface_error_requires_reconfigure(error) => {
            // Lost/outdated means the swap chain itself is invalid. Reconfigure
            // at the current physical size and retry once in this same frame so
            // live resize does not expose a stale or empty buffer.
            let (width, height) = surface.size();
            surface.resize(width, height);
            surface.acquire()
        }
        result => result,
    }
}

/// Refreshes the retained window tree in place: apply pending `Dynamic` patches,
/// re-read every reactive input, run full layout, and re-encode the scene. A
/// geometry-static frame (animation, scroll, re-present) pays only re-encode.
fn refresh_window_scene<P: PlatformWindow, E: crate::text::TextEngine>(
    runtime: &mut RuntimeWindow<P, E>,
    env: &Environment,
    phases: &mut FramePhases,
) {
    let refresh_started_at = Instant::now();
    let scale_factor = runtime.platform.scale_factor();
    let (width, height) = runtime.platform.content_size();
    let bounds = create_bounds(width, height, scale_factor);
    let transform = kurbo::Affine::scale(scale_factor);
    runtime
        .renderer
        .flush_window_tree(env, bounds, transform, kurbo::Affine::IDENTITY);
    // An in-flight press/drag must follow the re-laid-out widget, and hover must be
    // re-evaluated at the pointer so a reflow that moved a widget under the cursor
    // updates its hover chrome.
    runtime
        .renderer
        .sync_active_interactions_after_layout(runtime.pointer_position);
    phases.scene_dispatch += refresh_started_at.elapsed();
    if let Some((x, y)) = runtime.pointer_position
        && runtime.renderer.sync_pointer_hover_state(x, y, env)
    {
        // Hover changed under a static pointer (a reflow moved a widget): the change
        // is recorded in interaction state; schedule one more frame to re-encode the
        // updated chrome.
        runtime.renderer.request_redraw();
    }
}

/// Builds the retained window tree from the app's `body()`. Runs exactly once per
/// renderer lifetime — every later frame updates the retained tree instead.
fn build_window_scene<P: PlatformWindow, E: crate::text::TextEngine>(
    runtime: &mut RuntimeWindow<P, E>,
    env: &Environment,
    bounds: kurbo::Rect,
    root_transform: kurbo::Affine,
    drain_local_tasks: &mut dyn FnMut() -> bool,
    phases: &mut FramePhases,
) {
    runtime.renderer.reset_scene();
    runtime.renderer.begin_rebuild_frame();
    let build_content_started_at = Instant::now();
    let mut scene_dispatch_started_at = build_content_started_at;
    // The capture records the presentation hosts too — an open text
    // context menu or `.context_menu` presentation builds and places its
    // sub-views there, under its host cell.
    runtime.window.content().capture_tree(
        &mut runtime.renderer,
        env,
        bounds,
        root_transform,
        kurbo::Affine::IDENTITY,
        &mut || {
            phases.build_content += build_content_started_at.elapsed();
            let _ = drain_local_tasks();
            scene_dispatch_started_at = Instant::now();
        },
    );
    phases.scene_dispatch += scene_dispatch_started_at.elapsed();
    let scene_finish_started_at = Instant::now();
    runtime.renderer.finish_rebuild_frame();
    runtime
        .renderer
        .sync_active_interactions_after_layout(runtime.pointer_position);
    phases.scene_finish += scene_finish_started_at.elapsed();
}

/// One pump of the window's retained render tree: builds the tree from the app's
/// `body()` on the first pump, then either refreshes geometry-affecting state or
/// performs a visual-only re-encode.
///
/// Returns whether the tree was built this pump, the number of build passes (0 or 1,
/// kept for frame diagnostics), and the phase timing breakdown.
pub(super) fn pump_window_scene<P: PlatformWindow, E: crate::text::TextEngine>(
    runtime: &mut RuntimeWindow<P, E>,
    env: &Environment,
    drain_local_tasks: &mut dyn FnMut() -> bool,
) -> ScenePumpOutcome {
    let scale_factor = runtime.platform.scale_factor();
    let (width, height) = runtime.platform.content_size();
    let bounds = create_bounds(width, height, scale_factor);
    let root_transform = kurbo::Affine::scale(scale_factor);

    let pump_started_at = Instant::now();
    let mut phases = FramePhases::default();
    let animations_active = runtime.renderer.advance_animations();
    schedule_animation_update(runtime, animations_active);

    // Producer wakes posted since the last frame mark their owners; the
    // marks that brought this pump here then decide the work.
    runtime.renderer.drain_producer_wakes();
    // Structural marks raised since the last flush land on the root cell
    // through the owner chain and still arm the full refresh.
    if runtime.renderer.has_structure_marks() {
        runtime.request_refresh();
    }

    let mut built = false;
    match runtime.mode {
        FrameMode::Idle => {
            runtime
                .renderer
                .record_text_input_overlay(env, kurbo::Affine::IDENTITY);
        }
        FrameMode::Refresh | FrameMode::Animate if !runtime.renderer.has_render_tree() => {
            build_window_scene(
                runtime,
                env,
                bounds,
                root_transform,
                drain_local_tasks,
                &mut phases,
            );
            built = true;
            runtime.clear_frame_mode();
            // Anything the build itself flagged as needing another pass — a hover
            // change under the pointer, a renderer-side structural request raised
            // mid-build — is satisfied by refreshing the freshly built tree in the
            // same frame.
            let mut refresh_after_build = false;
            if let Some((x, y)) = runtime.pointer_position
                && runtime.renderer.sync_pointer_hover_state(x, y, env)
            {
                if runtime.renderer.has_structure_marks() {
                    refresh_after_build = true;
                } else {
                    runtime.renderer.request_redraw();
                }
            }
            if runtime.renderer.has_structure_marks() {
                refresh_after_build = true;
            }
            if refresh_after_build {
                refresh_window_scene(runtime, env, &mut phases);
            }
        }
        FrameMode::Refresh | FrameMode::Animate => {
            refresh_window_scene(runtime, env, &mut phases);
            runtime.clear_frame_mode();
        }
    }
    // Every presented frame reports its platform-view set — an Idle pump
    // re-presenting the retained layers included: the host publishes once
    // per encoded frame, and a frame whose `current` is empty reads as
    // "no views". The record is idempotent, so the build and refresh arms
    // running their own frame-end step cost nothing here.
    runtime.renderer.frame_registries();
    runtime.renderer.record_platform_views();
    if runtime.renderer.has_structure_marks() {
        // A structural mark raised mid-flush — an effect needs another frame.
        runtime.request_refresh();
        runtime.request_redraw();
        runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
    } else if (runtime.renderer.animations_active()
        || runtime
            .renderer
            .scene_frames_requested(crate::animation::PerpetualAnimation::Counts)
        || runtime.renderer.has_due_scene_frames())
        && !runtime.mode.is_pending()
    {
        schedule_animation_update(runtime, true);
        runtime.request_redraw();
        runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
    }
    phases.rebuild = pump_started_at.elapsed();
    ScenePumpOutcome { built, phases }
}

#[cfg(all(target_arch = "wasm32", feature = "web"))]
struct WebInitialSceneBuild<'a, P: PlatformWindow> {
    runtime: &'a mut RuntimeWindow<P, crate::text::ParleyEngine>,
    env: &'a Environment,
    bounds: kurbo::Rect,
    root_transform: kurbo::Affine,
    drain_local_tasks: &'a mut dyn FnMut() -> bool,
    phases: FramePhases,
    staged: Option<crate::renderer::InitialWindowTree<crate::text::ParleyEngine>>,
}

#[cfg(all(target_arch = "wasm32", feature = "web"))]
#[inline(never)]
fn web_initial_stage_build<P: PlatformWindow>(state: &mut WebInitialSceneBuild<'_, P>) {
    state.runtime.renderer.reset_scene();
    state.runtime.renderer.begin_rebuild_frame();
    let build_content_started_at = Instant::now();
    let mut scene_dispatch_started_at = build_content_started_at;
    let staged = state.runtime.window.content().build_initial_tree(
        &mut state.runtime.renderer,
        state.env,
        state.bounds,
        state.root_transform,
        kurbo::Affine::IDENTITY,
        &mut || {
            state.phases.build_content += build_content_started_at.elapsed();
            let _ = (state.drain_local_tasks)();
            scene_dispatch_started_at = Instant::now();
        },
    );
    state.phases.scene_dispatch += scene_dispatch_started_at.elapsed();
    state.staged = Some(staged);
}

#[cfg(all(target_arch = "wasm32", feature = "web"))]
#[inline(never)]
fn web_initial_stage_layout<P: PlatformWindow>(state: &mut WebInitialSceneBuild<'_, P>) {
    let layout_started_at = Instant::now();
    let staged = state
        .staged
        .as_mut()
        .expect("hydrolysis web runner: initial tree must be built before layout");
    state
        .runtime
        .renderer
        .layout_initial_window_tree(staged, state.env);
    state.phases.scene_dispatch += layout_started_at.elapsed();
}

#[cfg(all(target_arch = "wasm32", feature = "web"))]
#[inline(never)]
fn web_initial_stage_flush<P: PlatformWindow>(state: &mut WebInitialSceneBuild<'_, P>) {
    let flush_started_at = Instant::now();
    let staged = state
        .staged
        .take()
        .expect("hydrolysis web runner: initial tree must be laid out before flush");
    state
        .runtime
        .renderer
        .flush_initial_window_tree(staged, state.env);
    state.phases.scene_dispatch += flush_started_at.elapsed();
    let scene_finish_started_at = Instant::now();
    state.runtime.renderer.finish_rebuild_frame();
    state
        .runtime
        .renderer
        .sync_active_interactions_after_layout(state.runtime.pointer_position);
    state.phases.scene_finish += scene_finish_started_at.elapsed();
}

/// Runs the one-time initial window scene build on the browser runner across
/// three separate macrotasks (`build`, `layout`, `flush`) so cold WASM
/// compilation, initial text shaping/layout, and scene recording stay well
/// under the browser's 50 ms long-task threshold.
#[cfg(all(target_arch = "wasm32", feature = "web"))]
#[expect(
    clippy::future_not_send,
    reason = "the future runs on the browser main thread via spawn_local; wasm32 is single-threaded so !Send state never crosses a thread"
)]
async fn pump_initial_window_scene_web<P: PlatformWindow>(
    runtime: &mut RuntimeWindow<P, crate::text::ParleyEngine>,
    env: &Environment,
    drain_local_tasks: &mut dyn FnMut() -> bool,
) -> ScenePumpOutcome {
    let scale_factor = runtime.platform.scale_factor();
    let (width, height) = runtime.platform.content_size();
    let bounds = create_bounds(width, height, scale_factor);
    let root_transform = kurbo::Affine::scale(scale_factor);

    let pump_started_at = Instant::now();
    let animations_active = runtime.renderer.advance_animations();
    schedule_animation_update(runtime, animations_active);
    runtime.renderer.drain_producer_wakes();
    if runtime.renderer.has_structure_marks() {
        runtime.request_refresh();
    }

    let mut state = WebInitialSceneBuild {
        runtime,
        env,
        bounds,
        root_transform,
        drain_local_tasks,
        phases: FramePhases::default(),
        staged: None,
    };
    let stages: [fn(&mut WebInitialSceneBuild<'_, P>); 3] = [
        web_initial_stage_build,
        web_initial_stage_layout,
        web_initial_stage_flush,
    ];
    for stage in stages {
        stage(&mut state);
        crate::runner::yield_browser_macrotask().await;
    }

    let mut phases = state.phases;
    let runtime = state.runtime;
    runtime.clear_frame_mode();
    let mut refresh_after_build = false;
    if let Some((x, y)) = runtime.pointer_position
        && runtime.renderer.sync_pointer_hover_state(x, y, env)
    {
        if runtime.renderer.has_structure_marks() {
            refresh_after_build = true;
        } else {
            runtime.renderer.request_redraw();
        }
    }
    if runtime.renderer.has_structure_marks() {
        refresh_after_build = true;
    }
    if refresh_after_build {
        refresh_window_scene(runtime, env, &mut phases);
    }
    runtime.renderer.frame_registries();
    runtime.renderer.record_platform_views();
    if runtime.renderer.has_structure_marks() {
        runtime.request_refresh();
        runtime.request_redraw();
        runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
    } else if (runtime.renderer.animations_active()
        || runtime
            .renderer
            .scene_frames_requested(crate::animation::PerpetualAnimation::Counts)
        || runtime.renderer.has_due_scene_frames())
        && !runtime.mode.is_pending()
    {
        schedule_animation_update(runtime, true);
        runtime.request_redraw();
        runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
    }
    phases.rebuild = pump_started_at.elapsed();
    ScenePumpOutcome {
        built: true,
        phases,
    }
}

/// What one scene pump did: whether the retained tree was built for the first
/// time. An idle pump leaves it false.
pub(super) struct ScenePumpOutcome {
    #[cfg_attr(hydrolysis_hwui, expect(dead_code))]
    pub(super) built: bool,
    #[cfg_attr(hydrolysis_hwui, expect(dead_code))]
    pub(super) phases: FramePhases,
}

#[cfg(any(test, all(not(target_arch = "wasm32"), hydrolysis_desktop_host)))]
pub(super) fn pump_window_semantics<P: PlatformWindow, E: crate::text::TextEngine>(
    runtime: &mut RuntimeWindow<P, E>,
    env: &Environment,
) -> bool {
    // The declaration's reactive inputs — `title`, `frame`, `state`,
    // `level`, `attention`, `style`, `background`, and `resize_increments`,
    // `min_size`/`max_size` when present — are subscribed once on the
    // `RuntimeWindow` for its lifetime; the pump only consumes the values.
    runtime.platform.apply_properties(&runtime.window);
    #[cfg(all(hydrolysis_desktop_host, feature = "accessibility"))]
    runtime
        .renderer
        .set_accessibility_root_label(runtime.window.title().snapshot().as_str());

    if runtime.renderer.has_structure_marks() {
        runtime.request_refresh();
    }
    let work_pending = runtime.mode.is_pending()
        || runtime.renderer.has_patch_request()
        || runtime.renderer.take_redraw_request();
    if !work_pending {
        return false;
    }
    // Semantic mode has no GPU present, but content changes still move the
    // accessibility tree, which the render tree emits during `flush`. Re-flush
    // the retained tree — patch, layout, and re-encode, the same full pass as a
    // rendered frame — so semantics stay in sync; if no tree exists yet, the
    // pump below builds it first.
    if runtime.renderer.has_render_tree() {
        let scale_factor = runtime.platform.scale_factor();
        let (width, height) = runtime.platform.content_size();
        let bounds = create_bounds(width, height, scale_factor);
        let transform = kurbo::Affine::scale(scale_factor);
        let flushed =
            runtime
                .renderer
                .flush_window_tree(env, bounds, transform, kurbo::Affine::IDENTITY);
        if !flushed {
            contract_violation!(
                "hydrolysis runner: retained render tree vanished during semantics pump; the pump publishes nothing"
            );
            runtime.clear_frame_mode();
            return false;
        }
        apply_window_size_limits(runtime, env);
        runtime.clear_frame_mode();
        return true;
    }

    let rebuilt = pump_window_scene(runtime, env, &mut || false).built;
    apply_window_size_limits(runtime, env);
    sync_platform_input(runtime);
    if runtime.renderer.take_redraw_request() {
        runtime.request_redraw();
        runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
    }
    rebuilt
}

#[cfg(hydrolysis_cherenkov)]
pub struct SurfaceRenderResult {
    presented: bool,
    acquire: Duration,
    render: Duration,
    present: Duration,
    snapshot: Option<CapturedSnapshot>,
}

#[cfg(hydrolysis_cherenkov)]
impl SurfaceRenderResult {
    #[cfg(any(hydrolysis_software_surface, hydrolysis_android_cherenkov))]
    pub(crate) const fn window_presented(
        acquire: Duration,
        render: Duration,
        present: Duration,
    ) -> Self {
        Self {
            presented: true,
            acquire,
            render,
            present,
            snapshot: None,
        }
    }
}

/// How a window's presentation kind renders one frame and gets it to the
/// display. Host-acquired surfaces ([`SurfaceProvider`]) acquire, copy the
/// engine output in and present; the Apple engine-presented windows and the browser
/// page's engine targets present inside `Engine::render`, so they have no
/// acquire, copy or present to call.
///
/// [`SurfaceProvider`]: crate::platform::SurfaceProvider
#[cfg(hydrolysis_cherenkov)]
pub trait PaintedFrame {
    /// Renders and presents one frame into the surface, reporting the
    /// stage durations, or why the frame was skipped or the surface can
    /// never render again.
    #[cfg(all(not(target_arch = "wasm32"), not(hydrolysis_hwui)))]
    fn render_frame(
        &mut self,
        renderer: &mut HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
    ) -> Result<SurfaceRenderResult, FrameFailure>;

    /// [`PaintedFrame::render_frame`], async on wasm32 where the browser
    /// device renders inside an await.
    #[cfg(target_arch = "wasm32")]
    fn render_frame(
        &mut self,
        renderer: &mut HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
    ) -> impl Future<Output = Result<SurfaceRenderResult, FrameFailure>>;
}

/// Every host-acquired surface renders through [`render_host_acquired_frame`];
/// a live window reads no snapshot.
#[cfg(hydrolysis_gpu_painter)]
impl<S: crate::platform::SurfaceProvider> PaintedFrame for S {
    #[cfg(all(not(target_arch = "wasm32"), not(hydrolysis_hwui)))]
    fn render_frame(
        &mut self,
        renderer: &mut HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
    ) -> Result<SurfaceRenderResult, FrameFailure> {
        render_host_acquired_frame(renderer, self, clear_color, display_scale, false)
    }

    #[cfg(target_arch = "wasm32")]
    #[allow(
        clippy::future_not_send,
        reason = "wasm32 is single-threaded; the engine's Rc handles never cross a thread"
    )]
    async fn render_frame(
        &mut self,
        renderer: &mut HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
    ) -> Result<SurfaceRenderResult, FrameFailure> {
        render_host_acquired_frame(renderer, self, clear_color, display_scale, false).await
    }
}

#[cfg(hydrolysis_gpu_painter)]
crate::engine::cfg_async_fn! {
    /// The host-acquired frame: the engine renders the scene into its
    /// retained texture, then the frame is acquired, the engine output
    /// copied in, and the frame presented. `capture_snapshot` asks for a
    /// GPU readback of the acquired frame — headless targets only; a live
    /// window passes `false`.
    ///
    /// Async on wasm32, where the engine render inside awaits the browser
    /// device.
    pub fn render_host_acquired_frame {
        renderer: &mut HydrolysisRenderer<crate::text::ParleyEngine>,
        surface: &mut dyn crate::platform::SurfaceProvider,
        clear_color: peniko::Color,
        display_scale: f64,
        capture_snapshot: bool,
    } {
        renderer: &mut HydrolysisRenderer<crate::text::ParleyEngine>,
        surface: &mut dyn crate::platform::SurfaceProvider,
        clear_color: peniko::Color,
        display_scale: f64,
        capture_snapshot: bool,
    } -> Result<SurfaceRenderResult, FrameFailure> {
    // Restore a lost device generation before any handle is read: the
    // recovered device, its fresh context id and the reconfigured
    // swapchain are what the frame below renders on. An unrecoverable
    // device is the surface's terminal failure.
    surface.ensure_live()?;
    let (width, height) = surface.size();
    let format = surface.format();
    #[cfg(feature = "frame-profile")]
    let context_id = surface.device_loss().gpu_context().context_id;
    let headroom = surface.display_headroom();
    // The engine renders into its own retained output before the swapchain
    // image is acquired: the render awaits the GPU device on wasm32, and a
    // browser expires a canvas texture when the task that acquired it ends,
    // so the image must be acquired, filled and presented without an await
    // in between.
    let render_started_at = Instant::now();
    let engine_frame = crate::engine::engine_await!(renderer.render_texture_frame(
        crate::renderer::FrameRenderTarget::new(
            surface.generation(),
            display_scale,
            (width, height),
            crate::renderer::working_color(clear_color),
        ),
        format,
        headroom,
    ))?;
    surface.set_content_range(engine_frame.content_range);
    let output_alpha = surface.output_alpha();
    let engine_render = render_started_at.elapsed();
    let acquire_started_at = Instant::now();
    let frame = acquire_surface_frame(surface)?;
    let acquire = acquire_started_at.elapsed();
    let copy_started_at = Instant::now();
    renderer.present_engine_frame(
        engine_frame,
        surface.device(),
        surface.queue(),
        frame.texture(),
        surface.output_color(),
        output_alpha,
    );
    let render = engine_render + copy_started_at.elapsed();
    #[cfg(feature = "frame-profile")]
    {
        // The timestamp resolve blocks until the frame's submits finish — the
        // headless frame's "present wait", kept separate from the CPU submit
        // time `render` measures.
        renderer.finish_gpu_frame_profile(context_id, surface.device(), surface.queue());
    }
    #[cfg(not(target_arch = "wasm32"))]
    let snapshot = {
        #[cfg(feature = "frame-profile")]
        let readback_started_at = Instant::now();
        let snapshot = if capture_snapshot {
            renderer.frame_work_counters_mut().gpu_submissions += 1;
            readback_host_snapshot(
                &*surface,
                frame.texture(),
                width,
                height,
                format,
                headroom,
                output_alpha,
            )?
        } else {
            None
        };
        #[cfg(feature = "frame-profile")]
        {
            renderer.frame_stage_times.set_readback(renderer.frame_stage_times.readback() + readback_started_at.elapsed());
        }
        snapshot
    };
    #[cfg(target_arch = "wasm32")]
    let snapshot = {
        if capture_snapshot {
            contract_violation!(
                "browser surfaces cannot be synchronously read back for a headless snapshot; the frame carries no snapshot"
            );
        }
        None
    };
    let present_started_at = Instant::now();
    surface.present(frame);
    let present = present_started_at.elapsed();
    // The submitted frame credits this device generation as productive —
    // the recovery budget clears its loss streak once the queue reports
    // the submission done.
    surface.device_loss().note_frame_presented();
    Ok(SurfaceRenderResult {
        presented: true,
        acquire,
        render,
        present,
        snapshot,
    })
    }
}

/// Reads back a presented offscreen texture into an SDR RGBA8 or HDR linear
/// Display P3 `f32` snapshot according to `format`.
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_gpu_painter))]
fn readback_host_snapshot(
    surface: &dyn SurfaceProvider,
    texture: &Texture,
    width: u32,
    height: u32,
    format: TextureFormat,
    headroom: f32,
    output_alpha: OutputAlpha,
) -> Result<Option<CapturedSnapshot>, FrameFailure> {
    let readback = if format == TextureFormat::Rgba16Float {
        readback_surface_texture_rgba16f(surface, texture, width, height).map(|rgba_f32| {
            CapturedSnapshot::Hdr(HeadlessHdrSnapshot {
                width,
                height,
                rgba_f32,
                headroom,
                output_alpha,
            })
        })
    } else {
        readback_surface_texture_rgba8(surface, texture, width, height).map(|rgba8| {
            CapturedSnapshot::Sdr(HeadlessSnapshot {
                width,
                height,
                rgba8,
                output_alpha,
            })
        })
    };
    match readback {
        Ok(captured) => Ok(Some(captured)),
        // The device died under the frame: its texture holds no rendered
        // pixels. The frame is skipped, unpresented, like every frame a lost
        // device ends, so the next one recovers the device under the recovery
        // budget and captures again.
        Err(ReadbackError::DeviceLost(error)) => {
            tracing::error!(
                "hydrolysis headless snapshot readback failed: {:#}; the frame is skipped",
                Error::from(error)
            );
            Err(FrameFailure::Skipped(SurfaceError::Lost))
        }
        Err(error) => {
            tracing::error!(
                "hydrolysis headless snapshot readback failed: {:#}; the frame carries no snapshot",
                Error::from(error)
            );
            Ok(None)
        }
    }
}

/// The frame of an engine-presented Apple window: `Engine::render` is the
/// whole presentation — the engine acquires the drawable and presents inside
/// it, so there is no host acquire, copy or present. `acquire` and `present`
/// report zero because no such calls run; the drawable wait and the layer
/// presents are inside `render`. No snapshot can be asked of this kind: the
/// capture path is bound on [`SurfaceProvider`], which it does not
/// implement.
///
/// [`SurfaceProvider`]: crate::platform::SurfaceProvider
#[cfg(hydrolysis_apple_engine_window)]
#[cfg(hydrolysis_gpu_painter)]
pub(super) fn render_engine_presented_frame<S: crate::platform::EnginePresented>(
    surface: &mut S,
    renderer: &mut HydrolysisRenderer<crate::text::ParleyEngine>,
    clear_color: peniko::Color,
    display_scale: f64,
) -> Result<SurfaceRenderResult, FrameFailure> {
    let render_started_at = Instant::now();
    // Restore a lost device generation before the render target is
    // built: the engine window is rebuilt on the new context id.
    surface.ensure_live()?;
    let (target, engine_target) =
        surface.render_targets(display_scale, crate::renderer::working_color(clear_color));
    renderer.render_window_frame(&target, engine_target)?;
    surface.device_loss().note_frame_presented();
    Ok(SurfaceRenderResult {
        presented: true,
        acquire: Duration::ZERO,
        render: render_started_at.elapsed(),
        present: Duration::ZERO,
        snapshot: None,
    })
}

#[cfg(hydrolysis_software_surface)]
impl<D, W> PaintedFrame for crate::platform::SoftwareWindowSurface<D, W>
where
    D: raw_window_handle::HasDisplayHandle,
    W: raw_window_handle::HasWindowHandle,
{
    fn render_frame(
        &mut self,
        renderer: &mut HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
    ) -> Result<SurfaceRenderResult, FrameFailure> {
        self.present_frame(renderer, clear_color, display_scale, || {})
    }
}

/// The browser page's frame: `Engine::render` is the whole presentation —
/// the engine presents its canvases and places the page's hosted elements
/// inside it, so there is no host acquire, copy or present, and `acquire`
/// and `present` report zero. No snapshot can be asked of this kind: a
/// browser surface is never read back.
#[cfg(all(target_arch = "wasm32", feature = "web"))]
impl PaintedFrame for crate::platform::BrowserSurface {
    #[allow(
        clippy::future_not_send,
        reason = "wasm32 is single-threaded; the engine's Rc handles never cross a thread"
    )]
    async fn render_frame(
        &mut self,
        renderer: &mut HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
    ) -> Result<SurfaceRenderResult, FrameFailure> {
        let render_started_at = Instant::now();
        // Restore a lost device generation before the render target is
        // built; a still-dead one reports the surface lost so the pump
        // reschedules and the next frame retries under the loss budget,
        // and an exhausted budget is the surface's terminal failure.
        if !self.ensure_live().await? {
            return Err(crate::platform::SurfaceError::Lost.into());
        }
        let (target, root, primary_canvas, color_space, window_slot) =
            self.render_targets(display_scale, crate::renderer::working_color(clear_color));
        // Box the DOM frame future behind a trait object so `wasm-opt` cannot
        // merge `render_dom_frame` and `BrowserRunner::frame` into one giant
        // state-machine function that stalls cold V8 Liftoff compilation.
        let render_fut: std::pin::Pin<
            Box<dyn Future<Output = Result<(), crate::renderer::FrameError>> + '_>,
        > = Box::pin(renderer.render_dom_frame(
            &target,
            root,
            primary_canvas,
            color_space,
            window_slot,
        ));
        render_fut.await?;
        self.device_loss().note_frame_presented();
        Ok(SurfaceRenderResult {
            presented: true,
            acquire: Duration::ZERO,
            render: render_started_at.elapsed(),
            present: Duration::ZERO,
            snapshot: None,
        })
    }
}

/// Who reads the pixels of a frame the window pump renders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    target_arch = "wasm32",
    expect(
        dead_code,
        reason = "the browser has no headless runtime, so only `Display` frames exist there"
    )
)]
#[cfg(hydrolysis_cherenkov)]
pub(super) enum FrameReader {
    /// A live window: the display reads the presented surface.
    #[cfg(not(hydrolysis_hwui))]
    Display,
    /// A headless capture: the harness reads the surface back as a snapshot.
    Snapshot,
    /// A headless pump nobody reads. The frame still pumps the scene, ticks
    /// embedded `GpuSurface` views and composites, but rasterizes no scene
    /// layers: on a software rasterizer each of those submissions is a full
    /// device-bound frame, and no consumer could observe its pixels.
    Nobody,
}

#[cfg(hydrolysis_cherenkov)]
impl FrameReader {
    /// The reader of a headless frame: the snapshot when the pump captures
    /// one, nobody otherwise.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) const fn headless(capture_snapshot: bool) -> Self {
        if capture_snapshot {
            Self::Snapshot
        } else {
            Self::Nobody
        }
    }

    const fn captures(self) -> bool {
        matches!(self, Self::Snapshot)
    }
}

/// A presentation whose frame can be read back: a host-acquired GPU
/// surface ([`SurfaceProvider`](crate::platform::SurfaceProvider)), the CPU
/// painter's framebuffer, or the headless window's selected one of the two.
/// An engine-presented window has no frame to read, so a snapshot of one
/// does not compile.
#[cfg(not(target_arch = "wasm32"))]
#[cfg(hydrolysis_cherenkov)]
pub trait CapturedFrame {
    /// Renders one frame and, with `capture`, reads it back as a snapshot,
    /// or reports why the frame was skipped or the surface can never render
    /// again.
    fn render_captured(
        &mut self,
        renderer: &mut HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
        capture: bool,
    ) -> Result<SurfaceRenderResult, FrameFailure>;
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(hydrolysis_gpu_painter)]
impl<S: crate::platform::SurfaceProvider> CapturedFrame for S {
    fn render_captured(
        &mut self,
        renderer: &mut HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
        capture: bool,
    ) -> Result<SurfaceRenderResult, FrameFailure> {
        render_host_acquired_frame(renderer, self, clear_color, display_scale, capture)
    }
}

/// The CPU painter's frame: the renderer commits and renders into its
/// framebuffer surface on the target's engine, and a capture reads the
/// presentation pass's sRGB bytes in straight alpha, the convention the
/// GPU offscreen texture presents with. There is no acquire or present:
/// the framebuffer is the frame.
#[cfg(hydrolysis_cpu_painter)]
impl CapturedFrame for crate::platform::RasterOffscreen {
    fn render_captured(
        &mut self,
        renderer: &mut HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
        capture: bool,
    ) -> Result<SurfaceRenderResult, FrameFailure> {
        let (width, height) = crate::platform::OffscreenTarget::size(self);
        let render_started_at = Instant::now();
        let geometry = FrameGeometry {
            display_scale,
            width,
            height,
            base_color: working_color(clear_color),
        };
        let capture_alpha = capture.then_some(OutputAlpha::Straight);
        // A surface the engine cannot create ends the window; a failed
        // render or readback skips the frame and the next one retries.
        let snapshot = match self.color_format() {
            HeadlessColorFormat::SdrSrgb => renderer
                .render_raster_frame(&self.state, geometry, capture_alpha)?
                .map(|rgba8| {
                    CapturedSnapshot::Sdr(HeadlessSnapshot {
                        width,
                        height,
                        rgba8,
                        output_alpha: OutputAlpha::Straight,
                    })
                }),
            HeadlessColorFormat::SdrDisplayP3 => renderer
                .render_raster_frame_display_p3(&self.state, geometry, capture_alpha)?
                .map(|rgba8| {
                    CapturedSnapshot::Sdr(HeadlessSnapshot {
                        width,
                        height,
                        rgba8,
                        output_alpha: OutputAlpha::Straight,
                    })
                }),
            HeadlessColorFormat::HdrLinearDisplayP3 => renderer
                .render_raster_frame_hdr(
                    &self.state,
                    geometry,
                    DEFAULT_HDR_CAPTURE_HEADROOM,
                    capture_alpha,
                )?
                .map(|rgba_f32| {
                    CapturedSnapshot::Hdr(HeadlessHdrSnapshot {
                        width,
                        height,
                        rgba_f32,
                        headroom: DEFAULT_HDR_CAPTURE_HEADROOM,
                        output_alpha: OutputAlpha::Straight,
                    })
                }),
        };
        Ok(SurfaceRenderResult {
            presented: true,
            acquire: Duration::ZERO,
            render: render_started_at.elapsed(),
            present: Duration::ZERO,
            snapshot,
        })
    }
}

/// The CPU framebuffer as a window presentation: nothing reads a live
/// frame of it, so the frame is rendered without a capture.
#[cfg(hydrolysis_cpu_painter)]
impl PaintedFrame for crate::platform::RasterOffscreen {
    fn render_frame(
        &mut self,
        renderer: &mut HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
    ) -> Result<SurfaceRenderResult, FrameFailure> {
        self.render_captured(renderer, clear_color, display_scale, false)
    }
}

/// Runs one frame of a window whose frame can be read back for `reader`: a
/// [`FrameReader::Snapshot`] reads the frame back ([`CapturedFrame`]).
#[cfg(not(target_arch = "wasm32"))]
#[cfg(hydrolysis_cherenkov)]
pub(super) fn render_window_with_capture<P>(
    runtime: &mut RuntimeWindow<P, crate::text::ParleyEngine>,
    env: &Environment,
    reader: FrameReader,
    drain_local_tasks: &mut dyn FnMut() -> bool,
) -> RenderWindowResult
where
    P: PaintedWindow<Presentation: CapturedFrame>,
{
    render_window_pumped(
        runtime,
        env,
        reader,
        drain_local_tasks,
        |surface: &mut P::Presentation, renderer, clear_color, display_scale| {
            surface.render_captured(renderer, clear_color, display_scale, reader.captures())
        },
    )
}

#[cfg(hydrolysis_cherenkov)]
crate::engine::cfg_async_fn! {
    /// The frame pump [`render_window`] and [`render_window_with_capture`]
    /// share: `render_frame` renders the frame through the window's surface,
    /// and `reader` says who reads its pixels.
    ///
    /// Async on wasm32, where the surface render inside awaits the browser
    /// device.
    // the pump renders, encodes and delivers in one pass; the sequence is the feature
    #[allow(clippy::too_many_lines)]
    fn render_window_pumped<P: PaintedWindow> {
        runtime: &mut RuntimeWindow<P, crate::text::ParleyEngine>,
        env: &Environment,
        reader: FrameReader,
        drain_local_tasks: &mut dyn FnMut() -> bool,
        render_frame: impl FnOnce(
            &mut P::Presentation,
            &mut HydrolysisRenderer<crate::text::ParleyEngine>,
            peniko::Color,
            f64,
        ) -> Result<SurfaceRenderResult, FrameFailure>,
    } {
        runtime: &mut RuntimeWindow<P, crate::text::ParleyEngine>,
        env: &Environment,
        reader: FrameReader,
        drain_local_tasks: &mut dyn FnMut() -> bool,
        render_frame: impl AsyncFnOnce(
            &mut P::Presentation,
            &mut HydrolysisRenderer<crate::text::ParleyEngine>,
            peniko::Color,
            f64,
        ) -> Result<SurfaceRenderResult, FrameFailure>,
    } -> RenderWindowResult {
    let capture_snapshot = reader.captures();
    #[cfg(hydrolysis_inspector)]
    if super::inspector::frames_active(env) {
        runtime.renderer.begin_layout_cost_capture();
    } else {
        runtime.renderer.clear_layout_cost_capture();
    }
    runtime.platform.apply_properties(&runtime.window);
    #[cfg(all(hydrolysis_desktop_host, feature = "accessibility"))]
    runtime
        .renderer
        .set_accessibility_root_label(runtime.window.title().snapshot().as_str());
    let mut snapshot = None;
    let mut rebuilt = false;
    let profile;
    #[cfg(feature = "frame-profile")]
    let stages: crate::renderer::FrameStageTimes;
    // What the inspector is told about this frame, captured before the pump:
    // the scheduled mode is cleared while the scene is pumped, and the elapsed
    // total has to start before any of it runs. Neither is measured without
    // the inspector endpoint.
    #[cfg(hydrolysis_inspector)]
    let frame_mode = runtime.mode;
    #[cfg(hydrolysis_inspector)]
    let frame_pump_started_at = Instant::now();
    {
        let diagnostics_enabled = runtime.render_diagnostics.enabled();
        let frame_started_at = diagnostics_enabled.then(Instant::now);
        // The background applies before the pump: the flush mounts the
        // root over a within-window material backdrop.
        let clear_color = apply_window_background(runtime, env);
        #[cfg(all(target_arch = "wasm32", feature = "web"))]
        let pump_outcome = if !runtime.renderer.has_render_tree()
            && matches!(runtime.mode, FrameMode::Refresh | FrameMode::Animate)
        {
            // Keep the one-time initial scene build behind a `dyn Future`
            // boundary so `wasm-opt` does not merge startup stages into the
            // steady-state frame poll state machine.
            let initial_fut: std::pin::Pin<Box<dyn Future<Output = ScenePumpOutcome> + '_>> =
                Box::pin(pump_initial_window_scene_web(
                    runtime,
                    env,
                    drain_local_tasks,
                ));
            initial_fut.await
        } else {
            pump_window_scene(runtime, env, drain_local_tasks)
        };
        #[cfg(not(all(target_arch = "wasm32", feature = "web")))]
        let pump_outcome = pump_window_scene(runtime, env, drain_local_tasks);
        let rebuild_phases = pump_outcome.phases;
        rebuilt |= pump_outcome.built;
        apply_window_size_limits(runtime, env);

        let render_result = {
            let scale_factor = runtime.platform.scale_factor();
            crate::engine::engine_await!(render_frame(
                runtime.platform.surface(),
                &mut runtime.renderer,
                clear_color,
                scale_factor,
            ))
        };

        let rendered = match render_result {
            Ok(rendered) => rendered,
            Err(failure) => {
                // A skipped frame asks for another; a terminal failure asks
                // for nothing — the surface cannot render again, and a
                // redraw would only fail the same way, forever.
                let failed = match failure {
                    FrameFailure::Skipped(error) => {
                        if error == crate::platform::SurfaceError::Validation {
                            tracing::error!(
                                "hydrolysis surface acquisition failed validation; the frame is skipped"
                            );
                        }
                        runtime.request_refresh();
                        runtime.request_redraw();
                        runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
                        None
                    }
                    FrameFailure::Failed(error) => Some(error),
                };
                #[cfg(hydrolysis_inspector)]
                runtime.renderer.clear_layout_cost_capture();
                let (measurement_cache_hits, measurement_cache_misses) =
                    runtime.renderer.take_measurement_cache_stats();
                let mount_stats = runtime.renderer.mount_stats();
                let (applied_filter_count, applied_filter_capture_us, applied_filter_effect_us) =
                    runtime.renderer.applied_filter_stats();
                return RenderWindowResult {
                    rebuilt,
                    snapshot,
                    failed,
                    #[cfg(feature = "frame-profile")]
                    stages: runtime.renderer.take_frame_stage_times(),
                    profile: FrameProfile {
                        phases: FramePhases {
                            rebuild: rebuild_phases.rebuild,
                            build_content: rebuild_phases.build_content,
                            scene_dispatch: rebuild_phases.scene_dispatch,
                            scene_finish: rebuild_phases.scene_finish,
                            ..FramePhases::default()
                        },
                        counters: FrameCounters {
                            rebuild_iterations: u32::from(pump_outcome.built),
                            measurement_cache_hits,
                            measurement_cache_misses,
                            scene_layers: mount_stats.scene_layers,
                            scene_segment_layers: mount_stats.scene_segments,
                            gpu_content_layers: mount_stats.gpu_content,
                            filtered_layers: mount_stats.filtered,
                            clip_layers: mount_stats.clip_layers,
                            max_clip_depth: mount_stats.max_clip_depth,
                            applied_filter_count,
                            applied_filter_capture_us,
                            applied_filter_effect_us,
                            rendered: false,
                            captured_snapshot: false,
                            frame_work: runtime.renderer.take_frame_work_counters(),
                        },
                        ..FrameProfile::default()
                    },
                };
            }
        };
        if P::SAMPLES_TOP_EDGE {
            let (width, _) = runtime.platform.content_size();
            let width = f64::from(width) / runtime.platform.scale_factor();
            let color = runtime
                .renderer
                .top_edge_color(width, crate::renderer::working_color(clear_color));
            runtime.platform.set_top_edge_color(color);
        }
        let acquire_duration = rendered.acquire;
        let render_duration = rendered.render;
        let present_duration = rendered.present;
        snapshot = rendered.snapshot;
        #[cfg(feature = "frame-profile")]
        {
            stages = runtime.renderer.take_frame_stage_times();
        }
        let (measurement_cache_hits, measurement_cache_misses) =
            runtime.renderer.take_measurement_cache_stats();
        let mount_stats = runtime.renderer.mount_stats();
        let (applied_filter_count, applied_filter_capture_us, applied_filter_effect_us) =
            runtime.renderer.applied_filter_stats();
        profile = FrameProfile {
            phases: FramePhases {
                rebuild: rebuild_phases.rebuild,
                build_content: rebuild_phases.build_content,
                scene_dispatch: rebuild_phases.scene_dispatch,
                scene_finish: rebuild_phases.scene_finish,
                acquire: acquire_duration,
                render: render_duration,
                present: present_duration,
                ..FramePhases::default()
            },
            counters: FrameCounters {
                rebuild_iterations: u32::from(pump_outcome.built),
                measurement_cache_hits,
                measurement_cache_misses,
                scene_layers: mount_stats.scene_layers,
                scene_segment_layers: mount_stats.scene_segments,
                gpu_content_layers: mount_stats.gpu_content,
                filtered_layers: mount_stats.filtered,
                clip_layers: mount_stats.clip_layers,
                max_clip_depth: mount_stats.max_clip_depth,
                applied_filter_count,
                applied_filter_capture_us,
                applied_filter_effect_us,
                rendered: rendered.presented,
                captured_snapshot: capture_snapshot,
                frame_work: runtime.renderer.take_frame_work_counters(),
            },
            ..FrameProfile::default()
        };

        if diagnostics_enabled {
            let window_title = runtime.window.title().snapshot();
            let sample = RenderPhaseSample {
                rebuild: rebuild_phases.rebuild,
                build_content: rebuild_phases.build_content,
                scene_dispatch: rebuild_phases.scene_dispatch,
                scene_finish: rebuild_phases.scene_finish,
                acquire: acquire_duration,
                render: render_duration,
                present: present_duration,
                total: elapsed_or_zero(frame_started_at),
                rebuild_iterations: u32::from(pump_outcome.built),
                filtered_layers: mount_stats.filtered,
                rebuilt: pump_outcome.built,
            };
            runtime.render_diagnostics.record_frame(window_title.as_str(), sample);
        }
    }

    sync_platform_input(runtime);
    if runtime.renderer.take_redraw_request() {
        runtime.request_redraw();
        runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
    }
    // The engine's own scheduling answer: an in-flight animation asks for its
    // next frame through `Next::At` (the surface's wake may already have woken
    // the host too — the request is idempotent).
    if let Some(next) = runtime.renderer.take_engine_next() {
        runtime.engine_next = next;
    }
    let vote = runtime.effective_frame_rate_vote();
    runtime.platform.set_frame_rate_vote(vote);
    let peak_hz = runtime.refresh_rate_hz.map_or(60.0, f64_as_f32);
    let self_paced = if cfg!(not(any(target_os = "macos", target_os = "ios", target_os = "android"))) {
        self_pace_interval(vote, peak_hz)
    } else {
        None
    };
    if let Some(interval) = self_paced {
        runtime.next_paced_due = Some(Instant::now() + interval);
    } else {
        runtime.next_paced_due = None;
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(runtime.engine_next, Next::At { .. }) {
            runtime.platform.request_redraw();
        }
    }
    #[cfg(hydrolysis_inspector)]
    {
        let view_costs = runtime.renderer.take_layout_costs();
        super::inspector::publish_frame(
            env,
            frame_mode,
            &profile,
            frame_pump_started_at.elapsed(),
            runtime.refresh_rate_hz,
            view_costs,
        );
        #[cfg(feature = "accessibility")]
        if let Some(update) = runtime.renderer.peek_accessibility_tree_update() {
            super::inspector::publish_tree(env, update);
        }
    }

    RenderWindowResult {
        rebuilt,
        snapshot,
        profile,
        #[cfg(feature = "frame-profile")]
        stages,
        failed: None,
    }
    }
}

/// `value` physical pixels in logical points. A platform that reports a scale
/// factor that is not finite and positive violates the host contract: the
/// report is logged and the dimension is taken at scale `1`.
pub(super) fn physical_to_logical_dimension(value: u32, scale_factor: f64) -> f32 {
    let scale_factor = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        contract_violation!(
            "hydrolysis runner: invalid scale factor {scale_factor}; the dimension is taken at scale 1"
        );
        1.0
    };
    crate::num_cast::f64_as_f32(f64::from(value) / scale_factor)
}

pub(super) fn handle_input_events<P: PlatformWindow, E: crate::text::TextEngine>(
    runtime: &mut RuntimeWindow<P, E>,
    env: &Environment,
) -> bool {
    handle_input_events_with(runtime, env, |runtime, env| {
        #[cfg(any(feature = "menu", feature = "color-picker"))]
        {
            env.extending(runtime_window_origin(runtime))
        }
        #[cfg(not(any(feature = "menu", feature = "color-picker")))]
        {
            let _ = runtime;
            env.clone()
        }
    })
}

#[cfg(any(feature = "menu", feature = "color-picker"))]
pub(super) fn runtime_window_origin<P: PlatformWindow, E: crate::text::TextEngine>(
    runtime: &RuntimeWindow<P, E>,
) -> HydrolysisWindowOrigin {
    let frame = crate::platform::validated_window_frame(runtime.window.frame().snapshot());
    HydrolysisWindowOrigin {
        x: frame.x(),
        y: frame.y(),
    }
}

/// Brings the retained hit-test geometry up to date before a queued scroll
/// event is dispatched.
///
/// Reactive layout and platform input are delivered independently. If a scroll
/// wheel event arrives while a Dynamic/lazy item size refresh is pending, using
/// the previous frame's scroll extent can incorrectly reject the event at
/// `max_y == 0`. This preflight patches and lays out the retained tree without
/// presenting it; the already-pending render still presents the refreshed scene
/// normally after input has been applied.
///
/// The refreshed registrations describe a frame the user has not seen yet, so
/// the caller only runs this for scroll input — pointer events must keep
/// resolving against the presented frame's geometry.
fn refresh_pending_input_geometry<P: PlatformWindow, E: crate::text::TextEngine>(
    runtime: &mut RuntimeWindow<P, E>,
    env: &Environment,
) {
    // A scheduled frame (`mode == Refresh`) alone does not make hit-test
    // geometry stale: every awake frame ends with a full layout, so geometry
    // only lags behind an *unapplied* content change — a pending reactive
    // patch or structural rebuild.
    let geometry_pending =
        runtime.renderer.has_patch_request() || runtime.renderer.has_structure_marks();
    if !geometry_pending || !runtime.renderer.has_render_tree() {
        return;
    }

    runtime.request_refresh();
    let scale_factor = runtime.platform.scale_factor();
    let (width, height) = runtime.platform.content_size();
    let bounds = create_bounds(width, height, scale_factor);
    let transform = kurbo::Affine::scale(scale_factor);
    if !runtime
        .renderer
        .flush_window_tree(env, bounds, transform, kurbo::Affine::IDENTITY)
    {
        contract_violation!(
            "hydrolysis input geometry refresh lost the retained window tree; the geometry stays as the last frame left it"
        );
        return;
    }
    apply_window_size_limits(runtime, env);
}

/// Seeds the pointer position an OS file event conceptually arrives at:
/// the host's live answer when it can give one.
///
/// winit's `HoveredFile`/`DroppedFile` carry no coordinates, and platforms
/// that suppress cursor events while an external drag owns the pointer
/// leave the stream's last position stale or unset — the drop then lands
/// on a stale point or is discarded outright (water-rs/hydrolysis#127).
/// Asking the platform where the pointer actually is before dispatching a
/// file event restores the position winit withheld.
fn sync_os_pointer_position<P: PlatformWindow, E: crate::text::TextEngine>(
    runtime: &mut RuntimeWindow<P, E>,
) {
    let Some((x, y)) = runtime.platform.pointer_position() else {
        return;
    };
    runtime.pointer_position = Some((x, y));
    runtime.renderer.note_pointer_position(x, y);
}

#[expect(
    clippy::too_many_lines,
    reason = "the function drives one continuous scenario through the renderer; splitting it would obscure the sequence"
)]
pub(super) fn handle_input_events_with<P, F, E: crate::text::TextEngine>(
    runtime: &mut RuntimeWindow<P, E>,
    env: &Environment,
    input_env: F,
) -> bool
where
    P: PlatformWindow,
    F: Fn(&RuntimeWindow<P, E>, &Environment) -> Environment,
{
    let mut should_close =
        runtime.window.state().snapshot() == waterui_backend_core::window::WindowState::Closed;
    // The platform's touch-gesture parameters ride the event drain: a host
    // update (metrics, configuration) reaches the gesture before the
    // events it applies to.
    runtime
        .renderer
        .set_touch_scroll_config(runtime.platform.touch_scroll_config());
    // So do the settings the user can change while the app runs: the
    // double-click interval and distance the presses of this batch are
    // counted with, and the paste shortcut.
    runtime
        .renderer
        .set_input_conventions(runtime.platform.input_conventions());
    let events = runtime.platform.drain_events();
    // Platform IMEs mark their own keystrokes by what they emit: ownership
    // follows the event order inside the batch (see `ime_owned_events`), so
    // a confirming keystroke that arrives before its commit is the
    // composition's while a key after the commit is ordinary input again.
    // Those owned keys must never reach ordinary key handling or an
    // embedded sink — the committing Enter/Backspace in particular must not
    // activate a form or delete committed text.
    let ime_owned = ime::ime_owned_events(&events, runtime.renderer.ime_composition_active());
    let mut geometry_refreshed = false;
    // A key press a handler consumed suppresses the `TextInput` that pairs
    // with it — the press precedes its text in `pending_events`, so this
    // flag set at the press is read by the very next `TextInput` event.
    let mut suppress_key_text = false;
    for (event, ime_owned) in events.into_iter().zip(ime_owned) {
        // Hosted content holding platform focus receives its own key and
        // IME delivery; none of it reaches Hydrolysis's dispatch.
        if runtime.renderer.sync_hosted_focus()
            && matches!(
                event,
                InputEvent::Key { .. }
                    | InputEvent::TextInput { .. }
                    | InputEvent::KeyText { .. }
                    | InputEvent::ImePreedit { .. }
                    | InputEvent::ImeCommit { .. }
                    | InputEvent::ImeDisabled
            )
        {
            continue;
        }
        let key_consumed = suppress_key_text;
        suppress_key_text = false;
        // The preflight re-registers every hit target at the geometry a
        // pending refresh is *about to* paint, so it is reserved for the
        // input that reads scroll extents: a wheel or trackpad-pan delta
        // applied against the last presented extent can be rejected at a
        // stale `max_y`. Pointer input instead resolves against the last
        // *presented* frame — a tap targets the pixels the user saw, so
        // hit-testing it against un-presented geometry would move every
        // region out from under it (water-rs/hydrolysis#208).
        if !geometry_refreshed
            && matches!(
                event,
                InputEvent::Scroll { .. } | InputEvent::TrackpadPan { .. }
            )
        {
            refresh_pending_input_geometry(runtime, env);
            geometry_refreshed = true;
        }
        match event {
            InputEvent::CloseRequested => {
                // The one close path every request takes — the title-bar
                // button, which X11 and Wayland keep enabled whatever
                // `closable` says, a window-manager close and a `WM_CLOSE`
                // sent straight to a Windows window: a non-closable window
                // ignores them all.
                if runtime.window.is_closable() {
                    // Files through the close-request machine: an
                    // `on_close_request` handler answers it on the local
                    // executor — `Close` writes `Closed` then and the watch
                    // on `state` wakes the loop for the reap — while a
                    // handlerless request closes synchronously as before.
                    runtime.window.request_close(env);
                    should_close = runtime.window.state().snapshot()
                        == waterui_backend_core::window::WindowState::Closed;
                }
            }
            InputEvent::Moved { x, y } => {
                let frame =
                    crate::platform::validated_window_frame(runtime.window.frame().snapshot());
                runtime.window.frame().set(waterui_core::layout::Rect::new(
                    waterui_core::layout::Point::new(x, y),
                    *frame.size(),
                ));
            }
            InputEvent::Resize { width, height } => {
                let frame =
                    crate::platform::validated_window_frame(runtime.window.frame().snapshot());
                let logical_width =
                    physical_to_logical_dimension(width, runtime.platform.scale_factor());
                let logical_height =
                    physical_to_logical_dimension(height, runtime.platform.scale_factor());
                let frame = waterui_core::layout::Rect::new(
                    frame.origin(),
                    waterui_core::layout::Size::new(logical_width, logical_height),
                );
                runtime.window.frame().set(frame);
                runtime.request_refresh();
                runtime.request_redraw();
                runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
            }
            InputEvent::PointerDown {
                id,
                kind,
                x,
                y,
                button,
            } => {
                runtime.pointer_position = Some((x, y));
                let changed = runtime.renderer.handle_pointer_down_with_source(
                    id,
                    kind,
                    x,
                    y,
                    button,
                    &input_env(runtime, env),
                );
                if runtime.renderer.take_window_drag_requested() {
                    runtime.platform.start_window_drag();
                }
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "pointer_down",
                    x,
                    y,
                    button = ?button,
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::PointerUp {
                id,
                kind,
                x,
                y,
                button,
            } => {
                runtime.pointer_position = Some((x, y));
                let changed = runtime.renderer.handle_pointer_up_with_source(
                    id,
                    kind,
                    x,
                    y,
                    button,
                    &input_env(runtime, env),
                );
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "pointer_up",
                    x,
                    y,
                    button = ?button,
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::PointerMove { id, kind, x, y } => {
                runtime.pointer_position = Some((x, y));
                let changed = runtime.renderer.handle_pointer_move_with_source(
                    id,
                    kind,
                    x,
                    y,
                    &input_env(runtime, env),
                );
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "pointer_move",
                    x,
                    y,
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::PointerCancel { id, kind } => {
                if kind == crate::PointerKind::Mouse {
                    runtime.pointer_position = None;
                }
                let changed = runtime.renderer.handle_pointer_cancel_with_source(
                    id,
                    kind,
                    &input_env(runtime, env),
                );
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "pointer_cancel",
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::Scroll {
                x,
                y,
                dx,
                dy,
                is_line_delta,
            } => {
                runtime.pointer_position = Some((x, y));
                let changed = runtime.renderer.handle_scroll(x, y, dx, dy, is_line_delta);
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "scroll",
                    x,
                    y,
                    dx,
                    dy,
                    is_line_delta,
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::TrackpadPan {
                x,
                y,
                dx,
                dy,
                phase,
            } => {
                runtime.pointer_position = Some((x, y));
                let changed = runtime.renderer.handle_trackpad_pan(x, y, dx, dy, phase);
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "trackpad_pan",
                    x,
                    y,
                    dx,
                    dy,
                    ?phase,
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::Magnification { x, y, delta, phase } => {
                // A pinch or rotation only fires gesture actions, which mark
                // what they change themselves: nothing here asks for a refresh.
                runtime.pointer_position = Some((x, y));
                let _fired = runtime
                    .renderer
                    .handle_magnification(x, y, delta, phase, env);
            }
            InputEvent::Rotation { x, y, delta, phase } => {
                runtime.pointer_position = Some((x, y));
                let _fired = runtime.renderer.handle_rotation(x, y, delta, phase, env);
            }
            InputEvent::TextInput { text } => {
                let changed = !ime_owned
                    && (runtime.renderer.handle_embedded_text_input(text.as_str())
                        || runtime.renderer.handle_text_input(text.as_str()));
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "text_input",
                    text = text.as_str(),
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
            // The text half of a key press, suppressed when the press was
            // consumed by a handler — the web's preventDefault on keydown
            // cancelling beforeinput.
            InputEvent::KeyText { text } => {
                let changed = !ime_owned
                    && !key_consumed
                    && (runtime.renderer.handle_embedded_text_input(text.as_str())
                        || runtime.renderer.handle_text_input(text.as_str()));
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "text_input",
                    text = text.as_str(),
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::Key {
                key,
                logical_key,
                physical_code,
                repeat,
                state: KeyState::Pressed,
                modifiers,
            } => {
                let changed = if ime_owned {
                    // The press was consumed by the composition; record it so
                    // its release — which wl_keyboard may deliver in a later
                    // batch, after the commit — is swallowed too.
                    runtime.renderer.swallow_ime_key_press(physical_code);
                    false
                } else {
                    let key_env = input_env(runtime, env);
                    let press =
                        KeyPress::new(logical_key.clone(), physical_code, modifiers.into(), repeat);
                    let delivery = KeyDelivery {
                        pressed: true,
                        logical: &logical_key,
                        code: physical_code,
                        repeat,
                        modifiers,
                    };
                    let outcome = if runtime.renderer.handle_embedded_paste_shortcut(&delivery) {
                        // The shortcut is the paste command, not a key: the
                        // surface hears `Paste`, and the text the press
                        // would pair with is suppressed like any consumed
                        // press's.
                        KeyPressOutcome::Consumed
                    } else if runtime.renderer.handle_embedded_key(&delivery) {
                        // Forwarded, not consumed — the surface owns its
                        // key+text pair; the paired text is still delivered.
                        KeyPressOutcome::ForwardedToSurface
                    } else {
                        runtime
                            .renderer
                            .handle_key_press(&key, modifiers, &key_env, &press)
                    };
                    suppress_key_text = outcome == KeyPressOutcome::Consumed;
                    outcome != KeyPressOutcome::Ignored
                };
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "key_pressed",
                    key = ?key,
                    modifiers = ?modifiers,
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::ImePreedit { text, caret } => {
                let changed = runtime
                    .renderer
                    .handle_embedded_ime_preedit(text.as_str(), caret)
                    || runtime.renderer.handle_ime_preedit(text.as_str(), caret);
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "ime_preedit",
                    text = text.as_str(),
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::ImeCommit { text } => {
                let changed = runtime.renderer.handle_embedded_ime_commit(text.as_str())
                    || runtime.renderer.handle_ime_commit(text.as_str());
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "ime_commit",
                    text = text.as_str(),
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::ImeDisabled => {
                let changed = runtime.renderer.handle_embedded_ime_disabled()
                    || runtime.renderer.handle_ime_disabled();
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "ime_disabled",
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::Key {
                key,
                logical_key,
                physical_code,
                repeat,
                state: KeyState::Released,
                modifiers,
            } => {
                let changed =
                    !runtime.renderer.take_ime_swallowed_release(physical_code) && !ime_owned && {
                        let key_env = input_env(runtime, env);
                        let delivery = KeyDelivery {
                            pressed: false,
                            logical: &logical_key,
                            code: physical_code,
                            repeat,
                            modifiers,
                        };
                        runtime.renderer.handle_embedded_paste_shortcut(&delivery)
                            || runtime.renderer.handle_bubbled_key_release(&delivery)
                            || runtime.renderer.handle_embedded_key(&delivery)
                            || runtime.renderer.handle_key_release_with_env(&key, &key_env)
                    };
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::Paste { text } => {
                let changed = runtime.renderer.paste_text(&text);
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "paste",
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::KeyboardCancel => {
                let changed = runtime.renderer.cancel_keyboard_press();
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "keyboard_cancel",
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::ModifiersChanged(modifiers) => {
                runtime.renderer.update_embedded_modifiers(modifiers);
            }
            InputEvent::Maximized(maximized) => {
                // Chrome-driven maximize/restore reached the window server
                // directly; write it back so `Window::state` tracks the real
                // window. Only Normal/Maximized are touched — a minimized or
                // fullscreen window's state is not overridden by the flag.
                let state = runtime.window.state().snapshot();
                let next = if maximized {
                    waterui_backend_core::window::WindowState::Maximized
                } else {
                    waterui_backend_core::window::WindowState::Normal
                };
                if matches!(
                    state,
                    waterui_backend_core::window::WindowState::Normal
                        | waterui_backend_core::window::WindowState::Maximized
                ) && state != next
                {
                    runtime.suppress_state_echo.set(true);
                    runtime.window.state().set(next);
                    runtime.suppress_state_echo.set(false);
                }
            }
            InputEvent::Focused(focused) => {
                // The window gained focus: any outstanding attention request
                // is spent — the contract hands the binding back as `None`.
                if focused && runtime.window.attention().snapshot().is_some() {
                    runtime.window.attention().set(None);
                }
                let changed = runtime.renderer.handle_window_focused(focused);
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "window_focused",
                    focused,
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::FileHovered { path } => {
                sync_os_pointer_position(runtime);
                let event_env = input_env(runtime, env);
                let changed = runtime.renderer.handle_file_hovered(path, &event_env);
                schedule_redraw_or_refresh(runtime, changed);
            }
            InputEvent::FileDropped { path } => {
                // The file joins the drag's collected list on the renderer;
                // delivery is deferred to `finish_os_file_drop` below —
                // winit reports one event per file and a drop's files can
                // outlive a single batch.
                sync_os_pointer_position(runtime);
                runtime.renderer.handle_file_dropped(path);
            }
            InputEvent::FileHoverCancelled => {
                let event_env = input_env(runtime, env);
                let changed = runtime.renderer.handle_file_hover_cancelled(&event_env);
                schedule_redraw_or_refresh(runtime, changed);
            }
            #[cfg(not(feature = "navigation"))]
            InputEvent::BackNavigation(_) => {}
            #[cfg(feature = "navigation")]
            InputEvent::BackNavigation(navigation) => {
                let event_env = input_env(runtime, env);
                let changed = runtime
                    .renderer
                    .handle_back_navigation(navigation, &event_env);
                tracing::trace!(
                    target: "waterui::hydrolysis::input",
                    event = "back_navigation",
                    ?navigation,
                    changed,
                    "runner dispatched input event"
                );
                schedule_redraw_or_refresh(runtime, changed);
            }
        }
    }
    {
        let event_env = input_env(runtime, env);
        let changed = runtime.renderer.finish_os_file_drop(&event_env);
        if runtime.renderer.os_file_drop_pending() {
            // The drop's files may still be landing and winit sends no
            // drop-end marker, so the drain that will deliver it exists only
            // if the runner asks for it — request one follow-up pump through
            // the platform redraw request, the same wake a signal change
            // triggers (platform.rs's signal waker calls `request_redraw`).
            runtime.request_redraw();
            runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
        }
        schedule_redraw_or_refresh(runtime, changed);
    }
    sync_platform_input(runtime);
    should_close
}

/// Settles focus ownership between Hydrolysis and hosted content, then pushes
/// the focused text input's state to the platform IME.
fn sync_platform_focus<P: PlatformWindow, E: crate::text::TextEngine>(
    runtime: &mut RuntimeWindow<P, E>,
) {
    runtime.renderer.sync_hosted_focus();
    runtime
        .platform
        .sync_text_input_state(runtime.renderer.focused_text_input_state());
}

/// [`sync_platform_focus`], then the cursor under the pointer — left to the
/// hosted view wherever uncovered hosted content is under it.
pub(super) fn sync_platform_input<P: PlatformWindow, E: crate::text::TextEngine>(
    runtime: &mut RuntimeWindow<P, E>,
) {
    sync_platform_focus(runtime);
    if let Some((x, y)) = runtime.pointer_position
        && !runtime.renderer.hosted_owns_cursor(x, y)
    {
        let (style, bounds) = runtime.renderer.cursor_target_at(x, y);
        runtime.platform.set_cursor_target(style, bounds);
    }
}

pub(super) fn advance_runtime<P: PlatformWindow, E: crate::text::TextEngine>(
    runtime: &mut RuntimeWindow<P, E>,
    env: &Environment,
    now: Instant,
) -> Option<Instant> {
    runtime.renderer.set_frame_instant(now);
    // A hidden window does no rendering work — no ticks, no wakes, no
    // GPU-content pulls. Armed work stays armed: patch, rebuild and
    // animation requests pending in the renderer apply to the frame
    // `set_hidden(false)` schedules on un-hide.
    if runtime.hidden {
        return None;
    }
    // Track the display refresh rate so the diagnostics slow-frame threshold reflects the
    // real frame budget (e.g. 8.33ms on a 120Hz panel) instead of a hardcoded 60fps.
    let refresh_rate = runtime.platform.refresh_rate_hz();
    if refresh_rate != runtime.refresh_rate_hz {
        runtime.refresh_rate_hz = refresh_rate;
        if let Some(hz) = refresh_rate {
            runtime.render_diagnostics.set_refresh_rate(hz);
        }
    }
    sync_platform_focus(runtime);
    // A gesture tick can mount a popup window — an armed context-menu hold
    // fires here — and the popup anchors in absolute coordinates through
    // `HydrolysisWindowOrigin`, the same extension pointer dispatch gets.
    #[cfg(any(feature = "menu", feature = "color-picker"))]
    let gesture_env = &env.extending(runtime_window_origin(runtime));
    #[cfg(not(any(feature = "menu", feature = "color-picker")))]
    let gesture_env = &env;
    if runtime.renderer.handle_gesture_tick(now, gesture_env) {
        tracing::debug!("wake cause: context-menu hold opened");
        runtime.request_refresh();
    }
    // Smoothed wheel scrolling eases offsets toward their targets per frame;
    // while any scroll view is still gliding, keep running full frames on the
    // redraw cadence.
    if runtime.renderer.tick_smooth_scrolls(now) {
        tracing::debug!("wake cause: smooth scroll still gliding");
        runtime.request_refresh();
    }
    // A touch fling decelerates the same way — offsets advance per frame
    // until the spline settles or a touch down has stopped it.
    if runtime.renderer.tick_touch_scroll(now) {
        tracing::debug!("wake cause: touch fling still gliding");
        runtime.request_refresh();
    }
    let animations_active = runtime.renderer.advance_animations();
    if animations_active {
        tracing::debug!("wake cause: animations active");
    }
    schedule_animation_update(runtime, animations_active);
    // Producer wakes posted since the last frame mark their owners; the
    // marks that brought this pump here then decide the work.
    runtime.renderer.drain_producer_wakes();
    // Marks raised since the last flush — reactive updates, structural
    // patches, widget signals — land on the root cell; any mark still arms
    // the full refresh.
    if runtime.renderer.take_patch_request() {
        tracing::debug!("wake cause: dirty mark");
        runtime.request_refresh();
        runtime.request_redraw();
        runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
    }
    if runtime.renderer.advance_text_caret_animation(now) {
        tracing::debug!("wake cause: text caret animation");
        runtime.renderer.request_redraw();
        runtime.request_redraw();
        runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
    }
    if runtime.renderer.has_structure_marks() {
        tracing::debug!("wake cause: structural mark");
        runtime.request_refresh();
    }
    let mut next_deadline = runtime.renderer.next_wake_deadline();
    if next_deadline.is_some() {
        tracing::debug!(?next_deadline, "wake armed: engine deadline");
    }
    let vote = runtime.effective_frame_rate_vote();
    runtime.platform.set_frame_rate_vote(vote);
    if matches!(runtime.mode, FrameMode::Refresh) {
        runtime.next_paced_due = None;
        tracing::debug!("wake cause: frame refresh still pending");
        runtime.request_redraw();
        runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
    } else if runtime.mode.is_pending() || matches!(runtime.engine_next, Next::At { .. }) {
        let peak_hz = runtime.refresh_rate_hz.map_or(60.0, f64_as_f32);
        let self_paced = if cfg!(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "android"
        ))) {
            self_pace_interval(vote, peak_hz)
        } else {
            None
        };
        if let (Some(interval), Some(due)) = (self_paced, runtime.next_paced_due) {
            if now >= due {
                runtime.next_paced_due = Some(now + interval);
                tracing::debug!("wake cause: self-paced frame due");
                runtime.request_redraw();
                runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
            } else {
                next_deadline = Some(next_deadline.map_or(due, |existing| existing.min(due)));
            }
        } else {
            runtime.next_paced_due = None;
            if runtime.mode.is_pending() {
                tracing::debug!("wake cause: frame mode still pending");
                runtime.request_redraw();
                runtime.renderer.frame_work_counters_mut().host_wakeups += 1;
            }
        }
    } else {
        runtime.next_paced_due = None;
    }
    next_deadline
}
