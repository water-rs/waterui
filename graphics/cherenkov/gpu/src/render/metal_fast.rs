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
    MTLBlendFactor, MTLBlendOperation, MTLBuffer, MTLClearColor, MTLCommandBuffer,
    MTLCommandEncoder as _, MTLCounterDontSample, MTLCounterSampleBuffer,
    MTLCounterSampleBufferDescriptor, MTLCounterSamplingPoint, MTLCounterSet as _, MTLDevice,
    MTLLibrary, MTLLoadAction, MTLPixelFormat, MTLPrimitiveType, MTLRenderCommandEncoder as _,
    MTLRenderPassColorAttachmentDescriptor, MTLRenderPassDescriptor,
    MTLRenderPassSampleBufferAttachmentDescriptor, MTLRenderPipelineDescriptor,
    MTLRenderPipelineState, MTLSamplerAddressMode, MTLSamplerDescriptor, MTLSamplerMinMagFilter,
    MTLSamplerState, MTLScissorRect, MTLStorageMode, MTLStoreAction, MTLTexture,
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
pub(super) type MtlTexture = Retained<ProtocolObject<dyn MTLTexture>>;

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
    ) -> super::FastEncode {
        if timestamps && (self.counter_buf.is_none() || self.pending.len() >= FAST_TS_SLOTS) {
            return super::FastEncode::Skipped;
        }
        if self.cell_pipeline(format, format_i).is_none() {
            return super::FastEncode::Skipped;
        }
        let Some(pso) = self.cell_pipes[format_i].as_deref() else {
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
