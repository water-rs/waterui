//! Live camera preview view ([`CameraPreview`] / [`camera_preview`]) and
//! reactive camera controller ([`CameraSession`]).
//!
//! Frames stream from `waterkit-camera` directly on the host GPU device
//! through [`ExternalFrameView`] with no CPU round-trip.

use alloc::rc::Rc;
use alloc::sync::Arc;
use core::cell::RefCell;
use core::fmt;
use std::sync::Mutex;

use futures::StreamExt as _;
use waterkit_camera::{
    Camera, CameraConfig, CameraError, ColorPrimaries, ColorRange, Frame as CameraFrame,
    FrameConverter, MatrixCoefficients, TransferFunction, VideoColorInfo,
};
use waterui_core::layout::{ProposalSize, Size, StretchAxis, ViewDimensions};
use waterui_core::reactive::signal::IntoComputed;
use waterui_core::reactive::{
    Binding, Computed, Signal as _, SignalExt as _, binding, impl_constant,
};
use waterui_core::{Environment, Native, NativeView, Str, View};
use waterui_frame_rate::FrameRate;
use waterui_graphics::gpu::external::{ExternalFrameSource, ExternalFrameView, FrameOutput};
use waterui_graphics::gpu::interop::{
    ChromaSiting, ExternalFrame, FrameColor, Primaries, RgbAlpha, Transfer, YuvMatrix, YuvRange,
};
use waterui_layout::ContentMode;

/// Which physical camera device a [`CameraSession`] opens.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CameraFacing {
    /// Platform default camera (back camera on mobile, primary webcam on desktop).
    #[default]
    Default,
    /// Rear-facing (world-facing) camera.
    Back,
    /// Front-facing (user-facing) camera.
    Front,
    /// A specific device selected by its `waterkit_camera::CameraInfo::id`.
    DeviceId(Str),
}

/// Preview rotation override applied on top of the camera's natural upright
/// orientation.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CameraOrientation {
    /// Follow the camera frame's reported upright orientation automatically.
    #[default]
    Automatic,
    /// Upright (`0°` additional rotation).
    Portrait,
    /// Quarter turn clockwise (`90°`).
    LandscapeRight,
    /// Half turn (`180°`).
    PortraitUpsideDown,
    /// Three-quarter turn clockwise (`270°`).
    LandscapeLeft,
}

impl CameraOrientation {
    /// Additional clockwise rotation in degrees.
    #[must_use]
    pub const fn clockwise_degrees(self) -> f32 {
        match self {
            Self::Automatic | Self::Portrait => 0.0,
            Self::LandscapeRight => 90.0,
            Self::PortraitUpsideDown => 180.0,
            Self::LandscapeLeft => 270.0,
        }
    }

    /// Whether this override exchanges the preview's width and height.
    #[must_use]
    pub const fn swaps_dimensions(self) -> bool {
        matches!(self, Self::LandscapeRight | Self::LandscapeLeft)
    }
}

/// Lifecycle state reported by a [`CameraSession`].
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CameraSessionState {
    /// No preview surface is currently streaming this session.
    #[default]
    Idle,
    /// Opening the camera device and starting capture.
    Starting,
    /// Actively delivering frames of `(width, height)` upright pixels.
    Running {
        /// Upright frame width in pixels.
        width: u32,
        /// Upright frame height in pixels.
        height: u32,
    },
    /// Opening or streaming failed with a diagnostic message.
    Error(Str),
}

impl_constant!(CameraFacing, CameraOrientation, CameraSessionState);

/// Converts a static [`ContentMode`] or reactive signal of [`ContentMode`] into
/// a [`Computed<ContentMode>`].
pub trait IntoContentMode {
    /// Produces a reactive [`Computed<ContentMode>`].
    fn into_content_mode(self) -> Computed<ContentMode>;
}

impl IntoContentMode for ContentMode {
    fn into_content_mode(self) -> Computed<ContentMode> {
        Computed::constant(self)
    }
}

impl IntoContentMode for Binding<ContentMode> {
    fn into_content_mode(self) -> Computed<ContentMode> {
        self.computed()
    }
}

impl IntoContentMode for &Binding<ContentMode> {
    fn into_content_mode(self) -> Computed<ContentMode> {
        self.computed()
    }
}

impl IntoContentMode for Computed<ContentMode> {
    fn into_content_mode(self) -> Computed<ContentMode> {
        self
    }
}

impl IntoContentMode for &Computed<ContentMode> {
    fn into_content_mode(self) -> Computed<ContentMode> {
        self.clone()
    }
}

type FrameTap = Arc<dyn Fn(&CameraFrame) + Send + Sync>;
type CustomSourceFactory = Rc<RefCell<Option<Box<dyn ExternalFrameSource>>>>;

enum SessionBackend {
    Managed {
        config: CameraConfig,
        facing: Binding<CameraFacing>,
    },
    Attached {
        camera: Arc<Camera>,
    },
    Custom {
        source: CustomSourceFactory,
    },
}

struct CameraSessionInner {
    backend: SessionBackend,
    state: Binding<CameraSessionState>,
    resolution: Binding<Option<(u32, u32)>>,
    taps: Arc<Mutex<Vec<FrameTap>>>,
}

/// Reactive handle to a live camera stream shared between application logic and
/// [`CameraPreview`].
///
/// Cloning a [`CameraSession`] creates another handle to the same underlying
/// session state and controls.
#[derive(Clone)]
pub struct CameraSession {
    inner: Rc<CameraSessionInner>,
}

impl fmt::Debug for CameraSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CameraSession")
            .field("state", &self.inner.state.snapshot())
            .field("resolution", &self.inner.resolution.snapshot())
            .finish_non_exhaustive()
    }
}

impl Default for CameraSession {
    fn default() -> Self {
        Self::new()
    }
}

impl CameraSession {
    /// Creates a managed session targeting the platform's default camera with
    /// [`CameraConfig::default`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_facing(CameraFacing::Default, CameraConfig::default())
    }

    /// Creates a managed session targeting the front-facing camera.
    #[must_use]
    pub fn front() -> Self {
        Self::with_facing(CameraFacing::Front, CameraConfig::default())
    }

    /// Creates a managed session targeting the back-facing camera.
    #[must_use]
    pub fn back() -> Self {
        Self::with_facing(CameraFacing::Back, CameraConfig::default())
    }

    /// Creates a managed session targeting a specific camera identifier.
    #[must_use]
    pub fn device(id: impl Into<Str>) -> Self {
        Self::with_facing(CameraFacing::DeviceId(id.into()), CameraConfig::default())
    }

    /// Creates a managed session with an explicit [`CameraFacing`] and
    /// [`CameraConfig`].
    #[must_use]
    pub fn with_facing(facing: CameraFacing, config: CameraConfig) -> Self {
        Self {
            inner: Rc::new(CameraSessionInner {
                backend: SessionBackend::Managed {
                    config,
                    facing: binding(facing),
                },
                state: binding(CameraSessionState::Idle),
                resolution: binding(None),
                taps: Arc::new(Mutex::new(Vec::new())),
            }),
        }
    }

    /// Wraps an already-opened [`waterkit_camera::Camera`] for live preview.
    #[must_use]
    pub fn from_camera(camera: Arc<Camera>) -> Self {
        let res = camera.resolution();
        let initial_res = (res.width > 0 && res.height > 0).then_some((res.width, res.height));
        Self {
            inner: Rc::new(CameraSessionInner {
                backend: SessionBackend::Attached { camera },
                state: binding(CameraSessionState::Idle),
                resolution: binding(initial_res),
                taps: Arc::new(Mutex::new(Vec::new())),
            }),
        }
    }

    /// Creates a session backed by a custom [`ExternalFrameSource`] (useful for
    /// tests and synthetic pipelines without physical camera hardware).
    #[must_use]
    pub fn from_external_source(source: impl ExternalFrameSource) -> Self {
        Self {
            inner: Rc::new(CameraSessionInner {
                backend: SessionBackend::Custom {
                    source: Rc::new(RefCell::new(Some(Box::new(source)))),
                },
                state: binding(CameraSessionState::Idle),
                resolution: binding(None),
                taps: Arc::new(Mutex::new(Vec::new())),
            }),
        }
    }

    /// Returns the reactive lifecycle state of this camera session.
    #[must_use]
    pub fn state(&self) -> Computed<CameraSessionState> {
        self.inner.state.computed()
    }

    /// Returns the reactive upright frame resolution `(width, height)`, once
    /// known.
    #[must_use]
    pub fn resolution(&self) -> Computed<Option<(u32, u32)>> {
        self.inner.resolution.computed()
    }

    /// Returns the two-way [`CameraFacing`] binding for managed sessions, or
    /// `None` for attached / custom sessions.
    #[must_use]
    pub fn facing(&self) -> Option<Binding<CameraFacing>> {
        match &self.inner.backend {
            SessionBackend::Managed { facing, .. } => Some(facing.clone()),
            SessionBackend::Attached { .. } | SessionBackend::Custom { .. } => None,
        }
    }

    /// Switches the active camera on a managed session.
    pub fn set_facing(&self, next: CameraFacing) {
        if let SessionBackend::Managed { facing, .. } = &self.inner.backend {
            facing.set(next);
        }
    }

    /// Registers a frame observer invoked on each captured GPU [`CameraFrame`]
    /// before presentation (used by live analyzers such as barcode scanners).
    pub fn on_frame(&self, tap: impl Fn(&CameraFrame) + Send + Sync + 'static) {
        if let Ok(mut taps) = self.inner.taps.lock() {
            taps.push(Arc::new(tap));
        }
    }

    fn build_external_frame_view(&self) -> ExternalFrameView {
        match &self.inner.backend {
            SessionBackend::Custom { source } => {
                if let Some(custom) = source.borrow_mut().take() {
                    return ExternalFrameView::new(BoxedExternalSource(custom));
                }
                ExternalFrameView::new(IdleExternalSource)
            }
            SessionBackend::Attached { camera } => {
                ExternalFrameView::new(CameraStreamSource::attached(
                    Arc::clone(camera),
                    self.inner.state.clone(),
                    self.inner.resolution.clone(),
                    Arc::clone(&self.inner.taps),
                ))
            }
            SessionBackend::Managed { config, facing } => {
                ExternalFrameView::new(CameraStreamSource::managed(
                    config.clone(),
                    facing.clone(),
                    self.inner.state.clone(),
                    self.inner.resolution.clone(),
                    Arc::clone(&self.inner.taps),
                ))
            }
        }
    }
}

/// Converts a camera handle into a [`CameraSession`] for [`CameraPreview`].
pub trait IntoCameraSource {
    /// Produces the [`CameraSession`] backing the preview.
    fn into_camera_source(self) -> CameraSession;
}

impl IntoCameraSource for CameraSession {
    fn into_camera_source(self) -> CameraSession {
        self
    }
}

impl IntoCameraSource for &CameraSession {
    fn into_camera_source(self) -> CameraSession {
        self.clone()
    }
}

impl IntoCameraSource for Arc<Camera> {
    fn into_camera_source(self) -> CameraSession {
        CameraSession::from_camera(self)
    }
}

impl IntoCameraSource for &Arc<Camera> {
    fn into_camera_source(self) -> CameraSession {
        CameraSession::from_camera(Arc::clone(self))
    }
}

/// Backend configuration for [`CameraPreview`].
pub struct CameraPreviewConfig {
    session: CameraSession,
    content_mode: Computed<ContentMode>,
    mirrored: Computed<bool>,
    orientation: Computed<CameraOrientation>,
}

impl fmt::Debug for CameraPreviewConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CameraPreviewConfig")
            .field("session", &self.session)
            .field("content_mode", &self.content_mode.snapshot())
            .field("mirrored", &self.mirrored.snapshot())
            .field("orientation", &self.orientation.snapshot())
            .finish()
    }
}

impl CameraPreviewConfig {
    /// Returns the backing [`CameraSession`].
    #[must_use]
    pub const fn session(&self) -> &CameraSession {
        &self.session
    }

    /// Returns the reactive [`ContentMode`] (`Fit` or `Fill`).
    #[must_use]
    pub const fn content_mode(&self) -> &Computed<ContentMode> {
        &self.content_mode
    }

    /// Returns the reactive horizontal mirroring flag.
    #[must_use]
    pub const fn mirrored(&self) -> &Computed<bool> {
        &self.mirrored
    }

    /// Returns the reactive [`CameraOrientation`] override.
    #[must_use]
    pub const fn orientation(&self) -> &Computed<CameraOrientation> {
        &self.orientation
    }

    /// Consumes the config into its parts plus the zero-copy
    /// [`ExternalFrameView`] that pumps GPU camera frames onto the host device.
    #[must_use]
    pub fn into_parts_with_external_view(
        self,
    ) -> (
        CameraSession,
        Computed<ContentMode>,
        Computed<bool>,
        Computed<CameraOrientation>,
        ExternalFrameView,
    ) {
        let external = self.session.build_external_frame_view();
        (
            self.session,
            self.content_mode,
            self.mirrored,
            self.orientation,
            external,
        )
    }
}

impl NativeView for CameraPreviewConfig {
    fn stretch_axis(&self) -> StretchAxis {
        StretchAxis::Both
    }
}

/// Live camera preview view with configurable content mode, horizontal
/// mirroring, and orientation.
///
/// # Examples
///
/// ```rust,no_run
/// use waterui_layout::ContentMode;
/// use waterui_media::camera::{CameraPreview, CameraSession, camera_preview};
///
/// let camera = CameraSession::front();
/// let _preview = camera_preview(&camera)
///     .content_mode(ContentMode::Fill)
///     .mirrored(true);
/// let _general = CameraPreview::new(&camera);
/// ```
#[derive(Debug)]
pub struct CameraPreview {
    session: CameraSession,
    content_mode: Computed<ContentMode>,
    mirrored: Computed<bool>,
    orientation: Computed<CameraOrientation>,
}

impl CameraPreview {
    /// Creates a live camera preview backed by `source` with
    /// [`ContentMode::Fill`], unmirrored, and [`CameraOrientation::Automatic`].
    #[must_use]
    pub fn new(source: impl IntoCameraSource) -> Self {
        Self {
            session: source.into_camera_source(),
            content_mode: Computed::constant(ContentMode::Fill),
            mirrored: false.into_computed(),
            orientation: CameraOrientation::Automatic.into_computed(),
        }
    }

    /// Sets how the camera frame scales inside the preview bounds
    /// ([`ContentMode::Fit`] letterboxes; [`ContentMode::Fill`] fills and clips).
    #[must_use]
    pub fn content_mode(mut self, mode: impl IntoContentMode) -> Self {
        self.content_mode = mode.into_content_mode();
        self
    }

    /// Controls whether the preview image is mirrored horizontally (typical for
    /// front-facing selfie cameras).
    #[must_use]
    pub fn mirrored(mut self, mirrored: impl IntoComputed<bool>) -> Self {
        self.mirrored = mirrored.into_computed();
        self
    }

    /// Applies an explicit [`CameraOrientation`] override on top of the
    /// camera's natural upright orientation.
    #[must_use]
    pub fn orientation(mut self, orientation: impl IntoComputed<CameraOrientation>) -> Self {
        self.orientation = orientation.into_computed();
        self
    }

    /// Converts this view into its backend [`CameraPreviewConfig`].
    #[must_use]
    pub fn into_config(self) -> CameraPreviewConfig {
        CameraPreviewConfig {
            session: self.session,
            content_mode: self.content_mode,
            mirrored: self.mirrored,
            orientation: self.orientation,
        }
    }
}

/// Ergonomic entry point for [`CameraPreview::new`].
#[must_use]
pub fn camera_preview(source: impl IntoCameraSource) -> CameraPreview {
    CameraPreview::new(source)
}

impl View for CameraPreview {
    fn body(self, _env: &Environment) -> impl View {
        Native::new(self.into_config())
    }

    fn dispatch<B: waterui_core::backend::Backend>(
        self,
        backend: &mut B,
        env: &Environment,
        ctx: B::Ctx,
    ) -> B::Output {
        Native::new(self.into_config()).dispatch(backend, env, ctx)
    }
}

/// Computes the centered `(x, y, width, height)` rect for a camera frame of
/// `frame_size` placed inside `container` using `content_mode` and
/// `orientation`.
///
/// When `frame_size` is `None` or degenerate, returns `(0.0, 0.0, container.width, container.height)`.
#[must_use]
pub fn camera_preview_frame_rect(
    container: Size,
    frame_size: Option<(u32, u32)>,
    content_mode: ContentMode,
    orientation: CameraOrientation,
) -> (f32, f32, f32, f32) {
    let cw = container.width.max(0.0);
    let ch = container.height.max(0.0);
    let Some((raw_w, raw_h)) = frame_size else {
        return (0.0, 0.0, cw, ch);
    };
    if raw_w == 0 || raw_h == 0 || cw <= 0.0 || ch <= 0.0 {
        return (0.0, 0.0, cw, ch);
    }
    let (eff_w, eff_h) = if orientation.swaps_dimensions() {
        (raw_h, raw_w)
    } else {
        (raw_w, raw_h)
    };
    #[allow(clippy::cast_precision_loss)]
    let aspect = (eff_w as f32) / (eff_h as f32);
    let container_aspect = cw / ch;
    let (w, h) = match content_mode {
        ContentMode::Fit => {
            if container_aspect > aspect {
                (ch * aspect, ch)
            } else {
                (cw, cw / aspect)
            }
        }
        ContentMode::Fill => {
            if container_aspect > aspect {
                (cw, cw / aspect)
            } else {
                (ch * aspect, ch)
            }
        }
    };
    let x = (cw - w) * 0.5;
    let y = (ch - h) * 0.5;
    (x, y, w, h)
}

/// Converts a `waterkit-camera` [`VideoColorInfo`] into the corresponding
/// `cherenkov-gpu` [`FrameColor`] for zero-copy RGB presentation.
#[must_use]
pub const fn video_color_to_frame_color(info: VideoColorInfo) -> FrameColor {
    let primaries = match info.primaries {
        ColorPrimaries::DisplayP3 => Primaries::DisplayP3,
        ColorPrimaries::Bt2020 => Primaries::Bt2020,
        ColorPrimaries::Bt601 | ColorPrimaries::Bt709 => Primaries::Bt709,
    };
    let transfer = match info.transfer {
        TransferFunction::Sdr => Transfer::Srgb,
        TransferFunction::Pq => Transfer::Pq,
        TransferFunction::Hlg => Transfer::Hlg,
    };
    let matrix = match info.matrix {
        MatrixCoefficients::Bt601 => YuvMatrix::Bt601,
        MatrixCoefficients::Bt709 => YuvMatrix::Bt709,
        MatrixCoefficients::Bt2020ConstantLuminance
        | MatrixCoefficients::Bt2020NonConstantLuminance => YuvMatrix::Bt2020,
    };
    let range = match info.range {
        ColorRange::Limited => YuvRange::Video,
        ColorRange::Full => YuvRange::Full,
    };
    FrameColor {
        matrix,
        range,
        chroma_siting: ChromaSiting::CENTERED,
        primaries,
        transfer,
        reference_white: 203.0,
        hlg_peak: 1000.0,
    }
}

struct BoxedExternalSource(Box<dyn ExternalFrameSource>);

impl ExternalFrameSource for BoxedExternalSource {
    fn start(&mut self, output: FrameOutput) {
        self.0.start(output);
    }

    fn is_opaque(&self) -> bool {
        self.0.is_opaque()
    }

    fn intrinsic_size(&self) -> Option<Size> {
        self.0.intrinsic_size()
    }

    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        self.0.measure(proposal)
    }

    fn preferred_surface_hdr(&self) -> Option<bool> {
        self.0.preferred_surface_hdr()
    }
}

struct IdleExternalSource;

impl ExternalFrameSource for IdleExternalSource {
    fn start(&mut self, _output: FrameOutput) {}

    fn is_opaque(&self) -> bool {
        true
    }
}

enum StreamMode {
    Attached(Arc<Camera>),
    Managed {
        config: CameraConfig,
        facing: Binding<CameraFacing>,
    },
}

struct CameraStreamSource {
    mode: StreamMode,
    state: Binding<CameraSessionState>,
    resolution: Binding<Option<(u32, u32)>>,
    taps: Arc<Mutex<Vec<FrameTap>>>,
}

impl CameraStreamSource {
    const fn attached(
        camera: Arc<Camera>,
        state: Binding<CameraSessionState>,
        resolution: Binding<Option<(u32, u32)>>,
        taps: Arc<Mutex<Vec<FrameTap>>>,
    ) -> Self {
        Self {
            mode: StreamMode::Attached(camera),
            state,
            resolution,
            taps,
        }
    }

    const fn managed(
        config: CameraConfig,
        facing: Binding<CameraFacing>,
        state: Binding<CameraSessionState>,
        resolution: Binding<Option<(u32, u32)>>,
        taps: Arc<Mutex<Vec<FrameTap>>>,
    ) -> Self {
        Self {
            mode: StreamMode::Managed { config, facing },
            state,
            resolution,
            taps,
        }
    }
}

impl ExternalFrameSource for CameraStreamSource {
    fn start(&mut self, output: FrameOutput) {
        let shared = output.shared_device().clone();
        let state = self.state.clone();
        let resolution = self.resolution.clone();
        let taps = Arc::clone(&self.taps);

        match &self.mode {
            StreamMode::Attached(camera) => {
                let camera = Arc::clone(camera);
                state.set(CameraSessionState::Starting);
                executor_core::spawn_local(async move {
                    pump_camera_frames(
                        &camera,
                        &output,
                        &shared.device,
                        &shared.queue,
                        &state,
                        &resolution,
                        &taps,
                    )
                    .await;
                    if !output.is_retired() {
                        state.set(CameraSessionState::Idle);
                    }
                })
                .detach();
            }
            StreamMode::Managed { config, facing } => {
                let config = config.clone();
                let facing = facing.clone();
                executor_core::spawn_local(async move {
                    while !output.is_retired() {
                        let target = facing.snapshot();
                        state.set(CameraSessionState::Starting);
                        let camera_id = match resolve_camera_id(&target) {
                            Ok(id) => id,
                            Err(err) => {
                                state.set(CameraSessionState::Error(Str::from(err.to_string())));
                                return;
                            }
                        };
                        let camera = match Camera::open(
                            &camera_id,
                            config.clone(),
                            Arc::new(shared.device.clone()),
                            Arc::new(shared.queue.clone()),
                        )
                        .await
                        {
                            Ok(cam) => cam,
                            Err(err) => {
                                state.set(CameraSessionState::Error(Str::from(err.to_string())));
                                return;
                            }
                        };
                        if config.frame_rate > 0 {
                            #[allow(clippy::cast_precision_loss)]
                            output
                                .set_source_rate(Some(FrameRate::fixed(config.frame_rate as f32)));
                        }
                        let mut frames = core::pin::pin!(camera.frames());
                        let mut converter = if FrameConverter::check_device(&shared.device).is_ok()
                        {
                            Some(FrameConverter::new(&shared.device))
                        } else {
                            None
                        };
                        while !output.is_retired() && facing.snapshot() == target {
                            let Some(next) = frames.next().await else {
                                break;
                            };
                            match next {
                                Ok(frame) => {
                                    if !present_camera_frame(
                                        &frame,
                                        &mut converter,
                                        &output,
                                        &shared.device,
                                        &shared.queue,
                                        &state,
                                        &resolution,
                                        &taps,
                                    ) {
                                        return;
                                    }
                                }
                                Err(err) => {
                                    state
                                        .set(CameraSessionState::Error(Str::from(err.to_string())));
                                    return;
                                }
                            }
                        }
                    }
                    state.set(CameraSessionState::Idle);
                })
                .detach();
            }
        }
    }

    fn is_opaque(&self) -> bool {
        true
    }
}

fn resolve_camera_id(facing: &CameraFacing) -> Result<alloc::string::String, CameraError> {
    let cameras = Camera::list()?;
    let selected = match facing {
        CameraFacing::Default => cameras.first(),
        CameraFacing::Front => cameras
            .iter()
            .find(|info| info.is_front_facing)
            .or_else(|| cameras.first()),
        CameraFacing::Back => cameras
            .iter()
            .find(|info| !info.is_front_facing)
            .or_else(|| cameras.first()),
        CameraFacing::DeviceId(id) => cameras.iter().find(|info| info.id == id.as_str()),
    };
    let info =
        selected.ok_or_else(|| CameraError::NotFound("no matching camera available".into()))?;
    Ok(info.id.clone())
}

#[expect(
    clippy::future_not_send,
    reason = "runs on the UI thread via spawn_local with non-Send Binding handles"
)]
async fn pump_camera_frames(
    camera: &Camera,
    output: &FrameOutput,
    device: &waterkit_camera::wgpu::Device,
    queue: &waterkit_camera::wgpu::Queue,
    state: &Binding<CameraSessionState>,
    resolution: &Binding<Option<(u32, u32)>>,
    taps: &Arc<Mutex<Vec<FrameTap>>>,
) {
    let mut converter = if FrameConverter::check_device(device).is_ok() {
        Some(FrameConverter::new(device))
    } else {
        None
    };
    let mut frames = core::pin::pin!(camera.frames());
    while !output.is_retired() {
        let Some(next) = frames.next().await else {
            break;
        };
        match next {
            Ok(frame) => {
                if !present_camera_frame(
                    &frame,
                    &mut converter,
                    output,
                    device,
                    queue,
                    state,
                    resolution,
                    taps,
                ) {
                    return;
                }
            }
            Err(err) => {
                state.set(CameraSessionState::Error(Str::from(err.to_string())));
                return;
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "converts one GPU camera frame on the host device and publishes it to the external-frame mailbox"
)]
fn present_camera_frame(
    frame: &CameraFrame,
    converter: &mut Option<FrameConverter>,
    output: &FrameOutput,
    device: &waterkit_camera::wgpu::Device,
    queue: &waterkit_camera::wgpu::Queue,
    state: &Binding<CameraSessionState>,
    resolution: &Binding<Option<(u32, u32)>>,
    taps: &Arc<Mutex<Vec<FrameTap>>>,
) -> bool {
    if let Ok(guard) = taps.lock() {
        for tap in guard.iter() {
            tap(frame);
        }
    }
    let upright = FrameConverter::upright_size(frame);
    let dims = (upright.width, upright.height);
    if resolution.snapshot() != Some(dims) {
        resolution.set(Some(dims));
    }
    let next_state = CameraSessionState::Running {
        width: upright.width,
        height: upright.height,
    };
    if state.snapshot() != next_state {
        state.set(next_state);
    }

    let Some(conv) = converter.as_mut() else {
        state.set(CameraSessionState::Error(Str::from(
            "camera preview GPU device does not support FrameConverter",
        )));
        return false;
    };
    let target = FrameConverter::create_output(device, frame);
    let mut encoder =
        device.create_command_encoder(&waterkit_camera::wgpu::CommandEncoderDescriptor {
            label: Some("waterui-camera-preview-convert"),
        });
    if let Err(err) = conv.encode(device, &mut encoder, frame, &target) {
        state.set(CameraSessionState::Error(Str::from(err.to_string())));
        return false;
    }
    queue.submit([encoder.finish()]);

    let color = video_color_to_frame_color(frame.color());
    let Ok(external) = ExternalFrame::rgb(target, RgbAlpha::Opaque, color) else {
        state.set(CameraSessionState::Error(Str::from(
            "camera preview frame format rejected by external-frame layer",
        )));
        return false;
    };
    output.present(external).is_ok()
}

#[cfg(test)]
mod tests {
    use super::{
        CameraFacing, CameraOrientation, CameraPreview, CameraSession, CameraSessionState,
        camera_preview, camera_preview_frame_rect, video_color_to_frame_color,
    };
    use waterkit_camera::{
        ColorPrimaries, ColorRange, MatrixCoefficients, TransferFunction, VideoColorInfo,
    };
    use waterui_core::layout::Size;
    use waterui_core::reactive::Signal as _;
    use waterui_graphics::gpu::interop::{Primaries, Transfer, YuvMatrix, YuvRange};
    use waterui_layout::ContentMode;

    #[test]
    fn frame_rect_fits_and_fills_and_swaps_on_quarter_turns() {
        let container = Size::new(400.0, 400.0);
        // 16:9 landscape frame inside square 400x400:
        let (x, y, w, h) = camera_preview_frame_rect(
            container,
            Some((1600, 900)),
            ContentMode::Fit,
            CameraOrientation::Automatic,
        );
        assert!((w - 400.0).abs() < 1e-3);
        assert!((h - 225.0).abs() < 1e-3);
        assert!(x.abs() < 1e-3);
        assert!((y - 87.5).abs() < 1e-3);

        let (fx, fy, fw, fh) = camera_preview_frame_rect(
            container,
            Some((1600, 900)),
            ContentMode::Fill,
            CameraOrientation::Automatic,
        );
        assert!((fh - 400.0).abs() < 1e-3);
        assert!((fw - (400.0 * 16.0 / 9.0)).abs() < 1e-2);
        assert!(fx < 0.0);
        assert!(fy.abs() < 1e-3);

        // Rotating 90° swaps 1600x900 -> 900x1600 portrait inside 400x400 Fit:
        let (rx, ry, rw, rh) = camera_preview_frame_rect(
            container,
            Some((1600, 900)),
            ContentMode::Fit,
            CameraOrientation::LandscapeRight,
        );
        assert!((rw - 225.0).abs() < 1e-3);
        assert!((rh - 400.0).abs() < 1e-3);
        assert!((rx - 87.5).abs() < 1e-3);
        assert!(ry.abs() < 1e-3);
    }

    #[test]
    fn video_color_maps_primaries_transfer_matrix_and_range() {
        let info = VideoColorInfo {
            primaries: ColorPrimaries::DisplayP3,
            transfer: TransferFunction::Sdr,
            matrix: MatrixCoefficients::Bt709,
            range: ColorRange::Full,
            ..VideoColorInfo::default()
        };
        let mapped = video_color_to_frame_color(info);
        assert_eq!(mapped.primaries, Primaries::DisplayP3);
        assert_eq!(mapped.transfer, Transfer::Srgb);
        assert_eq!(mapped.matrix, YuvMatrix::Bt709);
        assert_eq!(mapped.range, YuvRange::Full);
    }

    #[test]
    fn session_and_preview_builder_configure_reactive_attributes() {
        let session = CameraSession::front();
        assert_eq!(session.state().snapshot(), CameraSessionState::Idle);
        assert_eq!(
            session.facing().expect("managed facing").snapshot(),
            CameraFacing::Front
        );
        session.set_facing(CameraFacing::Back);
        assert_eq!(
            session.facing().expect("managed facing").snapshot(),
            CameraFacing::Back
        );

        let config = camera_preview(&session)
            .content_mode(ContentMode::Fit)
            .mirrored(true)
            .orientation(CameraOrientation::LandscapeLeft)
            .into_config();
        assert_eq!(config.content_mode().snapshot(), ContentMode::Fit);
        assert!(config.mirrored().snapshot());
        assert_eq!(
            config.orientation().snapshot(),
            CameraOrientation::LandscapeLeft
        );

        let _general = CameraPreview::new(&session);
    }
}
