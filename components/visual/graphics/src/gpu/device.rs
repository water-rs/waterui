//! Opening a `wgpu` device on Android.
//!
//! Producers such as `waterkit-camera` deliver frames as `AHardwareBuffer`s
//! that import into the device through `wgpu_external_frame`'s
//! `ahardware_buffer` module. The import needs device extensions and a
//! feature `wgpu` never requests on its own —
//! `VK_ANDROID_external_memory_android_hardware_buffer`,
//! `VK_EXT_queue_family_foreign`, `VK_KHR_external_semaphore_fd` and
//! `samplerYcbcrConversion` — so they must be enabled when the device is
//! opened; the first import would be too late. [`request_device`] opens
//! Vulkan devices through `cherenkov_gpu`'s own creation path so the
//! shared device carries them and the engine's on-chip composition
//! requirements together (water-rs/waterui#3042).

use wgpu::{Adapter, Device, DeviceDescriptor, Queue};
use wgpu_external_frame::ahardware_buffer::DeviceRequestError;

/// Opens a device on `adapter` per `descriptor`, enabling the
/// `AHardwareBuffer`-import requirements a Vulkan adapter supports.
///
/// The decision is a capability check on the adapter, made before any
/// device exists — not a retry after a failed open.
/// [`cherenkov_gpu::interop::try_open_android_vulkan_device`] opens a
/// Vulkan device with the import requirements inside wgpu-hal's creation
/// callback, alongside the engine's external-frame, YCbCr and on-chip
/// composition requirements, keeping every feature and limit `descriptor`
/// asks for. An adapter that cannot import hardware buffers still opens
/// the engine's Vulkan device without the import extensions; a non-Vulkan
/// adapter gets the plain `Adapter::request_device` `descriptor`
/// describes, and a later `AHardwareBuffer` import on that device fails
/// fast with `wgpu_external_frame`'s own error.
///
/// The device also requests `TEXTURE_FORMAT_NV12` when the adapter offers
/// it: a driver that maps imported camera buffers to a Vulkan format
/// aliases them as NV12 textures, which importing producers such as
/// `waterkit-camera` require of the device.
///
/// # Errors
///
/// [`DeviceRequestError`] when `descriptor` asks for features or limits
/// the adapter lacks, or device creation fails.
pub async fn request_device(
    adapter: &Adapter,
    descriptor: &DeviceDescriptor<'_>,
) -> Result<(Device, Queue), DeviceRequestError> {
    if let Some(device) =
        cherenkov_gpu::interop::try_open_android_vulkan_device(adapter, descriptor)?
    {
        return Ok(device);
    }
    Ok(adapter.request_device(descriptor).await?)
}
