//! The `CVPixelBuffer` pool feeding the video.
//!
//! Each `IOSurface`-backed buffer is filled, wrapped in a Metal texture
//! on the engine's shared device and installed as a new frame
//! generation with an [`ExternalFrame::on_release`] hook; a slot is
//! reused strictly after the engine's release signal for that slot's
//! frame fires (once both the last GPU submission reading it and any
//! `AVSampleBufferDisplayLayer` displaying it have finished).

use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use cherenkov_gpu::interop::wgpu;
use cherenkov_gpu::interop::{ExternalFrame, FrameColor, RgbAlpha, SharedDevice, metal};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetIOSurface, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferMetalCompatibilityKey, kCVPixelFormatType_32BGRA, kCVReturnSuccess,
};
use objc2_metal::{MTLDevice, MTLPixelFormat, MTLTextureDescriptor, MTLTextureUsage};

use crate::app::die;
use crate::log;
use crate::pattern::{self, HEIGHT, WIDTH};

/// Four buffers cover the engine's plus the compositor's read latency
/// with slack; a deeper stall simply pauses the video.
const POOL: usize = 4;

/// A Metal-compatible, `IOSurface`-backed BGRA pixel buffer.
fn buffer() -> CFRetained<CVPixelBuffer> {
    let empty = CFDictionary::<CFString, CFType>::from_slices(&[], &[]);
    // SAFETY: CoreVideo's attribute keys and the boolean are immutable
    // statics; `out` receives a +1 pixel buffer.
    let attributes = unsafe {
        CFDictionary::<CFString, CFType>::from_slices(
            &[
                kCVPixelBufferIOSurfacePropertiesKey,
                kCVPixelBufferMetalCompatibilityKey,
            ],
            &[
                &empty,
                objc2_core_foundation::kCFBooleanTrue.expect("kCFBooleanTrue"),
            ],
        )
    };
    let mut out = std::ptr::null_mut();
    // SAFETY: `attributes` is a live dictionary for the call and `out` is
    // a valid +1 out-pointer.
    let status = unsafe {
        CVPixelBufferCreate(
            None,
            WIDTH as usize,
            HEIGHT as usize,
            kCVPixelFormatType_32BGRA,
            Some(attributes.as_opaque()),
            NonNull::from(&mut out),
        )
    };
    assert_eq!(status, kCVReturnSuccess, "CVPixelBufferCreate");
    // SAFETY: the create call returned a +1 pixel buffer.
    unsafe { CFRetained::from_raw(NonNull::new(out).expect("a pixel buffer")) }
}

/// Writes the pattern into `buffer`'s surface.
///
/// # Safety
/// `buffer` is a live BGRA pixel buffer nothing else is writing.
unsafe fn fill(buffer: &CVPixelBuffer, frame: u64) {
    // SAFETY: `buffer` is a live pixel buffer per the caller.
    let status = unsafe { CVPixelBufferLockBaseAddress(buffer, CVPixelBufferLockFlags(0)) };
    assert_eq!(status, kCVReturnSuccess, "CVPixelBufferLockBaseAddress");
    let base = CVPixelBufferGetBaseAddress(buffer).cast::<u8>();
    let stride = CVPixelBufferGetBytesPerRow(buffer);
    // SAFETY: `base` is this locked buffer's writable mapping of
    // `stride`-byte rows, and nothing else is writing it.
    unsafe { pattern::fill_bgra(base, stride, frame) };
    // SAFETY: this call holds the lock on `buffer`.
    let status = unsafe { CVPixelBufferUnlockBaseAddress(buffer, CVPixelBufferLockFlags(0)) };
    assert_eq!(status, kCVReturnSuccess, "CVPixelBufferUnlockBaseAddress");
}

#[derive(Debug)]
struct Slot {
    buffer: CFRetained<CVPixelBuffer>,
    /// `true` while the engine or system compositor still holds the frame
    /// referencing this buffer; cleared by [`ExternalFrame::on_release`].
    in_flight: Arc<AtomicBool>,
}

/// A ring of `IOSurface`-backed buffers feeding one video layer.
#[derive(Debug)]
pub struct Pool {
    device: SharedDevice,
    metal: Retained<ProtocolObject<dyn MTLDevice>>,
    slots: Vec<Slot>,
    /// The launch's `paused` flag: after the first frame is in flight
    /// the pool stops producing, leaving a static video frame on the
    /// layer for the idle-video measurement.
    paused: bool,
    /// Frames handed to the engine.
    pub produced: u64,
    /// Milliseconds the last buffer fill (lock, write, unlock) took.
    pub fill_ms: u64,
    /// Milliseconds the last texture wrap and frame build took.
    pub import_ms: u64,
    /// `produce` calls that found every buffer in flight.
    pub stalls: u64,
    stalled: bool,
}

impl Pool {
    /// Allocates the pool's buffers on the engine's shared device.
    ///
    /// # Panics
    /// When `shared` is not a Metal device.
    #[must_use]
    pub fn new(shared: &SharedDevice, paused: bool) -> Self {
        // SAFETY: the guard is dropped before the device.
        let metal = unsafe { shared.device.as_hal::<wgpu::hal::metal::Api>() }
            .expect("a Metal device")
            .raw_device()
            .clone();
        Self {
            device: shared.clone(),
            metal,
            slots: (0..POOL)
                .map(|_| Slot {
                    buffer: buffer(),
                    in_flight: Arc::new(AtomicBool::new(false)),
                })
                .collect(),
            paused,
            produced: 0,
            fill_ms: 0,
            import_ms: 0,
            stalls: 0,
            stalled: false,
        }
    }

    /// Fills a free buffer, wraps it as the next generation and returns
    /// it for installation. `None` while every buffer is in flight, and
    /// once the first frame is out when the pool is `paused`.
    ///
    /// A slot becomes free strictly when the engine fires its
    /// [`ExternalFrame::on_release`] hook.
    pub fn produce(&mut self) -> Option<ExternalFrame> {
        if self.paused && self.produced != 0 {
            return None;
        }
        let Some(free) = self
            .slots
            .iter()
            .position(|slot| !slot.in_flight.load(Ordering::Acquire))
        else {
            self.stalls += 1;
            if !self.stalled {
                self.stalled = true;
                log::error("producer stalled: every buffer is still in flight");
            }
            return None;
        };
        self.stalled = false;
        let generation = self.produced + 1;
        let t = Instant::now();
        // SAFETY: `free`'s buffer is live and its previous frame's release
        // signal has already fired, so nothing else is reading or writing it.
        unsafe { fill(&self.slots[free].buffer, generation) };
        self.fill_ms = u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX);
        let t = Instant::now();
        let in_flight = Arc::clone(&self.slots[free].in_flight);
        let frame = self.frame(&self.slots[free].buffer, in_flight);
        self.import_ms = u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX);
        match frame {
            Ok(frame) => {
                self.produced = generation;
                Some(frame)
            }
            Err(e) => {
                self.slots[free].in_flight.store(false, Ordering::Release);
                die(&format!("frame import failed: {e}"));
            }
        }
    }

    /// The `ExternalFrame` over `buffer`'s `IOSurface`: a BGRA texture on
    /// the shared device, declared opaque sRGB — the frame class a plane
    /// can show — with `in_flight` cleared when the engine releases it.
    fn frame(
        &self,
        buffer: &CVPixelBuffer,
        in_flight: Arc<AtomicBool>,
    ) -> Result<ExternalFrame, String> {
        let surface =
            CVPixelBufferGetIOSurface(Some(buffer)).ok_or("the buffer is not IOSurface-backed")?;
        // SAFETY: the descriptor is fully specified.
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::BGRA8Unorm,
                WIDTH as usize,
                HEIGHT as usize,
                false,
            )
        };
        descriptor.setUsage(MTLTextureUsage::ShaderRead);
        let raw = self
            .metal
            .newTextureWithDescriptor_iosurface_plane(&descriptor, &surface, 0)
            .ok_or("Metal refused an IOSurface texture")?;
        // SAFETY: the texture lives on the engine's device and holds
        // BGRA8 texels; the pool rewrites its surface only after the
        // engine's release signal fires.
        let texture = unsafe {
            metal::import_texture(
                &self.device.device,
                raw,
                wgpu::TextureFormat::Bgra8Unorm,
                wgpu::TextureUsages::TEXTURE_BINDING,
            )
        };
        in_flight.store(true, Ordering::Release);
        ExternalFrame::rgb(texture, RgbAlpha::Opaque, FrameColor::SRGB)
            .map(|frame| frame.on_release(move || in_flight.store(false, Ordering::Release)))
            .map_err(|e| format!("frame contract: {e}"))
    }
}
