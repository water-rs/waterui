//! Direct Metal single-pass encoder for steady-state rect/glyph/convex frames.
//!
//! Bypasses wgpu-core's per-frame `RenderPass` command recording, `UsageScope`
//! tracking, and `MTLRenderPassDescriptor` allocation while still recording
//! onto the `wgpu::CommandEncoder`'s underlying `MTLCommandBuffer` and
//! submitting through `wgpu::Queue::submit` so queue completion semantics stay
//! identical.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use cherenkov::{FrameId, FrameTiming, PassTiming, SurfaceId};
use dispatch2::DispatchData;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSRange, NSString};
use objc2_metal::{
    MTLBlendFactor, MTLBlendOperation, MTLBlitCommandEncoder as _, MTLBuffer, MTLClearColor,
    MTLCommandBuffer, MTLCommandEncoder as _, MTLComputeCommandEncoder as _,
    MTLComputePassDescriptor, MTLComputePipelineState, MTLCounterDontSample,
    MTLCounterSampleBuffer, MTLCounterSampleBufferDescriptor, MTLCounterSamplingPoint,
    MTLCounterSet as _, MTLDevice, MTLLibrary, MTLLoadAction, MTLPixelFormat, MTLPrimitiveType,
    MTLRenderCommandEncoder as _, MTLRenderPassColorAttachmentDescriptor, MTLRenderPassDescriptor,
    MTLRenderPassSampleBufferAttachmentDescriptor, MTLRenderPipelineDescriptor,
    MTLRenderPipelineState, MTLResourceOptions, MTLSamplerAddressMode, MTLSamplerDescriptor,
    MTLSamplerMinMagFilter, MTLSamplerState, MTLScissorRect, MTLSize, MTLStorageMode,
    MTLStoreAction, MTLTexture,
};

use super::{FastDraw, FastVariant, shaders};

const FAST_TS_SLOTS: usize = 64;

struct PendingTiming {
    frame: FrameId,
    submission: wgpu::SubmissionIndex,
    slot: usize,
    width: u32,
    height: u32,
    format: &'static str,
    complete: Arc<AtomicU8>,
}

type MtlPipeline = Retained<ProtocolObject<dyn MTLRenderPipelineState>>;
type MtlComputePipeline = Retained<ProtocolObject<dyn MTLComputePipelineState>>;
pub(super) type MtlTexture = Retained<ProtocolObject<dyn MTLTexture>>;
pub(super) type MtlBuffer = Retained<ProtocolObject<dyn MTLBuffer>>;

/// Native Metal scratch buffers for direct GPU coverage compute encoding.
pub(super) struct MetalCovScratch<'a> {
    pub params: &'a ProtocolObject<dyn MTLBuffer>,
    pub elements: &'a ProtocolObject<dyn MTLBuffer>,
    pub paths: &'a ProtocolObject<dyn MTLBuffer>,
    pub segments: &'a ProtocolObject<dyn MTLBuffer>,
    pub coverage: &'a ProtocolObject<dyn MTLBuffer>,
    pub strokes: &'a ProtocolObject<dyn MTLBuffer>,
    pub args: &'a ProtocolObject<dyn MTLBuffer>,
    pub work: &'a ProtocolObject<dyn MTLBuffer>,
}

/// One prepared GPU coverage compute batch for direct Metal encoding.
pub(super) struct MetalCovBatch<'a> {
    pub params: &'a [u8],
    pub elements: &'a [u8],
    pub strokes: &'a [u8],
    pub paths: &'a [u8],
    pub clear_work_bytes: usize,
    pub element_total: u32,
    pub stroke_total: u32,
    pub seg_total: u32,
    pub strip_total: u32,
    pub tile_total: u32,
    pub path_count: u32,
    pub uses_bins: bool,
    /// `(arena_src_offset, paths_dst_offset)` for continuing row-slice headers (12 bytes each).
    pub seeded_counters: &'a [(u64, u64)],
}

/// Optional arena compaction copy plan for direct Metal blit encoding.
pub(super) struct MetalCovCompaction<'a> {
    pub source: &'a ProtocolObject<dyn MTLBuffer>,
    pub bounce: Option<&'a ProtocolObject<dyn MTLBuffer>>,
    pub copies: &'a [(u64, u64, u64)],
    /// When replacing the arena (non-in-place), hold the old buffer until GPU
    /// completion and mark it `MTLPurgeableState::Empty` before dropping.
    pub retire_source: Option<MtlBuffer>,
}

/// Complete direct Metal GPU coverage prologue plan for one frame.
pub(super) struct MetalCovPrologue<'a> {
    pub arena: &'a ProtocolObject<dyn MTLBuffer>,
    pub draws: &'a ProtocolObject<dyn MTLBuffer>,
    pub compaction: Option<MetalCovCompaction<'a>>,
    pub scratch: Option<MetalCovScratch<'a>>,
    pub batches: &'a [MetalCovBatch<'a>],
    pub draw_args: &'a [u8],
    /// `(draw_record_byte_offset, arena_count_word_byte_offset)` per draw.
    pub draw_count_copies: &'a [(u64, u64)],
    /// Optional 12-byte async header readback `(arena_src_byte_offset, shared_dst, ready_flag)`.
    pub header_readback: Option<(u64, &'a ProtocolObject<dyn MTLBuffer>, Arc<AtomicU8>)>,
    /// Optional completion flag signaled when this command buffer finishes on the GPU.
    pub done_flag: Option<Arc<AtomicU8>>,
    /// Indirect dispatch byte offsets in `args`.
    pub args_tiles: usize,
    pub args_complex_edges: usize,
    pub args_complex_pix: usize,
    /// Draw indirect count offsets within one draw record.
    pub args_partial: u64,
    pub args_normal: u64,
}

struct MetalCovCompute {
    nowg_lib: Retained<ProtocolObject<dyn MTLLibrary>>,
    simd_lib: Option<Retained<ProtocolObject<dyn MTLLibrary>>>,
    use_simd: bool,
    prepare_tiles: MtlComputePipeline,
    prepare_complex: MtlComputePipeline,
    prefix_strips: MtlComputePipeline,
    tile_solve_and_emit: MtlComputePipeline,
    integrate_complex_edges: MtlComputePipeline,
    finalize_complex_pixels: MtlComputePipeline,
    finalize_headers: MtlComputePipeline,
    flatten: Option<MtlComputePipeline>,
    stroke_emit: Option<MtlComputePipeline>,
    emit_fragments_direct: Option<MtlComputePipeline>,
    bin: Option<MtlComputePipeline>,
    prepare_dispatch: Option<MtlComputePipeline>,
    fragment_bins: Option<MtlComputePipeline>,
    compute_desc: Retained<MTLComputePassDescriptor>,
    free_staging: Vec<MtlBuffer>,
    in_flight_staging: VecDeque<(MtlBuffer, Arc<AtomicU8>)>,
}

impl MetalCovCompute {
    fn build_pipe(
        device: &ProtocolObject<dyn MTLDevice>,
        lib: &ProtocolObject<dyn MTLLibrary>,
        name: &str,
    ) -> Option<MtlComputePipeline> {
        let func = lib.newFunctionWithName(&NSString::from_str(name))?;
        device.newComputePipelineStateWithFunction_error(&func).ok()
    }

    fn new(device: &ProtocolObject<dyn MTLDevice>) -> Option<Self> {
        let nowg_bytes = shaders::coverage_nowg_metallib();
        if nowg_bytes.is_empty() {
            return None;
        }
        objc2::rc::autoreleasepool(|_| {
            let nowg_data = DispatchData::from_static_bytes(nowg_bytes);
            let nowg_lib = device.newLibraryWithData_error(&nowg_data).ok()?;

            let simd_bytes = shaders::cov_simd_metallib();
            let simd_pipes = if simd_bytes.is_empty() {
                None
            } else {
                let simd_data = DispatchData::from_static_bytes(simd_bytes);
                device
                    .newLibraryWithData_error(&simd_data)
                    .ok()
                    .and_then(|lib| {
                        let pref = Self::build_pipe(device, &lib, "prefix_strips_simd")?;
                        let solve = Self::build_pipe(device, &lib, "tile_solve_and_emit_simd")?;
                        let prep_cx_hdr =
                            Self::build_pipe(device, &lib, "prepare_complex_and_headers_simd")?;
                        (pref.threadExecutionWidth() == 32 && solve.threadExecutionWidth() == 32)
                            .then_some((lib, pref, solve, prep_cx_hdr))
                    })
            };

            let (use_simd, simd_lib, prefix_strips, tile_solve_and_emit, prepare_complex) =
                if let Some((lib, pref, solve, prep_cx_hdr)) = simd_pipes {
                    (true, Some(lib), pref, solve, prep_cx_hdr)
                } else {
                    (
                        false,
                        None,
                        Self::build_pipe(device, &nowg_lib, "prefix_strips")?,
                        Self::build_pipe(device, &nowg_lib, "tile_solve_and_emit")?,
                        Self::build_pipe(device, &nowg_lib, "prepare_complex")?,
                    )
                };
            let prepare_tiles = Self::build_pipe(device, &nowg_lib, "prepare_tiles")?;

            Some(Self {
                prepare_tiles,
                prepare_complex,
                prefix_strips,
                tile_solve_and_emit,
                integrate_complex_edges: Self::build_pipe(
                    device,
                    &nowg_lib,
                    "integrate_complex_edges",
                )?,
                finalize_complex_pixels: Self::build_pipe(
                    device,
                    &nowg_lib,
                    "finalize_complex_pixels",
                )?,
                finalize_headers: Self::build_pipe(device, &nowg_lib, "finalize_headers")?,
                nowg_lib,
                simd_lib,
                use_simd,
                flatten: None,
                stroke_emit: None,
                emit_fragments_direct: None,
                bin: None,
                prepare_dispatch: None,
                fragment_bins: None,
                compute_desc: MTLComputePassDescriptor::new(),
                free_staging: Vec::new(),
                in_flight_staging: VecDeque::new(),
            })
        })
    }

    fn ensure_optional(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        batches: &[MetalCovBatch<'_>],
    ) -> bool {
        let mut need_flatten = false;
        let mut need_stroke = false;
        let mut need_direct = false;
        let mut need_bins = false;
        for b in batches {
            need_flatten |= b.element_total > 0;
            need_stroke |= b.stroke_total > 0;
            need_bins |= b.uses_bins;
            need_direct |= !b.uses_bins && b.seg_total > 0;
        }
        objc2::rc::autoreleasepool(|_| {
            if need_flatten && self.flatten.is_none() {
                self.flatten = Self::build_pipe(device, &self.nowg_lib, "flatten");
                if self.flatten.is_none() {
                    return false;
                }
            }
            if need_stroke && self.stroke_emit.is_none() {
                self.stroke_emit = Self::build_pipe(device, &self.nowg_lib, "stroke_emit");
                if self.stroke_emit.is_none() {
                    return false;
                }
            }
            if need_direct && self.emit_fragments_direct.is_none() {
                self.emit_fragments_direct = if let Some(simd_lib) = self.simd_lib.as_deref() {
                    Self::build_pipe(device, simd_lib, "emit_fragments_direct_simd")
                        .filter(|p| p.threadExecutionWidth() == 32)
                        .or_else(|| {
                            Self::build_pipe(device, &self.nowg_lib, "emit_fragments_direct")
                        })
                } else {
                    Self::build_pipe(device, &self.nowg_lib, "emit_fragments_direct")
                };
                if self.emit_fragments_direct.is_none() {
                    return false;
                }
            }
            if need_bins {
                if self.bin.is_none() {
                    self.bin = Self::build_pipe(device, &self.nowg_lib, "bin");
                }
                if self.prepare_dispatch.is_none() {
                    self.prepare_dispatch =
                        Self::build_pipe(device, &self.nowg_lib, "prepare_dispatch");
                }
                if self.fragment_bins.is_none() {
                    self.fragment_bins = Self::build_pipe(device, &self.nowg_lib, "fragment_bins");
                }
                if self.bin.is_none()
                    || self.prepare_dispatch.is_none()
                    || self.fragment_bins.is_none()
                {
                    return false;
                }
            }
            true
        })
    }

    fn reclaim_staging(&mut self) {
        while self
            .in_flight_staging
            .front()
            .is_some_and(|(_, done)| done.load(Ordering::Acquire) != 0)
        {
            let (buf, _) = self.in_flight_staging.pop_front().expect("checked above");
            if self.free_staging.len() < 4 {
                self.free_staging.push(buf);
            }
        }
    }

    fn take_staging(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        needed: usize,
    ) -> Option<MtlBuffer> {
        self.reclaim_staging();
        if let Some(pos) = self.free_staging.iter().position(|b| b.length() >= needed) {
            return Some(self.free_staging.swap_remove(pos));
        }
        // Drop undersized free staging buffers when growing so idle memory stays tight.
        self.free_staging.clear();
        let alloc = needed.max(4096).next_multiple_of(4096);
        device.newBufferWithLength_options(alloc, MTLResourceOptions::StorageModeShared)
    }

    fn release_idle_staging(&mut self) {
        self.reclaim_staging();
        // Retain small staging buffers (< 512 KiB) so periodic misses avoid
        // repeated allocation/fault overhead; drop larger staging buffers.
        self.free_staging.retain(|b| b.length() < (512 << 10));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CachedClear {
    Unset,
    Load,
    Clear([u32; 4]),
}

pub(super) struct MetalFastPass {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    library: Retained<ProtocolObject<dyn MTLLibrary>>,
    /// `[rect_only][format_i]` for `vs_main` + `fs_simple[_rect]`.
    simple: [[Option<MtlPipeline>; 4]; 2],
    /// `[rect_only][format_i]` for `vs_painter_analytic` + `fs_partial_analytic[_rect]`.
    analytic: [[Option<MtlPipeline>; 4]; 2],
    /// `[format_i]` for `engine0` `vs_main` + `fs_main` with `Replace` blend (`inline_clear`).
    simple_replace: [Option<MtlPipeline>; 4],
    /// Lazily loaded `engine1` (`Shadow`) metallib and pipelines.
    shadow_library: Option<Retained<ProtocolObject<dyn MTLLibrary>>>,
    shadow_pipes: [Option<MtlPipeline>; 4],
    /// Lazily loaded `engine12` (`Gradient`) metallib and pipelines.
    gradient_library: Option<Retained<ProtocolObject<dyn MTLLibrary>>>,
    gradient_pipes: [Option<MtlPipeline>; 4],
    /// Lazily loaded `cell_fast` (compact 40-byte solid GPU coverage) metallib and pipelines.
    cell_library: Option<Retained<ProtocolObject<dyn MTLLibrary>>>,
    cell_pipes: [Option<MtlPipeline>; 4],
    /// Lazily loaded direct Metal GPU coverage compute pipelines & staging ring.
    cov_compute: Option<MetalCovCompute>,
    glyph_library: Option<Retained<ProtocolObject<dyn MTLLibrary>>>,
    glyph_pipes: [Option<MtlPipeline>; 4],
    sampler: Retained<ProtocolObject<dyn MTLSamplerState>>,
    pass_desc: Retained<MTLRenderPassDescriptor>,
    color_att: Retained<MTLRenderPassColorAttachmentDescriptor>,
    sample_att: Option<Retained<MTLRenderPassSampleBufferAttachmentDescriptor>>,
    last_clear: CachedClear,
    last_timed: Option<bool>,
    cached_target: Option<(SurfaceId, MtlTexture)>,
    cached_atlas: Option<(u64, MtlTexture)>,
    counter_buf: Option<Retained<ProtocolObject<dyn MTLCounterSampleBuffer>>>,
    next_slot: usize,
    pending: VecDeque<PendingTiming>,
}

#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "owned exclusively by GpuRenderer's render thread; never shared concurrently"
)]
// SAFETY: `MetalFastPass` lives exclusively on `GpuRenderer`'s render thread
// and is never shared concurrently across threads.
unsafe impl Send for MetalFastPass {}

const fn mtl_pixel_format(format: wgpu::TextureFormat) -> Option<MTLPixelFormat> {
    match format {
        wgpu::TextureFormat::Rgba16Float => Some(MTLPixelFormat::RGBA16Float),
        wgpu::TextureFormat::Rgba8Unorm => Some(MTLPixelFormat::RGBA8Unorm),
        wgpu::TextureFormat::Rgba8UnormSrgb => Some(MTLPixelFormat::RGBA8Unorm_sRGB),
        _ => None,
    }
}

impl MetalFastPass {
    pub fn new(device: &wgpu::Device, want_timestamps: bool) -> Option<Self> {
        let metallib = shaders::engine0_metallib();
        if metallib.is_empty() {
            return None;
        }
        // SAFETY: `device` is live; `as_hal` returns `None` if not Metal.
        let mtl_dev = unsafe { device.as_hal::<wgpu::hal::metal::Api>() }?
            .raw_device()
            .clone();
        objc2::rc::autoreleasepool(|_| {
            let data = DispatchData::from_static_bytes(metallib);
            let library = mtl_dev.newLibraryWithData_error(&data).ok()?;
            let glyph_metallib = shaders::glyph_fast_metallib();
            let glyph_library = if glyph_metallib.is_empty() {
                None
            } else {
                let g_data = DispatchData::from_static_bytes(glyph_metallib);
                mtl_dev.newLibraryWithData_error(&g_data).ok()
            };

            let sampler_desc = MTLSamplerDescriptor::new();
            sampler_desc.setMinFilter(MTLSamplerMinMagFilter::Linear);
            sampler_desc.setMagFilter(MTLSamplerMinMagFilter::Linear);
            sampler_desc.setSAddressMode(MTLSamplerAddressMode::ClampToEdge);
            sampler_desc.setTAddressMode(MTLSamplerAddressMode::ClampToEdge);
            sampler_desc.setRAddressMode(MTLSamplerAddressMode::ClampToEdge);
            let sampler = mtl_dev.newSamplerStateWithDescriptor(&sampler_desc)?;

            let counter_buf = if want_timestamps
                && mtl_dev.supportsCounterSampling(MTLCounterSamplingPoint::AtStageBoundary)
            {
                mtl_dev.counterSets().and_then(|sets| {
                    let ts_name = NSString::from_str("timestamp");
                    let ts_set = sets.iter().find(|cs| cs.name() == ts_name)?;
                    let desc = MTLCounterSampleBufferDescriptor::new();
                    desc.setStorageMode(MTLStorageMode::Shared);
                    // SAFETY: sample count is nonzero and fits `NSUInteger`.
                    unsafe { desc.setSampleCount(FAST_TS_SLOTS * 2) };
                    desc.setCounterSet(Some(&ts_set));
                    mtl_dev
                        .newCounterSampleBufferWithDescriptor_error(&desc)
                        .ok()
                })
            } else {
                None
            };

            let pass_desc = MTLRenderPassDescriptor::new();
            // SAFETY: color attachment 0 and sample buffer attachment 0 always exist on a fresh descriptor.
            let (color_att, sample_att) = unsafe {
                let color = pass_desc.colorAttachments().objectAtIndexedSubscript(0);
                color.setStoreAction(MTLStoreAction::Store);
                let sba = if counter_buf.is_some() {
                    let sba = pass_desc
                        .sampleBufferAttachments()
                        .objectAtIndexedSubscript(0);
                    sba.setStartOfFragmentSampleIndex(MTLCounterDontSample);
                    sba.setEndOfVertexSampleIndex(MTLCounterDontSample);
                    Some(sba)
                } else {
                    None
                };
                (color, sba)
            };
            Some(Self {
                device: mtl_dev,
                library,
                simple: [const { [None, None, None, None] }; 2],
                analytic: [const { [None, None, None, None] }; 2],
                simple_replace: [None, None, None, None],
                shadow_library: None,
                shadow_pipes: [None, None, None, None],
                gradient_library: None,
                gradient_pipes: [None, None, None, None],
                cell_library: None,
                cell_pipes: [None, None, None, None],
                cov_compute: None,
                glyph_library,
                glyph_pipes: [None, None, None, None],
                sampler,
                pass_desc,
                color_att,
                sample_att,
                last_clear: CachedClear::Unset,
                last_timed: None,
                cached_target: None,
                cached_atlas: None,
                counter_buf,
                next_slot: 0,
                pending: VecDeque::with_capacity(FAST_TS_SLOTS),
            })
        })
    }

    pub fn invalidate_target(&mut self, id: SurfaceId) {
        if self.cached_target.as_ref().is_some_and(|(s, _)| *s == id) {
            self.color_att.setTexture(None);
            self.cached_target = None;
        }
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    fn pipeline(
        &mut self,
        format: wgpu::TextureFormat,
        format_i: usize,
        analytic: bool,
        rect_only: bool,
    ) -> Option<&ProtocolObject<dyn MTLRenderPipelineState>> {
        let r = usize::from(rect_only);
        let slot = if analytic {
            &mut self.analytic[r][format_i]
        } else {
            &mut self.simple[r][format_i]
        };
        if slot.is_none() {
            let pixel_format = mtl_pixel_format(format)?;
            let built = objc2::rc::autoreleasepool(|_| {
                let (vs_name, fs_name) = match (analytic, rect_only) {
                    (true, true) => ("vs_painter_analytic", "fs_partial_analytic_rect"),
                    (true, false) => ("vs_painter_analytic", "fs_partial_analytic"),
                    (false, true) => ("vs_main", "fs_simple_rect"),
                    (false, false) => ("vs_main", "fs_main"),
                };
                let vs = self
                    .library
                    .newFunctionWithName(&NSString::from_str(vs_name))?;
                let fs = self
                    .library
                    .newFunctionWithName(&NSString::from_str(fs_name))?;
                let desc = MTLRenderPipelineDescriptor::new();
                desc.setVertexFunction(Some(&vs));
                desc.setFragmentFunction(Some(&fs));
                // SAFETY: color attachment 0 always exists on a fresh descriptor.
                let color = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
                color.setPixelFormat(pixel_format);
                color.setBlendingEnabled(true);
                color.setSourceRGBBlendFactor(MTLBlendFactor::One);
                color.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
                color.setRgbBlendOperation(MTLBlendOperation::Add);
                color.setSourceAlphaBlendFactor(MTLBlendFactor::One);
                color.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
                color.setAlphaBlendOperation(MTLBlendOperation::Add);
                self.device
                    .newRenderPipelineStateWithDescriptor_error(&desc)
                    .ok()
            })?;
            *slot = Some(built);
        }
        slot.as_deref()
    }

    fn build_standard_pipeline(
        device: &ProtocolObject<dyn MTLDevice>,
        library: &ProtocolObject<dyn MTLLibrary>,
        pixel_format: MTLPixelFormat,
        replace: bool,
    ) -> Option<MtlPipeline> {
        objc2::rc::autoreleasepool(|_| {
            let vs = library.newFunctionWithName(&NSString::from_str("vs_main"))?;
            let fs = library.newFunctionWithName(&NSString::from_str("fs_main"))?;
            let desc = MTLRenderPipelineDescriptor::new();
            desc.setVertexFunction(Some(&vs));
            desc.setFragmentFunction(Some(&fs));
            // SAFETY: color attachment 0 always exists on a fresh descriptor.
            let color = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
            color.setPixelFormat(pixel_format);
            if replace {
                color.setBlendingEnabled(false);
            } else {
                color.setBlendingEnabled(true);
                color.setSourceRGBBlendFactor(MTLBlendFactor::One);
                color.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
                color.setRgbBlendOperation(MTLBlendOperation::Add);
                color.setSourceAlphaBlendFactor(MTLBlendFactor::One);
                color.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
                color.setAlphaBlendOperation(MTLBlendOperation::Add);
            }
            device
                .newRenderPipelineStateWithDescriptor_error(&desc)
                .ok()
        })
    }

    fn ensure_variant_pipeline(
        &mut self,
        format: wgpu::TextureFormat,
        format_i: usize,
        variant: FastVariant,
    ) -> bool {
        let Some(pixel_format) = mtl_pixel_format(format) else {
            return false;
        };
        match variant {
            FastVariant::Simple => self.pipeline(format, format_i, false, false).is_some(),
            FastVariant::SimpleReplace => {
                if self.simple_replace[format_i].is_none() {
                    let Some(built) = Self::build_standard_pipeline(
                        &self.device,
                        &self.library,
                        pixel_format,
                        true,
                    ) else {
                        return false;
                    };
                    self.simple_replace[format_i] = Some(built);
                }
                true
            }
            FastVariant::Shadow => {
                if self.shadow_pipes[format_i].is_none() {
                    if self.shadow_library.is_none() {
                        let bytes = shaders::engine1_metallib();
                        if bytes.is_empty() {
                            return false;
                        }
                        let data = DispatchData::from_static_bytes(bytes);
                        self.shadow_library = self.device.newLibraryWithData_error(&data).ok();
                    }
                    let Some(lib) = self.shadow_library.as_deref() else {
                        return false;
                    };
                    let Some(built) =
                        Self::build_standard_pipeline(&self.device, lib, pixel_format, false)
                    else {
                        return false;
                    };
                    self.shadow_pipes[format_i] = Some(built);
                }
                true
            }
            FastVariant::Gradient => {
                if self.gradient_pipes[format_i].is_none() {
                    if self.gradient_library.is_none() {
                        let bytes = shaders::engine12_metallib();
                        if bytes.is_empty() {
                            return false;
                        }
                        let data = DispatchData::from_static_bytes(bytes);
                        self.gradient_library = self.device.newLibraryWithData_error(&data).ok();
                    }
                    let Some(lib) = self.gradient_library.as_deref() else {
                        return false;
                    };
                    let Some(built) =
                        Self::build_standard_pipeline(&self.device, lib, pixel_format, false)
                    else {
                        return false;
                    };
                    self.gradient_pipes[format_i] = Some(built);
                }
                true
            }
        }
    }

    fn glyph_pipeline(
        &mut self,
        format: wgpu::TextureFormat,
        format_i: usize,
    ) -> Option<&ProtocolObject<dyn MTLRenderPipelineState>> {
        let slot = &mut self.glyph_pipes[format_i];
        if slot.is_none() {
            let library = self.glyph_library.as_deref()?;
            let pixel_format = mtl_pixel_format(format)?;
            let built = objc2::rc::autoreleasepool(|_| {
                let vs = library.newFunctionWithName(&NSString::from_str("vs_main"))?;
                let fs = library.newFunctionWithName(&NSString::from_str("fs_main"))?;
                let desc = MTLRenderPipelineDescriptor::new();
                desc.setVertexFunction(Some(&vs));
                desc.setFragmentFunction(Some(&fs));
                // SAFETY: color attachment 0 always exists on a fresh descriptor.
                let color = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
                color.setPixelFormat(pixel_format);
                color.setBlendingEnabled(true);
                color.setSourceRGBBlendFactor(MTLBlendFactor::One);
                color.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
                color.setRgbBlendOperation(MTLBlendOperation::Add);
                color.setSourceAlphaBlendFactor(MTLBlendFactor::One);
                color.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
                color.setAlphaBlendOperation(MTLBlendOperation::Add);
                self.device
                    .newRenderPipelineStateWithDescriptor_error(&desc)
                    .ok()
            })?;
            *slot = Some(built);
        }
        slot.as_deref()
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "single-pass compact-glyph Metal draw descriptor fields and command encoding"
    )]
    pub fn encode_glyph_fast(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        surface_id: SurfaceId,
        target: &wgpu::Texture,
        format: wgpu::TextureFormat,
        format_i: usize,
        clear: Option<[f32; 4]>,
        globals: &ProtocolObject<dyn MTLBuffer>,
        globals_offset: usize,
        instances: &ProtocolObject<dyn MTLBuffer>,
        atlas: &wgpu::Texture,
        atlas_gen: u64,
        first_instance: usize,
        instance_count: usize,
        timestamps: bool,
    ) -> super::FastEncode {
        if timestamps && (self.counter_buf.is_none() || self.pending.len() >= FAST_TS_SLOTS) {
            return super::FastEncode::Skipped;
        }
        if self.glyph_pipeline(format, format_i).is_none() {
            return super::FastEncode::Skipped;
        }
        let Some(pso) = self.glyph_pipes[format_i].as_deref() else {
            return super::FastEncode::Skipped;
        };
        let ts_slot = if timestamps {
            let slot = self.next_slot;
            self.next_slot = (slot + 1) % FAST_TS_SLOTS;
            Some(slot)
        } else {
            None
        };
        let target_changed = self
            .cached_target
            .as_ref()
            .is_none_or(|(s, _)| *s != surface_id);
        if target_changed {
            // SAFETY: `target` is a live Metal texture; the `as_hal` guard drops immediately.
            let mtl = unsafe {
                target
                    .as_hal::<wgpu::hal::metal::Api>()
                    .map(|h| Retained::retain(std::ptr::from_ref(h.raw_handle()).cast_mut()))
            }
            .flatten();
            self.cached_target = mtl.map(|t| (surface_id, t));
        }
        let Some((_, target_mtl)) = self.cached_target.as_ref() else {
            return super::FastEncode::Skipped;
        };
        if target_changed {
            self.color_att.setTexture(Some(target_mtl.as_ref()));
        }
        if self
            .cached_atlas
            .as_ref()
            .is_none_or(|(g, _)| *g != atlas_gen)
        {
            // SAFETY: `atlas` is a live Metal texture; the `as_hal` guard drops immediately.
            let mtl = unsafe {
                atlas
                    .as_hal::<wgpu::hal::metal::Api>()
                    .map(|h| Retained::retain(std::ptr::from_ref(h.raw_handle()).cast_mut()))
            }
            .flatten();
            self.cached_atlas = mtl.map(|t| (atlas_gen, t));
        }
        let Some((_, atlas_mtl)) = self.cached_atlas.as_ref() else {
            return super::FastEncode::Skipped;
        };
        let atlas_mtl = atlas_mtl.as_ref();
        // SAFETY: `target_mtl`, `atlas_mtl`, and `encoder` are live Metal objects.
        let fast_ok = unsafe {
            encoder.as_hal_mut::<wgpu::hal::metal::Api, _, _>(|hal| {
                let hal = hal?;
                let cmd_buf = hal.raw_command_buffer()?;
                objc2::rc::autoreleasepool(|_| {
                    let clear_state = match clear {
                        Some([r, g, b, a]) => {
                            CachedClear::Clear([r.to_bits(), g.to_bits(), b.to_bits(), a.to_bits()])
                        }
                        None => CachedClear::Load,
                    };
                    if self.last_clear != clear_state {
                        if let Some([r, g, b, a]) = clear {
                            self.color_att.setLoadAction(MTLLoadAction::Clear);
                            self.color_att.setClearColor(MTLClearColor {
                                red: f64::from(r),
                                green: f64::from(g),
                                blue: f64::from(b),
                                alpha: f64::from(a),
                            });
                        } else {
                            self.color_att.setLoadAction(MTLLoadAction::Load);
                        }
                        self.last_clear = clear_state;
                    }

                    if let (Some(slot), Some(csb), Some(sba)) = (
                        ts_slot,
                        self.counter_buf.as_deref(),
                        self.sample_att.as_deref(),
                    ) {
                        if self.last_timed != Some(true) {
                            sba.setSampleBuffer(Some(csb));
                            self.last_timed = Some(true);
                        }
                        sba.setStartOfVertexSampleIndex(slot * 2);
                        sba.setEndOfFragmentSampleIndex(slot * 2 + 1);
                    } else if let Some(sba) = self.sample_att.as_deref()
                        && self.last_timed != Some(false)
                    {
                        sba.setSampleBuffer(None);
                        self.last_timed = Some(false);
                    }

                    let enc = cmd_buf.renderCommandEncoderWithDescriptor(&self.pass_desc)?;
                    enc.setRenderPipelineState(pso);
                    let v_bufs: [*const ProtocolObject<dyn MTLBuffer>; 2] = [globals, instances];
                    let v_offs: [usize; 2] = [globals_offset, 0];
                    enc.setVertexBuffers_offsets_withRange(
                        NonNull::new_unchecked(v_bufs.as_ptr().cast_mut()),
                        NonNull::new_unchecked(v_offs.as_ptr().cast_mut()),
                        NSRange::new(0, 2),
                    );
                    enc.setVertexTexture_atIndex(Some(atlas_mtl), 0);
                    enc.setFragmentTexture_atIndex(Some(atlas_mtl), 0);
                    enc.setFragmentSamplerState_atIndex(Some(&self.sampler), 0);
                    if instance_count > 0 {
                        enc.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                            MTLPrimitiveType::TriangleStrip,
                            0,
                            4,
                            instance_count,
                            first_instance,
                        );
                    }
                    enc.endEncoding();
                    Some(())
                })
            })
        };
        match (fast_ok, ts_slot) {
            (Some(()), Some(slot)) => {
                super::FastEncode::Timed(u32::try_from(slot).expect("slot fits u32"))
            }
            (Some(()), None) => super::FastEncode::Untimed,
            (None, _) => super::FastEncode::Skipped,
        }
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "single-pass Metal draw descriptor fields and command encoding"
    )]
    pub fn encode(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        surface_id: SurfaceId,
        target: &wgpu::Texture,
        format: wgpu::TextureFormat,
        format_i: usize,
        clear: Option<[f32; 4]>,
        globals: &ProtocolObject<dyn MTLBuffer>,
        globals_offset: usize,
        instances: &ProtocolObject<dyn MTLBuffer>,
        stops: &ProtocolObject<dyn MTLBuffer>,
        atlas: &wgpu::Texture,
        atlas_gen: u64,
        analytic: bool,
        rect_only: bool,
        vertex_count: usize,
        first_instance: usize,
        instance_count: usize,
        timestamps: bool,
    ) -> super::FastEncode {
        if timestamps && (self.counter_buf.is_none() || self.pending.len() >= FAST_TS_SLOTS) {
            return super::FastEncode::Skipped;
        }
        if self
            .pipeline(format, format_i, analytic, rect_only)
            .is_none()
        {
            return super::FastEncode::Skipped;
        }
        let r = usize::from(rect_only);
        let Some(pso) = (if analytic {
            self.analytic[r][format_i].as_deref()
        } else {
            self.simple[r][format_i].as_deref()
        }) else {
            return super::FastEncode::Skipped;
        };
        let ts_slot = if timestamps {
            let slot = self.next_slot;
            self.next_slot = (slot + 1) % FAST_TS_SLOTS;
            Some(slot)
        } else {
            None
        };
        let target_changed = self
            .cached_target
            .as_ref()
            .is_none_or(|(s, _)| *s != surface_id);
        if target_changed {
            // SAFETY: `target` is a live Metal texture; the `as_hal` guard drops immediately.
            let mtl = unsafe {
                target
                    .as_hal::<wgpu::hal::metal::Api>()
                    .map(|h| Retained::retain(std::ptr::from_ref(h.raw_handle()).cast_mut()))
            }
            .flatten();
            self.cached_target = mtl.map(|t| (surface_id, t));
        }
        let Some((_, target_mtl)) = self.cached_target.as_ref() else {
            return super::FastEncode::Skipped;
        };
        if target_changed {
            self.color_att.setTexture(Some(target_mtl.as_ref()));
        }
        if self
            .cached_atlas
            .as_ref()
            .is_none_or(|(g, _)| *g != atlas_gen)
        {
            // SAFETY: `atlas` is a live Metal texture; the `as_hal` guard drops immediately.
            let mtl = unsafe {
                atlas
                    .as_hal::<wgpu::hal::metal::Api>()
                    .map(|h| Retained::retain(std::ptr::from_ref(h.raw_handle()).cast_mut()))
            }
            .flatten();
            self.cached_atlas = mtl.map(|t| (atlas_gen, t));
        }
        let Some((_, atlas_mtl)) = self.cached_atlas.as_ref() else {
            return super::FastEncode::Skipped;
        };
        let atlas_mtl = atlas_mtl.as_ref();
        // SAFETY: `target_mtl`, `atlas_mtl`, and `encoder` are live Metal objects.
        let fast_ok = unsafe {
            encoder.as_hal_mut::<wgpu::hal::metal::Api, _, _>(|hal| {
                let hal = hal?;
                let cmd_buf = hal.raw_command_buffer()?;
                objc2::rc::autoreleasepool(|_| {
                    let clear_state = match clear {
                        Some([r, g, b, a]) => {
                            CachedClear::Clear([r.to_bits(), g.to_bits(), b.to_bits(), a.to_bits()])
                        }
                        None => CachedClear::Load,
                    };
                    if self.last_clear != clear_state {
                        if let Some([r, g, b, a]) = clear {
                            self.color_att.setLoadAction(MTLLoadAction::Clear);
                            self.color_att.setClearColor(MTLClearColor {
                                red: f64::from(r),
                                green: f64::from(g),
                                blue: f64::from(b),
                                alpha: f64::from(a),
                            });
                        } else {
                            self.color_att.setLoadAction(MTLLoadAction::Load);
                        }
                        self.last_clear = clear_state;
                    }

                    if let (Some(slot), Some(csb), Some(sba)) = (
                        ts_slot,
                        self.counter_buf.as_deref(),
                        self.sample_att.as_deref(),
                    ) {
                        if self.last_timed != Some(true) {
                            sba.setSampleBuffer(Some(csb));
                            self.last_timed = Some(true);
                        }
                        sba.setStartOfVertexSampleIndex(slot * 2);
                        sba.setEndOfFragmentSampleIndex(slot * 2 + 1);
                    } else if let Some(sba) = self.sample_att.as_deref()
                        && self.last_timed != Some(false)
                    {
                        sba.setSampleBuffer(None);
                        self.last_timed = Some(false);
                    }

                    let enc = cmd_buf.renderCommandEncoderWithDescriptor(&self.pass_desc)?;
                    enc.setRenderPipelineState(pso);
                    let v_bufs: [*const ProtocolObject<dyn MTLBuffer>; 2] = [globals, instances];
                    let v_offs: [usize; 2] = [globals_offset, 0];
                    enc.setVertexBuffers_offsets_withRange(
                        NonNull::new_unchecked(v_bufs.as_ptr().cast_mut()),
                        NonNull::new_unchecked(v_offs.as_ptr().cast_mut()),
                        NSRange::new(0, 2),
                    );
                    let f_bufs: [*const ProtocolObject<dyn MTLBuffer>; 3] =
                        [globals, instances, stops];
                    let f_offs: [usize; 3] = [globals_offset, 0, 0];
                    enc.setFragmentBuffers_offsets_withRange(
                        NonNull::new_unchecked(f_bufs.as_ptr().cast_mut()),
                        NonNull::new_unchecked(f_offs.as_ptr().cast_mut()),
                        NSRange::new(0, 3),
                    );
                    enc.setFragmentTexture_atIndex(Some(atlas_mtl), 0);
                    enc.setFragmentSamplerState_atIndex(Some(&self.sampler), 0);
                    let prim = if analytic {
                        MTLPrimitiveType::TriangleStrip
                    } else {
                        MTLPrimitiveType::Triangle
                    };
                    if instance_count > 0 {
                        enc.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                            prim,
                            0,
                            vertex_count,
                            instance_count,
                            first_instance,
                        );
                    }
                    enc.endEncoding();
                    Some(())
                })
            })
        };
        match (fast_ok, ts_slot) {
            (Some(()), Some(slot)) => {
                super::FastEncode::Timed(u32::try_from(slot).expect("slot fits u32"))
            }
            (Some(()), None) => super::FastEncode::Untimed,
            (None, _) => super::FastEncode::Skipped,
        }
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "single-pass multi-range Metal draw descriptor fields and command encoding"
    )]
    pub fn encode_multi(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        surface_id: SurfaceId,
        target: &wgpu::Texture,
        format: wgpu::TextureFormat,
        format_i: usize,
        clear: Option<[f32; 4]>,
        scissor: [u32; 4],
        apply_scissor: bool,
        globals: &ProtocolObject<dyn MTLBuffer>,
        globals_offset: usize,
        instances: &ProtocolObject<dyn MTLBuffer>,
        stops: &ProtocolObject<dyn MTLBuffer>,
        atlas: &wgpu::Texture,
        atlas_gen: u64,
        draws: &[FastDraw],
        timestamps: bool,
    ) -> super::FastEncode {
        if timestamps && (self.counter_buf.is_none() || self.pending.len() >= FAST_TS_SLOTS) {
            return super::FastEncode::Skipped;
        }
        for draw in draws {
            if !self.ensure_variant_pipeline(format, format_i, draw.variant) {
                return super::FastEncode::Skipped;
            }
        }
        let ts_slot = if timestamps {
            let slot = self.next_slot;
            self.next_slot = (slot + 1) % FAST_TS_SLOTS;
            Some(slot)
        } else {
            None
        };
        let target_changed = self
            .cached_target
            .as_ref()
            .is_none_or(|(s, _)| *s != surface_id);
        if target_changed {
            // SAFETY: `target` is a live Metal texture; the `as_hal` guard drops immediately.
            let mtl = unsafe {
                target
                    .as_hal::<wgpu::hal::metal::Api>()
                    .map(|h| Retained::retain(std::ptr::from_ref(h.raw_handle()).cast_mut()))
            }
            .flatten();
            self.cached_target = mtl.map(|t| (surface_id, t));
        }
        let Some((_, target_mtl)) = self.cached_target.as_ref() else {
            return super::FastEncode::Skipped;
        };
        if target_changed {
            self.color_att.setTexture(Some(target_mtl.as_ref()));
        }
        if self
            .cached_atlas
            .as_ref()
            .is_none_or(|(g, _)| *g != atlas_gen)
        {
            // SAFETY: `atlas` is a live Metal texture; the `as_hal` guard drops immediately.
            let mtl = unsafe {
                atlas
                    .as_hal::<wgpu::hal::metal::Api>()
                    .map(|h| Retained::retain(std::ptr::from_ref(h.raw_handle()).cast_mut()))
            }
            .flatten();
            self.cached_atlas = mtl.map(|t| (atlas_gen, t));
        }
        let Some((_, atlas_mtl)) = self.cached_atlas.as_ref() else {
            return super::FastEncode::Skipped;
        };
        let atlas_mtl = atlas_mtl.as_ref();
        let simple_pso = self.simple[0][format_i].as_deref();
        let replace_pso = self.simple_replace[format_i].as_deref();
        let shadow_pso = self.shadow_pipes[format_i].as_deref();
        let gradient_pso = self.gradient_pipes[format_i].as_deref();
        let pso_for = |variant| match variant {
            FastVariant::Simple => simple_pso,
            FastVariant::SimpleReplace => replace_pso,
            FastVariant::Shadow => shadow_pso,
            FastVariant::Gradient => gradient_pso,
        };
        // SAFETY: `target_mtl`, `atlas_mtl`, and `encoder` are live Metal objects.
        let fast_ok = unsafe {
            encoder.as_hal_mut::<wgpu::hal::metal::Api, _, _>(|hal| {
                let hal = hal?;
                let cmd_buf = hal.raw_command_buffer()?;
                objc2::rc::autoreleasepool(|_| {
                    let clear_state = match clear {
                        Some([r, g, b, a]) => {
                            CachedClear::Clear([r.to_bits(), g.to_bits(), b.to_bits(), a.to_bits()])
                        }
                        None => CachedClear::Load,
                    };
                    if self.last_clear != clear_state {
                        if let Some([r, g, b, a]) = clear {
                            self.color_att.setLoadAction(MTLLoadAction::Clear);
                            self.color_att.setClearColor(MTLClearColor {
                                red: f64::from(r),
                                green: f64::from(g),
                                blue: f64::from(b),
                                alpha: f64::from(a),
                            });
                        } else {
                            self.color_att.setLoadAction(MTLLoadAction::Load);
                        }
                        self.last_clear = clear_state;
                    }

                    if let (Some(slot), Some(csb), Some(sba)) = (
                        ts_slot,
                        self.counter_buf.as_deref(),
                        self.sample_att.as_deref(),
                    ) {
                        if self.last_timed != Some(true) {
                            sba.setSampleBuffer(Some(csb));
                            self.last_timed = Some(true);
                        }
                        sba.setStartOfVertexSampleIndex(slot * 2);
                        sba.setEndOfFragmentSampleIndex(slot * 2 + 1);
                    } else if let Some(sba) = self.sample_att.as_deref()
                        && self.last_timed != Some(false)
                    {
                        sba.setSampleBuffer(None);
                        self.last_timed = Some(false);
                    }

                    let enc = cmd_buf.renderCommandEncoderWithDescriptor(&self.pass_desc)?;
                    if apply_scissor {
                        enc.setScissorRect(MTLScissorRect {
                            x: scissor[0] as usize,
                            y: scissor[1] as usize,
                            width: scissor[2] as usize,
                            height: scissor[3] as usize,
                        });
                    }
                    let v_bufs: [*const ProtocolObject<dyn MTLBuffer>; 2] = [globals, instances];
                    let v_offs: [usize; 2] = [globals_offset, 0];
                    enc.setVertexBuffers_offsets_withRange(
                        NonNull::new_unchecked(v_bufs.as_ptr().cast_mut()),
                        NonNull::new_unchecked(v_offs.as_ptr().cast_mut()),
                        NSRange::new(0, 2),
                    );
                    let f_bufs: [*const ProtocolObject<dyn MTLBuffer>; 3] =
                        [globals, instances, stops];
                    let f_offs: [usize; 3] = [globals_offset, 0, 0];
                    enc.setFragmentBuffers_offsets_withRange(
                        NonNull::new_unchecked(f_bufs.as_ptr().cast_mut()),
                        NonNull::new_unchecked(f_offs.as_ptr().cast_mut()),
                        NSRange::new(0, 3),
                    );
                    enc.setFragmentTexture_atIndex(Some(atlas_mtl), 0);
                    enc.setFragmentSamplerState_atIndex(Some(&self.sampler), 0);
                    let mut bound: Option<FastVariant> = None;
                    for draw in draws {
                        if draw.instance_count == 0 {
                            continue;
                        }
                        if bound != Some(draw.variant) {
                            let pso = pso_for(draw.variant)?;
                            enc.setRenderPipelineState(pso);
                            bound = Some(draw.variant);
                        }
                        enc.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                            MTLPrimitiveType::Triangle,
                            0,
                            6,
                            draw.instance_count as usize,
                            draw.first_instance as usize,
                        );
                    }
                    enc.endEncoding();
                    Some(())
                })
            })
        };
        match (fast_ok, ts_slot) {
            (Some(()), Some(slot)) => {
                super::FastEncode::Timed(u32::try_from(slot).expect("slot fits u32"))
            }
            (Some(()), None) => super::FastEncode::Untimed,
            (None, _) => super::FastEncode::Skipped,
        }
    }

    fn cell_pipeline(
        &mut self,
        format: wgpu::TextureFormat,
        format_i: usize,
    ) -> Option<&ProtocolObject<dyn MTLRenderPipelineState>> {
        if self.cell_pipes[format_i].is_none() {
            let pixel_format = mtl_pixel_format(format)?;
            if self.cell_library.is_none() {
                let bytes = shaders::cell_fast_metallib();
                if bytes.is_empty() {
                    return None;
                }
                let data = DispatchData::from_static_bytes(bytes);
                self.cell_library = self.device.newLibraryWithData_error(&data).ok();
            }
            let lib = self.cell_library.as_deref()?;
            let built = objc2::rc::autoreleasepool(|_| {
                let vs = lib.newFunctionWithName(&NSString::from_str("vs_main"))?;
                let fs = lib.newFunctionWithName(&NSString::from_str("fs_main"))?;
                let desc = MTLRenderPipelineDescriptor::new();
                desc.setVertexFunction(Some(&vs));
                desc.setFragmentFunction(Some(&fs));
                // SAFETY: color attachment 0 always exists on a fresh descriptor.
                let color = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
                color.setPixelFormat(pixel_format);
                color.setBlendingEnabled(true);
                color.setSourceRGBBlendFactor(MTLBlendFactor::One);
                color.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
                color.setRgbBlendOperation(MTLBlendOperation::Add);
                color.setSourceAlphaBlendFactor(MTLBlendFactor::One);
                color.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
                color.setAlphaBlendOperation(MTLBlendOperation::Add);
                self.device
                    .newRenderPipelineStateWithDescriptor_error(&desc)
                    .ok()
            })?;
            self.cell_pipes[format_i] = Some(built);
        }
        self.cell_pipes[format_i].as_deref()
    }

    pub fn release_cov_staging(&mut self) {
        if let Some(cov) = self.cov_compute.as_mut() {
            cov.release_idle_staging();
        }
    }

    pub fn create_shared_buffer(&self, len: usize) -> Option<MtlBuffer> {
        self.device
            .newBufferWithLength_options(len.max(16), MTLResourceOptions::StorageModeShared)
    }

    #[expect(
        clippy::too_many_lines,
        clippy::cast_possible_truncation,
        reason = "direct Metal GPU coverage blit + compute prologue command encoding on 64-bit Apple targets"
    )]
    pub fn encode_gpu_cov_prologue(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        plan: &MetalCovPrologue<'_>,
        timestamps: bool,
    ) -> super::FastEncode {
        if timestamps && (self.counter_buf.is_none() || self.pending.len() >= FAST_TS_SLOTS) {
            return super::FastEncode::Skipped;
        }
        if !plan.batches.is_empty() {
            if self.cov_compute.is_none() {
                self.cov_compute = MetalCovCompute::new(&self.device);
            }
            let Some(cov) = self.cov_compute.as_mut() else {
                return super::FastEncode::Skipped;
            };
            if !cov.ensure_optional(&self.device, plan.batches) {
                return super::FastEncode::Skipped;
            }
        } else if self.cov_compute.is_none() {
            // Even compaction/draw-args-only frames need the staging helper;
            // allocate a lightweight staging buffer directly below if needed.
        }

        let mut total_stage = 0usize;
        for b in plan.batches {
            total_stage += b.params.len().next_multiple_of(16);
            total_stage += b.elements.len().next_multiple_of(16);
            total_stage += b.strokes.len().next_multiple_of(16);
            total_stage += b.paths.len().next_multiple_of(16);
        }
        total_stage += plan.draw_args.len().next_multiple_of(16);

        let staging_buf = if total_stage > 0 {
            if let Some(cov) = self.cov_compute.as_mut() {
                let Some(buf) = cov.take_staging(&self.device, total_stage) else {
                    return super::FastEncode::Skipped;
                };
                Some(buf)
            } else {
                let alloc = total_stage.max(4096).next_multiple_of(4096);
                let Some(buf) = self
                    .device
                    .newBufferWithLength_options(alloc, MTLResourceOptions::StorageModeShared)
                else {
                    return super::FastEncode::Skipped;
                };
                Some(buf)
            }
        } else {
            None
        };

        let ts_slot = if timestamps && !plan.batches.is_empty() {
            let slot = self.next_slot;
            self.next_slot = (slot + 1) % FAST_TS_SLOTS;
            Some(slot)
        } else {
            None
        };

        let staging_flag = staging_buf.as_ref().map(|_| Arc::new(AtomicU8::new(0)));
        let header_flag = plan.header_readback.as_ref().map(|(_, _, f)| Arc::clone(f));
        let done_flag = plan.done_flag.clone();
        let retire_source = plan
            .compaction
            .as_ref()
            .and_then(|c| c.retire_source.clone());

        let cov_compute = self.cov_compute.as_ref();
        let counter_buf = self.counter_buf.as_deref();

        // SAFETY: all Metal buffers and `encoder` are live for this call.
        let ok = unsafe {
            encoder.as_hal_mut::<wgpu::hal::metal::Api, _, _>(|hal| {
                let hal = hal?;
                let cmd_buf = hal.raw_command_buffer()?;
                objc2::rc::autoreleasepool(|_| {
                    let stage_ptr = staging_buf
                        .as_ref()
                        .map(|b| b.contents().as_ptr().cast::<u8>());
                    let mut stage_off = 0usize;
                    let mut stage_bytes = |bytes: &[u8]| -> usize {
                        let off = stage_off;
                        if !bytes.is_empty() {
                            let dst = stage_ptr.expect("staging buffer allocated").add(off);
                            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
                            stage_off += bytes.len().next_multiple_of(16);
                        }
                        off
                    };

                    if let Some(comp) = &plan.compaction {
                        let blit = cmd_buf.blitCommandEncoder()?;
                        if let Some(bounce) = comp.bounce {
                            let mut bounce_off = 0u64;
                            for &(src, _, len) in comp.copies {
                                if len > 0 {
                                    blit.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(
                                        comp.source,
                                        src as usize,
                                        bounce,
                                        bounce_off as usize,
                                        len as usize,
                                    );
                                    bounce_off += len;
                                }
                            }
                            let mut read_off = 0u64;
                            for &(_, dst, len) in comp.copies {
                                if len > 0 {
                                    blit.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(
                                        bounce,
                                        read_off as usize,
                                        plan.arena,
                                        dst as usize,
                                        len as usize,
                                    );
                                    read_off += len;
                                }
                            }
                        } else {
                            for &(src, dst, len) in comp.copies {
                                if len > 0 {
                                    blit.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(
                                        comp.source,
                                        src as usize,
                                        plan.arena,
                                        dst as usize,
                                        len as usize,
                                    );
                                }
                            }
                        }
                        blit.endEncoding();
                    }

                    if !plan.batches.is_empty() {
                        let scratch = plan.scratch.as_ref()?;
                        let cov = cov_compute?;
                        let stage_mtl = staging_buf.as_deref()?;
                        let bufs: [*const ProtocolObject<dyn MTLBuffer>; 9] = [
                            scratch.params,
                            scratch.elements,
                            scratch.paths,
                            scratch.segments,
                            scratch.coverage,
                            plan.arena,
                            scratch.work,
                            scratch.strokes,
                            scratch.args,
                        ];
                        let offs: [usize; 9] = [0; 9];
                        let tg64 = MTLSize {
                            width: 64,
                            height: 1,
                            depth: 1,
                        };
                        let tg32 = MTLSize {
                            width: 32,
                            height: 1,
                            depth: 1,
                        };
                        let one_group = MTLSize {
                            width: 1,
                            height: 1,
                            depth: 1,
                        };
                        let dispatch_1d =
                            |enc: &ProtocolObject<dyn objc2_metal::MTLComputeCommandEncoder>,
                             n: u32,
                             wg: u32| {
                                let groups = n.div_ceil(wg);
                                let tg = if wg == 32 { tg32 } else { tg64 };
                                enc.dispatchThreadgroups_threadsPerThreadgroup(
                                    MTLSize {
                                        width: groups.min(256) as usize,
                                        height: groups.div_ceil(256) as usize,
                                        depth: 1,
                                    },
                                    tg,
                                );
                            };

                        let last_batch = plan.batches.len() - 1;
                        for (index, b) in plan.batches.iter().enumerate() {
                            let blit = cmd_buf.blitCommandEncoder()?;
                            let copy_staged = |bytes: &[u8],
                                               off: usize,
                                               dst: &ProtocolObject<dyn MTLBuffer>| {
                                if !bytes.is_empty() {
                                    blit.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(
                                        stage_mtl,
                                        off,
                                        dst,
                                        0,
                                        bytes.len(),
                                    );
                                }
                            };
                            let params_off = stage_bytes(b.params);
                            copy_staged(b.params, params_off, scratch.params);
                            let elems_off = stage_bytes(b.elements);
                            copy_staged(b.elements, elems_off, scratch.elements);
                            let strokes_off = stage_bytes(b.strokes);
                            copy_staged(b.strokes, strokes_off, scratch.strokes);
                            let paths_off = stage_bytes(b.paths);
                            copy_staged(b.paths, paths_off, scratch.paths);
                            if b.clear_work_bytes > 0 {
                                blit.fillBuffer_range_value(
                                    scratch.work,
                                    NSRange::new(0, b.clear_work_bytes),
                                    0,
                                );
                            }
                            for &(src, dst) in b.seeded_counters {
                                blit.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(
                                    plan.arena,
                                    src as usize,
                                    scratch.paths,
                                    dst as usize,
                                    12,
                                );
                            }
                            blit.endEncoding();

                            let enc = if let (Some(slot), Some(csb)) = (ts_slot, counter_buf)
                                && (index == 0 || index == last_batch)
                            {
                                let sba = cov
                                    .compute_desc
                                    .sampleBufferAttachments()
                                    .objectAtIndexedSubscript(0);
                                sba.setSampleBuffer(Some(csb));
                                sba.setStartOfEncoderSampleIndex(if index == 0 {
                                    slot * 2
                                } else {
                                    MTLCounterDontSample
                                });
                                sba.setEndOfEncoderSampleIndex(if index == last_batch {
                                    slot * 2 + 1
                                } else {
                                    MTLCounterDontSample
                                });
                                cmd_buf.computeCommandEncoderWithDescriptor(&cov.compute_desc)?
                            } else {
                                cmd_buf.computeCommandEncoder()?
                            };

                            enc.setBuffers_offsets_withRange(
                                NonNull::new_unchecked(bufs.as_ptr().cast_mut()),
                                NonNull::new_unchecked(offs.as_ptr().cast_mut()),
                                NSRange::new(0, 9),
                            );
                            if b.element_total > 0 {
                                enc.setComputePipelineState(cov.flatten.as_deref()?);
                                dispatch_1d(&enc, b.element_total, 64);
                            }
                            if b.stroke_total > 0 {
                                enc.setComputePipelineState(cov.stroke_emit.as_deref()?);
                                dispatch_1d(&enc, b.stroke_total, 64);
                            }
                            if b.uses_bins {
                                enc.setComputePipelineState(cov.bin.as_deref()?);
                                dispatch_1d(&enc, b.seg_total.div_ceil(8), 64);
                                enc.setComputePipelineState(cov.prepare_dispatch.as_deref()?);
                                enc.dispatchThreadgroups_threadsPerThreadgroup(one_group, tg64);
                                enc.setComputePipelineState(cov.fragment_bins.as_deref()?);
                                enc.dispatchThreadgroupsWithIndirectBuffer_indirectBufferOffset_threadsPerThreadgroup(
                                    scratch.args,
                                    0,
                                    tg64,
                                );
                            } else if b.seg_total > 0 {
                                enc.setComputePipelineState(cov.emit_fragments_direct.as_deref()?);
                                dispatch_1d(&enc, b.seg_total, 64);
                            }
                            if b.strip_total > 0 {
                                enc.setComputePipelineState(&cov.prefix_strips);
                                if cov.use_simd {
                                    let groups = b.strip_total.div_ceil(2);
                                    enc.dispatchThreadgroups_threadsPerThreadgroup(
                                        MTLSize {
                                            width: groups.min(256) as usize,
                                            height: groups.div_ceil(256) as usize,
                                            depth: 1,
                                        },
                                        tg64,
                                    );
                                } else {
                                    dispatch_1d(&enc, b.strip_total, 32);
                                }
                            }
                            if b.tile_total > 0 {
                                enc.setComputePipelineState(&cov.prepare_tiles);
                                enc.dispatchThreadgroups_threadsPerThreadgroup(one_group, tg64);
                                enc.setComputePipelineState(&cov.tile_solve_and_emit);
                                enc.dispatchThreadgroupsWithIndirectBuffer_indirectBufferOffset_threadsPerThreadgroup(
                                    scratch.args,
                                    plan.args_tiles,
                                    tg64,
                                );
                                enc.setComputePipelineState(&cov.prepare_complex);
                                enc.dispatchThreadgroups_threadsPerThreadgroup(one_group, tg64);
                                enc.setComputePipelineState(&cov.integrate_complex_edges);
                                enc.dispatchThreadgroupsWithIndirectBuffer_indirectBufferOffset_threadsPerThreadgroup(
                                    scratch.args,
                                    plan.args_complex_edges,
                                    tg64,
                                );
                                enc.setComputePipelineState(&cov.finalize_complex_pixels);
                                enc.dispatchThreadgroupsWithIndirectBuffer_indirectBufferOffset_threadsPerThreadgroup(
                                    scratch.args,
                                    plan.args_complex_pix,
                                    tg64,
                                );
                            }
                            if b.path_count > 0 && !(cov.use_simd && b.tile_total > 0) {
                                enc.setComputePipelineState(&cov.finalize_headers);
                                dispatch_1d(&enc, b.path_count, 64);
                            }
                            enc.endEncoding();
                        }
                    }

                    // Upload indirect draw args + 4-byte count copies + optional 12-byte header readback.
                    if !plan.draw_args.is_empty()
                        || !plan.draw_count_copies.is_empty()
                        || plan.header_readback.is_some()
                    {
                        let blit = cmd_buf.blitCommandEncoder()?;
                        if !plan.draw_args.is_empty() {
                            let stage_mtl = staging_buf.as_deref()?;
                            let da_off = stage_bytes(plan.draw_args);
                            blit.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(
                                stage_mtl,
                                da_off,
                                plan.draws,
                                0,
                                plan.draw_args.len(),
                            );
                        }
                        for &(record, count_word) in plan.draw_count_copies {
                            for offset in [4u64, plan.args_partial + 4, plan.args_normal + 4] {
                                blit.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(
                                    plan.arena,
                                    count_word as usize,
                                    plan.draws,
                                    (record + offset) as usize,
                                    4,
                                );
                            }
                        }
                        if let Some((src_off, dst_mtl, _)) = &plan.header_readback {
                            blit.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(
                                plan.arena,
                                *src_off as usize,
                                dst_mtl,
                                0,
                                12,
                            );
                        }
                        blit.endEncoding();
                    }

                    if staging_flag.is_some()
                        || header_flag.is_some()
                        || done_flag.is_some()
                        || retire_source.is_some()
                    {
                        let s_flag = staging_flag.clone();
                        let h_flag = header_flag.clone();
                        let d_flag = done_flag.clone();
                        let retire_cell = std::cell::Cell::new(retire_source.clone());
                        let block = block2::RcBlock::new(
                            move |_: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                                let _ = retire_cell.take();
                                if let Some(f) = s_flag.as_ref() {
                                    f.store(1, Ordering::Release);
                                }
                                if let Some(f) = h_flag.as_ref() {
                                    f.store(1, Ordering::Release);
                                }
                                if let Some(f) = d_flag.as_ref() {
                                    f.store(1, Ordering::Release);
                                }
                            },
                        );
                        cmd_buf.addCompletedHandler(block2::RcBlock::as_ptr(&block));
                    }
                    Some(())
                })
            })
        };

        if ok.is_none() {
            return super::FastEncode::Skipped;
        }
        if let (Some(buf), Some(flag)) = (staging_buf, staging_flag)
            && let Some(cov) = self.cov_compute.as_mut()
        {
            cov.in_flight_staging.push_back((buf, flag));
        }
        ts_slot.map_or(super::FastEncode::Untimed, |slot| {
            super::FastEncode::Timed(slot as u32)
        })
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "single-pass GPU coverage indirect Metal draw descriptor fields and command encoding"
    )]
    pub fn encode_gpu_cov(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        surface_id: SurfaceId,
        target: &wgpu::Texture,
        format: wgpu::TextureFormat,
        format_i: usize,
        clear: Option<[f32; 4]>,
        globals: &ProtocolObject<dyn MTLBuffer>,
        globals_offset: usize,
        instances: &ProtocolObject<dyn MTLBuffer>,
        arena_mtl: &ProtocolObject<dyn MTLBuffer>,
        draws_mtl: &ProtocolObject<dyn MTLBuffer>,
        indirect_offset: usize,
        timestamps: bool,
        prologue_ts_slot: Option<usize>,
    ) -> super::FastEncode {
        if prologue_ts_slot.is_none()
            && timestamps
            && (self.counter_buf.is_none() || self.pending.len() >= FAST_TS_SLOTS)
        {
            return super::FastEncode::Skipped;
        }
        if self.cell_pipeline(format, format_i).is_none() {
            return super::FastEncode::Skipped;
        }
        let Some(pso) = self.cell_pipes[format_i].as_deref() else {
            return super::FastEncode::Skipped;
        };
        let ts_slot = if let Some(slot) = prologue_ts_slot {
            Some(slot)
        } else if timestamps {
            let slot = self.next_slot;
            self.next_slot = (slot + 1) % FAST_TS_SLOTS;
            Some(slot)
        } else {
            None
        };
        let target_changed = self
            .cached_target
            .as_ref()
            .is_none_or(|(s, _)| *s != surface_id);
        if target_changed {
            // SAFETY: `target` is a live Metal texture; the `as_hal` guard drops immediately.
            let mtl = unsafe {
                target
                    .as_hal::<wgpu::hal::metal::Api>()
                    .map(|h| Retained::retain(std::ptr::from_ref(h.raw_handle()).cast_mut()))
            }
            .flatten();
            self.cached_target = mtl.map(|t| (surface_id, t));
        }
        let Some((_, target_mtl)) = self.cached_target.as_ref() else {
            return super::FastEncode::Skipped;
        };
        if target_changed {
            self.color_att.setTexture(Some(target_mtl.as_ref()));
        }
        // SAFETY: all Metal resources and `encoder` are live for this call.
        let fast_ok = unsafe {
            encoder.as_hal_mut::<wgpu::hal::metal::Api, _, _>(|hal| {
                let hal = hal?;
                let cmd_buf = hal.raw_command_buffer()?;
                objc2::rc::autoreleasepool(|_| {
                    let clear_state = match clear {
                        Some([r, g, b, a]) => {
                            CachedClear::Clear([r.to_bits(), g.to_bits(), b.to_bits(), a.to_bits()])
                        }
                        None => CachedClear::Load,
                    };
                    if self.last_clear != clear_state {
                        if let Some([r, g, b, a]) = clear {
                            self.color_att.setLoadAction(MTLLoadAction::Clear);
                            self.color_att.setClearColor(MTLClearColor {
                                red: f64::from(r),
                                green: f64::from(g),
                                blue: f64::from(b),
                                alpha: f64::from(a),
                            });
                        } else {
                            self.color_att.setLoadAction(MTLLoadAction::Load);
                        }
                        self.last_clear = clear_state;
                    }

                    if let (Some(slot), Some(csb), Some(sba)) = (
                        ts_slot,
                        self.counter_buf.as_deref(),
                        self.sample_att.as_deref(),
                    ) {
                        if self.last_timed != Some(true) {
                            sba.setSampleBuffer(Some(csb));
                            self.last_timed = Some(true);
                        }
                        sba.setStartOfVertexSampleIndex(if prologue_ts_slot.is_some() {
                            MTLCounterDontSample
                        } else {
                            slot * 2
                        });
                        sba.setEndOfFragmentSampleIndex(slot * 2 + 1);
                    } else if let Some(sba) = self.sample_att.as_deref()
                        && self.last_timed != Some(false)
                    {
                        sba.setSampleBuffer(None);
                        self.last_timed = Some(false);
                    }

                    let enc = cmd_buf.renderCommandEncoderWithDescriptor(&self.pass_desc)?;
                    enc.setRenderPipelineState(pso);
                    let v_bufs: [*const ProtocolObject<dyn MTLBuffer>; 3] =
                        [globals, instances, arena_mtl];
                    let v_offs: [usize; 3] = [globals_offset, 0, 0];
                    enc.setVertexBuffers_offsets_withRange(
                        NonNull::new_unchecked(v_bufs.as_ptr().cast_mut()),
                        NonNull::new_unchecked(v_offs.as_ptr().cast_mut()),
                        NSRange::new(0, 3),
                    );
                    enc.setFragmentBuffers_offsets_withRange(
                        NonNull::new_unchecked(v_bufs.as_ptr().cast_mut()),
                        NonNull::new_unchecked(v_offs.as_ptr().cast_mut()),
                        NSRange::new(0, 3),
                    );
                    enc.drawPrimitives_indirectBuffer_indirectBufferOffset(
                        MTLPrimitiveType::TriangleStrip,
                        draws_mtl,
                        indirect_offset,
                    );
                    enc.endEncoding();
                    Some(())
                })
            })
        };
        match (fast_ok, ts_slot) {
            (Some(()), Some(slot)) => {
                super::FastEncode::Timed(u32::try_from(slot).expect("slot fits u32"))
            }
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
        slot: usize,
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
        let Some(csb) = self.counter_buf.as_deref() else {
            return;
        };
        while self
            .pending
            .front()
            .is_some_and(|p| p.complete.load(Ordering::Acquire) != 0)
        {
            let p = self.pending.pop_front().expect("checked above");
            let gpu_seconds = objc2::rc::autoreleasepool(|_| {
                // SAFETY: `p.slot * 2 + 2 <= FAST_TS_SLOTS * 2` and GPU work has completed.
                let data = unsafe { csb.resolveCounterRange(NSRange::new(p.slot * 2, 2)) }?;
                // SAFETY: `NSData` is immutable and live for this autorelease pool.
                let bytes = unsafe { data.as_bytes_unchecked() };
                if bytes.len() < 16 {
                    return None;
                }
                let start = u64::from_ne_bytes(bytes[0..8].try_into().ok()?);
                let end = u64::from_ne_bytes(bytes[8..16].try_into().ok()?);
                #[expect(clippy::cast_precision_loss)]
                (end > start).then(|| period * (end - start) as f64 * 1e-9)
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
