//! Operations and event payloads for the engine: layer install closures,
//! off-thread external frame events, and (on wasm32) serial local-executor
//! messages. The change sets — the layer ops a [`SurfaceTree`] applies —
//! live in `cherenkov-record`.
//!
//! [`SurfaceTree`]: cherenkov_record::SurfaceTree

#[cfg(target_arch = "wasm32")]
use crate::local::ReplySender as Sender;
use std::sync::Arc;

use cherenkov_record::RunningTracks;
#[cfg(target_arch = "wasm32")]
use cherenkov_record::{ChangeSet, ResourceId};
use cherenkov_record::{LayerId, SurfaceId};

use crate::backend::Backend;
#[cfg(target_arch = "wasm32")]
use crate::backend::{Display, SurfaceInfo};
#[cfg(target_arch = "wasm32")]
use crate::config::{MemoryUsage, Pressure};
use crate::error::{RenderError, SurfaceRejection};
#[cfg(target_arch = "wasm32")]
use crate::error::{ResourceError, SurfaceError};
use crate::frame::{FrameStats, Next};
#[cfg(target_arch = "wasm32")]
use crate::frame::{FrameTime, FrameTiming, Readback};
#[cfg(target_arch = "wasm32")]
use crate::image::ImageUpload;
#[cfg(target_arch = "wasm32")]
use crate::paint::ImageId;

/// A renderer operation queued by a resource drop, off-thread producer
/// retirement, or capability hook.
#[cfg(not(target_arch = "wasm32"))]
pub type ResOp<B> = Box<dyn FnOnce(&mut <B as Backend>::Renderer) + Send>;
/// A resource operation that stays on the creating JS thread.
#[cfg(target_arch = "wasm32")]
pub type ResOp<B> = Box<dyn FnOnce(&mut <B as Backend>::Renderer)>;

/// Result of installing layer content on the renderer:
/// - `.0`: the content's declared alpha (`Some(opaque)` when known, `None` before first frame).
/// - `.1`: the [`ProducerId`] if this install bound a GPU producer, so the engine tracks
///   which surfaces draw that producer for immediate `FrameSink` wakeups.
pub type InstallOutcome = (Option<bool>, Option<ProducerId>);

/// A render-side install: a closure run when a layer's installed content is
/// applied.
#[cfg(not(target_arch = "wasm32"))]
pub type InstallOp<B> =
    Box<dyn FnOnce(&mut <B as Backend>::Renderer, SurfaceId, LayerId) -> InstallOutcome + Send>;
/// The owning JS thread's [`InstallOp`].
#[cfg(target_arch = "wasm32")]
pub type InstallOp<B> =
    Box<dyn FnOnce(&mut <B as Backend>::Renderer, SurfaceId, LayerId) -> InstallOutcome>;

/// A submitted frame's application: installs the frame on the render side
/// and returns the `(surface, layer)` pairs the producer is bound on, so
/// the frame's declared alpha contract is noted on each of them.
#[cfg(not(target_arch = "wasm32"))]
pub type ProducerApply<B> =
    Box<dyn FnOnce(&mut <B as Backend>::Renderer) -> Vec<(SurfaceId, LayerId)> + Send>;
/// The owning JS thread's [`ProducerApply`].
#[cfg(target_arch = "wasm32")]
pub type ProducerApply<B> =
    Box<dyn FnOnce(&mut <B as Backend>::Renderer) -> Vec<(SurfaceId, LayerId)>>;

/// An off-thread event posted to the engine's lock-free intake queue on native
/// targets (`FrameSink::submit` and `FrameSink::set_source_rate` from video /
/// camera decode threads).
#[cfg(not(target_arch = "wasm32"))]
pub enum ExternalEvent<B: Backend> {
    /// A submitted frame for a frame producer.
    ProducerFrame {
        /// Whether the frame's declared alpha contract is fully opaque.
        opaque: bool,
        /// Installs the frame and returns the `(surface, layer)` pairs the
        /// producer is bound on.
        apply: ProducerApply<B>,
    },
    /// A fire-and-forget renderer op ordered with submitted frames (e.g.
    /// `FrameSink::set_source_rate`).
    Resource(ResOp<B>),
}

/// A registration the backend may reject, awaiting browser work on the
/// owning JS thread: the render loop records the rejection against the
/// resource.
#[cfg(target_arch = "wasm32")]
pub type RegisterOp<B> = Box<
    dyn for<'a> FnOnce(
        &'a mut <B as Backend>::Renderer,
    ) -> core::pin::Pin<
        Box<dyn core::future::Future<Output = Result<(), ResourceError>> + 'a>,
    >,
>;

/// Identifier of a GPU producer shared across surfaces, allocated by
/// [`Engine::gpu_producer`](crate::Engine::gpu_producer).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProducerId(u64);

impl ProducerId {
    /// Creates an identifier from a raw value.
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// The raw value.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// A font handed to [`Renderer::prepare_font`](crate::Renderer::prepare_font).
#[derive(Clone)]
pub struct FontData {
    /// The raw font data.
    pub data: Arc<[u8]>,
    /// The font index inside a collection.
    pub index: u32,
}

impl std::fmt::Debug for FontData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FontData")
            .field("len", &self.data.len())
            .field("index", &self.index)
            .finish()
    }
}

/// What a rendered frame publishes for one surface.
#[derive(Clone, Debug)]
pub struct SurfaceNext {
    /// The surface's own deadline.
    pub next: Next,
    /// The combined cadence vote for the surface, including non-redrawing
    /// source rates.
    pub rate_vote: Option<crate::FrameRate>,
    /// The layer tracks the engine still runs on the surface.
    pub tracks: RunningTracks,
}

/// What one rendered frame produces.
pub struct RenderedFrame {
    /// The aggregate [`Next`].
    pub next: Next,
    /// Each rendered surface's own deadline and running tracks.
    pub surface_next: rustc_hash::FxHashMap<SurfaceId, SurfaceNext>,
    /// The frame's stats.
    pub stats: FrameStats,
    /// The surfaces left out of the frame because their content draws a
    /// rejected resource; `render` reports them as
    /// [`RenderError::Rejected`] once the frame is applied.
    pub rejected: Vec<SurfaceRejection>,
}

impl std::fmt::Debug for RenderedFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderedFrame")
            .field("next", &self.next)
            .field("rejected", &self.rejected)
            .finish_non_exhaustive()
    }
}

/// The rendered frame, or the error that failed the whole frame.
pub type RenderOutcome = Result<RenderedFrame, RenderError>;

/// The render result and drained buffers returned on wasm32.
#[cfg(target_arch = "wasm32")]
pub struct RenderReply<B: Backend> {
    /// The result of rendering the frame.
    pub result: RenderOutcome,
    /// The drained commits, including their reusable empty op vectors.
    pub commits: Vec<(SurfaceId, ChangeSet<B>)>,
}

#[cfg(target_arch = "wasm32")]
impl<B: Backend> std::fmt::Debug for RenderReply<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderReply")
            .field("ok", &self.result.is_ok())
            .field("commits", &self.commits.len())
            .finish_non_exhaustive()
    }
}

/// Memory usage read back from the renderer on wasm32.
#[cfg(target_arch = "wasm32")]
#[derive(Debug)]
pub struct MemoryReply {
    /// The engine's current usage.
    pub usage: MemoryUsage,
}

/// A message to the serial browser executor on wasm32.
#[cfg(target_arch = "wasm32")]
pub enum Message<B: Backend> {
    /// Create a surface.
    CreateSurface {
        /// The new surface id.
        id: SurfaceId,
        /// What it renders into.
        target: B::Target,
        /// The surface's host wake-up, shared with its UI-thread handle.
        waker: Arc<crate::engine::SurfaceWaker>,
        /// Result of the creation.
        reply: Sender<Result<SurfaceInfo, SurfaceError>>,
    },
    /// Resize a surface.
    ResizeSurface {
        /// The surface id.
        id: SurfaceId,
        /// New size in pixels.
        size: (u32, u32),
    },
    /// Destroy a surface and its layer tree.
    DestroySurface {
        /// The surface id.
        id: SurfaceId,
    },
    /// Update a surface's display properties.
    Display {
        /// The surface id.
        id: SurfaceId,
        /// The new display properties.
        display: Display,
    },
    /// Announce whether the user can see the surface.
    Visibility {
        /// The surface id.
        id: SurfaceId,
        /// The new visibility; always differs from the previous one.
        visibility: crate::backend::Visibility,
    },
    /// Announce the surface moved to another display.
    DisplayMoved {
        /// The surface id.
        id: SurfaceId,
    },
    /// Set or clear the band presenting one region of the surface.
    SetBand {
        /// The surface id.
        id: SurfaceId,
        /// The host's id for the window whose mark opens the region.
        window: u64,
        /// The band's presentation target, or `None` to clear.
        target: Option<B::Target>,
    },
    /// An opaque renderer operation that cannot fail.
    Resource(ResOp<B>),
    /// A submitted frame for a frame producer.
    ProducerFrame {
        /// Whether the frame's declared alpha contract is fully opaque.
        opaque: bool,
        /// Installs the frame and returns the layers the producer is bound on.
        apply: ProducerApply<B>,
    },
    /// Register a resource the backend may reject.
    Register {
        /// The resource being registered.
        resource: ResourceId,
        /// The backend's registration.
        op: RegisterOp<B>,
    },
    /// Release a resource registered with [`Message::Register`].
    Release {
        /// The resource being released.
        resource: ResourceId,
        /// The backend's removal.
        op: ResOp<B>,
    },
    /// Replace a registered image's pixels behind the same id.
    ReplaceImage {
        /// The image.
        id: ImageId,
        /// The new pixels.
        image: ImageUpload,
    },
    /// Apply a hidden surface's changes.
    Apply {
        /// The hidden surface.
        id: SurfaceId,
        /// Its changes since the last ones it sent.
        changes: ChangeSet<B>,
    },
    /// Render every dirty surface for the frame at `time`.
    Render {
        /// The frame time.
        time: FrameTime,
        /// The surfaces' queued change sets, one entry per dirty surface.
        commits: Vec<(SurfaceId, ChangeSet<B>)>,
        /// The render result and the buffers returned to the UI thread.
        reply: Sender<RenderReply<B>>,
    },
    /// Wait for every outstanding frame timing and return it.
    FinishTimings {
        /// The timings, oldest first.
        reply: Sender<Result<Vec<FrameTiming>, RenderError>>,
    },
    /// Read back a surface's pixels.
    Readback {
        /// The surface.
        surface: SurfaceId,
        /// The decoded pixels.
        reply: Sender<Result<Readback, RenderError>>,
    },
    /// Report memory usage.
    Memory {
        /// The usage.
        reply: Sender<MemoryReply>,
    },
    /// System memory pressure.
    Trim(Pressure),
    /// Stop the executor.
    Shutdown,
}

#[cfg(target_arch = "wasm32")]
impl<B: Backend> std::fmt::Debug for Message<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Message(..)")
    }
}
