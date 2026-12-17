//! The in-process preview entry `water preview` drives — the `AppKit`
//! realization on macOS, and the headless `UIKit` realization on
//! `aarch64-apple-ios-sim`.
//!
//! - **`AppKit` (macOS):** holds the `Prohibited` activation policy before
//!   launch, mounts the view inside a never-ordered capture window, and
//!   captures through the in-process Core Animation render server.
//! - **`UIKit` (iOS Simulator):** runs `UIApplicationMain` headlessly against
//!   an in-process `CAWindowServer` (`SimFramebuffer`) and `FBSWorkspace`
//!   scene host, compositing all scene layers (including `UIMenu` popups,
//!   alerts, sheets, and popovers) into an offscreen `'RGhA'` surface and
//!   delivering scenario pointer/drag/scroll events via `IOHIDEvent`.

#[cfg(ios_sim_preview)]
pub(crate) mod ios_sim;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "macos")]
use std::time::Duration;

pub use cocoa_ui::bitmap::HdrRaster;
use waterui_backend_core::Environment;
#[cfg(target_os = "macos")]
use waterui_backend_core::offscreen::{CaptureColor, HdrFrame, MountRequest};
use waterui_capture::content_ledger::ContentError;
use waterui_core::AnyView;
#[cfg(target_os = "macos")]
use waterui_core::layout::Size;
#[cfg(target_os = "macos")]
use waterui_preview_protocol::run::PreviewColorScheme;
use waterui_preview_protocol::run::{PngError, PreviewRunConfig, RawFrameError};
use waterui_resources::ResourceContext;

#[cfg(not(feature = "gpu_surface"))]
use crate::capture::CaptureError;
#[cfg(feature = "gpu_surface")]
use crate::capture_image::CaptureFailure as ImageCaptureFailure;

/// The capture failure a preview run reports — `ViewCapture`'s with
/// `gpu_surface`, the bitmap readback's without it.
#[cfg(feature = "gpu_surface")]
type CaptureFailure = ImageCaptureFailure;
/// See the `gpu_surface` alias.
#[cfg(not(feature = "gpu_surface"))]
type CaptureFailure = CaptureError;

/// What the preview's session host fails a capture with: the offscreen
/// window's readback on macOS, the simulator framebuffer's on the iOS
/// Simulator.
#[cfg(target_os = "macos")]
type HostFailure = CaptureFailure;
/// See the macOS alias.
#[cfg(ios_sim_preview)]
type HostFailure = ios_sim::SimFramebufferError;

/// The mounted offscreen session an Apple preview binary drives.
#[cfg(target_os = "macos")]
pub type PreviewSession = crate::offscreen_session::AppleOffscreenSession;
/// See the macOS alias.
#[cfg(ios_sim_preview)]
pub type PreviewSession = crate::offscreen_session::AppleOffscreenSession<ios_sim::SimSceneHost>;

/// The iOS Simulator preview binary's `Info.plist`: a bundle identity,
/// `UIDeviceFamily` 1 (iPhone idiom), and `UIApplicationSceneManifest`.
#[cfg(ios_sim_preview)]
#[doc(hidden)]
pub const INFO_PLIST: [u8; include_bytes!("ios_sim_info.plist").len()] =
    *include_bytes!("ios_sim_info.plist");

/// Embeds the preview binary's `Info.plist` in its `__TEXT,__info_plist`
/// section on iOS Simulator (`aarch64-apple-ios-sim`), and expands to nothing
/// elsewhere.
#[macro_export]
macro_rules! preview_info_plist {
    () => {
        #[cfg(all(target_os = "ios", target_abi = "sim"))]
        #[used]
        #[unsafe(link_section = "__TEXT,__info_plist")]
        static WATERUI_PREVIEW_INFO_PLIST: [u8; $crate::preview::INFO_PLIST.len()] =
            $crate::preview::INFO_PLIST;
    };
}

/// Why a preview run failed — the generated `main` propagates it for the
/// process to report and exit non-zero.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PreviewError {
    /// The run mode is not implemented by the Apple preview.
    #[error("apple preview does not support {0} runs")]
    UnsupportedMode(&'static str),
    /// Mounting, presenting or rasterizing the view failed.
    #[error(transparent)]
    Capture(#[from] CaptureFailure),
    /// A view still owed content when the run's content deadline passed, or
    /// its content failed to load.
    #[error(transparent)]
    Content(#[from] ContentError),

    /// The preview host failed to settle, capture or write the run.
    #[cfg(any(target_os = "macos", ios_sim_preview))]
    #[error(transparent)]
    Host(#[from] waterui_preview_host::PreviewHostError<HostFailure>),
    /// The offscreen session could not mount the view.
    #[cfg(target_os = "macos")]
    #[error(transparent)]
    Mount(#[from] waterui_capture::view_renderer::RenderError),
    /// Encoding or writing the capture PNG failed.
    #[error(transparent)]
    Write(#[from] PngError),
    /// Recording raw video frames or planning the scenario timeline failed.
    #[error(transparent)]
    RawFrame(#[from] RawFrameError),
    /// The run loop returned without the capture handing its result back.
    #[error("the main run loop returned before the capture settled")]
    RunLoopExited,
    /// The preview was started off the main thread, where no platform view
    /// can exist.
    #[error("the preview must run on the main thread")]
    NotMainThread,
    /// `AppKit` refused the `Prohibited` activation policy the preview must
    /// hold before it finishes launching, so a capture could show a window,
    /// take focus or put an icon in the Dock.
    #[cfg(target_os = "macos")]
    #[error(
        "the preview process must hold the Prohibited activation policy before AppKit finishes launching"
    )]
    ActivationPolicyRefused,
    /// The preview's locale override was not a valid BCP 47 tag.
    #[error("invalid preview locale `{tag}`: {reason}")]
    InvalidLocale {
        /// Requested locale tag.
        tag: String,
        /// Reason the tag failed validation.
        reason: String,
    },
    /// Apple macOS previews run in `AppKit` windows without container safe-area insets.
    #[error("Apple macOS previews do not support non-zero window safe-area overrides")]
    UnsupportedMacOsSafeArea,
    /// Headless iOS Simulator runtime bootstrap failed before entering `UIApplicationMain`.
    #[cfg(ios_sim_preview)]
    #[error("{0}")]
    SimulatorBootstrap(String),
    /// Reading a presented frame from `SimFramebuffer` failed or timed out.
    #[cfg(ios_sim_preview)]
    #[error(transparent)]
    SimulatorFramebuffer(#[from] ios_sim::SimFramebufferError),
}

pub(super) type ComposeFn = Box<dyn FnOnce(Environment) -> Environment>;
pub(super) type ViewFn = Box<dyn Fn() -> AnyView>;
#[cfg(any(target_os = "macos", ios_sim_preview))]
pub(super) type DriveFn = Box<
    dyn FnOnce(
        PreviewSession,
        PreviewRunConfig,
    ) -> Result<(), waterui_preview_host::PreviewHostError<HostFailure>>,
>;

/// Runs one preview capture and answers its result.
///
/// Erases `compose` and `view` before entering the platform runner so the
/// generated preview binary compiles only its entry thunk rather than
/// monomorphizing the preview runner and async capture state machines on every
/// edit.
///
/// # Errors
///
/// Returns a [`PreviewError`] if the run mode is unsupported, platform bring-up
/// fails, content fails or times out, rasterization fails, or encoding/writing
/// fails.
pub fn run(
    compose: impl FnOnce(Environment) -> Environment + 'static,
    view: impl Fn() -> AnyView + 'static,
    resources: ResourceContext,
    config: PreviewRunConfig,
) -> Result<(), PreviewError> {
    run_session(compose, view, resources, config, |mut session, config| {
        waterui_preview_host::drive(&mut session, config.mode(), config.content_deadline())
    })
}

/// Brings up the Apple preview runtime, mounts `view` under the composed
/// environment, and hands the live [`PreviewSession`] to `drive`.
///
/// # Errors
///
/// Returns a [`PreviewError`] if platform bring-up, mounting, or `drive` fails.
#[cfg(any(target_os = "macos", ios_sim_preview))]
pub fn run_session(
    compose: impl FnOnce(Environment) -> Environment + 'static,
    view: impl Fn() -> AnyView + 'static,
    resources: ResourceContext,
    config: PreviewRunConfig,
    drive: impl FnOnce(
        PreviewSession,
        PreviewRunConfig,
    ) -> Result<(), waterui_preview_host::PreviewHostError<HostFailure>>
    + 'static,
) -> Result<(), PreviewError> {
    run_erased(
        Box::new(compose),
        Box::new(view),
        resources,
        config,
        Box::new(drive),
    )
}

#[cfg(any(target_os = "macos", ios_sim_preview))]
fn run_erased(
    compose: ComposeFn,
    view: ViewFn,
    resources: ResourceContext,
    config: PreviewRunConfig,
    drive: DriveFn,
) -> Result<(), PreviewError> {
    #[cfg(target_os = "macos")]
    let result = macos::drive(compose, view, resources, config, drive);
    #[cfg(ios_sim_preview)]
    let result = ios_sim::drive(compose, view, resources, config, drive);
    if let Err(error) = &result {
        tracing::error!("preview run failed: {error}");
    }
    result
}

/// Runs one headless HDR preview capture on macOS of `size` points at
/// `scale` pixels per point and returns its unclamped extended linear
/// Display P3 `f32` RGBA raster (`HdrRaster`).
///
/// # Errors
///
/// Same failure modes as [`run`].
#[cfg(target_os = "macos")]
pub fn capture_hdr(
    compose: impl FnOnce(Environment) -> Environment + 'static,
    view: impl Fn() -> AnyView + 'static,
    resources: ResourceContext,
    size: Size,
    scale: f32,
    color_scheme: Option<PreviewColorScheme>,
    content_deadline: Duration,
) -> Result<HdrRaster, PreviewError> {
    capture_hdr_erased(
        Box::new(compose),
        Box::new(view),
        resources,
        MountRequest::new(size, scale).with_color(CaptureColor::HdrDisplayP3),
        color_scheme,
        content_deadline,
    )
}

#[cfg(target_os = "macos")]
fn capture_hdr_erased(
    compose: ComposeFn,
    view: ViewFn,
    resources: ResourceContext,
    request: MountRequest,
    color_scheme: Option<PreviewColorScheme>,
    content_deadline: Duration,
) -> Result<HdrRaster, PreviewError> {
    let result = macos::drive_hdr(
        compose,
        view,
        resources,
        request,
        color_scheme,
        content_deadline,
    );
    if let Err(error) = &result {
        tracing::error!("preview HDR capture failed: {error}");
    }
    result
}

/// The raster an HDR session frame carries.
#[cfg(target_os = "macos")]
pub(super) fn raster(frame: HdrFrame) -> HdrRaster {
    let (width, height, pixels, _headroom) = frame.into_parts();
    HdrRaster {
        pixels,
        width,
        height,
    }
}
