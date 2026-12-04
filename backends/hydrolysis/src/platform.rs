use std::path::PathBuf;
use std::rc::Rc;

#[cfg(hydrolysis_gpu_painter)]
use cherenkov_gpu::interop::OutputColor;
#[cfg(hydrolysis_cherenkov)]
use nami::Signal;
use waterui_backend_core::window::WindowParts as WuiWindow;
#[cfg(hydrolysis_cherenkov)]
use waterui_backend_core::window::WindowState;
#[cfg(any(hydrolysis_apple, hydrolysis_linux, hydrolysis_win32))]
use waterui_backend_core::window::{PresentMode, WindowColorRange, WindowColorSpace};
use waterui_core::contract_violation;
use waterui_frame_rate::FrameRate;
use waterui_interaction::cursor::CursorStyle;

#[cfg(hydrolysis_gpu_painter)]
use crate::engine::format_output_color;

/// Creation-time window presentation policy forwarded from [`WuiWindow`].
#[cfg(any(hydrolysis_apple, hydrolysis_linux, hydrolysis_win32))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowPresentation {
    pub present_mode: PresentMode,
    pub color_space: Option<WindowColorSpace>,
}

#[cfg(any(hydrolysis_apple, hydrolysis_linux, hydrolysis_win32))]
impl WindowPresentation {
    #[must_use]
    pub const fn from_parts<C, T>(window: &WuiWindow<C, T>) -> Self {
        Self {
            present_mode: window.present_mode(),
            color_space: window.color_space(),
        }
    }

    #[cfg(all(hydrolysis_win32, hydrolysis_gpu_painter))]
    #[must_use]
    pub const fn has_explicit_request(self) -> bool {
        !matches!(self.present_mode, PresentMode::DisplaySynchronized) || self.color_space.is_some()
    }
}

#[cfg(all(
    any(hydrolysis_apple, hydrolysis_linux, hydrolysis_win32),
    hydrolysis_gpu_painter
))]
const fn map_window_color_range(range: WindowColorRange) -> cherenkov_gpu::interop::ColorRange {
    match range {
        WindowColorRange::Standard => cherenkov_gpu::interop::ColorRange::Standard,
        WindowColorRange::WideGamut => cherenkov_gpu::interop::ColorRange::WideGamut,
        WindowColorRange::HighDynamicRange => cherenkov_gpu::interop::ColorRange::HighDynamicRange,
    }
}

#[cfg(all(
    any(hydrolysis_apple, hydrolysis_linux, hydrolysis_win32),
    hydrolysis_gpu_painter
))]
const fn window_color_space_request(
    color_space: Option<WindowColorSpace>,
) -> cherenkov_gpu::interop::ColorSpaceRequest {
    match color_space {
        None => cherenkov_gpu::interop::ColorSpaceRequest::Content,
        Some(WindowColorSpace::Preferred(range)) => {
            cherenkov_gpu::interop::ColorSpaceRequest::Range(
                cherenkov_gpu::interop::ColorRangeInterval::new(
                    cherenkov_gpu::interop::ColorRange::Standard,
                    map_window_color_range(range),
                ),
            )
        }
        Some(WindowColorSpace::Required(range)) => {
            let bound = map_window_color_range(range);
            cherenkov_gpu::interop::ColorSpaceRequest::Range(
                cherenkov_gpu::interop::ColorRangeInterval::new(bound, bound),
            )
        }
    }
}

#[cfg(any(hydrolysis_apple, hydrolysis_linux, hydrolysis_win32))]
#[cfg(hydrolysis_gpu_painter)]
pub const fn hydrolysis_output_request_for(
    transparent: bool,
    presentation: WindowPresentation,
) -> cherenkov_gpu::interop::OutputRequest {
    cherenkov_gpu::interop::OutputRequest {
        transparent,
        color_space: window_color_space_request(presentation.color_space),
        sync: match presentation.present_mode {
            PresentMode::DisplaySynchronized => cherenkov_gpu::DisplaySync::Synchronized,
            PresentMode::Unsynchronized => cherenkov_gpu::DisplaySync::Unsynchronized,
        },
    }
}

/// Negotiates the output of a host-configured window surface — the
/// engine's `select_content_output` over the surface's advertised capabilities
/// with [`hydrolysis_output_request_for`], the display's reported headroom
/// sampled alongside (#2445, #2446). The Linux and Windows hosts
/// configure their swapchains from the result; the Apple hosts
/// hand the same request to the engine's `WindowTarget` instead.
///
/// # Errors
/// [`cherenkov::SurfaceError::UnsupportedTarget`] when the surface
/// advertises nothing the request admits; the error names the request
/// and the offer.
#[cfg(any(hydrolysis_linux, hydrolysis_win32))]
#[cfg(hydrolysis_gpu_painter)]
pub fn negotiate_host_output(
    surface: &wgpu::Surface<'_>,
    adapter: &wgpu::Adapter,
    transparent: bool,
    presentation: WindowPresentation,
    content_range: cherenkov_gpu::interop::ColorRange,
) -> Result<cherenkov_gpu::interop::OutputSelection, cherenkov::SurfaceError> {
    let caps = surface.get_capabilities(adapter);
    let mut selection = cherenkov_gpu::interop::select_content_output(
        &caps,
        adapter.get_info().backend,
        hydrolysis_output_request_for(transparent, presentation),
        content_range,
    )?;
    selection.reported_headroom = surface.display_hdr_info(adapter).tone_map_headroom();
    tracing::debug!(
        target: "waterui::hydrolysis",
        format = ?selection.format,
        color_space = ?selection.color_space,
        alpha_mode = ?selection.alpha_mode,
        present_mode = ?selection.present_mode,
        reason = ?selection.reason,
        reported_headroom = ?selection.reported_headroom,
        "negotiated surface output"
    );
    Ok(selection)
}

/// Releases the resources whose destruction `device` deferred.
///
/// `wgpu` retires finished submissions from inside `Queue::submit`, but the
/// bookkeeping of the objects those submissions dropped is released only
/// from `Device::poll`. A frame loop that only ever submits and presents
/// therefore keeps every frame's share of it forever, so every frame owner
/// calls this once per presented frame.
///
/// Non-blocking: `PollType::Poll` processes what has already completed and
/// returns.
#[cfg(hydrolysis_gpu_painter)]
pub fn reclaim_device(device: &wgpu::Device) {
    if let Err(error) = poll_device(device, wgpu::PollType::Poll) {
        tracing::warn!("GPU device did not reclaim deferred resources: {error}");
    }
}

/// Lets `device` release everything dropped since the last call, then returns
/// once its submitted work has finished.
///
/// Every type that owns a device to the end of its life calls this from
/// `Drop`. A device with nothing outstanding returns immediately.
#[cfg(hydrolysis_gpu_painter)]
pub fn drain_device_before_teardown(device: &wgpu::Device) {
    if let Err(error) = poll_device(
        device,
        wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        },
    ) {
        tracing::warn!("GPU device did not drain before teardown: {error}");
    }
}

/// Polls the device, treating a panic from inside `wgpu`'s bookkeeping as one
/// more failed poll.
///
/// Device loss is detected lazily: the driver notices mid-call, purges the
/// resource storage, and only then reports through the device-lost callback.
/// A poll that lands in that window can dereference a resource the loss
/// already removed, and `wgpu-core`'s storage lookup panics rather than
/// erroring. The device is dead either way, so the poll reports failure and
/// lets the owner move on instead of taking the process down over bookkeeping
/// for a device that no longer exists.
#[cfg(hydrolysis_gpu_painter)]
fn poll_device(
    device: &wgpu::Device,
    poll_type: wgpu::PollType,
) -> Result<wgpu::PollStatus, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| device.poll(poll_type))) {
        Ok(Ok(status)) => Ok(status),
        Ok(Err(error)) => Err(error.to_string()),
        Err(payload) => {
            let message = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .unwrap_or("unknown panic");
            Err(format!(
                "poll panicked inside wgpu after device loss: {message}"
            ))
        }
    }
}

/// The features a host-provided wgpu device must carry for the Cherenkov
/// engine and the media the UI draws.
///
/// `PASSTHROUGH_SHADERS` loads the engine's precompiled fixed shaders on
/// Metal and Vulkan (water-rs/cherenkov#57); adapters that lack it get the
/// same hard `Engine::new` failure the engine documents. Normalized 16-bit
/// textures feed HDR media paths wherever the adapter provides them.
/// Indirect first instances enable the engine's optional GPU path coverage.
///
/// # Errors
/// [`GpuUnavailable::MissingFeatures`] on Apple platforms when `adapter`
/// lacks normalized 16-bit textures or shader passthrough, which the Apple
/// GPU backend requires: such an adapter is an unsupported device.
#[cfg(hydrolysis_gpu_painter)]
pub fn required_media_features(adapter: &wgpu::Adapter) -> Result<wgpu::Features, GpuUnavailable> {
    let adapter_features = adapter.features();
    if cfg!(target_vendor = "apple") {
        let missing = APPLE_REQUIRED_FEATURES - adapter_features;
        if !missing.is_empty() {
            return Err(GpuUnavailable::MissingFeatures {
                adapter: adapter.get_info().name,
                missing,
            });
        }
    }

    let mut required = adapter_features
        & (wgpu::Features::PIPELINE_CACHE
            | wgpu::Features::PASSTHROUGH_SHADERS
            | wgpu::Features::SHADER_F16
            | wgpu::Features::INDIRECT_FIRST_INSTANCE);
    if adapter_features.contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM) {
        required |= wgpu::Features::TEXTURE_FORMAT_16BIT_NORM;
    }
    Ok(required)
}

/// The adapter features the Apple GPU backend cannot run without: normalized
/// 16-bit textures for HDR media and native shader passthrough for the
/// engine's precompiled shaders.
#[cfg(hydrolysis_gpu_painter)]
const APPLE_REQUIRED_FEATURES: wgpu::Features =
    wgpu::Features::TEXTURE_FORMAT_16BIT_NORM.union(wgpu::Features::PASSTHROUGH_SHADERS);

/// This host has no GPU Hydrolysis can render on.
///
/// Hydrolysis renders through one GPU backend per platform
/// ([`cherenkov_gpu::REQUIRED_BACKEND`], WebGPU in a browser); a host
/// without a usable adapter of it, or whose adapter refuses the device the
/// engine needs, is an unsupported device. The application cannot show
/// anything on it: every runner logs this error and does not start.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
#[cfg(hydrolysis_gpu_painter)]
pub enum GpuUnavailable {
    /// No adapter of the platform's GPU backend can drive the engine.
    #[cfg(not(target_arch = "wasm32"))]
    #[error("{}", no_adapter_message(context, inspected_adapters, *backends))]
    NoAdapter {
        /// The host step that asked for the adapter.
        context: &'static str,
        /// The surface-compatible adapters that were inspected, described
        /// as `'name' (backend, device type)`.
        inspected_adapters: Vec<String>,
        /// The backends probed.
        backends: wgpu::Backends,
    },
    /// The browser provides neither a usable WebGPU nor WebGL2 adapter.
    #[cfg(target_arch = "wasm32")]
    #[error("This browser does not provide WebGPU or WebGL2, which this app needs to render.")]
    NoWebGpu(#[source] wgpu::RequestAdapterError),
    /// The adapter lacks features the platform's GPU backend requires.
    #[error(
        "the GPU adapter '{adapter}' lacks {missing:?}, which the Apple GPU backend requires \
         (normalized 16-bit textures for HDR media, native shader passthrough for the \
         engine's precompiled shaders)"
    )]
    MissingFeatures {
        /// The adapter's name.
        adapter: String,
        /// The required features the adapter lacks.
        missing: wgpu::Features,
    },
    /// The adapter refused to open the device the engine needs.
    #[error(
        "{context}: the GPU adapter '{adapter}' refused to open the device this app needs to render"
    )]
    Device {
        /// The host step that opened the device.
        context: &'static str,
        /// The adapter's name.
        adapter: String,
        /// Why the device could not be opened.
        #[source]
        source: OpenDeviceError,
    },
    /// The Cherenkov engine could not be created on the adapter's device.
    #[error("the Cherenkov engine could not be created on the GPU adapter '{adapter}'")]
    Engine {
        /// The adapter's name.
        adapter: String,
        /// Why the engine could not be created.
        #[source]
        source: cherenkov::EngineError,
    },
    /// The Cherenkov engine could not create a render surface.
    #[error("the Cherenkov engine could not create a render surface")]
    EngineSurface(#[source] cherenkov::SurfaceError),
    /// The device cannot take the shaders the engine delivers on its backend.
    #[error("the GPU device on the {backend:?} backend cannot take the engine's shaders")]
    ShaderDelivery {
        /// The backend the device runs on.
        backend: wgpu::Backend,
        /// Why the device cannot take them.
        #[source]
        source: cherenkov::EngineError,
    },
    /// The window's presentation surface could not be created.
    #[cfg(any(hydrolysis_linux, hydrolysis_win32))]
    #[error("{context}: failed to create the window's GPU surface")]
    Surface {
        /// The host step that created the surface.
        context: &'static str,
        /// Why the surface could not be created.
        #[source]
        source: wgpu::CreateSurfaceError,
    },
    /// The window's surface offers no output configuration the engine can
    /// present through on this adapter.
    #[cfg(any(hydrolysis_linux, hydrolysis_win32))]
    #[error(
        "{context}: the window's surface cannot present on the GPU adapter '{adapter}': {reason}"
    )]
    Output {
        /// The host step that negotiated the output.
        context: &'static str,
        /// The adapter's name.
        adapter: String,
        /// What the surface lacks.
        reason: String,
    },
}

/// The [`GpuUnavailable::NoAdapter`] message: what was probed, what was
/// found, and what the user installs to fix it.
#[cfg(not(target_arch = "wasm32"))]
#[cfg(hydrolysis_gpu_painter)]
fn no_adapter_message(
    context: &str,
    inspected_adapters: &[String],
    backends: wgpu::Backends,
) -> String {
    match (
        cherenkov_gpu::REQUIRED_BACKEND,
        inspected_adapters.is_empty(),
    ) {
        (Some(required), true) => {
            format!("{context}: no surface-compatible adapter was found. {required}")
        }
        (None, true) => format!(
            "{context}: failed to find a surface-compatible wgpu adapter on the backends \
             {backends:?}. Install or update the platform GPU driver."
        ),
        (_, false) => format!(
            "{context}: this host has no GPU Hydrolysis can use. \
             Surface-compatible adapters inspected: {}. {GPU_REQUIRED_GUIDANCE}",
            inspected_adapters.join("; ")
        ),
    }
}

/// The GPU device a surface rendered on was lost and could not be
/// recreated, so the surface has no frame to hand out.
#[derive(Debug, Clone, thiserror::Error)]
#[error("the GPU device was lost: {reason}")]
#[cfg(hydrolysis_gpu_painter)]
pub struct DeviceLostError {
    reason: String,
}

#[cfg(hydrolysis_gpu_painter)]
impl DeviceLostError {
    /// The reason the driver gave for the loss.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

/// The GPU context a [`DeviceLoss`] handle was taken on: the device-creation
/// chain and its identity.
#[derive(Clone, Debug)]
#[cfg(hydrolysis_gpu_painter)]
pub struct GpuContextHandle {
    /// Identity of this device creation chain: a window's engine surface
    /// renders on the chain it was created on until this changes.
    pub(crate) context_id: u64,
    /// The instance/adapter/device/queue of that chain, which the shared
    /// Cherenkov engine requires of its `SharedDevice`.
    pub(crate) shared_device: cherenkov_gpu::interop::SharedDevice,
    /// `true` once a frame submitted on this generation completed its
    /// queue work — the recovery budget's "productive" verdict: a device
    /// that dies having presented resets the loss streak, while one that
    /// never presented counts toward [`MAX_UNPRODUCTIVE_LOSSES`].
    pub(crate) presented: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// A view onto whether one context's device has been lost.
///
/// wgpu reports a loss exactly once, through the callback installed at
/// creation, and every resource call after it fails. Work that runs off the
/// frame path takes a clone of this handle and asks it before each batch of
/// wgpu calls; once the answer is `true` the only correct move is to stop.
///
/// The handle also carries the context it was created on, so a caller that
/// only sees surface handles — adapter, device, queue and this handle —
/// still reaches the device's full creation chain. It exists only for an
/// observed device: `DeviceLoss::observe` is its one constructor.
#[derive(Clone, Debug)]
#[cfg(hydrolysis_gpu_painter)]
pub struct DeviceLoss {
    reason: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    gpu_context: GpuContextHandle,
}

#[cfg(hydrolysis_gpu_painter)]
impl DeviceLoss {
    /// Starts observing a device: installs its device-lost callback so the
    /// returned handle reports the loss the moment the driver announces it.
    /// `context_id` identifies the creation chain `shared_device` names.
    ///
    /// wgpu keeps one lost callback per device, so this belongs to whoever
    /// owns the device and is called once, right after the device is created.
    #[must_use]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the parameter is a small Copy value taken by value for a uniform call-site signature"
    )]
    pub(crate) fn observe(
        shared_device: cherenkov_gpu::interop::SharedDevice,
        context_id: u64,
    ) -> Self {
        let handle = Self {
            reason: std::sync::Arc::new(std::sync::Mutex::new(None)),
            gpu_context: GpuContextHandle {
                context_id,
                shared_device: shared_device.clone(),
                presented: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        };
        // The callback must be `Send` — a `DeviceLoss` clone is not, since it
        // carries the device's `SharedDevice` — so capture only the reason
        // cell it writes to.
        let reason_cell = std::sync::Arc::clone(&handle.reason);
        shared_device
            .device
            .set_device_lost_callback(move |reason, message| {
                tracing::error!(?reason, message, "GPU device was lost");
                *reason_cell
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(format!("{reason:?}: {message}"));
            });
        handle
    }

    /// The GPU context this handle was taken on.
    pub(crate) const fn gpu_context(&self) -> &GpuContextHandle {
        &self.gpu_context
    }

    /// The loss as an error, once the driver reported one.
    pub(crate) fn lost_error(&self) -> Option<DeviceLostError> {
        self.reason().map(|reason| DeviceLostError { reason })
    }

    /// The driver-reported loss line, once a loss was reported; a
    /// placeholder reason when the flag went up without one.
    #[must_use]
    pub(crate) fn describe_loss(&self) -> String {
        self.reason()
            .unwrap_or_else(|| "device reported lost".to_owned())
    }

    /// Marks this generation productive: a frame was submitted to its
    /// queue. The flag resolves when wgpu reports the submission done —
    /// on the next queue poll — so a device that dies mid-present still
    /// reads as unproductive (water-rs/waterui#2742). On WebGPU the
    /// browser's canvas presentation is the completion, so the flag is
    /// set at submit time.
    pub(crate) fn note_frame_presented(&self) {
        let presented = std::sync::Arc::clone(&self.gpu_context().presented);
        #[cfg(not(target_arch = "wasm32"))]
        self.gpu_context()
            .shared_device
            .queue
            .on_submitted_work_done(move || {
                presented.store(true, std::sync::atomic::Ordering::Relaxed);
            });
        #[cfg(target_arch = "wasm32")]
        presented.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether the driver has reported this device lost.
    #[must_use]
    pub(crate) fn is_lost(&self) -> bool {
        self.reason().is_some()
    }

    /// Test-only: reports this generation lost the way the driver's
    /// device-lost callback would, so the recovery paths run without a
    /// dying device.
    #[cfg(test)]
    pub(crate) fn simulate_loss(&self, message: &str) {
        self.loss_reporter(message)();
    }

    /// Test-only: [`Self::simulate_loss`] as a `Send` callback, so a test
    /// can deliver the loss from a wgpu callback — the way a driver
    /// reports a device that hung mid-frame, from inside a queue poll.
    #[cfg(test)]
    pub(crate) fn loss_reporter(&self, message: &str) -> impl FnOnce() + Send + 'static {
        let reason = std::sync::Arc::clone(&self.reason);
        let message = message.to_owned();
        move || {
            *reason
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(format!("simulated: {message}"));
        }
    }

    /// The reason the driver gave for the loss, once it reported one.
    #[must_use]
    pub(crate) fn reason(&self) -> Option<String> {
        self.reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// Consecutive device generations a context may lose before the device is
/// declared unrecoverable — the bound that turns a permanently failing
/// device into an explicit error instead of an infinite retry
/// (water-rs/waterui#2742).
#[cfg(hydrolysis_gpu_painter)]
pub const MAX_UNPRODUCTIVE_LOSSES: usize = 3;

/// The terminal error of a recovery streak that ran out of budget: `losses`
/// counts generations that died before ever presenting and rebuild attempts
/// that failed. `None` while the budget holds.
#[cfg(hydrolysis_gpu_painter)]
fn recovery_budget_exhausted(losses: &[String]) -> Option<DeviceLostError> {
    (losses.len() > MAX_UNPRODUCTIVE_LOSSES).then(|| DeviceLostError {
        reason: format!(
            "the device is unrecoverable — {} consecutive generations died before \
             presenting a frame: {}",
            losses.len(),
            losses.join("; ")
        ),
    })
}

/// One GPU device generation: its device-creation chain, observed for loss,
/// and the Cherenkov engine created on it when it opened.
///
/// The engine belongs to the generation: creating it can only fail the same
/// way on every retry against one device, so a generation that opens has a
/// working engine, and every surface on it renders through that engine. The
/// generation that replaces a lost one opens a fresh engine.
#[derive(Clone)]
#[cfg(hydrolysis_gpu_painter)]
pub struct GpuGeneration {
    loss: DeviceLoss,
    engine: std::rc::Rc<crate::engine::SharedEngineState>,
}

#[cfg(hydrolysis_gpu_painter)]
impl core::fmt::Debug for GpuGeneration {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GpuGeneration")
            .field("loss", &self.loss)
            .finish_non_exhaustive()
    }
}

#[cfg(hydrolysis_gpu_painter)]
crate::engine::cfg_async_fn! {
    impl GpuGeneration {
        /// Opens the generation `loss` observes: creates its engine,
        /// configured by `config`.
        ///
        /// Async on wasm32, where `Engine::new` awaits the browser's GPU
        /// device.
        ///
        /// # Errors
        /// [`GpuUnavailable::ShaderDelivery`] or [`GpuUnavailable::Engine`]
        /// when the engine cannot run on the device.
        pub(crate) fn open(
            loss: DeviceLoss,
            config: cherenkov_gpu::GpuConfig,
        ) -> Result<Self, GpuUnavailable> {
            let engine = crate::engine::engine_await!(crate::engine::SharedEngineState::new(
                loss.gpu_context().shared_device.clone(),
                config,
            ))?;
            Ok(Self { loss, engine })
        }
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl GpuGeneration {
    /// Opens a device generation without blocking its host on engine startup.
    #[cfg(target_os = "android")]
    pub(crate) async fn open_async(
        loss: DeviceLoss,
        config: cherenkov_gpu::GpuConfig,
    ) -> Result<Self, GpuUnavailable> {
        let engine = crate::engine::SharedEngineState::new_async(
            loss.gpu_context().shared_device.clone(),
            config,
        )
        .await?;
        Ok(Self { loss, engine })
    }

    /// The generation's device-loss observation and creation chain.
    pub(crate) const fn loss(&self) -> &DeviceLoss {
        &self.loss
    }

    /// The engine every surface on this generation renders through.
    pub(crate) const fn engine(&self) -> &std::rc::Rc<crate::engine::SharedEngineState> {
        &self.engine
    }

    /// The generation's device-creation chain.
    pub(crate) const fn gpu_context(&self) -> &GpuContextHandle {
        self.loss.gpu_context()
    }
}

/// The swappable core of a recoverable GPU context: the live device
/// generation every clone hands to its surfaces, and the running count of
/// generations that died before presenting a frame.
///
/// A surface renders on a *clone* of the generation, so a live frame keeps
/// naming the device it was taken on while the context's live generation
/// moves on through a rebuild. Rebuilds run on the frame thread, which owns
/// the context — the generation's engine is main-thread state; the
/// driver-side loss callback only writes the generation's own reason cell.
#[derive(Debug)]
#[cfg(hydrolysis_gpu_painter)]
pub struct RecoverableGpu {
    inner: std::cell::RefCell<RecoverableGpuInner>,
}

#[derive(Debug)]
#[cfg(hydrolysis_gpu_painter)]
struct RecoverableGpuInner {
    /// The live generation; [`RecoverableGpu::ensure_live`] replaces it
    /// wholesale when the driver reported its device lost.
    generation: GpuGeneration,
    /// Losses and failed rebuilds since the last generation that
    /// presented — the record the exhaustion error reports.
    unproductive_losses: Vec<String>,
    /// Whether the live generation's loss is already recorded in
    /// `unproductive_losses`: a failed rebuild leaves the dead generation
    /// live, and each retry of it counts only its own rebuild failure.
    loss_recorded: bool,
}

#[cfg(hydrolysis_gpu_painter)]
impl RecoverableGpu {
    /// A recoverable context holding `generation` — opened right after the
    /// first device is.
    pub(crate) const fn new(generation: GpuGeneration) -> Self {
        Self {
            inner: std::cell::RefCell::new(RecoverableGpuInner {
                generation,
                unproductive_losses: Vec::new(),
                loss_recorded: false,
            }),
        }
    }

    /// The generation currently live in the context.
    pub(crate) fn generation(&self) -> GpuGeneration {
        self.inner.borrow().generation.clone()
    }

    /// Restores the context to a live device generation.
    ///
    /// No-op while the live generation is. When the driver reported it
    /// lost, the dead generation is recorded against the recovery budget
    /// once — cleared when it had presented, counted otherwise — `rebuild`
    /// re-runs the host's adapter pick, device open and engine creation on
    /// the context's instance, and its result becomes the live generation.
    /// A failed rebuild joins the budget and leaves the dead generation in
    /// place, so the frame still reports the surface lost and the next one
    /// retries.
    ///
    /// Returns the context's live generation; the caller adopts it when
    /// its context id differs from the one it holds — another surface on
    /// this context may already have rebuilt.
    ///
    /// # Errors
    /// [`DeviceLostError`] naming every recorded loss once
    /// [`MAX_UNPRODUCTIVE_LOSSES`] consecutive losses ran out the budget:
    /// the device is never rebuilt again, and every later call reports the
    /// same terminal failure.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn ensure_live(
        &self,
        rebuild: impl FnOnce(&wgpu::Instance) -> Result<GpuGeneration, String>,
    ) -> Result<GpuGeneration, DeviceLostError> {
        let Some(dead) = self.take_lost()? else {
            return Ok(self.generation());
        };
        let new_generation = rebuild(&dead.gpu_context().shared_device.instance);
        self.finish_recovery(&dead, new_generation)
    }

    /// The live generation when the driver reported it lost — the first
    /// half of a recovery whose rebuild must `await` (WebGPU's device
    /// request cannot block). [`Self::finish_recovery`] completes it; no
    /// borrow is held across the rebuild.
    ///
    /// # Errors
    /// The terminal [`DeviceLostError`] once the recovery budget ran out.
    pub(crate) fn take_lost(&self) -> Result<Option<GpuGeneration>, DeviceLostError> {
        let inner = self.inner.borrow();
        if let Some(unrecoverable) = recovery_budget_exhausted(&inner.unproductive_losses) {
            return Err(unrecoverable);
        }
        Ok(inner
            .generation
            .loss
            .is_lost()
            .then(|| inner.generation.clone()))
    }

    /// Completes the recovery `take_lost` started: records `dead` against
    /// the budget once — cleared when it had presented, counted otherwise —
    /// installs `rebuilt` as the live generation, and returns whatever is
    /// live (another surface may already have rebuilt past `dead`). A
    /// failed rebuild joins the budget and leaves the dead generation in
    /// place; the retries that follow count only their own rebuilds, so a
    /// generation that presented before it died still runs the budget out.
    ///
    /// # Errors
    /// The terminal [`DeviceLostError`] naming every recorded loss once
    /// [`MAX_UNPRODUCTIVE_LOSSES`] consecutive losses ran out the budget;
    /// the dead generation stays, never rebuilt again.
    pub(crate) fn finish_recovery(
        &self,
        dead: &GpuGeneration,
        rebuilt: Result<GpuGeneration, String>,
    ) -> Result<GpuGeneration, DeviceLostError> {
        let mut inner = self.inner.borrow_mut();
        if inner.generation.gpu_context().context_id != dead.gpu_context().context_id {
            // Another surface already recovered past this generation.
            return Ok(inner.generation.clone());
        }
        if !inner.loss_recorded {
            inner.loss_recorded = true;
            if dead
                .gpu_context()
                .presented
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                inner.unproductive_losses.clear();
            } else {
                inner.unproductive_losses.push(dead.loss.describe_loss());
            }
            if let Some(unrecoverable) = recovery_budget_exhausted(&inner.unproductive_losses) {
                return Err(unrecoverable);
            }
        }
        match rebuilt {
            Ok(generation) => {
                inner.generation = generation;
                inner.loss_recorded = false;
            }
            Err(error) => {
                inner
                    .unproductive_losses
                    .push(format!("device recreation failed: {error}"));
                if let Some(unrecoverable) = recovery_budget_exhausted(&inner.unproductive_losses) {
                    return Err(unrecoverable);
                }
            }
        }
        Ok(inner.generation.clone())
    }
}

/// Input button mapped from a platform pointer event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PointerButton {
    /// The primary button — the left button for right-handed mice.
    Primary,
    /// The secondary button — the right button for right-handed mice.
    Secondary,
    /// The middle (wheel) button.
    Middle,
    /// The back navigation button.
    Back,
    /// The forward navigation button.
    Forward,
    /// Another button identified by its platform button number.
    Other(u16),
}

/// Physical pointer source reported by the platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PointerKind {
    /// A mouse pointer.
    Mouse,
    /// A touch contact.
    Touch,
    /// A pen or stylus.
    Pen,
}

/// Input key state mapped from a platform keyboard event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "closed: a key is pressed or released"
)]
pub enum KeyState {
    /// The button or contact is down.
    Pressed,
    /// The button or contact is up.
    Released,
}

/// Platform-agnostic key identifier.
///
/// This is the vocabulary `WaterUI`'s own widgets and the embedded browser
/// bridges match on. New code should read [`InputEvent::Key`]'s `logical_key`
/// and `physical_code` instead — the W3C UI Events pair, which is what GPU
/// surfaces receive and what the browser engines will move to.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyCode {
    /// A printable character key, as the layout resolved it.
    Character(String),
    /// A named (non-printable) key, as the layout resolved it.
    Named(String),
    /// A key the layout could not identify.
    Unidentified,
}

impl KeyCode {
    /// The W3C UI Events logical key this identifier denotes.
    ///
    /// A producer holding the platform's own key event maps that directly into
    /// [`InputEvent::Key`]'s `logical_key`, which is strictly better. This is
    /// for the synthetic keystrokes a test driver injects, where the
    /// identifier is the only thing there is.
    #[must_use]
    pub fn to_w3c_key(&self) -> keyboard_types::Key {
        let unidentified = keyboard_types::Key::Named(keyboard_types::NamedKey::Unidentified);
        match self {
            Self::Character(value) => keyboard_types::Key::Character(value.clone()),
            // The W3C vocabulary has no named "Space": it is the character the
            // key types.
            Self::Named(value) if value == "Space" => {
                keyboard_types::Key::Character(" ".to_owned())
            }
            Self::Named(value) => value.parse().unwrap_or(unidentified),
            Self::Unidentified => unidentified,
        }
    }
}

/// Active key modifiers snapshot.
// The fields mirror `keyboard_types::Modifiers`' fixed four-flag set rather
// than an evolving state machine, so per-flag bools are the honest shape.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    /// Whether a Shift modifier was held.
    pub shift: bool,
    /// Whether a Control modifier was held.
    pub control: bool,
    /// Whether an Alt/Option modifier was held.
    pub alt: bool,
    /// Whether a platform-command modifier (Super/Windows/Command) was held.
    pub super_key: bool,
}

impl From<Modifiers> for keyboard_types::Modifiers {
    fn from(modifiers: Modifiers) -> Self {
        let mut result = Self::empty();
        result.set(Self::SHIFT, modifiers.shift);
        result.set(Self::CONTROL, modifiers.control);
        result.set(Self::ALT, modifiers.alt);
        result.set(Self::META, modifiers.super_key);
        result
    }
}

impl From<keyboard_types::Modifiers> for Modifiers {
    fn from(modifiers: keyboard_types::Modifiers) -> Self {
        Self {
            shift: modifiers.contains(keyboard_types::Modifiers::SHIFT),
            control: modifiers.contains(keyboard_types::Modifiers::CONTROL),
            alt: modifiers.contains(keyboard_types::Modifiers::ALT),
            super_key: modifiers.contains(keyboard_types::Modifiers::META),
        }
    }
}

/// IME purpose for the focused text input target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TextInputPurpose {
    /// Plain single-line text.
    Normal,
    /// Secret text — the platform may mask or protect it.
    Password,
}

pub use waterui_backend_core::input::TouchPhase;

mod input_conventions;
pub use input_conventions::{InputConventions, MultiClickConfig};

/// The touch-drag scroll gesture's parameters for one window, supplied by
/// the platform host.
///
/// These are platform values, never renderer constants: on Android they are
/// `ViewConfiguration`'s scaled values and `OverScroller`'s physics, another
/// touch platform supplies its own through the same struct. Every distance
/// and speed is in logical units — the space [`InputEvent`] pointer
/// positions already arrive in.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct TouchScrollConfig {
    /// How far a touch may travel from its down point before a scroll view
    /// claims the gesture — the platform's scaled touch slop, in logical
    /// units.
    touch_slop: f32,
    /// The release speed under which the gesture settles without a fling, in
    /// logical units per second.
    min_fling_velocity: f32,
    /// The release speed a fling starts at at most, in logical units per
    /// second.
    max_fling_velocity: f32,
    /// The scroll physics family: how a fling decelerates and what an edge
    /// does to a drag or fling that reaches it.
    physics: ScrollPhysics,
}

impl TouchScrollConfig {
    /// Creates a `TouchScrollConfig` from the platform's touch-slop and
    /// fling-velocity values and its scroll physics.
    #[must_use]
    pub const fn new(
        touch_slop: f32,
        min_fling_velocity: f32,
        max_fling_velocity: f32,
        physics: ScrollPhysics,
    ) -> Self {
        Self {
            touch_slop,
            min_fling_velocity,
            max_fling_velocity,
            physics,
        }
    }

    /// How far a touch may travel from its down point before a scroll view
    /// claims the gesture — the platform's scaled touch slop, in logical
    /// units.
    #[must_use]
    pub const fn touch_slop(&self) -> f32 {
        self.touch_slop
    }

    /// The release speed under which the gesture settles without a fling, in
    /// logical units per second.
    #[must_use]
    pub const fn min_fling_velocity(&self) -> f32 {
        self.min_fling_velocity
    }

    /// The release speed a fling starts at at most, in logical units per
    /// second.
    #[must_use]
    pub const fn max_fling_velocity(&self) -> f32 {
        self.max_fling_velocity
    }

    /// The scroll physics family: how a fling decelerates and what an edge
    /// does to a drag or fling that reaches it.
    #[must_use]
    pub const fn physics(&self) -> ScrollPhysics {
        self.physics
    }
}

impl TouchScrollConfig {
    /// The Android `OverScroller` model with Android 12's stretch edges, at
    /// density 1 — `ViewConfiguration`'s constants normalized to logical
    /// units, not the scaled values the Android host reports at runtime.
    ///
    /// This is what non-Apple hosts that publish no touch-scroll
    /// parameters of their own — the browser window, the winit desktop
    /// windows, offscreen surfaces — report through
    /// [`PlatformWindow::touch_scroll_config`], so a touch drag scrolls
    /// on every host. Tests drive it through the same seam.
    #[must_use]
    pub fn android_default() -> Self {
        Self {
            touch_slop: 10.0,
            min_fling_velocity: 50.0,
            max_fling_velocity: 8_000.0,
            physics: ScrollPhysics::android(
                SplineDeceleration {
                    physical_coeff: 9.806_65 * 39.37 * 160.0 * 0.84,
                    friction: 0.015,
                },
                EdgeStretch::android(1.0),
            ),
        }
    }

    /// The `UIScrollView` model: [`ScrollPhysics::uikit`]'s exponential
    /// decay and rubber band.
    ///
    /// The gesture thresholds — slop and the fling velocity bounds — are
    /// [`Self::android_default`]'s density-1 values: `UIKit` documents no
    /// counterparts for its pan recognizer, so only the physics differ.
    #[must_use]
    pub fn uikit_default() -> Self {
        Self {
            physics: ScrollPhysics::uikit(),
            ..Self::android_default()
        }
    }

    /// The parameters for a host on `platform` that publishes none of its
    /// own: Apple systems scroll as `UIScrollView` does, every other
    /// system as Android's `OverScroller` does.
    #[must_use]
    pub fn for_platform(platform: ScrollPlatform) -> Self {
        match platform {
            ScrollPlatform::Apple => Self::uikit_default(),
            ScrollPlatform::Other => Self::android_default(),
        }
    }
}

/// The system family whose scroll physics a host without parameters of its
/// own reproduces — see [`TouchScrollConfig::for_platform`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the selection is binary by definition: Apple systems or not; a new family is a new physics, which must fail every match"
)]
pub enum ScrollPlatform {
    /// iOS, iPadOS, macOS and the other Apple systems.
    Apple,
    /// Every other system.
    Other,
}

impl ScrollPlatform {
    /// The system native Hydrolysis is compiled for: Apple by its compile
    /// target's vendor.
    #[must_use]
    pub const fn native() -> Self {
        if cfg!(target_vendor = "apple") {
            Self::Apple
        } else {
            Self::Other
        }
    }

    /// The system a browser's `navigator.userAgent` names: Apple when it
    /// names an iPhone, an iPad, or a Mac — iPadOS Safari reports itself as
    /// `Macintosh` by default ("Request Desktop Website", on since iPadOS
    /// 13), so `Macintosh` covers both.
    #[must_use]
    pub fn from_user_agent(user_agent: &str) -> Self {
        if ["iPhone", "iPad", "Macintosh"]
            .iter()
            .any(|name| user_agent.contains(name))
        {
            Self::Apple
        } else {
            Self::Other
        }
    }
}

/// One scroll physics family, carried as a whole so a host selects it in
/// one choice: the fling's deceleration and the edge's overscroll effect.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct ScrollPhysics {
    /// How a released fling decelerates.
    deceleration: FlingDeceleration,
    /// What a drag or a fling that reaches a content edge does there.
    overscroll: Overscroll,
}

impl ScrollPhysics {
    /// How a released fling decelerates.
    #[must_use]
    pub const fn deceleration(&self) -> FlingDeceleration {
        self.deceleration
    }

    /// What a drag or a fling that reaches a content edge does there.
    #[must_use]
    pub const fn overscroll(&self) -> Overscroll {
        self.overscroll
    }
}

impl ScrollPhysics {
    /// Android's `OverScroller` spline with `coefficients`, and Android
    /// 12's `stretch` edges — the edge effect Material 3 adopts.
    #[must_use]
    pub const fn android(coefficients: SplineDeceleration, stretch: EdgeStretch) -> Self {
        Self {
            deceleration: FlingDeceleration::OverScrollerSpline(coefficients),
            overscroll: Overscroll::Stretch(stretch),
        }
    }

    /// `UIScrollView`'s exponential decay at
    /// `UIScrollView.DecelerationRate.normal` and its rubber-band edges.
    #[must_use]
    pub const fn uikit() -> Self {
        Self {
            deceleration: FlingDeceleration::ExponentialDecay(ExponentialDecay::NORMAL),
            overscroll: Overscroll::RubberBand(RubberBand::UIKIT),
        }
    }
}

/// A fling's deceleration model.
///
/// The physics family is a `Copy` value every input dispatch carries across
/// [`PlatformWindow::touch_scroll_config`], so the models are variants of a
/// closed set rather than trait objects.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum FlingDeceleration {
    /// Android `OverScroller`'s spline.
    OverScrollerSpline(SplineDeceleration),
    /// `UIScrollView`'s exponential velocity decay.
    ExponentialDecay(ExponentialDecay),
}

/// `UIScrollView`'s deceleration: the velocity decays by a constant factor
/// every millisecond — `v(t) = v0 · rate^t`, `t` in ms.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct ExponentialDecay {
    /// The velocity factor per millisecond.
    rate_per_ms: f64,
}

impl ExponentialDecay {
    /// The velocity factor per millisecond.
    #[must_use]
    pub const fn rate_per_ms(&self) -> f64 {
        self.rate_per_ms
    }
}

impl ExponentialDecay {
    /// `UIScrollView.DecelerationRate.normal` — Apple Developer
    /// Documentation, `UIScrollView.DecelerationRate`: the default rate,
    /// whose `rawValue` `UIKit` reports as 0.998. Its reading as the velocity
    /// factor per millisecond, and the projection `v0/1000 · rate/(1 −
    /// rate)` built on it, are WWDC 2018 session 803, "Designing Fluid
    /// Interfaces".
    /// Measured on an iPad Pro 13-inch (M4) under iPadOS 26.5: 20 flings of
    /// a `UIScrollView` released at 0.34 to 3.9 pt/ms decay at 0.998006
    /// ± 0.000004 per millisecond, fitted to their `contentOffset` per
    /// frame.
    pub const NORMAL: Self = Self { rate_per_ms: 0.998 };
}

/// What a drag or fling that reaches a content edge does there.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum Overscroll {
    /// The offset stops at the edge: a drag pushing past it moves nothing,
    /// a fling ends on it.
    Clamped,
    /// `UIScrollView`'s rubber band: a drag past the edge moves with
    /// resistance, and a release or a fling past it springs back.
    RubberBand(RubberBand),
    /// Android 12's stretch: the offset stays on the edge and the content
    /// stretches toward it — pulled by a drag past it, kicked by a fling
    /// that reaches it, and relaxing on release.
    Stretch(EdgeStretch),
}

/// Android 12's stretch edge effect — AOSP
/// `frameworks/base/core/java/android/widget/EdgeEffect.java` with
/// `TYPE_STRETCH`, the edge effect every Android 12+ scrolling container
/// draws by default.
///
/// The effect keeps a pull distance per edge, as a fraction of the
/// viewport's length along the axis (`mDistance`), that a drag past the
/// edge adds to (`onPullDistance`), a fling reaching the edge kicks
/// (`onAbsorb`) and a release lets relax (`onRelease`) on an underdamped
/// spring (`updateSpring`). The distance becomes a stretch intensity
/// (`dampStretchVector`) that scales the content away from the edge.
///
/// The spring's constants are unitless or per second; the take-over and
/// rest thresholds are in physical pixels on Android and are carried here
/// in logical units — [`Self::android`] divides them by the density.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct EdgeStretch {
    /// The relaxing spring's natural angular frequency, in rad/s —
    /// `NATURAL_FREQUENCY`.
    natural_frequency: f64,
    /// The relaxing spring's damping ratio, below 1 — `DAMPING_RATIO`.
    damping_ratio: f64,
    /// What a fling's speed at the edge is multiplied by to start the
    /// spring — `ON_ABSORB_VELOCITY_ADJUSTMENT`.
    absorb_velocity_scale: f64,
    /// The stretch intensity's linear share per unit of pull —
    /// `LINEAR_STRETCH_INTENSITY`.
    linear_intensity: f64,
    /// The stretch intensity's exponential share at full pull —
    /// `EXP_STRETCH_INTENSITY`.
    exponential_intensity: f64,
    /// The pull over which the exponential share builds up —
    /// `SCROLL_DIST_AFFECTED_BY_EXP_STRETCH`.
    exponential_distance: f64,
    /// The speed a relaxing stretch close to rest finishes at linearly, in
    /// logical units per second — `LINEAR_VELOCITY_TAKE_OVER`.
    linear_take_over_velocity: f64,
    /// The stretch, in logical units, under which a relaxing spring this
    /// slow finishes linearly — `LINEAR_DISTANCE_TAKE_OVER`.
    linear_take_over_distance: f64,
    /// The spring speed under which it counts as at rest, in logical units
    /// per second — `VELOCITY_THRESHOLD`.
    rest_velocity: f64,
    /// The stretch, in logical units, under which a slow spring counts as
    /// at rest — `VALUE_THRESHOLD`.
    rest_distance: f64,
}

impl EdgeStretch {
    /// The relaxing spring's natural angular frequency, in rad/s —
    /// `NATURAL_FREQUENCY`.
    #[must_use]
    pub const fn natural_frequency(&self) -> f64 {
        self.natural_frequency
    }

    /// The relaxing spring's damping ratio, below 1 — `DAMPING_RATIO`.
    #[must_use]
    pub const fn damping_ratio(&self) -> f64 {
        self.damping_ratio
    }

    /// What a fling's speed at the edge is multiplied by to start the
    /// spring — `ON_ABSORB_VELOCITY_ADJUSTMENT`.
    #[must_use]
    pub const fn absorb_velocity_scale(&self) -> f64 {
        self.absorb_velocity_scale
    }

    /// The stretch intensity's linear share per unit of pull —
    /// `LINEAR_STRETCH_INTENSITY`.
    #[must_use]
    pub const fn linear_intensity(&self) -> f64 {
        self.linear_intensity
    }

    /// The stretch intensity's exponential share at full pull —
    /// `EXP_STRETCH_INTENSITY`.
    #[must_use]
    pub const fn exponential_intensity(&self) -> f64 {
        self.exponential_intensity
    }

    /// The pull over which the exponential share builds up —
    /// `SCROLL_DIST_AFFECTED_BY_EXP_STRETCH`.
    #[must_use]
    pub const fn exponential_distance(&self) -> f64 {
        self.exponential_distance
    }

    /// The speed a relaxing stretch close to rest finishes at linearly, in
    /// logical units per second — `LINEAR_VELOCITY_TAKE_OVER`.
    #[must_use]
    pub const fn linear_take_over_velocity(&self) -> f64 {
        self.linear_take_over_velocity
    }

    /// The stretch, in logical units, under which a relaxing spring this
    /// slow finishes linearly — `LINEAR_DISTANCE_TAKE_OVER`.
    #[must_use]
    pub const fn linear_take_over_distance(&self) -> f64 {
        self.linear_take_over_distance
    }

    /// The spring speed under which it counts as at rest, in logical units
    /// per second — `VELOCITY_THRESHOLD`.
    #[must_use]
    pub const fn rest_velocity(&self) -> f64 {
        self.rest_velocity
    }

    /// The stretch, in logical units, under which a slow spring counts as
    /// at rest — `VALUE_THRESHOLD`.
    #[must_use]
    pub const fn rest_distance(&self) -> f64 {
        self.rest_distance
    }
}

impl EdgeStretch {
    /// AOSP `EdgeEffect`'s constants (Android 12, `android12-release`) on a
    /// display of `density` physical pixels per logical unit: its pixel
    /// thresholds — 200 px/s and 8 px for the linear take-over, 0.01 px/s
    /// and 0.001 px for rest — divided by `density`.
    #[must_use]
    pub const fn android(density: f64) -> Self {
        Self {
            natural_frequency: 24.657,
            damping_ratio: 0.98,
            absorb_velocity_scale: 13.0,
            linear_intensity: 0.016,
            exponential_intensity: 0.016,
            exponential_distance: 0.33,
            linear_take_over_velocity: 200.0 / density,
            linear_take_over_distance: 8.0 / density,
            rest_velocity: 0.01 / density,
            rest_distance: 0.001 / density,
        }
    }
}

/// `UIScrollView`'s rubber band: the resistance a drag past an edge meets,
/// the return a release past it makes, and the bounce a fling that reaches
/// it makes.
///
/// The return and the bounce are different motions, measured separately:
/// see [`ReleaseReturn`] and [`EdgeBounce`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct RubberBand {
    /// The resistance `c` in `(1 − 1 / (x·c/d + 1)) · d` — the band's
    /// slope at the edge.
    coefficient: f64,
    /// How a release past the edge returns onto it.
    release: ReleaseReturn,
    /// How a fling that reaches the edge bounces past it and back.
    bounce: EdgeBounce,
}

impl RubberBand {
    /// The resistance `c` in `(1 − 1 / (x·c/d + 1)) · d` — the band's
    /// slope at the edge.
    #[must_use]
    pub const fn coefficient(&self) -> f64 {
        self.coefficient
    }

    /// How a release past the edge returns onto it.
    #[must_use]
    pub const fn release(&self) -> ReleaseReturn {
        self.release
    }

    /// How a fling that reaches the edge bounces past it and back.
    #[must_use]
    pub const fn bounce(&self) -> EdgeBounce {
        self.bounce
    }
}

impl RubberBand {
    /// `UIScrollView`'s band. Neither the formula nor `c = 0.55` is Apple
    /// documentation: both are reverse-engineered from `UIScrollView`'s
    /// behaviour (Grant Paul's 2013 derivation, the form every UIKit-feel
    /// reimplementation reproduces), with `d` the viewport's dimension
    /// along the axis. Measured on an iPad Pro 13-inch (M4) under iPadOS
    /// 26.5, from the `contentOffset` of `UIScrollView` drags held past the
    /// top edge, the form fits with `c` = 0.5495 and `d` the viewport's
    /// height within 0.14 pt rms.
    pub const UIKIT: Self = Self {
        coefficient: 0.55,
        release: ReleaseReturn::UIKIT,
        bounce: EdgeBounce::UIKIT,
    };
}

/// The return onto an edge from a release past it.
///
/// For a release `x0` past the edge at velocity `v` — the release velocity
/// `scrollViewWillEndDragging` reports, which is the finger's, not the
/// banded offset's — the displacement from the edge `t` seconds later is
/// `x(t) = (x0 + v·t) · e^(−ω·t)`, with `ω = 2π / response`: a critically
/// damped spring whose initial velocity is `v − ω·x0` rather than `v`, so
/// even a still release leaves at speed.
///
/// A release moving toward the content reaches the edge at `t_c = −x0 /
/// v`, where `x0 + v·t` vanishes, and does not stop there: from the edge
/// the offset decelerates into the content as a fling does, starting at
/// `v · e^(−ω_h·t_c)`, with `ω_h = 2π / handover_response`. A slow release
/// reaches the edge with no speed left and rests on it.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct ReleaseReturn {
    /// The period `2π / ω` of the decay rate `ω`, in seconds.
    response: f64,
    /// The period `2π / ω_h` of the rate `ω_h` that sets the velocity a
    /// release moving toward the content crosses the edge with, in seconds.
    handover_response: f64,
}

impl ReleaseReturn {
    /// Creates a `ReleaseReturn` from its parts.
    #[must_use]
    pub const fn new(response: f64, handover_response: f64) -> Self {
        Self {
            response,
            handover_response,
        }
    }

    /// The period `2π / ω` of the decay rate `ω`, in seconds.
    #[must_use]
    pub const fn response(&self) -> f64 {
        self.response
    }

    /// Sets the `response`.
    pub const fn set_response(&mut self, response: f64) {
        self.response = response;
    }

    /// The period `2π / ω_h` of the rate `ω_h` that sets the velocity a
    /// release moving toward the content crosses the edge with, in seconds.
    #[must_use]
    pub const fn handover_response(&self) -> f64 {
        self.handover_response
    }
}

impl ReleaseReturn {
    /// `UIScrollView`'s return. `UIKit` documents none of it. Measured on
    /// an iPad Pro 13-inch (M4) under iPadOS 26.5, at 120 Hz: 25 releases
    /// 46 to 329 pt past the top edge of a `UIScrollView`, each fitted
    /// from its `contentOffset` per frame and its `scrollViewWillEndDragging`
    /// velocity with no other free parameter. `ω` = 10.12 rad/s fits them
    /// within 0.34 pt rms and predicts held-out releases within 0.37 pt
    /// rms; a spring that starts at the release velocity instead misses
    /// them by 9.6 pt rms. On the same device, 36 releases 42 to 184 pt
    /// past the top edge while the finger moved back toward the content,
    /// at release velocities of 60 to 2140 pt/s — matching the finger's
    /// speed, not the band's slope of it: the 19 that come to rest on the
    /// edge follow the same `ω` within 0.92 pt rms, and the 17 that cross
    /// it decelerate inside at 0.99800 per ms, the fling's rate, from
    /// `v · e^(−ω_h·t_c)`. `ω_h` = 14.04 rad/s fits all 36 within 6.7 pt
    /// rms over runs of up to 800 pt; one `ω` for the whole run misses the
    /// releases that stop on the edge by 7.8 pt rms.
    pub const UIKIT: Self = Self {
        response: 0.621,
        handover_response: 0.4476,
    };
}

/// The bounce of a fling that reaches an edge: the spring starts on the
/// edge at [`Self::entry_velocity_scale`] times the deceleration's velocity
/// there.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct EdgeBounce {
    /// The spring that carries the offset past the edge and back onto it.
    spring: SpringBack,
    /// The share of the fling's velocity at the edge that the spring
    /// starts with.
    entry_velocity_scale: f64,
}

impl EdgeBounce {
    /// Creates a `EdgeBounce` from its parts.
    #[must_use]
    pub const fn new(spring: SpringBack, entry_velocity_scale: f64) -> Self {
        Self {
            spring,
            entry_velocity_scale,
        }
    }

    /// The spring that carries the offset past the edge and back onto it.
    #[must_use]
    pub const fn spring(&self) -> SpringBack {
        self.spring
    }

    /// The share of the fling's velocity at the edge that the spring
    /// starts with.
    #[must_use]
    pub const fn entry_velocity_scale(&self) -> f64 {
        self.entry_velocity_scale
    }
}

impl EdgeBounce {
    /// `UIScrollView`'s bounce. `UIKit` documents none of it. Measured on
    /// an iPad Pro 13-inch (M4) under iPadOS 26.5, at 120 Hz: 10 flings
    /// that reach the top edge of a `UIScrollView` at 358 to 2470 pt/s,
    /// their `contentOffset` per frame past the edge fitted from the
    /// moment the decay crosses it. A critically damped spring with `ω` =
    /// 10.98 rad/s, started at 0.9645 of the crossing velocity, fits them
    /// within 0.23 pt rms; with the damping ratio free the fit gives 1.005.
    pub const UIKIT: Self = Self {
        spring: SpringBack {
            response: 0.572,
            damping_ratio: 1.0,
        },
        entry_velocity_scale: 0.9645,
    };
}

/// A damped spring returning the offset onto an edge.
///
/// It is parameterised by response and damping ratio — `SwiftUI`'s
/// `Spring(response:dampingRatio:)` parameterisation: natural angular
/// frequency `ω0 = 2π / response`, damping ratio `ζ`. For a displacement
/// `x0` from the edge and velocity `v0` at its start (`t = 0`):
///
/// - `ζ = 1`: `x(t) = (x0 + (v0 + ω0·x0)·t) · e^(−ω0·t)`
/// - `ζ > 1`: `x(t) = c1·e^(r1·t) + c2·e^(r2·t)`, with
///   `r1,2 = −ω0·(ζ ∓ √(ζ² − 1))`, `c1 = (v0 − r2·x0) / (r1 − r2)`,
///   `c2 = x0 − c1`
/// - `ζ < 1`: `x(t) = e^(−ζ·ω0·t) · (x0·cos(ωd·t) + (v0 + ζ·ω0·x0)/ωd ·
///   sin(ωd·t))`, with `ωd = ω0·√(1 − ζ²)`
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct SpringBack {
    /// The undamped period, in seconds: `ω0 = 2π / response`.
    response: f64,
    /// The damping ratio `ζ`: 1 is critical, above 1 overdamped.
    damping_ratio: f64,
}

impl SpringBack {
    /// Creates a `SpringBack` from its parts.
    #[must_use]
    pub const fn new(response: f64, damping_ratio: f64) -> Self {
        Self {
            response,
            damping_ratio,
        }
    }

    /// The undamped period, in seconds: `ω0 = 2π / response`.
    #[must_use]
    pub const fn response(&self) -> f64 {
        self.response
    }

    /// The damping ratio `ζ`: 1 is critical, above 1 overdamped.
    #[must_use]
    pub const fn damping_ratio(&self) -> f64 {
        self.damping_ratio
    }
}

/// Android `OverScroller`'s spline coefficients.
///
/// The spline's math is ported
/// (`frameworks/base/core/java/android/widget/OverScroller.java`,
/// `SplineScroller`); the platform computes the coefficients for its own
/// display and feel.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct SplineDeceleration {
    /// `SplineScroller`'s `mPhysicalCoeff` — the physical-pixel acceleration
    /// scale the spline's distance and duration derive from, in logical
    /// units per second².
    physical_coeff: f64,
    /// `SplineScroller`'s `mFlingFriction` —
    /// `ViewConfiguration.getScrollFriction()` on Android.
    friction: f64,
}

impl SplineDeceleration {
    /// Creates a `SplineDeceleration` from the platform's physical
    /// coefficient and fling friction.
    #[must_use]
    pub const fn new(physical_coeff: f64, friction: f64) -> Self {
        Self {
            physical_coeff,
            friction,
        }
    }

    /// `SplineScroller`'s `mPhysicalCoeff` — the physical-pixel acceleration
    /// scale the spline's distance and duration derive from, in logical
    /// units per second².
    #[must_use]
    pub const fn physical_coeff(&self) -> f64 {
        self.physical_coeff
    }

    /// `SplineScroller`'s `mFlingFriction` —
    /// `ViewConfiguration.getScrollFriction()` on Android.
    #[must_use]
    pub const fn friction(&self) -> f64 {
        self.friction
    }
}

/// Focused text-input area used for IME activation and candidate-window placement.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct TextInputState {
    /// Left edge of the input field, in logical points.
    x: f64,
    /// Top edge of the input field, in logical points.
    y: f64,
    /// Width of the input field, in logical points.
    width: f64,
    /// Height of the input field, in logical points.
    height: f64,
    /// The field's purpose, which selects the platform's input treatment.
    purpose: TextInputPurpose,
    /// The renderer's count of primary presses on editable targets. A
    /// platform with a soft keyboard shows it when this changes, which is
    /// how a tap on the already-focused field re-opens a dismissed keyboard.
    activation: u64,
}

impl TextInputState {
    /// Creates a `TextInputState` from its parts.
    #[must_use]
    pub const fn new(
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        purpose: TextInputPurpose,
        activation: u64,
    ) -> Self {
        Self {
            x,
            y,
            width,
            height,
            purpose,
            activation,
        }
    }

    /// Left edge of the input field, in logical points.
    #[must_use]
    pub const fn x(&self) -> f64 {
        self.x
    }

    /// Top edge of the input field, in logical points.
    #[must_use]
    pub const fn y(&self) -> f64 {
        self.y
    }

    /// Width of the input field, in logical points.
    #[must_use]
    pub const fn width(&self) -> f64 {
        self.width
    }

    /// Height of the input field, in logical points.
    #[must_use]
    pub const fn height(&self) -> f64 {
        self.height
    }

    /// The field's purpose, which selects the platform's input treatment.
    #[must_use]
    pub const fn purpose(&self) -> TextInputPurpose {
        self.purpose
    }

    /// The renderer's count of primary presses on editable targets. A
    /// platform with a soft keyboard shows it when this changes, which is
    /// how a tap on the already-focused field re-opens a dismissed keyboard.
    #[must_use]
    pub const fn activation(&self) -> u64 {
        self.activation
    }
}

/// Input events emitted by a windowing backend.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum InputEvent {
    /// A pointer button pressed or a contact started.
    PointerDown {
        /// The pointer's stream identifier.
        id: u64,
        /// The pointer's device kind.
        kind: PointerKind,
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
        /// The button that changed.
        button: PointerButton,
    },
    /// A pointer button released or a contact ended.
    PointerUp {
        /// The pointer's stream identifier.
        id: u64,
        /// The pointer's device kind.
        kind: PointerKind,
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
        /// The button that changed.
        button: PointerButton,
    },
    /// A pointer or contact moved.
    PointerMove {
        /// The pointer's stream identifier.
        id: u64,
        /// The pointer's device kind.
        kind: PointerKind,
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
    },
    /// The platform cancelled the pointer stream.
    PointerCancel {
        /// The pointer's stream identifier.
        id: u64,
        /// The pointer's device kind.
        kind: PointerKind,
    },
    /// The pointer moved while a button was held (drag).
    Moved {
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
    },
    /// A scroll wheel or scroll gesture step.
    Scroll {
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
        /// Horizontal scroll delta; winit's sign is positive when the content moves right,
        /// revealing content to the left.
        dx: f32,
        /// Vertical scroll delta; winit's sign is positive when the content moves down,
        /// revealing content above.
        dy: f32,
        /// Whether the deltas are in lines (`true`) or pixels (`false`).
        is_line_delta: bool,
    },
    /// A two-finger trackpad pan gesture.
    TrackpadPan {
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
        /// Horizontal scroll delta; winit's sign is positive when the content moves right,
        /// revealing content to the left.
        dx: f32,
        /// Vertical scroll delta; winit's sign is positive when the content moves down,
        /// revealing content above.
        dy: f32,
        /// The gesture's touch phase.
        phase: TouchPhase,
    },
    /// A trackpad pinch magnification gesture.
    Magnification {
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
        /// The fractional scale change since the previous event; the gesture
        /// engine multiplies the running scale by `1 + delta`.
        delta: f32,
        /// The gesture's touch phase.
        phase: TouchPhase,
    },
    /// A trackpad rotation gesture.
    Rotation {
        /// Horizontal position in logical points.
        x: f32,
        /// Vertical position in logical points.
        y: f32,
        /// The angle change since the previous event, in radians, clockwise
        /// positive in the top-left (y-down) window coordinates.
        delta: f32,
        /// The gesture's touch phase.
        phase: TouchPhase,
    },
    /// Text inserted through a non-key input source.
    TextInput {
        /// The inserted, committed, or composed text.
        text: String,
    },
    /// Text that is the `text` payload of the [`InputEvent::Key`] press
    /// immediately preceding it — the web platform's `keydown` →
    /// `beforeinput` pair, in that order. A press a key handler consumed
    /// suppresses this event at dispatch. Distinct from [`InputEvent::TextInput`],
    /// which carries text with no key origin (synthetic pushes, test
    /// drivers) and is never suppressed.
    KeyText {
        /// The inserted, committed, or composed text.
        text: String,
    },
    /// A key state changed.
    Key {
        /// The logical key.
        key: KeyCode,
        /// The logical key in the W3C UI Events vocabulary — what the layout
        /// and modifiers produce. Unlike `key`, this is never suppressed when
        /// the same keystroke also produces text: an embedded engine needs the
        /// real `keydown` alongside the insertion, exactly as the web does.
        logical_key: keyboard_types::Key,
        /// The physical key in the W3C UI Events vocabulary — where it sits on
        /// the keyboard, independent of layout.
        physical_code: keyboard_types::Code,
        /// Whether the platform generated this press by auto-repeat.
        repeat: bool,
        /// Whether the key went down (`Pressed`) or came up (`Released`).
        state: KeyState,
        /// The modifier state at the moment of the event.
        modifiers: Modifiers,
    },
    /// A focus-change replay released a key that was held: winit resends
    /// every held key as a synthetic release when the window loses focus
    /// (on X11, at `XI_FocusOut`). The press it belonged to is aborted, not
    /// completed — the armed keyboard activation and its pressed affordance
    /// come down without firing an action, so a real release arriving later
    /// finds nothing stale left to activate.
    KeyboardCancel,
    /// The platform's paste command targeted the focused content, carrying
    /// the pasteboard's text: what a host whose text system turns the paste
    /// shortcut into a command (`UIKit`'s `paste:`) delivers in place of the
    /// shortcut's key press and release.
    Paste {
        /// The pasteboard's text.
        text: String,
    },
    /// The modifier set changed; carries the new [`Modifiers`].
    ModifiersChanged(Modifiers),
    /// An IME composition is in progress; carries the pre-edit text.
    ImePreedit {
        /// The inserted, committed, or composed text.
        text: String,
        /// Caret offset within `text`, in bytes, when the platform reports one.
        caret: Option<usize>,
    },
    /// The IME committed text.
    ImeCommit {
        /// The inserted, committed, or composed text.
        text: String,
    },
    /// IME input was disabled for the focused target.
    ImeDisabled,
    /// The window's logical size changed.
    Resize {
        /// New logical width, in pixels.
        width: u32,
        /// New logical height, in pixels.
        height: u32,
    },
    /// The OS window gained (`true`) or lost (`false`) focus.
    ///
    /// This is the window's own activation, not a focus move inside it:
    /// keyboard focus stays where it was, and the surface holding it is
    /// told focus left and returned so it can report the transition (a
    /// terminal's DECSET 1004 focus tracking, for one).
    Focused(bool),
    /// The window server reports the window's maximized flag — carried with
    /// the `Resized` a chrome-driven maximize or restore produces, so the
    /// app-side `Window::state` binding tracks the real window instead of
    /// drifting when the user toggles maximization through the titlebar.
    Maximized(bool),
    /// The user asked the OS to close the window.
    CloseRequested,
    /// One file of an OS file drag is hovering the window (winit
    /// `WindowEvent::HoveredFile`). winit emits one event per file of the
    /// drag; the runner collects them into the drag's single `Files`
    /// payload.
    FileHovered {
        /// Path of the dragged or dropped file.
        path: PathBuf,
    },
    /// An OS file drag left the window or ended without a drop (winit
    /// `WindowEvent::HoveredFileCancelled`).
    FileHoverCancelled,
    /// One file of an OS file drag was dropped on the window (winit
    /// `WindowEvent::DroppedFile`). winit emits one event per file of the
    /// drop.
    FileDropped {
        /// Path of the dragged or dropped file.
        path: PathBuf,
    },
    /// A system back gesture, or a discrete back invocation such as the
    /// platform back button.
    BackNavigation(BackNavigation),
}

/// Which screen edge a system back gesture started from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "closed: a back gesture starts from the left edge, the right edge, or no edge"
)]
pub enum BackEdge {
    /// The gesture started at the leading edge.
    Left,
    /// The gesture started at the trailing edge.
    Right,
    /// The gesture has no swipe edge.
    ///
    /// A back button that still drives the predictive-back animation reports
    /// this. The pop does not depend on an edge.
    None,
}

/// One phase of a system back gesture or a discrete back invocation.
///
/// A predictive gesture is `Started`, zero or more `Progressed` reports, then
/// either `Cancelled` or `Invoked`. A back button may begin that gesture with
/// [`BackEdge::None`], or, on a platform that has no progress to report,
/// deliver `Invoked` alone.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum BackNavigation {
    /// The platform began a predictive back gesture from `edge`.
    Started {
        /// The edge the gesture started from.
        edge: BackEdge,
    },
    /// The gesture's progress, in `0..=1`, as the platform reports it.
    Progressed {
        /// Progress from the gesture's start (`0`) toward a commit (`1`).
        progress: f64,
    },
    /// The platform cancelled the gesture.
    Cancelled,
    /// The platform committed the gesture, or a back button was pressed.
    Invoked,
}

/// Errors raised by surface acquisition/presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SurfaceError {
    /// Surface acquisition timed out waiting for the next frame.
    Timeout,
    /// The surface is fully occluded and produced no frame.
    Occluded,
    /// The surface configuration is stale and must be reapplied.
    Outdated,
    /// The surface was lost and must be recreated.
    Lost,
    /// The surface failed validation against the requested configuration.
    Validation,
}

impl core::fmt::Display for SurfaceError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Timeout => "surface acquisition timed out",
            Self::Occluded => "surface is occluded",
            Self::Outdated => "surface configuration is outdated",
            Self::Lost => "surface was lost",
            Self::Validation => "surface acquisition failed validation",
        })
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl std::error::Error for SurfaceError {}

/// A frame acquired from a host-presented surface, such as
/// [`OffscreenSurface::acquire`].
#[derive(Debug)]
#[non_exhaustive]
#[cfg(hydrolysis_gpu_painter)]
pub enum SurfaceFrame {
    /// An offscreen render target: the frame already lives in a texture.
    Offscreen {
        /// The texture holding the rendered frame.
        texture: wgpu::Texture,
        /// A view of `texture` to render into or read from.
        view: wgpu::TextureView,
    },
    /// A host-configured platform surface frame (Linux Wayland/X11 and Windows
    /// `DirectComposition`). The Apple hosts are engine-presented and acquire no
    /// frame.
    #[cfg(any(hydrolysis_linux, hydrolysis_win32))]
    Window {
        /// The surface texture this frame was acquired into; presenting it
        /// queues the frame for display.
        output: wgpu::SurfaceTexture,
        /// A view of `texture` to render into or read from.
        view: wgpu::TextureView,
    },
}

#[cfg(hydrolysis_gpu_painter)]
impl SurfaceFrame {
    #[must_use]
    /// The frame's texture, whichever presentation form it took.
    pub const fn texture(&self) -> &wgpu::Texture {
        match self {
            Self::Offscreen { texture, .. } => texture,
            #[cfg(any(hydrolysis_linux, hydrolysis_win32))]
            Self::Window { output, .. } => &output.texture,
        }
    }

    #[must_use]
    /// A view of the frame's texture.
    pub const fn view(&self) -> &wgpu::TextureView {
        match self {
            Self::Offscreen { view, .. } => view,
            #[cfg(any(hydrolysis_linux, hydrolysis_win32))]
            Self::Window { view, .. } => view,
        }
    }
}

#[cfg(any(hydrolysis_linux, hydrolysis_win32))]
#[cfg(hydrolysis_gpu_painter)]
pub fn acquire_surface_texture(
    surface: &wgpu::Surface<'_>,
) -> Result<wgpu::SurfaceTexture, SurfaceError> {
    match surface.get_current_texture() {
        wgpu::CurrentSurfaceTexture::Success(output)
        | wgpu::CurrentSurfaceTexture::Suboptimal(output) => Ok(output),
        wgpu::CurrentSurfaceTexture::Timeout => Err(SurfaceError::Timeout),
        wgpu::CurrentSurfaceTexture::Occluded => Err(SurfaceError::Occluded),
        wgpu::CurrentSurfaceTexture::Outdated => Err(SurfaceError::Outdated),
        wgpu::CurrentSurfaceTexture::Lost => Err(SurfaceError::Lost),
        wgpu::CurrentSurfaceTexture::Validation => Err(SurfaceError::Validation),
    }
}

/// The GPU handles and drawable size every presentation surface carries.
///
/// Whichever way a surface's frame reaches the display — a host-acquired
/// [`SurfaceProvider`] or the macOS winit engine target — the pump, the
/// resize path and the frame's engine consume only this; acquire, copy and
/// present exist only on the host-acquired kind.
#[cfg(hydrolysis_gpu_painter)]
pub trait PresentationSurface {
    /// The wgpu device this surface renders through.
    fn device(&self) -> &wgpu::Device;
    /// The submission queue this surface renders through.
    fn queue(&self) -> &wgpu::Queue;
    /// The device generation this surface renders on: its device-creation
    /// chain and the engine created on it.
    fn generation(&self) -> &GpuGeneration;
    /// Reports this surface's device lost; taken when the device was opened.
    fn device_loss(&self) -> &DeviceLoss {
        self.generation().loss()
    }
    /// The surface's current pixel size `(width, height)`.
    fn size(&self) -> (u32, u32);
    /// Reconfigures the surface for a new pixel size.
    fn resize(&mut self, width: u32, height: u32);
    /// Restores the surface's device generation after a driver-reported
    /// loss: re-runs the device request on the surface's own context,
    /// adopts the new generation and reconfigures the presentation target.
    /// The pump calls it at the head of every render frame
    /// (water-rs/waterui#2742). The default does nothing, for surfaces
    /// whose recreation cannot run synchronously — the browser surface
    /// recovers inside its async render path instead.
    ///
    /// # Errors
    /// [`DeviceLostError`] once [`MAX_UNPRODUCTIVE_LOSSES`] consecutive
    /// generations died before presenting: the error names every recorded
    /// loss and the dead generation is kept — a permanently failing device
    /// is a terminal failure of the surface, never an infinite retry.
    fn ensure_live(&mut self) -> Result<(), DeviceLostError> {
        Ok(())
    }
}

/// Rendering surface abstraction consumed by hydrolysis runner/renderer:
/// the host-acquired kind, whose frame the pump acquires, renders into and
/// presents.
#[cfg(hydrolysis_gpu_painter)]
pub trait SurfaceProvider: PresentationSurface {
    /// Acquires the next frame, or reports why none could be presented into.
    ///
    /// # Errors
    /// Returns [`SurfaceError`] when the surface is lost, the device timed
    /// out, or the surface is out of date and must be reconfigured.
    fn acquire(&mut self) -> Result<SurfaceFrame, SurfaceError>;
    /// Presents an acquired frame to the surface.
    fn present(&mut self, frame: SurfaceFrame);
    /// Updates content before acquiring a frame. Fixed-format targets keep their format.
    fn set_content_range(&mut self, _range: cherenkov_gpu::interop::ColorRange) {}
    /// The surface's texture format.
    fn format(&self) -> wgpu::TextureFormat;
    /// The alpha convention the pixels written into this surface's textures
    /// are presented with — the engine's `surface_output_alpha` verdict for
    /// the surface's configured `CompositeAlphaMode`. Offscreen/readback
    /// targets have no compositor and keep their straight-alpha bytes, so
    /// the default is [`cherenkov_gpu::interop::OutputAlpha::Straight`].
    fn output_alpha(&self) -> cherenkov_gpu::interop::OutputAlpha {
        cherenkov_gpu::interop::OutputAlpha::Straight
    }
    /// The display's HDR headroom — the brightest white the surface
    /// presents, relative to SDR white. The default, 1.0, is an SDR
    /// target's; a window surface reports the headroom its output
    /// negotiation sampled.
    fn display_headroom(&self) -> f32 {
        1.0
    }
    /// The colour encoding the present pass writes into this surface's
    /// textures. A surface configured with `SurfaceColorSpace::Auto` derives
    /// it from its format; one that negotiated its colour space reports that
    /// space's encoding.
    fn output_color(&self) -> cherenkov_gpu::interop::OutputColor {
        crate::engine::format_output_color(self.format())
    }
}

/// The window object the engine presents an Apple window on: it builds the
/// `cherenkov_gpu::WindowTarget` over the window's view, which captures the
/// view's layer on the main thread.
#[cfg(hydrolysis_apple_engine_window)]
#[cfg(hydrolysis_gpu_painter)]
pub trait EngineWindowHandle {
    /// The engine target presenting on this window at `size` (physical
    /// pixels), before the host's output request is applied.
    fn window_target(&self, size: (u32, u32)) -> cherenkov_gpu::WindowTarget;
}

/// What an engine-presented frame of an Apple window renders through: the
/// window the engine's `cherenkov_gpu::WindowTarget` presents on, and the
/// window's engine-surface slot, created on the first frame and replaced
/// when its device chain or transparency no longer matches.
#[cfg(hydrolysis_apple_engine_window)]
#[cfg(hydrolysis_gpu_painter)]
pub struct EngineWindowTarget<'a> {
    /// The window the engine presents on.
    pub(crate) window: &'a dyn EngineWindowHandle,
    /// The window's engine surface and mount, owned by the window's surface.
    pub(crate) window_slot: &'a mut Option<
        crate::renderer::CherenkovWindow<
            crate::engine::WindowCherenkovSurface,
            crate::text::ParleyEngine,
        >,
    >,
    /// Whether the window composites with what lies behind it.
    pub(crate) transparent: bool,
    /// Creation-time presentation policy (`present_mode` + `color_space`).
    pub(crate) presentation: WindowPresentation,
    /// Whether the window crossed displays since the previous frame.
    pub(crate) display_moved: bool,
}

/// A surface the engine presents on an Apple window itself: it hands the
/// frame its render inputs and the engine window target, and the engine
/// acquires the drawable and presents inside the render.
#[cfg(hydrolysis_apple_engine_window)]
#[cfg(hydrolysis_gpu_painter)]
pub trait EnginePresented: PresentationSurface {
    /// The frame's render inputs and the engine target it presents
    /// through. Taking the target consumes a pending display move, so the
    /// engine hears of each move exactly once.
    fn render_targets(
        &mut self,
        display_scale: f64,
        base_color: cherenkov_record::WorkingColor,
    ) -> (
        crate::renderer::FrameRenderTarget<'_>,
        EngineWindowTarget<'_>,
    );
}

#[cfg(all(target_os = "android", hydrolysis_gpu_painter))]
pub struct PendingAndroidWindow {
    pub task: executor_core::async_task::AsyncTask<
        Result<crate::engine::AndroidCherenkovSurface, crate::renderer::FrameError>,
    >,
    pub display_scale: f64,
    pub base_color: cherenkov_record::WorkingColor,
}

/// Android's engine-presented window, owned by its `SurfaceView` attachment.
#[cfg(target_os = "android")]
#[cfg(hydrolysis_gpu_painter)]
pub struct EngineAndroidTarget<'a> {
    pub(crate) pending: &'a mut Option<PendingAndroidWindow>,
    pub(crate) executor: &'a crate::runner::host_executor::AndroidExecutor,
    pub window: &'a ndk::native_window::NativeWindow,
    pub window_slot: &'a mut Option<
        crate::renderer::CherenkovWindow<
            crate::engine::AndroidCherenkovSurface,
            crate::text::ParleyEngine,
        >,
    >,
    /// Whether the window's planes composite with what lies behind it —
    /// `SurfaceControlTarget::transparent` when the engine surface is created.
    pub transparent: bool,
    /// Where the engine surface hands frames that changed its bands
    /// (water-rs/waterui#2225).
    pub band_commits: &'a std::sync::mpsc::Sender<cherenkov_gpu::interop::android::BandCommit>,
}

/// The window's platform safe area in logical units.
///
/// This is the *container* region of the safe-area contract (layout-spec.md
/// §7.1): the insets the host reports for system chrome (status bar,
/// navigation bar, display cutout, window chrome), never the keyboard.
///
/// The host owns the binding: it writes the container insets on every
/// change, and the windowed pipeline lays the root content out inside the
/// union of the two regions while `waterui_layout::safe_area::IgnoreSafeArea`
/// content reaches through the regions and edges it names. The binding lives
/// in the session environment so an update re-lays out through the ordinary
/// input path; hosts with no unsafe regions simply never install one.
#[derive(Debug, Clone)]
pub struct WindowSafeArea(pub nami::Binding<waterui_layout::padding::EdgeInsets>);

/// The window's *keyboard* region in logical units.
///
/// This is the inset the host reports for the software keyboard and other
/// input-method surfaces, a separate safe-area region from [`WindowSafeArea`]
/// (layout-spec.md §7.1).
///
/// The binding rides the same subscription path as `WindowSafeArea`: a host
/// write on it re-lays the window out per frame, which is how a keyboard
/// animating with the platform's own animation reaches the layout — a host
/// that reports every animation frame animates the layout too. Layout
/// resolves it per edge as the deeper of the two regions: a scroll surface
/// whose bottom touches it extends through it and scrolls a focused field
/// clear of the keyboard band (layout-spec.md §7.1).
#[derive(Debug, Clone)]
pub struct WindowKeyboardArea(pub nami::Binding<waterui_layout::padding::EdgeInsets>);

/// Checks the app's `Window::frame` binding carries finite components on
/// all four fields. The binding is a trust boundary — a NaN or infinite
/// frame is a contract violation by the app, reported at the read rather than
/// quietly repaired deeper in the geometry path; each non-finite component
/// then reads as `0.0`.
pub fn validated_window_frame(frame: waterui_core::layout::Rect) -> waterui_core::layout::Rect {
    let finite = |field: &str, value: f32| {
        if value.is_finite() {
            value
        } else {
            contract_violation!(
                "hydrolysis runner: Window::frame.{field} must be finite, got {value}; it reads as 0"
            );
            0.0
        }
    };
    waterui_core::layout::Rect::new(
        waterui_core::layout::Point::new(finite("x", frame.x()), finite("y", frame.y())),
        waterui_core::layout::Size::new(
            finite("width", frame.width()),
            finite("height", frame.height()),
        ),
    )
}

/// Window host-services contract consumed by hydrolysis runner: window
/// metrics, property application, input delivery, redraw wakeup, IME state
/// sync and cursor chrome.
///
/// This contract carries no GPU objects — a host satisfies it without a
/// wgpu device, a presentation surface or a render thread. A Cherenkov
/// painter's presentation attachment is the separate, crate-internal
/// `PaintedWindow` boundary: only window types that implement it can drive the frame pump,
/// so a host that stays `PlatformWindow`-only can never hand the runner a
/// surface.
pub trait PlatformWindow: 'static {
    /// The drawable content area in physical pixels.
    ///
    /// Window metrics are host state: layout bounds, the semantic tree and
    /// DPI all come from here, never from a presentation attachment, so a
    /// host answers correctly before any surface exists and while it is
    /// between surface generations.
    fn content_size(&self) -> (u32, u32);
    /// Applies the window's declarative properties to the platform window.
    fn apply_properties<C, T>(&mut self, window: &WuiWindow<C, T>);
    /// Applies the window's effective content-size limits (logical units).
    ///
    /// The minimum is the content's layout minimum, overridden by an explicit
    /// `Window::min_size`. The maximum stays `None` — resizable and
    /// maximizable — unless the app pins `Window::max_size`: content never
    /// contributes a maximum, since content that does not stretch on an axis
    /// is laid out inside a larger offer per the layout spec rather than
    /// capping the window. A `+∞` component inside an explicit `Some` max is
    /// the app's per-axis unbounded — treat it as "no bound on that axis".
    /// Targets without per-window runtime size limits
    /// (offscreen surfaces, web canvases, fixed embedded displays) keep this
    /// default no-op.
    fn set_size_limits(
        &mut self,
        min: Option<waterui_core::layout::Size>,
        max: Option<waterui_core::layout::Size>,
    ) {
        let _ = (min, max);
    }
    /// Whether this window acts on content-derived size limits.
    ///
    /// Deriving them costs four extra whole-tree measure passes per frame, so a
    /// surface that cannot resize to fit its content — offscreen capture, an
    /// embedded GPU host, a fixed-size shell — leaves this `false` and never pays
    /// for them. Defaults to `false` alongside the no-op [`Self::set_size_limits`].
    fn applies_size_limits(&self) -> bool {
        false
    }
    /// Makes the window transparent or opaque to the compositor, following
    /// a window background that switches between a translucent colour and an
    /// opaque one after the window exists.
    ///
    /// Targets whose presentation has no composite alpha to switch —
    /// offscreen surfaces keep their straight alpha regardless, and web and
    /// embedded hosts present into a fixed surface — keep this default no-op.
    fn set_transparent(&mut self, transparent: bool) {
        let _ = transparent;
    }
    /// Drains the input events queued since the last drain.
    fn drain_events(&mut self) -> Vec<InputEvent>;
    /// Requests that the window be repainted.
    fn request_redraw(&self);
    /// Updates the window's active refresh-rate vote (`None` when idle or hidden).
    fn set_frame_rate_vote(&self, vote: Option<FrameRate>) {
        let _ = vote;
    }
    /// The wake the window's frame signals fire when a frame request lands
    /// on an idle handle — the mechanism that schedules a frame for a
    /// state change made outside one (an executor drain, a platform-view
    /// callback, an accessibility action).
    ///
    /// The runner installs the returned closure once at mount; afterwards
    /// the first `request_*`/`mark_*` that transitions the signals from no
    /// pending request to some pending request runs it, and the pump's
    /// `take_*` drains re-arm it. The closure must ask the host's own
    /// scheduler for a frame of this window — a winit `RedrawWindow` user
    /// event, a browser rAF request, a Choreographer post — and may
    /// suppress the post while the window is occluded, where the request
    /// stays armed for the frame visibility restores.
    ///
    /// A runner that is pumped explicitly — headless, the semantic test
    /// runtime, offscreen capture — returns a closure that does nothing:
    /// its requests are consumed by the next explicit pump instead.
    fn frame_wake(&self) -> Rc<dyn Fn()>;
    /// The window's logical-points-per-pixel scale factor.
    fn scale_factor(&self) -> f64;
    /// The refresh rate (Hz) of the display this window is on, if known.
    ///
    /// Drives the game-engine continuous-render frame budget and the diagnostics
    /// slow-frame threshold. Returns `None` on headless/offscreen/web paths with no
    /// monitor information, where the renderer falls back to its default pacing.
    fn refresh_rate_hz(&self) -> Option<f64> {
        None
    }
    /// The pointer's live position in this window's logical units, when the
    /// host can answer.
    ///
    /// OS file-drop events carry no coordinates, and a platform that
    /// suppresses cursor events while an external drag owns the pointer —
    /// the OLE grab on Windows, `NSDraggingSession` on macOS — leaves the
    /// event stream's last position stale exactly when a drop needs it. The
    /// runner asks the host where the pointer actually is when a file event
    /// arrives; hosts that cannot report it (Wayland, offscreen surfaces)
    /// return `None` and the dispatch falls back to the last position the
    /// stream delivered.
    fn pointer_position(&self) -> Option<(f32, f32)> {
        None
    }
    /// Whether the host reports the window cannot be seen right now:
    /// minimized, fully occluded, backgrounded, or without a surface to
    /// present into. The runner parks the frame pump while this holds —
    /// no frames, no wakes, no GPU-content pulls — and unparks it on the
    /// first report that flips back.
    ///
    /// The default `false` is the explicit gap: a host with no visibility
    /// signal keeps pumping rather than guessing, which is what the
    /// contract requires — a platform without a signal is documented,
    /// never polled.
    fn is_occluded(&self) -> bool {
        false
    }
    /// The window's touch-drag scroll gesture parameters: the platform's
    /// own slop, fling velocity bounds and deceleration coefficients, by
    /// value — the renderer carries no defaults for them.
    ///
    /// Every host returns the values its touch input runs under; a host
    /// that publishes no parameters of its own reports
    /// [`TouchScrollConfig::for_platform`] for the system it runs on.
    /// `None` is only the window
    /// that genuinely cannot have them yet — the Android host before its
    /// first metrics push — and a `PointerKind::Touch` press arriving
    /// while it holds is a host bug the renderer panics on.
    fn touch_scroll_config(&self) -> Option<TouchScrollConfig>;
    /// The pointer and keyboard conventions the platform defines and its
    /// user can change — the double-click interval and distance, the paste
    /// shortcut. Read afresh with every input batch, so a setting changed
    /// while the app runs applies to the next press.
    ///
    /// A host with no platform settings of its own reports its system
    /// family's data defaults.
    fn input_conventions(&self) -> InputConventions;
    /// Pushes the focused text input's state to the platform IME.
    fn sync_text_input_state(&mut self, state: Option<TextInputState>);
    /// Sets the cursor image the window displays.
    fn set_cursor_style(&mut self, style: CursorStyle);
}

/// A Cherenkov painter's presentation attachment: a [`PlatformWindow`] whose
/// content one of the Cherenkov backends draws into its presentation.
///
/// This is the compile-time painter boundary — the windowed frame pump is
/// generic over this trait, so a presentation exists only where a painter
/// attached one. A host implementing only [`PlatformWindow`] has no surface
/// to give the pump, and the Cherenkov render path is unreachable for it.
///
/// How the frame reaches the display is the associated `Presentation`
/// type. On the GPU painter it is a `PresentationSurface`: a
/// `SurfaceProvider` — the pump acquires, renders into and presents each
/// frame — for every surface except the macOS winit window, whose
/// `cherenkov_gpu::WindowTarget` presents inside `Engine::render`. The
/// acquire and present calls that kind lacks are missing from its type, not
/// asserted away at run time. On the CPU painter it is the framebuffer
/// target (`RasterOffscreen`). The headless window's presentation is
/// whichever of the two its runtime's `OffscreenPainter` selected.
#[cfg(hydrolysis_cherenkov)]
pub trait PaintedWindow: PlatformWindow {
    /// How this window's frames are presented.
    type Presentation: crate::runner::window::PaintedFrame;
    /// The presentation this window renders into.
    fn surface(&mut self) -> &mut Self::Presentation;
    /// Returns a thread-safe wake bridge for content the engine runs between
    /// the renderer's own frames.
    ///
    /// Windowed platforms override this when their native window can be woken
    /// from another thread. Offscreen and single-threaded hosts may keep the
    /// default and rely on their explicit render pump.
    fn host_redraw_handle(&self) -> Option<crate::renderer::HostRedraw> {
        None
    }

    /// Asks the compositor to blur what lies behind the window at the
    /// material level's measured blur, or stops asking (`None`). A target
    /// with no compositor blur keeps this default no-op.
    fn set_blur_behind(&mut self, level: Option<crate::renderer::material::BehindWindowLevel>) {
        let _ = level;
    }

    /// Whether the host matches chrome of its own to the colour the
    /// content paints along the window's top edge. When it does, the
    /// runner reports that colour for every presented frame through
    /// [`Self::set_top_edge_color`]; otherwise it never computes it.
    const SAMPLES_TOP_EDGE: bool = false;

    /// The colour the presented frame shows along the window's top edge
    /// ([`HydrolysisRenderer::top_edge_color`](crate::renderer::HydrolysisRenderer::top_edge_color)),
    /// reported when [`Self::SAMPLES_TOP_EDGE`] is set.
    fn set_top_edge_color(&mut self, color: cherenkov_record::WorkingColor) {
        let _ = color;
    }
}

/// The adapter, device and queue an [`OffscreenSurface`] renders on.
///
/// A wgpu device is a heavyweight, driver-allocated resource, and on a machine
/// whose only adapter is a software rasterizer it is heavyweight in *system*
/// memory too. A process that builds one offscreen surface — a snapshot, a
/// preview, a `waterui-testing` host — pays for exactly one and never notices.
/// A process that builds hundreds, because it measures a fresh runtime per
/// sample, pays hundreds of times and exhausts the machine.
///
/// Such a caller creates one context and hands a clone to every surface. The
/// device is shared; everything a measurement is actually about — the view
/// tree, the renderer, the retained scene — is still built fresh per surface.
///
/// This owns the device to the end of the last clone's life, so it drains it on
/// the way out — see `drain_device_before_teardown`. Every headless test builds
/// one of these, and on a runner without a GPU they were the ones dying on drop.
///
/// Each device generation owns its Cherenkov engine, created when the
/// generation opens, so the context is main-thread state.
#[derive(Clone, Debug)]
#[cfg(hydrolysis_gpu_painter)]
pub struct OffscreenGpuContext {
    /// Shared so the device is drained once, when the last surface using it
    /// goes away. `drain_device_before_teardown` blocks until the device is
    /// idle with no timeout, so running it per clone would make every surface's
    /// drop wait out the work of every *other* surface still on that device.
    inner: Rc<OffscreenGpuContextInner>,
}

#[derive(Debug)]
#[cfg(hydrolysis_gpu_painter)]
struct OffscreenGpuContextInner {
    /// The live device generation and its recovery budget; surfaces adopt
    /// a clone of it and this swaps it after a loss.
    gpu: RecoverableGpu,
    /// The backend mask the context's instance was created on — the tier
    /// its probe found an adapter in, so recreation probes the same
    /// instance, never a new one.
    #[cfg(not(target_arch = "wasm32"))]
    backends: wgpu::Backends,
    /// The engine configuration every generation of this context opens its
    /// engine with; the generation fills in the device and pipeline cache.
    #[cfg(not(target_arch = "wasm32"))]
    engine_config: cherenkov_gpu::GpuConfig,
}

/// One id per device creation chain — instances, adapters, devices and
/// queues are only shared inside one.
#[cfg(hydrolysis_gpu_painter)]
static NEXT_GPU_CONTEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[cfg(hydrolysis_gpu_painter)]
pub fn next_gpu_context_id() -> u64 {
    NEXT_GPU_CONTEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[cfg(hydrolysis_gpu_painter)]
impl Drop for OffscreenGpuContextInner {
    fn drop(&mut self) {
        let generation = self.gpu.generation();
        // Join the offscreen engine's render thread before draining the device
        // so no detached worker outlives `HeadlessRuntime` into process exit
        // and races graphics-driver teardown (water-rs/waterui#4882).
        #[cfg(not(target_arch = "wasm32"))]
        generation.engine().engine.shutdown_and_join();
        crate::platform::drain_device_before_teardown(
            &generation.gpu_context().shared_device.device,
        );
    }
}

/// The host step an offscreen context's adapter and device requests are
/// reported under.
#[cfg(hydrolysis_gpu_painter)]
const OFFSCREEN_CONTEXT: &str = "hydrolysis offscreen surface";

#[cfg(hydrolysis_gpu_painter)]
impl OffscreenGpuContext {
    /// Lets the device release everything dropped since the last call.
    ///
    /// Non-blocking: it processes the destruction queue rather than waiting for
    /// the device to go idle. Call it once the renderer and surface that used
    /// this device are both gone — a process that builds and drops many of them
    /// in sequence otherwise keeps every one of their allocations outstanding
    /// until the device itself is torn down.
    pub fn reclaim(&self) {
        let generation = self.inner.gpu.generation();
        reclaim_device(&generation.gpu_context().shared_device.device);
    }

    /// Requests a context on the adapter `WaterUI` would render an application on.
    ///
    /// Every non-`Noop` adapter is eligible and hardware ranks first, so a
    /// software adapter is used only when the host has no hardware GPU (or
    /// `WATER_HYDROLYSIS_FORCE_FALLBACK_ADAPTER` is set).
    ///
    /// # Errors
    /// [`GpuUnavailable`] when the host has no eligible adapter at all, the
    /// adapter refuses the device, or the engine cannot be created on it.
    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            clippy::future_not_send,
            reason = "the browser uses the page event loop; wgpu handles' Send bound varies with Cargo feature unification"
        )
    )]
    pub async fn new() -> Result<Self, GpuUnavailable> {
        Self::with_engine_config(cherenkov_gpu::GpuConfig::default()).await
    }

    /// [`Self::new`] whose generations create their engines with `config`
    /// (device and pipeline cache filled in per generation).
    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            clippy::future_not_send,
            reason = "the browser uses the page event loop; wgpu handles' Send bound varies with Cargo feature unification"
        )
    )]
    async fn with_engine_config(
        engine_config: cherenkov_gpu::GpuConfig,
    ) -> Result<Self, GpuUnavailable> {
        let (instance, adapter, backends) = request_instance_and_adapter(OFFSCREEN_CONTEXT).await?;
        Self::on_adapter(
            OFFSCREEN_CONTEXT,
            &instance,
            &adapter,
            backends,
            engine_config,
        )
        .await
    }

    /// Opens the context, its first generation and that generation's engine
    /// on an adapter `instance` produced over `backends`, for the host step
    /// `context` — the tail of [`Self::with_engine_config`], and of the
    /// offscreen painter selection that probed the adapter itself.
    ///
    /// # Errors
    /// [`GpuUnavailable`] when the adapter refuses the device or the engine
    /// cannot be created on it.
    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            clippy::future_not_send,
            reason = "the browser uses the page event loop; wgpu handles' Send bound varies with Cargo feature unification"
        )
    )]
    async fn on_adapter(
        context: &'static str,
        instance: &wgpu::Instance,
        adapter: &wgpu::Adapter,
        backends: wgpu::Backends,
        engine_config: cherenkov_gpu::GpuConfig,
    ) -> Result<Self, GpuUnavailable> {
        // A native context keeps the configuration for the generations a
        // lost device's recreation opens; wasm cannot rebuild one.
        #[cfg(target_arch = "wasm32")]
        let _ = backends;
        #[cfg(target_arch = "wasm32")]
        let generation = Self::open_device(context, instance, adapter, engine_config).await?;
        #[cfg(not(target_arch = "wasm32"))]
        let generation =
            Self::open_device(context, instance, adapter, engine_config.clone()).await?;

        Ok(Self {
            inner: Rc::new(OffscreenGpuContextInner {
                gpu: RecoverableGpu::new(generation),
                #[cfg(not(target_arch = "wasm32"))]
                backends,
                #[cfg(not(target_arch = "wasm32"))]
                engine_config,
            }),
        })
    }

    /// Blocking [`Self::new`], for synchronous hosts and test harnesses.
    ///
    /// # Errors
    /// [`GpuUnavailable`], as [`Self::new`].
    #[cfg(any(test, feature = "testing"))]
    pub fn new_blocking() -> Result<Self, GpuUnavailable> {
        pollster::block_on(Self::new())
    }

    /// [`Self::new_blocking`] for a test host, which cannot run without a
    /// GPU.
    ///
    /// # Panics
    /// Panics naming the [`GpuUnavailable`] when the host has no GPU
    /// Hydrolysis can render on.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn for_tests() -> Self {
        Self::new_blocking().expect("hydrolysis test host: no GPU Hydrolysis can render on")
    }

    /// [`Self::for_tests`] whose generations create their engines with
    /// `engine_config` — a test that reads the engine's diagnostics sinks
    /// configures them here.
    ///
    /// # Panics
    /// As [`Self::for_tests`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn for_tests_with_engine_config(engine_config: cherenkov_gpu::GpuConfig) -> Self {
        pollster::block_on(Self::with_engine_config(engine_config))
            .expect("hydrolysis test host: no GPU Hydrolysis can render on")
    }

    /// The context's live generation and its recovery budget, for tests
    /// that drive a recovery streak directly.
    #[cfg(test)]
    pub(crate) fn recoverable(&self) -> &RecoverableGpu {
        &self.inner.gpu
    }

    /// Opens the context's device generation on `adapter`, with its engine:
    /// the shared tail of the first request and of a lost device's
    /// recreation.
    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            clippy::future_not_send,
            reason = "the browser uses the page event loop; the engine's Rc handles never cross a thread"
        )
    )]
    async fn open_device(
        context: &'static str,
        instance: &wgpu::Instance,
        adapter: &wgpu::Adapter,
        engine_config: cherenkov_gpu::GpuConfig,
    ) -> Result<GpuGeneration, GpuUnavailable> {
        let required_limits = required_device_limits(adapter);
        // PIPELINE_CACHE is requested wherever the adapter has it: without the
        // feature `create_pipeline_cache` errors, so the persistent store in
        // `pipeline_cache.rs` can only exist when it was requested here.
        // PASSTHROUGH_SHADERS loads the engine's precompiled fixed shaders on
        // Metal and Vulkan (water-rs/cherenkov#57); adapters that lack it get
        // the same hard Engine::new failure the engine documents.
        #[cfg(not(feature = "frame-profile"))]
        let required_features = required_media_features(adapter)?
            | (adapter.features()
                & (wgpu::Features::PIPELINE_CACHE | wgpu::Features::PASSTHROUGH_SHADERS));
        // The frame profiler timestamps GPU work through timestamp queries
        // written between submits, which needs both timestamp features;
        // request them where the adapter has them and report absent where it
        // does not — the feature never fails a device request over this.
        #[cfg(feature = "frame-profile")]
        let required_features = required_media_features(adapter)?
            | (adapter.features()
                & (wgpu::Features::TIMESTAMP_QUERY
                    | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS
                    | wgpu::Features::PIPELINE_CACHE
                    | wgpu::Features::PASSTHROUGH_SHADERS));
        let (device, queue) = open_engine_device(
            adapter,
            &wgpu::DeviceDescriptor {
                label: Some("hydrolysis-offscreen-device"),
                required_features,
                required_limits,
                memory_hints: cherenkov_gpu::interop::memory_hints(adapter.get_info().backend),
                experimental_features: wgpu::ExperimentalFeatures::default(),
                trace: wgpu::Trace::default(),
            },
        )
        .await
        .map_err(|source| GpuUnavailable::Device {
            context,
            adapter: adapter.get_info().name,
            source,
        })?;
        let context_id = next_gpu_context_id();
        let shared_device = cherenkov_gpu::interop::SharedDevice {
            instance: instance.clone(),
            adapter: adapter.clone(),
            device,
            queue,
        };
        crate::engine::engine_await!(GpuGeneration::open(
            DeviceLoss::observe(shared_device, context_id),
            engine_config,
        ))
    }

    /// Re-runs the context's adapter pick, device open and engine creation
    /// on `instance` — the lost generation's own — so a recreated device
    /// keeps the surface objects and resources the chain already holds
    /// (water-rs/waterui#2742).
    #[cfg(not(target_arch = "wasm32"))]
    #[expect(
        clippy::future_not_send,
        reason = "the generation's engine is main-thread Rc state; the caller drives this future with pollster::block_on on its own thread"
    )]
    async fn recreate(&self, instance: &wgpu::Instance) -> Result<GpuGeneration, String> {
        const CONTEXT: &str = "hydrolysis offscreen surface";
        let (adapter, inspected) =
            probe_adapters(instance, None, CONTEXT, self.inner.backends).await;
        let adapter = adapter.ok_or_else(|| {
            format!(
                "no surface-compatible adapter on the live instance \
                 (inspected: {})",
                inspected.join("; ")
            )
        })?;
        Self::open_device(
            CONTEXT,
            instance,
            &adapter,
            self.inner.engine_config.clone(),
        )
        .await
        .map_err(|error| format!("{:#}", waterui_core::Error::from(error)))
    }
}

/// Default HDR headroom ceiling for floating-point offscreen captures
/// (`Rgba16Float` / `Rgba32Float`).
///
/// Computed as `10_000.0 / 203.0` (10,000 nits divided by the ITU-R BT.2408
/// 203-nit SDR reference white), matching Cherenkov's PQ ceiling.
#[cfg(hydrolysis_cherenkov)]
pub const DEFAULT_HDR_CAPTURE_HEADROOM: f32 = 10_000.0 / 203.0;

/// Color encoding and dynamic range captured by a [`crate::HeadlessRuntime`].
#[cfg(hydrolysis_cherenkov)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum HeadlessColorFormat {
    /// Standard dynamic range 8-bit sRGB (`Rgba8Unorm`).
    #[default]
    SdrSrgb,
    /// Standard dynamic range 8-bit Display P3 (`Rgba8Unorm` with Display P3 output color).
    SdrDisplayP3,
    /// Extended dynamic range 16-bit float linear Display P3 (`Rgba16Float` with
    /// [`DEFAULT_HDR_CAPTURE_HEADROOM`]), preserving unclamped `> 1.0` highlights.
    HdrLinearDisplayP3,
}

/// Headless offscreen rendering surface.
///
/// Dropping one lets the device reclaim the textures it allocated. That is a
/// non-blocking maintain, not the full drain the device gets at teardown: a
/// process that builds surfaces in sequence must not leave every surface's
/// allocations outstanding until the last one goes away — on a software
/// rasterizer that runs the machine out of memory — but neither should each
/// drop wait out the queued work of the other surfaces sharing the device.
#[cfg(hydrolysis_gpu_painter)]
pub struct OffscreenSurface {
    gpu: OffscreenGpuContext,
    /// The device generation this surface renders on — a clone of the
    /// context's live generation, adopted in [`PresentationSurface::ensure_live`].
    generation: GpuGeneration,
    /// New logical width, in pixels.
    width: u32,
    /// New logical height, in pixels.
    height: u32,
    format: wgpu::TextureFormat,
    headroom: f32,
    output_color: Option<OutputColor>,
    last_presented: Option<wgpu::Texture>,
}

#[cfg(hydrolysis_gpu_painter)]
fn should_force_fallback_adapter() -> bool {
    std::env::var_os("WATER_HYDROLYSIS_FORCE_FALLBACK_ADAPTER").is_some()
}

/// Verification and driver-conformance hosts sometimes need the GPU backend
/// even when its only adapter is a software rasterizer such as D3D12 WARP.
/// Production keeps the deliberate CPU-painter choice there; this explicit
/// opt-in is the test/verification seam.
#[cfg(hydrolysis_both_painters)]
#[cfg(not(target_arch = "wasm32"))]
fn should_force_software_gpu_adapter() -> bool {
    std::env::var_os("WATER_HYDROLYSIS_FORCE_SOFTWARE_GPU_ADAPTER").is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg(not(target_arch = "wasm32"))]
#[cfg(hydrolysis_gpu_painter)]
struct AdapterPreference {
    device_type_rank: u8,
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(hydrolysis_gpu_painter)]
impl AdapterPreference {
    /// By default hardware outranks a software adapter, so a software adapter
    /// is chosen only when no hardware adapter qualifies. `prefer_software`
    /// is `WATER_HYDROLYSIS_FORCE_FALLBACK_ADAPTER`: the flag is named
    /// `FORCE_FALLBACK_ADAPTER`, so with it set a software adapter wins over
    /// the real GPU beside it, which reproduces a software-adapter run on a
    /// machine that has a GPU.
    const fn for_info(info: &wgpu::AdapterInfo, prefer_software: bool) -> Self {
        Self {
            device_type_rank: if prefer_software {
                software_first_device_type_rank(info.device_type)
            } else {
                device_type_rank(info.device_type)
            },
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(hydrolysis_gpu_painter)]
const fn device_type_rank(device_type: wgpu::DeviceType) -> u8 {
    match device_type {
        wgpu::DeviceType::DiscreteGpu => 0,
        wgpu::DeviceType::IntegratedGpu => 1,
        wgpu::DeviceType::VirtualGpu => 2,
        wgpu::DeviceType::Other => 3,
        wgpu::DeviceType::Cpu => 4,
    }
}

/// What a user is told when the renderer refuses to start because the host
/// offers no adapter at all.
///
/// Every non-`Noop` adapter is eligible, software adapters included, so this
/// fires only when neither a GPU nor a software adapter of the backend exists.
#[cfg(not(target_arch = "wasm32"))]
#[cfg(hydrolysis_gpu_painter)]
const GPU_REQUIRED_GUIDANCE: &str = "No GPU and no software adapter of the backend was found. \
Install a GPU driver, or a software driver for the backend (for Vulkan, Mesa lavapipe). \
On a virtual machine, enable hardware 3D acceleration and install the vendor driver.";

/// Whether `info` may be selected at all: every adapter but the `Noop`
/// backend's, software adapters included.
#[cfg(not(target_arch = "wasm32"))]
#[cfg(hydrolysis_gpu_painter)]
fn is_eligible_adapter(info: &wgpu::AdapterInfo) -> bool {
    info.backend != wgpu::Backend::Noop
}

/// The index of the adapter Hydrolysis selects among `infos`: the lowest
/// [`AdapterPreference`] of the eligible ones, the first of equals.
#[cfg(not(target_arch = "wasm32"))]
#[cfg(hydrolysis_gpu_painter)]
fn best_adapter_index<'a>(
    infos: impl IntoIterator<Item = &'a wgpu::AdapterInfo>,
    prefer_software: bool,
) -> Option<usize> {
    infos
        .into_iter()
        .enumerate()
        .filter(|(_, info)| is_eligible_adapter(info))
        .min_by_key(|(index, info)| (AdapterPreference::for_info(info, prefer_software), *index))
        .map(|(index, _)| index)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[cfg(hydrolysis_gpu_painter)]
mod adapter_selection_tests {
    use super::{AdapterPreference, GPU_REQUIRED_GUIDANCE, best_adapter_index};

    const fn info(device_type: wgpu::DeviceType) -> wgpu::AdapterInfo {
        wgpu::AdapterInfo {
            name: String::new(),
            vendor: 0,
            device: 0,
            device_type,
            device_pci_bus_id: String::new(),
            driver: String::new(),
            driver_info: String::new(),
            backend: wgpu::Backend::Vulkan,
            subgroup_min_size: 0,
            subgroup_max_size: 0,
            transient_saves_memory: Some(false),
            limit_bucket: None,
        }
    }

    #[test]
    fn a_gpu_outranks_a_software_adapter_by_default() {
        let gpu = AdapterPreference::for_info(&info(wgpu::DeviceType::DiscreteGpu), false);
        let software = AdapterPreference::for_info(&info(wgpu::DeviceType::Cpu), false);
        assert!(gpu < software);
    }

    #[test]
    fn forcing_the_fallback_adapter_picks_software_over_a_gpu() {
        let gpu = AdapterPreference::for_info(&info(wgpu::DeviceType::DiscreteGpu), true);
        let software = AdapterPreference::for_info(&info(wgpu::DeviceType::Cpu), true);
        assert!(
            software < gpu,
            "the escape hatch is named `force`: it must select the software adapter even when a GPU is present"
        );
    }

    fn info_on(device_type: wgpu::DeviceType, backend: wgpu::Backend) -> wgpu::AdapterInfo {
        wgpu::AdapterInfo {
            backend,
            ..info(device_type)
        }
    }

    #[test]
    fn a_software_adapter_is_chosen_when_it_is_the_only_candidate() {
        let candidates = [info(wgpu::DeviceType::Cpu)];
        assert_eq!(best_adapter_index(&candidates, false), Some(0));
    }

    #[test]
    fn a_hardware_adapter_outranks_a_software_adapter_in_any_order() {
        let software_first = [
            info(wgpu::DeviceType::Cpu),
            info(wgpu::DeviceType::IntegratedGpu),
        ];
        assert_eq!(best_adapter_index(&software_first, false), Some(1));
        let software_last = [
            info(wgpu::DeviceType::DiscreteGpu),
            info(wgpu::DeviceType::Cpu),
        ];
        assert_eq!(best_adapter_index(&software_last, false), Some(0));
        assert_eq!(best_adapter_index(&software_last, true), Some(1));
    }

    #[test]
    fn a_noop_adapter_is_never_eligible() {
        let candidates = [info_on(wgpu::DeviceType::Cpu, wgpu::Backend::Noop)];
        assert_eq!(best_adapter_index(&candidates, false), None);
        assert_eq!(best_adapter_index(&candidates, true), None);
    }

    #[cfg(hydrolysis_both_painters)]
    #[test]
    fn both_painters_take_the_gpu_only_on_a_hardware_adapter() {
        use super::hardware_adapter_index_with;
        let mixed = [
            info(wgpu::DeviceType::Cpu),
            info(wgpu::DeviceType::IntegratedGpu),
        ];
        assert_eq!(hardware_adapter_index_with(&mixed, false), Some(1));
        // A host whose only adapter is a software rasterizer renders on
        // the CPU painter, not through the software adapter.
        assert_eq!(
            hardware_adapter_index_with(&[info(wgpu::DeviceType::Cpu)], false),
            None
        );
        assert_eq!(hardware_adapter_index_with(&[], false), None);
    }

    #[test]
    fn the_refusal_names_the_missing_driver_and_no_escape_hatch() {
        assert!(GPU_REQUIRED_GUIDANCE.contains("software"));
        assert!(GPU_REQUIRED_GUIDANCE.contains("lavapipe"));
        assert!(!GPU_REQUIRED_GUIDANCE.contains("FORCE_FALLBACK_ADAPTER"));
    }

    #[test]
    fn a_host_without_an_adapter_is_an_unsupported_device_error() {
        let none_found = super::GpuUnavailable::NoAdapter {
            context: "probe",
            inspected_adapters: Vec::new(),
            backends: wgpu::Backends::all(),
        }
        .to_string();
        assert!(none_found.starts_with("probe: "), "{none_found}");
        match cherenkov_gpu::REQUIRED_BACKEND {
            Some(required) => assert!(none_found.contains(&required.to_string())),
            None => assert!(none_found.contains("Install or update the platform GPU driver")),
        }

        let none_usable = super::GpuUnavailable::NoAdapter {
            context: "probe",
            inspected_adapters: vec!["'noop' (Noop, Cpu)".to_owned()],
            backends: wgpu::Backends::all(),
        }
        .to_string();
        assert!(
            none_usable.contains("this host has no GPU Hydrolysis can use"),
            "{none_usable}"
        );
        assert!(none_usable.contains("'noop' (Noop, Cpu)"));
        assert!(none_usable.contains(GPU_REQUIRED_GUIDANCE));
    }

    /// The compute fields of a `wgpu::Limits` with every other field at its
    /// default: `check_limits` is whole-set, and the raster floor
    /// legitimately exceeds what a compute-free adapter offers elsewhere, so
    /// the compute fields are compared through the same wgpu comparator on
    /// their own.
    fn compute_only(limits: &wgpu::Limits) -> wgpu::Limits {
        wgpu::Limits {
            max_compute_workgroup_storage_size: limits.max_compute_workgroup_storage_size,
            max_compute_invocations_per_workgroup: limits.max_compute_invocations_per_workgroup,
            max_compute_workgroup_size_x: limits.max_compute_workgroup_size_x,
            max_compute_workgroup_size_y: limits.max_compute_workgroup_size_y,
            max_compute_workgroup_size_z: limits.max_compute_workgroup_size_z,
            max_compute_workgroups_per_dimension: limits.max_compute_workgroups_per_dimension,
            ..wgpu::Limits::default()
        }
    }

    #[test]
    fn a_compute_free_adapter_is_asked_for_zero_compute_limits() {
        // A WebGL2-class adapter reports zero for every compute field: the
        // request must inherit the zeros, not the defaults' nonzero values
        // that would fail the device request on a capability the pipeline
        // never uses.
        let adapter_limits = wgpu::Limits::downlevel_webgl2_defaults();
        let requested = super::device_limits_for(&adapter_limits);
        assert_eq!(requested.max_compute_workgroup_storage_size, 0);
        assert_eq!(requested.max_compute_invocations_per_workgroup, 0);
        assert_eq!(requested.max_compute_workgroup_size_x, 0);
        assert_eq!(requested.max_compute_workgroup_size_y, 0);
        assert_eq!(requested.max_compute_workgroup_size_z, 0);
        assert_eq!(requested.max_compute_workgroups_per_dimension, 0);
        assert!(compute_only(&requested).check_limits(&compute_only(&adapter_limits)));
        assert!(requested.check_limits(&adapter_limits));
        assert_eq!(requested.max_storage_buffers_per_shader_stage, 0);
        assert_eq!(requested.max_storage_buffer_binding_size, 0);
    }

    #[test]
    fn compute_limits_stay_at_the_default_floor() {
        // An adapter offering more than the defaults is still asked for the
        // defaults, and the rest of the request keeps its values.
        let adapter_limits = wgpu::Limits {
            max_compute_workgroup_storage_size: u32::MAX,
            max_compute_invocations_per_workgroup: u32::MAX,
            max_compute_workgroup_size_x: u32::MAX,
            max_compute_workgroup_size_y: u32::MAX,
            max_compute_workgroup_size_z: u32::MAX,
            max_compute_workgroups_per_dimension: u32::MAX,
            ..wgpu::Limits::default()
        };
        let requested = super::device_limits_for(&adapter_limits);
        let defaults = wgpu::Limits::default();
        assert_eq!(
            requested.max_compute_workgroups_per_dimension,
            defaults.max_compute_workgroups_per_dimension
        );
        assert_eq!(requested.max_bind_groups, defaults.max_bind_groups);
        assert!(compute_only(&requested).check_limits(&compute_only(&adapter_limits)));
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(hydrolysis_gpu_painter)]
const fn software_first_device_type_rank(device_type: wgpu::DeviceType) -> u8 {
    match device_type {
        wgpu::DeviceType::Cpu => 0,
        wgpu::DeviceType::DiscreteGpu => 1,
        wgpu::DeviceType::IntegratedGpu => 2,
        wgpu::DeviceType::VirtualGpu => 3,
        wgpu::DeviceType::Other => 4,
    }
}

/// The wgpu backend mask Hydrolysis probes for an adapter.
///
/// Every native target renders through its one
/// [`cherenkov_gpu::REQUIRED_BACKEND`], so there is a single mask, and a
/// `WGPU_BACKEND` naming another backend panics.
#[cfg(not(target_arch = "wasm32"))]
#[cfg(hydrolysis_gpu_painter)]
fn hydrolysis_backends() -> wgpu::Backends {
    let enabled = cherenkov_gpu::GpuConfig::default().backends;
    cherenkov_gpu::backends_from_env().unwrap_or(enabled) & enabled
}

#[cfg(hydrolysis_gpu_painter)]
fn hydrolysis_instance_descriptor(backends: wgpu::Backends) -> wgpu::InstanceDescriptor {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = backends;
    // Cherenkov's shaders need DXC; wgpu's default `Auto` silently falls
    // back to FXC when `dxcompiler.dll` does not load, and FXC cannot
    // compile them (#1713). Requiring DXC makes wgpu drop the DirectX 12
    // backend instead, so the no-adapter failure names the missing runtime.
    descriptor.backend_options.dx12.shader_compiler =
        wgpu::Dx12Compiler::default_dynamic_dxc().with_env();
    descriptor
}

/// Probe `instance` over `backends` for the best adapter that is
/// surface-compatible and not `Noop`. Software adapters are eligible and
/// rank last, so one is returned only when no hardware adapter qualifies.
/// `None` means no adapter qualified; the inspected list comes back either
/// way for the no-adapter error.
#[cfg(not(target_arch = "wasm32"))]
#[cfg(hydrolysis_gpu_painter)]
async fn probe_adapters(
    instance: &wgpu::Instance,
    compatible_surface: Option<&wgpu::Surface<'_>>,
    context: &str,
    backends: wgpu::Backends,
) -> (Option<wgpu::Adapter>, Vec<String>) {
    let (mut candidates, inspected_adapters) =
        adapter_candidates(instance, compatible_surface, context, backends).await;
    let best = best_adapter_index(
        candidates.iter().map(|(info, _)| info),
        should_force_fallback_adapter(),
    );
    (
        best.map(|index| candidates.swap_remove(index).1),
        inspected_adapters,
    )
}

/// The best hardware adapter on `instance` over `backends`, for a build
/// with both painters: a software adapter is never returned, because the
/// CPU painter renders where no hardware adapter qualifies. The inspected
/// list comes back for the selection's log.
#[cfg(hydrolysis_both_painters)]
#[cfg(not(target_arch = "wasm32"))]
async fn probe_hardware_adapter(
    instance: &wgpu::Instance,
    context: &str,
    backends: wgpu::Backends,
) -> (Option<wgpu::Adapter>, Vec<String>) {
    let (mut candidates, inspected_adapters) =
        adapter_candidates(instance, None, context, backends).await;
    let infos: Vec<wgpu::AdapterInfo> = candidates.iter().map(|(info, _)| info.clone()).collect();
    (
        hardware_adapter_index(&infos).map(|index| candidates.swap_remove(index).1),
        inspected_adapters,
    )
}

/// The index of the adapter a build with both painters renders on the GPU
/// with: the one [`best_adapter_index`] ranks first, when it is hardware.
/// Hardware outranks software there, so a software best means no hardware
/// adapter qualified.
#[cfg(hydrolysis_both_painters)]
#[cfg(not(target_arch = "wasm32"))]
fn hardware_adapter_index(infos: &[wgpu::AdapterInfo]) -> Option<usize> {
    hardware_adapter_index_with(infos, should_force_software_gpu_adapter())
}

#[cfg(hydrolysis_both_painters)]
#[cfg(not(target_arch = "wasm32"))]
fn hardware_adapter_index_with(infos: &[wgpu::AdapterInfo], software_gpu: bool) -> Option<usize> {
    best_adapter_index(infos, software_gpu)
        .filter(|&index| software_gpu || infos[index].device_type != wgpu::DeviceType::Cpu)
}

/// Every adapter `instance` offers over `backends` that is compatible with
/// `compatible_surface` (any adapter, without one), each logged under
/// `context`; and the inspected list a no-adapter refusal names.
#[cfg(not(target_arch = "wasm32"))]
#[cfg(hydrolysis_gpu_painter)]
async fn adapter_candidates(
    instance: &wgpu::Instance,
    compatible_surface: Option<&wgpu::Surface<'_>>,
    context: &str,
    backends: wgpu::Backends,
) -> (Vec<(wgpu::AdapterInfo, wgpu::Adapter)>, Vec<String>) {
    // The ranking decides the pick; the renderer is never handed whatever
    // `request_adapter` returns, which skipped it and let an adapter the
    // engine cannot drive reach the engine's shader init.
    let mut candidates: Vec<(wgpu::AdapterInfo, wgpu::Adapter)> = Vec::new();
    let mut inspected_adapters: Vec<String> = Vec::new();

    for adapter in instance.enumerate_adapters(backends).await {
        let info = adapter.get_info();
        let surface_supported = compatible_surface
            .as_ref()
            .is_none_or(|surface| adapter.is_surface_supported(surface));

        tracing::info!(
            target: "hydrolysis::gpu",
            context,
            adapter = ?info,
            surface_supported,
            "hydrolysis adapter candidate"
        );

        if !surface_supported {
            continue;
        }

        inspected_adapters.push(format!(
            "'{}' ({:?}, {:?})",
            info.name, info.backend, info.device_type
        ));
        candidates.push((info, adapter));
    }
    (candidates, inspected_adapters)
}

/// Probe the target's backend on a fresh instance for an adapter Hydrolysis
/// can use. The instance is returned because a wgpu `Surface` must
/// be created on the instance that produced its adapter — the caller keeps
/// both, or recreates its surface on the returned instance.
#[cfg_attr(
    target_arch = "wasm32",
    allow(
        clippy::future_not_send,
        reason = "wasm32 is single-threaded; adapter handles are !Send by design"
    )
)]
#[cfg(hydrolysis_gpu_painter)]
async fn request_instance_and_adapter(
    context: &'static str,
) -> Result<(wgpu::Instance, wgpu::Adapter, wgpu::Backends), GpuUnavailable> {
    // WebGPU is the only wgpu backend wasm can reach, so the adapter is
    // requested rather than enumerated on every wasm build shape.
    #[cfg(target_arch = "wasm32")]
    {
        let backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::BROWSER_WEBGPU);
        let instance = wgpu::Instance::new(hydrolysis_instance_descriptor(backends));
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: None,
                force_fallback_adapter: should_force_fallback_adapter(),
                apply_limit_buckets: false,
            })
            .await
            .map_err(GpuUnavailable::NoWebGpu)?;
        log_selected_adapter(context, &adapter);
        Ok((instance, adapter, backends))
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let backends = hydrolysis_backends();
        let instance = wgpu::Instance::new(hydrolysis_instance_descriptor(backends));
        let (adapter, inspected_adapters) =
            probe_adapters(&instance, None, context, backends).await;
        let Some(adapter) = adapter else {
            return Err(GpuUnavailable::NoAdapter {
                context,
                inspected_adapters,
                backends,
            });
        };
        log_selected_adapter(context, &adapter);
        // The mask records which backend the instance was created on — a
        // lost device's recreation probes this instance under the same mask.
        Ok((instance, adapter, backends))
    }
}

/// The surface-coupled side of [`request_instance_and_adapter`] for Linux:
/// the surface has to be created on the instance that produced the adapter,
/// so each tier creates its own surface before probing and returns both.
#[cfg(hydrolysis_linux)]
#[cfg(hydrolysis_gpu_painter)]
pub async fn request_instance_surface_adapter(
    context: &'static str,
    make_surface: impl Fn(&wgpu::Instance) -> Result<wgpu::Surface<'static>, wgpu::CreateSurfaceError>,
) -> Result<
    (
        wgpu::Instance,
        wgpu::Surface<'static>,
        wgpu::Adapter,
        wgpu::Backends,
    ),
    GpuUnavailable,
> {
    let backends = hydrolysis_backends();
    let instance = wgpu::Instance::new(hydrolysis_instance_descriptor(backends));
    let surface =
        make_surface(&instance).map_err(|source| GpuUnavailable::Surface { context, source })?;
    let (adapter, inspected_adapters) =
        probe_adapters(&instance, Some(&surface), context, backends).await;
    let Some(adapter) = adapter else {
        return Err(GpuUnavailable::NoAdapter {
            context,
            inspected_adapters,
            backends,
        });
    };
    log_selected_adapter(context, &adapter);
    Ok((instance, surface, adapter, backends))
}

#[cfg(hydrolysis_gpu_painter)]
fn log_selected_adapter(context: &str, adapter: &wgpu::Adapter) {
    let info = adapter.get_info();
    let force_fallback_adapter = should_force_fallback_adapter();
    tracing::info!(
        target: "hydrolysis::gpu",
        context,
        force_fallback_adapter,
        adapter = ?info,
        "selected wgpu adapter"
    );
    if info.device_type == wgpu::DeviceType::Cpu && !force_fallback_adapter {
        tracing::warn!(
            target: "hydrolysis::gpu",
            context,
            adapter = %info.name,
            backend = ?info.backend,
            "hydrolysis renders through a software adapter because no hardware GPU was found"
        );
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl Drop for OffscreenSurface {
    fn drop(&mut self) {
        self.last_presented = None;
        self.gpu.reclaim();
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl core::fmt::Debug for OffscreenSurface {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OffscreenSurface")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl OffscreenSurface {
    /// The surface's current pixel size `(width, height)`.
    #[must_use]
    pub const fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// The wgpu adapter this surface renders through.
    #[must_use]
    pub const fn adapter(&self) -> &wgpu::Adapter {
        &self.generation.gpu_context().shared_device.adapter
    }

    /// The wgpu device this surface renders through.
    #[must_use]
    pub const fn device(&self) -> &wgpu::Device {
        &self.generation.gpu_context().shared_device.device
    }

    /// The submission queue this surface renders through.
    #[must_use]
    pub const fn queue(&self) -> &wgpu::Queue {
        &self.generation.gpu_context().shared_device.queue
    }

    /// Reports this surface's device lost; taken when the device was opened.
    #[must_use]
    pub const fn device_loss(&self) -> &DeviceLoss {
        self.generation.loss()
    }

    /// The device generation this surface renders on, with its engine.
    pub(crate) const fn generation(&self) -> &GpuGeneration {
        &self.generation
    }

    /// Swaps the surface to `generation` when the context handed down a
    /// new device creation chain, dropping the frame texture the lost
    /// device owned (water-rs/waterui#2742).
    fn adopt_generation(&mut self, generation: GpuGeneration) {
        if generation.gpu_context().context_id == self.generation.gpu_context().context_id {
            return;
        }
        self.generation = generation;
        // The retained frame texture was allocated on the dead device;
        // the next acquire builds a fresh one on the live device.
        self.last_presented = None;
    }

    /// The surface's texture format.
    #[must_use]
    pub const fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    /// The next frame to render into: the texture the last [`Self::present`]
    /// returned, or a fresh one at the surface's current size.
    ///
    /// # Errors
    /// [`DeviceLostError`] when the surface's device is lost and the
    /// recreation `PresentationSurface::ensure_live` runs could not restore
    /// it (water-rs/waterui#2742).
    pub fn acquire(&mut self) -> Result<SurfaceFrame, DeviceLostError> {
        PresentationSurface::ensure_live(self)?;
        if let Some(lost) = self.generation.loss().lost_error() {
            return Err(lost);
        }
        Ok(self.frame())
    }

    /// The frame texture on the live generation: the last presented one,
    /// or a fresh one at the surface's current size.
    fn frame(&mut self) -> SurfaceFrame {
        let texture = self.last_presented.take().unwrap_or_else(|| {
            self.generation
                .gpu_context()
                .shared_device
                .device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some("hydrolysis-offscreen-frame"),
                    size: wgpu::Extent3d {
                        width: self.width,
                        height: self.height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: self.format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_SRC
                        | wgpu::TextureUsages::STORAGE_BINDING
                        | wgpu::TextureUsages::RENDER_ATTACHMENT,
                    view_formats: &[],
                })
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        SurfaceFrame::Offscreen { texture, view }
    }

    /// Presents an acquired frame: its texture is the one the next
    /// [`Self::acquire`] hands out again.
    ///
    /// # Panics
    /// Panics when `frame` was acquired from a window surface rather than
    /// an offscreen one.
    pub fn present(&mut self, frame: SurfaceFrame) {
        match frame {
            SurfaceFrame::Offscreen { texture, .. } => {
                self.last_presented = Some(texture);
                // The frame's queue work is submitted: credit this device
                // generation as productive so a later loss does not count
                // against the recovery budget (water-rs/waterui#2742). The
                // pump path marks it again on `SurfaceProvider` — the flag
                // is idempotent.
                self.generation.loss().note_frame_presented();
            }
            #[cfg(any(hydrolysis_linux, hydrolysis_win32))]
            SurfaceFrame::Window { .. } => {
                contract_violation!(
                    "hydrolysis offscreen surface received a window frame; the frame is dropped"
                );
            }
        }
    }

    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            clippy::future_not_send,
            reason = "the browser uses the page event loop; wgpu handles' Send bound varies with Cargo feature unification"
        )
    )]
    /// Creates an offscreen surface on a GPU context of its own.
    ///
    /// # Errors
    /// [`GpuUnavailable`], as [`OffscreenGpuContext::new`].
    pub async fn new(
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> Result<Self, GpuUnavailable> {
        Ok(Self::on_context(
            OffscreenGpuContext::new().await?,
            width,
            height,
            format,
        ))
    }

    /// Creates a surface on an already-requested [`OffscreenGpuContext`].
    ///
    /// Every surface built on one context shares its device, so a process that
    /// needs many surfaces requests a device once instead of once per surface.
    /// Floating-point targets (`Rgba16Float` / `Rgba32Float`) default to
    /// [`DEFAULT_HDR_CAPTURE_HEADROOM`] so extended linear Display P3 captures
    /// preserve HDR highlights above `1.0`; integer targets default to `1.0`.
    #[must_use]
    pub fn on_context(
        gpu: OffscreenGpuContext,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> Self {
        let generation = gpu.inner.gpu.generation();
        let headroom = if matches!(
            format,
            wgpu::TextureFormat::Rgba16Float | wgpu::TextureFormat::Rgba32Float
        ) {
            DEFAULT_HDR_CAPTURE_HEADROOM
        } else {
            1.0
        };
        Self {
            gpu,
            generation,
            width: width.max(1),
            height: height.max(1),
            format,
            headroom,
            output_color: None,
            last_presented: None,
        }
    }

    /// Overrides the display headroom ceiling (`>= 1.0`) reported by this
    /// offscreen surface during Cherenkov presentation.
    #[must_use]
    pub const fn with_headroom(mut self, headroom: f32) -> Self {
        self.headroom = if headroom.is_finite() && headroom > 1.0 {
            headroom
        } else {
            1.0
        };
        self
    }

    /// Overrides the display headroom ceiling (`>= 1.0`) in place.
    pub const fn set_headroom(&mut self, headroom: f32) {
        self.headroom = if headroom.is_finite() && headroom > 1.0 {
            headroom
        } else {
            1.0
        };
    }

    /// The configured display headroom ceiling for this offscreen surface.
    #[must_use]
    pub const fn headroom(&self) -> f32 {
        self.headroom
    }

    /// Overrides the colour encoding written by Cherenkov's presentation pass
    /// (for example `OutputColor::DisplayP3` on an `Rgba8Unorm` capture target).
    #[must_use]
    pub const fn with_output_color(mut self, color: OutputColor) -> Self {
        self.output_color = Some(color);
        self
    }

    /// Overrides the colour encoding written by Cherenkov's presentation pass
    /// in place.
    pub const fn set_output_color(&mut self, color: OutputColor) {
        self.output_color = Some(color);
    }

    /// Creates an offscreen surface synchronously, polling the async setup to completion.
    ///
    /// # Errors
    /// [`GpuUnavailable`], as [`OffscreenGpuContext::new`].
    pub fn new_blocking(
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> Result<Self, GpuUnavailable> {
        pollster::block_on(Self::new(width, height, format))
    }

    #[must_use]
    /// The last texture this surface presented, if any.
    pub const fn last_presented(&self) -> Option<&wgpu::Texture> {
        self.last_presented.as_ref()
    }
}

/// The limits a host requests of its wgpu device: the WebGPU defaults clamped
/// to what the adapter actually supports (including zero compute and zero
/// storage limits on WebGL2 downlevel adapters), with resolution and alignment
/// taken from the adapter.
#[cfg(hydrolysis_gpu_painter)]
fn device_limits_for(adapter_limits: &wgpu::Limits) -> wgpu::Limits {
    wgpu::Limits::default()
        .or_worse_values_from(adapter_limits)
        .using_resolution(adapter_limits.clone())
        .using_alignment(adapter_limits.clone())
}

/// The limits a host-provided adapter is asked for.
#[cfg(hydrolysis_gpu_painter)]
pub fn required_device_limits(adapter: &wgpu::Adapter) -> wgpu::Limits {
    device_limits_for(&adapter.limits())
}

/// Opens the device every host shares with the Cherenkov engine.
///
/// On a Vulkan adapter this is the engine's own creation path
/// (`cherenkov_gpu::interop::open_vulkan_device`), because the
/// capabilities the engine composes with are chosen when `vkCreateDevice`
/// runs and cannot be turned on afterwards: the external-frame and YCbCr
/// extensions of water-rs/cherenkov#57's neighbour #166, and the
/// dynamic-rendering local read and rasterization-order attachment access
/// that keep composition intermediates in tile memory (waterui#2191). A
/// device opened with `request_device` instead would make the engine
/// materialize every intermediate through memory for its whole life.
/// Every other backend goes through `request_device` unchanged.
///
/// # Errors
/// [`OpenDeviceError`] when the backend or the engine's Vulkan path
/// cannot open the device.
#[cfg(hydrolysis_gpu_painter)]
pub async fn open_engine_device(
    adapter: &wgpu::Adapter,
    descriptor: &wgpu::DeviceDescriptor<'_>,
) -> Result<(wgpu::Device, wgpu::Queue), OpenDeviceError> {
    #[cfg(all(unix, not(target_vendor = "apple"), not(target_arch = "wasm32")))]
    if adapter.get_info().backend == wgpu::Backend::Vulkan {
        return Ok(cherenkov_gpu::interop::open_vulkan_device(
            adapter, descriptor,
        )?);
    }
    Ok(adapter.request_device(descriptor).await?)
}

/// Why opening the engine's shared device failed — the
/// source of [`GpuUnavailable::Device`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
#[cfg(hydrolysis_gpu_painter)]
pub enum OpenDeviceError {
    /// The backend refused the request.
    #[error(transparent)]
    Request(#[from] wgpu::RequestDeviceError),
    /// The engine's Vulkan creation path failed.
    #[error(transparent)]
    Engine(#[from] cherenkov::EngineError),
}

#[cfg(hydrolysis_gpu_painter)]
impl PresentationSurface for OffscreenSurface {
    fn device(&self) -> &wgpu::Device {
        Self::device(self)
    }

    fn queue(&self) -> &wgpu::Queue {
        Self::queue(self)
    }

    fn generation(&self) -> &GpuGeneration {
        Self::generation(self)
    }

    fn size(&self) -> (u32, u32) {
        Self::size(self)
    }

    fn resize(&mut self, width: u32, height: u32) {
        let width = width.max(1);
        let height = height.max(1);
        if (width, height) != (self.width, self.height) {
            self.width = width;
            self.height = height;
            self.last_presented = None;
        }
    }

    /// Adopts the context's live device generation, rebuilding it when
    /// the adopted one was lost (water-rs/waterui#2742). WebGPU's
    /// adapter request cannot run inside a synchronous pump, so on wasm
    /// a lost generation is still counted against the recovery budget —
    /// the dead device ends in the explicit unrecoverable error rather
    /// than livelocking the pump.
    fn ensure_live(&mut self) -> Result<(), DeviceLostError> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let gpu = self.gpu.clone();
            let generation = gpu
                .inner
                .gpu
                .ensure_live(|instance| pollster::block_on(gpu.recreate(instance)))?;
            self.adopt_generation(generation);
        }
        #[cfg(target_arch = "wasm32")]
        if let Some(dead) = self.gpu.inner.gpu.take_lost()? {
            let generation = self.gpu.inner.gpu.finish_recovery(
                &dead,
                Err("WebGPU device requests are async-only; the offscreen pump \
                     cannot rebuild a lost device"
                    .to_owned()),
            )?;
            self.adopt_generation(generation);
        }
        Ok(())
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl SurfaceProvider for OffscreenSurface {
    fn acquire(&mut self) -> Result<SurfaceFrame, SurfaceError> {
        if self.generation.loss().is_lost() {
            // A dead generation a failed recreation left in place: the
            // surface reports lost so the pump reschedules and the next
            // frame retries the recovery under its budget.
            return Err(SurfaceError::Lost);
        }
        Self::acquire(self).map_err(|_| SurfaceError::Lost)
    }

    fn present(&mut self, frame: SurfaceFrame) {
        Self::present(self, frame);
    }

    fn format(&self) -> wgpu::TextureFormat {
        Self::format(self)
    }

    fn display_headroom(&self) -> f32 {
        self.headroom
    }

    fn output_color(&self) -> OutputColor {
        self.output_color
            .unwrap_or_else(|| format_output_color(self.format))
    }
}

/// An offscreen Cherenkov surface on the shared engine, for scene-level tests
/// and exports that mount [`cherenkov_record::Content`] directly instead of driving
/// the full view pipeline.
///
/// One `OffscreenSceneSurface` owns a GPU context, the engine shared on that
/// context, an engine surface the caller mounts content onto through
/// [`Self::surface`], and an offscreen presentation target for
/// [`Self::readback_rgba8`]. Frames are rendered explicitly through
/// [`Self::engine`]'s `Engine::render`; nothing pumps or pumps-on-wake here.
#[cfg(hydrolysis_gpu_painter)]
pub struct OffscreenSceneSurface {
    target: OffscreenSurface,
    cherenkov: crate::engine::TextureCherenkovSurface,
    state: std::rc::Rc<crate::engine::SharedEngineState>,
}

#[cfg(hydrolysis_gpu_painter)]
impl core::fmt::Debug for OffscreenSceneSurface {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OffscreenSceneSurface")
            .field("size", &self.target.size())
            .finish_non_exhaustive()
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl OffscreenSceneSurface {
    crate::engine::cfg_async_fn! {
        /// Creates the host on the adapter `WaterUI` would render an
        /// application on, at `width × height` sRGB pixels.
        ///
        /// Async on wasm32, where the engine surface creation inside awaits
        /// the browser's GPU device.
        ///
        /// # Errors
        /// [`GpuUnavailable`], as [`OffscreenGpuContext::new`], and as
        /// [`Self::on_context`] when the engine cannot create the surface.
        pub fn new(width: u32, height: u32) -> Result<Self, GpuUnavailable> {
            let gpu = pollster::block_on(OffscreenGpuContext::new())?;
            crate::engine::engine_await!(Self::on_context(gpu, width, height))
        }
    }

    crate::engine::cfg_async_fn! {
        /// Creates the host on an already-requested [`OffscreenGpuContext`],
        /// so every surface built on one context shares its device and engine.
        ///
        /// Async on wasm32, where the texture surface awaits the browser's
        /// GPU device.
        ///
        /// # Errors
        /// [`GpuUnavailable::EngineSurface`] when the context's engine
        /// cannot create the surface.
        pub fn on_context(
            gpu: OffscreenGpuContext,
            width: u32,
            height: u32,
        ) -> Result<Self, GpuUnavailable> {
            let target = OffscreenSurface::on_context(
                gpu,
                width,
                height,
                wgpu::TextureFormat::Rgba8UnormSrgb,
            );
            let state = Rc::clone(target.generation().engine());
            // The caller drives `engine.render` itself: no host loop exists
            // for the surface to wake.
            let cherenkov = crate::engine::engine_await!(crate::engine::TextureCherenkovSurface::new(
                &state,
                target.device(),
                (width.max(1), height.max(1)),
                || {},
            ))
            .map_err(GpuUnavailable::EngineSurface)?;
            Ok(Self {
                target,
                cherenkov,
                state,
            })
        }
    }

    /// The engine this host renders with — callers drive
    /// `engine.render(FrameTime)` themselves.
    #[must_use]
    pub fn engine(&self) -> &std::rc::Rc<crate::engine::GpuEngine> {
        &self.state.engine
    }

    /// The engine surface behind this host — `clear_color`, `update`, layer
    /// mounts and transactions route through it.
    #[must_use]
    pub fn surface(&self) -> &cherenkov::Surface<cherenkov_gpu::Gpu> {
        crate::engine::EngineSurface::core(&self.cherenkov).engine_surface()
    }

    /// Presents the last rendered engine frame into the offscreen target and
    /// reads it back as premultiplied sRGB RGBA8 rows (`width * 4` bytes per
    /// row).
    ///
    /// Call after `engine.render(..)`; a call before the engine produces its
    /// first texture is a contract violation that presents nothing.
    ///
    /// # Errors
    /// [`ReadbackError`](crate::ReadbackError) when the readback fails, and
    /// [`ReadbackError::DeviceLost`](crate::ReadbackError::DeviceLost) when
    /// the GPU device was lost: `ensure_live` can rebuild the presentation
    /// target but not the engine surface and mounts the caller holds through
    /// [`Self::surface`], so this host reports the loss instead of mixing
    /// device generations (water-rs/waterui#2742) — recreate the
    /// `OffscreenSceneSurface` on a fresh context.
    pub fn readback_rgba8(&mut self) -> Result<Vec<u8>, crate::readback::ReadbackError> {
        if let Some(lost) = self.target.device_loss().lost_error() {
            return Err(lost.into());
        }
        let (width, height) = self.target.size();
        let frame = self.target.acquire()?;
        let texture = frame.texture().clone();
        self.cherenkov.present_into(
            self.target.device(),
            self.target.queue(),
            &texture,
            crate::engine::format_output_color(texture.format()),
            cherenkov_gpu::interop::OutputAlpha::Premultiplied,
            1.0,
        );
        crate::readback::readback_texture_rgba8(&self.target, &texture, width, height)
    }
}

/// A render target an [`OffscreenWindow`] allocates in physical pixels: the
/// GPU painter's `OffscreenSurface` texture, or the CPU painter's
/// framebuffer.
#[cfg(hydrolysis_cherenkov)]
pub trait OffscreenTarget: 'static {
    /// The target's pixel size `(width, height)`.
    fn size(&self) -> (u32, u32);
    /// Reallocates the target at a new pixel size.
    fn resize(&mut self, width: u32, height: u32);
}

#[cfg(hydrolysis_gpu_painter)]
impl OffscreenTarget for OffscreenSurface {
    fn size(&self) -> (u32, u32) {
        PresentationSurface::size(self)
    }

    fn resize(&mut self, width: u32, height: u32) {
        PresentationSurface::resize(self, width, height);
    }
}

/// The CPU painter's offscreen target: the engine its frames render on and
/// the framebuffer size.
///
/// The framebuffer surface itself is the renderer's, retained across frames
/// like the GPU painter's engine texture; each frame resizes it to this size.
#[cfg(hydrolysis_cpu_painter)]
#[derive(Debug)]
pub struct RasterOffscreen {
    pub(crate) state: Rc<crate::engine::RasterEngineState>,
    width: u32,
    height: u32,
    color_format: HeadlessColorFormat,
}

#[cfg(hydrolysis_cpu_painter)]
impl RasterOffscreen {
    /// A `width` x `height` target on `state`'s engine.
    pub(crate) fn with_color_format(
        state: Rc<crate::engine::RasterEngineState>,
        width: u32,
        height: u32,
        color_format: HeadlessColorFormat,
    ) -> Self {
        Self {
            state,
            width: width.max(1),
            height: height.max(1),
            color_format,
        }
    }

    pub(crate) const fn color_format(&self) -> HeadlessColorFormat {
        self.color_format
    }
}

#[cfg(hydrolysis_cpu_painter)]
impl OffscreenTarget for RasterOffscreen {
    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn resize(&mut self, width: u32, height: u32) {
        self.width = width.max(1);
        self.height = height.max(1);
    }
}

/// The painter an offscreen host renders with, chosen once per host and
/// shared by every window it opens.
///
/// A build with one painter has one variant. A build with both chooses at
/// run time, which is why this is a value and not a type parameter: the GPU
/// when adapter selection finds a usable hardware adapter, the CPU
/// otherwise ([`Self::select`]).
#[cfg(all(hydrolysis_cherenkov, not(target_arch = "wasm32")))]
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum OffscreenPainter {
    /// The GPU painter, on a device every window of the host shares.
    #[cfg(hydrolysis_gpu_painter)]
    Gpu(OffscreenGpuContext),
    /// The CPU painter, on an engine every window of the host shares.
    #[cfg(hydrolysis_cpu_painter)]
    Cpu(Rc<crate::engine::RasterEngineState>),
}

/// The painter [`OffscreenPainter::select`] chose cannot render on this
/// host. The host cannot show anything: an offscreen runtime does not start.
#[cfg(all(hydrolysis_cherenkov, not(target_arch = "wasm32")))]
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PainterUnavailable {
    /// The GPU painter was chosen and the host has no GPU it can render on.
    #[cfg(hydrolysis_gpu_painter)]
    #[error(transparent)]
    Gpu(#[from] GpuUnavailable),
    /// The CPU painter was chosen and its engine could not start its render
    /// thread or worker pool.
    #[cfg(hydrolysis_cpu_painter)]
    #[error("the Cherenkov CPU engine could not start")]
    Cpu(#[source] cherenkov::EngineError),
    /// The window's software presentation surface could not be created.
    #[cfg(hydrolysis_software_surface)]
    #[error("failed to create the window's software presentation surface: {0}")]
    SoftwareSurface(String),
}

/// Desktop software presentation surface backed by `softbuffer`, presenting
/// `cherenkov-cpu` frames to any window implementing
/// `raw-window-handle`'s display and window handle traits.
#[cfg(hydrolysis_software_surface)]
pub struct SoftwareWindowSurface<
    D: raw_window_handle::HasDisplayHandle,
    W: raw_window_handle::HasWindowHandle,
> {
    pub(crate) state: std::rc::Rc<crate::engine::RasterEngineState>,
    surface: softbuffer::Surface<D, W>,
    _context: softbuffer::Context<D>,
    size: (u32, u32),
}

#[cfg(hydrolysis_software_surface)]
impl<D: raw_window_handle::HasDisplayHandle, W: raw_window_handle::HasWindowHandle> core::fmt::Debug
    for SoftwareWindowSurface<D, W>
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SoftwareWindowSurface")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

#[cfg(hydrolysis_software_surface)]
impl<D: raw_window_handle::HasDisplayHandle, W: raw_window_handle::HasWindowHandle>
    SoftwareWindowSurface<D, W>
{
    /// Opens a `softbuffer` presentation surface for `(display, window)` on
    /// `state`'s `cherenkov-cpu` engine.
    ///
    /// # Errors
    /// [`PainterUnavailable::SoftwareSurface`] when the platform software
    /// context or window surface cannot be created.
    pub fn new(
        display: D,
        window: W,
        state: std::rc::Rc<crate::engine::RasterEngineState>,
        initial_size: (u32, u32),
    ) -> Result<Self, PainterUnavailable> {
        let context = softbuffer::Context::new(display)
            .map_err(|error| PainterUnavailable::SoftwareSurface(error.to_string()))?;
        let surface = softbuffer::Surface::new(&context, window)
            .map_err(|error| PainterUnavailable::SoftwareSurface(error.to_string()))?;
        Ok(Self {
            state,
            surface,
            _context: context,
            size: (initial_size.0.max(1), initial_size.1.max(1)),
        })
    }

    /// Updates the physical pixel size `(width, height)` for the next
    /// presented frame.
    pub const fn resize(&mut self, width: u32, height: u32) {
        self.size = (
            if width == 0 { 1 } else { width },
            if height == 0 { 1 } else { height },
        );
    }

    /// Renders the current `renderer` scene on `cherenkov-cpu` and presents
    /// the resulting `0x00RRGGBB` sRGB buffer, invoking `before_present`
    /// right before presenting to the window system.
    ///
    /// # Errors
    /// Returns [`crate::runner::window::FrameFailure`] when buffer resize,
    /// acquisition, rendering, or presentation fails.
    pub(crate) fn present_frame(
        &mut self,
        renderer: &mut crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
        before_present: impl FnOnce(),
    ) -> Result<crate::runner::window::SurfaceRenderResult, crate::runner::window::FrameFailure>
    {
        let (width, height) = self.size;
        let nz_width = std::num::NonZeroU32::new(width.max(1)).expect("clamped width is non-zero");
        let nz_height =
            std::num::NonZeroU32::new(height.max(1)).expect("clamped height is non-zero");
        let acquire_started_at = std::time::Instant::now();
        self.surface.resize(nz_width, nz_height).map_err(|error| {
            tracing::warn!(%error, "hydrolysis software window surface resize failed");
            crate::runner::window::FrameFailure::Skipped(SurfaceError::Outdated)
        })?;
        let mut buffer = self.surface.buffer_mut().map_err(|error| {
            tracing::warn!(%error, "hydrolysis software window buffer acquire failed");
            crate::runner::window::FrameFailure::Skipped(SurfaceError::Outdated)
        })?;
        let acquire = acquire_started_at.elapsed();

        let render_started_at = std::time::Instant::now();
        renderer.render_raster_0rgb_into(
            &self.state,
            crate::renderer::FrameGeometry {
                display_scale,
                width: nz_width.get(),
                height: nz_height.get(),
                base_color: crate::renderer::working_color(clear_color),
            },
            &mut buffer,
        )?;
        let render = render_started_at.elapsed();

        let present_started_at = std::time::Instant::now();
        before_present();
        buffer.present().map_err(|error| {
            tracing::warn!(%error, "hydrolysis software window buffer present failed");
            crate::runner::window::FrameFailure::Skipped(SurfaceError::Outdated)
        })?;
        let present = present_started_at.elapsed();

        Ok(crate::runner::window::SurfaceRenderResult::window_presented(acquire, render, present))
    }
}

#[cfg(all(hydrolysis_cherenkov, not(target_arch = "wasm32")))]
impl OffscreenPainter {
    /// Selects the painter for this host, opens its engine and logs the
    /// choice. Like a GPU generation's engine, the CPU engine is created
    /// here, when the painter is chosen, and owned by the painter.
    ///
    /// A GPU-only build opens the adapter `WaterUI` would render an
    /// application on; a CPU-only build starts the CPU engine. A build with
    /// both renders on the GPU when a hardware adapter qualifies and on the
    /// CPU otherwise — a software wgpu adapter is never chosen over the CPU
    /// painter. Setting `WATER_HYDROLYSIS_FORCE_FALLBACK_ADAPTER` renders as
    /// a host without a hardware GPU does: a GPU-only build takes a software
    /// adapter, a build with both takes the CPU painter.
    ///
    /// # Errors
    /// `PainterUnavailable::Gpu` when the GPU painter was chosen and the
    /// host has no eligible adapter, the adapter refuses the device, or the
    /// engine cannot be created on it; `PainterUnavailable::Cpu` when the
    /// CPU painter was chosen and its engine cannot start. Each variant
    /// exists only in builds with its painter.
    pub fn select() -> Result<Self, PainterUnavailable> {
        #[cfg(hydrolysis_gpu_painter)]
        let without_hardware_gpu = should_force_fallback_adapter();
        #[cfg(not(hydrolysis_gpu_painter))]
        let without_hardware_gpu = true;
        Self::select_with(without_hardware_gpu)
    }

    /// [`Self::select`] for a test host, which cannot run without a painter.
    ///
    /// # Panics
    /// Panics naming the [`PainterUnavailable`] when the chosen painter
    /// cannot open.
    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub fn for_tests() -> Self {
        Self::select().unwrap_or_else(|error| panic!("hydrolysis test host: {error}"))
    }

    /// [`Self::select`] on a host that reports `without_hardware_gpu`: the
    /// selection seam the environment flag drives, and tests drive directly.
    pub(crate) fn select_with(without_hardware_gpu: bool) -> Result<Self, PainterUnavailable> {
        #[cfg(hydrolysis_both_painters)]
        {
            let backends = hydrolysis_backends();
            let instance = wgpu::Instance::new(hydrolysis_instance_descriptor(backends));
            let context = "hydrolysis offscreen painter";
            let (adapter, inspected) =
                pollster::block_on(probe_hardware_adapter(&instance, context, backends));
            if let Some(adapter) = adapter.filter(|_| !without_hardware_gpu) {
                log_selected_adapter(context, &adapter);
                tracing::info!(target: "hydrolysis::gpu", "offscreen painter: GPU");
                return Ok(Self::Gpu(pollster::block_on(
                    OffscreenGpuContext::on_adapter(
                        context,
                        &instance,
                        &adapter,
                        backends,
                        cherenkov_gpu::GpuConfig::default(),
                    ),
                )?));
            }
            tracing::info!(
                target: "hydrolysis::gpu",
                without_hardware_gpu,
                inspected = %inspected.join("; "),
                "offscreen painter: CPU, no hardware adapter selected"
            );
            Self::open_cpu()
        }
        #[cfg(all(hydrolysis_gpu_painter, not(hydrolysis_both_painters)))]
        {
            let _ = without_hardware_gpu;
            tracing::info!(target: "hydrolysis::gpu", "offscreen painter: GPU");
            Ok(Self::Gpu(pollster::block_on(OffscreenGpuContext::new())?))
        }
        #[cfg(all(hydrolysis_cpu_painter, not(hydrolysis_both_painters)))]
        {
            let _ = without_hardware_gpu;
            tracing::info!(target: "hydrolysis::gpu", "offscreen painter: CPU");
            Self::open_cpu()
        }
    }

    /// The CPU painter on an engine of its own.
    ///
    /// # Errors
    /// [`PainterUnavailable::Cpu`] when the engine cannot start.
    #[cfg(hydrolysis_cpu_painter)]
    pub(crate) fn open_cpu() -> Result<Self, PainterUnavailable> {
        crate::engine::RasterEngineState::new()
            .map(Self::Cpu)
            .map_err(PainterUnavailable::Cpu)
    }

    /// Lets the painter release everything dropped since the last call —
    /// the GPU device's destruction queue (`OffscreenGpuContext::reclaim`);
    /// the CPU engine frees as it drops.
    #[cfg_attr(
        not(hydrolysis_gpu_painter),
        expect(
            clippy::missing_const_for_fn,
            reason = "the GPU variant's reclaim is not const; a CPU-only build has only the no-op arm"
        )
    )]
    pub fn reclaim(&self) {
        match self {
            #[cfg(hydrolysis_gpu_painter)]
            Self::Gpu(gpu) => gpu.reclaim(),
            #[cfg(hydrolysis_cpu_painter)]
            Self::Cpu(_) => {}
        }
    }
}

#[cfg(all(hydrolysis_gpu_painter, not(target_arch = "wasm32")))]
impl From<OffscreenGpuContext> for OffscreenPainter {
    fn from(gpu: OffscreenGpuContext) -> Self {
        Self::Gpu(gpu)
    }
}

/// Headless platform window backed by an offscreen render target `S`.
#[derive(Debug)]
#[cfg(hydrolysis_cherenkov)]
pub struct OffscreenWindow<S> {
    surface: S,
    scale_factor: f64,
    /// Last applied (min, max) content-size limits, recorded so tests can
    /// assert what the runner derived; offscreen surfaces have no real window
    /// to constrain.
    size_limits: Option<(
        Option<waterui_core::layout::Size>,
        Option<waterui_core::layout::Size>,
    )>,
}

#[cfg(hydrolysis_gpu_painter)]
impl OffscreenWindow<OffscreenSurface> {
    /// Creates a window on an already-requested [`OffscreenGpuContext`], so
    /// every window built on that context shares its device.
    #[must_use]
    pub fn on_context(
        gpu: OffscreenGpuContext,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> Self {
        Self::new(OffscreenSurface::on_context(gpu, width, height, format))
    }
}

#[cfg(hydrolysis_cherenkov)]
impl<S: OffscreenTarget> OffscreenWindow<S> {
    /// Creates a window over `surface` at scale factor 1.
    #[must_use]
    pub const fn new(surface: S) -> Self {
        Self {
            surface,
            scale_factor: 1.0,
            size_limits: None,
        }
    }

    /// Renders at `scale_factor` physical pixels per logical pixel.
    ///
    /// Layout stays in logical units; only the surface allocation and the
    /// reported [`PlatformWindow::scale_factor`] change, so a 2x offscreen
    /// window produces a HiDPI-sharp image of the very same layout.
    /// Sets the physical-pixels-per-logical-pixel ratio, reallocating the
    /// surface to match. See [`Self::with_scale_factor`].
    ///
    /// A `scale_factor` that is not finite and positive is a contract
    /// violation by the caller: it is reported and the window keeps its
    /// previous scale factor.
    pub fn set_scale_factor(&mut self, scale_factor: f64) {
        if !(scale_factor.is_finite() && scale_factor > 0.0) {
            contract_violation!(
                "offscreen scale factor must be finite and positive, got {scale_factor}; the window keeps its scale factor"
            );
            return;
        }
        let logical_width = f64::from(self.surface.size().0) / self.scale_factor;
        let logical_height = f64::from(self.surface.size().1) / self.scale_factor;
        self.scale_factor = scale_factor;
        self.resize_to_logical(logical_width, logical_height);
    }

    /// Sets the scale factor, consuming and returning the window. See
    /// [`Self::set_scale_factor`].
    ///
    /// A `scale_factor` that is not finite and positive is reported and
    /// ignored, as in [`Self::set_scale_factor`].
    #[must_use]
    pub fn with_scale_factor(mut self, scale_factor: f64) -> Self {
        self.set_scale_factor(scale_factor);
        self
    }

    fn resize_to_logical(&mut self, width: f64, height: f64) {
        let physical =
            |value: f64| crate::num_cast::f64_as_u32((value * self.scale_factor).round().max(1.0));
        self.surface.resize(physical(width), physical(height));
    }

    #[must_use]
    /// The underlying render target.
    pub const fn surface_ref(&self) -> &S {
        &self.surface
    }

    /// The offscreen render target the window renders into.
    pub const fn surface(&mut self) -> &mut S {
        &mut self.surface
    }

    /// The last (min, max) content-size limits the runner applied, for tests.
    #[must_use]
    pub const fn applied_size_limits(
        &self,
    ) -> Option<(
        Option<waterui_core::layout::Size>,
        Option<waterui_core::layout::Size>,
    )> {
        self.size_limits
    }
}

#[cfg(hydrolysis_cherenkov)]
impl<S: OffscreenTarget> PlatformWindow for OffscreenWindow<S> {
    fn content_size(&self) -> (u32, u32) {
        // An offscreen window is exactly its render target.
        self.surface.size()
    }

    /// Applies the window's declarative properties to the platform window.
    fn apply_properties<C, T>(&mut self, window: &WuiWindow<C, T>) {
        if window.state().snapshot() == WindowState::Closed {
            return;
        }
        let frame = validated_window_frame(window.frame().snapshot());
        // `frame` is in logical units; the surface is allocated in physical
        // pixels, so the scale factor has to be applied here or a HiDPI window
        // would rasterize at one physical pixel per logical pixel.
        self.resize_to_logical(
            f64::from(frame.width().max(1.0)),
            f64::from(frame.height().max(1.0)),
        );
    }

    fn set_size_limits(
        &mut self,
        min: Option<waterui_core::layout::Size>,
        max: Option<waterui_core::layout::Size>,
    ) {
        self.size_limits = Some((min, max));
    }

    fn applies_size_limits(&self) -> bool {
        true
    }

    /// Drains the input events queued since the last drain.
    fn drain_events(&mut self) -> Vec<InputEvent> {
        Vec::new()
    }

    /// Requests that the window be repainted.
    fn request_redraw(&self) {}

    /// An offscreen window is pumped explicitly by its caller — a request
    /// recorded on the frame signals is consumed by the next explicit
    /// pump, so the wake does nothing.
    fn frame_wake(&self) -> Rc<dyn Fn()> {
        Rc::new(|| {})
    }

    /// The window's logical-points-per-pixel scale factor.
    fn scale_factor(&self) -> f64 {
        self.scale_factor
    }

    /// An offscreen surface publishes no touch-gesture parameters of its
    /// own; its logical units are unscaled points — density 1 — so it
    /// reports the density-1 model of the system it is compiled for.
    fn touch_scroll_config(&self) -> Option<TouchScrollConfig> {
        Some(TouchScrollConfig::for_platform(ScrollPlatform::native()))
    }

    /// An offscreen surface has no pointer device or user settings, so it
    /// reports the data defaults of the system it is compiled for.
    fn input_conventions(&self) -> InputConventions {
        InputConventions::for_platform(ScrollPlatform::native())
    }

    /// Pushes the focused text input's state to the platform IME.
    fn sync_text_input_state(&mut self, _state: Option<TextInputState>) {}

    /// Sets the cursor image the window displays.
    fn set_cursor_style(&mut self, _style: CursorStyle) {}
}

#[cfg(hydrolysis_cherenkov)]
impl<S> PaintedWindow for OffscreenWindow<S>
where
    S: OffscreenTarget + crate::runner::window::PaintedFrame,
{
    /// The offscreen target this window renders into.
    type Presentation = S;
    fn surface(&mut self) -> &mut S {
        &mut self.surface
    }
}

#[cfg(all(target_arch = "wasm32", feature = "web"))]
pub mod web_impl;

#[cfg(all(target_arch = "wasm32", feature = "web"))]
pub mod web_appearance;

#[cfg(all(target_arch = "wasm32", feature = "web"))]
pub mod web_locale;

#[cfg(hydrolysis_appkit)]
pub mod macos_blur_behind;

#[cfg(hydrolysis_linux)]
mod linux_surface;
#[cfg(hydrolysis_linux)]
pub use linux_surface::{LinuxPainter, LinuxPresentation, LinuxSurfaceHandle};

// Compiled under `test` on every host: the module's pure mapping seam is
// covered off-device, while the zbus client inside stays Linux-gated.
#[cfg(any(all(hydrolysis_linux, target_os = "linux"), test))]
pub mod linux_appearance;

// Compiled under `test` on every host: the portal locale parser is covered
// off-device, while the zbus client inside stays Linux-gated.
#[cfg(any(all(hydrolysis_linux, target_os = "linux"), test))]
pub mod linux_locale;

#[cfg(hydrolysis_win32)]
#[cfg(feature = "menu")]
pub mod native_menu_bar;

/// The GPU device chain a windowed host renders on, shared by
/// every window of the process: the desktop hosts and iOS.
#[cfg(any(hydrolysis_apple, hydrolysis_linux, hydrolysis_win32))]
#[cfg(hydrolysis_gpu_painter)]
#[derive(Clone, Debug)]
pub struct EngineGpuContext {
    /// The live device generation and its loss budget; every surface
    /// on the context adopts a clone of the generation, and this
    /// swaps it after a loss (water-rs/waterui#2742). The generation
    /// owns the engine, so the context lives on the main thread.
    pub(crate) gpu: std::rc::Rc<RecoverableGpu>,
    /// The backend tier the context was created on — a lost device's
    /// recreation re-runs the adapter pick on the live instance.
    backends: wgpu::Backends,
    /// The host step every error of this context names.
    context: &'static str,
}

#[cfg(any(hydrolysis_apple, hydrolysis_linux, hydrolysis_win32))]
#[cfg(hydrolysis_gpu_painter)]
impl EngineGpuContext {
    /// Opens the GPU device behind `instance`/`adapter` on the engine's
    /// required limits and features and gives it a context identity —
    /// the shared tail of every window's construction, whether a
    /// `wgpu::Surface` was created alongside (host-acquired) or the
    /// engine presents instead (Apple). `backends` records the tier for
    /// the recreation a later device loss runs; `context` names the host
    /// step in every error.
    ///
    /// # Errors
    /// [`GpuUnavailable`] when the adapter refuses the device or the
    /// engine cannot start on it.
    pub(crate) async fn open(
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
        backends: wgpu::Backends,
        context: &'static str,
    ) -> Result<Self, GpuUnavailable> {
        let generation = Self::open_on(&instance, &adapter, context).await?;
        Ok(Self {
            gpu: std::rc::Rc::new(RecoverableGpu::new(generation)),
            backends,
            context,
        })
    }

    /// Requests the production adapter with no compatible surface — the
    /// engine presents Apple windows itself, so no `wgpu::Surface` exists to
    /// pick the adapter by — and opens the device on it. `context` names the
    /// requester in the adapter log and in every error.
    ///
    /// # Errors
    /// [`GpuUnavailable`] when the host has no usable adapter or the
    /// adapter refuses the device.
    #[cfg(any(
        target_vendor = "apple",
        all(target_os = "windows", not(hydrolysis_both_painters))
    ))]
    pub(crate) async fn request(context: &'static str) -> Result<Self, GpuUnavailable> {
        let (instance, adapter, backends) = request_instance_and_adapter(context).await?;
        Self::open(instance, adapter, backends, context).await
    }

    /// Requests a hardware adapter for a windowed host in a build with both
    /// painters. `None` means the host has no qualifying hardware adapter —
    /// including when `WATER_HYDROLYSIS_FORCE_FALLBACK_ADAPTER` suppresses it
    /// — and the caller uses its CPU painter instead. Software adapters do
    /// not qualify unless `WATER_HYDROLYSIS_FORCE_SOFTWARE_GPU_ADAPTER` is
    /// set for a verification host.
    ///
    /// # Errors
    /// [`GpuUnavailable`] when a selected hardware adapter refuses the device
    /// or the engine cannot start on it.
    #[cfg(all(target_os = "windows", hydrolysis_both_painters))]
    pub(crate) async fn request_hardware(
        context: &'static str,
    ) -> Result<Option<Self>, GpuUnavailable> {
        let backends = hydrolysis_backends();
        let instance = wgpu::Instance::new(hydrolysis_instance_descriptor(backends));
        let (adapter, inspected) = probe_hardware_adapter(&instance, context, backends).await;
        if let Some(adapter) = adapter.filter(|_| !should_force_fallback_adapter()) {
            log_selected_adapter(context, &adapter);
            return Self::open(instance, adapter, backends, context)
                .await
                .map(Some);
        }
        tracing::info!(
            target: "hydrolysis::gpu",
            context,
            force_fallback_adapter = should_force_fallback_adapter(),
            inspected = %inspected.join("; "),
            "windowed painter: no hardware adapter selected"
        );
        Ok(None)
    }

    /// Opens a device generation on `adapter` over `instance`, with its
    /// engine — the shared tail of the first request and of a lost
    /// device's recreation.
    async fn open_on(
        instance: &wgpu::Instance,
        adapter: &wgpu::Adapter,
        context: &'static str,
    ) -> Result<GpuGeneration, GpuUnavailable> {
        let required_limits = required_device_limits(adapter);
        let required_features = required_media_features(adapter)?
            | (adapter.features()
                & (wgpu::Features::PIPELINE_CACHE | wgpu::Features::PASSTHROUGH_SHADERS));
        let (device, queue) = open_engine_device(
            adapter,
            &wgpu::DeviceDescriptor {
                label: Some("hydrolysis-engine-device"),
                required_features,
                required_limits,
                memory_hints: cherenkov_gpu::interop::memory_hints(adapter.get_info().backend),
                experimental_features: wgpu::ExperimentalFeatures::default(),
                trace: wgpu::Trace::default(),
            },
        )
        .await
        .map_err(|source| GpuUnavailable::Device {
            context,
            adapter: adapter.get_info().name,
            source,
        })?;
        let context_id = next_gpu_context_id();
        GpuGeneration::open(
            DeviceLoss::observe(
                cherenkov_gpu::interop::SharedDevice {
                    instance: instance.clone(),
                    adapter: adapter.clone(),
                    device,
                    queue,
                },
                context_id,
            ),
            cherenkov_gpu::GpuConfig::default(),
        )
    }

    /// Re-runs the context's adapter pick, device open and engine
    /// creation on `instance` — the lost generation's own — so a
    /// recreated device keeps the surfaces the chain already holds
    /// (water-rs/waterui#2742).
    #[expect(
        clippy::future_not_send,
        reason = "the generation's engine is main-thread Rc state; the caller drives this future with pollster::block_on on its own thread"
    )]
    pub(crate) async fn recreate(
        &self,
        instance: &wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<GpuGeneration, String> {
        let (adapter, inspected) =
            probe_adapters(instance, compatible_surface, self.context, self.backends).await;
        let adapter = adapter.ok_or_else(|| {
            format!(
                "no surface-compatible adapter on the live instance \
                 (inspected: {})",
                inspected.join("; ")
            )
        })?;
        Self::open_on(instance, &adapter, self.context)
            .await
            .map_err(|error| format!("{:#}", waterui_core::Error::from(error)))
    }
}

#[cfg(all(target_arch = "wasm32", feature = "web"))]
pub use web_impl::BrowserWindowError;
#[cfg(all(target_arch = "wasm32", feature = "web"))]
pub use web_impl::ExportedBrowserSurface as BrowserSurface;
#[cfg(all(target_arch = "wasm32", feature = "web"))]
pub use web_impl::ExportedBrowserWindow as BrowserWindow;
#[cfg(all(
    target_arch = "wasm32",
    feature = "web",
    any(feature = "video", feature = "webview-system")
))]
pub use web_impl::OcclusionShields;
#[cfg(all(target_arch = "wasm32", feature = "web"))]
pub use web_impl::report_fatal_error;
#[cfg(all(target_arch = "wasm32", feature = "web", feature = "video"))]
pub use web_impl::yield_wheel;

/// Device-loss recovery tests: a simulated loss must swap the surface's
/// generation for a rebuilt device on the same instance, and a streak of
/// losses that never presented ends in the explicit unrecoverable error
/// (water-rs/waterui#2742). Offscreen surfaces exercise the shared
/// `RecoverableGpu` path every host's `ensure_live` runs.
#[cfg(all(test, not(target_arch = "wasm32"), hydrolysis_gpu_painter))]
mod recovery_tests {
    use super::{
        MAX_UNPRODUCTIVE_LOSSES, OffscreenGpuContext, OffscreenSurface, PresentationSurface,
    };

    const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

    fn test_surface() -> (OffscreenGpuContext, OffscreenSurface) {
        let context = OffscreenGpuContext::for_tests();
        let surface = OffscreenSurface::on_context(context.clone(), 4, 4, FORMAT);
        (context, surface)
    }

    #[test]
    fn a_lost_generation_is_rebuilt_on_the_same_context() {
        let (context, mut surface) = test_surface();
        let original = surface.device_loss().gpu_context().context_id;
        surface
            .device_loss()
            .simulate_loss("driver reported the device gone");
        PresentationSurface::ensure_live(&mut surface).expect("one loss stays within the budget");
        let live = surface.device_loss();
        assert_ne!(
            live.gpu_context().context_id,
            original,
            "a lost device must be replaced, not kept"
        );
        assert!(!live.is_lost(), "the rebuilt generation is live");
        // The surface renders on a clone of the context's live generation:
        // the context swapped to the same rebuilt device.
        assert_eq!(
            context.inner.gpu.generation().gpu_context().context_id,
            live.gpu_context().context_id
        );
    }

    #[test]
    fn a_failed_rebuild_leaves_the_loss_reported_until_a_retry_succeeds() {
        let (context, mut surface) = test_surface();
        surface.device_loss().simulate_loss("gone");
        let live = context
            .inner
            .gpu
            .ensure_live(|_| Err("no adapter".to_owned()))
            .expect("one failed rebuild stays within the budget");
        assert!(
            live.loss().is_lost(),
            "a failed rebuild keeps the dead generation in place"
        );
        PresentationSurface::ensure_live(&mut surface).expect("the retry stays within the budget");
        assert!(
            !surface.device_loss().is_lost(),
            "the next frame's rebuild succeeds and is adopted"
        );
    }

    #[test]
    fn unproductive_losses_end_in_the_unrecoverable_error() {
        let (_context, mut surface) = test_surface();
        // Every generation dies before presenting a frame; the budget is
        // consecutive, so one loss past MAX_UNPRODUCTIVE_LOSSES exhausts it.
        for _ in 0..MAX_UNPRODUCTIVE_LOSSES {
            surface
                .device_loss()
                .simulate_loss("gone before presenting");
            PresentationSurface::ensure_live(&mut surface).expect("the budget still holds");
        }
        surface
            .device_loss()
            .simulate_loss("gone before presenting");
        let exhausted = PresentationSurface::ensure_live(&mut surface)
            .expect_err("the loss past the budget is terminal");
        assert!(
            exhausted.reason().contains("gone before presenting"),
            "{}",
            exhausted.reason()
        );
        // The dead generation stays live, and later frames do not rebuild it:
        // each reports the same terminal failure.
        let dead = surface.device_loss().gpu_context().context_id;
        assert!(surface.device_loss().is_lost());
        PresentationSurface::ensure_live(&mut surface)
            .expect_err("an exhausted budget stays terminal");
        assert_eq!(surface.device_loss().gpu_context().context_id, dead);
        assert!(surface.device_loss().is_lost());
        // A caller asking for a frame gets the loss as an error.
        let lost = surface
            .acquire()
            .expect_err("an unrecoverable surface hands out no frame");
        assert!(
            lost.reason().contains("gone before presenting"),
            "{}",
            lost.reason()
        );
    }

    #[test]
    fn a_lost_scene_surface_reports_the_loss_from_its_readback() {
        let context = OffscreenGpuContext::for_tests();
        let mut scene = super::OffscreenSceneSurface::on_context(context, 4, 4)
            .expect("a test host creates the engine on its device");
        scene
            .target
            .device_loss()
            .simulate_loss("gone under the scene");
        let error = scene
            .readback_rgba8()
            .expect_err("a lost device reads back no frame");
        assert!(
            matches!(&error, crate::ReadbackError::DeviceLost(lost) if lost.reason().contains("gone under the scene")),
            "{error}"
        );
    }

    #[test]
    fn a_loss_after_a_presented_frame_resets_the_streak() {
        let (_context, mut surface) = test_surface();
        for _ in 0..(MAX_UNPRODUCTIVE_LOSSES * 2) {
            // A generation that got a frame through is productive: its
            // death counts a fresh streak, never accumulating to the panic.
            surface
                .device_loss()
                .gpu_context()
                .presented
                .store(true, std::sync::atomic::Ordering::Relaxed);
            surface.device_loss().simulate_loss("gone after presenting");
            PresentationSurface::ensure_live(&mut surface)
                .expect("a productive generation's loss never exhausts the budget");
            assert!(!surface.device_loss().is_lost());
        }
    }

    #[test]
    fn failed_rebuilds_after_a_presented_frame_exhaust_the_budget() {
        let context = OffscreenGpuContext::for_tests();
        let recoverable = context.recoverable();
        // The generation got a frame through, then its device died for good:
        // its loss starts a fresh streak once, and every failed rebuild that
        // retries it counts against that streak.
        let dead = recoverable.generation();
        dead.gpu_context()
            .presented
            .store(true, std::sync::atomic::Ordering::Relaxed);
        dead.loss.simulate_loss("gone after presenting");
        for _ in 0..MAX_UNPRODUCTIVE_LOSSES {
            recoverable
                .ensure_live(|_| Err("no adapter".to_owned()))
                .expect("the budget still holds");
        }
        let exhausted = recoverable
            .ensure_live(|_| Err("no adapter".to_owned()))
            .expect_err("the failed rebuild past the budget is terminal");
        assert!(
            exhausted.reason().contains("no adapter"),
            "{}",
            exhausted.reason()
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn offscreen_gpu_context_drop_joins_render_thread() {
        use std::rc::Rc;

        use cherenkov::RenderError;

        let context = OffscreenGpuContext::for_tests();
        let engine = Rc::clone(&context.recoverable().generation().engine().engine);
        assert!(engine.memory().is_ok());

        drop(context);

        assert!(
            matches!(engine.memory(), Err(RenderError::Thread)),
            "offscreen teardown must join the Cherenkov render thread before returning"
        );
    }
}
