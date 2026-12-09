//! Direct Vulkan 1.3 dynamic-rendering single-pass encoder for steady-state
//! rect/glyph/convex frames.
//!
//! Records directly into `wgpu::CommandEncoder::as_hal_mut` (`vk::CommandBuffer`)
//! with cached descriptor sets and `vk::QueryPool` timestamps while submitting
//! through `wgpu::Queue::submit`, bypassing wgpu-core's per-frame `RenderPass`
//! validation and 11-resource `UsageScope`/`Tracker` overhead on mobile CPUs.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::ffi::CStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use ash::vk;
use cherenkov::{FrameId, FrameTiming, PassTiming, SurfaceId};
use rustc_hash::FxHashMap;

use super::bindings::{ENGINE_GROUP0, ENGINE_GROUP1, GLYPH_FAST_GROUP0, Kind, vulkan_slot};
use super::glyph::InlineAtlasCopy;
use super::{FastCoverageDraw, FastCoveragePhase, FastDraw, FastVariant, shaders};

const FAST_TS_SLOTS: u32 = 64;
const MAX_CACHED_SETS: usize = 32;
const MAX_CACHED_FRAMEBUFFERS: usize = 32;

type CoverageFbKey = (u64, u64, u32, u32, usize);

struct PendingTiming {
    frame: FrameId,
    submission: wgpu::SubmissionIndex,
    slot: u32,
    width: u32,
    height: u32,
    format: &'static str,
    complete: Arc<AtomicU8>,
}

type SetKey = (u64, u64, u64, u64, u64, u64, u64, u64);
type GlyphSetKey = (u64, u64, u64, u64);

pub(super) struct VulkanFastPass {
    device: ash::Device,
    /// Lazily created `engine0` SPIR-V module (`None` until first non-glyph fast pass).
    module: Option<vk::ShaderModule>,
    /// Shared raw Vulkan pipeline cache for all fast-pass pipelines, created lazily on first build.
    pipeline_cache: Option<vk::PipelineCache>,
    set_layouts: [vk::DescriptorSetLayout; 2],
    layout: vk::PipelineLayout,
    sampler: vk::Sampler,
    /// `[rect_only][format_i]` for `vs_main` + `fs_simple[_rect]`.
    simple: [[Option<vk::Pipeline>; 4]; 2],
    /// `[rect_only][format_i]` for `vs_painter_analytic` + `fs_partial_analytic[_rect]`.
    analytic: [[Option<vk::Pipeline>; 4]; 2],
    /// `[format_i]` for `engine0` `vs_main` + `fs_main` with `Replace` blend (`inline_clear`).
    simple_replace: [Option<vk::Pipeline>; 4],
    /// Lazily created `engine1` (`Shadow`) SPIR-V module and pipelines.
    shadow_module: Option<vk::ShaderModule>,
    shadow_pipes: [Option<vk::Pipeline>; 4],
    /// Lazily created `engine12` (`Gradient`) SPIR-V module and pipelines.
    gradient_module: Option<vk::ShaderModule>,
    gradient_pipes: [Option<vk::Pipeline>; 4],
    /// `[format_i][clear]` render passes for depth-tested coverage-order frames
    /// (`0 = LOAD`, `1 = CLEAR`; depth is always `CLEAR` / `DONT_CARE`).
    coverage_render_passes: [[Option<vk::RenderPass>; 2]; 4],
    /// `[phase][format_i]` depth-tested coverage-order pipelines (`Opaque`,
    /// `Partial`, `PartialAnalytic`, `PartialShadow`).
    coverage_pipes: [[Option<vk::Pipeline>; 4]; 4],
    coverage_fbs: FxHashMap<CoverageFbKey, vk::Framebuffer>,
    retired_fbs: Vec<vk::Framebuffer>,
    desc_pool: vk::DescriptorPool,
    recent_sets: [Option<(SetKey, [vk::DescriptorSet; 2])>; 2],
    cached_sets: FxHashMap<SetKey, [vk::DescriptorSet; 2]>,
    glyph_module: Option<vk::ShaderModule>,
    glyph_set_layout: Option<vk::DescriptorSetLayout>,
    glyph_layout: Option<vk::PipelineLayout>,
    glyph_pipes: [Option<vk::Pipeline>; 4],
    glyph_desc_pool: Option<vk::DescriptorPool>,
    glyph_init_failed: bool,
    glyph_recent_sets: [Option<(GlyphSetKey, vk::DescriptorSet)>; 2],
    glyph_cached_sets: FxHashMap<GlyphSetKey, vk::DescriptorSet>,
    cached_target: Option<(SurfaceId, vk::ImageView)>,
    cached_depth: Option<(SurfaceId, vk::ImageView)>,
    cached_dummy: Option<vk::ImageView>,
    cached_decode: Option<vk::Buffer>,
    cached_atlas: Option<(u64, vk::ImageView)>,
    cached_atlas_img: Option<(u64, vk::Image)>,
    cached_arena: Option<(u64, vk::Buffer)>,
    query_pool: Option<vk::QueryPool>,
    pool_reset: [bool; 2],
    next_slot: u32,
    pending: VecDeque<PendingTiming>,
    owner: wgpu::Device,
}

const fn vk_format(format: wgpu::TextureFormat) -> Option<vk::Format> {
    match format {
        wgpu::TextureFormat::Rgba16Float => Some(vk::Format::R16G16B16A16_SFLOAT),
        wgpu::TextureFormat::Rgba8Unorm => Some(vk::Format::R8G8B8A8_UNORM),
        wgpu::TextureFormat::Rgba8UnormSrgb => Some(vk::Format::R8G8B8A8_SRGB),
        _ => None,
    }
}

const fn descriptor_type(kind: Kind, dynamic: bool) -> vk::DescriptorType {
    match (kind, dynamic) {
        (Kind::Uniform, true) => vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC,
        (Kind::Uniform, false) => vk::DescriptorType::UNIFORM_BUFFER,
        (Kind::StorageRead | Kind::Storage, _) => vk::DescriptorType::STORAGE_BUFFER,
        (Kind::Texture { .. } | Kind::TextureUint, _) => vk::DescriptorType::SAMPLED_IMAGE,
        (Kind::Sampler, _) => vk::DescriptorType::SAMPLER,
    }
}

fn stage_flags(stages: u8) -> vk::ShaderStageFlags {
    let mut flags = vk::ShaderStageFlags::empty();
    if (stages & super::bindings::VERTEX) != 0 {
        flags |= vk::ShaderStageFlags::VERTEX;
    }
    if (stages & super::bindings::FRAGMENT) != 0 {
        flags |= vk::ShaderStageFlags::FRAGMENT;
    }
    flags
}

fn build_set_layout(
    device: &ash::Device,
    entries: &[super::bindings::Entry],
) -> Result<vk::DescriptorSetLayout, vk::Result> {
    let bindings: Vec<vk::DescriptorSetLayoutBinding<'_>> = entries
        .iter()
        .map(|entry| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(vulkan_slot(entries, entry.binding))
                .descriptor_type(descriptor_type(entry.kind, entry.dynamic_offset))
                .descriptor_count(1)
                .stage_flags(stage_flags(entry.stages))
        })
        .collect();
    let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    // SAFETY: `device` is live and `bindings` is valid for the call.
    unsafe { device.create_descriptor_set_layout(&info, None) }
}

impl VulkanFastPass {
    #[expect(
        clippy::too_many_lines,
        reason = "initializes Vulkan shader module, descriptor/pipeline layouts, pool, and query pool with rollback"
    )]
    pub fn new(device: &wgpu::Device, want_timestamps: bool) -> Option<Self> {
        #[cfg(not(cherenkov_spirv))]
        {
            let _ = (device, want_timestamps);
            None
        }
        #[cfg(cherenkov_spirv)]
        {
            let spirv_bytes = shaders::engine0_spirv();
            if spirv_bytes.is_empty() || !spirv_bytes.len().is_multiple_of(4) {
                return None;
            }
            // SAFETY: `device` is live; `as_hal` returns `None` if not Vulkan.
            let vk_device = unsafe {
                let hal = device.as_hal::<wgpu::hal::vulkan::Api>()?;
                let raw_inst = hal.shared_instance().raw_instance();
                let phys = hal.raw_physical_device();
                let props = raw_inst.get_physical_device_properties(phys);
                if props.api_version < vk::make_api_version(0, 1, 3, 0) {
                    return None;
                }
                let mut dyn_feat = vk::PhysicalDeviceDynamicRenderingFeatures::default();
                let mut features2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut dyn_feat);
                raw_inst.get_physical_device_features2(phys, &mut features2);
                if dyn_feat.dynamic_rendering == vk::FALSE {
                    return None;
                }
                hal.raw_device().clone()
            };

            let Ok(set0_layout) = build_set_layout(&vk_device, ENGINE_GROUP0) else {
                return None;
            };
            let Ok(set1_layout) = build_set_layout(&vk_device, ENGINE_GROUP1) else {
                // SAFETY: `set0_layout` was created on `vk_device` and is unused.
                unsafe {
                    vk_device.destroy_descriptor_set_layout(set0_layout, None);
                }
                return None;
            };
            let set_layouts = [set0_layout, set1_layout];
            let layout_info = vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts);
            // SAFETY: `vk_device` and `set_layouts` are live.
            let Ok(layout) = (unsafe { vk_device.create_pipeline_layout(&layout_info, None) })
            else {
                // SAFETY: rollback resources created on `vk_device` above.
                unsafe {
                    vk_device.destroy_descriptor_set_layout(set1_layout, None);
                    vk_device.destroy_descriptor_set_layout(set0_layout, None);
                }
                return None;
            };

            let sampler_info = vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::LINEAR)
                .min_filter(vk::Filter::LINEAR)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE);
            // SAFETY: `vk_device` is live and `sampler_info` is valid.
            let Ok(sampler) = (unsafe { vk_device.create_sampler(&sampler_info, None) }) else {
                // SAFETY: rollback resources created on `vk_device` above.
                unsafe {
                    vk_device.destroy_pipeline_layout(layout, None);
                    vk_device.destroy_descriptor_set_layout(set1_layout, None);
                    vk_device.destroy_descriptor_set_layout(set0_layout, None);
                }
                return None;
            };

            let max_sets = u32::try_from(MAX_CACHED_SETS * 2).expect("small constant");
            let pool_sizes = [
                vk::DescriptorPoolSize {
                    ty: vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC,
                    descriptor_count: max_sets,
                },
                vk::DescriptorPoolSize {
                    ty: vk::DescriptorType::STORAGE_BUFFER,
                    descriptor_count: max_sets * 4,
                },
                vk::DescriptorPoolSize {
                    ty: vk::DescriptorType::SAMPLED_IMAGE,
                    descriptor_count: max_sets * 5,
                },
                vk::DescriptorPoolSize {
                    ty: vk::DescriptorType::SAMPLER,
                    descriptor_count: max_sets,
                },
            ];
            let pool_info = vk::DescriptorPoolCreateInfo::default()
                .max_sets(max_sets)
                .pool_sizes(&pool_sizes);
            // SAFETY: `vk_device` is live and `pool_info` has valid positive sizes.
            let Ok(desc_pool) = (unsafe { vk_device.create_descriptor_pool(&pool_info, None) })
            else {
                // SAFETY: rollback resources created on `vk_device` above.
                unsafe {
                    vk_device.destroy_sampler(sampler, None);
                    vk_device.destroy_pipeline_layout(layout, None);
                    vk_device.destroy_descriptor_set_layout(set1_layout, None);
                    vk_device.destroy_descriptor_set_layout(set0_layout, None);
                }
                return None;
            };

            let query_pool = if want_timestamps {
                let qp_info = vk::QueryPoolCreateInfo::default()
                    .query_type(vk::QueryType::TIMESTAMP)
                    .query_count(FAST_TS_SLOTS * 2);
                // SAFETY: `vk_device` is live and `query_count` is positive.
                unsafe { vk_device.create_query_pool(&qp_info, None) }.ok()
            } else {
                None
            };

            Some(Self {
                device: vk_device,
                module: None,
                pipeline_cache: None,
                set_layouts,
                layout,
                sampler,
                simple: [const { [None, None, None, None] }; 2],
                analytic: [const { [None, None, None, None] }; 2],
                simple_replace: [None, None, None, None],
                shadow_module: None,
                shadow_pipes: [None, None, None, None],
                gradient_module: None,
                gradient_pipes: [None, None, None, None],
                coverage_render_passes: [const { [None, None] }; 4],
                coverage_pipes: [const { [None, None, None, None] }; 4],
                coverage_fbs: FxHashMap::default(),
                retired_fbs: Vec::new(),
                desc_pool,
                recent_sets: [None, None],
                cached_sets: FxHashMap::default(),
                glyph_module: None,
                glyph_set_layout: None,
                glyph_layout: None,
                glyph_pipes: [None, None, None, None],
                glyph_desc_pool: None,
                glyph_init_failed: false,
                glyph_recent_sets: [None, None],
                glyph_cached_sets: FxHashMap::default(),
                cached_target: None,
                cached_depth: None,
                cached_dummy: None,
                cached_decode: None,
                cached_atlas: None,
                cached_atlas_img: None,
                cached_arena: None,
                query_pool,
                pool_reset: [false; 2],
                next_slot: 0,
                pending: VecDeque::with_capacity(FAST_TS_SLOTS as usize),
                owner: device.clone(),
            })
        }
    }

    pub fn invalidate_target(&mut self, id: SurfaceId) {
        if self.cached_target.is_some_and(|(s, _)| s == id) {
            self.cached_target = None;
        }
        if self.cached_depth.is_some_and(|(s, _)| s == id) {
            self.cached_depth = None;
        }
        self.retired_fbs
            .extend(self.coverage_fbs.drain().map(|(_, fb)| fb));
    }

    pub fn invalidate_all_depths(&mut self) {
        self.cached_depth = None;
        self.retired_fbs
            .extend(self.coverage_fbs.drain().map(|(_, fb)| fb));
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    fn ensure_pipeline_cache(&mut self) -> vk::PipelineCache {
        if let Some(cache) = self.pipeline_cache {
            return cache;
        }
        // SAFETY: `self.device` is live; an empty initial cache is valid.
        let cache = unsafe {
            self.device
                .create_pipeline_cache(&vk::PipelineCacheCreateInfo::default(), None)
        }
        .unwrap_or(vk::PipelineCache::null());
        if cache != vk::PipelineCache::null() {
            self.pipeline_cache = Some(cache);
        }
        cache
    }

    fn ensure_engine0_module(&mut self) -> Option<vk::ShaderModule> {
        if let Some(module) = self.module {
            return Some(module);
        }
        #[cfg(cherenkov_spirv)]
        {
            let spirv_bytes = shaders::engine0_spirv();
            if spirv_bytes.is_empty() || !spirv_bytes.len().is_multiple_of(4) {
                return None;
            }
            let words: Vec<u32> = spirv_bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&c| u32::from_le_bytes(c))
                .collect();
            let module_info = vk::ShaderModuleCreateInfo::default().code(&words);
            // SAFETY: `words` is valid SPIR-V compiled by build.rs and `self.device` is live.
            let module = unsafe { self.device.create_shader_module(&module_info, None) }.ok()?;
            self.module = Some(module);
            Some(module)
        }
        #[cfg(not(cherenkov_spirv))]
        {
            None
        }
    }

    fn ensure_glyph_fast_resources(&mut self) -> bool {
        if self.glyph_module.is_some() {
            return true;
        }
        if self.glyph_init_failed {
            return false;
        }
        #[cfg(cherenkov_spirv)]
        {
            if let Some((module, set_layout, layout, pool)) =
                create_glyph_fast_resources(&self.device)
            {
                self.glyph_module = Some(module);
                self.glyph_set_layout = Some(set_layout);
                self.glyph_layout = Some(layout);
                self.glyph_desc_pool = Some(pool);
                return true;
            }
        }
        self.glyph_init_failed = true;
        false
    }

    fn build_standard_pipeline(
        &mut self,
        module: vk::ShaderModule,
        format: wgpu::TextureFormat,
        replace: bool,
    ) -> Option<vk::Pipeline> {
        let cache = self.ensure_pipeline_cache();
        let color_format = [vk_format(format)?];
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(module)
                .name(c"vs_main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(module)
                .name(c"fs_main"),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let raster = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend_att = [if replace {
            vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(false)
                .color_write_mask(vk::ColorComponentFlags::RGBA)
        } else {
            vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(true)
                .src_color_blend_factor(vk::BlendFactor::ONE)
                .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .color_blend_op(vk::BlendOp::ADD)
                .src_alpha_blend_factor(vk::BlendFactor::ONE)
                .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .alpha_blend_op(vk::BlendOp::ADD)
                .color_write_mask(vk::ColorComponentFlags::RGBA)
        }];
        let color_blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_att);
        let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic_state =
            vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
        let mut rendering =
            vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&color_format);
        let info = vk::GraphicsPipelineCreateInfo::default()
            .push_next(&mut rendering)
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&raster)
            .multisample_state(&multisample)
            .color_blend_state(&color_blend)
            .dynamic_state(&dynamic_state)
            .layout(self.layout);
        // SAFETY: `self.device`, `module`, and `self.layout` are live.
        unsafe { self.device.create_graphics_pipelines(cache, &[info], None) }
            .ok()
            .map(|pipes| pipes[0])
    }

    #[cfg(cherenkov_spirv)]
    fn ensure_spirv_module(
        device: &ash::Device,
        slot: &mut Option<vk::ShaderModule>,
        spirv_bytes: &[u8],
    ) -> Option<vk::ShaderModule> {
        if let Some(m) = *slot {
            return Some(m);
        }
        if spirv_bytes.is_empty() || !spirv_bytes.len().is_multiple_of(4) {
            return None;
        }
        let words: Vec<u32> = spirv_bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&c| u32::from_le_bytes(c))
            .collect();
        let info = vk::ShaderModuleCreateInfo::default().code(&words);
        // SAFETY: `device` is live and `words` is valid SPIR-V emitted by build.rs.
        let module = unsafe { device.create_shader_module(&info, None) }.ok()?;
        *slot = Some(module);
        Some(module)
    }

    fn variant_pipeline(
        &mut self,
        format: wgpu::TextureFormat,
        format_i: usize,
        variant: FastVariant,
    ) -> Option<vk::Pipeline> {
        match variant {
            FastVariant::Simple => self.pipeline(format, format_i, false, false),
            FastVariant::SimpleReplace => {
                if let Some(p) = self.simple_replace[format_i] {
                    return Some(p);
                }
                let module = self.ensure_engine0_module()?;
                let p = self.build_standard_pipeline(module, format, true)?;
                self.simple_replace[format_i] = Some(p);
                Some(p)
            }
            FastVariant::Shadow => {
                if let Some(p) = self.shadow_pipes[format_i] {
                    return Some(p);
                }
                #[cfg(cherenkov_spirv)]
                let module = Self::ensure_spirv_module(
                    &self.device,
                    &mut self.shadow_module,
                    shaders::engine1_spirv(),
                )?;
                #[cfg(not(cherenkov_spirv))]
                let module: vk::ShaderModule = return None;
                let p = self.build_standard_pipeline(module, format, false)?;
                self.shadow_pipes[format_i] = Some(p);
                Some(p)
            }
            FastVariant::Gradient => {
                if let Some(p) = self.gradient_pipes[format_i] {
                    return Some(p);
                }
                #[cfg(cherenkov_spirv)]
                let module = Self::ensure_spirv_module(
                    &self.device,
                    &mut self.gradient_module,
                    shaders::engine12_spirv(),
                )?;
                #[cfg(not(cherenkov_spirv))]
                let module: vk::ShaderModule = return None;
                let p = self.build_standard_pipeline(module, format, false)?;
                self.gradient_pipes[format_i] = Some(p);
                Some(p)
            }
        }
    }

    fn coverage_render_pass(
        &mut self,
        format: wgpu::TextureFormat,
        format_i: usize,
        clear: bool,
    ) -> Option<vk::RenderPass> {
        let clear_i = usize::from(clear);
        if let Some(rp) = self.coverage_render_passes[format_i][clear_i] {
            return Some(rp);
        }
        let color_format = vk_format(format)?;
        let attachments = [
            vk::AttachmentDescription::default()
                .format(color_format)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(if clear {
                    vk::AttachmentLoadOp::CLEAR
                } else {
                    vk::AttachmentLoadOp::LOAD
                })
                .store_op(vk::AttachmentStoreOp::STORE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL),
            vk::AttachmentDescription::default()
                .format(vk::Format::D32_SFLOAT)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::DONT_CARE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
                .final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL),
        ];
        let color_ref = [vk::AttachmentReference {
            attachment: 0,
            layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        }];
        let depth_ref = vk::AttachmentReference {
            attachment: 1,
            layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
        };
        let subpasses = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&color_ref)
            .depth_stencil_attachment(&depth_ref)];
        let rp_info = vk::RenderPassCreateInfo::default()
            .attachments(&attachments)
            .subpasses(&subpasses);
        // SAFETY: `self.device` is live and attachment/subpass arrays stay valid for the call.
        let rp = unsafe { self.device.create_render_pass(&rp_info, None) }.ok()?;
        self.coverage_render_passes[format_i][clear_i] = Some(rp);
        Some(rp)
    }

    fn coverage_framebuffer(
        &mut self,
        target_vk: vk::ImageView,
        depth_vk: vk::ImageView,
        width: u32,
        height: u32,
        format_i: usize,
        render_pass: vk::RenderPass,
    ) -> Option<vk::Framebuffer> {
        use ash::vk::Handle as _;
        let key: CoverageFbKey = (
            target_vk.as_raw(),
            depth_vk.as_raw(),
            width,
            height,
            format_i,
        );
        if let Some(&fb) = self.coverage_fbs.get(&key) {
            return Some(fb);
        }
        if self.coverage_fbs.len() + self.retired_fbs.len() >= MAX_CACHED_FRAMEBUFFERS {
            return None;
        }
        let views = [target_vk, depth_vk];
        let fb_info = vk::FramebufferCreateInfo::default()
            .render_pass(render_pass)
            .attachments(&views)
            .width(width)
            .height(height)
            .layers(1);
        // SAFETY: `self.device`, `render_pass`, `target_vk`, and `depth_vk` are live.
        let fb = unsafe { self.device.create_framebuffer(&fb_info, None) }.ok()?;
        self.coverage_fbs.insert(key, fb);
        Some(fb)
    }

    fn coverage_pipeline(
        &mut self,
        format: wgpu::TextureFormat,
        format_i: usize,
        phase: FastCoveragePhase,
    ) -> Option<vk::Pipeline> {
        let slot = phase as usize;
        if let Some(pipe) = self.coverage_pipes[slot][format_i] {
            return Some(pipe);
        }
        let render_pass = self.coverage_render_pass(format, format_i, true)?;
        let module = match phase {
            FastCoveragePhase::Opaque
            | FastCoveragePhase::Partial
            | FastCoveragePhase::PartialAnalytic => self.ensure_engine0_module()?,
            FastCoveragePhase::PartialShadow => {
                #[cfg(cherenkov_spirv)]
                {
                    Self::ensure_spirv_module(
                        &self.device,
                        &mut self.shadow_module,
                        shaders::engine1_spirv(),
                    )?
                }
                #[cfg(not(cherenkov_spirv))]
                {
                    return None;
                }
            }
        };
        let cache = self.ensure_pipeline_cache();
        let (vs_name, fs_name, opaque) = match phase {
            FastCoveragePhase::Opaque => (c"vs_opaque", c"fs_opaque", true),
            FastCoveragePhase::Partial => (c"vs_partial", c"fs_partial", false),
            FastCoveragePhase::PartialAnalytic | FastCoveragePhase::PartialShadow => {
                (c"vs_partial_analytic", c"fs_partial_analytic", false)
            }
        };
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(module)
                .name(vs_name),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(module)
                .name(fs_name),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let raster = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let depth_stencil = vk::PipelineDepthStencilStateCreateInfo::default()
            .depth_test_enable(true)
            .depth_write_enable(opaque)
            .depth_compare_op(vk::CompareOp::GREATER);
        let blend_att = [if opaque {
            vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(false)
                .color_write_mask(vk::ColorComponentFlags::RGBA)
        } else {
            vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(true)
                .src_color_blend_factor(vk::BlendFactor::ONE)
                .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .color_blend_op(vk::BlendOp::ADD)
                .src_alpha_blend_factor(vk::BlendFactor::ONE)
                .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .alpha_blend_op(vk::BlendOp::ADD)
                .color_write_mask(vk::ColorComponentFlags::RGBA)
        }];
        let color_blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_att);
        let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic_state =
            vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&raster)
            .multisample_state(&multisample)
            .depth_stencil_state(&depth_stencil)
            .color_blend_state(&color_blend)
            .dynamic_state(&dynamic_state)
            .layout(self.layout)
            .render_pass(render_pass)
            .subpass(0);
        // SAFETY: `self.device`, `module`, `render_pass`, and `self.layout` are live.
        let pipe = unsafe { self.device.create_graphics_pipelines(cache, &[info], None) }
            .ok()?
            .into_iter()
            .next()?;
        self.coverage_pipes[slot][format_i] = Some(pipe);
        Some(pipe)
    }

    fn pipeline(
        &mut self,
        format: wgpu::TextureFormat,
        format_i: usize,
        analytic: bool,
        rect_only: bool,
    ) -> Option<vk::Pipeline> {
        let r = usize::from(rect_only);
        let existing = if analytic {
            self.analytic[r][format_i]
        } else {
            self.simple[r][format_i]
        };
        if let Some(pipe) = existing {
            return Some(pipe);
        }
        let module = self.ensure_engine0_module()?;
        let cache = self.ensure_pipeline_cache();
        let color_format = [vk_format(format)?];
        let (vs_name, fs_name, topology) = match (analytic, rect_only) {
            (true, true) => (
                c"vs_painter_analytic",
                c"fs_partial_analytic_rect",
                vk::PrimitiveTopology::TRIANGLE_STRIP,
            ),
            (true, false) => (
                c"vs_painter_analytic",
                c"fs_partial_analytic",
                vk::PrimitiveTopology::TRIANGLE_STRIP,
            ),
            (false, true) => (
                c"vs_main",
                c"fs_simple_rect",
                vk::PrimitiveTopology::TRIANGLE_LIST,
            ),
            (false, false) => (c"vs_main", c"fs_main", vk::PrimitiveTopology::TRIANGLE_LIST),
        };
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(module)
                .name(vs_name),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(module)
                .name(fs_name),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default().topology(topology);
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rasterizer = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend_attachment = [vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::ONE)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let color_blend =
            vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachment);
        let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic_state =
            vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
        let mut rendering =
            vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&color_format);
        let info = vk::GraphicsPipelineCreateInfo::default()
            .push_next(&mut rendering)
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&rasterizer)
            .multisample_state(&multisample)
            .color_blend_state(&color_blend)
            .dynamic_state(&dynamic_state)
            .layout(self.layout);
        // SAFETY: `self.device`, `module`, and `self.layout` are live.
        let pipe = unsafe { self.device.create_graphics_pipelines(cache, &[info], None) }.ok()?[0];
        let _ = CStr::from_bytes_with_nul;
        if analytic {
            self.analytic[r][format_i] = Some(pipe);
        } else {
            self.simple[r][format_i] = Some(pipe);
        }
        Some(pipe)
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "raw Vulkan handles bound into cached group-0 and group-1 descriptor sets"
    )]
    fn descriptor_sets(
        &mut self,
        globals: vk::Buffer,
        instances: vk::Buffer,
        stops: vk::Buffer,
        arena: vk::Buffer,
        image_decode: vk::Buffer,
        atlas_view: vk::ImageView,
        dummy_view: vk::ImageView,
        atlas_gen: u64,
        arena_gen: u64,
    ) -> Option<[vk::DescriptorSet; 2]> {
        use ash::vk::Handle as _;
        let key: SetKey = (
            globals.as_raw(),
            instances.as_raw(),
            stops.as_raw(),
            arena.as_raw(),
            atlas_view.as_raw(),
            dummy_view.as_raw(),
            atlas_gen,
            arena_gen,
        );
        if let Some((k, pair)) = self.recent_sets[0]
            && k == key
        {
            return Some(pair);
        }
        if let Some((k, pair)) = self.recent_sets[1]
            && k == key
        {
            return Some(pair);
        }
        if let Some(&pair) = self.cached_sets.get(&key) {
            self.recent_sets[1] = self.recent_sets[0];
            self.recent_sets[0] = Some((key, pair));
            return Some(pair);
        }
        if self.cached_sets.len() >= MAX_CACHED_SETS {
            return None;
        }
        let alloc = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(self.desc_pool)
            .set_layouts(&self.set_layouts);
        // SAFETY: `self.desc_pool` has capacity for `MAX_CACHED_SETS * 2` sets.
        let sets = unsafe { self.device.allocate_descriptor_sets(&alloc) }.ok()?;
        let pair = [sets[0], sets[1]];
        let [set0, set1] = pair;

        let b_glob = [vk::DescriptorBufferInfo::default()
            .buffer(globals)
            .offset(0)
            .range(ENGINE_GROUP0[0].min_size)];
        let b_inst = [vk::DescriptorBufferInfo::default()
            .buffer(instances)
            .offset(0)
            .range(vk::WHOLE_SIZE)];
        let b_stops = [vk::DescriptorBufferInfo::default()
            .buffer(stops)
            .offset(0)
            .range(vk::WHOLE_SIZE)];
        let b_arena = [vk::DescriptorBufferInfo::default()
            .buffer(arena)
            .offset(0)
            .range(vk::WHOLE_SIZE)];
        let b_decode = [vk::DescriptorBufferInfo::default()
            .buffer(image_decode)
            .offset(0)
            .range(vk::WHOLE_SIZE)];
        let img_atlas = [vk::DescriptorImageInfo::default()
            .image_view(atlas_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let img_dummy = [vk::DescriptorImageInfo::default()
            .image_view(dummy_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let smp = [vk::DescriptorImageInfo::default().sampler(self.sampler)];

        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(set0)
                .dst_binding(vulkan_slot(ENGINE_GROUP0, 0))
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC)
                .buffer_info(&b_glob),
            vk::WriteDescriptorSet::default()
                .dst_set(set0)
                .dst_binding(vulkan_slot(ENGINE_GROUP0, 1))
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&b_inst),
            vk::WriteDescriptorSet::default()
                .dst_set(set0)
                .dst_binding(vulkan_slot(ENGINE_GROUP0, 2))
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&b_stops),
            vk::WriteDescriptorSet::default()
                .dst_set(set0)
                .dst_binding(vulkan_slot(ENGINE_GROUP0, 3))
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(&img_atlas),
            vk::WriteDescriptorSet::default()
                .dst_set(set0)
                .dst_binding(vulkan_slot(ENGINE_GROUP0, 4))
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&b_arena),
            vk::WriteDescriptorSet::default()
                .dst_set(set0)
                .dst_binding(vulkan_slot(ENGINE_GROUP0, 5))
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&b_decode),
            vk::WriteDescriptorSet::default()
                .dst_set(set1)
                .dst_binding(vulkan_slot(ENGINE_GROUP1, 0))
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(&img_dummy),
            vk::WriteDescriptorSet::default()
                .dst_set(set1)
                .dst_binding(vulkan_slot(ENGINE_GROUP1, 1))
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(&img_dummy),
            vk::WriteDescriptorSet::default()
                .dst_set(set1)
                .dst_binding(vulkan_slot(ENGINE_GROUP1, 2))
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(&img_dummy),
            vk::WriteDescriptorSet::default()
                .dst_set(set1)
                .dst_binding(vulkan_slot(ENGINE_GROUP1, 3))
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(&img_dummy),
            vk::WriteDescriptorSet::default()
                .dst_set(set1)
                .dst_binding(vulkan_slot(ENGINE_GROUP1, 4))
                .descriptor_type(vk::DescriptorType::SAMPLER)
                .image_info(&smp),
        ];
        // SAFETY: all buffers, views, and sampler are live and match the set layouts.
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };
        self.cached_sets.insert(key, pair);
        self.recent_sets[1] = self.recent_sets[0];
        self.recent_sets[0] = Some((key, pair));
        Some(pair)
    }

    fn glyph_pipeline(
        &mut self,
        format: wgpu::TextureFormat,
        format_i: usize,
    ) -> Option<vk::Pipeline> {
        if let Some(pipe) = self.glyph_pipes[format_i] {
            return Some(pipe);
        }
        if !self.ensure_glyph_fast_resources() {
            return None;
        }
        let module = self.glyph_module?;
        let layout = self.glyph_layout?;
        let cache = self.ensure_pipeline_cache();
        let color_format = [vk_format(format)?];
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(module)
                .name(c"vs_main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(module)
                .name(c"fs_main"),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rasterizer = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend_attachment = [vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::ONE)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let color_blend =
            vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachment);
        let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic_state =
            vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
        let mut rendering =
            vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&color_format);
        let info = vk::GraphicsPipelineCreateInfo::default()
            .push_next(&mut rendering)
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&rasterizer)
            .multisample_state(&multisample)
            .color_blend_state(&color_blend)
            .dynamic_state(&dynamic_state)
            .layout(layout);
        // SAFETY: `self.device`, `module`, and `layout` are live.
        let pipe = unsafe { self.device.create_graphics_pipelines(cache, &[info], None) }.ok()?[0];
        self.glyph_pipes[format_i] = Some(pipe);
        Some(pipe)
    }

    fn glyph_descriptor_set(
        &mut self,
        globals: vk::Buffer,
        instances: vk::Buffer,
        atlas_view: vk::ImageView,
        atlas_gen: u64,
    ) -> Option<vk::DescriptorSet> {
        use ash::vk::Handle as _;
        let key: GlyphSetKey = (
            globals.as_raw(),
            instances.as_raw(),
            atlas_view.as_raw(),
            atlas_gen,
        );
        if let Some((k, set)) = self.glyph_recent_sets[0]
            && k == key
        {
            return Some(set);
        }
        if let Some((k, set)) = self.glyph_recent_sets[1]
            && k == key
        {
            return Some(set);
        }
        if let Some(&set) = self.glyph_cached_sets.get(&key) {
            self.glyph_recent_sets[1] = self.glyph_recent_sets[0];
            self.glyph_recent_sets[0] = Some((key, set));
            return Some(set);
        }
        if self.glyph_cached_sets.len() >= MAX_CACHED_SETS {
            return None;
        }
        let pool = self.glyph_desc_pool?;
        let set_layouts = [self.glyph_set_layout?];
        let alloc = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(pool)
            .set_layouts(&set_layouts);
        // SAFETY: `pool` has capacity for `MAX_CACHED_SETS` sets.
        let set = unsafe { self.device.allocate_descriptor_sets(&alloc) }.ok()?[0];
        let b_glob = [vk::DescriptorBufferInfo::default()
            .buffer(globals)
            .offset(0)
            .range(GLYPH_FAST_GROUP0[0].min_size)];
        let b_inst = [vk::DescriptorBufferInfo::default()
            .buffer(instances)
            .offset(0)
            .range(vk::WHOLE_SIZE)];
        let img_atlas = [vk::DescriptorImageInfo::default()
            .image_view(atlas_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(vulkan_slot(GLYPH_FAST_GROUP0, 0))
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC)
                .buffer_info(&b_glob),
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(vulkan_slot(GLYPH_FAST_GROUP0, 1))
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&b_inst),
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(vulkan_slot(GLYPH_FAST_GROUP0, 2))
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(&img_atlas),
        ];
        // SAFETY: all buffers and image view are live and match `GLYPH_FAST_GROUP0`.
        unsafe { self.device.update_descriptor_sets(&writes, &[]) };
        self.glyph_cached_sets.insert(key, set);
        self.glyph_recent_sets[1] = self.glyph_recent_sets[0];
        self.glyph_recent_sets[0] = Some((key, set));
        Some(set)
    }

    fn resolve_atlas_image(&mut self, atlas: &wgpu::Texture, atlas_gen: u64) -> Option<vk::Image> {
        if let Some((g, img)) = self.cached_atlas_img
            && g == atlas_gen
        {
            return Some(img);
        }
        // SAFETY: `atlas` is a live Vulkan texture.
        let img = unsafe {
            atlas
                .as_hal::<wgpu::hal::vulkan::Api>()
                .map(|h| h.raw_handle())
        }?;
        self.cached_atlas_img = Some((atlas_gen, img));
        Some(img)
    }

    /// SAFETY: `cb` is recording, `atlas_img` is in `SHADER_READ_ONLY_OPTIMAL`,
    /// and every copy region fits inside `src_buf` and `atlas_img`.
    unsafe fn record_atlas_copies(
        device: &ash::Device,
        cb: vk::CommandBuffer,
        src_buf: vk::Buffer,
        atlas_img: vk::Image,
        copies: &[InlineAtlasCopy],
    ) {
        if copies.is_empty() {
            return;
        }
        let subresource = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let to_dst = [vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::SHADER_READ)
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(atlas_img)
            .subresource_range(subresource)];
        // SAFETY: caller guarantees `cb` is recording and `atlas_img` is in `SHADER_READ_ONLY_OPTIMAL`.
        unsafe {
            device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_dst,
            );
        }
        let make_region = |c: &InlineAtlasCopy| vk::BufferImageCopy {
            buffer_offset: c.buffer_offset,
            buffer_row_length: c.bytes_per_row,
            buffer_image_height: c.h,
            image_subresource: vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            },
            image_offset: vk::Offset3D {
                x: i32::try_from(c.x).expect("atlas x fits i32"),
                y: i32::try_from(c.y).expect("atlas y fits i32"),
                z: 0,
            },
            image_extent: vk::Extent3D {
                width: c.w,
                height: c.h,
                depth: 1,
            },
        };
        if copies.len() <= 16 {
            let mut regions = [vk::BufferImageCopy::default(); 16];
            for (dst, c) in regions.iter_mut().zip(copies.iter()) {
                *dst = make_region(c);
            }
            // SAFETY: `atlas_img` is now in `TRANSFER_DST_OPTIMAL` and regions fit.
            unsafe {
                device.cmd_copy_buffer_to_image(
                    cb,
                    src_buf,
                    atlas_img,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &regions[..copies.len()],
                );
            }
        } else {
            let regions: Vec<vk::BufferImageCopy> = copies.iter().map(make_region).collect();
            // SAFETY: `atlas_img` is now in `TRANSFER_DST_OPTIMAL` and regions fit.
            unsafe {
                device.cmd_copy_buffer_to_image(
                    cb,
                    src_buf,
                    atlas_img,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &regions,
                );
            }
        }
        let to_read = [vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::SHADER_READ)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(atlas_img)
            .subresource_range(subresource)];
        // SAFETY: `atlas_img` is in `TRANSFER_DST_OPTIMAL`.
        unsafe {
            device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_read,
            );
        }
    }

    fn alloc_ts_slot(&mut self, timestamps: bool) -> (Option<u32>, Option<(u32, u32)>) {
        let ts_slot = if timestamps {
            let slot = self.next_slot;
            self.next_slot = (slot + 1) % FAST_TS_SLOTS;
            Some(slot)
        } else {
            None
        };
        let reset_range = if let Some(slot) = ts_slot
            && self.query_pool.is_some()
        {
            const HALF_SLOTS: u32 = FAST_TS_SLOTS / 2;
            let half = usize::from(slot >= HALF_SLOTS);
            if (slot % HALF_SLOTS) == 0 || !self.pool_reset[half] {
                let half_free = self
                    .pending
                    .iter()
                    .all(|p| usize::from(p.slot >= HALF_SLOTS) != half);
                if half_free {
                    self.pool_reset[half] = true;
                    Some((
                        u32::try_from(half).expect("0 or 1") * FAST_TS_SLOTS,
                        FAST_TS_SLOTS,
                    ))
                } else {
                    self.pool_reset[half] = false;
                    Some((slot * 2, 2))
                }
            } else {
                None
            }
        } else {
            None
        };
        (ts_slot, reset_range)
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        clippy::cast_precision_loss,
        reason = "single-pass compact-glyph Vulkan draw and optional inline atlas copies"
    )]
    pub fn encode_glyph_fast(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        surface_id: SurfaceId,
        target_view: &wgpu::TextureView,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        format_i: usize,
        clear: Option<[f32; 4]>,
        globals: vk::Buffer,
        globals_offset: u32,
        instances: vk::Buffer,
        atlas_texture: &wgpu::Texture,
        atlas_view: &wgpu::TextureView,
        atlas_gen: u64,
        atlas_copies: &[InlineAtlasCopy],
        first_instance: u32,
        instance_count: u32,
        timestamps: bool,
    ) -> super::FastEncode {
        if timestamps && (self.query_pool.is_none() || self.pending.len() >= FAST_TS_SLOTS as usize)
        {
            return super::FastEncode::Skipped;
        }
        let Some(pipe) = self.glyph_pipeline(format, format_i) else {
            return super::FastEncode::Skipped;
        };
        let Some(layout) = self.glyph_layout else {
            return super::FastEncode::Skipped;
        };
        let target_vk = match self.cached_target {
            Some((s, v)) if s == surface_id => v,
            _ => {
                // SAFETY: `target_view` is a live Vulkan texture view.
                let Some(v) = (unsafe {
                    target_view
                        .as_hal::<wgpu::hal::vulkan::Api>()
                        .map(|h| h.raw_handle())
                }) else {
                    return super::FastEncode::Skipped;
                };
                self.cached_target = Some((surface_id, v));
                v
            }
        };
        let atlas_vk = match self.cached_atlas {
            Some((g, v)) if g == atlas_gen => v,
            _ => {
                // SAFETY: `atlas_view` is a live Vulkan texture view.
                let Some(v) = (unsafe {
                    atlas_view
                        .as_hal::<wgpu::hal::vulkan::Api>()
                        .map(|h| h.raw_handle())
                }) else {
                    return super::FastEncode::Skipped;
                };
                self.cached_atlas = Some((atlas_gen, v));
                v
            }
        };
        let atlas_img = if atlas_copies.is_empty() {
            None
        } else {
            let Some(img) = self.resolve_atlas_image(atlas_texture, atlas_gen) else {
                return super::FastEncode::Skipped;
            };
            Some(img)
        };
        let Some(set0) = self.glyph_descriptor_set(globals, instances, atlas_vk, atlas_gen) else {
            return super::FastEncode::Skipped;
        };
        let (ts_slot, reset_range) = self.alloc_ts_slot(timestamps);
        let qp = self.query_pool;
        let device = &self.device;
        // SAFETY: `encoder` is a live Vulkan encoder; target is in
        // `COLOR_ATTACHMENT_OPTIMAL` and atlas is in `SHADER_READ_ONLY_OPTIMAL`.
        let fast_ok = unsafe {
            encoder.as_hal_mut::<wgpu::hal::vulkan::Api, _, _>(|hal| {
                let hal = hal?;
                let cb = hal.raw_handle();
                let dst_access = if clear.is_some() {
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                } else {
                    vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                };
                let mem_barrier = [vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .dst_access_mask(dst_access)];
                device.cmd_pipeline_barrier(
                    cb,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::DependencyFlags::empty(),
                    &mem_barrier,
                    &[],
                    &[],
                );
                if let (Some(slot), Some(pool)) = (ts_slot, qp) {
                    if let Some((first_q, count_q)) = reset_range {
                        device.cmd_reset_query_pool(cb, pool, first_q, count_q);
                    }
                    device.cmd_write_timestamp(
                        cb,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        pool,
                        slot * 2,
                    );
                }
                if let Some(img) = atlas_img {
                    Self::record_atlas_copies(device, cb, instances, img, atlas_copies);
                }
                let mut color_att_info = vk::RenderingAttachmentInfo::default()
                    .image_view(target_vk)
                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .store_op(vk::AttachmentStoreOp::STORE);
                if let Some(c) = clear {
                    color_att_info = color_att_info
                        .load_op(vk::AttachmentLoadOp::CLEAR)
                        .clear_value(vk::ClearValue {
                            color: vk::ClearColorValue { float32: c },
                        });
                } else {
                    color_att_info = color_att_info.load_op(vk::AttachmentLoadOp::LOAD);
                }
                let color_att = [color_att_info];
                let render_area = vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width, height },
                };
                let rendering = vk::RenderingInfo::default()
                    .render_area(render_area)
                    .layer_count(1)
                    .color_attachments(&color_att);
                device.cmd_begin_rendering(cb, &rendering);
                let viewport = [vk::Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: width as f32,
                    height: height as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }];
                device.cmd_set_viewport(cb, 0, &viewport);
                device.cmd_set_scissor(cb, 0, &[render_area]);
                device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
                device.cmd_bind_descriptor_sets(
                    cb,
                    vk::PipelineBindPoint::GRAPHICS,
                    layout,
                    0,
                    &[set0],
                    &[globals_offset],
                );
                if instance_count > 0 {
                    device.cmd_draw(cb, 4, instance_count, 0, first_instance);
                }
                device.cmd_end_rendering(cb);
                if let (Some(slot), Some(pool)) = (ts_slot, qp) {
                    device.cmd_write_timestamp(
                        cb,
                        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                        pool,
                        slot * 2 + 1,
                    );
                }
                Some(())
            })
        };
        match (fast_ok, ts_slot) {
            (Some(()), Some(slot)) => super::FastEncode::Timed(slot),
            (Some(()), None) => super::FastEncode::Untimed,
            (None, _) => super::FastEncode::Skipped,
        }
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        clippy::cast_precision_loss,
        reason = "single-pass Vulkan draw descriptor fields and command encoding"
    )]
    pub fn encode(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        surface_id: SurfaceId,
        target_view: &wgpu::TextureView,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        format_i: usize,
        clear: Option<[f32; 4]>,
        globals: vk::Buffer,
        globals_offset: u32,
        instances: vk::Buffer,
        stops: vk::Buffer,
        arena: &wgpu::Buffer,
        image_decode: &wgpu::Buffer,
        atlas_texture: &wgpu::Texture,
        atlas_view: &wgpu::TextureView,
        dummy_view: &wgpu::TextureView,
        atlas_gen: u64,
        arena_gen: u64,
        atlas_copies: &[InlineAtlasCopy],
        analytic: bool,
        rect_only: bool,
        vertex_count: u32,
        first_instance: u32,
        instance_count: u32,
        timestamps: bool,
    ) -> super::FastEncode {
        if timestamps && (self.query_pool.is_none() || self.pending.len() >= FAST_TS_SLOTS as usize)
        {
            return super::FastEncode::Skipped;
        }
        let Some(pipe) = self.pipeline(format, format_i, analytic, rect_only) else {
            return super::FastEncode::Skipped;
        };
        let target_vk = match self.cached_target {
            Some((s, v)) if s == surface_id => v,
            _ => {
                // SAFETY: `target_view` is a live Vulkan texture view.
                let Some(v) = (unsafe {
                    target_view
                        .as_hal::<wgpu::hal::vulkan::Api>()
                        .map(|h| h.raw_handle())
                }) else {
                    return super::FastEncode::Skipped;
                };
                self.cached_target = Some((surface_id, v));
                v
            }
        };
        let atlas_vk = match self.cached_atlas {
            Some((g, v)) if g == atlas_gen => v,
            _ => {
                // SAFETY: `atlas_view` is a live Vulkan texture view.
                let Some(v) = (unsafe {
                    atlas_view
                        .as_hal::<wgpu::hal::vulkan::Api>()
                        .map(|h| h.raw_handle())
                }) else {
                    return super::FastEncode::Skipped;
                };
                self.cached_atlas = Some((atlas_gen, v));
                v
            }
        };
        let dummy_vk = if let Some(v) = self.cached_dummy {
            v
        } else {
            // SAFETY: `dummy_view` lives for the renderer's entire lifetime.
            let Some(v) = (unsafe {
                dummy_view
                    .as_hal::<wgpu::hal::vulkan::Api>()
                    .map(|h| h.raw_handle())
            }) else {
                return super::FastEncode::Skipped;
            };
            self.cached_dummy = Some(v);
            v
        };
        let arena_vk = match self.cached_arena {
            Some((g, b)) if g == arena_gen => b,
            _ => {
                // SAFETY: `arena` is a live Vulkan buffer.
                let Some(b) = (unsafe {
                    arena
                        .as_hal::<wgpu::hal::vulkan::Api>()
                        .map(|h| h.raw_handle())
                }) else {
                    return super::FastEncode::Skipped;
                };
                self.cached_arena = Some((arena_gen, b));
                b
            }
        };
        let decode_vk = if let Some(b) = self.cached_decode {
            b
        } else {
            // SAFETY: `image_decode` lives for the renderer's entire lifetime.
            let Some(b) = (unsafe {
                image_decode
                    .as_hal::<wgpu::hal::vulkan::Api>()
                    .map(|h| h.raw_handle())
            }) else {
                return super::FastEncode::Skipped;
            };
            self.cached_decode = Some(b);
            b
        };
        let atlas_img = if atlas_copies.is_empty() {
            None
        } else {
            let Some(img) = self.resolve_atlas_image(atlas_texture, atlas_gen) else {
                return super::FastEncode::Skipped;
            };
            Some(img)
        };
        let Some(sets) = self.descriptor_sets(
            globals, instances, stops, arena_vk, decode_vk, atlas_vk, dummy_vk, atlas_gen,
            arena_gen,
        ) else {
            return super::FastEncode::Skipped;
        };
        let (ts_slot, reset_range) = self.alloc_ts_slot(timestamps);
        let qp = self.query_pool;
        let layout = self.layout;
        let device = &self.device;
        // SAFETY: `encoder` is a live Vulkan encoder; target is in
        // `COLOR_ATTACHMENT_OPTIMAL` and atlas/dummy are in `SHADER_READ_ONLY_OPTIMAL`.
        let fast_ok = unsafe {
            encoder.as_hal_mut::<wgpu::hal::vulkan::Api, _, _>(|hal| {
                let hal = hal?;
                let cb = hal.raw_handle();
                let dst_access = if clear.is_some() {
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                } else {
                    vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                };
                let mem_barrier = [vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .dst_access_mask(dst_access)];
                device.cmd_pipeline_barrier(
                    cb,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::DependencyFlags::empty(),
                    &mem_barrier,
                    &[],
                    &[],
                );
                if let (Some(slot), Some(pool)) = (ts_slot, qp) {
                    if let Some((first_q, count_q)) = reset_range {
                        device.cmd_reset_query_pool(cb, pool, first_q, count_q);
                    }
                    device.cmd_write_timestamp(
                        cb,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        pool,
                        slot * 2,
                    );
                }
                if let Some(img) = atlas_img {
                    Self::record_atlas_copies(device, cb, instances, img, atlas_copies);
                }
                let mut color_att_info = vk::RenderingAttachmentInfo::default()
                    .image_view(target_vk)
                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .store_op(vk::AttachmentStoreOp::STORE);
                if let Some(c) = clear {
                    color_att_info = color_att_info
                        .load_op(vk::AttachmentLoadOp::CLEAR)
                        .clear_value(vk::ClearValue {
                            color: vk::ClearColorValue { float32: c },
                        });
                } else {
                    color_att_info = color_att_info.load_op(vk::AttachmentLoadOp::LOAD);
                }
                let color_att = [color_att_info];
                let render_area = vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width, height },
                };
                let rendering = vk::RenderingInfo::default()
                    .render_area(render_area)
                    .layer_count(1)
                    .color_attachments(&color_att);
                device.cmd_begin_rendering(cb, &rendering);
                let viewport = [vk::Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: width as f32,
                    height: height as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }];
                device.cmd_set_viewport(cb, 0, &viewport);
                device.cmd_set_scissor(cb, 0, &[render_area]);
                device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
                device.cmd_bind_descriptor_sets(
                    cb,
                    vk::PipelineBindPoint::GRAPHICS,
                    layout,
                    0,
                    &sets,
                    &[globals_offset],
                );
                if instance_count > 0 {
                    device.cmd_draw(cb, vertex_count, instance_count, 0, first_instance);
                }
                device.cmd_end_rendering(cb);
                if let (Some(slot), Some(pool)) = (ts_slot, qp) {
                    device.cmd_write_timestamp(
                        cb,
                        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                        pool,
                        slot * 2 + 1,
                    );
                }
                Some(())
            })
        };
        match (fast_ok, ts_slot) {
            (Some(()), Some(slot)) => super::FastEncode::Timed(slot),
            (Some(()), None) => super::FastEncode::Untimed,
            (None, _) => super::FastEncode::Skipped,
        }
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        clippy::cast_precision_loss,
        reason = "single-pass multi-range Vulkan draw descriptor fields and command encoding"
    )]
    pub fn encode_multi(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        surface_id: SurfaceId,
        target_view: &wgpu::TextureView,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        format_i: usize,
        clear: Option<[f32; 4]>,
        scissor: [u32; 4],
        globals: vk::Buffer,
        globals_offset: u32,
        instances: vk::Buffer,
        stops: vk::Buffer,
        arena: &wgpu::Buffer,
        image_decode: &wgpu::Buffer,
        atlas_texture: &wgpu::Texture,
        atlas_view: &wgpu::TextureView,
        dummy_view: &wgpu::TextureView,
        atlas_gen: u64,
        arena_gen: u64,
        atlas_copies: &[InlineAtlasCopy],
        draws: &[FastDraw],
        timestamps: bool,
    ) -> super::FastEncode {
        if timestamps && (self.query_pool.is_none() || self.pending.len() >= FAST_TS_SLOTS as usize)
        {
            return super::FastEncode::Skipped;
        }
        let mut pipes = [vk::Pipeline::null(); 8];
        if draws.len() > pipes.len() {
            return super::FastEncode::Skipped;
        }
        for (dst, draw) in pipes.iter_mut().zip(draws.iter()) {
            let Some(pipe) = self.variant_pipeline(format, format_i, draw.variant) else {
                return super::FastEncode::Skipped;
            };
            *dst = pipe;
        }
        let target_vk = match self.cached_target {
            Some((s, v)) if s == surface_id => v,
            _ => {
                // SAFETY: `target_view` is a live Vulkan texture view.
                let Some(v) = (unsafe {
                    target_view
                        .as_hal::<wgpu::hal::vulkan::Api>()
                        .map(|h| h.raw_handle())
                }) else {
                    return super::FastEncode::Skipped;
                };
                self.cached_target = Some((surface_id, v));
                v
            }
        };
        let atlas_vk = match self.cached_atlas {
            Some((g, v)) if g == atlas_gen => v,
            _ => {
                // SAFETY: `atlas_view` is a live Vulkan texture view.
                let Some(v) = (unsafe {
                    atlas_view
                        .as_hal::<wgpu::hal::vulkan::Api>()
                        .map(|h| h.raw_handle())
                }) else {
                    return super::FastEncode::Skipped;
                };
                self.cached_atlas = Some((atlas_gen, v));
                v
            }
        };
        let dummy_vk = if let Some(v) = self.cached_dummy {
            v
        } else {
            // SAFETY: `dummy_view` lives for the renderer's entire lifetime.
            let Some(v) = (unsafe {
                dummy_view
                    .as_hal::<wgpu::hal::vulkan::Api>()
                    .map(|h| h.raw_handle())
            }) else {
                return super::FastEncode::Skipped;
            };
            self.cached_dummy = Some(v);
            v
        };
        let arena_vk = match self.cached_arena {
            Some((g, b)) if g == arena_gen => b,
            _ => {
                // SAFETY: `arena` is a live Vulkan buffer.
                let Some(b) = (unsafe {
                    arena
                        .as_hal::<wgpu::hal::vulkan::Api>()
                        .map(|h| h.raw_handle())
                }) else {
                    return super::FastEncode::Skipped;
                };
                self.cached_arena = Some((arena_gen, b));
                b
            }
        };
        let decode_vk = if let Some(b) = self.cached_decode {
            b
        } else {
            // SAFETY: `image_decode` lives for the renderer's entire lifetime.
            let Some(b) = (unsafe {
                image_decode
                    .as_hal::<wgpu::hal::vulkan::Api>()
                    .map(|h| h.raw_handle())
            }) else {
                return super::FastEncode::Skipped;
            };
            self.cached_decode = Some(b);
            b
        };
        let atlas_img = if atlas_copies.is_empty() {
            None
        } else {
            let Some(img) = self.resolve_atlas_image(atlas_texture, atlas_gen) else {
                return super::FastEncode::Skipped;
            };
            Some(img)
        };
        let Some(sets) = self.descriptor_sets(
            globals, instances, stops, arena_vk, decode_vk, atlas_vk, dummy_vk, atlas_gen,
            arena_gen,
        ) else {
            return super::FastEncode::Skipped;
        };
        let (ts_slot, reset_range) = self.alloc_ts_slot(timestamps);
        let qp = self.query_pool;
        let layout = self.layout;
        let device = &self.device;
        let render_area = vk::Rect2D {
            offset: vk::Offset2D {
                x: i32::try_from(scissor[0]).unwrap_or(0),
                y: i32::try_from(scissor[1]).unwrap_or(0),
            },
            extent: vk::Extent2D {
                width: scissor[2],
                height: scissor[3],
            },
        };
        // SAFETY: `encoder` is a live Vulkan encoder; target is in
        // `COLOR_ATTACHMENT_OPTIMAL` and atlas/dummy are in `SHADER_READ_ONLY_OPTIMAL`.
        let fast_ok = unsafe {
            encoder.as_hal_mut::<wgpu::hal::vulkan::Api, _, _>(|hal| {
                let hal = hal?;
                let cb = hal.raw_handle();
                let dst_access = if clear.is_some() {
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                } else {
                    vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                };
                let mem_barrier = [vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .dst_access_mask(dst_access)];
                device.cmd_pipeline_barrier(
                    cb,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::DependencyFlags::empty(),
                    &mem_barrier,
                    &[],
                    &[],
                );
                if let (Some(slot), Some(pool)) = (ts_slot, qp) {
                    if let Some((first_q, count_q)) = reset_range {
                        device.cmd_reset_query_pool(cb, pool, first_q, count_q);
                    }
                    device.cmd_write_timestamp(
                        cb,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        pool,
                        slot * 2,
                    );
                }
                if let Some(img) = atlas_img {
                    Self::record_atlas_copies(device, cb, instances, img, atlas_copies);
                }
                let mut color_att_info = vk::RenderingAttachmentInfo::default()
                    .image_view(target_vk)
                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .store_op(vk::AttachmentStoreOp::STORE);
                if let Some(c) = clear {
                    color_att_info = color_att_info
                        .load_op(vk::AttachmentLoadOp::CLEAR)
                        .clear_value(vk::ClearValue {
                            color: vk::ClearColorValue { float32: c },
                        });
                } else {
                    color_att_info = color_att_info.load_op(vk::AttachmentLoadOp::LOAD);
                }
                let color_att = [color_att_info];
                let rendering = vk::RenderingInfo::default()
                    .render_area(render_area)
                    .layer_count(1)
                    .color_attachments(&color_att);
                device.cmd_begin_rendering(cb, &rendering);
                let viewport = [vk::Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: width as f32,
                    height: height as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }];
                device.cmd_set_viewport(cb, 0, &viewport);
                device.cmd_set_scissor(cb, 0, &[render_area]);
                device.cmd_bind_descriptor_sets(
                    cb,
                    vk::PipelineBindPoint::GRAPHICS,
                    layout,
                    0,
                    &sets,
                    &[globals_offset],
                );
                let mut bound: Option<vk::Pipeline> = None;
                for (draw, &pipe) in draws.iter().zip(pipes.iter()) {
                    if draw.instance_count == 0 {
                        continue;
                    }
                    if bound != Some(pipe) {
                        device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
                        bound = Some(pipe);
                    }
                    device.cmd_draw(cb, 6, draw.instance_count, 0, draw.first_instance);
                }
                device.cmd_end_rendering(cb);
                if let (Some(slot), Some(pool)) = (ts_slot, qp) {
                    device.cmd_write_timestamp(
                        cb,
                        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                        pool,
                        slot * 2 + 1,
                    );
                }
                Some(())
            })
        };
        match (fast_ok, ts_slot) {
            (Some(()), Some(slot)) => super::FastEncode::Timed(slot),
            (Some(()), None) => super::FastEncode::Untimed,
            (None, _) => super::FastEncode::Skipped,
        }
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        clippy::cast_precision_loss,
        reason = "single-pass depth-tested coverage-order Vulkan encoding with hoisted waves"
    )]
    pub fn encode_coverage(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        surface_id: SurfaceId,
        target_view: &wgpu::TextureView,
        depth_view: &wgpu::TextureView,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        format_i: usize,
        clear: Option<[f32; 4]>,
        scissor: [u32; 4],
        globals: vk::Buffer,
        globals_offset: u32,
        instances: vk::Buffer,
        stops: vk::Buffer,
        arena: &wgpu::Buffer,
        image_decode: &wgpu::Buffer,
        atlas_texture: &wgpu::Texture,
        atlas_view: &wgpu::TextureView,
        dummy_view: &wgpu::TextureView,
        atlas_gen: u64,
        arena_gen: u64,
        atlas_copies: &[InlineAtlasCopy],
        draws: &[FastCoverageDraw],
        timestamps: bool,
    ) -> super::FastEncode {
        if timestamps && (self.query_pool.is_none() || self.pending.len() >= FAST_TS_SLOTS as usize)
        {
            return super::FastEncode::Skipped;
        }
        let mut pipes = [vk::Pipeline::null(); 32];
        if draws.len() > pipes.len() {
            return super::FastEncode::Skipped;
        }
        for (dst, draw) in pipes.iter_mut().zip(draws.iter()) {
            let Some(pipe) = self.coverage_pipeline(format, format_i, draw.phase) else {
                return super::FastEncode::Skipped;
            };
            *dst = pipe;
        }
        let target_vk = match self.cached_target {
            Some((s, v)) if s == surface_id => v,
            _ => {
                // SAFETY: `target_view` is a live Vulkan texture view.
                let Some(v) = (unsafe {
                    target_view
                        .as_hal::<wgpu::hal::vulkan::Api>()
                        .map(|h| h.raw_handle())
                }) else {
                    return super::FastEncode::Skipped;
                };
                self.cached_target = Some((surface_id, v));
                v
            }
        };
        let depth_vk = match self.cached_depth {
            Some((s, v)) if s == surface_id => v,
            _ => {
                // SAFETY: `depth_view` is a live Vulkan depth attachment view.
                let Some(v) = (unsafe {
                    depth_view
                        .as_hal::<wgpu::hal::vulkan::Api>()
                        .map(|h| h.raw_handle())
                }) else {
                    return super::FastEncode::Skipped;
                };
                self.cached_depth = Some((surface_id, v));
                v
            }
        };
        let atlas_vk = match self.cached_atlas {
            Some((g, v)) if g == atlas_gen => v,
            _ => {
                // SAFETY: `atlas_view` is a live Vulkan texture view.
                let Some(v) = (unsafe {
                    atlas_view
                        .as_hal::<wgpu::hal::vulkan::Api>()
                        .map(|h| h.raw_handle())
                }) else {
                    return super::FastEncode::Skipped;
                };
                self.cached_atlas = Some((atlas_gen, v));
                v
            }
        };
        let dummy_vk = if let Some(v) = self.cached_dummy {
            v
        } else {
            // SAFETY: `dummy_view` lives for the renderer's entire lifetime.
            let Some(v) = (unsafe {
                dummy_view
                    .as_hal::<wgpu::hal::vulkan::Api>()
                    .map(|h| h.raw_handle())
            }) else {
                return super::FastEncode::Skipped;
            };
            self.cached_dummy = Some(v);
            v
        };
        let arena_vk = match self.cached_arena {
            Some((g, b)) if g == arena_gen => b,
            _ => {
                // SAFETY: `arena` is a live Vulkan buffer.
                let Some(b) = (unsafe {
                    arena
                        .as_hal::<wgpu::hal::vulkan::Api>()
                        .map(|h| h.raw_handle())
                }) else {
                    return super::FastEncode::Skipped;
                };
                self.cached_arena = Some((arena_gen, b));
                b
            }
        };
        let decode_vk = if let Some(b) = self.cached_decode {
            b
        } else {
            // SAFETY: `image_decode` lives for the renderer's entire lifetime.
            let Some(b) = (unsafe {
                image_decode
                    .as_hal::<wgpu::hal::vulkan::Api>()
                    .map(|h| h.raw_handle())
            }) else {
                return super::FastEncode::Skipped;
            };
            self.cached_decode = Some(b);
            b
        };
        let atlas_img = if atlas_copies.is_empty() {
            None
        } else {
            let Some(img) = self.resolve_atlas_image(atlas_texture, atlas_gen) else {
                return super::FastEncode::Skipped;
            };
            Some(img)
        };
        let Some(sets) = self.descriptor_sets(
            globals, instances, stops, arena_vk, decode_vk, atlas_vk, dummy_vk, atlas_gen,
            arena_gen,
        ) else {
            return super::FastEncode::Skipped;
        };
        let Some(render_pass) = self.coverage_render_pass(format, format_i, clear.is_some()) else {
            return super::FastEncode::Skipped;
        };
        let Some(framebuffer) =
            self.coverage_framebuffer(target_vk, depth_vk, width, height, format_i, render_pass)
        else {
            return super::FastEncode::Skipped;
        };
        let (ts_slot, reset_range) = self.alloc_ts_slot(timestamps);
        let qp = self.query_pool;
        let layout = self.layout;
        let device = &self.device;
        let render_area = vk::Rect2D {
            offset: vk::Offset2D {
                x: i32::try_from(scissor[0]).unwrap_or(0),
                y: i32::try_from(scissor[1]).unwrap_or(0),
            },
            extent: vk::Extent2D {
                width: scissor[2],
                height: scissor[3],
            },
        };
        // SAFETY: `encoder` is a live Vulkan encoder; target is in
        // `COLOR_ATTACHMENT_OPTIMAL`, depth is in
        // `DEPTH_STENCIL_ATTACHMENT_OPTIMAL`, and atlas/dummy are in
        // `SHADER_READ_ONLY_OPTIMAL`.
        let fast_ok = unsafe {
            encoder.as_hal_mut::<wgpu::hal::vulkan::Api, _, _>(|hal| {
                let hal = hal?;
                let cb = hal.raw_handle();
                let dst_color = if clear.is_some() {
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                } else {
                    vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                };
                let mem_barrier = [vk::MemoryBarrier::default()
                    .src_access_mask(
                        vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                            | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
                    )
                    .dst_access_mask(
                        dst_color
                            | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_READ
                            | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
                    )];
                device.cmd_pipeline_barrier(
                    cb,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                        | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                        | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS,
                    vk::DependencyFlags::empty(),
                    &mem_barrier,
                    &[],
                    &[],
                );
                if let (Some(slot), Some(pool)) = (ts_slot, qp) {
                    if let Some((first_q, count_q)) = reset_range {
                        device.cmd_reset_query_pool(cb, pool, first_q, count_q);
                    }
                    device.cmd_write_timestamp(
                        cb,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        pool,
                        slot * 2,
                    );
                }
                if let Some(img) = atlas_img {
                    Self::record_atlas_copies(device, cb, instances, img, atlas_copies);
                }
                let clear_values = [
                    vk::ClearValue {
                        color: vk::ClearColorValue {
                            float32: clear.unwrap_or([0.0; 4]),
                        },
                    },
                    vk::ClearValue {
                        depth_stencil: vk::ClearDepthStencilValue {
                            depth: 0.0,
                            stencil: 0,
                        },
                    },
                ];
                let rp_begin = vk::RenderPassBeginInfo::default()
                    .render_pass(render_pass)
                    .framebuffer(framebuffer)
                    .render_area(render_area)
                    .clear_values(&clear_values);
                let viewport = [vk::Viewport {
                    x: 0.0,
                    y: height as f32,
                    width: width as f32,
                    height: -(height as f32),
                    min_depth: 0.0,
                    max_depth: 1.0,
                }];
                device.cmd_set_viewport(cb, 0, &viewport);
                device.cmd_set_scissor(cb, 0, &[render_area]);
                device.cmd_begin_render_pass(cb, &rp_begin, vk::SubpassContents::INLINE);
                device.cmd_bind_descriptor_sets(
                    cb,
                    vk::PipelineBindPoint::GRAPHICS,
                    layout,
                    0,
                    &sets,
                    &[globals_offset],
                );
                let mut bound: Option<vk::Pipeline> = None;
                for (draw, &pipe) in draws.iter().zip(pipes.iter()) {
                    if draw.instance_count == 0 {
                        continue;
                    }
                    if bound != Some(pipe) {
                        device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
                        bound = Some(pipe);
                    }
                    device.cmd_draw(
                        cb,
                        draw.vertex_count,
                        draw.instance_count,
                        0,
                        draw.first_instance,
                    );
                }
                device.cmd_end_render_pass(cb);
                if let (Some(slot), Some(pool)) = (ts_slot, qp) {
                    device.cmd_write_timestamp(
                        cb,
                        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                        pool,
                        slot * 2 + 1,
                    );
                }
                Some(())
            })
        };
        match (fast_ok, ts_slot) {
            (Some(()), Some(slot)) => super::FastEncode::Timed(slot),
            (Some(()), None) => super::FastEncode::Untimed,
            (None, _) => super::FastEncode::Skipped,
        }
    }

    pub fn last_submission(&self) -> Option<wgpu::SubmissionIndex> {
        self.pending.back().map(|p| p.submission.clone())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "timestamp record carries frame id, submission, slot, dimensions, format, and ready flag"
    )]
    pub fn record_timing(
        &mut self,
        frame: FrameId,
        submission: wgpu::SubmissionIndex,
        slot: u32,
        width: u32,
        height: u32,
        format: &'static str,
        complete: Arc<AtomicU8>,
    ) {
        self.pending.push_back(PendingTiming {
            frame,
            submission,
            slot,
            width,
            height,
            format,
            complete,
        });
    }

    pub fn drain_timings(
        &mut self,
        period: f64,
        out: &mut Vec<FrameTiming>,
        ready_flags: &mut Vec<Arc<AtomicU8>>,
    ) {
        let Some(pool) = self.query_pool else {
            return;
        };
        while self
            .pending
            .front()
            .is_some_and(|p| p.complete.load(Ordering::Acquire) != 0)
        {
            let p = self.pending.pop_front().expect("checked above");
            let mut ticks = [0u64; 2];
            // SAFETY: GPU submission completed (`complete != 0`), so queries `slot*2..slot*2+2` are ready.
            let gpu_seconds = unsafe {
                self.device.get_query_pool_results(
                    pool,
                    p.slot * 2,
                    &mut ticks,
                    vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
                )
            }
            .ok()
            .and_then(|()| {
                #[expect(clippy::cast_precision_loss)]
                (ticks[1] > ticks[0]).then(|| period * (ticks[1] - ticks[0]) as f64 * 1e-9)
            });
            out.push(FrameTiming {
                frame: p.frame,
                gpu_seconds,
                passes: vec![PassTiming {
                    name: Cow::Borrowed("surface").into_owned(),
                    width: p.width,
                    height: p.height,
                    format: p.format,
                    gpu_seconds,
                }],
            });
            if Arc::strong_count(&p.complete) == 1 && ready_flags.len() < 64 {
                p.complete.store(0, Ordering::Relaxed);
                ready_flags.push(p.complete);
            }
        }
    }
}

impl Drop for VulkanFastPass {
    fn drop(&mut self) {
        let _ = self.owner.poll(wgpu::PollType::wait_indefinitely());
        // SAFETY: `owner` is idle and keeps the logical Vulkan device alive
        // until after `drop` finishes.
        unsafe {
            if let Some(pool) = self.query_pool {
                self.device.destroy_query_pool(pool, None);
            }
            if let Some(pool) = self.glyph_desc_pool {
                self.device.destroy_descriptor_pool(pool, None);
            }
            for pipe in self.glyph_pipes.into_iter().flatten() {
                self.device.destroy_pipeline(pipe, None);
            }
            if let Some(layout) = self.glyph_layout {
                self.device.destroy_pipeline_layout(layout, None);
            }
            if let Some(sl) = self.glyph_set_layout {
                self.device.destroy_descriptor_set_layout(sl, None);
            }
            if let Some(module) = self.glyph_module {
                self.device.destroy_shader_module(module, None);
            }
            self.device.destroy_descriptor_pool(self.desc_pool, None);
            for pipe in self
                .simple
                .into_iter()
                .chain(self.analytic)
                .chain(self.coverage_pipes)
                .flatten()
                .chain(self.simple_replace)
                .chain(self.shadow_pipes)
                .chain(self.gradient_pipes)
                .flatten()
            {
                self.device.destroy_pipeline(pipe, None);
            }
            for fb in self
                .coverage_fbs
                .values()
                .copied()
                .chain(self.retired_fbs.iter().copied())
            {
                self.device.destroy_framebuffer(fb, None);
            }
            for rp in self.coverage_render_passes.into_iter().flatten().flatten() {
                self.device.destroy_render_pass(rp, None);
            }
            self.device.destroy_sampler(self.sampler, None);
            self.device.destroy_pipeline_layout(self.layout, None);
            for sl in self.set_layouts {
                self.device.destroy_descriptor_set_layout(sl, None);
            }
            if let Some(cache) = self.pipeline_cache {
                self.device.destroy_pipeline_cache(cache, None);
            }
            if let Some(module) = self.gradient_module {
                self.device.destroy_shader_module(module, None);
            }
            if let Some(module) = self.shadow_module {
                self.device.destroy_shader_module(module, None);
            }
            if let Some(module) = self.module {
                self.device.destroy_shader_module(module, None);
            }
        }
    }
}

#[cfg(cherenkov_spirv)]
fn create_glyph_fast_resources(
    vk_device: &ash::Device,
) -> Option<(
    vk::ShaderModule,
    vk::DescriptorSetLayout,
    vk::PipelineLayout,
    vk::DescriptorPool,
)> {
    let spirv = shaders::glyph_fast_spirv();
    if spirv.is_empty() || !spirv.len().is_multiple_of(4) {
        return None;
    }
    let words: Vec<u32> = spirv
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&chunk| u32::from_le_bytes(chunk))
        .collect();
    let module_info = vk::ShaderModuleCreateInfo::default().code(&words);
    // SAFETY: `words` is valid SPIR-V compiled by build.rs and `vk_device` is live.
    let module = unsafe { vk_device.create_shader_module(&module_info, None) }.ok()?;
    let Ok(set_layout) = build_set_layout(vk_device, GLYPH_FAST_GROUP0) else {
        // SAFETY: rollback shader module created on `vk_device` above.
        unsafe { vk_device.destroy_shader_module(module, None) };
        return None;
    };
    let set_layouts = [set_layout];
    let layout_info = vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts);
    // SAFETY: `vk_device` and `set_layouts` are live.
    let Ok(layout) = (unsafe { vk_device.create_pipeline_layout(&layout_info, None) }) else {
        // SAFETY: rollback glyph resources created on `vk_device` above.
        unsafe {
            vk_device.destroy_descriptor_set_layout(set_layout, None);
            vk_device.destroy_shader_module(module, None);
        }
        return None;
    };
    let max_sets = u32::try_from(MAX_CACHED_SETS).expect("small constant");
    let pool_sizes = [
        vk::DescriptorPoolSize {
            ty: vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC,
            descriptor_count: max_sets,
        },
        vk::DescriptorPoolSize {
            ty: vk::DescriptorType::STORAGE_BUFFER,
            descriptor_count: max_sets,
        },
        vk::DescriptorPoolSize {
            ty: vk::DescriptorType::SAMPLED_IMAGE,
            descriptor_count: max_sets,
        },
    ];
    let pool_info = vk::DescriptorPoolCreateInfo::default()
        .max_sets(max_sets)
        .pool_sizes(&pool_sizes);
    // SAFETY: `vk_device` is live and `pool_info` has valid positive sizes.
    let Ok(pool) = (unsafe { vk_device.create_descriptor_pool(&pool_info, None) }) else {
        // SAFETY: rollback glyph resources created on `vk_device` above.
        unsafe {
            vk_device.destroy_pipeline_layout(layout, None);
            vk_device.destroy_descriptor_set_layout(set_layout, None);
            vk_device.destroy_shader_module(module, None);
        }
        return None;
    };
    Some((module, set_layout, layout, pool))
}
