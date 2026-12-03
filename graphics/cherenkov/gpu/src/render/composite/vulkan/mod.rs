//! On-chip composition on Vulkan (issue #2191): what a device must have
//! enabled to keep a tile epoch's intermediates in tile memory, and the
//! ordering those capabilities guarantee.
//!
//! wgpu exposes neither framebuffer fetch nor input attachments
//! (gfx-rs/wgpu#10148), so the epoch itself is recorded natively through
//! `as_hal` on the engine's own device and queue. The capabilities that
//! record needs are not an `as_hal` decision: an extension and its
//! feature bits are chosen when `vkCreateDevice` runs, and nothing can
//! turn them on afterwards. This module is therefore read twice — once
//! by [`crate::render::create_vulkan_device`], which asks for them, and
//! once by the engine, which reads back what the device it was handed
//! actually enabled.
//!
//! Three capabilities matter, and they compose:
//!
//! - `VK_KHR_dynamic_rendering` (core in Vulkan 1.3, and a feature bit
//!   wgpu never enables because wgpu-hal records render pass objects):
//!   a native epoch is one `vkCmdBeginRendering` scope, so that the
//!   engine's attachments need no `VkFramebuffer` of their own;
//! - `VK_KHR_dynamic_rendering_local_read`: a colour attachment of the
//!   current rendering scope can be read as an input attachment, which
//!   is how a draw reads the destination or an earlier slot without a
//!   round trip to memory. Its per-draw index and location remapping
//!   (`vkCmdSetRenderingInputAttachmentIndices`,
//!   `vkCmdSetRenderingAttachmentLocations`) is what lets one shader
//!   entry point serve every (target, source) slot pair;
//! - `VK_EXT_rasterization_order_attachment_access`, colour aspect: two
//!   fragments covering one pixel are ordered against each other, so a
//!   draw reads exactly what the epoch's earlier draws wrote — the
//!   guarantee Apple's `raster_order_group(0)` gives. Without it, reads
//!   are ordered only between draws separated by a barrier.
//!
//! `VK_EXT_shader_tile_image` is the floor's second per-pixel mechanism.
//! It is not requested here: it reads attachments through a different
//! shader interface (`OpColorAttachmentReadEXT` rather than an input
//! attachment), so it needs its own SPIR-V, and every device of the
//! floor that has it — Mali-G715, Adreno 830/840 — also has
//! rasterization-order attachment access. A device that had only tile
//! image would get [`Access::None`] and compose portably.
//!
//! Access alone does not make a device eligible. An epoch's slots exist
//! to keep intermediates out of device memory (#2192), so they are
//! backed by lazily allocated memory, which a tile GPU leaves
//! uncommitted while the slot stays on chip. A device with per-pixel
//! access and no lazily allocated memory type — a software rasterizer
//! such as llvmpipe — has no tile memory for an epoch to stay in:
//! backing its slots with ordinary device memory would add an
//! allocation per slot on top of the targets the portable path already
//! holds, for no traffic saved. [`eligibility`] decides from both, once,
//! when the engine is created, and such a device composes portably.

pub mod exec;
pub mod mirror;

use std::ffi::CStr;

use ash::vk;

pub use mirror::{Mirror, SLOTS};

/// What a Vulkan device's *enabled* capabilities let a tile epoch do.
///
/// This is read off the device, never off the adapter: an adapter that
/// supports an extension says nothing about a device that was opened
/// without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// No colour attachment of a rendering scope can be read back, so
    /// no epoch can form and every logical image is materialized.
    None,
    /// A draw can read a slot an *earlier draw* wrote, as an input
    /// attachment, when an explicit by-region barrier separates them.
    /// Two fragments of one draw covering one pixel are unordered.
    PerDraw,
    /// A draw reads exactly what the epoch's earlier fragments wrote to
    /// the same pixel, with no barrier at all.
    PerPixel,
}

/// The extensions a rendering scope's local reads need, in the order
/// they build on each other.
///
/// `VK_KHR_dynamic_rendering` is listed even on a Vulkan 1.3 device
/// where it is core: a promoted extension is accepted in
/// `ppEnabledExtensionNames` only when the physical device still
/// reports it, so [`Request::extensions`] filters this list against the
/// device's own and the promoted case simply drops out of it. The
/// `dynamicRendering` feature bit is enabled either way.
const BASE_NAMES: [&CStr; 2] = [
    ash::khr::dynamic_rendering::NAME,
    ash::khr::dynamic_rendering_local_read::NAME,
];

/// The two names ordered attachment access is published under, newest
/// first.
///
/// `VK_EXT_rasterization_order_attachment_access` is the promotion of
/// `VK_ARM_rasterization_order_attachment_access`, sharing its feature
/// struct and structure type verbatim, and a Mali driver may still
/// publish only the ARM name. Both are the same capability; which name
/// the device answers to is not a capability difference, so the
/// supported one is the one asked for.
const ORDERED_NAMES: [&CStr; 2] = [
    vk::EXT_RASTERIZATION_ORDER_ATTACHMENT_ACCESS_NAME,
    vk::ARM_RASTERIZATION_ORDER_ATTACHMENT_ACCESS_NAME,
];

/// Whichever name of [`ORDERED_NAMES`] `supported` admits.
fn ordered_name(supported: impl Fn(&CStr) -> bool) -> Option<&'static CStr> {
    ORDERED_NAMES.into_iter().find(|&name| supported(name))
}

/// The access `enabled` — a device's enabled extension list — allows.
///
/// A device that enabled one of these extensions was opened through
/// [`crate::render::create_vulkan_device`], the only place in the engine
/// or its hosts that asks for one, and which enables each extension's
/// feature bits with it. Extension presence is therefore feature
/// presence; nothing else can report this, because Vulkan offers no way
/// to ask a device which features it enabled.
pub fn access(enabled: &[&'static CStr]) -> Access {
    let has = |name: &CStr| enabled.contains(&name);
    if !has(ash::khr::dynamic_rendering_local_read::NAME) {
        return Access::None;
    }
    if ordered_name(has).is_some() {
        Access::PerPixel
    } else {
        Access::PerDraw
    }
}

/// The access `device` was opened with, or [`Access::None`] when it is
/// not a Vulkan device at all.
pub fn device_access(device: &wgpu::Device) -> Access {
    // SAFETY: `device` is borrowed for this scope and only its enabled
    // extension list is read; `as_hal` reports `None` off-Vulkan.
    let Some(hal) = (unsafe { device.as_hal::<wgpu::hal::vulkan::Api>() }) else {
        return Access::None;
    };
    access(hal.enabled_device_extensions())
}

/// Why a device cannot run a tile epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Declined {
    /// The device was opened without `VK_KHR_dynamic_rendering_local_read`.
    Access(Access),
    /// The device has local-read access but no lazily allocated memory
    /// type, so an epoch's slots would have no tile memory to stay in.
    TransientMemory,
}

/// A device that can run a tile epoch: it was opened with local-read
/// attachment access (`Access::PerPixel` or `Access::PerDraw`), and its
/// memory has a lazily allocated type for the epoch's slots.
///
/// Only [`eligibility`] makes one, and [`Mirror::new`] takes it, so no
/// executor is built for a device that cannot run it.
#[derive(Clone, Copy, Debug)]
pub struct Eligible {
    /// Which ordering guarantee the device provides (`PerPixel` or `PerDraw`).
    access: Access,
    /// Bit `i` is set when memory type `i` is admitted for the epoch's
    /// slots — the same encoding as an image's `memoryTypeBits`.
    lazy_types: u32,
    /// True when `lazy_types` carries `LAZILY_ALLOCATED` memory (always true
    /// outside validation-layer tests on non-tile GPUs).
    is_lazy: bool,
}

impl Eligible {
    /// The attachment-access tier this device executes under.
    #[must_use]
    pub const fn access(self) -> Access {
        self.access
    }

    /// The planner ordering tier corresponding to [`Self::access`].
    #[must_use]
    pub const fn ordering(self) -> super::plan::Ordering {
        match self.access {
            Access::PerPixel => super::plan::Ordering::PerPixel,
            Access::PerDraw => super::plan::Ordering::LocalReadByRegion,
            Access::None => unreachable!(),
        }
    }

    /// Whether the transient slot memory is lazily allocated and supports
    /// `vkGetDeviceMemoryCommitment`.
    #[must_use]
    pub const fn is_lazy(self) -> bool {
        self.is_lazy
    }

    /// The first admitted memory type among `bits`, an image's
    /// `memoryTypeBits`.
    #[must_use]
    pub const fn lazy_memory_type(self, bits: u32) -> Option<u32> {
        match self.lazy_types & bits {
            0 => None,
            admitted => Some(admitted.trailing_zeros()),
        }
    }
}

/// Test-only override for exercising the `LocalReadByRegion` executor under
/// Vulkan validation layers on non-tile or `PerPixel` devices.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestOverride {
    /// Force `LocalReadByRegion` (`Access::PerDraw`) on a device that has
    /// `VK_KHR_dynamic_rendering_local_read`, optionally falling back to
    /// `DEVICE_LOCAL` slot memory when `LAZILY_ALLOCATED` is absent (llvmpipe / desktop GPUs).
    LocalReadByRegion { allow_non_lazy: bool },
    /// Force the portable path (decline tile execution).
    Portable,
}

/// Whether a device opened with `access`, whose physical device reports
/// `memory`, can run a tile epoch.
///
/// # Errors
/// [`Declined`] names the capability the device lacks, access first.
pub fn eligibility(
    access: Access,
    memory: &vk::PhysicalDeviceMemoryProperties,
) -> Result<Eligible, Declined> {
    if access == Access::None {
        return Err(Declined::Access(access));
    }
    let count = usize::try_from(memory.memory_type_count).expect("memory type count fits usize");
    let lazy_types = memory.memory_types[..count]
        .iter()
        .enumerate()
        .filter(|(_, ty)| {
            ty.property_flags
                .contains(vk::MemoryPropertyFlags::LAZILY_ALLOCATED)
        })
        .fold(0, |mask, (index, _)| mask | (1 << index));
    if lazy_types == 0 {
        return Err(Declined::TransientMemory);
    }
    Ok(Eligible {
        access,
        lazy_types,
        is_lazy: true,
    })
}

/// [`eligibility`] for the engine's own `device`, opened on `adapter`;
/// a device that is not Vulkan declines with [`Access::None`].
///
/// # Errors
/// [`Declined`] names the capability the device lacks.
pub fn device_eligibility(
    device: &wgpu::Device,
    adapter: &wgpu::Adapter,
) -> Result<Eligible, Declined> {
    let access = device_access(device);
    // SAFETY: `as_hal` borrows the adapter for this scope and reports
    // `None` off-Vulkan.
    let Some(hal) = (unsafe { adapter.as_hal::<wgpu::hal::vulkan::Api>() }) else {
        return Err(Declined::Access(Access::None));
    };
    // SAFETY: the physical device belongs to the live instance `hal`
    // shares; the query writes only its own return value.
    let memory = unsafe {
        hal.shared_instance()
            .raw_instance()
            .get_physical_device_memory_properties(hal.raw_physical_device())
    };
    eligibility(access, &memory)
}

#[cfg(test)]
pub fn device_eligibility_with_override(
    device: &wgpu::Device,
    adapter: &wgpu::Adapter,
    override_mode: Option<TestOverride>,
) -> Result<Eligible, Declined> {
    let Some(mode) = override_mode else {
        return device_eligibility(device, adapter);
    };
    match mode {
        TestOverride::Portable => Err(Declined::Access(Access::None)),
        TestOverride::LocalReadByRegion { allow_non_lazy } => {
            let actual = device_access(device);
            if actual == Access::None {
                return Err(Declined::Access(Access::None));
            }
            // SAFETY: `as_hal` borrows the adapter for this scope and reports
            // `None` off-Vulkan.
            let Some(hal) = (unsafe { adapter.as_hal::<wgpu::hal::vulkan::Api>() }) else {
                return Err(Declined::Access(Access::None));
            };
            // SAFETY: the physical device belongs to the live instance `hal`
            // shares; the query writes only its own return value.
            let memory = unsafe {
                hal.shared_instance()
                    .raw_instance()
                    .get_physical_device_memory_properties(hal.raw_physical_device())
            };
            match eligibility(Access::PerDraw, &memory) {
                Ok(eligible) => Ok(eligible),
                Err(Declined::TransientMemory) if allow_non_lazy => {
                    let count = usize::try_from(memory.memory_type_count)
                        .expect("memory type count fits usize");
                    let device_local = memory.memory_types[..count]
                        .iter()
                        .enumerate()
                        .filter(|(_, ty)| {
                            ty.property_flags
                                .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
                        })
                        .fold(0, |mask, (index, _)| mask | (1 << index));
                    if device_local == 0 {
                        return Err(Declined::TransientMemory);
                    }
                    Ok(Eligible {
                        access: Access::PerDraw,
                        lazy_types: device_local,
                        is_lazy: false,
                    })
                }
                Err(other) => Err(other),
            }
        }
    }
}

/// The feature bits that go with [`device_extensions`], as one `p_next`
/// chain to splice into a `VkDeviceCreateInfo`.
///
/// Each struct is boxed so its address stays valid while the chain is
/// linked and `vkCreateDevice` reads it; a `Request` therefore has to
/// outlive the call it is spliced into.
pub struct Request {
    dynamic_rendering: Box<vk::PhysicalDeviceDynamicRenderingFeatures<'static>>,
    local_read: Box<vk::PhysicalDeviceDynamicRenderingLocalReadFeaturesKHR<'static>>,
    rasterization_order:
        Box<vk::PhysicalDeviceRasterizationOrderAttachmentAccessFeaturesEXT<'static>>,
    synchronization2: Box<vk::PhysicalDeviceSynchronization2Features<'static>>,
    access: Access,
    sync2: bool,
}

impl Request {
    /// What `physical` can actually give, queried through
    /// `vkGetPhysicalDeviceFeatures2`: an extension in the device's list
    /// still leaves its features optional, and
    /// `rasterizationOrderColorAttachmentAccess` is the one of the three
    /// that a device may report without.
    ///
    /// # Safety
    /// `instance` must own `physical`, and both must outlive this call.
    pub unsafe fn probe(
        instance: &ash::Instance,
        physical: vk::PhysicalDevice,
        supported: impl Fn(&CStr) -> bool,
    ) -> Self {
        // SAFETY: the caller's contract — `physical` belongs to `instance`.
        let api_version = unsafe { instance.get_physical_device_properties(physical) }.api_version;
        let mut dynamic_rendering = Box::new(vk::PhysicalDeviceDynamicRenderingFeatures::default());
        let mut local_read =
            Box::new(vk::PhysicalDeviceDynamicRenderingLocalReadFeaturesKHR::default());
        let mut rasterization_order =
            Box::new(vk::PhysicalDeviceRasterizationOrderAttachmentAccessFeaturesEXT::default());
        let mut synchronization2 = Box::new(vk::PhysicalDeviceSynchronization2Features::default());
        let mut features = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut *dynamic_rendering)
            .push_next(&mut *local_read)
            .push_next(&mut *rasterization_order)
            .push_next(&mut *synchronization2);
        // SAFETY: the caller's contract — `physical` belongs to
        // `instance`, and every struct in the chain lives in this scope.
        unsafe { instance.get_physical_device_features2(physical, &mut features) };
        // A promoted extension need not appear in the device's list; the
        // feature bit is what the 1.3 device answers on.
        let rendering = dynamic_rendering.dynamic_rendering == vk::TRUE;
        let read = rendering
            && local_read.dynamic_rendering_local_read == vk::TRUE
            && supported(ash::khr::dynamic_rendering_local_read::NAME);
        let ordered = read
            && rasterization_order.rasterization_order_color_attachment_access == vk::TRUE
            && ordered_name(&supported).is_some();
        let access = if ordered {
            Access::PerPixel
        } else if read {
            Access::PerDraw
        } else {
            Access::None
        };
        let sync2 = access != Access::None
            && synchronization2.synchronization2 == vk::TRUE
            && (api_version >= vk::make_api_version(0, 1, 3, 0)
                || supported(ash::khr::synchronization2::NAME));
        // Only what this device will be opened with stays set: the
        // request is the chain handed to `vkCreateDevice`, and a feature
        // the engine does not get must not be asked for.
        *dynamic_rendering = vk::PhysicalDeviceDynamicRenderingFeatures::default()
            .dynamic_rendering(access != Access::None);
        *local_read = vk::PhysicalDeviceDynamicRenderingLocalReadFeaturesKHR::default()
            .dynamic_rendering_local_read(access != Access::None);
        *rasterization_order =
            vk::PhysicalDeviceRasterizationOrderAttachmentAccessFeaturesEXT::default()
                .rasterization_order_color_attachment_access(access == Access::PerPixel);
        *synchronization2 =
            vk::PhysicalDeviceSynchronization2Features::default().synchronization2(sync2);
        Self {
            dynamic_rendering,
            local_read,
            rasterization_order,
            synchronization2,
            access,
            sync2,
        }
    }

    /// The access a device opened with this request will report.
    pub const fn access(&self) -> Access {
        self.access
    }

    /// The extensions this request needs, as far as `supported` admits
    /// them: nothing at all when the device cannot compose on chip.
    pub fn extensions(&self, supported: impl Fn(&CStr) -> bool) -> Vec<&'static CStr> {
        if self.access == Access::None {
            return Vec::new();
        }
        let mut names: Vec<&'static CStr> = BASE_NAMES
            .into_iter()
            .filter(|&name| supported(name))
            .collect();
        if self.sync2 && supported(ash::khr::synchronization2::NAME) {
            names.push(ash::khr::synchronization2::NAME);
        }
        if self.access == Access::PerPixel {
            names.extend(ordered_name(&supported));
        }
        names
    }

    /// Links the request's structs into one chain whose tail is `tail` —
    /// the `p_next` the create info already carried — and answers the
    /// new head. `None` when the device composes portably and the chain
    /// is empty.
    ///
    /// Only the structs of extensions the device is actually opened with
    /// are linked: a feature struct of an extension that is not enabled
    /// is invalid usage, so a `PerDraw` device carries no
    /// rasterization-order struct at all rather than one asking for
    /// nothing.
    ///
    /// # Safety
    /// The returned pointer borrows `self`, which must outlive the
    /// `vkCreateDevice` call it is handed to, and `tail` must be either
    /// null or a `p_next` chain that outlives it too.
    pub unsafe fn chain(
        &mut self,
        tail: *const core::ffi::c_void,
    ) -> Option<*const core::ffi::c_void> {
        if self.access == Access::None {
            return None;
        }
        let mut head = tail.cast_mut();
        if self.access == Access::PerPixel {
            self.rasterization_order.p_next = head;
            head = core::ptr::from_mut(&mut *self.rasterization_order).cast();
        }
        if self.sync2 {
            self.synchronization2.p_next = head;
            head = core::ptr::from_mut(&mut *self.synchronization2).cast();
        }
        self.local_read.p_next = head;
        self.dynamic_rendering.p_next = core::ptr::from_mut(&mut *self.local_read).cast();
        Some(core::ptr::from_ref(&*self.dynamic_rendering).cast())
    }
}

#[cfg(test)]
mod tests {
    use ash::vk;

    use super::{Access, BASE_NAMES, Declined, ORDERED_NAMES, access, eligibility};

    /// Memory properties listing one type per entry of `types`.
    fn memory(types: &[vk::MemoryPropertyFlags]) -> vk::PhysicalDeviceMemoryProperties {
        let mut memory = vk::PhysicalDeviceMemoryProperties {
            memory_type_count: u32::try_from(types.len()).expect("test lists few types"),
            ..Default::default()
        };
        for (slot, &property_flags) in memory.memory_types.iter_mut().zip(types) {
            *slot = vk::MemoryType {
                property_flags,
                heap_index: 0,
            };
        }
        memory
    }

    const LAZY: vk::MemoryPropertyFlags = vk::MemoryPropertyFlags::from_raw(
        vk::MemoryPropertyFlags::DEVICE_LOCAL.as_raw()
            | vk::MemoryPropertyFlags::LAZILY_ALLOCATED.as_raw(),
    );

    #[test]
    fn per_pixel_access_with_lazy_memory_is_eligible() {
        let eligible = eligibility(
            Access::PerPixel,
            &memory(&[vk::MemoryPropertyFlags::DEVICE_LOCAL, LAZY]),
        )
        .expect("a tile GPU runs epochs");
        assert_eq!(eligible.lazy_memory_type(0b11), Some(1));
        assert_eq!(eligible.lazy_memory_type(0b01), None);
    }

    /// llvmpipe: per-pixel access, and every memory type committed
    /// up front (#2689).
    #[test]
    fn per_pixel_access_without_lazy_memory_declines() {
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        assert_eq!(
            eligibility(
                Access::PerPixel,
                &memory(&[vk::MemoryPropertyFlags::DEVICE_LOCAL | host]),
            )
            .err(),
            Some(Declined::TransientMemory)
        );
    }

    #[test]
    fn per_draw_access_with_lazy_memory_is_eligible_for_by_region_ordering() {
        let eligible = eligibility(
            Access::PerDraw,
            &memory(&[vk::MemoryPropertyFlags::DEVICE_LOCAL, LAZY]),
        )
        .expect("a local-read-only tile GPU runs by-region epochs");
        assert_eq!(eligible.access(), Access::PerDraw);
        assert_eq!(
            eligible.ordering(),
            crate::render::composite::plan::Ordering::LocalReadByRegion
        );
        assert_eq!(eligible.lazy_memory_type(0b11), Some(1));
    }

    #[test]
    fn per_draw_access_without_lazy_memory_declines() {
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        assert_eq!(
            eligibility(
                Access::PerDraw,
                &memory(&[vk::MemoryPropertyFlags::DEVICE_LOCAL | host]),
            )
            .err(),
            Some(Declined::TransientMemory)
        );
    }

    #[test]
    fn no_access_declines_before_memory_is_read() {
        assert_eq!(
            eligibility(Access::None, &memory(&[LAZY])).err(),
            Some(Declined::Access(Access::None))
        );
    }

    #[test]
    fn local_read_alone_orders_only_between_draws() {
        assert_eq!(access(&BASE_NAMES), Access::PerDraw);
    }

    #[test]
    fn ordered_access_without_local_read_reads_nothing() {
        assert_eq!(access(&ORDERED_NAMES), Access::None);
        assert_eq!(access(&[]), Access::None);
    }

    #[test]
    fn either_ordered_name_orders_per_pixel() {
        for ordered in ORDERED_NAMES {
            let enabled = [BASE_NAMES[0], BASE_NAMES[1], ordered];
            assert_eq!(access(&enabled), Access::PerPixel);
        }
    }

    /// End-to-end Vulkan verification of `Ordering::LocalReadByRegion` (#2570):
    /// exercises isolated overlapping layers, nested groups, disjoint and
    /// overlapping slot-reuse generations, non-Normal blend modes reading the
    /// destination slot as an input attachment, and partial-repaint updates,
    /// checking pixel parity against the portable path and confirming epochs
    /// and by-region barriers form cleanly (also validated under
    /// `VK_LAYER_KHRONOS_validation`).
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end Vulkan parity test across multiple layer and blend hazards"
    )]
    fn local_read_by_region_matches_portable_across_hazards_and_partial_repaint() {
        use cherenkov::kurbo::Rect;
        use cherenkov::{
            BlendMode, Draw, Engine, FrameTime, Offscreen, OffscreenFormat, WorkingColor,
        };

        use super::TestOverride;
        use crate::{Gpu, GpuConfig, ScratchFormat, composition};

        let render_scene = |override_mode: Option<TestOverride>, with_diag: bool| {
            let sink = with_diag.then(composition::Sink::new);
            let config = GpuConfig {
                // Keep float storage on the portable reference so the
                // comparison isolates on-chip by-region execution from
                // compact 8-bit sRGB scratch quantization.
                scratch_format: ScratchFormat::LinearF16,
                vulkan_tile_override: override_mode,
                composition_diag: sink.clone(),
                ..GpuConfig::default()
            };
            let engine = Engine::<Gpu>::new(config).expect("engine");
            let surface = engine
                .surface(
                    Offscreen::new((128, 128), OffscreenFormat::LinearF16),
                    || {},
                )
                .expect("offscreen surface");
            surface.clear_color(WorkingColor::new([0.2, 0.25, 0.3, 1.0]));

            // 1. Overlapping sibling isolated layers (triggers slot-reuse clear + WAR + RAW).
            let sib_a = surface.layer();
            let sib_b = surface.layer();
            // 2. Disjoint sibling isolated layer on the right half.
            let sib_c = surface.layer();
            // 3. Nested isolated group (depth 2 -> 3 attachment slots).
            let outer = surface.layer();
            let inner = surface.layer();
            // 4. Non-Normal blend modes reading slot 0 as backdrop input attachment.
            let multiply = surface.layer();
            let plus_lighter = surface.layer();

            surface.update(|tx| {
                tx[&sib_a].opacity(0.6f32);
                tx[&sib_b].opacity(0.5f32);
                tx[&sib_c].opacity(0.7f32);
                tx[&outer].opacity(0.8f32);
                tx[&inner].opacity(0.5f32);
                tx[&multiply].blend(BlendMode::Multiply);
                tx[&plus_lighter].blend(BlendMode::PlusLighter);
                tx[&outer].push(&inner);
                tx[surface.root()].push(&sib_a);
                tx[surface.root()].push(&sib_b);
                tx[surface.root()].push(&sib_c);
                tx[surface.root()].push(&outer);
                tx[surface.root()].push(&multiply);
                tx[surface.root()].push(&plus_lighter);
            });
            surface.update(|tx| {
                tx[&sib_a].content(surface.record(|c| {
                    c.fill(
                        Rect::new(4.0, 4.0, 48.0, 48.0),
                        WorkingColor::new([0.9, 0.2, 0.1, 1.0]),
                    );
                    c.fill(
                        Rect::new(20.0, 20.0, 56.0, 56.0),
                        WorkingColor::new([0.1, 0.3, 0.9, 1.0]),
                    );
                }));
                tx[&sib_b].content(surface.record(|c| {
                    c.fill(
                        Rect::new(16.0, 16.0, 60.0, 60.0),
                        WorkingColor::new([0.2, 0.8, 0.3, 1.0]),
                    );
                    c.fill(
                        Rect::new(28.0, 10.0, 52.0, 54.0),
                        WorkingColor::new([0.8, 0.7, 0.1, 1.0]),
                    );
                }));
                tx[&sib_c].content(surface.record(|c| {
                    c.fill(
                        Rect::new(72.0, 8.0, 118.0, 54.0),
                        WorkingColor::new([0.7, 0.2, 0.8, 1.0]),
                    );
                    c.fill(
                        Rect::new(84.0, 20.0, 122.0, 60.0),
                        WorkingColor::new([0.2, 0.8, 0.9, 1.0]),
                    );
                }));
                tx[&outer].content(surface.record(|c| {
                    c.fill(
                        Rect::new(8.0, 68.0, 64.0, 120.0),
                        WorkingColor::new([0.9, 0.5, 0.2, 1.0]),
                    );
                }));
                tx[&inner].content(surface.record(|c| {
                    c.fill(
                        Rect::new(16.0, 76.0, 48.0, 108.0),
                        WorkingColor::new([0.1, 0.6, 0.9, 1.0]),
                    );
                    c.fill(
                        Rect::new(28.0, 84.0, 56.0, 114.0),
                        WorkingColor::new([0.9, 0.1, 0.5, 1.0]),
                    );
                }));
                tx[&multiply].content(surface.record(|c| {
                    c.fill(
                        Rect::new(70.0, 70.0, 118.0, 118.0),
                        WorkingColor::new([0.8, 0.4, 0.6, 0.9]),
                    );
                }));
                tx[&plus_lighter].content(surface.record(|c| {
                    c.fill(
                        Rect::new(82.0, 82.0, 122.0, 122.0),
                        WorkingColor::new([0.3, 0.5, 0.2, 0.8]),
                    );
                }));
            });
            engine.render(FrameTime::now()).expect("first render");
            let frame1 = surface.readback().expect("frame1 readback");

            // Second frame: mutate only `sib_c` on the right half to test partial
            // repaint culling with pending by-region barriers.
            surface.update(|tx| {
                tx[&sib_c].content(surface.record(|c| {
                    c.fill(
                        Rect::new(76.0, 12.0, 120.0, 56.0),
                        WorkingColor::new([0.9, 0.9, 0.1, 1.0]),
                    );
                    c.fill(
                        Rect::new(88.0, 24.0, 124.0, 62.0),
                        WorkingColor::new([0.1, 0.9, 0.4, 1.0]),
                    );
                }));
            });
            engine
                .render(FrameTime::now())
                .expect("partial repaint render");
            let frame2 = surface.readback().expect("frame2 readback");
            let reports = sink.map_or_default(|s| s.take());
            (frame1, frame2, reports)
        };

        let (br1, br2, reports) = render_scene(
            Some(TestOverride::LocalReadByRegion {
                allow_non_lazy: true,
            }),
            true,
        );
        if reports.iter().all(|r| {
            r.epochs.is_empty()
                && r.materialized
                    .iter()
                    .any(|m| m.reason == composition::Materialization::DeviceAccess)
        }) {
            eprintln!(
                "skipping: Vulkan adapter does not expose VK_KHR_dynamic_rendering_local_read"
            );
            return;
        }
        assert!(
            reports
                .iter()
                .any(|r| !r.epochs.is_empty() && !r.on_chip.is_empty()),
            "LocalReadByRegion must form epochs and keep intermediates on chip: {reports:?}"
        );
        assert!(
            reports.iter().any(|r| r.traffic.barriers > 0),
            "LocalReadByRegion must record by-region barriers: {reports:?}"
        );

        let (ref1, ref2, _) = render_scene(Some(TestOverride::Portable), false);
        for (label, actual, expected) in [("frame1", &br1, &ref1), ("frame2", &br2, &ref2)] {
            assert_eq!(actual.pixels.len(), expected.pixels.len());
            for (idx, (a, e)) in actual.pixels.iter().zip(&expected.pixels).enumerate() {
                for ch in 0..4 {
                    assert!(
                        (a[ch] - e[ch]).abs() < 2e-3,
                        "{label} pixel ({}, {}) ch {ch}: by-region {:?} != portable {:?}",
                        idx % actual.width as usize,
                        idx / actual.width as usize,
                        a,
                        e
                    );
                }
            }
        }

        // On a PerPixel tile GPU (e.g. Mali-G715 on Pixel 9 Pro), by-region
        // execution must match PerPixel bit-for-bit.
        let (pp1, pp2, pp_reports) = render_scene(None, true);
        if pp_reports.iter().any(|r| !r.epochs.is_empty()) {
            assert_eq!(
                br1.pixels, pp1.pixels,
                "frame1 LocalReadByRegion must be bit-identical to PerPixel"
            );
            assert_eq!(
                br2.pixels, pp2.pixels,
                "frame2 LocalReadByRegion must be bit-identical to PerPixel"
            );
        }
    }
}
