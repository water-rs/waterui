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
use std::sync::atomic::{AtomicU8, Ordering};

use cherenkov::RenderError;

/// Staging buffers in the ring: the CPU uploads at most this many frames
/// ahead of the GPU's completed copies.
pub(super) const SLOTS: usize = 2;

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

/// Direct UMA primary-buffer ring (`MAPPABLE_PRIMARY_BUFFERS` on
/// `IntegratedGpu`): writes `instances`, `stops`, and `globals` straight into
/// mapped `STORAGE | MAP_WRITE` / `UNIFORM | MAP_WRITE` buffers, eliminating
/// per-frame staging copies, blit encoders, and transfer barriers.
#[cfg(not(target_arch = "wasm32"))]
const BIT_INSTANCES: u8 = 1 << 0;
#[cfg(not(target_arch = "wasm32"))]
const BIT_STOPS: u8 = 1 << 1;
#[cfg(not(target_arch = "wasm32"))]
const BIT_GLOBALS: u8 = 1 << 2;
#[cfg(not(target_arch = "wasm32"))]
const ALL_MAPPED: u8 = BIT_INSTANCES | BIT_STOPS | BIT_GLOBALS;
#[cfg(not(target_arch = "wasm32"))]
const MAP_FAILED: u8 = 1 << 7;

#[cfg(not(target_arch = "wasm32"))]
struct DirectSlot {
    instances: wgpu::Buffer,
    stops: wgpu::Buffer,
    globals: wgpu::Buffer,
    bind0: Option<wgpu::BindGroup>,
    bound_atlas: u64,
    bound_arena_gen: u64,
    mapped: Arc<AtomicU8>,
    written: bool,
    submission: Option<wgpu::SubmissionIndex>,
}

#[cfg(not(target_arch = "wasm32"))]
impl DirectSlot {
    fn make_storage(device: &wgpu::Device, label: &'static str, size: u64) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::MAP_WRITE,
            mapped_at_creation: true,
        })
    }

    fn make_uniform(device: &wgpu::Device, label: &'static str, size: u64) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::MAP_WRITE,
            mapped_at_creation: true,
        })
    }

    fn new(device: &wgpu::Device, inst_size: u64, stop_size: u64, glob_size: u64) -> Self {
        Self {
            instances: Self::make_storage(device, "instances (direct)", inst_size),
            stops: Self::make_storage(device, "stops (direct)", stop_size),
            globals: Self::make_uniform(device, "globals (direct)", glob_size),
            bind0: None,
            bound_atlas: u64::MAX,
            bound_arena_gen: u64::MAX,
            mapped: Arc::new(AtomicU8::new(ALL_MAPPED)),
            written: false,
            submission: None,
        }
    }
}

/// 2-slot ring of directly mappable primary frame buffers on UMA adapters.
#[cfg(not(target_arch = "wasm32"))]
pub(super) struct DirectUploads {
    slots: [DirectSlot; SLOTS],
    current: usize,
}

#[cfg(not(target_arch = "wasm32"))]
fn grow_direct_buffer(
    device: &wgpu::Device,
    label: &'static str,
    direct_label: &'static str,
    buffer: &mut wgpu::Buffer,
    needed: u64,
    make: impl FnOnce(&wgpu::Device, &'static str, u64) -> wgpu::Buffer,
) -> bool {
    let old = buffer.size();
    if needed <= old {
        return false;
    }
    let next = needed.next_power_of_two();
    *buffer = make(device, direct_label, next);
    super::diag::grow(
        device,
        label,
        super::diag::Class::Buffer,
        old,
        next,
        0,
        false,
    );
    true
}

#[cfg(not(target_arch = "wasm32"))]
impl DirectUploads {
    pub fn new(device: &wgpu::Device, inst_size: u64, stop_size: u64, glob_size: u64) -> Self {
        Self {
            slots: std::array::from_fn(|_| {
                DirectSlot::new(device, inst_size, stop_size, glob_size)
            }),
            current: 0,
        }
    }

    pub fn initial_buffers(&self) -> (wgpu::Buffer, wgpu::Buffer, wgpu::Buffer) {
        let s = &self.slots[0];
        (s.instances.clone(), s.stops.clone(), s.globals.clone())
    }

    pub fn gpu_bytes(&self) -> u64 {
        self.slots
            .iter()
            .map(|s| s.instances.size() + s.stops.size() + s.globals.size())
            .sum()
    }

    pub const fn has_written(&self) -> bool {
        self.slots[self.current].written
    }

    pub fn acquire(&mut self, device: &wgpu::Device) -> Result<Acquire, RenderError> {
        let slot = &mut self.slots[self.current];
        if slot.written {
            // A previous frame wrote/unmapped without submitting: replace slot buffers
            // at current capacities so `ensure_capacities` handles any growth uniformly.
            *slot = DirectSlot::new(
                device,
                slot.instances.size(),
                slot.stops.size(),
                slot.globals.size(),
            );
            return Ok(Acquire::Ready);
        }
        let m = slot.mapped.load(Ordering::Acquire);
        if (m & MAP_FAILED) != 0 {
            return Err(RenderError::Render("direct upload: the map failed".into()));
        }
        if (m & ALL_MAPPED) != ALL_MAPPED {
            let _ = device.poll(wgpu::PollType::Poll);
            let m = slot.mapped.load(Ordering::Acquire);
            if (m & MAP_FAILED) != 0 {
                return Err(RenderError::Render("direct upload: the map failed".into()));
            }
            if (m & ALL_MAPPED) != ALL_MAPPED {
                let submission = slot
                    .submission
                    .clone()
                    .expect("a pending direct upload slot was submitted");
                return Ok(Acquire::Wait(submission));
            }
        }
        Ok(Acquire::Ready)
    }

    pub fn check_mapped(&self) -> Result<(), RenderError> {
        let m = self.slots[self.current].mapped.load(Ordering::Acquire);
        if (m & MAP_FAILED) != 0 {
            return Err(RenderError::Render("direct upload: the map failed".into()));
        }
        if (m & ALL_MAPPED) != ALL_MAPPED {
            return Err(RenderError::Render(
                "direct upload: the map callback did not run after the wait".into(),
            ));
        }
        Ok(())
    }

    pub fn ensure_capacities(
        &mut self,
        device: &wgpu::Device,
        inst_needed: u64,
        stop_needed: u64,
        glob_needed: u64,
    ) {
        let slot = &mut self.slots[self.current];
        let grew_inst = grow_direct_buffer(
            device,
            "instances",
            "instances (direct)",
            &mut slot.instances,
            inst_needed,
            DirectSlot::make_storage,
        );
        let grew_stop = grow_direct_buffer(
            device,
            "stops",
            "stops (direct)",
            &mut slot.stops,
            stop_needed,
            DirectSlot::make_storage,
        );
        let grew_glob = grow_direct_buffer(
            device,
            "globals",
            "globals (direct)",
            &mut slot.globals,
            glob_needed,
            DirectSlot::make_uniform,
        );
        if grew_inst || grew_stop || grew_glob {
            slot.bind0 = None;
        }
    }

    pub fn write(
        &mut self,
        inst_size: u64,
        stop_size: u64,
        glob_size: u64,
        fill_inst: impl FnOnce(&mut wgpu::BufferViewMut),
        fill_stop: impl FnOnce(&mut wgpu::BufferViewMut),
        fill_glob: impl FnOnce(&mut wgpu::BufferViewMut),
    ) {
        let slot = &mut self.slots[self.current];
        if inst_size > 0 {
            let mut view = slot
                .instances
                .slice(..inst_size)
                .get_mapped_range_mut()
                .expect("direct instances buffer mapped");
            fill_inst(&mut view);
        }
        slot.instances.unmap();
        if stop_size > 0 {
            let mut view = slot
                .stops
                .slice(..stop_size)
                .get_mapped_range_mut()
                .expect("direct stops buffer mapped");
            fill_stop(&mut view);
        }
        slot.stops.unmap();
        if glob_size > 0 {
            let mut view = slot
                .globals
                .slice(..glob_size)
                .get_mapped_range_mut()
                .expect("direct globals buffer mapped");
            fill_glob(&mut view);
        }
        slot.globals.unmap();
        slot.mapped.store(0, Ordering::Release);
        slot.written = true;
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
            slot.bind0 = Some(build(&slot.instances, &slot.stops, &slot.globals));
            slot.bound_atlas = atlas_gen;
            slot.bound_arena_gen = arena_gen;
        }
        (
            slot.instances.clone(),
            slot.stops.clone(),
            slot.globals.clone(),
            slot.bind0.as_ref().expect("filled above").clone(),
        )
    }

    pub fn invalidate_active_bind0(&mut self) {
        self.slots[self.current].bind0 = None;
    }

    pub fn submitted(&mut self, submission: wgpu::SubmissionIndex) {
        let slot = &mut self.slots[self.current];
        if !slot.written {
            return;
        }
        slot.written = false;
        slot.submission = Some(submission);
        slot.mapped.store(0, Ordering::Release);
        for (buf, bit) in [
            (&slot.instances, BIT_INSTANCES),
            (&slot.stops, BIT_STOPS),
            (&slot.globals, BIT_GLOBALS),
        ] {
            let mapped = Arc::clone(&slot.mapped);
            buf.slice(..)
                .map_async(wgpu::MapMode::Write, move |result| {
                    mapped.fetch_or(
                        if result.is_ok() { bit } else { MAP_FAILED },
                        Ordering::Release,
                    );
                });
        }
        self.current = (self.current + 1) % SLOTS;
    }
}
