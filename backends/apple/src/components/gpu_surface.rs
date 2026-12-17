//! The `gpu_surface` leaf: `Native<GpuView>` and
//! `Native<ExternalFrameView>` as a kit surface view presenting through a
//! `CAMetalLayer` driven by a `CAMetalDisplayLink` — the platform's own
//! presentation primitive.
//!
//! Cherenkov owns content rendering and composition: a
//! [`GpuContentRenderer`] (`ExternalFrameRenderer` for external frames) draws
//! each frame and composites it into the drawable the link delivers. The
//! link is the only drawable source — `nextDrawable` is never called — and
//! it is unpaused only while the surface is attached, effectively visible,
//! in an active scene and has demand. Surfaces also implement the kit's
//! [`CapturableSurface`] so an enclosing capture (`view_effect`,
//! `applied_filter`) can draw their content into its target.

use alloc::boxed::Box;
use alloc::rc::{Rc, Weak};
use alloc::sync::Arc;
use core::cell::{Cell, RefCell};
use core::num::NonZeroU32;

use cocoa_ui::PlatformView;
use cocoa_ui::Retained;
use cocoa_ui::metal_presenter::{DrawableFrame, MetalPresenter};
use nami::watcher::BoxWatcherGuard;
use nami::{Computed, Signal};
use objc2::MainThreadMarker;
use objc2_metal::{MTLPixelFormat, MTLTexture};
use waterui_core::layout::{
    LayoutError, ProposalSize, Rect, ResolvedExtent, Size, StretchAxis, SubView, ViewDimensions,
};
use waterui_core::{NativeView, Str};
use waterui_frame_rate::{FrameRate, combine};
use waterui_graphics::backend::GpuContentLeaf;
use waterui_graphics::backend::cherenkov::Next;
use waterui_graphics::gpu::interop::GpuContentBox;
use waterui_graphics::gpu::{
    Display, ExternalFrameRenderer, ExternalFrameStream, ExternalFrameView, FrameTime,
    GpuContentRenderer, GpuRuntime, HostedLayerError, RedrawHandle, RenderedFrame,
    SharedGpuContext, wgpu,
};
use waterui_graphics::input::SurfaceInputEvent;
use waterui_graphics::offscreen::OffscreenSize;

use crate::contract::NativeLeaf;
use crate::frame_rate::{VoteListener, WindowFrameRateVotes};
use crate::gpu_runtime::display_rate;
use crate::presentation_time::PresentationTime;
use crate::publication_park::PublicationPark;

#[cfg(target_os = "macos")]
mod platform {
    pub(super) use cocoa_ui::appkit::surface_view::SurfaceView;
}

#[cfg(target_os = "ios")]
mod platform {
    pub(super) use cocoa_ui::uikit::surface_view::SurfaceView;
}

use platform::SurfaceView;

#[path = "gpu_frame_pipeline.rs"]
mod pipeline;

use crate::contract::RenderContext;
use pipeline::{FramePipeline, FrameRequest, RendererCreation, Step};

type A11ySignalPair<'a> = (&'a Computed<Option<Str>>, &'a Computed<Option<Str>>);

/// The semantic half of a mounted GPU surface: what is drawn, measured and
/// fed input, shared by GPU producers and external frames.
trait HostedView {
    /// Measures the view against a layout proposal.
    fn measure(&self, proposal: ProposalSize) -> ViewDimensions;
    /// Which axes the view stretches to fill.
    fn stretch_axis(&self) -> StretchAxis;
    /// The accessibility name.
    fn accessibility_label(&self) -> Option<String>;
    /// The accessibility value.
    fn accessibility_value(&self) -> Option<String>;
    /// Reactive label/value signal pair when the view exposes them directly.
    fn a11y_signals(&self) -> Option<A11ySignalPair<'_>> {
        None
    }
    /// Starts content-owned frame sources for this mount.
    fn mount(&mut self, _redraw: &RedrawHandle) {}
    /// Stops content-owned frame sources before releasing its renderer.
    fn unmount(&mut self) {}
    /// Whether the view takes input events.
    fn wants_input_events(&self) -> bool;
    /// The dynamic range the view resolves to, when it declares one.
    fn resolved_hdr_preference(&self) -> Option<bool>;
    /// Routes an input event; only called when the view takes input.
    fn input(&self, event: &SurfaceInputEvent) -> waterui_graphics::input::SurfaceInputHandling;
    /// The view's text caret, in logical view-local coordinates.
    fn ime_caret(&self) -> Option<kurbo::Rect>;
    /// The view's requested pointer cursor style while hovered, if any.
    #[cfg(target_os = "macos")]
    fn cursor_style(&self) -> Option<waterui_interaction::cursor::CursorStyle>;
    /// Runs the view's per-frame UI hook before the engine pass.
    fn before_frame(&self);
    /// Reports whether the host can currently present this view.
    fn set_visible(&self, visible: bool);
    /// Starts building the view's engine layer on `context` — the exact
    /// generation the caller is holding for the frames this renderer
    /// presents. The creation resolves on the engine's replies, never
    /// making the UI thread wait, to [`HostedError`] when the layer or its
    /// engine cannot be created.
    fn renderer(
        &mut self,
        runtime: &GpuRuntime,
        context: &Arc<SharedGpuContext>,
        redraw: &RedrawHandle,
        size: OffscreenSize,
    ) -> RendererCreation;
}

/// The engine half of a mounted GPU surface: one device generation's layer,
/// rebuilt from the [`HostedView`] after device loss. A frame is submitted
/// without waiting on the engine's render thread, polled to completion
/// through the host's completion waker, then composited into the next
/// target the host holds.
trait HostedRenderer {
    /// Submits the frame for the production target timestamp
    /// `target_time` at `size` for `display`, returning before the render
    /// thread produces it.
    ///
    /// # Errors
    ///
    /// [`HostedError`] when preparation or the submission fails.
    fn submit(
        &mut self,
        size: OffscreenSize,
        display: Display,
        target_time: FrameTime,
    ) -> Result<(), HostedError>;

    /// Polls the submitted frame; `cx`'s waker is woken when it resolves.
    ///
    /// # Errors
    ///
    /// [`HostedError`] when the frame fails.
    fn poll_frame(
        &mut self,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Result<Next, HostedError>>;

    /// Composites the produced frame into the host's texture.
    fn composite(&mut self, target: &wgpu::Texture, display: Display);

    /// Drops the submitted or resolved frame without waiting for it — the
    /// renderer and its producer stay.
    fn discard_frame(&mut self);

    /// Reports whether the host can currently present this renderer's surface.
    ///
    /// # Errors
    ///
    /// [`HostedError`] when the engine rejects the visibility update.
    fn set_visible(&mut self, visible: bool) -> Result<(), HostedError>;

    /// The surface's latest combined refresh-rate vote, if available.
    fn rate_vote(&self) -> Option<FrameRate> {
        None
    }
}

/// The hosted engine layers that produce a [`RenderedFrame`] inline on the
/// main thread — [`GpuContentRenderer`] and [`ExternalFrameRenderer`].
trait LayerRenderer {
    fn render_frame(
        &mut self,
        size: OffscreenSize,
        display: Display,
        target_time: FrameTime,
    ) -> Result<RenderedFrame, HostedLayerError>;

    fn composite(&mut self, frame: &RenderedFrame, target: &wgpu::Texture, display: Display);

    fn set_visible(&mut self, visible: bool) -> Result<(), HostedLayerError>;

    fn rate_vote(&self) -> Option<FrameRate>;
}

impl LayerRenderer for GpuContentRenderer {
    fn render_frame(
        &mut self,
        size: OffscreenSize,
        display: Display,
        target_time: FrameTime,
    ) -> Result<RenderedFrame, HostedLayerError> {
        Self::render_frame(self, size, display, target_time)
    }

    fn composite(&mut self, frame: &RenderedFrame, target: &wgpu::Texture, display: Display) {
        Self::composite(self, frame, target, display);
    }

    fn set_visible(&mut self, visible: bool) -> Result<(), HostedLayerError> {
        Self::set_visible(self, visible)
    }

    fn rate_vote(&self) -> Option<FrameRate> {
        Self::rate_vote(self)
    }
}

impl LayerRenderer for ExternalFrameRenderer {
    fn render_frame(
        &mut self,
        size: OffscreenSize,
        display: Display,
        target_time: FrameTime,
    ) -> Result<RenderedFrame, HostedLayerError> {
        Self::render_frame(self, size, display, target_time)
    }

    fn composite(&mut self, frame: &RenderedFrame, target: &wgpu::Texture, display: Display) {
        Self::composite(self, frame, target, display);
    }

    fn set_visible(&mut self, visible: bool) -> Result<(), HostedLayerError> {
        Self::set_visible(self, visible)
    }

    fn rate_vote(&self) -> Option<FrameRate> {
        Self::rate_vote(self)
    }
}

/// A hosted engine layer and the frame it produced. The layer — engine,
/// surface, producer, context — outlives every frame.
struct Layered<R> {
    layer: R,
    rendered: Option<RenderedFrame>,
}

impl<R> Layered<R> {
    const fn new(layer: R) -> Self {
        Self {
            layer,
            rendered: None,
        }
    }
}

impl<R: LayerRenderer> HostedRenderer for Layered<R> {
    fn submit(
        &mut self,
        size: OffscreenSize,
        display: Display,
        target_time: FrameTime,
    ) -> Result<(), HostedError> {
        self.rendered = Some(self.layer.render_frame(size, display, target_time)?);
        Ok(())
    }

    fn poll_frame(
        &mut self,
        _cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Result<Next, HostedError>> {
        let rendered = self
            .rendered
            .as_ref()
            .expect("a hosted layer polls only a submitted frame");
        core::task::Poll::Ready(Ok(rendered.next().clone()))
    }

    fn composite(&mut self, target: &wgpu::Texture, display: Display) {
        let rendered = self
            .rendered
            .take()
            .expect("a hosted layer composites only a resolved frame");
        self.layer.composite(&rendered, target, display);
    }

    fn discard_frame(&mut self) {
        self.rendered = None;
    }

    fn set_visible(&mut self, visible: bool) -> Result<(), HostedError> {
        self.layer.set_visible(visible)
    }

    fn rate_vote(&self) -> Option<FrameRate> {
        self.layer.rate_vote()
    }
}

/// What building or presenting a hosted renderer's frame can fail with.
type HostedError = HostedLayerError;

impl HostedView for GpuContentLeaf {
    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        Self::measure(self, proposal)
    }

    fn stretch_axis(&self) -> StretchAxis {
        NativeView::stretch_axis(self)
    }

    fn accessibility_label(&self) -> Option<String> {
        Self::accessibility_label(self)
    }

    fn accessibility_value(&self) -> Option<String> {
        Self::accessibility_value(self)
    }

    fn a11y_signals(&self) -> Option<A11ySignalPair<'_>> {
        Some((Self::label(self), Self::value(self)))
    }

    fn wants_input_events(&self) -> bool {
        Self::wants_input_events(self)
    }

    fn resolved_hdr_preference(&self) -> Option<bool> {
        Self::resolved_hdr_preference(self)
    }

    fn input(&self, event: &SurfaceInputEvent) -> waterui_graphics::input::SurfaceInputHandling {
        Self::input(self, event)
    }

    fn ime_caret(&self) -> Option<kurbo::Rect> {
        Self::ime_caret(self)
    }

    #[cfg(target_os = "macos")]
    fn cursor_style(&self) -> Option<waterui_interaction::cursor::CursorStyle> {
        Self::cursor_style(self)
    }

    fn before_frame(&self) {
        self.frame();
    }

    fn set_visible(&self, visible: bool) {
        Self::set_visible(self, visible);
    }

    fn renderer(
        &mut self,
        runtime: &GpuRuntime,
        context: &Arc<SharedGpuContext>,
        redraw: &RedrawHandle,
        size: OffscreenSize,
    ) -> RendererCreation {
        // `engine_content` answers the same content object every time, so a
        // renderer rebuilt after device loss re-installs it with its state.
        let producer = GpuContentBox::new(self.engine_content());
        let runtime = runtime.clone();
        let context = context.clone();
        let redraw = redraw.clone();
        Box::pin(async move {
            let layer = GpuContentRenderer::new(&runtime, context, producer, size, redraw).await?;
            Ok(Box::new(Layered::new(layer)) as Box<dyn HostedRenderer>)
        })
    }
}

impl HostedView for ExternalFrameView {
    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        Self::measure(self, proposal)
    }

    fn stretch_axis(&self) -> StretchAxis {
        NativeView::stretch_axis(self)
    }

    fn accessibility_label(&self) -> Option<String> {
        Self::accessibility_label(self)
    }

    fn accessibility_value(&self) -> Option<String> {
        Self::accessibility_value(self)
    }

    fn a11y_signals(&self) -> Option<A11ySignalPair<'_>> {
        Some((Self::label(self), Self::value(self)))
    }

    fn wants_input_events(&self) -> bool {
        Self::wants_input_events(self)
    }

    fn resolved_hdr_preference(&self) -> Option<bool> {
        Self::resolved_hdr_preference(self)
    }

    fn input(&self, event: &SurfaceInputEvent) -> waterui_graphics::input::SurfaceInputHandling {
        Self::input(self, event)
    }

    fn ime_caret(&self) -> Option<kurbo::Rect> {
        Self::ime_caret(self)
    }

    #[cfg(target_os = "macos")]
    fn cursor_style(&self) -> Option<waterui_interaction::cursor::CursorStyle> {
        Self::cursor_style(self)
    }

    fn before_frame(&self) {
        self.frame();
    }

    fn set_visible(&self, visible: bool) {
        Self::set_visible(self, visible);
    }

    fn renderer(
        &mut self,
        runtime: &GpuRuntime,
        context: &Arc<SharedGpuContext>,
        redraw: &RedrawHandle,
        size: OffscreenSize,
    ) -> RendererCreation {
        let stream: ExternalFrameStream = self.stream();
        let runtime = runtime.clone();
        let context = context.clone();
        let redraw = redraw.clone();
        Box::pin(async move {
            let layer =
                ExternalFrameRenderer::new(&runtime, context, &stream, size, redraw).await?;
            Ok(Box::new(Layered::new(layer)) as Box<dyn HostedRenderer>)
        })
    }
}

/// The `Resize` an input-receiving surface's content was last told of, so
/// one is delivered per change of logical size or scale and never per frame.
#[derive(Debug, Default)]
struct DeliveredResize(Cell<Option<(kurbo::Size, f32)>>);

impl DeliveredResize {
    /// Records `size` at `scale` as the content's current geometry; whether
    /// it differs from what the content was last told.
    fn record(&self, size: kurbo::Size, scale: f32) -> bool {
        let next = Some((size, scale));
        if self.0.get() == next {
            return false;
        }
        self.0.set(next);
        true
    }
}

/// Tells the content of its geometry when it changed since the content last
/// heard — before the frame that renders at it.
///
/// Called where the surface learns its bounds and scale and again ahead of
/// every frame's render, so a frame never renders at a geometry the content
/// was not told of, whichever of the on-screen or capture paths it takes.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a display scale is a small factor that f32 holds exactly"
)]
fn deliver_resize(state: &SurfaceState, logical: kurbo::Size, scale: f64) {
    if !state.wants_input_events {
        return;
    }
    let scale = scale as f32;
    if state.delivered_resize.record(logical, scale) {
        state.view.borrow().input(&SurfaceInputEvent::Resize {
            size: logical,
            scale,
        });
    }
}

/// The negotiated dynamic range once presentation geometry has been prepared.
///
/// An SDR renderer target has no extended range to present, so HDR
/// presentation exists only with an HDR renderer target; the presentation
/// pixel format follows directly from the renderer range and cannot diverge
/// from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfiguredRange {
    /// SDR renderer target (`BGRA8Unorm_sRGB`) and SDR presentation.
    Standard,
    /// HDR renderer target (`RGBA16Float`), presenting at `presentation`.
    High {
        presentation: cocoa_ui::dynamic_range::DynamicRange,
    },
}

impl ConfiguredRange {
    const fn presentation(self) -> cocoa_ui::dynamic_range::DynamicRange {
        match self {
            Self::Standard => cocoa_ui::dynamic_range::DynamicRange::Standard,
            Self::High { presentation } => presentation,
        }
    }

    const fn pixel_format(self) -> MTLPixelFormat {
        match self {
            Self::Standard => MTLPixelFormat::BGRA8Unorm_sRGB,
            Self::High { .. } => MTLPixelFormat::RGBA16Float,
        }
    }

    /// Resolves the next range from the currently latched configuration, the
    /// view's explicit HDR preference (if any), and the window's requested
    /// range. Once the renderer range latches on the first presentation, wgpu
    /// keeps that format across attach cycles.
    const fn resolve(
        current: Option<Self>,
        explicit: Option<cocoa_ui::dynamic_range::DynamicRange>,
        requested: cocoa_ui::dynamic_range::DynamicRange,
    ) -> Self {
        let renderer = match current {
            Some(Self::Standard) => cocoa_ui::dynamic_range::DynamicRange::Standard,
            Some(Self::High { .. }) => cocoa_ui::dynamic_range::DynamicRange::High,
            None => match explicit {
                Some(mode) => mode,
                None => requested,
            },
        };
        match renderer {
            cocoa_ui::dynamic_range::DynamicRange::Standard => Self::Standard,
            cocoa_ui::dynamic_range::DynamicRange::High => Self::High {
                presentation: requested,
            },
        }
    }
}

/// The surface's explicit HDR preference and its currently configured range.
struct DynamicRangeState {
    explicit: Option<cocoa_ui::dynamic_range::DynamicRange>,
    configured: Cell<Option<ConfiguredRange>>,
}

impl DynamicRangeState {
    const fn new(explicit: Option<cocoa_ui::dynamic_range::DynamicRange>) -> Self {
        Self {
            explicit,
            configured: Cell::new(None),
        }
    }

    fn resolve(&self, view: &Retained<SurfaceView>) -> ConfiguredRange {
        let requested = self
            .explicit
            .unwrap_or_else(|| cocoa_ui::dynamic_range::require_inherited(view.as_platform_view()));
        ConfiguredRange::resolve(self.configured.get(), self.explicit, requested)
    }

    fn pixel_format(&self) -> Option<MTLPixelFormat> {
        self.configured.get().map(ConfiguredRange::pixel_format)
    }
}

/// The surface's resolved geometry — logical extent, backing scale and
/// physical pixel size stay paired so width and height are either both
/// non-zero or both absent.
#[derive(Clone, Copy, Debug)]
struct SurfaceGeometry {
    scale: f64,
    logical: kurbo::Size,
    pixels: Option<(NonZeroU32, NonZeroU32)>,
}

impl Default for SurfaceGeometry {
    fn default() -> Self {
        Self {
            scale: 1.0,
            logical: kurbo::Size::ZERO,
            pixels: None,
        }
    }
}

/// The proposal and resulting measurement from the last layout pass, paired so
/// invalidation checks always compare against the proposal that produced them.
#[derive(Clone, Copy, Debug)]
struct LastMeasurement {
    proposal: ProposalSize,
    size: Size,
}

/// Everything the leaf owns for one mounted hosted view — the
/// `WuiGpuSurfaceState` equivalent, plus the presentation resources the
/// Swift side split across its own files.
struct SurfaceState {
    /// The environment's GPU runtime; `context()` follows device rebuilds.
    runtime: GpuRuntime,
    /// The environment's shared presentation-time anchor — the display
    /// link's target timestamp maps through it onto the engine's clock.
    presentation_time: Rc<PresentationTime>,
    /// The presentation lifecycle: attach epoch, external-capture ownership,
    /// content dirty flag and capture-suppression depth. The recovery/failure
    /// wait lives in `park` (shared with `filtered`); events land in any
    /// order and each transition lives on `Presentation`.
    presentation: RefCell<Presentation>,
    /// The parked wait on a context publication — `Parked` after device
    /// loss or `Failed` after a typed frame failure. While it stands the
    /// link stays paused and delivered frames drop; the publication's
    /// wake clears it and replays the owed work.
    park: Rc<PublicationPark>,
    /// The hosted semantic view.
    view: RefCell<Box<dyn HostedView>>,
    /// The view's engine layer bound to the context that built it, with
    /// its creation or the frame it has in flight — context-scope, not
    /// attach-scope: the renderer survives detach and external rendering,
    /// and the pair is replaced whole, its pending frame included,
    /// whenever the runtime publishes a new context. Owning the context
    /// beside the renderer is the binding — a stale pair is dropped, never
    /// re-derived.
    pipeline: RefCell<FramePipeline>,
    /// The waker the renderer's creation and frames resolve through: it
    /// hops to the main queue and takes the pipeline's next step there.
    frame_waker: std::task::Waker,
    /// Redraw handle the content and external producers wake the host
    /// through.
    redraw_handle: RedrawHandle,
    /// Whether the hosted view takes its own input — captured once at
    /// creation, since `wants_input_events` is a registration-time question.
    wants_input_events: bool,
    /// Visibility last reported to the hosted view and its engine renderer.
    visible: Cell<bool>,
    /// Dynamic range preference, latched renderer format and configured
    /// presentation range.
    range: DynamicRangeState,
    /// Logical extent, backing scale and physical pixel size.
    geometry: Cell<SurfaceGeometry>,
    /// The `Resize` the content was last told of.
    delivered_resize: DeliveredResize,
    /// Wakers of tasks waiting on the first presented frame.
    ready_waiters: RefCell<Vec<std::task::Waker>>,
    /// Whether content accessibility republishes after the next frame.
    needs_a11y_refresh: Cell<bool>,
    /// Watchers keeping reactive offered accessibility signals triggering redraws.
    a11y_watchers: RefCell<Option<[BoxWatcherGuard; 2]>>,
    /// The surface's visibility observation: ancestor-chain wakes, the
    /// enclosing scroll viewports and the owning window/scene lifecycle,
    /// rebound together and fully detached on drop (#1545).
    visibility_watch: RefCell<Option<cocoa_ui::visibility::VisibilityWatch>>,
    /// The proposal and resolved size from the last layout measurement.
    measurement: Cell<Option<LastMeasurement>>,
    /// Armed by `SnapshotDemand` at render: the last presented frame's
    /// frozen copy for a transition's retirement hand-off (§2.1). `None`
    /// for an unarmed surface — its drawables stay framebuffer-only.
    armed: Option<crate::frozen_frame::SharedFrozenFrameSlot>,
    /// Window-scoped `.frame_rate(...)` votes active on the owning window.
    window_votes: Option<WindowFrameRateVotes>,
    /// Latest refresh-rate vote reported by this surface's content or engine.
    content_rate: Cell<Option<FrameRate>>,
}

/// The presentation lifecycle of one mounted GPU surface: the drawable-path
/// epoch, external-capture ownership, content redraw demand and presentation
/// layer suppression.
struct Presentation {
    /// Who owns the drawable path right now.
    epoch: Epoch,
    /// External-capture ownership: inactive, active capture scopes, or
    /// orphaned scopes left behind by unmount.
    capture: CaptureScope,
    /// Whether the content asked for a frame since the last render —
    /// content-scope: set by any redraw wake, cleared by the render that
    /// answers it, alive across detach/reattach.
    dirty: bool,
    /// Outstanding capture-suppression scopes hiding the presentation layer.
    suppression: u32,
}

/// The drawable-path epoch.
enum Epoch {
    /// Nothing to present into: no window, or a window that cannot
    /// present. No presenter, no link, no drawable pool.
    Detached,
    /// Windowed and bound to a context generation — the display link
    /// issues drawables the frame path renders and presents.
    Attached(Attached),
}

/// The windowed state: the `CAMetalLayer` presenter whose link issues
/// drawables, the owned context generation it is bound to, and the work
/// the link must answer.
struct Attached {
    /// The presenter driving this window's drawables — its destruction
    /// invalidates the link, so the epoch IS the attach flag.
    presenter: MetalPresenter,
    /// The context generation this attach is bound to. Owning the
    /// context is the generation binding — `ensure_presenter` swaps in
    /// a newer publication and rebinds the presenter's device.
    context: Arc<SharedGpuContext>,
    /// What the link's next update must answer this epoch.
    demand: Demand,
    /// Subscription keeping the presenter aligned with window `.frame_rate(...)` votes.
    _vote_listener: Option<VoteListener>,
}

/// First-paint progress within one attach epoch.
///
/// Once a real `PresentedFrame` receipt lands, first-paint reveal demand
/// cannot be re-armed in the same epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FirstPaint {
    /// No on-screen frame has presented in this attach epoch yet.
    /// When `reveal_owed` is true, the first frame draws through an alpha-0
    /// reveal window exactly once.
    Pending { reveal_owed: bool },
    /// At least one on-screen `PresentedFrame` receipt has landed.
    Presented,
}

/// The demand an attach epoch owns — everything the link's next update
/// answers, reset by detach because the epoch dies with it.
struct Demand {
    /// A frame asked for while one could not be drawn — owed, not
    /// dropped; the next link update answers it.
    frame_owed: bool,
    /// First-paint progress for this attach epoch.
    first_paint: FirstPaint,
    /// Continuous render demand — `keepRedrawing`.
    keep_redrawing: bool,
}

impl Demand {
    /// An attach epoch fresh from `attach`: the first frame is owed.
    const fn new(reveal_owed: bool) -> Self {
        Self {
            frame_owed: true,
            first_paint: FirstPaint::Pending { reveal_owed },
            keep_redrawing: false,
        }
    }

    const fn first_paint_owed(&self) -> bool {
        matches!(self.first_paint, FirstPaint::Pending { reveal_owed: true })
    }

    const fn has_presented(&self) -> bool {
        matches!(self.first_paint, FirstPaint::Presented)
    }

    const fn arm_first_paint(&mut self) {
        if let FirstPaint::Pending { reveal_owed } = &mut self.first_paint {
            *reveal_owed = true;
        }
        self.frame_owed = true;
    }

    const fn record_presented(&mut self) {
        self.first_paint = FirstPaint::Presented;
    }

    /// Whether the link must run at all — any of the demand kinds.
    const fn has_work(&self, dirty: bool) -> bool {
        self.keep_redrawing || self.frame_owed || self.first_paint_owed() || dirty
    }
}

/// External-capture ownership over the surface.
enum CaptureScope {
    /// Onscreen presentation owns the surface.
    Inactive,
    /// One or more nested capture scopes own rendering.
    Active(External),
    /// The surface unmounted while `NonZeroU32` capture scopes were still
    /// open; late `end_external_rendering` calls drain this count quietly,
    /// and an end beyond it is still unbalanced.
    Orphaned(NonZeroU32),
}

/// Outcome of closing one external-rendering scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EndExternal {
    /// A nested scope closed; an outer capture scope still owns rendering.
    Nested,
    /// The outermost scope closed; onscreen presentation may resume.
    Closed,
    /// A late end after unmount drained one orphaned scope.
    OrphanedDrained,
    /// No scope was open or orphaned.
    Unbalanced,
}

/// Outcome of closing one capture-suppression scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EndSuppression {
    /// Suppression remains active.
    StillSuppressed,
    /// The last suppression scope closed; unhide the presentation layer.
    Show,
    /// No suppression scope was open.
    Unbalanced,
}

/// Capture-owned rendering: `hook` receives this surface's redraw
/// requests while a scope is open, and `depth` counts the open scopes —
/// nesting is legal.
struct External {
    /// The enclosing capture's redraw target — fired only through
    /// [`Self::redraw`], which pays the scope's owed redraw.
    hook: Rc<dyn Fn()>,
    /// Outstanding external-rendering scopes.
    depth: NonZeroU32,
    /// Whether a pass of this scope deferred on the frame pipeline's
    /// in-flight step and has not been sent a redraw since.
    ///
    /// Every pass of the scope steps the one pipeline, so the pass that
    /// takes a settled step need not be the pass that deferred on it — a
    /// windowless drive's pump pass still queued when its terminal
    /// capture begins, an effect's own frame still in flight when an
    /// enclosing capture opens its scope. The completion wake then finds
    /// the step already taken, so whoever observes the step settle pays
    /// the debt: the wake, or the pass that composites it.
    owes_redraw: bool,
}

impl External {
    /// A pass of this scope deferred on the pipeline's in-flight step: the
    /// step's settle owes the scope a redraw, whichever pass observes it.
    const fn owe_redraw(&mut self) {
        self.owes_redraw = true;
    }

    /// Whether a deferred pass is still owed a redraw — cleared, since the
    /// caller sends it.
    const fn take_owed_redraw(&mut self) -> bool {
        core::mem::replace(&mut self.owes_redraw, false)
    }

    /// The hook a redraw request fires: any redraw the scope receives is
    /// the retry every deferred pass waits on, so it pays the owed one.
    fn redraw(&mut self) -> Rc<dyn Fn()> {
        self.owes_redraw = false;
        self.hook.clone()
    }
}

impl Presentation {
    /// A surface with no presentation at all — the mount-time state.
    const fn detached() -> Self {
        Self {
            epoch: Epoch::Detached,
            capture: CaptureScope::Inactive,
            dirty: false,
            suppression: 0,
        }
    }

    /// The attach resources while the epoch is `Attached`.
    const fn attached(&self) -> Option<&Attached> {
        match &self.epoch {
            Epoch::Attached(attached) => Some(attached),
            Epoch::Detached => None,
        }
    }

    /// The mutable counterpart of [`Presentation::attached`].
    const fn attached_mut(&mut self) -> Option<&mut Attached> {
        match &mut self.epoch {
            Epoch::Attached(attached) => Some(attached),
            Epoch::Detached => None,
        }
    }

    const fn is_detached(&self) -> bool {
        matches!(self.epoch, Epoch::Detached)
    }

    const fn is_externally_driven(&self) -> bool {
        matches!(self.capture, CaptureScope::Active(_))
    }

    const fn external_mut(&mut self) -> Option<&mut External> {
        match &mut self.capture {
            CaptureScope::Active(external) => Some(external),
            CaptureScope::Inactive | CaptureScope::Orphaned(_) => None,
        }
    }

    fn can_attach(&self, park: &PublicationPark) -> bool {
        self.is_detached() && !self.is_externally_driven() && !park.is_held()
    }

    fn attach(&mut self, attached: Attached) {
        debug_assert!(
            self.is_detached() && !self.is_externally_driven(),
            "attach only ever opens on a free surface"
        );
        self.epoch = Epoch::Attached(attached);
    }

    /// Ends the attach epoch: the presenter, link and demand drop back
    /// to `Detached`; an open capture scope, dirty bit and parked wait are
    /// untouched.
    fn detach(&mut self) {
        self.epoch = Epoch::Detached;
    }

    /// Unmounts the presentation: detaches the epoch, clears dirty demand,
    /// and transitions any open capture scope to `Orphaned` while returning
    /// its redraw hook so the caller can wake the capture outside any borrow.
    fn teardown(&mut self) -> Option<Rc<dyn Fn()>> {
        self.epoch = Epoch::Detached;
        self.dirty = false;
        match core::mem::replace(&mut self.capture, CaptureScope::Inactive) {
            CaptureScope::Active(external) => {
                self.capture = CaptureScope::Orphaned(external.depth);
                Some(external.hook)
            }
            other => {
                self.capture = other;
                None
            }
        }
    }

    const fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    const fn clear_dirty(&mut self) {
        self.dirty = false;
    }

    const fn is_dirty(&self) -> bool {
        self.dirty
    }

    const fn owe_frame(&mut self) {
        if let Some(attached) = self.attached_mut() {
            attached.demand.frame_owed = true;
        }
    }

    const fn clear_frame_owed(&mut self) {
        if let Some(attached) = self.attached_mut() {
            attached.demand.frame_owed = false;
        }
    }

    const fn set_keep_redrawing(&mut self, keep: bool) {
        if let Some(attached) = self.attached_mut() {
            attached.demand.keep_redrawing = keep;
        }
    }

    const fn arm_first_paint(&mut self) {
        if let Some(attached) = self.attached_mut() {
            attached.demand.arm_first_paint();
        }
    }

    const fn record_presented(&mut self) {
        if let Some(attached) = self.attached_mut() {
            attached.demand.record_presented();
        }
    }

    const fn first_paint_owed(&self) -> bool {
        match self.attached() {
            Some(attached) => attached.demand.first_paint_owed(),
            None => false,
        }
    }

    const fn has_presented(&self) -> bool {
        match self.attached() {
            Some(attached) => attached.demand.has_presented(),
            None => false,
        }
    }

    fn pause_link(&self) {
        if let Some(attached) = self.attached() {
            attached.presenter.set_paused(true);
        }
    }

    fn pause_and_stop_redrawing(&mut self) {
        if let Some(attached) = self.attached_mut() {
            attached.demand.keep_redrawing = false;
            attached.presenter.set_paused(true);
        }
    }

    /// Whether the presentation state itself allows onscreen presentation
    /// (free of capture scopes, recovery/failure holds and layer suppression).
    fn is_onscreen_attach_eligible(&self, park: &PublicationPark) -> bool {
        !self.is_externally_driven()
            && !park.is_held()
            && self.suppression == 0
            && self.attached().is_some()
    }

    /// Synchronizes the attached display link's paused state from the single
    /// demand predicate.
    fn sync_link_paused(
        &self,
        park: &PublicationPark,
        device_healthy: bool,
        pipeline_awaiting: bool,
        can_render: bool,
    ) {
        if let Epoch::Attached(attached) = &self.epoch {
            let run = !self.is_externally_driven()
                && !park.is_held()
                && device_healthy
                && !pipeline_awaiting
                && can_render
                && attached.demand.has_work(self.dirty);
            attached.presenter.set_paused(!run);
        }
    }

    fn external_redraw(&mut self) -> Option<Rc<dyn Fn()>> {
        self.external_mut().map(External::redraw)
    }

    const fn owe_external_redraw(&mut self) {
        if let Some(external) = self.external_mut() {
            external.owe_redraw();
        }
    }

    const fn take_external_owed_redraw(&mut self) -> bool {
        match self.external_mut() {
            Some(external) => external.take_owed_redraw(),
            None => false,
        }
    }

    /// Opens an external-capture scope. Returns `true` when transitioning from
    /// `Inactive` to `Active` (caller discards any in-flight pipeline frame
    /// and syncs visibility).
    fn begin_external(&mut self, hook: Rc<dyn Fn()>) -> bool {
        match &mut self.capture {
            CaptureScope::Active(external) => {
                // A nested scope only deepens the existing capture — the
                // redraw contract is the outermost scope's.
                external.depth = external
                    .depth
                    .checked_add(1)
                    .expect("external rendering depth overflowed NonZeroU32");
                false
            }
            CaptureScope::Orphaned(depth) => {
                waterui_core::contract_violation!(
                    "GpuSurface external rendering opened after teardown; deepening orphaned count"
                );
                *depth = depth
                    .checked_add(1)
                    .expect("orphaned external rendering depth overflowed NonZeroU32");
                false
            }
            CaptureScope::Inactive => {
                // The capture owns rendering now: the link is paused and
                // continuous demand stops — the epoch resumes as left when the
                // last scope ends, whatever a mid-scope settle landed.
                self.pause_and_stop_redrawing();
                self.capture = CaptureScope::Active(External {
                    hook,
                    depth: NonZeroU32::MIN,
                    owes_redraw: false,
                });
                true
            }
        }
    }

    /// Closes one external-capture scope.
    fn end_external(&mut self) -> EndExternal {
        match &mut self.capture {
            CaptureScope::Active(external) => {
                if let Some(remaining) = NonZeroU32::new(external.depth.get() - 1) {
                    external.depth = remaining;
                    EndExternal::Nested
                } else {
                    self.capture = CaptureScope::Inactive;
                    EndExternal::Closed
                }
            }
            CaptureScope::Orphaned(depth) => {
                if let Some(remaining) = NonZeroU32::new(depth.get() - 1) {
                    *depth = remaining;
                } else {
                    self.capture = CaptureScope::Inactive;
                }
                EndExternal::OrphanedDrained
            }
            CaptureScope::Inactive => EndExternal::Unbalanced,
        }
    }

    /// Opens one capture-suppression scope. Returns `true` when transitioning
    /// from 0 to 1 (caller hides the presentation layer).
    const fn begin_suppression(&mut self) -> bool {
        self.suppression += 1;
        self.suppression == 1
    }

    /// Closes one capture-suppression scope.
    const fn end_suppression(&mut self) -> EndSuppression {
        if self.suppression == 0 {
            return EndSuppression::Unbalanced;
        }
        self.suppression -= 1;
        if self.suppression == 0 {
            EndSuppression::Show
        } else {
            EndSuppression::StillSuppressed
        }
    }
}

impl core::fmt::Debug for SurfaceState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SurfaceState")
            .field("geometry", &self.geometry.get())
            .finish_non_exhaustive()
    }
}

impl SurfaceState {
    /// Builds the state inside `Rc::new_cyclic`: the display-link clock's
    /// frame callback needs the `Weak` this construction produces.
    fn new(
        weak: &Weak<Self>,
        runtime: GpuRuntime,
        view: Box<dyn HostedView>,
        platform_view: &Retained<SurfaceView>,
        mtm: cocoa_ui::MainThreadMarker,
        env: &waterui_backend_core::Environment,
    ) -> Self {
        let wants_input_events = view.wants_input_events();
        let explicit_range = view.resolved_hdr_preference().map(|high| {
            if high {
                cocoa_ui::dynamic_range::DynamicRange::High
            } else {
                cocoa_ui::dynamic_range::DynamicRange::Standard
            }
        });
        // The redraw waker: external capture intercepts while it owns
        // rendering; otherwise the request is handled on the main queue.
        // The handle fires on arbitrary producer threads and its last
        // drop can land on the cherenkov render thread, so the weak and
        // the view travel in a `MainQueueOwned` — the clone and upgrade
        // happen only once the work item lands on the main queue, and an
        // off-main release enqueues the payload's drop instead of
        // blocking on `exec_sync`.
        let redraw_weak = crate::main_queue_owned::shared(weak.clone(), mtm);
        let redraw_view = crate::main_queue_owned::shared(platform_view.clone(), mtm);
        let completion_weak = Arc::clone(&redraw_weak);
        let completion_view = Arc::clone(&redraw_view);
        let redraw_handle = RedrawHandle::new(move || {
            let weak = Arc::clone(&redraw_weak);
            let view = Arc::clone(&redraw_view);
            cocoa_ui::main_queue::enqueue(move |mtm| {
                if let Some(state) = weak.get(mtm).upgrade() {
                    handle_redraw_request(&state, view.get(mtm));
                }
            });
        });
        // The frame-completion waker: the engine's reply wakes it on the
        // render thread, and the pipeline's next step runs on the main
        // queue — the same `MainQueueOwned` hop the redraw handle takes.
        let frame_waker =
            std::task::Waker::from(Arc::new(WakeThrough(RedrawHandle::new(move || {
                let weak = Arc::clone(&completion_weak);
                let view = Arc::clone(&completion_view);
                cocoa_ui::main_queue::enqueue(move |mtm| {
                    if let Some(state) = weak.get(mtm).upgrade() {
                        handle_frame_completion(&state, view.get(mtm));
                    }
                });
            }))));
        view.set_visible(false);
        let mut pipeline = FramePipeline::new();
        let _ = pipeline.set_visible(false);
        Self {
            runtime,
            presentation_time: PresentationTime::get(env),
            presentation: RefCell::new(Presentation::detached()),
            park: Rc::new(PublicationPark::new()),
            view: RefCell::new(view),
            pipeline: RefCell::new(pipeline),
            frame_waker,
            redraw_handle,
            wants_input_events,
            visible: Cell::new(false),
            range: DynamicRangeState::new(explicit_range),
            geometry: Cell::new(SurfaceGeometry::default()),
            delivered_resize: DeliveredResize::default(),
            ready_waiters: RefCell::new(Vec::new()),
            needs_a11y_refresh: Cell::new(true),
            a11y_watchers: RefCell::new(None),
            visibility_watch: RefCell::new(None),
            measurement: Cell::new(None),
            armed: env
                .get::<crate::transition::SnapshotDemand>()
                .map(|_| Rc::new(crate::frozen_frame::FrozenFrameSlot::new())),
            window_votes: env.get::<WindowFrameRateVotes>().cloned(),
            content_rate: Cell::new(None),
        }
    }

    /// Every target — drawable or external capture — is allocated in the
    /// surface's declared presentation format.
    ///
    /// A target in another format is a contract violation of the capture
    /// pipeline that allocated it; the target is not drawn into.
    fn declares_format(&self, pixel_format: MTLPixelFormat) -> bool {
        let declared = state_format(self);
        if pixel_format != declared {
            waterui_core::contract_violation!(
                "GpuSurface target must be in the surface's declared presentation format \
                 ({declared:?}), got {pixel_format:?}; the target is not drawn"
            );
            return false;
        }
        true
    }

    /// One frame step through the retained engine for a target the host
    /// holds now — the ffi `render_into`, without waiting on the render
    /// thread: a produced frame composites into `texture`; otherwise the
    /// renderer is created or a frame submitted, and the completion waker
    /// brings the next step.
    ///
    /// The renderer — engine, surface and the view's layer — is built lazily
    /// on the first frame and rebuilt from the view whenever the runtime's
    /// context generation moves on: the pair is replaced whole on
    /// `context`, the generation this frame is rendering under, its
    /// in-flight frame dropped with it — the bound context is the binding,
    /// no second counter compares. Under [`Pipelining::Continuous`] a
    /// frame that wants a successor submits it right after its composite.
    ///
    /// # Errors
    ///
    /// [`HostedError`] when creating the renderer, submitting or producing
    /// the frame fails.
    fn render_into(
        &self,
        context: &Arc<SharedGpuContext>,
        texture: &wgpu::Texture,
        display: Display,
        target_time: FrameTime,
        pipelining: Pipelining,
    ) -> Result<Produced, HostedError> {
        let size = OffscreenSize::try_from_pixels(texture.width(), texture.height())
            .expect("a wgpu texture has a non-zero extent");
        let mut pipeline = self.pipeline.borrow_mut();
        pipeline.bind(context, || {
            self.view
                .borrow_mut()
                .renderer(&self.runtime, context, &self.redraw_handle, size)
        });
        let request = FrameRequest {
            size,
            display,
            time: target_time,
        };
        let mut cx = core::task::Context::from_waker(&self.frame_waker);
        Ok(
            match pipeline.step(&mut cx, request, || self.begin_frame())? {
                Step::Awaiting => Produced::Awaiting,
                Step::Ready => {
                    let next = pipeline.composite(texture, display);
                    let dirty = self.presentation.borrow().is_dirty();
                    let needs_redraw = next != Next::Idle || dirty;
                    let next_rate = match &next {
                        Next::At { rate, .. } => Some(*rate),
                        Next::Idle => None,
                    };
                    let vote = combine(
                        combine(pipeline.rate_vote(), next_rate),
                        dirty.then_some(FrameRate::FAST),
                    );
                    self.content_rate.set(vote);
                    if needs_redraw && matches!(pipelining, Pipelining::Continuous) {
                        pipeline.submit(&mut cx, request, || self.begin_frame())?;
                    }
                    Produced::Wrote { needs_redraw }
                }
            },
        )
    }

    /// The UI side of a frame, run just ahead of its submission: the
    /// content's redraw requests until now are answered, and the view's
    /// per-frame hook runs.
    fn begin_frame(&self) {
        self.presentation.borrow_mut().clear_dirty();
        self.view.borrow().before_frame();
    }
}

/// The wgpu texture format an `MTLTexture` imports at — the ffi
/// `metal_texture_format`. A format the surface never negotiates is a
/// contract violation of whoever allocated the texture; the answer is
/// `None` and the frame is not drawn.
fn metal_texture_format(
    texture: &objc2::runtime::ProtocolObject<dyn MTLTexture>,
) -> Option<wgpu::TextureFormat> {
    match texture.pixelFormat() {
        MTLPixelFormat::BGRA8Unorm => Some(wgpu::TextureFormat::Bgra8Unorm),
        MTLPixelFormat::BGRA8Unorm_sRGB => Some(wgpu::TextureFormat::Bgra8UnormSrgb),
        MTLPixelFormat::RGBA16Float => Some(wgpu::TextureFormat::Rgba16Float),
        other => {
            waterui_core::contract_violation!(
                "GpuSurface external Metal texture has unsupported format {other:?}; \
                 the frame is not drawn"
            );
            None
        }
    }
}

/// The display's HDR headroom for the view's current screen — `1.0` on an
/// SDR target.
fn display_headroom(format: wgpu::TextureFormat, view: &Retained<SurfaceView>) -> f32 {
    if format != wgpu::TextureFormat::Rgba16Float {
        return 1.0;
    }
    let Some(window) = cocoa_ui::view::window(view.as_platform_view()) else {
        return 1.0;
    };
    #[cfg(target_os = "macos")]
    {
        window.screen().map_or(1.0, |screen| {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "EDR headroom is a small display constant"
            )]
            let headroom = screen.maximumExtendedDynamicRangeColorComponentValue() as f32;
            headroom
        })
    }
    #[cfg(target_os = "ios")]
    {
        window.windowScene().map_or(1.0, |scene| {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "EDR headroom is a small display constant"
            )]
            let headroom = scene.screen().currentEDRHeadroom() as f32;
            headroom
        })
    }
}

/// The waker a hosted renderer's creation and frames resolve through: the
/// engine's reply wakes it on the render thread, and the redraw-style hop
/// it carries takes the pipeline's next step on the main queue.
struct WakeThrough(RedrawHandle);

impl std::task::Wake for WakeThrough {
    fn wake(self: Arc<Self>) {
        self.0.request_redraw();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.request_redraw();
    }
}

/// When a composited frame that wants a successor submits it.
#[derive(Debug, Clone, Copy)]
enum Pipelining {
    /// The display link's frames: the successor is submitted right after
    /// the composite, begun at the composited update's target time as that
    /// frame was at its own, so it renders while this one presents and the
    /// next update composites it.
    Continuous,
    /// An explicit capture: every frame is submitted for the capture's own
    /// instant, so nothing is submitted ahead of it.
    PerTarget,
}

/// What one [`SurfaceState::render_into`] step left in the host's target.
enum Produced {
    /// The renderer is being created or its frame is in flight: the
    /// target stays unwritten, and the completion waker asks for the next
    /// step.
    Awaiting,
    /// The produced frame composited into the target.
    Wrote {
        /// Whether another frame should be scheduled.
        needs_redraw: bool,
    },
}

/// What one call to [`render_to_metal_texture`] did with the frame.
enum FrameRender {
    /// The context's device was already reported lost, so no submission was
    /// made — nothing may touch the dead device, and the caller must not
    /// latch a frame or present a ring slot nothing was rendered into.
    PendingRebuild,
    /// Nothing reached the target yet: the renderer is being created or
    /// its frame is in flight, and the completion waker brings the next
    /// step — the target drops unwritten and the frame stays owed.
    Awaiting,
    /// A frame came out without this surface's content: the target drops
    /// unwritten and the frame is owed.
    Unwritten,
    /// The produced frame composited into the target on the context the
    /// caller passed in; that exact context owns the completion marker and
    /// callback.
    Wrote {
        /// Whether another frame should be scheduled.
        needs_redraw: bool,
        /// The imported view of the frame's target — `Some` only on an
        /// armed surface, which declares `COPY_SRC` on the import so the
        /// frozen-frame copy reads what the frame wrote.
        imported: Option<wgpu::Texture>,
    },
}

/// Imports an `MTLTexture` as a wgpu texture and takes one frame step into
/// it; reports whether a produced frame composited into it, nothing has
/// reached it yet, or the context is dead — the
/// `waterui_gpu_content_render_to_metal_texture` half of the ffi entry
/// point.
#[expect(
    clippy::too_many_arguments,
    reason = "the ffi render entry takes the whole frame contract directly"
)]
fn render_to_metal_texture(
    state: &Rc<SurfaceState>,
    view: &Retained<SurfaceView>,
    context: &Arc<SharedGpuContext>,
    metal_texture: Retained<objc2::runtime::ProtocolObject<dyn MTLTexture>>,
    width: u32,
    height: u32,
    scale: f64,
    target_time: FrameTime,
    pipelining: Pipelining,
) -> Result<FrameRender, HostedError> {
    if !state.declares_format(metal_texture.pixelFormat()) {
        return Ok(FrameRender::Unwritten);
    }
    // The surface's own geometry, never one read back from this frame's
    // pixels: a drawable issued before a resize or a capture's texture must
    // not tell the content it shrank back.
    let geometry = state.geometry.get();
    deliver_resize(state, geometry.logical, geometry.scale);
    let Some(format) = metal_texture_format(&metal_texture) else {
        return Ok(FrameRender::Unwritten);
    };
    if context.device_lost_reason().is_some() {
        return Ok(FrameRender::PendingRebuild);
    }
    // SAFETY: these presentation buffers belong to this device and are
    // handed over as color attachments after their preceding frame completed.
    // An armed surface also declares `COPY_SRC` so its frozen-frame copy
    // reads the pixels the frame wrote.
    let usages = wgpu::TextureUsages::RENDER_ATTACHMENT
        | if state.armed.is_some() {
            wgpu::TextureUsages::COPY_SRC
        } else {
            wgpu::TextureUsages::empty()
        };
    // SAFETY: `metal_texture` is a live drawable/foreign texture owned by
    // this frame; the import carries the usages the frame itself encodes.
    let wgpu_texture = unsafe {
        cocoa_ui::metal::import_texture(
            context.device(),
            metal_texture,
            format,
            width,
            height,
            usages,
            wgpu::TextureUses::COLOR_TARGET,
            "GpuSurface Imported Metal Texture",
        )
    };
    let display = Display {
        scale,
        headroom: display_headroom(format, view),
    };
    // The completion marker submitted by the caller orders the composite
    // ahead of the callback that presents it.
    Ok(
        match state.render_into(context, &wgpu_texture, display, target_time, pipelining)? {
            Produced::Awaiting => FrameRender::Awaiting,
            Produced::Wrote { needs_redraw } => FrameRender::Wrote {
                needs_redraw,
                imported: state.armed.is_some().then_some(wgpu_texture),
            },
        },
    )
}

/// The external arm's answer to a typed render failure: the failure
/// settles the surface like any frame-path failure — then the capture's
/// completion answers the terminal outcome the `Failed` hold now
/// carries, not a deferral that would wait forever for a redraw no
/// failed context can issue.
fn fail_external_frame(
    state: &Rc<SurfaceState>,
    view: &Retained<SurfaceView>,
    context: &Arc<SharedGpuContext>,
    error: HostedError,
    completion: cocoa_ui::capture::SurfaceCaptureCompletion,
) {
    settle_failed(state, view, context.generation(), error);
    completion(Err(state.park.capture_error()));
}

/// The frame just examined carries no pixels for this surface — mark it
/// owed so the demand loop re-renders it on the next scheduled pass.
/// Scheduling the replay is the caller's job: a capture redraw, a
/// publication wake or `update_presentation_demand` each owns a channel.
fn owe_frame(state: &Rc<SurfaceState>) {
    state.presentation.borrow_mut().owe_frame();
}

/// Owe the frame and re-evaluate the surface's scheduling — the arm's own
/// replay channel when no capture scope, park or publication wake already
/// owns it.
fn owe_and_reschedule(state: &Rc<SurfaceState>, view: &Retained<SurfaceView>) {
    owe_frame(state);
    update_presentation_demand(state, view);
}

/// The external arm's answer to an unwritten target (e.g. a format contract
/// violation in a release build): the target carries no pixels, so the frame
/// stays owed and the capture retries through the surface's redraw channel.
fn defer_unwritten_external_frame(state: &Rc<SurfaceState>) {
    owe_frame(state);
    state.redraw_handle.request_redraw();
}

/// The frame-path answer to a `PendingRebuild`: the lost context never
/// receives work again — the frame stays owed while the surface parks
/// until the runtime publishes the rebuilt context, whose wake replays
/// the owed work through `update_presentation_demand` — the owed path
/// schedules an on-demand render even with the clock stopped.
fn park_unrenderable_frame(
    state: &Rc<SurfaceState>,
    view: &Retained<SurfaceView>,
    generation: u64,
) {
    owe_frame(state);
    park_for_publication(state, view, generation);
}

/// The onscreen arm's answer to an unwritten target: the drawable drops
/// without submitting or presenting and the frame stays owed.
fn defer_unwritten_drawable_frame(state: &Rc<SurfaceState>, view: &Retained<SurfaceView>) {
    owe_and_reschedule(state, view);
}

// MARK: - Presentation lifecycle (WuiGpuSurface + WuiSurfacePresentation)

/// Applies `range` to the view and its persistent `CAMetalLayer` —
/// `configureDynamicRange`.
fn configure_dynamic_range(
    state: &SurfaceState,
    view: &Retained<SurfaceView>,
    range: ConfiguredRange,
) {
    if state.range.configured.get() == Some(range) {
        return;
    }
    debug_assert!(
        state.presentation.borrow().is_detached(),
        "GpuSurface dynamic range cannot change while attached"
    );
    let presentation = range.presentation();
    let format = range.pixel_format();
    cocoa_ui::dynamic_range::apply_to_view(presentation, view.as_platform_view());
    // The view's persistent `CAMetalLayer` carries the presentation
    // contract — the negotiated pixel format, the surface colour space and
    // the EDR flag — whether or not a presenter is attached; every presenter
    // is built over this layer, so they change only while detached.
    let layer = view.presentation_layer();
    layer.setPixelFormat(format);
    let colorspace = cocoa_ui::metal::color_space(format);
    layer.setColorspace(Some(&colorspace));
    layer.setWantsExtendedDynamicRangeContent(
        presentation == cocoa_ui::dynamic_range::DynamicRange::High,
    );
    state.range.configured.set(Some(range));
}

/// Whether this surface's window can put a frame in front of someone —
/// `canPresentNow`.
fn can_present_now(view: &Retained<SurfaceView>) -> bool {
    cocoa_ui::view::window(view.as_platform_view())
        .is_some_and(|window| cocoa_ui::visibility::window_presentable(&window))
}

/// Whether this surface takes part in its window's first-paint readiness —
/// `participatesInFirstPaintReady`. A view whose window cannot present has
/// no first frame to wait for and owes none: hidden, zero-alpha or
/// degenerate geometry on the view itself, an invisible ancestor (a hidden
/// or alpha-0 parent — distinct from a *window* at alpha 0, which a reveal
/// still presents through), or no presentable window.
fn participates_in_first_paint(view: &Retained<SurfaceView>) -> bool {
    let platform = view.as_platform_view();
    let bounds = cocoa_ui::view::bounds(platform);
    cocoa_ui::view::window(platform).is_some()
        && !cocoa_ui::view::is_hidden(platform)
        && cocoa_ui::view::alpha(platform) > 0.01
        && bounds.size.width > 0.5
        && bounds.size.height > 0.5
        && cocoa_ui::view::has_visible_ancestry(&cocoa_ui::view::retain_base(view))
        && can_present_now(view)
}

/// Whether the surface draws — `isEffectivelyVisible`: a frame could land
/// on screen right now. The window can present, no ancestor hides it or
/// zeroes its alpha, and an ancestor's clip — a scroll viewport — leaves
/// some of it uncovered (#1545); `VisibilityWatch` wakes every one of
/// those edges, so a parked surface resumes when it scrolls back in.
fn is_effectively_visible(view: &Retained<SurfaceView>) -> bool {
    cocoa_ui::visibility::presentable(view.as_platform_view())
}

/// First-paint demand bypasses reveal alpha only while the view still
/// participates. Hiding after attachment must suspend that demand too.
fn can_render_frame(view: &Retained<SurfaceView>, first_paint_owed: bool) -> bool {
    is_effectively_visible(view) || (first_paint_owed && participates_in_first_paint(view))
}

/// Whether this surface is visible to its hosted content and engine renderer:
/// an open external-capture scope drives the surface explicitly, and otherwise
/// onscreen presentation visibility (including an active first-paint
/// participant whose first paint is still owed) governs it.
fn content_visible(state: &SurfaceState, view: &Retained<SurfaceView>) -> bool {
    let (externally_driven, first_paint_owed) = {
        let presentation = state.presentation.borrow();
        (
            presentation.is_externally_driven(),
            presentation.first_paint_owed(),
        )
    };
    externally_driven || can_render_frame(view, first_paint_owed)
}

/// Synchronizes the GPU-content visibility contract (`on_frame` hooks and
/// renderer redraw wakes) with the surface's current visibility.
fn sync_visibility(state: &Rc<SurfaceState>, view: &Retained<SurfaceView>) {
    let next = content_visible(state, view);
    if state.visible.replace(next) == next {
        return;
    }
    state.view.borrow().set_visible(next);
    if !next {
        // Drop any in-flight or pre-rendered frame from before hiding so
        // becoming visible renders fresh from current state and time.
        state.pipeline.borrow_mut().discard_frame();
    }
    let result = state.pipeline.borrow_mut().set_visible(next);
    if let Err(error) = result {
        let generation = state.pipeline.borrow().context().map_or_else(
            || state.runtime.context().generation(),
            |context| context.generation(),
        );
        settle_failed(state, view, generation, error);
    }
}

/// Positions the presentation layer over the surface's response — where a
/// leaf draws its content (`docs/layout-spec.md` §6) — and tells Core
/// Animation the frames are already at device-pixel size —
/// `updatePresentationFrame`.
fn update_presentation_frame(state: &SurfaceState, view: &Retained<SurfaceView>) {
    let layer = view.presentation_layer();
    let frame = view.presentation_frame();
    cocoa_ui::core_animation::without_animation(|| {
        cocoa_ui::core_animation::set_frame(&layer, frame);
        cocoa_ui::core_animation::set_contents_scale(&layer, state.geometry.get().scale);
    });
}

/// Geometry + deferred allocation — `initializeGpuIfNeeded`.
fn initialize_gpu(state: &Rc<SurfaceState>, view: &Retained<SurfaceView>) {
    let bounds = view.content_rect().size;
    if bounds.width <= 0.0 || bounds.height <= 0.0 {
        // A genuinely empty view cannot present at all: the live epoch
        // drops rather than carry a zero size beside a configured
        // drawable path — restored bounds re-enter through `attach`
        // below.
        let mut geometry = state.geometry.get();
        geometry.logical = kurbo::Size::ZERO;
        geometry.pixels = None;
        state.geometry.set(geometry);
        detach_if_attached(state);
        sync_visibility(state, view);
        return;
    }
    let Some(scale) = view.backing_scale() else {
        return;
    };
    if !prepare_presentation(state, view, scale) {
        return;
    }
    // The presenter is created where a frame could actually be shown:
    // laying out a covered window bought a link and drawables for frames
    // that never came. A `Detached` epoch under an open capture scope or
    // a parked wait does not re-enter through this door: the scope's or
    // the wait's own contract resumes it.
    if !can_present_now(view) || !state.presentation.borrow().can_attach(&state.park) {
        return;
    }
    attach(state, view);
}

/// The geometry and dynamic-range half of `initialize_gpu` — the part the
/// capture drive shares. `scale` is the scale the presentation renders at:
/// the window's backing scale on screen, the capture's off it.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the zero-bound guard keeps bounds positive, and a window's pixel size at its scale fits u32"
)]
fn prepare_presentation(
    state: &Rc<SurfaceState>,
    view: &Retained<SurfaceView>,
    scale: f64,
) -> bool {
    let bounds = view.content_rect().size;
    if bounds.width <= 0.0 || bounds.height <= 0.0 || scale <= 0.0 {
        return false;
    }

    let range = state.range.resolve(view);
    if state.range.configured.get() != Some(range) {
        detach_if_attached(state);
        configure_dynamic_range(state, view, range);
    }

    let logical = kurbo::Size::new(bounds.width, bounds.height);
    // Device pixels round up: a positive sub-pixel bound still covers a
    // real pixel row, never a truncated zero.
    let Some(width) = NonZeroU32::new((bounds.width * scale).ceil() as u32) else {
        return false;
    };
    let Some(height) = NonZeroU32::new((bounds.height * scale).ceil() as u32) else {
        return false;
    };
    let pixels = Some((width, height));
    let size_changed = state.geometry.get().pixels != pixels;
    state.geometry.set(SurfaceGeometry {
        scale,
        logical,
        pixels,
    });
    // Ahead of any frame at this geometry: the surface's first frame and
    // every later one at a changed size or scale find the content told.
    deliver_resize(state, logical, scale);
    if size_changed {
        state.presentation.borrow_mut().set_keep_redrawing(true);
    }
    update_presentation_frame(state, view);
    if let Some(attached) = state.presentation.borrow().attached() {
        attached
            .presenter
            .set_drawable_size(cocoa_ui::metal_presenter::drawable_size(
                width.get(),
                height.get(),
            ));
    }
    true
}

fn apply_presenter_rate(state: &SurfaceState, view: &PlatformView) {
    let Some(maximum) = display_rate(view) else {
        return;
    };
    let window_vote = state
        .window_votes
        .as_ref()
        .and_then(WindowFrameRateVotes::combined);
    let vote = combine(state.content_rate.get(), window_vote).unwrap_or(FrameRate::FAST);
    if let Some(attached) = state.presentation.borrow().attached() {
        attached.presenter.set_frame_rate(vote, maximum);
    }
}

/// Builds the `CAMetalLayer` presenter on the current context and owes the
/// first frame — the link's next update answers it.
fn attach(state: &Rc<SurfaceState>, view: &Retained<SurfaceView>) {
    debug_assert!(
        state.presentation.borrow().can_attach(&state.park),
        "attach only ever opens on a free surface"
    );
    let (width, height) = state
        .geometry
        .get()
        .pixels
        .expect("attach runs only after prepare_presentation resolves non-zero pixel bounds");
    let layer = view.presentation_layer();
    let weak = Rc::downgrade(state);
    let frame_view = view.clone();
    let on_frame = Rc::new(move |frame| {
        if let Some(state) = weak.upgrade() {
            // The link has no use for the drawable's outcome: an owed or
            // awaited frame already re-armed the surface's own demand.
            let _ = render_drawable(&state, &frame_view, frame);
        }
    });
    let presenter = MetalPresenter::new(
        objc2::MainThreadOnly::mtm(&**view),
        layer,
        on_frame,
        state.armed.is_some(),
    );
    let context = state.runtime.context();
    let device = crate::gpu_runtime::raw_metal_device(&context);
    presenter.set_device(&device);
    presenter.set_drawable_size(cocoa_ui::metal_presenter::drawable_size(
        width.get(),
        height.get(),
    ));
    let vote_listener = state.window_votes.as_ref().map(|votes| {
        let state = Rc::downgrade(state);
        let view = objc2::rc::Weak::new(&**view);
        votes.subscribe(move || {
            if let (Some(state), Some(view)) = (state.upgrade(), view.load()) {
                apply_presenter_rate(&state, view.as_platform_view());
            }
        })
    });
    // The first update answers the owed first frame — the window's reveal
    // waits on it. The owed first paint draws through the visibility gate
    // exactly once so an alpha-0 reveal window still gets its frame; only
    // a first-paint participant owes the reveal: a surface mounted behind
    // hidden or zero-alpha ancestors parks until it is shown.
    let first_paint = participates_in_first_paint(view);
    state.presentation.borrow_mut().attach(Attached {
        presenter,
        context,
        demand: Demand::new(first_paint),
        _vote_listener: vote_listener,
    });
    apply_presenter_rate(state, view.as_platform_view());
    update_presentation_demand(state, view);
}

/// Detaches the presenter for a window or range change: dropping the
/// `Attached` state releases the link and the demand epoch with it —
/// readiness re-arms and the next attach forces one frame through the
/// gates again. A stale frame's lease release can never reach the next
/// presenter's pool. The frame in flight drops with the epoch, without
/// waiting on the render thread; the renderer, its producer and its context
/// stay, so the reattached surface renders on them.
fn detach_if_attached(state: &SurfaceState) {
    state.presentation.borrow_mut().detach();
    state.pipeline.borrow_mut().discard_frame();
}

// MARK: - Frame scheduling (WuiDisplayLinkDriver + WuiRedrawCallback)

/// Re-runs `initialize_gpu` once a frame could be shown again, then drives
/// the clock and replays an owed frame — `updateDisplayLinkState`.
fn update_presentation_demand(state: &Rc<SurfaceState>, view: &Retained<SurfaceView>) {
    sync_visibility(state, view);
    if state.presentation.borrow().is_externally_driven() || state.park.is_held() {
        // A capture scope or a parked wait owns the surface's work
        // right now — the attach door and the link demand are theirs
        // to reopen, never this call's.
        return;
    }
    if state.presentation.borrow().is_detached() && can_present_now(view) {
        initialize_gpu(state, view);
        sync_visibility(state, view);
    }
    // Demand is `keepRedrawing`, an owed frame or a dirty redraw — the link
    // unpauses only while all visibility gates hold and answers the demand
    // at the next drawable delivery, at most one display interval later.
    // While the renderer is created or its frame is in flight the link
    // stays paused: the completion waker, not a tick, asks for the next
    // step.
    let device_healthy = state.runtime.context().device_lost_reason().is_none();
    let pipeline_awaiting = state.pipeline.borrow().awaiting();
    let first_paint_owed = state.presentation.borrow().first_paint_owed();
    let can_render = can_render_frame(view, first_paint_owed);
    state.presentation.borrow().sync_link_paused(
        &state.park,
        device_healthy,
        pipeline_awaiting,
        can_render,
    );
}

/// Rebinds the presenter to a newly published context generation even
/// when the underlying Metal device remains the same.
fn ensure_presenter(state: &SurfaceState, context: &Arc<SharedGpuContext>) {
    let mut slot = state.presentation.borrow_mut();
    let Some(attached) = slot.attached_mut() else {
        return;
    };
    if Arc::ptr_eq(&attached.context, context) {
        return;
    }
    // Context replacement keeps the layer and the link; the device swap
    // advances the presenter generation so frames from the old context
    // can never present.
    let device = crate::gpu_runtime::raw_metal_device(context);
    attached.presenter.set_device(&device);
    attached.context = context.clone();
}

/// The publication wake's replay — the `context_after` wait's wake runs
/// it once it clears the hold: a new context generation is the one
/// legitimate recovery, never a retry of the same frame on the
/// generation that failed. An enclosing capture is asked for a fresh
/// frame through its redraw contract, a windowed surface gets the owed
/// frame back as link demand — the next update answers it, ticking or
/// not — and a detached surface owes the frame through `attach` anyway.
fn publication_replay(
    state: &Rc<SurfaceState>,
    view: &Retained<SurfaceView>,
) -> impl FnOnce() + 'static {
    let weak = Rc::downgrade(state);
    let view = view.clone();
    move || {
        if let Some(state) = weak.upgrade() {
            // A capture scope open over the hold is asked for the owed
            // frame through the enclosing capture's redraw contract.
            let replay = state.presentation.borrow_mut().external_redraw();
            if let Some(redraw) = replay {
                redraw();
            } else {
                owe_and_reschedule(&state, &view);
            }
        }
    }
}

/// The publication wait's `Err` outcome — the runtime's rebuild budget is
/// spent, so no context will ever publish and the surface stays
/// unavailable: native readiness resolves as failure so `ready` waiters
/// never hang, and the demand gate keeps the link paused on the `Failed`
/// hold the park settled.
fn publication_unavailable(
    state: &Rc<SurfaceState>,
    view: &Retained<SurfaceView>,
) -> impl FnOnce() + 'static {
    let weak = Rc::downgrade(state);
    let view = view.clone();
    move || {
        if let Some(state) = weak.upgrade() {
            complete_ready(&state);
            update_presentation_demand(&state, &view);
        }
    }
}

/// Parks the surface on the `generation` publication wait — the
/// device-lost paths' `PendingRebuild`/`DeviceLost` settle, distinct
/// from a typed failure: readiness keeps waiting for a real frame. A
/// hold already parked or failed only re-arms on the newer generation;
/// an open capture scope survives either way.
fn park_for_publication(state: &Rc<SurfaceState>, view: &Retained<SurfaceView>, generation: u64) {
    state.park.park(
        &state.runtime,
        generation,
        || {
            // A live link is paused — a stale delivery still arriving
            // drops its drawable in `render_drawable`.
            state.presentation.borrow().pause_link();
        },
        publication_replay(state, view),
        publication_unavailable(state, view),
    );
}

/// What a delivered drawable carried away from [`render_drawable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrawableUse {
    /// Released unrendered: a stale delivery, a capture-owned surface, a
    /// gated frame, a parked context or a failure.
    Released,
    /// Released unwritten while the renderer is created or its frame is
    /// in flight; the frame stays owed.
    Awaiting,
    /// Released unwritten because the target failed the format contract;
    /// the frame stays owed.
    Unwritten,
    /// A produced frame composited into it, submitted for presentation.
    Submitted,
}

/// Renders one issued drawable and settles its receipt after GPU completion.
fn render_drawable(
    state: &Rc<SurfaceState>,
    view: &Retained<SurfaceView>,
    frame: DrawableFrame,
) -> DrawableUse {
    let external_redraw = {
        let mut presentation = state.presentation.borrow_mut();
        if let Some(redraw) = presentation.external_redraw() {
            // Capture-owned surfaces present nowhere themselves: the
            // delivered drawable is released unpresented and the redraw
            // goes to the enclosing capture — cloned out so the callback
            // cannot re-enter a live borrow.
            Some(redraw)
        } else {
            // A stale delivery — the link kept a queued update across a
            // detach, a failure settle or a device-loss park: release the
            // drawable's lease silently.
            if state.park.is_held() || presentation.is_detached() {
                return DrawableUse::Released;
            }
            None
        }
    };
    if let Some(redraw) = external_redraw {
        drop(frame);
        redraw();
        return DrawableUse::Released;
    }
    let first_paint_pending = state.presentation.borrow().first_paint_owed();
    if !can_render_frame(view, first_paint_pending) {
        owe_frame(state);
        sync_visibility(state, view);
        return DrawableUse::Released;
    }
    sync_visibility(state, view);

    // One context generation covers the render, the completion marker, and
    // the callback registration — a rebuild mid-frame cannot split them.
    let context = state.runtime.context();
    ensure_presenter(state, &context);

    // This drawable answers the work that was owed before submission.
    // A redraw arriving during its GPU work records fresh demand independently.
    state.presentation.borrow_mut().clear_frame_owed();
    let (width, height) = frame.drawable_size();
    let target_time = state.presentation_time.map(frame.target_time());
    let outcome = match render_to_metal_texture(
        state,
        view,
        &context,
        frame.texture(),
        width,
        height,
        state.geometry.get().scale,
        target_time,
        Pipelining::Continuous,
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            settle_failed(state, view, context.generation(), error);
            return DrawableUse::Released;
        }
    };
    let (needs_redraw, imported) = match outcome {
        FrameRender::PendingRebuild => {
            park_unrenderable_frame(state, view, context.generation());
            return DrawableUse::Released;
        }
        FrameRender::Awaiting => {
            // Nothing to show yet: the drawable drops unpresented and the
            // frame stays owed. The link pauses while the frame is in
            // flight — its completion, not a tick, asks for the next one.
            owe_and_reschedule(state, view);
            return DrawableUse::Awaiting;
        }
        FrameRender::Unwritten => {
            // The frame never wrote its target — drop it and owe it.
            defer_unwritten_drawable_frame(state, view);
            return DrawableUse::Unwritten;
        }
        FrameRender::Wrote {
            needs_redraw,
            imported,
        } => (needs_redraw, imported),
    };

    state
        .presentation
        .borrow_mut()
        .set_keep_redrawing(needs_redraw);
    apply_presenter_rate(state, view.as_platform_view());
    publish_content_accessibility(state, view);
    update_presentation_demand(state, view);

    submit_drawable_frame(state, view, &context, frame, imported.as_ref());
    DrawableUse::Submitted
}

/// Encodes the completion-marker submission — with an armed surface's
/// frozen copy riding the same queue — and registers its main-queue settle.
fn submit_drawable_frame(
    state: &Rc<SurfaceState>,
    view: &Retained<SurfaceView>,
    context: &Arc<SharedGpuContext>,
    frame: DrawableFrame,
    imported: Option<&wgpu::Texture>,
) {
    let weak = Sendable(Rc::downgrade(state));
    let view = Sendable(view.clone());
    let submitted_context = context.clone();
    let mut marker = context
        .device()
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("gpu surface frame completion marker"),
        });
    // An armed surface copies the just-written drawable into its frozen
    // slot inside this same submission — GPU→GPU, ordered after the
    // render on the shared queue. The copy rides the work item and the
    // settle promotes it only on a real `PresentedFrame` receipt.
    let frozen = state.armed.as_ref().and_then(|armed| {
        armed.encode_copy(
            context,
            imported.expect("an armed surface imports its target"),
            frame.drawable_size(),
            &mut marker,
        )
    });
    let mut frozen = frozen.map(Sendable);
    // The owned drawable crosses the completion-driver hop and returns to
    // the main queue before it is presented or released.
    let mut frame_slot = Some(Sendable(frame));
    crate::gpu_completion::submit_with_completion(
        MainThreadMarker::new().expect("GpuSurface frames render on the main thread"),
        marker,
        context,
        move |result| {
            cocoa_ui::main_queue::enqueue(move |_mtm| {
                let Some(state) = weak.get().upgrade() else {
                    return;
                };
                let Sendable(frame) = frame_slot.take().expect("completion fires once");
                let frozen = frozen.take().map(|Sendable(copy)| copy);
                settle_submitted_frame(
                    &state,
                    view.get(),
                    frame,
                    &submitted_context,
                    &result,
                    frozen,
                );
            });
        },
    );
}

/// The onscreen completion's main-queue settle: the submission's own
/// result is matched first — `Err(SubmissionFailed)` is the same
/// device-loss settle the `PendingRebuild` render arm takes — then a
/// live submission settles its owned slot by the
/// [`CompletionValidity`] contract.
fn settle_submitted_frame(
    state: &Rc<SurfaceState>,
    view: &Retained<SurfaceView>,
    frame: DrawableFrame,
    submitted_context: &Arc<SharedGpuContext>,
    result: &Result<(), crate::gpu_completion::SubmissionFailed>,
    frozen: Option<crate::frozen_frame::FrozenFrame>,
) {
    match result {
        Err(_) => {
            // The submitted generation died in flight — the fence
            // settled on a dead queue and the drawable holds no ready
            // pixels. Park until publication replays the owed frame on
            // a live context.
            if let Some(copy) = frozen
                && let Some(armed) = state.armed.as_ref()
            {
                armed.recycle(copy);
            }
            owe_frame(state);
            park_for_publication(state, view, submitted_context.generation());
        }
        Ok(()) => {
            settle_frame_completion(state, view, frame, submitted_context, frozen);
        }
    }
}

/// What a still-open in-flight submission may do with the current epoch.
enum CompletionValidity {
    /// The submitted context generation is still current: the frame's
    /// ownership and device health were checked and the completion may
    /// settle readiness normally.
    Current,
    /// A newer publication already landed: the completion is stale — it
    /// releases only its own lease. It must never settle or overwrite a
    /// newer epoch's failure flag, readiness or watch; the owed work
    /// replays on the current generation.
    Obsolete,
}

/// The exact-generation validity check shared by the onscreen and
/// external-capture completions, so neither can diverge.
fn submission_validity(
    state: &Rc<SurfaceState>,
    submitted_context: &Arc<SharedGpuContext>,
) -> CompletionValidity {
    if submitted_context.generation() != state.runtime.context().generation() {
        return CompletionValidity::Obsolete;
    }
    CompletionValidity::Current
}

/// A submitted onscreen frame's main-queue completion: releases the
/// in-flight lease, then settles the owned frame's slot by the
/// [`CompletionValidity`] contract.
fn settle_frame_completion(
    state: &Rc<SurfaceState>,
    view: &Retained<SurfaceView>,
    frame: DrawableFrame,
    submitted_context: &Arc<SharedGpuContext>,
    frozen: Option<crate::frozen_frame::FrozenFrame>,
) {
    // Every arm but the presented one recycles the copy target — the
    // frame's pixels never reached the screen.
    let settle_copy = |frozen: Option<crate::frozen_frame::FrozenFrame>| {
        if let (Some(armed), Some(copy)) = (state.armed.as_ref(), frozen) {
            armed.recycle(copy);
        }
    };
    match submission_validity(state, submitted_context) {
        CompletionValidity::Obsolete => {
            // Stale: drop the slot — the owed frame replays on the
            // current context; readiness, failure and watch untouched.
            settle_copy(frozen);
            owe_and_reschedule(state, view);
            return;
        }
        CompletionValidity::Current => {}
    }
    // A frame may only present on a free `Attached` epoch: a capture
    // scope or a parked wait already owns the redraw or the recovery,
    // so this completion owes the frame back instead of presenting.
    let (eligible, first_paint_owed) = {
        let presentation = state.presentation.borrow();
        (
            presentation.is_onscreen_attach_eligible(&state.park),
            presentation.first_paint_owed(),
        )
    };
    let presentable = eligible && can_present_now(view) && can_render_frame(view, first_paint_owed);
    if !presentable {
        settle_copy(frozen);
        owe_and_reschedule(state, view);
        return;
    }
    let presented = frame.present();
    if let Some(_receipt) = presented {
        // A presented frame makes this generation productive —
        // the runtime's unproductive-loss detector keys on it.
        submitted_context.note_frame_presented();
        state.presentation.borrow_mut().record_presented();
        // The frame's pixels reached the screen — the copy becomes the
        // surface's frozen frame.
        if let (Some(armed), Some(copy)) = (state.armed.as_ref(), frozen) {
            armed.promote(copy);
        }
        complete_ready(state);
    } else {
        // The buffers were replaced while this frame was in flight —
        // owe it again rather than reveal a hole.
        settle_copy(frozen);
        owe_frame(state);
    }
    update_presentation_demand(state, view);
}

/// Settles a typed [`HostedError`] as an explicit native rendering
/// failure: reported through tracing (the native `os_log` channel), native
/// readiness resolves as failure so `ready` waiters never hang, and the
/// instance stops scheduling — the publication park gates out every
/// later tick, on-demand render and redraw wake. There is no
/// automatic retry and no fallback presentation; the only legitimate
/// recovery is a new context generation, which the parked
/// `context_after` wake rebinds against — `settle_failed` arms that
/// subscription itself so a failure on an otherwise healthy context
/// still reaches the recovery path.
fn settle_failed(
    state: &Rc<SurfaceState>,
    view: &Retained<SurfaceView>,
    generation: u64,
    error: HostedError,
) {
    let failure: Arc<dyn std::error::Error + Send + Sync> = Arc::new(error);
    // The failure IS the hold transition: the parked wait is armed on
    // the exact generation the failure happened under — `context_after`
    // never resolves on it, so the failed one is never retried, and a
    // later — including already-published — rebuild rebinds the surface.
    // The failed frame's pixels never landed — the wake replays the owed
    // work through the surface's own contract. An open capture scope is
    // untouched: its `end` still balances.
    let settled = state.park.fail(
        &state.runtime,
        generation,
        failure.clone(),
        || {
            // A failure supersedes a park — the parked wait is replaced
            // by the failed one, cancelling the previous task.
            state.presentation.borrow_mut().pause_and_stop_redrawing();
        },
        publication_replay(state, view),
        publication_unavailable(state, view),
    );
    if !settled {
        // The owner already settled this failure — the requesting
        // participant's own `Err` arm settled synchronously while its
        // routed copy was still queued. No second log, no re-armed
        // watch, no second readiness resolution.
        return;
    }
    tracing::error!(
        "native rendering failed; the surface stops scheduling until a new context generation rebinds it: {failure}"
    );
    complete_ready(state);
    update_presentation_demand(state, view);
    // A capture holding a scope may be parked on a `Deferred` this
    // surface answered an earlier pass — a renderer still being created,
    // a frame in flight — while the failure settled elsewhere: in another
    // pass of the same capture, a frame completion or a routed batch
    // failure. No frame can ever replay that deferral on the failed
    // generation, so the settle is the redraw the capture retries on, and
    // the retry reads the terminal `Failed` the hold now answers. It goes
    // through the surface's own redraw channel, never the hook directly:
    // the settle can run inside the capture's own submission.
    if state.presentation.borrow().is_externally_driven() {
        state.redraw_handle.request_redraw();
    }
}

/// `handleRedrawRequest`: the redraw waker's main-queue body — republishes
/// accessibility, re-measures against the last proposal, then renders.
fn handle_redraw_request(state: &Rc<SurfaceState>, view: &Retained<SurfaceView>) {
    state.presentation.borrow_mut().mark_dirty();
    state.needs_a11y_refresh.set(true);
    if take_measurement_invalidation(state) {
        crate::invalidation::invalidate_layout_hierarchy(view.as_platform_view());
    }
    let external_redraw = state.presentation.borrow_mut().external_redraw();
    if let Some(redraw) = external_redraw {
        redraw();
    } else {
        // A redraw request is demand: the next link update answers it.
        update_presentation_demand(state, view);
    }
}

/// The frame-completion waker's main-queue body: the renderer's creation or
/// its frame settled on the render thread's reply. A settled step asks for
/// the frame that shows it — through the enclosing capture's redraw while a
/// capture scope owns the surface, otherwise as owed link demand — and a
/// failure settles on the context generation the renderer was bound to.
fn handle_frame_completion(state: &Rc<SurfaceState>, view: &Retained<SurfaceView>) {
    let Some(generation) = state
        .pipeline
        .borrow()
        .context()
        .map(|context| context.generation())
    else {
        return;
    };
    let mut cx = core::task::Context::from_waker(&state.frame_waker);
    let polled = state.pipeline.borrow_mut().poll(&mut cx);
    match polled {
        // Nothing settled: still running, or another step took what did —
        // and a capture pass that took it sent the redraw a deferred pass
        // was owed (`External::owe_redraw`).
        core::task::Poll::Pending | core::task::Poll::Ready(Ok(false)) => {}
        core::task::Poll::Ready(Err(error)) => settle_failed(state, view, generation, error),
        core::task::Poll::Ready(Ok(true)) => {
            let external_redraw = state.presentation.borrow_mut().external_redraw();
            if let Some(redraw) = external_redraw {
                redraw();
            } else {
                owe_and_reschedule(state, view);
            }
        }
    }
}

/// Whether the host laid this surface out with a measurement the renderer no
/// longer gives — `takeMeasurementInvalidation`.
fn take_measurement_invalidation(state: &SurfaceState) -> bool {
    let Some(last) = state.measurement.get() else {
        return false;
    };
    let measured = state.view.borrow().measure(last.proposal);
    let changed = last.size != measured.size;
    if changed {
        state.measurement.set(Some(LastMeasurement {
            proposal: last.proposal,
            size: measured.size,
        }));
    }
    changed
}

/// Publishes the content's label and value — `publishContentAccessibility`:
/// an application-set value on this very view always wins.
fn publish_content_accessibility(state: &SurfaceState, view: &Retained<SurfaceView>) {
    if !state.needs_a11y_refresh.replace(false) {
        return;
    }
    let (label, value) = {
        let view = state.view.borrow();
        (view.accessibility_label(), view.accessibility_value())
    };
    publish_accessibility(view.as_platform_view(), label.as_deref(), value.as_deref());
}

/// Writes label/value through the platform accessibility channel — the two
/// `publishContentAccessibility*` halves.
fn publish_accessibility(view: &cocoa_ui::PlatformView, label: Option<&str>, value: Option<&str>) {
    cocoa_ui::view::set_accessibility_content(view, label, value);
}

/// Runs the frame after which `ready` waiters wake — `completeReady`.
fn complete_ready(state: &SurfaceState) {
    for waker in state.ready_waiters.borrow_mut().drain(..) {
        waker.wake();
    }
}

// MARK: - Visibility watch

/// (Re)binds the surface's visibility watch to the hierarchy `view` now
/// sits in — ancestors, scroll viewports and the owning window or scene —
/// so each edge that can change [`is_effectively_visible`] re-runs the
/// presentation demand.
fn refresh_visibility_watch(state: &Rc<SurfaceState>, view: &Retained<SurfaceView>) {
    let platform = view.as_platform_view();
    let mut slot = state.visibility_watch.borrow_mut();
    if let Some(watch) = slot.as_ref() {
        watch.refresh(platform);
        return;
    }
    let weak = Rc::downgrade(state);
    let target = view.clone();
    *slot = Some(cocoa_ui::visibility::VisibilityWatch::new(
        platform,
        Rc::new(move || {
            if let Some(state) = weak.upgrade() {
                update_presentation_demand(&state, &target);
            }
        }),
    ));
}

// MARK: - Input (WuiGpuSurfaceInput)

/// The input responder overlay `wants_input_events` installs — the kit's
/// `InputView` forwarding `SurfaceEvent`s translated for the semantic view.
///
/// The handlers capture `state` and `view` strongly; the owning leaf keeps a
/// [`cocoa_ui::HandlerTeardown`] guard on the returned `InputView` so every
/// slot clears at the leaf's release boundary.
fn install_input(
    view: &Retained<SurfaceView>,
    state: &Rc<SurfaceState>,
    mtm: cocoa_ui::MainThreadMarker,
) -> Option<Retained<PlatformInputView>> {
    if !state.wants_input_events {
        return None;
    }
    let input = platform_input_view(mtm);
    let translator = crate::gpu_input::Translator::default();
    #[cfg(target_os = "macos")]
    let had_surface_cursor = core::cell::Cell::new(false);
    let deliver: Rc<dyn Fn(cocoa_ui::input::SurfaceEvent) -> bool> = {
        let state = Rc::clone(state);
        let host = view.clone();
        Rc::new(move |event| {
            let mut handled = false;
            for event in translator.translate(&event) {
                handled |= state.view.borrow().input(&event).is_handled();
            }
            #[cfg(target_os = "macos")]
            crate::components::cursor::apply_surface_cursor(
                &had_surface_cursor,
                state.view.borrow().cursor_style(),
            );
            // The event's frame request rides the same coalescing as a redraw
            // request.
            let external_redraw = state.presentation.borrow_mut().external_redraw();
            if let Some(redraw) = external_redraw {
                redraw();
            } else {
                state.presentation.borrow_mut().set_keep_redrawing(true);
                update_presentation_demand(&state, &host);
            }
            handled
        })
    };
    let deliver_void: Rc<dyn Fn(cocoa_ui::input::SurfaceEvent)> = {
        let deliver = Rc::clone(&deliver);
        Rc::new(move |event| {
            let _ = deliver(event);
        })
    };
    input.set_event_handler({
        let deliver = Rc::clone(&deliver_void);
        move |event| deliver(event)
    });
    #[cfg(target_os = "macos")]
    input.set_key_equivalent_handler({
        let deliver = Rc::clone(&deliver);
        move |event| deliver(event)
    });
    let caret = {
        let state = Rc::clone(state);
        move || {
            state.view.borrow().ime_caret().map(|rect| {
                cocoa_ui::Rect::new(
                    rect.origin().x,
                    rect.origin().y,
                    rect.size().width,
                    rect.size().height,
                )
            })
        }
    };
    input.set_text_input_client(Rc::new(cocoa_ui::text_input::StreamTextInputClient::new(
        deliver_void,
        caret,
        &input,
    )));
    // The responder fills the surface's content rect and sits on top of it.
    cocoa_ui::view::set_frame(input.as_ref(), view.content_rect());
    cocoa_ui::view::set_autoresizing_flexible_size(input.as_ref());
    cocoa_ui::view::add_subview(view.as_platform_view(), input.as_ref());
    Some(input)
}

// MARK: - Capturable (WuiMetalViewCapture's surface half)

/// The surface installed on the view's capturable slot, for
/// `ViewCapture`'s resolver, `view.ready()` and the capture drive's
/// [`Presentation`].
struct Capturable {
    state: Rc<SurfaceState>,
    view: Retained<SurfaceView>,
}

impl Capturable {
    /// Whether one on-screen frame has landed — readiness comes only from a
    /// `PresentedFrame` receipt, never from an offscreen capture completion.
    fn presented(&self) -> bool {
        self.state.presentation.borrow().has_presented()
    }

    /// Whether this surface gates its window's first-paint readiness —
    /// see [`participates_in_first_paint`].
    fn participates(&self) -> bool {
        !self.state.park.is_failed() && participates_in_first_paint(&self.view)
    }

    /// Registers `waker` and requests the owed first frame: lay out, make
    /// sure the GPU context is up, arm the reveal wait so the link answers
    /// it instead of parking forever.
    fn register_waiter(&self, waker: std::task::Waker) {
        if self.presented() || self.state.park.is_failed() {
            return;
        }
        cocoa_ui::view::layout_immediately(self.view.as_platform_view());
        self.state.ready_waiters.borrow_mut().push(waker);
        self.state.presentation.borrow_mut().arm_first_paint();
        update_presentation_demand(&self.state, &self.view);
    }
}

impl cocoa_ui::capture::CapturableSurface for Capturable {
    fn capture_pixel_format(&self) -> MTLPixelFormat {
        state_format(&self.state)
    }

    fn presentation_layer(&self) -> Option<Retained<objc2_quartz_core::CALayer>> {
        Some(self.view.presentation_layer().into_super())
    }

    fn can_present(&self) -> bool {
        can_present_now(&self.view)
    }

    fn begin_capture_suppression(&self) {
        if self.state.presentation.borrow_mut().begin_suppression() {
            set_presentation_hidden(&self.view, true);
        }
    }

    fn end_capture_suppression(&self) {
        match self.state.presentation.borrow_mut().end_suppression() {
            EndSuppression::StillSuppressed => {}
            EndSuppression::Show => set_presentation_hidden(&self.view, false),
            EndSuppression::Unbalanced => {
                waterui_core::contract_violation!(
                    "GpuSurface capture suppression scopes are unbalanced; the end is ignored"
                );
            }
        }
    }

    fn begin_external_rendering(&self, on_redraw: Rc<dyn Fn()>) {
        let opened = self
            .state
            .presentation
            .borrow_mut()
            .begin_external(on_redraw);
        if !opened {
            return;
        }
        // A frame the link submitted ahead was begun at a display update's
        // time; the capture's frames are begun at its own instant.
        self.state.pipeline.borrow_mut().discard_frame();
        sync_visibility(&self.state, &self.view);
    }

    fn end_external_rendering(&self, resume: bool) {
        match self.state.presentation.borrow_mut().end_external() {
            EndExternal::Nested | EndExternal::OrphanedDrained => return,
            EndExternal::Unbalanced => {
                waterui_core::contract_violation!(
                    "GpuSurface external rendering scopes are unbalanced; the end is ignored"
                );
                return;
            }
            EndExternal::Closed => {}
        }
        sync_visibility(&self.state, &self.view);
        if resume {
            owe_and_reschedule(&self.state, &self.view);
        }
    }

    fn prepare_external_render(
        &self,
        texture: &objc2::runtime::ProtocolObject<dyn MTLTexture>,
    ) -> bool {
        self.state.declares_format(texture.pixelFormat())
    }

    fn has_presented_frame(&self) -> bool {
        self.presented()
    }

    fn participates_in_first_paint(&self) -> bool {
        self.participates()
    }

    fn register_ready_waiter(&self, waker: std::task::Waker) {
        self.register_waiter(waker);
    }

    fn presentation_failed(&self) -> bool {
        self.state.park.is_failed()
    }

    /// The armed slot's last presented frame plus the view's
    /// presentation layer — the retirement hand-off. An unarmed surface
    /// mounts no frozen stand-in and answers `None`.
    fn take_frozen_frame(
        &self,
    ) -> (
        Option<cocoa_ui::capture::FrozenSurface>,
        Retained<objc2_quartz_core::CAMetalLayer>,
    ) {
        let armed = self.state.armed.as_ref().expect(
            "a GPU surface inside a retiring transition subtree renders under SnapshotDemand",
        );
        (
            armed
                .take()
                .map(crate::frozen_frame::FrozenFrame::into_surface),
            self.view.presentation_layer(),
        )
    }

    fn render_prepared_external_texture(
        &self,
        texture: &objc2::runtime::ProtocolObject<dyn MTLTexture>,
        width: u32,
        height: u32,
        completion: cocoa_ui::capture::SurfaceCaptureCompletion,
    ) {
        if self.state.park.is_held() {
            // A parked or failed surface owes its next frame to the
            // publication wake, not to a new render on the same context:
            // re-rendering here would retry the settled frame, log again
            // and re-arm the watch. The hold's outcome answers the
            // capture — terminal `Failed` for a settled failure, deferred
            // for a park — and the wake replays through `capture.redraw`.
            completion(Err(self.state.park.capture_error()));
            return;
        }
        // SAFETY: `texture` is the live texture the capture pipeline retained
        // for this call; `retain` takes our own reference.
        let texture = unsafe {
            Retained::<objc2::runtime::ProtocolObject<dyn MTLTexture>>::retain(
                std::ptr::from_ref(texture).cast_mut(),
            )
        }
        .expect("`retain` of a pointer made from a reference is non-null");
        let context = self.state.runtime.context();
        // An explicit capture renders at the shared anchor's capture time —
        // its own exact instant, never a borrowed or approximated frame
        // timestamp.
        let target_time = self.state.presentation_time.capture_time();
        let outcome = match render_to_metal_texture(
            &self.state,
            &self.view,
            &context,
            texture,
            width,
            height,
            self.state.geometry.get().scale,
            target_time,
            Pipelining::PerTarget,
        ) {
            Ok(outcome) => outcome,
            Err(error) => {
                fail_external_frame(&self.state, &self.view, &context, error, completion);
                return;
            }
        };
        let imported = match outcome {
            FrameRender::PendingRebuild => {
                complete_ready(&self.state);
                // The capture's deferred frame replays through the redraw
                // contract: publication resolves the parked wait, and the
                // externally rendered surface's wake turns it into a
                // redraw notification to the enclosing capture — the
                // parent's owed frame then re-renders.
                park_for_publication(&self.state, &self.view, context.generation());
                completion(Err(cocoa_ui::capture::CaptureError::Deferred));
                return;
            }
            FrameRender::Awaiting => {
                // The frame is in flight: the capture defers, and the
                // step's settle owes the enclosing capture the redraw
                // that composites it — paid by the completion wake, or by
                // another pass of the scope that takes the step first.
                self.state.presentation.borrow_mut().owe_external_redraw();
                completion(Err(cocoa_ui::capture::CaptureError::Deferred));
                return;
            }
            FrameRender::Unwritten => {
                defer_unwritten_external_frame(&self.state);
                completion(Err(cocoa_ui::capture::CaptureError::Deferred));
                return;
            }
            FrameRender::Wrote { imported, .. } => imported,
        };
        // This pass took a settled step another pass of the scope may have
        // deferred on; the completion wake that follows finds nothing left
        // to settle, so the owed redraw is sent here — through the
        // surface's own redraw channel, never the hook directly: this runs
        // inside the capture's submission.
        if self
            .state
            .presentation
            .borrow_mut()
            .take_external_owed_redraw()
        {
            self.state.redraw_handle.request_redraw();
        }
        let weak = Sendable(Rc::downgrade(&self.state));
        let view = Sendable(self.view.clone());
        let submitted_context = context.clone();
        let mut marker = context
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("gpu surface external completion marker"),
            });
        // An armed surface copies the external target it just wrote —
        // an externally rendered surface's screen pixels are what its
        // capture composed — inside this same submission.
        let frozen = self.state.armed.as_ref().and_then(|armed| {
            armed.encode_copy(
                &context,
                imported
                    .as_ref()
                    .expect("an armed surface imports its target"),
                (width, height),
                &mut marker,
            )
        });
        submit_external_marker(&weak, &view, submitted_context, marker, frozen, completion);
    }
}

/// The external render's marker submission: the fence's completion
/// answers the capture by the same exact-generation contract the
/// onscreen settle uses — `Current` + `Ok` promotes, everything else
/// recycles.
fn submit_external_marker(
    weak: &Sendable<std::rc::Weak<SurfaceState>>,
    view: &Sendable<Retained<SurfaceView>>,
    submitted_context: Arc<SharedGpuContext>,
    marker: wgpu::CommandEncoder,
    frozen: Option<crate::frozen_frame::FrozenFrame>,
    completion: cocoa_ui::capture::SurfaceCaptureCompletion,
) {
    let weak = Sendable(weak.get().clone());
    let view = Sendable(view.get().clone());
    let mut frozen = frozen.map(Sendable);
    let context = submitted_context.clone();
    crate::gpu_completion::submit_with_completion(
        MainThreadMarker::new().expect("GpuSurface external renders complete on the main thread"),
        marker,
        &context,
        move |result| {
            // `on_submitted_work_done` closures can run on any thread
            // that maintains the device — hop to the main queue before
            // touching the weak state handle.
            cocoa_ui::main_queue::enqueue(move |_mtm| {
                let frozen = frozen.take().map(|Sendable(copy)| copy);
                let Some(state) = weak.get().upgrade() else {
                    completion(Err(cocoa_ui::capture::CaptureError::Deferred));
                    return;
                };
                let settle_copy = |frozen: Option<crate::frozen_frame::FrozenFrame>| {
                    if let (Some(armed), Some(copy)) = (state.armed.as_ref(), frozen) {
                        armed.recycle(copy);
                    }
                };
                match result {
                    Err(_) => {
                        settle_copy(frozen);
                        complete_ready(&state);
                        park_for_publication(&state, view.get(), submitted_context.generation());
                        completion(Err(cocoa_ui::capture::CaptureError::Deferred));
                    }
                    Ok(()) => match submission_validity(&state, &submitted_context) {
                        CompletionValidity::Obsolete => {
                            settle_copy(frozen);
                            completion(Err(cocoa_ui::capture::CaptureError::Deferred));
                        }
                        CompletionValidity::Current => {
                            if state.park.is_held() {
                                settle_copy(frozen);
                                completion(Err(state.park.capture_error()));
                                return;
                            }
                            if let (Some(armed), Some(copy)) = (state.armed.as_ref(), frozen) {
                                armed.promote(copy);
                            }
                            completion(Ok(()));
                        }
                    },
                }
            });
        },
    );
}

/// The presentation format the surface negotiated. A capture before the
/// dynamic range is configured is a contract violation of the capture
/// pipeline; the standard-range format is used.
fn state_format(state: &SurfaceState) -> MTLPixelFormat {
    state.range.pixel_format().unwrap_or_else(|| {
        waterui_core::contract_violation!(
            "GpuSurface must have a configured dynamic range before external capture; \
             the standard-range format is used"
        );
        MTLPixelFormat::BGRA8Unorm_sRGB
    })
}

/// Shows or hides the presentation layer — `setPresentationHidden`.
///
/// Called only inside `ViewCapture`'s outer disabled-actions transaction,
/// which owns the one commit covering suppression open, the native
/// raster draw and suppression close: this setter must not open, commit or
/// flush a transaction of its own — the suppressed state can then never
/// reach the on-screen tree.
fn set_presentation_hidden(view: &Retained<SurfaceView>, hidden: bool) {
    let layer = view.presentation_layer();
    if layer.isHidden() == hidden {
        return;
    }
    layer.setHidden(hidden);
}

/// The sendable wrapper for main-thread-only state crossing the redraw
/// waker and completion-driver boundaries.
struct Sendable<T>(T);

impl<T> Sendable<T> {
    /// Reads the wrapped value — method access keeps closure captures on the
    /// whole cell, where the `Send`/`Sync` contract lives.
    const fn get(&self) -> &T {
        &self.0
    }
}

// SAFETY: the wrapped value is only ever produced/consumed on the main
// thread — the drivers park the closure on theirs and fire it back through
// the main queue.
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl<T> Send for Sendable<T> {}
// SAFETY: as `Send`.
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl<T> Sync for Sendable<T> {}

/// The platform's input overlay view type.
#[cfg(target_os = "macos")]
type PlatformInputView = cocoa_ui::appkit::input_view::InputView;

/// The platform's input overlay view type.
#[cfg(target_os = "ios")]
type PlatformInputView = cocoa_ui::uikit::input_view::InputView;

/// The platform's input overlay view.
#[cfg(target_os = "macos")]
fn platform_input_view(mtm: cocoa_ui::MainThreadMarker) -> Retained<PlatformInputView> {
    cocoa_ui::appkit::input_view::InputView::new(mtm)
}

/// The platform's input overlay view.
#[cfg(target_os = "ios")]
fn platform_input_view(mtm: cocoa_ui::MainThreadMarker) -> Retained<PlatformInputView> {
    cocoa_ui::uikit::input_view::InputView::new(mtm)
}

/// Dropping tears down the mounted surface: the presentation detach,
/// content unmount and handler cleanup the mount itself owns.
struct MountGuard {
    view: Retained<SurfaceView>,
    state: Rc<SurfaceState>,
    input: Option<Retained<cocoa_ui::PlatformView>>,
}

impl core::fmt::Debug for MountGuard {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MountGuard").finish_non_exhaustive()
    }
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        // An open external-render scope outlives the mount: the capture's
        // registration ends it on a later settle or map part, on this same
        // queue. `teardown` detaches the epoch, transitions any open scope to
        // `CaptureScope::Orphaned(depth)` so late ends drain quietly while
        // still catching unbalanced ends, and hands back the hook to wake.
        let open_redraw = self.state.presentation.borrow_mut().teardown();
        self.state.park.clear();
        self.state.visibility_watch.borrow_mut().take();
        self.state.visible.set(false);
        self.state.view.borrow().set_visible(false);
        self.state.view.borrow_mut().unmount();
        self.state.pipeline.borrow_mut().unbind();
        if let Some(input) = &self.input {
            cocoa_ui::view::remove_from_superview(input);
        }
        // Remove callbacks that retain the mount and its native view.
        self.view.set_layout_handler(|| {});
        self.view.set_window_changed_handler(|| {});
        self.view.set_backing_changed_handler(|| {});
        self.view.set_visibility_changed_handler(|| {});
        self.view.capturable_slot().clear();
        // The capture holding that scope has lost content it may have
        // deferred on: this surface can never redraw again, so its
        // departure is the wake the capture's retry waits for.
        if let Some(redraw) = open_redraw {
            redraw();
        }
    }
}

/// Waits until every mounted capturable output inside `view`'s subtree —
/// GPU surfaces and filtered outputs alike — has presented a frame:
/// `WuiAnyView.ready()`.
#[allow(clippy::future_not_send)]
pub async fn wait_for_first_frames(view: &cocoa_ui::PlatformView) {
    // Non-participants (a hidden, clipped or unpresentable surface) never
    // gate the reveal — and never owe a frame.
    let mut surfaces = Vec::new();
    cocoa_ui::capture::collect_capturables(view, &mut |surface| {
        if surface.participates_in_first_paint() && !surface.has_presented_frame() {
            surfaces.push(Rc::clone(surface));
        }
    });
    wait_for_presented(&surfaces).await;
}

/// Waits until every surface in `surfaces` has presented its first
/// frame — the wait [`wait_for_first_frames`] runs, covering only the set
/// its caller collected. Each surface it waits on owes a frame whose
/// every deferral
/// — an in-flight replay, a parked device-loss rebuild — ends in a frame
/// or a settled terminal failure: the wait always has an end condition.
#[expect(
    clippy::future_not_send,
    reason = "the wait runs on the main thread; the Rc surfaces it holds are not Send"
)]
pub async fn wait_for_presented(surfaces: &[Rc<dyn cocoa_ui::capture::CapturableSurface>]) {
    core::future::poll_fn(|cx| {
        let mut pending = false;
        for surface in surfaces {
            if !surface.has_presented_frame() && !surface.presentation_failed() {
                surface.register_ready_waiter(cx.waker().clone());
                pending = true;
            }
        }
        if pending {
            core::task::Poll::Pending
        } else {
            core::task::Poll::Ready(())
        }
    })
    .await;
}

// MARK: - SubView (WuiGraphicsPrimitiveSizing)

/// The leaf's layout: the hosted view measures under the proposal it was
/// last given, reusing the stale box while a capture-owned frame runs.
struct SurfaceSubView {
    state: Rc<SurfaceState>,
}

impl SubView for SurfaceSubView {
    fn resolve_extent(
        &self,
        bounds: Rect,
        proposal: ProposalSize,
    ) -> Result<ResolvedExtent, LayoutError> {
        ResolvedExtent::centred(bounds, self.measure(proposal).size)
    }

    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        let measured = self.state.view.borrow().measure(proposal);
        self.state.measurement.set(Some(LastMeasurement {
            proposal,
            size: measured.size,
        }));
        measured
    }

    fn stretch_axis(&self) -> StretchAxis {
        self.state.view.borrow().stretch_axis()
    }

    fn priority(&self) -> i32 {
        0
    }
}

// MARK: - Install

/// The `gpu_surface` realizations — `Native<GpuContentLeaf>` and
/// `Native<ExternalFrameView>` share presentation.
pub fn realize_gpu_view(view: GpuContentLeaf, ctx: &RenderContext<'_>) -> NativeLeaf {
    build_surface(view, "GPU content", ctx)
}

pub fn realize_external_frame_view(view: ExternalFrameView, ctx: &RenderContext<'_>) -> NativeLeaf {
    build_surface(view, "external frame", ctx)
}

/// The leaf construction the GPU-surface realizations share —
/// `GpuView` and `ExternalFrameView`. Without a GPU runtime the view
/// (named `kind` in the report) mounts empty instead.
fn build_surface<V: HostedView + 'static>(
    view: V,
    kind: &str,
    ctx: &crate::contract::RenderContext<'_>,
) -> NativeLeaf {
    let Some(runtime) = crate::gpu_runtime::runtime(ctx.env()) else {
        return crate::gpu_runtime::unavailable_leaf(ctx.mtm(), kind);
    };
    build_surface_parts(view, runtime, ctx).0
}

/// The single production mount path and its typed capture owner.
fn build_surface_parts<V: HostedView + 'static>(
    view: V,
    runtime: GpuRuntime,
    ctx: &crate::contract::RenderContext<'_>,
) -> (NativeLeaf, Rc<Capturable>) {
    {
        let mtm = ctx.mtm();
        let platform_view = SurfaceView::new(mtm);
        let state = Rc::new_cyclic(|weak| {
            SurfaceState::new(
                weak,
                runtime,
                Box::new(view),
                &platform_view,
                mtm,
                ctx.env(),
            )
        });
        state.view.borrow_mut().mount(&state.redraw_handle);
        if let Some((label, value)) = state.view.borrow().a11y_signals() {
            let watch = |signal: &Computed<Option<Str>>| {
                let redraw = state.redraw_handle.clone();
                signal.watch(move |_| redraw.request_redraw())
            };
            *state.a11y_watchers.borrow_mut() = Some([watch(label), watch(value)]);
        }

        // Captures resolve surfaces through the slot on the view itself;
        // the mount guard owns removal.
        let capturable = Rc::new(Capturable {
            state: state.clone(),
            view: platform_view.clone(),
        });
        let registered: Rc<dyn cocoa_ui::capture::CapturableSurface> = capturable.clone();
        platform_view.capturable_slot().install(&registered);

        let input_view = install_input(&platform_view, &state, mtm);
        wire_view_handlers(&platform_view, &state, input_view.as_ref());

        let mount_guard = MountGuard {
            view: platform_view.clone(),
            state: state.clone(),
            input: input_view
                .as_ref()
                .map(|input| Retained::into_super(Retained::clone(input))),
        };
        let mut leaf = NativeLeaf::new(&platform_view, SurfaceSubView { state });
        leaf.keep(platform_view);
        leaf.keep(registered);
        leaf.keep(mount_guard);
        if let Some(input) = input_view {
            // The responder's handler slots capture `state` and the surface
            // view strongly; the guard clears them at the leaf's release
            // boundary so a responder retained past the leaf cannot pin them.
            leaf.keep(cocoa_ui::HandlerTeardown::new(input));
        }
        (leaf, capturable)
    }
}

/// `build_surface`'s platform-view handlers — layout, window moves, backing
/// changes and occlusion all route into the shared state.
fn wire_view_handlers(
    platform_view: &Retained<SurfaceView>,
    state: &Rc<SurfaceState>,
    input_view: Option<&Retained<PlatformInputView>>,
) {
    platform_view.set_layout_handler({
        let state = state.clone();
        let view = platform_view.clone();
        let input_view = input_view.cloned();
        move || {
            if let Some(input) = &input_view {
                cocoa_ui::view::set_frame(input.as_ref(), view.content_rect());
            }
            initialize_gpu(&state, &view);
            update_presentation_demand(&state, &view);
        }
    });
    platform_view.set_window_changed_handler({
        let state = state.clone();
        let view = platform_view.clone();
        move || {
            if cocoa_ui::view::window(view.as_platform_view()).is_none() {
                detach_if_attached(&state);
                sync_visibility(&state, &view);
                complete_ready(&state);
                state.visibility_watch.borrow_mut().take();
                return;
            }
            if let Some(scale) = view.backing_scale() {
                let mut geometry = state.geometry.get();
                geometry.scale = scale;
                state.geometry.set(geometry);
            }
            update_presentation_frame(&state, &view);
            refresh_visibility_watch(&state, &view);
            update_presentation_demand(&state, &view);
        }
    });
    #[cfg(target_os = "macos")]
    {
        platform_view.set_visibility_changed_handler({
            let state = state.clone();
            let view = platform_view.clone();
            move || {
                // A reparent inside the window moves the ancestor chain
                // the watch subscribed to.
                refresh_visibility_watch(&state, &view);
                update_presentation_demand(&state, &view);
            }
        });
        platform_view.set_backing_changed_handler({
            let state = state.clone();
            let view = platform_view.clone();
            move || {
                if cocoa_ui::view::window(view.as_platform_view()).is_none() {
                    return;
                }
                if let Some(scale) = view.backing_scale() {
                    let mut geometry = state.geometry.get();
                    geometry.scale = scale;
                    state.geometry.set(geometry);
                }
                initialize_gpu(&state, &view);
                update_presentation_demand(&state, &view);
            }
        });
    }
    #[cfg(target_os = "ios")]
    {
        platform_view.set_visibility_changed_handler({
            let state = state.clone();
            let view = platform_view.clone();
            move || {
                // A reparent inside the window moves the ancestor chain
                // the watch subscribed to.
                refresh_visibility_watch(&state, &view);
                update_presentation_demand(&state, &view);
            }
        });
        platform_view.set_backing_changed_handler({
            let state = state.clone();
            let view = platform_view.clone();
            move || {
                initialize_gpu(&state, &view);
                update_presentation_demand(&state, &view);
            }
        });
    }
}

// MARK: - Native-test reach (Tests/native.rs)

/// Harness-only reach for `Tests/native.rs`, the harness whose cases run
/// on the process's real main thread under a true `MainThreadMarker`:
/// mounts a `GpuView` through [`build_surface_parts`] — the production leaf
/// construction, so the `SurfaceState`, capturable registration, redraw
/// handle and view handlers are the ones a real mount installs — then
/// drives the completion settlement and routed-failure paths on it.
/// Compiled only with `native-test` on macOS; never in a production
/// build, never on iOS.
#[cfg(all(feature = "native-test", target_os = "macos"))]
pub mod native_test {
    use alloc::sync::Arc;
    use core::fmt;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::task::{Wake, Waker};

    use waterui_backend_core::Environment;
    use waterui_core::View;
    use waterui_core::layout::{ProposalSize, Size, StretchAxis, ViewDimensions};
    use waterui_graphics::backend::GpuContentLeaf;
    use waterui_graphics::backend::cherenkov::SurfaceError;
    use waterui_graphics::gpu::runtime::HostedLayerError;
    use waterui_graphics::{Context as GpuContext, Frame, GpuContent, GpuView};

    use super::{
        Capturable, DrawableFrame, DrawableUse, GpuRuntime, HostedError, MainThreadMarker,
        NativeLeaf, PresentationTime, Rc, RefCell, Retained, SurfaceState, SurfaceView,
        build_surface_parts, park_for_publication, render_drawable, settle_failed, wgpu,
    };
    use crate::apple_content::{AppleContent, AppleMount, AppleView};
    use crate::contract::RenderContext;
    use waterui_graphics::input::SurfaceInputEvent;

    /// A delivered drawable found the renderer's creation or frame still in
    /// flight.
    struct Awaited;

    /// Minimal `GpuContent` clearing the frame target to opaque white,
    /// optionally requesting continuous redraws.
    struct FixtureGpuContent {
        animating: bool,
    }

    impl GpuContent for FixtureGpuContent {
        type Params = ();

        fn setup(&mut self, _ctx: &GpuContext<'_>) {}

        fn render(&mut self, frame: &mut Frame<'_>) {
            let mut encoder =
                frame
                    .device()
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("gpu_surface native_test fixture clear"),
                    });
            {
                let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("gpu_surface native_test fixture pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: frame.view(),
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
            }
            frame.queue().submit(core::iter::once(encoder.finish()));
            if self.animating {
                frame.request_redraw();
            }
        }
    }

    /// The fixture environment every mount shares — runtime and the
    /// `PresentationTime` anchor.
    #[must_use]
    pub fn fixture_env(runtime: GpuRuntime) -> Environment {
        let mut env = Environment::new();
        env.insert(runtime);
        PresentationTime::install(&mut env);
        env
    }

    /// A `GpuView` carrying opaque-white [`FixtureGpuContent`].
    pub fn fixture_gpu_view() -> impl View {
        GpuView::new(FixtureGpuContent { animating: false })
    }

    struct FailedSurfaceAppleContent;

    impl AppleContent for FailedSurfaceAppleContent {
        type View = cocoa_ui::PlatformView;

        fn make_view(&mut self, mount: &mut AppleMount<'_>) -> Retained<Self::View> {
            let mounted = MountedGpuSurface::mount_in(mount.mtm(), mount.env())
                .expect("the fixture environment mounts a GPU surface");
            mounted.settle_failure(mounted.current_generation());
            let view = mounted.platform_view();
            mount.keep(mounted);
            view
        }

        fn measure(&self, _view: &Self::View, proposal: ProposalSize) -> ViewDimensions {
            ViewDimensions::new(Size::new(
                proposal.width.unwrap_or(64.0),
                proposal.height.unwrap_or(64.0),
            ))
        }

        fn stretch_axis(&self) -> StretchAxis {
            StretchAxis::Both
        }
    }

    /// A `View` mounting a real `SurfaceView` whose current generation has
    /// settled a typed [`HostedLayerError::Surface`] failure.
    pub fn fixture_failed_gpu_view() -> impl View {
        AppleView::new(FailedSurfaceAppleContent)
    }

    /// A mounted `GpuContentLeaf` surface kept alive for a trial's assertions.
    #[must_use]
    pub struct MountedGpuSurface {
        /// The mounted leaf — dropping it unmounts the surface.
        pub leaf: NativeLeaf,
        state: Rc<SurfaceState>,
        view: Retained<SurfaceView>,
        capturable: Rc<Capturable>,
        runtime: GpuRuntime,
        /// The real window that makes the fixture's drawable source presentable.
        fixture_window: RefCell<Option<cocoa_ui::appkit::Window>>,
    }

    impl fmt::Debug for MountedGpuSurface {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("MountedGpuSurface")
                .field("presented", &self.frame_presented())
                .finish_non_exhaustive()
        }
    }

    /// A readiness waiter registered through the real
    /// `Capturable::register_waiter` — `wakes` counts how many times
    /// `complete_ready` drained it.
    pub struct WakeProbe(Arc<AtomicU32>);

    impl fmt::Debug for WakeProbe {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_tuple("WakeProbe").field(&self.wakes()).finish()
        }
    }

    impl WakeProbe {
        /// How many times the registered waker has fired.
        #[must_use]
        pub fn wakes(&self) -> u32 {
            self.0.load(Ordering::SeqCst)
        }
    }

    /// Counts wake deliveries — one `fetch_add` per `wake`, so an
    /// assertion reads both that it fired and that it fired once.
    struct ProbeWake(Arc<AtomicU32>);

    impl Wake for ProbeWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl MountedGpuSurface {
        /// Creates the shared GPU runtime and mounts a `GpuView` through
        /// [`build_surface_parts`], the production leaf construction.
        ///
        /// # Errors
        ///
        /// When the runner has no GPU adapter.
        #[expect(
            clippy::future_not_send,
            reason = "the mount is a main-thread fixture: Rc<SurfaceState>, the MainThreadMarker and the Objective-C views stay on the trial's main thread"
        )]
        pub async fn mount(mtm: MainThreadMarker) -> Result<Self, String> {
            let runtime = GpuRuntime::new().await.map_err(|error| error.to_string())?;
            Self::mount_in(mtm, &fixture_env(runtime))
        }

        /// Mounts a surface whose content takes input, through the same
        /// production path as [`Self::mount`]; the second value is every
        /// input event the content is handed, in order.
        ///
        /// # Errors
        ///
        /// When the runner has no GPU adapter.
        #[expect(
            clippy::future_not_send,
            reason = "the mount is a main-thread fixture: Rc<SurfaceState>, the MainThreadMarker and the Objective-C views stay on the trial's main thread"
        )]
        pub async fn mount_recording_input(
            mtm: MainThreadMarker,
        ) -> Result<(Self, Rc<RefCell<Vec<SurfaceInputEvent>>>), String> {
            let runtime = GpuRuntime::new().await.map_err(|error| error.to_string())?;
            let events = Rc::new(RefCell::new(Vec::new()));
            let leaf = GpuContentLeaf::from(
                GpuView::new(FixtureGpuContent { animating: false }).on_input({
                    let events = Rc::clone(&events);
                    move |event| events.borrow_mut().push(event.clone())
                }),
            );
            let mounted = Self::mount_in_leaf(mtm, &fixture_env(runtime), leaf)?;
            Ok((mounted, events))
        }

        /// Mounts a surface whose content self-animates through
        /// `frame.request_redraw()`.
        ///
        /// # Errors
        ///
        /// When the runner has no GPU adapter.
        #[expect(
            clippy::future_not_send,
            reason = "the mount is a main-thread fixture: Rc<SurfaceState>, the MainThreadMarker and the Objective-C views stay on the trial's main thread"
        )]
        pub async fn mount_animating(mtm: MainThreadMarker) -> Result<Self, String> {
            let runtime = GpuRuntime::new().await.map_err(|error| error.to_string())?;
            Self::mount_in_leaf(
                mtm,
                &fixture_env(runtime),
                GpuContentLeaf::from(GpuView::new(FixtureGpuContent { animating: true })),
            )
        }

        /// Mounts the surface under an environment the caller prepared.
        ///
        /// # Errors
        ///
        /// When `env` carries no `GpuRuntime`.
        pub fn mount_in(mtm: MainThreadMarker, env: &Environment) -> Result<Self, String> {
            Self::mount_in_leaf(
                mtm,
                env,
                GpuContentLeaf::from(GpuView::new(FixtureGpuContent { animating: false })),
            )
        }

        fn mount_in_leaf(
            mtm: MainThreadMarker,
            env: &Environment,
            leaf: GpuContentLeaf,
        ) -> Result<Self, String> {
            let runtime =
                crate::gpu_runtime::runtime(env).ok_or("the environment carries no GpuRuntime")?;
            let ctx = RenderContext::new(env, mtm);
            let (leaf, capturable) = build_surface_parts(leaf, runtime.clone(), &ctx);
            Ok(Self {
                state: capturable.state.clone(),
                view: capturable.view.clone(),
                capturable,
                leaf,
                runtime,
                fixture_window: RefCell::new(None),
            })
        }

        /// Turns the main run loop until the renderer's creation or frame
        /// settles, bounded.
        fn settle_step(&self) -> Result<(), String> {
            if crate::native_test_support::pump_main_until(30.0, || {
                !self.state.pipeline.borrow().awaiting()
            }) {
                Ok(())
            } else {
                Err("the renderer's creation or frame did not settle".into())
            }
        }

        fn deliver(&self, media_time: f64) -> Option<DrawableUse> {
            use cocoa_ui::objc2_core_foundation::CGSize;
            use cocoa_ui::objc2_quartz_core::CAMetalLayer;

            let device = crate::gpu_runtime::raw_metal_device(&self.runtime.context());
            let layer = CAMetalLayer::new();
            layer.setDevice(Some(&device));
            layer.setPixelFormat(crate::components::gpu_surface::state_format(&self.state));
            layer.setDrawableSize(CGSize::new(64.0, 64.0));
            let drawable = layer.nextDrawable()?;
            let frame = DrawableFrame::unowned_for_test(drawable, media_time);
            Some(render_drawable(&self.state, &self.view, frame))
        }

        /// Delivers drawables at `media_time` through `render_drawable`
        /// until one carries a produced frame away.
        ///
        /// # Errors
        ///
        /// When no drawable is issued, one is released unrendered, or a
        /// step does not settle within the bound.
        pub fn deliver_produced_frame(&self, media_time: f64) -> Result<bool, String> {
            loop {
                match self.deliver_written(media_time) {
                    Err(Awaited) => self.settle_step()?,
                    Ok(written) => return written,
                }
            }
        }

        fn deliver_written(&self, media_time: f64) -> Result<Result<bool, String>, Awaited> {
            Ok(match self.deliver(media_time) {
                None => Err("the standalone layer issued no drawable".into()),
                Some(DrawableUse::Released) => Err("the drawable was released unrendered".into()),
                Some(DrawableUse::Awaiting) => return Err(Awaited),
                Some(DrawableUse::Unwritten) => Ok(false),
                Some(DrawableUse::Submitted) => Ok(true),
            })
        }

        /// Whether native presentation is paused after a visibility change.
        pub fn link_paused(&self) -> bool {
            self.state
                .presentation
                .borrow()
                .attached()
                .is_some_and(|attached| attached.presenter.is_paused())
        }

        /// The surface's own platform view, retained — for fixtures that
        /// mount this surface as a child inside another leaf (the
        /// filtered-leaf trials place it in the filtered host's hidden
        /// content subtree).
        pub fn platform_view(&self) -> Retained<cocoa_ui::PlatformView> {
            cocoa_ui::view::retain_base(self.view.as_platform_view())
        }

        /// Whether the surface accepted a real `PresentedFrame` receipt,
        /// read through `CapturableSurface::has_presented_frame`.
        pub fn frame_presented(&self) -> bool {
            use cocoa_ui::capture::CapturableSurface;
            self.capturable.has_presented_frame()
        }

        /// Registers a waiter through the real
        /// `Capturable::register_waiter` — the same slot
        /// `wait_for_first_frames` polls into — returning the probe.
        pub fn readiness_probe(&self) -> WakeProbe {
            let count = Arc::new(AtomicU32::new(0));
            self.capturable
                .register_waiter(Waker::from(Arc::new(ProbeWake(count.clone()))));
            WakeProbe(count)
        }

        /// Places the surface in a real `AppKit` window — the attach door's
        /// only host requirement — that is already presentable, so the
        /// view's own move-to-window handler attaches it inside this call
        /// and no run-loop turn follows in which the display link could
        /// take the owed first frame before the trial samples it.
        ///
        /// # Panics
        ///
        /// When the trial is not running on the main thread, or the
        /// fixture window never becomes presentable.
        pub fn ensure_fixture_window(&self) {
            if self.fixture_window.borrow().is_some() {
                return;
            }
            let mtm = MainThreadMarker::new().expect("the fixture runs on the main thread");
            let window = crate::native_test_support::presentable_fixture_window(
                mtm,
                self.view.as_platform_view(),
            );
            *self.fixture_window.borrow_mut() = Some(window);
            assert!(
                self.view.is_visible(),
                "the windowed surface reports visible"
            );
        }

        /// Attaches through the production door: the presentable fixture
        /// window, then a layout pass building the real `MetalPresenter`.
        /// No run-loop turn runs after the attach, so the first frame is
        /// still owed when this returns.
        ///
        /// # Panics
        ///
        /// When the attach door does not install the presentation epoch.
        pub fn ensure_attached(&self) {
            self.ensure_fixture_window();
            self.layout();
            assert!(
                self.state.presentation.borrow().attached().is_some(),
                "the attach door installs the Attached epoch"
            );
        }

        /// Sets the view's frame and runs the layout pass that follows it.
        pub fn set_view_frame(&self, width: f64, height: f64) {
            cocoa_ui::view::set_frame(
                self.view.as_platform_view(),
                cocoa_ui::Rect::new(0.0, 0.0, width, height),
            );
            self.layout();
        }

        /// Runs a real platform layout pass on the mounted surface view.
        pub fn layout(&self) {
            cocoa_ui::view::layout_immediately(self.view.as_platform_view());
        }

        /// The context generation the runtime currently publishes — the
        /// key the parked watches arm on.
        pub fn current_generation(&self) -> u64 {
            self.runtime.context().generation()
        }

        /// Whether the surface still offers its first frame to an
        /// enclosing capture — the same observable the capture walk
        /// reads.
        pub fn first_paint_participation(&self) -> bool {
            use cocoa_ui::capture::CapturableSurface;
            self.capturable.participates_in_first_paint()
        }

        /// Opens a real capture scope on the surface — the
        /// `CapturableSurface` call a `ViewCapture` issues.
        pub fn begin_capture(&self, on_redraw: Rc<dyn Fn()>) {
            use cocoa_ui::capture::CapturableSurface;
            self.capturable.begin_external_rendering(on_redraw);
        }

        /// Closes the outermost capture scope — the `CapturableSurface`
        /// call the capture issues when it finishes.
        ///
        /// # Panics
        ///
        /// When no scope is open — the production balance assert.
        pub fn end_capture(&self, resume: bool) {
            use cocoa_ui::capture::CapturableSurface;
            self.capturable.end_external_rendering(resume);
        }

        /// Ends the mount — the owner dropping the leaf — while capture
        /// scopes are still open, then delivers `ends` late ends through
        /// the capturable the registration itself would still hold: the
        /// settle ordering a still-in-flight frame produces when the
        /// mount's owner lets go first.
        ///
        /// # Panics
        ///
        /// When `ends` exceeds the scopes teardown orphaned — the same
        /// balance assert a live surface answers.
        pub fn unmount_then_end_captures(self, ends: u32) {
            let capturable = self.capturable.clone();
            drop(self.leaf);
            for _ in 0..ends {
                use cocoa_ui::capture::CapturableSurface;
                capturable.end_external_rendering(false);
            }
        }

        /// Drives the production `park_for_publication` — the settle the
        /// frame path runs when its context generation must rebuild —
        /// parked on `generation`.
        pub fn park_on(&self, generation: u64) {
            park_for_publication(&self.state, &self.view, generation);
        }

        /// Runs the main run loop until `condition` holds or `seconds`
        /// elapse — the loop the executor's parked tasks and the main
        /// queue's enqueued work both ride.
        pub fn pump_main(&self, seconds: f64, mut condition: impl FnMut() -> bool) -> bool {
            use cocoa_ui::objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSRunLoop};
            let deadline = NSDate::dateWithTimeIntervalSinceNow(seconds);
            while !condition() && deadline.timeIntervalSinceNow() > 0.0 {
                // A run-mode turn only iterates when a source wakes it;
                // queueing a block is what wakes it, and the same turn then
                // drains every queued main-queue block — executor tasks
                // included.
                cocoa_ui::main_queue::enqueue(|_| {});
                // SAFETY: `NSDefaultRunLoopMode` is a system-owned mode.
                NSRunLoop::currentRunLoop().runMode_beforeDate(
                    unsafe { NSDefaultRunLoopMode },
                    &NSDate::dateWithTimeIntervalSinceNow(0.02),
                );
            }
            condition()
        }

        /// The view's current bounds size.
        pub fn view_bounds(&self) -> cocoa_ui::geometry::Size {
            cocoa_ui::view::bounds(self.view.as_platform_view()).size
        }

        /// The view's backing scale — the factor layout converts bounds with.
        pub fn backing_scale(&self) -> Option<f64> {
            self.view.backing_scale()
        }

        /// Renders one external-capture frame into a live texture the
        /// context's own device allocates, declared at `width`×`height`
        /// pixels, inside an already-open capture scope, then waits for
        /// the submission's completion (bounded). A capture that finds the
        /// renderer's creation or frame in flight defers and is asked
        /// again once it settles — the redraw an enclosing capture answers
        /// — so the main run loop turns until it does and the capture
        /// renders again.
        ///
        /// Answers the completion's own result — `Ok(())` when the shared
        /// validity contract judges the live submission current.
        ///
        /// # Errors
        ///
        /// [`cocoa_ui::capture::CaptureError`] when the render or the
        /// live submission settles stale, failed or device-lost — the
        /// contract's own answer.
        ///
        /// # Panics
        ///
        /// When the surface refuses the render target, the completion
        /// never lands, or the frame in flight never settles.
        pub fn render_capture_frame(
            &self,
            width: u32,
            height: u32,
        ) -> Result<(), cocoa_ui::capture::CaptureError> {
            loop {
                let result = self.render_capture_once(width, height);
                if !(matches!(result, Err(cocoa_ui::capture::CaptureError::Deferred))
                    && self.state.pipeline.borrow().awaiting())
                {
                    return result;
                }
                self.settle_step()
                    .expect("the capture's frame in flight settles");
            }
        }

        /// Performs a single external-capture pass without retrying
        /// deferrals, returning the capture completion's raw outcome.
        ///
        /// # Errors
        ///
        /// [`cocoa_ui::capture::CaptureError`] when the capture defers,
        /// fails, or encounters a lost context.
        ///
        /// # Panics
        ///
        /// When the surface refuses the render target or the completion
        /// never lands.
        pub fn render_capture_once(
            &self,
            width: u32,
            height: u32,
        ) -> Result<(), cocoa_ui::capture::CaptureError> {
            use cocoa_ui::capture::CapturableSurface;
            use objc2_metal::MTLDevice;
            let context = self.runtime.context();
            let device = crate::gpu_runtime::raw_metal_device(&context);
            // SAFETY: a 2D descriptor is always valid to construct. The
            // allocation matches the declared extent — `import_texture`'s
            // safety contract requires the declared dims to be the real
            // texture's.
            let descriptor = unsafe {
                objc2_metal::MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    self.capturable.capture_pixel_format(),
                    width as usize,
                    height as usize,
                    false,
                )
            };
            descriptor.setUsage(
                objc2_metal::MTLTextureUsage::ShaderRead
                    | objc2_metal::MTLTextureUsage::RenderTarget,
            );
            let texture = device
                .newTextureWithDescriptor(&descriptor)
                .expect("a capture target texture");
            assert!(
                self.capturable.prepare_external_render(&texture),
                "the surface accepts the external render target"
            );
            let (tx, rx) = std::sync::mpsc::channel();
            self.capturable.render_prepared_external_texture(
                &texture,
                width,
                height,
                Box::new(move |result| {
                    let _ = tx.send(result);
                }),
            );
            // The completion hops to the main queue before answering —
            // run the loop in bounded turns until it lands.
            let mut received = None;
            assert!(
                self.pump_main(10.0, || {
                    if let Ok(result) = rx.try_recv() {
                        received = Some(result);
                    }
                    received.is_some()
                }),
                "the submission completion lands within the deadline"
            );
            received.expect("the completion was received")
        }

        /// Drives the real external-capture sequence —
        /// `begin_external_rendering` → `prepare_external_render` →
        /// `render_prepared_external_texture` → `end_external_rendering` —
        /// into a live texture the context's own device allocates, then
        /// turns the main run loop until the submission's
        /// `on_submitted_work_done` completion lands (bounded).
        ///
        /// Answers the completion's own result — `Ok(())` when the shared
        /// validity contract judges the live submission current.
        ///
        /// # Errors
        ///
        /// [`cocoa_ui::capture::CaptureError`] when the live submission
        /// settles stale, failed or device-lost — the contract's own
        /// answer.
        pub fn capture_external_once(&self) -> Result<(), cocoa_ui::capture::CaptureError> {
            self.ensure_attached();
            self.begin_capture(Rc::new(|| {}));
            let result = self.render_capture_frame(64, 64);
            self.end_capture(true);
            result
        }

        /// Drives the production `settle_failed` synchronously — the
        /// settle the `Err` arms of `render_into` and
        /// `render_prepared_external_texture` run on the main queue — for
        /// `generation`. The error is the same typed carrier a rejected
        /// surface extent produces (`HostedLayerError::Surface`).
        pub fn settle_failure(&self, generation: u64) {
            settle_failed(&self.state, &self.view, generation, self.fixture_failure());
        }

        fn fixture_failure(&self) -> HostedError {
            let max = self
                .state
                .runtime
                .context()
                .device()
                .limits()
                .max_texture_dimension_2d;
            HostedLayerError::Surface(SurfaceError::TooLarge {
                width: u32::MAX,
                height: u32::MAX,
                max,
            })
        }

        /// The drawable pixel size configured on the live presenter —
        /// `None` while the surface carries no attach: a genuinely empty
        /// view presents nothing at all.
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a layer drawableSize fits in u32 and cannot be negative"
        )]
        pub fn drawable_size(&self) -> Option<(u32, u32)> {
            let presentation = self.state.presentation.borrow();
            let attached = presentation.attached()?;
            let size = attached.presenter.layer().drawableSize();
            Some((size.width.max(0.0) as u32, size.height.max(0.0) as u32))
        }
    }
}

#[cfg(test)]
mod presentation_state_tests {
    use alloc::rc::Rc;
    use core::cell::Cell;

    use cocoa_ui::dynamic_range::DynamicRange;
    use objc2_metal::MTLPixelFormat;

    use super::{ConfiguredRange, Demand, EndExternal, EndSuppression, Presentation};

    #[test]
    fn configured_range_latches_renderer_and_derives_format() {
        // Explicit SDR stays SDR even if HDR is requested.
        let sdr = ConfiguredRange::resolve(None, Some(DynamicRange::Standard), DynamicRange::High);
        assert_eq!(sdr, ConfiguredRange::Standard);
        assert_eq!(sdr.presentation(), DynamicRange::Standard);
        assert_eq!(sdr.pixel_format(), MTLPixelFormat::BGRA8Unorm_sRGB);

        // Inherited SDR latches SDR renderer; moving to an HDR display stays SDR.
        let standard = ConfiguredRange::resolve(None, None, DynamicRange::Standard);
        assert_eq!(standard, ConfiguredRange::Standard);
        assert_eq!(
            ConfiguredRange::resolve(Some(standard), None, DynamicRange::High),
            ConfiguredRange::Standard
        );

        // Inherited HDR latches HDR renderer (RGBA16Float); moving to an SDR
        // display lowers presentation to SDR while keeping RGBA16Float, and
        // moving back to HDR restores HDR presentation.
        let high = ConfiguredRange::resolve(None, None, DynamicRange::High);
        assert_eq!(
            high,
            ConfiguredRange::High {
                presentation: DynamicRange::High,
            }
        );
        assert_eq!(high.pixel_format(), MTLPixelFormat::RGBA16Float);

        let moved_to_sdr = ConfiguredRange::resolve(Some(high), None, DynamicRange::Standard);
        assert_eq!(
            moved_to_sdr,
            ConfiguredRange::High {
                presentation: DynamicRange::Standard,
            }
        );
        assert_eq!(moved_to_sdr.presentation(), DynamicRange::Standard);
        assert_eq!(moved_to_sdr.pixel_format(), MTLPixelFormat::RGBA16Float);

        let back_to_hdr = ConfiguredRange::resolve(Some(moved_to_sdr), None, DynamicRange::High);
        assert_eq!(back_to_hdr, high);
    }

    #[test]
    fn demand_first_paint_transitions_monotonically_to_presented() {
        let mut demand = Demand::new(false);
        assert!(demand.has_work(false), "fresh epoch owes its first frame");
        assert!(!demand.first_paint_owed());
        assert!(!demand.has_presented());

        demand.frame_owed = false;
        assert!(!demand.has_work(false));
        assert!(demand.has_work(true), "dirty flag drives link demand");

        demand.arm_first_paint();
        assert!(demand.first_paint_owed());
        assert!(demand.has_work(false));

        demand.record_presented();
        assert!(demand.has_presented());
        assert!(!demand.first_paint_owed());

        // Once presented, arming first paint cannot un-present or re-arm reveal.
        demand.arm_first_paint();
        assert!(demand.has_presented());
        assert!(!demand.first_paint_owed());
    }

    #[test]
    fn external_capture_nesting_teardown_and_orphaned_draining() {
        let mut presentation = Presentation::detached();
        let wakes = Rc::new(Cell::new(0_u32));
        let hook = Rc::new({
            let wakes = Rc::clone(&wakes);
            move || wakes.set(wakes.get() + 1)
        });

        assert_eq!(presentation.end_external(), EndExternal::Unbalanced);
        assert!(presentation.begin_external(hook.clone()));
        assert!(!presentation.begin_external(hook));
        assert!(presentation.is_externally_driven());

        presentation.owe_external_redraw();
        assert!(presentation.take_external_owed_redraw());
        assert!(!presentation.take_external_owed_redraw());

        presentation.owe_external_redraw();
        let redraw = presentation
            .external_redraw()
            .expect("active scope supplies its redraw hook");
        assert!(
            !presentation.take_external_owed_redraw(),
            "taking the redraw hook pays any owed redraw"
        );
        redraw();
        assert_eq!(wakes.get(), 1);

        // Teardown turns the 2 nested scopes into Orphaned(2) and returns the wake hook once.
        let teardown_hook = presentation
            .teardown()
            .expect("teardown returns the open capture's hook");
        assert!(!presentation.is_externally_driven());
        teardown_hook();
        assert_eq!(wakes.get(), 2);

        assert_eq!(presentation.end_external(), EndExternal::OrphanedDrained);
        assert_eq!(presentation.end_external(), EndExternal::OrphanedDrained);
        assert_eq!(presentation.end_external(), EndExternal::Unbalanced);
    }

    #[test]
    fn suppression_scopes_balance_and_dirty_survives_detach() {
        let mut presentation = Presentation::detached();
        assert_eq!(presentation.end_suppression(), EndSuppression::Unbalanced);
        assert!(presentation.begin_suppression());
        assert!(!presentation.begin_suppression());
        assert_eq!(
            presentation.end_suppression(),
            EndSuppression::StillSuppressed
        );
        assert_eq!(presentation.end_suppression(), EndSuppression::Show);
        assert_eq!(presentation.end_suppression(), EndSuppression::Unbalanced);

        presentation.mark_dirty();
        presentation.detach();
        assert!(presentation.is_dirty(), "dirty survives detach");
        let _ = presentation.teardown();
        assert!(!presentation.is_dirty(), "teardown clears dirty");
    }
}

#[cfg(test)]
mod delivered_resize_tests {
    use kurbo::Size;

    use super::DeliveredResize;

    #[test]
    fn a_geometry_is_delivered_once_and_again_only_when_it_changes() {
        let delivered = DeliveredResize::default();
        let size = Size::new(320.0, 200.5);
        assert!(delivered.record(size, 2.0), "the first geometry is news");
        assert!(!delivered.record(size, 2.0), "every later frame repeats it");
        assert!(delivered.record(Size::new(400.0, 200.5), 2.0), "a new size");
        assert!(
            delivered.record(Size::new(400.0, 200.5), 3.0),
            "a new scale"
        );
        assert!(!delivered.record(Size::new(400.0, 200.5), 3.0));
    }
}
