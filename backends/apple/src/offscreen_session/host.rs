//! Where a session's view lives and how its frames are read back.

#[cfg(feature = "gpu_surface")]
use alloc::rc::Rc;

use cocoa_ui::{PlatformView, Retained};
use waterui_backend_core::offscreen::{CaptureColor, HdrFrame};
use waterui_capture::view_renderer::RenderResult;

use super::{Window, run_loop};
use crate::components::view_renderer::CaptureHost;
use crate::contract::NativeLeaf;

/// Where an [`AppleOffscreenSession`](super::AppleOffscreenSession) mounts
/// its view and how it reads the view's frames back.
pub trait SessionHost {
    /// Why a capture failed.
    type Failure: core::error::Error;

    /// The window the view lives in.
    fn window(&self) -> &Window;

    /// The view the session lays out, walks for semantics and delivers
    /// input to.
    fn root(&self) -> &PlatformView;

    /// The current frame in the 8-bit `color` the session was mounted for —
    /// [`CaptureColor::SdrSrgb`] or [`CaptureColor::SdrDisplayP3`].
    ///
    /// # Errors
    /// [`Self::Failure`] when the frame cannot be read back.
    fn capture_sdr(&self, color: CaptureColor) -> Result<RenderResult, Self::Failure>;

    /// The current frame in high dynamic range, asked only of a session
    /// mounted for HDR.
    ///
    /// # Errors
    /// [`Self::Failure`] when the frame cannot be read back.
    fn capture_hdr(&self) -> Result<HdrFrame, Self::Failure>;

    /// Hook run after each layout/display drain pass while awaiting owed
    /// content.
    #[cfg(preview_entry)]
    fn on_content_drain(&self) {}
}

/// Why an [`OffscreenHost`] capture failed: the capture drive's failure
/// with `gpu_surface`, the bitmap readback's without it.
#[cfg(feature = "gpu_surface")]
pub type CaptureFailure = crate::capture_image::CaptureFailure;
/// See the `gpu_surface` alias.
#[cfg(not(feature = "gpu_surface"))]
pub type CaptureFailure = crate::capture::CaptureError;

/// An HDR session asked of a build that has neither the macOS GPU capture
/// drive (`gpu_surface`) nor the render-server capture an HDR readback
/// needs.
#[cfg(not(any(
    all(feature = "gpu_surface", macos_drive_capture),
    render_server_capture
)))]
#[derive(Debug, thiserror::Error)]
#[error("this build of waterui-apple has no HDR capture for its offscreen session")]
pub struct HdrCaptureUnavailable;

/// The capture window rasterizes at a scale other than the one the mount
/// requested.
#[derive(Debug, thiserror::Error)]
#[error(
    "the offscreen session was asked to rasterize at {requested}x, but its capture window rasterizes at {realized}x"
)]
pub struct ScaleUnavailable {
    /// The scale the mount requested.
    pub requested: f32,
    /// The scale the capture window realized.
    pub realized: f64,
}

/// A `UIKit` offscreen session was asked for Display P3 captures, which its
/// readback does not produce.
#[cfg(target_os = "ios")]
#[derive(Debug, thiserror::Error)]
#[error("a UIKit offscreen session captures sRGB; it has no Display P3 readback")]
pub struct DisplayP3Unavailable;

/// A never-ordered capture window, read back through the capture drive or
/// the bitmap capture.
///
/// [`AppleOffscreenRenderer::mount`](crate::components::view_renderer::AppleOffscreenRenderer::mount)
/// creates it.
pub struct OffscreenHost {
    pub(super) leaf: NativeLeaf,
    pub(super) window: Retained<Window>,
    #[cfg(feature = "gpu_surface")]
    pub(super) drive: Rc<crate::capture_image::CaptureDrive>,
    #[cfg(target_os = "ios")]
    pub(super) _controllers: crate::components::view_renderer::AdoptedControllers,
    pub(super) _host: CaptureHost,
}

impl OffscreenHost {
    /// Whether the mounted tree holds a GPU surface, which only the capture
    /// drive composites.
    #[cfg(all(feature = "gpu_surface", render_server_capture))]
    fn has_capturable(&self) -> bool {
        self.drive.has_capturable()
    }

    /// The current frame in sRGB.
    ///
    /// # Errors
    /// [`CaptureFailure`] when the frame cannot be read back.
    fn capture_srgb(&self) -> Result<RenderResult, CaptureFailure> {
        #[cfg(all(feature = "gpu_surface", render_server_capture))]
        if !self.has_capturable() {
            return run_loop::block_on(crate::capture::capture_presented(self.leaf.view()))
                .map_err(CaptureFailure::NativeCapture);
        }
        #[cfg(feature = "gpu_surface")]
        return run_loop::block_on(self.drive.capture_rgba())
            .map(|captured| RenderResult::new(captured.pixels, captured.width, captured.height));
        #[cfg(not(feature = "gpu_surface"))]
        return run_loop::block_on(crate::capture::capture_presented(self.leaf.view()));
    }

    /// The current frame in Display P3.
    ///
    /// # Errors
    /// [`CaptureFailure`] when the frame cannot be read back.
    #[cfg(target_os = "macos")]
    fn capture_display_p3(&self) -> Result<RenderResult, CaptureFailure> {
        #[cfg(all(feature = "gpu_surface", render_server_capture))]
        if !self.has_capturable() {
            return run_loop::block_on(crate::capture::capture_presented(self.leaf.view()))
                .map_err(CaptureFailure::NativeCapture);
        }
        #[cfg(feature = "gpu_surface")]
        return run_loop::block_on(self.drive.capture_display_p3_rgba())
            .map(|captured| RenderResult::new(captured.pixels, captured.width, captured.height));
        #[cfg(not(feature = "gpu_surface"))]
        return run_loop::block_on(crate::capture::capture_presented(self.leaf.view()));
    }
}

impl core::fmt::Debug for OffscreenHost {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OffscreenHost").finish_non_exhaustive()
    }
}

impl SessionHost for OffscreenHost {
    type Failure = CaptureFailure;

    fn window(&self) -> &Window {
        &self.window
    }

    fn root(&self) -> &PlatformView {
        self.leaf.view()
    }

    /// sRGB is the same readback as
    /// [`AppleOffscreenRenderer`](crate::components::view_renderer::AppleOffscreenRenderer)'s
    /// `render_to_rgba`.
    fn capture_sdr(&self, color: CaptureColor) -> Result<RenderResult, CaptureFailure> {
        match color {
            CaptureColor::SdrSrgb => self.capture_srgb(),
            #[cfg(target_os = "macos")]
            CaptureColor::SdrDisplayP3 => self.capture_display_p3(),
            #[cfg(target_os = "ios")]
            CaptureColor::SdrDisplayP3 => {
                unreachable!("`mount` refuses a Display P3 session on UIKit")
            }
            CaptureColor::HdrDisplayP3 => {
                unreachable!("an HDR session captures through `capture_hdr`")
            }
        }
    }

    #[cfg(any(
        all(feature = "gpu_surface", macos_drive_capture),
        render_server_capture
    ))]
    fn capture_hdr(&self) -> Result<HdrFrame, CaptureFailure> {
        #[cfg(all(feature = "gpu_surface", macos_drive_capture, render_server_capture))]
        let raster = if self.has_capturable() {
            run_loop::block_on(self.drive.capture_hdr())?
        } else {
            run_loop::block_on(crate::capture::capture_presented_hdr(self.leaf.view()))
                .map_err(CaptureFailure::NativeCapture)?
        };
        #[cfg(all(
            feature = "gpu_surface",
            macos_drive_capture,
            not(render_server_capture)
        ))]
        let raster = run_loop::block_on(self.drive.capture_hdr())?;
        #[cfg(all(
            feature = "gpu_surface",
            not(macos_drive_capture),
            render_server_capture
        ))]
        let raster = run_loop::block_on(crate::capture::capture_presented_hdr(self.leaf.view()))
            .map_err(CaptureFailure::NativeCapture)?;
        #[cfg(all(not(feature = "gpu_surface"), render_server_capture))]
        let raster = run_loop::block_on(crate::capture::capture_presented_hdr(self.leaf.view()))?;
        // The capture reads the composited layers back unclamped: no
        // display tone-maps them, so no headroom bounds the frame.
        Ok(HdrFrame::new(
            raster.width,
            raster.height,
            raster.pixels,
            f32::INFINITY,
        ))
    }

    #[cfg(not(any(
        all(feature = "gpu_surface", macos_drive_capture),
        render_server_capture
    )))]
    fn capture_hdr(&self) -> Result<HdrFrame, CaptureFailure> {
        unreachable!("`mount` refuses an HDR session without an HDR capture")
    }

    #[cfg(preview_entry)]
    fn on_content_drain(&self) {
        #[cfg(feature = "gpu_surface")]
        self.drive.ensure_pumping();
    }
}
