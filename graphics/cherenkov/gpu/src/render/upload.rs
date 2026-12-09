//! Per-frame buffer uploads through a fixed ring of reused staging buffers.
//!
//! `Queue::write_buffer` stages every call in a newly created mappable
//! buffer that lives until its submission completes, so where a frame's
//! upload lands in device memory, and whether it needs a new memory block,
//! depends on how many frames the GPU still holds. The ring allocates its
//! buffers only when a frame's upload first exceeds their capacity. A steady
//! frame reuses the slot the GPU has finished copying out of, and waits for
//! that copy when every slot is still in flight.

use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicU8, Ordering};

use cherenkov::RenderError;

/// Staging buffers in the ring: the CPU uploads at most this many frames
/// ahead of the GPU's completed copies.
pub(super) const SLOTS: usize = 2;

/// Directly mappable primary buffer slots on integrated Vulkan GPUs. Three
/// slots match triple-buffered mobile swapchains so transient GPU jitter at
/// 120 Hz does not stall the CPU waiting for an earlier submission to retire.
#[cfg(not(target_arch = "wasm32"))]
pub(super) const DIRECT_SLOTS: usize = 3;

/// The slot's buffer is mapped and writable.
const MAPPED: u8 = 1;
/// The map callback reported an error.
const FAILED: u8 = 2;
/// Written and unmapped; its copies were never submitted.
const WRITTEN: u8 = 3;
/// Submitted; the map is requested and completes after the copy.
const PENDING: u8 = 0;

/// A frame-wide buffer the upload copies into.
#[derive(Clone, Copy, Debug)]
pub(super) enum Dest {
    Instances,
    Stops,
    Globals,
}

/// One region of the slot copied into `dest` at `dst`.
#[derive(Clone, Copy, Debug)]
pub(super) struct Copy {
    pub dest: Dest,
    pub src: u64,
    pub dst: u64,
    pub size: u64,
}

struct Slot {
    buffer: wgpu::Buffer,
    state: Arc<AtomicU8>,
    /// The submission that last copied out of this slot.
    submission: Option<wgpu::SubmissionIndex>,
    #[cfg(target_arch = "wasm32")]
    mapped: Option<futures_channel::oneshot::Receiver<()>>,
}

impl Slot {
    fn new(device: &wgpu::Device, size: u64) -> Self {
        Self {
            buffer: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("upload staging"),
                size,
                usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: true,
            }),
            state: Arc::new(AtomicU8::new(MAPPED)),
            submission: None,
            #[cfg(target_arch = "wasm32")]
            mapped: None,
        }
    }
}

/// What the caller must do before [`Uploads::write`].
pub(super) enum Acquire {
    /// The current slot is mapped.
    Ready,
    /// The current slot's copy is still in flight in this submission; wait
    /// for it, then call [`Uploads::check_mapped`].
    Wait(wgpu::SubmissionIndex),
}

/// The upload ring. Empty until the first frame that uploads.
#[derive(Default)]
pub(super) struct Uploads {
    slots: Vec<Slot>,
    capacity: u64,
    current: usize,
    copies: Vec<Copy>,
}

impl Uploads {
    /// Device bytes the ring holds.
    pub const fn gpu_bytes(&self) -> u64 {
        self.capacity * self.slots.len() as u64
    }

    /// Prepares the current slot for a `size`-byte upload. Grows the ring
    /// when `size` exceeds its capacity; in-flight slots stay alive until
    /// their submissions complete.
    pub fn acquire(&mut self, device: &wgpu::Device, size: u64) -> Result<Acquire, RenderError> {
        self.copies.clear();
        if size > self.capacity {
            let capacity = size.next_power_of_two();
            tracing::debug!(
                from = self.capacity,
                to = capacity,
                slots = SLOTS,
                "upload staging allocated"
            );
            self.slots = (0..SLOTS).map(|_| Slot::new(device, capacity)).collect();
            self.capacity = capacity;
            self.current = 0;
            return Ok(Acquire::Ready);
        }
        let slot = &mut self.slots[self.current];
        match slot.state.load(Ordering::Acquire) {
            MAPPED => Ok(Acquire::Ready),
            // The previous frame failed after writing; its copies never ran.
            WRITTEN => {
                *slot = Slot::new(device, self.capacity);
                Ok(Acquire::Ready)
            }
            FAILED => Err(RenderError::Render("upload staging: the map failed".into())),
            _ => {
                // Completed copies fire their map callbacks here.
                let _ = device.poll(wgpu::PollType::Poll);
                if slot.state.load(Ordering::Acquire) == MAPPED {
                    return Ok(Acquire::Ready);
                }
                let submission = slot
                    .submission
                    .clone()
                    .expect("a pending upload slot was submitted");
                tracing::trace!(slot = self.current, ?submission, "upload slot in flight");
                Ok(Acquire::Wait(submission))
            }
        }
    }

    /// After waiting on [`Acquire::Wait`]'s submission: the slot's map
    /// callback must have run.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn check_mapped(&self) -> Result<(), RenderError> {
        match self.slots[self.current].state.load(Ordering::Acquire) {
            MAPPED => Ok(()),
            FAILED => Err(RenderError::Render("upload staging: the map failed".into())),
            _ => Err(RenderError::Render(
                "upload staging: the map callback did not run after the wait".into(),
            )),
        }
    }

    /// The current slot's map notification, awaited by the browser path.
    #[cfg(target_arch = "wasm32")]
    pub fn take_mapped(&mut self) -> Option<futures_channel::oneshot::Receiver<()>> {
        self.slots[self.current].mapped.take()
    }

    /// The current slot's map outcome once its notification arrived.
    #[cfg(target_arch = "wasm32")]
    pub fn check_mapped(&self) -> Result<(), RenderError> {
        match self.slots[self.current].state.load(Ordering::Acquire) {
            MAPPED => Ok(()),
            _ => Err(RenderError::Render("upload staging: the map failed".into())),
        }
    }

    /// Fills the first `size` bytes of the acquired slot and records the
    /// copies out of it, then unmaps it for the frame's first submission.
    pub fn write(
        &mut self,
        size: u64,
        copies: &[Copy],
        fill: impl FnOnce(&mut wgpu::BufferViewMut),
    ) {
        let slot = &self.slots[self.current];
        {
            let mut view = slot
                .buffer
                .slice(..size)
                .get_mapped_range_mut()
                .expect("buffer range is mapped and not overlapping");
            fill(&mut view);
        }
        slot.buffer.unmap();
        slot.state.store(WRITTEN, Ordering::Release);
        self.copies.clear();
        self.copies.extend_from_slice(copies);
    }

    /// The copies the next submission must encode before its passes, with
    /// the buffer they read. Empty when this frame uploaded nothing or an
    /// earlier surface's encoder already took them.
    pub fn take_copies(&mut self) -> Option<(wgpu::Buffer, Vec<Copy>)> {
        if self.copies.is_empty() {
            return None;
        }
        let copies = std::mem::take(&mut self.copies);
        Some((self.slots[self.current].buffer.clone(), copies))
    }

    /// The submission carrying the copies was queued: request the slot's
    /// map, which completes once the copy has run, and advance the ring.
    pub fn submitted(&mut self, submission: wgpu::SubmissionIndex) {
        let slot = &mut self.slots[self.current];
        slot.submission = Some(submission);
        slot.state.store(PENDING, Ordering::Release);
        let state = Arc::clone(&slot.state);
        #[cfg(target_arch = "wasm32")]
        let (tx, rx) = futures_channel::oneshot::channel();
        #[cfg(target_arch = "wasm32")]
        {
            slot.mapped = Some(rx);
        }
        slot.buffer
            .slice(..)
            .map_async(wgpu::MapMode::Write, move |result| {
                state.store(
                    if result.is_ok() { MAPPED } else { FAILED },
                    Ordering::Release,
                );
                #[cfg(target_arch = "wasm32")]
                let _ = tx.send(());
            });
        self.current = (self.current + 1) % self.slots.len();
    }
}

/// Persistently CPU-mapped UMA buffer on Apple Metal (`StorageModeShared`) and
/// Vulkan (`HOST_VISIBLE | HOST_COHERENT`), eliminating per-frame `map_async`,
/// `unmap`, `vkMapMemory`/`vkUnmapMemory`, and `wgpu-core` map-state locks.
/// Falls back to ordinary `wgpu` `MAP_WRITE`/`MAP_READ` buffers on other backends.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy)]
struct SendPtr(std::ptr::NonNull<u8>);

#[cfg(not(target_arch = "wasm32"))]
// SAFETY: Host-mapped coherent Metal/Vulkan buffers remain valid from any CPU
// thread for the lifetime of the owning `wgpu::Buffer` / `MTLBuffer`.
unsafe impl Send for SendPtr {}

#[cfg(all(unix, not(target_vendor = "apple")))]
struct VulkanFlush {
    vk_dev: ash::Device,
    memory: ash::vk::DeviceMemory,
    atom_size: u64,
    alloc_size: u64,
}

#[cfg(all(unix, not(target_vendor = "apple")))]
impl VulkanFlush {
    fn range(&self, bytes: u64) -> Option<ash::vk::MappedMemoryRange<'static>> {
        if bytes == 0 {
            return None;
        }
        let atom = self.atom_size.max(1);
        let size = bytes
            .div_ceil(atom)
            .saturating_mul(atom)
            .min(self.alloc_size);
        Some(
            ash::vk::MappedMemoryRange::default()
                .memory(self.memory)
                .offset(0)
                .size(size),
        )
    }

    fn flush(&self, bytes: u64) {
        if let Some(range) = self.range(bytes) {
            // SAFETY: `self.memory` stays mapped for the lifetime of the owning
            // `PersistentBuffer.buffer`, and `range` is aligned to `nonCoherentAtomSize`
            // and bounded by `alloc_size`.
            let _ = unsafe { self.vk_dev.flush_mapped_memory_ranges(&[range]) };
        }
    }

    fn invalidate(&self, bytes: u64) {
        if let Some(range) = self.range(bytes) {
            // SAFETY: `self.memory` stays mapped for the lifetime of the owning
            // `PersistentBuffer.buffer`, and `range` is aligned to `nonCoherentAtomSize`
            // and bounded by `alloc_size`.
            let _ = unsafe { self.vk_dev.invalidate_mapped_memory_ranges(&[range]) };
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) struct PersistentBuffer {
    buffer: wgpu::Buffer,
    #[cfg(target_vendor = "apple")]
    mtl: Option<objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_metal::MTLBuffer>>>,
    #[cfg(all(unix, not(target_vendor = "apple")))]
    raw_vk: Option<ash::vk::Buffer>,
    #[cfg(all(unix, not(target_vendor = "apple")))]
    vk_flush: Option<VulkanFlush>,
    ptr: Option<SendPtr>,
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg_attr(
    target_vendor = "apple",
    expect(
        clippy::non_send_fields_in_send_ty,
        reason = "MTLBuffer is thread-safe per Apple's Metal specification; objc2 marks ProtocolObject !Send conservatively"
    )
)]
// SAFETY: `PersistentBuffer` uniquely owns its persistent CPU pointer (`SendPtr`),
// `wgpu::Buffer`, and Metal/Vulkan buffer handle (`MTLBuffer` is thread-safe per
// Apple's Metal specification); moving it across threads during init adoption or
// teardown transfers exclusive ownership.
unsafe impl Send for PersistentBuffer {}

#[cfg(not(target_arch = "wasm32"))]
impl PersistentBuffer {
    /// Creates a persistently mapped buffer when the Metal or Vulkan HAL is
    /// active, falling back to `fallback_usage` with `mapped_at_creation`.
    /// `write_combined` selects write-combined / device-local CPU-to-GPU
    /// memory for upload buffers and CPU-cached memory for GPU-to-CPU readback.
    #[cfg_attr(
        not(unix),
        expect(unused_variables, reason = "HAL persistent mapping is Unix-only")
    )]
    pub fn new(
        device: &wgpu::Device,
        label: &'static str,
        size: u64,
        hal_usage: wgpu::BufferUsages,
        fallback_usage: wgpu::BufferUsages,
        mapped_at_creation: bool,
        write_combined: bool,
    ) -> Self {
        #[cfg(target_vendor = "apple")]
        if let Some(created) = Self::try_metal(device, label, size, hal_usage, write_combined) {
            return created;
        }
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if let Some(created) = Self::try_vulkan(device, label, size, hal_usage, write_combined) {
            return created;
        }
        Self {
            buffer: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage: fallback_usage,
                mapped_at_creation,
            }),
            #[cfg(target_vendor = "apple")]
            mtl: None,
            #[cfg(all(unix, not(target_vendor = "apple")))]
            raw_vk: None,
            #[cfg(all(unix, not(target_vendor = "apple")))]
            vk_flush: None,
            ptr: None,
        }
    }

    #[cfg(target_vendor = "apple")]
    fn try_metal(
        device: &wgpu::Device,
        label: &'static str,
        size: u64,
        usage: wgpu::BufferUsages,
        write_combined: bool,
    ) -> Option<Self> {
        use objc2_metal::{MTLBuffer as _, MTLDevice as _, MTLResourceOptions};
        let len = usize::try_from(size).ok()?;
        let mut options = MTLResourceOptions::StorageModeShared;
        if write_combined {
            options |= MTLResourceOptions::CPUCacheModeWriteCombined;
        }
        // SAFETY: `device` is a live wgpu device; `as_hal` returns `None` if not Metal.
        let mtl = unsafe {
            let hal = device.as_hal::<wgpu::hal::metal::Api>()?;
            hal.raw_device().newBufferWithLength_options(len, options)?
        };
        let ptr = std::ptr::NonNull::new(mtl.contents().as_ptr().cast::<u8>())?;
        // SAFETY: `mtl` was created on this Metal device, has `size > 0`, and
        // Metal zero-initializes `newBufferWithLength_options` allocations.
        let buffer = unsafe {
            let hal_buf = wgpu::hal::metal::Device::buffer_from_raw(mtl.clone(), size);
            device.create_buffer_from_hal::<wgpu::hal::metal::Api>(
                hal_buf,
                &wgpu::BufferDescriptor {
                    label: Some(label),
                    size,
                    usage,
                    mapped_at_creation: false,
                },
            )
        };
        Some(Self {
            buffer,
            mtl: Some(mtl),
            ptr: Some(SendPtr(ptr)),
        })
    }

    #[cfg(all(unix, not(target_vendor = "apple")))]
    #[expect(
        clippy::too_many_lines,
        reason = "Vulkan persistent-buffer creation, memory selection, bind, map, and HAL wrap in one scope"
    )]
    fn try_vulkan(
        device: &wgpu::Device,
        label: &'static str,
        size: u64,
        usage: wgpu::BufferUsages,
        write_combined: bool,
    ) -> Option<Self> {
        use ash::vk;
        let mut vk_usage = vk::BufferUsageFlags::empty();
        if usage.contains(wgpu::BufferUsages::STORAGE) {
            vk_usage |= vk::BufferUsageFlags::STORAGE_BUFFER;
        }
        if usage.contains(wgpu::BufferUsages::UNIFORM) {
            vk_usage |= vk::BufferUsageFlags::UNIFORM_BUFFER;
        }
        if usage.contains(wgpu::BufferUsages::QUERY_RESOLVE)
            || usage.contains(wgpu::BufferUsages::COPY_DST)
        {
            vk_usage |= vk::BufferUsageFlags::TRANSFER_DST;
        }
        if usage.contains(wgpu::BufferUsages::COPY_SRC) {
            vk_usage |= vk::BufferUsageFlags::TRANSFER_SRC;
        }
        // SAFETY: `device` is a live wgpu device; `as_hal` returns `None` if not Vulkan.
        let (vk_buf, ptr, hal_buf, vk_flush) = unsafe {
            let hal = device.as_hal::<wgpu::hal::vulkan::Api>()?;
            let vk_dev = hal.raw_device().clone();
            let raw_inst = hal.shared_instance().raw_instance();
            let phys = hal.raw_physical_device();
            let mem_props = raw_inst.get_physical_device_memory_properties(phys);
            let atom_size = raw_inst
                .get_physical_device_properties(phys)
                .limits
                .non_coherent_atom_size
                .max(1);
            let info = vk::BufferCreateInfo::default()
                .size(size)
                .usage(vk_usage)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            let vk_buf = vk_dev.create_buffer(&info, None).ok()?;
            let reqs = vk_dev.get_buffer_memory_requirements(vk_buf);
            let coherent =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let cached_coherent = coherent
                | vk::MemoryPropertyFlags::DEVICE_LOCAL
                | vk::MemoryPropertyFlags::HOST_CACHED;
            let cached_device = vk::MemoryPropertyFlags::HOST_VISIBLE
                | vk::MemoryPropertyFlags::DEVICE_LOCAL
                | vk::MemoryPropertyFlags::HOST_CACHED;
            let coherent_device = coherent | vk::MemoryPropertyFlags::DEVICE_LOCAL;
            let find_type = |flags: vk::MemoryPropertyFlags| -> Option<u32> {
                (0..mem_props.memory_type_count).find(|&i| {
                    (reqs.memory_type_bits & (1 << i)) != 0
                        && mem_props.memory_types[i as usize]
                            .property_flags
                            .contains(flags)
                })
            };
            let Some(memory_type_index) = (if write_combined {
                // Upload buffers prefer HOST_COHERENT device-local memory so
                // every frame avoids `vkFlushMappedMemoryRanges` driver/cache
                // flushes; lowering stages into L1-cached Vec and bulk-copies.
                find_type(cached_coherent)
                    .or_else(|| find_type(coherent_device))
                    .or_else(|| find_type(cached_device))
                    .or_else(|| find_type(coherent))
            } else {
                find_type(cached_coherent)
                    .or_else(|| find_type(cached_device))
                    .or_else(|| find_type(coherent_device))
                    .or_else(|| find_type(coherent))
            }) else {
                vk_dev.destroy_buffer(vk_buf, None);
                return None;
            };
            let chosen_flags = mem_props.memory_types[memory_type_index as usize].property_flags;
            let is_host_cached = chosen_flags.contains(vk::MemoryPropertyFlags::HOST_CACHED);
            let needs_flush = !chosen_flags.contains(vk::MemoryPropertyFlags::HOST_COHERENT);
            let alloc_info = vk::MemoryAllocateInfo::default()
                .allocation_size(reqs.size)
                .memory_type_index(memory_type_index);
            let Ok(memory) = vk_dev.allocate_memory(&alloc_info, None) else {
                vk_dev.destroy_buffer(vk_buf, None);
                return None;
            };
            if vk_dev.bind_buffer_memory(vk_buf, memory, 0).is_err() {
                vk_dev.free_memory(memory, None);
                vk_dev.destroy_buffer(vk_buf, None);
                return None;
            }
            let Ok(raw_ptr) = vk_dev.map_memory(memory, 0, size, vk::MemoryMapFlags::empty())
            else {
                vk_dev.free_memory(memory, None);
                vk_dev.destroy_buffer(vk_buf, None);
                return None;
            };
            let Some(ptr) = std::ptr::NonNull::new(raw_ptr.cast::<u8>()) else {
                vk_dev.unmap_memory(memory);
                vk_dev.free_memory(memory, None);
                vk_dev.destroy_buffer(vk_buf, None);
                return None;
            };
            tracing::debug!(
                label,
                size,
                memory_type_index,
                ?chosen_flags,
                is_host_cached,
                needs_flush,
                "vulkan persistent buffer allocated"
            );
            let vk_flush = needs_flush.then(|| VulkanFlush {
                vk_dev: vk_dev.clone(),
                memory,
                atom_size,
                alloc_size: reqs.size,
            });
            let drop_cb: wgpu::hal::DropCallback = Box::new(move || {
                vk_dev.unmap_memory(memory);
                vk_dev.destroy_buffer(vk_buf, None);
                vk_dev.free_memory(memory, None);
            });
            let hal_buf = wgpu::hal::vulkan::Buffer::from_raw_externally_owned(vk_buf, drop_cb);
            (vk_buf, ptr, hal_buf, vk_flush)
        };
        let _ = vk_buf;
        // SAFETY: `hal_buf` was created on this Vulkan device with matching `size` and `usage`.
        let buffer = unsafe {
            device.create_buffer_from_hal::<wgpu::hal::vulkan::Api>(
                hal_buf,
                &wgpu::BufferDescriptor {
                    label: Some(label),
                    size,
                    usage,
                    mapped_at_creation: false,
                },
            )
        };
        Some(Self {
            buffer,
            raw_vk: Some(vk_buf),
            vk_flush,
            ptr: Some(SendPtr(ptr)),
        })
    }

    pub const fn is_persistent(&self) -> bool {
        self.ptr.is_some()
    }

    pub const fn buffer(&self) -> &wgpu::Buffer {
        &self.buffer
    }

    pub fn size(&self) -> u64 {
        self.buffer.size()
    }

    /// Whether direct contiguous `Instance` lowering emission into this buffer is
    /// faster than staging into a CPU `Vec` and bulk-copying.
    /// True on Apple Silicon UMA (`WriteCombined`) and on Vulkan `HOST_COHERENT`
    /// / `HOST_CACHED` device-local memory: every lowering write emits a whole
    /// contiguous `Instance` sequentially, matching write-combining burst stores
    /// while avoiding both `vkFlushMappedMemoryRanges` and a duplicate `memcpy`.
    #[inline]
    #[cfg_attr(
        not(unix),
        expect(clippy::unused_self, reason = "Unix inspects self.ptr")
    )]
    pub const fn supports_direct_emit(&self) -> bool {
        #[cfg(unix)]
        {
            self.ptr.is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    #[inline]
    #[cfg_attr(
        not(all(unix, not(target_vendor = "apple"))),
        expect(
            clippy::unused_self,
            clippy::missing_const_for_fn,
            reason = "non-Apple Unix Vulkan flushes non-coherent HOST_CACHED ranges"
        )
    )]
    pub fn flush(&self, bytes: u64) {
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if let Some(vk) = &self.vk_flush {
            vk.flush(bytes);
        }
        #[cfg(not(all(unix, not(target_vendor = "apple"))))]
        let _ = bytes;
    }

    #[inline]
    #[cfg_attr(
        not(all(unix, not(target_vendor = "apple"))),
        expect(
            clippy::unused_self,
            clippy::missing_const_for_fn,
            reason = "non-Apple Unix Vulkan invalidates non-coherent HOST_CACHED ranges"
        )
    )]
    pub fn invalidate(&self, bytes: u64) {
        #[cfg(all(unix, not(target_vendor = "apple")))]
        if let Some(vk) = &self.vk_flush {
            vk.invalidate(bytes);
        }
        #[cfg(not(all(unix, not(target_vendor = "apple"))))]
        let _ = bytes;
    }

    /// Returns the raw persistently mapped pointer and byte capacity, if
    /// persistent.
    #[inline]
    pub fn raw_ptr_and_size(&self) -> Option<(std::ptr::NonNull<u8>, u64)> {
        Some((self.ptr?.0, self.buffer.size()))
    }

    /// Returns the persistently mapped host slice `..len`. Caller must ensure
    /// no GPU submission is currently accessing this buffer.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "&mut self enforces exclusive CPU aliasing for the returned &mut [u8]"
    )]
    pub fn as_mut_slice(&mut self, len: usize) -> Option<&mut [u8]> {
        let ptr = self.ptr?.0;
        debug_assert!(u64::try_from(len).is_ok_and(|n| n <= self.buffer.size()));
        // SAFETY: `self.buffer` keeps the backing Metal/Vulkan allocation mapped,
        // and `&mut self` guarantees exclusive CPU access when the slot is idle.
        Some(unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr(), len) })
    }

    /// Returns the persistently mapped host read slice `..len`. Caller must
    /// ensure the GPU submission writing this buffer has completed.
    pub fn as_slice(&self, len: usize) -> Option<&[u8]> {
        let ptr = self.ptr?.0;
        debug_assert!(u64::try_from(len).is_ok_and(|n| n <= self.buffer.size()));
        self.invalidate(len as u64);
        // SAFETY: `self.buffer` keeps the backing allocation mapped for `&self`.
        Some(unsafe { std::slice::from_raw_parts(ptr.as_ptr(), len) })
    }
}

/// Direct UMA primary-buffer ring (`MAPPABLE_PRIMARY_BUFFERS` on
/// `IntegratedGpu`): writes `instances`, `stops`, and `globals` straight into
/// mapped primary buffers, eliminating per-frame staging copies, blit encoders,
/// and transfer barriers.
#[cfg(target_vendor = "apple")]
pub(super) type RawMtlBuf = objc2::runtime::ProtocolObject<dyn objc2_metal::MTLBuffer>;

#[cfg(not(target_arch = "wasm32"))]
const BIT_INSTANCES: u8 = 1 << 0;
#[cfg(not(target_arch = "wasm32"))]
const BIT_STOPS: u8 = 1 << 1;
#[cfg(not(target_arch = "wasm32"))]
const BIT_GLOBALS: u8 = 1 << 2;
#[cfg(not(target_arch = "wasm32"))]
const MAP_FAILED: u8 = 1 << 7;

/// Process-global monotonic generation for [`DirectSlot`] buffer sets.
///
/// Raw Vulkan handles (`VkBuffer`) are host pointers whose addresses can be
/// reused by the allocator after `vkDestroyBuffer` + `vkCreateBuffer` (e.g.
/// when a direct ring slot grows or when `trim(Pressure::Critical)` replaces
/// the whole ring). Carrying a process-global generation in every raw
/// descriptor-set cache key guarantees a recreated buffer never aliases a
/// stale descriptor set whose GPU VA has been unmapped.
#[cfg(not(target_arch = "wasm32"))]
static NEXT_DIRECT_BUFFER_GEN: AtomicU64 = AtomicU64::new(1);

#[cfg(not(target_arch = "wasm32"))]
fn next_direct_buffer_gen() -> u64 {
    NEXT_DIRECT_BUFFER_GEN.fetch_add(1, Ordering::Relaxed)
}

/// Outcome of [`DirectUploads::write`].
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug)]
pub(super) struct DirectWriteOutcome {
    /// Bytes written/flushed into the active slot.
    pub uploaded: u64,
    /// Previous generation of the active slot if any of its primary buffers
    /// were reallocated during this write (the slot was already GPU-idle when
    /// acquired, so descriptor sets bound to this generation are safe to free).
    #[cfg(any(test, all(unix, not(target_vendor = "apple"))))]
    pub retired_gen: Option<u64>,
}

#[cfg(not(target_arch = "wasm32"))]
struct DirectSlot {
    instances: PersistentBuffer,
    stops: PersistentBuffer,
    globals: PersistentBuffer,
    buffer_gen: u64,
    globals_shadow: Vec<u8>,
    bind0: Option<wgpu::BindGroup>,
    bound_atlas: u64,
    bound_arena_gen: u64,
    /// Bitmask of buffers currently mapped (`BIT_*`), or `MAP_FAILED`
    /// (for persistent slots: `BIT_INSTANCES` acts as the GPU-idle ready bit).
    mapped: Arc<AtomicU8>,
    /// Bitmask of buffers with an in-flight `map_async` (or GPU read for
    /// persistent slots) whose completion is required before slot reuse.
    pending_map: u8,
    /// Bitmask of buffers written since `acquire` and awaiting `submitted`.
    written_mask: u8,
    /// Bitmask of buffers that must be re-mapped on `submitted` (non-persistent only).
    remap_mask: u8,
    submission: Option<wgpu::SubmissionIndex>,
}

#[cfg(not(target_arch = "wasm32"))]
impl DirectSlot {
    fn make_storage(
        device: &wgpu::Device,
        label: &'static str,
        size: u64,
        mapped_at_creation: bool,
    ) -> PersistentBuffer {
        PersistentBuffer::new(
            device,
            label,
            size,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::MAP_WRITE,
            mapped_at_creation,
            true,
        )
    }

    fn make_uniform(
        device: &wgpu::Device,
        label: &'static str,
        size: u64,
        mapped_at_creation: bool,
    ) -> PersistentBuffer {
        PersistentBuffer::new(
            device,
            label,
            size,
            wgpu::BufferUsages::UNIFORM,
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::MAP_WRITE,
            mapped_at_creation,
            true,
        )
    }

    fn new(device: &wgpu::Device, inst_size: u64, stop_size: u64, glob_size: u64) -> Self {
        Self {
            instances: Self::make_storage(device, "instances (direct)", inst_size, true),
            stops: Self::make_storage(device, "stops (direct)", stop_size, false),
            globals: Self::make_uniform(device, "globals (direct)", glob_size, true),
            buffer_gen: next_direct_buffer_gen(),
            globals_shadow: Vec::new(),
            bind0: None,
            bound_atlas: u64::MAX,
            bound_arena_gen: u64::MAX,
            mapped: Arc::new(AtomicU8::new(BIT_INSTANCES | BIT_GLOBALS)),
            pending_map: 0,
            written_mask: 0,
            remap_mask: 0,
            submission: None,
        }
    }
}

/// 3-slot ring of directly mappable primary frame buffers on UMA adapters.
#[cfg(not(target_arch = "wasm32"))]
pub(super) struct DirectUploads {
    slots: [DirectSlot; DIRECT_SLOTS],
    current: usize,
    globals_scratch: Vec<u8>,
}

#[cfg(not(target_arch = "wasm32"))]
fn grow_direct_buffer(
    device: &wgpu::Device,
    label: &'static str,
    direct_label: &'static str,
    buffer: &mut PersistentBuffer,
    needed: u64,
    currently_mapped: bool,
    make: impl FnOnce(&wgpu::Device, &'static str, u64, bool) -> PersistentBuffer,
) -> bool {
    let old = buffer.size();
    if needed <= old && (buffer.is_persistent() || currently_mapped) {
        return false;
    }
    let next = needed.max(old).next_power_of_two();
    *buffer = make(device, direct_label, next, true);
    if next > old {
        super::diag::grow(
            device,
            label,
            super::diag::Class::Buffer,
            old,
            next,
            0,
            false,
        );
    }
    true
}

/// Writable destination for [`DirectUploads::write`]: a persistently mapped
/// UMA slice on Metal/Vulkan, or a `wgpu::BufferViewMut` on other backends.
#[cfg(not(target_arch = "wasm32"))]
pub(super) enum DirectTarget<'a> {
    Persistent(&'a mut [u8]),
    Mapped(wgpu::BufferViewMut),
}

#[cfg(not(target_arch = "wasm32"))]
impl DirectTarget<'_> {
    #[inline]
    pub fn copy_at(&mut self, offset: usize, data: &[u8]) {
        match self {
            Self::Persistent(dst) => dst[offset..offset + data.len()].copy_from_slice(data),
            Self::Mapped(view) => view
                .slice(offset..offset + data.len())
                .copy_from_slice(data),
        }
    }
}

/// Instance-buffer write parameters for [`DirectUploads::write`].
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug)]
pub(super) struct DirectInstanceWrite {
    /// Active instance bytes to copy/flush into the slot.
    pub size: u64,
    /// Minimum capacity in bytes to allocate when growing the slot (may exceed
    /// `size` when an earlier direct slot overflowed on `reserve(...)`).
    pub reserve_size: u64,
    /// Whether `0..size` was already written directly into the persistent slot
    /// during lowering.
    pub prewritten: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl DirectUploads {
    pub fn new(device: &wgpu::Device, inst_size: u64, stop_size: u64, glob_size: u64) -> Self {
        Self {
            slots: std::array::from_fn(|_| {
                DirectSlot::new(device, inst_size, stop_size, glob_size)
            }),
            current: 0,
            globals_scratch: Vec::new(),
        }
    }

    pub fn initial_buffers(&self) -> (wgpu::Buffer, wgpu::Buffer, wgpu::Buffer) {
        let s = &self.slots[0];
        (
            s.instances.buffer().clone(),
            s.stops.buffer().clone(),
            s.globals.buffer().clone(),
        )
    }

    pub fn gpu_bytes(&self) -> u64 {
        self.slots
            .iter()
            .map(|s| s.instances.size() + s.stops.size() + s.globals.size())
            .sum()
    }

    pub const fn has_written(&self) -> bool {
        self.slots[self.current].written_mask != 0
    }

    /// Monotonic generation of the active slot's `(globals, instances, stops)`
    /// primary buffer set.
    #[cfg(any(test, all(unix, not(target_vendor = "apple"))))]
    pub const fn active_buffer_gen(&self) -> u64 {
        self.slots[self.current].buffer_gen
    }

    pub fn acquire(&mut self, device: &wgpu::Device) -> Result<Acquire, RenderError> {
        let slot = &mut self.slots[self.current];
        if slot.written_mask != 0 {
            if slot.instances.is_persistent() {
                slot.written_mask = 0;
            } else {
                *slot = DirectSlot::new(
                    device,
                    slot.instances.size(),
                    slot.stops.size(),
                    slot.globals.size(),
                );
            }
            return Ok(Acquire::Ready);
        }
        let need = slot.pending_map;
        if need == 0 {
            return Ok(Acquire::Ready);
        }
        let m = slot.mapped.load(Ordering::Acquire);
        if (m & MAP_FAILED) != 0 {
            return Err(RenderError::Render("direct upload: the map failed".into()));
        }
        if (m & need) != need {
            let _ = device.poll(wgpu::PollType::Poll);
            let m = slot.mapped.load(Ordering::Acquire);
            if (m & MAP_FAILED) != 0 {
                return Err(RenderError::Render("direct upload: the map failed".into()));
            }
            if (m & need) != need {
                let submission = slot
                    .submission
                    .clone()
                    .expect("a pending direct upload slot was submitted");
                return Ok(Acquire::Wait(submission));
            }
        }
        slot.pending_map = 0;
        Ok(Acquire::Ready)
    }

    pub fn check_mapped(&mut self) -> Result<(), RenderError> {
        let slot = &mut self.slots[self.current];
        let need = slot.pending_map;
        let m = slot.mapped.load(Ordering::Acquire);
        if (m & MAP_FAILED) != 0 {
            return Err(RenderError::Render("direct upload: the map failed".into()));
        }
        if (m & need) != need {
            return Err(RenderError::Render(
                "direct upload: the map callback did not run after the wait".into(),
            ));
        }
        slot.pending_map = 0;
        Ok(())
    }

    /// Returns the active slot's persistently mapped instance buffer pointer
    /// and byte capacity once [`Self::acquire`] has completed, if direct
    /// emission into this buffer is fast on the current backend.
    pub fn active_instances_raw(&self) -> Option<(std::ptr::NonNull<u8>, u64)> {
        let slot = &self.slots[self.current];
        if slot.pending_map != 0 || slot.written_mask != 0 || !slot.instances.supports_direct_emit()
        {
            return None;
        }
        slot.instances.raw_ptr_and_size()
    }

    /// Reserves an aligned staging region in the active persistent slot's
    /// `instances` buffer tail (`>= used_bytes`, 256-byte aligned) when it
    /// fits without growing, enabling zero-allocation inline atlas copies.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    pub fn try_stage_tail(
        &mut self,
        used_bytes: u64,
        needed_bytes: u64,
    ) -> Option<(u64, &mut [u8])> {
        let slot = &mut self.slots[self.current];
        if slot.pending_map != 0 || slot.written_mask != 0 || !slot.instances.is_persistent() {
            return None;
        }
        let offset = used_bytes.next_multiple_of(256);
        let end = offset.checked_add(needed_bytes)?;
        if end > slot.instances.size() {
            return None;
        }
        let (ptr, _) = slot.instances.raw_ptr_and_size()?;
        let off = usize::try_from(offset).ok()?;
        let len = usize::try_from(needed_bytes).ok()?;
        // SAFETY: `offset + needed_bytes <= slot.instances.size()`, slot is
        // GPU-idle, and `&mut self` grants exclusive CPU write access.
        let slice = unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr().add(off), len) };
        Some((offset, slice))
    }

    /// Flushes `0..bytes` of the active persistent `instances` buffer (no-op
    /// on coherent memory).
    #[cfg(all(unix, not(target_vendor = "apple")))]
    pub fn flush_active_instances(&self, bytes: u64) {
        self.slots[self.current].instances.flush(bytes);
    }

    pub fn globals_scratch(&mut self) -> &mut Vec<u8> {
        self.globals_scratch.clear();
        &mut self.globals_scratch
    }

    #[expect(
        clippy::too_many_lines,
        reason = "grows and writes only the dirty direct primary buffers in one slot transition"
    )]
    pub fn write(
        &mut self,
        device: &wgpu::Device,
        inst: DirectInstanceWrite,
        stop_size: u64,
        fill_inst: impl FnOnce(&mut DirectTarget<'_>),
        fill_stop: impl FnOnce(&mut DirectTarget<'_>),
    ) -> DirectWriteOutcome {
        let slot = &mut self.slots[self.current];
        let mut mapped = slot.mapped.load(Ordering::Acquire);
        let need_inst = inst.size > 0;
        let need_stop = stop_size > 0;
        let glob_bytes = self.globals_scratch.as_slice();
        let need_glob = !glob_bytes.is_empty() && slot.globals_shadow.as_slice() != glob_bytes;
        let mut uploaded = 0u64;
        let mut rebind = false;

        if need_inst {
            if inst.prewritten {
                debug_assert!(slot.instances.is_persistent());
                debug_assert!(inst.size <= slot.instances.size());
                slot.instances.flush(inst.size);
            } else {
                if grow_direct_buffer(
                    device,
                    "instances",
                    "instances (direct)",
                    &mut slot.instances,
                    inst.size.max(inst.reserve_size),
                    (mapped & BIT_INSTANCES) != 0,
                    DirectSlot::make_storage,
                ) {
                    rebind = true;
                }
                let len = usize::try_from(inst.size).expect("instance upload size fits usize");
                if let Some(dst) = slot.instances.as_mut_slice(len) {
                    let mut target = DirectTarget::Persistent(dst);
                    fill_inst(&mut target);
                    slot.instances.flush(inst.size);
                } else {
                    let view = slot
                        .instances
                        .buffer()
                        .slice(..inst.size)
                        .get_mapped_range_mut()
                        .expect("direct instances buffer mapped");
                    let mut target = DirectTarget::Mapped(view);
                    fill_inst(&mut target);
                    drop(target);
                    slot.instances.buffer().unmap();
                }
            }
            mapped &= !BIT_INSTANCES;
            uploaded += inst.size;
        } else if !slot.instances.is_persistent() && (mapped & BIT_INSTANCES) != 0 {
            slot.instances.buffer().unmap();
            mapped &= !BIT_INSTANCES;
        }

        if need_stop {
            if grow_direct_buffer(
                device,
                "stops",
                "stops (direct)",
                &mut slot.stops,
                stop_size,
                (mapped & BIT_STOPS) != 0,
                DirectSlot::make_storage,
            ) {
                rebind = true;
            }
            let len = usize::try_from(stop_size).expect("stop upload size fits usize");
            if let Some(dst) = slot.stops.as_mut_slice(len) {
                let mut target = DirectTarget::Persistent(dst);
                fill_stop(&mut target);
                slot.stops.flush(stop_size);
            } else {
                let view = slot
                    .stops
                    .buffer()
                    .slice(..stop_size)
                    .get_mapped_range_mut()
                    .expect("direct stops buffer mapped");
                let mut target = DirectTarget::Mapped(view);
                fill_stop(&mut target);
                drop(target);
                slot.stops.buffer().unmap();
            }
            mapped &= !BIT_STOPS;
            uploaded += stop_size;
        } else if !slot.stops.is_persistent() && (mapped & BIT_STOPS) != 0 {
            slot.stops.buffer().unmap();
            mapped &= !BIT_STOPS;
        }

        let glob_was_populated = !slot.globals_shadow.is_empty();
        if need_glob {
            let glob_size = glob_bytes.len() as u64;
            if grow_direct_buffer(
                device,
                "globals",
                "globals (direct)",
                &mut slot.globals,
                glob_size,
                (mapped & BIT_GLOBALS) != 0,
                DirectSlot::make_uniform,
            ) {
                rebind = true;
            }
            if let Some(dst) = slot.globals.as_mut_slice(glob_bytes.len()) {
                dst.copy_from_slice(glob_bytes);
                slot.globals.flush(glob_size);
            } else {
                let mut view = slot
                    .globals
                    .buffer()
                    .slice(..glob_size)
                    .get_mapped_range_mut()
                    .expect("direct globals buffer mapped");
                view.slice(..).copy_from_slice(glob_bytes);
                drop(view);
                slot.globals.buffer().unmap();
            }
            mapped &= !BIT_GLOBALS;
            slot.globals_shadow.clear();
            slot.globals_shadow.extend_from_slice(glob_bytes);
            uploaded += glob_size;
        } else if !slot.globals.is_persistent() && (mapped & BIT_GLOBALS) != 0 {
            slot.globals.buffer().unmap();
            mapped &= !BIT_GLOBALS;
        }

        #[cfg(any(test, all(unix, not(target_vendor = "apple"))))]
        let retired_gen = if rebind {
            slot.bind0 = None;
            let old_gen = slot.buffer_gen;
            slot.buffer_gen = next_direct_buffer_gen();
            Some(old_gen)
        } else {
            None
        };
        #[cfg(not(any(test, all(unix, not(target_vendor = "apple")))))]
        if rebind {
            slot.bind0 = None;
            slot.buffer_gen = next_direct_buffer_gen();
        }
        slot.mapped.store(mapped, Ordering::Release);
        let mut wrote = 0u8;
        let mut remap = 0u8;
        if need_inst {
            wrote |= BIT_INSTANCES;
            if !slot.instances.is_persistent() {
                remap |= BIT_INSTANCES;
            }
        }
        if need_stop {
            wrote |= BIT_STOPS;
            if !slot.stops.is_persistent() {
                remap |= BIT_STOPS;
            }
        }
        if need_glob {
            wrote |= BIT_GLOBALS;
            if !slot.globals.is_persistent() && glob_was_populated {
                remap |= BIT_GLOBALS;
            }
        }
        slot.written_mask = wrote | BIT_INSTANCES;
        slot.remap_mask = remap;
        DirectWriteOutcome {
            uploaded,
            #[cfg(any(test, all(unix, not(target_vendor = "apple"))))]
            retired_gen,
        }
    }

    pub fn active_bindings(
        &mut self,
        atlas_gen: u64,
        arena_gen: u64,
        build: impl FnOnce(&wgpu::Buffer, &wgpu::Buffer, &wgpu::Buffer) -> wgpu::BindGroup,
    ) -> (wgpu::Buffer, wgpu::Buffer, wgpu::Buffer, wgpu::BindGroup) {
        let slot = &mut self.slots[self.current];
        if slot.bind0.is_none()
            || slot.bound_atlas != atlas_gen
            || slot.bound_arena_gen != arena_gen
        {
            slot.bind0 = Some(build(
                slot.instances.buffer(),
                slot.stops.buffer(),
                slot.globals.buffer(),
            ));
            slot.bound_atlas = atlas_gen;
            slot.bound_arena_gen = arena_gen;
        }
        (
            slot.instances.buffer().clone(),
            slot.stops.buffer().clone(),
            slot.globals.buffer().clone(),
            slot.bind0.as_ref().expect("filled above").clone(),
        )
    }

    #[cfg(target_vendor = "apple")]
    pub fn active_raw_mtl(&self) -> Option<(&RawMtlBuf, &RawMtlBuf, &RawMtlBuf)> {
        let slot = &self.slots[self.current];
        Some((
            slot.globals.mtl.as_deref()?,
            slot.instances.mtl.as_deref()?,
            slot.stops.mtl.as_deref()?,
        ))
    }

    #[cfg(all(unix, not(target_vendor = "apple")))]
    pub const fn active_raw_vk(
        &self,
    ) -> Option<(ash::vk::Buffer, ash::vk::Buffer, ash::vk::Buffer, u64)> {
        let slot = &self.slots[self.current];
        match (
            slot.globals.raw_vk,
            slot.instances.raw_vk,
            slot.stops.raw_vk,
        ) {
            (Some(g), Some(i), Some(s)) => Some((g, i, s, slot.buffer_gen)),
            _ => None,
        }
    }

    pub fn invalidate_active_bind0(&mut self) {
        self.slots[self.current].bind0 = None;
    }

    pub fn invalidate_all_bind0(&mut self) {
        for slot in &mut self.slots {
            slot.bind0 = None;
        }
    }

    /// Marks the active slot submitted and registers completion tracking.
    /// For persistently mapped slots, registers one `queue.on_submitted_work_done`
    /// callback (zero `map_async`); otherwise re-maps the written buffers.
    pub fn submitted(
        &mut self,
        queue: &wgpu::Queue,
        submission: wgpu::SubmissionIndex,
        mut on_complete: Option<impl FnOnce() + Send + 'static>,
    ) -> bool {
        let slot = &mut self.slots[self.current];
        if slot.written_mask == 0 {
            return false;
        }
        let persistent = slot.instances.is_persistent()
            && slot.stops.is_persistent()
            && slot.globals.is_persistent();
        let remap = slot.remap_mask;
        slot.written_mask = 0;
        slot.remap_mask = 0;
        slot.submission = Some(submission);
        if persistent {
            slot.pending_map = BIT_INSTANCES;
            slot.mapped.store(0, Ordering::Release);
            let mapped = Arc::clone(&slot.mapped);
            let hook = on_complete.take();
            queue.on_submitted_work_done(move || {
                mapped.store(BIT_INSTANCES, Ordering::Release);
                if let Some(done) = hook {
                    done();
                }
            });
            self.current = (self.current + 1) % DIRECT_SLOTS;
            return true;
        }
        slot.pending_map = remap;
        let mut tracked = false;
        for (buf, bit) in [
            (slot.instances.buffer(), BIT_INSTANCES),
            (slot.stops.buffer(), BIT_STOPS),
            (slot.globals.buffer(), BIT_GLOBALS),
        ] {
            if (remap & bit) == 0 {
                continue;
            }
            let mapped = Arc::clone(&slot.mapped);
            let hook = if tracked { None } else { on_complete.take() };
            tracked = tracked || hook.is_some();
            buf.slice(..)
                .map_async(wgpu::MapMode::Write, move |result| {
                    mapped.fetch_or(
                        if result.is_ok() { bit } else { MAP_FAILED },
                        Ordering::Release,
                    );
                    if let Some(done) = hook {
                        done();
                    }
                });
        }
        self.current = (self.current + 1) % DIRECT_SLOTS;
        tracked
    }
}

/// Timestamp readback buffer: persistently CPU-mapped on Metal/Vulkan UMA
/// (zero `map_async`/`unmap`), falling back to `MAP_READ` on other backends.
pub(super) struct TimestampBuffer {
    #[cfg(not(target_arch = "wasm32"))]
    inner: PersistentBuffer,
    #[cfg(target_arch = "wasm32")]
    inner: wgpu::Buffer,
}

impl TimestampBuffer {
    pub fn new(device: &wgpu::Device, size: u64, direct_resolve: bool) -> Self {
        let fallback_usage = if direct_resolve {
            wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::MAP_READ
        } else {
            wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ
        };
        #[cfg(not(target_arch = "wasm32"))]
        let inner = {
            let hal_usage = if direct_resolve {
                wgpu::BufferUsages::QUERY_RESOLVE
            } else {
                wgpu::BufferUsages::COPY_DST
            };
            PersistentBuffer::new(
                device,
                "timestamp staging",
                size,
                hal_usage,
                fallback_usage,
                false,
                false,
            )
        };
        #[cfg(target_arch = "wasm32")]
        let inner = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("timestamp staging"),
            size,
            usage: fallback_usage,
            mapped_at_creation: false,
        });
        Self { inner }
    }

    #[cfg_attr(
        target_arch = "wasm32",
        expect(clippy::unused_self, reason = "native inspects self.inner")
    )]
    pub const fn is_persistent(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.inner.is_persistent()
        }
        #[cfg(target_arch = "wasm32")]
        {
            false
        }
    }

    pub const fn buffer(&self) -> &wgpu::Buffer {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.inner.buffer()
        }
        #[cfg(target_arch = "wasm32")]
        {
            &self.inner
        }
    }

    pub fn size(&self) -> u64 {
        self.buffer().size()
    }

    #[cfg_attr(
        target_arch = "wasm32",
        expect(
            clippy::unused_self,
            clippy::missing_const_for_fn,
            reason = "native constructs a slice from self.inner"
        )
    )]
    pub fn as_slice(&self, len: usize) -> Option<&[u8]> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.inner.as_slice(len)
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = len;
            None
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    fn test_device() -> Option<wgpu::Device> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::default(),
            compatible_surface: None,
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .ok()?;
        let mut features = wgpu::Features::empty();
        if adapter
            .features()
            .contains(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS)
        {
            features |= wgpu::Features::MAPPABLE_PRIMARY_BUFFERS;
        }
        let (device, _queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("upload direct gen test"),
                required_features: features,
                required_limits: wgpu::Limits::default(),
                ..Default::default()
            }))
            .ok()?;
        Some(device)
    }

    #[test]
    fn direct_slot_buffer_gen_is_monotonic_across_growth_and_recreation() {
        let Some(device) = test_device() else {
            return;
        };
        let mut ring1 = DirectUploads::new(&device, 256, 256, 256);
        let gen0 = ring1.active_buffer_gen();
        assert!(gen0 > 0);
        // Distinct ring instances (e.g. after `trim(Pressure::Critical)`) must
        // never reuse an earlier ring's buffer generation.
        let ring2 = DirectUploads::new(&device, 256, 256, 256);
        let gen_ring2 = ring2.active_buffer_gen();
        assert!(gen_ring2 > gen0);

        // Non-growing write preserves `buffer_gen` and reports no retirement.
        let out_same = ring1.write(
            &device,
            DirectInstanceWrite {
                size: 64,
                reserve_size: 64,
                prewritten: false,
            },
            0,
            |dst| dst.copy_at(0, &[0u8; 64]),
            |_| {},
        );
        assert_eq!(out_same.retired_gen, None);
        assert_eq!(ring1.active_buffer_gen(), gen0);

        // Re-acquiring the unsubmitted slot (persistent or mapped) and growing
        // `instances` past 256 B must retire `gen0` and advance `buffer_gen`.
        let _ = ring1.acquire(&device).expect("acquire");
        let gen_before_grow = ring1.active_buffer_gen();
        let out_grow = ring1.write(
            &device,
            DirectInstanceWrite {
                size: 1024,
                reserve_size: 1024,
                prewritten: false,
            },
            0,
            |dst| dst.copy_at(0, &[1u8; 1024]),
            |_| {},
        );
        assert_eq!(out_grow.retired_gen, Some(gen_before_grow));
        assert!(ring1.active_buffer_gen() > gen_before_grow);
        assert!(ring1.active_buffer_gen() > gen_ring2);
    }
}
