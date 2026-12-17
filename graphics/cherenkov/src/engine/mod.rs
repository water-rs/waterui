//! The Cherenkov engine: owns the backend renderer, surfaces, and resource
//! identities directly on the UI/main thread (`!Send`).
//!
//! Blocking and heavy operations (device/pipeline init in [`Engine::new_async`],
//! teardown in [`Drop`], custom shader compilation, GPU readback/timing waits)
//! offload onto the background blocking pool on native targets and await the
//! browser event loop on `wasm32`.

mod state;
mod wake;

pub use wake::{CompletionWaker, FrameScope, SurfaceWaker, SurfaceWakes};

use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use cherenkov_record::{
    BackdropShaderId, ChangeSet, ContentShaderId, ResourceId, RunningTracks, Shared, SurfaceId,
    TextLayoutId,
};

use crate::ShaderId;
use crate::backend::{Backend, Renderer, Visibility};
use crate::capability::{
    DrainedProducer, Effects, Filters, GpuContent, Runs, ShaderPaint, ShaderSource, Uploads,
};
use crate::config::{MemoryUsage, Pressure};
use crate::error::{EngineError, RenderError, ResourceError, SurfaceError, SurfaceRejection};
use crate::frame::{FrameStats, FrameTime, FrameTiming, Next};
use crate::glyph::FontId;
use crate::image::{Format, ImageData, ImageUpload};
use crate::message::{FontData, ProducerId, SurfaceNext};
use crate::paint::ImageId;
use crate::resource::{
    Filter, Font, FontSource, FrameSink, GpuProducer, Image, ImageBudget, ReplaceImage, Shader,
    TextLayoutHandle,
};
use crate::style::FilterId;
use crate::surface::Surface;
use crate::text::{TextLayout, TextLayoutData};

#[cfg(not(target_arch = "wasm32"))]
use crate::message::ExternalEvent;
#[cfg(not(target_arch = "wasm32"))]
use crate::resource::RetireChannel;
#[cfg(not(target_arch = "wasm32"))]
use executor_core::LocalExecutor as _;
#[cfg(not(target_arch = "wasm32"))]
use state::EngineState;

#[cfg(target_arch = "wasm32")]
use crate::local::Sender;
#[cfg(target_arch = "wasm32")]
use crate::message::{Message, RegisterOp, RenderReply};

/// A live surface's engine-side entry: its shared UI-thread queue state
/// (weak — the `Surface` handle owns it), its host waker, and the cells
/// published after each frame.
pub struct SurfaceEntry<B: Backend> {
    /// The shared pending-changes state.
    pub shared: Weak<RefCell<Shared<B>>>,
    /// The surface's host wake-up; the queue reads visibility through it.
    pub waker: Arc<SurfaceWaker>,
    /// The cell `Surface::next_frame` reads.
    pub next_frame: Weak<RefCell<Next>>,
    /// The cell `Surface::rate_vote` reads.
    pub rate_vote: Weak<Cell<Option<crate::FrameRate>>>,
    /// The cell `Surface::running_tracks` reads.
    pub running_tracks: Weak<Cell<RunningTracks>>,
}

/// The engine's live surfaces, by their shared UI-thread state.
type Surfaces<B> = Vec<SurfaceEntry<B>>;

/// Deferred main-thread state op queued if a handle drops re-entrantly while
/// `EngineCore::state` is already mutably borrowed.
#[cfg(not(target_arch = "wasm32"))]
type DeferredOp<B> = Box<dyn FnOnce(&mut EngineState<B>)>;

/// Main-thread shared core owned by `Engine<B>` and weakly referenced by
/// `Surface<B>`, `EngineQueue<B>`, and resource drop closures on native targets.
#[cfg(not(target_arch = "wasm32"))]
pub struct EngineCore<B: Backend> {
    state: RefCell<Option<EngineState<B>>>,
    deferred: RefCell<Vec<DeferredOp<B>>>,
    local_executor: RefCell<Option<Rc<executor_core::AnyLocalExecutor>>>,
    idle_timer: RefCell<Option<executor_core::AnyLocalExecutorTask<()>>>,
    retire_task: RefCell<Option<executor_core::AnyLocalExecutorTask<()>>>,
    retire_notify_rx: RefCell<Option<async_channel::Receiver<()>>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl<B: Backend> EngineCore<B> {
    fn new(state: EngineState<B>, retire_notify_rx: async_channel::Receiver<()>) -> Rc<Self> {
        Rc::new(Self {
            state: RefCell::new(Some(state)),
            deferred: RefCell::new(Vec::new()),
            local_executor: RefCell::new(None),
            idle_timer: RefCell::new(None),
            retire_task: RefCell::new(None),
            retire_notify_rx: RefCell::new(Some(retire_notify_rx)),
        })
    }

    pub(crate) fn with_state_mut<R>(&self, f: impl FnOnce(&mut EngineState<B>) -> R) -> Option<R> {
        let mut guard = self.state.borrow_mut();
        let state = guard.as_mut()?;
        let out = f(state);
        self.flush_deferred_locked(state);
        Some(out)
    }

    /// Runs `op` inline if `state` is not currently borrowed, or defers it to
    /// run before the outer borrow releases — preventing any re-entrant
    /// `RefCell` panic if a handle drops inside a renderer callback.
    pub(crate) fn run_or_defer(&self, op: impl FnOnce(&mut EngineState<B>) + 'static) {
        if let Ok(mut guard) = self.state.try_borrow_mut() {
            if let Some(state) = guard.as_mut() {
                op(state);
                self.flush_deferred_locked(state);
            }
        } else {
            self.deferred.borrow_mut().push(Box::new(op));
        }
    }

    fn flush_deferred_locked(&self, state: &mut EngineState<B>) {
        loop {
            let pending = std::mem::take(&mut *self.deferred.borrow_mut());
            if pending.is_empty() {
                break;
            }
            for op in pending {
                op(state);
            }
        }
        state.drain_retire();
    }

    /// Arms or cancels the local-executor timer for the renderer's
    /// `idle_release_deadline`, matching `wasm32`'s `arm_idle_release`.
    fn arm_idle_release(core: &Rc<Self>) {
        let executor = core.local_executor.borrow().clone();
        let Some(executor) = executor else {
            return;
        };
        let deadline = core
            .state
            .borrow()
            .as_ref()
            .and_then(|state| state.renderer.idle_release_deadline());
        let task = deadline.map(|deadline| {
            let weak = Rc::downgrade(core);
            executor.spawn_local(async move {
                let delay = deadline.saturating_duration_since(crate::Instant::now());
                if !delay.is_zero() {
                    async_io::Timer::after(delay).await;
                }
                let Some(core) = weak.upgrade() else {
                    return;
                };
                core.with_state_mut(|state| {
                    state::release_idle_due(&mut state.renderer);
                });
                Self::arm_idle_release(&core);
            })
        });
        *core.idle_timer.borrow_mut() = task;
    }

    fn take_for_shutdown(&self) -> Option<EngineState<B>> {
        self.idle_timer.borrow_mut().take();
        self.retire_task.borrow_mut().take();
        self.retire_notify_rx.borrow_mut().take();
        self.deferred.borrow_mut().clear();
        self.state.borrow_mut().take()
    }
}

/// Weak handle to the native main-thread `EngineCore`, held by `Surface`,
/// `EngineQueue`, and resource handles so they never extend the engine's
/// lifetime past `Engine::drop` or `Engine::shutdown_and_join`.
#[cfg(not(target_arch = "wasm32"))]
pub struct EngineHandle<B: Backend>(Weak<EngineCore<B>>);

#[cfg(not(target_arch = "wasm32"))]
impl<B: Backend> Clone for EngineHandle<B> {
    fn clone(&self) -> Self {
        Self(Weak::clone(&self.0))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<B: Backend> std::fmt::Debug for EngineHandle<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineHandle").finish_non_exhaustive()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<B: Backend> EngineHandle<B> {
    pub(crate) fn with_state_mut<R>(&self, f: impl FnOnce(&mut EngineState<B>) -> R) -> Option<R> {
        let core = self.0.upgrade()?;
        core.with_state_mut(f)
    }

    pub(crate) fn run_or_defer(&self, op: impl FnOnce(&mut EngineState<B>) + 'static) {
        if let Some(core) = self.0.upgrade() {
            core.run_or_defer(op);
        }
    }
}

/// Whether the engine has a surface and every one is hidden: a render
/// would have nothing it may draw.
fn all_hidden<B: Backend>(surfaces: &Surfaces<B>) -> bool {
    let mut live = surfaces
        .iter()
        .filter(|entry| entry.shared.strong_count() > 0)
        .peekable();
    live.peek().is_some() && live.all(|entry| entry.waker.visibility() == Visibility::Hidden)
}

/// Drains every visible surface's queued changes, sampled at `time`, into
/// `commits`, and forgets dropped surfaces.
fn drain_visible<B: Backend>(
    surfaces: &mut Surfaces<B>,
    time: FrameTime,
    commits: &mut Vec<(SurfaceId, ChangeSet<B>)>,
) {
    surfaces.retain(|entry| {
        let Some(shared) = entry.shared.upgrade() else {
            return false;
        };
        if entry.waker.visibility() == Visibility::Visible {
            entry.waker.arm();
            let mut shared_mut = shared.borrow_mut();
            if let Some(changes) = shared_mut.take_changes(time.instant()) {
                commits.push((shared_mut.id, changes));
            }
        }
        true
    });
}

fn rendered(next: Next, rejected: Vec<SurfaceRejection>) -> Result<Next, RenderError> {
    if rejected.is_empty() {
        Ok(next)
    } else {
        Err(RenderError::Rejected {
            surfaces: rejected,
            next,
        })
    }
}

fn publish_next<B: Backend>(
    surfaces: &Surfaces<B>,
    frame_next: &rustc_hash::FxHashMap<SurfaceId, SurfaceNext>,
) {
    for entry in surfaces {
        let (Some(shared), Some(next_frame), Some(rate_vote), Some(running_tracks)) = (
            entry.shared.upgrade(),
            entry.next_frame.upgrade(),
            entry.rate_vote.upgrade(),
            entry.running_tracks.upgrade(),
        ) else {
            continue;
        };
        let published = frame_next.get(&shared.borrow().id);
        next_frame.replace(published.map_or(Next::Idle, |published| published.next.clone()));
        rate_vote.set(published.and_then(|published| published.rate_vote));
        running_tracks
            .set(published.map_or_else(RunningTracks::default, |published| published.tracks));
    }
}

/// The engine: owns the backend renderer, surfaces, and every resource's
/// identity directly on the UI/main thread. `!Send`.
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<cherenkov::Engine<cherenkov::testing::Null>>();
/// ```
pub struct Engine<B: Backend> {
    #[cfg(not(target_arch = "wasm32"))]
    core: Rc<EngineCore<B>>,
    #[cfg(not(target_arch = "wasm32"))]
    external_tx: crossbeam_channel::Sender<ExternalEvent<B>>,
    #[cfg(not(target_arch = "wasm32"))]
    retire: RetireChannel<B>,
    #[cfg(target_arch = "wasm32")]
    tx: Sender<Message<B>>,
    #[cfg(target_arch = "wasm32")]
    post: Rc<dyn Fn(Message<B>)>,
    info: B::Info,
    images: Rc<ImageBudget>,
    stats: RefCell<FrameStats>,
    commits: RefCell<Vec<(SurfaceId, ChangeSet<B>)>>,
    surfaces: RefCell<Surfaces<B>>,
    next_surface: Cell<u64>,
    next_font: Cell<u64>,
    next_text: Cell<u64>,
    next_image: Cell<u64>,
    next_shader: Cell<u64>,
    next_filter: Cell<u64>,
    next_backdrop_shader: Cell<u64>,
    next_content_shader: Cell<u64>,
    next_producer: Cell<u64>,
    replace_image: ReplaceImage,
    _not_send: PhantomData<Rc<()>>,
}

impl<B: Backend> std::fmt::Debug for Engine<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine").finish_non_exhaustive()
    }
}

#[cfg(target_arch = "wasm32")]
type Registration = core::mem::DropGuard<Box<dyn FnOnce()>, fn(Box<dyn FnOnce()>)>;

impl<B: Backend> Engine<B> {
    /// Initializes the backend synchronously on the calling thread — for CLI,
    /// test, benchmark, and offscreen hosts. Windowed UI hosts that must not
    /// block on device/pipeline setup use [`Engine::new_async`].
    ///
    /// # Errors
    /// [`EngineError`] when the backend fails to initialize.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(config: B::Config) -> Result<Self, EngineError> {
        let (prepared, info) = B::init(config)?;
        Ok(Self::from_prepared(prepared, info))
    }

    /// Runs `B::init(config)` on the background blocking pool (`blocking::unblock`)
    /// so device creation, closed pipeline precompilation, and pipeline cache disk
    /// I/O never block the UI/main thread, then adopts the initialized renderer on
    /// the UI/main thread.
    ///
    /// # Errors
    /// [`EngineError`] when the backend fails to initialize.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn new_async(config: B::Config) -> Result<Self, EngineError> {
        let (prepared, info) = blocking::unblock(move || B::init(config)).await?;
        Ok(Self::from_prepared(prepared, info))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn from_prepared(prepared: B::Prepared, info: B::Info) -> Self {
        let renderer = B::adopt(prepared);
        let image_limits = renderer.image_limits();
        let (external_tx, external_rx) = crossbeam_channel::unbounded();
        let (retire_tx, retire_rx) = crossbeam_channel::unbounded();
        let (retire_notify_tx, retire_notify_rx) = async_channel::bounded(1);
        let state = EngineState::new(renderer, external_rx, retire_rx);
        let core = EngineCore::new(state, retire_notify_rx);
        let handle = EngineHandle(Rc::downgrade(&core));
        let replace_image = {
            let handle = handle;
            Rc::new(move |id: ImageId, image: ImageUpload| {
                let wakes = handle
                    .with_state_mut(|state| state.replace_image(id, image))
                    .ok_or(ResourceError::Lost)?;
                for waker in wakes {
                    waker.wake();
                }
                Ok(())
            }) as ReplaceImage
        };
        Self {
            core,
            external_tx,
            retire: RetireChannel {
                tx: retire_tx,
                notify: retire_notify_tx,
            },
            info,
            images: ImageBudget::new(image_limits),
            stats: RefCell::new(FrameStats::default()),
            commits: RefCell::new(Vec::new()),
            surfaces: RefCell::new(Vec::new()),
            next_surface: Cell::new(0),
            next_font: Cell::new(1),
            next_text: Cell::new(1),
            next_image: Cell::new(1),
            next_shader: Cell::new(1),
            next_filter: Cell::new(1),
            next_backdrop_shader: Cell::new(1),
            next_content_shader: Cell::new(1),
            next_producer: Cell::new(1),
            replace_image,
            _not_send: PhantomData,
        }
    }

    /// Initializes the backend and its serial executor on the current JS thread.
    ///
    /// # Errors
    /// [`EngineError`] when the backend fails to initialize.
    #[cfg(target_arch = "wasm32")]
    pub async fn new(config: B::Config) -> Result<Self, EngineError> {
        let (tx, info, image_limits) = state::local::<B>(config).await?;
        let post_tx = tx.clone();
        let replace_image = {
            let tx = tx.clone();
            Rc::new(move |id: ImageId, image: ImageUpload| {
                tx.send(Message::ReplaceImage { id, image })
                    .map_err(|_| ResourceError::Lost)
            }) as ReplaceImage
        };
        Ok(Self {
            tx,
            post: Rc::new(move |message| {
                let _ = post_tx.send(message);
            }),
            info,
            images: ImageBudget::new(image_limits),
            stats: RefCell::new(FrameStats::default()),
            commits: RefCell::new(Vec::new()),
            surfaces: RefCell::new(Vec::new()),
            next_surface: Cell::new(0),
            next_font: Cell::new(1),
            next_text: Cell::new(1),
            next_image: Cell::new(1),
            next_shader: Cell::new(1),
            next_filter: Cell::new(1),
            next_backdrop_shader: Cell::new(1),
            next_content_shader: Cell::new(1),
            next_producer: Cell::new(1),
            replace_image,
            _not_send: PhantomData,
        })
    }

    /// Hooks the engine's idle-release timer (`Renderer::idle_release_deadline`)
    /// and off-thread `GpuProducer` retirement wakeup (`#1691`) into the host's
    /// main-thread local executor.
    ///
    /// Windowed UI hosts call this after constructing the engine so an idle
    /// engine still releases transient scratch at its deadline and flushes
    /// off-thread native producer releases without waiting for another render.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn attach_local_executor(&self, executor: impl executor_core::LocalExecutor + 'static) {
        let executor = Rc::new(executor_core::AnyLocalExecutor::new(executor));
        *self.core.local_executor.borrow_mut() = Some(Rc::clone(&executor));
        if let Some(rx) = self.core.retire_notify_rx.borrow_mut().take() {
            let weak = Rc::downgrade(&self.core);
            let task = executor.spawn_local(async move {
                while rx.recv().await.is_ok() {
                    let Some(core) = weak.upgrade() else {
                        break;
                    };
                    core.with_state_mut(|state| {
                        state.drain_retire();
                    });
                }
            });
            *self.core.retire_task.borrow_mut() = Some(task);
        }
        EngineCore::arm_idle_release(&self.core);
    }

    /// Shuts the engine down and releases backend resources synchronously on
    /// the calling thread.
    ///
    /// Dropping an [`Engine`] in production offloads renderer teardown onto
    /// `blocking::unblock` so windowed UI teardown never blocks (#3753).
    /// Offscreen, test, and benchmark hosts whose teardown runs right before
    /// process exit call this so backend resources finish releasing before
    /// `atexit` and graphics-driver destructors run. Calling this more than
    /// once is a no-op.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn shutdown_and_join(&self) {
        if let Some(state) = self.core.take_for_shutdown() {
            drop(state.into_teardown());
        }
    }

    /// Shuts the engine down synchronously. Test-only: once this returns,
    /// backend resources are dropped and every surface of this engine reports
    /// [`SurfaceError::Lost`] deterministically.
    #[cfg(all(not(target_arch = "wasm32"), feature = "testing"))]
    pub fn shutdown_and_join_for_testing(self) {
        self.shutdown_and_join();
    }

    /// Blocks until every currently in-flight background custom-shader
    /// compilation completes and installs the compiled pipelines.
    ///
    /// Synchronous offscreen, test, and benchmark hosts call this after
    /// registering custom shaders when they want frame 1 to render with those
    /// shaders without looping on [`FrameStats::shaders_pending`]. Windowed UI
    /// hosts must never call this on the main thread.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn wait_pending_shaders(&self) {
        self.core.with_state_mut(|state| {
            state.wait_pending_resources();
        });
    }

    /// No-op on `wasm32`: shader registration awaits compilation on the local
    /// executor ahead of rendering.
    #[cfg(target_arch = "wasm32")]
    pub const fn wait_pending_shaders(&self) {}

    /// The backend's provenance (`B::Info`).
    #[must_use]
    pub const fn info(&self) -> &B::Info {
        &self.info
    }

    /// The images the backend admits: the largest image in each dimension and
    /// the image budget. Read once off the live renderer at creation.
    #[must_use]
    pub fn image_limits(&self) -> crate::ImageLimits {
        self.images.limits()
    }

    /// Statistics of the last rendered frame.
    #[must_use]
    pub fn stats(&self) -> FrameStats {
        self.stats.borrow().clone()
    }

    /// Returns all GPU timings accumulated since the previous call, oldest
    /// first, waiting synchronously for frames still on the GPU. Belongs to
    /// offscreen/bench/test tooling; async UI hosts use
    /// [`Engine::finish_timings_async`].
    ///
    /// # Errors
    /// [`RenderError::Timeout`], [`RenderError::Readback`], or
    /// [`RenderError::Thread`] if the engine was shut down.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn finish_timings(&self) -> Result<Vec<FrameTiming>, RenderError> {
        let draw_wait = self
            .core
            .with_state_mut(|state| state.renderer.begin_finish_timings_draws())
            .ok_or(RenderError::Thread)?;
        if let Some(wait) = draw_wait {
            wait()?;
        }
        let resolve_wait = self
            .core
            .with_state_mut(|state| state.renderer.finish_timings_draws_done())
            .ok_or(RenderError::Thread)??;
        if let Some(wait) = resolve_wait {
            wait()?;
        }
        self.core
            .with_state_mut(|state| state.renderer.collect_timings())
            .ok_or(RenderError::Thread)?
    }

    /// Awaits all accumulated GPU timings without blocking the UI/main thread
    /// by offloading blocking `device.poll(Wait)` calls onto `blocking::unblock`.
    ///
    /// # Errors
    /// [`RenderError::Timeout`], [`RenderError::Readback`], or
    /// [`RenderError::Thread`] if the engine was shut down.
    #[cfg(not(target_arch = "wasm32"))]
    #[expect(
        clippy::future_not_send,
        reason = "the engine is !Send — its futures run on the UI thread that owns it"
    )]
    pub async fn finish_timings_async(&self) -> Result<Vec<FrameTiming>, RenderError> {
        let draw_wait = self
            .core
            .with_state_mut(|state| state.renderer.begin_finish_timings_draws())
            .ok_or(RenderError::Thread)?;
        if let Some(wait) = draw_wait {
            blocking::unblock(wait).await?;
        }
        let resolve_wait = self
            .core
            .with_state_mut(|state| state.renderer.finish_timings_draws_done())
            .ok_or(RenderError::Thread)??;
        if let Some(wait) = resolve_wait {
            blocking::unblock(wait).await?;
        }
        self.core
            .with_state_mut(|state| state.renderer.collect_timings())
            .ok_or(RenderError::Thread)?
    }

    /// Awaits all accumulated GPU timings without blocking JavaScript.
    ///
    /// # Errors
    /// [`RenderError::Timeout`], [`RenderError::Readback`], or
    /// [`RenderError::Thread`] when the executor is gone.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    pub async fn finish_timings(&self) -> Result<Vec<FrameTiming>, RenderError> {
        let (reply, rx) = crate::local::channel();
        self.tx
            .send(Message::FinishTimings { reply })
            .map_err(|_| RenderError::Thread)?;
        rx.recv().await.map_err(|_| RenderError::Thread)?
    }

    /// The engine's current memory usage.
    ///
    /// # Errors
    /// [`RenderError::Thread`] when the engine was shut down.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn memory(&self) -> Result<MemoryUsage, RenderError> {
        self.core
            .with_state_mut(|state| {
                state.drain_maintenance();
                state.renderer.memory()
            })
            .ok_or(RenderError::Thread)
    }

    /// The engine's current memory usage.
    ///
    /// # Errors
    /// [`RenderError::Thread`] when the executor is gone.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    pub async fn memory(&self) -> Result<MemoryUsage, RenderError> {
        let (reply, rx) = crate::local::channel();
        if self.tx.send(Message::Memory { reply }).is_err() {
            return Err(RenderError::Thread);
        }
        rx.recv()
            .await
            .map_or_else(|_| Err(RenderError::Thread), |reply| Ok(reply.usage))
    }

    /// Reports system memory pressure. `Critical` drops every cache.
    pub fn trim(&self, pressure: Pressure) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.core.with_state_mut(|state| {
                state.drain_maintenance();
                state.renderer.trim(pressure);
            });
            EngineCore::arm_idle_release(&self.core);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = self.tx.send(Message::Trim(pressure));
    }

    fn alloc(cell: &Cell<u64>) -> u64 {
        let id = cell.get();
        cell.set(id + 1);
        id
    }

    /// Registers a font. The data is validated here so registration cannot fail
    /// later.
    ///
    /// # Errors
    /// [`ResourceError::Font`], [`ResourceError::Unsupported`], or
    /// [`ResourceError::Lost`].
    pub fn font(&self, source: FontSource) -> Result<Font, ResourceError> {
        if source.data.is_empty() {
            return Err(ResourceError::Font("empty font data".into()));
        }
        let font = <B::Renderer as Renderer>::prepare_font(FontData {
            data: source.data,
            index: source.index,
        })?;
        let id = FontId::new(Self::alloc(&self.next_font));
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.core
                .with_state_mut(|state| state.renderer.add_font(id, font))
                .ok_or(ResourceError::Lost)?;
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.tx
                .send(Message::Resource(Box::new(move |r: &mut B::Renderer| {
                    r.add_font(id, font);
                })))
                .map_err(|_| ResourceError::Lost)?;
        }
        Ok(Font::new(
            id,
            self.on_release(ResourceId::Font(id), move |r| r.remove_font(id)),
        ))
    }

    /// Registers a laid-out text.
    ///
    /// # Errors
    /// [`ResourceError::Lost`] when the engine is shut down.
    pub fn text_layout(&self, layout: TextLayout) -> Result<TextLayoutHandle, ResourceError> {
        let (commands, default, fonts) = layout.into_parts();
        let data = TextLayoutData::new(commands, default, &fonts);
        let id = TextLayoutId::new(Self::alloc(&self.next_text));
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.core
                .with_state_mut(|state| state.renderer.add_text_layout(id, data))
                .ok_or(ResourceError::Lost)?;
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.tx
                .send(Message::Resource(Box::new(move |r: &mut B::Renderer| {
                    r.add_text_layout(id, data);
                })))
                .map_err(|_| ResourceError::Lost)?;
        }
        Ok(TextLayoutHandle::new(
            id,
            fonts,
            self.on_release(ResourceId::TextLayout(id), move |r| {
                r.remove_text_layout(id);
            }),
        ))
    }

    /// Registers an image. [`Image::replace`] later swaps its pixels behind the
    /// same id.
    ///
    /// # Errors
    /// [`ResourceError::TooLarge`], [`ResourceError::OverBudget`], or
    /// [`ResourceError::Lost`].
    pub fn image<F: Format>(&self, image: ImageData<F>) -> Result<Image<F>, ResourceError>
    where
        B: Uploads<F>,
    {
        let bytes = self.images.admit::<F>(image.width(), image.height(), 0)?;
        let id = ImageId::new(Self::alloc(&self.next_image));
        let upload = image.into_upload();
        let resource = ResourceId::Image(id);
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.core
                .with_state_mut(|state| {
                    let result = state.renderer.add_image(id, upload);
                    state.resources.register(resource, result);
                })
                .ok_or(ResourceError::Lost)?;
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.register(
                resource,
                Box::new(move |r: &mut B::Renderer| Box::pin(r.add_image(id, upload))),
            )?;
        }
        self.images.settle(0, bytes);
        Ok(Image::new(
            id,
            Rc::clone(&self.replace_image),
            Rc::clone(&self.images),
            bytes,
            self.on_release(resource, move |r| r.remove_image(id)),
        ))
    }

    /// Creates a surface over `target` directly on the UI/main thread.
    ///
    /// # Errors
    /// [`SurfaceError`] when the backend cannot draw the target, or
    /// [`SurfaceError::Lost`] when the engine was shut down.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn surface(
        &self,
        target: impl Into<B::Target>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Surface<B>, SurfaceError> {
        let id = SurfaceId::new(Self::alloc(&self.next_surface));
        let waker = Arc::new(SurfaceWaker::new(wake));
        let info = self
            .core
            .with_state_mut(|state| {
                state.drain_maintenance();
                state.create_surface(id, target.into(), Arc::clone(&waker))
            })
            .ok_or(SurfaceError::Lost)??;
        let surface = Surface::new(id, info, EngineHandle(Rc::downgrade(&self.core)), waker);
        self.surfaces.borrow_mut().push(SurfaceEntry {
            shared: Rc::downgrade(&surface.shared),
            waker: Arc::clone(&surface.waker),
            next_frame: Rc::downgrade(&surface.next_frame),
            rate_vote: Rc::downgrade(&surface.rate_vote),
            running_tracks: Rc::downgrade(&surface.running_tracks),
        });
        Ok(surface)
    }

    /// Creates a surface over `target` on the owning JS thread.
    ///
    /// # Errors
    /// [`SurfaceError`] when the backend cannot draw the target, or
    /// [`SurfaceError::Lost`] when the executor is gone.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    pub async fn surface(
        &self,
        target: impl Into<B::Target>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Surface<B>, SurfaceError> {
        let id = SurfaceId::new(Self::alloc(&self.next_surface));
        let waker = Arc::new(SurfaceWaker::new(wake));
        let (reply, rx) = crate::local::channel();
        let tx = self.tx.clone();
        let release: Box<dyn FnOnce()> = Box::new(move || {
            let _ = tx.send(Message::DestroySurface { id });
        });
        let registration: Registration =
            core::mem::DropGuard::new(release, (|release| release()) as fn(Box<dyn FnOnce()>));
        self.tx
            .send(Message::CreateSurface {
                id,
                target: target.into(),
                waker: Arc::clone(&waker),
                reply,
            })
            .map_err(|_| SurfaceError::Lost)?;
        match rx.recv().await {
            Ok(Ok(info)) => {
                let _ = core::mem::DropGuard::dismiss(registration);
                let surface = Surface::new(id, info, self.tx.clone(), waker);
                self.surfaces.borrow_mut().push(SurfaceEntry {
                    shared: Rc::downgrade(&surface.shared),
                    waker: Arc::clone(&surface.waker),
                    next_frame: Rc::downgrade(&surface.next_frame),
                    rate_vote: Rc::downgrade(&surface.rate_vote),
                    running_tracks: Rc::downgrade(&surface.running_tracks),
                });
                Ok(surface)
            }
            Ok(Err(error)) => {
                let _ = core::mem::DropGuard::dismiss(registration);
                Err(error)
            }
            Err(_) => Err(SurfaceError::Lost),
        }
    }

    /// Sets or clears the band of host window `window` on `surface`.
    ///
    /// # Errors
    /// [`SurfaceError::Lost`] when the engine was shut down.
    pub fn set_band(
        &self,
        surface: &Surface<B>,
        window: u64,
        target: Option<impl Into<B::Target>>,
    ) -> Result<(), SurfaceError> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.core
                .with_state_mut(|state| {
                    state
                        .renderer
                        .set_band(surface.id(), window, target.map(Into::into));
                })
                .ok_or(SurfaceError::Lost)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.tx
                .send(Message::SetBand {
                    id: surface.id(),
                    window,
                    target: target.map(Into::into),
                })
                .map_err(|_| SurfaceError::Lost)
        }
    }

    /// The number of surfaces still alive, for leak testing.
    #[doc(hidden)]
    pub fn live_surfaces(&self) -> usize {
        let mut surfaces = self.surfaces.borrow_mut();
        surfaces.retain(|entry| entry.shared.strong_count() > 0);
        surfaces.len()
    }

    /// Drains off-thread external events, checks idle releases, applies queued
    /// visible surface change sets, samples animations at `time`, and renders
    /// every dirty visible surface directly on the UI/main thread.
    ///
    /// # Errors
    /// [`RenderError::Hidden`] when every surface is hidden,
    /// [`RenderError::Rejected`] when some surfaces draw a rejected resource,
    /// [`RenderError::Thread`] when the engine was shut down, or any backend
    /// [`RenderError`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn render(&self, time: FrameTime) -> Result<Next, RenderError> {
        if all_hidden(&self.surfaces.borrow()) {
            return Err(RenderError::Hidden);
        }
        let mut commits = std::mem::take(&mut *self.commits.borrow_mut());
        commits.clear();
        drain_visible(&mut self.surfaces.borrow_mut(), time, &mut commits);
        let outcome = self
            .core
            .with_state_mut(|state| state::render_frame(state, time, &mut commits))
            .unwrap_or(Err(RenderError::Thread));
        self.recycle_commits(&mut commits);
        commits.clear();
        *self.commits.borrow_mut() = commits;
        EngineCore::arm_idle_release(&self.core);
        let frame = outcome?;
        publish_next(&self.surfaces.borrow(), &frame.surface_next);
        *self.stats.borrow_mut() = frame.stats;
        rendered(frame.next, frame.rejected)
    }

    /// Applies queued commits, samples animations and renders every dirty
    /// visible surface on this JS thread.
    ///
    /// # Errors
    /// As on native targets.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    pub async fn render(&self, time: FrameTime) -> Result<Next, RenderError> {
        if all_hidden(&self.surfaces.borrow()) {
            return Err(RenderError::Hidden);
        }
        let mut commits = std::mem::take(&mut *self.commits.borrow_mut());
        commits.clear();
        drain_visible(&mut self.surfaces.borrow_mut(), time, &mut commits);
        let (reply, rx) = crate::local::channel::<RenderReply<B>>();
        self.tx
            .send(Message::Render {
                time,
                commits,
                reply,
            })
            .map_err(|_| RenderError::Thread)?;
        let mut reply = rx.recv().await.map_err(|_| RenderError::Thread)?;
        self.recycle_commits(&mut reply.commits);
        reply.commits.clear();
        *self.commits.borrow_mut() = reply.commits;
        let frame = reply.result?;
        publish_next(&self.surfaces.borrow(), &frame.surface_next);
        *self.stats.borrow_mut() = frame.stats;
        rendered(frame.next, frame.rejected)
    }

    #[cfg(target_arch = "wasm32")]
    fn register(&self, resource: ResourceId, op: RegisterOp<B>) -> Result<(), ResourceError> {
        self.tx
            .send(Message::Register { resource, op })
            .map_err(|_| ResourceError::Lost)
    }

    fn recycle_commits(&self, commits: &mut [(SurfaceId, ChangeSet<B>)]) {
        let surfaces = self.surfaces.borrow();
        for (id, changes) in commits {
            let Some(shared) = surfaces
                .iter()
                .filter_map(|entry| entry.shared.upgrade())
                .find(|shared| shared.borrow().id == *id)
            else {
                continue;
            };
            shared
                .borrow_mut()
                .recycle(std::mem::take(&mut changes.ops), &mut changes.recycled);
        }
    }

    fn on_drop(
        &self,
        op: impl FnOnce(&mut B::Renderer) + crate::RenderTransfer + 'static,
    ) -> impl FnOnce() + 'static {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let handle = EngineHandle(Rc::downgrade(&self.core));
            move || {
                handle.run_or_defer(move |state| op(&mut state.renderer));
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let post = Rc::clone(&self.post);
            move || post(Message::Resource(Box::new(op)))
        }
    }

    fn on_release(
        &self,
        resource: ResourceId,
        remove: impl FnOnce(&mut B::Renderer) + crate::RenderTransfer + 'static,
    ) -> impl FnOnce() + 'static {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let handle = EngineHandle(Rc::downgrade(&self.core));
            move || {
                handle.run_or_defer(move |state| {
                    state.resources.release(
                        &mut state.renderer,
                        &state.surfaces,
                        resource,
                        Box::new(remove),
                    );
                });
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let post = Rc::clone(&self.post);
            move || {
                post(Message::Release {
                    resource,
                    op: Box::new(remove),
                });
            }
        }
    }
}

impl<B: ShaderPaint> Engine<B> {
    /// Registers a WGSL shader. The source is validated synchronously on the
    /// UI/main thread; GPU pipeline compilation runs off-thread on the
    /// blocking pool and wakes affected surfaces when ready.
    ///
    /// # Errors
    /// [`ResourceError::Shader`] when the source fails validation,
    /// [`ResourceError::Lost`] when the engine was shut down.
    pub fn shader(&self, source: ShaderSource) -> Result<Shader, ResourceError> {
        B::validate_shader(&source)?;
        let id = ShaderId::new(Self::alloc(&self.next_shader));
        let resource = ResourceId::Shader(id);
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.core
                .with_state_mut(|state| {
                    let result = B::add_shader(&mut state.renderer, id, source);
                    state.resources.register(resource, result);
                })
                .ok_or(ResourceError::Lost)?;
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.register(
                resource,
                Box::new(move |r: &mut B::Renderer| Box::pin(B::add_shader(r, id, source))),
            )?;
        }
        Ok(Shader::new(
            id,
            self.on_release(resource, move |r| B::remove_shader(r, id)),
        ))
    }
}

impl<B: crate::BackdropShaders> Engine<B> {
    /// Registers a backdrop effect shader. The source is validated
    /// synchronously on the UI/main thread; GPU pipeline compilation runs
    /// off-thread on the blocking pool and wakes affected surfaces when ready.
    ///
    /// # Errors
    /// [`ResourceError::Shader`] when the source fails validation or its
    /// `reach` is not finite and non-negative; [`ResourceError::Lost`] when
    /// the engine was shut down.
    pub fn backdrop_shader(
        &self,
        source: crate::BackdropShaderSource,
    ) -> Result<crate::BackdropShader, ResourceError> {
        if !(source.reach.is_finite() && source.reach >= 0.0) {
            return Err(ResourceError::Shader(
                "backdrop shader reach must be a finite non-negative number".into(),
            ));
        }
        B::validate_backdrop_shader(&source)?;
        let id = BackdropShaderId::new(Self::alloc(&self.next_backdrop_shader));
        let reach = source.reach;
        let resource = ResourceId::BackdropShader(id);
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.core
                .with_state_mut(|state| {
                    let result = B::add_backdrop_shader(&mut state.renderer, id, source);
                    state.resources.register(resource, result);
                })
                .ok_or(ResourceError::Lost)?;
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.register(
                resource,
                Box::new(move |r: &mut B::Renderer| {
                    Box::pin(B::add_backdrop_shader(r, id, source))
                }),
            )?;
        }
        Ok(crate::BackdropShader::new(
            id,
            reach,
            self.on_release(resource, move |r| B::remove_backdrop_shader(r, id)),
        ))
    }
}

impl<B: crate::ContentShaders> Engine<B> {
    /// Registers a content effect shader. The source is validated
    /// synchronously on the UI/main thread; GPU pipeline compilation runs
    /// off-thread on the blocking pool and wakes affected surfaces when ready.
    ///
    /// # Errors
    /// [`ResourceError::Shader`] when the source fails validation or its
    /// `reach` is not finite and non-negative; [`ResourceError::Lost`] when
    /// the engine was shut down.
    pub fn content_shader(
        &self,
        source: crate::ContentShaderSource,
    ) -> Result<crate::ContentShader, ResourceError> {
        if !(source.reach.is_finite() && source.reach >= 0.0) {
            return Err(ResourceError::Shader(
                "content shader reach must be a finite non-negative number".into(),
            ));
        }
        B::validate_content_shader(&source)?;
        let id = ContentShaderId::new(Self::alloc(&self.next_content_shader));
        let reach = source.reach;
        let resource = ResourceId::ContentShader(id);
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.core
                .with_state_mut(|state| {
                    let result = B::add_content_shader(&mut state.renderer, id, source);
                    state.resources.register(resource, result);
                })
                .ok_or(ResourceError::Lost)?;
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.register(
                resource,
                Box::new(move |r: &mut B::Renderer| Box::pin(B::add_content_shader(r, id, source))),
            )?;
        }
        Ok(crate::ContentShader::new(
            id,
            reach,
            self.on_release(resource, move |r| B::remove_content_shader(r, id)),
        ))
    }
}

impl<B: Filters> Engine<B> {
    /// Registers a [`filtrate_core::Filter`].
    #[must_use]
    pub fn filter<F: filtrate_core::Filter + crate::RenderTransfer>(&self, filter: F) -> Filter
    where
        B: Runs<F>,
    {
        let id = FilterId::new(Self::alloc(&self.next_filter))
            .with_coordinate_remap(F::COORDINATE_REMAP);
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.core.with_state_mut(|state| {
                B::add_filter(&mut state.renderer, id, filter);
            });
        }
        #[cfg(target_arch = "wasm32")]
        {
            (self.post)(Message::Resource(Box::new(move |r: &mut B::Renderer| {
                B::add_filter(r, id, filter);
            })));
        }
        Filter::new(id, self.on_drop(move |r| B::remove_filter(r, id)))
    }

    /// Registers a custom effect.
    #[must_use]
    pub fn effect(&self, effect: impl Into<B::Effect>) -> Filter
    where
        B: Effects,
    {
        let id = FilterId::new(Self::alloc(&self.next_filter));
        let effect = effect.into();
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.core.with_state_mut(|state| {
                B::add_effect(&mut state.renderer, id, effect);
            });
        }
        #[cfg(target_arch = "wasm32")]
        {
            (self.post)(Message::Resource(Box::new(move |r: &mut B::Renderer| {
                B::add_effect(r, id, effect);
            })));
        }
        Filter::new(id, self.on_drop(move |r| B::remove_filter(r, id)))
    }
}

impl<B: GpuContent> Engine<B> {
    /// Registers a GPU producer the engine's surfaces bind with
    /// [`GpuProducer::at`].
    #[must_use]
    pub fn gpu_producer(&self, content: impl Into<B::Content>) -> GpuProducer<B> {
        let id = ProducerId::new(Self::alloc(&self.next_producer));
        let content = content.into();
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.core.with_state_mut(|state| {
                B::add_gpu_producer(&mut state.renderer, id, content);
            });
            GpuProducer::new(id, self.retire.clone())
        }
        #[cfg(target_arch = "wasm32")]
        {
            (self.post)(Message::Resource(Box::new(move |r: &mut B::Renderer| {
                B::add_gpu_producer(r, id, content);
            })));
            GpuProducer::new(id, self.tx.clone())
        }
    }

    /// Creates a submitted-frame producer and its `Send` [`FrameSink`].
    #[must_use]
    pub fn frame_producer(&self) -> (GpuProducer<B>, FrameSink<B>) {
        let id = ProducerId::new(Self::alloc(&self.next_producer));
        #[cfg(not(target_arch = "wasm32"))]
        {
            let wakes = self
                .core
                .with_state_mut(|state| {
                    B::add_frame_producer(&mut state.renderer, id);
                    state.producer_wakes.register(id)
                })
                .unwrap_or_else(|| Arc::new(SurfaceWakes::default()));
            (
                GpuProducer::new(id, self.retire.clone()),
                FrameSink::new(id, self.external_tx.clone(), wakes),
            )
        }
        #[cfg(target_arch = "wasm32")]
        {
            (self.post)(Message::Resource(Box::new(move |r: &mut B::Renderer| {
                B::add_frame_producer(r, id);
            })));
            (
                GpuProducer::new(id, self.tx.clone()),
                FrameSink::new(id, self.tx.clone()),
            )
        }
    }

    /// The device-replacement contract: drains every live producer and
    /// releases their bindings.
    ///
    /// # Errors
    /// [`RenderError::Thread`] when the engine was shut down.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn drain_gpu_producers(
        &self,
    ) -> Result<Vec<(ProducerId, DrainedProducer<B>)>, RenderError> {
        self.core
            .with_state_mut(|state| {
                state.drain_maintenance();
                state.producer_wakes.clear_all();
                B::drain_gpu_producers(&mut state.renderer)
            })
            .ok_or(RenderError::Thread)
    }

    /// The device-replacement contract on wasm32.
    ///
    /// # Errors
    /// [`RenderError::Thread`] when the executor is gone.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    pub async fn drain_gpu_producers(
        &self,
    ) -> Result<Vec<(ProducerId, DrainedProducer<B>)>, RenderError> {
        let (reply, rx) = crate::local::channel();
        self.tx
            .send(Message::Resource(Box::new(move |r: &mut B::Renderer| {
                let _ = reply.send(B::drain_gpu_producers(r));
            })))
            .map_err(|_| RenderError::Thread)?;
        rx.recv().await.map_err(|_| RenderError::Thread)
    }
}

impl<B: Backend> Drop for Engine<B> {
    fn drop(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(state) = self.core.take_for_shutdown() {
            let teardown = state.into_teardown();
            // Production drops offload driver teardown & native-release queue
            // waits onto the blocking pool so windowed UI teardown never
            // blocks the main thread (#3753). Testing builds drop synchronously
            // so driver destructors finish before `atexit`.
            if cfg!(feature = "testing") {
                drop(teardown);
            } else {
                blocking::unblock(move || drop(teardown)).detach();
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = self.tx.send(Message::Shutdown);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::testing::{Event, Null, NullConfig};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// Minimal single-threaded `LocalExecutor` for unit tests verifying
    /// local-executor idle release and off-thread producer retirement hooks.
    #[derive(Clone, Default)]
    struct TestLocalExecutor {
        queue: Arc<std::sync::Mutex<VecDeque<executor_core::async_task::Runnable>>>,
        notify: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl TestLocalExecutor {
        fn drain_ready(&self) {
            loop {
                let next = self.queue.lock().unwrap().pop_front();
                let Some(runnable) = next else { break };
                runnable.run();
            }
        }

        fn wait_until(&self, timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
            let deadline = std::time::Instant::now() + timeout;
            loop {
                self.drain_ready();
                if done() {
                    return true;
                }
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return false;
                }
                let (lock, cv) = &*self.notify;
                let mut signalled = lock.lock().unwrap();
                if !*signalled {
                    let (guard, _) = cv.wait_timeout(signalled, remaining).unwrap();
                    signalled = guard;
                }
                *signalled = false;
            }
        }
    }

    impl executor_core::LocalExecutor for TestLocalExecutor {
        type Task<T: 'static> = executor_core::async_task::AsyncTask<T>;

        fn spawn_local<Fut>(&self, fut: Fut) -> Self::Task<Fut::Output>
        where
            Fut: core::future::Future + 'static,
        {
            let queue = Arc::clone(&self.queue);
            let notify = Arc::clone(&self.notify);
            let (runnable, task) = executor_core::async_task::spawn_local(fut, move |runnable| {
                queue.lock().unwrap().push_back(runnable);
                let (lock, cv) = &*notify;
                *lock.lock().unwrap() = true;
                cv.notify_one();
            });
            runnable.schedule();
            task
        }
    }

    fn null_engine(events: std::sync::mpsc::Sender<Event>) -> Engine<Null> {
        Engine::<Null>::new(NullConfig {
            events,
            reject: std::collections::HashSet::default(),
            image_limits: crate::ImageLimits::UNLIMITED,
        })
        .unwrap()
    }

    fn counted_surface() -> (Engine<Null>, Surface<Null>, Arc<AtomicUsize>) {
        let (events, _) = std::sync::mpsc::channel();
        let engine = null_engine(events);
        let wakes = Arc::new(AtomicUsize::new(0));
        let surface = engine
            .surface(
                crate::Offscreen::new((8, 8), crate::OffscreenFormat::LinearF16),
                {
                    let wakes = Arc::clone(&wakes);
                    move || {
                        wakes.fetch_add(1, Ordering::Relaxed);
                    }
                },
            )
            .unwrap();
        engine.render(FrameTime::now()).unwrap();
        wakes.store(0, Ordering::Relaxed);
        (engine, surface, wakes)
    }

    fn edit(surface: &Surface<Null>, opacity: f32) {
        surface.update(|tx| {
            tx[surface.root()].opacity(opacity);
        });
    }

    #[test]
    fn reentrant_binding_drop_retires_cleanly() {
        let (events, rx) = std::sync::mpsc::channel();
        let engine = null_engine(events);
        let surface = engine
            .surface(
                crate::Offscreen::new((16, 16), crate::OffscreenFormat::LinearF16),
                || {},
            )
            .unwrap();
        surface.visibility(crate::Visibility::Hidden).unwrap();
        let layer = surface.layer();
        let producer = engine.gpu_producer(());
        let id = producer.id();
        surface.update(|tx| {
            tx[surface.root()].push(&layer);
            tx[&layer].content(producer.at((8, 8)));
        });
        assert!(
            rx.try_iter()
                .any(|e| matches!(e, Event::BindProducer(_, _, bound) if bound == id))
        );
        drop(producer);
        // Clearing content drops the binding's last `GpuProducer` clone while
        // `EngineState` is borrowed; retirement drains before returning.
        surface.update(|tx| {
            tx[&layer].clear_content();
        });
        assert!(
            rx.try_iter()
                .any(|e| matches!(e, Event::RetireProducer(retired) if retired == id)),
            "retirement must drain without deadlock or borrow panic"
        );
        surface.visibility(crate::Visibility::Visible).unwrap();
        assert!(
            rx.try_iter()
                .any(|e| matches!(e, Event::Visibility(_, crate::Visibility::Visible)))
        );
    }

    #[test]
    fn off_thread_producer_drop_wakes_local_executor_retirement() {
        let (events, rx) = std::sync::mpsc::channel();
        let engine = null_engine(events);
        let executor = TestLocalExecutor::default();
        engine.attach_local_executor(executor.clone());
        let producer = engine.gpu_producer(());
        let id = producer.id();
        std::thread::spawn(move || drop(producer)).join().unwrap();
        let retired = executor.wait_until(Duration::from_secs(5), || {
            rx.try_iter()
                .any(|e| matches!(e, Event::RetireProducer(retired) if retired == id))
        });
        assert!(
            retired,
            "off-thread retirement must wake the local executor"
        );
    }

    #[test]
    fn local_executor_fires_idle_release_at_deadline() {
        let (events, rx) = std::sync::mpsc::channel();
        let engine = null_engine(events);
        let executor = TestLocalExecutor::default();
        engine.attach_local_executor(executor.clone());
        let surface = engine
            .surface(
                crate::Offscreen::new((8, 8), crate::OffscreenFormat::LinearF16),
                || {},
            )
            .unwrap();
        engine.render(FrameTime::now()).unwrap();
        let fired = executor.wait_until(Duration::from_secs(5), || {
            rx.try_iter().any(|e| matches!(e, Event::IdleRelease))
        });
        assert!(fired, "idle release timer must fire on the local executor");
        engine.render(FrameTime::now()).unwrap();
        let fired_again = executor.wait_until(Duration::from_secs(5), || {
            rx.try_iter().any(|e| matches!(e, Event::IdleRelease))
        });
        assert!(
            fired_again,
            "idle release timer must re-arm after a later frame"
        );
        drop(surface);
    }

    #[test]
    fn submitted_frames_wake_exactly_the_drawing_surfaces() {
        let (events, _rx) = std::sync::mpsc::channel();
        let engine = null_engine(events);
        let counted = |count: &Arc<AtomicUsize>| {
            let count = Arc::clone(count);
            move || {
                count.fetch_add(1, Ordering::Relaxed);
            }
        };
        let target = || crate::Offscreen::new((8, 8), crate::OffscreenFormat::LinearF16);
        let [drawing, idle, hidden, dropped] =
            std::array::from_fn::<_, 4, _>(|_| Arc::new(AtomicUsize::new(0)));
        let shown = engine.surface(target(), counted(&drawing)).unwrap();
        let _unbound = engine.surface(target(), counted(&idle)).unwrap();
        let concealed = engine.surface(target(), counted(&hidden)).unwrap();
        let gone = engine.surface(target(), counted(&dropped)).unwrap();
        let (producer, sink) = engine.frame_producer();
        let bind = |surface: &Surface<Null>| {
            let layer = surface.layer();
            surface.update(|tx| {
                tx[surface.root()].push(&layer);
                tx[&layer].content(producer.at((8, 8)));
            });
            layer
        };
        let _layers = [bind(&shown), bind(&concealed), bind(&gone)];
        engine.render(FrameTime::now()).unwrap();
        concealed.visibility(crate::Visibility::Hidden).unwrap();
        drop(gone);
        for count in [&drawing, &idle, &hidden, &dropped] {
            count.store(0, Ordering::Relaxed);
        }

        sink.submit(());
        sink.submit(());
        assert_eq!(drawing.load(Ordering::Relaxed), 1);
        assert_eq!(idle.load(Ordering::Relaxed), 0);
        assert_eq!(hidden.load(Ordering::Relaxed), 0);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);

        engine.render(FrameTime::now()).unwrap();
        sink.submit(());
        assert_eq!(drawing.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_frame_scope_holds_its_edits_until_its_render_rearms() {
        let (engine, surface, wakes) = counted_surface();
        let frame = surface.begin_frame();
        edit(&surface, 0.5);
        edit(&surface, 0.25);
        assert_eq!(wakes.load(Ordering::Relaxed), 0);
        engine.render(FrameTime::now()).unwrap();
        drop(frame);
        assert_eq!(wakes.load(Ordering::Relaxed), 0);
        edit(&surface, 0.75);
        edit(&surface, 1.0);
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_frame_scope_dropped_owing_a_wake_delivers_exactly_one() {
        let (_engine, surface, wakes) = counted_surface();
        let frame = surface.begin_frame();
        edit(&surface, 0.5);
        edit(&surface, 0.25);
        drop(frame);
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        edit(&surface, 0.75);
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "a surface has at most one open FrameScope")
    )]
    fn a_second_frame_scope_is_inert() {
        let (_engine, surface, wakes) = counted_surface();
        let first = surface.begin_frame();
        let second = surface.begin_frame();
        edit(&surface, 0.5);
        drop(second);
        edit(&surface, 0.25);
        assert_eq!(wakes.load(Ordering::Relaxed), 0);
        drop(first);
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_frame_scope_dropped_without_a_debt_rearms() {
        let (_engine, surface, wakes) = counted_surface();
        drop(surface.begin_frame());
        assert_eq!(wakes.load(Ordering::Relaxed), 0);
        edit(&surface, 0.5);
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn hide_idle_and_remove_publish_idle_while_peer_keeps_demand() {
        let (events, _rx) = std::sync::mpsc::channel();
        let engine = null_engine(events);
        let surface = engine
            .surface(
                crate::Offscreen::new((16, 16), crate::OffscreenFormat::LinearF16),
                || {},
            )
            .unwrap();
        let peer = engine
            .surface(
                crate::Offscreen::new((16, 16), crate::OffscreenFormat::LinearF16),
                || {},
            )
            .unwrap();
        let layer = surface.layer();
        surface.update_animated(crate::Curve::linear(Duration::from_secs(60)), |tx| {
            tx[surface.root()].push(&layer);
            tx[&layer].opacity(0.5f32);
        });
        let peer_layer = peer.layer();
        peer.update_animated(crate::Curve::linear(Duration::from_secs(3600)), |tx| {
            tx[peer.root()].push(&peer_layer);
            tx[&peer_layer].opacity(0.5f32);
        });

        let _ = engine.render(FrameTime::now()).unwrap();
        assert!(matches!(surface.next_frame(), Next::At { .. }));
        assert!(matches!(peer.next_frame(), Next::At { .. }));

        surface.visibility(crate::Visibility::Hidden).unwrap();
        let _ = engine.render(FrameTime::now()).unwrap();
        assert_eq!(surface.next_frame(), Next::Idle);
        assert!(matches!(peer.next_frame(), Next::At { .. }));

        surface.visibility(crate::Visibility::Visible).unwrap();
        let _ = engine.render(FrameTime::now()).unwrap();
        assert!(matches!(surface.next_frame(), Next::At { .. }));
        assert!(matches!(peer.next_frame(), Next::At { .. }));

        let _ = engine
            .render(FrameTime::unpresented_at(
                crate::Instant::now() + Duration::from_secs(120),
            ))
            .unwrap();
        assert_eq!(surface.next_frame(), Next::Idle);
        assert!(matches!(peer.next_frame(), Next::At { .. }));

        surface.update_animated(crate::Curve::linear(Duration::from_secs(600)), |tx| {
            tx[&layer].opacity(0.25f32);
        });
        let _ = engine.render(FrameTime::now()).unwrap();
        assert!(matches!(surface.next_frame(), Next::At { .. }));
        assert!(matches!(peer.next_frame(), Next::At { .. }));

        drop(layer);
        let _ = engine.render(FrameTime::now()).unwrap();
        assert_eq!(surface.next_frame(), Next::Idle);
        assert!(matches!(peer.next_frame(), Next::At { .. }));

        drop(surface);
        let _ = engine.render(FrameTime::now()).unwrap();
        assert!(matches!(peer.next_frame(), Next::At { .. }));
    }

    #[test]
    fn new_async_runs_init_off_the_calling_thread() {
        let caller = std::thread::current().id();
        let (events, _rx) = std::sync::mpsc::channel();
        let engine = futures_lite::future::block_on(Engine::<Null>::new_async(NullConfig {
            events,
            reject: std::collections::HashSet::default(),
            image_limits: crate::ImageLimits::UNLIMITED,
        }))
        .unwrap();
        let _ = caller;
        let surface = engine
            .surface(
                crate::Offscreen::new((8, 8), crate::OffscreenFormat::LinearF16),
                || {},
            )
            .unwrap();
        let readback = futures_lite::future::block_on(surface.readback_async()).unwrap();
        assert_eq!(readback.width, 0);
        let timings = futures_lite::future::block_on(engine.finish_timings_async()).unwrap();
        assert!(timings.is_empty());
    }
}
