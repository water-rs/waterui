//! The engine's live render state: owns the backend renderer, one
//! [`SurfaceTree`] per surface, resource lifetime/rejection bookkeeping, and
//! (on native targets) lock-free external event & producer retirement intake.
//!
//! Shared between the direct UI/main-thread native engine and the single-threaded
//! browser executor on `wasm32`.

use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use crossbeam_channel::Receiver;

use rustc_hash::{FxHashMap, FxHashSet};

use cherenkov_record::{
    BackdropShaderId, ChangeSet, ContentOp, ContentShaderId, FrameRate, LayerId, Realize,
    ResourceId, SurfaceId, SurfaceTree,
};
use waterui_frame_rate::{DisplayCapabilities, combine};

use crate::backend::{
    Backend, Display, Frame, FrameRedraw, Renderer, SurfaceFrame, SurfaceInfo, Visibility,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::engine::SurfaceWakes;
use crate::engine::{CompletionWaker, SurfaceWaker};
#[cfg(target_arch = "wasm32")]
use crate::error::EngineError;
use crate::error::{ResourceError, SurfaceError, SurfaceRejection};
use crate::frame::{FrameId, FrameStats, FrameTime, Next};
use crate::image::ImageUpload;
#[cfg(target_arch = "wasm32")]
use crate::message::Message;
#[cfg(not(target_arch = "wasm32"))]
use crate::message::{ExternalEvent, ProducerId};
use crate::message::{ProducerApply, RenderOutcome, RenderedFrame, ResOp, SurfaceNext};
use crate::paint::ImageId;
use crate::{BackdropEffect, WorkingColor};

/// Whether a surface's frames can ask the backend to present, and the
/// pending presentation state when they can. Only a surface the backend
/// reported as presenting carries the flag — a pending present cannot
/// exist for an offscreen target (#98).
enum Presentation {
    /// The surface retains pixels; there is no swapchain to present to,
    /// so a `Display` update never marks a present.
    Retained,
    /// The surface presents to a display; `pending` asks for a frame even
    /// without `changed` — a headroom-only `Display` update reaches the
    /// swapchain without touching the layer tree or any content cache.
    Presenting {
        /// Whether the surface's window should present without new
        /// content.
        pending: bool,
    },
}

/// What the commits since the last render changed. Ordered, so an
/// install raises `Clean` to `Installs` and anything else forces `Other`
/// — `changed` is `commits != Clean`, and the frame's `plane_frames` is
/// `plane_frames` only when `commits == Installs` (#90).
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Commits {
    /// Nothing committed.
    Clean,
    /// Only external-frame installs — `plane_frames` names their layers.
    Installs,
    /// A layer op, a clear, a resize, a display scale change or an image
    /// replacement landed too.
    Other,
}

/// One surface's engine-owned state.
pub(super) struct SurfaceState {
    tree: SurfaceTree,
    size: (u32, u32),
    display: Display,
    clear: WorkingColor,
    /// The space the root canvas stores its pixels in.
    storage_space: crate::BlendSpace,
    /// Whether a property op, a content op or an animation step touched the
    /// surface since the last render — and whether only installs did.
    commits: Commits,
    /// The layers whose external frame was installed since the last
    /// render. The set lives for the surface's life: a render clears it
    /// rather than reallocating it, so a steady stream of plane-only
    /// frames allocates nothing (#90).
    plane_frames: FxHashSet<LayerId>,
    /// Whether the surface presents, and whether a present is pending (#98).
    presentation: Presentation,
    /// Whether the host announced the surface moved to another display
    /// since the previous frame — the frame's `display_moved` (#98).
    display_moved: bool,
    /// Whether the surface's recorded contents still run operand animations
    /// on the UI thread. The tracks live there; they need the next frame's
    /// sample at the fast rate class.
    content_animating: bool,
    /// Track cadence before the backend accepts this frame's handoffs.
    sampled_rate: Option<FrameRate>,
    /// Whether the host announced the surface hidden. A hidden surface is
    /// left out of every frame: its tree is not sampled, it is not drawn,
    /// and its per-frame state waits for the frame that shows it.
    visibility: Visibility,
    /// The surface's host wake-up, shared with its UI-thread handle.
    waker: Arc<SurfaceWaker>,
}

impl SurfaceState {
    const fn present_pending(&self) -> bool {
        matches!(
            self.presentation,
            Presentation::Presenting { pending: true }
        )
    }

    const fn mark_present(&mut self) {
        if let Presentation::Presenting { pending } = &mut self.presentation {
            *pending = true;
        }
    }

    const fn presented(&mut self) {
        if let Presentation::Presenting { pending } = &mut self.presentation {
            *pending = false;
        }
    }
}

/// A rejection the backend reported after the resource's handle was
/// returned.
struct Rejection {
    reason: Arc<ResourceError>,
    /// Whether the backend still holds the resource: true after a rejected
    /// image replacement, which keeps the previous pixels, false after a
    /// rejected registration, which committed nothing.
    held: bool,
}

/// A released resource that installed content still draws. Its backend
/// removal waits until no surface's installed content draws it (#199).
struct PendingRelease<B: Backend> {
    remove: ResOp<B>,
    /// The surfaces whose installed content draws the resource.
    surfaces: FxHashSet<SurfaceId>,
}

/// Per-resource bookkeeping shared by native and wasm32 engines.
pub(super) struct Resources<B: Backend> {
    rejections: FxHashMap<ResourceId, Rejection>,
    pending: FxHashMap<ResourceId, PendingRelease<B>>,
}

impl<B: Backend> Default for Resources<B> {
    fn default() -> Self {
        Self {
            rejections: FxHashMap::default(),
            pending: FxHashMap::default(),
        }
    }
}

impl<B: Backend> Resources<B> {
    /// Records the outcome of registering `resource`.
    pub(super) fn register(&mut self, resource: ResourceId, result: Result<(), ResourceError>) {
        debug_assert!(
            !self.pending.contains_key(&resource),
            "{resource} registered while its release is pending: ids are never reused"
        );
        if let Err(reason) = result {
            tracing::debug!(%resource, %reason, "backend rejected a registration");
            self.rejections.insert(
                resource,
                Rejection {
                    reason: Arc::new(reason),
                    held: false,
                },
            );
        }
    }

    /// Releases `resource`, whose last handle dropped: frees it now when no
    /// surface's installed content draws it, and otherwise records the
    /// release as pending.
    pub(super) fn release(
        &mut self,
        renderer: &mut B::Renderer,
        surfaces: &FxHashMap<SurfaceId, SurfaceState>,
        resource: ResourceId,
        remove: ResOp<B>,
    ) {
        let drawing: FxHashSet<SurfaceId> = surfaces
            .iter()
            .filter(|(surface, state)| draws(renderer, **surface, state, resource))
            .map(|(surface, _)| *surface)
            .collect();
        if drawing.is_empty() {
            free::<B>(&mut self.rejections, renderer, resource, remove);
        } else {
            tracing::debug!(%resource, surfaces = drawing.len(), "release waits for installed content");
            self.pending.insert(
                resource,
                PendingRelease {
                    remove,
                    surfaces: drawing,
                },
            );
        }
    }

    /// Updates the pending releases after commits: a surface that changed
    /// is drawing a pending resource exactly when its installed content now
    /// names it. Frees every resource no surface draws any more.
    fn settle(
        &mut self,
        renderer: &mut B::Renderer,
        surfaces: &FxHashMap<SurfaceId, SurfaceState>,
    ) {
        if self.pending.is_empty() {
            return;
        }
        for (resource, pending) in &mut self.pending {
            for (surface, state) in surfaces
                .iter()
                .filter(|(_, state)| state.commits != Commits::Clean)
            {
                if draws(renderer, *surface, state, *resource) {
                    pending.surfaces.insert(*surface);
                } else {
                    pending.surfaces.remove(surface);
                }
            }
        }
        self.free_settled(renderer);
    }

    /// Surface `id` is destroyed: it draws nothing any more.
    fn surface_destroyed(&mut self, renderer: &mut B::Renderer, id: SurfaceId) {
        if self.pending.is_empty() {
            return;
        }
        for pending in self.pending.values_mut() {
            pending.surfaces.remove(&id);
        }
        self.free_settled(renderer);
    }

    /// Carries out every pending release that no surface draws any more.
    fn free_settled(&mut self, renderer: &mut B::Renderer) {
        let Self {
            rejections,
            pending,
        } = self;
        for (resource, release) in pending.extract_if(|_, release| release.surfaces.is_empty()) {
            tracing::debug!(%resource, "pending release carried out");
            free::<B>(rejections, renderer, resource, release.remove);
        }
    }

    /// The visible surfaces that changed since the last render and draw
    /// a rejected resource, each with the first such resource.
    fn rejected(
        &self,
        renderer: &B::Renderer,
        surfaces: &FxHashMap<SurfaceId, SurfaceState>,
    ) -> Vec<SurfaceRejection> {
        if self.rejections.is_empty() {
            return Vec::new();
        }
        surfaces
            .iter()
            .filter(|(_, state)| {
                state.commits != Commits::Clean && state.visibility == Visibility::Visible
            })
            .filter_map(|(surface, state)| {
                self.rejections
                    .iter()
                    .find(|(resource, _)| draws(renderer, *surface, state, **resource))
                    .map(|(resource, rejection)| SurfaceRejection {
                        surface: *surface,
                        resource: *resource,
                        reason: Arc::clone(&rejection.reason),
                    })
            })
            .collect()
    }
}

/// Frees `resource`: clears its rejection and runs the backend's removal
/// unless the backend never committed the resource.
fn free<B: Backend>(
    rejections: &mut FxHashMap<ResourceId, Rejection>,
    renderer: &mut B::Renderer,
    resource: ResourceId,
    remove: ResOp<B>,
) {
    if rejections
        .remove(&resource)
        .is_none_or(|rejection| rejection.held)
    {
        remove(renderer);
    }
}

/// Whether surface `surface`'s installed content draws `resource`. The
/// backend answers for content; backdrop and content shaders are sampled
/// through the layer tree.
fn draws<R: Renderer>(
    renderer: &R,
    surface: SurfaceId,
    state: &SurfaceState,
    resource: ResourceId,
) -> bool {
    match resource {
        ResourceId::BackdropShader(id) => samples_backdrop_shader(&state.tree, id),
        ResourceId::ContentShader(id) => samples_content_shader(&state.tree, id),
        resource => renderer.samples(surface, resource),
    }
}

fn samples_backdrop_shader(tree: &SurfaceTree, id: BackdropShaderId) -> bool {
    tree.layers().any(|(_, node)| {
        matches!(
            node.backdrop.as_ref().and_then(crate::BackdropSample::effect),
            Some(BackdropEffect::Shader(effect)) if effect.shader == id
        )
    })
}

fn samples_content_shader(tree: &SurfaceTree, id: ContentShaderId) -> bool {
    tree.layers().any(|(_, node)| {
        node.content_effect
            .as_ref()
            .is_some_and(|effect| effect.shader == id)
    })
}

/// Tracks which `(SurfaceId, LayerId)` binds each submitted-frame producer so
/// `FrameSink::submit` can wake affected visible surfaces directly from any
/// thread without waiting on a dedicated render thread.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
pub(super) struct ProducerWakeTable {
    wakes: FxHashMap<ProducerId, Arc<SurfaceWakes>>,
    bindings: FxHashMap<(SurfaceId, LayerId), ProducerId>,
    scratch: Vec<(LayerId, Option<ProducerId>)>,
}

#[cfg(not(target_arch = "wasm32"))]
impl ProducerWakeTable {
    pub(super) fn register(&mut self, id: ProducerId) -> Arc<SurfaceWakes> {
        let wakes = Arc::new(SurfaceWakes::default());
        self.wakes.insert(id, Arc::clone(&wakes));
        wakes
    }

    fn bind(
        &mut self,
        surfaces: &FxHashMap<SurfaceId, SurfaceState>,
        surface: SurfaceId,
        layer: LayerId,
        producer: ProducerId,
    ) {
        let previous = self.bindings.insert((surface, layer), producer);
        if let Some(old) = previous
            && old != producer
        {
            self.refresh(surfaces, old);
        }
        self.refresh(surfaces, producer);
    }

    fn unbind(
        &mut self,
        surfaces: &FxHashMap<SurfaceId, SurfaceState>,
        surface: SurfaceId,
        layer: LayerId,
    ) {
        if let Some(old) = self.bindings.remove(&(surface, layer)) {
            self.refresh(surfaces, old);
        }
    }

    fn destroy_surface(
        &mut self,
        surfaces: &FxHashMap<SurfaceId, SurfaceState>,
        surface: SurfaceId,
    ) {
        let mut affected = Vec::new();
        self.bindings.retain(|&(s, _), producer| {
            if s == surface {
                if !affected.contains(producer) {
                    affected.push(*producer);
                }
                false
            } else {
                true
            }
        });
        for producer in affected {
            self.refresh(surfaces, producer);
        }
    }

    pub(super) fn clear_all(&mut self) {
        self.bindings.clear();
        for wakes in self.wakes.values() {
            wakes.clear();
        }
        self.wakes.clear();
    }

    fn refresh(&self, surfaces: &FxHashMap<SurfaceId, SurfaceState>, producer: ProducerId) {
        let Some(wakes) = self.wakes.get(&producer) else {
            return;
        };
        let mut list = Vec::new();
        for (&(surface, _), &bound) in &self.bindings {
            if bound == producer
                && let Some(state) = surfaces.get(&surface)
            {
                let completion = CompletionWaker::new(&state.waker);
                if !list.contains(&completion) {
                    list.push(completion);
                }
            }
        }
        wakes.replace(&list);
    }
}

/// The UI/main-thread engine state owned directly by `Engine<B>` on native
/// targets.
#[cfg(not(target_arch = "wasm32"))]
pub struct EngineState<B: Backend> {
    pub(crate) renderer: B::Renderer,
    pub(super) surfaces: FxHashMap<SurfaceId, SurfaceState>,
    pub(super) resources: Resources<B>,
    pub(super) next_frame: u64,
    pub(super) external_rx: Receiver<ExternalEvent<B>>,
    pub(super) retire_rx: Receiver<ResOp<B>>,
    pub(super) producer_wakes: ProducerWakeTable,
}

#[cfg(not(target_arch = "wasm32"))]
impl<B: Backend> EngineState<B> {
    pub(super) fn new(
        renderer: B::Renderer,
        external_rx: Receiver<ExternalEvent<B>>,
        retire_rx: Receiver<ResOp<B>>,
    ) -> Self {
        Self {
            renderer,
            surfaces: FxHashMap::default(),
            resources: Resources::default(),
            next_frame: 0,
            external_rx,
            retire_rx,
            producer_wakes: ProducerWakeTable::default(),
        }
    }

    pub(super) fn into_teardown(mut self) -> <B::Renderer as Renderer>::Teardown {
        self.drain_retire();
        self.producer_wakes.clear_all();
        self.surfaces.clear();
        self.renderer.into_teardown()
    }

    /// Drains off-thread external frame events (`FrameSink::submit`,
    /// `set_source_rate`), off-thread producer retirements (`#1691`), and
    /// completed background custom-shader compilations, and checks whether
    /// idle scratch resources are due for release.
    pub(super) fn drain_maintenance(&mut self) {
        self.drain_external();
        self.drain_retire();
        self.drain_completed_resources();
        release_idle_due(&mut self.renderer);
    }

    /// Drains lock-free off-thread `FrameSink` submissions and source-rate
    /// updates in FIFO order.
    pub(super) fn drain_external(&mut self) {
        while let Ok(event) = self.external_rx.try_recv() {
            match event {
                ExternalEvent::ProducerFrame { opaque, apply } => {
                    producer_frame::<B>(&mut self.renderer, &mut self.surfaces, opaque, apply);
                }
                ExternalEvent::Resource(op) => op(&mut self.renderer),
            }
        }
    }

    /// Applies every queued producer retirement and submits any queued native
    /// external-frame releases at once (#1691).
    pub(super) fn drain_retire(&mut self) {
        let mut any = false;
        while let Ok(retire) = self.retire_rx.try_recv() {
            retire(&mut self.renderer);
            any = true;
        }
        if any {
            self.renderer.submit_native_releases();
        }
    }

    /// Installs any custom shaders whose `blocking::unblock` compilation has
    /// completed, recording rejections and marking affected surfaces dirty.
    pub(super) fn drain_completed_resources(&mut self) {
        let completed = self.renderer.poll_pending_resources();
        self.apply_completed_resources(completed);
    }

    /// Blocks until every currently in-flight background custom-shader
    /// compilation completes and installs the results.
    pub(super) fn wait_pending_resources(&mut self) {
        let completed = self.renderer.wait_pending_resources();
        self.apply_completed_resources(completed);
    }

    fn apply_completed_resources(
        &mut self,
        completed: Vec<(ResourceId, Result<(), ResourceError>)>,
    ) {
        for (resource, result) in completed {
            self.resources.register(resource, result);
            for (surface, state) in &mut self.surfaces {
                if draws(&self.renderer, *surface, state, resource) {
                    state.commits = Commits::Other;
                }
            }
        }
    }

    pub(super) fn create_surface(
        &mut self,
        id: SurfaceId,
        target: B::Target,
        waker: Arc<SurfaceWaker>,
    ) -> Result<SurfaceInfo, SurfaceError> {
        create_surface::<B>(&mut self.renderer, &mut self.surfaces, id, target, waker)
    }

    pub(crate) fn resize_surface(&mut self, id: SurfaceId, size: (u32, u32)) {
        resize_surface::<B>(&mut self.renderer, &mut self.surfaces, id, size);
    }

    pub(crate) fn destroy_surface(&mut self, id: SurfaceId) {
        destroy_surface::<B>(
            &mut self.renderer,
            &mut self.surfaces,
            &mut self.resources,
            id,
        );
        self.producer_wakes.destroy_surface(&self.surfaces, id);
    }

    pub(crate) fn set_display(&mut self, id: SurfaceId, display: Display) {
        set_display(&mut self.surfaces, id, display);
    }

    pub(crate) fn set_display_moved(&mut self, id: SurfaceId) {
        set_display_moved(&mut self.surfaces, id);
    }

    pub(crate) fn set_visibility(&mut self, id: SurfaceId, visibility: Visibility) {
        set_visibility::<B>(&mut self.renderer, &mut self.surfaces, id, visibility);
    }

    pub(crate) fn apply_hidden(&mut self, id: SurfaceId, changes: &mut ChangeSet<B>) {
        apply_hidden::<B>(
            &mut self.renderer,
            &mut self.surfaces,
            &mut self.resources,
            Some(&mut self.producer_wakes),
            id,
            changes,
        );
    }

    /// Replaces image `id`'s pixels and returns the wakers of affected surfaces
    /// so the caller wakes them after releasing the `EngineState` borrow.
    pub(super) fn replace_image(
        &mut self,
        id: ImageId,
        image: ImageUpload,
    ) -> Vec<Arc<SurfaceWaker>> {
        let held = replacement_held(&self.resources, id);
        let result = if held {
            self.renderer.replace_image(id, image)
        } else {
            self.renderer.add_image(id, image)
        };
        replaced(
            &self.renderer,
            &mut self.surfaces,
            &mut self.resources,
            id,
            held,
            result,
        )
    }
}

/// Hands the renderer its idle release when the deadline it reported has
/// passed. Checked before every render/trim/memory call and armed on the
/// local executor so an idle engine still releases at the deadline.
pub(super) fn release_idle_due<R: Renderer>(renderer: &mut R) {
    if let Some(deadline) = renderer.idle_release_deadline() {
        let now = crate::Instant::now();
        if now >= deadline {
            renderer.release_idle(now);
        }
    }
}

/// Applies one submitted frame on the renderer and notes the frame's declared
/// alpha contract on each bound layer (#90).
fn producer_frame<B: Backend>(
    renderer: &mut B::Renderer,
    surfaces: &mut FxHashMap<SurfaceId, SurfaceState>,
    opaque: bool,
    apply: ProducerApply<B>,
) {
    for (surface, layer) in apply(renderer) {
        if let Some(state) = surfaces.get_mut(&surface) {
            state.tree.note_installed(layer, opaque);
            state.commits = state.commits.max(Commits::Installs);
            state.plane_frames.insert(layer);
            #[cfg(target_arch = "wasm32")]
            state.waker.wake();
        }
    }
}

fn create_surface<B: Backend>(
    renderer: &mut B::Renderer,
    surfaces: &mut FxHashMap<SurfaceId, SurfaceState>,
    id: SurfaceId,
    target: B::Target,
    waker: Arc<SurfaceWaker>,
) -> Result<SurfaceInfo, SurfaceError> {
    let info = renderer.create_surface(id, target, CompletionWaker::new(&waker))?;
    surfaces.insert(
        id,
        SurfaceState {
            tree: SurfaceTree::new(),
            size: info.size,
            display: Display::default(),
            clear: WorkingColor::TRANSPARENT,
            storage_space: crate::BlendSpace::Linear,
            commits: Commits::Other,
            plane_frames: FxHashSet::default(),
            presentation: if info.presents {
                Presentation::Presenting { pending: false }
            } else {
                Presentation::Retained
            },
            display_moved: false,
            content_animating: false,
            sampled_rate: None,
            visibility: Visibility::Visible,
            waker,
        },
    );
    Ok(info)
}

fn resize_surface<B: Backend>(
    renderer: &mut B::Renderer,
    surfaces: &mut FxHashMap<SurfaceId, SurfaceState>,
    id: SurfaceId,
    size: (u32, u32),
) {
    renderer.resize_surface(id, size);
    if let Some(state) = surfaces.get_mut(&id) {
        state.size = size;
        state.commits = Commits::Other;
    } else {
        tracing::trace!(surface = id.raw(), "resize of unknown surface");
    }
}

fn destroy_surface<B: Backend>(
    renderer: &mut B::Renderer,
    surfaces: &mut FxHashMap<SurfaceId, SurfaceState>,
    resources: &mut Resources<B>,
    id: SurfaceId,
) {
    if surfaces.remove(&id).is_some() {
        renderer.destroy_surface(id);
        resources.surface_destroyed(renderer, id);
    } else {
        tracing::trace!(surface = id.raw(), "destroy of unknown surface");
    }
}

fn set_display(surfaces: &mut FxHashMap<SurfaceId, SurfaceState>, id: SurfaceId, display: Display) {
    if let Some(state) = surfaces.get_mut(&id) {
        if state.display != display {
            let scale_changed = state.display.scale.to_bits() != display.scale.to_bits();
            if scale_changed {
                state.commits = Commits::Other;
            }
            state.mark_present();
            state.display = display;
        }
    } else {
        tracing::trace!(surface = id.raw(), "display of unknown surface");
    }
}

fn set_visibility<B: Backend>(
    renderer: &mut B::Renderer,
    surfaces: &mut FxHashMap<SurfaceId, SurfaceState>,
    id: SurfaceId,
    visibility: Visibility,
) {
    let state = surfaces
        .get_mut(&id)
        .expect("visibility announced through a live surface handle");
    state.visibility = visibility;
    if visibility == Visibility::Visible {
        state.commits = Commits::Other;
        state.mark_present();
    }
    renderer.set_visibility(id, visibility);
}

fn set_display_moved(surfaces: &mut FxHashMap<SurfaceId, SurfaceState>, id: SurfaceId) {
    if let Some(state) = surfaces.get_mut(&id) {
        state.display_moved = true;
        state.mark_present();
    } else {
        tracing::trace!(surface = id.raw(), "display move of unknown surface");
    }
}

#[cfg(target_arch = "wasm32")]
#[expect(
    clippy::future_not_send,
    reason = "the browser engine is single-threaded and its futures run on the page's event loop"
)]
async fn replace_image<B: Backend>(
    renderer: &mut B::Renderer,
    surfaces: &mut FxHashMap<SurfaceId, SurfaceState>,
    resources: &mut Resources<B>,
    id: ImageId,
    image: ImageUpload,
) {
    let held = replacement_held(resources, id);
    let result = if held {
        renderer.replace_image(id, image).await
    } else {
        renderer.add_image(id, image).await
    };
    for waker in replaced(renderer, surfaces, resources, id, held, result) {
        waker.wake();
    }
}

fn replacement_held<B: Backend>(resources: &Resources<B>, id: ImageId) -> bool {
    let resource = ResourceId::Image(id);
    debug_assert!(
        !resources.pending.contains_key(&resource),
        "{resource} replaced after its release: a replacement needs a live handle"
    );
    resources
        .rejections
        .get(&resource)
        .is_none_or(|rejection| rejection.held)
}

fn replaced<B: Backend>(
    renderer: &B::Renderer,
    surfaces: &mut FxHashMap<SurfaceId, SurfaceState>,
    resources: &mut Resources<B>,
    id: ImageId,
    held: bool,
    result: Result<(), ResourceError>,
) -> Vec<Arc<SurfaceWaker>> {
    let resource = ResourceId::Image(id);
    let rejections = &mut resources.rejections;
    match result {
        Ok(()) => {
            rejections.remove(&resource);
        }
        Err(reason) => {
            tracing::debug!(%resource, %reason, "backend rejected an image replacement");
            rejections.insert(
                resource,
                Rejection {
                    reason: Arc::new(reason),
                    held,
                },
            );
        }
    }
    let mut wakes = Vec::new();
    for (surface, state) in surfaces {
        if renderer.samples(*surface, resource) {
            state.commits = Commits::Other;
            wakes.push(Arc::clone(&state.waker));
        }
    }
    wakes
}

#[cfg(not(target_arch = "wasm32"))]
fn commit<B: Backend>(
    renderer: &mut B::Renderer,
    surfaces: &mut FxHashMap<SurfaceId, SurfaceState>,
    mut producer_wakes: Option<&mut ProducerWakeTable>,
    surface: SurfaceId,
    changes: &mut ChangeSet<B>,
    defer_large_recycle: bool,
) {
    let ChangeSet {
        clear,
        storage_space,
        ops,
        recycled,
        animating,
    } = changes;
    let Some(state) = surfaces.get_mut(&surface) else {
        tracing::trace!(surface = surface.raw(), "commit for unknown surface");
        *clear = None;
        *storage_space = None;
        ops.clear();
        return;
    };
    if let Some(clear) = clear.take() {
        state.clear = clear;
        state.commits = Commits::Other;
    }
    if let Some(space) = storage_space.take() {
        state.storage_space = space;
        state.commits = Commits::Other;
    }
    state.content_animating = *animating;
    let mut track_unbinds = producer_wakes
        .as_ref()
        .is_some_and(|table| !table.bindings.is_empty());
    let mut scratch = producer_wakes.as_mut().map_or_default(|table| {
        table.scratch.clear();
        std::mem::take(&mut table.scratch)
    });
    for op in ops.drain(..) {
        let invalidates = match state.tree.apply_op(op) {
            Realize::Remove(layer) => {
                renderer.remove_layer(surface, layer);
                if track_unbinds {
                    scratch.push((layer, None));
                }
                true
            }
            Realize::Content(layer, content) => {
                let already_dirty = state.commits == Commits::Other;
                let replacement = if already_dirty {
                    None
                } else {
                    match &content {
                        Some(ContentOp::Replace(picture)) => Some(picture.clone()),
                        _ => None,
                    }
                };
                let previous = renderer.set_content(surface, layer, content);
                if track_unbinds {
                    scratch.push((layer, None));
                }
                let invalidates = already_dirty
                    || replacement
                        .as_ref()
                        .zip(previous.as_ref())
                        .is_none_or(|(new, old)| new != old);
                if let Some(mut old) = previous
                    && ((defer_large_recycle && old.display_list().len() >= 512)
                        || old.try_recycle())
                {
                    recycled.push((layer, old));
                }
                invalidates
            }
            Realize::Install(layer, install) => {
                let (opaque, producer) = install.into_inner()(&mut *renderer, surface, layer);
                state.tree.note_installed(layer, opaque.unwrap_or(false));
                if producer.is_some() {
                    track_unbinds = true;
                    scratch.push((layer, producer));
                } else if track_unbinds {
                    scratch.push((layer, None));
                }
                true
            }
            Realize::Applied => true,
        };
        if invalidates {
            state.commits = Commits::Other;
        }
    }
    if let Some(table) = producer_wakes {
        for &(layer, producer) in &scratch {
            match producer {
                Some(producer) => table.bind(surfaces, surface, layer, producer),
                None => table.unbind(surfaces, surface, layer),
            }
        }
        scratch.clear();
        table.scratch = scratch;
    }
}

#[cfg(target_arch = "wasm32")]
fn commit<B: Backend>(
    renderer: &mut B::Renderer,
    state: &mut SurfaceState,
    surface: SurfaceId,
    changes: &mut ChangeSet<B>,
) {
    let ChangeSet {
        clear,
        storage_space,
        ops,
        recycled,
        animating,
    } = changes;
    if let Some(clear) = clear.take() {
        state.clear = clear;
        state.commits = Commits::Other;
    }
    if let Some(space) = storage_space.take() {
        state.storage_space = space;
        state.commits = Commits::Other;
    }
    state.content_animating = *animating;
    for op in ops.drain(..) {
        let invalidates = match state.tree.apply_op(op) {
            Realize::Remove(layer) => {
                renderer.remove_layer(surface, layer);
                true
            }
            Realize::Content(layer, content) => {
                let replacement = match &content {
                    Some(ContentOp::Replace(picture)) => Some(picture.clone()),
                    _ => None,
                };
                let previous = renderer.set_content(surface, layer, content);
                let invalidates = replacement
                    .as_ref()
                    .zip(previous.as_ref())
                    .is_none_or(|(new, old)| new != old);
                if let Some(mut old) = previous
                    && old.try_recycle()
                {
                    recycled.push((layer, old));
                }
                invalidates
            }
            Realize::Install(layer, install) => {
                let (opaque, _producer) = install.into_inner()(&mut *renderer, surface, layer);
                state.tree.note_installed(layer, opaque.unwrap_or(false));
                true
            }
            Realize::Applied => true,
        };
        if invalidates {
            state.commits = Commits::Other;
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn apply_hidden<B: Backend>(
    renderer: &mut B::Renderer,
    surfaces: &mut FxHashMap<SurfaceId, SurfaceState>,
    resources: &mut Resources<B>,
    producer_wakes: Option<&mut ProducerWakeTable>,
    id: SurfaceId,
    changes: &mut ChangeSet<B>,
) {
    let Some(state) = surfaces.get(&id) else {
        tracing::trace!(surface = id.raw(), "changes for unknown surface");
        return;
    };
    debug_assert_eq!(
        state.visibility,
        Visibility::Hidden,
        "only a hidden surface sends its changes as it makes them"
    );
    commit(renderer, surfaces, producer_wakes, id, changes, false);
    resources.settle(renderer, surfaces);
}

#[cfg(target_arch = "wasm32")]
fn apply_hidden<B: Backend>(
    renderer: &mut B::Renderer,
    surfaces: &mut FxHashMap<SurfaceId, SurfaceState>,
    resources: &mut Resources<B>,
    id: SurfaceId,
    changes: &mut ChangeSet<B>,
) {
    let Some(state) = surfaces.get_mut(&id) else {
        tracing::trace!(surface = id.raw(), "changes for unknown surface");
        return;
    };
    debug_assert_eq!(
        state.visibility,
        Visibility::Hidden,
        "only a hidden surface sends its changes as it makes them"
    );
    commit(renderer, state, id, changes);
    resources.settle(renderer, surfaces);
}

#[cfg(not(target_arch = "wasm32"))]
fn apply_commits<B: Backend>(
    renderer: &mut B::Renderer,
    surfaces: &mut FxHashMap<SurfaceId, SurfaceState>,
    resources: &mut Resources<B>,
    producer_wakes: &mut ProducerWakeTable,
    commits: &mut [(SurfaceId, ChangeSet<B>)],
) -> Vec<SurfaceRejection> {
    for (surface, changes) in commits.iter_mut() {
        commit(
            renderer,
            surfaces,
            Some(producer_wakes),
            *surface,
            changes,
            true,
        );
    }
    resources.settle(renderer, surfaces);
    resources.rejected(renderer, surfaces)
}

#[cfg(target_arch = "wasm32")]
fn apply_commits<B: Backend>(
    renderer: &mut B::Renderer,
    surfaces: &mut FxHashMap<SurfaceId, SurfaceState>,
    resources: &mut Resources<B>,
    commits: &mut [(SurfaceId, ChangeSet<B>)],
) -> Vec<SurfaceRejection> {
    for (surface, changes) in commits.iter_mut() {
        if let Some(state) = surfaces.get_mut(surface) {
            commit(renderer, state, *surface, changes);
        } else {
            tracing::trace!(surface = surface.raw(), "commit for unknown surface");
            changes.clear = None;
            changes.storage_space = None;
            changes.ops.clear();
        }
    }
    resources.settle(renderer, surfaces);
    resources.rejected(renderer, surfaces)
}

fn drawn(
    id: SurfaceId,
    state: &SurfaceState,
    rejected: &[SurfaceRejection],
    deferred: &[SurfaceId],
) -> bool {
    state.visibility == Visibility::Visible
        && !rejected.iter().any(|rejection| rejection.surface == id)
        && !deferred.contains(&id)
}

fn sample_owned<B: Backend>(
    renderer: &B::Renderer,
    surfaces: &mut FxHashMap<SurfaceId, SurfaceState>,
    time: crate::Instant,
) {
    for (id, state) in surfaces
        .iter_mut()
        .filter(|(_, state)| state.visibility == Visibility::Visible)
    {
        let owned = renderer.owned_animations(*id);
        if !owned.is_empty() {
            state
                .tree
                .sample_owned(time, |layer| owned.contains(&layer));
        }
    }
}

fn sample_frames<'a>(
    surfaces: &'a mut FxHashMap<SurfaceId, SurfaceState>,
    time: crate::Instant,
    rejected: &[SurfaceRejection],
    deferred: &[SurfaceId],
) -> Vec<SurfaceFrame<'a>> {
    let mut frames: Vec<SurfaceFrame<'_>> = Vec::with_capacity(surfaces.len());
    for (id, state) in surfaces
        .iter_mut()
        .filter(|(id, state)| drawn(**id, state, rejected, deferred))
    {
        let sampling = state.tree.sample(time, state.display.scale);
        let changed = state.commits != Commits::Clean || sampling.stepped;
        state.sampled_rate = sampling.rate;
        frames.push(SurfaceFrame {
            id: *id,
            size: state.size,
            display: state.display,
            clear: state.clear,
            storage_space: state.storage_space,
            changed,
            plane_frames: if sampling.stepped || state.commits != Commits::Installs {
                None
            } else {
                Some(&state.plane_frames).filter(|frames| !frames.is_empty())
            },
            present_pending: state.present_pending(),
            display_moved: state.display_moved,
            tree: &state.tree,
        });
    }
    frames
}

fn finish_frame<B: Backend>(
    renderer: &B::Renderer,
    surfaces: &mut FxHashMap<SurfaceId, SurfaceState>,
    time: crate::Instant,
    redraw: &FrameRedraw,
    rejected: &[SurfaceRejection],
    deferred: &[SurfaceId],
) -> (Next, FxHashMap<SurfaceId, SurfaceNext>) {
    let mut rate = None;
    let mut surface_next = FxHashMap::default();
    for (id, state) in surfaces
        .iter_mut()
        .filter(|(id, state)| drawn(**id, state, rejected, deferred))
    {
        let owned = renderer.owned_animations(*id);
        let running = if state.content_animating {
            Some(FrameRate::FAST)
        } else if owned.is_empty() {
            state.sampled_rate.take()
        } else {
            state.tree.animation_rate(|layer| owned.contains(&layer))
        };
        let mine = combine(running, redraw.for_surface(*id).copied());
        let rate_vote = combine(mine, redraw.vote_only_for_surface(*id).copied());
        surface_next.insert(
            *id,
            SurfaceNext {
                next: mine.map_or(Next::Idle, |rate| next_at(time, rate)),
                rate_vote,
                tracks: state.tree.running_tracks(|layer| owned.contains(&layer)),
            },
        );
        rate = combine(rate, running);
        state.commits = Commits::Clean;
        state.plane_frames.clear();
        state.display_moved = false;
        state.presented();
    }
    let rate = combine(rate, redraw.rate());
    (
        rate.map_or(Next::Idle, |rate| next_at(time, rate)),
        surface_next,
    )
}

fn next_at(time: crate::Instant, rate: FrameRate) -> Next {
    let interval = rate.interval(DisplayCapabilities::continuous(120.0));
    Next::At {
        time: time + interval,
        rate,
    }
}

/// Renders one frame directly on the UI/main thread: drains off-thread events
/// and completed background compilations, checks idle releases, applies
/// commits, samples animations, renders, and drains any retirements.
///
/// Clears large replaced pictures deferred out of `commit` so GPU submission
/// begins without waiting on `Vec<Command>` teardown. When many commands need
/// dropping across multiple pictures, fans the work out across `blocking`'s
/// thread pool in parallel with the already-submitted GPU pass.
#[cfg(not(target_arch = "wasm32"))]
fn recycle_deferred_pictures<B: Backend>(commits: &mut [(SurfaceId, ChangeSet<B>)]) {
    let mut deferred_count = 0_usize;
    let mut deferred_cmds = 0_usize;
    for (_, changes) in commits.iter() {
        for (_, pic) in &changes.recycled {
            let len = pic.display_list().len();
            if len > 0 {
                deferred_count += 1;
                deferred_cmds += len;
            }
        }
    }
    if deferred_count == 0 {
        return;
    }
    let workers = if deferred_count >= 4 && deferred_cmds >= 4096 {
        std::thread::available_parallelism()
            .map_or(1, std::num::NonZeroUsize::get)
            .min(6)
            .min(deferred_count)
    } else {
        1
    };
    if workers <= 1 {
        for (_, changes) in commits.iter_mut() {
            changes
                .recycled
                .retain_mut(|(_, pic)| pic.display_list().is_empty() || pic.try_recycle());
        }
        return;
    }
    let mut buckets: Vec<Vec<(usize, LayerId, crate::Picture)>> = (0..workers)
        .map(|_| Vec::with_capacity(deferred_count.div_ceil(workers)))
        .collect();
    let mut next_bucket = 0_usize;
    for (commit_idx, (_, changes)) in commits.iter_mut().enumerate() {
        let mut i = 0;
        while i < changes.recycled.len() {
            if changes.recycled[i].1.display_list().is_empty() {
                i += 1;
            } else {
                let (layer, pic) = changes.recycled.swap_remove(i);
                buckets[next_bucket].push((commit_idx, layer, pic));
                next_bucket += 1;
                if next_bucket == workers {
                    next_bucket = 0;
                }
            }
        }
    }
    let mut local = buckets.pop().expect("workers >= 2");
    let remote_count = buckets.len();
    let (tx, rx) = crossbeam_channel::bounded(remote_count);
    for mut bucket in buckets {
        let tx = tx.clone();
        blocking::unblock(move || {
            bucket.retain_mut(|(_, _, pic)| pic.try_recycle());
            let _ = tx.send(bucket);
        })
        .detach();
    }
    drop(tx);
    local.retain_mut(|(_, _, pic)| pic.try_recycle());
    for (commit_idx, layer, pic) in local {
        commits[commit_idx].1.recycled.push((layer, pic));
    }
    for _ in 0..remote_count {
        if let Ok(bucket) = rx.recv() {
            for (commit_idx, layer, pic) in bucket {
                commits[commit_idx].1.recycled.push((layer, pic));
            }
        }
    }
}

/// Kept `#[inline(never)]` so Callgrind's CPU IR gate (`ir_gate.py`) finds one
/// stable root symbol per backend (`render_frame::<Raster>`).
#[cfg(not(target_arch = "wasm32"))]
#[inline(never)]
pub(super) fn render_frame<B: Backend>(
    state: &mut EngineState<B>,
    time: FrameTime,
    commits: &mut [(SurfaceId, ChangeSet<B>)],
) -> RenderOutcome {
    state.drain_maintenance();
    let id = FrameId(state.next_frame);
    state.next_frame += 1;
    let instant = time.instant();
    sample_owned::<B>(&state.renderer, &mut state.surfaces, instant);
    let rejected = apply_commits(
        &mut state.renderer,
        &mut state.surfaces,
        &mut state.resources,
        &mut state.producer_wakes,
        commits,
    );
    // Defer visible dirty surfaces whose content draws a custom shader still
    // compiling on the background pool: their previous pixels stay intact and
    // compilation completion wakes them via `SurfaceWaker`.
    let pending = state.renderer.pending_resources();
    let mut deferred = Vec::new();
    let mut shaders_pending = 0u32;
    if !pending.is_empty() {
        for (surface, surf_state) in &state.surfaces {
            if surf_state.visibility != Visibility::Visible
                || surf_state.commits == Commits::Clean
                || rejected.iter().any(|r| r.surface == *surface)
            {
                continue;
            }
            let mut waiting = false;
            for resource in &pending {
                if draws(&state.renderer, *surface, surf_state, *resource) {
                    state
                        .renderer
                        .watch_pending_resource(*resource, CompletionWaker::new(&surf_state.waker));
                    waiting = true;
                }
            }
            if waiting {
                deferred.push(*surface);
                shaders_pending += 1;
            }
        }
    }
    let frames = sample_frames(&mut state.surfaces, instant, &rejected, &deferred);
    let mut frame_stats = FrameStats::default();
    let render_result = state.renderer.render(
        &Frame {
            id,
            time,
            surfaces: &frames,
        },
        &mut frame_stats,
    );
    recycle_deferred_pictures(commits);
    let redraw = render_result?;
    frame_stats.shaders_pending = shaders_pending;
    drop(frames);
    let (next, surface_next) = finish_frame::<B>(
        &state.renderer,
        &mut state.surfaces,
        instant,
        &redraw,
        &rejected,
        &deferred,
    );
    state.drain_retire();
    Ok(RenderedFrame {
        next,
        surface_next,
        stats: frame_stats,
        rejected,
    })
}

#[cfg(target_arch = "wasm32")]
#[expect(
    clippy::future_not_send,
    reason = "the browser engine is single-threaded and its futures run on the page's event loop"
)]
async fn render_local<B: Backend>(
    renderer: &mut B::Renderer,
    surfaces: &mut FxHashMap<SurfaceId, SurfaceState>,
    resources: &mut Resources<B>,
    id: FrameId,
    time: FrameTime,
    commits: &mut [(SurfaceId, ChangeSet<B>)],
) -> RenderOutcome {
    let instant = time.instant();
    sample_owned::<B>(renderer, surfaces, instant);
    let rejected = apply_commits(renderer, surfaces, resources, commits);
    let frames = sample_frames(surfaces, instant, &rejected, &[]);
    let mut stats = FrameStats::default();
    let redraw = renderer
        .render(
            &Frame {
                id,
                time,
                surfaces: &frames,
            },
            &mut stats,
        )
        .await?;
    drop(frames);
    let (next, surface_next) =
        finish_frame::<B>(renderer, surfaces, instant, &redraw, &rejected, &[]);
    Ok(RenderedFrame {
        next,
        surface_next,
        stats,
        rejected,
    })
}

#[cfg(target_arch = "wasm32")]
pub(super) async fn local<B: Backend>(
    config: B::Config,
) -> Result<
    (
        crate::local::Sender<Message<B>>,
        B::Info,
        crate::ImageLimits,
    ),
    EngineError,
> {
    use std::cell::RefCell;
    use std::rc::Rc;
    let (prepared, info) = B::init(config).await?;
    let renderer = B::adopt(prepared);
    let image_limits = renderer.image_limits();
    let state = Rc::new(RefCell::new(Some(LocalState::<B> {
        renderer,
        surfaces: FxHashMap::default(),
        resources: Resources::default(),
        next_frame: 0,
    })));
    let timer = Rc::new(RefCell::new(None));
    let tx = crate::local::Sender::new(move |message| {
        let mut owned = state.borrow_mut().take().expect("serial local executor");
        let state = Rc::clone(&state);
        let timer = Rc::clone(&timer);
        Box::pin(async move {
            let live = owned.apply(message).await;
            *state.borrow_mut() = Some(owned);
            if live {
                arm_idle_release::<B>(&state, &timer);
            }
            live
        })
    });
    Ok((tx, info, image_limits))
}

#[cfg(target_arch = "wasm32")]
type LocalShared<B> = std::rc::Rc<std::cell::RefCell<Option<LocalState<B>>>>;

#[cfg(target_arch = "wasm32")]
fn arm_idle_release<B: Backend>(
    state: &LocalShared<B>,
    timer: &std::rc::Rc<std::cell::RefCell<Option<gloo_timers::callback::Timeout>>>,
) {
    use std::rc::Rc;
    let deadline = state
        .borrow()
        .as_ref()
        .and_then(|owned| owned.renderer.idle_release_deadline());
    let timeout = deadline.map(|deadline| {
        let millis = deadline
            .saturating_duration_since(crate::Instant::now())
            .as_millis()
            .saturating_add(1);
        let millis = u32::try_from(millis).unwrap_or(u32::MAX);
        let (state, timer) = (Rc::downgrade(state), Rc::downgrade(timer));
        gloo_timers::callback::Timeout::new(millis, move || {
            let (Some(state), Some(timer)) = (state.upgrade(), timer.upgrade()) else {
                return;
            };
            if let Some(fired) = timer.borrow_mut().take() {
                fired.forget();
            }
            if let Some(owned) = state.borrow_mut().as_mut() {
                release_idle_due(&mut owned.renderer);
            }
            arm_idle_release::<B>(&state, &timer);
        })
    });
    *timer.borrow_mut() = timeout;
}

#[cfg(target_arch = "wasm32")]
struct LocalState<B: Backend> {
    renderer: B::Renderer,
    surfaces: FxHashMap<SurfaceId, SurfaceState>,
    resources: Resources<B>,
    next_frame: u64,
}

#[cfg(target_arch = "wasm32")]
impl<B: Backend> LocalState<B> {
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    async fn apply(&mut self, message: Message<B>) -> bool {
        let Self {
            renderer,
            surfaces,
            resources,
            next_frame,
        } = self;
        release_idle_due(renderer);
        match message {
            Message::CreateSurface {
                id,
                target,
                waker,
                reply,
            } => {
                let _ = reply.send(create_surface::<B>(renderer, surfaces, id, target, waker));
            }
            Message::ResizeSurface { id, size } => {
                resize_surface::<B>(renderer, surfaces, id, size);
            }
            Message::DestroySurface { id } => {
                destroy_surface::<B>(renderer, surfaces, resources, id);
            }
            Message::Display { id, display } => set_display(surfaces, id, display),
            Message::DisplayMoved { id } => set_display_moved(surfaces, id),
            Message::SetBand { id, window, target } => renderer.set_band(id, window, target),
            Message::Visibility { id, visibility } => {
                set_visibility::<B>(renderer, surfaces, id, visibility);
            }
            Message::Resource(op) => op(renderer),
            Message::ProducerFrame { opaque, apply } => {
                producer_frame::<B>(renderer, surfaces, opaque, apply);
            }
            Message::Register { resource, op } => {
                let result = op(renderer).await;
                resources.register(resource, result);
            }
            Message::Release { resource, op } => {
                resources.release(renderer, surfaces, resource, op);
            }
            Message::ReplaceImage { id, image } => {
                replace_image::<B>(renderer, surfaces, resources, id, image).await;
            }
            Message::Apply { id, mut changes } => {
                apply_hidden::<B>(renderer, surfaces, resources, id, &mut changes);
            }
            Message::Render {
                time,
                mut commits,
                reply,
            } => {
                let id = FrameId(*next_frame);
                *next_frame += 1;
                let result =
                    render_local::<B>(renderer, surfaces, resources, id, time, &mut commits).await;
                let _ = reply.send(crate::message::RenderReply { result, commits });
            }
            Message::FinishTimings { reply } => {
                let _ = reply.send(renderer.finish_timings().await);
            }
            Message::Readback { surface, reply } => {
                let _ = reply.send(renderer.readback(surface).await);
            }
            Message::Memory { reply } => {
                let _ = reply.send(crate::message::MemoryReply {
                    usage: renderer.memory(),
                });
            }
            Message::Trim(pressure) => renderer.trim(pressure),
            Message::Shutdown => return false,
        }
        true
    }
}

#[cfg(all(test, feature = "testing", not(target_arch = "wasm32")))]
mod tests {
    use super::{Commits, Presentation, SurfaceState, commit};
    use crate::backend::{Backend, Display, Visibility};
    use crate::display_list::{DisplayList, Picture};
    use crate::engine::SurfaceWaker;
    use cherenkov_record::{ChangeSet, ContentOp, LayerId, LayerOp, Op, SurfaceId, SurfaceTree};
    use rustc_hash::FxHashMap;

    use crate::testing::{Event, Null, NullConfig};
    use crate::{Draw, Engine, FrameTime, Offscreen, OffscreenFormat, WorkingColor};

    #[test]
    fn caller_shared_picture_is_not_recycled() {
        let (events, _receiver) = std::sync::mpsc::channel();
        let (prepared, ()) = <Null as Backend>::init(NullConfig {
            events,
            reject: std::collections::HashSet::new(),
            image_limits: crate::ImageLimits::UNLIMITED,
        })
        .expect("null backend");
        let mut renderer = <Null as Backend>::adopt(prepared);
        let surface = SurfaceId::new(1);
        let layer = LayerId::new(0);
        let caller_picture = Picture::record(|c| {
            c.fill(crate::kurbo::Rect::new(0., 0., 1., 1.), WorkingColor::WHITE);
        });
        let mut surfaces = FxHashMap::default();
        surfaces.insert(
            surface,
            SurfaceState {
                tree: SurfaceTree::new(),
                size: (1, 1),
                display: Display::default(),
                clear: WorkingColor::TRANSPARENT,
                storage_space: crate::BlendSpace::Linear,
                commits: Commits::Clean,
                plane_frames: rustc_hash::FxHashSet::default(),
                presentation: Presentation::Retained,
                display_moved: false,
                content_animating: false,
                sampled_rate: None,
                visibility: Visibility::Visible,
                waker: std::sync::Arc::new(SurfaceWaker::new(|| {})),
            },
        );

        let mut first = ChangeSet::<Null> {
            clear: None,
            storage_space: None,
            ops: vec![Op::Layer(LayerOp::Content(
                layer,
                Some(ContentOp::Picture(caller_picture.clone())),
            ))],
            recycled: Vec::new(),
            animating: false,
        };
        commit(
            &mut renderer,
            &mut surfaces,
            None,
            surface,
            &mut first,
            false,
        );
        let mut second = ChangeSet::<Null> {
            clear: None,
            storage_space: None,
            ops: vec![Op::Layer(LayerOp::Content(
                layer,
                Some(ContentOp::Picture(Picture::from_list(
                    DisplayList::default(),
                ))),
            ))],
            recycled: Vec::new(),
            animating: false,
        };

        commit(
            &mut renderer,
            &mut surfaces,
            None,
            surface,
            &mut second,
            false,
        );

        assert_eq!(second.recycled, []);
        assert_eq!(caller_picture.display_list().len(), 1);
    }

    #[test]
    fn render_reuses_picture_storage_every_other_frame() {
        let (events, rx) = std::sync::mpsc::channel();
        let engine = Engine::<Null>::new(NullConfig {
            events,
            reject: std::collections::HashSet::new(),
            image_limits: crate::ImageLimits::UNLIMITED,
        })
        .expect("init");
        let surface = engine
            .surface(Offscreen::new((8, 8), OffscreenFormat::LinearF16), || {})
            .expect("surface");
        let layer = surface.layer();
        let mut pointers = Vec::new();
        let mut changed = Vec::new();
        for _ in 0..7 {
            surface.update(|tx| {
                tx[&layer].record(|_| {});
            });
            engine.render(FrameTime::now()).expect("render");
            while let Ok(event) = rx.try_recv() {
                if let Event::SetContent(s, l, pointer) = event
                    && s == surface.id()
                    && l == layer.id()
                {
                    pointers.push(pointer);
                } else if let Event::Frame(frame) = event {
                    changed.push(frame.changed);
                }
            }
        }

        assert_eq!(changed, [true, false, false, false, false, false, false]);
        surface.update(|tx| {
            tx[&layer].record(|r| {
                r.fill(crate::kurbo::Rect::new(0., 0., 1., 1.), WorkingColor::WHITE);
            });
        });
        engine
            .render(FrameTime::now())
            .expect("changed content renders");
        assert!(
            rx.try_iter()
                .any(|event| matches!(event, Event::Frame(frame) if frame.changed))
        );

        assert_eq!(pointers.len(), 7, "every frame stored a picture");
        assert_eq!(pointers[0], pointers[2]);
        assert_eq!(pointers[1], pointers[3]);
        assert_eq!(pointers[2], pointers[4]);
        assert_eq!(pointers[3], pointers[5]);
        assert_eq!(pointers[4], pointers[6]);
        assert_ne!(pointers[0], pointers[1]);
    }

    #[test]
    fn parallel_deferred_recycle_clears_unique_and_preserves_shared() {
        let make_large = || {
            Picture::record(|c| {
                for i in 0..1200_u32 {
                    let x = f64::from(i % 60);
                    c.fill(
                        crate::kurbo::Rect::new(x, 0.0, x + 1.0, 1.0),
                        WorkingColor::WHITE,
                    );
                }
            })
        };
        let shared = make_large();
        let mut commits = vec![(
            SurfaceId::new(1),
            ChangeSet::<Null> {
                clear: None,
                storage_space: None,
                ops: Vec::new(),
                recycled: vec![
                    (LayerId::new(1), make_large()),
                    (LayerId::new(2), make_large()),
                    (LayerId::new(3), make_large()),
                    (LayerId::new(4), make_large()),
                    (LayerId::new(5), shared.clone()),
                ],
                animating: false,
            },
        )];
        super::recycle_deferred_pictures(&mut commits);
        let recycled = &commits[0].1.recycled;
        assert_eq!(recycled.len(), 4);
        assert!(
            recycled
                .iter()
                .all(|(layer, pic)| { *layer != LayerId::new(5) && pic.display_list().is_empty() })
        );
        assert_eq!(shared.display_list().len(), 1200);
    }
}
