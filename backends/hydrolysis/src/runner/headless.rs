//! Pump-based headless runtime for tests, snapshots and offscreen rendering.

use super::window::{CapturedSnapshot, RootWindow, root_window};
use super::*;
use crate::Style;
use crate::animation::PerpetualAnimation;
use crate::num_cast::f64_as_i32;
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_gpu_painter))]
use crate::platform::OffscreenSurface;
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_cpu_painter))]
use crate::platform::RasterOffscreen;
#[cfg(not(target_arch = "wasm32"))]
use crate::platform::{HeadlessColorFormat, PainterUnavailable};
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_gpu_painter))]
use cherenkov_gpu::interop::OutputColor;
use waterui_backend_core::window::{Window, WindowContent, WindowParts, WindowToolbar};
use waterui_core::layout::Rect;
use waterui_structural_transition::ReduceMotion;
#[cfg(all(not(target_arch = "wasm32"), hydrolysis_gpu_painter))]
use wgpu::TextureFormat;

#[cfg(feature = "accessibility")]
use crate::renderer::accessibility::{
    AccessibilityActivationPointError, AccessibilityContentTypes, WINDOW_ID_STRIDE,
};
#[cfg(test)]
use crate::renderer::mount::MountStats;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
#[cfg(feature = "accessibility")]
use waterui_core::contract_violation;

/// The headless window's render target: the one of the runtime's
/// [`OffscreenPainter`].
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
pub(super) enum HeadlessSurface {
    /// The GPU painter's offscreen texture.
    #[cfg(hydrolysis_gpu_painter)]
    Gpu(crate::platform::OffscreenSurface),
    /// The CPU painter's framebuffer.
    #[cfg(hydrolysis_cpu_painter)]
    Cpu(crate::platform::RasterOffscreen),
}

#[cfg(not(target_arch = "wasm32"))]
impl HeadlessSurface {
    /// A `width` x `height` target on `painter` configured for `color_format`.
    pub(super) fn on_painter_with_format(
        painter: &OffscreenPainter,
        width: u32,
        height: u32,
        color_format: HeadlessColorFormat,
    ) -> Self {
        match painter {
            #[cfg(hydrolysis_gpu_painter)]
            OffscreenPainter::Gpu(gpu) => Self::Gpu(match color_format {
                HeadlessColorFormat::SdrSrgb => OffscreenSurface::on_context(
                    gpu.clone(),
                    width,
                    height,
                    TextureFormat::Rgba8Unorm,
                ),
                HeadlessColorFormat::SdrDisplayP3 => OffscreenSurface::on_context(
                    gpu.clone(),
                    width,
                    height,
                    TextureFormat::Rgba8Unorm,
                )
                .with_output_color(OutputColor::DisplayP3),
                HeadlessColorFormat::HdrLinearDisplayP3 => OffscreenSurface::on_context(
                    gpu.clone(),
                    width,
                    height,
                    TextureFormat::Rgba16Float,
                ),
            }),
            #[cfg(hydrolysis_cpu_painter)]
            OffscreenPainter::Cpu(state) => Self::Cpu(RasterOffscreen::with_color_format(
                Rc::clone(state),
                width,
                height,
                color_format,
            )),
        }
    }

    /// Whether the driver reported the device generation this target
    /// renders on lost — the next frame recovers it under its context's
    /// recovery budget. The CPU painter has no device to lose.
    #[cfg_attr(
        not(hydrolysis_gpu_painter),
        expect(
            clippy::missing_const_for_fn,
            reason = "the same query reads driver state when the GPU painter is enabled"
        )
    )]
    fn device_lost(&self) -> bool {
        match self {
            #[cfg(hydrolysis_gpu_painter)]
            Self::Gpu(surface) => surface.device_loss().is_lost(),
            #[cfg(hydrolysis_cpu_painter)]
            Self::Cpu(_) => false,
        }
    }
}

#[cfg(all(test, hydrolysis_gpu_painter))]
impl HeadlessSurface {
    /// The GPU painter's texture, for tests that drive the device itself.
    pub(super) const fn gpu(&mut self) -> &mut crate::platform::OffscreenSurface {
        match self {
            Self::Gpu(surface) => surface,
            #[cfg(hydrolysis_cpu_painter)]
            Self::Cpu(_) => panic!("the runtime under test renders on the CPU painter"),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl crate::platform::OffscreenTarget for HeadlessSurface {
    fn size(&self) -> (u32, u32) {
        match self {
            #[cfg(hydrolysis_gpu_painter)]
            Self::Gpu(surface) => crate::platform::OffscreenTarget::size(surface),
            #[cfg(hydrolysis_cpu_painter)]
            Self::Cpu(surface) => crate::platform::OffscreenTarget::size(surface),
        }
    }

    fn resize(&mut self, width: u32, height: u32) {
        match self {
            #[cfg(hydrolysis_gpu_painter)]
            Self::Gpu(surface) => crate::platform::OffscreenTarget::resize(surface, width, height),
            #[cfg(hydrolysis_cpu_painter)]
            Self::Cpu(surface) => crate::platform::OffscreenTarget::resize(surface, width, height),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl super::window::CapturedFrame for HeadlessSurface {
    fn render_captured(
        &mut self,
        renderer: &mut HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
        capture: bool,
    ) -> Result<super::window::SurfaceRenderResult, super::window::FrameFailure> {
        match self {
            #[cfg(hydrolysis_gpu_painter)]
            Self::Gpu(surface) => {
                surface.render_captured(renderer, clear_color, display_scale, capture)
            }
            #[cfg(hydrolysis_cpu_painter)]
            Self::Cpu(surface) => {
                surface.render_captured(renderer, clear_color, display_scale, capture)
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl super::window::PaintedFrame for HeadlessSurface {
    fn render_frame(
        &mut self,
        renderer: &mut HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
    ) -> Result<super::window::SurfaceRenderResult, super::window::FrameFailure> {
        super::window::CapturedFrame::render_captured(
            self,
            renderer,
            clear_color,
            display_scale,
            false,
        )
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
pub(super) struct HeadlessPlatformWindow {
    inner: OffscreenWindow<HeadlessSurface>,
    pending_events: VecDeque<InputEvent>,
    redraw_requested: Arc<AtomicBool>,
    redraw_wake_tx: std::sync::mpsc::SyncSender<()>,
    redraw_wake_rx: std::sync::mpsc::Receiver<()>,
    #[cfg(test)]
    pub(super) frame_wake_count: Rc<Cell<u32>>,
    #[cfg(test)]
    pub(super) frame_transaction: Option<Rc<super::window::FrameTransaction>>,
    /// The occlusion report tests drive through [`Self::set_occluded`] —
    /// the default `false` a headless window behaves with in production.
    occluded: Cell<bool>,
    /// The pointer position the host knows right now — tracked from the
    /// positional events it dispatched, or set directly when the test's host
    /// knows a position it delivered no event for (an OS drag suppresses
    /// cursor events on some platforms).
    pointer_position: Option<(f32, f32)>,
    /// The touch-gesture parameters this host publishes — a test sets them
    /// through [`HeadlessRuntime::set_touch_scroll_config`], like a real
    /// touch platform pushing its `ViewConfiguration` values.
    touch_scroll_config: Cell<Option<crate::platform::TouchScrollConfig>>,
    /// The input conventions a test pins through
    /// [`HeadlessRuntime::set_input_conventions`]; without one the host
    /// reports the offscreen window's data defaults.
    input_conventions: Cell<Option<crate::platform::InputConventions>>,
    /// The last blur-behind request `set_blur_behind` delivered — the
    /// headless stand-in for the compositor protocol a real host dispatches
    /// to, read by the runner's background tests.
    blur_behind: Cell<Option<bool>>,
    /// Number of interactive native window drag requests delivered through
    /// [`PlatformWindow::start_window_drag`], for tests.
    window_drag_requests: Cell<u32>,
    /// The last `(transparent, clear_color)` pair `set_background_color`
    /// delivered, read by the runner's background tests.
    background_color: Cell<Option<(bool, peniko::Color)>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl HeadlessPlatformWindow {
    /// A `width` x `height` sRGB window on `painter`.
    #[cfg(test)]
    pub(super) fn on_painter(painter: &OffscreenPainter, width: u32, height: u32) -> Self {
        Self::on_painter_with_format(painter, width, height, HeadlessColorFormat::SdrSrgb)
    }

    /// A `width` x `height` window on `painter` configured for `color_format`.
    pub(super) fn on_painter_with_format(
        painter: &OffscreenPainter,
        width: u32,
        height: u32,
        color_format: HeadlessColorFormat,
    ) -> Self {
        let (redraw_wake_tx, redraw_wake_rx) = std::sync::mpsc::sync_channel(1);
        Self {
            inner: OffscreenWindow::new(HeadlessSurface::on_painter_with_format(
                painter,
                width,
                height,
                color_format,
            )),
            pending_events: VecDeque::new(),
            redraw_requested: Arc::new(AtomicBool::new(false)),
            redraw_wake_tx,
            redraw_wake_rx,
            #[cfg(test)]
            frame_wake_count: Rc::new(Cell::new(0)),
            #[cfg(test)]
            frame_transaction: None,
            occluded: Cell::new(false),
            pointer_position: None,
            touch_scroll_config: Cell::new(None),
            input_conventions: Cell::new(None),
            blur_behind: Cell::new(None),
            window_drag_requests: Cell::new(0),
            background_color: Cell::new(None),
        }
    }

    /// The touch-gesture parameters [`PlatformWindow::touch_scroll_config`]
    /// reports — `None` until a test supplies the platform's values.
    #[cfg(any(test, feature = "testing"))]
    pub(super) fn set_touch_scroll_config(&self, config: crate::platform::TouchScrollConfig) {
        self.touch_scroll_config.set(Some(config));
    }

    /// The conventions [`PlatformWindow::input_conventions`] reports.
    #[cfg(any(test, feature = "testing"))]
    pub(super) fn set_input_conventions(&self, conventions: crate::platform::InputConventions) {
        self.input_conventions.set(Some(conventions));
    }

    pub(super) fn set_scale_factor(&mut self, scale_factor: f64) {
        self.inner.set_scale_factor(scale_factor);
    }

    pub(super) fn push_event(&mut self, event: InputEvent) {
        if let Some((x, y)) = event_position(&event) {
            self.pointer_position = Some((x, y));
        }
        self.pending_events.push_back(event);
    }

    pub(super) fn has_pending_events(&self) -> bool {
        !self.pending_events.is_empty()
    }

    pub(super) fn take_redraw_request(&self) -> bool {
        while self.redraw_wake_rx.try_recv().is_ok() {}
        self.redraw_requested.swap(false, Ordering::AcqRel)
    }

    /// Blocks until a host redraw wake fires (for example async filter setup
    /// completion) or `timeout` elapses.
    #[cfg(hydrolysis_cherenkov)]
    pub(super) fn wait_for_redraw(&self, timeout: Duration) -> bool {
        if self.redraw_requested.swap(false, Ordering::AcqRel) {
            while self.redraw_wake_rx.try_recv().is_ok() {}
            return true;
        }
        match self.redraw_wake_rx.recv_timeout(timeout) {
            Ok(()) => {
                self.redraw_requested.store(false, Ordering::Release);
                while self.redraw_wake_rx.try_recv().is_ok() {}
                true
            }
            Err(_) => self.redraw_requested.swap(false, Ordering::AcqRel),
        }
    }

    /// Whether the device this window renders on was reported lost.
    fn device_lost(&self) -> bool {
        self.inner.surface_ref().device_lost()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl PlatformWindow for HeadlessPlatformWindow {
    fn content_size(&self) -> (u32, u32) {
        self.inner.content_size()
    }

    fn apply_properties<C, T>(&mut self, window: &WindowParts<C, T>) {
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
        self.pending_events.drain(..).collect()
    }

    fn pointer_position(&self) -> Option<(f32, f32)> {
        self.pointer_position
    }

    fn touch_scroll_config(&self) -> Option<crate::platform::TouchScrollConfig> {
        self.touch_scroll_config.get()
    }

    fn input_conventions(&self) -> crate::platform::InputConventions {
        self.input_conventions
            .get()
            .unwrap_or_else(|| self.inner.input_conventions())
    }

    fn request_redraw(&self) {
        self.redraw_requested.store(true, Ordering::Release);
    }

    /// The headless pump is driven explicitly by the harness — a request
    /// recorded on the frame signals is consumed by the next pump the test
    /// calls, so the wake does nothing in production. Tests count posts and
    /// can apply Android's transaction gate before mounting the runtime.
    fn frame_wake(&self) -> Rc<dyn Fn()> {
        #[cfg(test)]
        {
            let count = Rc::clone(&self.frame_wake_count);
            let wake: Rc<dyn Fn()> = Rc::new(move || {
                count.set(count.get() + 1);
            });
            self.frame_transaction.as_ref().map_or_else(
                || Rc::clone(&wake),
                |transaction| transaction.frame_wake(Rc::clone(&wake)),
            )
        }
        #[cfg(not(test))]
        Rc::new(|| {})
    }

    fn is_occluded(&self) -> bool {
        self.occluded.get()
    }

    fn scale_factor(&self) -> f64 {
        self.inner.scale_factor()
    }

    fn sync_text_input_state(&mut self, state: Option<crate::platform::TextInputState>) {
        self.inner.sync_text_input_state(state);
    }

    fn set_cursor_style(&mut self, style: waterui_interaction::cursor::CursorStyle) {
        self.inner.set_cursor_style(style);
    }

    fn start_window_drag(&mut self) {
        self.window_drag_requests
            .set(self.window_drag_requests.get().saturating_add(1));
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl crate::platform::PaintedWindow for HeadlessPlatformWindow {
    type Presentation = HeadlessSurface;
    fn surface(&mut self) -> &mut HeadlessSurface {
        self.inner.surface()
    }

    fn host_redraw_handle(&self) -> Option<crate::renderer::HostRedraw> {
        let pending = Arc::clone(&self.redraw_requested);
        let wake_tx = self.redraw_wake_tx.clone();
        Some(crate::renderer::HostRedraw::new(move || {
            pending.store(true, Ordering::Release);
            let _ = wake_tx.try_send(());
        }))
    }

    fn set_blur_behind(&mut self, level: Option<crate::renderer::material::BehindWindowLevel>) {
        self.blur_behind.set(Some(level.is_some()));
    }

    fn set_background_color(&mut self, transparent: bool, clear_color: peniko::Color) {
        self.background_color.set(Some((transparent, clear_color)));
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
impl HeadlessPlatformWindow {
    /// The occlusion report the next [`RuntimeWindow::sync_occlusion`] pulls
    /// — a test's stand-in for the window-system visibility signal.
    pub(super) fn set_occluded(&self, occluded: bool) {
        self.occluded.set(occluded);
    }

    /// The last blur-behind request the runner pushed — `None` until the
    /// first `set_blur_behind` arrives.
    pub(super) const fn blur_behind(&self) -> Option<bool> {
        self.blur_behind.get()
    }

    /// The last `(transparent, clear_color)` pair the runner pushed through
    /// `set_background_color` — `None` until the first frame applies one.
    pub(super) const fn background_color(&self) -> Option<(bool, peniko::Color)> {
        self.background_color.get()
    }

    /// The last (min, max) content-size limits the runner applied, for tests.
    pub(super) const fn applied_size_limits(
        &self,
    ) -> Option<(
        Option<waterui_core::layout::Size>,
        Option<waterui_core::layout::Size>,
    )> {
        self.inner.applied_size_limits()
    }

    /// The number of interactive window drag requests triggered by `.window_drag_region()`.
    pub(super) const fn window_drag_requests(&self) -> u32 {
        self.window_drag_requests.get()
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
/// The outcome of one headless frame pump.
#[non_exhaustive]
pub struct HeadlessPumpResult {
    /// Whether the pump rebuilt the view tree.
    rebuilt: bool,
    /// The frame's CPU/GPU stage profile.
    profile: FrameProfile,
    /// The frame's CPU/GPU stage split under `frame-profile`: GPU stages stay
    /// `None` on a device without `TIMESTAMP_QUERY`.
    #[cfg(feature = "frame-profile")]
    stages: crate::renderer::FrameStageTimes,
    #[cfg(feature = "accessibility")]
    /// The accessibility tree update the frame produced.
    tree_update: Option<AccessibilityTreeUpdate>,
    #[cfg(feature = "accessibility")]
    /// The content types the emitted tree's text fields declared — the map
    /// the update publishes beside it.
    content_types: AccessibilityContentTypes,
    /// The captured SDR frame snapshot, when capture was requested on an SDR runtime.
    snapshot: Option<HeadlessSnapshot>,
    /// The captured HDR frame snapshot, when capture was requested on an HDR runtime.
    hdr_snapshot: Option<HeadlessHdrSnapshot>,
    /// The terminal failure that ended a window's rendering in this pump.
    failure: Option<crate::renderer::FrameError>,
    /// Whether a window this pump rendered lost its device during it.
    device_lost: bool,
    #[cfg(feature = "accessibility")]
    /// The accessibility node holding UI focus.
    ui_focus: Option<accesskit::NodeId>,
}

#[cfg(not(target_arch = "wasm32"))]
impl HeadlessPumpResult {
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

    /// The frame's CPU/GPU stage split under `frame-profile`: GPU stages stay
    /// `None` on a device without `TIMESTAMP_QUERY`.
    #[cfg(feature = "frame-profile")]
    #[must_use]
    pub const fn stages(&self) -> crate::renderer::FrameStageTimes {
        self.stages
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

    /// The captured frame snapshot, when capture was requested.
    #[must_use]
    pub const fn snapshot(&self) -> Option<&HeadlessSnapshot> {
        self.snapshot.as_ref()
    }

    /// Takes the captured frame snapshot, when capture was requested.
    #[must_use]
    pub fn into_snapshot(self) -> Option<HeadlessSnapshot> {
        self.snapshot
    }

    /// Takes the captured frame snapshot out of the result, leaving none.
    pub const fn take_snapshot(&mut self) -> Option<HeadlessSnapshot> {
        self.snapshot.take()
    }

    /// The captured HDR frame snapshot, when capture was requested on an HDR runtime.
    #[must_use]
    pub const fn hdr_snapshot(&self) -> Option<&HeadlessHdrSnapshot> {
        self.hdr_snapshot.as_ref()
    }

    /// Consumes the result and returns the captured HDR frame snapshot.
    #[must_use]
    pub fn into_hdr_snapshot(self) -> Option<HeadlessHdrSnapshot> {
        self.hdr_snapshot
    }

    /// Takes the captured HDR frame snapshot out of the result, leaving none.
    pub const fn take_hdr_snapshot(&mut self) -> Option<HeadlessHdrSnapshot> {
        self.hdr_snapshot.take()
    }

    /// The terminal failure that ended a window's rendering in this pump —
    /// the reason a requested snapshot is missing. A window that failed
    /// this way never renders again.
    #[must_use]
    pub const fn failure(&self) -> Option<&crate::renderer::FrameError> {
        self.failure.as_ref()
    }

    /// Takes the terminal frame failure out of the result, leaving none.
    pub const fn take_failure(&mut self) -> Option<crate::renderer::FrameError> {
        self.failure.take()
    }

    /// Whether a window this pump rendered lost its GPU device during the
    /// pump — the reason a requested snapshot is missing when no
    /// [`Self::failure`] names one. The loss is recoverable: the next pump
    /// recreates the device, and a device that keeps dying runs out the
    /// recovery budget, which that pump reports as its [`Self::failure`].
    #[must_use]
    pub const fn device_lost(&self) -> bool {
        self.device_lost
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

#[cfg(not(target_arch = "wasm32"))]
/// A headless hydrolysis runtime for tests and tooling.
pub struct HeadlessRuntime {
    // Held behind `ManuallyDrop` with an explicit `Drop` implementation in this
    // crate so downstream binaries (such as generated preview crates) invoke
    // `<HeadlessRuntime as Drop>::drop` instead of emitting tens of megabytes
    // of `RuntimeWindow`/`HydrolysisRenderer` drop glue on every incremental
    // rebuild.
    inner: std::mem::ManuallyDrop<HeadlessRuntimeInner>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for HeadlessRuntime {
    fn drop(&mut self) {
        // SAFETY: `self.inner` is initialized at construction and dropped
        // exactly once here while preserving `HeadlessRuntimeInner`'s field
        // drop order.
        unsafe { std::mem::ManuallyDrop::drop(&mut self.inner) };
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct HeadlessRuntimeInner {
    env: Environment,
    runtime: RuntimeWindow<HeadlessPlatformWindow, crate::text::ParleyEngine>,
    pending_window_queue: Rc<RefCell<Vec<RootWindow<crate::text::ParleyEngine>>>>,
    popup_windows: Vec<RuntimeWindow<HeadlessPlatformWindow, crate::text::ParleyEngine>>,
    /// The style the runtime was launched with, kept so popup windows'
    /// renderers measure and encode with the same widget theme.
    theme: Rc<dyn crate::theme::WidgetTheme>,
    /// Every window this runtime opens renders with this one painter — on
    /// one device, or one CPU engine: the main window, and each popup it
    /// later vends. Requesting a device per window made a runtime that opens
    /// a popup pay for two.
    painter: OffscreenPainter,
    /// The colour format every window of this runtime captures in — shared by
    /// the main window and any popup windows it vends.
    color_format: HeadlessColorFormat,
    /// When `true`, captured snapshots expand beyond the main window's bounds
    /// to cover the union of the main window and every open popup window.
    expand_snapshot_for_popups: bool,
    /// The application's font collection, the same one the environment carries.
    /// Popup windows get their own renderer, which is seeded from this so it
    /// shapes with the same faces as the main one.
    fonts: FontCollection,
    /// The family-resolution mode the constructor seeded every renderer with
    /// — popup windows' renderers are created under the same mode.
    family_resolution: FontFamilyResolution,
    local_executor: HeadlessMainThreadExecutor,
    #[cfg(feature = "accessibility")]
    announcement_channel: crate::renderer::accessibility::AccessibilityAnnouncementChannel,
    #[cfg(feature = "accessibility")]
    assistive_tech_active: Rc<Cell<bool>>,
    /// Declared last so it drops after the runtime state above: consumes any
    /// still-queued spawned work while this thread's locals are intact, so no
    /// runnable is ever dropped during thread-local teardown.
    _executor_teardown: DrainExecutorOnDrop,
    /// Declared after everything that owns GPU resources, for the same reason.
    /// Fields drop in declaration order and `RuntimeWindow` holds its platform
    /// window before its renderer, so a reclaim run from the surface's own drop
    /// happens while the renderer still holds its pipelines and buffers — which
    /// is why a probe building hundreds of runtimes on one device still ran the
    /// machine out of memory. From here, both are already gone.
    _gpu_reclaim: ReclaimGpuOnDrop,
    /// Declared after `_executor_teardown` so drained tasks still observe the
    /// main-thread runtime context while shutting down.
    _main_thread_context: waterui_backend_core::task::MainThreadContextGuard,
}

// GPU context, executor and window internals carry nothing printable; a
// name-only non-exhaustive form keeps the impl honest.
impl std::fmt::Debug for HeadlessRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeadlessRuntime").finish_non_exhaustive()
    }
}

/// Lets the device release a runtime's GPU resources once the runtime is gone.
#[cfg(not(target_arch = "wasm32"))]
struct ReclaimGpuOnDrop(OffscreenPainter);

#[cfg(not(target_arch = "wasm32"))]
impl Drop for ReclaimGpuOnDrop {
    fn drop(&mut self) {
        self.0.reclaim();
    }
}

/// The window headless constructors wrap a content builder in: the same
/// default background as platform windows (the theme `Background` slot), so
/// offscreen captures match what `water run` renders from the very first
/// frame.
#[cfg(not(target_arch = "wasm32"))]
fn default_window<B: ViewBuilder>(content: B) -> Window<WindowContent<B>> {
    Window::new("", content)
}

/// Host runtime state prepared by [`HeadlessRuntime::prepare_app_env`] before
/// invoking an application factory, consumed by
/// [`HeadlessRuntime::new_with_prepared_window_on_painter_and_format`].
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub struct PreparedHeadlessState {
    #[cfg(feature = "accessibility")]
    announcement_channel: crate::renderer::accessibility::AccessibilityAnnouncementChannel,
    #[cfg(feature = "accessibility")]
    assistive_tech_active: Rc<Cell<bool>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Debug for PreparedHeadlessState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedHeadlessState")
            .finish_non_exhaustive()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl HeadlessRuntime {
    /// Creates a headless runtime with `env` and the root view builder.
    ///
    /// `family_resolution` decides whether a named font family the collection
    /// cannot resolve is skipped ([`FontFamilyResolution::Lenient`]) or fails
    /// the shape naming it ([`FontFamilyResolution::Strict`]); see
    /// [`FontFamilyResolution`].
    ///
    /// # Errors
    /// [`PainterUnavailable`] when the painter
    /// [`OffscreenPainter::select`] chose cannot render on this host.
    pub fn new(
        env: Environment,
        content: impl ViewBuilder,
        width: u32,
        height: u32,
        style: impl crate::Style,
        family_resolution: FontFamilyResolution,
    ) -> Result<Self, PainterUnavailable> {
        Self::new_with_format(
            env,
            content,
            width,
            height,
            style,
            family_resolution,
            HeadlessColorFormat::SdrSrgb,
        )
    }

    /// Same as [`Self::new`] with an explicit [`HeadlessColorFormat`] — for
    /// Display P3 SDR or extended linear Display P3 HDR (`Rgba16Float`) capture.
    ///
    /// # Errors
    /// [`PainterUnavailable`], as [`Self::new`].
    pub fn new_with_format(
        env: Environment,
        content: impl ViewBuilder,
        width: u32,
        height: u32,
        style: impl Style,
        family_resolution: FontFamilyResolution,
        color_format: HeadlessColorFormat,
    ) -> Result<Self, PainterUnavailable> {
        Ok(Self::new_on_painter_with_format(
            OffscreenPainter::select()?,
            env,
            content,
            width,
            height,
            style,
            family_resolution,
            color_format,
        ))
    }

    /// Non-generic equivalent of [`Self::new_with_format`] for an already
    /// type-erased view builder and style.
    ///
    /// Generated preview binaries pass an [`waterui_core::handler::AnyViewBuilder`]
    /// and a boxed style; routing them through this concrete entry point keeps
    /// `WindowRoot` and `HydrolysisRenderer` instantiation inside `hydrolysis`
    /// rather than monomorphizing them in the preview crate on every edit.
    ///
    /// # Errors
    /// [`PainterUnavailable`], as [`Self::new`].
    #[doc(hidden)]
    pub fn new_erased_with_format(
        env: Environment,
        content: waterui_core::handler::AnyViewBuilder<waterui_core::AnyView>,
        width: u32,
        height: u32,
        style: Rc<dyn Style>,
        family_resolution: FontFamilyResolution,
        color_format: HeadlessColorFormat,
    ) -> Result<Self, PainterUnavailable> {
        let window = root_window(default_window(content), &env);
        Ok(Self::on_painter(
            OffscreenPainter::select()?,
            env,
            window,
            width,
            height,
            style,
            family_resolution,
            color_format,
            None,
        ))
    }

    /// Same as [`Self::new_with_format`] on an already-selected
    /// [`OffscreenPainter`] so multiple mounts share one GPU device or CPU
    /// engine without creating one per runtime.
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "forwards painter, environment, view builder, geometry, style, font policy, and capture format"
    )]
    pub fn new_on_painter_with_format(
        painter: impl Into<OffscreenPainter>,
        env: Environment,
        content: impl ViewBuilder,
        width: u32,
        height: u32,
        style: impl Style,
        family_resolution: FontFamilyResolution,
        color_format: HeadlessColorFormat,
    ) -> Self {
        let window = root_window(default_window(content), &env);
        Self::on_painter(
            painter.into(),
            env,
            window,
            width,
            height,
            Rc::new(style),
            family_resolution,
            color_format,
            None,
        )
    }

    /// Same as [`Self::new`] around a caller-built [`Window`] — the mount the
    /// window runner performs.
    ///
    /// `Self::new` mounts a synthetic default window, so the application's own
    /// `Window` — its `frame`, `state`, `min_size`/`max_size`, title, and
    /// background — is the runtime's: the viewport writes `Window::frame` at
    /// mount and on every `Moved`/`Resized` event land on the app's binding,
    /// and content reading the app's frame binding (a responsive layout, a
    /// `when()` keyed on width, a size derived from the window) agrees with the
    /// window runner for the same tree.
    ///
    /// # Errors
    /// [`PainterUnavailable`], as [`Self::new`].
    pub fn new_with_window<C: ViewBuilder, T: WindowToolbar>(
        env: Environment,
        window: Window<C, T>,
        width: u32,
        height: u32,
        style: impl Style,
        family_resolution: FontFamilyResolution,
    ) -> Result<Self, PainterUnavailable> {
        Self::new_with_window_and_format(
            env,
            window,
            width,
            height,
            style,
            family_resolution,
            HeadlessColorFormat::SdrSrgb,
        )
    }

    /// Same as [`Self::new_with_window`] with an explicit [`HeadlessColorFormat`].
    ///
    /// # Errors
    /// [`PainterUnavailable`], as [`Self::new`].
    pub fn new_with_window_and_format<C: ViewBuilder, T: WindowToolbar>(
        env: Environment,
        window: Window<C, T>,
        width: u32,
        height: u32,
        style: impl Style,
        family_resolution: FontFamilyResolution,
        color_format: HeadlessColorFormat,
    ) -> Result<Self, PainterUnavailable> {
        Ok(Self::new_with_window_on_painter_and_format(
            OffscreenPainter::select()?,
            env,
            window,
            width,
            height,
            style,
            family_resolution,
            color_format,
        ))
    }

    /// Same as [`Self::new_with_window_and_format`] on an already-selected
    /// [`OffscreenPainter`] so multiple mounts share one GPU device or CPU
    /// engine.
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "internal-style constructor forwarding the painter, window, style, font, and capture format configuration"
    )]
    pub fn new_with_window_on_painter_and_format<C: ViewBuilder, T: WindowToolbar>(
        painter: impl Into<OffscreenPainter>,
        env: Environment,
        window: Window<C, T>,
        width: u32,
        height: u32,
        style: impl Style,
        family_resolution: FontFamilyResolution,
        color_format: HeadlessColorFormat,
    ) -> Self {
        let window = root_window(window, &env);
        Self::on_painter(
            painter.into(),
            env,
            window,
            width,
            height,
            Rc::new(style),
            family_resolution,
            color_format,
            None,
        )
    }

    /// Renders at `scale_factor` physical pixels per logical pixel.
    ///
    /// The layout is unchanged — it stays in logical units — so this only makes
    /// the captured image sharper. A preview meant to be viewed on a `HiDPI`
    /// display should raise this above 1.
    ///
    /// # Panics
    ///
    /// Panics when `scale_factor` is not finite and positive.
    #[must_use]
    pub fn with_scale_factor(mut self, scale_factor: f64) -> Self {
        self.set_scale_factor(scale_factor);
        self
    }

    /// Moves the display onto a new scale factor mid-run: a window dragged
    /// between monitors of different densities reports a scale change, and
    /// the runtime rebuilds its scale-dependent state — capture chains and
    /// other texel-parameterized content — for the frames after this call.
    /// A new scale wakes the window the way a host's scale change does: the
    /// next pump refreshes and renders at it, so the change never waits on
    /// unrelated work to reach the scene.
    ///
    /// A `scale_factor` that is not finite and positive is reported as a
    /// contract violation and ignored: the window keeps its scale factor.
    pub fn set_scale_factor(&mut self, scale_factor: f64) {
        let before = self.inner.runtime.platform.scale_factor();
        self.inner.runtime.platform.set_scale_factor(scale_factor);
        let after = self.inner.runtime.platform.scale_factor();
        if after.to_bits() != before.to_bits() {
            self.inner.runtime.request_refresh();
            self.inner.runtime.request_redraw();
            // Popup windows already mounted follow the main window's scale
            // the same way: the surface reallocates and the next pump
            // refreshes and renders at it.
            for popup in &mut self.inner.popup_windows {
                popup.platform.set_scale_factor(after);
                popup.request_refresh();
                popup.request_redraw();
            }
        }
    }

    /// Returns whether captured snapshots expand beyond the main window's
    /// bounds to include open popup windows that overflow them.
    #[must_use]
    pub fn expand_snapshot_for_popups(&self) -> bool {
        self.inner.expand_snapshot_for_popups
    }

    /// Controls whether captured snapshots expand beyond the main window's
    /// bounds to include open popup windows that overflow them.
    ///
    /// When `false` (the default), snapshots always match the main window's
    /// physical dimensions and popup pixels outside it are clipped. When
    /// `true`, the snapshot canvas expands to the union of the main window and
    /// every open popup window, leaving areas outside all windows transparent.
    pub fn set_expand_snapshot_for_popups(&mut self, expand: bool) {
        self.inner.expand_snapshot_for_popups = expand;
    }

    /// Creates a headless runtime for `WaterUI` test hosts.
    ///
    /// It selects its adapter exactly as [`Self::new`] does; what differs is
    /// that it resolves font families strictly
    /// ([`FontFamilyResolution::Strict`]): a named family the collection
    /// cannot resolve fails the shape naming it, so a style package's missing
    /// fonts fail the test instead of silently substituting a face.
    ///
    /// # Panics
    /// Panics when the selected painter cannot render on this host: a test
    /// host cannot run without one.
    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub fn new_for_tests(
        env: Environment,
        content: impl ViewBuilder,
        width: u32,
        height: u32,
        style: impl crate::Style,
    ) -> Self {
        Self::new_for_tests_with_format(
            env,
            content,
            width,
            height,
            style,
            HeadlessColorFormat::SdrSrgb,
        )
    }

    /// Same as [`Self::new_for_tests`] with an explicit [`HeadlessColorFormat`].
    ///
    /// # Panics
    /// Panics when the selected painter cannot render on this host.
    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub fn new_for_tests_with_format(
        env: Environment,
        content: impl ViewBuilder,
        width: u32,
        height: u32,
        style: impl Style,
        color_format: HeadlessColorFormat,
    ) -> Self {
        let window = root_window(default_window(content), &env);
        Self::on_painter(
            OffscreenPainter::for_tests(),
            env,
            window,
            width,
            height,
            Rc::new(style),
            FontFamilyResolution::Strict,
            color_format,
            None,
        )
    }

    /// Same as [`Self::new_for_tests`] around a caller-built [`Window`], so a
    /// test can exercise window-level properties a plain content builder
    /// cannot express — a translucent [`Window::background`], for one.
    ///
    /// # Panics
    /// Panics when the selected painter cannot render on this host, as
    /// [`Self::new_for_tests`].
    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub fn new_for_tests_with_window<
        C: ViewBuilder,
        T: waterui_backend_core::window::WindowToolbar,
    >(
        env: Environment,
        window: Window<C, T>,
        width: u32,
        height: u32,
        style: impl crate::Style,
    ) -> Self {
        let window = root_window(window, &env);
        Self::on_painter(
            OffscreenPainter::for_tests(),
            env,
            window,
            width,
            height,
            Rc::new(style),
            FontFamilyResolution::Strict,
            HeadlessColorFormat::SdrSrgb,
            None,
        )
    }

    /// Creates a test runtime on an already-selected [`OffscreenPainter`]
    /// (or, with the GPU painter, an `OffscreenGpuContext`, which converts
    /// into one).
    ///
    /// A wgpu device is expensive to request and, on a runner whose only
    /// adapter is a software rasterizer, expensive to hold: a probe that builds
    /// a fresh runtime per sample exhausted the machine requesting one device
    /// per sample. Such a probe selects one painter and passes it to every
    /// runtime. The device or engine is all that is shared — the view tree,
    /// the renderer and the retained scene are still built from scratch per
    /// runtime, so what a measurement observes is unchanged. Family
    /// resolution is strict, as on [`Self::new_for_tests`].
    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub fn new_for_tests_on_context(
        painter: impl Into<OffscreenPainter>,
        env: Environment,
        content: impl ViewBuilder,
        width: u32,
        height: u32,
        style: impl crate::Style,
    ) -> Self {
        Self::new_on_painter_with_format(
            painter,
            env,
            content,
            width,
            height,
            style,
            FontFamilyResolution::Strict,
            HeadlessColorFormat::SdrSrgb,
        )
    }

    #[cfg(feature = "accessibility")]
    fn install_accessibility(
        env: &mut Environment,
    ) -> (
        crate::renderer::accessibility::AccessibilityAnnouncementChannel,
        Rc<Cell<bool>>,
    ) {
        let assistive_tech_active = Rc::new(Cell::new(false));
        let active = Rc::clone(&assistive_tech_active);
        let channel =
            super::install_accessibility_announcer(env, true, Some(Rc::new(move || active.get())));
        (channel, assistive_tech_active)
    }

    /// Prepares a headless host environment before invoking an application
    /// factory (`app(env)`): installs host services, accessibility announcer,
    /// window registries, `ReduceMotion`, `SystemColorScheme`, framework
    /// baseline derivations, `style.install_tokens`, caller `env` overlays,
    /// and application resources.
    #[doc(hidden)]
    #[must_use]
    pub fn prepare_app_env(
        caller_env: &Environment,
        style: &impl Style,
    ) -> (Environment, PreparedHeadlessState) {
        let appearance = waterui_controls::theme::installed_system_color_scheme(caller_env)
            .unwrap_or_else(|| {
                nami::Computed::constant(waterui_controls::theme::ColorScheme::Light)
            });
        let mut host_env = Environment::new();
        #[cfg(any(test, hydrolysis_platform_services))]
        install_platform_services(&mut host_env);
        #[cfg(feature = "accessibility")]
        let (announcement_channel, assistive_tech_active) =
            Self::install_accessibility(&mut host_env);
        install_window_registries::<crate::text::ParleyEngine>(&mut host_env);
        #[cfg(feature = "menu")]
        host_env.insert(HydrolysisTextContextMenuMode::Overlay);
        host_env.insert(ReduceMotion::default());
        let mut env =
            crate::theme::assemble_app_environment(host_env, caller_env, Some(style), appearance);
        waterui_backend_core::install_application_resources(&mut env);
        (
            env,
            PreparedHeadlessState {
                #[cfg(feature = "accessibility")]
                announcement_channel,
                #[cfg(feature = "accessibility")]
                assistive_tech_active,
            },
        )
    }

    fn install_view_only_env(env: &mut Environment, style: &dyn Style) -> PreparedHeadlessState {
        #[cfg(any(test, hydrolysis_platform_services))]
        install_platform_services(env);
        #[cfg(feature = "accessibility")]
        let (announcement_channel, assistive_tech_active) = Self::install_accessibility(env);
        install_window_registries::<crate::text::ParleyEngine>(env);
        #[cfg(feature = "menu")]
        env.insert(HydrolysisTextContextMenuMode::Overlay);
        // A headless host has no platform appearance: the scheme is Light
        // unless the caller or application installs its own.
        let _ = env.get_or_insert_with::<ReduceMotion, _>(Default::default);
        let appearance = waterui_controls::theme::installed_system_color_scheme(env)
            .unwrap_or_else(|| {
                nami::Computed::constant(waterui_controls::theme::ColorScheme::Light)
            });
        crate::theme::install_theme_tokens(env, Some(style), appearance);
        PreparedHeadlessState {
            #[cfg(feature = "accessibility")]
            announcement_channel,
            #[cfg(feature = "accessibility")]
            assistive_tech_active,
        }
    }

    /// Mounts an application window using the `parts.env` returned by `app(env)`
    /// after [`Self::prepare_app_env`], without re-running `install_theme_tokens`.
    #[doc(hidden)]
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "internal constructor forwarding painter, prepared env/state, window, style, font, and capture format"
    )]
    pub fn new_with_prepared_window_on_painter_and_format<C: ViewBuilder, T: WindowToolbar>(
        painter: impl Into<OffscreenPainter>,
        env: Environment,
        prepared: PreparedHeadlessState,
        window: Window<C, T>,
        width: u32,
        height: u32,
        style: impl Style,
        family_resolution: FontFamilyResolution,
        color_format: HeadlessColorFormat,
    ) -> Self {
        let window = root_window(window, &env);
        Self::on_painter(
            painter.into(),
            env,
            window,
            width,
            height,
            Rc::new(style),
            family_resolution,
            color_format,
            Some(prepared),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "internal constructor forwarding the runtime's window, painter, style, font, and capture format configuration"
    )]
    fn on_painter(
        painter: OffscreenPainter,
        mut env: Environment,
        window: RootWindow<crate::text::ParleyEngine>,
        width: u32,
        height: u32,
        style: Rc<dyn crate::Style>,
        family_resolution: FontFamilyResolution,
        color_format: HeadlessColorFormat,
        prepared: Option<PreparedHeadlessState>,
    ) -> Self {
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
        ) = (super::init_global_executor(), None);
        waterui_backend_core::install_application_resources(&mut env);
        #[cfg(hydrolysis_inspector)]
        waterui_backend_core::inspector::install(&mut env, inspector);
        let pending_window_queue = Rc::new(RefCell::new(Vec::new()));
        let prepared =
            prepared.unwrap_or_else(|| Self::install_view_only_env(&mut env, style.as_ref()));
        #[cfg(feature = "accessibility")]
        let (announcement_channel, assistive_tech_active) = (
            prepared.announcement_channel,
            prepared.assistive_tech_active,
        );
        #[cfg(not(feature = "accessibility"))]
        let _ = prepared;
        let theme: Rc<dyn crate::theme::WidgetTheme> =
            crate::theme::resolve_runtime_style(&mut env, style);
        let fonts = crate::text::fonts::native_collection(&env);
        fonts.clone().install(&mut env);
        let _ = tracing_subscriber::fmt()
            .with_env_filter(waterui_backend_core::log::env_filter())
            .with_writer(std::io::stderr)
            .try_init();
        let local_executor = HeadlessMainThreadExecutor::thread_shared();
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

        window.arm_close_requests(&env);

        let mut platform = HeadlessPlatformWindow::on_painter_with_format(
            &painter,
            width.max(1),
            height.max(1),
            color_format,
        );
        platform.apply_properties(&window);
        let mut renderer = HydrolysisRenderer::with_engine(
            Rc::clone(&theme),
            ParleyEngine::from_collection(&fonts, family_resolution),
        );
        #[cfg(waterui_feature = "capture")]
        renderer.set_offscreen_painter(&painter, family_resolution);
        renderer.set_window_id(
            env.get::<crate::renderer::WindowIdentities>()
                .expect("install_window_registries seeds WindowIdentities")
                .mint_window_id(),
        );
        renderer.set_window_closable(window.is_closable());
        install_core_window_openers(&mut renderer, queue_window_opener(&pending_window_queue));
        let runtime = RuntimeWindow::new_painted(
            window,
            platform,
            renderer,
            RenderDiagnosticsConfig {
                enabled: false,
                interval: Duration::from_secs(1),
                slow_frame_threshold_override: None,
            },
            &env,
        );

        Self {
            inner: std::mem::ManuallyDrop::new(HeadlessRuntimeInner {
                env,
                runtime,
                pending_window_queue,
                popup_windows: Vec::new(),
                theme,
                fonts,
                family_resolution,
                _executor_teardown: DrainExecutorOnDrop::new(local_executor.clone()),
                _gpu_reclaim: ReclaimGpuOnDrop(painter.clone()),
                _main_thread_context: main_thread_context,
                painter,
                color_format,
                expand_snapshot_for_popups: false,
                local_executor,
                #[cfg(feature = "accessibility")]
                announcement_channel,
                #[cfg(feature = "accessibility")]
                assistive_tech_active,
            }),
        }
    }

    fn create_popup_runtime(
        &self,
        window: RootWindow<crate::text::ParleyEngine>,
    ) -> RuntimeWindow<HeadlessPlatformWindow, crate::text::ParleyEngine> {
        let frame = crate::platform::validated_window_frame(window.frame().snapshot());
        let width = crate::num_cast::f32_as_u32(frame.width().max(1.0));
        let height = crate::num_cast::f32_as_u32(frame.height().max(1.0));
        let mut platform = HeadlessPlatformWindow::on_painter_with_format(
            &self.inner.painter,
            width,
            height,
            self.inner.color_format,
        );
        // The vended window's host reports the same touch-gesture
        // parameters the main window's does: a `set_touch_scroll_config`
        // call applies to every window the runtime owns.
        platform
            .touch_scroll_config
            .set(self.inner.runtime.platform.touch_scroll_config.get());
        // A popup renders at the main window's scale factor: `apply_properties`
        // below allocates its surface from the logical frame at that scale.
        platform.set_scale_factor(self.inner.runtime.platform.scale_factor());
        platform.apply_properties(&window);
        let mut renderer = HydrolysisRenderer::with_engine(
            Rc::clone(&self.inner.theme),
            ParleyEngine::from_collection(&self.inner.fonts, self.inner.family_resolution),
        );
        #[cfg(waterui_feature = "capture")]
        renderer.set_offscreen_painter(&self.inner.painter, self.inner.family_resolution);
        renderer.set_window_id(
            self.inner
                .env
                .get::<crate::renderer::WindowIdentities>()
                .expect("install_window_registries seeds WindowIdentities")
                .mint_window_id(),
        );
        renderer.set_window_closable(window.is_closable());
        install_core_window_openers(
            &mut renderer,
            queue_window_opener(&self.inner.pending_window_queue),
        );
        window.arm_close_requests(&self.inner.env);
        RuntimeWindow::new_painted(
            window,
            platform,
            renderer,
            RenderDiagnosticsConfig {
                enabled: false,
                interval: Duration::from_secs(1),
                slow_frame_threshold_override: None,
            },
            &self.inner.env,
        )
    }

    fn mount_pending_popup_windows(&mut self) {
        let pending = self
            .inner
            .pending_window_queue
            .borrow_mut()
            .drain(..)
            .collect::<Vec<_>>();
        for window in pending {
            let popup = self.create_popup_runtime(window);
            self.inner.popup_windows.push(popup);
        }
    }

    /// Queues an input event for the next pump.
    ///
    /// A real windowing system delivers positional input to the topmost
    /// window under the point: a mounted popup — a `.context_menu` floating
    /// over the main window — owns the presses inside its frame, translated
    /// to window-local coordinates before the popup sees them. Events outside
    /// every popup frame keep landing on the main window's queue.
    pub fn push_input_event(&mut self, event: InputEvent) {
        if let Some((x, y)) = event_position(&event) {
            // The last mounted popup is the topmost one.
            for popup in self.inner.popup_windows.iter_mut().rev() {
                let frame =
                    crate::platform::validated_window_frame(popup.window.frame().snapshot());
                let (fx, fy) = (frame.x(), frame.y());
                if x >= fx && x < fx + frame.width() && y >= fy && y < fy + frame.height() {
                    popup
                        .platform
                        .push_event(translate_input_event(event, fx, fy));
                    return;
                }
            }
        }
        self.inner.runtime.platform.push_event(event);
    }

    /// Sets the pointer position the host reports when asked — independent
    /// of the events it has delivered.
    ///
    /// An OS file drag carries no coordinates, and some platforms suppress
    /// cursor events while the drag owns the pointer; this models a host
    /// that still knows where the pointer is, so the runner's platform query
    /// has an answer.
    pub fn set_pointer_position(&mut self, position: Option<(f32, f32)>) {
        self.inner.runtime.platform.pointer_position = position;
    }

    /// Requests a repaint on the headless window.
    pub fn request_redraw(&mut self) {
        self.inner.runtime.request_redraw();
        self.inner
            .runtime
            .renderer
            .frame_work_counters_mut()
            .host_wakeups += 1;
    }

    /// The adapter and device this runtime renders on — attribution for a
    /// `frame-profile` report, including whether the device was opened with
    /// `TIMESTAMP_QUERY`. `None` when the runtime renders on the CPU painter.
    #[cfg(all(feature = "frame-profile", hydrolysis_gpu_painter))]
    #[must_use]
    pub fn gpu_identity(&self) -> Option<crate::GpuIdentity> {
        match self.inner.runtime.platform.inner.surface_ref() {
            HeadlessSurface::Gpu(surface) => Some(crate::GpuIdentity::new(
                surface.adapter().get_info(),
                surface.adapter().features(),
                surface.device().features(),
            )),
            #[cfg(hydrolysis_cpu_painter)]
            HeadlessSurface::Cpu(_) => None,
        }
    }

    /// Performs an accessibility action against the merged tree.
    ///
    /// Popup-window node ids are shifted into their own stride in the merged
    /// update (see `SemanticCore::take_merged_accessibility_tree_update`),
    /// so a request whose target lands in a popup's range demuxes back to that
    /// window's core — the action targets (a menu item's activation, a picker
    /// row's selection) live there. Returns whether the action changed state,
    /// in which case the next pump re-emits.
    ///
    /// A request that targets the node of a popup window that is already
    /// closed is a contract violation by the caller: the action is declined.
    #[cfg(feature = "accessibility")]
    pub fn perform_accessibility_action(&mut self, request: AccessibilityActionRequest) -> bool {
        let inner = &mut *self.inner;
        // Popup ranges are the shared `WINDOW_ID_STRIDE` the merge assigns.
        let target = request.target_node.0;
        let (window, request) = if target >= WINDOW_ID_STRIDE {
            let index = target / WINDOW_ID_STRIDE - 1;
            let Some(popup) = inner
                .popup_windows
                .get_mut(crate::num_cast::u64_as_usize(index))
            else {
                contract_violation!(
                    "hydrolysis headless runtime: accessibility action {:?} targets closed popup \
                     node {target}; the action is declined",
                    request.action
                );
                return false;
            };
            let mut request = request;
            request.target_node = accesskit::NodeId(target % WINDOW_ID_STRIDE);
            (popup, request)
        } else {
            (&mut inner.runtime, request)
        };
        #[cfg(any(feature = "menu", feature = "color-picker"))]
        let action_env = &inner.env.extending(runtime_window_origin(window));
        #[cfg(not(any(feature = "menu", feature = "color-picker")))]
        let action_env = &inner.env;
        let changed = window
            .renderer
            .handle_accessibility_action(request, action_env);
        if changed {
            window.request_refresh();
            window.request_redraw();
            window.renderer.frame_work_counters_mut().host_wakeups += 1;
        }
        changed
    }

    /// The accessibility tree of every open window, merged the same way a
    /// pump publishes it — a read-only query: pending per-window updates are
    /// included but stay pending for the next pump to publish, so the pump's
    /// "the tree changed" signal is untouched. Popups keep the id stride the
    /// published merge assigns. `None` when no window has ever produced a
    /// tree.
    #[cfg(feature = "accessibility")]
    pub fn accessibility_tree(&mut self) -> Option<AccessibilityTreeUpdate> {
        let inner = &mut *self.inner;
        inner
            .runtime
            .renderer
            .accessibility_tree(
                inner
                    .popup_windows
                    .iter_mut()
                    .map(|popup| &mut *popup.renderer),
            )
            .map(|merged| merged.tree_update)
    }

    /// Returns every announcement submitted through
    /// [`AccessibilityAnnouncer`](waterui_accessibility::AccessibilityAnnouncer)
    /// so far in this headless session.
    #[cfg(feature = "accessibility")]
    #[must_use]
    pub fn accessibility_announcements(
        &self,
    ) -> Vec<waterui_accessibility::AccessibilityAnnouncement> {
        self.inner.announcement_channel.history()
    }

    /// Drains and returns all announcements submitted through
    /// [`AccessibilityAnnouncer`](waterui_accessibility::AccessibilityAnnouncer)
    /// since the last call.
    #[cfg(feature = "accessibility")]
    #[must_use]
    pub fn take_accessibility_announcements(
        &self,
    ) -> Vec<waterui_accessibility::AccessibilityAnnouncement> {
        self.inner.announcement_channel.take_history()
    }

    /// Controls whether the headless runtime reports assistive technology as
    /// active (for example, to exercise screen-reader snackbar timeout
    /// extension).
    #[cfg(feature = "accessibility")]
    pub fn set_assistive_technology_active(&self, active: bool) {
        self.inner.assistive_tech_active.set(active);
    }

    /// The point a pointer could actually reach inside `node`'s accessibility
    /// bounds.
    ///
    /// Node bounds stay the logical rectangle; visibility is a projection
    /// resolved here, at the point of use (water-rs/waterui#1323 §4). What
    /// projects is the region a pointer can activate: for a node whose
    /// `Click` was delegated by a silenced interaction owner (a `List` row
    /// standing in for its `on_tap` strip), that owner's own hit region and
    /// clip; otherwise the node's logical rectangle intersected with the
    /// clip chain in effect when it registered — either way, intersected with
    /// the window bounds (water-rs/waterui#1323 §5). The requested spot is
    /// clamped into the visible fragment. The callers that must produce a
    /// real point — a testing `tap_at`, an automation `pointer tap` —
    /// resolve through this query instead of the bounds' centre, which may
    /// sit inside a clipped region where nothing can be hit
    /// (water-rs/hydrolysis#27). A node with no visible fragment fails with
    /// [`AccessibilityActivationPointError::EmptyFragment`]; an off-screen
    /// point is never returned.
    ///
    /// `(x_fraction, y_fraction)` pick a spot inside the projected region —
    /// `0.5, 0.5` is its centre.
    ///
    /// Popup-window node ids are shifted into their own stride in the merged
    /// update the same way [`Self::perform_accessibility_action`] demultiplexes
    /// them back: a target in a popup's range resolves on that window's core —
    /// its own clip and window bounds — and translates the result by the
    /// popup frame's origin, so the returned point sits in the merged
    /// coordinates a pointer tap pushed to this runtime resolves against.
    /// A shifted id for a closed popup fails with
    /// [`AccessibilityActivationPointError::NoNode`].
    ///
    /// # Errors
    /// Returns [`AccessibilityActivationPointError::NoNode`] when the id
    /// resolves to a closed popup or no window holds it, and
    /// [`AccessibilityActivationPointError::NoBounds`] or
    /// [`AccessibilityActivationPointError::EmptyFragment`] when the node has
    /// no projected region.
    #[cfg(feature = "accessibility")]
    pub fn accessibility_activation_point(
        &self,
        node_id: accesskit::NodeId,
        x_fraction: f64,
        y_fraction: f64,
    ) -> Result<kurbo::Point, AccessibilityActivationPointError> {
        // Popup ranges are the shared `WINDOW_ID_STRIDE` the merge assigns.
        let target = node_id.0;
        if target >= WINDOW_ID_STRIDE {
            let index = target / WINDOW_ID_STRIDE - 1;
            let Some(popup) = self
                .inner
                .popup_windows
                .get(crate::num_cast::u64_as_usize(index))
            else {
                return Err(AccessibilityActivationPointError::NoNode);
            };
            let point = popup.renderer.accessibility_activation_point(
                accesskit::NodeId(target % WINDOW_ID_STRIDE),
                x_fraction,
                y_fraction,
            )?;
            let frame = crate::platform::validated_window_frame(popup.window.frame().snapshot());
            return Ok(kurbo::Point::new(
                point.x + f64::from(frame.x()),
                point.y + f64::from(frame.y()),
            ));
        }
        self.inner
            .runtime
            .renderer
            .accessibility_activation_point(node_id, x_fraction, y_fraction)
    }

    /// Where the runner would anchor the platform's input-method panel.
    ///
    /// This is the value the runner hands to
    /// [`PlatformWindow::sync_text_input_state`](crate::PlatformWindow::sync_text_input_state)
    /// every frame; a headless host has no panel to place, so tests read it
    /// from here.
    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub fn focused_text_input_state(&self) -> Option<crate::platform::TextInputState> {
        self.inner.runtime.renderer.focused_text_input_state()
    }

    /// Replaces where text copy/cut operations write clipboard text, so tests
    /// can assert copied strings deterministically without touching the OS clipboard.
    #[cfg(test)]
    pub(crate) fn set_clipboard_write(
        &mut self,
        clipboard: crate::renderer::text_editing::ClipboardWrite,
    ) {
        self.inner.runtime.renderer.set_clipboard_write(clipboard);
    }

    #[cfg(feature = "accessibility")]
    /// Clears UI focus; returns whether focus changed.
    pub fn clear_ui_focus(&mut self) -> bool {
        let changed = self.inner.runtime.renderer.clear_ui_focus();
        if changed {
            self.inner.runtime.request_refresh();
            self.inner.runtime.request_redraw();
            self.inner
                .runtime
                .renderer
                .frame_work_counters_mut()
                .host_wakeups += 1;
        }
        changed
    }

    #[cfg(feature = "accessibility")]
    #[must_use]
    /// The accessibility node holding UI focus, if any.
    pub fn focused_ui_node(&self) -> Option<accesskit::NodeId> {
        self.inner.runtime.renderer.focused_ui_node()
    }

    /// Whether the runtime is quiescent: no queued input, no spawned work
    /// awaiting a drain, no pending popup mounts, no window — the main window
    /// or a popup — with a frame still pending, and no renderer-scheduled
    /// semantic work (patches, rebuilds, animations, gesture deadlines,
    /// gliding scrolls) in this window or any popup.
    ///
    /// Visual-only repaint requests (caret blink, the visible-window present
    /// cadence) do not count: they never move semantic state. Work scheduled
    /// entirely outside the runtime — an app future sleeping on a wall-clock
    /// timer, a worker thread that has not yet woken its task — is invisible
    /// here until it wakes, so callers waiting on such work must keep polling
    /// with their own timeout rather than trusting one settled probe.
    #[must_use]
    pub fn is_settled(&self) -> bool {
        self.is_quiescent(PerpetualAnimation::Counts)
    }

    /// [`Self::is_settled`] except that repeat-forever animations (an
    /// indeterminate spinner, a repeating morph) do not count: whether any
    /// work remains that will finish on its own.
    #[must_use]
    pub fn is_settled_except_perpetual(&self) -> bool {
        self.is_quiescent(PerpetualAnimation::Ignored)
    }

    fn is_quiescent(&self, perpetual: PerpetualAnimation) -> bool {
        let scheduled = |renderer: &HydrolysisRenderer<crate::text::ParleyEngine>| match perpetual {
            PerpetualAnimation::Counts => renderer.has_scheduled_semantic_work(),
            PerpetualAnimation::Ignored => renderer.has_finite_semantic_work(),
        };
        !self.inner.runtime.platform.has_pending_events()
            && !self.inner.local_executor.has_pending()
            && self.inner.pending_window_queue.borrow().is_empty()
            && !self.inner.runtime.mode.is_pending_with(perpetual)
            && !scheduled(&self.inner.runtime.renderer)
            && self.inner.popup_windows.iter().all(|popup| {
                !popup.mode.is_pending_with(perpetual)
                    && !popup.platform.has_pending_events()
                    && !scheduled(&popup.renderer)
            })
    }

    /// Blocks until work parked outside the runtime — a timer, a fetch, a
    /// decode on a worker thread — re-queues a task on this runtime's local
    /// executor, returning whether one arrived within `timeout`.
    ///
    /// The event-driven wait for a host that is settled but still waiting on
    /// such work: the next pump drains what arrived.
    #[must_use]
    pub fn wait_for_local_work(&self, timeout: Duration) -> bool {
        self.inner.local_executor.wait_queued(timeout)
    }

    /// Whether a state change has been requested but not yet flushed, so the
    /// semantics this runtime last produced are stale.
    ///
    /// Unlike [`Self::is_settled`] this says nothing about work that keeps
    /// going of its own accord — an animation, a gliding scroll, an armed
    /// gesture deadline. It answers only "is what I last observed still
    /// current?", which is what an observer needs before reading the tree: an
    /// app with a perpetual animation is never settled, but it is very often
    /// up to date.
    #[must_use]
    pub fn has_pending_semantic_update(&self) -> bool {
        self.inner.runtime.mode.is_unapplied_change()
            || self.inner.runtime.renderer.has_pending_semantic_update()
            || self.inner.popup_windows.iter().any(|popup| {
                popup.mode.is_unapplied_change() || popup.renderer.has_pending_semantic_update()
            })
    }

    /// Pumps one frame, capturing a snapshot when `capture_snapshot` is set.
    pub fn pump(&mut self, capture_snapshot: bool) -> HeadlessPumpResult {
        self.pump_at(capture_snapshot, Instant::now())
    }

    /// Pumps one frame without a snapshot.
    pub fn pump_offscreen(&mut self) -> HeadlessPumpResult {
        self.pump_at(false, Instant::now())
    }

    /// Pumps one frame and captures a snapshot.
    pub fn pump_snapshot(&mut self) -> HeadlessPumpResult {
        self.pump_at(true, Instant::now())
    }

    /// The touch-gesture parameters this runtime's host reports — a test's
    /// stand-in for the platform's `ViewConfiguration` push, applied by the
    /// next input dispatch. Every window the host owns reports them:
    /// already-mounted popups are set here, and popups it vends later are
    /// seeded from the main window's platform.
    #[cfg(any(test, feature = "testing"))]
    pub fn set_touch_scroll_config(&mut self, config: crate::platform::TouchScrollConfig) {
        self.inner.runtime.platform.set_touch_scroll_config(config);
        for popup in &mut self.inner.popup_windows {
            popup.platform.set_touch_scroll_config(config);
        }
    }

    /// The input conventions this runtime's host reports — a test's stand-in
    /// for the platform's double-click and paste-shortcut settings, applied by
    /// the next input dispatch.
    #[cfg(any(test, feature = "testing"))]
    pub fn set_input_conventions(&mut self, conventions: crate::platform::InputConventions) {
        self.inner
            .runtime
            .platform
            .set_input_conventions(conventions);
        for popup in &mut self.inner.popup_windows {
            popup.platform.set_input_conventions(conventions);
        }
    }

    /// The environment the runtime renders its windows in, for tests that
    /// read what a frame resolved against — its colour scheme, say.
    #[cfg(all(test, hydrolysis_gpu_painter))]
    pub(crate) fn env(&self) -> &Environment {
        &self.inner.env
    }

    /// The main window's renderer, for tests that assert on frame internals.
    #[cfg(test)]
    pub(crate) fn renderer(&self) -> &HydrolysisRenderer<crate::text::ParleyEngine> {
        &self.inner.runtime.renderer
    }

    /// The main window's renderer mutably — editing-session tests write
    /// projections through it.
    #[cfg(test)]
    pub(crate) fn renderer_mut(&mut self) -> &mut HydrolysisRenderer<crate::text::ParleyEngine> {
        &mut self.inner.runtime.renderer
    }

    /// The `Window` the `index`th mounted popup was built from — the value the
    /// popup machinery emitted — so a test can assert on the window the
    /// platform layer will realize.
    #[cfg(test)]
    pub(crate) fn popup_window(
        &self,
        index: usize,
    ) -> Option<&RootWindow<crate::text::ParleyEngine>> {
        self.inner
            .popup_windows
            .get(index)
            .map(|runtime| runtime.window.as_ref())
    }

    /// Captures the `index`th popup's own rendered frame through
    /// `render_window_with_capture` — the same pump-and-present path the
    /// winit runner drives per frame — rather than the semantic tree or the
    /// composited main-window snapshot.
    #[cfg(test)]
    pub(crate) fn popup_frame(&mut self, index: usize) -> Option<HeadlessSnapshot> {
        let inner = &mut *self.inner;
        let popup = inner.popup_windows.get_mut(index)?;
        render_window_with_capture(popup, &inner.env, FrameReader::Snapshot, &mut || {
            inner.local_executor.drain()
        })
        .snapshot
        .and_then(CapturedSnapshot::into_sdr)
    }

    /// The mounted popup windows' logical frames — where each transient
    /// window was anchored, in the same coordinate space pointer input is
    /// delivered in — in mount order.
    #[cfg(test)]
    pub(crate) fn popup_frames(&self) -> Vec<waterui_core::layout::Rect> {
        self.inner
            .popup_windows
            .iter()
            .map(|popup| crate::platform::validated_window_frame(popup.window.frame().snapshot()))
            .collect()
    }

    /// The open `.context_menu` presentation's drawn frames in hit space —
    /// `(menu, accessory)` — or `None` when no drawn presentation is open.
    /// The drawn menu mounts no popup window, so `popup_frames` stays empty
    /// while it is up.
    #[cfg(test)]
    #[cfg(feature = "menu")]
    pub(crate) fn context_menu_presentation_frames(
        &self,
    ) -> Option<(kurbo::Rect, Option<kurbo::Rect>)> {
        self.inner
            .runtime
            .renderer
            .context_menu_presentation_frames()
    }

    /// The row frames inside the open drawn menu, in hit order — empty when
    /// no drawn presentation is open.
    #[cfg(test)]
    #[cfg(feature = "menu")]
    pub(crate) fn context_menu_row_frames(&self) -> Vec<kurbo::Rect> {
        self.inner.runtime.renderer.context_menu_row_frames()
    }

    /// The drawn frames of the presented `.anchored_overlay` overlays, in hit
    /// order — empty when none is presented.
    #[cfg(test)]
    pub(crate) fn anchored_overlay_frames(&self) -> Vec<kurbo::Rect> {
        self.inner.runtime.renderer.anchored_overlay_frames()
    }

    /// The lifted preview's frame in the open drawn `.context_menu`
    /// presentation — the source's rect unless fitting the stack moved or
    /// cropped it — or `None` when none is open.
    #[cfg(test)]
    #[cfg(feature = "menu")]
    pub(crate) fn context_menu_lift_frame(&self) -> Option<kurbo::Rect> {
        self.inner.runtime.renderer.context_menu_lift_frame()
    }

    /// Digest of the last layout pass's placed bounds — the frame-profile
    /// example's byte-identical layout check.
    #[cfg(feature = "frame-profile")]
    #[must_use]
    pub fn layout_signature(&self) -> Option<u64> {
        self.inner.runtime.renderer.layout_signature()
    }

    #[cfg(test)]
    pub(crate) fn effective_frame_rate_vote(&self) -> Option<waterui_frame_rate::FrameRate> {
        self.inner.runtime.effective_frame_rate_vote()
    }

    #[cfg(test)]
    pub(crate) fn renderer_frame_rate_vote(&self) -> Option<waterui_frame_rate::FrameRate> {
        self.inner.runtime.renderer.frame_rate_vote()
    }

    #[cfg(test)]
    pub(crate) fn frame_instant(&self) -> Instant {
        self.inner.runtime.renderer.frame_instant()
    }

    #[cfg(test)]
    pub(crate) fn set_hidden_for_tests(&mut self, hidden: bool) {
        self.inner.runtime.set_hidden(hidden);
    }

    #[cfg(test)]
    pub(crate) fn mount_stats(&self) -> MountStats {
        self.inner.runtime.renderer.mount_stats()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the function drives one continuous scenario through the renderer; splitting it would obscure the sequence"
    )]
    /// Pumps one frame with the frame instant pinned to `at`.
    ///
    /// # Panics
    ///
    /// Panics if `capture_snapshot` is `true` and asynchronous GPU filter
    /// compilation does not finish within the capture timeout.
    pub fn pump_at(&mut self, capture_snapshot: bool, at: Instant) -> HeadlessPumpResult {
        let inner = &mut *self.inner;
        let frame_started_at = Instant::now();
        inner.runtime.renderer.set_frame_instant(at);
        let executor_before_started_at = Instant::now();
        let drained_before = inner.local_executor.drain();
        let executor_before = executor_before_started_at.elapsed();
        let input_started_at = Instant::now();
        let _ = handle_input_events(&mut inner.runtime, &inner.env);
        let input = input_started_at.elapsed();
        let animation_started_at = Instant::now();
        if !inner.runtime.is_hidden() {
            inner.runtime.renderer.tick_animation_frames();
        }
        let _ = advance_runtime(&mut inner.runtime, &inner.env, at);
        let animation = animation_started_at.elapsed();
        self.mount_pending_popup_windows();
        let inner = &mut *self.inner;
        if matches!(inner.runtime.engine_next, crate::renderer::Next::At { time, .. } if time <= at)
        {
            inner.runtime.request_redraw();
        }
        for popup in &mut inner.popup_windows {
            popup.renderer.set_frame_instant(at);
            let _ = handle_input_events(popup, &inner.env);
            if !popup.is_hidden() {
                popup.renderer.set_frame_instant(at);
                popup.renderer.tick_animation_frames();
            }
            let _ = advance_runtime(popup, &inner.env, at);
            if matches!(popup.engine_next, crate::renderer::Next::At { time, .. } if time <= at) {
                popup.request_redraw();
            }
        }
        // A popup whose state flipped `Closed` — its menu group dismissed it
        // — leaves the merged tree. Flag the main window so the update
        // re-emits without it.
        if inner.popup_windows.iter().any(|popup| {
            popup.window.state().snapshot() == waterui_backend_core::window::WindowState::Closed
        }) {
            inner.popup_windows.retain(|popup| {
                popup.window.state().snapshot() != waterui_backend_core::window::WindowState::Closed
            });
            inner.runtime.request_refresh();
            inner.runtime.request_redraw();
            inner
                .runtime
                .renderer
                .frame_work_counters_mut()
                .host_wakeups += 1;
        }
        let should_render = capture_snapshot
            || inner.runtime.mode.is_pending()
            || inner.runtime.platform.take_redraw_request();
        let mut render_result = should_render.then(|| {
            let _ = inner.runtime.platform.take_redraw_request();
            let mut result = render_window_with_capture(
                &mut inner.runtime,
                &inner.env,
                FrameReader::headless(capture_snapshot),
                &mut || inner.local_executor.drain(),
            );
            #[cfg(hydrolysis_cherenkov)]
            if capture_snapshot && result.failed.is_none() && !inner.runtime.platform.device_lost()
            {
                let mut any_rebuilt = result.rebuilt;
                let mut accumulated_work = result.profile.counters().frame_work();
                let deadline = Instant::now() + Duration::from_secs(30);
                while inner.runtime.renderer.pending_filter_count() > 0 {
                    #[cfg(hydrolysis_gpu_painter)]
                    let waited_shaders = inner.runtime.renderer.wait_pending_shaders();
                    #[cfg(not(hydrolysis_gpu_painter))]
                    let waited_shaders = false;
                    if !waited_shaders {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        assert!(
                            !remaining.is_zero(),
                            "headless snapshot timed out waiting for {} pending filter(s)",
                            inner.runtime.renderer.pending_filter_count(),
                        );
                        let _ = inner.runtime.platform.wait_for_redraw(remaining);
                    }
                    result = render_window_with_capture(
                        &mut inner.runtime,
                        &inner.env,
                        FrameReader::headless(true),
                        &mut || inner.local_executor.drain(),
                    );
                    any_rebuilt |= result.rebuilt;
                    accumulated_work.accumulate(result.profile.counters().frame_work());
                    if result.failed.is_some() || inner.runtime.platform.device_lost() {
                        break;
                    }
                }
                result.rebuilt = any_rebuilt;
                *result.profile.counters_mut().frame_work_mut() = accumulated_work;
            }
            result
        });
        // The popup renders below can rebuild too; `rebuilt` reports the OR
        // of every pass this pump ran, not only the main window's render.
        let mut rebuilt = render_result.as_ref().is_some_and(|result| result.rebuilt);
        // The pump's profile is the main window's frame: a capture's readback
        // ran inside that same render — queued after the frame's submissions
        // on the same queue — and the popup passes below only composite their
        // snapshots into it.
        let rendered_profile = render_result.as_ref().map(|result| result.profile);
        // A window whose surface failed for good reports it here, so a
        // missing snapshot names its cause.
        let mut failure = render_result
            .as_mut()
            .and_then(|result| result.failed.take());
        // A device lost under the frame skipped it — or, lost after its
        // readback, left a complete snapshot — and the next pump recovers it.
        let mut device_lost = render_result.is_some() && inner.runtime.platform.device_lost();
        // A popup window pumps its scene the way the main window does: the
        // scene pump is where its retained tree — and with it the window's
        // accessibility update — is built. A popup that only ever rendered on
        // capture frames would composite into snapshots yet never reach the
        // merged tree, so an open popup gets a frame whenever its own work is
        // pending, while readback stays limited to the frames that composite
        // it into a snapshot.
        let mut popup_snapshots = Vec::new();
        for (popup_index, popup) in inner.popup_windows.iter_mut().enumerate() {
            let composite = capture_snapshot
                && render_result
                    .as_ref()
                    .is_some_and(|result| result.snapshot.is_some());
            let redraw_requested = popup.platform.take_redraw_request();
            if !(composite || popup.mode.is_pending() || redraw_requested) {
                continue;
            }
            let mut popup_result = render_window_with_capture(
                popup,
                &inner.env,
                FrameReader::headless(composite),
                &mut || inner.local_executor.drain(),
            );
            #[cfg(hydrolysis_cherenkov)]
            if composite && popup_result.failed.is_none() && !popup.platform.device_lost() {
                let mut any_rebuilt = popup_result.rebuilt;
                let deadline = Instant::now() + Duration::from_secs(30);
                while popup.renderer.pending_filter_count() > 0 {
                    #[cfg(hydrolysis_gpu_painter)]
                    let waited_shaders = popup.renderer.wait_pending_shaders();
                    #[cfg(not(hydrolysis_gpu_painter))]
                    let waited_shaders = false;
                    if !waited_shaders {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        assert!(
                            !remaining.is_zero(),
                            "headless popup snapshot timed out waiting for {} pending filter(s)",
                            popup.renderer.pending_filter_count(),
                        );
                        let _ = popup.platform.wait_for_redraw(remaining);
                    }
                    popup_result = render_window_with_capture(
                        popup,
                        &inner.env,
                        FrameReader::headless(true),
                        &mut || inner.local_executor.drain(),
                    );
                    any_rebuilt |= popup_result.rebuilt;
                    if popup_result.failed.is_some() || popup.platform.device_lost() {
                        break;
                    }
                }
                popup_result.rebuilt = any_rebuilt;
            }
            rebuilt |= popup_result.rebuilt;
            if failure.is_none() {
                failure = popup_result.failed;
            }
            let popup_lost = popup.platform.device_lost();
            device_lost |= popup_lost;
            if let Some(popup_snapshot) = popup_result.snapshot {
                popup_snapshots.push((
                    popup_index,
                    crate::platform::validated_window_frame(popup.window.frame().snapshot()),
                    popup_snapshot,
                ));
            } else if composite && popup_lost {
                // The popup's frame was skipped with its device: a main
                // snapshot without it is not this frame, so the capture
                // carries none and the next pump captures again.
                if let Some(result) = render_result.as_mut() {
                    result.snapshot = None;
                }
            }
        }
        if let Some(snapshot) = render_result
            .as_mut()
            .and_then(|result| result.snapshot.as_mut())
        {
            let scale_factor = inner.runtime.platform.scale_factor();
            composite_popup_snapshots(
                snapshot,
                &popup_snapshots,
                scale_factor,
                inner.expand_snapshot_for_popups,
            );
        }
        let executor_after_started_at = Instant::now();
        let drained_after = inner.local_executor.drain();
        let executor_after = executor_after_started_at.elapsed();

        let mut profile = rendered_profile
            .or_else(|| render_result.as_ref().map(|result| result.profile))
            .unwrap_or_default();
        if render_result.is_some() {
            // The renderer's frame-work counters are sampled after the frame's
            // render and its readback have both submitted on the same queue,
            // so they cover all the GPU work this pump ran for it. The frame's
            // own snapshot already left the profile inside the render pump —
            // the tail drained here is the work that ran after it (the
            // readback's own submissions), which joins the same frame's count.
            profile
                .counters_mut()
                .frame_work_mut()
                .accumulate(inner.runtime.renderer.take_frame_work_counters());
        }
        profile.phases_mut().set_executor_before(executor_before);
        profile.phases_mut().set_input(input);
        profile.phases_mut().set_animation(animation);
        profile.phases_mut().set_executor_after(executor_after);

        #[cfg(feature = "accessibility")]
        let merged = inner
            .runtime
            .renderer
            .take_merged_accessibility_tree_update(
                inner
                    .popup_windows
                    .iter_mut()
                    .map(|popup| &mut *popup.renderer),
            );
        #[cfg(feature = "accessibility")]
        let (tree_update, content_types) = merged
            .map_or((None, AccessibilityContentTypes::new()), |merged| {
                (Some(merged.tree_update), merged.content_types)
            });

        let (snapshot, hdr_snapshot) = match render_result
            .as_mut()
            .and_then(|result| result.snapshot.take())
        {
            Some(CapturedSnapshot::Sdr(snapshot)) => (Some(snapshot), None),
            Some(CapturedSnapshot::Hdr(hdr_snapshot)) => (None, Some(hdr_snapshot)),
            None => (None, None),
        };

        HeadlessPumpResult {
            rebuilt: rebuilt
                || render_result.as_ref().is_some_and(|result| result.rebuilt)
                || drained_before
                || drained_after,
            profile: profile.with_total(frame_started_at.elapsed()),
            #[cfg(feature = "frame-profile")]
            stages: render_result
                .as_ref()
                .map_or_else(crate::renderer::FrameStageTimes::default, |result| {
                    result.stages
                }),
            #[cfg(feature = "accessibility")]
            tree_update,
            #[cfg(feature = "accessibility")]
            content_types,
            snapshot,
            hdr_snapshot,
            failure,
            device_lost,
            #[cfg(feature = "accessibility")]
            ui_focus: inner.runtime.renderer.focused_ui_node(),
        }
    }
}

fn popup_pixel_offset(frame: Rect, scale_factor: f64) -> (i32, i32) {
    // The frame is in logical units and both snapshots are physical pixels:
    // the origin lands on the pixel grid the way the window's own surface
    // size does (`resize_to_logical` rounds the scaled value).
    (
        f64_as_i32((f64::from(frame.x()) * scale_factor).round()),
        f64_as_i32((f64::from(frame.y()) * scale_factor).round()),
    )
}

const fn captured_snapshot_dimensions(snapshot: &CapturedSnapshot) -> (u32, u32) {
    match snapshot {
        CapturedSnapshot::Sdr(snap) => (snap.width(), snap.height()),
        CapturedSnapshot::Hdr(snap) => (snap.width(), snap.height()),
    }
}

fn composite_popup_snapshots(
    snapshot: &mut CapturedSnapshot,
    popup_snapshots: &[(usize, Rect, CapturedSnapshot)],
    scale_factor: f64,
    expand_for_popups: bool,
) {
    if popup_snapshots.is_empty() {
        return;
    }
    let (origin_x, origin_y) = if expand_for_popups {
        let (main_w, main_h) = captured_snapshot_dimensions(snapshot);
        let main_width = i32::try_from(main_w).expect("main width should fit i32");
        let main_height = i32::try_from(main_h).expect("main height should fit i32");
        let mut min_x = 0_i32;
        let mut min_y = 0_i32;
        let mut max_x = main_width;
        let mut max_y = main_height;
        for (_, frame, popup_snapshot) in popup_snapshots {
            let (ox, oy) = popup_pixel_offset(*frame, scale_factor);
            let (pw, ph) = captured_snapshot_dimensions(popup_snapshot);
            let popup_width = i32::try_from(pw).expect("popup width should fit i32");
            let popup_height = i32::try_from(ph).expect("popup height should fit i32");
            min_x = min_x.min(ox);
            min_y = min_y.min(oy);
            max_x = max_x.max(ox.saturating_add(popup_width));
            max_y = max_y.max(oy.saturating_add(popup_height));
        }
        if min_x < 0 || min_y < 0 || max_x > main_width || max_y > main_height {
            let canvas_w = u32::try_from(max_x - min_x).expect("union width should be positive");
            let canvas_h = u32::try_from(max_y - min_y).expect("union height should be positive");
            match snapshot {
                CapturedSnapshot::Sdr(target) => {
                    target.expand_canvas(min_x, min_y, canvas_w, canvas_h);
                }
                CapturedSnapshot::Hdr(target) => {
                    target.expand_canvas(min_x, min_y, canvas_w, canvas_h);
                }
            }
        }
        (min_x, min_y)
    } else {
        (0, 0)
    };
    for (_, frame, popup_snapshot) in popup_snapshots {
        let (ox, oy) = popup_pixel_offset(*frame, scale_factor);
        let offset_x = ox - origin_x;
        let offset_y = oy - origin_y;
        match (&mut *snapshot, popup_snapshot) {
            (CapturedSnapshot::Sdr(target), CapturedSnapshot::Sdr(source)) => {
                composite_popup_snapshot(target, source, offset_x, offset_y);
            }
            (CapturedSnapshot::Hdr(target), CapturedSnapshot::Hdr(source)) => {
                composite_popup_hdr_snapshot(target, source, offset_x, offset_y);
            }
            _ => {
                unreachable!("main window and popup windows share one HeadlessColorFormat")
            }
        }
    }
}

fn composite_popup_snapshot(
    target: &mut HeadlessSnapshot,
    source: &HeadlessSnapshot,
    offset_x: i32,
    offset_y: i32,
) {
    for source_y in 0..source.height() {
        let target_y = offset_y + i32::try_from(source_y).expect("source y should fit i32");
        if target_y < 0
            || target_y >= i32::try_from(target.height()).expect("height should fit i32")
        {
            continue;
        }
        for source_x in 0..source.width() {
            let target_x = offset_x + i32::try_from(source_x).expect("source x should fit i32");
            if target_x < 0
                || target_x >= i32::try_from(target.width()).expect("width should fit i32")
            {
                continue;
            }
            let source_index = ((source_y * source.width() + source_x) * 4) as usize;
            let target_index = ((u32::try_from(target_y).expect("target y should be non-negative")
                * target.width()
                + u32::try_from(target_x).expect("target x should be non-negative"))
                * 4) as usize;
            composite_pixel(
                &mut target.rgba8_mut()[target_index..target_index + 4],
                &source.rgba8()[source_index..source_index + 4],
            );
        }
    }
}

fn composite_pixel(target: &mut [u8], source: &[u8]) {
    let source_alpha = f32::from(source[3]) / 255.0;
    if source_alpha <= 0.0 {
        return;
    }
    let target_alpha = f32::from(target[3]) / 255.0;
    let out_alpha = f32::mul_add(target_alpha, 1.0 - source_alpha, source_alpha);
    for channel in 0..3 {
        let source_channel = f32::from(source[channel]) / 255.0;
        let target_channel = f32::from(target[channel]) / 255.0;
        let out = f32::mul_add(
            target_channel * target_alpha,
            1.0 - source_alpha,
            source_channel * source_alpha,
        ) / out_alpha;
        target[channel] = crate::num_cast::f32_as_u8((out * 255.0).round().clamp(0.0, 255.0));
    }
    target[3] = crate::num_cast::f32_as_u8((out_alpha * 255.0).round().clamp(0.0, 255.0));
}

fn composite_popup_hdr_snapshot(
    target: &mut HeadlessHdrSnapshot,
    source: &HeadlessHdrSnapshot,
    offset_x: i32,
    offset_y: i32,
) {
    for source_y in 0..source.height() {
        let target_y = offset_y + i32::try_from(source_y).expect("source y should fit i32");
        if target_y < 0
            || target_y >= i32::try_from(target.height()).expect("height should fit i32")
        {
            continue;
        }
        for source_x in 0..source.width() {
            let target_x = offset_x + i32::try_from(source_x).expect("source x should fit i32");
            if target_x < 0
                || target_x >= i32::try_from(target.width()).expect("width should fit i32")
            {
                continue;
            }
            let source_index = ((source_y * source.width() + source_x) * 4) as usize;
            let target_index = ((u32::try_from(target_y).expect("target y should be non-negative")
                * target.width()
                + u32::try_from(target_x).expect("target x should be non-negative"))
                * 4) as usize;
            composite_hdr_pixel(
                &mut target.rgba_f32_mut()[target_index..target_index + 4],
                &source.rgba_f32()[source_index..source_index + 4],
            );
        }
    }
}

fn composite_hdr_pixel(target: &mut [f32], source: &[f32]) {
    let source_alpha = source[3].clamp(0.0, 1.0);
    if source_alpha <= 0.0 {
        return;
    }
    let target_alpha = target[3].clamp(0.0, 1.0);
    let out_alpha = target_alpha.mul_add(1.0 - source_alpha, source_alpha);
    if out_alpha <= 0.0 {
        target.copy_from_slice(&[0.0, 0.0, 0.0, 0.0]);
        return;
    }
    for channel in 0..3 {
        let out = (target[channel] * target_alpha)
            .mul_add(1.0 - source_alpha, source[channel] * source_alpha)
            / out_alpha;
        target[channel] = out;
    }
    target[3] = out_alpha;
}

/// The window-local point a positional event carries, if it is one.
const fn event_position(event: &InputEvent) -> Option<(f32, f32)> {
    match event {
        InputEvent::PointerDown { x, y, .. }
        | InputEvent::PointerUp { x, y, .. }
        | InputEvent::PointerMove { x, y, .. }
        | InputEvent::Scroll { x, y, .. }
        | InputEvent::TrackpadPan { x, y, .. }
        | InputEvent::Magnification { x, y, .. }
        | InputEvent::Rotation { x, y, .. } => Some((*x, *y)),
        _ => None,
    }
}

/// Re-expresses a positional event in a mounted window's local coordinate
/// space — the subtraction the windowing system performs before an event
/// reaches the window under the point.
fn translate_input_event(event: InputEvent, dx: f32, dy: f32) -> InputEvent {
    match event {
        InputEvent::PointerDown {
            id,
            kind,
            x,
            y,
            button,
        } => InputEvent::PointerDown {
            id,
            kind,
            x: x - dx,
            y: y - dy,
            button,
        },
        InputEvent::PointerUp {
            id,
            kind,
            x,
            y,
            button,
        } => InputEvent::PointerUp {
            id,
            kind,
            x: x - dx,
            y: y - dy,
            button,
        },
        InputEvent::PointerMove { id, kind, x, y } => InputEvent::PointerMove {
            id,
            kind,
            x: x - dx,
            y: y - dy,
        },
        InputEvent::Scroll {
            x,
            y,
            dx: sx,
            dy: sy,
            is_line_delta,
        } => InputEvent::Scroll {
            x: x - dx,
            y: y - dy,
            dx: sx,
            dy: sy,
            is_line_delta,
        },
        InputEvent::TrackpadPan {
            x,
            y,
            dx: px,
            dy: py,
            phase,
        } => InputEvent::TrackpadPan {
            x: x - dx,
            y: y - dy,
            dx: px,
            dy: py,
            phase,
        },
        InputEvent::Magnification { x, y, delta, phase } => InputEvent::Magnification {
            x: x - dx,
            y: y - dy,
            delta,
            phase,
        },
        InputEvent::Rotation { x, y, delta, phase } => InputEvent::Rotation {
            x: x - dx,
            y: y - dy,
            delta,
            phase,
        },
        other => other,
    }
}

/// Real device-generation coverage for the retained renderer: private to
/// `cfg(test)` so no public API, trait, `testing` helper or export is added.
///
/// The fixture keeps the mounted [`HeadlessRuntime`]'s renderer and view
/// tree, destroys the original wgpu device, and swaps in a platform window
/// bound to a *new* [`OffscreenGpuContext`] — the same shape the platform
/// runner performs when a device is replaced — then drives the normal
/// production `pump_at` path.
#[cfg(all(test, not(target_arch = "wasm32"), hydrolysis_gpu_painter))]
mod generation_tests {
    use super::*;
    use crate::platform::{OffscreenGpuContext, PaintedWindow as _};
    use crate::renderer::tests::{MinimalTestTheme, test_environment};
    use core::time::Duration;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Instant;
    use waterui_core::layout::{Point as LPoint, Rect as LRect, Size as LSize};
    use waterui_core::{AnyView, Binding, handler::AnyViewBuilder};
    use waterui_graphics::canvas::{
        Canvas, Font as CFont, Glyph, GlyphRun, ImageSource, PixelBuffer, PixelFormat, Sampling,
    };
    use waterui_graphics::color::WorkingColor;

    /// Replaces `runtime`'s GPU context: the platform window is rebuilt on
    /// `gpu`'s own context id (its generation's own `SharedEngineState`, fresh
    /// `SceneResources` table) while the retained `HydrolysisRenderer` and
    /// view tree — including every `Weak` table association — carry over
    /// unchanged. Returns the replaced context so the test can drop it last,
    /// matching the runner's own `ReclaimGpuOnDrop` discipline.
    #[expect(
        clippy::used_underscore_binding,
        reason = "the private test replaces the intentionally unread RAII guard when replacing its GPU context"
    )]
    fn replace_gpu_context(
        runtime: &mut HeadlessRuntime,
        gpu: OffscreenGpuContext,
    ) -> OffscreenGpuContext {
        let inner = &mut *runtime.inner;
        let (width, height) = inner.runtime.platform.content_size();
        let painter = OffscreenPainter::Gpu(gpu);
        inner.runtime.platform = HeadlessPlatformWindow::on_painter(&painter, width, height);
        inner
            .runtime
            .platform
            .apply_properties(&inner.runtime.window);
        inner._gpu_reclaim = ReclaimGpuOnDrop(painter.clone());
        match std::mem::replace(&mut inner.painter, painter) {
            OffscreenPainter::Gpu(replaced) => replaced,
            #[cfg(hydrolysis_cpu_painter)]
            OffscreenPainter::Cpu(_) => panic!("the runtime under test renders on the GPU"),
        }
    }

    fn resource_canvas(draws: Rc<Cell<u32>>, trigger: Binding<u32>) -> Canvas {
        let font = CFont::from_bytes(crate::text::fonts::installed_font_bytes("Roboto"), 0);
        let mut pixels = Vec::with_capacity(4 * 4 * 4);
        for index in 0_u8..16 {
            pixels.extend_from_slice(&[255, index * 16, 64, 255]);
        }
        let image = ImageSource::new(PixelBuffer::new(4, 4, PixelFormat::Rgba8, pixels))
            .expect("valid image data");
        Canvas::new(move |cx| {
            let draws = Rc::clone(&draws);
            cx.scope(trigger.clone(), move |cx, _| {
                draws.set(draws.get() + 1);
                cx.fill(
                    LRect::new(LPoint::new(8.0, 8.0), LSize::new(32.0, 16.0)),
                    WorkingColor::new([1.0, 0.0, 0.0, 1.0]),
                );
                let glyphs: Vec<Glyph> = (10_u32..80)
                    .step_by(7)
                    .enumerate()
                    .map(|(i, id)| Glyph {
                        id,
                        x: crate::num_cast::usize_as_f32(i).mul_add(7.0, 8.0),
                        y: 38.0,
                    })
                    .collect();
                cx.glyphs(
                    GlyphRun::new(font.clone(), 16.0, glyphs),
                    WorkingColor::new([0.0, 0.0, 1.0, 1.0]),
                );
                cx.image_sampled(
                    image.clone(),
                    LRect::new(LPoint::new(8.0, 48.0), LSize::new(8.0, 8.0)),
                    Sampling::Nearest,
                );
            });
        })
    }

    /// Where in the capture frame the driver reports the device lost: the
    /// loss is delivered from the frame's `poll`th queue poll, the way a
    /// driver reports a command buffer that hung.
    #[derive(Clone, Copy)]
    enum LossPoll {
        /// The engine render's poll, so the surface acquire sees the loss.
        First,
        /// The snapshot readback's poll, after the frame has rendered.
        Second,
    }

    /// A capture frame whose device dies under it reports the loss with no
    /// snapshot and no terminal failure, and the next pump at the same frame
    /// instant recovers the device and captures.
    fn capture_survives_a_device_lost_mid_frame(poll: LossPoll) {
        let mut runtime = HeadlessRuntime::new_for_tests_on_context(
            OffscreenGpuContext::for_tests(),
            test_environment(),
            AnyViewBuilder::<AnyView>::new(|| AnyView::new(waterui::text!("Device loss"))),
            96,
            32,
            MinimalTestTheme::default(),
        );
        let t0 = Instant::now();
        assert!(
            runtime.pump_at(true, t0).snapshot.is_some(),
            "the first capture renders on the live device"
        );

        // Every submission so far has completed, so a work-done callback
        // registered now runs on the capture frame's first queue poll; one
        // it registers in turn runs on the poll after that.
        let surface = runtime.inner.runtime.platform.surface().gpu();
        let dying = surface.device_loss().clone();
        let report = dying.loss_reporter("hung mid-capture");
        match poll {
            LossPoll::First => surface.queue().on_submitted_work_done(report),
            LossPoll::Second => {
                let queue = surface.queue().clone();
                surface
                    .queue()
                    .on_submitted_work_done(move || queue.on_submitted_work_done(report));
            }
        }

        let at = t0 + Duration::from_millis(16);
        let mut lost = runtime.pump_at(true, at);
        assert!(dying.is_lost(), "the loss landed during the capture frame");
        assert!(
            lost.take_failure().is_none(),
            "one loss is inside the recovery budget"
        );
        assert!(lost.device_lost(), "the pump reports the device loss");
        assert!(
            lost.snapshot.is_none(),
            "a frame whose device died carries no snapshot"
        );
        assert!(
            !lost.profile.counters().rendered(),
            "the frame the loss ended is skipped"
        );

        let mut recovered = runtime.pump_at(true, at);
        assert!(
            recovered.take_failure().is_none(),
            "the recovery pump renders"
        );
        assert!(
            !recovered.device_lost(),
            "the recovery pump renders on a live device"
        );
        let snapshot = recovered
            .take_snapshot()
            .expect("the pump after the loss captures on the recovered device");
        assert_eq!((snapshot.width(), snapshot.height()), (96, 32));
    }

    #[test]
    fn a_device_lost_before_the_capture_acquires_skips_the_frame() {
        capture_survives_a_device_lost_mid_frame(LossPoll::First);
    }

    #[test]
    fn a_device_lost_during_the_capture_readback_skips_the_frame() {
        capture_survives_a_device_lost_mid_frame(LossPoll::Second);
    }

    /// Mounts a resource-registering `Canvas` on a real GPU context,
    /// destroys its device (the asynchronous device-lost callback must
    /// arrive within a bounded observation), swaps in a fresh context, and
    /// verifies the retained content rebuilds its engine state exactly once
    /// on the new table while ordinary frames and captures stay quiet.
    #[test]
    fn device_replacement_rebuilds_scene_resources_once() {
        let draws = Rc::new(Cell::new(0_u32));
        let trigger = Binding::u32(0);
        let gpu_a = OffscreenGpuContext::for_tests();
        let mut runtime = HeadlessRuntime::new_for_tests_on_context(
            gpu_a,
            test_environment(),
            AnyViewBuilder::new({
                let draws = Rc::clone(&draws);
                let trigger = trigger.clone();
                move || AnyView::new(resource_canvas(Rc::clone(&draws), trigger.clone()))
            }),
            96,
            64,
            MinimalTestTheme::default(),
        );
        let t0 = Instant::now();
        runtime.pump_at(true, t0);
        assert_eq!(draws.get(), 1, "first frame draws the canvas once");

        let surface = runtime.inner.runtime.platform.surface().gpu();
        let device_loss = surface.device_loss().clone();
        surface.device().destroy();
        let device = surface.device().clone();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !device_loss.is_lost() && Instant::now() < deadline {
            crate::platform::reclaim_device(&device);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            device_loss.is_lost(),
            "device.destroy() delivered no device-lost callback within 10s of device polls"
        );

        let gpu_b = OffscreenGpuContext::for_tests();
        let _replaced = replace_gpu_context(&mut runtime, gpu_b);

        let mut second = runtime.pump_at(true, t0 + Duration::from_millis(16));
        let snapshot = second.snapshot.take().expect("capture after replacement");
        assert_eq!((snapshot.width(), snapshot.height()), (96, 64));
        let pixel = |x: usize, y: usize| {
            let offset = (y * 96 + x) * 4;
            &snapshot.rgba8()[offset..offset + 4]
        };
        assert!(pixel(24, 16)[0] > 200, "fill renders on the new device");
        assert_eq!(
            pixel(9, 49),
            &[255, 0, 64, 255],
            "registered image texel renders on the replacement device"
        );
        let glyph_ink = (26..42)
            .flat_map(|y| (8..80).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let px = pixel(x, y);
                px[3] > 0 && px[2] > 100 && px[0] < 100 && px[1] < 100
            })
            .count();
        assert!(glyph_ink > 0, "registered font's blue glyphs render");

        let draws_after_replacement = draws.get();
        runtime.pump_at(false, t0 + Duration::from_millis(32));
        runtime.pump_at(true, t0 + Duration::from_millis(48));
        assert_eq!(
            draws.get(),
            draws_after_replacement,
            "later frames retain the recorded canvas on the replacement device"
        );

        trigger.set(1);
        assert!(
            runtime.inner.runtime.renderer.root_is_dirty(),
            "retained signal invalidator requests a frame on the replacement engine"
        );
    }
}

/// The offscreen painter selection of a build with both painters, driven
/// through its seam: the host's hardware-GPU report.
#[cfg(all(test, hydrolysis_both_painters))]
mod painter_selection_tests {
    use super::*;
    use crate::renderer::tests::{MinimalTestTheme, test_environment};
    use waterui_core::{AnyView, handler::AnyViewBuilder};

    /// A host without a hardware GPU takes the CPU painter, and a runtime
    /// on it renders and reads back its frames through the CPU engine —
    /// the main window's surface and the readback are the CPU ones.
    #[test]
    fn a_host_without_a_hardware_gpu_renders_on_the_cpu_painter() {
        let painter = OffscreenPainter::select_with(true)
            .unwrap_or_else(|error| panic!("the CPU painter must open: {error}"));
        assert!(
            matches!(painter, OffscreenPainter::Cpu(_)),
            "a host without a hardware GPU must select the CPU painter, got {painter:?}"
        );
        let mut runtime = HeadlessRuntime::new_for_tests_on_context(
            painter,
            test_environment(),
            AnyViewBuilder::<AnyView>::new(|| AnyView::new(waterui::text!("CPU"))),
            64,
            32,
            MinimalTestTheme::default(),
        );
        assert!(matches!(
            runtime.inner.runtime.platform.inner.surface_ref(),
            HeadlessSurface::Cpu(_)
        ));
        let snapshot = runtime
            .pump_snapshot()
            .into_snapshot()
            .expect("a capture pump reads its frame back");
        assert_eq!((snapshot.width(), snapshot.height()), (64, 32));
        assert_eq!(snapshot.output_alpha(), cherenkov::OutputAlpha::Straight);
        assert_eq!(snapshot.rgba8().len(), 64 * 32 * 4);
    }
}

#[cfg(test)]
mod hdr_capture_tests {
    use super::*;
    use crate::renderer::tests::{MinimalTestTheme, test_environment};
    use cherenkov::OutputAlpha;
    use waterui::{Color, ViewExt as _};
    use waterui_core::AnyView;
    use waterui_core::handler::AnyViewBuilder;

    fn hdr_white_view() -> AnyViewBuilder<AnyView> {
        AnyViewBuilder::new(|| {
            AnyView::new(
                Color::srgb(255, 255, 255)
                    .with_headroom(1.0)
                    .size(32.0, 32.0),
            )
        })
    }

    #[test]
    fn headless_hdr_linear_display_p3_preserves_edr_highlights() {
        let mut runtime = HeadlessRuntime::new_for_tests_with_format(
            test_environment(),
            hdr_white_view(),
            32,
            32,
            MinimalTestTheme::default(),
            HeadlessColorFormat::HdrLinearDisplayP3,
        );
        let result = runtime.pump_snapshot();
        assert!(
            result.snapshot().is_none(),
            "HDR runtime yields hdr_snapshot, not sdr snapshot"
        );
        let hdr = result
            .into_hdr_snapshot()
            .expect("HDR runtime capture must produce HeadlessHdrSnapshot");
        assert_eq!((hdr.width(), hdr.height()), (32, 32));
        assert_eq!(hdr.output_alpha(), OutputAlpha::Straight);
        assert_eq!(hdr.rgba_f32().len(), 32 * 32 * 4);
        assert!(hdr.headroom() > 1.0);
        let max_channel = hdr
            .rgba_f32()
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|px| [px[0], px[1], px[2]])
            .filter(|v| v.is_finite())
            .fold(0.0_f32, f32::max);
        assert!(
            max_channel > 1.5,
            "HeadlessColorFormat::HdrLinearDisplayP3 must preserve >1.0 EDR highlights, got max_channel={max_channel}"
        );
    }

    #[cfg(hydrolysis_both_painters)]
    #[test]
    fn cpu_painter_hdr_linear_display_p3_preserves_edr_highlights() {
        let painter = OffscreenPainter::select_with(true)
            .unwrap_or_else(|error| panic!("the CPU painter must open: {error}"));
        let env = test_environment();
        let window = root_window(default_window(hdr_white_view()), &env);
        let mut runtime = HeadlessRuntime::on_painter(
            painter,
            env,
            window,
            32,
            32,
            Rc::new(MinimalTestTheme::default()),
            FontFamilyResolution::Strict,
            HeadlessColorFormat::HdrLinearDisplayP3,
            None,
        );
        let hdr = runtime
            .pump_snapshot()
            .into_hdr_snapshot()
            .expect("CPU HDR runtime capture must produce HeadlessHdrSnapshot");
        let max_channel = hdr
            .rgba_f32()
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|px| [px[0], px[1], px[2]])
            .filter(|v| v.is_finite())
            .fold(0.0_f32, f32::max);
        assert!(
            max_channel > 1.5,
            "CPU painter HDR capture must preserve >1.0 EDR highlights, got max_channel={max_channel}"
        );
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod engine_next_tests {
    use super::*;
    use crate::renderer::Next;
    use crate::renderer::tests::{MinimalTestTheme, test_environment};
    use core::time::Duration;
    use std::time::Instant;
    use waterui_core::{AnyView, handler::AnyViewBuilder};
    use waterui_frame_rate::FrameRate;

    fn idle_runtime(start: Instant) -> (HeadlessRuntime, Instant) {
        let mut runtime = HeadlessRuntime::new_for_tests(
            test_environment(),
            AnyViewBuilder::<AnyView>::new(|| AnyView::new(waterui::text!("Idle"))),
            64,
            32,
            MinimalTestTheme::default(),
        );
        let mut at = start;
        let mut quiesced = false;
        for _ in 0..16 {
            let result = runtime.pump_at(false, at);
            if runtime.is_settled() && !result.profile().counters().rendered() {
                quiesced = true;
                break;
            }
            at += Duration::from_millis(16);
        }
        assert!(
            quiesced,
            "test runtime never reached an idle non-rendering pump"
        );
        (runtime, at)
    }

    #[test]
    fn pump_at_renders_due_engine_next_without_busy_spinning_future_deadlines() {
        let (mut runtime, t0) = idle_runtime(Instant::now());

        let due_at = t0 + Duration::from_millis(16);
        runtime.inner.runtime.engine_next = Next::At {
            time: due_at,
            rate: FrameRate::FAST,
        };

        let early = runtime.pump_at(false, t0 + Duration::from_millis(8));
        assert!(
            !early.profile().counters().rendered(),
            "a future Next::At deadline must not render before its instant"
        );
        assert!(matches!(runtime.inner.runtime.engine_next, Next::At { .. }));

        let due = runtime.pump_at(false, due_at);
        assert!(
            due.profile().counters().rendered(),
            "a due Next::At deadline must render when at reaches time"
        );
        assert!(matches!(runtime.inner.runtime.engine_next, Next::Idle));

        runtime.set_hidden_for_tests(true);
        runtime.inner.runtime.engine_next = Next::At {
            time: due_at + Duration::from_millis(16),
            rate: FrameRate::FAST,
        };
        let hidden = runtime.pump_at(false, due_at + Duration::from_millis(32));
        assert!(
            !hidden.profile().counters().rendered(),
            "a hidden runtime must not schedule Next::At redraws"
        );

        runtime.set_hidden_for_tests(false);
        let restored = runtime.pump_at(false, due_at + Duration::from_millis(32));
        assert!(
            restored.profile().counters().rendered(),
            "un-hiding the runtime must render the pending Next::At frame"
        );
        assert!(matches!(runtime.inner.runtime.engine_next, Next::Idle));
    }

    #[test]
    fn pump_at_renders_due_popup_engine_next_without_busy_spinning_future_deadlines() {
        let (mut runtime, t0) = idle_runtime(Instant::now());

        let popup = root_window(
            Window::new("", || AnyView::new(waterui::text!("Popup"))),
            &runtime.inner.env,
        );
        runtime.inner.pending_window_queue.borrow_mut().push(popup);
        let mut at = t0 + Duration::from_millis(16);
        for _ in 0..16 {
            let _ = runtime.pump_at(false, at);
            if runtime.inner.popup_windows.len() == 1 && runtime.is_settled() {
                break;
            }
            at += Duration::from_millis(16);
        }
        assert_eq!(runtime.inner.popup_windows.len(), 1);
        assert!(runtime.is_settled(), "popup runtime never settled");

        let settle_at = at + Duration::from_millis(16);
        let _ = runtime.pump_at(false, settle_at);
        assert!(matches!(
            runtime.inner.popup_windows[0].engine_next,
            Next::Idle
        ));

        let due_at = settle_at + Duration::from_millis(16);
        runtime.inner.popup_windows[0].engine_next = Next::At {
            time: due_at,
            rate: FrameRate::FAST,
        };

        let _ = runtime.pump_at(false, settle_at + Duration::from_millis(8));
        assert!(
            matches!(runtime.inner.popup_windows[0].engine_next, Next::At { .. }),
            "a popup window must not render before its Next::At deadline"
        );

        let _ = runtime.pump_at(false, due_at);
        assert!(
            matches!(runtime.inner.popup_windows[0].engine_next, Next::Idle),
            "a popup window must render once at reaches its Next::At deadline"
        );
    }

    #[test]
    fn window_drag_region_triggers_only_on_unclaimed_hittable_primary_press() {
        use crate::platform::{PointerButton, PointerKind};
        use crate::renderer::tests::{MinimalTestTheme, test_environment};
        use waterui::layout::stack::{hstack, vstack};
        use waterui::{Color, ViewExt as _};
        use waterui_core::AnyView;
        use waterui_core::handler::AnyViewBuilder;

        let taps = Rc::new(Cell::new(0_u32));
        let taps_for_view = Rc::clone(&taps);
        let content = AnyViewBuilder::<AnyView>::new(move || {
            let taps_for_tap = Rc::clone(&taps_for_view);
            AnyView::new(
                vstack((
                    hstack((
                        Color::srgb(80, 120, 220)
                            .size(80.0, 48.0)
                            .on_tap(move || taps_for_tap.set(taps_for_tap.get() + 1)),
                        Color::srgb(30, 30, 30).size(160.0, 48.0),
                    ))
                    .spacing(0.0)
                    .size(240.0, 48.0)
                    .window_drag_region(),
                    Color::srgb(50, 50, 50)
                        .size(240.0, 36.0)
                        .window_drag_region()
                        .hittable(false),
                    Color::srgb(20, 20, 20).size(240.0, 36.0),
                ))
                .spacing(0.0),
            )
        });

        let mut runtime = HeadlessRuntime::new_for_tests(
            test_environment(),
            content,
            240,
            120,
            MinimalTestTheme::default(),
        );
        let _ = runtime.pump_offscreen();
        assert_eq!(runtime.inner.runtime.platform.window_drag_requests(), 0);

        let press_and_release =
            |runtime: &mut HeadlessRuntime, x: f32, y: f32, button: PointerButton| {
                runtime.push_input_event(InputEvent::PointerDown {
                    id: 1,
                    x,
                    y,
                    button,
                    kind: PointerKind::Mouse,
                });
                let _ = runtime.pump_offscreen();
                runtime.push_input_event(InputEvent::PointerUp {
                    id: 1,
                    x,
                    y,
                    button,
                    kind: PointerKind::Mouse,
                });
                let _ = runtime.pump_offscreen();
            };

        // 1. Primary press in unclaimed drag region starts native window drag.
        press_and_release(&mut runtime, 160.0, 24.0, PointerButton::Primary);
        assert_eq!(runtime.inner.runtime.platform.window_drag_requests(), 1);

        // 2. Secondary button press inside drag region must not start a window drag.
        press_and_release(&mut runtime, 160.0, 24.0, PointerButton::Secondary);
        assert_eq!(runtime.inner.runtime.platform.window_drag_requests(), 1);

        // 3. Nested interactive child claims the press instead of dragging the window.
        press_and_release(&mut runtime, 40.0, 24.0, PointerButton::Primary);
        assert_eq!(taps.get(), 1);
        assert_eq!(runtime.inner.runtime.platform.window_drag_requests(), 1);

        // 4. Non-hittable drag region does not start a drag.
        press_and_release(&mut runtime, 120.0, 66.0, PointerButton::Primary);
        assert_eq!(runtime.inner.runtime.platform.window_drag_requests(), 1);

        // 5. Press outside any drag region does not start a drag.
        press_and_release(&mut runtime, 120.0, 102.0, PointerButton::Primary);
        assert_eq!(runtime.inner.runtime.platform.window_drag_requests(), 1);
    }

    #[test]
    fn composite_popup_snapshots_expands_union_bounds_for_overflowing_popups() {
        use waterui_core::layout::{Point, Rect, Size};

        let make_rgba8 = |w: u32, h: u32, px: [u8; 4]| {
            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
            for _ in 0..(w * h) {
                rgba.extend_from_slice(&px);
            }
            CapturedSnapshot::Sdr(HeadlessSnapshot::from_parts_for_test(
                w,
                h,
                rgba,
                cherenkov::OutputAlpha::Straight,
            ))
        };

        // Clipped mode keeps main dimensions when popup overflows.
        let mut clipped = make_rgba8(4, 4, [10, 20, 30, 255]);
        let popup_below = make_rgba8(2, 3, [200, 10, 10, 255]);
        let popups = vec![(
            0,
            Rect::new(Point::new(2.0, 3.0), Size::new(2.0, 3.0)),
            popup_below,
        )];
        composite_popup_snapshots(&mut clipped, &popups, 1.0, false);
        let CapturedSnapshot::Sdr(clipped_snap) = clipped else {
            unreachable!();
        };
        assert_eq!((clipped_snap.width(), clipped_snap.height()), (4, 4));

        // Expanded mode grows to the union of main [0..4, 0..4], a popup
        // overflowing bottom-right [2..4, 3..6], and a popup overflowing
        // top-left [-2..0, -1..1]: union is [-2..4, -1..6] => 6x7.
        let mut expanded = make_rgba8(4, 4, [10, 20, 30, 255]);
        let popups = vec![
            (
                0,
                Rect::new(Point::new(2.0, 3.0), Size::new(2.0, 3.0)),
                make_rgba8(2, 3, [200, 10, 10, 255]),
            ),
            (
                1,
                Rect::new(Point::new(-2.0, -1.0), Size::new(2.0, 2.0)),
                make_rgba8(2, 2, [10, 220, 10, 255]),
            ),
        ];
        composite_popup_snapshots(&mut expanded, &popups, 1.0, true);
        let CapturedSnapshot::Sdr(snap) = expanded else {
            unreachable!();
        };
        assert_eq!((snap.width(), snap.height()), (6, 7));
        let pixel = |x: u32, y: u32| -> &[u8] {
            let i = ((y * snap.width() + x) * 4) as usize;
            &snap.rgba8()[i..i + 4]
        };
        // Top-left popup sits at (0, 0) in expanded coordinates.
        assert_eq!(pixel(0, 0), &[10, 220, 10, 255]);
        // Main window sits at (2, 1) in expanded coordinates.
        assert_eq!(pixel(2, 1), &[10, 20, 30, 255]);
        // Bottom-right popup overflow sits at (4, 6) in expanded coordinates.
        assert_eq!(pixel(4, 6), &[200, 10, 10, 255]);
        // Area outside main window and both popups stays transparent.
        assert_eq!(pixel(0, 6), &[0, 0, 0, 0]);
        assert_eq!(pixel(5, 0), &[0, 0, 0, 0]);

        // HDR follows the same union-bounds expansion, preserving headroom.
        let make_hdr = |w: u32, h: u32, px: [f32; 4]| {
            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
            for _ in 0..(w * h) {
                rgba.extend_from_slice(&px);
            }
            CapturedSnapshot::Hdr(HeadlessHdrSnapshot::from_parts_for_test(
                w,
                h,
                rgba,
                2.0,
                cherenkov::OutputAlpha::Straight,
            ))
        };
        let mut hdr = make_hdr(2, 2, [0.5, 0.5, 0.5, 1.0]);
        let hdr_popups = vec![(
            0,
            Rect::new(Point::new(1.0, 2.0), Size::new(2.0, 2.0)),
            make_hdr(2, 2, [1.5, 0.25, 0.0, 1.0]),
        )];
        composite_popup_snapshots(&mut hdr, &hdr_popups, 1.0, true);
        let CapturedSnapshot::Hdr(hdr_snap) = hdr else {
            unreachable!();
        };
        assert_eq!((hdr_snap.width(), hdr_snap.height()), (3, 4));
        assert!((hdr_snap.headroom() - 2.0).abs() < f32::EPSILON);
        let hdr_px = |x: u32, y: u32| -> &[f32] {
            let i = ((y * hdr_snap.width() + x) * 4) as usize;
            &hdr_snap.rgba_f32()[i..i + 4]
        };
        assert_eq!(hdr_px(0, 0), &[0.5, 0.5, 0.5, 1.0]);
        assert_eq!(hdr_px(2, 3), &[1.5, 0.25, 0.0, 1.0]);
        assert_eq!(hdr_px(0, 3), &[0.0, 0.0, 0.0, 0.0]);
    }
}
