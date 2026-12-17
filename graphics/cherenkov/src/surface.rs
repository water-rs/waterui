//! Surfaces: the UI-thread handle over the [`Shared`] queue and its
//! [`Layer`] handles — all of which live in `cherenkov-record` — plus the
//! engine's [`Queue`] endpoint for it.
//!
//! `Surface::update`, layer drops and bound-signal changes only queue
//! owned ops; [`Engine::render`](crate::Engine::render) drains every
//! visible surface's queue directly on the UI/main thread. A hidden surface's
//! queue drains inline instead so its changes apply as they are made.
//!
//! [`Layer`]: crate::Layer

#[cfg(not(target_arch = "wasm32"))]
use crate::engine::EngineHandle;
#[cfg(target_arch = "wasm32")]
use crate::local::Sender;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use cherenkov_record::{
    ChangeSet, Instant, Layer, Queue, RunningTracks, Shared, SurfaceId, Transaction,
};

use crate::WorkingColor;
use crate::animation::Animation;
#[cfg(not(target_arch = "wasm32"))]
use crate::backend::Renderer;
use crate::backend::{Backend, Display, SurfaceInfo, Visibility};
use crate::capability::{Backdrop, BackdropChain, BackdropRuns};
use crate::engine::{FrameScope, SurfaceWaker};
use crate::error::{RenderError, SurfaceError};
use crate::frame::Readback;
#[cfg(target_arch = "wasm32")]
use crate::message::Message;
use crate::record::Content;

/// The engine's [`Queue`] endpoint for a [`Shared`].
///
/// It holds the surface's host waker and the handle to the engine state. A
/// hidden surface drains inline — applying the drained [`ChangeSet`] directly
/// to the engine — while a visible surface wakes the host for the next frame.
pub struct EngineQueue<B: Backend> {
    /// The surface's identifier.
    id: SurfaceId,
    /// The surface's host wake-up.
    waker: Arc<SurfaceWaker>,
    /// The engine state a hidden surface's changes apply to as they are made.
    #[cfg(not(target_arch = "wasm32"))]
    engine: EngineHandle<B>,
    #[cfg(target_arch = "wasm32")]
    tx: Sender<Message<B>>,
}

impl<B: Backend> std::fmt::Debug for EngineQueue<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineQueue")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl<B: Backend> EngineQueue<B> {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) const fn new(
        id: SurfaceId,
        waker: Arc<SurfaceWaker>,
        engine: EngineHandle<B>,
    ) -> Self {
        Self { id, waker, engine }
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) const fn new(
        id: SurfaceId,
        waker: Arc<SurfaceWaker>,
        tx: Sender<Message<B>>,
    ) -> Self {
        Self { id, waker, tx }
    }
}

impl<B: Backend> Queue<B> for EngineQueue<B> {
    fn drains_inline(&self) -> bool {
        self.waker.visibility() == Visibility::Hidden
    }

    #[cfg_attr(target_arch = "wasm32", allow(unused_mut))]
    fn apply(&self, mut changes: ChangeSet<B>) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let id = self.id;
            self.engine.run_or_defer(move |state| {
                state.apply_hidden(id, &mut changes);
            });
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = self.tx.send(Message::Apply {
                id: self.id,
                changes,
            });
        }
    }

    fn wake(&self) {
        self.waker.wake();
    }
}

/// A surface: a render target plus its layer tree. `!Send`; dropping destroys
/// the surface on the engine.
pub struct Surface<B: Backend> {
    /// The shared pending-changes state, also registered with the engine
    /// for the per-frame drain.
    pub shared: Rc<RefCell<Shared<B>>>,
    id: SurfaceId,
    size: Cell<(u32, u32)>,
    readable: bool,
    max_dimension: u32,
    root: Layer,
    /// The next frame this surface asked for, published by each
    /// [`Engine::render`](crate::Engine::render).
    pub(crate) next_frame: Rc<RefCell<crate::frame::Next>>,
    /// The surface's combined refresh-rate vote, including non-redrawing
    /// source rates (`Frame::set_source_rate` / `FrameSink::set_source_rate`).
    pub(crate) rate_vote: Rc<Cell<Option<crate::FrameRate>>>,
    /// The layer tracks the engine still ran when it last rendered this
    /// surface.
    pub(crate) running_tracks: Rc<Cell<RunningTracks>>,
    /// The surface's host wake-up — held here too so dropping the handle
    /// retires it without borrowing the shared state.
    pub(crate) waker: Arc<SurfaceWaker>,
    #[cfg(not(target_arch = "wasm32"))]
    engine: EngineHandle<B>,
    #[cfg(target_arch = "wasm32")]
    tx: Sender<Message<B>>,
}

impl<B: Backend> std::fmt::Debug for Surface<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Surface")
            .field("id", &self.id)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl<B: Backend> Surface<B> {
    /// Builds the UI-thread handle once surface creation succeeded.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn new(
        id: SurfaceId,
        info: SurfaceInfo,
        engine: EngineHandle<B>,
        waker: Arc<SurfaceWaker>,
    ) -> Self {
        let queue = EngineQueue::new(id, Arc::clone(&waker), engine.clone());
        let shared = Rc::new(RefCell::new(Shared::new(id, queue)));
        let root = Shared::root(&shared);
        Self {
            shared,
            id,
            size: Cell::new(info.size),
            readable: info.readable,
            max_dimension: info.max_dimension,
            root,
            next_frame: Rc::new(RefCell::new(crate::frame::Next::Idle)),
            rate_vote: Rc::new(Cell::new(None)),
            running_tracks: Rc::new(Cell::new(RunningTracks::default())),
            waker,
            engine,
        }
    }

    /// Builds the UI-thread handle on wasm32 once `CreateSurface` succeeded.
    #[cfg(target_arch = "wasm32")]
    #[must_use]
    pub fn new(
        id: SurfaceId,
        info: SurfaceInfo,
        tx: Sender<Message<B>>,
        waker: Arc<SurfaceWaker>,
    ) -> Self {
        let queue = EngineQueue::new(id, Arc::clone(&waker), tx.clone());
        let shared = Rc::new(RefCell::new(Shared::new(id, queue)));
        let root = Shared::root(&shared);
        Self {
            shared,
            id,
            size: Cell::new(info.size),
            readable: info.readable,
            max_dimension: info.max_dimension,
            root,
            next_frame: Rc::new(RefCell::new(crate::frame::Next::Idle)),
            rate_vote: Rc::new(Cell::new(None)),
            running_tracks: Rc::new(Cell::new(RunningTracks::default())),
            waker,
            tx,
        }
    }

    /// The surface's identifier.
    #[must_use]
    pub const fn id(&self) -> SurfaceId {
        self.id
    }

    /// The root layer.
    #[must_use]
    pub const fn root(&self) -> &Layer {
        &self.root
    }

    /// A new detached layer.
    #[must_use]
    pub fn layer(&self) -> Layer {
        Shared::layer(&self.shared)
    }

    /// The surface size in pixels.
    #[must_use]
    pub const fn size(&self) -> (u32, u32) {
        self.size.get()
    }

    /// Resizes the surface.
    ///
    /// # Errors
    /// [`SurfaceError::TooLarge`] when `size` exceeds `max_dimension`, or
    /// [`SurfaceError::Lost`] when the engine was shut down.
    pub fn resize(&self, size: (u32, u32)) -> Result<(), SurfaceError> {
        if size.0 > self.max_dimension || size.1 > self.max_dimension {
            return Err(SurfaceError::TooLarge {
                width: size.0,
                height: size.1,
                max: self.max_dimension,
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.engine
                .with_state_mut(|state| state.resize_surface(self.id, size))
                .ok_or(SurfaceError::Lost)?;
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.tx
                .send(Message::ResizeSurface { id: self.id, size })
                .map_err(|_| SurfaceError::Lost)?;
        }
        self.size.set(size);
        Ok(())
    }

    /// Announces the display's properties (scale and HDR headroom) to the
    /// surface.
    ///
    /// # Errors
    /// [`SurfaceError::Lost`] when the engine was shut down.
    pub fn display(&self, display: Display) -> Result<(), SurfaceError> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.engine
                .with_state_mut(|state| state.set_display(self.id, display))
                .ok_or(SurfaceError::Lost)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.tx
                .send(Message::Display {
                    id: self.id,
                    display,
                })
                .map_err(|_| SurfaceError::Lost)
        }
    }

    /// Announces the surface moved to another display.
    ///
    /// # Errors
    /// [`SurfaceError::Lost`] when the engine was shut down.
    pub fn display_moved(&self) -> Result<(), SurfaceError> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.engine
                .with_state_mut(|state| state.set_display_moved(self.id))
                .ok_or(SurfaceError::Lost)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.tx
                .send(Message::DisplayMoved { id: self.id })
                .map_err(|_| SurfaceError::Lost)
        }
    }

    /// The next frame this surface asked for, published by each
    /// [`Engine::render`](crate::Engine::render).
    #[must_use]
    pub fn next_frame(&self) -> crate::frame::Next {
        self.next_frame.borrow().clone()
    }

    /// The surface's combined refresh-rate vote published by the latest
    /// [`Engine::render`](crate::Engine::render).
    #[must_use]
    pub fn rate_vote(&self) -> Option<crate::FrameRate> {
        self.rate_vote.get()
    }

    /// The animations still running on this surface.
    ///
    /// # Panics
    /// Panics while a transaction on the surface holds its shared state.
    #[must_use]
    pub fn running_tracks(&self) -> RunningTracks {
        self.running_tracks
            .get()
            .union(self.shared.borrow().running_operands())
    }

    /// Announces whether the user can see the surface.
    ///
    /// # Errors
    /// [`SurfaceError::Lost`] when the engine was shut down.
    pub fn visibility(&self, visibility: Visibility) -> Result<(), SurfaceError> {
        if self.waker.visibility() == visibility {
            return Ok(());
        }
        match visibility {
            Visibility::Hidden => {
                self.waker.hide();
                #[cfg(not(target_arch = "wasm32"))]
                {
                    self.engine
                        .with_state_mut(|state| state.set_visibility(self.id, visibility))
                        .ok_or(SurfaceError::Lost)?;
                }
                #[cfg(target_arch = "wasm32")]
                {
                    self.tx
                        .send(Message::Visibility {
                            id: self.id,
                            visibility,
                        })
                        .map_err(|_| SurfaceError::Lost)?;
                }
                self.shared.borrow_mut().flush();
            }
            Visibility::Visible => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    self.engine
                        .with_state_mut(|state| state.set_visibility(self.id, visibility))
                        .ok_or(SurfaceError::Lost)?;
                }
                #[cfg(target_arch = "wasm32")]
                {
                    self.tx
                        .send(Message::Visibility {
                            id: self.id,
                            visibility,
                        })
                        .map_err(|_| SurfaceError::Lost)?;
                }
                self.waker.show();
            }
        }
        Ok(())
    }

    /// Announces that the host is building a frame that ends in
    /// [`Engine::render`](crate::Engine::render).
    #[must_use = "dropping the scope ends the frame; keep it until the frame's render"]
    pub fn begin_frame(&self) -> FrameScope {
        FrameScope::open(&self.waker)
    }

    /// The clear colour, queued into the pending change set.
    pub fn clear_color(&self, color: WorkingColor) {
        self.shared.borrow_mut().set_clear(color);
    }

    /// The space the surface's root canvas stores premultiplied pixels in.
    pub fn storage_space(&self, space: crate::BlendSpace) {
        self.shared.borrow_mut().set_storage_space(space);
    }

    /// Records live content for this surface.
    #[must_use]
    pub fn record(&self, body: impl FnOnce(&mut crate::Recorder)) -> Content {
        let size = self.shared.borrow_mut().layout_size(self.root.id());
        Content::record(&size, body)
    }

    /// Queues a transaction's edits into the surface's change set.
    ///
    /// # Panics
    /// Panics if `body` panics; the transaction is then dropped unapplied.
    pub fn update(&self, body: impl FnOnce(&mut Transaction<'_, B>)) {
        Shared::run_transaction(&self.shared, None, None, body);
    }

    /// Like [`Surface::update`], filling `animation` for every animatable
    /// op that lacks one.
    ///
    /// # Panics
    /// Panics if `body` panics.
    pub fn update_animated(
        &self,
        animation: impl Into<Animation>,
        body: impl FnOnce(&mut Transaction<'_, B>),
    ) {
        Shared::run_transaction(&self.shared, Some(animation.into()), None, body);
    }

    /// Like [`Surface::update_animated`], starting every track at `start`.
    ///
    /// # Panics
    /// Panics if `body` panics.
    pub fn update_animated_at(
        &self,
        animation: impl Into<Animation>,
        start: Instant,
        body: impl FnOnce(&mut Transaction<'_, B>),
    ) {
        Shared::run_transaction(&self.shared, Some(animation.into()), Some(start), body);
    }

    /// The pixels of the surface after the last
    /// [`Engine::render`](crate::Engine::render), waiting synchronously on the
    /// calling thread. For offscreen, benchmark, and test hosts; async UI hosts
    /// use [`Surface::readback_async`].
    ///
    /// # Errors
    /// [`RenderError::NotReadable`] for non-readable surfaces,
    /// [`RenderError::Readback`] / [`RenderError::Timeout`] on failure, or
    /// [`RenderError::Thread`] when the engine was shut down.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn readback(&self) -> Result<Readback, RenderError> {
        if !self.readable {
            return Err(RenderError::NotReadable);
        }
        let pending = self
            .engine
            .with_state_mut(|state| state.renderer.start_readback(self.id))
            .ok_or(RenderError::Thread)??;
        <B::Renderer as Renderer>::finish_readback(pending)
    }

    /// Reads the last rendered pixels without blocking the UI/main thread:
    /// encodes the GPU copy on the main thread and offloads the blocking
    /// `device.poll(Wait)` + buffer mapping + pixel decode onto
    /// `blocking::unblock`.
    ///
    /// # Errors
    /// [`RenderError::NotReadable`], [`RenderError::Readback`],
    /// [`RenderError::Timeout`], or [`RenderError::Thread`].
    #[cfg(not(target_arch = "wasm32"))]
    #[expect(
        clippy::future_not_send,
        reason = "Surface is !Send — readback_async starts on the UI thread and awaits the blocking pool"
    )]
    pub async fn readback_async(&self) -> Result<Readback, RenderError> {
        if !self.readable {
            return Err(RenderError::NotReadable);
        }
        let pending = self
            .engine
            .with_state_mut(|state| state.renderer.start_readback(self.id))
            .ok_or(RenderError::Thread)??;
        blocking::unblock(move || <B::Renderer as Renderer>::finish_readback(pending)).await
    }

    /// Reads the last rendered pixels on wasm32, yielding until browser
    /// mapping completes.
    ///
    /// # Errors
    /// Returns `NotReadable`, a readback error, or `Thread` if the executor stopped.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    pub async fn readback(&self) -> Result<Readback, RenderError> {
        if !self.readable {
            return Err(RenderError::NotReadable);
        }
        let (reply, rx) = crate::local::channel();
        self.tx
            .send(Message::Readback {
                surface: self.id,
                reply,
            })
            .map_err(|_| RenderError::Thread)?;
        rx.recv().await.map_err(|_| RenderError::Thread)?
    }
}

impl<B: Backend> Drop for Surface<B> {
    fn drop(&mut self) {
        self.waker.retire();
        let id = self.id;
        #[cfg(not(target_arch = "wasm32"))]
        self.engine.run_or_defer(move |state| {
            state.destroy_surface(id);
        });
        #[cfg(target_arch = "wasm32")]
        let _ = self.tx.send(Message::DestroySurface { id });
    }
}

impl<B: Backdrop> Surface<B> {
    fn new_backdrop_group(
        &self,
        spec: crate::BackdropSpec,
        op: impl FnOnce(&mut B::Renderer, SurfaceId, crate::BackdropId)
        + crate::RenderTransfer
        + 'static,
    ) -> crate::BackdropGroup {
        let id = self.shared.borrow_mut().allocate_backdrop();
        let surface = self.id;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.engine.with_state_mut(|state| {
                op(&mut state.renderer, surface, id);
            });
            let engine = self.engine.clone();
            crate::BackdropGroup::new(id, spec, move || {
                engine.run_or_defer(move |state| {
                    B::remove_backdrop_group(&mut state.renderer, surface, id);
                });
            })
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = self.tx.send(Message::Resource(Box::new(move |r| {
                op(r, surface, id);
            })));
            let tx = self.tx.clone();
            crate::BackdropGroup::new(id, spec, move || {
                let _ = tx.send(Message::Resource(Box::new(move |r| {
                    B::remove_backdrop_group(r, surface, id);
                })));
            })
        }
    }

    /// Creates a backdrop group on this surface whose members sample the
    /// unfiltered backdrop, captured per `spec`.
    #[must_use]
    pub fn backdrop_group_unfiltered(
        &self,
        spec: impl Into<crate::BackdropSpec>,
    ) -> crate::BackdropGroup {
        let spec = spec.into();
        self.new_backdrop_group(spec, move |r, surface, id| {
            B::add_backdrop_group(r, surface, id, spec);
        })
    }

    /// Creates a backdrop group whose capture runs through `filter` once.
    #[must_use]
    pub fn backdrop_group<K, F>(
        &self,
        filter: F,
        spec: impl Into<crate::BackdropSpec>,
    ) -> crate::BackdropGroup
    where
        K: filtrate_core::kind::Kind,
        F: BackdropChain<K> + crate::RenderTransfer,
        B: BackdropRuns<K, F>,
    {
        let spec = spec.into();
        self.new_backdrop_group(spec, move |r, surface, id| {
            B::add_filtered_backdrop_group(r, surface, id, filter, spec);
        })
    }
}
