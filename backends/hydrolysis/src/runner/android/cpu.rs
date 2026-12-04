//! The Cherenkov CPU attachment for the Android host.
//!
//! The `SurfaceView` (`HydrolysisCpuBand`) supplies an owned `ANativeWindow`
//! lease. Each frame renders synchronously through `cherenkov-cpu`, locks the
//! window's RGBA8888 software buffer via `ANativeWindow_lock`, copies the
//! sRGB rows honoring the buffer stride, and unlocks/posts on guard drop.

use std::fmt;
use std::rc::Rc;

use ndk::hardware_buffer_format::HardwareBufferFormat;
use ndk::native_window::NativeWindow;

use super::refresh::{DisplayRefresh, RefreshDemand, WindowLease, apply_frame_rate};
use crate::platform::SurfaceError;
use crate::runner::window::FrameFailure;

/// A CPU-attachment failure surfaced to the Kotlin host as an exception.
#[derive(Debug)]
pub struct CpuError(pub String);

impl CpuError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for CpuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A generation-tracked software presentation attachment on an Android
/// `SurfaceView`'s `ANativeWindow`.
pub struct AndroidCpuSurface {
    state: Rc<crate::engine::RasterEngineState>,
    /// The generation the Kotlin host assigned this attachment; a stale
    /// `surfaceDestroyed` or `surfaceChanged` from an older callback is ignored.
    generation: u64,
    native_window: Option<WindowLease>,
    /// The Kotlin `SurfaceHolder`'s reported geometry in physical pixels.
    width: u32,
    height: u32,
    /// Whether the window blends with what lies behind it.
    transparent: bool,
    /// Demand belongs to the session and is reapplied to each attachment.
    refresh_demand: RefreshDemand,
}

impl AndroidCpuSurface {
    /// Starts the Cherenkov CPU engine for this session.
    pub(crate) fn new() -> Result<Self, CpuError> {
        let state = crate::engine::RasterEngineState::new().map_err(|error| {
            CpuError::new(format!(
                "hydrolysis android cpu: failed to initialize Cherenkov CPU engine: {error}"
            ))
        })?;
        Ok(Self {
            state,
            generation: 0,
            native_window: None,
            width: 0,
            height: 0,
            transparent: false,
            refresh_demand: RefreshDemand::default(),
        })
    }

    /// Whether the band has a live native window and a drawable extent.
    pub(crate) const fn is_attached(&self) -> bool {
        self.native_window.is_some() && self.width != 0 && self.height != 0
    }

    /// Attaches a new native window at `generation`, releasing any prior
    /// attachment first. Errors leave the attachment detached.
    pub(crate) fn attach(
        &mut self,
        native_window: NativeWindow,
        refresh: DisplayRefresh,
        width: u32,
        height: u32,
        generation: u64,
    ) -> Result<(), CpuError> {
        self.detach();
        self.width = width;
        self.height = height;
        self.generation = generation;
        if width > 0 && height > 0 {
            configure_rgba8_geometry(&native_window, width, height)?;
        }
        self.native_window = Some(WindowLease {
            window: native_window,
            refresh,
        });
        if let Err(error) = self.apply_frame_rate() {
            self.detach();
            return Err(error);
        }
        Ok(())
    }

    /// Releases the native window lease. Refresh demand survives replacement.
    pub(crate) fn detach(&mut self) {
        self.native_window = None;
    }

    /// Updates geometry on the live surface generation.
    pub(crate) fn resize_for(&mut self, width: u32, height: u32, generation: u64) -> bool {
        if generation != self.generation
            || self.native_window.is_none()
            || (self.width, self.height) == (width, height)
        {
            return false;
        }
        self.width = width;
        self.height = height;
        if width > 0
            && height > 0
            && let Some(lease) = self.native_window.as_ref()
            && let Err(error) = configure_rgba8_geometry(&lease.window, width, height)
        {
            tracing::warn!(
                target: "waterui::hydrolysis::android",
                %error,
                width,
                height,
                "hydrolysis android cpu: ANativeWindow_setBuffersGeometry failed on resize"
            );
        }
        true
    }

    /// Releases the attachment if `generation` names the live one.
    pub(crate) fn detach_for(&mut self, generation: u64) -> bool {
        if generation != self.generation {
            return false;
        }
        self.detach();
        true
    }

    /// Records whether frames present with premultiplied alpha or opaque alpha.
    pub(crate) const fn set_transparent(&mut self, transparent: bool) {
        self.transparent = transparent;
    }

    /// Holds content and interaction refresh demand across attachments.
    pub(crate) fn set_refresh_demand(&mut self, demand: RefreshDemand) -> Result<(), CpuError> {
        if self.refresh_demand == demand {
            return Ok(());
        }
        self.refresh_demand = demand;
        self.apply_frame_rate()
    }

    fn apply_frame_rate(&self) -> Result<(), CpuError> {
        let Some(lease) = self.native_window.as_ref() else {
            return Ok(());
        };
        apply_frame_rate(lease, &self.refresh_demand).map_err(CpuError::new)
    }
}

fn configure_rgba8_geometry(
    window: &NativeWindow,
    width: u32,
    height: u32,
) -> Result<(), CpuError> {
    let width = i32::try_from(width).map_err(|_| {
        CpuError::new(format!(
            "hydrolysis android cpu: width {width} overflows i32"
        ))
    })?;
    let height = i32::try_from(height).map_err(|_| {
        CpuError::new(format!(
            "hydrolysis android cpu: height {height} overflows i32"
        ))
    })?;
    window
        .set_buffers_geometry(width, height, Some(HardwareBufferFormat::R8G8B8A8_UNORM))
        .map_err(|error| {
            CpuError::new(format!(
                "hydrolysis android cpu: ANativeWindow_setBuffersGeometry({width}x{height}, RGBA_8888) failed: {error}"
            ))
        })
}

impl Drop for AndroidCpuSurface {
    fn drop(&mut self) {
        self.detach();
    }
}

impl crate::runner::window::PaintedFrame for AndroidCpuSurface {
    fn render_frame(
        &mut self,
        renderer: &mut crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
    ) -> Result<crate::runner::window::SurfaceRenderResult, FrameFailure> {
        let Some(lease) = self.native_window.as_ref() else {
            return Err(SurfaceError::Lost.into());
        };
        if self.width == 0 || self.height == 0 {
            return Err(SurfaceError::Lost.into());
        }

        let acquire_started = std::time::Instant::now();
        if let Err(error) = configure_rgba8_geometry(&lease.window, self.width, self.height) {
            tracing::warn!(
                target: "waterui::hydrolysis::android",
                %error,
                "hydrolysis android cpu: buffer geometry setup failed before lock"
            );
            return Err(FrameFailure::Skipped(SurfaceError::Outdated));
        }
        let mut buffer = lease.window.lock(None).map_err(|error| {
            tracing::warn!(
                target: "waterui::hydrolysis::android",
                %error,
                "hydrolysis android cpu: ANativeWindow_lock failed"
            );
            FrameFailure::Skipped(SurfaceError::Outdated)
        })?;
        let acquire = acquire_started.elapsed();

        let (Ok(buf_w @ 1..), Ok(buf_h @ 1..)) = (
            u32::try_from(buffer.width()),
            u32::try_from(buffer.height()),
        ) else {
            return Err(FrameFailure::Skipped(SurfaceError::Outdated));
        };
        if buffer.format() != HardwareBufferFormat::R8G8B8A8_UNORM
            && buffer.format() != HardwareBufferFormat::R8G8B8X8_UNORM
        {
            tracing::warn!(
                target: "waterui::hydrolysis::android",
                format = ?buffer.format(),
                "hydrolysis android cpu: unexpected ANativeWindow buffer format"
            );
            return Err(FrameFailure::Skipped(SurfaceError::Outdated));
        }

        let alpha = if self.transparent {
            cherenkov::OutputAlpha::Premultiplied
        } else {
            cherenkov::OutputAlpha::Opaque
        };

        let render_started = std::time::Instant::now();
        let rgba = renderer
            .render_raster_frame(
                &self.state,
                crate::renderer::FrameGeometry {
                    display_scale,
                    width: buf_w,
                    height: buf_h,
                    base_color: crate::renderer::working_color(clear_color),
                },
                Some(alpha),
            )?
            .expect("render_raster_frame with Some(alpha) returns RGBA8 pixels");
        let render = render_started.elapsed();

        let present_started = std::time::Instant::now();
        let row_bytes = buffer.width() * 4;
        let Some(lines) = buffer.lines() else {
            return Err(FrameFailure::Skipped(SurfaceError::Outdated));
        };
        for (dst_row, src_row) in lines.zip(rgba.chunks_exact(row_bytes)) {
            dst_row.write_copy_of_slice(src_row);
        }
        // Dropping `buffer` calls `ANativeWindow_unlockAndPost`.
        drop(buffer);
        let present = present_started.elapsed();

        Ok(crate::runner::window::SurfaceRenderResult::window_presented(acquire, render, present))
    }
}
