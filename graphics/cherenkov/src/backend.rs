//! The UI/main-thread backend contract every backend implements.
//!
//! The `cherenkov` crate owns the whole front end and frame loop on the
//! UI/main thread. A backend crate supplies the render side only: a config
//! type, a [`Backend`] implementation, its capability implementations and an
//! `interop` module. Blocking setup, teardown, shader compilation, and GPU
//! waits offload onto the blocking thread pool.

#[cfg(target_arch = "wasm32")]
use core::future::{Future, ready};

use crate::FrameRate;
use crate::WorkingColor;
use rustc_hash::FxHashMap;
use waterui_frame_rate::combine_all;

/// Values transferable across threads on native targets.
///
/// Covers background init, off-thread teardown, external frame intake, and
/// worker pool payloads. On wasm32 the engine is single-threaded, so `Send`
/// is not required.
#[cfg(not(target_arch = "wasm32"))]
pub trait RenderTransfer: Send {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Send + ?Sized> RenderTransfer for T {}

/// Values retained by the local browser executor; they need not be `Send`.
#[cfg(target_arch = "wasm32")]
pub trait RenderTransfer {}
#[cfg(target_arch = "wasm32")]
impl<T: ?Sized> RenderTransfer for T {}

use rustc_hash::FxHashSet;
use waterui_contract::contract_violation;

use crate::config::{MemoryUsage, Pressure};
use crate::error::{EngineError, RenderError, ResourceError, SurfaceError};
use crate::frame::{FrameId, FrameStats, FrameTime, FrameTiming, Readback};
use crate::glyph::FontId;
use crate::image::ImageUpload;
use crate::message::FontData;
use crate::paint::ImageId;
use crate::text::TextLayoutData;
use crate::{Instant, Picture};
use cherenkov_record::{ContentOp, LayerId, SurfaceId, TextLayoutId};
use cherenkov_record::{ResourceId, SurfaceTree};

/// A blocking wait closure a backend hands to [`Engine::finish_timings_async`]
/// to execute off the main thread on the blocking pool.
#[cfg(not(target_arch = "wasm32"))]
pub type BlockingWait = Box<dyn FnOnce() -> Result<(), RenderError> + Send>;

/// The backend contract, a zero-sized marker type (`Gpu`, `Raster`).
///
/// The [`cherenkov_record::Target`] the layer tree is generic over: an
/// engine backend's queue is the engine's
/// [`EngineQueue`](crate::EngineQueue) and its install payload the
/// render-side [`InstallOp`](crate::message::InstallOp).
pub trait Backend:
    Sized
    + cherenkov_record::Target<
        Queue = crate::surface::EngineQueue<Self>,
        Install = crate::message::InstallOp<Self>,
    > + 'static
{
    /// The backend's configuration type.
    type Config: RenderTransfer + 'static;
    /// Provenance for reports.
    type Info: Clone + Send + 'static;
    /// A surface target: [`Offscreen`](crate::Offscreen) or an interop
    /// window target.
    type Target: From<crate::Offscreen> + RenderTransfer + 'static;
    /// Transferable initialization output produced by [`Backend::init`]
    /// (on the blocking pool in [`Engine::new_async`](crate::Engine::new_async))
    /// and adopted onto the UI/main thread by [`Backend::adopt`].
    type Prepared: RenderTransfer + 'static;
    /// The UI/main-thread renderer state.
    type Renderer: Renderer<Target = Self::Target>;

    /// Initializes the device, pipelines, or worker pool. Runs on the blocking
    /// pool in [`Engine::new_async`](crate::Engine::new_async), or synchronously
    /// in [`Engine::new`](crate::Engine::new).
    ///
    /// # Errors
    /// [`EngineError`] when the device or pool cannot be created.
    #[cfg(not(target_arch = "wasm32"))]
    fn init(config: Self::Config) -> Result<(Self::Prepared, Self::Info), EngineError>;

    /// Initializes on the owning JS thread without blocking its event loop.
    ///
    /// # Errors
    /// Returns a backend initialization error.
    #[cfg(target_arch = "wasm32")]
    fn init(
        config: Self::Config,
    ) -> impl core::future::Future<Output = Result<(Self::Prepared, Self::Info), EngineError>>;

    /// Adopts [`Self::Prepared`] on the UI/main thread into the live renderer.
    fn adopt(prepared: Self::Prepared) -> Self::Renderer;
}

/// Everything the engine asks of a backend. Every method runs on the
/// UI/main thread; blocking work (setup, teardown, custom shader compilation,
/// GPU waits) is offloaded to the blocking pool.
pub trait Renderer: 'static {
    /// A surface target.
    type Target;
    /// A font [`Renderer::prepare_font`] validated, ready for
    /// [`Renderer::add_font`].
    type Font: RenderTransfer + 'static;
    /// Transferable teardown payload dropped off the main thread when
    /// [`Engine`](crate::Engine) drops in production (or dropped synchronously
    /// in [`Engine::shutdown_and_join`](crate::Engine::shutdown_and_join)).
    type Teardown: RenderTransfer + 'static;
    /// Transferable in-flight pixel readback returned by
    /// [`Renderer::start_readback`] and completed by
    /// [`Renderer::finish_readback`] (on the blocking pool in
    /// [`Surface::readback_async`](crate::Surface::readback_async)).
    #[cfg(not(target_arch = "wasm32"))]
    type PendingReadback: Send + 'static;

    /// Drops any main-thread-only state and returns the transferable teardown
    /// payload whose drop releases GPU/worker resources.
    fn into_teardown(self) -> Self::Teardown;

    /// Creates the render-side state for surface `id`. `waker` is the
    /// surface's host wake-up: for render-side completions that land after
    /// a render, and for the redraw requests of the sources the backend
    /// drives on its own (a GPU producer, a filter, a compiling custom shader),
    /// which keep the wakers of the surfaces they draw into in a
    /// [`SurfaceWakes`](crate::SurfaceWakes). It wakes nothing while the
    /// surface is hidden.
    ///
    /// # Errors
    /// [`SurfaceError`] when the target cannot be drawn.
    fn create_surface(
        &mut self,
        id: SurfaceId,
        target: Self::Target,
        waker: crate::CompletionWaker,
    ) -> Result<SurfaceInfo, SurfaceError>;

    /// Resizes a surface's target.
    fn resize_surface(&mut self, id: SurfaceId, size: (u32, u32));

    /// The host announced surface `id`'s [`Visibility`]; called only when
    /// it changes.
    ///
    /// While a surface is hidden the render loop leaves it out of every
    /// [`Frame`], and [`FrameRedraw`] counts only visible surfaces: custom
    /// GPU content and filters on a hidden surface want no redraw. Their
    /// host wakes stop earlier, through the surface's own waker, the moment
    /// the host hides the surface. Content ops, installs and
    /// resource changes still arrive while it is hidden. When it becomes
    /// visible again the next frame lists it, and a producer or filter
    /// that asked for a redraw while it was hidden is drawn then.
    fn set_visibility(&mut self, id: SurfaceId, visibility: Visibility);

    /// Sets or clears the band of host window `window` on surface `id` —
    /// the content painted above the mark naming that window and beneath
    /// the next mark (water-rs/waterui#2225). The host stacks the band's
    /// presentation target right above the window; `None` leaves the
    /// region with no band, and its content is not shown rather than
    /// drawn beneath a window it covers.
    ///
    /// # Contract
    /// The default: the renderer has no band realization, so a host that
    /// splits a surface into bands is using the wrong renderer. That is a
    /// contract violation; the band is dropped and its content is not
    /// shown.
    fn set_band(&mut self, id: SurfaceId, window: u64, target: Option<Self::Target>) {
        drop(target);
        contract_violation!(
            "surface {id:?}: this renderer cannot present host window {window}'s band; the band is dropped and its content is not shown"
        );
    }

    /// Destroys a surface's render-side state.
    fn destroy_surface(&mut self, id: SurfaceId);

    /// Validates font data on the caller thread, before anything is
    /// queued, and prepares it for [`Renderer::add_font`]. Every check a
    /// font needs runs here, so registration cannot fail later.
    ///
    /// # Errors
    /// [`ResourceError`] when the data cannot be used.
    fn prepare_font(font: FontData) -> Result<Self::Font, ResourceError>;

    /// Registers a font [`Renderer::prepare_font`] validated.
    fn add_font(&mut self, id: FontId, font: Self::Font);

    /// Unregisters a font no installed content draws any more.
    fn remove_font(&mut self, id: FontId);

    /// Registers a laid-out text. Content that draws it as a
    /// `Command::Text` is expanded through the renderer's
    /// [`TextLayouts`](crate::TextLayouts), and the fonts its runs name are
    /// registered before this runs.
    fn add_text_layout(&mut self, id: TextLayoutId, layout: TextLayoutData);

    /// Unregisters a text layout no installed content draws any more.
    fn remove_text_layout(&mut self, id: TextLayoutId);

    /// The images this renderer admits: the largest image in each
    /// dimension (the device's texture limit), and the image budget, the
    /// stored bytes every registered image holds together (the backend's memory
    /// budget). The engine reads it once, right after [`Backend::init`]
    /// returns the renderer, and it must not change afterwards:
    /// [`Engine::image`](crate::Engine::image) and
    /// [`Image::replace`](crate::Image::replace) admit every registration
    /// against it on the calling thread and reject what it does not admit
    /// before anything is queued. The engine is the budget's only
    /// authority: `add_image` and `replace_image` do not check it again.
    fn image_limits(&self) -> crate::ImageLimits;

    /// Registers an image. A rejection leaves every surface whose content
    /// draws the image out of later frames, reported as
    /// [`RenderError::Rejected`].
    ///
    /// # Errors
    /// [`ResourceError`] when the upload cannot be used or the device
    /// cannot back its memory.
    #[cfg(not(target_arch = "wasm32"))]
    fn add_image(&mut self, id: ImageId, image: ImageUpload) -> Result<(), ResourceError>;

    /// Registers an image on the owning JS thread, awaiting what the
    /// browser reports only asynchronously — an allocation the device
    /// cannot back — without blocking its event loop. A rejection leaves
    /// every surface whose content draws the image out of later frames,
    /// reported as [`RenderError::Rejected`].
    ///
    /// # Errors
    /// [`ResourceError`] when the upload cannot be used or the device
    /// cannot back its memory.
    #[cfg(target_arch = "wasm32")]
    fn add_image(
        &mut self,
        id: ImageId,
        image: ImageUpload,
    ) -> impl core::future::Future<Output = Result<(), ResourceError>>;

    /// Replaces a registered image's pixels behind the same id: every
    /// recording naming `id` samples the new pixels from the next render
    /// on. Same dimensions reuse the backing storage; different dimensions
    /// reallocate it and refresh every cache that referenced the old one.
    /// After a replacement the render loop marks changed exactly the
    /// surfaces for which [`Renderer::samples`] answers true.
    ///
    /// # Errors
    /// [`ResourceError`] when the upload cannot be used or the device
    /// cannot back its memory; the image keeps its previous pixels, and
    /// the surfaces that draw it are left out of the frame, reported as
    /// [`RenderError::Rejected`], until a replacement succeeds.
    #[cfg(not(target_arch = "wasm32"))]
    fn replace_image(&mut self, id: ImageId, image: ImageUpload) -> Result<(), ResourceError>;

    /// Replaces a registered image's pixels on the owning JS thread,
    /// awaiting what the browser reports only asynchronously, as
    /// [`add_image`](Self::add_image) does; otherwise as on native
    /// targets.
    ///
    /// # Errors
    /// As [`replace_image`](Self::replace_image).
    #[cfg(target_arch = "wasm32")]
    fn replace_image(
        &mut self,
        id: ImageId,
        image: ImageUpload,
    ) -> impl core::future::Future<Output = Result<(), ResourceError>>;

    /// Whether any layer content on `surface`, with its slot updates
    /// applied and nested pictures included, samples `resource`: a font,
    /// an image or a shader. Content never names a backdrop shader; the
    /// render loop finds those in the layer tree.
    ///
    /// The render loop frees a released resource only once this answers
    /// false for every surface, so content installed on a surface never
    /// names a resource its `remove_*` already ran for.
    fn samples(&self, surface: SurfaceId, resource: ResourceId) -> bool;

    /// Unregisters an image no installed content draws any more.
    fn remove_image(&mut self, id: ImageId);

    /// Replaces or updates a layer's content, or clears it. Returns the
    /// previous picture when replaced or cleared, and `None` for updates or
    /// when the layer held no picture.
    fn set_content(
        &mut self,
        surface: SurfaceId,
        layer: LayerId,
        content: Option<ContentOp>,
    ) -> Option<Picture>;

    /// The layer is gone: drop every cache keyed on it.
    fn remove_layer(&mut self, surface: SurfaceId, layer: LayerId);

    /// Renders every surface in `frame` whose tree or content changed;
    /// returns the surfaces a backend-side source (custom GPU content, an
    /// animated shader, a pending presentation) wants the next frame for,
    /// each with its refresh class.
    ///
    /// # Errors
    /// [`RenderError`] fails the whole `render` call.
    #[cfg(not(target_arch = "wasm32"))]
    fn render(
        &mut self,
        frame: &Frame<'_>,
        stats: &mut FrameStats,
    ) -> Result<FrameRedraw, RenderError>;

    /// Executes on the owning JS thread, yielding for browser operations.
    ///
    /// # Errors
    /// Returns the corresponding render or readback error.
    #[cfg(target_arch = "wasm32")]
    fn render(
        &mut self,
        frame: &Frame<'_>,
        stats: &mut FrameStats,
    ) -> impl core::future::Future<Output = Result<FrameRedraw, RenderError>>;

    /// Phase 1 of [`Engine::finish_timings`](crate::Engine::finish_timings) /
    /// [`Engine::finish_timings_async`](crate::Engine::finish_timings_async):
    /// returns a blocking wait for outstanding draw submissions that carry
    /// timestamp queries, or `None` when none are in flight.
    #[cfg(not(target_arch = "wasm32"))]
    fn begin_finish_timings_draws(&mut self) -> Option<BlockingWait> {
        None
    }

    /// Phase 2 of finishing timings: drains completed draw queries, requests
    /// staging buffer maps, and returns a blocking wait for outstanding
    /// timestamp resolve submissions, or `None` when none are in flight.
    ///
    /// # Errors
    /// [`RenderError::Readback`] when completed queries did not resolve.
    #[cfg(not(target_arch = "wasm32"))]
    fn finish_timings_draws_done(&mut self) -> Result<Option<BlockingWait>, RenderError> {
        Ok(None)
    }

    /// Phase 3 of finishing timings: drains mapped timestamp buffers and
    /// returns all accumulated timings, oldest first.
    ///
    /// # Errors
    /// [`RenderError::Readback`] when mapped timing buffers did not complete.
    #[cfg(not(target_arch = "wasm32"))]
    fn collect_timings(&mut self) -> Result<Vec<FrameTiming>, RenderError> {
        Ok(Vec::new())
    }

    /// Awaits outstanding GPU timing readbacks without blocking JavaScript
    /// and returns all accumulated timings, oldest first. Render calls
    /// never return GPU timings.
    ///
    /// # Errors
    /// Returns a timeout or readback error.
    #[cfg(target_arch = "wasm32")]
    fn finish_timings(&mut self) -> impl Future<Output = Result<Vec<FrameTiming>, RenderError>> {
        ready(Ok(Vec::new()))
    }

    /// Encodes and submits a surface readback on the UI/main thread without
    /// waiting for GPU completion, returning a transferable
    /// [`Self::PendingReadback`] that [`Self::finish_readback`] maps and
    /// decodes (synchronously or on `blocking::unblock`).
    ///
    /// # Errors
    /// [`RenderError::NotReadable`] for non-readable surfaces,
    /// [`RenderError::Readback`] on failure.
    #[cfg(not(target_arch = "wasm32"))]
    fn start_readback(&mut self, surface: SurfaceId) -> Result<Self::PendingReadback, RenderError>;

    /// Waits for, maps, and decodes a [`Self::PendingReadback`] started by
    /// [`Self::start_readback`]. Safe to run on the blocking thread pool.
    ///
    /// # Errors
    /// [`RenderError::Timeout`] or [`RenderError::Readback`] on failure.
    #[cfg(not(target_arch = "wasm32"))]
    fn finish_readback(pending: Self::PendingReadback) -> Result<Readback, RenderError>;

    /// Synchronous convenience wrapper over [`Self::start_readback`] and
    /// [`Self::finish_readback`].
    ///
    /// # Errors
    /// [`RenderError::NotReadable`], [`RenderError::Timeout`], or
    /// [`RenderError::Readback`].
    #[cfg(not(target_arch = "wasm32"))]
    fn readback(&mut self, surface: SurfaceId) -> Result<Readback, RenderError> {
        Self::finish_readback(self.start_readback(surface)?)
    }

    /// Executes on the owning JS thread, yielding for browser operations.
    ///
    /// # Errors
    /// Returns the corresponding render or readback error.
    #[cfg(target_arch = "wasm32")]
    fn readback(
        &mut self,
        surface: SurfaceId,
    ) -> impl core::future::Future<Output = Result<Readback, RenderError>>;

    /// Drains any background custom-shader compilations that have completed
    /// without blocking, installing ready pipelines and returning each
    /// completed resource's outcome so the engine can record rejections and
    /// mark affected surfaces dirty.
    #[cfg(not(target_arch = "wasm32"))]
    fn poll_pending_resources(&mut self) -> Vec<(ResourceId, Result<(), ResourceError>)> {
        Vec::new()
    }

    /// Blocks until every currently in-flight background custom-shader
    /// compilation finishes, installing ready pipelines and returning each
    /// outcome. Used by synchronous offscreen/test/bench callers.
    #[cfg(not(target_arch = "wasm32"))]
    fn wait_pending_resources(&mut self) -> Vec<(ResourceId, Result<(), ResourceError>)> {
        Vec::new()
    }

    /// Returns every resource currently compiling on the background pool.
    #[cfg(not(target_arch = "wasm32"))]
    fn pending_resources(&self) -> Vec<ResourceId> {
        Vec::new()
    }

    /// Registers `waker` to be woken once `resource`'s background compilation
    /// finishes (or immediately if it already finished).
    #[cfg(not(target_arch = "wasm32"))]
    fn watch_pending_resource(&self, _resource: ResourceId, _waker: crate::CompletionWaker) {}

    /// Layers whose last successful render handed every running property
    /// track to the system compositor. The backend must withdraw
    /// ownership on demotion, an unsupported track, or failed presentation.
    /// Owned tracks remain in the tree for sampling and retargeting, but do
    /// not request display-link frames. Recorded operand animations are
    /// independent and always remain engine-driven.
    fn owned_animations(&self, _surface: SurfaceId) -> &[LayerId] {
        &[]
    }

    /// The backend's current memory usage.
    fn memory(&self) -> MemoryUsage;

    /// Releases memory under system `pressure`.
    fn trim(&mut self, pressure: Pressure);

    /// When resources the renderer retains across frames only to serve the
    /// next one (the GPU coverage generation scratch) become due for
    /// release: the idle interval after the last frame that used them.
    /// `None` while it retains nothing of the kind, which is every
    /// renderer's default.
    ///
    /// The render thread waits for this deadline in its message wait, so a
    /// frame that never comes still releases them, and applies
    /// [`Renderer::release_idle`] when it passes. A later frame that uses
    /// the resources moves the deadline out; consecutive frames therefore
    /// keep reusing them while an input-driven `Next::Idle` between frames
    /// releases nothing.
    fn idle_release_deadline(&self) -> Option<Instant> {
        None
    }

    /// Releases what [`Renderer::idle_release_deadline`] reported due as of
    /// `now`. Afterwards the deadline is `None` or after `now`.
    fn release_idle(&mut self, now: Instant) {
        let _ = now;
    }

    /// Submits the native external-frame releases retirement work has
    /// queued since the last submission. An external frame's release
    /// must be signalled even when no frame is being drawn, so the
    /// render loop calls this after every retirement drain — including
    /// one a retirement itself woke — and an idle engine still releases
    /// the lease. A renderer that imports no native frames queues
    /// nothing to submit.
    fn submit_native_releases(&mut self);
}

/// The render-side facts of a surface, answered by
/// [`Renderer::create_surface`].
#[derive(Clone, Copy, Debug)]
pub struct SurfaceInfo {
    /// Largest supported surface dimension.
    pub max_dimension: u32,
    /// The drawable size in pixels.
    pub size: (u32, u32),
    /// Whether [`Renderer::readback`] works on the surface.
    pub readable: bool,
    /// Whether the surface presents to a display — a window with a
    /// swapchain. Only a presenting surface carries pending-presentation
    /// state: a [`Display`] update on any other target never marks a
    /// frame for presentation.
    pub presents: bool,
}

/// The per-surface refresh requests a backend reported for a frame.
///
/// A backend-side source — a custom GPU content, an animated shader
/// paint, a filter, a pending native presentation — wants the next frame
/// for the surface it draws into, never for the frame at large: the
/// requests keep that identity so the engine can publish each surface's
/// own deadline through [`Surface::next_frame`](crate::Surface::next_frame).
/// Surfaces carrying no request do not appear in the collection.
///
/// Backed by a keyed map: recording, combining and reading back a
/// surface's request all stay O(1), so per-frame bookkeeping is linear in
/// the surface count. A renderer builds a fresh collection for every
/// render.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameRedraw {
    /// The combined redraw request per surface that asked for the next frame.
    requests: FxHashMap<SurfaceId, FrameRate>,
    /// Non-redrawing source cadence votes per surface (e.g. a source-paced or
    /// paused video stream). Propagated through [`SurfaceNext::rate_vote`]
    /// without requesting another render pass.
    votes: FxHashMap<SurfaceId, FrameRate>,
}

impl FrameRedraw {
    /// Records that `surface` wants the next frame at `rate`, combining
    /// repeated requests for the same surface via field-wise max.
    pub fn request(&mut self, surface: SurfaceId, rate: FrameRate) {
        self.requests
            .entry(surface)
            .and_modify(|kept| *kept = kept.combine_with(rate))
            .or_insert(rate);
    }

    /// Records a non-redrawing cadence vote for `surface`, combining repeated
    /// votes via field-wise max without requesting a redraw.
    pub fn vote(&mut self, surface: SurfaceId, rate: FrameRate) {
        self.votes
            .entry(surface)
            .and_modify(|kept| *kept = kept.combine_with(rate))
            .or_insert(rate);
    }

    /// Removes every request and source vote.
    pub fn clear(&mut self) {
        self.requests.clear();
        self.votes.clear();
    }

    /// The redraw request `surface` made, when it asked for the next frame.
    #[must_use]
    pub fn for_surface(&self, surface: SurfaceId) -> Option<&FrameRate> {
        self.requests.get(&surface)
    }

    /// The non-redrawing source cadence vote for `surface`, if any.
    #[must_use]
    pub fn vote_only_for_surface(&self, surface: SurfaceId) -> Option<&FrameRate> {
        self.votes.get(&surface)
    }

    /// The requests, one per surface — unordered.
    pub fn iter(&self) -> impl Iterator<Item = (&SurfaceId, &FrameRate)> {
        self.requests.iter()
    }

    /// The combined refresh-rate vote across every surface that asked for the
    /// next frame.
    #[must_use]
    pub fn rate(&self) -> Option<FrameRate> {
        combine_all(self.requests.values().copied().map(Some))
    }
}

/// One frame's render input: every live surface with its sampled tree.
#[derive(Debug)]
pub struct Frame<'a> {
    /// The render's id; a backend that draws any surface reports it in
    /// [`FrameStats::frame`] and tags the frame's [`FrameTiming`] with it.
    pub id: FrameId,
    /// The frame's presentation time.
    pub time: FrameTime,
    /// The surfaces to consider; render those with `changed` set.
    pub surfaces: &'a [SurfaceFrame<'a>],
}

/// One surface's input to [`Renderer::render`].
#[derive(Debug)]
pub struct SurfaceFrame<'a> {
    /// The surface id.
    pub id: SurfaceId,
    /// The drawable size in pixels.
    pub size: (u32, u32),
    /// The display properties.
    pub display: Display,
    /// The clear colour.
    pub clear: WorkingColor,
    /// The space the surface's root canvas stores its pixels in
    /// ([`Surface::storage_space`](crate::Surface::storage_space)).
    pub storage_space: crate::BlendSpace,
    /// Whether a property op, a content op or an animation step touched the
    /// surface since the last render.
    pub changed: bool,
    /// The layers that received a new external frame this frame, when those
    /// installs are the surface's only change: `Some` with a non-empty set
    /// only then — `changed` still reports them — and `None` when anything
    /// else changed or nothing did (#90). A planes-capable backend can
    /// present the new frames to the layers' system planes without
    /// re-rendering the surface; every other backend ignores this.
    pub plane_frames: Option<&'a FxHashSet<LayerId>>,
    /// Whether the window should present this frame even when `changed` is
    /// false — a headroom update reaches the swapchain without touching the
    /// layer tree or any content cache (#98).
    pub present_pending: bool,
    /// Whether the host announced the surface moved to another display
    /// since the previous frame ([`Surface::display_moved`]). A presenting
    /// backend re-enumerates the surface's capabilities on it — a
    /// headroom-only [`Display`] update never triggers re-enumeration
    /// (#98).
    ///
    /// [`Surface::display_moved`]: crate::Surface::display_moved
    pub display_moved: bool,
    /// The sampled layer tree.
    pub tree: &'a SurfaceTree,
}

/// Whether the user can see a surface's output.
///
/// The host announces it with
/// [`Surface::visibility`](crate::Surface::visibility) from the platform's
/// visibility signal: a minimized or fully occluded window, a backgrounded
/// app, a view detached from its window or a hidden document is
/// [`Hidden`](Self::Hidden).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Visibility {
    /// The surface is drawn and presented as usual.
    #[default]
    Visible,
    /// The surface is neither drawn nor presented, and nothing on it asks
    /// for a frame; its state changes are still accepted.
    Hidden,
}

/// The properties of the display a surface presents on. Headroom and scale
/// belong to the display, so the host sets them when they change.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Display {
    /// Device pixels per logical pixel.
    pub scale: f64,
    /// HDR headroom: the ratio of peak white to SDR white.
    pub headroom: f32,
}

impl Default for Display {
    fn default() -> Self {
        Self {
            scale: 1.0,
            headroom: 1.0,
        }
    }
}
