//! Owned snapshot rendering for the GPU-bearing icon/drag/cache consumers:
//! the same native-plus-output compositor `ViewCapture` runs for
//! effect views, pointed at an owned Metal texture, with one final RGBA8
//! readback at the end.
//!
//! A capture through here is a deliberate render destination of the same
//! producer — never a CPU screenshot path, a duplicated producer, or an
//! onscreen presentation. External surfaces inside the subtree take part
//! through their `CapturableSurface` contract, so a GPU surface or a
//! nested filter contributes real pixels rather than a blank.

#[cfg(any(
    waterui_feature = "capture",
    macos_drive_capture,
    feature = "native-test"
))]
use std::cell::Cell;
use std::cell::RefCell;
#[cfg(macos_drive_capture)]
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

#[cfg(macos_drive_capture)]
use cocoa_ui::bitmap::HdrRaster;
#[cfg(macos_drive_capture)]
use cocoa_ui::dynamic_range::{DynamicRange, apply_to_view};
#[cfg(target_os = "macos")]
use cocoa_ui::objc2::AnyThread;
use cocoa_ui::objc2::MainThreadOnly;
use cocoa_ui::objc2::rc::Retained;
use cocoa_ui::objc2::runtime::ProtocolObject;
#[cfg(target_os = "macos")]
use cocoa_ui::objc2_core_foundation::CGSize;
use cocoa_ui::objc2_metal::{
    MTLDevice, MTLOrigin, MTLPixelFormat, MTLRegion, MTLSize, MTLStorageMode, MTLTexture,
    MTLTextureDescriptor, MTLTextureUsage,
};
#[cfg(macos_drive_capture)]
use cocoa_ui::view::bounds as view_bounds;
#[cfg(macos_drive_capture)]
use half::f16;
use waterui_backend_core::Environment;

#[cfg(render_server_capture)]
use crate::capture::CaptureError as NativeCaptureError;

/// The platform's native image object — `NSImage` on macOS, `UIImage` on
/// iOS — the type icon and drag endpoints publish.
#[cfg(target_os = "macos")]
type PlatformImage = cocoa_ui::objc2_app_kit::NSImage;
/// See the macOS alias.
#[cfg(target_os = "ios")]
type PlatformImage = cocoa_ui::objc2_ui_kit::UIImage;

/// One owned RGBA8 premultiplied raster — the single readback the API
/// contract allows.
#[derive(Debug)]
pub struct CapturedRgba {
    /// Row-major RGBA8 premultiplied texels, `width * height * 4` bytes.
    pub pixels: Vec<u8>,
    /// Raster width in pixels.
    pub width: u32,
    /// Raster height in pixels.
    pub height: u32,
}

/// Why [`capture_rgba`] produced no raster.
#[derive(Debug)]
pub enum CaptureFailure {
    /// A GPU surface inside the captured subtree reported a terminal
    /// failure: no recapture on its context generation can produce the
    /// frame. Carries the surface's cause, `Arc`'d.
    GpuSurfaceFailed(Arc<dyn std::error::Error + Send + Sync>),
    /// The capture needs a GPU runtime and the process has none: the
    /// device refused to create it at launch.
    GpuRuntimeUnavailable,
    /// The shared GPU device is unrecoverable — every rebuilt device was
    /// lost before presenting a frame — so no capture can ever produce
    /// pixels.
    GpuUnrecoverable(waterui_graphics::gpu::Unrecoverable),
    /// The native-view composition command buffer ended in a status other
    /// than `Completed`, so the composited frame never landed.
    CompositionFailed {
        /// The status the command buffer ended with.
        status: cocoa_ui::objc2_metal::MTLCommandBufferStatus,
        /// Metal's description of the command buffer's error, when it
        /// attached one.
        error: Option<String>,
    },
    /// No connected window scene can host a detached view's capture window.
    #[cfg(target_os = "ios")]
    NoWindowScene,
    /// The Metal device refused the capture's readback texture.
    TargetAllocation {
        /// The requested target width in pixels.
        width: u32,
        /// The requested target height in pixels.
        height: u32,
    },
    /// The pure-native offscreen capture path (`capture::capture_presented`)
    /// failed to produce a bitmap.
    #[cfg(render_server_capture)]
    NativeCapture(NativeCaptureError),
}

impl core::fmt::Display for CaptureFailure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::GpuSurfaceFailed(_) => {
                f.write_str("a GPU surface in the captured view failed for good")
            }
            Self::GpuRuntimeUnavailable => f.write_str("the process has no GPU runtime"),
            Self::GpuUnrecoverable(unrecoverable) => write!(f, "{unrecoverable}"),
            Self::CompositionFailed { status, error } => {
                write!(
                    f,
                    "the native view composition command buffer ended with status {status:?}"
                )?;
                if let Some(error) = error {
                    write!(f, ": {error}")?;
                }
                Ok(())
            }
            #[cfg(target_os = "ios")]
            Self::NoWindowScene => {
                f.write_str("no UIWindowScene is connected to host the capture window")
            }
            Self::TargetAllocation { width, height } => write!(
                f,
                "the device could not allocate a {width}x{height} capture target"
            ),
            #[cfg(render_server_capture)]
            Self::NativeCapture(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for CaptureFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::GpuSurfaceFailed(cause) => Some(&**cause),
            Self::GpuUnrecoverable(cause) => Some(cause),
            Self::GpuRuntimeUnavailable | Self::CompositionFailed { .. } => None,
            #[cfg(target_os = "ios")]
            Self::NoWindowScene => None,
            Self::TargetAllocation { .. } => None,
            #[cfg(render_server_capture)]
            Self::NativeCapture(cause) => Some(cause),
        }
    }
}

/// A one-shot main-thread signal a completion or redraw callback fires
/// into — the wake half of the capture's async contract.
#[derive(Default)]
struct Signal {
    /// Whether `fire` has run since the last `wait` poll consumed it.
    flag: bool,
    /// The pending waiter, if the future polled before the callback fired.
    waker: Option<Waker>,
}

impl Signal {
    /// Fires the signal — wakes the waiter if one is armed.
    fn fire(self_shared: &Rc<RefCell<Self>>) {
        let waker = {
            let mut this = self_shared.borrow_mut();
            this.flag = true;
            this.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Consumes one signal edge; pends until `fire` runs.
    #[expect(
        clippy::future_not_send,
        reason = "the signal is a main-thread `Rc` the capture's callbacks share"
    )]
    async fn wait(self_shared: &Rc<RefCell<Self>>) {
        core::future::poll_fn(|cx: &mut Context<'_>| {
            let mut this = self_shared.borrow_mut();
            if this.flag {
                this.flag = false;
                Poll::Ready(())
            } else {
                this.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }
}

/// Hosts a detached view in a private offscreen window while a capture
/// needs window-bound control rendering; restores the original parent on
/// drop. `None` while the view already has a window.
pub struct WindowHost {
    /// The temporary window — kept alive for the capture's duration and
    /// never ordered in; the struct's drop restores the view before the
    /// window dies. Never read directly: its only job is to live.
    #[cfg(target_os = "macos")]
    #[expect(
        dead_code,
        reason = "the never-ordered capture window's role is to stay alive for the capture's duration"
    )]
    window: Retained<cocoa_ui::objc2_app_kit::NSWindow>,
    /// See the macOS field.
    #[cfg(target_os = "ios")]
    window: Retained<cocoa_ui::bitmap::CaptureWindow>,
    /// The view's parent before the re-host, restored on drop.
    superview: Option<Retained<cocoa_ui::PlatformView>>,
    /// The sibling the view preceded in `superview` — `AppKit` has no
    /// indexed insert, so restoration is relative to it (`None` = last).
    #[cfg(target_os = "macos")]
    next_sibling: Option<Retained<cocoa_ui::PlatformView>>,
    /// The view's index in `superview`'s subviews — iOS restores by index.
    #[cfg(target_os = "ios")]
    index: usize,
    /// The view's frame before the re-host — the offscreen layout may have
    /// resized it; restored on drop.
    frame: cocoa_ui::Rect,
    /// The view being hosted.
    view: Retained<cocoa_ui::PlatformView>,
}

impl WindowHost {
    /// Re-hosts `view` iff it has no window — native controls need one to
    /// render their chrome. `Ok(None)` while the view already has one.
    ///
    /// The `AppKit` window rasterizes at `scale` (the screen's when `None`);
    /// a `UIWindow` rasterizes at its screen's scale, so `UIKit` does not
    /// apply it.
    ///
    /// # Errors
    ///
    /// [`CaptureFailure::NoWindowScene`] on iOS when no connected
    /// `UIWindowScene` can host the offscreen window.
    #[cfg_attr(
        any(target_os = "macos", all(render_server_capture, catalyst)),
        expect(
            clippy::unnecessary_wraps,
            reason = "non-Catalyst UIKit can fail with NoWindowScene; AppKit and render-server Catalyst always attach"
        )
    )]
    #[cfg_attr(
        target_os = "ios",
        expect(
            unused_variables,
            reason = "a UIWindow rasterizes at its screen's scale"
        )
    )]
    pub fn attach_if_windowless(
        view: &Retained<cocoa_ui::PlatformView>,
        scale: Option<f64>,
        mtm: cocoa_ui::MainThreadMarker,
    ) -> Result<Option<Self>, CaptureFailure> {
        if cocoa_ui::view::window(view).is_some() {
            return Ok(None);
        }
        let bounds = cocoa_ui::view::bounds(view);
        let size = cocoa_ui::Size::new(bounds.size.width.max(1.0), bounds.size.height.max(1.0));
        let frame = cocoa_ui::view::frame(view);
        let superview = cocoa_ui::view::superview(view);
        #[cfg(target_os = "macos")]
        let next_sibling = superview.as_ref().and_then(|parent| {
            let subviews = cocoa_ui::view::subviews(parent);
            subviews
                .iter()
                .position(|sibling| std::ptr::eq(&raw const **sibling, &raw const **view))
                .and_then(|index| subviews.get(index + 1).cloned())
        });
        #[cfg(target_os = "ios")]
        let index = superview
            .as_ref()
            .and_then(|parent| {
                cocoa_ui::view::subviews(parent)
                    .iter()
                    .position(|sibling| std::ptr::eq(&raw const **sibling, &raw const **view))
            })
            .unwrap_or(0);
        #[cfg(target_os = "macos")]
        let window = {
            // The windowless capture contract: the host is never ordered
            // in — a view attached to it still drives AppKit's
            // window-dependent rendering paths for `renderInContext`.
            let window = cocoa_ui::bitmap::capture_window(mtm, size, scale);
            let content = window.contentView().expect("offscreen window content");
            cocoa_ui::view::add_subview(&content, view);
            // Text fields stay out of a capture unless marked dirty — the
            // existing bitmap path's preparation.
            cocoa_ui::bitmap::force_text_fields_display(view);
            window
        };
        #[cfg(target_os = "ios")]
        let window = {
            #[cfg(all(render_server_capture, catalyst))]
            use cocoa_ui::bitmap::scene_less_capture_window;
            use cocoa_ui::bitmap::{any_window_scene, make_offscreen_window, show_capture_window};
            #[cfg(all(render_server_capture, catalyst))]
            use cocoa_ui::uikit::catalyst::BackgroundApplication;

            #[cfg(all(render_server_capture, catalyst))]
            let window = any_window_scene().map_or_else(
                || {
                    let application = BackgroundApplication::bring_up(mtm);
                    scene_less_capture_window(mtm, &application, size)
                },
                |scene| make_offscreen_window(mtm, &scene, size),
            );
            #[cfg(not(all(render_server_capture, catalyst)))]
            let window = {
                let scene = any_window_scene().ok_or(CaptureFailure::NoWindowScene)?;
                make_offscreen_window(mtm, &scene, size)
            };
            // The `UIViewController` containment + unhide + layout is the
            // only correct UIKit mount — a bare `addSubview` leaves the
            // window without a root controller.
            show_capture_window(&window, view, size);
            window
        };
        Ok(Some(Self {
            window,
            superview,
            #[cfg(target_os = "macos")]
            next_sibling,
            #[cfg(target_os = "ios")]
            index,
            frame,
            view: view.clone(),
        }))
    }
}

impl Drop for WindowHost {
    /// Restores the view to its original parent's exact child position and
    /// frame — appending would silently reorder the host's z-order, and a
    /// resized frame would linger.
    fn drop(&mut self) {
        // The macOS capture window was never ordered in — nothing to hide;
        // the iOS one hides first — a re-hosted view must never be left
        // visible inside it — then the view returns to its parent.
        #[cfg(target_os = "ios")]
        cocoa_ui::bitmap::close_capture_window(&self.window);
        cocoa_ui::view::remove_from_superview(&self.view);
        if let Some(superview) = &self.superview {
            #[cfg(target_os = "ios")]
            {
                #[expect(
                    clippy::cast_possible_wrap,
                    reason = "a view hierarchy never reaches `NSInteger::MAX` subviews"
                )]
                superview.insertSubview_atIndex(&self.view, self.index as isize);
            }
            #[cfg(target_os = "macos")]
            match &self.next_sibling {
                Some(sibling) => superview.addSubview_positioned_relativeTo(
                    &self.view,
                    cocoa_ui::objc2_app_kit::NSWindowOrderingMode::Below,
                    Some(&**sibling),
                ),
                None => superview.addSubview(&self.view),
            }
        }
        // The offscreen layout may have resized the view — restore its frame
        // whether or not it had a parent to return to.
        cocoa_ui::view::set_frame(&self.view, self.frame);
    }
}

/// Ends a live capture's external-rendering scopes exactly once — the
/// capture's own `shutdown` must run even when the awaiting task is
/// dropped mid-flight (an icon or drag mount cancelled); `ViewCapture`'s
/// Drop asserts the scopes are gone, so the guard owns that contract.
struct CaptureGuard {
    /// The live capture while `shutdown` is owed.
    capture: Option<Rc<cocoa_ui::capture::ViewCapture>>,
}

impl CaptureGuard {
    /// The capture under guard.
    const fn capture(&self) -> &Rc<cocoa_ui::capture::ViewCapture> {
        self.capture.as_ref().expect("capture guard is armed")
    }
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        if let Some(capture) = self.capture.take() {
            capture.shutdown();
        }
    }
}

/// The shared readback target — `.shared` storage so the one `getBytes` the
/// API permits can run without a blit.
///
/// # Errors
///
/// [`CaptureFailure::TargetAllocation`] when the device refuses the texture.
fn capture_target(
    device: &ProtocolObject<dyn MTLDevice>,
    width: u32,
    height: u32,
    format: MTLPixelFormat,
) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, CaptureFailure> {
    // SAFETY: a 2D descriptor is always valid to construct.
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            format,
            width as usize,
            height as usize,
            false,
        )
    };
    descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
    descriptor.setStorageMode(MTLStorageMode::Shared);
    device
        .newTextureWithDescriptor(&descriptor)
        .ok_or(CaptureFailure::TargetAllocation { width, height })
}

/// `view`'s subtree rendered into an owned `RGBA8` raster at the backing
/// scale of the window it is captured in — `ceil(bounds * scale)` physical
/// pixels.
///
/// The scale is resolved here, after a windowless view has been rehosted:
/// a detached view has no screen and answers `1.0`, while the capture
/// window sits on the screen the image will be shown on.
///
/// The compositor's native raster pass (`CALayer.renderInContext` into
/// shared-buffer memory) and output pass (`CapturableSurface` external
/// rendering) write the texture; one
/// `getBytes` readback follows. A deferred capture — a GPU surface that
/// had no current content, or a context lost mid-capture — is honored by
/// waiting on the surfaces' own redraw wake and recapturing; the future
/// only completes once a frame really landed, so no bogus-ready blank
/// ships. A terminal surface failure ends the loop instead: no redraw
/// can produce the frame on the failed context, so waiting would never
/// return — the typed error propagates to the caller.
///
/// # Errors
///
/// [`CaptureFailure::GpuSurfaceFailed`] with the `Arc`'d cause a
/// surface's terminal `CaptureError::Failed` reported,
/// [`CaptureFailure::CompositionFailed`] when the native-view composition
/// command buffer did not complete,
/// [`CaptureFailure::NoWindowScene`] when a detached view has no window
/// scene to host it, and [`CaptureFailure::TargetAllocation`] when the
/// readback target cannot be allocated. `render_to_rgba` maps them onto
/// its `RenderError`; [`template_image`] and [`drag_image`] log them
/// through [`report_capture_failure`] and answer an empty image.
#[expect(
    clippy::future_not_send,
    reason = "capture runs on the main thread; the future holds the main-thread capture and window host"
)]
pub async fn capture_rgba(
    view: &cocoa_ui::PlatformView,
    env: &Environment,
    mtm: cocoa_ui::MainThreadMarker,
) -> Result<CapturedRgba, CaptureFailure> {
    let view = cocoa_ui::view::retain_base(view);
    let host = WindowHost::attach_if_windowless(&view, None, mtm)?;
    if host.is_some() {
        // A re-hosted view lays out against the offscreen window before the
        // capture reads its actual bounds.
        cocoa_ui::view::layout_immediately(&view);
    }
    let scale = cocoa_ui::view::backing_scale_factor(&view).max(1.0);

    let bounds = cocoa_ui::view::bounds(&view);
    if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 {
        return Ok(CapturedRgba {
            pixels: Vec::new(),
            width: 0,
            height: 0,
        });
    }
    let (width, height) = pixel_extent(bounds.size, scale);

    let capture = Rc::new(cocoa_ui::capture::ViewCapture::new(mtm, view.clone()));
    // `shutdown` is owed even if the awaiting task is cancelled.
    let guard = CaptureGuard {
        capture: Some(capture),
    };

    // The redraw contract: an external surface inside the subtree asks the
    // capture for a new frame through this hook — deferred captures retry
    // when it fires.
    let redraw = Rc::new(RefCell::new(Signal::default()));
    guard.capture().set_on_redraw({
        let redraw = redraw.clone();
        move || Signal::fire(&redraw)
    });

    // Context, device and destination resolve per attempt: a context
    // replacement mid-wait makes the old-generation target obsolete, and
    // the readback must come from the successfully fenced current one.
    let runtime = crate::gpu_runtime::runtime(env).ok_or(CaptureFailure::GpuRuntimeUnavailable)?;
    let target = capture_attempts(
        &runtime,
        guard.capture(),
        &redraw,
        width,
        height,
        MTLPixelFormat::RGBA8Unorm,
        mtm,
    )
    .await?;
    drop(guard);
    drop(host);

    Ok(read_target(&target, width, height))
}

/// The capture pass's pixel extent for a point `size` at `scale` — `ceil`
/// so a positive sub-pixel bound still covers a real pixel row.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a view's pixel dimensions fit u32 and are positive"
)]
fn pixel_extent(size: cocoa_ui::Size, scale: f64) -> (u32, u32) {
    (
        (size.width * scale).ceil() as u32,
        (size.height * scale).ceil() as u32,
    )
}

/// The one permitted readback: `width` × `height` premultiplied RGBA8
/// texels out of the `.shared` capture target.
fn read_target(target: &ProtocolObject<dyn MTLTexture>, width: u32, height: u32) -> CapturedRgba {
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    // SAFETY: `pixels` holds `width*4` bytes per row for `height` rows and
    // `target` is `.shared` — the region read stays in bounds.
    unsafe {
        target.getBytes_bytesPerRow_fromRegion_mipmapLevel(
            std::ptr::NonNull::new(pixels.as_mut_ptr().cast())
                .expect("a `Vec`'s buffer pointer is never null"),
            width as usize * 4,
            MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width: width as usize,
                    height: height as usize,
                    depth: 1,
                },
            },
            0,
        );
    }
    CapturedRgba {
        pixels,
        width,
        height,
    }
}

/// Reads `width` × `height` premultiplied extended linear Display P3 half-float
/// texels out of a `.shared` `MTLPixelFormat::RGBA16Float` capture target and
/// decodes them to unclamped `f32` channels.
#[cfg(macos_drive_capture)]
fn read_hdr_target(target: &ProtocolObject<dyn MTLTexture>, width: u32, height: u32) -> HdrRaster {
    let row_bytes = width as usize * 8;
    let mut raw = vec![0u8; row_bytes * height as usize];
    // SAFETY: `raw` holds `width * 8` bytes per row for `height` rows and
    // `target` is `.shared` `RGBA16Float` — the region read stays in bounds.
    unsafe {
        target.getBytes_bytesPerRow_fromRegion_mipmapLevel(
            NonNull::new(raw.as_mut_ptr().cast()).expect("a `Vec`'s buffer pointer is never null"),
            row_bytes,
            MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width: width as usize,
                    height: height as usize,
                    depth: 1,
                },
            },
            0,
        );
    }
    let pixels = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|bytes| f16::from_le_bytes(*bytes).to_f32())
        .collect();
    HdrRaster {
        pixels,
        width,
        height,
    }
}

/// The frame drive a windowless capture host runs while it waits for owed
/// content: one [`ViewCapture`](cocoa_ui::capture::ViewCapture) kept open
/// from mount through every readback.
///
/// A GPU surface whose window cannot present never attaches, so its redraw
/// requests would die on a display link that never runs — and a surface
/// with no frame measures zero, so the capture's ordinary collection gives
/// it no spec. `ViewCapture` joins every resolved surface that cannot
/// present for redraw routing — see
/// [`CapturableSurface::can_present`](cocoa_ui::capture::CapturableSurface::can_present)
/// — and this pump answers each request with one capture pass into a
/// scratch texture with no readback: the pass lays the root out, records
/// every scene's content, and settles the registrations the awaited
/// content — a decoded photo — resolves on.
///
/// [`capture_rgba`](Self::capture_rgba) and its siblings are the readback
/// half: for the length of one readback, surface redraws move off the pump
/// onto its retry loop, which renders the same pass into a `.shared`
/// target and reads it back; when the readback ends they return to the
/// pump, so a drive serves any number of sequential readbacks (an
/// offscreen session captures at every instant it is asked to). The move
/// happens inside the drive's one redraw hook, never by replacing it: a
/// surface binds the hook when it joins, so a replacement would leave every
/// surface the pump already joined waking the pump while the retry loop
/// waits on a redraw that never comes.
#[cfg(any(
    waterui_feature = "capture",
    macos_drive_capture,
    feature = "native-test"
))]
pub struct CaptureDrive {
    /// The open capture the pump passes and the readbacks share.
    capture: Rc<cocoa_ui::capture::ViewCapture>,
    /// The mounted root every pass lays out and captures.
    root: Retained<cocoa_ui::PlatformView>,
    /// The render environment from which the GPU runtime is resolved lazily on
    /// the first actual GPU pump or readback, so pure-native trees never force
    /// `GpuRuntime` initialization.
    env: Environment,
    /// The capture window's backing scale — the scratch and readback
    /// targets' point-to-pixel factor.
    scale: f64,
    /// The main-thread proof the queued pump reuses.
    mtm: cocoa_ui::MainThreadMarker,
    /// Whether the drive has queued or run a pump for the current capturable
    /// subtree; stays `false` while no `CapturableSurface` is mounted.
    started: Cell<bool>,
    /// Whether a pump pass is queued or in flight — redraw requests
    /// coalesce onto it.
    queued: Cell<bool>,
    /// The running readback's redraw signal — the hook fires it instead of
    /// queueing a pump pass while a readback runs.
    readback: RefCell<Option<Rc<RefCell<Signal>>>>,
}

#[cfg(any(
    waterui_feature = "capture",
    macos_drive_capture,
    feature = "native-test"
))]
impl CaptureDrive {
    /// Opens the capture over `root` — already inside its windowless
    /// capture host — and starts the pump when `root` contains a
    /// `CapturableSurface`: the first pass runs on the next main-queue turn,
    /// joining every surface that cannot present, and each redraw they issue
    /// afterwards runs another. Pure-native trees queue no scratch GPU pass.
    #[must_use]
    pub fn begin(
        root: &cocoa_ui::PlatformView,
        env: &Environment,
        mtm: cocoa_ui::MainThreadMarker,
    ) -> Rc<Self> {
        use cocoa_ui::capture::ViewCapture;

        let root = cocoa_ui::view::retain_base(root);
        let scale = cocoa_ui::view::backing_scale_factor(root.as_ref());
        let capture = Rc::new(ViewCapture::new(mtm, root.clone()));
        let drive = Rc::new(Self {
            capture,
            root,
            env: env.clone(),
            scale,
            mtm,
            started: Cell::new(false),
            queued: Cell::new(false),
            readback: RefCell::new(None),
        });
        // Surface redraws route here through the external-rendering
        // scopes the capture opens on every resolved surface that cannot
        // present: each request queues one coalesced pump pass, or wakes
        // the retry loop of the readback running at the time.
        drive.capture.set_on_redraw({
            let drive = Rc::downgrade(&drive);
            move || {
                if let Some(drive) = drive.upgrade() {
                    drive.redraw();
                }
            }
        });
        drive.ensure_pumping();
        drive
    }

    /// Whether the mounted subtree currently contains at least one
    /// `CapturableSurface` that requires GPU compositing.
    #[must_use]
    pub(crate) fn has_capturable(&self) -> bool {
        let mut has_capturable = false;
        cocoa_ui::capture::collect_capturables(&self.root, &mut |_| has_capturable = true);
        has_capturable
    }

    /// Starts the scratch pump if a `CapturableSurface` is mounted under
    /// `root` and the drive has not yet kicked off pumping (for example, a
    /// surface mounted late by `Appear` or `Suspense`).
    pub(crate) fn ensure_pumping(self: &Rc<Self>) {
        if !self.started.get() && self.has_capturable() {
            self.started.set(true);
            self.request_pump();
        }
    }

    /// The capture's one redraw hook: a pump pass between readbacks, the
    /// running readback's retry-loop wake during one.
    fn redraw(self: &Rc<Self>) {
        let readback = self.readback.borrow().clone();
        match readback {
            Some(signal) => Signal::fire(&signal),
            None => self.request_pump(),
        }
    }

    /// Queues one capture pass — the redraw answer for surfaces that
    /// cannot present. Requests coalesce: at most one pass is queued or
    /// in flight, and the pass itself lays the root out, so a request
    /// that lands while one runs schedules the next.
    fn request_pump(self: &Rc<Self>) {
        if self.queued.replace(true) {
            return;
        }
        let drive = Rc::downgrade(self);
        cocoa_ui::main_queue::enqueue_local(self.mtm, move |_mtm| {
            if let Some(drive) = drive.upgrade() {
                drive.pump();
            }
        });
    }

    /// One capture pass into a scratch texture with no readback — the
    /// frame a presentable surface would have drawn on its link's next
    /// update. The pass's own prepare lays the root out first, so bounds
    /// owed content changed are the bounds the collection sees.
    fn pump(self: &Rc<Self>) {
        self.queued.set(false);
        if !self.has_capturable() {
            self.started.set(false);
            return;
        }
        // Without a runtime no GPU surface exists to join: nothing to pump.
        let Some(runtime) = crate::gpu_runtime::runtime(&self.env) else {
            return;
        };
        let context = runtime.context();
        if context.device_lost_reason().is_some() {
            // A dead context produces no frame: the pass re-requests on
            // the rebuilt context's publication — the same wake the
            // parked surfaces take.
            let generation = context.generation();
            let drive = Rc::downgrade(self);
            executor_core::spawn_local(async move {
                match runtime.context_after(generation).await {
                    Ok(_published) => {
                        if let Some(drive) = drive.upgrade() {
                            drive.request_pump();
                        }
                    }
                    // No context will ever publish: the drive stops
                    // pumping, and the next readback reports the
                    // failure to its caller.
                    Err(unrecoverable) => {
                        tracing::error!("windowless capture drive stopped: {unrecoverable}");
                    }
                }
            })
            .detach();
            return;
        }
        let bounds = cocoa_ui::view::bounds(&self.root);
        if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 {
            return;
        }
        let (width, height) = pixel_extent(bounds.size, self.scale);
        let device = crate::gpu_runtime::raw_metal_device(&context);
        let Some(target) = scratch_target(&device, width, height) else {
            tracing::error!(
                "the device could not allocate a {width}x{height} capture scratch target; \
                 the pass is skipped"
            );
            return;
        };
        self.capture
            .capture(&target, context.generation(), |outcome| {
                if let Err(cocoa_ui::capture::CaptureError::Failed(error)) = &outcome {
                    tracing::debug!("windowless capture drive pass failed: {error}");
                }
            });
    }

    /// Starts a readback: surface redraws wake the returned guard's signal
    /// instead of the pump until it drops.
    fn begin_readback(&self) -> Readback<'_> {
        let redraw = Rc::new(RefCell::new(Signal::default()));
        if self.readback.borrow_mut().replace(redraw.clone()).is_some() {
            waterui_core::contract_violation!(
                "capture drive readbacks run one at a time; \
                 a second started while one was running"
            );
        }
        // Only a readback pass needs render-server compositing: the scratch
        // `pump` passes between readbacks exist solely to advance GPU scenes
        // and discard their pixels.
        #[cfg(render_server_capture)]
        self.capture.set_use_render_server(true);
        Readback {
            drive: self,
            redraw,
        }
    }

    /// The readback `capture_rgba` performs, over the drive's
    /// already-open `ViewCapture`: surface redraws move off the pump onto
    /// the readback's retry loop — `capture_attempts` then renders the
    /// same pass into the `.shared` target the readback takes.
    ///
    /// # Errors
    ///
    /// [`CaptureFailure::GpuSurfaceFailed`] with the `Arc`'d cause a
    /// surface's terminal `CaptureError::Failed` reported —
    /// [`CaptureFailure::GpuRuntimeUnavailable`] when the process has no GPU
    /// runtime — or
    /// [`CaptureFailure::CompositionFailed`] when the native-view
    /// composition command buffer did not complete.
    #[cfg(any(waterui_feature = "capture", feature = "native-test"))]
    #[expect(
        clippy::future_not_send,
        reason = "a readback awaits main-thread signals shared through `Rc`"
    )]
    pub async fn capture_rgba(self: &Rc<Self>) -> Result<CapturedRgba, CaptureFailure> {
        let bounds = cocoa_ui::view::bounds(&self.root);
        if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 {
            return Ok(CapturedRgba {
                pixels: Vec::new(),
                width: 0,
                height: 0,
            });
        }
        let Some(runtime) = crate::gpu_runtime::runtime(&self.env) else {
            return Err(CaptureFailure::GpuRuntimeUnavailable);
        };
        let (width, height) = pixel_extent(bounds.size, self.scale);
        let readback = self.begin_readback();
        let target = capture_attempts(
            &runtime,
            &self.capture,
            &readback.redraw,
            width,
            height,
            MTLPixelFormat::RGBA8Unorm,
            self.mtm,
        )
        .await?;
        Ok(read_target(&target, width, height))
    }

    /// Captures the drive's mounted view tree into an unclamped extended linear
    /// Display P3 `f32` RGBA raster (`MTLPixelFormat::RGBA16Float`) under the
    /// requested `dynamic_range`, routing native layers through the opt-in
    /// half-float `Core Animation` render-server surface when enabled.
    #[cfg(macos_drive_capture)]
    #[expect(
        clippy::future_not_send,
        reason = "a readback awaits main-thread signals shared through `Rc`"
    )]
    async fn capture_rgba16f(
        self: &Rc<Self>,
        dynamic_range: DynamicRange,
    ) -> Result<HdrRaster, CaptureFailure> {
        let bounds = view_bounds(&self.root);
        if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 {
            return Ok(HdrRaster {
                pixels: Vec::new(),
                width: 0,
                height: 0,
            });
        }
        let Some(runtime) = crate::gpu_runtime::runtime(&self.env) else {
            return Err(CaptureFailure::GpuRuntimeUnavailable);
        };
        // A readback leaves no implicit animation on the layers it retags.
        cocoa_ui::core_animation::without_animation(|| apply_to_view(dynamic_range, &self.root));
        let (width, height) = pixel_extent(bounds.size, self.scale);
        let readback = self.begin_readback();
        let target = capture_attempts(
            &runtime,
            &self.capture,
            &readback.redraw,
            width,
            height,
            MTLPixelFormat::RGBA16Float,
            self.mtm,
        )
        .await?;
        Ok(read_hdr_target(&target, width, height))
    }

    /// Captures the drive's mounted view tree into a premultiplied Display P3
    /// RGBA8 raster (`DynamicRange::Standard`), compositing through
    /// `MTLPixelFormat::RGBA16Float` (`ExtendedLinearDisplayP3`) so wide-gamut
    /// Display P3 colors survive without sRGB clipping before encoding to 8-bit
    /// Display P3.
    ///
    /// # Errors
    ///
    /// Same failure modes as [`Self::capture_rgba`].
    #[cfg(macos_drive_capture)]
    #[expect(
        clippy::future_not_send,
        reason = "a readback awaits main-thread signals shared through `Rc`"
    )]
    pub async fn capture_display_p3_rgba(self: &Rc<Self>) -> Result<CapturedRgba, CaptureFailure> {
        let raster = self.capture_rgba16f(DynamicRange::Standard).await?;
        Ok(CapturedRgba {
            pixels: raster.to_display_p3_rgba8(),
            width: raster.width,
            height: raster.height,
        })
    }

    /// Captures the drive's mounted view tree into an unclamped extended linear
    /// Display P3 `f32` RGBA raster (`MTLPixelFormat::RGBA16Float`), enabling
    /// `DynamicRange::High` on the capture root and routing native layers
    /// through the opt-in half-float `Core Animation` render-server surface.
    ///
    /// # Errors
    ///
    /// Same failure modes as [`Self::capture_rgba`].
    #[cfg(macos_drive_capture)]
    #[expect(
        clippy::future_not_send,
        reason = "a readback awaits main-thread signals shared through `Rc`"
    )]
    pub async fn capture_hdr(self: &Rc<Self>) -> Result<HdrRaster, CaptureFailure> {
        self.capture_rgba16f(DynamicRange::High).await
    }
}

#[cfg(any(
    waterui_feature = "capture",
    macos_drive_capture,
    feature = "native-test"
))]
impl Drop for CaptureDrive {
    /// The capture's own `shutdown` ends every external-rendering scope —
    /// the same contract `CaptureGuard` keeps for `capture_rgba`'s own
    /// capture.
    fn drop(&mut self) {
        self.capture.shutdown();
    }
}

/// One readback's hold on its drive's redraw hook; dropping it returns
/// surface redraws, and pump passes without render-server compositing, to
/// the drive.
#[cfg(any(
    waterui_feature = "capture",
    macos_drive_capture,
    feature = "native-test"
))]
struct Readback<'a> {
    drive: &'a CaptureDrive,
    /// The signal surface redraws fire while the readback runs.
    redraw: Rc<RefCell<Signal>>,
}

#[cfg(any(
    waterui_feature = "capture",
    macos_drive_capture,
    feature = "native-test"
))]
impl Drop for Readback<'_> {
    fn drop(&mut self) {
        self.drive.readback.borrow_mut().take();
        #[cfg(render_server_capture)]
        self.drive.capture.set_use_render_server(false);
    }
}

/// A pump pass's render destination: `RenderTarget` usage in private
/// storage — the pass exists to record scenes and settle registrations,
/// so its pixels are never sampled or read back.
#[cfg(any(
    waterui_feature = "capture",
    macos_drive_capture,
    feature = "native-test"
))]
fn scratch_target(
    device: &ProtocolObject<dyn MTLDevice>,
    width: u32,
    height: u32,
) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
    // SAFETY: a 2D descriptor is always valid to construct.
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::RGBA8Unorm,
            width as usize,
            height as usize,
            false,
        )
    };
    descriptor.setUsage(MTLTextureUsage::RenderTarget);
    descriptor.setStorageMode(MTLStorageMode::Private);
    device.newTextureWithDescriptor(&descriptor)
}

/// The recapture loop behind [`capture_rgba`]: context, device and
/// destination resolve per attempt — a context replacement mid-wait
/// makes the old-generation target obsolete, and the readback must come
/// from the successfully fenced current one. A deferred capture waits on
/// the surfaces' redraw wake or the next context publication, whichever
/// lands first; a terminal surface failure stops the loop, because no
/// retry on the failed generation can produce the frame.
///
/// # Errors
///
/// [`CaptureFailure::GpuSurfaceFailed`] with the `Arc`'d cause a
/// surface's terminal `CaptureError::Failed` reported,
/// [`CaptureFailure::CompositionFailed`] when the native-view composition
/// command buffer did not complete, or
/// [`CaptureFailure::TargetAllocation`] when the attempt's readback
/// target cannot be allocated — [`capture_rgba`] propagates all three.
#[expect(
    clippy::future_not_send,
    reason = "the recapture loop awaits main-thread signals shared through `Rc`"
)]
async fn capture_attempts(
    runtime: &waterui_graphics::gpu::GpuRuntime,
    capture: &Rc<cocoa_ui::capture::ViewCapture>,
    redraw: &Rc<RefCell<Signal>>,
    width: u32,
    height: u32,
    format: MTLPixelFormat,
    mtm: cocoa_ui::MainThreadMarker,
) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, CaptureFailure> {
    let target = loop {
        let context = runtime.context();
        // A lost context cannot produce pixels: park on the next
        // publication before allocating anything against it — the
        // destination must never be allocated on a dead device.
        if context.device_lost_reason().is_some() {
            runtime
                .context_after(context.generation())
                .await
                .map_err(CaptureFailure::GpuUnrecoverable)?;
            continue;
        }
        let device = crate::gpu_runtime::raw_metal_device(&context);
        let target = capture_target(&device, width, height, format)?;

        let completion = Rc::new(RefCell::new(Signal::default()));
        let outcome = Rc::new(RefCell::new(None));
        // The completion is `Send` — it parks on Metal's own queue before
        // hopping to the main queue — so the slots ride `MainThreadBound`.
        let slot = dispatch2::MainThreadBound::new((completion.clone(), outcome.clone()), mtm);
        capture.capture(&target, context.generation(), move |result| {
            let mtm = cocoa_ui::MainThreadMarker::new()
                .expect("the capture completion runs on the main thread");
            let (completion, outcome) = slot.get(mtm);
            *outcome.borrow_mut() = Some(result);
            Signal::fire(completion);
        });
        Signal::wait(&completion).await;
        let result = outcome.borrow_mut().take();
        // A terminal surface failure settles the capture — no retry on
        // this generation can produce the frame, and no redraw wake ever
        // lands: the loop exits here.
        if let Some(Err(cocoa_ui::capture::CaptureError::Failed(error))) = &result {
            return Err(error
                .downcast_ref::<cocoa_ui::capture::CompositionFailed>()
                .map_or_else(
                    || CaptureFailure::GpuSurfaceFailed(error.clone()),
                    |composition| CaptureFailure::CompositionFailed {
                        status: composition.status,
                        error: composition.error.clone(),
                    },
                ));
        }
        // A `true` completion from a context that lost or was superseded
        // mid-flight settles stale pixels — never the current target.
        if matches!(result, Some(Ok(())))
            && context.device_lost_reason().is_none()
            && runtime.context().generation() == context.generation()
        {
            break target;
        }
        // Deferred. If the context was replaced mid-attempt the loop's top
        // already re-resolves it; otherwise park on the next real signal —
        // a surfaces' redraw wake or the rebuilt context's publication,
        // whichever lands first (both forward into `redraw`).
        if runtime.context().generation() != context.generation() {
            continue;
        }
        let generation = context.generation();
        let forward = redraw.clone();
        let forward_runtime = runtime.clone();
        let _watch = executor_core::spawn_local(async move {
            // Either outcome wakes the retry loop: a publication retries
            // the capture, and a spent rebuild budget is reported by the
            // loop's own top, which parks on `context_after` again.
            let _settled = forward_runtime.context_after(generation).await;
            Signal::fire(&forward);
        });
        Signal::wait(redraw).await;
    };
    Ok(target)
}

/// Where a capture failure meets a caller with no error channel.
///
/// `render_to_rgba` returns its typed [`RenderError`](waterui_capture::view_renderer::RenderError)
/// instead; [`template_image`] and [`drag_image`] remain here because
/// `AppKit` and `UIKit` give their icon/drag paths no error channel at all —
/// so the failure is logged with its whole `source()` chain and the caller
/// answers an empty image, the same one a genuinely empty view yields.
#[cold]
pub fn report_capture_failure(error: &dyn std::error::Error) {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    tracing::error!("view capture failed: {message}; the image is empty");
}

/// `view` rasterized as a template image, capped at `max_side` points —
/// the icon path's shape: the alpha channel is the image, chrome tints it.
///
/// Reuses [`capture_rgba`]; the `CGImage` conversion and `max_side` shrink
/// conventions match `cocoa_ui::bitmap::view_template_image`.
#[expect(
    clippy::future_not_send,
    reason = "the icon capture awaits the main-thread capture of a main-thread view"
)]
pub async fn template_image(
    view: &cocoa_ui::PlatformView,
    env: &Environment,
    max_side: f64,
) -> Retained<PlatformImage> {
    let bounds = cocoa_ui::view::bounds(view);
    let captured = match capture_rgba(view, env, view.mtm()).await {
        Ok(captured) => captured,
        Err(error) => {
            report_capture_failure(&error);
            return PlatformImage::new();
        }
    };
    if captured.width == 0 || captured.height == 0 {
        return PlatformImage::new();
    }
    let Some(image) = cocoa_ui::bitmap::image_from_rgba(
        &captured.pixels,
        captured.width as usize,
        captured.height as usize,
    ) else {
        tracing::error!("CGImage creation from captured pixels failed; the image is empty");
        return PlatformImage::new();
    };
    let shrink = (max_side / f64::max(bounds.size.width, bounds.size.height)).min(1.0);
    cocoa_ui::bitmap::template_image(
        &image,
        cocoa_ui::Size::new(bounds.size.width * shrink, bounds.size.height * shrink),
    )
}

/// `view` rasterized as a non-template `NSImage` at its exact logical
/// bounds — the drag path's payload.
///
/// Reuses [`capture_rgba`] at the window's backing scale; the `CGImage`
/// wraps the top-down raster unflipped, preserving the capture
/// orientation.
#[cfg(target_os = "macos")]
#[expect(
    clippy::future_not_send,
    reason = "the drag capture awaits the main-thread capture of a main-thread view"
)]
pub async fn drag_image(
    view: &cocoa_ui::PlatformView,
    env: &Environment,
) -> Retained<cocoa_ui::objc2_app_kit::NSImage> {
    let bounds = cocoa_ui::view::bounds(view);
    let captured = match capture_rgba(view, env, view.mtm()).await {
        Ok(captured) => captured,
        Err(error) => {
            report_capture_failure(&error);
            return cocoa_ui::objc2_app_kit::NSImage::new();
        }
    };
    if captured.width == 0 || captured.height == 0 {
        return cocoa_ui::objc2_app_kit::NSImage::new();
    }
    let Some(image) = cocoa_ui::bitmap::image_from_rgba(
        &captured.pixels,
        captured.width as usize,
        captured.height as usize,
    ) else {
        tracing::error!("CGImage creation from captured pixels failed; the image is empty");
        return cocoa_ui::objc2_app_kit::NSImage::new();
    };
    cocoa_ui::objc2_app_kit::NSImage::initWithCGImage_size(
        cocoa_ui::objc2_app_kit::NSImage::alloc(),
        &image,
        CGSize::new(bounds.size.width, bounds.size.height),
    )
}
