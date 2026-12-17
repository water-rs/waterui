//! The process GPU runtime: created asynchronously on the shared executor,
//! installed into the environment before the fallback's services — the Rust
//! half of what `WuiGpuRuntime.swift` + the `waterui_gpu_runtime_*` FFI did.

#[cfg(feature = "gpu_surface")]
use cocoa_ui::Retained;
use executor_core::{spawn, spawn_local};
#[cfg(feature = "gpu_surface")]
use objc2::runtime::ProtocolObject;
#[cfg(feature = "gpu_surface")]
use objc2_metal::MTLDevice;
#[cfg(all(feature = "gpu_surface", any(preview_entry, test)))]
use std::cell::OnceCell;
#[cfg(feature = "gpu_surface")]
use std::cell::RefCell;
#[cfg(feature = "gpu_surface")]
use std::rc::Rc;
use waterui_backend_core::Environment;
#[cfg(feature = "gpu_surface")]
use waterui_graphics::backend::filtrate::PipelineCache;
use waterui_graphics::gpu::GpuRuntime;
#[cfg(feature = "gpu_surface")]
use waterui_graphics::gpu::SharedGpuContext;
#[cfg(feature = "gpu_surface")]
use wgpu_hal::api::Metal as MetalApi;

/// Creates the runtime on the shared executor, installs it into `env` on the
/// main thread, then runs `then`. The owner retains `env` until setup and
/// the completion callback finish.
///
/// # Safety
///
/// `env` must be a valid, live `Environment` until `then` finishes and
/// `then` runs on the main thread.
pub unsafe fn prepare(env: *mut Environment, then: impl FnOnce() + 'static) {
    let (sender, receiver) = async_channel::bounded(1);
    spawn(async move {
        let runtime = GpuRuntime::new().await;
        let _ = sender.send(runtime).await;
    })
    .detach();
    spawn_local(async move {
        let runtime = receiver
            .recv()
            .await
            .expect("the creation task above sends its result before it ends");
        match runtime {
            Ok(runtime) => {
                // SAFETY: `env` is lent for the process and this task is pinned to the
                // main executor — the same thread the launch handler runs on.
                let env = unsafe { &mut *env };
                env.insert(runtime);
                #[cfg(feature = "gpu_surface")]
                install_owners(
                    env,
                    objc2::MainThreadMarker::new()
                        .expect("`spawn_local` above runs on the main executor"),
                );
            }
            // The device refused a runtime: the app launches without GPU
            // services instead of crashing at launch.
            Err(error) => {
                tracing::error!("GPU runtime creation failed: {error}; no GPU services installed");
            }
        }
        then();
    })
    .detach();
}

/// Installs the shared owners that sit beside the runtime in `env`.
///
/// Every presenter maps the same media timestamp to the same instant
/// through one presentation anchor, every filtered view shares one pipeline
/// cache per device, and every display-driven capture of a run-loop turn
/// shares one [`CapturePass`](cocoa_ui::capture::CapturePass) and its single
/// transaction commit (#4074).
///
/// # Panics
///
/// When a presentation anchor was already installed on `env`.
#[cfg(feature = "gpu_surface")]
pub fn install_owners(env: &mut Environment, mtm: objc2::MainThreadMarker) {
    crate::presentation_time::PresentationTime::install(env);
    env.insert(Rc::new(FilterPipelines::new()));
    env.insert(cocoa_ui::capture::CapturePass::new(mtm));
}

/// Deferred GPU runtime initializer stored in `env` for preview runs.
///
/// Previews of pure-native views never pay for `wgpu` instance/adapter/device
/// creation; the first GPU consumer that calls [`runtime`] initializes and
/// caches the shared [`GpuRuntime`] in place.
#[cfg(all(feature = "gpu_surface", any(preview_entry, test)))]
struct LazyGpuRuntime {
    runtime: OnceCell<Option<GpuRuntime>>,
}

#[cfg(all(feature = "gpu_surface", any(preview_entry, test)))]
impl LazyGpuRuntime {
    const fn new() -> Self {
        Self {
            runtime: OnceCell::new(),
        }
    }

    fn get(&self) -> Option<GpuRuntime> {
        self.runtime
            .get_or_init(|| match pollster::block_on(GpuRuntime::new()) {
                Ok(runtime) => Some(runtime),
                Err(error) => {
                    tracing::error!(
                        "GPU runtime creation failed: {error}; no GPU services installed"
                    );
                    None
                }
            })
            .clone()
    }

    #[cfg(test)]
    fn is_initialized(&self) -> bool {
        self.runtime.get().is_some()
    }
}

/// Installs the CPU-only shared owners eagerly and defers [`GpuRuntime::new`]
/// until the first consumer asks for [`runtime`].
///
/// # Panics
///
/// When a presentation anchor was already installed on `env`.
#[cfg(all(feature = "gpu_surface", preview_entry))]
pub fn install_lazy(env: &mut Environment, mtm: objc2::MainThreadMarker) {
    install_owners(env, mtm);
    env.insert(LazyGpuRuntime::new());
}

/// The environment's GPU runtime — `None` when the device refused to create
/// one ([`prepare`] or [`install_lazy`] logged it and continued without GPU
/// services), in which case every GPU-backed view mounts through
/// [`unavailable_leaf`].
#[cfg(feature = "gpu_surface")]
#[must_use]
pub fn runtime(env: &Environment) -> Option<GpuRuntime> {
    if let Some(runtime) = env.get::<GpuRuntime>() {
        return Some(runtime.clone());
    }
    #[cfg(any(preview_entry, test))]
    if let Some(lazy) = env.get::<LazyGpuRuntime>() {
        return lazy.get();
    }
    None
}

/// The leaf a GPU-backed view mounts as when the process has no GPU runtime:
/// an empty view that takes its proposed size and draws nothing, reported
/// once through `tracing` for `view`. The mount is final — nothing retries
/// the runtime per frame, and views that need no GPU are unaffected.
#[cfg(feature = "gpu_surface")]
#[must_use]
pub fn unavailable_leaf(mtm: objc2::MainThreadMarker, view: &str) -> crate::contract::NativeLeaf {
    #[cfg(target_os = "macos")]
    use cocoa_ui::appkit::HostView;
    #[cfg(target_os = "ios")]
    use cocoa_ui::uikit::HostView;
    use waterui_core::layout::{
        LayoutError, ProposalSize, Rect, ResolvedExtent, Size, StretchAxis, SubView, ViewDimensions,
    };

    /// The proposed-size, drawing-nothing layout face of an unavailable view.
    struct UnavailableSubView;

    impl SubView for UnavailableSubView {
        fn resolve_extent(
            &self,
            bounds: Rect,
            proposal: ProposalSize,
        ) -> Result<ResolvedExtent, LayoutError> {
            ResolvedExtent::centred(bounds, self.measure(proposal).size)
        }

        fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
            ViewDimensions::new(Size::new(
                proposal.width.unwrap_or(0.0),
                proposal.height.unwrap_or(0.0),
            ))
        }

        fn stretch_axis(&self) -> StretchAxis {
            StretchAxis::Both
        }

        fn priority(&self) -> i32 {
            0
        }
    }

    tracing::error!("GPU runtime unavailable; the {view} view is not drawn");
    let host = HostView::new(mtm, cocoa_ui::Rect::ZERO);
    crate::contract::NativeLeaf::new(&*host, UnavailableSubView)
}

/// The display's maximum frame rate for the view's current screen —
/// `None` when the view is not in a window.
#[cfg(feature = "gpu_surface")]
pub fn display_rate(view: &cocoa_ui::PlatformView) -> Option<f32> {
    let window = cocoa_ui::view::window(view)?;
    #[cfg(target_os = "macos")]
    {
        window.screen().map(|screen| {
            #[expect(
                clippy::cast_precision_loss,
                reason = "frame rates fit comfortably in f32"
            )]
            let rate = screen.maximumFramesPerSecond() as f32;
            rate
        })
    }
    #[cfg(target_os = "ios")]
    {
        window.windowScene().map(|scene| {
            #[expect(
                clippy::cast_precision_loss,
                reason = "frame rates fit comfortably in f32"
            )]
            let rate = scene.screen().maximumFramesPerSecond() as f32;
            rate
        })
    }
}

/// The `MTLDevice` a context generation's wgpu device wraps.
///
/// # Panics
///
/// When the runtime's device is not Metal or the device pointer is null.
#[cfg(feature = "gpu_surface")]
pub fn raw_metal_device(context: &SharedGpuContext) -> Retained<ProtocolObject<dyn MTLDevice>> {
    // SAFETY: `raw_device` is the `MTLDevice` the runtime created and still
    // owns; `retain` takes our own reference on it.
    unsafe {
        Retained::retain(
            Retained::as_ptr(
                context
                    .device()
                    .as_hal::<MetalApi>()
                    .expect("the Apple runtime's device is Metal")
                    .raw_device(),
            )
            .cast_mut(),
        )
        .expect("the Metal device is non-null")
    }
}

/// The filter pipeline cache owner installed beside the runtime.
///
/// One [`PipelineCache`] per exact [`SharedGpuContext`] generation, shared by
/// every mounted filtered view, so identical effect chains compile their
/// pipelines once per device. A new context generation replaces the cache: a
/// pipeline of a lost device is unusable on its successor.
#[cfg(feature = "gpu_surface")]
#[derive(Debug, Default)]
pub struct FilterPipelines {
    /// The cache of the context generation last seen.
    current: RefCell<Option<(u64, Rc<PipelineCache>)>>,
}

#[cfg(feature = "gpu_surface")]
impl FilterPipelines {
    /// An owner with no cache yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            current: RefCell::new(None),
        }
    }

    /// The cache for `context`'s device.
    pub fn cache(&self, context: &SharedGpuContext) -> Rc<PipelineCache> {
        let generation = context.generation();
        let mut current = self.current.borrow_mut();
        match current.as_ref() {
            Some((cached, cache)) if *cached == generation => Rc::clone(cache),
            _ => {
                let cache = Rc::new(PipelineCache::new());
                *current = Some((generation, Rc::clone(&cache)));
                cache
            }
        }
    }
}

/// The environment's shared filter pipeline cache owner — `None` when
/// neither [`prepare`] nor [`install_lazy`] installed the shared owners.
#[cfg(feature = "gpu_surface")]
#[must_use]
pub fn filter_pipelines(env: &Environment) -> Option<Rc<FilterPipelines>> {
    env.get::<Rc<FilterPipelines>>().cloned()
}

/// The capture pass every display-driven view capture under `env` queues
/// into, so one run-loop turn's captures commit once.
///
/// `None` when neither [`prepare`] nor [`install_lazy`] installed the shared
/// owners.
#[cfg(feature = "gpu_surface")]
#[must_use]
pub fn capture_pass(env: &Environment) -> Option<cocoa_ui::capture::CapturePass> {
    env.get::<cocoa_ui::capture::CapturePass>().cloned()
}

#[cfg(all(test, feature = "gpu_surface"))]
mod tests {
    use super::*;

    #[test]
    fn lazy_runtime_stays_uninitialized_until_requested_and_shares_across_overlays() {
        let mut env = Environment::new();
        env.insert(LazyGpuRuntime::new());
        let extended = env.extending(42_u32);

        assert!(
            !env.get::<LazyGpuRuntime>()
                .expect("lazy runtime installed")
                .is_initialized(),
            "installing the lazy runtime must not initialize wgpu eagerly"
        );

        let first = runtime(&extended).expect("test hardware provides a Metal GPU runtime");
        assert!(
            env.get::<LazyGpuRuntime>()
                .expect("lazy runtime installed")
                .is_initialized(),
            "first runtime lookup through an overlaid env initializes the shared cell"
        );
        let second = runtime(&env).expect("subsequent lookup reuses the initialized runtime");
        assert_eq!(
            first.context().generation(),
            second.context().generation(),
            "subsequent lookups reuse the cached runtime instance"
        );
    }
}
